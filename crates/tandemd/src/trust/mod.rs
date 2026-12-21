//! Pairing, devices, invites and knocks, members and roles, per-axis caps, taint, quotas,
//! presence and audit (SPEC §10.2-10.5). Owner: M5 trust track (`docs/M5-INTERFACES.md` §5-7).
//!
//! What other tracks call is the [`TrustDirectory`] trait: the relay connector asks it for the
//! psk named by a relay OPEN before running the Noise responder, `resolve_principal` asks it who
//! a finished handshake is, and the daemon's dispatch asks it for a thread's [`SessionAcl`].
//! [`Trust`] is the real directory (`serve` installs it with `Daemon::set_trust`); its records
//! live in memory and are written through to the store (`0007_trust.sql`). Pairings, knocks and
//! presence are memory-only: they last minutes and are bound to live connections.

pub mod cap;
mod handlers;
pub mod names;
mod presence;
pub mod proof;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tandem_proto::relay::key_fingerprint;
use tandem_proto::{
    AuditAction, Author, DeviceId, DeviceInfo, DeviceRecord, EnrollState, ErrorCode, InviteId,
    MemberId, MemberInfo, MemberUsage, OpId, PairingId, Principal, PrincipalId, PrincipalKind,
    Quota, Role, RoleGrant, RpcError, RpcOk, ShareSettings, ThreadId, TurnCap,
};
use tandem_store::{
    AuditRow, CommitBatch, DeviceRow, PrincipalRow, ProjectionOp, Store, TrustInviteRow,
    TrustMemberRow, TrustOp,
};
use tandem_wire::PskRef;

use crate::auth::SessionAcl;
use crate::projection::{KnownSecrets, ProjectionScope};
use crate::relay::DaemonIdentity;

pub use handlers::handle;

pub trait TrustDirectory: Send + Sync {
    /// The 32-byte psk for a relay OPEN's grant claims (already `derive_psk`'d), or `None` to
    /// refuse before the handshake: unknown, revoked, expired or used-up record.
    fn psk_for(&self, psk: &PskRef) -> Option<[u8; 32]>;

    /// Who a completed handshake is. `Device`: the enrolled principal if `remote_static` is the
    /// enrolled key, else `None`. `Pairing`/`Invite`: a fresh `PrincipalKind::Pending`
    /// principal bound to that record and this static key (the record's use is consumed here,
    /// so callers resolve a peer only after [`proof::first_message`]: `Daemon::serve` does).
    fn principal_for_noise(
        &self,
        remote_static: &[u8; 32],
        psk: &PskRef,
        handshake_hash: &[u8],
        route: &str,
    ) -> Option<Principal>;

    /// The thread's roles and share switches for [`crate::auth::authorize`]; `None` = owner
    /// only.
    fn acl(&self, thread_id: ThreadId) -> Option<SessionAcl>;

    /// The cap a turn started by `principal` on `thread_id` runs under; `None` for the owner.
    fn turn_cap(&self, principal: PrincipalId, thread_id: ThreadId) -> Option<TurnCap>;

    /// When an enrolled device's enrollment ends, for `relay.grant`'s
    /// `exp = min(now + 90 days, enrollment expiry)` (M5 §3.2, `device_grant_exp`):
    /// `Some(None)` = live, no expiry (owner and member devices); `Some(Some(ms))` = live until
    /// `ms` (a guest key expires with its invite); `None` = unknown, revoked or expired, and
    /// `relay.grant` refuses. Added by the relay track (additive; M5 §12): the default issues no
    /// relay grants, so a directory must opt in.
    fn device_expiry(&self, device_id: &str) -> Option<Option<u64>> {
        let _ = device_id;
        None
    }

    /// Whether `principal` is one of the owner's own enrolled devices (a paired phone): it
    /// acts as the owner.
    fn is_owner_device(&self, principal: PrincipalId) -> bool {
        let _ = principal;
        false
    }

    // ---- M5 trust (additive)
    /// The real directory behind the trait (`None` for [`NoTrust`]): the daemon reaches the
    /// trust RPCs, list filters, quotas and audit through it.
    fn concrete(&self) -> Option<&Trust> {
        None
    }
}

/// The daemon's directory slot, shared by the dispatcher and the thread actors.
pub type TrustSlot = Arc<parking_lot::RwLock<Arc<dyn TrustDirectory>>>;

/// The stand-in until the trust track lands: no Noise peer is known, every thread is owner-only.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTrust;

