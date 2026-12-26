//! Harness drivers (SPEC §5). A driver turns a CLI's protocol (Claude stream-json, Codex
//! app-server, ACP) into [`AdapterEvent`]s and [`SessionCommand`]s. Orchestration reads
//! [`Caps`], never harness names; per-agent quirks live in an audited quirk table in the driver.
//!
//! [`AdapterEvent`] and [`SessionCommand`] are frozen in M0: drivers (M1) and the thread actor
//! are built in parallel against them.

pub mod acp;
pub mod aside;
pub mod bench;
pub mod claude;
pub mod codex;
pub mod fake;
pub mod gemini;
pub mod handoff;
pub(crate) mod orphan;
pub mod replay;
pub mod recap;
pub mod title;

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tandem_proto::{
    AccountId, AccountInfo, ApprovalOption, AuthState, Author, CommandInfo, Effort,
    FullAccessOverride, HarnessRef, InteractionMode, ItemKind, ItemMeta, ItemStatus, ModelInfo,
    NoticeLevel, Question, RequestAnswer, RequestKind, RuntimeMode, ThreadId, TokenUsage,
    UsageWindow,
};
use tokio::sync::mpsc;

/// What a harness (for a given account) can do.
///
/// The serde forms of this and of [`SessionCommand`]/[`AdapterEvent`] are the frame format of
/// replay fixtures (`tandem.adapter.v1`, see [`replay`]); they never cross the client wire.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Caps {
    pub fork: bool,
    /// Can roll its conversation back to a turn (required before a git revert).
    pub rollback: bool,
    /// Accepts input into a running turn (otherwise steer = cancel + re-prompt).
    pub steer: bool,
    pub plan_mode: bool,
    pub images: bool,
    /// Can use streamable-HTTP MCP servers (else the gateway needs a stdio shim).
    pub mcp_http: bool,
    /// Off until verified per harness (SPEC §6, §15).
    pub native_cross_account_resume: bool,
    pub set_model_mid_session: bool,
    pub effort: bool,
    /// Can stop one background task without ending the turn.
    pub stop_task: bool,
    /// Rolls back by forking its session at the newest kept turn when it next opens
    /// ([`SessionSpec::fork_at`], Claude `--resume-session-at --fork-session`) instead of in a
    /// live session; turn ids arrive late, in [`AdapterEvent::TurnIdentified`].
    pub rollback_by_fork: bool,
    /// Modes the harness can enforce natively; others fall back to the nearest lower mode.
    pub modes: Vec<RuntimeMode>,
}

