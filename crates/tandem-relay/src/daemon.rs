//! `GET /v1/daemon`: registration (Ed25519 challenge + registration token), duplicate handling,
//! liveness, the hourly goaway, and the daemon side of every splice (`M5-INTERFACES.md` §3.1).

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use data_encoding::BASE64URL_NOPAD;
use ed25519_dalek::{Signature, VerifyingKey};
use futures::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tandem_proto::relay::{
    AlertKind, DaemonCtl, GoawayKind, RegisterRefusal, RelayToDaemon, SpliceClose, SpliceFrame,
    SpliceKind, daemon_id_for, register_message,
};
use tokio::sync::mpsc;

use crate::config::parse_version;
use crate::state::{ClientOut, DaemonHandle, DaemonOut, Relay, now_ms};
use crate::{jittered, reconnect_hint, recv_text_within};

/// WebSocket close codes the relay uses on the daemon socket.
pub const CLOSE_REPLACED: u16 = 4001;
pub const CLOSE_DEAD: u16 = 4002;
pub const CLOSE_PROTOCOL: u16 = 4003;
pub const CLOSE_REFUSED: u16 = 4004;
pub const CLOSE_CUT: u16 = 4005;

pub async fn run(relay: Arc<Relay>, socket: WebSocket, ip: IpAddr, relay_host: String) {
    let (mut sink, mut stream) = socket.split();

    let mut nonce = [0u8; 32];
    rand::fill(&mut nonce);
    let challenge = RelayToDaemon::Challenge {
        nonce: BASE64URL_NOPAD.encode(&nonce),
        relay_host: relay_host.clone(),
        relay_time_ms: now_ms(),
    };
    if send_json(&mut sink, &challenge).await.is_err() {
        return;
    }
    let Some(text) = recv_text_within(&mut stream, relay.config.timers.open_timeout).await else {
        return;
    };
    let refuse = |reason: RegisterRefusal| RelayToDaemon::Refused {
        reason,
        message: None,
    };
    let (key, daemon_id) = match check_register(&relay, &text, ip, &relay_host, &nonce) {
        Ok(v) => v,
        Err(reason) => {
            tracing::info!(reason = ?reason, "daemon registration refused");
            let _ = send_json(&mut sink, &refuse(reason)).await;
            let _ = close_sink(&mut sink, CLOSE_REFUSED, "refused").await;
            return;
        }
    };

    let (tx, rx) = mpsc::unbounded_channel();
    let session = relay.next_session();
    let handle = Arc::new(DaemonHandle::new(
        daemon_id.clone(),
        key,
        session,
        tx,
        relay.config.daemon_bits_per_sec,
    ));

    if !claim_slot(&relay, &handle).await {
        tracing::warn!("duplicate daemon registration refused; owner alerted");
        let _ = send_json(&mut sink, &refuse(RegisterRefusal::Duplicate)).await;
        let _ = close_sink(&mut sink, CLOSE_REFUSED, "duplicate").await;
        return;
    }

    let ready = RelayToDaemon::Ready {
        daemon_id: daemon_id.clone(),
        max_conns: relay.config.max_conns,
        push: relay.push.configured(),
        oauth_redirect: format!(
            "{}{}/{}",
            relay
                .config
                .public_base(Some(&relay_host))
                .unwrap_or_else(|| format!("https://{relay_host}")),
            tandem_proto::relay::OAUTH_PATH,
            daemon_id
        ),
    };
    if send_json(&mut sink, &ready).await.is_err() {
        relay.remove_daemon(&daemon_id, session);
        return;
    }
    tracing::info!(daemons = relay.daemon_count(), "daemon registered");

    let mut writer = tokio::spawn(write_loop(sink, rx));
    let writer_done = tokio::select! {
        () = read_loop(&relay, &handle, &mut stream) => false,
        // The writer stops when the socket fails or after it sent a close.
        _ = &mut writer => true,
    };

    // Teardown: forget the socket, end every splice on it, fail pending OAuth callbacks.
    handle.closed.send_replace(true);
    relay.remove_daemon(&daemon_id, session);
    for conn in handle.take_conns() {
        let _ = conn.tx.send(ClientOut::Close {
            code: 4000 + SpliceClose::Going as u16,
            reason: "daemon_gone".into(),
        });
    }
    handle.oauth_waiters.lock().clear();
    handle.close(1000, "bye");
    // A finished JoinHandle must not be polled again (tokio panics).
    if !writer_done
        && tokio::time::timeout(Duration::from_secs(1), &mut writer)
            .await
            .is_err()
    {
        writer.abort();
    }
    tracing::info!(daemons = relay.daemon_count(), "daemon socket closed");
}