impl TrustDirectory for NoTrust {
    fn psk_for(&self, _psk: &PskRef) -> Option<[u8; 32]> {
        None
    }
    fn principal_for_noise(
        &self,
        _remote_static: &[u8; 32],
        _psk: &PskRef,
        _handshake_hash: &[u8],
        _route: &str,
    ) -> Option<Principal> {
        None
    }
    fn acl(&self, _thread_id: ThreadId) -> Option<SessionAcl> {
        None
    }
    fn turn_cap(&self, _principal: PrincipalId, _thread_id: ThreadId) -> Option<TurnCap> {
        None
    }
}

/// Pairing links live this long (SPEC §10.2).
pub const PAIRING_TTL: Duration = Duration::from_secs(600);
/// Invite defaults (SPEC §10.2): 1 use, 24 h.
pub const INVITE_DEFAULT_TTL_SECS: u32 = 24 * 3600;
pub const INVITE_MAX_TTL_SECS: u32 = 30 * 24 * 3600;
pub const INVITE_MAX_USES: u32 = 100;
/// How stale the usage cache may get before a quota check refreshes it.
const USAGE_TTL: Duration = Duration::from_secs(5);
/// `forbidden` audit rows per principal per minute (a client looping on a refused call must
/// not fill the log).
const FORBIDDEN_PER_MINUTE: u32 = 10;

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// 32 random bytes from the OS.
pub(crate) fn random32() -> Result<[u8; 32], RpcError> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| RpcError::new(ErrorCode::Internal, format!("no randomness: {e}")))?;
    Ok(b)
}

pub(crate) fn sha256(b: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(b).into()
}

fn err(code: ErrorCode, m: impl Into<String>) -> RpcError {
    RpcError::new(code, m)
}

/// Where a pairing stands. Single use: the first handshake moves it out of `Offered`, so the
/// link's secret cannot complete a second handshake (a replayed or shoulder-surfed QR).
#[derive(Debug, Clone)]
enum PairingState {
    Offered,
    Connected {
        principal: PrincipalId,
        remote_static: [u8; 32],
        handshake_hash: Vec<u8>,
    },
    Claimed {
        principal: PrincipalId,
        remote_static: [u8; 32],
        handshake_hash: Vec<u8>,
        device: DeviceInfo,
    },
}

#[derive(Debug, Clone)]
struct Pairing {
    psk: [u8; 32],
    expires_ms: u64,
    name_hint: Option<String>,
    state: PairingState,
}

/// What a pending (psk-proven, not enrolled) principal holds.
#[derive(Debug, Clone)]
enum PendingVia {
    Pairing(PairingId),
    Invite(InviteId),
}

#[derive(Debug, Clone)]
struct PendingRec {
    via: PendingVia,
    remote_static: [u8; 32],
}

/// A knock waiting for the owner (`invite.admit`).
#[derive(Debug, Clone)]
struct KnockRec {
    invite_id: InviteId,
    name: String,
    role: Role,
    device: DeviceInfo,
    remote_static: [u8; 32],
    at_ms: u64,
}

#[derive(Debug, Default)]
struct State {
    principals: HashMap<PrincipalId, Principal>,
    devices: HashMap<DeviceId, DeviceRow>,
    members: HashMap<MemberId, TrustMemberRow>,
    invites: HashMap<InviteId, TrustInviteRow>,
    shares: HashMap<ThreadId, ShareSettings>,
    pairings: HashMap<PairingId, Pairing>,
    pending: HashMap<PrincipalId, PendingRec>,
    knocks: HashMap<PrincipalId, KnockRec>,
    /// Accepted non-owner turns in the last hour (on top of the store's runs, which only see
    /// turns that started).
    turns: HashMap<(PrincipalId, ThreadId), VecDeque<u64>>,
    /// Upload bytes per principal for the current UTC day.
    uploads: HashMap<PrincipalId, (u64, u64)>,
    forbidden: HashMap<PrincipalId, (u64, u32)>,
}

#[derive(Debug, Default)]
struct UsageCache {
    by: HashMap<(PrincipalId, ThreadId), MemberUsage>,
    at: Option<Instant>,
    refreshing: bool,
}

/// The daemon's trust directory (SPEC §10.2-10.5).
pub struct Trust {
    store: Store,
    identity: Option<Arc<dyn DaemonIdentity>>,
    owner: Principal,
    state: Mutex<State>,
    usage: Arc<Mutex<UsageCache>>,
    known: Mutex<KnownSecrets>,
    pub(crate) presence: presence::Presence,
    /// Answers to recent trust mutations by (principal, op_id), for re-sends after reconnect.
    ops: Mutex<VecDeque<(OpKey, Result<RpcOk, RpcError>)>>,
    /// Each loaded thread's worktree (or project root), reported by its actor: the projection
    /// scope of replies and streams.
    worktrees: Mutex<HashMap<ThreadId, PathBuf>>,
}

