//! `GET /v1/connect?d=<daemon_id>`: a client presents a route grant, the relay checks it against
//! the daemon's registered key and splices Noise ciphertext both ways with per-conn credit
//! (`M5-INTERFACES.md` §3.1, §3.2). The relay never sees plaintext.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tandem_proto::relay::{
    ClientCtl, ConnectRefusal, GoawayKind, GrantKind, MAX_DATA, OpenInfo, RelayToClient,
    SpliceClose, SpliceKind,
};
use tokio::sync::mpsc;

use crate::daemon::close_payload;
use crate::state::{ClientOut, ConnHandle, DaemonHandle, GrantError, Relay, now_ms, verify_grant};
use crate::{jittered, reconnect_hint, recv_text_within};

/// Return credit to the daemon once this many bytes were written (or the queue ran dry).
const WINDOW_BATCH: usize = 16 * 1024;

pub async fn run(relay: Arc<Relay>, socket: WebSocket, ip: IpAddr, daemon_id: String) {
    let (mut sink, mut stream) = socket.split();
    let Some(text) = recv_text_within(&mut stream, relay.config.timers.open_timeout).await else {
        return;
    };
    let (daemon, conn, rx) = match admit(&relay, &text, ip, &daemon_id) {
        Ok(v) => v,
        Err(reason) => {
            tracing::info!(reason = ?reason, "client refused");
            let _ = send_json(&mut sink, &RelayToClient::Refused { reason }).await;
            let _ = sink
                .send(Message::Close(Some(CloseFrame {
                    code: 4100,
                    reason: "refused".into(),
                })))
                .await;
            return;
        }
    };
    if send_json(&mut sink, &RelayToClient::Opened).await.is_err() {
        daemon.remove_conn(conn.conn_id);
        daemon.send_frame(
            SpliceKind::Close,
            conn.conn_id,
            close_payload(SpliceClose::ClientGone, ""),
        );
        return;
    }
    relay.clients.fetch_add(1, Ordering::Relaxed);

    let reason = tokio::select! {
        (r, close) = client_to_daemon(&relay, &daemon, &conn, &mut stream) => {
            if let Some((code, reason)) = close {
                let frame = CloseFrame { code, reason: reason.into() };
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    sink.send(Message::Close(Some(frame))),
                )
                .await;
            }
            r
        }
        r = daemon_to_client(&relay, &daemon, &conn, &mut sink, rx) => r,
    };

    relay.clients.fetch_sub(1, Ordering::Relaxed);
    if daemon.remove_conn(conn.conn_id).is_some() && !conn.closed_by_daemon.load(Ordering::Relaxed)
    {
        daemon.send_frame(SpliceKind::Close, conn.conn_id, close_payload(reason, ""));
    }
}

type Admitted = (
    Arc<DaemonHandle>,
    Arc<ConnHandle>,
    mpsc::UnboundedReceiver<ClientOut>,
);

fn admit(
    relay: &Relay,
    text: &str,
    ip: IpAddr,
    daemon_id: &str,
) -> Result<Admitted, ConnectRefusal> {
    if !relay.connect_ip_limiter.allow(&ip) {
        return Err(ConnectRefusal::RateLimited);
    }
    let Ok(ClientCtl::Open { grant, .. }) = serde_json::from_str::<ClientCtl>(text) else {
        return Err(ConnectRefusal::BadGrant);
    };
    let daemon = relay
        .daemon(daemon_id)
        .filter(|d| !d.is_closed())
        .ok_or(ConnectRefusal::Offline)?;
    let claims =
        verify_grant(&grant, &daemon.key, daemon_id, now_ms() / 1000).map_err(|e| match e {
            GrantError::Bad => ConnectRefusal::BadGrant,
            GrantError::Expired => ConnectRefusal::Expired,
        })?;
    let grant_hash: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
    if !relay.connect_grant_limiter.allow(&grant_hash) {
        return Err(ConnectRefusal::RateLimited);
    }
    let device = claims.kind == GrantKind::Device;
    let subject = format!("{:?}:{}", claims.kind, claims.id);
    let (conn, rx) = daemon
        .add_conn(
            relay.config.max_conns,
            relay.config.max_conns_per_grant,
            subject,
            device,
        )
        .ok_or(ConnectRefusal::Busy)?;
    let info = OpenInfo {
        claims,
        ip_country: None,
    };
    daemon.send_frame(
        SpliceKind::Open,
        conn.conn_id,
        serde_json::to_vec(&info).unwrap_or_default(),
    );
    Ok((daemon, conn, rx))
}

