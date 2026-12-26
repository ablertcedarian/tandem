//! Records shared by RPCs, events and snapshots.
//!
//! u64 counters (`seq`, byte offsets, millisecond timestamps, token counts) are JSON numbers
//! below 2^53 and are exported to TypeScript as `number` (the `#[specta(type = u32)]`
//! overrides only change the TS type, not the Rust width).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use specta::Type;
use specta_typescript::Unknown;

use crate::enums::*;
use crate::id::*;
use crate::principal::{Author, Principal, RoleGrant};

/// Per-thread durable event sequence number: dense, starts at 1.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Seq(pub u64);

impl Seq {
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

impl Type for Seq {
    fn definition(types: &mut specta::Types) -> specta::datatype::DataType {
        <u32 as Type>::definition(types)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
pub struct HarnessRef {
    pub kind: HarnessKind,
    /// ACP agent id from the registry or quirk table; `None` for Claude and Codex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// What a thread runs on. Changing any field is owner-only and applies at turn boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Selection {
    pub harness: HarnessRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<AccountId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    pub mode: RuntimeMode,
    #[serde(default)]
    pub interaction: InteractionMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ProjectInfo {
    pub project_id: ProjectId,
    pub name: String,
    /// Absolute path on the daemon's machine (redacted for non-owners).
    pub path: String,
    #[specta(type = u32)]
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ThreadSummary {
    pub thread_id: ThreadId,
    /// `None` for scratch threads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    pub title: String,
    pub status: ThreadStatus,
    pub selection: Selection,
    pub head_seq: Seq,
    #[specta(type = u32)]
    pub created_ms: u64,
    #[specta(type = u32)]
    pub updated_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub pinned_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub archived_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<ThreadId>,
    /// Set after non-owner input until the owner clears it (SPEC §10.3 taint).
    #[serde(default)]
    pub tainted: bool,
    /// Distinct principals currently subscribed (the "shared, N watching" banner).
    #[serde(default)]
    pub watchers: u32,
    // ---- M5 trust
    /// While `tainted`: the cap every turn keeps (the lowest non-owner cap seen since the
    /// owner last cleared the taint, SPEC §10.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taint_cap: Option<TurnCap>,
    /// Where the thread stands, for someone coming back to it (setting `threads.recap`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recap: Option<ThreadRecap>,
}

/// A short model-written recap of a thread, shown at its bottom. Plain text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ThreadRecap {
    pub goal: String,
    pub state: String,
    /// What waits on the user, else the next step; `None` when nothing is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// The last run it covers; an older one than the thread's last run is out of date.
    pub run_id: RunId,
    #[specta(type = u32)]
    pub made_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct ItemMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<String>,
    /// Tool input as the harness sent it (tool JSON, command line, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<Unknown>)]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Subagent nesting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_item_id: Option<ItemId>,
    /// Native id of background work this item tracks (Claude `task_id`); such an item can
    /// outlive its turn and is stopped with `task.stop`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ItemSnapshot {
    pub item_id: ItemId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    /// Dense per thread; used for paging.
    #[specta(type = u32)]
    pub ordinal: u64,
    pub kind: ItemKind,
    pub status: ItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Author>,
    pub meta: ItemMeta,
    /// Text so far. For an in-progress item this is the daemon's persisted length; clients
    /// truncate any local tail to it on reconnect.
    pub text: String,
    /// Full byte length; `text` may be a prefix when the body is large (fetch with `item.text`).
    #[specta(type = u32)]
    pub text_len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ApprovalOption {
    pub decision: ApprovalDecision,
    /// Harness-specific label ("Yes, and don't ask again for git").
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Question {
    pub id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default)]
    pub allow_free_text: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct OpenRequest {
    pub request_id: RequestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<ItemId>,
    pub kind: RequestKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ApprovalOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_access_override: Option<FullAccessOverride>,
    #[specta(type = u32)]
    pub opened_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationAction {
    Accept,
    Decline,
    Cancel,
}

/// A client's answer to an open request. The variant fixes the `ActionCategory`; the daemon
/// additionally checks that it fits the request's actual kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestAnswer {
    Approval {
        decision: ApprovalDecision,
        /// Text typed while the approval was pending: declines it and is sent as feedback.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    Input {
        /// Question id → answer (string, list of labels, ...).
        #[specta(type = BTreeMap<String, Unknown>)]
        answers: BTreeMap<String, Value>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        attachments: BTreeMap<String, Vec<Attachment>>,
    },
    Elicitation {
        action: ElicitationAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[specta(type = Option<Unknown>)]
        content: Option<Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Resolution {
    Answered {
        answer: RequestAnswer,
        by: Author,
    },
    /// The harness withdrew the request.
    Withdrawn,
    /// The turn ended (stop, crash, restart) with the request still open.
    Interrupted,
}

/// Content-addressed upload; bodies live in the daemon's blob store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct BlobRef {
    /// Lowercase hex SHA-256 of the raw bytes.
    pub sha256: String,
    #[specta(type = u32)]
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub blob: BlobRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct TurnInput {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

/// A prompt waiting for the current turn to end. It becomes the user message `item_id` when it
/// runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct QueueEntry {
    pub item_id: ItemId,
    pub author: Author,
    pub input: TurnInput,
    #[specta(type = u32)]
    pub queued_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct TokenUsage {
    #[specta(type = u32)]
    pub input: u64,
    #[specta(type = u32)]
    pub output: u64,
    #[serde(default)]
    #[specta(type = u32)]
    pub cached_input: u64,
    #[serde(default)]
    #[specta(type = u32)]
    pub reasoning: u64,
    /// Context window size and tokens in use, for the context % indicator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub context_used: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunOutcome {
    Completed,
    Interrupted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<Author>,
    },
    Failed {
        message: String,
    },
    /// Provider quota hit; the UI offers "Resume at reset" / "Continue on another account".
    UsageLimit {
        account_id: AccountId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[specta(type = Option<u32>)]
        reset_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct AccountInfo {
    pub account_id: AccountId,
    pub harness: HarnessRef,
    pub label: String,
    pub kind: AccountKind,
    pub auth: AuthState,
    /// Identity reported by the harness after sign-in (email, org); checked for duplicates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Account 0 for its harness: the existing login, no env overrides.
    #[serde(default)]
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<Effort>,
    #[serde(default)]
    pub images: bool,
}

/// A slash command or skill the harness offers (from its session initialize).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct CommandInfo {
    /// Without the leading slash.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Shown greyed after the name in the composer (`<file>`, `[message]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    /// A skill (`$name` in the composer) rather than a slash command (`/name`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub skill: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct HarnessInfo {
    pub harness: HarnessRef,
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Installed version is at or above tandem's supported floor.
    pub meets_floor: bool,
    /// Capability names from the driver (`fork`, `steer`, `plan_mode`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum SignInMethod {
    Browser,
    DeviceCode,
    ApiKey,
}

/// What a client shows to complete a sign-in started on the daemon (any device may ask).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct SignInChallenge {
    pub flow_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_code: Option<String>,
    /// The client must paste the final redirect URL or code back via `*.sign_in_complete`.
    #[serde(default)]
    pub paste_back: bool,
    #[specta(type = u32)]
    pub expires_ms: u64,
}

/// Where a daemon-run sign-in stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignInState {
    /// Waiting for the user (open the URL, enter the code, paste the code back).
    Pending,
    /// Signed in and the identity check passed.
    Completed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<String>,
    },
    Failed {
        message: String,
    },
    /// Nobody finished it before `expires_ms`.
    Expired,
}

/// The two answers to a usage-limited run (SPEC §6), plus withdrawing an armed resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UsageLimitAction {
    /// Send "continue" on the same account once the limit resets.
    ResumeAtReset,
    /// Withdraw an armed `ResumeAtReset`.
    CancelResume,
    /// Switch the thread to `account_id` and continue there (portable handoff unless the
    /// harness has verified native cross-account resume).
    ContinueOnAccount { account_id: AccountId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct UsageWindow {
    /// "5h", "weekly", "opus weekly", ...
    pub label: String,
    pub used_percent: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub reset_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct UsageSnapshot {
    pub account_id: AccountId,
    pub windows: Vec<UsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenUsage>,
    #[specta(type = u32)]
    pub as_of_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpScope {
    Global,
    Project { project_id: ProjectId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct EnvVar {
    pub name: String,
    /// Literal, `${VAR}` or a secret-store reference; never a plaintext secret.
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    Stdio {
        command: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env: Vec<EnvVar>,
    },
    Http {
        url: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        headers: Vec<EnvVar>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum McpStatus {
    Connected,
    NeedsSignIn,
    Disconnected,
    Error,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct McpServerInfo {
    /// Normalized to `[a-z0-9_-]`; the original name harness rules refer to.
    pub name: String,
    pub scope: McpScope,
    pub transport: McpTransport,
    pub status: McpStatus,
    #[serde(default)]
    pub tool_count: u32,
    /// Where the importer found it (`~/.claude.json`, `.mcp.json`, codex `config.toml`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Usable by turns that non-owners start (default off).
    #[serde(default)]
    pub shared_with_members: bool,
    /// Why the last connection failed, in the server's words, while `status` is `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a stored secret is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum McpSecretKind {
    /// The tokens of a finished sign-in to a server.
    SignIn,
    /// A pre-registered OAuth client's id or secret.
    OauthClient,
    /// Added by the user, or moved out of an imported config.
    Secret,
}

/// One entry of the gateway's secret store. Never carries the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct McpSecretInfo {
    pub name: String,
    pub kind: McpSecretKind,
    /// The servers that use it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub used_by: Vec<String>,
    /// When a sign-in ends, if it does not renew itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub expires_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct McpImportSkip {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct McpImportReport {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub skipped: Vec<McpImportSkip>,
    /// Project `.mcp.json` servers waiting for the owner's trust prompt.
    pub needs_trust: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointState {
    Captured,
    TooLarge,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct CheckpointInfo {
    pub run_id: RunId,
    pub ordinal: u32,
    /// `refs/tandem/checkpoints/<thread>/<ordinal>`.
    pub ref_name: String,
    pub state: CheckpointState,
    pub files_changed: u32,
    #[specta(type = u32)]
    pub captured_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DiffTarget {
    /// Changes made during one turn (checkpoint n-1 → n).
    Turn { run_id: RunId },
    /// Worktree vs HEAD.
    Uncommitted,
    /// Branch vs its base (merge-base).
    Branch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Add,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Hunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct FileDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub additions: u32,
    pub deletions: u32,
    #[serde(default)]
    pub binary: bool,
    pub hunks: Vec<Hunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Diff {
    pub target: DiffTarget,
    pub files: Vec<FileDiff>,
    /// Capture or rendering hit a size limit; the list is incomplete.
    #[serde(default)]
    pub truncated: bool,
}

/// A `file.read` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct FileContent {
    /// Path relative to the thread's root, `/`-separated.
    pub path: String,
    /// Size on disk in bytes.
    #[specta(type = u32)]
    pub size: u64,
    /// Guessed from the extension (and content for unknown text), e.g. `text/markdown`.
    pub mime: String,
    pub body: FileBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FileBody {
    Text {
        text: String,
    },
    /// Not valid UTF-8 (or contains NUL bytes); no content is sent.
    Binary,
    /// Larger than the read limit; no content is sent.
    TooLarge {
        #[specta(type = u32)]
        limit: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PtyInfo {
    pub pty_id: PtyId,
    /// Raw bytes flow on this channel, not through RPCs.
    pub channel_id: ChannelId,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Set once the process ended; the PTY stays listed (final screen, output) until closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<PtyExitStatus>,
}

/// How a PTY's process ended: an exit code, or the signal that killed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PtyExitStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ForwardInfo {
    pub port: u16,
    pub host: String,
    pub channel_id: ChannelId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Detected automatically (dev-server output) rather than opened by hand.
    #[serde(default)]
    pub detected: bool,
    /// For detected ports: the thread whose terminal or agent opened the listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    /// For detected ports: the daemon PTY the listening process descends from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pty_id: Option<PtyId>,
    /// For detected ports: the listening process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

/// Daemon-side settings scopes. Device settings never reach the daemon. Resolution order:
/// project > daemon > defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SettingsScope {
    Daemon,
    Project { project_id: ProjectId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct SettingsDoc {
    pub scope: SettingsScope,
    /// Values explicitly set at this scope (an object keyed by dotted setting names).
    #[specta(type = BTreeMap<String, Unknown>)]
    pub values: BTreeMap<String, Value>,
    /// Fully resolved values for this scope after applying the resolution order.
    #[specta(type = BTreeMap<String, Unknown>)]
    pub effective: BTreeMap<String, Value>,
    /// Where each effective value came from (keys as in `effective`). Empty from daemons that
    /// predate it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, SettingSource>,
    /// The project's repo `tandem.json` (project scope only, when the file exists).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoSettings>,
}

/// Which layer an effective setting value comes from (SPEC §11.3: per-project override >
/// repo `tandem.json` > daemon > built-in default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum SettingSource {
    Default,
    Daemon,
    /// The project's repo `tandem.json` (only once the owner trusted this version of it).
    Repo,
    /// A per-project override set through `settings.set`.
    Project,
}

/// A project's repo `tandem.json` as the daemon read it. Its values apply only after the owner
/// trusts this exact content (`settings.trust_repo` with `sha256`), like a project `.mcp.json`
/// server: anyone who can push to the repository can edit the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct RepoSettings {
    /// Absolute path of the file on the daemon's machine.
    pub path: String,
    /// Hex SHA-256 of the file's bytes; trust is bound to it, so an edit asks again.
    pub sha256: String,
    /// The valid project-scoped values the file sets (dotted keys).
    #[specta(type = BTreeMap<String, Unknown>)]
    pub values: BTreeMap<String, Value>,
    pub trusted: bool,
    /// Entries ignored: unknown or daemon-only keys, bad values, or a file that is not JSON.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct MemberInfo {
    pub member_id: MemberId,
    pub principal: Principal,
    pub thread_id: ThreadId,
    pub role: Role,
    #[specta(type = u32)]
    pub joined_ms: u64,
    #[serde(default)]
    pub online: bool,
    /// The member's per-axis turn cap; `None` = [`TurnCap::NON_OWNER_DEFAULT`] (M5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<TurnCap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<Quota>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<MemberUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct InviteInfo {
    pub invite_id: InviteId,
    pub threads: Vec<ThreadId>,
    pub role: Role,
    pub max_uses: u32,
    pub uses: u32,
    #[specta(type = u32)]
    pub expires_ms: u64,
    pub knock: bool,
    #[serde(default)]
    pub revoked: bool,
    /// The join link; returned once, on creation. The secret lives only in its fragment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Knock {
    pub invite_id: InviteId,
    pub principal_id: PrincipalId,
    pub name: String,
    pub requested_role: Role,
    #[specta(type = u32)]
    pub at_ms: u64,
    /// What the knocking client says it is (shown to the owner; not trusted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceInfo>,
    /// Short fingerprint of the knocking client's Noise static key (M5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PresencePeer {
    pub principal_id: PrincipalId,
    pub name: String,
    pub client: ClientKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewing_item: Option<ItemId>,
    #[serde(default)]
    pub typing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub idle_since_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct DeviceInfo {
    pub name: String,
    pub kind: ClientKind,
    /// `macos-arm64`, `ios`, `android`, `web`, ...
    pub platform: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct SearchHit {
    pub thread_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<ItemId>,
    pub title: String,
    pub snippet: String,
}

/// Everything a client needs to render a thread without replaying its log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ThreadSnapshot {
    pub thread: ThreadSummary,
    /// Live events after the snapshot start at `head_seq + 1`.
    pub head_seq: Seq,
    /// The newest window of items, oldest first.
    pub items: Vec<ItemSnapshot>,
    pub open_requests: Vec<OpenRequest>,
    pub queue: Vec<QueueEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run: Option<RunId>,
    /// Older items exist; page with `thread.history`.
    pub has_more_before: bool,
    /// Latest token usage the harness reported (the running turn's, else the last turn's), for
    /// the context % indicator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// How the newest finished run ended, while no run is active: a reopened thread can say
    /// why its last turn failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<RunOutcome>,
}

/// How a daemon setting's value is shaped, for settings pages rendered from the schema
/// (SPEC §11.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SettingKind {
    Bool,
    String,
    OneOf { choices: Vec<String> },
}

/// One row of `settings.schema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct SettingInfo {
    /// Dotted key, as `settings.get/set` use it.
    pub key: String,
    pub kind: SettingKind,
    /// `null` is a valid value (it means "use the built-in behaviour").
    #[serde(default)]
    pub nullable: bool,
    /// Settable per project as well as per daemon.
    #[serde(default)]
    pub project: bool,
    #[specta(type = Unknown)]
    pub default: Value,
    pub doc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct DiagnosticCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// What the diagnostics view shows about a daemon (SPEC §11.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct DiagnosticsReport {
    pub daemon_version: String,
    pub daemon_id: String,
    #[specta(type = u32)]
    pub uptime_ms: u64,
    pub loaded_threads: u32,
    pub connections: u32,
    /// `tandemd doctor` checks, run read-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<DiagnosticCheck>,
    /// Daemon counters (actor, hub, store), by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[specta(type = BTreeMap<String, u32>)]
    pub counters: BTreeMap<String, u64>,
    /// Recent warning and error log lines, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_tail: Vec<String>,
}

/// The OPEN label of a client-opened upload channel (bulk priority, uncompressed). The client
/// then sends exactly `size` bytes as DATA; the daemon checks the hash, stores the blob and
/// answers with one message on the same channel, an encoded `ServerMsg::Ok { id: 0, result:
/// RpcOk::Blob }` or `ServerMsg::Err`, then closes it. Uploads larger than an inline
/// `blob.put` go this way so they never hold up control traffic (SPEC §3 scheduler).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct UploadRequest {
    pub mime: String,
    #[specta(type = u32)]
    pub size: u64,
    /// Lowercase hex SHA-256 of the bytes that follow.
    pub sha256: String,
    // ---- M5 base
    /// The thread the upload is for (M5 §5), like `blob.put`'s: required for non-owners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
}

// ---- M5: pairing, devices, caps, quotas, audit, relay (docs/M5-INTERFACES.md §4)

/// What `pairing.start` returns. `link` holds the single-use secret in its fragment
/// (`tandem://pair#...`, see `relay::PairingLink`): show it as a QR code, never log it. Secret
/// class: travels on channel 0 only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PairingOffer {
    pub pairing_id: PairingId,
    pub link: String,
    #[specta(type = u32)]
    pub expires_ms: u64,
}

/// A device that claimed a pairing and waits for the owner to type its SAS
/// (`pairing.confirm`). Sent to owner clients on the shell stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PairingRequest {
    pub pairing_id: PairingId,
    pub device: DeviceInfo,
    /// Short fingerprint of the device's Noise static key.
    pub key_fingerprint: String,
    #[specta(type = u32)]
    pub at_ms: u64,
}

/// An enrolled device (owner device, member device or guest key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct DeviceRecord {
    pub device_id: DeviceId,
    pub principal: Principal,
    pub info: DeviceInfo,
    pub key_fingerprint: String,
    #[specta(type = u32)]
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub last_seen_ms: Option<u64>,
    /// Guest keys end with their invite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub expires_ms: Option<u64>,
    #[serde(default)]
    pub online: bool,
    /// A push token is registered for this device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<PushPlatform>,
}

/// Sent once on channel 0 to a pending connection that was just admitted (pairing confirmed
/// or knock admitted). The client stores `device_secret` in its keychain, then reconnects with
/// psk = `psk_device(device_secret, device_id)`. Secret class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Enrollment {
    pub device_id: DeviceId,
    pub principal: Principal,
    pub roles: Vec<RoleGrant>,
    /// 32 bytes, base64url without padding.
    pub device_secret: String,
    /// Daemon-signed relay route grant (`relay::GrantClaims`), refreshed with `relay.grant`.
    pub grant: String,
    #[specta(type = u32)]
    pub grant_expires_ms: u64,
    /// Guest enrollments end with their invite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub expires_ms: Option<u64>,
}

/// A non-owner's turn cap, per axis (SPEC §10.3). Effective per turn: the session mode capped
/// by `mode`, and each axis decided by the daemon from the harness's tool request (unknown
/// requests count as `exec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
pub struct TurnCap {
    /// Ceiling on the runtime mode.
    pub mode: RuntimeMode,
    /// Shell commands and anything that runs code.
    pub exec: CapLevel,
    /// Network access by tools (web fetch, curl, MCP servers that reach out).
    pub network: CapLevel,
    /// File writes outside the session worktree.
    pub writes_outside_worktree: CapLevel,
}

impl TurnCap {
    /// SPEC §10.3: non-owners default to "ask" for exec, network and writes outside the
    /// worktree; edits inside the worktree are auto-accepted.
    pub const NON_OWNER_DEFAULT: Self = Self {
        mode: RuntimeMode::AutoAcceptEdits,
        exec: CapLevel::Ask,
        network: CapLevel::Ask,
        writes_outside_worktree: CapLevel::Ask,
    };

    /// No restriction beyond the session mode (the owner's own turns).
    pub const UNCAPPED: Self = Self {
        mode: RuntimeMode::FullAccess,
        exec: CapLevel::Allow,
        network: CapLevel::Allow,
        writes_outside_worktree: CapLevel::Allow,
    };

    /// The stricter of two caps on every axis (taint keeps the lowest cap seen).
    pub fn min(self, other: Self) -> Self {
        Self {
            mode: self.mode.min(other.mode),
            exec: self.exec.min(other.exec),
            network: self.network.min(other.network),
            writes_outside_worktree: self
                .writes_outside_worktree
                .min(other.writes_outside_worktree),
        }
    }

    /// Whether this cap is at or below `ceiling` on every axis (a steer into a running turn is
    /// allowed only when the running turn's cap is at or below the steerer's).
    pub fn within(self, ceiling: Self) -> bool {
        self.min(ceiling) == self
    }

    /// `min(session mode, cap.mode)`.
    pub fn effective_mode(self, session: RuntimeMode) -> RuntimeMode {
        session.min(self.mode)
    }
}

/// Per-member limits on the owner's subscription (SPEC §10.4). `None` = unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct Quota {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns_per_hour: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub tokens_per_day: Option<u64>,
}

/// What a member spent, for attribution and quota checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct MemberUsage {
    pub turns_last_hour: u32,
    #[specta(type = u32)]
    pub tokens_today: u64,
}

/// Per-session sharing switches the owner controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct ShareSettings {
    /// Non-owner members may watch this session's PTYs (never type into them). Default off.
    #[serde(default)]
    pub pty_view: bool,
}

/// One row of the audit log (daemon-wide; `thread_id` set for session actions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct AuditEntry {
    /// Monotonic per daemon; page with `audit.list{before}`.
    #[specta(type = u32)]
    pub audit_seq: u64,
    #[specta(type = u32)]
    pub at_ms: u64,
    pub actor: Author,
    pub action: AuditAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    /// Who or what was acted on (member id, device id, request id, port), as text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// One line, never message content or secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The daemon's relay link, for settings and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct RelayStatus {
    pub state: RelayLinkState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub daemon_id: String,
    /// Client connections currently spliced through the relay.
    #[serde(default)]
    pub clients: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

// ---- direct connections (SPEC §10.1a; docs/M5-INTERFACES.md §15)

/// How a route reaches the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    /// Straight to the daemon's direct listener (LAN or Tailscale): WebSocket, then Noise.
    Direct,
    /// Through the relay (`relay.url`): WebSocket to the relay, spliced to the daemon.
    Relay,
}

/// Where a route's address came from: a UI label and the default priority
/// (`RouteVia::rank`, lower first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum RouteVia {
    /// The daemon's own loopback address (only when the owner binds it explicitly).
    Loopback,
    /// A private LAN address (RFC 1918, IPv6 ULA, link-local excluded).
    Lan,
    /// A Tailscale address (100.64.0.0/10 or fd7a:115c:a1e0::/48).
    Tailscale,
    /// The daemon's Tailscale MagicDNS name.
    MagicDns,
    /// An address the owner listed in `network.direct.bind` that fits none of the above.
    Manual,
    /// The relay.
    Relay,
}

impl RouteVia {
    /// Default priority: same machine, then LAN (fastest at home), then Tailscale by address,
    /// then by name (needs MagicDNS on the client), then explicit addresses, relay last.
    pub fn rank(self) -> u8 {
        match self {
            Self::Loopback => 0,
            Self::Lan => 1,
            Self::Tailscale => 2,
            Self::MagicDns => 3,
            Self::Manual => 4,
            Self::Relay => 9,
        }
    }
}

/// One way to reach a daemon. Routes are **hints**: anyone can claim an address, so a client
/// only ever trusts the daemon it reached through the Noise handshake with the pinned `dk`.
/// They travel in link fragments, `Welcome.routes` and `network.status`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
pub struct RouteHint {
    pub kind: RouteKind,
    pub via: RouteVia,
    /// `ws://100.101.102.103:47821`, `wss://box.tail1234.ts.net:47821`, `wss://relay.example`.
    pub url: String,
}

/// The daemon's direct listener, for settings and diagnostics (`network.status`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct NetworkStatus {
    /// `network.direct.enabled`.
    pub enabled: bool,
    /// Addresses the listener is bound to right now (`ip:port`).
    pub listening: Vec<String>,
    /// Whether the listener terminates TLS (`wss://` routes).
    #[serde(default)]
    pub tls: bool,
    /// Every route a client can try, in default priority order (direct, then relay).
    pub routes: Vec<RouteHint>,
    /// Connections currently open over the direct listener (after the handshake).
    #[serde(default)]
    pub clients: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Addresses this machine has that a remote device could use, whether or not the
    /// listener is on or bound to them (Settings › Network access offers them as choices).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detected: Vec<DetectedAddr>,
    /// What Tailscale says about this machine (`tailscale status --json`, read-only); absent
    /// when the CLI is missing or Tailscale is not running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<TailscaleInfo>,
    /// Where a phone's browser opens the web app this daemon serves (`network.web.*`),
    /// best first (`http://<tailscale ip>:<port>`); empty when it serves none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web: Vec<String>,
}

/// One interface address of the daemon's machine (`network.status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct DetectedAddr {
    /// Interface name (`tailscale0`, `en0`, `wlan0`).
    pub iface: String,
    pub ip: String,
    /// `lan` or `tailscale` (`loopback` only for the owner's explicit choices).
    pub via: RouteVia,
    /// Whether the listener is bound to this address right now.
    #[serde(default)]
    pub bound: bool,
}

/// Tailscale on the daemon's machine.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
pub struct TailscaleInfo {
    /// MagicDNS name without the trailing dot (`devbox.tail1234.ts.net`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_name: Option<String>,
    pub ips: Vec<String>,
}

// ---- pull requests

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PrMergeable {
    Mergeable,
    Conflicting,
    Unknown,
}

/// The PR's checks, folded from `statusCheckRollup`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PrChecks {
    pub passed: u32,
    pub failed: u32,
    pub pending: u32,
    /// Names of the failing checks, sorted.
    pub failing: Vec<String>,
}

/// A pull request as `gh pr view` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PullRequestInfo {
    pub number: u32,
    pub url: String,
    pub title: String,
    pub state: PrState,
    pub is_draft: bool,
    pub head_branch: String,
    /// Head commit; auto-fix keys failures on it.
    pub head_sha: String,
    pub checks: PrChecks,
    pub mergeable: PrMergeable,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`, when there is a decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_decision: Option<String>,
    /// Reviews plus conversation comments: auto-fix reacts when it grows.
    pub feedback_count: u32,
}

/// Why a pull request is in a thread's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PrSource {
    /// The PR for the thread's branch (threads in a project).
    Branch,
    /// The thread opened it (`gh pr create`, an MCP `create_pull_request`).
    Opened,
    /// The user added it by number or URL (`pr.add`).
    Added,
    /// Linked in the thread, shown only while the thread has no other PR.
    Mentioned,
}

/// One pull request in a thread's list, with its own auto-fix state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PullRequestEntry {
    /// The PR's URL: the key for `pr.set_autofix`, `pr.mark_ready` and `pr.remove`.
    pub url: String,
    pub source: PrSource,
    /// `None` when `gh` could not read it, with `note` saying why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<PullRequestInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub autofix: AutofixInfo,
}

/// One PR's auto-fix switch and what it last did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct AutofixInfo {
    pub enabled: bool,
    /// Fix-up turns queued since it was turned on.
    pub fixes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub last_fix_ms: Option<u64>,
    /// Why the last fix-up turn was queued ("2 failing checks", "merge conflict", ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<String>,
    /// What the watcher is doing now, in a few words ("Watching #12", "Waiting for the current
    /// turn to finish", "Stopped: the PR was merged").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watching: Option<String>,
    /// When the watcher last looked at the PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(type = Option<u32>)]
    pub last_poll_ms: Option<u64>,
    /// The PR's number when the user added it (`pr.add`, `pr.bind`) rather than it being the
    /// branch's or one the thread opened. Set on `RpcOk::PullRequest::autofix` only, for older
    /// clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_pr: Option<u32>,
    /// What auto-fix did, oldest first (turned on, fix-up turns, stops); the last few only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<AutofixEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum AutofixEventKind {
    /// Turned on (or resumed after a daemon restart).
    Started,
    /// A fix-up turn was queued on the thread.
    Fix,
    /// Turned off: by the user, the PR closing or merging, or the fix cap.
    Stopped,
    /// Something it could not do (gh failed, the turn was refused).
    Error,
}

/// One line of an auto-fix log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct AutofixEvent {
    #[specta(type = u32)]
    pub at_ms: u64,
    pub kind: AutofixEventKind,
    pub text: String,
}