/// Who sent a trust mutation, and its op_id.
type OpKey = (PrincipalId, OpId);

/// Trust mutations remembered for op_id dedup.
const RECENT_OPS: usize = 256;

impl std::fmt::Debug for Trust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Trust").finish_non_exhaustive()
    }
}

impl Trust {
    /// Loads every trust row from `store` (synchronously: called while the daemon starts,
    /// before it accepts connections). `identity` signs grants and names the daemon in links;
    /// without it (in-process test daemons) no link can be minted.
    pub fn open(
        store: Store,
        identity: Option<Arc<dyn DaemonIdentity>>,
        owner: Principal,
    ) -> anyhow::Result<Self> {
        let snap = store.trust_snapshot_blocking()?;
        let mut state = State::default();
        for p in snap.principals {
            state.principals.insert(p.principal.id, p.principal);
        }
        for d in snap.devices {
            state.devices.insert(d.device_id, d);
        }
        for m in snap.members {
            state.members.insert(m.member_id, m);
        }
        for i in snap.invites {
            state.invites.insert(i.invite.info.invite_id, i);
        }
        state.shares.extend(snap.shares);
        Ok(Self {
            store,
            identity,
            owner,
            state: Mutex::new(state),
            usage: Arc::default(),
            known: Mutex::default(),
            presence: presence::Presence::default(),
            ops: Mutex::default(),
            worktrees: Mutex::default(),
        })
    }