fn check_register(
    relay: &Relay,
    text: &str,
    ip: IpAddr,
    relay_host: &str,
    nonce: &[u8; 32],
) -> Result<(VerifyingKey, String), RegisterRefusal> {
    if !relay.register_limiter.allow(&ip) {
        return Err(RegisterRefusal::RateLimited);
    }
    let Ok(DaemonCtl::Register {
        daemon_pub,
        sig,
        registration_token,
        version,
    }) = serde_json::from_str::<DaemonCtl>(text)
    else {
        return Err(RegisterRefusal::Version);
    };
    let Some(v) = parse_version(&version).filter(|_| version.len() <= 64) else {
        return Err(RegisterRefusal::Version);
    };
    if relay.config.min_daemon_version.is_some_and(|min| v < min) {
        return Err(RegisterRefusal::Version);
    }
    let public: [u8; 32] = BASE64URL_NOPAD
        .decode(daemon_pub.as_bytes())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or(RegisterRefusal::BadSignature)?;
    let sig: [u8; 64] = BASE64URL_NOPAD
        .decode(sig.as_bytes())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or(RegisterRefusal::BadSignature)?;
    let key = VerifyingKey::from_bytes(&public).map_err(|_| RegisterRefusal::BadSignature)?;
    key.verify_strict(
        &register_message(relay_host, nonce),
        &Signature::from_bytes(&sig),
    )
    .map_err(|_| RegisterRefusal::BadSignature)?;
    let token_hash: [u8; 32] = Sha256::digest(registration_token.as_bytes()).into();
    if registration_token.is_empty() || !relay.token_allowed(&token_hash) {
        return Err(RegisterRefusal::BadToken);
    }
    Ok((key, daemon_id_for(&public)))
}

/// Puts `new` in the rendezvous map, resolving an existing socket for the same id (§3.1):
/// draining → replaced at once; silent for `duplicate_probe` → half-open, replaced without an
/// alert; answers the probe → two live processes: `false` (the new one is refused) and the old
/// one is alerted.
async fn claim_slot(relay: &Relay, new: &Arc<DaemonHandle>) -> bool {
    for _ in 0..4 {
        let Some(old) = relay.daemon(&new.daemon_id) else {
            if relay.swap_daemon(None, new.clone()) {
                return true;
            }
            continue;
        };
        let replace = if old.draining.load(Ordering::Relaxed) || old.is_closed() {
            true
        } else {
            !probe(relay, &old).await
        };
        if replace {
            if relay.swap_daemon(Some(old.session), new.clone()) {
                old.close(CLOSE_REPLACED, "replaced");
                old.closed.send_replace(true);
                return true;
            }
            continue;
        }
        old.send_text(&RelayToDaemon::Alert {
            kind: AlertKind::DuplicateRegistration,
            at_ms: now_ms(),
        });
        return false;
    }
    false
}

/// Pings `old` and waits for anything from it. `true` = alive.
async fn probe(relay: &Relay, old: &DaemonHandle) -> bool {
    let mut heard = old.heard.subscribe();
    heard.borrow_and_update();
    let mut closed = old.closed.subscribe();
    if old.tx.send(DaemonOut::Ping).is_err() {
        return false;
    }
    let wait = async {
        tokio::select! {
            r = heard.changed() => r.is_ok(),
            _ = closed.wait_for(|c| *c) => false,
        }
    };
    tokio::time::timeout(relay.config.timers.duplicate_probe, wait)
        .await
        .unwrap_or(false)
}

