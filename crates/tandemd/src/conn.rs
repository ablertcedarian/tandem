//! Daemon side of one client connection: authenticate the peer from the transport, run the
//! `Hello` → `Welcome` handshake, route calls, and drain the connection's outboxes into the mux
//! only as fast as the client takes frames, so a slow client backs up into its own outboxes
//! (where merging and RESYNC apply) and never into the actors.
//!
//! Routing follows the M5 channel plan (`docs/M5-INTERFACES.md` §1.2) when the client agreed to
//! `channels.v1`: replies go back on the channel their call came in on
//! (`channels::reply_class`), outbox frames go on the events channel (sign-in shell changes on
//! 0), PTY views are compressible channels of class Pty, uploads are Bulk. Frames the
//! projection's secret detector flags (`projection::keep_out_of_compression`, or its
//! byte-level `keep_out_of_compression_encoded` for shared outbox frames) are sent without
//! COMPRESSED and never enter the streaming context.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tandem_mux::{ChannelOptions, INITIAL_WINDOW, Priority};
use tandem_proto::channels::{self, ChannelClass};
use tandem_proto::{
    ActionCategory, ChannelId, ClientMsg, ErrorCode, Goaway, GoawayReason, Hello, PROTO_VERSION,
    PrincipalKind, Role, RoleGrant, RpcError, ServerMsg, Welcome, caps, codec, pty_wire,
};
use tandem_wire::PeerInfo;
use tokio::sync::mpsc;

use crate::auth::{PeerContext, authorize, resolve_principal};
use crate::daemon::{ConnShared, Daemon};
use crate::hub::{encode, lock};
use crate::link::{Inbound, Link, Stream};
use crate::pty::{PtyService, ScreenSnapshot, Viewer, ViewerMsg};
use crate::upload::{Progress, Uploads, verify};

/// Stop pulling from outboxes once this much is queued in the mux (it waits there for credit
/// or for the writer); everything beyond stays in the outboxes where it can merge.
pub const MUX_HIGH_WATER: usize = 64 * 1024;
/// Calls a connection may have dispatched and not yet answered into the mux. Past it, further
/// calls wait undecoded-in-effect (their credit withheld), so a peer that sends faster than it
/// reads backs up into its own mux window, not into actor mailboxes or the reply queue.
pub const MAX_IN_FLIGHT: usize = 64;
/// A client that does not say `Hello` in time is dropped.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a closing connection may take to flush its GOAWAY.
const CLOSE_FLUSH: Duration = Duration::from_secs(1);
/// PTY output waiting in the mux (for credit or the writer) before the connection stops pulling
/// from the viewer; beyond it the viewer's queue fills and it skips ahead with a snapshot.
pub const PTY_HIGH_WATER: usize = 64 * 1024;
/// Output coalesced into one PTY channel message.
const PTY_COALESCE: usize = 32 * 1024;

/// A PTY viewer the router created for this connection; the loop opens its channel.
#[derive(Debug)]
pub struct PendingView {
    pub channel_id: ChannelId,
    pub viewer: Viewer,
    /// Sent first (re-attach); `None` for the opener of a new PTY.
    pub snapshot: Option<ScreenSnapshot>,
}

/// A PTY channel this connection is pumping.
#[derive(Debug)]
struct ActiveView {
    viewer: Viewer,
    /// Input messages the PTY's queue had no room for yet, in order. Their channel credit is
    /// withheld until they are written, so the client's send window stops a big paste instead
    /// of the daemon dropping keystrokes.
    input: VecDeque<Bytes>,
}

/// How long a new unix connection waits for in-flight spawns to register (SPEC §10.6).
const SPAWN_SETTLE: Duration = Duration::from_secs(5);

/// How soon held PTY input is retried.
const INPUT_RETRY: Duration = Duration::from_millis(10);

impl Daemon {
    /// Serves one connection until it closes. `peer` must come from the transport (peer
    /// credentials, the dev WebSocket's token check), never from the client.
    pub async fn serve<T: Stream>(&self, transport: T, peer: PeerInfo) {
        // M5: a Noise peer is resolved (and a pairing/invite record consumed) only after its
        // first authenticated message: `trust::proof` (contract in M5-INTERFACES §7.4).
        if matches!(peer, PeerInfo::Noise { .. }) {
            let Some(transport) =
                crate::trust::proof::first_message(transport, HELLO_TIMEOUT).await
            else {
                return tracing::info!(?peer, "a Noise peer sent nothing it could prove");
            };
            return self.serve_resolved(transport, peer).await;
        }
        self.serve_resolved(transport, peer).await
    }