    pub(crate) fn recent_op(&self, key: (PrincipalId, OpId)) -> Option<Result<RpcOk, RpcError>> {
        self.ops
            .lock()
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, r)| r.clone())
    }

    pub(crate) fn remember_op(&self, key: (PrincipalId, OpId), r: &Result<RpcOk, RpcError>) {
        let mut ops = self.ops.lock();
        if ops.len() == RECENT_OPS {
            ops.pop_front();
        }
        ops.push_back((key, r.clone()));
    }

    // ---- projection scopes

    /// The thread's worktree (or project root), as its actor last reported it.
    pub fn note_worktree(&self, thread: ThreadId, path: PathBuf) {
        self.worktrees.lock().insert(thread, path);
    }

    /// What projections for non-owners of `thread` may reveal (`None`: daemon-wide).
    pub fn scope(&self, thread: Option<ThreadId>) -> ProjectionScope {
        ProjectionScope {
            worktree: thread.and_then(|t| self.worktrees.lock().get(&t).cloned()),
            home: std::env::var_os("HOME").map(PathBuf::from),
            known: self.known_secrets(),
        }
    }

    /// Principals with a live membership on `thread`.
    pub fn principals_of(&self, thread: ThreadId) -> Vec<PrincipalId> {
        let s = self.state.lock();
        let mut v: Vec<_> = Self::live_members(&s)
            .filter(|m| m.thread_id == thread)
            .map(|m| m.principal_id)
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Drops `principal` from every presence list and tells the sessions.
    pub(crate) fn presence_remove(&self, daemon: &crate::daemon::Daemon, principal: PrincipalId) {
        for (thread, peers) in self.presence.remove(principal) {
            daemon.broadcast_presence(thread, peers);
        }
    }

    pub fn owner(&self) -> &Principal {
        &self.owner
    }

    /// Queues `ops` for the writer; the returned future resolves once they are durable.
    fn persist(
        &self,
        ops: Vec<ProjectionOp>,
    ) -> impl Future<Output = Result<(), RpcError>> + use<> {
        let rx = self.store.commit(CommitBatch {
            projection_ops: ops,
            ..Default::default()
        });
        async move {
            match rx.await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(err(ErrorCode::Internal, e.to_string())),
                Err(_) => Err(err(ErrorCode::Unavailable, "store is shutting down")),
            }
        }
    }

    /// Fire-and-forget write (the single writer applies it before any later commit).
    fn persist_later(&self, ops: Vec<ProjectionOp>) {
        drop(self.store.commit(CommitBatch {
            projection_ops: ops,
            ..Default::default()
        }));
    }

    // ---- audit

    /// Appends an audit row (never content or secrets: `detail` is one line the caller wrote).
    pub fn audit(
        &self,
        actor: &Principal,
        action: AuditAction,
        thread_id: Option<ThreadId>,
        target: Option<String>,
        detail: Option<String>,
    ) {
        if action == AuditAction::Forbidden {
            let minute = now_ms() / 60_000;
            let mut s = self.state.lock();
            let e = s.forbidden.entry(actor.id).or_insert((minute, 0));
            if e.0 != minute {
                *e = (minute, 0);
            }
            e.1 += 1;
            if e.1 > FORBIDDEN_PER_MINUTE {
                return;
            }
        }
        self.persist_later(vec![ProjectionOp::Trust(TrustOp::Audit(AuditRow {
            at_ms: now_ms(),
            actor: actor.author(),
            action,
            thread_id,
            target,
            detail: detail.map(|d| d.chars().take(200).collect()),
        }))]);
    }

    /// [`Trust::audit`] for an actor known only by its attribution (a turn's initiator).
    pub fn audit_author(
        &self,
        actor: tandem_proto::Author,
        action: AuditAction,
        thread_id: Option<ThreadId>,
        target: Option<String>,
        detail: Option<String>,
    ) {
        self.persist_later(vec![ProjectionOp::Trust(TrustOp::Audit(AuditRow {
            at_ms: now_ms(),
            actor,
            action,
            thread_id,
            target,
            detail: detail.map(|d| d.chars().take(200).collect()),
        }))]);
    }

    // ---- secrets the projection knows by value

    /// A value the owner stored as a secret: redacted for non-owners from now on.
    pub fn note_secret(&self, value: &str) {
        if value.len() < 8 {
            return;
        }
        let mut k = self.known.lock();
        let mut v: Vec<String> = k.0.as_ref().clone();
        if !v.iter().any(|x| x == value) {
            v.push(value.to_owned());
            *k = KnownSecrets(Arc::new(v));
            crate::projection::set_known_secrets(&k);
        }
    }

    pub fn known_secrets(&self) -> KnownSecrets {
        self.known.lock().clone()
    }

    // ---- membership queries

    fn live_members(s: &State) -> impl Iterator<Item = &TrustMemberRow> {
        s.members.values().filter(|m| m.removed_ms.is_none())
    }

    /// Threads `principal` is a member of.
    pub fn threads_of(&self, principal: PrincipalId) -> HashSet<ThreadId> {
        let s = self.state.lock();
        Self::live_members(&s)
            .filter(|m| m.principal_id == principal)
            .map(|m| m.thread_id)
            .collect()
    }

    /// Whether `principal` may see `thread` (member of it).
    pub fn visible(&self, principal: PrincipalId, thread: ThreadId) -> bool {
        let s = self.state.lock();
        Self::live_members(&s).any(|m| m.principal_id == principal && m.thread_id == thread)
    }

    /// The role grants `Welcome` lists for a non-owner.
    pub fn roles(&self, principal: PrincipalId) -> Vec<RoleGrant> {
        let s = self.state.lock();
        let mut out: Vec<_> = Self::live_members(&s)
            .filter(|m| m.principal_id == principal)
            .map(|m| RoleGrant {
                thread_id: Some(m.thread_id),
                role: m.role,
            })
            .collect();
        out.sort_by_key(|g| g.thread_id);
        out
    }

    pub fn share(&self, thread: ThreadId) -> ShareSettings {
        self.state
            .lock()
            .shares
            .get(&thread)
            .copied()
            .unwrap_or_default()
    }

    fn member_row(&self, member_id: MemberId) -> Option<TrustMemberRow> {
        self.state
            .lock()
            .members
            .get(&member_id)
            .filter(|m| m.removed_ms.is_none())
            .cloned()
    }

    /// The thread a member row belongs to (dispatch routes `member.*` to its actor).
    pub fn member_thread(&self, member_id: MemberId) -> Option<ThreadId> {
        self.member_row(member_id).map(|m| m.thread_id)
    }

    fn principal(&self, id: PrincipalId) -> Principal {
        self.state
            .lock()
            .principals
            .get(&id)
            .cloned()
            .unwrap_or_else(|| Principal {
                id,
                kind: PrincipalKind::Guest,
                name: "unknown".into(),
            })
    }

    fn member_info(&self, m: &TrustMemberRow, online: bool) -> MemberInfo {
        MemberInfo {
            member_id: m.member_id,
            principal: self.principal(m.principal_id),
            thread_id: m.thread_id,
            role: m.role,
            joined_ms: m.joined_ms,
            online,
            cap: m.cap,
            quota: m.quota,
            usage: Some(self.usage_of(m.principal_id, m.thread_id)),
        }
    }

    // ---- quotas and usage

    /// A member's usage on one session (quotas are per member row, i.e. per session).
    fn usage_of(&self, p: PrincipalId, thread: ThreadId) -> MemberUsage {
        let cached = self
            .usage
            .lock()
            .by
            .get(&(p, thread))
            .copied()
            .unwrap_or_default();
        let hour_ago = now_ms().saturating_sub(3_600_000);
        let recent = self
            .state
            .lock()
            .turns
            .get(&(p, thread))
            .map_or(0, |q| q.iter().filter(|t| **t >= hour_ago).count() as u32);
        MemberUsage {
            turns_last_hour: cached.turns_last_hour.max(recent),
            tokens_today: cached.tokens_today,
        }
    }

    /// Refreshes the usage cache from the store's runs (turns in the last hour, tokens today).
    pub async fn refresh_usage(&self) {
        refresh_usage(self.store.clone(), self.usage.clone()).await;
    }

    fn refresh_usage_if_stale(&self) {
        let mut u = self.usage.lock();
        let stale = u.at.is_none_or(|at| at.elapsed() > USAGE_TTL);
        if stale && !u.refreshing && tokio::runtime::Handle::try_current().is_ok() {
            u.refreshing = true;
            tokio::spawn(refresh_usage(self.store.clone(), self.usage.clone()));
        }
    }

    /// Checks a non-owner's turn quota on `thread` (SPEC §10.4) before its prompt is accepted.
    pub fn check_turn_quota(
        &self,
        principal: &Principal,
        thread: ThreadId,
    ) -> Result<(), RpcError> {
        if principal.is_owner() {
            return Ok(());
        }
        self.refresh_usage_if_stale();
        let quota = {
            let s = self.state.lock();
            Self::live_members(&s)
                .find(|m| m.principal_id == principal.id && m.thread_id == thread)
                .and_then(|m| m.quota)
        };
        let Some(q) = quota else { return Ok(()) };
        let used = self.usage_of(principal.id, thread);
        let over = match (q.turns_per_hour, q.tokens_per_day) {
            (Some(t), _) if used.turns_last_hour >= t => Some(format!("{t} turns per hour")),
            (_, Some(t)) if used.tokens_today >= t => Some(format!("{t} tokens per day")),
            _ => None,
        };
        match over {
            Some(limit) => {
                self.audit(
                    principal,
                    AuditAction::QuotaExceeded,
                    Some(thread),
                    None,
                    Some(limit.clone()),
                );
                Err(err(
                    ErrorCode::QuotaExceeded,
                    format!("your quota on this session is used up ({limit})"),
                ))
            }
            None => Ok(()),
        }
    }

    /// A non-owner's run on `thread` ended having used `tokens` (input + output): counted at
    /// once (the store's row lands with the commit), and checked against the member's daily
    /// token quota (M5 §6), with a `quota_exceeded` audit row when this run went over it; the
    /// member's next prompt is then refused.
    pub fn run_completed(&self, initiator: &Author, thread: ThreadId, tokens: u64) {
        if initiator.principal == self.owner.id || self.is_owner_device(initiator.principal) {
            return;
        }
        let used = {
            let mut u = self.usage.lock();
            let e = u.by.entry((initiator.principal, thread)).or_default();
            e.tokens_today += tokens;
            e.tokens_today
        };
        self.refresh_usage_if_stale();
        let limit = {
            let s = self.state.lock();
            Self::live_members(&s)
                .find(|m| m.principal_id == initiator.principal && m.thread_id == thread)
                .and_then(|m| m.quota)
                .and_then(|q| q.tokens_per_day)
        };
        if let Some(limit) = limit
            && used >= limit
            && used - tokens < limit
        {
            self.audit_author(
                initiator.clone(),
                AuditAction::QuotaExceeded,
                Some(thread),
                None,
                Some(format!("{limit} tokens per day (reached by a run: {used})")),
            );
        }
    }

    /// Knocks still waiting for an owner, for an owner connection that opens after they
    /// arrived (pushed after its `Welcome`).
    pub fn pending_knocks(&self) -> Vec<tandem_proto::Knock> {
        let s = self.state.lock();
        let mut out: Vec<tandem_proto::Knock> = s
            .knocks
            .iter()
            .filter(|(_, k)| {
                s.invites
                    .get(&k.invite_id)
                    .is_some_and(|i| i.invite.info.knock && !i.invite.info.revoked)
            })
            .map(|(p, k)| tandem_proto::Knock {
                invite_id: k.invite_id,
                principal_id: *p,
                name: k.name.clone(),
                requested_role: k.role,
                at_ms: k.at_ms,
                device: Some(k.device.clone()),
                key_fingerprint: Some(key_fingerprint(&k.remote_static)),
            })
            .collect();
        out.sort_by_key(|k| k.at_ms);
        out
    }

    /// Counts an accepted non-owner turn on `thread`.
    pub fn note_turn(&self, principal: PrincipalId, thread: ThreadId) {
        let now = now_ms();
        let mut s = self.state.lock();
        let q = s.turns.entry((principal, thread)).or_default();
        q.push_back(now);
        while q.front().is_some_and(|t| *t + 3_600_000 < now) {
            q.pop_front();
        }
    }

    /// Counts `bytes` of a non-owner's upload against `limit` bytes per UTC day.
    pub fn note_upload(
        &self,
        principal: &Principal,
        bytes: u64,
        limit: Option<u64>,
    ) -> Result<(), RpcError> {
        if principal.is_owner() {
            return Ok(());
        }
        let day = now_ms() / 86_400_000;
        let mut s = self.state.lock();
        let e = s.uploads.entry(principal.id).or_insert((day, 0));
        if e.0 != day {
            *e = (day, 0);
        }
        if let Some(limit) = limit
            && e.1 + bytes > limit
        {
            drop(s);
            self.audit(
                principal,
                AuditAction::QuotaExceeded,
                None,
                None,
                Some("upload bytes per day".into()),
            );
            return Err(err(
                ErrorCode::QuotaExceeded,
                "your upload quota for today is used up",
            ));
        }
        e.1 += bytes;
        Ok(())
    }

    // ---- devices

    fn device_record(&self, d: &DeviceRow, online: bool) -> DeviceRecord {
        DeviceRecord {
            device_id: d.device_id,
            principal: self.principal(d.principal_id),
            info: d.info.clone(),
            key_fingerprint: key_fingerprint(&d.noise_static),
            created_ms: d.created_ms,
            last_seen_ms: d.last_seen_ms,
            expires_ms: d.expires_ms,
            online,
            push: self
                .identity
                .as_ref()
                .and_then(|i| crate::relay::push::platform_of(i.daemon_id(), d.device_id)),
        }
    }

    /// The live principal an enrolled device belongs to (push audience, M5 §3.5): `None` for
    /// an unknown, revoked or expired device, or one still pending.
    pub(crate) fn device_principal(&self, device_id: DeviceId) -> Option<Principal> {
        let now = now_ms();
        let s = self.state.lock();
        let d = s.devices.get(&device_id)?;
        if d.revoked_ms.is_some() || d.expires_ms.is_some_and(|e| e <= now) {
            return None;
        }
        s.principals
            .get(&d.principal_id)
            .filter(|p| p.kind != PrincipalKind::Pending)
            .cloned()
    }

    /// Whether a pending principal's connection is still the one the record expects.
    fn pending(&self, principal: PrincipalId) -> Option<PendingRec> {
        self.state.lock().pending.get(&principal).cloned()
    }

    /// Forgets what a closed connection held (a pending enrollment, its knock).
    pub fn on_disconnect(&self, principal: &Principal) {
        if principal.kind == PrincipalKind::Pending {
            let mut s = self.state.lock();
            s.pending.remove(&principal.id);
            s.knocks.remove(&principal.id);
        }
    }

    fn enroll_state_for_pairing(&self, id: PairingId) -> Option<EnrollState> {
        let s = self.state.lock();
        let p = s.pairings.get(&id)?;
        Some(if p.expires_ms <= now_ms() {
            EnrollState::Expired
        } else {
            match p.state {
                PairingState::Claimed { .. } => EnrollState::AwaitingConfirmation,
                _ => EnrollState::AwaitingConfirmation,
            }
        })
    }
}

