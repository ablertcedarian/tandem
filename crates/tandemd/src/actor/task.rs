//! The task around [`decide`](super::decide): load and recover a thread, commit each decision
//! before publishing it, coalesce live deltas, run harness effects, and unload when idle.
//!
//! Ordering guarantees, all from this task being the thread's only writer:
//! - a durable event reaches subscribers only after the transaction holding it committed;
//! - deltas of an item are published after its `item.started` (committed first) and before its
//!   `item.completed` (pending deltas are flushed ahead of every durable publish);
//! - between two inputs the store's head equals the actor's head, so a subscribe can read the
//!   store and then register without missing or duplicating anything.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tandem_proto::{
    AccountInfo, AccountKind, AuthState, ErrorCode, Event, EventEnvelope, ItemId, ItemSnapshot,
    NoticeLevel, OpId, Principal, PrincipalId, ProjectId, Rpc, RpcError, RpcOk, RunId, Seq,
    ServerMsg, ThreadId, ThreadSnapshot, ThreadStatus, ThreadSummary, WorktreeInfo,
};
use tandem_store::{
    ChunkPolicy, CommitBatch, ProjectionOp, Receipt, SnapshotWindow, Store, StoreError,
    finalize_item,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep_until;

use super::ring::LiveRing;
use super::shim::{Ledger, ReplayFilter};
use super::{
    ActiveRun, COALESCE_TICK, Decision, GitOutcome, Input, LIVE_RING_IDLE_BYTES,
    LIVE_RING_STREAMING_BYTES, LiveDelta, LiveItem, SessionPhase, ThreadState, UNLOAD_AFTER,
    decide, recover, revert_plan_for, rewind_plan,
};
use crate::accounts::lease::LeaseGuard;
use crate::accounts::{Accounts, default_account_id, effective_account};
use crate::git::{GitConfig, GitService, Repo, checkpoint, worktree};
use crate::harness::{
    AdapterEvent, Caps, Harness, HarnessError, NativeKey, RollbackPlan, SandboxProfile,
    SessionCommand, SessionHandle, SessionSpec, ShimInfo, ShimResume, ShimSnapshot, TurnSpec,
};
use crate::hub::{ShellHub, Sink, encode};
use crate::mcp::McpGateway;
use crate::outbox::Effect;
use crate::pty::PtyService;

/// Replay from the log only when the gap is at most this many events and
/// [`REPLAY_MAX_BYTES`]; past either a snapshot is smaller. Both stay well under the outbox caps
/// (2,000 frames, 8 MiB): a catch-up that overflowed its fresh outbox would RESYNC to the same
/// cursor and loop forever.
pub const REPLAY_MAX: u64 = 1_000;
pub const REPLAY_MAX_BYTES: usize = 4 * 1024 * 1024;
/// In-progress text longer than this is not inlined in snapshots or catch-up; clients see
/// `text_len` (or the next delta's offset) disagree and fetch it with `item.text`.
pub const LIVE_TEXT_INLINE: usize = 256 * 1024;

/// Longest item title sent when a thread opens (command titles repeat the whole script).
pub const OPEN_TITLE_MAX: usize = 200;

/// Slims items for a thread open or a history page: finished tool output goes out empty (its
/// `text_len` stays, and clients fetch it with `item.text` when the row is drawn) and long
/// titles are cut. Most of a long thread's bytes are tool output nobody expands; over a slow
/// SSH link those bytes are most of what makes opening a thread slow.
pub fn slim_for_open(items: &mut [tandem_proto::ItemSnapshot]) {
    use tandem_proto::{ItemKind, ItemStatus};
    for item in items {
        let tool = matches!(
            item.kind,
            ItemKind::ToolCall
                | ItemKind::Command
                | ItemKind::FileChange
                | ItemKind::McpToolCall
                | ItemKind::WebSearch
        );
        if tool && item.status != ItemStatus::InProgress {
            item.text = String::new();
        }
        if let Some(title) = item.meta.title.as_mut()
            && title.len() > OPEN_TITLE_MAX
        {
            let mut end = OPEN_TITLE_MAX;
            while !title.is_char_boundary(end) {
                end -= 1;
            }
            title.truncate(end);
            title.push('…');
        }
    }
}
/// Adapter events already waiting are decided together and committed as one batch (each commit
/// costs a transaction and its WAL pages, however small).
const ADAPTER_BATCH: usize = 256;
/// A detached session gets this long to exit after `Close` before its handle is dropped.
const DETACHED_CLOSE: Duration = Duration::from_secs(30);
/// Re-sent ops answered from memory without a store read; older ones fall back to receipts.
const RECENT_OPS: usize = 1_024;
/// How long a recap waits for the agent's model list before it uses the default model.
const RECAP_MODELS: Duration = Duration::from_secs(30);
/// Commit latency samples kept for the metrics endpoint and benches.
const LATENCY_SAMPLES: usize = 100_000;

/// Operational knobs. Defaults follow the SPEC; tests and benches shorten them.
#[derive(Debug, Clone)]
pub struct ActorConfig {
    /// Close a harness session this long after its thread went quiet. Long by default: a warm
    /// session keeps the provider's prompt cache.
    pub session_idle_close: Duration,
    pub unload_after: Duration,
    pub chunk_policy: ChunkPolicy,
    pub snapshot_window: SnapshotWindow,
    /// Working directory for threads without a project (the daemon sets the owner's home).
    pub scratch_cwd: PathBuf,
    /// Worktrees, checkpoint time boxes, git process cap (SPEC §8).
    pub git: GitConfig,
    /// Attachments are written here as `<sha256>/<name>` before a turn reaches the harness.
    pub attachments_dir: PathBuf,
    /// Fixed working directory for title sessions (`harness::title`); `None` leaves threads
    /// untitled (tests with scripted harnesses, `--no-drivers`).
    pub titles_cwd: Option<PathBuf>,
    /// Quiet time after a run before the thread's recap is written (`harness::recap`), so a
    /// back-and-forth gets one recap, not one per turn. Off without `titles_cwd`.
    pub recap_delay: Duration,
}

impl Default for ActorConfig {
    fn default() -> Self {
        Self {
            session_idle_close: Duration::from_secs(300),
            unload_after: UNLOAD_AFTER,
            chunk_policy: ChunkPolicy::default(),
            snapshot_window: SnapshotWindow::default(),
            scratch_cwd: std::env::temp_dir(),
            git: GitConfig::default(),
            attachments_dir: std::env::temp_dir().join("tandem-attachments"),
            titles_cwd: None,
            recap_delay: Duration::from_secs(10),
        }
    }
}

/// Counters and samples the actors share with the daemon.
#[derive(Debug, Default)]
pub struct ActorMetrics {
    /// Microseconds from handing a batch to the writer until its commit reply.
    pub commit_us: Mutex<VecDeque<u32>>,
    pub loads: std::sync::atomic::AtomicU64,
    pub unloads: std::sync::atomic::AtomicU64,
}

impl ActorMetrics {
    fn record_commit(&self, d: Duration) {
        let mut v = self
            .commit_us
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if v.len() == LATENCY_SAMPLES {
            v.pop_front();
        }
        v.push_back(d.as_micros().min(u128::from(u32::MAX)) as u32);
    }

    pub fn commit_samples(&self) -> Vec<u32> {
        self.commit_us
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }
}

/// Shared services every actor uses.
#[derive(Clone)]
pub struct ActorContext {
    pub store: Store,
    pub harnesses: Vec<Arc<dyn Harness>>,
    pub pty: Arc<dyn PtyService>,
    pub shell: Arc<ShellHub>,
    /// Account environments, session leases and usage meters (SPEC §6).
    pub accounts: Arc<Accounts>,
    /// MCP gateway: session endpoints, turn bindings (SPEC §7).
    pub mcp: Arc<McpGateway>,
    pub registry: Arc<Registry>,
    pub metrics: Arc<ActorMetrics>,
    pub config: ActorConfig,
    pub git: Arc<GitService>,
    // ---- M5 trust
    /// The daemon's trust directory: callers' caps, projection scopes, known secrets.
    pub trust: crate::trust::TrustSlot,
}

impl std::fmt::Debug for ActorContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActorContext")
            .field("store", &self.store)
            .field(
                "harnesses",
                &self
                    .harnesses
                    .iter()
                    .map(|h| h.harness())
                    .collect::<Vec<_>>(),
            )
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl ActorContext {
    pub fn harness_for(&self, h: &tandem_proto::HarnessRef) -> Option<Arc<dyn Harness>> {
        self.harnesses.iter().find(|x| &x.harness() == h).cloned()
    }

    /// Routes `msg` to the thread's actor, loading it first if needed.
    pub fn send(&self, thread_id: ThreadId, msg: ActorMsg) {
        self.registry.send(self, thread_id, msg);
    }

    pub async fn project_path(&self, project_id: ProjectId) -> Option<PathBuf> {
        match self.store.projects().await {
            Ok(projects) => projects
                .into_iter()
                .find(|p| p.project_id == project_id)
                .map(|p| PathBuf::from(p.path)),
            Err(e) => {
                tracing::warn!(error = %e, "reading projects failed");
                None
            }
        }
    }

    /// Where a thread's harness runs: its worktree, else its project, else the scratch dir.
    pub async fn thread_cwd(&self, summary: &ThreadSummary) -> PathBuf {
        if let Some(w) = &summary.worktree {
            return PathBuf::from(&w.path);
        }
        if let Some(p) = summary.project_id
            && let Some(path) = self.project_path(p).await
        {
            return path;
        }
        self.config.scratch_cwd.clone()
    }

    /// Effective settings for work in a project: per-project override > trusted repo
    /// `tandem.json` > daemon > default. Without a project, daemon > default.
    pub async fn effective_settings(
        &self,
        project_id: Option<ProjectId>,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, tandem_store::StoreError>
    {
        let daemon = self
            .store
            .settings(tandem_proto::SettingsScope::Daemon)
            .await?;
        let Some(project_id) = project_id else {
            return Ok(crate::settings::resolve_layers(&daemon, None, None).0);
        };
        let scope = tandem_proto::SettingsScope::Project { project_id };
        let project = self.store.settings(scope).await?;
        // A trusted repo `tandem.json` sits between the daemon and the per-project overrides.
        let repo = match self.project_path(project_id).await {
            Some(root) => {
                let stored = project.clone();
                tokio::task::spawn_blocking(move || crate::settings::read_repo(&root, &stored))
                    .await
                    .ok()
                    .flatten()
                    .filter(|r| r.trusted)
            }
            None => None,
        };
        Ok(crate::settings::resolve_layers(
            &daemon,
            repo.as_ref().map(|r| &r.values),
            Some(&project),
        )
        .0)
    }

    /// Effective `worktree.*` settings of a project (project > repo > daemon > default).
    pub async fn worktree_settings(&self, project_id: ProjectId) -> WorktreeSettings {
        let eff = self
            .effective_settings(Some(project_id))
            .await
            .unwrap_or_else(|_| crate::settings::resolve_layers(&Default::default(), None, None).0);
        let text = |k: &str| eff.get(k).and_then(|v| v.as_str()).map(str::to_owned);
        WorktreeSettings {
            per_thread: eff
                .get("worktree.per_thread")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            branch_prefix: text("worktree.branch_prefix").unwrap_or_default(),
            setup_script: text("worktree.setup_script").filter(|s| !s.trim().is_empty()),
        }
    }

    /// Creates a worktree for `thread` off its project's checkout and starts the project's
    /// setup script in it (the thread's first turn waits for the script).
    pub async fn make_worktree(
        &self,
        thread: ThreadId,
        title: &str,
        project_id: ProjectId,
        branch: Option<&str>,
        base: Option<&str>,
    ) -> Result<(WorktreeInfo, PathBuf), RpcError> {
        let project = self.project_path(project_id).await.ok_or_else(|| {
            RpcError::new(ErrorCode::NotFound, format!("no project {project_id}"))
        })?;
        let settings = self.worktree_settings(project_id).await;
        let info = worktree::create(
            self.git.git(),
            worktree::CreateRequest {
                project: &project,
                thread,
                title,
                prefix: &settings.branch_prefix,
                branch,
                base,
                root: &self.config.git.worktrees_dir,
            },
        )
        .await
        .map_err(|e| match e {
            worktree::WorktreeError::Git(g) => RpcError::new(ErrorCode::Internal, g.to_string()),
            e => RpcError::new(ErrorCode::InvalidArgument, e.to_string()),
        })?;
        if let Some(script) = settings.setup_script {
            self.git
                .start_setup(thread, script, PathBuf::from(&info.path), project.clone());
        }
        Ok((info, project))
    }
}

/// The `worktree.*` settings in effect for a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSettings {
    pub per_thread: bool,
    pub branch_prefix: String,
    pub setup_script: Option<String>,
}

/// One capture on the thread's capture lane (SPEC §8; T3 runs one per thread too,
/// `CheckpointCaptureService.ts`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum CaptureJob {
    /// Before a turn: setup script, then checkpoint 0 or the turn's start snapshot.
    Start { run_id: RunId, ordinal: u32 },
    /// After a turn: checkpoint `ordinal` (`turn`: the run reached the harness).
    End {
        run_id: RunId,
        ordinal: u32,
        turn: bool,
        log: checkpoint::TurnLog,
    },
}

#[derive(Debug)]
struct CaptureDone {
    inputs: Vec<Input>,
    /// The start snapshot for the next `End` (replaces the held one).
    turn_start: Option<String>,
}

pub type Reply = oneshot::Sender<Result<RpcOk, RpcError>>;

#[derive(Debug)]
pub enum ActorMsg {
    /// Only loads the actor (startup re-attach of shim-held sessions, SPEC §4.4).
    Wake,
    Call {
        principal: Principal,
        op_id: Option<OpId>,
        rpc: Rpc,
        reply: Reply,
    },
    /// Start (or restart) the stream for `sink.conn_id`. `reply` is `None` for resume cursors
    /// in `Hello`, which get no answer.
    Subscribe {
        sink: Sink,
        from_seq: Option<Seq>,
        reply: Option<Reply>,
    },
    Unsubscribe {
        conn_id: u64,
    },
    ItemText {
        item_id: ItemId,
        from: u64,
        reply: Reply,
    },
    /// The MCP gateway asks the thread's approvers (SPEC §7: dangerous tools and capped
    /// member turns go through tandem's approval broker). Answers `false` when declined, when
    /// the request is settled without an answer, or when no turn is running.
    GatewayApproval {
        title: String,
        detail: Option<String>,
        /// Only the owner may answer (secret release): an Approver who can read the agent's
        /// output must not be able to hand it the owner's secret.
        owner_only: bool,
        reply: oneshot::Sender<bool>,
    },
    /// An item tandem itself runs for this thread (a `delegate_task` child): started, updated
    /// and completed like a harness item, keyed by [`DELEGATE_KEY_PREFIX`].
    GatewayItem {
        event: AdapterEvent,
    },
    /// The title task finished (`Effect::GenerateTitle`).
    Title {
        title: String,
    },
    /// The thread has been quiet for `recap_delay` after a run.
    RecapDue,
    /// The recap task finished; `None` when there was nothing to do or it failed.
    Recap {
        recap: Option<tandem_proto::ThreadRecap>,
    },
    /// A sessionless `command.list` lookup finished (see `Actor::command_list_lookup`).
    HarnessCommands {
        key: CommandsKey,
        commands: Vec<tandem_proto::CommandInfo>,
    },
    /// Status of a running item for the `task_status` tool; `None` when it is not live.
    TaskInfo {
        item_id: ItemId,
        reply: oneshot::Sender<Option<serde_json::Value>>,
    },
    // ---- M5 trust
    /// `item.text` for a non-owner: the whole text redacted, then sliced (a slice redacted on
    /// its own could miss a secret cut at its start); live text only up to what is final.
    ProjectedItemText {
        item_id: ItemId,
        from: u64,
        reply: Reply,
    },
    /// Trust events to commit on this thread (`member.*`, `thread.pty_view`).
    TrustEvents {
        principal: Principal,
        events: Vec<Event>,
        reply: Reply,
    },
    /// A non-owner's attachment for this thread: taint with its author's cap.
    Taint {
        cap: tandem_proto::TurnCap,
    },
}