impl Caps {
    /// Capability names for `HarnessInfo.caps`.
    pub fn names(&self) -> Vec<&'static str> {
        [
            (self.fork, "fork"),
            (self.rollback, "rollback"),
            (self.steer, "steer"),
            (self.plan_mode, "plan_mode"),
            (self.images, "images"),
            (self.mcp_http, "mcp_http"),
            (
                self.native_cross_account_resume,
                "native_cross_account_resume",
            ),
            (self.set_model_mid_session, "set_model_mid_session"),
            (self.effort, "effort"),
            (self.stop_task, "stop_task"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect()
    }

    /// The strongest supported mode not above `wanted` (SPEC §10.3: show the mode in effect).
    pub fn effective_mode(&self, wanted: RuntimeMode) -> RuntimeMode {
        self.modes
            .iter()
            .copied()
            .filter(|m| *m <= wanted)
            .max()
            .unwrap_or(RuntimeMode::ApprovalRequired)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AccountHome {
    /// The harness's normal config dir (account 0).
    Default,
    /// A tandem-managed shadow home (SPEC §6).
    Shadow(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountEnv {
    pub account_id: AccountId,
    pub home: AccountHome,
    /// Extra environment from the quirk table (config-dir vars, keyring workarounds).
    pub env: Vec<(String, String)>,
}

/// Maps an account to the home and quirk env its harness runs with, outside a session
/// (`model.list`, auth checks, pre-warm). `serve` wires M2's account manager
/// ([`crate::accounts::Accounts::env_for`]); [`default_resolver`] is for tests and tools with
/// no account manager.
pub type AccountResolver =
    Arc<dyn Fn(&AccountInfo) -> BoxFuture<'static, Result<AccountEnv, HarnessError>> + Send + Sync>;

/// Every account on the harness's own default home with no overrides (no account manager).
pub fn default_resolver() -> AccountResolver {
    Arc::new(|a: &AccountInfo| {
        let env = AccountEnv {
            account_id: a.account_id,
            home: AccountHome::Default,
            env: Vec::new(),
        };
        Box::pin(async move { Ok(env) })
    })
}

/// A downstream MCP endpoint served by the gateway for this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpEndpoint {
    /// Original server name, so `mcp__<name>__*` permission rules keep working.
    pub name: String,
    pub url: String,
    /// 0600 file holding the session's bearer token; never put on argv.
    pub token_file: PathBuf,
}

/// OS sandbox applied by `tandem-shim` around the harness (SPEC §10.6).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SandboxProfile {
    /// `~/.tandem`, shadow-home credentials, the daemon socket.
    pub deny_read: Vec<PathBuf>,
    pub allow_write: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSpec {
    pub thread_id: ThreadId,
    pub account: AccountEnv,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub mode: RuntimeMode,
    pub interaction: InteractionMode,
    pub mcp: Vec<McpEndpoint>,
    pub sandbox: SandboxProfile,
    /// Native session id to resume (tandem-minted for Claude, thread id for Codex).
    pub resume: Option<String>,
    /// With `resume`: continue a fork of that session cut after this turn id (a `git.revert`
    /// on a `Caps::rollback_by_fork` harness). The fork's id comes in `SessionStarted`.
    pub fork_at: Option<String>,
}

/// One prompt, with attachments already materialized as files the harness can read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnSpec {
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<PathBuf>,
    pub author: Author,
    /// min(session mode, initiator cap); the driver enforces it natively for this turn.
    pub cap: RuntimeMode,
    pub interaction: InteractionMode,
    /// The per-axis cap (SPEC §10.3) for a non-owner or tainted turn; `None` for an uncapped
    /// owner turn. Drivers enforce each axis natively per turn (M5 trust track,
    /// `docs/M5-INTERFACES.md` §6): Claude permission rules / `set_permission_mode`, Codex
    /// `approvalPolicy` + `sandboxPolicy`, ACP mode plus tandem's own checks on `fs/*` and
    /// `terminal/*`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_cap: Option<tandem_proto::TurnCap>,
}

/// The driver's own key for an item or request (tool_use id, Codex item id, ...). The actor
/// maps keys to `ItemId`/`RequestId`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NativeKey(pub String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionCommand {
    SendTurn(TurnSpec),
    Steer(TurnSpec),
    /// `cancel_queued`: also drop input the harness queued itself.
    Interrupt {
        cancel_queued: bool,
    },
    Answer {
        key: NativeKey,
        answer: RequestAnswer,
    },
    SetModel {
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<Effort>,
    },
    SetMode {
        mode: RuntimeMode,
        interaction: InteractionMode,
    },
    StopTask {
        task_id: String,
    },
    /// Drop the last `turns` turns from the conversation (`git.revert`; only sent when
    /// `Caps::rollback`, after [`Harness::check_rollback`] accepted the same plan).
    /// `before_turn_id`: the native id of the oldest turn dropped, when the harness reported
    /// ids for every dropped turn (Codex `thread/revert{beforeTurnId}`); the driver then
    /// drops that turn and every later one instead of counting.
    Rollback {
        turns: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_turn_id: Option<String>,
    },
    /// Graceful close (stdin EOF for Claude); the driver emits `Exited` when done.
    Close,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Interrupted,
    Failed {
        message: String,
    },
    UsageLimit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reset_ms: Option<u64>,
    },
}

/// Everything a driver reports. Decoding is additive: anything the typed view does not cover
/// stays in `raw`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AdapterEvent {
    SessionStarted {
        native_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default)]
        caps: Caps,
        /// Models and slash commands the session's initialize reported (SPEC §5); empty when
        /// the harness reports none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<ModelInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        commands: Vec<CommandInfo>,
    },
    TurnStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_turn_id: Option<String>,
    },
    /// The harness's id for the current turn, when it is only known late (Claude: the turn's
    /// last main-loop assistant message, the cursor `--resume-session-at` takes). Sent before
    /// the turn's `TurnCompleted`.
    TurnIdentified {
        native_turn_id: String,
    },
    ItemStarted {
        key: NativeKey,
        kind: ItemKind,
        #[serde(default)]
        meta: ItemMeta,
        /// Subagent nesting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<NativeKey>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
    TextDelta {
        key: NativeKey,
        text: String,
    },
    ItemUpdated {
        key: NativeKey,
        #[serde(default)]
        meta: ItemMeta,
    },
    ItemCompleted {
        key: NativeKey,
        status: ItemStatus,
        /// Authoritative final text when the harness sends one (replaces streamed deltas).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        final_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
    RequestOpened {
        key: NativeKey,
        kind: RequestKind,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<ApprovalOption>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<Question>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        full_access_override: Option<FullAccessOverride>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<NativeKey>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
    /// The harness withdrew a request (turn ended, auto-resolved).
    RequestWithdrawn {
        key: NativeKey,
    },
    Usage {
        usage: TokenUsage,
    },
    RateLimits {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        windows: Vec<UsageWindow>,
    },
    ModelChanged {
        model: String,
    },
    ModeChanged {
        mode: RuntimeMode,
    },
    TurnCompleted {
        outcome: TurnOutcome,
    },
    Notice {
        level: NoticeLevel,
        message: String,
    },
    /// `will_retry`: the harness is retrying on its own; not terminal.
    Error {
        message: String,
        #[serde(default)]
        will_retry: bool,
    },
    /// The harness said, definitely, that it has no conversation with the id it was told to
    /// resume (Claude's `resume_target_not_found`, Codex's missing rollout). Only this makes
    /// the actor forget the stored id: a resume that fails any other way (a crash, a retired
    /// app-server, a refused lease) keeps it for the next turn.
    ResumeNotFound {
        native_session_id: String,
    },
    Exited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
    },
}

/// The newest turn a revert keeps, as the actor knows it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum KeptTurn {
    /// No turn is kept: the conversation goes back to its start.
    Nothing,
    /// The harness's id of the newest kept turn.
    Turn(String),
    /// Kept turns exist but their ids were never reported (older checkpoints, harnesses
    /// without turn ids).
    #[default]
    Unknown,
}