async fn refresh_usage(store: Store, usage: Arc<Mutex<UsageCache>>) {
    let now = now_ms();
    let hour = now.saturating_sub(3_600_000);
    let day = now - now % 86_400_000;
    let rows = store.usage_by_initiator(hour, day).await;
    let mut u = usage.lock();
    u.refreshing = false;
    if let Ok(rows) = rows {
        u.by = rows.into_iter().collect();
        u.at = Some(Instant::now());
    }
}

impl TrustDirectory for Trust {
    fn psk_for(&self, psk: &PskRef) -> Option<[u8; 32]> {
        let now = now_ms();
        let s = self.state.lock();
        match psk {
            PskRef::Device(id) => {
                let id: DeviceId = id.parse().ok()?;
                let d = s.devices.get(&id)?;
                (d.revoked_ms.is_none() && d.expires_ms.is_none_or(|e| e > now)).then_some(d.psk)
            }
            PskRef::Pairing(id) => {
                let id: PairingId = id.parse().ok()?;
                let p = s.pairings.get(&id)?;
                (matches!(p.state, PairingState::Offered) && p.expires_ms > now).then_some(p.psk)
            }
            PskRef::Invite(id) => {
                let id: InviteId = id.parse().ok()?;
                let i = s.invites.get(&id)?;
                let info = &i.invite.info;
                (!info.revoked && info.expires_ms > now && info.uses < info.max_uses)
                    .then_some(i.psk)
            }
        }
    }