async fn read_loop(
    relay: &Arc<Relay>,
    handle: &Arc<DaemonHandle>,
    stream: &mut futures::stream::SplitStream<WebSocket>,
) {
    let t = &relay.config.timers;
    let started = Instant::now();
    let mut last_heard = Instant::now();
    let mut ping = tokio::time::interval(t.daemon_ping);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await;
    let goaway_at = tokio::time::Instant::now() + jittered(t.goaway_after, t.goaway_jitter);
    let goaway = tokio::time::sleep_until(goaway_at);
    tokio::pin!(goaway);
    let mut goaway_sent = false;
    let cut = tokio::time::sleep(t.socket_cut.unwrap_or(Duration::from_secs(u64::MAX / 4)));
    tokio::pin!(cut);
    let mut draining = relay.draining.subscribe();
    let mut drain_sent = false;
    let mut closed = handle.closed.subscribe();

    loop {
        tokio::select! {
            msg = stream.next() => {
                let Some(Ok(msg)) = msg else { return };
                last_heard = Instant::now();
                handle.heard.send_modify(|n| *n = n.wrapping_add(1));
                match msg {
                    Message::Binary(b) => {
                        if !on_frame(relay, handle, &b) {
                            handle.close(CLOSE_PROTOCOL, "protocol");
                            return;
                        }
                    }
                    Message::Text(text) => {
                        if !on_control(relay, handle, text.as_str()) {
                            handle.close(CLOSE_PROTOCOL, "protocol");
                            return;
                        }
                    }
                    Message::Close(_) => return,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() >= t.daemon_dead_after {
                    tracing::info!(age_ms = started.elapsed().as_millis() as u64, "daemon socket dead");
                    handle.close(CLOSE_DEAD, "dead");
                    return;
                }
                let _ = handle.tx.send(DaemonOut::Ping);
            }
            () = &mut goaway, if !goaway_sent => {
                goaway_sent = true;
                handle.draining.store(true, Ordering::Relaxed);
                handle.send_text(&RelayToDaemon::Goaway {
                    reason: GoawayKind::Hourly,
                    reconnect_in_ms: reconnect_hint(t.reconnect_spread),
                });
            }
            () = &mut cut => {
                handle.close(CLOSE_CUT, "cut");
                return;
            }
            r = draining.wait_for(|d| *d), if !drain_sent => {
                drain_sent = true;
                if r.is_ok() {
                    handle.draining.store(true, Ordering::Relaxed);
                    handle.send_text(&RelayToDaemon::Goaway {
                        reason: GoawayKind::Draining,
                        reconnect_in_ms: reconnect_hint(Duration::from_secs(2)),
                    });
                }
            }
            // Replaced by a newer registration (the writer was told to close).
            _ = closed.wait_for(|c| *c) => return,
        }
    }
}

/// One binary message from the daemon. `false` = unrecoverable protocol error on the socket.
fn on_frame(relay: &Relay, handle: &DaemonHandle, bytes: &[u8]) -> bool {
    let Ok(frame) = SpliceFrame::decode(bytes) else {
        return false;
    };
    let id = frame.conn_id;
    let Some(conn) = handle.conn(id) else {
        if !handle.was_allocated(id) && frame.kind != SpliceKind::Close {
            handle.send_frame(
                SpliceKind::Close,
                id,
                close_payload(SpliceClose::FlowControl, "unknown conn"),
            );
        }
        return true;
    };
    match frame.kind {
        SpliceKind::Data => {
            if !conn.accept_from_daemon(frame.payload.len()) {
                tracing::info!("splice closed: daemon exceeded its credit");
                handle.remove_conn(id);
                conn.closed_by_daemon.store(true, Ordering::Relaxed);
                handle.send_frame(
                    SpliceKind::Close,
                    id,
                    close_payload(SpliceClose::FlowControl, "credit"),
                );
                let _ = conn.tx.send(ClientOut::Close {
                    code: 4000 + SpliceClose::FlowControl as u16,
                    reason: "flow_control".into(),
                });
            } else {
                let _ = conn.tx.send(ClientOut::Data(frame.payload.into()));
            }
        }
        SpliceKind::Window => {
            let Ok(n) = <[u8; 4]>::try_from(frame.payload.as_slice()) else {
                return false;
            };
            conn.grant_to_daemon(u32::from_be_bytes(n));
        }
        SpliceKind::Close => {
            handle.remove_conn(id);
            conn.closed_by_daemon.store(true, Ordering::Relaxed);
            let (code, reason) = parse_close(&frame.payload);
            let _ = conn.tx.send(ClientOut::Close {
                code: 4000 + code,
                reason,
            });
        }
        SpliceKind::Open => {
            // Only the relay opens conns.
            let _ = relay;
            return false;
        }
    }
    true
}

fn on_control(relay: &Arc<Relay>, handle: &Arc<DaemonHandle>, text: &str) -> bool {
    match serde_json::from_str::<DaemonCtl>(text) {
        Ok(DaemonCtl::Push(req)) => {
            let relay = relay.clone();
            let handle = handle.clone();
            tokio::spawn(async move {
                let id = req.id;
                let result = relay.push.send(&handle.daemon_id, &req).await;
                handle.send_text(&RelayToDaemon::PushResult {
                    id,
                    ok: result.is_ok(),
                    error: result.err(),
                });
            });
            true
        }
        Ok(DaemonCtl::OauthCallbackResult { id, ok, message }) => {
            if let Some(waiter) = handle.oauth_waiters.lock().remove(&id) {
                let _ = waiter.send((ok, message));
            }
            true
        }
        Ok(DaemonCtl::Register { .. }) | Err(_) => false,
    }
}

pub fn close_payload(code: SpliceClose, reason: &str) -> Vec<u8> {
    let mut p = (code as u16).to_be_bytes().to_vec();
    p.extend_from_slice(&reason.as_bytes()[..reason.len().min(120)]);
    p
}

fn parse_close(payload: &[u8]) -> (u16, String) {
    if payload.len() < 2 {
        return (SpliceClose::Normal as u16, String::new());
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]).min(999);
    // A WebSocket close reason is at most 123 bytes.
    let mut reason = String::from_utf8_lossy(&payload[2..]).into_owned();
    while reason.len() > 120 {
        reason.pop();
    }
    (code, reason)
}