/// What a `git.revert` asks the conversation to drop (SPEC §8), checked by
/// [`Harness::check_rollback`] before any file is touched.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RollbackPlan {
    /// The native session the turns ran in.
    pub session: String,
    /// Turns to drop.
    pub turns: u32,
    /// Native ids of the dropped turns, oldest first. Empty unless the harness reported an id
    /// for every dropped turn (then `turns == drop_turns.len()`).
    pub drop_turns: Vec<String>,
    pub keep: KeptTurn,
}

impl RollbackPlan {
    /// The oldest dropped turn, for `SessionCommand::Rollback::before_turn_id`.
    pub fn before_turn_id(&self) -> Option<String> {
        self.drop_turns.first().cloned()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("the agent's CLI is not installed on this machine, or is too old: {0}")]
    Unavailable(String),
    #[error("the account is signed out. Sign it in again under Settings → Accounts.")]
    SignedOut,
    #[error("not supported: {0}")]
    Unsupported(&'static str),
    #[error("the agent's session closed")]
    Closed,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("the agent sent something tandem did not understand: {0}")]
    Protocol(String),
}

/// What a harness reports about an account without opening a session (SPEC §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStatus {
    pub state: AuthState,
    /// Email or org after sign-in; the daemon refuses a second account with the same identity.
    pub identity: Option<String>,
}

impl Default for AuthStatus {
    fn default() -> Self {
        Self {
            state: AuthState::Unknown,
            identity: None,
        }
    }
}

pub trait Harness: Send + Sync {
    fn harness(&self) -> HarnessRef;
    fn capabilities(&self, account: &AccountInfo) -> Caps;

    /// Whether the harness's CLI is on this machine (`HarnessInfo.installed`). The default
    /// claims it is; a driver that knows its binary checks.
    fn installed(&self) -> bool {
        true
    }
    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>>;