impl ActorMsg {
    fn fail(self, err: RpcError) {
        match self {
            Self::Call { reply, .. }
            | Self::ItemText { reply, .. }
            | Self::ProjectedItemText { reply, .. }
            | Self::TrustEvents { reply, .. } => {
                let _ = reply.send(Err(err));
            }
            Self::Subscribe {
                reply: Some(reply), ..
            } => {
                let _ = reply.send(Err(err));
            }
            // A resume cursor has nobody to answer; a RESYNC makes the client resubscribe with
            // a call, which reports the error (or succeeds once the thread reloads).
            Self::Subscribe {
                sink, reply: None, ..
            } => sink.resync(),
            Self::Wake
            | Self::Unsubscribe { .. }
            | Self::GatewayApproval { .. }
            | Self::GatewayItem { .. }
            | Self::TaskInfo { .. }
            | Self::HarnessCommands { .. }
            | Self::Taint { .. }
            | Self::Title { .. }
            | Self::RecapDue
            | Self::Recap { .. } => {}
        }
    }
}

/// Which harness and account a sessionless `command.list` lookup was for.
pub type CommandsKey = (tandem_proto::HarnessRef, Option<tandem_proto::AccountId>);

/// A `command.list` call waiting for the sessionless lookup.
struct CommandsWaiter {
    principal: Principal,
    op_id: Option<OpId>,
    rpc: Rpc,
    reply: Reply,
}

/// Loaded actors. Every send happens under the lock, and an actor retires under the same lock
/// only once its mailbox is empty, so no message can be sent to an actor that is leaving.
#[derive(Debug, Default)]
pub struct Registry {
    inner: Mutex<RegistryInner>,
}

#[derive(Debug, Default)]
struct RegistryInner {
    actors: HashMap<ThreadId, (u64, mpsc::UnboundedSender<ActorMsg>)>,
    next_gen: u64,
}

impl Registry {
    fn send(&self, ctx: &ActorContext, thread_id: ThreadId, msg: ActorMsg) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let msg = match inner.actors.get(&thread_id) {
            Some((_, tx)) => match tx.send(msg) {
                Ok(()) => return,
                Err(mpsc::error::SendError(msg)) => msg,
            },
            None => msg,
        };
        inner.next_gen += 1;
        let generation = inner.next_gen;
        let (tx, rx) = mpsc::unbounded_channel();
        // Cannot fail: we hold the receiver.
        let _ = tx.send(msg);
        inner.actors.insert(thread_id, (generation, tx));
        drop(inner);
        let ctx = ctx.clone();
        tokio::spawn(run(ctx, thread_id, generation, rx));
    }

    /// Removes the actor `generation` of `thread_id`. Unless `force`, refuses while messages
    /// are waiting (the actor serves them and tries again later).
    fn retire(
        &self,
        thread_id: ThreadId,
        generation: u64,
        rx: &mut mpsc::UnboundedReceiver<ActorMsg>,
        force: bool,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if !force && !rx.is_empty() {
            return false;
        }
        if inner
            .actors
            .get(&thread_id)
            .is_some_and(|(g, _)| *g == generation)
        {
            inner.actors.remove(&thread_id);
        }
        rx.close();
        true
    }

    pub fn loaded(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .actors
            .len()
    }

    pub fn is_loaded(&self, thread_id: ThreadId) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .actors
            .contains_key(&thread_id)
    }
}

async fn run(
    ctx: ActorContext,
    thread_id: ThreadId,
    generation: u64,
    mut rx: mpsc::UnboundedReceiver<ActorMsg>,
) {
    let failure = match Actor::load(ctx.clone(), thread_id).await {
        Ok(Some(mut actor)) => {
            ctx.metrics
                .loads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let outcome = actor.run(&mut rx, generation).await;
            ctx.metrics
                .unloads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match outcome {
                Ok(()) => return,
                Err(e) => {
                    // Subscribers would otherwise hold outboxes nobody feeds. Their resubscribe
                    // reloads the thread, whose recovery settles the interrupted run.
                    for sink in &actor.sinks {
                        sink.resync();
                    }
                    RpcError::new(
                        ErrorCode::Unavailable,
                        format!("thread is reloading after an error, retry: {e}"),
                    )
                }
            }
        }
        Ok(None) => RpcError::new(ErrorCode::NotFound, format!("no thread {thread_id}")),
        Err(e) => {
            tracing::error!(%thread_id, error = %e, "loading thread failed");
            RpcError::new(ErrorCode::Internal, format!("loading thread failed: {e}"))
        }
    };
    ctx.registry.retire(thread_id, generation, &mut rx, true);
    while let Ok(msg) = rx.try_recv() {
        msg.fail(failure.clone());
    }
}

/// The bytes a non-owner sink gets for `msg` (shared `bytes` when nothing changed).
fn project_bytes(
    principal: &Principal,
    scope: &crate::projection::ProjectionScope,
    msg: &ServerMsg,
    bytes: &bytes::Bytes,
) -> Option<bytes::Bytes> {
    match crate::projection::project(principal, scope, msg) {
        crate::projection::Projected::Same => Some(bytes.clone()),
        crate::projection::Projected::Replaced(m) => Some(encode(&m)),
        crate::projection::Projected::Drop => None,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Every attachment a prompt names must already be uploaded, with the size it claims. Checked
/// in the actor before `decide`, so the thread's calls keep their order.
pub async fn check_attachments(store: &Store, rpc: &Rpc) -> Result<(), RpcError> {
    let input = match rpc {
        Rpc::TurnSend { input, .. }
        | Rpc::TurnSteer { input, .. }
        | Rpc::QueueEdit { input, .. } => input,
        _ => return Ok(()),
    };
    for a in &input.attachments {
        let Some(hash) = parse_sha256(&a.blob.sha256) else {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "attachment hash must be 64 lowercase hex digits",
            ));
        };
        match store.blob_size(hash).await {
            Ok(Some(size)) if size == a.blob.size => {}
            Ok(Some(_)) => {
                return Err(RpcError::new(
                    ErrorCode::InvalidArgument,
                    format!("attachment {} has the wrong size", a.name),
                ));
            }
            Ok(None) => {
                return Err(RpcError::new(
                    ErrorCode::NotFound,
                    format!("attachment {} was not uploaded", a.name),
                ));
            }
            Err(e) => return Err(RpcError::new(ErrorCode::Internal, e.to_string())),
        }
    }
    Ok(())
}

/// Writes an attachment's blob to `<dir>/<sha256>/<name>` unless it is already there. The
/// directory name is the content hash, so an existing file is never stale.
pub async fn materialize_attachment(store: &Store, path: &std::path::Path) -> std::io::Result<()> {
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        return Ok(());
    }
    let hash = path
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .and_then(parse_sha256)
        .ok_or_else(|| std::io::Error::other("attachment path has no hash directory"))?;
    let bytes = store
        .blob_get(hash)
        .await
        .map_err(std::io::Error::other)?
        .ok_or_else(|| std::io::Error::other("attachment blob is missing"))?;
    let dir = path.parent().expect("checked above");
    tokio::fs::create_dir_all(dir).await?;
    // Unique per call: two actors sending the same file at once must not share a temp file.
    // The final name is content-addressed, so whichever rename lands last replaces identical
    // bytes atomically.
    static NEXT_TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{}-{n}", std::process::id()));
    let written = async {
        tokio::fs::write(&tmp, &bytes).await?;
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    written
}

/// 64 lowercase hex digits → 32 bytes.
pub fn parse_sha256(s: &str) -> Option<[u8; 32]> {
    if !crate::actor::is_sha256_hex(s) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        let hex = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(hex, 16).ok()?;
    }
    Some(out)
}

/// Capabilities of the selected harness for the selected account (SPEC §5: orchestration
/// reads caps, so they follow every harness or account switch).
pub async fn selected_caps(ctx: &ActorContext, selection: &tandem_proto::Selection) -> Caps {
    let Some(harness) = ctx.harness_for(&selection.harness) else {
        return Caps::default();
    };
    let account = match selection.account_id {
        Some(id) => ctx
            .accounts
            .info_for(id, Some(&selection.harness))
            .await
            .unwrap_or_else(|_| default_account(&selection.harness)),
        None => default_account(&selection.harness),
    };
    harness.capabilities(&account)
}

/// The account a session runs as when the thread names none: account 0, the harness's own
/// login (SPEC §6), with a stable id per harness.
pub fn default_account(harness: &tandem_proto::HarnessRef) -> AccountInfo {
    AccountInfo {
        account_id: default_account_id(harness),
        harness: harness.clone(),
        label: "default".into(),
        kind: AccountKind::Subscription,
        auth: AuthState::Unknown,
        identity: None,
        is_default: true,
    }
}

struct Actor {
    ctx: ActorContext,
    state: ThreadState,
    sinks: Vec<Sink>,
    ring: LiveRing,
    session: Option<SessionHandle>,
    opening: Option<oneshot::Receiver<OpenResult>>,
    /// Single-writer lease on the live session's native id (SPEC §6); dropped only once the
    /// process is gone.
    lease: Option<LeaseGuard>,
    /// Keeps the port scan running while the session is open (SPEC §8 agent ports).
    port_watch: Option<crate::pty::PortWatchGuard>,
    /// Commands decided while the session was still opening, sent in order once it is open.
    pending_cmds: Vec<SessionCommand>,
    /// Live text not yet published, merged per item.
    coalesce: Vec<LiveDelta>,
    last_flush: Instant,
    coalesce_at: Option<Instant>,
    chunk_at: Option<Instant>,
    idle_close_at: Option<Instant>,
    last_activity: Instant,
    recent_ops: HashMap<(PrincipalId, OpId), Result<RpcOk, RpcError>>,
    recent_order: VecDeque<(PrincipalId, OpId)>,
    /// Where the harness runs (worktree, project or scratch dir).
    cwd: PathBuf,
    /// The repository at `cwd` when the thread has a project or worktree there.
    repo: Option<Repo>,
    /// The capture running now; harness commands wait for it.
    capture: Option<oneshot::Receiver<CaptureDone>>,
    /// Which job `capture` is, and how to abandon it (a run that ended before its turn
    /// started no longer needs its start snapshot).
    capture_running: Option<(CaptureJob, tokio::task::AbortHandle)>,
    capture_jobs: VecDeque<CaptureJob>,
    /// The current turn's start snapshot, for its end checkpoint's second parent.
    turn_start: Option<String>,
    /// Token generation of the session's MCP endpoints, revoked when the session goes.
    mcp_generation: Option<u64>,
    /// Gateway approvals waiting for an answer, by the request's native key.
    gateway_waiters: HashMap<NativeKey, oneshot::Sender<bool>>,
    /// Gateway requests only the owner may answer.
    gateway_owner_only: std::collections::HashSet<NativeKey>,
    next_gateway_key: u64,
    /// The open session runs under a shim: where, and what of its output is committed.
    shim: Option<ShimTrack>,
    /// A shim that outlived the previous daemon, to re-attach when the actor starts.
    reattach: Option<tandem_store::ShimRow>,
    /// The open in flight is a re-attach (its failure settles the run as interrupted).
    reattaching: bool,
    /// The socket of the shim being re-attached: retired if the re-attach fails (review A6).
    reattach_socket: Option<PathBuf>,
    /// Drops replayed output the store already holds, after a re-attach.
    replay: Option<ReplayFilter>,
    /// Store changes to ride on the next commit (shim records).
    pending_ops: Vec<ProjectionOp>,
    /// The selection a sessionless `command.list` lookup was started for (running or done,
    /// even when it found nothing), so `/` keystrokes do not repeat it.
    commands_lookup: Option<CommandsKey>,
    /// A recap is being written.
    recapping: bool,
    /// `command.list` calls answered when the running lookup finishes.
    commands_waiters: Vec<CommandsWaiter>,
    // ---- M5 trust
    /// Live text released to non-owner sinks so far (redacted, open tokens held back).
    member_deltas: crate::projection::DeltaProjector,
}

/// A shim-held session being tracked for re-attach (see [`super::shim`]).
struct ShimTrack {
    info: ShimInfo,
    ledger: Ledger,
    /// [`Ledger::note`] changed the ledger since the last store update (a turn completion or
    /// notice changes nothing [`Ledger::settle`] sees, and must still be persisted).
    noted: bool,
    /// The session id and driver state the store's row holds. Drivers that learn them only
    /// after the open (ACP: the `initialize` reply, the session id) are saved again when they
    /// change; a row without them cannot be re-attached.
    saved: (Option<String>, serde_json::Value),
    /// What the session runs as. The thread's selection can change before the session closes,
    /// and the row must not name an agent or account its shim does not hold.
    selection: tandem_proto::Selection,
}

impl ShimTrack {
    /// Settles the ledger after a decision and moves the offset at a quiet point; `true` when
    /// the store's copy is now stale. `queue_empty`: whether the driver has no undecided
    /// events, asked only after the offset is read.
    fn progress(
        &mut self,
        state: &ThreadState,
        snap: &ShimSnapshot,
        queue_empty: impl FnOnce() -> bool,
    ) -> bool {
        let mut changed = std::mem::take(&mut self.noted);
        changed |= self.ledger.settle(state);
        if state.live_items.is_empty() {
            // Offset first (the caller read `snap` already), then the queue: every event of
            // the lines before the offset was queued before the driver stored it.
            if queue_empty() && snap.offset >= self.ledger.offset {
                changed |= self.ledger.advance(snap.offset);
            }
        }
        changed
    }

    /// The store update the commit being built needs, if any: the whole row again when the
    /// driver's session id or re-attach state changed, else just the progress.
    fn store_op(
        &mut self,
        state: &ThreadState,
        queue_empty: impl FnOnce() -> bool,
    ) -> Option<ProjectionOp> {
        let snap = (self.info.snapshot)();
        let changed = self.progress(state, &snap, queue_empty);
        let thread_id = state.summary.thread_id;
        if self.saved.0 != snap.native_session_id || self.saved.1 != snap.driver {
            self.saved = (snap.native_session_id.clone(), snap.driver.clone());
            return Some(ProjectionOp::UpsertShim(shim_row(
                thread_id,
                &self.selection,
                &self.info,
                snap,
                &self.ledger,
            )));
        }
        changed.then(|| ProjectionOp::ShimProgress {
            thread_id,
            stdout_offset: self.ledger.offset,
            replay: self.ledger.to_json(),
            at_ms: now_ms(),
        })
    }
}

/// The store's record of a shim-held session: what a later daemon re-attaches from.
fn shim_row(
    thread_id: ThreadId,
    selection: &tandem_proto::Selection,
    info: &ShimInfo,
    snap: ShimSnapshot,
    ledger: &Ledger,
) -> tandem_store::ShimRow {
    tandem_store::ShimRow {
        thread_id,
        harness: selection.harness.clone(),
        account_id: effective_account(selection.account_id, &selection.harness),
        socket: info.socket.display().to_string(),
        shim_pid: info.shim_pid,
        child_pid: info.child_pid,
        native_session_id: snap.native_session_id,
        stdout_offset: ledger.offset,
        replay: ledger.to_json(),
        driver: snap.driver,
        updated_ms: now_ms(),
    }
}

/// Agents that load only so many MCP tools (Antigravity's Gemini: 128), which get tool search
/// instead of every server's tools when those would not fit (`mcp::search`).
fn tool_limited(h: &tandem_proto::HarnessRef) -> bool {
    matches!(
        h.kind,
        tandem_proto::HarnessKind::Gemini | tandem_proto::HarnessKind::Acp
    )
}