    fn principal_for_noise(
        &self,
        remote_static: &[u8; 32],
        psk: &PskRef,
        handshake_hash: &[u8],
        _route: &str,
    ) -> Option<Principal> {
        let now = now_ms();
        match psk {
            PskRef::Device(id) => {
                let id: DeviceId = id.parse().ok()?;
                let (principal, device_id) = {
                    let mut s = self.state.lock();
                    let d = s.devices.get_mut(&id)?;
                    if d.noise_static != *remote_static
                        || d.revoked_ms.is_some()
                        || d.expires_ms.is_some_and(|e| e <= now)
                    {
                        return None;
                    }
                    d.last_seen_ms = Some(now);
                    let pid = d.principal_id;
                    let device_id = d.device_id;
                    (s.principals.get(&pid).cloned()?, device_id)
                };
                if principal.kind == PrincipalKind::Pending {
                    return None;
                }
                self.persist_later(vec![ProjectionOp::Trust(TrustOp::TouchDevice {
                    device_id,
                    at_ms: now,
                })]);
                Some(principal)
            }
            PskRef::Pairing(id) => {
                let id: PairingId = id.parse().ok()?;
                let mut s = self.state.lock();
                let p = s.pairings.get_mut(&id)?;
                if !matches!(p.state, PairingState::Offered) || p.expires_ms <= now {
                    return None;
                }
                let principal = Principal {
                    id: PrincipalId::new(),
                    kind: PrincipalKind::Pending,
                    name: p.name_hint.clone().unwrap_or_else(|| "new device".into()),
                };
                p.state = PairingState::Connected {
                    principal: principal.id,
                    remote_static: *remote_static,
                    handshake_hash: handshake_hash.to_vec(),
                };
                s.pending.insert(
                    principal.id,
                    PendingRec {
                        via: PendingVia::Pairing(id),
                        remote_static: *remote_static,
                    },
                );
                Some(principal)
            }
            PskRef::Invite(id) => {
                let id: InviteId = id.parse().ok()?;
                let principal = Principal {
                    id: PrincipalId::new(),
                    kind: PrincipalKind::Pending,
                    name: "guest".into(),
                };
                let row = {
                    let mut s = self.state.lock();
                    let i = s.invites.get_mut(&id)?;
                    let info = &mut i.invite.info;
                    if info.revoked || info.expires_ms <= now || info.uses >= info.max_uses {
                        return None;
                    }
                    info.uses += 1;
                    let row = i.clone();
                    s.pending.insert(
                        principal.id,
                        PendingRec {
                            via: PendingVia::Invite(id),
                            remote_static: *remote_static,
                        },
                    );
                    row
                };
                self.persist_later(vec![ProjectionOp::Trust(TrustOp::UpsertInvite(row))]);
                Some(principal)
            }
        }
    }

