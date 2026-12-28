//! The daemon as a value: the store, registered harnesses, loaded thread actors, the shell hub,
//! and the routing of every RPC through [`authorize`](crate::auth::authorize). Transports hand
//! connections to [`Daemon::serve`]; nothing here knows about sockets, so tests and benches run
//! a whole daemon in-process over memory pipes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use serde_json::Value;
use tandem_proto::{
    DiffTarget, ErrorCode, Event, EventEnvelope, HarnessInfo, HarnessKind, HarnessRef,
    InteractionMode, OpId, Principal, ProjectId, ProjectInfo, Rpc, RpcError, RpcOk, RuntimeMode,
    Selection, Seq, ServerMsg, SettingsDoc, SettingsScope, ShellChange, ThreadId, ThreadStatus,
    ThreadSummary, TurnInput, UsageLimitAction, WorktreeInfo,
};
use tandem_store::{
    CommitBatch, ProjectionOp, Receipt, SnapshotWindow, Store, StoreError, ThreadListQuery,
};
use tokio::sync::{Notify, oneshot, watch};

use crate::accounts::{Accounts, AccountsConfig, effective_account, handoff};
use crate::actor::task::{ActorConfig, ActorMetrics, Registry, decode_receipt, encode_receipt};
use crate::actor::{ActorContext, ActorMsg, MAX_TITLE};
use crate::auth::authorize;
use crate::conn::PendingView;
use crate::git::GitService;
use crate::harness::Harness;
use crate::hub::{HubMetrics, Outbox, OutboxKind, SharedOutbox, Sink, encode, lock};
use crate::mcp::{McpConfig, McpGateway};
use crate::pty::{PtyError, PtyManager, PtyService, PtySpec};
use crate::rpc::{Route, route};
use crate::settings;

mod fork;

/// A second op id derived from `op` (same timestamp, different low bits), for the follow-up
/// call of a compound action.
fn derived_op(op: OpId, salt: u8) -> OpId {
    let b = op.to_bytes();
    let mut rand = [0u8; 10];
    rand.copy_from_slice(&b[6..16]);
    rand[9] ^= salt;
    OpId::from_parts(op.unix_ms(), rand)
}

/// The op id of the resume prompt armed for `at_ms`: arming twice never sends twice.
fn resume_op(thread_id: ThreadId, at_ms: u64) -> OpId {
    let b = thread_id.to_bytes();
    let mut rand = [0u8; 10];
    rand.copy_from_slice(&b[6..16]);
    OpId::from_parts(at_ms, rand)
}

/// Auto-resume attempts per thread before the crash-loop cap stops them (SPEC §4.4).
pub const AUTO_RESUME_CAP: u64 = 3;

/// Hidden daemon-scope settings key prefix recording auto-resume attempts per thread.
const AUTO_RESUME_KEY: &str = "_runs.auto_resume.";

fn auto_resume_op(thread_id: ThreadId, head: Seq) -> OpId {
    let b = thread_id.to_bytes();
    let mut rand = [0u8; 10];
    for (r, x) in rand.iter_mut().zip(&b[..10]) {
        *r = x ^ 0xa5;
    }
    OpId::from_parts(head.0, rand)
}

/// An effective daemon-scope boolean setting.
pub(crate) async fn daemon_bool(store: &Store, key: &str) -> bool {
    let daemon = store
        .settings(SettingsScope::Daemon)
        .await
        .unwrap_or_default();
    settings::resolve(&daemon, None)
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// How long an op's receipt answers a re-send (SPEC §3).
pub const RECEIPT_TTL: Duration = Duration::from_secs(24 * 3600);

/// Who this daemon is and who owns it.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub daemon_id: String,
    pub owner: Principal,
    /// Unix socket peers with this uid are the owner (SO_PEERCRED).
    pub owner_uid: u32,
    pub actor: ActorConfig,
}

#[derive(Clone)]
pub struct Daemon {
    inner: Arc<Inner>,
}

struct Inner {
    config: DaemonConfig,
    ctx: ActorContext,
    /// The daemon's terminals when they are the real [`PtyManager`] (always, except daemons
    /// built with a custom [`PtyService`] through [`Daemon::with_pty`]).
    terminals: Option<PtyManager>,
    /// `pty.*` mutations already run, by op_id (in memory: terminals end with the daemon).
    pty_ops: Mutex<crate::pty::ops::OpCache>,
    hub_metrics: Arc<HubMetrics>,
    next_conn: AtomicU64,
    shutdown: watch::Sender<bool>,
    started: std::time::Instant,
    connections: AtomicU64,
    /// The daemon's own `~/.tandem`, for doctor checks in `diagnostics` (unset in tests).
    home: Mutex<Option<crate::transport::TandemPaths>>,
    /// The sleep inhibitor task once [`Daemon::start_keep_awake`] ran.
    keep_awake: Mutex<Option<crate::power::KeepAwake>>,
    /// M5 hooks, set once by `serve` before the first connection (`docs/M5-INTERFACES.md` §9).
    m5: M5Hooks,
    // ---- M5 trust
    /// Live connections, for messages the trust track sends outside a reply (knocks to the
    /// owner, enrollments to a pending peer, GOAWAY on revocation, presence).
    conns: Mutex<HashMap<u64, Weak<ConnShared>>>,
}

/// What the M5 tracks plug into the daemon. Defaults keep pre-M5 behaviour.
struct M5Hooks {
    spawns: parking_lot::RwLock<Arc<dyn crate::sandbox::SpawnRegistry>>,
    /// Shared with [`ActorContext::trust`] so actors read the same directory.
    trust: crate::trust::TrustSlot,
    identity: parking_lot::RwLock<Option<Arc<dyn crate::relay::DaemonIdentity>>>,
}

impl Default for M5Hooks {
    fn default() -> Self {
        Self {
            spawns: parking_lot::RwLock::new(Arc::new(crate::sandbox::NoSpawns)),
            trust: Arc::new(parking_lot::RwLock::new(Arc::new(crate::trust::NoTrust))),
            identity: parking_lot::RwLock::new(None),
        }
    }
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("daemon_id", &self.inner.config.daemon_id)
            .field("loaded_threads", &self.inner.ctx.registry.loaded())
            .finish_non_exhaustive()
    }
}

/// Per-connection state the router needs: who is calling, and the outboxes the connection
/// drains.
#[derive(Debug)]
pub struct ConnShared {
    pub id: u64,
    pub principal: Principal,
    /// How the peer reached us (M5): the relay track's `redirect_for(peer)` in the MCP sign-in
    /// path and the trust track's audit rows read it; nothing else may decide on it.
    pub peer: tandem_wire::PeerInfo,
    pub wake: Arc<Notify>,
    pub threads: Mutex<HashMap<ThreadId, SharedOutbox>>,
    pub shell: Mutex<Option<SharedOutbox>>,
    /// PTY views created by `pty.open` / `pty.attach`, waiting for the connection loop to open
    /// their channels.
    pub pty_views: Mutex<Vec<crate::conn::PendingView>>,
    /// Set with every push to `pty_views`: the connection loop takes the mutex only then.
    pub pty_pending: std::sync::atomic::AtomicBool,
    // ---- M5 trust
    /// Messages for this connection outside any reply or stream (knock, enrollment, GOAWAY),
    /// sent by the connection loop in order; a GOAWAY closes the connection once its calls
    /// are answered.
    pub direct: Mutex<std::collections::VecDeque<ServerMsg>>,
    /// What the client said it is in `Hello` (presence shows it).
    pub device: std::sync::OnceLock<tandem_proto::DeviceInfo>,
}

impl ConnShared {
    /// Queues a message for the connection loop (see [`ConnShared::direct`]).
    pub fn push_direct(&self, msg: ServerMsg) {
        self.direct
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(msg);
        self.wake.notify_one();
    }

    pub fn client_kind(&self) -> tandem_proto::ClientKind {
        self.device
            .get()
            .map_or(tandem_proto::ClientKind::Web, |d| d.kind)
    }

    pub fn outboxes(&self) -> Vec<SharedOutbox> {
        let mut all: Vec<_> = self
            .threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        all.extend(
            self.shell
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        );
        all
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn pty_error(e: PtyError) -> RpcError {
    match e {
        PtyError::NotFound => RpcError::new(ErrorCode::NotFound, "no such terminal"),
        PtyError::NotBuilt => RpcError::new(ErrorCode::Unavailable, e.to_string()),
        PtyError::Io(io) => match io.kind() {
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotFound => {
                RpcError::new(ErrorCode::InvalidArgument, io.to_string())
            }
            std::io::ErrorKind::BrokenPipe => RpcError::new(ErrorCode::Conflict, io.to_string()),
            std::io::ErrorKind::WouldBlock => RpcError::new(ErrorCode::Unavailable, io.to_string()),
            _ => internal(io),
        },
    }
}

fn internal(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorCode::Internal, internal_message(e))
}

/// An unexpected failure on the daemon's side, with what to do about it.
pub(crate) fn internal_message(e: impl std::fmt::Display) -> String {
    let e = e.to_string();
    format!(
        "Something went wrong on this machine: {}. Try again; if it keeps happening, check Diagnostics.",
        e.trim_end_matches('.')
    )
}

impl Daemon {
    pub fn new(store: Store, harnesses: Vec<Arc<dyn Harness>>, config: DaemonConfig) -> Self {
        Self::with_terminals(store, harnesses, PtyManager::default(), config)
    }

    /// A daemon whose terminals (`pty.*`, `forward.list`, ACP terminals) are `terminals`;
    /// detected ports go out on the shell stream.
    pub fn with_terminals(
        store: Store,
        harnesses: Vec<Arc<dyn Harness>>,
        terminals: PtyManager,
        config: DaemonConfig,
    ) -> Self {
        Self::with_terminals_and_accounts(
            store,
            harnesses,
            terminals,
            AccountsConfig::from_env(),
            config,
        )
    }

    /// [`Self::with_terminals`] with explicit account locations: what `tandemd serve` builds
    /// (daemon terminals, accounts, MCP gateway).
    pub fn with_terminals_and_accounts(
        store: Store,
        harnesses: Vec<Arc<dyn Harness>>,
        terminals: PtyManager,
        accounts: AccountsConfig,
        config: DaemonConfig,
    ) -> Self {
        let mcp = McpConfig::from_accounts(&accounts);
        let d = Self::build_with(
            store,
            harnesses,
            Arc::new(terminals.clone()),
            Some(terminals.clone()),
            accounts,
            mcp,
            config,
        );
        let shell = d.inner.ctx.shell.clone();
        terminals.on_forwards(move |forwards| shell.publish(ShellChange::Forwards { forwards }));
        d
    }

    /// A daemon with a custom [`PtyService`] for its harnesses (tests, `NoPty`); the `pty.*`
    /// RPCs then answer `unavailable`.
    pub fn with_pty(
        store: Store,
        harnesses: Vec<Arc<dyn Harness>>,
        pty: Arc<dyn PtyService>,
        config: DaemonConfig,
    ) -> Self {
        Self::with_accounts(store, harnesses, pty, AccountsConfig::from_env(), config)
    }

    /// Like [`Self::with_pty`], with explicit account locations (tests point them at a
    /// throwaway directory and fake CLIs).
    pub fn with_accounts(
        store: Store,
        harnesses: Vec<Arc<dyn Harness>>,
        pty: Arc<dyn PtyService>,
        accounts: AccountsConfig,
        config: DaemonConfig,
    ) -> Self {
        let mcp = McpConfig::from_accounts(&accounts);
        Self::with_services(store, harnesses, pty, accounts, mcp, config)
    }

    /// Like [`Self::with_accounts`], with explicit MCP gateway locations.
    pub fn with_services(
        store: Store,
        harnesses: Vec<Arc<dyn Harness>>,
        pty: Arc<dyn PtyService>,
        accounts: AccountsConfig,
        mcp: McpConfig,
        config: DaemonConfig,
    ) -> Self {
        Self::build_with(store, harnesses, pty, None, accounts, mcp, config)
    }

