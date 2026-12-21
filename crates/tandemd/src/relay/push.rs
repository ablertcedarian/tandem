//! Content-free push (SPEC §10.7, `docs/M5-INTERFACES.md` §3.5): devices register their
//! APNs/FCM token with the daemon over their end-to-end session (`push.register`); the daemon
//! watches thread status transitions on the shell hub and asks the relay to send a fixed alert
//! per phase. A notification carries the phase and an opaque id, nothing else: the app resolves
//! the id over the end-to-end session (`push.resolve`), which answers only the device the
//! notification was sent to.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use data_encoding::BASE64URL_NOPAD;
use parking_lot::Mutex;
use tandem_proto::relay::{DaemonCtl, PushError, PushPriority, PushRequest};
use tandem_proto::{
    DeviceId, ErrorCode, PrincipalKind, PushEnvironment, PushPhase, PushPlatform, RpcError, RpcOk,
    ThreadId, ThreadStatus,
};
use tandem_store::push::{PushOp, PushTokenRow};
use tandem_store::{CommitBatch, ProjectionOp};
use tokio::sync::mpsc;

use crate::daemon::{ConnShared, Daemon};

/// Upper bounds on what a device may register (APNs tokens are 64 hex chars, FCM ~ 160).
const MAX_TOKEN: usize = 4096;
const MAX_APP_ID: usize = 256;
/// Opaque ids remembered for `push.resolve` (newest kept).
const MAX_OPAQUE: usize = 4096;
/// How long a tap can still be resolved.
const OPAQUE_TTL_MS: u64 = 7 * 86_400_000;

/// One notification sent, for `push.resolve`.
#[derive(Debug, Clone)]
struct Sent {
    opaque: String,
    device_id: DeviceId,
    thread_id: ThreadId,
    phase: PushPhase,
    at_ms: u64,
}

/// What a test (or `relay.status` debugging) can see of the last notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushRecord {
    pub device_id: DeviceId,
    pub thread_id: ThreadId,
    pub phase: PushPhase,
}

/// The daemon's push state: tokens (persisted in `0008_push.sql`), per-thread last status,
/// sent notifications.
pub struct Push {
    daemon_id: String,
    tokens: Mutex<HashMap<DeviceId, PushTokenRow>>,
    last: Mutex<HashMap<ThreadId, ThreadStatus>>,
    collapse: Mutex<HashMap<ThreadId, String>>,
    sent: Mutex<VecDeque<Sent>>,
    /// Request id → device, to forget a token the relay reports `unregistered`.
    inflight: Mutex<HashMap<u64, DeviceId>>,
    next_id: AtomicU64,
}

impl std::fmt::Debug for Push {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Push")
            .field("tokens", &self.tokens.lock().len())
            .finish_non_exhaustive()
    }
}

fn registry() -> &'static Mutex<HashMap<String, Arc<Push>>> {
    static ALL: std::sync::OnceLock<Mutex<HashMap<String, Arc<Push>>>> = std::sync::OnceLock::new();
    ALL.get_or_init(Default::default)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn random_id() -> String {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&super::link::random_u64().to_le_bytes());
    b[8..].copy_from_slice(&super::link::random_u64().to_le_bytes());
    BASE64URL_NOPAD.encode(&b)
}

/// The daemon's push state, loaded from the store on first use.
pub fn of(daemon: &Daemon) -> Arc<Push> {
    let id = daemon.config().daemon_id.clone();
    if let Some(p) = registry().lock().get(&id) {
        return p.clone();
    }
    let rows = daemon.store().push_tokens_blocking().unwrap_or_else(|e| {
        tracing::warn!(error = %e, "push: could not read registered tokens");
        Vec::new()
    });
    let p = Arc::new(Push {
        daemon_id: id.clone(),
        tokens: Mutex::new(rows.into_iter().map(|r| (r.device_id, r)).collect()),
        last: Mutex::default(),
        collapse: Mutex::default(),
        sent: Mutex::default(),
        inflight: Mutex::default(),
        next_id: AtomicU64::new(1),
    });
    registry().lock().entry(id).or_insert(p).clone()
}

/// The platform a device registered for, for `DeviceRecord.push` (`None` without a token or
/// before the daemon loaded its push state).
pub fn platform_of(daemon_id: &str, device_id: DeviceId) -> Option<PushPlatform> {
    let p = registry().lock().get(daemon_id).cloned()?;
    p.tokens.lock().get(&device_id).map(|t| t.platform)
}

/// `device.revoke` (and anything else that ends a device): its token is forgotten.
pub fn forget_device(daemon: &Daemon, device_id: DeviceId) {
    of(daemon).forget(daemon, device_id);
}