/// Native keys of requests the gateway opened; answers to them never reach the harness.
const GATEWAY_KEY_PREFIX: &str = "tandem-gateway:";
/// Native keys of items tandem runs itself (`ActorMsg::GatewayItem`), followed by the child
/// thread id.
pub const DELEGATE_KEY_PREFIX: &str = "tandem-delegate:";

/// The actor's memory may be ahead of the store, so it must unload.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Fatal(String);

#[derive(Debug, thiserror::Error)]
enum CommitError {
    /// The op's receipt already existed (a re-send raced the original).
    #[error("op already applied")]
    Duplicate(Box<Receipt>),
    #[error("{0}")]
    Fatal(String),
}

impl Actor {
    async fn load(ctx: ActorContext, thread_id: ThreadId) -> Result<Option<Self>, StoreError> {
        let Some(snap) = ctx
            .store
            .snapshot(
                thread_id,
                SnapshotWindow {
                    max_items: 1,
                    max_bytes: 0,
                },
            )
            .await?
        else {
            return Ok(None);
        };
        let caps = selected_caps(&ctx, &snap.thread.selection).await;
        let mut state = ThreadState::new(snap.thread, caps);
        state.chunk_policy = ctx.config.chunk_policy;
        // Scratch threads never checkpoint: their directory is not a project the user chose.
        let in_project = state.summary.worktree.is_some() || state.summary.project_id.is_some();
        // The two store reads and the two git processes (rev-parse, checkpoint refs) overlap:
        // serially they added up on every uncached thread switch (docs/perf/integration-perf.md).
        let git = async {
            let cwd = ctx.thread_cwd(&state.summary).await;
            let (repo, records) = if in_project {
                ctx.git.repo_and_records(&cwd, thread_id).await
            } else {
                (None, None)
            };
            (cwd, repo, records)
        };
        let (
            in_progress,
            last_usage,
            last_outcome,
            natives,
            handoff,
            shim_row,
            (cwd, repo, records),
        ) = tokio::join!(
            ctx.store.in_progress_items(thread_id),
            ctx.store.last_run_usage(thread_id),
            ctx.store.last_run_outcome(thread_id),
            ctx.store.native_sessions(thread_id),
            ctx.store.handoff(thread_id),
            ctx.store.shim(thread_id),
            git
        );
        let (in_progress, last_usage, natives, shim_row) =
            (in_progress?, last_usage?, natives?, shim_row?);
        for r in natives {
            let key = (r.harness, r.account_id);
            if let Some(at) = r.fork_at {
                state.native_forks.insert(key.clone(), at);
            }
            state.native_sessions.insert(key, r.native_session_id);
        }
        // A pending fork point (a Claude revert) and a pending handoff (a switch) outlive an
        // unload or a restart.
        state.restore_native_session();
        state.handoff_from = handoff?;
        if repo.is_some() {
            state.git = true;
            if let Some(records) = records {
                state.no_turn = records
                    .iter()
                    .filter(|r| !r.turn)
                    .map(|r| r.info.ordinal)
                    .collect();
                state.turn_logs = records
                    .iter()
                    .filter(|r| !r.log.is_empty())
                    .map(|r| (r.info.ordinal, r.log.clone()))
                    .collect();
                state.checkpoints = records.into_iter().map(|r| r.info).collect();
            }
        }
        state.attachments_dir = ctx.config.attachments_dir.clone();
        state.last_usage = last_usage;
        state.last_run_outcome = last_outcome?;
        state.next_ordinal = snap
            .items
            .iter()
            .chain(&in_progress)
            .map(|i| i.ordinal + 1)
            .max()
            .unwrap_or(0);
        let now = now_ms();
        state.live_items = in_progress
            .into_iter()
            .map(|i| LiveItem {
                item_id: i.item_id,
                native: None,
                run_id: i.run_id,
                ordinal: i.ordinal,
                kind: i.kind,
                meta: i.meta,
                persisted_len: i.text.len() as u64,
                text: i.text,
                flushed_ms: now,
            })
            .collect();
        let mut actor = Self {
            ring: LiveRing::new(LIVE_RING_IDLE_BYTES),
            state,
            sinks: Vec::new(),
            session: None,
            opening: None,
            lease: None,
            port_watch: None,
            pending_cmds: Vec::new(),
            coalesce: Vec::new(),
            last_flush: Instant::now(),
            coalesce_at: None,
            chunk_at: None,
            idle_close_at: None,
            last_activity: Instant::now(),
            recent_ops: HashMap::new(),
            recent_order: VecDeque::new(),
            cwd,
            repo,
            capture: None,
            capture_running: None,
            capture_jobs: VecDeque::new(),
            turn_start: None,
            mcp_generation: None,
            gateway_waiters: HashMap::new(),
            gateway_owner_only: std::collections::HashSet::new(),
            next_gateway_key: 0,
            shim: None,
            reattach: None,
            reattaching: false,
            reattach_socket: None,
            replay: None,
            pending_ops: Vec::new(),
            commands_lookup: None,
            recapping: false,
            commands_waiters: Vec::new(),
            member_deltas: crate::projection::DeltaProjector::default(),
            ctx,
        };
        if let Some(t) = actor.ctx.trust.read().concrete() {
            t.note_worktree(thread_id, actor.cwd.clone());
        }
        if actor.state.summary.status != ThreadStatus::Idle || !actor.state.live_items.is_empty() {
            actor.rebuild_from_log().await?;
        }
        if let Some(row) = shim_row {
            if actor.can_reattach(&row).await {
                // SPEC §4.4 Startup: the CLI kept running under its shim; `run` re-attaches
                // and replays what it wrote while no daemon was attached.
                actor.prepare_reattach(&row);
                actor.reattach = Some(row);
                return Ok(Some(actor));
            }
            // Gone, or not ours to resume: retire a live one (it would keep editing the
            // worktree unsupervised, review A6) and settle below.
            tracing::info!(%thread_id, socket = %row.socket, "retiring a shim that cannot be re-attached");
            let socket = PathBuf::from(&row.socket);
            if let Err(e) = crate::harness::orphan::free_shim_socket(&socket, false).await {
                tracing::warn!(%thread_id, error = %e, "could not retire an old shim");
            }
            actor
                .pending_ops
                .push(ProjectionOp::RemoveShim { thread_id });
        }
        if actor.state.run.is_some()
            || !actor.state.live_items.is_empty()
            || !actor.state.open_requests.is_empty()
        {
            // The harness that ran it is gone, so whatever was running is settled now,
            // before anyone sees the thread.
            let before = actor.state.summary.clone();
            let d = recover(&mut actor.state, now);
            tracing::info!(%thread_id, events = d.events.len(), "settled an interrupted run");
            actor
                .commit_and_publish(d, None, None, None, before)
                .await
                .map_err(|e| StoreError::Invalid(e.to_string()))?;
        }
        if !actor.pending_ops.is_empty() {
            let batch = CommitBatch {
                projection_ops: std::mem::take(&mut actor.pending_ops),
                ..CommitBatch::default()
            };
            actor
                .commit(batch)
                .await
                .map_err(|e| StoreError::Invalid(e.to_string()))?;
        }
        Ok(Some(actor))
    }

    /// Whether the thread's persisted shim can be re-attached: its harness is still the
    /// thread's, the driver can re-attach, and the shim still answers on its socket.
    async fn can_reattach(&self, row: &tandem_store::ShimRow) -> bool {
        if row.harness != self.state.summary.selection.harness
            || self.ctx.harness_for(&row.harness).is_none()
            || self.state.deleted
        {
            return false;
        }
        tokio::net::UnixStream::connect(&row.socket).await.is_ok()
    }

    /// Restores what the replay needs before any output arrives: native keys of in-progress
    /// items and open requests, and the filter that drops what is already committed.
    fn prepare_reattach(&mut self, row: &tandem_store::ShimRow) {
        let ledger = Ledger::from_json(&row.replay);
        for (key, id, done) in &ledger.items {
            if let (Some(id), false) = (id, done)
                && let Some(item) = self.state.live_items.iter_mut().find(|i| i.item_id == *id)
            {
                item.native = Some(NativeKey(key.clone()));
            }
        }
        for (key, id, done) in &ledger.requests {
            if let (Some(id), false) = (id, done)
                && self.state.open_requests.contains_key(id)
            {
                self.state.request_keys.insert(*id, NativeKey(key.clone()));
            }
        }
        if let Some(run) = self.state.run.as_mut() {
            // The CLI had the prompt; Stop must reach it.
            run.turn_started = true;
        }
        let persisted: HashMap<ItemId, usize> = self
            .state
            .live_items
            .iter()
            .map(|i| (i.item_id, i.text.len()))
            .collect();
        self.replay = Some(ReplayFilter::new(&ledger, &persisted));
        if row.native_session_id.is_some() {
            self.state.native_session_id = row.native_session_id.clone();
        }
    }