    /// Opens a throwaway session that leaves nothing in the harness's own session history
    /// (thread titles: no `/resume` entry, no Codex thread). The default opens a normal
    /// session, for harnesses without a non-persistent mode.
    fn open_ephemeral(
        &self,
        spec: SessionSpec,
    ) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        self.open(spec)
    }

    /// Signed-in state and identity of `account` (M2 drivers run the harness's own status
    /// check). The default knows nothing.
    fn auth_status(
        &self,
        account: &AccountInfo,
    ) -> BoxFuture<'_, Result<AuthStatus, HarnessError>> {
        let _ = account;
        Box::pin(async { Ok(AuthStatus::default()) })
    }

    /// Confirms, before `git.revert` touches any file, that the harness can drop exactly
    /// `plan`'s turns from its conversation (SPEC §8: reject before touching files). Only
    /// asked when `Caps::rollback` and turns are to be dropped. The default trusts the actor's
    /// count: harnesses without a turn listing have nothing better to check against.
    fn check_rollback(
        &self,
        account: AccountEnv,
        plan: RollbackPlan,
    ) -> BoxFuture<'_, Result<(), HarnessError>> {
        let _ = (account, plan);
        Box::pin(async { Ok(()) })
    }

    /// `/`-commands `account` offers in `cwd`, for `command.list` before the thread's session
    /// exists. The default lists none; sessions report theirs in `SessionStarted`.
    fn commands(
        &self,
        account: AccountEnv,
        cwd: PathBuf,
    ) -> BoxFuture<'_, Result<Vec<CommandInfo>, HarnessError>> {
        let _ = (account, cwd);
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Models `account` may use, for `model.list` before any session exists. The default
    /// lists none; sessions still report theirs in `SessionStarted`.
    fn models(&self, account: &AccountInfo) -> BoxFuture<'_, Result<Vec<ModelInfo>, HarnessError>> {
        let _ = account;
        Box::pin(async { Ok(Vec::new()) })
    }

    /// The shim holding `thread`'s live session, when the harness runs one per thread under
    /// `tandem-shim` (the actor persists it to re-attach after a restart).
    fn shim_info(&self, thread: ThreadId) -> Option<ShimInfo> {
        let _ = thread;
        None
    }

    /// Re-attaches to a session whose shim outlived the previous daemon, replaying its output
    /// from `from.offset` (SPEC §4.4 Startup).
    fn reattach(
        &self,
        spec: SessionSpec,
        from: ShimResume,
    ) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        let _ = (spec, from);
        Box::pin(async { Err(HarnessError::Unsupported("re-attach")) })
    }
}

/// The agent's name as the app shows it ("Claude", "Codex", "Gemini"; an ACP agent by its id,
/// capitalized).
pub fn agent_name(h: &tandem_proto::HarnessRef) -> String {
    use tandem_proto::HarnessKind;
    match (h.kind, &h.agent) {
        (HarnessKind::Claude, _) => "Claude".into(),
        (HarnessKind::Codex, _) => "Codex".into(),
        (HarnessKind::Gemini, _) => "Gemini".into(),
        (HarnessKind::Acp, Some(a)) if a == gemini::AGENT_ID => "Gemini".into(),
        (HarnessKind::Acp, Some(a)) if !a.is_empty() => {
            let mut c = a.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        }
        (HarnessKind::Acp, _) => "The agent".into(),
    }
}

/// Set when the daemon is exiting: drivers whose handle is dropped then leave a shim-held CLI
/// running for the next daemon to re-attach (SPEC §4.4) instead of closing it.
pub static DAEMON_EXITING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether the daemon is exiting (see [`DAEMON_EXITING`]).
pub fn daemon_exiting() -> bool {
    DAEMON_EXITING.load(std::sync::atomic::Ordering::SeqCst)
}

/// What the store needs to re-attach a shim-held session after a restart, read at any time.
#[derive(Debug, Clone, PartialEq)]
pub struct ShimSnapshot {
    /// Just past the last stdout line whose events the driver has queued. Drivers store it
    /// (Release) only after those events are in the event queue.
    pub offset: u64,
    pub native_session_id: Option<String>,
    /// Driver-specific re-attach state.
    pub driver: Value,
}

/// A live session running under `tandem-shim` (SPEC §4.4).
#[derive(Clone)]
pub struct ShimInfo {
    pub socket: PathBuf,
    pub shim_pid: u32,
    pub child_pid: u32,
    pub snapshot: Arc<dyn Fn() -> ShimSnapshot + Send + Sync>,
}

impl std::fmt::Debug for ShimInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShimInfo")
            .field("socket", &self.socket)
            .field("child_pid", &self.child_pid)
            .finish_non_exhaustive()
    }
}

/// A persisted shim session to re-attach to.
#[derive(Debug, Clone, PartialEq)]
pub struct ShimResume {
    pub socket: PathBuf,
    /// Replay the shim's output from here.
    pub offset: u64,
    pub native_session_id: Option<String>,
    pub driver: Value,
}

/// Bounds for the command and event queues between actor and driver.
pub const COMMAND_QUEUE: usize = 64;
pub const EVENT_QUEUE: usize = 1024;