async fn write_loop(
    mut sink: futures::stream::SplitSink<WebSocket, Message>,
    mut rx: mpsc::UnboundedReceiver<DaemonOut>,
) {
    while let Some(out) = rx.recv().await {
        let r = match out {
            DaemonOut::Text(t) => sink.send(Message::Text(t.into())).await,
            DaemonOut::Binary(b) => sink.send(Message::Binary(b.into())).await,
            DaemonOut::Ping => sink.send(Message::Ping(Default::default())).await,
            DaemonOut::Close { code, reason } => {
                let _ = close_sink(&mut sink, code, reason).await;
                return;
            }
        };
        if r.is_err() {
            return;
        }
    }
}

async fn send_json<T: serde::Serialize>(
    sink: &mut futures::stream::SplitSink<WebSocket, Message>,
    msg: &T,
) -> Result<(), axum::Error> {
    let text = serde_json::to_string(msg).unwrap_or_default();
    sink.send(Message::Text(text.into())).await
}

async fn close_sink(
    sink: &mut futures::stream::SplitSink<WebSocket, Message>,
    code: u16,
    reason: &str,
) -> Result<(), axum::Error> {
    sink.send(Message::Close(Some(CloseFrame {
        code,
        reason: reason.to_owned().into(),
    })))
    .await
}