    async fn serve_resolved<T: Stream>(&self, transport: T, peer: PeerInfo) {
        let config = self.config();
        let (spawns, trust) = (self.spawns(), self.trust());
        // SPEC §10.6: a harness that connects the moment it runs must meet a registry that
        // already holds its tree; spawn sites hold the gate from fork to registration.
        let settled = !matches!(peer, PeerInfo::Unix { .. })
            || crate::sandbox::spawns_settled(SPAWN_SETTLE).await;
        let principal = if settled {
            resolve_principal(
                &peer,
                &PeerContext {
                    owner_uid: config.owner_uid,
                    owner: &config.owner,
                    spawns: spawns.as_ref(),
                    trust: trust.as_ref(),
                },
            )
        } else {
            tracing::warn!(
                ?peer,
                "a spawn did not register in time; treating the peer as an agent"
            );
            Some(crate::sandbox::agent_principal(
                "unix peer judged during a stalled spawn".into(),
            ))
        };
        let mut link = match Link::new(transport, tandem_mux::Side::Daemon) {
            Ok(l) => l,
            Err(e) => return tracing::warn!(error = %e, "connection setup failed"),
        };
        link.defer_credit = true;
        let Some(principal) = principal else {
            tracing::info!(?peer, "refused a connection from an unknown peer");
            let goaway = encode(&ServerMsg::Goaway(Goaway {
                reason: GoawayReason::Revoked,
                min_client: None,
                message: Some(
                    "This device is not paired with this machine, or its access was removed. Pair it again to connect."
                        .into(),
                ),
            }));
            let _ = link.mux.goaway(goaway);
            close(&mut link).await;
            return;
        };
        let conn = self.new_conn(principal, peer.clone());
        tracing::debug!(conn = conn.id, ?peer, "connection open");
        let reason = run(self, &conn, &mut link).await;
        tracing::debug!(conn = conn.id, %reason, "connection closed");
        self.drop_conn(&conn);
        close(&mut link).await;
    }
}

async fn close<T: Stream>(link: &mut Link<T>) {
    let _ = tokio::time::timeout(CLOSE_FLUSH, async {
        loop {
            if link.fill().is_err() || link.writer.buffered() == 0 {
                break;
            }
            if link.writer.flush().await.is_err() {
                break;
            }
        }
        let _ = link.writer.shutdown().await;
    })
    .await;
}