    /// Starts re-attaching to the persisted shim (an open whose result arrives in
    /// [`Self::on_opened`]).
    fn start_reattach(&mut self, row: tandem_store::ShimRow) {
        let thread_id = self.state.summary.thread_id;
        let Some(harness) = self.ctx.harness_for(&row.harness) else {
            return;
        };
        let accounts = self.ctx.accounts.clone();
        let selection = self.state.summary.selection.clone();
        let mcp = self.ctx.mcp.open_session(
            thread_id,
            self.state.summary.project_id,
            selection.mode,
            tool_limited(&row.harness),
        );
        let (mcp_generation, mcp) = match mcp {
            Some((g, endpoints)) => (Some(g), endpoints),
            None => (None, Vec::new()),
        };
        self.mcp_generation = mcp_generation;
        let resume = row.native_session_id.clone();
        let mut spec = SessionSpec {
            thread_id,
            account: crate::harness::AccountEnv {
                account_id: row.account_id,
                home: crate::harness::AccountHome::Default,
                env: Vec::new(),
            },
            cwd: self.cwd.clone(),
            model: selection.model.clone(),
            effort: selection.effort,
            mode: selection.mode,
            interaction: selection.interaction,
            mcp,
            sandbox: SandboxProfile::default(),
            resume: resume.clone(),
            fork_at: None,
        };
        let from = ShimResume {
            socket: PathBuf::from(&row.socket),
            offset: row.stdout_offset,
            native_session_id: row.native_session_id.clone(),
            driver: row.driver.clone(),
        };
        self.state.session = SessionPhase::Opening;
        // The conversation is running in the shim: an exit now is not a failed resume.
        self.state.session_started = true;
        self.reattaching = true;
        self.reattach_socket = Some(from.socket.clone());
        let account_id = selection.account_id;
        let harness_ref = selection.harness.clone();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let opened = async {
                let acct = accounts
                    .session_env(account_id, &harness_ref, thread_id, resume.as_deref())
                    .await?;
                spec.account = acct.env;
                Ok((harness.reattach(spec, from).await?, acct.lease))
            }
            .await;
            if opened.is_err() {
                accounts.session_ended(thread_id);
            }
            let _ = tx.send(opened);
        });
        self.opening = Some(rx);
    }

    /// The session that just opened runs under a shim: remember it durably (SPEC §4.4).
    fn track_shim(&mut self, ledger: Option<Ledger>) {
        let thread_id = self.state.summary.thread_id;
        let selection = &self.state.summary.selection;
        let Some(info) = self
            .ctx
            .harness_for(&selection.harness)
            .and_then(|h| h.shim_info(thread_id))
        else {
            self.shim = None;
            return;
        };
        let snap = (info.snapshot)();
        let ledger = ledger.unwrap_or_else(|| Ledger::new(snap.offset));
        let saved = (snap.native_session_id.clone(), snap.driver.clone());
        self.pending_ops.push(ProjectionOp::UpsertShim(shim_row(
            thread_id, selection, &info, snap, &ledger,
        )));
        self.shim = Some(ShimTrack {
            info,
            ledger,
            noted: false,
            saved,
            selection: selection.clone(),
        });
    }

    /// The tracked shim session is over (closed, exited, detached).
    fn untrack_shim(&mut self) {
        self.replay = None;
        if self.shim.take().is_some() {
            self.pending_ops.push(ProjectionOp::RemoveShim {
                thread_id: self.state.summary.thread_id,
            });
        }
    }

    /// Ledger bookkeeping for the commit being built: settles started items/requests, moves the
    /// offset at quiet points, and adds the store update when anything changed.
    fn shim_progress(&mut self, ops: &mut Vec<ProjectionOp>) {
        ops.append(&mut self.pending_ops);
        let Some(track) = self.shim.as_mut() else {
            return;
        };
        let session = self.session.as_ref();
        ops.extend(track.store_op(&self.state, || {
            session.is_some_and(SessionHandle::queue_empty)
        }));
    }

    /// Rebuilds the run, open requests and queue from the event log. Only needed for a thread
    /// that was busy when the previous process stopped.
    async fn rebuild_from_log(&mut self) -> Result<(), StoreError> {
        let thread_id = self.state.summary.thread_id;
        let mut after = Seq(0);
        loop {
            let page = self
                .ctx
                .store
                .events_after(thread_id, after, 1_000, 4 << 20)
                .await?;
            for env in &page.events {
                after = env.seq;
                match &env.event {
                    Event::RunStarted {
                        run_id,
                        initiator,
                        effective_mode,
                        ..
                    } => {
                        self.state.run = Some(ActiveRun {
                            run_id: *run_id,
                            ordinal: 0,
                            initiator: initiator.clone(),
                            effective_mode: *effective_mode,
                            started_ms: env.at_ms,
                            turn_started: false,
                            dispatched: true,
                            usage: None,
                            stopped_by: None,
                            checkpoint: None,
                            spec: None,
                            handoff: None,
                            resume_retried: false,
                            turns: crate::git::checkpoint::TurnLog::default(),
                        });
                    }
                    Event::RunCompleted { run_id, .. } => {
                        if self.state.active_run() == Some(*run_id) {
                            self.state.run = None;
                        }
                    }
                    Event::RequestOpened { request } => {
                        self.state
                            .open_requests
                            .insert(request.request_id, request.clone());
                    }
                    Event::RequestResolved { request_id, .. } => {
                        self.state.open_requests.remove(request_id);
                    }
                    Event::QueueChanged { queue } => self.state.queue = queue.clone(),
                    _ => {}
                }
            }
            if !page.more {
                return Ok(());
            }
        }
    }

    async fn run(
        &mut self,
        rx: &mut mpsc::UnboundedReceiver<ActorMsg>,
        generation: u64,
    ) -> Result<(), Fatal> {
        let thread_id = self.state.summary.thread_id;
        if let Some(row) = self.reattach.take() {
            self.start_reattach(row);
        }
        loop {
            self.flush_pending_ops().await?;
            let unload_at = (self.last_activity + self.ctx.config.unload_after).into();
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(msg) => self.on_msg(msg).await?,
                    None => return Ok(()),
                },
                ev = next_event(&mut self.session) => self.on_adapter(ev).await?,
                opened = opened(&mut self.opening) => self.on_opened(opened).await?,
                done = captured(&mut self.capture) => self.on_captured(done).await?,
                () = sleep_opt(self.coalesce_at) => self.flush_deltas(),
                () = sleep_opt(self.chunk_at) => {
                    self.chunk_at = None;
                    self.step(Input::Tick, None).await?;
                }
                () = sleep_opt(self.idle_close_at) => {
                    self.idle_close_at = None;
                    self.step(Input::IdleClose, None).await?;
                }
                () = sleep_until(unload_at) => {
                    self.prune_sinks();
                    if self.can_unload() && self.ctx.registry.retire(thread_id, generation, rx, false) {
                        tracing::debug!(%thread_id, "unloaded idle thread");
                        return Ok(());
                    }
                    self.last_activity = Instant::now();
                }
            }
        }
    }

    /// Commits shim bookkeeping that no event carried (a session that ended between commits
    /// must not leave its row behind for the next load to re-attach to).
    async fn flush_pending_ops(&mut self) -> Result<(), Fatal> {
        if self.pending_ops.is_empty() {
            return Ok(());
        }
        let batch = CommitBatch {
            projection_ops: std::mem::take(&mut self.pending_ops),
            ..CommitBatch::default()
        };
        self.commit(batch).await.map_err(|e| Fatal(e.to_string()))
    }

    fn can_unload(&self) -> bool {
        self.sinks.is_empty()
            && self.session.is_none()
            && self.opening.is_none()
            && self.capture.is_none()
            && self.capture_jobs.is_empty()
            && self.commands_waiters.is_empty()
            && self.state.is_quiet()
    }

    async fn on_msg(&mut self, msg: ActorMsg) -> Result<(), Fatal> {
        self.last_activity = Instant::now();
        match msg {
            ActorMsg::Call {
                principal,
                op_id,
                rpc,
                reply,
            } => {
                if let Some(op) = op_id {
                    if let Some(r) = self.recent_ops.get(&(principal.id, op)) {
                        let _ = reply.send(r.clone());
                        return Ok(());
                    }
                    match self.ctx.store.receipt(principal.id, op).await {
                        Ok(Some(receipt)) => {
                            let _ = reply.send(decode_receipt(&receipt));
                            return Ok(());
                        }
                        Ok(None) => {}
                        Err(e) => {
                            let _ = reply.send(Err(RpcError::new(
                                ErrorCode::Internal,
                                format!("receipt lookup failed: {e}"),
                            )));
                            return Ok(());
                        }
                    }
                }
                if let Err(e) = check_attachments(&self.ctx.store, &rpc).await {
                    let _ = reply.send(Err(e));
                    return Ok(());
                }
                if let Rpc::RequestAnswer { request_id, .. } = &rpc
                    && !principal.is_owner()
                    && self
                        .state
                        .request_keys
                        .get(request_id)
                        .is_some_and(|k| self.gateway_owner_only.contains(k))
                {
                    let _ = reply.send(Err(RpcError::new(
                        ErrorCode::Forbidden,
                        "only the owner can answer this request",
                    )));
                    return Ok(());
                }
                if matches!(rpc, Rpc::CommandList { .. })
                    && self.state.commands.is_empty()
                    && self.state.session != SessionPhase::Open
                {
                    // `/` before the first turn: ask the harness for the account's commands
                    // instead of waiting for a session to report them. The lookup runs off the
                    // actor (it may start an app-server); the call is answered when it ends.
                    let key = (
                        self.state.summary.selection.harness.clone(),
                        self.state.summary.selection.account_id,
                    );
                    let waiter = CommandsWaiter {
                        principal,
                        op_id,
                        rpc,
                        reply,
                    };
                    if self.commands_lookup.as_ref() != Some(&key) {
                        self.commands_lookup = Some(key.clone());
                        self.commands_waiters.push(waiter);
                        self.command_list_lookup(key);
                        return Ok(());
                    }
                    if !self.commands_waiters.is_empty() {
                        self.commands_waiters.push(waiter);
                        return Ok(());
                    }
                    // Looked up already for this selection and found nothing.
                    let CommandsWaiter {
                        principal,
                        op_id,
                        rpc,
                        reply,
                    } = waiter;
                    return self.command_call(principal, op_id, rpc, reply).await;
                }
                self.command_call(principal, op_id, rpc, reply).await
            }
            ActorMsg::Subscribe {
                sink,
                from_seq,
                reply,
            } => {
                let r = self.subscribe(sink, from_seq).await;
                if let Some(reply) = reply {
                    let _ = reply.send(r);
                }
                Ok(())
            }
            ActorMsg::Wake => Ok(()),
            ActorMsg::Unsubscribe { conn_id } => {
                self.sinks.retain(|s| s.conn_id != conn_id);
                self.viewers_changed();
                Ok(())
            }
            ActorMsg::ItemText {
                item_id,
                from,
                reply,
            } => {
                let _ = reply.send(self.item_text(item_id, from).await);
                Ok(())
            }
            ActorMsg::GatewayApproval {
                title,
                detail,
                owner_only,
                reply,
            } => {
                self.gateway_approval(title, detail, owner_only, reply)
                    .await
            }
            ActorMsg::GatewayItem { event } => self.step(Input::Adapter(event), None).await,
            ActorMsg::Title { title } => self.step(Input::TitleGenerated { title }, None).await,
            ActorMsg::RecapDue => {
                self.refresh_recap();
                Ok(())
            }
            ActorMsg::Recap { recap } => {
                self.recapping = false;
                if let Some(recap) = recap
                    && !self.state.deleted
                {
                    self.step(Input::Recapped { recap }, None).await?;
                    // A run that ended meanwhile found this one in progress.
                    self.refresh_recap();
                }
                Ok(())
            }
            ActorMsg::HarnessCommands { key, commands } => {
                if self.commands_lookup.as_ref() != Some(&key) {
                    // The selection moved on; its own lookup answers its callers.
                    return Ok(());
                }
                let current = (
                    self.state.summary.selection.harness.clone(),
                    self.state.summary.selection.account_id,
                );
                if key == current && self.state.commands.is_empty() {
                    self.state.commands = commands;
                }
                for w in std::mem::take(&mut self.commands_waiters) {
                    self.command_call(w.principal, w.op_id, w.rpc, w.reply)
                        .await?;
                }
                Ok(())
            }
            ActorMsg::ProjectedItemText {
                item_id,
                from,
                reply,
            } => {
                let _ = reply.send(self.projected_item_text(item_id, from).await);
                Ok(())
            }
            ActorMsg::TrustEvents {
                principal,
                events,
                reply,
            } => {
                let call = Call {
                    principal_id: principal.id,
                    op_id: None,
                    reply,
                };
                self.step(Input::Events { principal, events }, Some(call))
                    .await
            }
            ActorMsg::Taint { cap } => self.step(Input::Taint { cap }, None).await,
            ActorMsg::TaskInfo { item_id, reply } => {
                let info = self.state.live_item(item_id).map(|i| {
                    serde_json::json!({
                        "item_id": i.item_id,
                        "status": "in_progress",
                        "kind": i.kind,
                        "task_id": i.meta.task_id,
                    })
                });
                let _ = reply.send(info);
                Ok(())
            }
        }
    }

    /// Opens a permission request on the running turn for the MCP gateway. The answer comes
    /// back as `SessionCommand::Answer` with the gateway's key, intercepted before the harness.
    async fn gateway_approval(
        &mut self,
        title: String,
        detail: Option<String>,
        owner_only: bool,
        reply: oneshot::Sender<bool>,
    ) -> Result<(), Fatal> {
        if self.state.active_run().is_none() {
            let _ = reply.send(false);
            return Ok(());
        }
        self.next_gateway_key += 1;
        let key = NativeKey(format!("{GATEWAY_KEY_PREFIX}{}", self.next_gateway_key));
        self.gateway_waiters.insert(key.clone(), reply);
        if owner_only {
            self.gateway_owner_only.insert(key.clone());
        }
        let ev = AdapterEvent::RequestOpened {
            key,
            kind: tandem_proto::RequestKind::Permission,
            title,
            detail,
            options: Vec::new(),
            questions: Vec::new(),
            full_access_override: None,
            item: None,
            raw: None,
        };
        self.step(Input::Adapter(ev), None).await
    }

    /// Drops gateway waiters whose request was settled without an answer (turn ended,
    /// withdrawn): dropping the sender declines.
    fn prune_gateway_waiters(&mut self) {
        if self.gateway_waiters.is_empty() {
            return;
        }
        let open: std::collections::HashSet<&NativeKey> =
            self.state.request_keys.values().collect();
        self.gateway_waiters.retain(|k, _| open.contains(k));
        self.gateway_owner_only.retain(|k| open.contains(k));
    }

    /// What projections for this thread's non-owner subscribers may reveal (M5 §7).
    fn projection_scope(&self) -> crate::projection::ProjectionScope {
        let known = self
            .ctx
            .trust
            .read()
            .concrete()
            .map(|t| t.known_secrets())
            .unwrap_or_default();
        crate::projection::ProjectionScope {
            worktree: Some(self.cwd.clone()),
            home: std::env::var_os("HOME").map(PathBuf::from),
            known,
        }
    }

    /// `item.text` for a non-owner (see [`ActorMsg::ProjectedItemText`]).
    async fn projected_item_text(&self, item_id: ItemId, from: u64) -> Result<RpcOk, RpcError> {
        let scope = self.projection_scope();
        let (full, text_len, complete) = match self.item_text(item_id, 0).await? {
            RpcOk::ItemText {
                text,
                text_len,
                complete,
                ..
            } => (text, text_len, complete),
            other => return Ok(other),
        };
        let (redacted, safe) = crate::projection::redact_text(&full, &scope, complete);
        let upto = if complete { redacted.len() } else { safe };
        let mut start = (from as usize).min(upto);
        while start > 0 && !redacted.is_char_boundary(start) {
            start -= 1;
        }
        Ok(RpcOk::ItemText {
            item_id,
            from: start as u64,
            text: redacted.get(start..upto).unwrap_or_default().to_owned(),
            text_len,
            complete,
        })
    }

    async fn item_text(&self, item_id: ItemId, from: u64) -> Result<RpcOk, RpcError> {
        if let Some(item) = self.state.live_item(item_id) {
            let from = from.min(item.text.len() as u64) as usize;
            let text = item.text.get(from..).ok_or_else(|| {
                RpcError::new(
                    ErrorCode::InvalidArgument,
                    "offset is inside a UTF-8 sequence",
                )
            })?;
            return Ok(RpcOk::ItemText {
                item_id,
                from: from as u64,
                text: text.to_owned(),
                text_len: item.text.len() as u64,
                complete: false,
            });
        }
        match self.ctx.store.item_text(item_id, from).await {
            Ok(Some(slice)) => Ok(RpcOk::ItemText {
                item_id,
                from: slice.text_len - slice.text.len() as u64,
                text: slice.text,
                text_len: slice.text_len,
                complete: slice.complete,
            }),
            Ok(None) => Err(RpcError::new(ErrorCode::NotFound, "no such item")),
            Err(StoreError::Invalid(m)) => Err(RpcError::new(ErrorCode::InvalidArgument, m)),
            Err(e) => Err(RpcError::new(ErrorCode::Internal, e.to_string())),
        }
    }

    async fn subscribe(&mut self, sink: Sink, from_seq: Option<Seq>) -> Result<RpcOk, RpcError> {
        // Anything coalesced so far is already in the live text a snapshot or catch-up carries.
        self.flush_deltas();
        let thread_id = self.state.summary.thread_id;
        let head = self.state.head_seq;
        self.sinks.retain(|s| s.conn_id != sink.conn_id);
        let mut frames = None;
        if let Some(after) = from_seq.filter(|s| *s <= head && head.0 - s.0 <= REPLAY_MAX) {
            frames = match self.ring.after(after, head) {
                Some(frames) => Some(frames),
                None => self.replay_from_store(after).await?,
            };
        }
        let replay = frames.is_some();
        let member = !sink.principal.is_owner();
        let scope = member.then(|| self.projection_scope());
        if let Some(frames) = frames {
            for (seq, bytes) in frames {
                match &scope {
                    None => sink.push_encoded(bytes, Some(seq), None),
                    Some(scope) => {
                        // Replayed frames are the owner's encoding: project each one.
                        let Ok(msg) = tandem_proto::codec::decode::<ServerMsg>(&bytes) else {
                            continue;
                        };
                        if let Some(b) = project_bytes(&sink.principal, scope, &msg, &bytes) {
                            sink.push_encoded(b, Some(seq), None);
                        }
                    }
                }
            }
            if let Some(scope) = &scope {
                for item in &self.state.live_items {
                    let text = self.member_deltas.released(scope, item.item_id, &item.text);
                    if !text.is_empty() && text.len() <= LIVE_TEXT_INLINE {
                        sink.push_delta(item.item_id, 0, &text);
                    }
                }
                self.sinks.push(sink);
                self.viewers_changed();
                return Ok(RpcOk::Subscribed { thread_id, replay });
            }
            // The client dropped any unconfirmed tail; hand it the live text from offset 0 (a
            // client that kept a tail sees an offset mismatch and repairs with `item.text`, as
            // does one whose text was too long to inline).
            for item in &self.state.live_items {
                if !item.text.is_empty() && item.text.len() <= LIVE_TEXT_INLINE {
                    sink.push_delta(item.item_id, 0, &item.text);
                }
            }
        } else {
            let mut snapshot = self.snapshot().await?;
            match &scope {
                None => {
                    sink.push_encoded(encode(&ServerMsg::Snapshot { snapshot }), Some(head), None)
                }
                Some(scope) => {
                    // Live items start from what the delta projector released, so its next
                    // deltas continue them exactly.
                    for item in &mut snapshot.items {
                        if let Some(live) = self.state.live_item(item.item_id)
                            && !item.text.is_empty()
                        {
                            item.text =
                                self.member_deltas.released(scope, item.item_id, &live.text);
                        }
                    }
                    let msg = ServerMsg::Snapshot { snapshot };
                    let bytes = encode(&msg);
                    if let Some(b) = project_bytes(&sink.principal, scope, &msg, &bytes) {
                        sink.push_encoded(b, Some(head), None);
                    }
                }
            }
        }
        self.sinks.push(sink);
        self.viewers_changed();
        Ok(RpcOk::Subscribed { thread_id, replay })
    }

    /// The encoded events after `after`, or `None` when they exceed [`REPLAY_MAX_BYTES`].
    async fn replay_from_store(
        &self,
        after: Seq,
    ) -> Result<Option<Vec<(Seq, bytes::Bytes)>>, RpcError> {
        let thread_id = self.state.summary.thread_id;
        let mut frames = Vec::new();
        let mut bytes = 0;
        let mut cursor = after;
        loop {
            let page = self
                .ctx
                .store
                .events_after(thread_id, cursor, 500, 4 << 20)
                .await
                .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
            for env in page.events {
                cursor = env.seq;
                let frame = encode(&ServerMsg::Event(env));
                bytes += frame.len();
                if bytes > REPLAY_MAX_BYTES {
                    return Ok(None);
                }
                frames.push((cursor, frame));
            }
            if !page.more || cursor >= self.state.head_seq {
                return Ok(Some(frames));
            }
        }
    }

    async fn snapshot(&self) -> Result<ThreadSnapshot, RpcError> {
        let thread_id = self.state.summary.thread_id;
        let stored = self
            .ctx
            .store
            .snapshot(thread_id, self.ctx.config.snapshot_window)
            .await
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "thread was deleted"))?;
        let mut items: Vec<ItemSnapshot> = stored.items;
        items.extend(self.state.live_items.iter().map(|live| {
            let mut item = live.snapshot();
            if item.text.len() > LIVE_TEXT_INLINE {
                item.text = String::new();
            }
            item
        }));
        items.sort_by_key(|i| i.ordinal);
        slim_for_open(&mut items);
        let mut open_requests: Vec<_> = self.state.open_requests.values().cloned().collect();
        open_requests.sort_by_key(|r| (r.opened_ms, r.request_id));
        Ok(ThreadSnapshot {
            thread: self.summary(),
            head_seq: self.state.head_seq,
            items,
            open_requests,
            queue: self.state.queue.clone(),
            active_run: self.state.active_run(),
            has_more_before: stored.has_more_before,
            usage: self.state.last_usage.clone(),
            last_outcome: if self.state.run.is_some() {
                None
            } else {
                self.state.last_run_outcome.clone()
            },
        })
    }

    /// The summary as clients see it (with the live watcher count).
    fn summary(&self) -> ThreadSummary {
        let mut principals: Vec<_> = self.sinks.iter().map(|s| s.principal.id).collect();
        principals.sort();
        principals.dedup();
        ThreadSummary {
            watchers: principals.len() as u32,
            head_seq: self.state.head_seq,
            ..self.state.summary.clone()
        }
    }

    fn prune_sinks(&mut self) {
        let before = self.sinks.len();
        self.sinks.retain(|s| !s.is_orphaned());
        if self.sinks.len() != before {
            self.viewers_changed();
        }
    }

    fn viewers_changed(&mut self) {
        let watchers = self.summary().watchers;
        self.state.viewers = self.sinks.len();
        if watchers != self.state.summary.watchers && !self.state.deleted {
            self.state.summary.watchers = watchers;
            self.ctx.shell.upsert(self.summary());
        }
    }

    async fn on_adapter(&mut self, ev: Option<AdapterEvent>) -> Result<(), Fatal> {
        self.last_activity = Instant::now();
        let ev = match ev {
            Some(ev) => ev,
            // The driver went away without saying how; settle as if it exited.
            None => {
                self.session = None;
                self.session_gone();
                if self.state.session == SessionPhase::Closed {
                    return Ok(());
                }
                AdapterEvent::Exited {
                    code: None,
                    signal: None,
                }
            }
        };
        let mut exited = matches!(ev, AdapterEvent::Exited { .. });
        let mut batch = Vec::new();
        if let Some(ev) = self.admit(ev) {
            batch.push(Input::Adapter(ev));
        }
        while !exited && batch.len() < ADAPTER_BATCH {
            let Some(ev) = self
                .session
                .as_mut()
                .and_then(SessionHandle::try_next_event)
            else {
                break;
            };
            exited = matches!(ev, AdapterEvent::Exited { .. });
            if let Some(ev) = self.admit(ev) {
                batch.push(Input::Adapter(ev));
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.step_all(batch, None).await?;
        if exited {
            self.session = None;
            self.session_gone();
        }
        Ok(())
    }

    /// Passes an adapter event through the replay filter (after a re-attach) and the shim
    /// ledger; `None` when the store already has it.
    fn admit(&mut self, ev: AdapterEvent) -> Option<AdapterEvent> {
        let ev = match self.replay.as_mut() {
            Some(f) => f.apply(ev)?,
            None => ev,
        };
        if let Some(track) = self.shim.as_mut() {
            track.noted |= track.ledger.note(&ev);
        }
        self.observe_account(&ev);
        self.audit_cap_denial(&ev);
        self.check_quota_at_run_end(&ev);
        Some(ev)
    }

    /// A non-owner's run that ends is checked against the member's token quota (M5 §6).
    fn check_quota_at_run_end(&self, ev: &AdapterEvent) {
        if !matches!(ev, AdapterEvent::TurnCompleted { .. }) {
            return;
        }
        let Some(run) = self.state.run.as_ref() else {
            return;
        };
        let dir = self.ctx.trust.read().clone();
        let Some(trust) = dir.concrete() else { return };
        let tokens = run.usage.as_ref().map_or(0, |u| u.input + u.output);
        trust.run_completed(&run.initiator, self.state.summary.thread_id, tokens);
    }

    /// A request the turn cap refused (the driver's notice) gets an audit row (M5 §6).
    fn audit_cap_denial(&self, ev: &AdapterEvent) {
        let AdapterEvent::Notice { message, .. } = ev else {
            return;
        };
        let Some(what) = message.strip_prefix(crate::trust::cap::DENIED_NOTICE) else {
            return;
        };
        let dir = self.ctx.trust.read().clone();
        let Some(trust) = dir.concrete() else { return };
        let actor = self
            .state
            .run
            .as_ref()
            .map(|r| r.initiator.clone())
            .unwrap_or_else(|| trust.owner().author());
        trust.audit_author(
            actor,
            tandem_proto::AuditAction::Declined,
            Some(self.state.summary.thread_id),
            None,
            Some(format!("refused by the turn cap: {what}")),
        );
    }

    /// Feeds usage meters and session leases; the account is the thread's selection (it only
    /// changes between sessions).
    fn observe_account(&mut self, ev: &AdapterEvent) {
        let selection = &self.state.summary.selection;
        let account = effective_account(selection.account_id, &selection.harness);
        if let Some(lease) = self.ctx.accounts.observe(
            self.state.summary.thread_id,
            account,
            &selection.harness,
            ev,
        ) {
            self.lease = Some(lease);
        }
    }

    /// The session's process is gone: its lease and live mark go with it.
    fn session_gone(&mut self) {
        self.untrack_shim();
        self.lease = None;
        self.port_watch = None;
        if let Some(g) = self.mcp_generation.take() {
            self.ctx.mcp.close_session(self.state.summary.thread_id, g);
        }
        self.ctx
            .accounts
            .session_ended(self.state.summary.thread_id);
    }

    async fn on_opened(
        &mut self,
        opened: Result<OpenResult, oneshot::error::RecvError>,
    ) -> Result<(), Fatal> {
        self.opening = None;
        let effect = Effect::OpenSession {
            thread_id: self.state.summary.thread_id,
        };
        match opened {
            Ok(Ok((handle, lease))) => {
                self.reattach_socket = None;
                if handle.replay_gap
                    && let Some(f) = self.replay.as_mut()
                {
                    f.after_gap();
                }
                let pid = handle.pid();
                self.session = Some(handle);
                self.lease = lease;
                self.port_watch = self.ctx.pty.watch_ports(self.state.summary.thread_id, pid);
                let ledger = if std::mem::take(&mut self.reattaching) {
                    tracing::info!(thread_id = %self.state.summary.thread_id, "re-attached a shim-held session");
                    self.ctx
                        .store
                        .shim(self.state.summary.thread_id)
                        .await
                        .ok()
                        .flatten()
                        .map(|r| Ledger::from_json(&r.replay))
                } else {
                    None
                };
                self.track_shim(ledger);
                self.step(
                    Input::EffectDone {
                        effect,
                        result: Ok(()),
                    },
                    None,
                )
                .await?;
                if self.capture.is_none() {
                    for cmd in std::mem::take(&mut self.pending_cmds) {
                        self.send_to_session(cmd).await;
                    }
                }
                Ok(())
            }
            Ok(Err(e)) if self.reattaching => self.reattach_failed(e.to_string()).await,
            Err(_) if self.reattaching => {
                self.reattach_failed("tandem hit an internal error".into())
                    .await
            }
            Ok(Err(e)) => self.open_failed(e.to_string()).await,
            Err(_) => {
                self.open_failed("tandem hit an internal error while starting it".into())
                    .await
            }
        }
    }

    /// The shim could not be re-attached after all: settle what was running as interrupted
    /// (as if no shim had survived) and forget the record.
    async fn reattach_failed(&mut self, message: String) -> Result<(), Fatal> {
        let thread_id = self.state.summary.thread_id;
        tracing::warn!(%thread_id, %message, "re-attaching the shim failed");
        self.reattaching = false;
        self.replay = None;
        self.pending_cmds.clear();
        self.state.session = SessionPhase::Closed;
        // The shim answered when the re-attach started, so its CLI is likely still running:
        // retire it, or it keeps editing the worktree unsupervised with no record left for the
        // next startup to find it by (review A6).
        if let Some(socket) = self.reattach_socket.take() {
            tracing::info!(%thread_id, socket = %socket.display(), "retiring a shim that could not be re-attached");
            tokio::spawn(async move {
                if let Err(e) = crate::harness::orphan::free_shim_socket(&socket, false).await {
                    tracing::warn!(%thread_id, error = %e, "could not retire the shim");
                }
            });
        }
        if let Some(g) = self.mcp_generation.take() {
            self.ctx.mcp.close_session(thread_id, g);
        }
        self.pending_ops
            .push(ProjectionOp::RemoveShim { thread_id });
        let before = self.state.summary.clone();
        let was_running = self.state.run.is_some();
        let mut d = recover(&mut self.state, now_ms());
        d.events.extend(lost_turn_notice(
            was_running,
            crate::harness::agent_name(&self.state.summary.selection.harness),
            &message,
        ));
        self.commit_and_publish(d, None, None, None, before)
            .await
            .map(|_| ())
            .map_err(|e| Fatal(e.to_string()))
    }

    async fn open_failed(&mut self, message: String) -> Result<(), Fatal> {
        self.pending_cmds.clear();
        let effect = Effect::OpenSession {
            thread_id: self.state.summary.thread_id,
        };
        self.step(
            Input::EffectDone {
                effect,
                result: Err(message),
            },
            None,
        )
        .await
    }

    async fn send_to_session(&mut self, mut cmd: SessionCommand) {
        if matches!(cmd, SessionCommand::SendTurn(_))
            && let Some(run) = self.state.run.as_mut()
        {
            run.dispatched = true;
            if let Some(transition) = run.handoff.take()
                && let SessionCommand::SendTurn(turn) = &mut cmd
            {
                let before = run.ordinal;
                turn.text = self.with_handoff(transition, before, turn).await;
            }
        }
        if self.session.is_none() {
            tracing::debug!(?cmd, "dropping a harness command: no session");
            return;
        }
        if let SessionCommand::SendTurn(turn) | SessionCommand::Steer(turn) = &cmd {
            for path in &turn.attachments {
                if let Err(e) = materialize_attachment(&self.ctx.store, path).await {
                    tracing::warn!(path = %path.display(), error = %e, "writing an attachment failed");
                }
            }
        }
        let Some(session) = &self.session else {
            return;
        };
        if session.send_command(cmd).await.is_err() {
            // The driver is gone; its closed event channel reports the exit.
            tracing::debug!("harness session closed while sending");
        }
    }

    /// The rest of an `ActorMsg::Call` once `command.list` has what it needs.
    async fn command_call(
        &mut self,
        principal: Principal,
        op_id: Option<OpId>,
        rpc: Rpc,
        reply: Reply,
    ) -> Result<(), Fatal> {
        let call = Call {
            principal_id: principal.id,
            op_id,
            reply,
        };
        // Git commands do their file work here, before `decide` records the outcome.
        let outcome = match &rpc {
            Rpc::GitRevert { to_ordinal, .. } => Some(self.git_revert(*to_ordinal).await?),
            Rpc::ThreadRewind { item_id, files, .. } => {
                Some(self.thread_rewind(*item_id, *files).await?)
            }
            Rpc::GitWorktreeCreate { branch, base, .. } => {
                Some(self.git_worktree_create(branch.clone(), base.clone()).await)
            }
            _ => None,
        };
        let switch = matches!(rpc, Rpc::SelectHarness { .. } | Rpc::SelectAccount { .. });
        // The owner opened the thread: threads from before recaps existed get theirs now.
        if matches!(rpc, Rpc::ThreadSelect { .. }) && principal.is_owner() {
            self.refresh_recap();
        }
        // M5 §6: the caller's cap (non-owners; `None` for the owner) for this decision only.
        self.state.caller_cap = if principal.is_owner() {
            None
        } else {
            let cap = self
                .ctx
                .trust
                .read()
                .turn_cap(principal.id, self.state.summary.thread_id);
            Some(cap.unwrap_or(tandem_proto::TurnCap::NON_OWNER_DEFAULT))
        };
        self.state.switch_account = match &rpc {
            Rpc::SelectHarness { harness, .. }
                if *harness != self.state.summary.selection.harness =>
            {
                self.ctx.accounts.preferred_account(harness).await
            }
            _ => None,
        };
        let input = match outcome {
            Some(outcome) => Input::Git {
                principal,
                op_id,
                outcome,
            },
            None => Input::Command {
                principal,
                op_id,
                rpc,
            },
        };
        let r = self.step(input, Some(call)).await;
        self.state.caller_cap = None;
        self.state.switch_account = None;
        r?;
        if switch {
            self.state.caps = selected_caps(&self.ctx, &self.state.summary.selection).await;
        }
        Ok(())
    }

    /// Starts a sessionless `command.list` lookup for `key`; it reports back with
    /// `ActorMsg::HarnessCommands`.
    fn command_list_lookup(&self, key: CommandsKey) {
        let ctx = self.ctx.clone();
        let thread_id = self.state.summary.thread_id;
        let cwd = self.cwd.clone();
        tokio::spawn(async move {
            let commands = harness_commands(&ctx, &key, cwd).await;
            ctx.send(thread_id, ActorMsg::HarnessCommands { key, commands });
        });
    }

    /// Runs one title turn on the thread's harness and account in the background (SPEC §12:
    /// titles through the thread's own harness, never a provider API). A failed or empty
    /// generation falls back to the message's first line.
    fn generate_title(&self, thread_id: ThreadId, message: String) {
        let Some(cwd) = self.ctx.config.titles_cwd.clone() else {
            return;
        };
        let selection = &self.state.summary.selection;
        let Some(harness) = self.ctx.harness_for(&selection.harness) else {
            return;
        };
        let harness_ref = selection.harness.clone();
        let account_id = selection.account_id;
        let opts = crate::harness::title::TitleOptions {
            project: None,
            ..Default::default()
        };
        let ctx = self.ctx.clone();
        tokio::spawn(async move {
            let generated = async {
                std::fs::create_dir_all(&cwd)
                    .map_err(|e| crate::harness::title::TitleError::Failed(e.to_string()))?;
                let account = ctx
                    .accounts
                    .thread_env(account_id, &harness_ref)
                    .await
                    .map_err(crate::harness::title::TitleError::Harness)?;
                crate::harness::title::generate(&*harness, account, cwd, &message, &opts).await
            }
            .await;
            let title = generated.unwrap_or_else(|e| {
                tracing::debug!(%thread_id, error = %e, "title generation failed; using the message");
                crate::harness::title::fallback(&message)
            });
            ctx.send(thread_id, ActorMsg::Title { title });
        });
    }

    /// Asks for a recap once the thread has been quiet for a while. A child thread (a delegated
    /// task, a fork) gets one when it is opened instead: most are never looked at.
    fn recap_later(&self) {
        if self.ctx.config.titles_cwd.is_none() || self.state.summary.parent_thread_id.is_some() {
            return;
        }
        let ctx = self.ctx.clone();
        let thread_id = self.state.summary.thread_id;
        tokio::spawn(async move {
            tokio::time::sleep(ctx.config.recap_delay).await;
            ctx.send(thread_id, ActorMsg::RecapDue);
        });
    }

    /// Writes the thread's recap in the background when it is quiet and its last run is not
    /// covered yet. A failure leaves the old recap; the next run or visit tries again.
    fn refresh_recap(&mut self) {
        let Some(cwd) = self.ctx.config.titles_cwd.clone() else {
            return;
        };
        if self.recapping || self.state.deleted || !self.state.is_quiet() {
            return;
        }
        let summary = self.state.summary.clone();
        let Some(harness) = self.ctx.harness_for(&summary.selection.harness) else {
            return;
        };
        self.recapping = true;
        let ctx = self.ctx.clone();
        let thread_id = summary.thread_id;
        tokio::spawn(async move {
            let recap = write_recap(&ctx, &*harness, &summary, cwd)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(%thread_id, error = %e, "writing the thread's recap failed");
                    None
                });
            ctx.send(thread_id, ActorMsg::Recap { recap });
        });
    }

    /// The turn's text behind a portable handoff of the history before `before` (SPEC §5):
    /// the new session starts without the conversation, so its first prompt carries a budgeted
    /// selection and the agent reads the rest with `thread_read`. The prompt alone when there
    /// is no history or it cannot be read.
    async fn with_handoff(&self, transition: String, before: u64, turn: &TurnSpec) -> String {
        use crate::harness::handoff;
        let req = handoff::HandoffRequest {
            coverage: handoff::Coverage {
                thread: self.state.summary.thread_id,
                transition,
            },
            since_ordinal: 0,
            before_ordinal: before,
            token_cap: handoff::DEFAULT_TOKEN_CAP,
            target: handoff::TargetContext::default(),
        };
        match handoff::prepare(&self.ctx.store, &req, &turn.text, &turn.attachments).await {
            Ok(h) if !h.selection.messages.is_empty() || !h.selection.omitted.is_empty() => h.text,
            Ok(_) => turn.text.clone(),
            Err(e) => {
                tracing::warn!(error = %e, "reading history for a handoff failed");
                turn.text.clone()
            }
        }
    }

    /// Sends `Close` to the current session (or the one still opening) and forgets it. The
    /// driver winds down on a task of its own; its `Exited` must not reach this actor, which may
    /// already be running a turn on a new session.
    fn detach_session(&mut self) {
        self.pending_cmds.clear();
        self.untrack_shim();
        let session = self.session.take();
        let opening = self.opening.take();
        let mut lease = self.lease.take();
        self.port_watch = None;
        if session.is_none() && opening.is_none() {
            return;
        }
        if let Some(g) = self.mcp_generation.take() {
            self.ctx.mcp.close_session(self.state.summary.thread_id, g);
        }
        self.ctx
            .accounts
            .session_ended(self.state.summary.thread_id);
        tokio::spawn(async move {
            let mut handle = match (session, opening) {
                (Some(handle), _) => handle,
                (None, Some(rx)) => match rx.await {
                    Ok(Ok((handle, l))) => {
                        lease = l;
                        handle
                    }
                    _ => return,
                },
                (None, None) => return,
            };
            let _ = handle.close().await;
            // Drained so the driver never blocks on a full event queue while it exits.
            let _ = tokio::time::timeout(DETACHED_CLOSE, async {
                while handle.next_event().await.is_some() {}
            })
            .await;
            // The lease outlives the close request: the process holds the transcript until it
            // is gone (or the grace period ran out).
            drop(lease);
        });
    }

    async fn step(&mut self, input: Input, call: Option<Call>) -> Result<(), Fatal> {
        self.step_all(vec![input], call).await
    }

    /// Decides `inputs` in order, then commits them as one batch, publishes, replies and runs
    /// effects. Inputs that the effects themselves produce (a session that cannot open) are
    /// handled in the same call. Only adapter events come more than one at a time; a command
    /// (the only input with a reply and a receipt) is always alone.
    async fn step_all(&mut self, inputs: Vec<Input>, call: Option<Call>) -> Result<(), Fatal> {
        let mut call = call;
        let mut next = inputs;
        while !next.is_empty() {
            let now = now_ms();
            let (author, op_id) = match next.as_slice() {
                [
                    Input::Command {
                        principal, op_id, ..
                    }
                    | Input::Git {
                        principal, op_id, ..
                    },
                ] => (Some(principal.author()), *op_id),
                [Input::Events { principal, .. }] => (Some(principal.author()), None),
                _ => (None, None),
            };
            let before = self.state.summary.clone();
            let mut d = Decision::default();
            for input in next.drain(..) {
                d.merge(decide(&mut self.state, input, now));
            }
            let effects = std::mem::take(&mut d.effects);
            let mut reply = d.reply.take();
            // The reply is final before the commit so its receipt stores exactly what the
            // client gets now and on any re-send.
            let head =
                (!d.events.is_empty()).then(|| Seq(self.state.head_seq.0 + d.events.len() as u64));
            if let (Some(Ok(RpcOk::Ack { seq })), Some(head)) = (&mut reply, head) {
                *seq = Some(head);
            }
            let receipt = match (&call, &reply) {
                (Some(c), Some(r)) if d.is_durable() => c.op_id.map(|op_id| Receipt {
                    principal_id: c.principal_id,
                    op_id,
                    thread_id: Some(self.state.summary.thread_id),
                    result_seq: head,
                    ok: r.is_ok(),
                    response: encode_receipt(r),
                    at_ms: now,
                }),
                _ => None,
            };
            let run_ended = d
                .events
                .iter()
                .any(|e| matches!(e, Event::RunCompleted { .. }));
            if let Err(e) = self
                .commit_and_publish(d, author, op_id, receipt, before)
                .await
            {
                if let Some(c) = call.take() {
                    let r = match &e {
                        CommitError::Duplicate(receipt) => decode_receipt(receipt),
                        CommitError::Fatal(m) => Err(RpcError::new(ErrorCode::Internal, m.clone())),
                    };
                    let _ = c.reply.send(r);
                }
                return Err(Fatal(e.to_string()));
            }
            if let (Some(c), Some(r)) = (call.take(), reply) {
                if let Some(op) = c.op_id {
                    self.remember(c.principal_id, op, r.clone());
                }
                let _ = c.reply.send(r);
            }
            for effect in effects {
                if let Some(input) = self.run_effect(effect).await {
                    next.push(input);
                }
            }
            if run_ended {
                self.recap_later();
            }
            self.prune_gateway_waiters();
            self.rearm(now);
        }
        Ok(())
    }

    fn remember(&mut self, principal: PrincipalId, op: OpId, r: Result<RpcOk, RpcError>) {
        if self.recent_order.len() == RECENT_OPS
            && let Some(old) = self.recent_order.pop_front()
        {
            self.recent_ops.remove(&old);
        }
        self.recent_order.push_back((principal, op));
        self.recent_ops.insert((principal, op), r);
    }

    /// Commits a decision (when it has anything durable) and publishes it. Returns the new head
    /// when events were committed.
    async fn commit_and_publish(
        &mut self,
        d: Decision,
        author: Option<tandem_proto::Author>,
        op_id: Option<OpId>,
        receipt: Option<Receipt>,
        before: ThreadSummary,
    ) -> Result<Option<Seq>, CommitError> {
        let mut d = d;
        self.coalesce_deltas(std::mem::take(&mut d.deltas));
        self.shim_progress(&mut d.ops);
        let summary_changed = differs(&before, &mut self.state.summary);
        let deleted_now = d.events.iter().any(|e| matches!(e, Event::ThreadDeleted));
        let thread_id = self.state.summary.thread_id;
        if !d.is_durable() && !summary_changed {
            self.maybe_flush_deltas();
            return Ok(None);
        }
        let at_ms = now_ms();
        let envelopes: Vec<EventEnvelope> = d
            .events
            .into_iter()
            .zip(self.state.head_seq.0 + 1..)
            .map(|(event, seq)| EventEnvelope {
                thread_id,
                seq: Seq(seq),
                at_ms,
                author: author.clone(),
                op_id,
                event,
            })
            .collect();
        let head = envelopes.last().map(|e| e.seq);
        let new_head = head.unwrap_or(self.state.head_seq);
        let mut ops = d.ops;
        let mut blobs = Vec::new();
        for item in d.finished {
            let last_seq = envelopes
                .iter()
                .rev()
                .find(|e| e.event.item_id() == Some(item.item_id))
                .map_or(new_head, |e| e.seq);
            let (row, blob) = if item.text.len() > tandem_store::INLINE_TEXT_MAX {
                tokio::task::spawn_blocking(move || finalize_item(thread_id, item, last_seq))
                    .await
                    .map_err(|e| CommitError::Fatal(e.to_string()))?
            } else {
                finalize_item(thread_id, item, last_seq)
            }
            .map_err(|e| CommitError::Fatal(e.to_string()))?;
            ops.push(ProjectionOp::PutItem(row));
            blobs.extend(blob);
        }
        if summary_changed {
            ops.push(ProjectionOp::UpsertThread(ThreadSummary {
                head_seq: new_head,
                ..self.state.summary.clone()
            }));
        }
        let batch = CommitBatch {
            thread_id: Some(thread_id),
            events: envelopes.clone(),
            projection_ops: ops,
            chunks: d.chunks,
            receipt,
            effects: Vec::new(),
            blobs,
        };
        self.commit(batch).await?;
        self.state.head_seq = new_head;

        // Deltas first: an item's text must arrive before its `item.completed`.
        self.flush_deltas();
        // M5 hook 1: non-owner sinks get one projection per event, shared among them.
        let scope = self
            .sinks
            .iter()
            .any(|s| !s.principal.is_owner())
            .then(|| self.projection_scope());
        for env in envelopes {
            // The rest of an ended item's text, before its `item.completed`.
            if let (Some(scope), Event::ItemCompleted { item_id, .. }) = (&scope, &env.event)
                && let Some((offset, text)) = self.member_deltas.finish(scope, *item_id)
            {
                for sink in self.sinks.iter().filter(|s| !s.principal.is_owner()) {
                    if crate::projection::cache_key(&sink.principal).is_some() {
                        sink.push_delta(*item_id, offset, &text);
                    }
                }
            }
            let seq = env.seq;
            let msg = ServerMsg::Event(env);
            let bytes = encode(&msg);
            self.ring.push(seq, bytes.clone());
            let mut member: Option<Option<bytes::Bytes>> = None;
            for sink in &self.sinks {
                if sink.principal.is_owner() {
                    sink.push_encoded(bytes.clone(), Some(seq), None);
                    continue;
                }
                let Some(scope) = &scope else { continue };
                let b = member
                    .get_or_insert_with(|| project_bytes(&sink.principal, scope, &msg, &bytes));
                if let Some(b) = b {
                    sink.push_encoded(b.clone(), Some(seq), None);
                }
            }
        }
        if scope.is_some() {
            let state = &self.state;
            self.member_deltas
                .retain(|id| state.live_items.iter().any(|i| i.item_id == *id));
        }
        if deleted_now {
            self.ctx
                .shell
                .publish(tandem_proto::ShellChange::ThreadRemoved { thread_id });
        } else if summary_changed && !self.state.deleted {
            self.ctx.shell.upsert(self.summary());
        }
        Ok(head)
    }

    async fn commit(&self, batch: CommitBatch) -> Result<(), CommitError> {
        let started = Instant::now();
        let result = self
            .ctx
            .store
            .commit(batch)
            .await
            .map_err(|_| CommitError::Fatal("store writer stopped".into()))?;
        self.ctx.metrics.record_commit(started.elapsed());
        match result {
            Ok(_) => Ok(()),
            Err(StoreError::DuplicateOp(receipt)) => Err(CommitError::Duplicate(receipt)),
            Err(e) => {
                tracing::error!(thread_id = %self.state.summary.thread_id, error = %e, "commit failed");
                Err(CommitError::Fatal(format!("commit failed: {e}")))
            }
        }
    }

    async fn run_effect(&mut self, effect: Effect) -> Option<Input> {
        match effect {
            Effect::OpenSession { thread_id } => {
                let selection = &self.state.summary.selection;
                let Some(harness) = self.ctx.harness_for(&selection.harness) else {
                    // Shown as "Could not start <agent>: …".
                    return Some(Input::EffectDone {
                        effect: Effect::OpenSession { thread_id },
                        result: Err(
                            "it is not set up on this machine. Install its CLI there, or switch this thread to another agent."
                                .into(),
                        ),
                    });
                };
                let accounts = self.ctx.accounts.clone();
                if let Some(g) = self.mcp_generation.take() {
                    self.ctx.mcp.close_session(thread_id, g);
                }
                let mcp = self.ctx.mcp.open_session(
                    thread_id,
                    self.state.summary.project_id,
                    selection.mode,
                    tool_limited(&selection.harness),
                );
                let (mcp_generation, mcp) = match mcp {
                    Some((g, endpoints)) => (Some(g), endpoints),
                    None => (None, Vec::new()),
                };
                self.mcp_generation = mcp_generation;
                let selection = &self.state.summary.selection;
                let account_id = selection.account_id;
                let harness_ref = selection.harness.clone();
                let resume = self.state.native_session_id.clone();
                let mut spec = SessionSpec {
                    thread_id,
                    account: crate::harness::AccountEnv {
                        account_id: effective_account(account_id, &selection.harness),
                        home: crate::harness::AccountHome::Default,
                        env: Vec::new(),
                    },
                    cwd: self.cwd.clone(),
                    model: selection.model.clone(),
                    effort: selection.effort,
                    mode: selection.mode,
                    interaction: selection.interaction,
                    mcp,
                    sandbox: SandboxProfile::default(),
                    resume: resume.clone(),
                    fork_at: resume.as_ref().and(self.state.fork_at.clone()),
                };
                // A fork only reads the session it resumes and writes a new one (leased when it
                // starts), so the source stays free for the thread that owns it.
                let lease_on = if spec.fork_at.is_some() {
                    None
                } else {
                    resume.clone()
                };
                let (tx, rx) = oneshot::channel();
                tokio::spawn(async move {
                    // The account's home is materialized and the session id leased before the
                    // harness starts (SPEC §6).
                    let opened = async {
                        let acct = accounts
                            .session_env(account_id, &harness_ref, thread_id, lease_on.as_deref())
                            .await?;
                        spec.account = acct.env;
                        Ok((harness.open(spec).await?, acct.lease))
                    }
                    .await;
                    if opened.is_err() {
                        accounts.session_ended(thread_id);
                    }
                    let _ = tx.send(opened);
                });
                self.opening = Some(rx);
                None
            }
            Effect::Harness {
                command: SessionCommand::Close,
                ..
            } => {
                self.detach_session();
                None
            }
            Effect::Harness {
                command: SessionCommand::Answer { key, answer },
                ..
            } if key.0.starts_with(GATEWAY_KEY_PREFIX) => {
                self.gateway_owner_only.remove(&key);
                if let Some(tx) = self.gateway_waiters.remove(&key) {
                    let approved = matches!(
                        answer,
                        tandem_proto::RequestAnswer::Approval {
                            decision: tandem_proto::ApprovalDecision::Accept
                                | tandem_proto::ApprovalDecision::AcceptForSession
                                | tandem_proto::ApprovalDecision::AcceptAlways,
                            ..
                        }
                    );
                    let _ = tx.send(approved);
                }
                None
            }
            Effect::Harness { command, .. } => {
                if let SessionCommand::SendTurn(t) | SessionCommand::Steer(t) = &command {
                    // The session's MCP token now speaks for this turn's initiator and cap.
                    let owner_device = self.ctx.trust.read().is_owner_device(t.author.principal);
                    self.ctx.mcp.bind_turn(
                        self.state.summary.thread_id,
                        &t.author,
                        t.cap,
                        t.turn_cap,
                        owner_device,
                    );
                }
                if self.opening.is_some() || self.capture.is_some() {
                    self.pending_cmds.push(command);
                } else {
                    self.send_to_session(command).await;
                }
                None
            }
            Effect::CheckpointStart {
                run_id, ordinal, ..
            } => {
                self.capture_jobs
                    .push_back(CaptureJob::Start { run_id, ordinal });
                self.pump_captures();
                None
            }
            Effect::CaptureCheckpoint {
                run_id,
                ordinal,
                turn,
                log,
                ..
            } => {
                self.abandon_start(run_id).await;
                self.capture_jobs.push_back(CaptureJob::End {
                    run_id,
                    ordinal,
                    turn,
                    log,
                });
                self.pump_captures();
                None
            }
            Effect::CancelTurn { run_id, .. } => {
                self.pending_cmds
                    .retain(|c| !matches!(c, SessionCommand::SendTurn(_)));
                let waiting = matches!(
                    self.capture_running,
                    Some((CaptureJob::Start { run_id: r, .. }, _)) if r == run_id
                );
                if waiting && self.ctx.git.cancel_setup(self.state.summary.thread_id) {
                    tracing::info!(%run_id, "stopped the worktree setup script with its turn");
                }
                None
            }
            Effect::GenerateTitle { thread_id, message } => {
                self.generate_title(thread_id, message);
                None
            }
            // Arrives with push (M5).
            Effect::Push { .. } => None,
        }
    }

    /// Starts the next capture when none is running.
    fn pump_captures(&mut self) {
        if self.capture.is_some() {
            return;
        }
        let Some(job) = self.capture_jobs.pop_front() else {
            return;
        };
        let Some(repo) = self.repo.clone() else {
            self.capture_jobs.clear();
            return;
        };
        let (tx, rx) = oneshot::channel();
        let git = self.ctx.git.clone();
        let thread = self.state.summary.thread_id;
        let start = self.turn_start.take();
        let running = job.clone();
        let task = tokio::spawn(async move {
            let _ = tx.send(run_capture(git, repo, thread, running, start).await);
        });
        self.capture = Some(rx);
        self.capture_running = Some((job, task.abort_handle()));
    }

    /// Drops the start snapshot of a run that already ended: queued, it never runs; running
    /// (waiting on the setup script, say), it is aborted so the lane moves on.
    async fn abandon_start(&mut self, run_id: RunId) {
        self.capture_jobs
            .retain(|j| !matches!(j, CaptureJob::Start { run_id: r, .. } if *r == run_id));
        let running = matches!(
            self.capture_running,
            Some((CaptureJob::Start { run_id: r, .. }, _)) if r == run_id
        );
        if !running {
            return;
        }
        if let Some((_, task)) = self.capture_running.take() {
            task.abort();
        }
        self.capture = None;
        self.turn_start = None;
        self.pump_captures();
        if self.capture.is_none() && self.opening.is_none() {
            for cmd in std::mem::take(&mut self.pending_cmds) {
                self.send_to_session(cmd).await;
            }
        }
    }

    async fn on_captured(
        &mut self,
        done: Result<CaptureDone, oneshot::error::RecvError>,
    ) -> Result<(), Fatal> {
        self.capture = None;
        self.capture_running = None;
        match done {
            Ok(done) => {
                self.turn_start = done.turn_start;
                if !done.inputs.is_empty() {
                    self.step_all(done.inputs, None).await?;
                }
            }
            Err(_) => tracing::warn!("a checkpoint capture task panicked"),
        }
        self.pump_captures();
        if self.capture.is_none() && self.opening.is_none() {
            for cmd in std::mem::take(&mut self.pending_cmds) {
                self.send_to_session(cmd).await;
            }
        }
        Ok(())
    }

    /// Waits until every queued capture finished (a revert must follow the last turn's).
    async fn drain_captures(&mut self) -> Result<(), Fatal> {
        while let Some(rx) = self.capture.take() {
            let done = rx.await;
            self.on_captured(done).await?;
        }
        Ok(())
    }

    /// `git.revert`: checks first, then the shared-checkout guard, then restores the files.
    async fn git_revert(&mut self, to_ordinal: u32) -> Result<GitOutcome, Fatal> {
        if self.state.deleted {
            return Ok(GitOutcome::Rejected(RpcError::new(
                ErrorCode::NotFound,
                "thread was deleted",
            )));
        }
        Ok(match self.revert_to(to_ordinal, true).await? {
            Ok(rollback) => GitOutcome::Reverted {
                to_ordinal,
                rollback,
            },
            Err(e) => GitOutcome::Rejected(e),
        })
    }

    /// Drops the checkpoints after `to_ordinal` once the harness confirmed it can drop their
    /// turns, restoring the files to it first when `files`. Answers the rollback for `decide`.
    async fn revert_to(
        &mut self,
        to_ordinal: u32,
        files: bool,
    ) -> Result<Result<Option<RollbackPlan>, RpcError>, Fatal> {
        let outcome = if files {
            "files were not reverted"
        } else {
            "the conversation was not reverted"
        };
        // Refused before waiting on anything: a running turn may still be on its start
        // snapshot, and the actor must not stall behind it.
        if let Err(e) = revert_plan_for(&self.state, to_ordinal, outcome)
            && (self.state.run.is_some() || !self.state.git)
        {
            return Ok(Err(e));
        }
        // No run is active, so only end captures are left (start snapshots of ended runs are
        // abandoned); each is bounded by the capture time box.
        self.drain_captures().await?;
        let rollback = match revert_plan_for(&self.state, to_ordinal, outcome) {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        };
        let Some(repo) = self.repo.clone() else {
            return Ok(Err(crate::git::not_a_repo(&self.cwd)));
        };
        // Only a file restore can trample another thread's work in a shared checkout.
        if files {
            match self.busy_sharing(&repo).await {
                Ok(None) => {}
                Ok(Some(msg)) => return Ok(Err(RpcError::new(ErrorCode::Conflict, msg))),
                Err(e) => return Ok(Err(e)),
            }
        }
        if let Some(plan) = &rollback
            && let Err(e) = self.check_rollback(plan.clone(), outcome).await
        {
            return Ok(Err(e));
        }
        let git = self.ctx.git.clone();
        let thread = self.state.summary.thread_id;
        let _lane = git.lane(&repo).await;
        let records = match git.records(&repo, thread).await {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        };
        let Some(target) = records.iter().find(|r| r.info.ordinal == to_ordinal) else {
            return Ok(Err(RpcError::new(
                ErrorCode::NotFound,
                format!("checkpoint {to_ordinal} is gone from the repository"),
            )));
        };
        if files {
            let restored = checkpoint::restore(
                git.git(),
                &repo,
                &target.commit,
                &target.info.ref_name,
                git.config().limits,
            )
            .await;
            match restored {
                Ok(report) => {
                    tracing::info!(%thread, to_ordinal, written = report.written.len(), deleted = report.deleted.len(), "reverted files");
                }
                Err(checkpoint::RestoreError::TooLarge(why)) => {
                    return Ok(Err(RpcError::new(
                        ErrorCode::Unavailable,
                        format!("files were not reverted: {why}"),
                    )));
                }
                Err(e) => {
                    return Ok(Err(RpcError::new(
                        ErrorCode::Internal,
                        format!("revert failed part way, check the work tree: {e}"),
                    )));
                }
            }
        }
        // The later checkpoints describe turns the conversation no longer has.
        checkpoint::delete_after(git.git(), &repo, &records, to_ordinal).await;
        Ok(Ok(rollback))
    }

    /// `thread.rewind`: rolls the thread back to just before the user message `item_id`. In a
    /// git thread it goes through the checkpoint before that turn (`git.revert`, restoring the
    /// files only when `files`); elsewhere through the turn logs of the thread's runs.
    async fn thread_rewind(&mut self, item_id: ItemId, files: bool) -> Result<GitOutcome, Fatal> {
        let reject = |code, msg: &str| Ok(GitOutcome::Rejected(RpcError::new(code, msg)));
        if self.state.deleted {
            return reject(ErrorCode::NotFound, "thread was deleted");
        }
        if self.state.run.is_some() {
            return reject(
                ErrorCode::Conflict,
                "stop the running turn before reverting",
            );
        }
        let thread = self.state.summary.thread_id;
        let store = self.ctx.store.clone();
        let found = tokio::try_join!(store.item(thread, item_id), store.run_natives(thread));
        let (item, runs) = match found {
            Ok(r) => r,
            Err(e) => return reject(ErrorCode::Internal, &e.to_string()),
        };
        let Some(item) = item else {
            return reject(ErrorCode::NotFound, "that message is not in this thread");
        };
        let ordinal = item.item.ordinal;
        let run = runs.iter().find(|r| r.ordinal == ordinal);
        let (tandem_proto::ItemKind::UserMessage, Some(run)) = (item.item.kind, run) else {
            return reject(
                ErrorCode::InvalidArgument,
                "only a message that started a turn can be reverted to",
            );
        };
        // Background work that outlived its turn streams into items the rewind would drop.
        if self.state.live_items.iter().any(|i| i.ordinal >= ordinal) {
            return reject(
                ErrorCode::Conflict,
                "work started after that message is still running; stop it before reverting",
            );
        }
        let run_id = run.run_id;
        let text = match item.body_blob {
            None => item.item.text,
            Some(_) => match store.item_text(item_id, 0).await {
                Ok(t) => t.map(|t| t.text).unwrap_or_default(),
                Err(e) => return reject(ErrorCode::Internal, &e.to_string()),
            },
        };
        let rewound = |rollback, checkpoint| GitOutcome::Rewound {
            item_id,
            ordinal,
            text,
            rollback,
            checkpoint,
            files,
        };
        if self.state.git {
            // The turn's own checkpoint may still be on the capture lane.
            self.drain_captures().await?;
            let dropped: Vec<_> = runs
                .iter()
                .filter(|r| r.ordinal >= ordinal)
                .map(|r| r.run_id)
                .collect();
            // The newest checkpoint of the turn (checkpoint 0, the state before the first turn,
            // carries the first turn's run too).
            let own = self
                .state
                .checkpoints
                .iter()
                .rev()
                .find(|c| c.run_id == run_id)
                .map(|c| c.ordinal);
            let later = self
                .state
                .checkpoints
                .iter()
                .any(|c| dropped.contains(&c.run_id));
            match own {
                Some(n) if n > 0 => {
                    return Ok(match self.revert_to(n - 1, files).await? {
                        Ok(rollback) => rewound(rollback, Some(n - 1)),
                        Err(e) => GitOutcome::Rejected(e),
                    });
                }
                _ if files || later => {
                    return reject(
                        ErrorCode::Unsupported,
                        "that turn has no checkpoint, so the thread cannot be reverted to it",
                    );
                }
                // No checkpoint describes this turn or a later one (they ran before the thread
                // had a worktree): the runs' turn logs are all there is.
                _ => {}
            }
        } else if files {
            return reject(
                ErrorCode::Unsupported,
                "this thread does not work in a git repository, so only the conversation can \
                 be reverted",
            );
        }
        let rollback = match rewind_plan(&self.state, &runs, ordinal) {
            Ok(r) => r,
            Err(e) => return Ok(GitOutcome::Rejected(e)),
        };
        if let Some(plan) = &rollback
            && let Err(e) = self
                .check_rollback(plan.clone(), "the conversation was not reverted")
                .await
        {
            return Ok(GitOutcome::Rejected(e));
        }
        Ok(rewound(rollback, None))
    }

    /// Asks the selected harness whether it can drop exactly `plan`'s turns (SPEC §8), before
    /// any file changes. Refusals end with `outcome` ("files were not reverted").
    async fn check_rollback(&self, plan: RollbackPlan, outcome: &str) -> Result<(), RpcError> {
        let refused = |why: String| {
            RpcError::new(
                ErrorCode::Conflict,
                format!("the conversation cannot be rolled back, so {outcome}: {why}"),
            )
        };
        let selection = &self.state.summary.selection;
        let harness = self.ctx.harness_for(&selection.harness).ok_or_else(|| {
            refused(format!(
                "{} is not set up on this machine",
                crate::harness::agent_name(&selection.harness)
            ))
        })?;
        let account = self
            .ctx
            .accounts
            .thread_env(selection.account_id, &selection.harness)
            .await
            .map_err(|e| refused(e.to_string()))?;
        harness
            .check_rollback(account, plan)
            .await
            .map_err(|e| refused(e.to_string()))
    }

    /// Titles of other busy threads in this checkout, as the refusal message.
    async fn busy_sharing(&self, repo: &Repo) -> Result<Option<String>, RpcError> {
        let internal = |e: StoreError| RpcError::new(ErrorCode::Internal, e.to_string());
        let projects: HashMap<ProjectId, PathBuf> = self
            .ctx
            .store
            .projects()
            .await
            .map_err(internal)?
            .into_iter()
            .map(|p| (p.project_id, PathBuf::from(p.path)))
            .collect();
        let mut threads = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .ctx
                .store
                .thread_list(tandem_store::ThreadListQuery {
                    include_archived: true,
                    limit: 500,
                    cursor,
                    ..tandem_store::ThreadListQuery::default()
                })
                .await
                .map_err(internal)?;
            threads.extend(page.threads);
            match page.next_cursor {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        let dirs: Vec<_> = threads
            .iter()
            .map(|t| {
                let project = t
                    .project_id
                    .and_then(|p| projects.get(&p))
                    .map(PathBuf::as_path);
                (t, worktree::checkout_of(t, project))
            })
            .collect();
        let titles = worktree::busy_sharing(self.state.summary.thread_id, &repo.top, dirs);
        Ok((!titles.is_empty()).then(|| worktree::describe_busy(&titles)))
    }

    /// `git.worktree_create`: only before the thread's first turn, since a harness session
    /// cannot move to another directory.
    async fn git_worktree_create(
        &mut self,
        branch: Option<String>,
        base: Option<String>,
    ) -> GitOutcome {
        let conflict = |m: &str| GitOutcome::Rejected(RpcError::new(ErrorCode::Conflict, m));
        if self.state.deleted {
            return GitOutcome::Rejected(RpcError::new(ErrorCode::NotFound, "thread was deleted"));
        }
        if self.state.summary.worktree.is_some() {
            return conflict("this thread already has a worktree");
        }
        if self.state.run.is_some() || self.state.next_ordinal > 0 {
            return conflict("a worktree can only be created before the thread's first turn");
        }
        let Some(project_id) = self.state.summary.project_id else {
            return GitOutcome::Rejected(RpcError::new(
                ErrorCode::InvalidArgument,
                "a worktree needs a project",
            ));
        };
        let thread = self.state.summary.thread_id;
        let title = self.state.summary.title.clone();
        match self
            .ctx
            .make_worktree(
                thread,
                &title,
                project_id,
                branch.as_deref(),
                base.as_deref(),
            )
            .await
        {
            Ok((info, _)) => {
                self.cwd = PathBuf::from(&info.path);
                if let Some(t) = self.ctx.trust.read().concrete() {
                    t.note_worktree(thread, self.cwd.clone());
                }
                self.repo = self.ctx.git.repo(&self.cwd).await;
                self.capture_jobs.clear();
                self.turn_start = None;
                GitOutcome::WorktreeCreated(info)
            }
            Err(e) => GitOutcome::Rejected(e),
        }
    }

    fn coalesce_deltas(&mut self, deltas: impl IntoIterator<Item = LiveDelta>) {
        for d in deltas {
            if let Some(last) = self.coalesce.last_mut()
                && last.item_id == d.item_id
                && last.offset + last.text.len() as u64 == d.offset
            {
                last.text.push_str(&d.text);
            } else {
                self.coalesce.push(d);
            }
        }
    }

    /// Leading-edge throttle: the first delta after a quiet tick goes out at once, later ones
    /// wait for the tick boundary and leave together.
    fn maybe_flush_deltas(&mut self) {
        if self.coalesce.is_empty() {
            return;
        }
        let due = self.last_flush + COALESCE_TICK;
        if Instant::now() >= due {
            self.flush_deltas();
        } else if self.coalesce_at.is_none() {
            self.coalesce_at = Some(due);
        }
    }

    fn flush_deltas(&mut self) {
        self.coalesce_at = None;
        if self.coalesce.is_empty() {
            return;
        }
        self.last_flush = Instant::now();
        let scope = self
            .sinks
            .iter()
            .any(|s| !s.principal.is_owner())
            .then(|| self.projection_scope());
        for d in self.coalesce.drain(..) {
            for sink in self.sinks.iter().filter(|s| s.principal.is_owner()) {
                sink.push_delta(d.item_id, d.offset, &d.text);
            }
            // M5 hook 1: the item's whole live text redacted, released up to its last
            // complete token; what is held back follows with a later delta, or right before
            // the item's `item.completed` (`DeltaProjector::finish`).
            let Some(scope) = &scope else { continue };
            let next = match self
                .state
                .live_items
                .iter()
                .find(|i| i.item_id == d.item_id)
            {
                Some(item) => self.member_deltas.next(scope, d.item_id, &item.text),
                // Completed in this step: the projector's mirror takes the delta.
                None => self
                    .member_deltas
                    .append(scope, d.item_id, d.offset, &d.text),
            };
            if let Some((offset, text)) = next {
                for sink in self.sinks.iter().filter(|s| !s.principal.is_owner()) {
                    if crate::projection::cache_key(&sink.principal).is_some() {
                        sink.push_delta(d.item_id, offset, &text);
                    }
                }
            }
        }
    }

    /// Re-arms the timers after a step.
    fn rearm(&mut self, now: u64) {
        let streaming = self.state.run.is_some() || !self.state.live_items.is_empty();
        self.ring.set_cap(if streaming {
            LIVE_RING_STREAMING_BYTES
        } else {
            LIVE_RING_IDLE_BYTES
        });
        // Wake exactly when `ChunkPolicy::due` can first turn true for some item: at the cadence
        // floor once enough text is pending, else at the age limit. Recomputed after every step,
        // so text crossing the size trigger pulls the timer in without polling.
        let policy = self.state.effective_chunk_policy();
        let due_ms = self
            .state
            .live_items
            .iter()
            .filter_map(|i| {
                let pending = i.text.len() - i.persisted_len as usize;
                let after = if pending == 0 {
                    return None;
                } else if pending >= policy.min_bytes {
                    policy.min_interval.min(policy.max_age)
                } else {
                    policy.max_age
                };
                Some(i.flushed_ms + after.as_millis() as u64)
            })
            .min();
        self.chunk_at =
            due_ms.map(|at| Instant::now() + Duration::from_millis(at.saturating_sub(now)));
        if self.state.is_quiet() && self.state.session != SessionPhase::Closed {
            if self.idle_close_at.is_none() {
                self.idle_close_at = Some(Instant::now() + self.ctx.config.session_idle_close);
            }
        } else {
            self.idle_close_at = None;
        }
    }
}