    fn acl(&self, thread_id: ThreadId) -> Option<SessionAcl> {
        let s = self.state.lock();
        let roles: HashMap<_, _> = Self::live_members(&s)
            .filter(|m| m.thread_id == thread_id)
            .map(|m| (m.principal_id, m.role))
            .collect();
        if roles.is_empty() {
            return None;
        }
        Some(SessionAcl {
            thread_id,
            roles,
            share: s.shares.get(&thread_id).copied().unwrap_or_default(),
        })
    }

    fn is_owner_device(&self, principal: PrincipalId) -> bool {
        self.state
            .lock()
            .principals
            .get(&principal)
            .is_some_and(|p| p.kind == PrincipalKind::OwnerDevice)
    }

    fn turn_cap(&self, principal: PrincipalId, thread_id: ThreadId) -> Option<TurnCap> {
        if principal == self.owner.id || self.is_owner_device(principal) {
            return None;
        }
        let s = self.state.lock();
        let cap = Self::live_members(&s)
            .find(|m| m.principal_id == principal && m.thread_id == thread_id)
            .and_then(|m| m.cap);
        Some(cap.unwrap_or(TurnCap::NON_OWNER_DEFAULT))
    }

    fn device_expiry(&self, device_id: &str) -> Option<Option<u64>> {
        let id: DeviceId = device_id.parse().ok()?;
        let now = now_ms();
        let s = self.state.lock();
        let d = s.devices.get(&id)?;
        if d.revoked_ms.is_some() || d.expires_ms.is_some_and(|e| e <= now) {
            return None;
        }
        // A device whose principal is still pending (or gone) has no enrollment yet.
        s.principals
            .get(&d.principal_id)
            .is_some_and(|p| p.kind != PrincipalKind::Pending)
            .then_some(d.expires_ms)
    }