async fn run<T: Stream>(daemon: &Daemon, conn: &Arc<ConnShared>, link: &mut Link<T>) -> String {
    let (reply_tx, mut replies) = mpsc::unbounded_channel::<Reply>();
    let mut shutdown = daemon.shutdown_signal();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let hello_deadline = tokio::time::Instant::now() + HELLO_TIMEOUT;
    let mut welcomed = false;
    let mut inbound = Vec::new();
    let mut rr = 0usize;
    let mut in_flight = 0usize;
    // Calls received past `MAX_IN_FLIGHT`, in order, with their credit still withheld (channel,
    // class, length). Bounded by the call channels' receive windows.
    let mut deferred: VecDeque<(ClientMsg, Arrived)> = VecDeque::new();
    let mut views: HashMap<u32, ActiveView> = HashMap::new();
    let mut uploads = Uploads::default();
    let (upload_tx, mut upload_done) = mpsc::unbounded_channel::<(u32, ServerMsg)>();
    let mut goaway: Option<Goaway> = None;
    loop {
        // Replies go ahead of stream frames: a busy stream must not starve them.
        while link.queued() < MUX_HIGH_WATER
            && let Ok(reply) = replies.try_recv()
        {
            in_flight -= 1;
            if send_reply(link, reply).is_err() {
                return "mux refused a reply".into();
            }
        }
        // M5 trust: messages outside replies (knock, enrollment); a GOAWAY ends the connection
        // once every call it accepted has been answered.
        if goaway.is_none() {
            let direct: Vec<ServerMsg> = conn
                .direct
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .collect();
            for msg in direct {
                match msg {
                    ServerMsg::Goaway(g) => {
                        goaway = Some(g);
                        break;
                    }
                    msg => {
                        // By the plan's class (§1.2): `Enrolled` on 0, `Knock` on control.
                        let sent = if link.plan() {
                            let compress = !crate::projection::keep_out_of_compression(&msg);
                            link.send_class(channels::server_class(&msg), encode(&msg), compress)
                        } else {
                            link.send(encode(&msg))
                        };
                        if sent.is_err() {
                            return "mux refused a message".into();
                        }
                    }
                }
            }
        }
        // A revoked peer goes at once; an enrolled one first gets the replies it waits for and
        // the `Enrolled` ahead of the GOAWAY (a mux control frame would overtake data still
        // queued on the channel, and the client would reconnect without its device secret).
        if let Some(g) = &goaway
            && (g.reason != GoawayReason::Reconnect || (in_flight == 0 && link.queued() == 0))
        {
            let reason = format!("goaway: {:?}", g.reason);
            let _ = link.mux.goaway(encode(&ServerMsg::Goaway(g.clone())));
            return reason;
        }
        if welcomed {
            drain_outboxes(daemon, conn, link, &mut rr);
            for (&channel, view) in views.iter_mut() {
                if !view.input.is_empty() {
                    flush_input(daemon, link, channel, view);
                }
            }
            if let Err(e) = pump_ptys(conn, link, &mut views) {
                return e;
            }
        }
        if let Err(e) = link.fill() {
            return format!("write: {e}");
        }
        let buffered = link.writer.buffered() > 0;
        let input_held = views.values().any(|v| !v.input.is_empty());
        tokio::select! {
            r = link.writer.flush(), if buffered => {
                if let Err(e) = r {
                    return format!("write: {e}");
                }
            }
            frame = link.frames.recv() => link.on_frame(frame, &mut inbound),
            // Replies wait in the channel (each holding an in-flight slot) while the mux is full.
            Some(reply) = replies.recv(), if link.queued() < MUX_HIGH_WATER => {
                in_flight -= 1;
                if send_reply(link, reply).is_err() {
                    return "mux refused a reply".into();
                }
            }
            Some((channel, msg)) = upload_done.recv() => {
                // The channel may already be gone (the client gave up); nothing to answer then.
                if link.mux.send(channel, encode(&msg), false).is_ok() {
                    let _ = link.mux.close(channel);
                }
            }
            () = conn.wake.notified() => {}
            () = tokio::time::sleep(INPUT_RETRY), if input_held => {}
            _ = tick.tick() => link.tick(&mut inbound),
            () = tokio::time::sleep_until(hello_deadline), if !welcomed => {
                return "no hello in time".into();
            }
            _ = shutdown.changed() => {
                let goaway = encode(&ServerMsg::Goaway(Goaway {
                    reason: GoawayReason::ShuttingDown,
                    min_client: None,
                    message: None,
                }));
                let _ = link.mux.goaway(goaway);
                return "daemon shutting down".into();
            }
        }
        for ev in inbound.drain(..) {
            match ev {
                Inbound::Payload {
                    channel,
                    class,
                    payload,
                } => {
                    let msg: ClientMsg = match codec::decode(&payload) {
                        Ok(m) => m,
                        Err(e) => return format!("bad payload: {e}"),
                    };
                    let arrived = Arrived {
                        channel,
                        class,
                        len: payload.len(),
                    };
                    let is_call = matches!(msg, ClientMsg::Call { .. });
                    if is_call && welcomed && (in_flight >= MAX_IN_FLIGHT || !deferred.is_empty()) {
                        deferred.push_back((msg, arrived));
                        continue;
                    }
                    link.consumed_on(channel, arrived.len);
                    match on_payload(daemon, conn, link, &reply_tx, &mut welcomed, msg, class) {
                        Ok(spawned) => in_flight += usize::from(spawned),
                        Err(reason) => return reason,
                    }
                }
                Inbound::Opened { channel, label } => {
                    // The principal is bound by the transport, so an upload may start before
                    // the handshake finishes (its OPEN overtakes the Hello on the wire).
                    // Non-owners upload only for a thread where they may prompt (M5 §5).
                    let thread = serde_json::from_slice::<tandem_proto::UploadRequest>(&label)
                        .ok()
                        .and_then(|r| r.thread_id);
                    let acl = daemon.session_acl(&conn.principal, thread);
                    let allowed =
                        authorize(&conn.principal, acl.as_ref(), ActionCategory::Prompt).is_ok();
                    if allowed && uploads.open(channel, &label).is_ok() {
                        let _ = link.mux.accept(channel);
                    } else {
                        let _ = link.mux.close(channel);
                    }
                }
                // Daemon-opened PTY views: keystrokes keep their credit until the PTY takes them.
                // Non-owners only watch: their keystrokes are dropped (SPEC §10.5).
                Inbound::ChannelData { channel, payload }
                    if views.contains_key(&channel) && !conn.principal.is_owner() =>
                {
                    link.consumed_on(channel, payload.len());
                }
                Inbound::ChannelData { channel, payload } if views.contains_key(&channel) => {
                    if let Some(view) = views.get_mut(&channel) {
                        view.input.push_back(payload);
                        flush_input(daemon, link, channel, view);
                    }
                }
                // Otherwise an upload, or a channel this connection no longer knows (closing,
                // or a kind it does not serve): nothing waits for the bytes.
                Inbound::ChannelData { channel, payload } => {
                    link.consumed_on(channel, payload.len());
                    match uploads.data(channel, &payload) {
                        Progress::Partial => {}
                        Progress::Failed(error) => {
                            let _ = upload_tx.send((channel, ServerMsg::Err { id: 0, error }));
                        }
                        Progress::Complete { req, bytes } => {
                            let store = daemon.store().clone();
                            let tx = upload_tx.clone();
                            let (daemon, principal) = (daemon.clone(), conn.principal.clone());
                            tokio::spawn(async move {
                                // M5: non-owner uploads count against the daily quota and
                                // taint the thread they are for.
                                if !principal.is_owner() {
                                    let limit = daemon.upload_limit().await;
                                    let over = daemon.trust().concrete().and_then(|t| {
                                        t.note_upload(&principal, bytes.len() as u64, limit).err()
                                    });
                                    if let Some(error) = over {
                                        let _ = tx.send((channel, ServerMsg::Err { id: 0, error }));
                                        return;
                                    }
                                    if let Some(t) = req.thread_id {
                                        daemon.member_input(&principal, t);
                                    }
                                    if let Some(trust) = daemon.trust().concrete() {
                                        trust.audit(
                                            &principal,
                                            tandem_proto::AuditAction::Uploaded,
                                            req.thread_id,
                                            None,
                                            Some(format!("{} bytes", bytes.len())),
                                        );
                                    }
                                }
                                let msg = match store.blob_put(bytes).await {
                                    Ok(blob) => match verify(&req, &blob) {
                                        Ok(()) => ServerMsg::Ok {
                                            id: 0,
                                            result: tandem_proto::RpcOk::Blob { blob },
                                        },
                                        Err(error) => ServerMsg::Err { id: 0, error },
                                    },
                                    Err(e) => ServerMsg::Err {
                                        id: 0,
                                        error: RpcError::new(ErrorCode::Internal, e.to_string()),
                                    },
                                };
                                let _ = tx.send((channel, msg));
                            });
                        }
                    }
                }
                Inbound::ChannelClosed { channel } => {
                    // Detach: the client closed its view; the PTY keeps running.
                    if views.remove(&channel).is_none() {
                        uploads.closed(channel);
                    }
                }
                Inbound::Goaway(_) => return "client sent goaway".into(),
                Inbound::Closed(reason) => return reason,
            }
        }
        while in_flight < MAX_IN_FLIGHT
            && let Some((msg, arrived)) = deferred.pop_front()
        {
            link.consumed_on(arrived.channel, arrived.len);
            match on_payload(
                daemon,
                conn,
                link,
                &reply_tx,
                &mut welcomed,
                msg,
                arrived.class,
            ) {
                Ok(spawned) => in_flight += usize::from(spawned),
                Err(reason) => return reason,
            }
        }
    }
}