struct Call {
    principal_id: PrincipalId,
    op_id: Option<OpId>,
    reply: Reply,
}

/// Summary fields worth a write and a shell upsert; the head and watcher count move on their
/// own and are carried along whenever something else changes. Compares in place (borrowing
/// `b` to align those two fields) because this runs on every token.
/// The recap of `summary`'s thread as of its last ended run (`harness::recap`); `None` when it
/// is up to date, has no run yet, or `threads.recap` is off.
async fn write_recap(
    ctx: &ActorContext,
    harness: &dyn Harness,
    summary: &ThreadSummary,
    cwd: PathBuf,
) -> Result<Option<tandem_proto::ThreadRecap>, String> {
    use crate::harness::{handoff, recap, title};
    let runs = ctx
        .store
        .run_natives(summary.thread_id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(last) = runs.iter().rev().find(|r| !r.running) else {
        return Ok(None);
    };
    if summary.recap.as_ref().is_some_and(|r| r.run_id == last.run_id)
        || !crate::daemon::daemon_bool(&ctx.store, "threads.recap").await
    {
        return Ok(None);
    }
    let req = handoff::HandoffRequest {
        coverage: handoff::Coverage {
            thread: summary.thread_id,
            transition: "for a recap".into(),
        },
        since_ordinal: 0,
        before_ordinal: u64::MAX,
        token_cap: recap::TOKEN_CAP,
        target: handoff::TargetContext::default(),
    };
    let ask = recap::prompt(summary.recap.as_ref());
    let history = handoff::prepare(&ctx.store, &req, &ask, &[])
        .await
        .map_err(|e| e.to_string())?;
    if history.selection.messages.is_empty() {
        return Ok(None);
    }
    std::fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
    let sel = &summary.selection;
    let account = ctx
        .accounts
        .thread_env(sel.account_id, &sel.harness)
        .await
        .map_err(|e| e.to_string())?;
    let id = sel
        .account_id
        .unwrap_or_else(|| crate::accounts::default_account_id(&sel.harness));
    let models = match ctx.accounts.info_for(id, Some(&sel.harness)).await {
        Ok(info) => tokio::time::timeout(RECAP_MODELS, harness.models(&info))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let model = title::cheap_model(sel.harness.kind, &models);
    let raw = recap::generate(harness, account, cwd, model, history.text)
        .await
        .map_err(|e| e.to_string())?;
    recap::parse(&raw, last.run_id, now_ms())
        .map(Some)
        .ok_or_else(|| "the model gave no usable recap".to_owned())
}

fn differs(a: &ThreadSummary, b: &mut ThreadSummary) -> bool {
    let kept = (b.head_seq, b.watchers);
    (b.head_seq, b.watchers) = (a.head_seq, a.watchers);
    let differs = a != b;
    (b.head_seq, b.watchers) = kept;
    differs
}

/// What a failed re-attach tells the thread: a warning when it ended a running turn. An idle
/// thread lost nothing (its next message opens a session as usual), so it gets no notice.
fn lost_turn_notice(was_running: bool, agent: String, message: &str) -> Option<Event> {
    was_running.then(|| Event::ThreadNotice {
        level: NoticeLevel::Warning,
        message: format!(
            "Lost track of the running {agent} turn after a restart ({message}). Send a message to continue."
        ),
    })
}

/// The stored reply of an op that already ran.
pub fn decode_receipt(r: &Receipt) -> Result<RpcOk, RpcError> {
    serde_json::from_slice::<Result<RpcOk, RpcError>>(&r.response).unwrap_or_else(|e| {
        Err(RpcError::new(
            ErrorCode::Internal,
            format!("stored reply is unreadable: {e}"),
        ))
    })
}

/// The receipt body for a reply.
pub fn encode_receipt(r: &Result<RpcOk, RpcError>) -> Vec<u8> {
    serde_json::to_vec(r).expect("replies always serialize")
}

async fn next_event(session: &mut Option<SessionHandle>) -> Option<AdapterEvent> {
    match session {
        Some(s) => s.next_event().await,
        None => std::future::pending().await,
    }
}

async fn captured(
    capture: &mut Option<oneshot::Receiver<CaptureDone>>,
) -> Result<CaptureDone, oneshot::error::RecvError> {
    match capture {
        Some(rx) => rx.await,
        None => std::future::pending().await,
    }
}

/// Runs one capture job. Never fails: problems become checkpoint states and notices.
async fn run_capture(
    git: Arc<GitService>,
    repo: Repo,
    thread: ThreadId,
    job: CaptureJob,
    turn_start: Option<String>,
) -> CaptureDone {
    let limits = git.config().limits;
    let mut inputs = Vec::new();
    match job {
        CaptureJob::Start { run_id, ordinal } => {
            // A new worktree's setup script finishes before the first snapshot (its output
            // is not the turn's work) and before the harness sees the turn.
            if let Some(setup) = git.wait_setup(thread).await
                && !setup.ok
            {
                let how = match (setup.timed_out, setup.code) {
                    (true, _) => "timed out".to_owned(),
                    (false, Some(c)) => format!("exited with {c}"),
                    (false, None) => "was killed".to_owned(),
                };
                let tail = setup.tail.trim();
                let message = if tail.is_empty() {
                    format!("worktree setup script {how}")
                } else {
                    format!("worktree setup script {how}:\n{tail}")
                };
                inputs.push(Input::Notice {
                    level: NoticeLevel::Warning,
                    message,
                });
            }
            let _lane = git.lane(&repo).await;
            let records = match git.records(&repo, thread).await {
                Ok(r) => r,
                Err(e) => {
                    // Not knowing the previous checkpoint is not the same as having none: a
                    // baseline now could stand in for it. The turn's diff falls back to it.
                    inputs.push(Input::Notice {
                        level: NoticeLevel::Warning,
                        message: format!(
                            "could not snapshot the work tree before this turn: {}",
                            e.message
                        ),
                    });
                    return CaptureDone {
                        inputs,
                        turn_start: None,
                    };
                }
            };
            let previous = records.iter().rev().find(|r| r.info.ordinal < ordinal);
            match previous {
                None => {
                    let req = checkpoint::CaptureRequest {
                        thread,
                        run_id,
                        ordinal: ordinal.saturating_sub(1),
                        start: None,
                        from: None,
                        turn: true,
                        create_only: true,
                        log: checkpoint::TurnLog::default(),
                    };
                    if let Some(info) =
                        checkpoint::capture_baseline(git.git(), &repo, &req, limits).await
                    {
                        inputs.push(Input::Checkpoint(info));
                    }
                    CaptureDone {
                        inputs,
                        turn_start: None,
                    }
                }
                Some(prev) => CaptureDone {
                    inputs,
                    turn_start: checkpoint::capture_start(git.git(), &repo, Some(prev), limits)
                        .await,
                },
            }
        }
        CaptureJob::End {
            run_id,
            ordinal,
            turn,
            log,
        } => {
            let _lane = git.lane(&repo).await;
            // A listing failure only costs the diff base; the capture itself still happens.
            let records = git.records(&repo, thread).await.unwrap_or_default();
            let from = turn_start.clone().or_else(|| {
                records
                    .iter()
                    .rev()
                    .find(|r| r.info.ordinal < ordinal)
                    .map(|r| r.commit.clone())
            });
            let req = checkpoint::CaptureRequest {
                thread,
                run_id,
                ordinal,
                start: turn_start,
                from,
                turn,
                create_only: false,
                log,
            };
            inputs.push(Input::Checkpoint(
                checkpoint::capture(git.git(), &repo, &req, limits).await,
            ));
            CaptureDone {
                inputs,
                turn_start: None,
            }
        }
    }
}

/// A session that opened, with the lease on the id it resumed (if any).
type OpenResult = Result<(SessionHandle, Option<LeaseGuard>), HarnessError>;

async fn opened(
    opening: &mut Option<oneshot::Receiver<OpenResult>>,
) -> Result<OpenResult, oneshot::error::RecvError> {
    match opening {
        Some(rx) => rx.await,
        None => std::future::pending().await,
    }
}

async fn sleep_opt(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// The selected harness's commands for its account, without a session (bounded at 10 s).
async fn harness_commands(
    ctx: &ActorContext,
    key: &CommandsKey,
    cwd: PathBuf,
) -> Vec<tandem_proto::CommandInfo> {
    let (harness_ref, account_id) = key;
    let Some(harness) = ctx.harness_for(harness_ref) else {
        return Vec::new();
    };
    let account = match ctx.accounts.thread_env(*account_id, harness_ref).await {
        Ok(a) => a,
        Err(e) => {
            tracing::debug!(error = %e, "no account environment for command.list");
            return Vec::new();
        }
    };
    match tokio::time::timeout(Duration::from_secs(10), harness.commands(account, cwd)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "listing commands without a session failed");
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_materializations_of_one_attachment_all_succeed_intact() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("db.sqlite"), Default::default()).unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let blob = store.blob_put(data.clone()).await.unwrap();
        let hash_dir = dir.path().join("att").join(&blob.sha256);
        let mut tasks = Vec::new();
        for i in 0..16 {
            let store = store.clone();
            // Same hash dir, same or different display names (as two threads would send).
            let path = hash_dir.join(if i % 2 == 0 { "a.png" } else { "b.png" });
            tasks.push(tokio::spawn(async move {
                materialize_attachment(&store, &path).await
            }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        assert_eq!(std::fs::read(hash_dir.join("a.png")).unwrap(), data);
        assert_eq!(std::fs::read(hash_dir.join("b.png")).unwrap(), data);
        let leftovers: Vec<_> = std::fs::read_dir(&hash_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }
}

#[cfg(test)]
mod lost_turn_notice_tests {
    use super::*;

    #[test]
    fn a_failed_reattach_warns_only_when_a_turn_was_running() {
        let Some(Event::ThreadNotice { message, .. }) =
            lost_turn_notice(true, "Gemini".into(), "the agent session never started")
        else {
            panic!("a running turn gets a notice");
        };
        assert!(message.starts_with("Lost track of the running Gemini turn"));
        assert!(message.contains("the agent session never started"));
        assert!(lost_turn_notice(false, "Gemini".into(), "x").is_none());
    }
}

#[cfg(test)]
mod shim_track_tests {
    use super::super::tests::{ev, open_session, send, started, state};
    use super::*;
    use crate::harness::ShimSnapshot;

    fn track(offset: u64) -> ShimTrack {
        ShimTrack {
            info: ShimInfo {
                socket: PathBuf::from("/nonexistent"),
                shim_pid: 0,
                child_pid: 0,
                snapshot: Arc::new(move || ShimSnapshot {
                    offset,
                    native_session_id: None,
                    driver: serde_json::Value::Null,
                }),
            },
            ledger: Ledger::new(0),
            noted: false,
            saved: (None, serde_json::Value::Null),
            selection: state().summary.selection,
        }
    }

    /// ACP agents answer `initialize` and name their session only after the open, when the
    /// row is already written. The row must be written again with them: a later daemon
    /// refuses to re-attach a row without ("the agent session never started").
    #[test]
    fn a_session_id_learned_after_the_open_reaches_the_store() {
        let mut st = state();
        send(&mut st, "one");
        open_session(&mut st);
        let snap = Arc::new(Mutex::new(ShimSnapshot {
            offset: 10,
            native_session_id: None,
            driver: serde_json::json!({ "initialize": null }),
        }));
        let mut t = track(0);
        let shared = snap.clone();
        t.info.snapshot = Arc::new(move || shared.lock().unwrap().clone());
        t.saved = (None, serde_json::json!({ "initialize": null }));
        assert!(matches!(
            t.store_op(&st, || true),
            Some(ProjectionOp::ShimProgress {
                stdout_offset: 10,
                ..
            })
        ));
        {
            let mut s = snap.lock().unwrap();
            s.native_session_id = Some("sess-1".into());
            s.driver = serde_json::json!({ "initialize": { "protocolVersion": 1 } });
        }
        // Another agent picked meanwhile is not the one this shim holds.
        let held = st.summary.selection.harness.clone();
        st.summary.selection.harness = tandem_proto::HarnessRef {
            kind: tandem_proto::HarnessKind::Codex,
            agent: None,
        };
        assert_ne!(held, st.summary.selection.harness);
        let Some(ProjectionOp::UpsertShim(row)) = t.store_op(&st, || true) else {
            panic!("the row must be written again");
        };
        assert_eq!(row.native_session_id.as_deref(), Some("sess-1"));
        assert_eq!(row.driver["initialize"]["protocolVersion"], 1);
        assert_eq!(row.stdout_offset, 10);
        assert_eq!(row.harness, held);
        assert!(t.store_op(&st, || true).is_none(), "nothing new");
    }

    /// A notice (or a turn completion) committed while an item streams changes only the
    /// ledger's counters: it must still reach the store, or a replay after a crash shows it
    /// again (and a replayed TurnCompleted would end the next run).
    #[test]
    fn counted_events_mid_item_are_persisted_and_not_replayed() {
        let mut st = state();
        send(&mut st, "one");
        open_session(&mut st);
        let mut t = track(100);
        for e in [
            started("a"),
            AdapterEvent::Notice {
                level: NoticeLevel::Warning,
                message: "careful".into(),
            },
        ] {
            t.noted |= t.ledger.note(&e);
            ev(&mut st, e, 1);
        }
        assert!(t.store_op(&st, || true).is_some(), "the item start is new");
        assert!(!st.live_items.is_empty());
        let notice = AdapterEvent::Notice {
            level: NoticeLevel::Warning,
            message: "again".into(),
        };
        t.noted |= t.ledger.note(&notice);
        ev(&mut st, notice.clone(), 2);
        assert!(
            t.store_op(&st, || true).is_some(),
            "a counted notice alone must update the store"
        );
        assert_eq!(t.ledger.notices, 2);
        // What a re-attach builds from the stored ledger drops both replayed notices.
        let stored = Ledger::from_json(&t.ledger.to_json());
        let mut f = ReplayFilter::new(&stored, &HashMap::new());
        assert_eq!(f.apply(notice.clone()), None);
        assert_eq!(f.apply(notice.clone()), None);
        assert_eq!(f.apply(notice.clone()), Some(notice));
        assert!(!t.store_op(&st, || true).is_some(), "nothing new");
    }
}