    fn build_with(
        store: Store,
        harnesses: Vec<Arc<dyn Harness>>,
        pty: Arc<dyn PtyService>,
        terminals: Option<PtyManager>,
        accounts: AccountsConfig,
        mcp: McpConfig,
        config: DaemonConfig,
    ) -> Self {
        let shell: Arc<crate::hub::ShellHub> = Arc::default();
        let m5 = M5Hooks::default();
        let mcp = McpGateway::new(mcp, config.owner.id, &config.daemon_id, shell.clone());
        let accounts = Accounts::new(
            accounts,
            store.clone(),
            shell.clone(),
            harnesses.iter().map(|h| h.harness()).collect(),
        );
        let ctx = ActorContext {
            store,
            harnesses,
            pty,
            shell,
            accounts,
            mcp: mcp.clone(),
            registry: Arc::new(Registry::default()),
            metrics: Arc::new(ActorMetrics::default()),
            config: config.actor.clone(),
            git: Arc::new(GitService::new(config.actor.git.clone())),
            trust: m5.trust.clone(),
        };
        let inner = Arc::new_cyclic(|weak: &Weak<Inner>| {
            mcp.set_backend(Arc::new(GatewayBackend {
                daemon: weak.clone(),
            }));
            Inner {
                config,
                ctx,
                terminals,
                pty_ops: Mutex::default(),
                hub_metrics: Arc::default(),
                next_conn: AtomicU64::new(1),
                shutdown: watch::channel(false).0,
                started: std::time::Instant::now(),
                connections: AtomicU64::new(0),
                home: Mutex::new(None),
                keep_awake: Mutex::new(None),
                m5,
                conns: Mutex::default(),
            }
        });
        auto_switch::start(&inner);
        Self { inner }
    }

    pub fn mcp(&self) -> &Arc<McpGateway> {
        &self.inner.ctx.mcp
    }

    /// Starts the MCP gateway's loopback listener; sessions opened before this get no MCP
    /// endpoints.
    pub async fn start_mcp(&self) -> std::io::Result<std::net::SocketAddr> {
        self.inner.ctx.mcp.start().await
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.inner.config
    }

    /// The daemon's terminals, when they are the built-in [`PtyManager`].
    pub fn terminals(&self) -> Option<&PtyManager> {
        self.inner.terminals.as_ref()
    }

    pub fn store(&self) -> &Store {
        &self.inner.ctx.store
    }

    /// The sidebar hub (M5 relay push watches thread status transitions on it).
    pub fn shell_hub(&self) -> &crate::hub::ShellHub {
        &self.inner.ctx.shell
    }

    /// Publishes an owner shell change (M5 relay: `ShellChange::Relay` link status).
    pub fn publish_shell(&self, change: tandem_proto::ShellChange) {
        self.inner.ctx.shell.publish(change);
    }

    pub fn accounts(&self) -> &Arc<Accounts> {
        &self.inner.ctx.accounts
    }

    pub fn actor_metrics(&self) -> &ActorMetrics {
        &self.inner.ctx.metrics
    }

    pub fn hub_metrics(&self) -> &HubMetrics {
        &self.inner.hub_metrics
    }

    pub fn loaded_threads(&self) -> usize {
        self.inner.ctx.registry.loaded()
    }

    pub fn is_loaded(&self, thread_id: ThreadId) -> bool {
        self.inner.ctx.registry.is_loaded(thread_id)
    }

    /// The harness spawn registry (M5 sandbox track); [`crate::sandbox::NoSpawns`] until set.
    pub fn spawns(&self) -> Arc<dyn crate::sandbox::SpawnRegistry> {
        self.inner.m5.spawns.read().clone()
    }

    pub fn set_spawns(&self, spawns: Arc<dyn crate::sandbox::SpawnRegistry>) {
        *self.inner.m5.spawns.write() = spawns;
    }

    /// Devices, invites and ACLs (M5 trust track); [`crate::trust::NoTrust`] until set.
    pub fn trust(&self) -> Arc<dyn crate::trust::TrustDirectory> {
        self.inner.m5.trust.read().clone()
    }

    /// The daemon's keys (`relay::keys::FileIdentity`), set by `serve::open_daemon_on`; `None`
    /// for in-process test daemons that never set one (trust and relay then refuse to mint
    /// links or register).
    pub fn identity(&self) -> Option<Arc<dyn crate::relay::DaemonIdentity>> {
        self.inner.m5.identity.read().clone()
    }

    pub fn set_identity(&self, identity: Arc<dyn crate::relay::DaemonIdentity>) {
        *self.inner.m5.identity.write() = Some(identity);
    }

    pub fn set_trust(&self, trust: Arc<dyn crate::trust::TrustDirectory>) {
        *self.inner.m5.trust.write() = trust;
        // The sidebar shows non-owners only their sessions.
        let slot = self.inner.m5.trust.clone();
        self.inner
            .ctx
            .shell
            .set_visibility(Arc::new(move |principal, thread| {
                slot.read()
                    .concrete()
                    .is_some_and(|t| t.visible(principal, thread))
            }));
    }

    /// Where this daemon keeps its state, so `diagnostics` can run the doctor checks.
    pub fn set_home(&self, paths: crate::transport::TandemPaths) {
        *self
            .inner
            .home
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(paths);
    }

    /// Where this daemon keeps its state (`set_home`); `None` in in-process tests.
    pub fn home(&self) -> Option<crate::transport::TandemPaths> {
        self.inner
            .home
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Holds a sleep inhibitor while turns run and `power.keep_awake` is on (SPEC §11.2).
    /// `command: None` tracks state only (no inhibitor on this machine).
    pub fn start_keep_awake(
        &self,
        command: Option<crate::power::InhibitCommand>,
    ) -> crate::power::KeepAwake {
        let store = self.inner.ctx.store.clone();
        let reader: crate::power::SettingReader = Arc::new(move || {
            let store = store.clone();
            Box::pin(async move { daemon_bool(&store, "power.keep_awake").await })
        });
        let ka = crate::power::KeepAwake::spawn(self.inner.ctx.shell.busy(), reader, command);
        *self
            .inner
            .keep_awake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(ka.clone());
        ka
    }

    /// SPEC §4.4 startup: with `runs.auto_resume` on, threads that had a turn in flight when
    /// the previous daemon stopped are settled (`interrupted`) and sent "Continue where you
    /// left off." as the owner. A thread whose auto-resumed runs keep ending in a restart is
    /// left alone after [`AUTO_RESUME_CAP`] attempts (crash-loop cap). Returns the threads
    /// resumed.
    pub async fn auto_resume_interrupted(&self) -> Vec<ThreadId> {
        let store = &self.inner.ctx.store;
        if !daemon_bool(store, "runs.auto_resume").await {
            return Vec::new();
        }
        let mut busy = Vec::new();
        let mut cursor = None;
        loop {
            let page = match store
                .thread_list(ThreadListQuery {
                    project_id: None,
                    include_archived: true,
                    cursor: cursor.take(),
                    limit: 0,
                })
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "auto-resume: listing threads failed");
                    return Vec::new();
                }
            };
            busy.extend(
                page.threads
                    .into_iter()
                    .filter(|t| crate::hub::is_busy(t.status) && t.archived_ms.is_none()),
            );
            match page.next_cursor {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        let mut resumed = Vec::new();
        for t in busy {
            if self.auto_resume_one(&t).await {
                resumed.push(t.thread_id);
            }
        }
        resumed
    }