/// Where a client payload came in: its channel (for credit), class (for routing the reply)
/// and size.
#[derive(Debug, Clone, Copy)]
struct Arrived {
    channel: u32,
    class: ChannelClass,
    len: usize,
}

/// A reply and the class of the channel its call arrived on.
#[derive(Debug)]
struct Reply {
    msg: ServerMsg,
    call_class: ChannelClass,
}

/// Queues a reply on the channel `channels::reply_class` picks: the call's channel, or 0 for a
/// secret result whatever the call's channel.
fn send_reply<T: Stream>(link: &mut Link<T>, reply: Reply) -> Result<(), tandem_mux::MuxError> {
    let class = channels::reply_class(reply.call_class, &reply.msg);
    let compress = link.compressing()
        && class.compressible()
        && !crate::projection::keep_out_of_compression(&reply.msg);
    link.send_class(class, encode(&reply.msg), compress)
}

/// Handles one client message that arrived on a channel of class `arrived`. `Ok(true)` when it
/// dispatched a call whose reply will arrive on `replies`.
fn on_payload<T: Stream>(
    daemon: &Daemon,
    conn: &Arc<ConnShared>,
    link: &mut Link<T>,
    replies: &mpsc::UnboundedSender<Reply>,
    welcomed: &mut bool,
    msg: ClientMsg,
    arrived: ChannelClass,
) -> Result<bool, String> {
    match msg {
        ClientMsg::Hello(hello) => {
            if *welcomed {
                return Err("second hello".into());
            }
            if arrived != ChannelClass::Secret {
                return Err("hello off channel 0".into());
            }
            let reply = welcome(daemon, conn, &hello);
            if let ServerMsg::Welcome(w) = &reply {
                let has = |c: &str| w.caps.iter().any(|x| x == c);
                let (plan, zstd) = (has(caps::CHANNELS), has(caps::ZSTD));
                if zstd {
                    // Before the Welcome leaves: the client compresses only after reading it.
                    link.allow_compressed_input();
                }
                link.send(encode(&reply)).map_err(|e| e.to_string())?;
                if plan {
                    link.start_plan(zstd).map_err(|e| e.to_string())?;
                }
                *welcomed = true;
                for cursor in hello.resume {
                    daemon.resume(conn, cursor.thread_id, cursor.from_seq);
                }
                Ok(false)
            } else {
                let _ = link.mux.goaway(encode(&reply));
                Err("incompatible client".into())
            }
        }
        ClientMsg::Call { id, op_id, rpc } => {
            if !*welcomed {
                let error = RpcError::new(ErrorCode::Unavailable, "send hello first");
                link.send(encode(&ServerMsg::Err { id, error }))
                    .map_err(|e| e.to_string())?;
                return Ok(false);
            }
            if !channels::call_allowed_on(arrived, &rpc) {
                // Its bytes already went through the compression context: refuse, unprocessed,
                // on the channel it came on.
                let error = RpcError::new(
                    ErrorCode::InvalidArgument,
                    "this call carries a secret and must be sent on channel 0",
                );
                let msg = ServerMsg::Err { id, error };
                send_reply(
                    link,
                    Reply {
                        msg,
                        call_class: arrived,
                    },
                )
                .map_err(|e| e.to_string())?;
                return Ok(false);
            }
            let thread = rpc.thread_id();
            let fut = daemon.dispatch(conn, op_id, rpc);
            let replies = replies.clone();
            let (daemon, conn) = (daemon.clone(), conn.clone());
            tokio::spawn(async move {
                let msg = match fut.await.and_then(|r| reply_for(&daemon, &conn, thread, r)) {
                    Ok(result) => ServerMsg::Ok { id, result },
                    Err(error) => ServerMsg::Err { id, error },
                };
                let _ = replies.send(Reply {
                    msg,
                    call_class: arrived,
                });
            });
            Ok(true)
        }
    }
}