/// Starts the trigger: thread status transitions from the shell hub, in publish order.
pub fn start(daemon: &Daemon) {
    let push = of(daemon);
    let (tx, mut rx) = mpsc::unbounded_channel::<(ThreadId, ThreadStatus)>();
    daemon
        .shell_hub()
        .observe_status(Arc::new(move |thread, status| {
            let _ = tx.send((thread, status));
        }));
    let daemon = daemon.clone();
    tokio::spawn(async move {
        while let Some((thread, status)) = rx.recv().await {
            if let Some(phase) = push.transition(thread, status) {
                push.notify(&daemon, thread, phase);
            }
        }
    });
}

/// The calling device, when it is an enrolled device on the relay (`PskRef::Device`).
fn device_of(conn: &ConnShared) -> Result<DeviceId, RpcError> {
    match &conn.peer {
        tandem_wire::PeerInfo::Noise {
            psk: tandem_wire::PskRef::Device(id),
            ..
        } => id
            .parse()
            .map_err(|_| RpcError::new(ErrorCode::InvalidArgument, "bad device id")),
        _ => Err(RpcError::new(
            ErrorCode::InvalidArgument,
            "push is for enrolled devices connected through the relay",
        )),
    }
}

pub(crate) async fn register(
    daemon: &Daemon,
    conn: &ConnShared,
    platform: PushPlatform,
    token: String,
    environment: PushEnvironment,
    app_id: String,
) -> Result<RpcOk, RpcError> {
    let device_id = device_of(conn)?;
    let bad = |m: &str| RpcError::new(ErrorCode::InvalidArgument, m);
    if token.is_empty() || token.len() > MAX_TOKEN || token.chars().any(char::is_control) {
        return Err(bad("push token is empty, too long or not printable"));
    }
    if app_id.is_empty() || app_id.len() > MAX_APP_ID || app_id.chars().any(char::is_control) {
        return Err(bad("app id is empty, too long or not printable"));
    }
    let row = PushTokenRow {
        device_id,
        platform,
        token,
        environment,
        app_id,
        registered_ms: now_ms(),
    };
    commit(daemon, PushOp::Upsert(row.clone())).await?;
    of(daemon).tokens.lock().insert(device_id, row);
    Ok(RpcOk::Ack { seq: None })
}

pub(crate) async fn unregister(daemon: &Daemon, conn: &ConnShared) -> Result<RpcOk, RpcError> {
    let device_id = device_of(conn)?;
    commit(daemon, PushOp::Forget { device_id }).await?;
    of(daemon).tokens.lock().remove(&device_id);
    Ok(RpcOk::Ack { seq: None })
}

/// A tap: the opaque id back to its thread, for the device it was sent to only (an id seen by
/// anyone else, the relay included, resolves to nothing).
pub(crate) fn resolve(daemon: &Daemon, conn: &ConnShared, opaque: &str) -> Result<RpcOk, RpcError> {
    let device_id = device_of(conn)?;
    let now = now_ms();
    let push = of(daemon);
    let sent = push.sent.lock();
    sent.iter()
        .rev()
        .find(|s| s.opaque == opaque && s.device_id == device_id && now < s.at_ms + OPAQUE_TTL_MS)
        .map(|s| RpcOk::PushTarget {
            thread_id: s.thread_id,
            phase: s.phase,
        })
        .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no such notification"))
}

/// The relay's verdict on a push: a dead token is forgotten.
pub(crate) fn on_result(daemon: &Daemon, id: u64, ok: bool, error: Option<PushError>) {
    let push = of(daemon);
    let device = push.inflight.lock().remove(&id);
    if !ok {
        tracing::info!(?error, "push not delivered");
    }
    if let (Some(device_id), Some(PushError::Unregistered)) = (device, error) {
        push.forget(daemon, device_id);
    }
}

async fn commit(daemon: &Daemon, op: PushOp) -> Result<(), RpcError> {
    let rx = daemon.store().commit(CommitBatch {
        projection_ops: vec![ProjectionOp::Push(op)],
        ..CommitBatch::default()
    });
    match rx.await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(RpcError::new(ErrorCode::Internal, e.to_string())),
        Err(_) => Err(RpcError::new(
            ErrorCode::Unavailable,
            "store is shutting down",
        )),
    }
}

impl Push {
    fn forget(&self, daemon: &Daemon, device_id: DeviceId) {
        if self.tokens.lock().remove(&device_id).is_some() {
            drop(daemon.store().commit(CommitBatch {
                projection_ops: vec![ProjectionOp::Push(PushOp::Forget { device_id })],
                ..CommitBatch::default()
            }));
        }
    }

    /// The phase to announce for a status change, if any: entering a wait for the user, or a
    /// turn that was in flight ending (done or failed).
    fn transition(&self, thread: ThreadId, status: ThreadStatus) -> Option<PushPhase> {
        let prev = self.last.lock().insert(thread, status);
        if prev == Some(status) {
            return None;
        }
        let was_busy = prev.is_some_and(crate::hub::is_busy);
        match status {
            ThreadStatus::WaitingForApproval => Some(PushPhase::WaitingForApproval),
            ThreadStatus::WaitingForInput => Some(PushPhase::WaitingForInput),
            ThreadStatus::Idle if was_busy => Some(PushPhase::Completed),
            ThreadStatus::Error | ThreadStatus::Interrupted if was_busy => Some(PushPhase::Failed),
            _ => None,
        }
    }