    async fn auto_resume_one(&self, t: &ThreadSummary) -> bool {
        let thread_id = t.thread_id;
        let store = &self.inner.ctx.store;
        let key = format!("{AUTO_RESUME_KEY}{thread_id}");
        let daemon = store
            .settings(SettingsScope::Daemon)
            .await
            .unwrap_or_default();
        let prior = daemon.get(&key).cloned().unwrap_or(Value::Null);
        let mut count = prior.get("count").and_then(Value::as_u64).unwrap_or(0);
        if let Some(seq) = prior.get("seq").and_then(Value::as_u64)
            && self.run_finished_since(thread_id, Seq(seq)).await
        {
            // The last auto-resumed run ended on its own: not a crash loop.
            count = 0;
        }
        // Loading the actor settles the dead run (`recover`) before anyone sees the thread.
        let (reply, rx) = oneshot::channel();
        self.inner.ctx.send(
            thread_id,
            ActorMsg::TaskInfo {
                item_id: tandem_proto::ItemId::new(),
                reply,
            },
        );
        let _ = rx.await;
        let status = match store
            .snapshot(
                thread_id,
                SnapshotWindow {
                    max_items: 1,
                    max_bytes: 0,
                },
            )
            .await
        {
            Ok(Some(s)) => s.thread.status,
            _ => return false,
        };
        if status != ThreadStatus::Interrupted {
            return false;
        }
        if count >= AUTO_RESUME_CAP {
            tracing::warn!(%thread_id, attempts = count, "auto-resume: crash-loop cap reached; resume by hand");
            return false;
        }
        let record = CommitBatch {
            projection_ops: vec![ProjectionOp::SetSetting {
                scope: SettingsScope::Daemon,
                key,
                value: Some(serde_json::json!({"count": count + 1, "seq": t.head_seq.0})),
                at_ms: now_ms(),
            }],
            ..CommitBatch::default()
        };
        // Recorded before the turn starts, so a crash during it still counts.
        match store.commit(record).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(%thread_id, error = %e, "auto-resume: recording the attempt failed");
                return false;
            }
            Err(e) => {
                tracing::warn!(%thread_id, error = %e, "auto-resume: recording the attempt failed");
                return false;
            }
        }
        let input = TurnInput {
            text: handoff::CONTINUE.into(),
            attachments: Vec::new(),
        };
        match self
            .actor_call(
                self.inner.config.owner.clone(),
                Some(auto_resume_op(thread_id, t.head_seq)),
                thread_id,
                Rpc::TurnSend { thread_id, input },
            )
            .await
        {
            Ok(_) => {
                tracing::info!(%thread_id, attempt = count + 1, "auto-resumed an interrupted run");
                true
            }
            Err(e) => {
                tracing::warn!(%thread_id, error = %e, "auto-resume failed");
                false
            }
        }
    }

    /// Whether a run of `thread_id` completed after `seq` other than by a daemon restart.
    async fn run_finished_since(&self, thread_id: ThreadId, seq: Seq) -> bool {
        let mut after = seq;
        loop {
            let Ok(page) = self
                .inner
                .ctx
                .store
                .events_after(thread_id, after, 1_000, 4 << 20)
                .await
            else {
                return false;
            };
            for env in &page.events {
                if let Event::RunCompleted { outcome, .. } = &env.event
                    && !matches!(outcome, tandem_proto::RunOutcome::Interrupted { by: None })
                {
                    return true;
                }
            }
            match page.events.last() {
                Some(last) if page.more => after = last.seq,
                _ => return false,
            }
        }
    }

    /// Asks every connection to send GOAWAY and close.
    pub fn shutdown(&self) {
        self.inner.shutdown.send_replace(true);
    }

    /// SPEC §4.4 Startup: loads every thread whose session ran under a shim, so each actor
    /// re-attaches its live CLI (and replays its output) now rather than on first access, or
    /// settles the run when the shim is gone. Shim sockets under `run_dirs` that no record
    /// names are left over from a previous daemon: they are retired, not left running
    /// unsupervised (review A6). Returns the threads woken.
    pub async fn reattach_shims(&self, run_dirs: &[PathBuf]) -> Vec<ThreadId> {
        let rows = match self.inner.ctx.store.shims().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "listing shim records failed");
                Vec::new()
            }
        };
        // SPEC §10.6: shims that outlived the previous daemon are harness trees from the first
        // connection on, before their actors wake and re-attach.
        for r in &rows {
            crate::sandbox::register(
                r.shim_pid,
                crate::sandbox::SpawnKind::Shim,
                Some(r.thread_id),
                Some(r.harness.clone()),
            );
        }
        let known: std::collections::HashSet<PathBuf> =
            rows.iter().map(|r| PathBuf::from(&r.socket)).collect();
        for dir in run_dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for e in entries.flatten() {
                let path = e.path();
                if path.extension().is_some_and(|x| x == "sock") && !known.contains(&path) {
                    let socket = path.clone();
                    tokio::spawn(async move {
                        if let Err(e) =
                            crate::harness::orphan::free_shim_socket(&socket, false).await
                        {
                            tracing::warn!(socket = %socket.display(), error = %e, "could not retire an orphaned shim");
                        }
                    });
                }
            }
        }
        let threads: Vec<ThreadId> = rows.iter().map(|r| r.thread_id).collect();
        for t in &threads {
            self.inner.ctx.send(*t, crate::actor::task::ActorMsg::Wake);
        }
        threads
    }

    pub fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.inner.shutdown.subscribe()
    }

    pub(crate) fn new_conn(
        &self,
        principal: Principal,
        peer: tandem_wire::PeerInfo,
    ) -> Arc<ConnShared> {
        self.inner.connections.fetch_add(1, Ordering::Relaxed);
        let conn = Arc::new(ConnShared {
            id: self.inner.next_conn.fetch_add(1, Ordering::Relaxed),
            principal,
            peer,
            wake: Arc::default(),
            threads: Mutex::default(),
            shell: Mutex::default(),
            pty_views: Mutex::default(),
            pty_pending: std::sync::atomic::AtomicBool::new(false),
            direct: Mutex::default(),
            device: std::sync::OnceLock::new(),
        });
        self.inner
            .conns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(conn.id, Arc::downgrade(&conn));
        conn
    }

    pub(crate) fn drop_conn(&self, conn: &ConnShared) {
        self.inner.connections.fetch_sub(1, Ordering::Relaxed);
        self.inner
            .conns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&conn.id);
        if let Some(trust) = self.trust().concrete() {
            trust.on_disconnect(&conn.principal);
            if !conn.principal.is_owner() && !self.is_online(conn.principal.id) {
                trust.presence_remove(self, conn.principal.id);
            }
        }
        self.inner.ctx.shell.unregister(conn.id);
        let threads: Vec<_> = conn
            .threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(t, _)| t)
            .collect();
        for thread_id in threads {
            self.inner
                .ctx
                .send(thread_id, ActorMsg::Unsubscribe { conn_id: conn.id });
        }
    }

    fn thread_outbox(&self, conn: &ConnShared, thread_id: ThreadId, from: Seq) -> Sink {
        let outbox = Arc::new(Mutex::new(Outbox::new(
            OutboxKind::Thread(thread_id),
            from,
            self.inner.hub_metrics.clone(),
        )));
        // Replacing the entry orphans any previous outbox; its actor forgets it.
        conn.threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(thread_id, outbox.clone());
        Sink {
            conn_id: conn.id,
            principal: conn.principal.clone(),
            outbox,
            wake: conn.wake.clone(),
        }
    }

    /// Restarts a stream from a `Hello` resume cursor (no reply is sent).
    pub(crate) fn resume(&self, conn: &ConnShared, thread_id: ThreadId, from_seq: Seq) {
        let acl = self.session_acl(&conn.principal, Some(thread_id));
        if authorize(
            &conn.principal,
            acl.as_ref(),
            tandem_proto::ActionCategory::Read,
        )
        .is_err()
        {
            return;
        }
        let sink = self.thread_outbox(conn, thread_id, from_seq);
        self.inner.ctx.send(
            thread_id,
            ActorMsg::Subscribe {
                sink,
                from_seq: Some(from_seq),
                reply: None,
            },
        );
    }

    /// Authorizes and routes one call. Calls to thread actors are enqueued before this returns,
    /// so a connection's calls to one thread keep their order; the future only awaits replies.
    ///
    /// M5 trust: non-owners are authorized against the thread's [`SessionAcl`] (the thread of a
    /// PTY call is the PTY's, of a `member.*` call the member row's); refusals are audited;
    /// daemon-wide lists are filtered to their sessions; prompts check quotas and count; and
    /// member actions are audited once they succeed.
    pub(crate) fn dispatch(
        &self,
        conn: &Arc<ConnShared>,
        op_id: Option<OpId>,
        rpc: Rpc,
    ) -> BoxFuture<'static, Result<RpcOk, RpcError>> {
        let ready =
            |r: Result<RpcOk, RpcError>| -> BoxFuture<'static, _> { Box::pin(async move { r }) };
        let principal = &conn.principal;
        let owner = principal.is_owner();
        let thread = if owner { None } else { self.call_thread(&rpc) };
        let acl = self.session_acl(principal, thread);
        // `pty.list` is a filtered daemon-wide read for non-owners (M5 §5 table).
        let category = if !owner && matches!(rpc, Rpc::PtyList) {
            tandem_proto::ActionCategory::Read
        } else {
            rpc.category()
        };
        if let Err(e) = authorize(principal, acl.as_ref(), category) {
            if let Some(trust) = self.trust().concrete() {
                trust.audit(
                    principal,
                    tandem_proto::AuditAction::Forbidden,
                    thread,
                    Some(rpc.type_name().to_owned()),
                    None,
                );
            }
            return ready(Err(e.into()));
        }
        if rpc.is_mutation() && op_id.is_none() {
            return ready(Err(RpcError::new(
                ErrorCode::InvalidArgument,
                format!("{} is a mutation and needs an op_id", rpc.type_name()),
            )));
        }
        if route(&rpc) == Route::Relay {
            // M5 relay track: push.* and relay.* (docs/M5-INTERFACES.md §12).
            return crate::relay::handle(self, conn, op_id, rpc);
        }
        if route(&rpc) == Route::Trust {
            return crate::trust::handle(self, conn, op_id, rpc);
        }
        if route(&rpc) == Route::Pr {
            return crate::pr::handle(self, conn, op_id, rpc);
        }
        if route(&rpc) == Route::Planned {
            return ready(Err(RpcError::unimplemented(&rpc)));
        }
        if let Rpc::McpSecretSet {
            value: Some(value), ..
        } = &rpc
            && let Some(trust) = self.trust().concrete()
        {
            // Redacted by value for non-owners from now on (M5 §7).
            trust.note_secret(value);
        }
        if owner {
            // The owner's taint clear is a member-facing decision: it goes in the audit log.
            if let Rpc::ThreadClearTaint { thread_id } = &rpc {
                let (thread_id, principal) = (*thread_id, principal.clone());
                let (fut, this) = (self.route_call(conn, op_id, rpc), self.clone());
                return Box::pin(async move {
                    let r = fut.await?;
                    if let Some(trust) = this.trust().concrete() {
                        trust.audit(
                            &principal,
                            tandem_proto::AuditAction::TaintCleared,
                            Some(thread_id),
                            None,
                            None,
                        );
                    }
                    Ok(r)
                });
            }
            if let Rpc::TurnSend { thread_id, .. } = &rpc {
                let (thread_id, this, conn) = (*thread_id, self.clone(), conn.clone());
                return Box::pin(async move {
                    this.switch_before_send(thread_id).await;
                    this.route_call(&conn, op_id, rpc).await
                });
            }
            return self.route_call(conn, op_id, rpc);
        }
        self.member_call(conn, op_id, rpc, thread)
    }

    /// The thread a call acts on, for its ACL (M5 §5): PTY calls name the PTY's thread,
    /// `member.*` the member row's.
    fn call_thread(&self, rpc: &Rpc) -> Option<ThreadId> {
        match rpc {
            Rpc::PtyAttach { pty_id }
            | Rpc::PtyInput { pty_id, .. }
            | Rpc::PtyResize { pty_id, .. }
            | Rpc::PtyClose { pty_id } => self.inner.ctx.pty.thread_of(*pty_id),
            Rpc::MemberSetRole { member_id, .. }
            | Rpc::MemberRemove { member_id }
            | Rpc::MemberSetCap { member_id, .. }
            | Rpc::MemberSetQuota { member_id, .. } => self
                .trust()
                .concrete()
                .and_then(|t| t.member_thread(*member_id)),
            other => other.thread_id(),
        }
    }

    /// The ACL `authorize` checks a non-owner against: the thread's (an empty one when nobody
    /// is shared on it); `None` for owners and daemon-wide calls.
    pub(crate) fn session_acl(
        &self,
        principal: &Principal,
        thread: Option<ThreadId>,
    ) -> Option<crate::auth::SessionAcl> {
        if principal.is_owner() {
            return None;
        }
        let thread_id = thread?;
        Some(
            self.trust()
                .acl(thread_id)
                .unwrap_or_else(|| crate::auth::SessionAcl {
                    thread_id,
                    roles: HashMap::new(),
                    share: tandem_proto::ShareSettings::default(),
                }),
        )
    }

    /// A non-owner's call, already authorized: confinement, quotas, taint and audit around
    /// the ordinary route.
    fn member_call(
        &self,
        conn: &Arc<ConnShared>,
        op_id: Option<OpId>,
        rpc: Rpc,
        thread: Option<ThreadId>,
    ) -> BoxFuture<'static, Result<RpcOk, RpcError>> {
        use tandem_proto::{ApprovalDecision, AuditAction, RequestAnswer};
        let ready =
            |r: Result<RpcOk, RpcError>| -> BoxFuture<'static, _> { Box::pin(async move { r }) };
        let dir = self.trust();
        let Some(trust) = dir.concrete() else {
            return ready(Err(RpcError::new(ErrorCode::Forbidden, "not shared")));
        };
        let principal = conn.principal.clone();
        let visible = trust.threads_of(principal.id);
        match rpc {
            // Marks the thread visited: the owner's state, not a member's.
            Rpc::ThreadSelect { .. } => return ready(Ok(RpcOk::Ack { seq: None })),
            Rpc::ItemText {
                thread_id,
                item_id,
                from,
            } => {
                let (tx, rx) = oneshot::channel();
                self.inner.ctx.send(
                    thread_id,
                    ActorMsg::ProjectedItemText {
                        item_id,
                        from,
                        reply: tx,
                    },
                );
                return Box::pin(async move {
                    rx.await.unwrap_or_else(|_| {
                        Err(RpcError::new(
                            ErrorCode::Unavailable,
                            "thread actor stopped",
                        ))
                    })
                });
            }
            Rpc::ProjectList => {
                let this = self.clone();
                return Box::pin(async move {
                    let threads = this.all_threads().await?;
                    let mine: std::collections::HashSet<ProjectId> = threads
                        .iter()
                        .filter(|t| visible.contains(&t.thread_id))
                        .filter_map(|t| t.project_id)
                        .collect();
                    let projects = this.inner.ctx.store.projects().await.map_err(internal)?;
                    Ok(RpcOk::Projects {
                        projects: projects
                            .into_iter()
                            .filter(|p| mine.contains(&p.project_id))
                            .collect(),
                    })
                });
            }
            Rpc::BlobPut {
                data_base64,
                mime,
                thread_id: Some(thread_id),
            } => {
                let this = self.clone();
                let bytes = (data_base64.len() / 4 * 3) as u64;
                let rpc = Rpc::BlobPut {
                    data_base64,
                    mime,
                    thread_id: Some(thread_id),
                };
                let conn = conn.clone();
                return Box::pin(async move {
                    let limit = this.upload_limit().await;
                    if let Some(trust) = this.trust().concrete() {
                        trust.note_upload(&principal, bytes, limit)?;
                    }
                    let r = this.route_call(&conn, op_id, rpc).await?;
                    this.member_input(&principal, thread_id);
                    if let Some(trust) = this.trust().concrete() {
                        trust.audit(
                            &principal,
                            AuditAction::Uploaded,
                            Some(thread_id),
                            None,
                            Some(format!("{bytes} bytes")),
                        );
                    }
                    Ok(r)
                });
            }
            _ => {}
        }
        // Prompts check the member's quota before the actor sees them.
        let turn = match &rpc {
            Rpc::TurnSend { thread_id, .. } => Some((*thread_id, AuditAction::Prompted)),
            Rpc::TurnSteer { thread_id, .. } | Rpc::QueueSendNow { thread_id, .. } => {
                Some((*thread_id, AuditAction::Steered))
            }
            _ => None,
        };
        if let Some((t, _)) = turn
            && let Err(e) = trust.check_turn_quota(&principal, t)
        {
            return ready(Err(e));
        }
        let audited = match &rpc {
            Rpc::TurnStop { .. } | Rpc::TaskStop { .. } => Some(AuditAction::Stopped),
            Rpc::RequestAnswer { answer, .. } => Some(match answer {
                RequestAnswer::Approval {
                    decision:
                        ApprovalDecision::Accept
                        | ApprovalDecision::AcceptForSession
                        | ApprovalDecision::AcceptAlways,
                    ..
                } => AuditAction::Approved,
                RequestAnswer::Approval { .. } => AuditAction::Declined,
                RequestAnswer::Input { .. } | RequestAnswer::Elicitation { .. } => {
                    AuditAction::Answered
                }
            }),
            Rpc::CommentAdd { .. } => Some(AuditAction::Commented),
            Rpc::QueueEdit { .. } | Rpc::QueueRemove { .. } | Rpc::QueueReorder { .. } => {
                Some(AuditAction::QueueEdited)
            }
            _ => turn.map(|(_, a)| a),
        };
        let target = match &rpc {
            Rpc::RequestAnswer { request_id, .. } => Some(request_id.to_string()),
            _ => None,
        };
        let filter = match &rpc {
            Rpc::ThreadList { .. } => Filter::Threads,
            Rpc::ThreadSearch { .. } => Filter::Search,
            Rpc::PtyList => Filter::Ptys,
            _ => Filter::None,
        };
        let fut = self.route_call(conn, op_id, rpc);
        let this = self.clone();
        Box::pin(async move {
            let r = match fut.await {
                Ok(r) => r,
                Err(e) => {
                    // Refusals from the thread (the steer rule for answers, ...) are audited
                    // like `authorize` refusals.
                    if e.code == ErrorCode::Forbidden
                        && let Some(trust) = this.trust().concrete()
                    {
                        trust.audit(
                            &principal,
                            AuditAction::Forbidden,
                            thread,
                            target.clone(),
                            Some(e.message.chars().take(120).collect()),
                        );
                    }
                    return Err(e);
                }
            };
            let dir = this.trust();
            let Some(trust) = dir.concrete() else {
                return Err(RpcError::new(ErrorCode::Forbidden, "not shared"));
            };
            if let Some((t, _)) = turn {
                trust.note_turn(principal.id, t);
            }
            if let Some(action) = audited {
                trust.audit(&principal, action, thread, target, None);
            }
            Ok(match (filter, r) {
                (
                    Filter::Threads,
                    RpcOk::ThreadPage {
                        threads,
                        next_cursor,
                    },
                ) => RpcOk::ThreadPage {
                    threads: threads
                        .into_iter()
                        .filter(|t| visible.contains(&t.thread_id))
                        .collect(),
                    next_cursor,
                },
                (Filter::Search, RpcOk::SearchResults { hits }) => RpcOk::SearchResults {
                    hits: hits
                        .into_iter()
                        .filter(|h| visible.contains(&h.thread_id))
                        .collect(),
                },
                (Filter::Ptys, RpcOk::Ptys { ptys }) => RpcOk::Ptys {
                    ptys: ptys
                        .into_iter()
                        // Agent terminals only: `thread_of` is `None` for the owner's own
                        // shells, whatever thread they were opened beside.
                        .filter(|p| {
                            this.inner.ctx.pty.thread_of(p.pty_id).is_some_and(|t| {
                                Some(t) == p.thread_id
                                    && visible.contains(&t)
                                    && trust.share(t).pty_view
                            })
                        })
                        .collect(),
                },
                (_, r) => r,
            })
        })
    }

    /// Routes an authorized call to its handler.
    fn route_call(
        &self,
        conn: &Arc<ConnShared>,
        op_id: Option<OpId>,
        rpc: Rpc,
    ) -> BoxFuture<'static, Result<RpcOk, RpcError>> {
        let ready =
            |r: Result<RpcOk, RpcError>| -> BoxFuture<'static, _> { Box::pin(async move { r }) };
        let ctx = &self.inner.ctx;
        let ask = |thread_id: ThreadId, make: Box<dyn FnOnce(oneshot::Sender<_>) -> ActorMsg>| {
            let (tx, rx) = oneshot::channel();
            ctx.send(thread_id, make(tx));
            Box::pin(async move {
                rx.await.unwrap_or_else(|_| {
                    Err(RpcError::new(
                        ErrorCode::Unavailable,
                        "thread actor stopped",
                    ))
                })
            }) as BoxFuture<'static, _>
        };
        match rpc {
            Rpc::Subscribe {
                thread_id,
                from_seq,
            } => {
                let sink = self.thread_outbox(conn, thread_id, from_seq.unwrap_or_default());
                ask(
                    thread_id,
                    Box::new(move |reply| ActorMsg::Subscribe {
                        sink,
                        from_seq,
                        reply: Some(reply),
                    }),
                )
            }
            Rpc::Unsubscribe { thread_id } => {
                let had = conn
                    .threads
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&thread_id)
                    .is_some();
                if had {
                    ctx.send(thread_id, ActorMsg::Unsubscribe { conn_id: conn.id });
                }
                ready(Ok(RpcOk::Ack { seq: None }))
            }
            Rpc::ItemText {
                thread_id,
                item_id,
                from,
            } => ask(
                thread_id,
                Box::new(move |reply| ActorMsg::ItemText {
                    item_id,
                    from,
                    reply,
                }),
            ),
            rpc if route(&rpc) == Route::Actor => {
                let thread_id = rpc.thread_id().expect("thread-scoped call");
                let principal = conn.principal.clone();
                ask(
                    thread_id,
                    Box::new(move |reply| ActorMsg::Call {
                        principal,
                        op_id,
                        rpc,
                        reply,
                    }),
                )
            }
            Rpc::ShellSubscribe => {
                let this = self.clone();
                let conn = conn.clone();
                Box::pin(async move { this.shell_subscribe(&conn).await })
            }
            Rpc::ThreadCreate {
                project_id,
                title,
                selection,
                worktree,
            } => {
                let this = self.clone();
                let principal = conn.principal.clone();
                Box::pin(async move {
                    this.create_thread(principal, op_id, title, selection, project_id, worktree)
                        .await
                })
            }
            Rpc::ThreadFork { thread_id, item_id } => {
                let this = self.clone();
                let principal = conn.principal.clone();
                Box::pin(
                    async move { this.fork_thread(principal, op_id, thread_id, item_id).await },
                )
            }
            Rpc::ThreadAside { thread_id, text } => {
                let this = self.clone();
                Box::pin(async move { this.thread_aside(thread_id, text).await })
            }
            Rpc::ThreadList {
                project_id,
                include_archived,
                cursor,
                limit,
            } => {
                let store = ctx.store.clone();
                Box::pin(async move {
                    let page = store
                        .thread_list(ThreadListQuery {
                            project_id,
                            include_archived,
                            cursor,
                            limit: limit.unwrap_or(100).clamp(1, 500),
                        })
                        .await
                        .map_err(|e| match e {
                            StoreError::Invalid(m) => RpcError::new(ErrorCode::InvalidArgument, m),
                            e => internal(e),
                        })?;
                    Ok(RpcOk::ThreadPage {
                        threads: page.threads,
                        next_cursor: page.next_cursor,
                    })
                })
            }
            Rpc::ThreadHistory {
                thread_id,
                before_ordinal,
                limit,
            } => {
                let store = ctx.store.clone();
                Box::pin(async move {
                    let (mut items, has_more_before) = store
                        .history(thread_id, before_ordinal, limit.clamp(1, 500))
                        .await
                        .map_err(internal)?;
                    crate::actor::task::slim_for_open(&mut items);
                    Ok(RpcOk::History {
                        items,
                        has_more_before,
                    })
                })
            }
            Rpc::SettingsGet { scope } => {
                let this = self.clone();
                Box::pin(async move { this.settings_doc(scope).await })
            }
            Rpc::SettingsSet { scope, key, value } => {
                let this = self.clone();
                let principal = conn.principal.clone();
                Box::pin(
                    async move { this.settings_set(principal, op_id, scope, key, value).await },
                )
            }
            Rpc::SettingsTrustRepo { project_id, sha256 } => {
                let this = self.clone();
                let principal = conn.principal.clone();
                Box::pin(async move {
                    this.settings_trust_repo(principal, op_id, project_id, sha256)
                        .await
                })
            }
            Rpc::HarnessList => ready(Ok(RpcOk::Harnesses {
                harnesses: self.harness_infos(),
            })),
            Rpc::ProjectCreate { path, name } => {
                let this = self.clone();
                let principal = conn.principal.clone();
                Box::pin(async move { this.create_project(principal, op_id, path, name).await })
            }
            Rpc::ProjectRename { project_id, name } => {
                let this = self.clone();
                let principal = conn.principal.clone();
                Box::pin(async move {
                    this.rename_project(principal, op_id, project_id, name)
                        .await
                })
            }
            Rpc::ProjectDelete { project_id } => {
                let this = self.clone();
                let principal = conn.principal.clone();
                Box::pin(async move { this.delete_project(principal, op_id, project_id).await })
            }
            Rpc::ProjectList => {
                let store = ctx.store.clone();
                Box::pin(async move {
                    Ok(RpcOk::Projects {
                        projects: store.projects().await.map_err(internal)?,
                    })
                })
            }
            Rpc::GitCheckpoints { thread_id } => {
                let this = self.clone();
                Box::pin(async move {
                    let Some((_, cwd)) = this.git_dir(thread_id).await? else {
                        return Ok(RpcOk::Checkpoints {
                            checkpoints: Vec::new(),
                        });
                    };
                    Ok(RpcOk::Checkpoints {
                        checkpoints: this.inner.ctx.git.checkpoints(&cwd, thread_id).await?,
                    })
                })
            }
            Rpc::GitDiff { thread_id, target } => {
                let this = self.clone();
                Box::pin(async move { this.git_diff(thread_id, target).await })
            }
            Rpc::FileRead {
                thread_id,
                path,
                max_bytes,
            } => {
                let this = self.clone();
                let owner = conn.principal.is_owner();
                Box::pin(async move {
                    // Threads without a project read from their scratch directory.
                    let root = match this.git_dir(thread_id).await? {
                        Some((_, root)) => root,
                        None => {
                            let snap = this
                                .inner
                                .ctx
                                .store
                                .snapshot(
                                    thread_id,
                                    SnapshotWindow {
                                        max_items: 0,
                                        max_bytes: 0,
                                    },
                                )
                                .await
                                .map_err(internal)?
                                .ok_or_else(|| {
                                    RpcError::new(ErrorCode::NotFound, "no such thread")
                                })?;
                            this.inner.ctx.thread_cwd(&snap.thread).await
                        }
                    };
                    // The owner may also open what agents link to elsewhere in their home
                    // (Antigravity's artifacts, other checkouts), credentials excepted.
                    let (extra, deny) = match (owner, std::env::var_os("HOME")) {
                        (true, Some(home)) => {
                            crate::files::owner_read_dirs(std::path::Path::new(&home))
                        }
                        _ => (Vec::new(), Vec::new()),
                    };
                    let file = tokio::task::spawn_blocking(move || {
                        crate::files::read_in(&root, &extra, &deny, &path, max_bytes)
                    })
                    .await
                    .map_err(internal)??;
                    Ok(RpcOk::File { file })
                })
            }
            rpc @ (Rpc::PtyOpen { .. }
            | Rpc::PtyAttach { .. }
            | Rpc::PtyInput { .. }
            | Rpc::PtyResize { .. }
            | Rpc::PtyClose { .. }
            | Rpc::PtyList
            | Rpc::ForwardList) => {
                let this = self.clone();
                let conn = conn.clone();
                Box::pin(async move { this.terminal_call(&conn, op_id, rpc).await })
            }
            Rpc::ThreadSearch { query, limit, .. } => {
                let store = ctx.store.clone();
                Box::pin(async move {
                    let hits = store
                        .search(query, limit.unwrap_or(30))
                        .await
                        .map_err(internal)?;
                    Ok(RpcOk::SearchResults { hits })
                })
            }
            Rpc::BlobPut { data_base64, .. } => {
                let store = ctx.store.clone();
                Box::pin(async move {
                    if data_base64.len() > crate::upload::MAX_INLINE / 3 * 4 + 4 {
                        return Err(RpcError::new(
                            ErrorCode::InvalidArgument,
                            "inline uploads are limited to 256 KiB; use an upload channel",
                        ));
                    }
                    let bytes = crate::upload::decode_base64(&data_base64)?;
                    let blob = store.blob_put(bytes).await.map_err(internal)?;
                    Ok(RpcOk::Blob { blob })
                })
            }
            Rpc::SettingsSchema => ready(Ok(RpcOk::SettingsSchema {
                settings: settings::schema(),
            })),
            Rpc::Diagnostics => {
                let this = self.clone();
                Box::pin(async move {
                    Ok(RpcOk::Diagnostics {
                        report: this.diagnostics().await,
                    })
                })
            }
            rpc @ (Rpc::AccountList
            | Rpc::AccountAdd { .. }
            | Rpc::AccountRemove { .. }
            | Rpc::AccountSignInStart { .. }
            | Rpc::AccountSignInComplete { .. }
            | Rpc::AccountUsage { .. }
            | Rpc::ModelList { .. }
            | Rpc::TurnUsageLimit { .. }) => {
                let this = self.clone();
                let principal = conn.principal.clone();
                Box::pin(async move { this.account_call(principal, op_id, rpc).await })
            }
            rpc @ (Rpc::McpList
            | Rpc::McpSecretList
            | Rpc::McpAdd { .. }
            | Rpc::McpRemove { .. }
            | Rpc::McpSignInStart { .. }
            | Rpc::McpSignInComplete { .. }
            | Rpc::McpImport { .. }
            | Rpc::McpSecretSet { .. }
            | Rpc::McpTransferKey
            | Rpc::McpExport { .. }
            | Rpc::McpImportBundle { .. }) => {
                let this = self.clone();
                let principal = conn.principal.clone();
                // M5 §3.6: a client on the relay cannot take the loopback redirect.
                let redirect = self
                    .mcp()
                    .redirect_for(&conn.peer, crate::relay::oauth_redirect(self));
                Box::pin(async move { this.mcp_call(principal, op_id, rpc, redirect).await })
            }
            other => ready(Err(RpcError::unimplemented(&other))),
        }
    }

    /// `pty.*` and `forward.list` (SPEC §8). Opening or attaching creates a viewer on the
    /// calling connection, whose loop opens the PTY channel named in the reply.
    async fn terminal_call(
        &self,
        conn: &Arc<ConnShared>,
        op_id: Option<OpId>,
        rpc: Rpc,
    ) -> Result<RpcOk, RpcError> {
        use crate::pty::ops::Done;
        let Some(pty) = self.terminals() else {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "terminals are not available on this daemon",
            ));
        };
        let key = op_id.filter(|_| rpc.is_mutation());
        let principal = conn.principal.id;
        if let Some(op_id) = key {
            let done = self
                .inner
                .pty_ops
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(principal, op_id, std::time::Instant::now());
            match done {
                // The shell is already running: this connection attaches to it instead of
                // spawning a second one.
                Some(Done::Opened(pty_id)) => {
                    return self
                        .terminal_run(conn, pty, Rpc::PtyAttach { pty_id })
                        .await;
                }
                Some(Done::Reply(r)) => return *r,
                None => {}
            }
        }
        let opening = matches!(rpc, Rpc::PtyOpen { .. });
        let result = self.terminal_run(conn, pty, rpc).await;
        if let Some(op_id) = key {
            let done = match &result {
                Ok(RpcOk::Pty { pty }) if opening => Done::Opened(pty.pty_id),
                r => Done::Reply(Box::new(r.clone())),
            };
            self.inner
                .pty_ops
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put(principal, op_id, done, std::time::Instant::now());
        }
        result
    }

    async fn terminal_run(
        &self,
        conn: &Arc<ConnShared>,
        pty: &PtyManager,
        rpc: Rpc,
    ) -> Result<RpcOk, RpcError> {
        let view = |viewer: crate::pty::Viewer,
                    snapshot: Option<crate::pty::ScreenSnapshot>|
         -> Result<RpcOk, RpcError> {
            let channel_id = tandem_proto::ChannelId::new();
            let info = pty.info(viewer.pty_id(), channel_id).map_err(pty_error)?;
            conn.pty_views
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(PendingView {
                    channel_id,
                    viewer,
                    snapshot,
                });
            conn.pty_pending
                .store(true, std::sync::atomic::Ordering::Release);
            conn.wake.notify_one();
            Ok(RpcOk::Pty { pty: info })
        };
        match rpc {
            Rpc::PtyOpen {
                thread_id,
                cwd,
                cols,
                rows,
            } => {
                let fallback = match thread_id {
                    Some(t) => self.git_dir(t).await?.map(|(_, cwd)| cwd),
                    None => None,
                };
                let cwd = crate::pty::resolve_cwd(cwd.as_deref(), fallback)
                    .map_err(|m| RpcError::new(ErrorCode::InvalidArgument, m))?;
                let viewer = pty
                    .spawn_viewer(
                        PtySpec {
                            thread_id,
                            cwd,
                            cols,
                            rows,
                            command: None,
                            env: Vec::new(),
                            agent: false,
                        },
                        conn.wake.clone(),
                    )
                    .map_err(pty_error)?;
                view(viewer, None)
            }
            Rpc::PtyAttach { pty_id } => {
                let (snapshot, viewer) = pty
                    .viewer(pty_id, conn.wake.clone(), true)
                    .map_err(pty_error)?;
                view(viewer, snapshot)
            }
            Rpc::PtyInput { pty_id, data } => {
                pty.write(pty_id, data.as_bytes()).map_err(pty_error)?;
                Ok(RpcOk::Ack { seq: None })
            }
            Rpc::PtyResize { pty_id, cols, rows } => {
                pty.resize(pty_id, cols, rows).map_err(pty_error)?;
                Ok(RpcOk::Ack { seq: None })
            }
            Rpc::PtyClose { pty_id } => {
                pty.close(pty_id).await.map_err(pty_error)?;
                Ok(RpcOk::Ack { seq: None })
            }
            Rpc::PtyList => Ok(RpcOk::Ptys {
                ptys: pty.infos(None),
            }),
            Rpc::ForwardList => Ok(RpcOk::Forwards {
                forwards: pty.forwards(),
            }),
            other => Err(RpcError::unimplemented(&other)),
        }
    }

    async fn diagnostics(&self) -> tandem_proto::DiagnosticsReport {
        let home = self
            .inner
            .home
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let checks = match home {
            Some(paths) => {
                let path = crate::user_path::effective().into_string().ok();
                crate::doctor::checks(&paths, path.as_deref())
                    .await
                    .into_iter()
                    .map(|c| tandem_proto::DiagnosticCheck {
                        name: c.name,
                        ok: c.ok,
                        detail: c.detail,
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        let hub = &self.inner.hub_metrics;
        let actors = &self.inner.ctx.metrics;
        let counters = BTreeMap::from([
            ("hub.merges".to_owned(), hub.merges.load(Ordering::Relaxed)),
            (
                "hub.resyncs".to_owned(),
                hub.resyncs.load(Ordering::Relaxed),
            ),
            (
                "hub.collapses".to_owned(),
                hub.collapses.load(Ordering::Relaxed),
            ),
            (
                "actor.loads".to_owned(),
                actors.loads.load(Ordering::Relaxed),
            ),
            (
                "actor.unloads".to_owned(),
                actors.unloads.load(Ordering::Relaxed),
            ),
        ]);
        tandem_proto::DiagnosticsReport {
            daemon_version: env!("CARGO_PKG_VERSION").into(),
            daemon_id: self.inner.config.daemon_id.clone(),
            uptime_ms: self.inner.started.elapsed().as_millis() as u64,
            loaded_threads: self.loaded_threads() as u32,
            connections: self.inner.connections.load(Ordering::Relaxed) as u32,
            checks,
            counters,
            log_tail: crate::logring::tail(100),
        }
    }

    fn harness_infos(&self) -> Vec<HarnessInfo> {
        self.inner
            .ctx
            .harnesses
            .iter()
            .map(|h| {
                let harness = h.harness();
                let caps = h.capabilities(&crate::actor::task::default_account(&harness));
                HarnessInfo {
                    harness,
                    installed: h.installed(),
                    version: None,
                    meets_floor: true,
                    caps: caps.names().into_iter().map(str::to_owned).collect(),
                }
            })
            .collect()
    }

    async fn shell_subscribe(&self, conn: &ConnShared) -> Result<RpcOk, RpcError> {
        let outbox = Arc::new(Mutex::new(Outbox::new(
            OutboxKind::Shell,
            Seq(0),
            self.inner.hub_metrics.clone(),
        )));
        let sink = Sink {
            conn_id: conn.id,
            principal: conn.principal.clone(),
            outbox: outbox.clone(),
            wake: conn.wake.clone(),
        };
        // Registered before the read: changes from now on queue behind the snapshot.
        let gseq = self.inner.ctx.shell.register(sink);
        // Every thread, page by page: the sidebar snapshot has no cursor of its own.
        let threads = self.all_threads().await?;
        let projects = self.inner.ctx.store.projects().await.map_err(internal)?;
        let mut change = ShellChange::Snapshot { threads, projects };
        if !conn.principal.is_owner() {
            let dir = self.trust();
            let visible = |t: ThreadId| {
                dir.concrete()
                    .is_some_and(|tr| tr.visible(conn.principal.id, t))
            };
            change = crate::projection::project_shell(&conn.principal, &change, &visible)
                .unwrap_or(ShellChange::Snapshot {
                    threads: Vec::new(),
                    projects: Vec::new(),
                });
        }
        let snapshot = encode(&ServerMsg::Shell { gseq, change });
        lock(&outbox).push_front(snapshot);
        *conn.shell.lock().unwrap_or_else(PoisonError::into_inner) = Some(outbox);
        conn.wake.notify_one();
        Ok(RpcOk::Ack { seq: None })
    }

    /// Re-sends the shell snapshot after the shell outbox overflowed.
    pub(crate) async fn shell_resnapshot(&self, conn: &ConnShared) {
        if let Err(e) = self.shell_subscribe(conn).await {
            tracing::warn!(error = %e, "shell resnapshot failed");
        }
    }

    async fn existing_receipt(
        &self,
        principal: &Principal,
        op_id: Option<OpId>,
    ) -> Result<Option<Result<RpcOk, RpcError>>, RpcError> {
        let Some(op_id) = op_id else {
            return Ok(None);
        };
        let r = self
            .inner
            .ctx
            .store
            .receipt(principal.id, op_id)
            .await
            .map_err(internal)?;
        Ok(r.as_ref().map(decode_receipt))
    }

    /// Drops receipts past their 24 h dedup window (SPEC §3); the daemon runs this hourly.
    pub async fn prune_receipts(&self) -> Result<(), RpcError> {
        let batch = CommitBatch {
            projection_ops: vec![ProjectionOp::PruneReceipts {
                before_ms: now_ms().saturating_sub(RECEIPT_TTL.as_millis() as u64),
            }],
            ..CommitBatch::default()
        };
        match self.inner.ctx.store.commit(batch).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(internal(e)),
            Err(_) => Err(RpcError::new(
                ErrorCode::Unavailable,
                "store writer stopped",
            )),
        }
    }

    /// Commits a daemon-level batch carrying the op's receipt; a duplicate answers with the
    /// stored reply instead.
    async fn commit_with_receipt(
        &self,
        mut batch: CommitBatch,
        principal: &Principal,
        op_id: Option<OpId>,
        reply: Result<RpcOk, RpcError>,
    ) -> Result<RpcOk, RpcError> {
        batch.receipt = op_id.map(|op_id| Receipt {
            principal_id: principal.id,
            op_id,
            thread_id: batch.thread_id,
            result_seq: batch.events.last().map(|e| e.seq),
            ok: reply.is_ok(),
            response: encode_receipt(&reply),
            at_ms: now_ms(),
        });
        match self.inner.ctx.store.commit(batch).await {
            Ok(Ok(_)) => reply,
            Ok(Err(StoreError::DuplicateOp(r))) => decode_receipt(&r),
            Ok(Err(e)) => Err(internal(e)),
            Err(_) => Err(RpcError::new(
                ErrorCode::Unavailable,
                "store writer stopped",
            )),
        }
    }

    /// A new thread's selection when the caller sends none: the effective `defaults.*` of
    /// its project (per-project override > trusted repo `tandem.json` > daemon > default).
    async fn default_selection(
        &self,
        project_id: Option<ProjectId>,
    ) -> Result<Selection, RpcError> {
        let eff = self
            .inner
            .ctx
            .effective_settings(project_id)
            .await
            .map_err(internal)?;
        let parse = |key: &str| -> Option<Value> { eff.get(key).filter(|v| !v.is_null()).cloned() };
        let kind: HarnessKind = parse("defaults.harness")
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or(HarnessKind::Claude);
        // ACP agents are named; take the first one this daemon runs.
        let agent = match kind {
            HarnessKind::Acp => self
                .inner
                .ctx
                .harnesses
                .iter()
                .map(|h| h.harness())
                .find(|h| h.kind == HarnessKind::Acp)
                .and_then(|h| h.agent),
            _ => None,
        };
        Ok(Selection {
            harness: HarnessRef { kind, agent },
            account_id: parse("defaults.account")
                .and_then(|v| v.as_str().and_then(|s| s.parse().ok())),
            model: parse("defaults.model").and_then(|v| v.as_str().map(str::to_owned)),
            effort: parse("defaults.effort").and_then(|v| serde_json::from_value(v).ok()),
            mode: parse("defaults.mode")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or(RuntimeMode::AutoAcceptEdits),
            interaction: InteractionMode::Default,
        })
    }

    async fn create_thread(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        title: Option<String>,
        selection: Option<Selection>,
        project_id: Option<ProjectId>,
        worktree: bool,
    ) -> Result<RpcOk, RpcError> {
        self.create_thread_with(
            principal,
            op_id,
            title,
            selection,
            project_id,
            NewWorktree::Default(worktree),
            None,
        )
        .await
    }

    /// [`Self::create_thread`] for a child thread (`delegate_task`): `parent` links it, and
    /// `worktree` may share the parent's or branch a new one from it.
    #[allow(clippy::too_many_arguments)]
    async fn create_thread_with(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        title: Option<String>,
        selection: Option<Selection>,
        project_id: Option<ProjectId>,
        worktree: NewWorktree,
        parent_thread_id: Option<ThreadId>,
    ) -> Result<RpcOk, RpcError> {
        if let Some(r) = self.existing_receipt(&principal, op_id).await? {
            return r;
        }
        let title = title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("New thread")
            .to_owned();
        if title.len() > MAX_TITLE || title.contains(['\n', '\r']) {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                format!("a title is one line of at most {MAX_TITLE} bytes"),
            ));
        }
        let mut selection = match selection {
            Some(s) => s,
            None => self.default_selection(project_id).await?,
        };
        if selection.account_id.is_none() {
            selection.account_id = self
                .inner
                .ctx
                .accounts
                .preferred_account(&selection.harness)
                .await;
        }
        let ctx = &self.inner.ctx;
        let (worktree, shared, base) = match worktree {
            NewWorktree::Default(w) => (w, None, None),
            NewWorktree::Shared(w) => (false, w, None),
            NewWorktree::Branch { base } => (true, None, base),
        };
        let forced = shared.is_some() || base.is_some();
        // Worktree per thread is opt-in per project (`worktree.per_thread`) or per call.
        let want_worktree = match project_id {
            Some(p) => {
                if ctx.project_path(p).await.is_none() {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        format!("no project {p}"),
                    ));
                }
                worktree || (!forced && ctx.worktree_settings(p).await.per_thread)
            }
            None if worktree => {
                return Err(RpcError::new(
                    ErrorCode::InvalidArgument,
                    "a worktree needs a project",
                ));
            }
            None => false,
        };
        let now = now_ms();
        let thread_id = ThreadId::new();
        let made = match project_id.filter(|_| want_worktree) {
            Some(p) => Some(
                ctx.make_worktree(thread_id, &title, p, None, base.as_deref())
                    .await?,
            ),
            None => None,
        };
        // A shared worktree is the parent's: it stays the parent's to clean up.
        let worktree = made.as_ref().map(|(w, _)| w.clone()).or(shared);
        let mut events = vec![Event::ThreadCreated {
            project_id,
            title: title.clone(),
            selection: selection.clone(),
            parent_thread_id,
        }];
        if let Some(w) = &worktree {
            events.push(Event::ThreadWorktree {
                worktree: w.clone(),
            });
        }
        let head = Seq(events.len() as u64);
        let summary = ThreadSummary {
            thread_id,
            project_id,
            title,
            status: ThreadStatus::Idle,
            selection,
            head_seq: head,
            created_ms: now,
            updated_ms: now,
            pinned_ms: None,
            archived_ms: None,
            worktree,
            parent_thread_id,
            tainted: false,
            watchers: 0,
            taint_cap: None,
            recap: None,
        };
        let events = events
            .into_iter()
            .zip(1..)
            .map(|(event, seq)| EventEnvelope {
                thread_id,
                seq: Seq(seq),
                at_ms: now,
                author: Some(principal.author()),
                op_id,
                event,
            })
            .collect();
        let batch = CommitBatch {
            thread_id: Some(thread_id),
            events,
            projection_ops: vec![ProjectionOp::UpsertThread(summary.clone())],
            ..CommitBatch::default()
        };
        let reply = Ok(RpcOk::Thread {
            thread: summary.clone(),
        });
        let r = self
            .commit_with_receipt(batch, &principal, op_id, reply)
            .await;
        let created = matches!(&r, Ok(RpcOk::Thread { thread }) if thread.thread_id == thread_id);
        if created {
            self.inner.ctx.shell.upsert(summary);
        } else if let Some((w, project)) = made {
            // The thread was not created (or a re-send raced it): drop the orphan worktree.
            crate::git::worktree::remove(ctx.git.git(), &project, Path::new(&w.path)).await;
        }
        r
    }

    async fn create_project(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        path: String,
        name: Option<String>,
    ) -> Result<RpcOk, RpcError> {
        if let Some(r) = self.existing_receipt(&principal, op_id).await? {
            return r;
        }
        // `~/code/app`, as people type it: the daemon's own home.
        let typed = path.trim();
        let expanded = match (
            typed.strip_prefix('~'),
            std::env::var_os("HOME").map(PathBuf::from),
        ) {
            (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
                home.join(rest.trim_start_matches('/'))
            }
            _ => PathBuf::from(typed),
        };
        let dir = expanded.as_path();
        if !dir.is_absolute() {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "a project path must be absolute",
            ));
        }
        let dir = std::fs::canonicalize(dir)
            .ok()
            .filter(|d| d.is_dir())
            .ok_or_else(|| {
                RpcError::new(
                    ErrorCode::InvalidArgument,
                    format!("{path} is not a directory"),
                )
            })?;
        let path = dir.to_string_lossy().into_owned();
        let store = &self.inner.ctx.store;
        if let Some(existing) = store
            .projects()
            .await
            .map_err(internal)?
            .into_iter()
            .find(|p| p.path == path)
        {
            return Ok(RpcOk::Project { project: existing });
        }
        let name = name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| path.clone());
        if name.len() > MAX_TITLE || name.contains(['\n', '\r']) {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                format!("a project name is one line of at most {MAX_TITLE} bytes"),
            ));
        }
        let project = ProjectInfo {
            project_id: ProjectId::new(),
            name,
            path,
            created_ms: now_ms(),
        };
        let batch = CommitBatch {
            projection_ops: vec![ProjectionOp::UpsertProject(project.clone())],
            ..CommitBatch::default()
        };
        let r = self
            .commit_with_receipt(
                batch,
                &principal,
                op_id,
                Ok(RpcOk::Project {
                    project: project.clone(),
                }),
            )
            .await;
        if matches!(&r, Ok(RpcOk::Project { project: p }) if p.project_id == project.project_id) {
            self.inner
                .ctx
                .shell
                .publish(ShellChange::ProjectUpsert { project });
        }
        r
    }

    async fn project(&self, project_id: ProjectId) -> Result<ProjectInfo, RpcError> {
        self.inner
            .ctx
            .store
            .projects()
            .await
            .map_err(internal)?
            .into_iter()
            .find(|p| p.project_id == project_id)
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, format!("no project {project_id}")))
    }

    async fn rename_project(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        project_id: ProjectId,
        name: String,
    ) -> Result<RpcOk, RpcError> {
        if let Some(r) = self.existing_receipt(&principal, op_id).await? {
            return r;
        }
        let name = name.trim();
        if name.is_empty() || name.len() > MAX_TITLE || name.contains(['\n', '\r']) {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                format!("a project name is one line of 1 to {MAX_TITLE} bytes"),
            ));
        }
        let project = ProjectInfo {
            name: name.to_owned(),
            ..self.project(project_id).await?
        };
        let batch = CommitBatch {
            projection_ops: vec![ProjectionOp::UpsertProject(project.clone())],
            ..CommitBatch::default()
        };
        let r = self
            .commit_with_receipt(
                batch,
                &principal,
                op_id,
                Ok(RpcOk::Project {
                    project: project.clone(),
                }),
            )
            .await;
        if r.is_ok() {
            self.inner
                .ctx
                .shell
                .publish(ShellChange::ProjectUpsert { project });
        }
        r
    }

    /// Forgets a project, its threads (archived ones too) and its own MCP servers. Files stay:
    /// the folder, and the worktrees its threads made. Refused while one of them is working.
    async fn delete_project(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        project_id: ProjectId,
    ) -> Result<RpcOk, RpcError> {
        if let Some(r) = self.existing_receipt(&principal, op_id).await? {
            return r;
        }
        self.project(project_id).await?;
        let threads: Vec<_> = self
            .all_threads()
            .await?
            .into_iter()
            .filter(|t| t.project_id == Some(project_id))
            .collect();
        // Checked for all of them first, so a refusal leaves everything in place.
        let busy: Vec<_> = threads
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    ThreadStatus::Running
                        | ThreadStatus::WaitingForApproval
                        | ThreadStatus::WaitingForInput
                )
            })
            .collect();
        if let Some(first) = busy.first() {
            let more = match busy.len() - 1 {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            return Err(RpcError::new(
                ErrorCode::Conflict,
                format!("stop the running turn first: \"{}\"{more}", first.title),
            ));
        }
        for t in &threads {
            let call = Rpc::ThreadDelete {
                thread_id: t.thread_id,
            };
            self.actor_call(principal.clone(), Some(OpId::new()), t.thread_id, call)
                .await?;
        }
        let scope = tandem_proto::McpScope::Project { project_id };
        let gw = self.mcp().clone();
        for s in gw.list().await.into_iter().filter(|s| s.scope == scope) {
            if let Err(e) = gw.remove(&s.name, scope.clone()).await {
                tracing::warn!(server = %s.name, error = %e.message, "removing a project's MCP server failed");
            }
        }
        let batch = CommitBatch {
            projection_ops: vec![ProjectionOp::DeleteProject {
                project_id,
                at_ms: now_ms(),
            }],
            ..CommitBatch::default()
        };
        let r = self
            .commit_with_receipt(batch, &principal, op_id, Ok(RpcOk::Ack { seq: None }))
            .await;
        if r.is_ok() {
            self.inner
                .ctx
                .shell
                .publish(ShellChange::ProjectRemoved { project_id });
        }
        r
    }

    /// The thread's summary and directory, when it works in a project or worktree (scratch
    /// threads have no git state).
    pub(crate) async fn git_dir(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<(ThreadSummary, PathBuf)>, RpcError> {
        let snap = self
            .inner
            .ctx
            .store
            .snapshot(
                thread_id,
                SnapshotWindow {
                    max_items: 0,
                    max_bytes: 0,
                },
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, format!("no thread {thread_id}")))?;
        let thread = snap.thread;
        if thread.worktree.is_none() && thread.project_id.is_none() {
            return Ok(None);
        }
        let cwd = self.inner.ctx.thread_cwd(&thread).await;
        Ok(Some((thread, cwd)))
    }

    /// The directory a thread's agent starts in, project or not (outside a project, the
    /// scratch directory). `None` when there is no such thread.
    pub(crate) async fn thread_dir(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<(ThreadSummary, PathBuf)>, RpcError> {
        let window = SnapshotWindow {
            max_items: 0,
            max_bytes: 0,
        };
        let Some(snap) = self
            .inner
            .ctx
            .store
            .snapshot(thread_id, window)
            .await
            .map_err(internal)?
        else {
            return Ok(None);
        };
        let cwd = self.inner.ctx.thread_cwd(&snap.thread).await;
        Ok(Some((snap.thread, cwd)))
    }

    /// The thread's newest items with a pull request link: `(text, meta)`.
    pub(crate) async fn pr_mentions(&self, thread_id: ThreadId) -> Vec<(String, String)> {
        self.inner
            .ctx
            .store
            .pr_mentions(thread_id, 200)
            .await
            .unwrap_or_default()
    }

    async fn git_diff(&self, thread_id: ThreadId, target: DiffTarget) -> Result<RpcOk, RpcError> {
        let Some((thread, cwd)) = self.git_dir(thread_id).await? else {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "this thread is not in a project",
            ));
        };
        let base = thread
            .worktree
            .as_ref()
            .and_then(|w| w.base_branch.as_deref());
        let diff = self
            .inner
            .ctx
            .git
            .diff(&cwd, thread_id, target, base)
            .await?;
        Ok(RpcOk::Diff { diff })
    }

    async fn settings_values(
        &self,
        scope: &SettingsScope,
    ) -> Result<BTreeMap<String, Value>, RpcError> {
        self.inner
            .ctx
            .store
            .settings(scope.clone())
            .await
            .map_err(internal)
    }

    async fn settings_doc(&self, scope: SettingsScope) -> Result<RpcOk, RpcError> {
        let mut daemon = self.settings_values(&SettingsScope::Daemon).await?;
        daemon.retain(|k, _| !settings::is_hidden(k));
        let (values, (effective, sources), repo) = match &scope {
            SettingsScope::Daemon => {
                let eff = settings::resolve_layers(&daemon, None, None);
                (daemon, eff, None)
            }
            SettingsScope::Project { project_id } => {
                let mut project = self.settings_values(&scope).await?;
                let repo = self.repo_settings(*project_id, &project).await;
                project.retain(|k, _| !settings::is_hidden(k));
                let trusted = repo.as_ref().filter(|r| r.trusted).map(|r| &r.values);
                let eff = settings::resolve_layers(&daemon, trusted, Some(&project));
                (project, eff, repo)
            }
        };
        Ok(RpcOk::Settings {
            settings: SettingsDoc {
                scope,
                values,
                effective,
                sources,
                repo,
            },
        })
    }

    /// The project's repo `tandem.json`, read now (SPEC §11.3).
    async fn repo_settings(
        &self,
        project_id: ProjectId,
        stored: &BTreeMap<String, Value>,
    ) -> Option<tandem_proto::RepoSettings> {
        let root = self.inner.ctx.project_path(project_id).await?;
        let stored = stored.clone();
        tokio::task::spawn_blocking(move || settings::read_repo(&root, &stored))
            .await
            .ok()
            .flatten()
    }

    /// `settings.trust_repo`: binds trust to one version of the repo `tandem.json`.
    async fn settings_trust_repo(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        project_id: ProjectId,
        sha256: Option<String>,
    ) -> Result<RpcOk, RpcError> {
        let scope = SettingsScope::Project { project_id };
        if self.existing_receipt(&principal, op_id).await?.is_some() {
            return self.settings_doc(scope).await;
        }
        if self.inner.ctx.project_path(project_id).await.is_none() {
            return Err(RpcError::new(
                ErrorCode::NotFound,
                format!("no project {project_id}"),
            ));
        }
        if let Some(h) = &sha256
            && (h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "sha256 must be 64 hex digits",
            ));
        }
        let batch = CommitBatch {
            projection_ops: vec![ProjectionOp::SetSetting {
                scope: scope.clone(),
                key: settings::REPO_TRUST_KEY.to_owned(),
                value: sha256.map(|h| Value::from(h.to_ascii_lowercase())),
                at_ms: now_ms(),
            }],
            ..CommitBatch::default()
        };
        self.commit_with_receipt(batch, &principal, op_id, Ok(RpcOk::Ack { seq: None }))
            .await?;
        self.settings_doc(scope).await
    }

    /// Accounts RPCs (SPEC §6). Add and remove answer re-sent ops from their receipts;
    /// sign-in calls are idempotent by design (a start returns the pending flow, a complete
    /// returns the flow's result), so their replies, which carry sign-in URLs, are not stored.
    async fn account_call(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        rpc: Rpc,
    ) -> Result<RpcOk, RpcError> {
        let accounts = self.accounts().clone();
        let with_receipt = matches!(rpc, Rpc::AccountAdd { .. } | Rpc::AccountRemove { .. });
        if with_receipt && let Some(stored) = self.existing_receipt(&principal, op_id).await? {
            return stored;
        }
        let reply = match rpc {
            Rpc::AccountList => accounts
                .list()
                .await
                .map(|accounts| RpcOk::Accounts { accounts }),
            Rpc::AccountAdd {
                harness,
                label,
                kind,
            } => accounts
                .add(harness, label, kind)
                .await
                .map(|account| RpcOk::Account { account }),
            Rpc::AccountRemove { account_id } => accounts
                .remove(account_id)
                .await
                .map(|()| RpcOk::Ack { seq: None }),
            Rpc::AccountSignInStart { account_id, method } => accounts
                .sign_in_start(account_id, method)
                .await
                .map(|challenge| RpcOk::SignIn { challenge }),
            Rpc::AccountSignInComplete {
                account_id,
                flow_id,
                secret,
            } => accounts
                .sign_in_complete(account_id, &flow_id, secret)
                .await
                .map(|account| RpcOk::Account { account }),
            Rpc::AccountUsage { account_id } => accounts
                .usage(account_id)
                .await
                .map(|usage| RpcOk::Usage { usage }),
            Rpc::ModelList {
                account_id,
                harness,
            } => {
                // The zero-id alias resolves against the harness the client names (M3).
                let info = accounts.info_for(account_id, harness.as_ref()).await?;
                let harness = self.inner.ctx.harness_for(&info.harness).ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::Unavailable,
                        format!(
                            "{} is not set up on this machine",
                            crate::harness::agent_name(&info.harness)
                        ),
                    )
                })?;
                harness
                    .models(&info)
                    .await
                    .map(|models| RpcOk::Models { models })
                    .map_err(|e| RpcError::new(ErrorCode::Unavailable, e.to_string()))
            }
            Rpc::TurnUsageLimit { thread_id, action } => {
                self.usage_limit_action(principal.clone(), op_id, thread_id, action)
                    .await
            }
            other => Err(RpcError::unimplemented(&other)),
        };
        if with_receipt {
            return self
                .commit_with_receipt(CommitBatch::default(), &principal, op_id, reply)
                .await;
        }
        reply
    }

    /// MCP gateway RPCs (SPEC §7). Add, remove and applied imports answer re-sent ops from
    /// their receipts; sign-in calls are idempotent (a start returns the pending flow) and
    /// carry URLs, and secret values never go near a receipt, so neither is stored.
    async fn mcp_call(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        rpc: Rpc,
        redirect: Option<String>,
    ) -> Result<RpcOk, RpcError> {
        let gw = self.mcp().clone();
        let with_receipt = matches!(
            rpc,
            Rpc::McpAdd { .. } | Rpc::McpRemove { .. } | Rpc::McpImport { dry_run: false, .. }
        );
        if with_receipt && let Some(stored) = self.existing_receipt(&principal, op_id).await? {
            return stored;
        }
        let reply = match rpc {
            Rpc::McpList => Ok(RpcOk::McpServers {
                servers: gw.list().await,
            }),
            Rpc::McpAdd {
                name,
                scope,
                transport,
            } => gw
                .add(&name, scope, transport)
                .await
                .map(|server| RpcOk::McpServer { server }),
            Rpc::McpRemove { name, scope } => gw
                .remove(&name, scope)
                .await
                .map(|()| RpcOk::Ack { seq: None }),
            Rpc::McpSignInStart { name } => gw
                .sign_in_start_with(&name, redirect)
                .await
                .map(|challenge| RpcOk::SignIn { challenge }),
            Rpc::McpSignInComplete {
                name,
                flow_id,
                callback_url,
            } => gw
                .sign_in_complete(&name, &flow_id, &callback_url)
                .await
                .map(|server| RpcOk::McpServer { server }),
            Rpc::McpImport { dry_run, trust } => gw
                .import(dry_run, &trust)
                .await
                .map(|report| RpcOk::McpImport { report }),
            Rpc::McpSecretList => gw.secret_list().await.map(|secrets| RpcOk::McpSecrets {
                secrets,
                store: gw.secrets().label().to_owned(),
            }),
            Rpc::McpSecretSet { name, value } => gw
                .secret_set(&name, value)
                .await
                .map(|()| RpcOk::Ack { seq: None }),
            // SPEC §0/§11.1 "copy MCP servers and tokens to environment X" (mcp::transfer).
            // Owner only (the Mcp category); nothing here goes near a receipt.
            Rpc::McpTransferKey => gw
                .transfer_key()
                .map(|public_key| RpcOk::McpTransferKey { public_key }),
            Rpc::McpExport { public_key, names } => {
                gw.export(&public_key, &names)
                    .await
                    .map(|(bundle, servers, skipped)| RpcOk::McpBundle {
                        bundle,
                        servers,
                        skipped,
                    })
            }
            Rpc::McpImportBundle { bundle, overwrite } => gw
                .import_bundle(&bundle, overwrite)
                .await
                .map(|servers| RpcOk::McpServers { servers }),
            other => Err(RpcError::unimplemented(&other)),
        };
        if with_receipt {
            return self
                .commit_with_receipt(CommitBatch::default(), &principal, op_id, reply)
                .await;
        }
        reply
    }

    /// Sends one call to a thread's actor and waits for its reply.
    pub(crate) async fn actor_call(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        thread_id: ThreadId,
        rpc: Rpc,
    ) -> Result<RpcOk, RpcError> {
        let (reply, rx) = oneshot::channel();
        self.inner.ctx.send(
            thread_id,
            ActorMsg::Call {
                principal,
                op_id,
                rpc,
                reply,
            },
        );
        rx.await.unwrap_or_else(|_| {
            Err(RpcError::new(
                ErrorCode::Unavailable,
                "thread actor stopped",
            ))
        })
    }

    /// "Resume at reset" / "Continue on account B" for a usage-limited run (SPEC §6). Always
    /// user-initiated; the inner calls use op ids derived from the caller's, so a re-sent
    /// action is deduplicated by the actor.
    async fn usage_limit_action(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        thread_id: ThreadId,
        action: UsageLimitAction,
    ) -> Result<RpcOk, RpcError> {
        let accounts = self.accounts().clone();
        match action {
            UsageLimitAction::CancelResume => {
                if accounts.cancel_resume(thread_id) {
                    Ok(RpcOk::Ack { seq: None })
                } else {
                    Err(RpcError::new(ErrorCode::NotFound, "no resume is armed"))
                }
            }
            UsageLimitAction::ResumeAtReset => {
                let (_, reset) = accounts.thread_limit(thread_id).ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::Conflict,
                        "the thread's last run did not end at a usage limit",
                    )
                })?;
                let reset = reset.ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::Conflict,
                        "the limit's reset time is unknown; resume by hand or continue on \
                         another account",
                    )
                })?;
                let at = reset + accounts.config().resume_slack.as_millis() as u64;
                let this = self.clone();
                // The task waits until the resume is recorded as armed: with a reset already
                // past it would otherwise fire (and clear the entry) before `arm_resume`
                // inserts it, leaving a resume reported as armed forever.
                let (armed_tx, armed_rx) = tokio::sync::oneshot::channel::<()>();
                let task = tokio::spawn(async move {
                    if armed_rx.await.is_err() {
                        return;
                    }
                    let wait = Duration::from_millis(at.saturating_sub(now_ms()));
                    tokio::time::sleep(wait).await;
                    this.accounts().resume_fired(thread_id, at);
                    let input = TurnInput {
                        text: handoff::CONTINUE.into(),
                        attachments: Vec::new(),
                    };
                    let op = resume_op(thread_id, at);
                    if let Err(e) = this
                        .actor_call(
                            principal,
                            Some(op),
                            thread_id,
                            Rpc::TurnSend { thread_id, input },
                        )
                        .await
                    {
                        tracing::warn!(%thread_id, error = %e, "resume at reset failed");
                    }
                });
                accounts.arm_resume(thread_id, at, task.abort_handle());
                let _ = armed_tx.send(());
                Ok(RpcOk::Ack { seq: None })
            }
            UsageLimitAction::ContinueOnAccount { account_id } => {
                let target = accounts.info(account_id).await?;
                let thread = self
                    .inner
                    .ctx
                    .store
                    .snapshot(
                        thread_id,
                        SnapshotWindow {
                            max_items: 1,
                            max_bytes: 0,
                        },
                    )
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no such thread"))?
                    .thread;
                let sel = thread.selection;
                if target.harness != sel.harness {
                    return Err(RpcError::new(
                        ErrorCode::InvalidArgument,
                        "that account belongs to another agent; switch the agent instead",
                    ));
                }
                let current = effective_account(sel.account_id, &sel.harness);
                if current == account_id {
                    return Err(RpcError::new(
                        ErrorCode::InvalidArgument,
                        "the thread already runs on that account",
                    ));
                }
                if matches!(
                    target.auth,
                    tandem_proto::AuthState::SignedOut | tandem_proto::AuthState::Expired
                ) {
                    return Err(RpcError::new(
                        ErrorCode::Conflict,
                        "sign in to that account first",
                    ));
                }
                if accounts.account_limited(account_id).is_some() {
                    return Err(RpcError::new(
                        ErrorCode::UsageLimit,
                        "that account is at its usage limit too",
                    ));
                }
                // Native cross-account resume is unverified everywhere (SPEC §15): the actor
                // starts a fresh session on the switch, and its first turn carries a portable
                // handoff of the history (harness::handoff).
                accounts.cancel_resume(thread_id);
                self.actor_call(
                    principal.clone(),
                    op_id,
                    thread_id,
                    Rpc::SelectAccount {
                        thread_id,
                        account_id,
                    },
                )
                .await?;
                self.actor_call(
                    principal,
                    op_id.map(|op| derived_op(op, 1)),
                    thread_id,
                    Rpc::TurnSend {
                        thread_id,
                        input: TurnInput {
                            text: handoff::CONTINUE.into(),
                            attachments: Vec::new(),
                        },
                    },
                )
                .await
            }
        }
    }

    async fn settings_set(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        scope: SettingsScope,
        key: String,
        value: Value,
    ) -> Result<RpcOk, RpcError> {
        // The reply is the resulting document, read fresh, so a re-send needs no stored copy.
        if self.existing_receipt(&principal, op_id).await?.is_some() {
            return self.settings_doc(scope).await;
        }
        let project = matches!(scope, SettingsScope::Project { .. });
        let poke_power = key == "power.keep_awake";
        settings::validate(&key, &value, project)
            .map_err(|e| RpcError::new(ErrorCode::InvalidArgument, e.to_string()))?;
        let batch = CommitBatch {
            projection_ops: vec![ProjectionOp::SetSetting {
                scope: scope.clone(),
                key,
                value: (!value.is_null()).then_some(value),
                at_ms: now_ms(),
            }],
            ..CommitBatch::default()
        };
        self.commit_with_receipt(batch, &principal, op_id, Ok(RpcOk::Ack { seq: None }))
            .await?;
        if poke_power
            && let Some(ka) = &*self
                .inner
                .keep_awake
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        {
            ka.poke();
        }
        self.settings_doc(scope).await
    }
}