/// Projection hook for RPC results (M5 §7 hook 3, owner: trust track). Owners get `result`
/// unchanged; for everyone else the trust track picks the scope of `thread` (worktree, home) and
/// projects. The base body uses the daemon scope, which fails closed for non-owners
/// (`Forbidden`); `authorize` admits no non-owner before the trust track lands.
fn reply_for(
    daemon: &Daemon,
    conn: &ConnShared,
    thread: Option<tandem_proto::ThreadId>,
    result: tandem_proto::RpcOk,
) -> Result<tandem_proto::RpcOk, RpcError> {
    if conn.principal.is_owner() {
        return Ok(result);
    }
    let scope = daemon
        .trust()
        .concrete()
        .map_or_else(crate::projection::ProjectionScope::daemon, |t| {
            t.scope(thread)
        });
    crate::projection::project_reply(&conn.principal, &scope, result)
        .ok_or_else(|| RpcError::new(ErrorCode::Forbidden, "not visible to this principal"))
}

fn welcome(daemon: &Daemon, conn: &ConnShared, hello: &Hello) -> ServerMsg {
    if hello.proto_min > PROTO_VERSION || hello.proto_max < PROTO_VERSION {
        return ServerMsg::Goaway(Goaway {
            reason: GoawayReason::UpgradeRequired,
            min_client: Some(env!("CARGO_PKG_VERSION").into()),
            message: Some(format!(
                "This app and the tandem daemon on this machine are different versions (protocol {PROTO_VERSION} vs {}..={}). Update the older one, then reconnect.",
                hello.proto_min, hello.proto_max
            )),
        });
    }
    let config = daemon.config();
    let roles = if conn.principal.is_owner() {
        vec![RoleGrant {
            thread_id: None,
            role: Role::Owner,
        }]
    } else if conn.principal.kind == tandem_proto::PrincipalKind::Pending {
        // Pending: only `pairing.claim` / `invite.knock` until enrolled.
        Vec::new()
    } else {
        daemon
            .trust()
            .concrete()
            .map(|t| t.roles(conn.principal.id))
            .unwrap_or_default()
    };
    let _ = conn.device.set(hello.device.clone());
    // Knocks that arrived while no owner was connected (sent after the Welcome: the loop
    // drains the direct queue only after this reply went out).
    if conn.principal.is_owner()
        && let Some(t) = daemon.trust().concrete()
    {
        for k in t.pending_knocks() {
            conn.push_direct(ServerMsg::Knock(k));
        }
    }
    ServerMsg::Welcome(Welcome {
        proto: PROTO_VERSION,
        daemon_version: env!("CARGO_PKG_VERSION").into(),
        daemon_id: config.daemon_id.clone(),
        caps: welcome_caps(conn, hello),
        principal: conn.principal.clone(),
        roles,
        routes: crate::direct::routes(daemon),
    })
}