    /// Sends `phase` for `thread` to every registered device whose principal can see the
    /// thread and that is not connected and watching it right now.
    fn notify(&self, daemon: &Daemon, thread: ThreadId, phase: PushPhase) {
        let tokens: Vec<PushTokenRow> = self.tokens.lock().values().cloned().collect();
        if tokens.is_empty() {
            return;
        }
        // No relay (direct connections only, M5-INTERFACES §15.5): no remote push. Tokens stay
        // registered for when a relay is configured; clients notify locally meanwhile.
        let Some(link) = super::link_of(daemon) else {
            return;
        };
        let trust = daemon.trust();
        let acl = trust.acl(thread);
        let collapse_id = self
            .collapse
            .lock()
            .entry(thread)
            .or_insert_with(random_id)
            .clone();
        for t in tokens {
            let Some(principal) = trust
                .concrete()
                .and_then(|c| c.device_principal(t.device_id))
            else {
                continue;
            };
            let sees = match principal.kind {
                PrincipalKind::Owner | PrincipalKind::OwnerDevice => true,
                PrincipalKind::Member | PrincipalKind::Guest => acl
                    .as_ref()
                    .is_some_and(|a| a.roles.contains_key(&principal.id)),
                _ => false,
            };
            if !sees || watching(daemon, principal.id, t.device_id, thread) {
                continue;
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let opaque = random_id();
            let req = PushRequest {
                id,
                platform: t.platform,
                token: t.token.clone(),
                environment: t.environment,
                app_id: t.app_id.clone(),
                phase,
                opaque: opaque.clone(),
                collapse_id: collapse_id.clone(),
                priority: match phase {
                    PushPhase::WaitingForApproval | PushPhase::WaitingForInput => {
                        PushPriority::High
                    }
                    _ => PushPriority::Normal,
                },
            };
            if !link.send_ctl(&DaemonCtl::Push(req)) {
                tracing::debug!("push: relay link not online, notification dropped");
                continue;
            }
            self.inflight.lock().insert(id, t.device_id);
            let mut sent = self.sent.lock();
            sent.push_back(Sent {
                opaque,
                device_id: t.device_id,
                thread_id: thread,
                phase,
                at_ms: now_ms(),
            });
            while sent.len() > MAX_OPAQUE {
                sent.pop_front();
            }
        }
        // Results that never came back (relay restarted) must not grow the map forever.
        let mut inflight = self.inflight.lock();
        if inflight.len() > MAX_OPAQUE {
            inflight.clear();
        }
    }

    /// The notifications sent so far (newest last), without their opaque ids.
    pub fn sent(&self) -> Vec<PushRecord> {
        self.sent
            .lock()
            .iter()
            .map(|s| PushRecord {
                device_id: s.device_id,
                thread_id: s.thread_id,
                phase: s.phase,
            })
            .collect()
    }

    pub fn daemon_id(&self) -> &str {
        &self.daemon_id
    }
}

/// Whether a connection of this device is open and subscribed to the thread.
fn watching(
    daemon: &Daemon,
    principal: tandem_proto::PrincipalId,
    device_id: DeviceId,
    thread: ThreadId,
) -> bool {
    let id = device_id.to_string();
    daemon.conns_of(principal).iter().any(|c| {
        matches!(&c.peer, tandem_wire::PeerInfo::Noise { psk: tandem_wire::PskRef::Device(d), .. } if *d == id)
            && c
                .threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&thread)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push() -> Push {
        Push {
            daemon_id: "d".into(),
            tokens: Mutex::default(),
            last: Mutex::default(),
            collapse: Mutex::default(),
            sent: Mutex::default(),
            inflight: Mutex::default(),
            next_id: AtomicU64::new(1),
        }
    }

    #[test]
    fn transitions_announce_waits_and_turn_ends_once() {
        let p = push();
        let t = ThreadId::new();
        use ThreadStatus as S;
        assert_eq!(p.transition(t, S::Idle), None, "a thread loading idle");
        assert_eq!(p.transition(t, S::Running), None);
        assert_eq!(
            p.transition(t, S::WaitingForApproval),
            Some(PushPhase::WaitingForApproval)
        );
        assert_eq!(p.transition(t, S::WaitingForApproval), None, "repeat");
        assert_eq!(p.transition(t, S::Running), None);
        assert_eq!(
            p.transition(t, S::WaitingForInput),
            Some(PushPhase::WaitingForInput)
        );
        assert_eq!(p.transition(t, S::Running), None);
        assert_eq!(p.transition(t, S::Idle), Some(PushPhase::Completed));
        assert_eq!(p.transition(t, S::Idle), None);
        assert_eq!(p.transition(t, S::Running), None);
        assert_eq!(p.transition(t, S::Error), Some(PushPhase::Failed));
        assert_eq!(p.transition(t, S::Error), None);
    }
}