/// How [`Daemon::create_thread_with`] picks the new thread's worktree.
#[derive(Debug, Clone)]
enum NewWorktree {
    /// `thread.create`: a worktree when asked or when the project makes one per thread.
    Default(bool),
    /// Work in this (the parent's) worktree, or the project checkout when `None`.
    Shared(Option<WorktreeInfo>),
    /// A fresh worktree whose branch starts at `base` (the project default when `None`).
    Branch { base: Option<String> },
}

mod auto_switch;
mod delegate;
mod messaging;

/// tandem's MCP tools reach the daemon through this (SPEC §7). Holds the daemon weakly: the
/// gateway lives inside the daemon.
struct GatewayBackend {
    daemon: Weak<Inner>,
}

impl GatewayBackend {
    fn daemon(&self) -> Result<Daemon, String> {
        self.daemon
            .upgrade()
            .map(|inner| Daemon { inner })
            .ok_or_else(|| "the daemon is shutting down".to_owned())
    }
}

impl crate::mcp::tools::TandemBackend for GatewayBackend {
    fn thread_read(
        &self,
        own: ThreadId,
        any_thread: bool,
        args: Value,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let d = self.daemon();
        Box::pin(async move {
            let d = d?;
            let store = &d.inner.ctx.store;
            let scope = move |t: ThreadId| t == own || any_thread;
            let mut out = crate::harness::handoff::thread_read::call(store, &scope, args)
                .await
                .map_err(|e| e.to_string())?;
            // Name the thread, so an agent reading another thread knows which one it got.
            if let Some(t) = out["thread_id"]
                .as_str()
                .and_then(|t| t.parse::<ThreadId>().ok())
                && let Ok(Some(snap)) = store
                    .snapshot(
                        t,
                        SnapshotWindow {
                            max_items: 1,
                            max_bytes: 0,
                        },
                    )
                    .await
            {
                out["title"] = Value::String(snap.thread.title);
            }
            Ok(out)
        })
    }