/// Reads the client's WebSocket only while the conn has credit toward the daemon, so a client
/// whose daemon-side reader is slow is back-pressured alone.
async fn client_to_daemon(
    relay: &Relay,
    daemon: &DaemonHandle,
    conn: &ConnHandle,
    stream: &mut SplitStream<WebSocket>,
) -> (SpliceClose, Option<(u16, &'static str)>) {
    let t = &relay.config.timers;
    let stalled = Some((4000 + SpliceClose::Stalled as u16, "stalled"));
    loop {
        if !conn.take_to_daemon(0, t.stall_after).await {
            return (SpliceClose::Stalled, stalled);
        }
        let msg = match tokio::time::timeout(t.idle_close, stream.next()).await {
            Err(_) => return (SpliceClose::ClientGone, Some((1001, "idle"))),
            Ok(None | Some(Err(_))) => return (SpliceClose::ClientGone, None),
            Ok(Some(Ok(m))) => m,
        };
        match msg {
            Message::Binary(b) => {
                if b.is_empty() || b.len() > MAX_DATA {
                    return (SpliceClose::ClientGone, Some((1009, "message size")));
                }
                let len = u32::try_from(b.len()).unwrap_or(u32::MAX);
                if !conn.take_to_daemon(len, t.stall_after).await {
                    return (SpliceClose::Stalled, stalled);
                }
                daemon.bytes.consume(b.len()).await;
                daemon.send_frame(SpliceKind::Data, conn.conn_id, b.to_vec());
            }
            Message::Text(_) => return (SpliceClose::ClientGone, Some((1003, "binary only"))),
            Message::Close(_) => return (SpliceClose::ClientGone, None),
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}

/// Writes daemon bytes to the client and returns credit to the daemon once they are written;
/// also carries the hourly/draining goaway and the socket cut.
async fn daemon_to_client(
    relay: &Relay,
    daemon: &DaemonHandle,
    conn: &ConnHandle,
    sink: &mut SplitSink<WebSocket, Message>,
    mut rx: mpsc::UnboundedReceiver<ClientOut>,
) -> SpliceClose {
    let t = &relay.config.timers;
    let goaway = tokio::time::sleep(jittered(t.goaway_after, t.goaway_jitter));
    tokio::pin!(goaway);
    let mut goaway_sent = false;
    let cut = tokio::time::sleep(t.socket_cut.unwrap_or(Duration::from_secs(u64::MAX / 4)));
    tokio::pin!(cut);
    let mut draining = relay.draining.subscribe();
    let mut drain_sent = false;
    let mut uncredited = 0usize;

    loop {
        let out = tokio::select! {
            out = rx.recv() => out,
            () = &mut goaway, if !goaway_sent => {
                goaway_sent = true;
                Some(ClientOut::Text(goaway_text(GoawayKind::Hourly, t.reconnect_spread)))
            }
            r = draining.wait_for(|d| *d), if !drain_sent => {
                drain_sent = true;
                r.ok().map(|_| ClientOut::Text(goaway_text(GoawayKind::Draining, Duration::from_secs(2))))
            }
            () = &mut cut => Some(ClientOut::Close { code: 4000 + SpliceClose::Going as u16, reason: "cut".into() }),
        };
        let Some(out) = out else {
            continue;
        };
        let (msg, data_len, done) = match out {
            ClientOut::Data(b) => {
                let n = b.len();
                daemon.bytes.consume(n).await;
                (Message::Binary(b), n, None)
            }
            ClientOut::Text(text) => (Message::Text(text.into()), 0, None),
            ClientOut::Close { code, reason } => {
                let why = if code == 4000 + SpliceClose::Stalled as u16 {
                    SpliceClose::Stalled
                } else if code == 4000 + SpliceClose::Going as u16 {
                    SpliceClose::Going
                } else {
                    SpliceClose::ClientGone
                };
                (
                    Message::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })),
                    0,
                    Some(why),
                )
            }
        };
        match tokio::time::timeout(t.stall_after, sink.send(msg)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return SpliceClose::ClientGone,
            Err(_) => return SpliceClose::Stalled,
        }
        if let Some(why) = done {
            return why;
        }
        if data_len > 0 {
            conn.written_to_client(data_len);
            uncredited += data_len;
            if uncredited >= WINDOW_BATCH || rx.is_empty() {
                let n = u32::try_from(uncredited).unwrap_or(u32::MAX);
                daemon.send_frame(SpliceKind::Window, conn.conn_id, n.to_be_bytes().to_vec());
                uncredited = 0;
            }
        }
    }
}

fn goaway_text(reason: GoawayKind, spread: Duration) -> String {
    serde_json::to_string(&RelayToClient::Goaway {
        reason,
        reconnect_in_ms: reconnect_hint(spread),
    })
    .unwrap_or_default()
}

async fn send_json<T: serde::Serialize>(
    sink: &mut SplitSink<WebSocket, Message>,
    msg: &T,
) -> Result<(), axum::Error> {
    let text = serde_json::to_string(msg).unwrap_or_default();
    sink.send(Message::Text(text.into())).await
}