/// The actor's side of a live session.
#[derive(Debug)]
pub struct SessionHandle {
    pub caps: Caps,
    /// Set by a re-attach whose shim could not replay from the requested offset (its buffer
    /// overflowed while no daemon was attached): the replay starts later, so what the actor
    /// already holds cannot be matched to it byte for byte.
    pub replay_gap: bool,
    commands: mpsc::Sender<SessionCommand>,
    events: mpsc::Receiver<AdapterEvent>,
    /// The harness process (CLI, ACP agent, or the shared Codex app-server), when the driver
    /// knows it: the port scan walks its descendants.
    pid: Option<u32>,
}

/// The driver's side: read commands, write events.
#[derive(Debug)]
pub struct SessionEnd {
    pub commands: mpsc::Receiver<SessionCommand>,
    pub events: mpsc::Sender<AdapterEvent>,
}

impl SessionHandle {
    pub fn pair(caps: Caps) -> (Self, SessionEnd) {
        let (ctx, crx) = mpsc::channel(COMMAND_QUEUE);
        let (etx, erx) = mpsc::channel(EVENT_QUEUE);
        (
            Self {
                caps,
                replay_gap: false,
                commands: ctx,
                events: erx,
                pid: None,
            },
            SessionEnd {
                commands: crx,
                events: etx,
            },
        )
    }

    /// Names the session's harness process (see [`SessionHandle::pid`]).
    pub fn with_pid(mut self, pid: Option<u32>) -> Self {
        self.pid = pid;
        self
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    async fn send(&self, cmd: SessionCommand) -> Result<(), HarnessError> {
        self.commands
            .send(cmd)
            .await
            .map_err(|_| HarnessError::Closed)
    }

    /// Any command, for callers that carry commands as data (the actor's effect queue).
    pub async fn send_command(&self, cmd: SessionCommand) -> Result<(), HarnessError> {
        self.send(cmd).await
    }

    pub async fn send_turn(&self, turn: TurnSpec) -> Result<(), HarnessError> {
        self.send(SessionCommand::SendTurn(turn)).await
    }

    pub async fn steer(&self, turn: TurnSpec) -> Result<(), HarnessError> {
        self.send(SessionCommand::Steer(turn)).await
    }

    pub async fn interrupt(&self, cancel_queued: bool) -> Result<(), HarnessError> {
        self.send(SessionCommand::Interrupt { cancel_queued }).await
    }

    pub async fn answer(&self, key: NativeKey, answer: RequestAnswer) -> Result<(), HarnessError> {
        self.send(SessionCommand::Answer { key, answer }).await
    }

    pub async fn set_model(
        &self,
        model: String,
        effort: Option<Effort>,
    ) -> Result<(), HarnessError> {
        self.send(SessionCommand::SetModel { model, effort }).await
    }

    pub async fn set_mode(
        &self,
        mode: RuntimeMode,
        interaction: InteractionMode,
    ) -> Result<(), HarnessError> {
        self.send(SessionCommand::SetMode { mode, interaction })
            .await
    }

    pub async fn stop_task(&self, task_id: String) -> Result<(), HarnessError> {
        self.send(SessionCommand::StopTask { task_id }).await
    }

    pub async fn close(&self) -> Result<(), HarnessError> {
        self.send(SessionCommand::Close).await
    }

    /// Next event; `None` once the driver has gone away.
    pub async fn next_event(&mut self) -> Option<AdapterEvent> {
        self.events.recv().await
    }

    /// No event is waiting in the queue (with [`ShimSnapshot::offset`] read first, every event
    /// of the lines before it has been taken).
    pub fn queue_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// An event that is already waiting, without blocking (the actor batches these into one
    /// commit). `None` when the queue is empty or the driver has gone away.
    pub fn try_next_event(&mut self) -> Option<AdapterEvent> {
        self.events.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_mode_falls_back_to_nearest_lower() {
        let caps = Caps {
            modes: vec![RuntimeMode::ApprovalRequired, RuntimeMode::FullAccess],
            ..Caps::default()
        };
        assert_eq!(
            caps.effective_mode(RuntimeMode::Auto),
            RuntimeMode::ApprovalRequired
        );
        assert_eq!(
            caps.effective_mode(RuntimeMode::FullAccess),
            RuntimeMode::FullAccess
        );
        assert_eq!(
            Caps::default().effective_mode(RuntimeMode::Auto),
            RuntimeMode::ApprovalRequired
        );
    }

    #[test]
    fn cap_names() {
        let caps = Caps {
            steer: true,
            images: true,
            ..Caps::default()
        };
        assert_eq!(caps.names(), vec!["steer", "images"]);
    }
}