    fn approve(
        &self,
        thread_id: ThreadId,
        title: String,
        detail: Option<String>,
        owner_only: bool,
    ) -> BoxFuture<'static, bool> {
        let d = self.daemon();
        Box::pin(async move {
            let Ok(d) = d else { return false };
            let (reply, rx) = oneshot::channel();
            d.inner.ctx.send(
                thread_id,
                ActorMsg::GatewayApproval {
                    title,
                    detail,
                    owner_only,
                    reply,
                },
            );
            rx.await.unwrap_or(false)
        })
    }

    fn task_status(
        &self,
        thread_id: ThreadId,
        item_id: tandem_proto::ItemId,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let d = self.daemon();
        Box::pin(async move {
            let d = d?;
            let (reply, rx) = oneshot::channel();
            d.inner
                .ctx
                .send(thread_id, ActorMsg::TaskInfo { item_id, reply });
            if let Ok(Some(v)) = rx.await {
                return Ok(v);
            }
            let (items, _) = d
                .inner
                .ctx
                .store
                .history(thread_id, i64::MAX as u64, 500)
                .await
                .map_err(|e| e.to_string())?;
            items
                .iter()
                .find(|i| i.item_id == item_id)
                .map(|i| {
                    serde_json::json!({
                        "item_id": i.item_id,
                        "status": i.status,
                        "kind": i.kind,
                        "task_id": i.meta.task_id,
                    })
                })
                .ok_or_else(|| "no such item in this thread".to_owned())
        })
    }

    fn task_cancel(
        &self,
        thread_id: ThreadId,
        item_id: tandem_proto::ItemId,
        initiator: crate::mcp::policy::Initiator,
    ) -> BoxFuture<'static, Result<(), String>> {
        let d = self.daemon();
        Box::pin(async move {
            let d = d?;
            let principal = match (initiator.owner, initiator.principal) {
                (false, Some(id)) => Principal {
                    id,
                    kind: tandem_proto::PrincipalKind::Member,
                    name: "member".into(),
                },
                _ => d.inner.config.owner.clone(),
            };
            d.actor_call(
                principal,
                Some(OpId::new()),
                thread_id,
                Rpc::TaskStop { thread_id, item_id },
            )
            .await
            .map(|_| ())
            .map_err(|e| e.message)
        })
    }

    fn delegate(
        &self,
        parent: ThreadId,
        req: crate::mcp::tools::DelegateRequest,
        initiator: crate::mcp::policy::Initiator,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let d = self.daemon();
        Box::pin(async move { d?.delegate(parent, req, initiator).await })
    }

    fn delegated_status(
        &self,
        parent: ThreadId,
        task: ThreadId,
        wait: Option<std::time::Duration>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let d = self.daemon();
        Box::pin(async move { d?.delegated_status(parent, task, wait).await })
    }

    fn delegated_cancel(
        &self,
        parent: ThreadId,
        task: ThreadId,
    ) -> BoxFuture<'static, Result<(), String>> {
        let d = self.daemon();
        Box::pin(async move { d?.delegated_cancel(parent, task).await })
    }

    fn thread_list(
        &self,
        own: ThreadId,
        query: Option<String>,
        limit: usize,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let d = self.daemon();
        Box::pin(async move { d?.agent_thread_list(own, query, limit).await })
    }

    fn thread_send(
        &self,
        from: ThreadId,
        to: ThreadId,
        message: String,
        wait: Option<std::time::Duration>,
        initiator: crate::mcp::policy::Initiator,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let d = self.daemon();
        Box::pin(async move { d?.thread_send(from, to, message, wait, initiator).await })
    }

    fn git_read(
        &self,
        thread_id: ThreadId,
        what: crate::mcp::tools::GitRead,
    ) -> BoxFuture<'static, Result<Value, String>> {
        use crate::mcp::tools::GitRead;
        let d = self.daemon();
        Box::pin(async move {
            let d = d?;
            match what {
                GitRead::Diff(target) => match d.git_diff(thread_id, target).await {
                    Ok(RpcOk::Diff { diff }) => {
                        serde_json::to_value(diff).map_err(|e| e.to_string())
                    }
                    Ok(_) => Err("unexpected reply".into()),
                    Err(e) => Err(e.message),
                },
                GitRead::Checkpoints => {
                    let Some((_, cwd)) = d.git_dir(thread_id).await.map_err(|e| e.message)? else {
                        return Ok(Value::Array(Vec::new()));
                    };
                    let cps = d
                        .inner
                        .ctx
                        .git
                        .checkpoints(&cwd, thread_id)
                        .await
                        .map_err(|e| e.message)?;
                    serde_json::to_value(cps).map_err(|e| e.to_string())
                }
                GitRead::Worktree => {
                    let found = d.git_dir(thread_id).await.map_err(|e| e.message)?;
                    Ok(match found {
                        Some((thread, cwd)) => serde_json::json!({
                            "directory": cwd,
                            "worktree": thread.worktree,
                            "git": true,
                        }),
                        None => serde_json::json!({"worktree": null, "git": false}),
                    })
                }
            }
        })
    }
}