    fn concrete(&self) -> Option<&Trust> {
        Some(self)
    }
}

/// The rows a new enrollment writes, and what the enrolled client gets.
pub(crate) struct NewEnrollment {
    pub enrollment: tandem_proto::Enrollment,
    pub device: DeviceRecord,
    pub members: Vec<MemberInfo>,
}

impl Trust {
    /// Enrolls `remote_static` as a device of a new principal (owner device, member or guest)
    /// with memberships on `threads`. Persists before returning. `invite` is the invite that
    /// admitted a guest: revoking it revokes the key.
    pub(crate) async fn enroll(
        &self,
        principal: Principal,
        info: DeviceInfo,
        remote_static: [u8; 32],
        expires_ms: Option<u64>,
        threads: &[(ThreadId, Role)],
        invite: Option<InviteId>,
    ) -> Result<NewEnrollment, RpcError> {
        use data_encoding::BASE64URL_NOPAD;
        let identity = self.identity.clone().ok_or_else(|| {
            err(
                ErrorCode::Unavailable,
                "this daemon has no identity keys to sign route grants",
            )
        })?;
        let now = now_ms();
        let device_id = DeviceId::new();
        let secret = random32()?;
        let psk = tandem_wire::derive_psk(&secret, &PskRef::Device(device_id.to_string()));
        let grant_exp = tandem_proto::relay::device_grant_exp(now / 1000, expires_ms);
        let nonce: [u8; 16] = random32()?[..16].try_into().unwrap_or([0; 16]);
        let grant = crate::relay::mint_grant(
            &*identity,
            tandem_proto::relay::GrantKind::Device,
            &device_id.to_string(),
            grant_exp,
            nonce,
        );
        let device = DeviceRow {
            device_id,
            principal_id: principal.id,
            info,
            noise_static: remote_static,
            psk,
            created_ms: now,
            last_seen_ms: Some(now),
            expires_ms,
            revoked_ms: None,
            invite_id: invite,
        };
        let members: Vec<TrustMemberRow> = threads
            .iter()
            .map(|(t, role)| TrustMemberRow {
                member_id: MemberId::new(),
                thread_id: *t,
                principal_id: principal.id,
                role: *role,
                joined_ms: now,
                cap: None,
                quota: None,
                removed_ms: None,
            })
            .collect();
        let mut ops = vec![
            ProjectionOp::UpsertPrincipal(PrincipalRow {
                principal: principal.clone(),
                noise_static: None,
                enrolled_ms: now,
                revoked_ms: None,
            }),
            ProjectionOp::Trust(TrustOp::UpsertDevice(device.clone())),
        ];
        ops.extend(
            members
                .iter()
                .map(|m| ProjectionOp::Trust(TrustOp::UpsertMember(m.clone()))),
        );
        self.persist(ops).await?;
        {
            let mut s = self.state.lock();
            s.principals.insert(principal.id, principal.clone());
            s.devices.insert(device_id, device.clone());
            for m in &members {
                // A principal re-admitted to a thread replaces its old row.
                s.members.retain(|_, o| {
                    !(o.thread_id == m.thread_id && o.principal_id == m.principal_id)
                });
                s.members.insert(m.member_id, m.clone());
            }
        }
        let roles = if principal.is_owner() {
            vec![RoleGrant {
                thread_id: None,
                role: Role::Owner,
            }]
        } else {
            members
                .iter()
                .map(|m| RoleGrant {
                    thread_id: Some(m.thread_id),
                    role: m.role,
                })
                .collect()
        };
        let infos = members.iter().map(|m| self.member_info(m, false)).collect();
        Ok(NewEnrollment {
            enrollment: tandem_proto::Enrollment {
                device_id,
                principal,
                roles,
                device_secret: BASE64URL_NOPAD.encode(&secret),
                grant,
                grant_expires_ms: grant_exp * 1000,
                expires_ms,
            },
            device: self.device_record(&device, false),
            members: infos,
        })
    }

    /// A quota a member row carries.
    pub fn member_quota(&self, member_id: MemberId) -> Option<Quota> {
        self.member_row(member_id).and_then(|m| m.quota)
    }
}