/// The caps this connection runs with: the intersection of the client's and the daemon's
/// (`link::negotiate`), listed in `Welcome` so both ends apply the same set. A `Pending`
/// principal (an unenrolled device mid-pairing or knocking) keeps its whole connection on
/// channel 0 (M5 §1.1), so it gets none of the L2 caps.
fn welcome_caps(conn: &ConnShared, hello: &Hello) -> Vec<String> {
    if conn.principal.kind == PrincipalKind::Pending {
        return Vec::new();
    }
    crate::link::negotiate(&hello.caps)
}

/// Writes a view's held input to its PTY in order, returning each message's credit once the
/// PTY took it. Stops at the first message the PTY's queue has no room for.
fn flush_input<T: Stream>(
    daemon: &Daemon,
    link: &mut Link<T>,
    channel: u32,
    view: &mut ActiveView,
) {
    while let Some(payload) = view.input.front() {
        let len = payload.len();
        if pty_input(daemon, &view.viewer, payload) == Input::Full {
            return;
        }
        view.input.pop_front();
        link.consumed_on(channel, len);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Input {
    /// Written, or nothing to write (a bad message, an exited PTY): the credit returns.
    Done,
    /// The PTY's input queue is full; try again later.
    Full,
}

/// Input bytes a client sent on a PTY channel.
fn pty_input(daemon: &Daemon, viewer: &Viewer, payload: &[u8]) -> Input {
    let Some(pty) = daemon.terminals() else {
        return Input::Done;
    };
    match pty_wire::decode(payload) {
        Ok(pty_wire::PtyMessage::Output(data)) if !data.is_empty() => {
            match pty.write(viewer.pty_id(), data) {
                Ok(()) => Input::Done,
                Err(crate::pty::PtyError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    Input::Full
                }
                Err(e) => {
                    tracing::debug!(error = %e, "pty input dropped");
                    Input::Done
                }
            }
        }
        Ok(_) => Input::Done,
        Err(e) => {
            tracing::debug!(error = %e, "bad pty channel message");
            Input::Done
        }
    }
}

/// Opens channels for new views and moves PTY output into the mux while each channel has
/// room (SPEC §8 byte-windowed flow control). The channel's credit is the client's render
/// window; the bytes the mux may queue beyond it are capped at [`PTY_HIGH_WATER`], so a viewer
/// that falls behind overflows its own queue and resyncs from a snapshot.
fn pump_ptys<T: Stream>(
    conn: &ConnShared,
    link: &mut Link<T>,
    views: &mut HashMap<u32, ActiveView>,
) -> Result<(), String> {
    // Most connections never open a terminal: no lock and no scan on their loop iterations.
    let pending: Vec<PendingView> = if conn
        .pty_pending
        .swap(false, std::sync::atomic::Ordering::AcqRel)
    {
        std::mem::take(
            &mut *conn
                .pty_views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    } else {
        Vec::new()
    };
    if pending.is_empty() && views.is_empty() {
        return Ok(());
    }
    // PTY channels are class Pty: compressible when zstd was agreed.
    let z = link.compressing();
    for p in pending {
        let options = ChannelOptions {
            priority: Priority::Pty,
            secret: false,
            initial_window: INITIAL_WINDOW,
        };
        let label = Bytes::from(p.channel_id.to_string());
        let channel = link.mux.open(options, label).map_err(|e| e.to_string())?;
        if let Some(s) = p.snapshot {
            let msg = pty_wire::snapshot(s.cols, s.rows, &s.vt);
            link.mux
                .send(channel, msg.into(), z)
                .map_err(|e| e.to_string())?;
        }
        views.insert(
            channel,
            ActiveView {
                viewer: p.viewer,
                input: VecDeque::new(),
            },
        );
    }
    let mut ended = Vec::new();
    for (&channel, view) in views.iter_mut() {
        if link.mux.queued_bytes(channel).unwrap_or(0) >= PTY_HIGH_WATER {
            continue;
        }
        if view.viewer.take_lag() {
            let s = view.viewer.resync();
            let msg = pty_wire::snapshot(s.cols, s.rows, &s.vt);
            link.mux
                .send(channel, msg.into(), z)
                .map_err(|e| e.to_string())?;
        }
        let mut buf: Vec<u8> = Vec::new();
        let mut done = false;
        while link.mux.queued_bytes(channel).unwrap_or(0) + buf.len() < PTY_HIGH_WATER {
            match view.viewer.try_next() {
                Ok(ViewerMsg::Output(d)) => {
                    if buf.is_empty() {
                        buf.push(pty_wire::OUTPUT);
                    }
                    buf.extend_from_slice(&d);
                    if buf.len() >= PTY_COALESCE {
                        link.mux
                            .send(channel, std::mem::take(&mut buf).into(), z)
                            .map_err(|e| e.to_string())?;
                    }
                }
                Ok(ViewerMsg::Resize { cols, rows }) => {
                    if !buf.is_empty() {
                        link.mux
                            .send(channel, std::mem::take(&mut buf).into(), z)
                            .map_err(|e| e.to_string())?;
                    }
                    link.mux
                        .send(channel, pty_wire::resize(cols, rows).into(), z)
                        .map_err(|e| e.to_string())?;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        if !buf.is_empty() {
            link.mux
                .send(channel, buf.into(), z)
                .map_err(|e| e.to_string())?;
        }
        if done {
            if view.viewer.take_lag() {
                // Output was skipped at the very end: the final screen replaces it.
                let s = view.viewer.resync();
                let msg = pty_wire::snapshot(s.cols, s.rows, &s.vt);
                link.mux
                    .send(channel, msg.into(), z)
                    .map_err(|e| e.to_string())?;
            }
            let status = view.viewer.exit().unwrap_or(tandem_proto::PtyExitStatus {
                code: None,
                signal: None,
            });
            link.mux
                .send(channel, pty_wire::exit(status).into(), z)
                .map_err(|e| e.to_string())?;
            let _ = link.mux.close(channel);
            ended.push(channel);
        }
    }
    for c in ended {
        views.remove(&c);
    }
    Ok(())
}

/// Pops frames round-robin from the connection's outboxes into the mux until the mux holds
/// [`MUX_HIGH_WATER`] or the outboxes are empty.
fn drain_outboxes<T: Stream>(
    daemon: &Daemon,
    conn: &Arc<ConnShared>,
    link: &mut Link<T>,
    rr: &mut usize,
) {
    let outboxes = conn.outboxes();
    if outboxes.is_empty() {
        return;
    }
    let shell = conn
        .shell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(shell) = &shell
        && lock(shell).take_stale()
    {
        let daemon = daemon.clone();
        let conn = conn.clone();
        tokio::spawn(async move { daemon.shell_resnapshot(&conn).await });
    }
    let mut idle = 0;
    while link.queued() < MUX_HIGH_WATER && idle < outboxes.len() {
        *rr = (*rr + 1) % outboxes.len();
        let next: Option<Bytes> = lock(&outboxes[*rr]).pop();
        match next {
            Some(bytes) => {
                idle = 0;
                if send_outbound(link, bytes).is_err() {
                    return;
                }
            }
            None => idle += 1,
        }
    }
}

/// Routes one already-encoded stream frame (thread or shell outbox) by the channel plan.
///
/// Outbox frames are encoded once and shared by every subscriber, so they arrive here as bytes.
/// Their class is Events except a shell `sign_in` change (Secret) and a `knock` (Control):
/// serde writes the `"type"` tag first, so a byte check finds the candidates and only those are
/// decoded to confirm. With zstd on, the projection's secret detector runs over the encoded
/// JSON (`projection::keep_out_of_compression_encoded`, no decode) to keep a flagged frame out
/// of the streaming context (M5 §1.1); `docs/perf/integration-perf.md` ("M5 integration fixes")
/// records what it costs.
fn send_outbound<T: Stream>(link: &mut Link<T>, bytes: Bytes) -> Result<(), tandem_mux::MuxError> {
    if !link.plan() {
        return link.send(bytes);
    }
    let special = maybe_not_events(&bytes);
    let msg: Option<ServerMsg> = if special {
        codec::decode(&bytes).ok()
    } else {
        None
    };
    let class = match &msg {
        Some(m) => channels::server_class(m),
        // Undecodable (cannot happen for daemon-encoded frames): fail safe on channel 0.
        None if special => ChannelClass::Secret,
        None => ChannelClass::Events,
    };
    // The secret check runs on the encoded bytes: no decode per subscriber for owners either.
    let compress =
        link.compressing() && !crate::projection::keep_out_of_compression_encoded(&bytes);
    link.send_class(class, bytes, compress)
}

/// Whether an encoded `ServerMsg` might not be class Events: a knock, or something holding a
/// `sign_in` shell change. False positives only cost a decode.
fn maybe_not_events(bytes: &[u8]) -> bool {
    const KNOCK: &[u8] = br#"{"type":"knock""#;
    const SIGN_IN: &[u8] = br#""type":"sign_in""#;
    let body = bytes.get(1..).unwrap_or_default();
    body.starts_with(KNOCK)
        || (body.starts_with(br#"{"type":"shell""#)
            && body.windows(SIGN_IN.len()).any(|w| w == SIGN_IN))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A connection with no terminal never touches `pty_views`: the loop runs `pump_ptys` on
    /// every iteration, and it used to lock the mutex and scan each time.
    #[tokio::test]
    async fn idle_connections_skip_the_pty_views_lock() {
        let (a, _b) = tokio::io::duplex(1 << 16);
        let mut link = Link::new(a, tandem_mux::Side::Daemon).unwrap();
        let conn = Arc::new(ConnShared {
            id: 0,
            principal: tandem_proto::Principal {
                id: tandem_proto::PrincipalId::new(),
                kind: tandem_proto::PrincipalKind::Owner,
                name: "owner".into(),
            },
            peer: tandem_wire::PeerInfo::Memory,
            wake: Arc::default(),
            threads: Mutex::default(),
            shell: Mutex::default(),
            pty_views: Mutex::default(),
            pty_pending: std::sync::atomic::AtomicBool::new(false),
            direct: Mutex::default(),
            device: std::sync::OnceLock::new(),
        });
        let held = conn.pty_views.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let c = conn.clone();
        std::thread::spawn(move || {
            let mut views = HashMap::new();
            for _ in 0..1000 {
                pump_ptys(&c, &mut link, &mut views).unwrap();
            }
            let _ = tx.send(());
        });
        let done = rx.recv_timeout(Duration::from_secs(10));
        drop(held);
        assert!(done.is_ok(), "pump_ptys waited on the pty_views lock");
    }
}