/// Which daemon-wide list a non-owner's reply is filtered to.
#[derive(Debug, Clone, Copy)]
enum Filter {
    None,
    Threads,
    Search,
    Ptys,
}

// ---- M5 trust: connections, thread events and presence for the trust track
impl Daemon {
    fn live_conns(&self) -> Vec<Arc<ConnShared>> {
        self.inner
            .conns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(Weak::upgrade)
            .collect()
    }

    /// Live connections of `principal`.
    pub(crate) fn conns_of(&self, principal: tandem_proto::PrincipalId) -> Vec<Arc<ConnShared>> {
        self.live_conns()
            .into_iter()
            .filter(|c| c.principal.id == principal)
            .collect()
    }

    /// Live owner connections (knocks go to every one of them).
    pub(crate) fn owner_conns(&self) -> Vec<Arc<ConnShared>> {
        self.live_conns()
            .into_iter()
            .filter(|c| c.principal.is_owner())
            .collect()
    }

    pub(crate) fn is_online(&self, principal: tandem_proto::PrincipalId) -> bool {
        !self.conns_of(principal).is_empty()
    }

    pub(crate) fn push_direct(&self, conn: &ConnShared, msg: ServerMsg) {
        conn.push_direct(msg);
    }

    pub(crate) fn shell_publish(&self, change: ShellChange) {
        self.inner.ctx.shell.publish(change);
    }

    /// Ends every connection of `principal` with a GOAWAY.
    pub(crate) fn close_principal(
        &self,
        principal: tandem_proto::PrincipalId,
        reason: tandem_proto::GoawayReason,
        message: &str,
    ) {
        for c in self.conns_of(principal) {
            c.push_direct(ServerMsg::Goaway(tandem_proto::Goaway {
                reason,
                min_client: None,
                message: Some(message.to_owned()),
            }));
        }
    }

    /// Hands a pending connection its enrollment, then asks it to reconnect with the new psk.
    pub(crate) fn enrolled(
        &self,
        pending: tandem_proto::PrincipalId,
        enrollment: tandem_proto::Enrollment,
    ) {
        for c in self.conns_of(pending) {
            c.push_direct(ServerMsg::Enrolled(enrollment.clone()));
            c.push_direct(ServerMsg::Goaway(tandem_proto::Goaway {
                reason: tandem_proto::GoawayReason::Reconnect,
                min_client: None,
                message: Some("enrolled; reconnect with the device key".into()),
            }));
        }
    }

    /// Stops `principal`'s streams of `thread` (its membership ended).
    pub(crate) fn evict(&self, principal: tandem_proto::PrincipalId, thread: ThreadId) {
        for c in self.conns_of(principal) {
            let had = c
                .threads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&thread)
                .is_some();
            if had {
                self.inner
                    .ctx
                    .send(thread, ActorMsg::Unsubscribe { conn_id: c.id });
            }
        }
    }

    /// Commits trust events (`member.*`, `thread.pty_view`) to a thread's log, attributed to
    /// `by`. A thread that is gone is only logged.
    pub(crate) async fn thread_events(&self, thread: ThreadId, by: &Principal, events: Vec<Event>) {
        let (tx, rx) = oneshot::channel();
        self.inner.ctx.send(
            thread,
            ActorMsg::TrustEvents {
                principal: by.clone(),
                events,
                reply: tx,
            },
        );
        match rx.await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::debug!(%thread, error = %e, "trust events not recorded"),
            Err(_) => tracing::debug!(%thread, "thread actor stopped before trust events"),
        }
    }

    /// A non-owner put text or files where the agent reads them outside the actor's own calls
    /// (an attachment): the thread is tainted with the author's cap.
    pub(crate) fn member_input(&self, principal: &Principal, thread: ThreadId) {
        let Some(cap) = self.trust().turn_cap(principal.id, thread) else {
            return;
        };
        self.inner.ctx.send(thread, ActorMsg::Taint { cap });
    }

    /// `quota.upload_mib_per_day` in bytes (`None` = unlimited).
    pub(crate) async fn upload_limit(&self) -> Option<u64> {
        let v = self
            .settings_values(&SettingsScope::Daemon)
            .await
            .ok()
            .and_then(|m| m.get("quota.upload_mib_per_day").cloned());
        let mib = match v.as_ref().and_then(Value::as_str) {
            Some("unlimited") => return None,
            Some(n) => n.parse::<u64>().unwrap_or(256),
            None => 256,
        };
        Some(mib << 20)
    }

    /// Every thread (archived too), page by page.
    async fn all_threads(&self) -> Result<Vec<ThreadSummary>, RpcError> {
        let mut threads = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .inner
                .ctx
                .store
                .thread_list(ThreadListQuery {
                    include_archived: true,
                    limit: 500,
                    cursor,
                    ..ThreadListQuery::default()
                })
                .await
                .map_err(internal)?;
            threads.extend(page.threads);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(threads),
            }
        }
    }

    /// Sends a session's presence list to everyone subscribed to it.
    pub(crate) fn broadcast_presence(
        &self,
        thread: ThreadId,
        peers: Vec<tandem_proto::PresencePeer>,
    ) {
        let bytes = encode(&ServerMsg::Presence {
            thread_id: thread,
            peers,
        });
        for c in self.live_conns() {
            let outbox = c
                .threads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&thread)
                .cloned();
            if let Some(outbox) = outbox {
                lock(&outbox).push_encoded(
                    bytes.clone(),
                    None,
                    Some(crate::hub::Collapse::Presence),
                );
                c.wake.notify_one();
            }
        }
    }

    /// Expires stale presence entries every few seconds while any exist.
    pub(crate) fn start_presence_ticker(&self) {
        let dir = self.trust();
        let Some(trust) = dir.concrete() else { return };
        if trust
            .presence
            .ticker
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let Some(inner) = weak.upgrade() else { return };
                let daemon = Daemon { inner };
                let dir = daemon.trust();
                let Some(trust) = dir.concrete() else { return };
                for (thread, peers) in trust.presence.prune(crate::trust::now_ms()) {
                    daemon.broadcast_presence(thread, peers);
                }
                if trust.presence.is_empty() {
                    trust
                        .presence
                        .ticker
                        .store(false, std::sync::atomic::Ordering::Release);
                    return;
                }
            }
        });
    }
}
