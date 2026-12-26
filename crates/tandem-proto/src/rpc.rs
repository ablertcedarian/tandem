//! Every client → daemon call. Mutations travel with an `op_id` in [`crate::msg::ClientMsg::Call`];
//! reads may omit it.

use serde::{Deserialize, Serialize};
use specta::Type;

use crate::enums::*;
use crate::id::*;
use crate::model::*;
use crate::principal::ActionCategory;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type")]
pub enum Rpc {
    // ---- projects
    #[serde(rename = "project.create")]
    ProjectCreate {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    #[serde(rename = "project.list")]
    ProjectList,
    #[serde(rename = "project.rename")]
    ProjectRename { project_id: ProjectId, name: String },
    /// Forgets the project and its threads; never deletes files.
    #[serde(rename = "project.delete")]
    ProjectDelete { project_id: ProjectId },

    // ---- threads
    #[serde(rename = "thread.create")]
    ThreadCreate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<ProjectId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Defaults come from settings when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection: Option<Selection>,
        #[serde(default)]
        worktree: bool,
    },
    #[serde(rename = "thread.list")]
    ThreadList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<ProjectId>,
        #[serde(default)]
        include_archived: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    #[serde(rename = "thread.rename")]
    ThreadRename { thread_id: ThreadId, title: String },
    #[serde(rename = "thread.pin")]
    ThreadPin { thread_id: ThreadId, pinned: bool },
    #[serde(rename = "thread.archive")]
    ThreadArchive { thread_id: ThreadId, archived: bool },
    #[serde(rename = "thread.delete")]
    ThreadDelete { thread_id: ThreadId },
    #[serde(rename = "thread.search")]
    ThreadSearch {
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<ProjectId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// The client is now showing this thread: updates last-visited and presence.
    #[serde(rename = "thread.select")]
    ThreadSelect { thread_id: ThreadId },
    /// Older items before `before_ordinal`, newest last.
    #[serde(rename = "thread.history")]
    ThreadHistory {
        thread_id: ThreadId,
        #[specta(type = u32)]
        before_ordinal: u64,
        limit: u32,
    },
    #[serde(rename = "thread.clear_taint")]
    ThreadClearTaint { thread_id: ThreadId },
    /// A new thread with the same project, harness and account, seeded with the conversation up
    /// to `item_id` (SPEC M6 fork): through a user message, the turns before it; through any
    /// other item, the whole turn it belongs to. `None` forks the whole conversation. The fork
    /// links back through `parent_thread_id`; it continues natively where the harness can fork
    /// its session (Claude `--fork-session`), else from a portable handoff of the copied items.
    #[serde(rename = "thread.fork")]
    ThreadFork {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<ItemId>,
    },
    /// A side question ("btw") with the thread's context, on a throwaway fork of its session:
    /// nothing is added to the thread and its run is not interrupted. Answers with the reply.
    #[serde(rename = "thread.aside")]
    ThreadAside { thread_id: ThreadId, text: String },
    /// Rolls the thread back to just before `item_id`, a user message that started a turn: the
    /// harness conversation drops that turn and every later one (refused when the harness
    /// cannot, or a run is active), and the transcript loses those items (`thread.rewound`).
    /// `files`: also restore the files to the checkpoint before that turn (`git.revert`), for
    /// threads that work in a git project. Answers with the message, for the composer.
    #[serde(rename = "thread.rewind")]
    ThreadRewind {
        thread_id: ThreadId,
        item_id: ItemId,
        #[serde(default)]
        files: bool,
    },

    // ---- subscriptions
    /// Starts the thread stream: replay from `from_seq` if retained, else snapshot + live.
    #[serde(rename = "subscribe")]
    Subscribe {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_seq: Option<Seq>,
    },
    #[serde(rename = "unsubscribe")]
    Unsubscribe { thread_id: ThreadId },
    /// Thread-list stream (`ServerMsg::Shell`) for the sidebar.
    #[serde(rename = "shell.subscribe")]
    ShellSubscribe,
    /// Bytes of an item from `from`; how clients repair an offset gap.
    #[serde(rename = "item.text")]
    ItemText {
        thread_id: ThreadId,
        item_id: ItemId,
        #[specta(type = u32)]
        from: u64,
    },

    // ---- turns and queue
    #[serde(rename = "turn.send")]
    TurnSend {
        thread_id: ThreadId,
        input: TurnInput,
    },
    #[serde(rename = "turn.steer")]
    TurnSteer {
        thread_id: ThreadId,
        input: TurnInput,
    },
    #[serde(rename = "turn.stop")]
    TurnStop {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<RunId>,
    },
    /// Stops background work that outlived its turn (SPEC §5): the in-progress item whose
    /// `meta.task_id` the harness reported. Addressed by item because that is what clients hold.
    #[serde(rename = "task.stop")]
    TaskStop {
        thread_id: ThreadId,
        item_id: ItemId,
    },
    /// Slash commands and skills the thread's harness reported for its session (SPEC §5).
    #[serde(rename = "command.list")]
    CommandList { thread_id: ThreadId },
    #[serde(rename = "queue.edit")]
    QueueEdit {
        thread_id: ThreadId,
        item_id: ItemId,
        input: TurnInput,
    },
    #[serde(rename = "queue.remove")]
    QueueRemove {
        thread_id: ThreadId,
        item_id: ItemId,
    },
    #[serde(rename = "queue.reorder")]
    QueueReorder {
        thread_id: ThreadId,
        order: Vec<ItemId>,
    },
    /// Interrupt the running turn and run this entry next.
    #[serde(rename = "queue.send_now")]
    QueueSendNow {
        thread_id: ThreadId,
        item_id: ItemId,
    },
    /// Uploads a small attachment inline (base64); large files go over a bulk channel.
    #[serde(rename = "blob.put")]
    BlobPut {
        mime: String,
        data_base64: String,
        // ---- M5 base
        /// The thread the attachment is for (M5 §5): non-owners must name a thread where they
        /// hold `Prompt`; the owner may omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<ThreadId>,
    },
    #[serde(rename = "comment.add")]
    CommentAdd {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor_item_id: Option<ItemId>,
        text: String,
    },

    // ---- requests
    #[serde(rename = "request.answer")]
    RequestAnswer {
        thread_id: ThreadId,
        request_id: RequestId,
        answer: RequestAnswer,
    },

    // ---- selection (owner-only, applied at turn boundaries)
    #[serde(rename = "selection.harness")]
    SelectHarness {
        thread_id: ThreadId,
        harness: HarnessRef,
    },
    #[serde(rename = "selection.account")]
    SelectAccount {
        thread_id: ThreadId,
        account_id: AccountId,
    },
    #[serde(rename = "selection.model")]
    SelectModel { thread_id: ThreadId, model: String },
    #[serde(rename = "selection.effort")]
    SelectEffort {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<Effort>,
    },
    #[serde(rename = "selection.mode")]
    SelectMode {
        thread_id: ThreadId,
        mode: RuntimeMode,
    },
    #[serde(rename = "selection.interaction")]
    SelectInteraction {
        thread_id: ThreadId,
        interaction: InteractionMode,
    },

    // ---- harnesses and accounts
    #[serde(rename = "harness.list")]
    HarnessList,
    #[serde(rename = "model.list")]
    ModelList {
        account_id: AccountId,
        /// Which harness to ask when `account_id` is a harness's default account (account 0
        /// is the same id for every harness).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<HarnessRef>,
    },
    #[serde(rename = "account.list")]
    AccountList,
    #[serde(rename = "account.add")]
    AccountAdd {
        harness: HarnessRef,
        label: String,
        kind: AccountKind,
    },
    #[serde(rename = "account.remove")]
    AccountRemove { account_id: AccountId },
    #[serde(rename = "account.sign_in_start")]
    AccountSignInStart {
        account_id: AccountId,
        method: SignInMethod,
    },
    #[serde(rename = "account.sign_in_complete")]
    AccountSignInComplete {
        account_id: AccountId,
        flow_id: String,
        /// Pasted code, redirect URL or API key, depending on the method.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret: Option<String>,
    },
    #[serde(rename = "account.usage")]
    AccountUsage { account_id: AccountId },
    /// What to do about a run that ended with `RunOutcome::UsageLimit` (SPEC §6): always
    /// user-initiated, never automatic rotation.
    #[serde(rename = "turn.usage_limit")]
    TurnUsageLimit {
        thread_id: ThreadId,
        action: UsageLimitAction,
    },

    // ---- MCP gateway
    #[serde(rename = "mcp.list")]
    McpList,
    #[serde(rename = "mcp.add")]
    McpAdd {
        name: String,
        scope: McpScope,
        transport: McpTransport,
    },
    #[serde(rename = "mcp.remove")]
    McpRemove { name: String, scope: McpScope },
    #[serde(rename = "mcp.sign_in_start")]
    McpSignInStart { name: String },
    #[serde(rename = "mcp.sign_in_complete")]
    McpSignInComplete {
        name: String,
        flow_id: String,
        callback_url: String,
    },
    #[serde(rename = "mcp.import")]
    McpImport {
        /// Report what would change without applying it.
        #[serde(default)]
        dry_run: bool,
        /// Trust these project `.mcp.json` servers as part of the import.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        trust: Vec<String>,
    },
    /// What the gateway's secret store holds: names and uses, never values.
    #[serde(rename = "mcp.secret_list")]
    McpSecretList,
    /// Stores a secret the gateway resolves as `${secret:NAME}` in server env/headers (and hands
    /// out through `request_secret` to turns the owner starts); `value: None` deletes it. Values travel on
    /// the secret class and are never echoed back.
    #[serde(rename = "mcp.secret_set")]
    McpSecretSet {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    /// "Copy MCP servers and tokens to environment X" (SPEC §0, §11.1), step 1 on the target:
    /// a fresh single-use X25519 key the source seals the bundle to (valid 10 minutes).
    #[serde(rename = "mcp.transfer_key")]
    McpTransferKey,
    /// Step 2 on the source (owner only): the global servers named (all when empty), their
    /// secrets and OAuth tokens, sealed to `public_key` (Noise N); nobody relaying it can read
    /// it.
    #[serde(rename = "mcp.export")]
    McpExport {
        /// Base32 of the target's `mcp.transfer_key`.
        public_key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        names: Vec<String>,
    },
    /// Step 3 on the target: opens a bundle sealed to its pending transfer key and adds the
    /// servers, secrets and tokens. Nothing is written unless every server validates; a name
    /// (or a shared secret) that already exists here with other content fails the whole import
    /// with `conflict`, naming them, unless `overwrite` is set. The key stays pending after a
    /// refused import, so it can be retried.
    #[serde(rename = "mcp.import_bundle")]
    McpImportBundle {
        bundle: String,
        #[serde(default)]
        overwrite: bool,
    },

    // ---- git
    #[serde(rename = "git.worktree_create")]
    GitWorktreeCreate {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    #[serde(rename = "git.checkpoints")]
    GitCheckpoints { thread_id: ThreadId },
    #[serde(rename = "git.diff")]
    GitDiff {
        thread_id: ThreadId,
        target: DiffTarget,
    },
    /// Reads one file of the thread's worktree or project checkout, for the Files panel.
    /// `path` is relative to that root (or absolute inside it); a path that leaves the root,
    /// directly or through a symlink, or that is inside `.git`, is refused with `forbidden`.
    /// Text up to `max_bytes` (default and cap 2 MiB) comes back whole; larger or binary
    /// files come back as a marker without content.
    #[serde(rename = "file.read")]
    FileRead {
        thread_id: ThreadId,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[specta(type = Option<u32>)]
        max_bytes: Option<u64>,
    },
    /// Restores files to a checkpoint; rejected before touching files if the harness cannot
    /// roll back its conversation.
    #[serde(rename = "git.revert")]
    GitRevert {
        thread_id: ThreadId,
        to_ordinal: u32,
    },

    // ---- pull requests (via `gh` in the thread's checkout)
    /// The thread's pull requests and their auto-fix state. `refresh` skips the short cache.
    #[serde(rename = "pr.status")]
    PrStatus {
        thread_id: ThreadId,
        #[serde(default)]
        refresh: bool,
    },
    /// While on, failing checks, a merge conflict or new review feedback on the PR queue a
    /// fix-up turn on the thread (rate-limited, once per distinct failure; never merges). `pr`
    /// is the PR's URL from the list; `None` means the first one (older clients).
    #[serde(rename = "pr.set_autofix")]
    PrSetAutofix {
        thread_id: ThreadId,
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<String>,
    },
    /// `gh pr ready` (or `--undo` when `ready` is false: back to draft). `pr` as for
    /// `pr.set_autofix`.
    #[serde(rename = "pr.mark_ready")]
    PrMarkReady {
        thread_id: ThreadId,
        ready: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<String>,
    },
    /// Older clients' single-PR binding: `Some` is `pr.add`; `None` drops every added PR.
    #[serde(rename = "pr.bind")]
    PrBind {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<String>,
    },
    /// Adds a PR (a number or URL) to the thread's list; un-hides one removed before.
    #[serde(rename = "pr.add")]
    PrAdd { thread_id: ThreadId, pr: String },
    /// Takes a PR (by URL) off the thread's list and turns its auto-fix off. One the thread
    /// opened stays hidden.
    #[serde(rename = "pr.remove")]
    PrRemove { thread_id: ThreadId, url: String },

    // ---- terminals
    #[serde(rename = "pty.open")]
    PtyOpen {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<ThreadId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        cols: u16,
        rows: u16,
    },
    /// Re-attach: the daemon sends a screen snapshot on the PTY channel, then live bytes.
    #[serde(rename = "pty.attach")]
    PtyAttach { pty_id: PtyId },
    /// Small keystroke input; bulk input goes on the PTY channel.
    #[serde(rename = "pty.input")]
    PtyInput { pty_id: PtyId, data: String },
    #[serde(rename = "pty.resize")]
    PtyResize { pty_id: PtyId, cols: u16, rows: u16 },
    #[serde(rename = "pty.close")]
    PtyClose { pty_id: PtyId },
    #[serde(rename = "pty.list")]
    PtyList,

    // ---- port forwards
    #[serde(rename = "forward.list")]
    ForwardList,
    #[serde(rename = "forward.open")]
    ForwardOpen {
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    #[serde(rename = "forward.close")]
    ForwardClose { port: u16 },

    // ---- settings
    #[serde(rename = "settings.get")]
    SettingsGet { scope: SettingsScope },
    /// `value: null` clears the key at this scope.
    #[serde(rename = "settings.set")]
    SettingsSet {
        scope: SettingsScope,
        key: String,
        #[specta(type = specta_typescript::Unknown)]
        value: serde_json::Value,
    },
    /// Every daemon setting with its shape and default, so settings pages render from it.
    #[serde(rename = "settings.schema")]
    SettingsSchema,
    /// Trusts (with the `sha256` `settings.get` reported) or distrusts (`null`) a project's repo
    /// `tandem.json`. Replies with the project's settings document.
    #[serde(rename = "settings.trust_repo")]
    SettingsTrustRepo {
        project_id: ProjectId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    /// Version, counters, doctor checks and recent warnings for the diagnostics view.
    #[serde(rename = "diagnostics")]
    Diagnostics,

    // ---- members, invites, presence
    #[serde(rename = "member.list")]
    MemberList { thread_id: ThreadId },
    #[serde(rename = "member.set_role")]
    MemberSetRole { member_id: MemberId, role: Role },
    #[serde(rename = "member.remove")]
    MemberRemove { member_id: MemberId },
    #[serde(rename = "invite.create")]
    InviteCreate {
        threads: Vec<ThreadId>,
        role: Role,
        max_uses: u32,
        ttl_secs: u32,
        knock: bool,
    },
    #[serde(rename = "invite.list")]
    InviteList,
    #[serde(rename = "invite.revoke")]
    InviteRevoke { invite_id: InviteId },
    /// Owner's answer to a knock: admit as member (persistent) or guest, or refuse.
    #[serde(rename = "invite.admit")]
    InviteAdmit {
        invite_id: InviteId,
        principal_id: PrincipalId,
        admit: bool,
        persistent: bool,
    },
    #[serde(rename = "presence.update")]
    PresenceUpdate {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewing_item: Option<ItemId>,
        typing: bool,
    },

    // ---- M5: pairing and devices (docs/M5-INTERFACES.md §4)
    /// Owner: mint a single-use pairing secret (10 min) and its `tandem://pair#` link.
    #[serde(rename = "pairing.start")]
    PairingStart {
        /// Pre-fills the device name the owner sees.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name_hint: Option<String>,
    },
    /// Pending device (psk from the pairing secret): announce itself. The owner then sees a
    /// `ShellChange::PairingPending` and types the SAS the device shows.
    #[serde(rename = "pairing.claim")]
    PairingClaim {
        pairing_id: PairingId,
        device: DeviceInfo,
    },
    /// Owner: the SAS code as shown on the new device. A mismatch refuses the pairing.
    #[serde(rename = "pairing.confirm")]
    PairingConfirm { pairing_id: PairingId, sas: String },
    #[serde(rename = "pairing.cancel")]
    PairingCancel { pairing_id: PairingId },
    #[serde(rename = "device.list")]
    DeviceList,
    #[serde(rename = "device.rename")]
    DeviceRename { device_id: DeviceId, name: String },
    /// Removes the key; its live connections are closed at once (GOAWAY revoked).
    #[serde(rename = "device.revoke")]
    DeviceRevoke { device_id: DeviceId },

    // ---- M5: invites, members, caps
    /// Pending client (psk from the invite secret): ask to join. With knock off it is
    /// admitted at once (as a guest) and gets `Enrolled`.
    #[serde(rename = "invite.knock")]
    InviteKnock {
        invite_id: InviteId,
        /// One line, no bidi or control characters (refused otherwise).
        name: String,
        device: DeviceInfo,
        /// A narrower role than the invite's; never wider.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_role: Option<Role>,
    },
    /// Owner: every member of every session (the People page).
    #[serde(rename = "member.list_all")]
    MemberListAll,
    #[serde(rename = "member.set_cap")]
    MemberSetCap { member_id: MemberId, cap: TurnCap },
    #[serde(rename = "member.set_quota")]
    MemberSetQuota { member_id: MemberId, quota: Quota },
    /// Removes every non-owner from the session and revokes its invites.
    #[serde(rename = "share.stop")]
    ShareStop { thread_id: ThreadId },
    /// Allow or withdraw PTY viewing for the session's members (owner opt-in, default off).
    #[serde(rename = "share.pty_view")]
    SharePtyView { thread_id: ThreadId, allowed: bool },
    #[serde(rename = "audit.list")]
    AuditList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<ThreadId>,
        /// Entries with `audit_seq` below this (newest first).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[specta(type = Option<u32>)]
        before: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },

    // ---- M5: push and relay
    /// The calling device's push token (content-free push, SPEC §10.7). Replaces any earlier
    /// token of this device.
    #[serde(rename = "push.register")]
    PushRegister {
        platform: PushPlatform,
        token: String,
        #[serde(default)]
        environment: PushEnvironment,
        /// Bundle id / FCM app id the token belongs to.
        app_id: String,
    },
    #[serde(rename = "push.unregister")]
    PushUnregister,
    /// A fresh relay route grant for the calling device.
    #[serde(rename = "relay.grant")]
    RelayGrant,
    #[serde(rename = "relay.status")]
    RelayStatus,
    // ---- M5 integration (relay track's push)
    /// A notification tap: the opaque id the push carried, back to the thread it was about.
    /// Answers only for the device the notification was sent to.
    #[serde(rename = "push.resolve")]
    PushResolve { opaque: String },
    // ---- direct connections
    /// The direct listener's state and the routes clients can use (M5 §15).
    #[serde(rename = "network.status")]
    NetworkStatus,
}

impl Rpc {
    /// The category `authorize` checks. Exhaustive on purpose: a new RPC does not compile
    /// until someone decides who may call it.
    pub fn category(&self) -> ActionCategory {
        use ActionCategory as C;
        match self {
            Self::ProjectList
            | Self::ThreadList { .. }
            | Self::ThreadSearch { .. }
            | Self::ThreadHistory { .. }
            | Self::Subscribe { .. }
            | Self::Unsubscribe { .. }
            | Self::ShellSubscribe
            | Self::ItemText { .. }
            | Self::CommandList { .. }
            | Self::MemberList { .. } => C::Read,
            Self::ThreadSelect { .. } | Self::PresenceUpdate { .. } => C::Presence,
            Self::CommentAdd { .. } => C::Comment,
            Self::TurnSend { .. }
            | Self::ThreadAside { .. }
            | Self::QueueEdit { .. }
            | Self::QueueRemove { .. }
            | Self::BlobPut { .. } => C::Prompt,
            Self::TurnSteer { .. }
            | Self::TurnStop { .. }
            | Self::TaskStop { .. }
            | Self::QueueReorder { .. }
            | Self::QueueSendNow { .. } => C::Control,
            Self::RequestAnswer { answer, .. } => match answer {
                RequestAnswer::Approval { .. } => C::Approve,
                RequestAnswer::Input { .. } | RequestAnswer::Elicitation { .. } => C::AnswerInput,
            },
            Self::ProjectCreate { .. }
            | Self::ProjectRename { .. }
            | Self::ProjectDelete { .. }
            | Self::ThreadCreate { .. }
            | Self::ThreadRename { .. }
            | Self::ThreadPin { .. }
            | Self::ThreadArchive { .. }
            | Self::ThreadDelete { .. }
            | Self::ThreadClearTaint { .. }
            | Self::ThreadFork { .. }
            | Self::ThreadRewind { files: false, .. } => C::ThreadManage,
            // Restoring files is a git write, whoever may rewrite the conversation.
            Self::ThreadRewind { files: true, .. } => C::GitWrite,
            Self::SelectHarness { .. }
            | Self::SelectAccount { .. }
            | Self::SelectModel { .. }
            | Self::SelectEffort { .. }
            | Self::SelectMode { .. }
            | Self::SelectInteraction { .. }
            | Self::TurnUsageLimit { .. } => C::Select,
            Self::HarnessList
            | Self::ModelList { .. }
            | Self::AccountList
            | Self::AccountAdd { .. }
            | Self::AccountRemove { .. }
            | Self::AccountSignInStart { .. }
            | Self::AccountSignInComplete { .. }
            | Self::AccountUsage { .. } => C::Accounts,
            Self::McpList
            | Self::McpSecretList
            | Self::McpAdd { .. }
            | Self::McpRemove { .. }
            | Self::McpSignInStart { .. }
            | Self::McpSignInComplete { .. }
            | Self::McpImport { .. }
            | Self::McpSecretSet { .. }
            | Self::McpTransferKey
            | Self::McpExport { .. }
            | Self::McpImportBundle { .. } => C::Mcp,
            Self::GitCheckpoints { .. }
            | Self::GitDiff { .. }
            | Self::PrStatus { .. }
            | Self::FileRead { .. } => C::GitRead,
            Self::GitWorktreeCreate { .. }
            | Self::GitRevert { .. }
            | Self::PrSetAutofix { .. }
            | Self::PrMarkReady { .. }
            | Self::PrBind { .. }
            | Self::PrAdd { .. }
            | Self::PrRemove { .. } => C::GitWrite,
            Self::PtyAttach { .. } | Self::PtyList => C::TerminalRead,
            Self::PtyOpen { .. }
            | Self::PtyInput { .. }
            | Self::PtyResize { .. }
            | Self::PtyClose { .. } => C::TerminalWrite,
            Self::ForwardList | Self::ForwardOpen { .. } | Self::ForwardClose { .. } => C::Forward,
            Self::SettingsGet { .. } | Self::SettingsSchema | Self::Diagnostics => C::SettingsRead,
            Self::SettingsSet { .. } | Self::SettingsTrustRepo { .. } => C::SettingsWrite,
            Self::MemberSetRole { .. }
            | Self::MemberRemove { .. }
            | Self::InviteCreate { .. }
            | Self::InviteList
            | Self::InviteRevoke { .. }
            | Self::InviteAdmit { .. }
            | Self::MemberListAll
            | Self::MemberSetCap { .. }
            | Self::MemberSetQuota { .. }
            | Self::ShareStop { .. }
            | Self::SharePtyView { .. } => C::Members,
            Self::PairingClaim { .. } | Self::InviteKnock { .. } => C::Enroll,
            Self::PushRegister { .. }
            | Self::PushUnregister
            | Self::RelayGrant
            | Self::PushResolve { .. } => C::OwnDevice,
            Self::PairingStart { .. }
            | Self::PairingConfirm { .. }
            | Self::PairingCancel { .. }
            | Self::DeviceList
            | Self::DeviceRename { .. }
            | Self::DeviceRevoke { .. } => C::Devices,
            Self::AuditList { .. } => C::Audit,
            Self::RelayStatus | Self::NetworkStatus => C::SettingsRead,
        }
    }

    /// The thread an RPC targets, for per-thread role lookup and actor routing.
    pub fn thread_id(&self) -> Option<ThreadId> {
        match self {
            Self::ThreadRename { thread_id, .. }
            | Self::ThreadPin { thread_id, .. }
            | Self::ThreadArchive { thread_id, .. }
            | Self::ThreadDelete { thread_id }
            | Self::ThreadSelect { thread_id }
            | Self::ThreadHistory { thread_id, .. }
            | Self::ThreadClearTaint { thread_id }
            | Self::ThreadFork { thread_id, .. }
            | Self::ThreadAside { thread_id, .. }
            | Self::ThreadRewind { thread_id, .. }
            | Self::Subscribe { thread_id, .. }
            | Self::Unsubscribe { thread_id }
            | Self::ItemText { thread_id, .. }
            | Self::TurnSend { thread_id, .. }
            | Self::TurnSteer { thread_id, .. }
            | Self::TurnStop { thread_id, .. }
            | Self::TaskStop { thread_id, .. }
            | Self::CommandList { thread_id }
            | Self::QueueEdit { thread_id, .. }
            | Self::QueueRemove { thread_id, .. }
            | Self::QueueReorder { thread_id, .. }
            | Self::QueueSendNow { thread_id, .. }
            | Self::CommentAdd { thread_id, .. }
            | Self::RequestAnswer { thread_id, .. }
            | Self::SelectHarness { thread_id, .. }
            | Self::SelectAccount { thread_id, .. }
            | Self::SelectModel { thread_id, .. }
            | Self::SelectEffort { thread_id, .. }
            | Self::SelectMode { thread_id, .. }
            | Self::SelectInteraction { thread_id, .. }
            | Self::TurnUsageLimit { thread_id, .. }
            | Self::GitWorktreeCreate { thread_id, .. }
            | Self::GitCheckpoints { thread_id }
            | Self::GitDiff { thread_id, .. }
            | Self::FileRead { thread_id, .. }
            | Self::GitRevert { thread_id, .. }
            | Self::PrStatus { thread_id, .. }
            | Self::PrSetAutofix { thread_id, .. }
            | Self::PrMarkReady { thread_id, .. }
            | Self::PrBind { thread_id, .. }
            | Self::PrAdd { thread_id, .. }
            | Self::PrRemove { thread_id, .. }
            | Self::MemberList { thread_id }
            | Self::PresenceUpdate { thread_id, .. }
            | Self::ShareStop { thread_id }
            | Self::SharePtyView { thread_id, .. } => Some(*thread_id),
            Self::PtyOpen { thread_id, .. }
            | Self::AuditList { thread_id, .. }
            | Self::BlobPut { thread_id, .. } => *thread_id,
            _ => None,
        }
    }

    /// Whether the call changes state and therefore must carry an `op_id`.
    pub fn is_mutation(&self) -> bool {
        !matches!(
            self.category(),
            ActionCategory::Read
                | ActionCategory::Presence
                | ActionCategory::GitRead
                | ActionCategory::TerminalRead
                | ActionCategory::SettingsRead
        ) && !matches!(
            self,
            Self::HarnessList
                | Self::ModelList { .. }
                | Self::AccountList
                | Self::AccountUsage { .. }
                | Self::McpList
                | Self::McpSecretList
                | Self::PtyList
                | Self::ForwardList
                | Self::InviteList
                | Self::DeviceList
                | Self::MemberListAll
                | Self::AuditList { .. }
                | Self::RelayGrant
                | Self::PushResolve { .. }
                // A question with no effect on the thread; re-sending it after a reconnect
                // would only ask again.
                | Self::ThreadAside { .. }
        )
    }
}

/// Successful results. Mutations whose effect is visible as events answer `Ack` once the events
/// are committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcOk {
    Ack {
        /// Seq of the last event the call committed, when it touched a thread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<Seq>,
    },
    Project {
        project: ProjectInfo,
    },
    Projects {
        projects: Vec<ProjectInfo>,
    },
    Thread {
        thread: ThreadSummary,
    },
    /// `thread.fork`: the new thread. `prompt`: the fork was cut before this user message (the
    /// prompt of the turn forked at), for the client to offer as the fork's first prompt.
    Forked {
        thread: ThreadSummary,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    /// `thread.aside`: the answer. `native`: it came from a fork of the thread's own session
    /// (else from a fresh session given a handoff of the thread's history).
    Aside {
        text: String,
        native: bool,
    },
    /// `thread.rewind`: the text of the message the thread was rolled back before, for the
    /// client to offer again in the composer. `files`: the files were restored too.
    Rewound {
        text: String,
        files: bool,
    },
    ThreadPage {
        threads: Vec<ThreadSummary>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_cursor: Option<String>,
    },
    SearchResults {
        hits: Vec<SearchHit>,
    },
    History {
        items: Vec<ItemSnapshot>,
        has_more_before: bool,
    },
    /// The stream follows as `snapshot` or replayed `event` messages.
    Subscribed {
        thread_id: ThreadId,
        /// True when the daemon replays events after `from_seq` instead of sending a snapshot.
        replay: bool,
    },
    ItemText {
        item_id: ItemId,
        #[specta(type = u32)]
        from: u64,
        text: String,
        /// Total length right now; more may still stream if the item is in progress.
        #[specta(type = u32)]
        text_len: u64,
        complete: bool,
    },
    /// `queued`: the prompt waits behind the running turn as queue entry `item_id`.
    TurnAccepted {
        item_id: ItemId,
        queued: bool,
    },
    Blob {
        blob: BlobRef,
    },
    Harnesses {
        harnesses: Vec<HarnessInfo>,
    },
    Models {
        models: Vec<ModelInfo>,
    },
    Commands {
        commands: Vec<CommandInfo>,
    },
    Accounts {
        accounts: Vec<AccountInfo>,
    },
    Account {
        account: AccountInfo,
    },
    SignIn {
        challenge: SignInChallenge,
    },
    Usage {
        usage: UsageSnapshot,
    },
    McpServers {
        servers: Vec<McpServerInfo>,
    },
    McpServer {
        server: McpServerInfo,
    },
    McpSecrets {
        secrets: Vec<McpSecretInfo>,
        /// Where they are kept, in words ("Secret Service", "plaintext file (0600)").
        store: String,
    },
    McpImport {
        report: McpImportReport,
    },
    McpTransferKey {
        public_key: String,
    },
    /// A sealed `mcp.export` bundle and what it holds (names only).
    McpBundle {
        bundle: String,
        servers: Vec<String>,
        /// Left out, with why (project-scoped servers do not travel).
        skipped: Vec<McpImportSkip>,
    },
    Worktree {
        worktree: WorktreeInfo,
    },
    Checkpoints {
        checkpoints: Vec<CheckpointInfo>,
    },
    Diff {
        diff: Diff,
    },
    /// `pr.*`: the thread's pull requests, first the branch's, then the ones it opened (newest
    /// first), then the ones the user added. `pr`, `autofix` and `note` describe the first one,
    /// for older clients; `note` also says why the list is empty.
    PullRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<PullRequestInfo>,
        autofix: AutofixInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        prs: Vec<PullRequestEntry>,
    },
    File {
        file: FileContent,
    },
    Pty {
        pty: PtyInfo,
    },
    Ptys {
        ptys: Vec<PtyInfo>,
    },
    Forward {
        forward: ForwardInfo,
    },
    Forwards {
        forwards: Vec<ForwardInfo>,
    },
    Settings {
        settings: SettingsDoc,
    },
    SettingsSchema {
        settings: Vec<SettingInfo>,
    },
    Diagnostics {
        report: DiagnosticsReport,
    },
    Members {
        members: Vec<MemberInfo>,
        /// The session's sharing switches (M5; set for `member.list`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        share: Option<ShareSettings>,
    },
    Invite {
        invite: InviteInfo,
    },
    Invites {
        invites: Vec<InviteInfo>,
    },
    // ---- M5
    /// Secret class (channel 0): the link carries the pairing secret.
    PairingOffer {
        offer: PairingOffer,
    },
    /// `pairing.claim` / `invite.knock`.
    Enroll {
        state: EnrollState,
    },
    Devices {
        devices: Vec<DeviceRecord>,
    },
    Audit {
        entries: Vec<AuditEntry>,
        /// Pass as `before` for the next page; `None` at the start of the log.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[specta(type = Option<u32>)]
        next_before: Option<u64>,
    },
    RelayGrant {
        grant: String,
        #[specta(type = u32)]
        expires_ms: u64,
    },
    Relay {
        status: RelayStatus,
    },
    // ---- M5 integration
    /// `push.resolve`: the thread a notification was about, and the phase it announced.
    PushTarget {
        thread_id: ThreadId,
        phase: PushPhase,
    },
    // ---- direct connections
    Network {
        status: NetworkStatus,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Planned in the catalog, not built yet (every M0 stub handler).
    Unimplemented,
    /// `authorize` refused the principal for this category.
    Forbidden,
    NotFound,
    InvalidArgument,
    /// State does not allow it (e.g. stop before the turn started).
    Conflict,
    /// Another answer to this request already won.
    AlreadyResolved,
    /// The peer lacks a capability this call needs.
    Unsupported,
    Unavailable,
    UsageLimit,
    Internal,
    /// A member's per-member turn or token quota is used up (SPEC §10.4).
    QuotaExceeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    /// Shown to users with every error so logs can be found (SPEC §11.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
}

impl RpcError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            trace_id: None,
        }
    }

    pub fn unimplemented(rpc: &Rpc) -> Self {
        Self::new(
            ErrorCode::Unimplemented,
            format!("{} is not implemented yet", rpc.type_name()),
        )
    }
}

impl Rpc {
    /// The wire tag (`"thread.create"`, ...); a golden test checks it against serde.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::ProjectCreate { .. } => "project.create",
            Self::ProjectList => "project.list",
            Self::ProjectRename { .. } => "project.rename",
            Self::ProjectDelete { .. } => "project.delete",
            Self::ThreadCreate { .. } => "thread.create",
            Self::ThreadList { .. } => "thread.list",
            Self::ThreadRename { .. } => "thread.rename",
            Self::ThreadPin { .. } => "thread.pin",
            Self::ThreadArchive { .. } => "thread.archive",
            Self::ThreadDelete { .. } => "thread.delete",
            Self::ThreadSearch { .. } => "thread.search",
            Self::ThreadSelect { .. } => "thread.select",
            Self::ThreadHistory { .. } => "thread.history",
            Self::ThreadClearTaint { .. } => "thread.clear_taint",
            Self::ThreadFork { .. } => "thread.fork",
            Self::ThreadAside { .. } => "thread.aside",
            Self::ThreadRewind { .. } => "thread.rewind",
            Self::Subscribe { .. } => "subscribe",
            Self::Unsubscribe { .. } => "unsubscribe",
            Self::ShellSubscribe => "shell.subscribe",
            Self::ItemText { .. } => "item.text",
            Self::TurnSend { .. } => "turn.send",
            Self::TurnSteer { .. } => "turn.steer",
            Self::TurnStop { .. } => "turn.stop",
            Self::TaskStop { .. } => "task.stop",
            Self::CommandList { .. } => "command.list",
            Self::QueueEdit { .. } => "queue.edit",
            Self::QueueRemove { .. } => "queue.remove",
            Self::QueueReorder { .. } => "queue.reorder",
            Self::QueueSendNow { .. } => "queue.send_now",
            Self::BlobPut { .. } => "blob.put",
            Self::CommentAdd { .. } => "comment.add",
            Self::RequestAnswer { .. } => "request.answer",
            Self::SelectHarness { .. } => "selection.harness",
            Self::SelectAccount { .. } => "selection.account",
            Self::SelectModel { .. } => "selection.model",
            Self::SelectEffort { .. } => "selection.effort",
            Self::SelectMode { .. } => "selection.mode",
            Self::SelectInteraction { .. } => "selection.interaction",
            Self::HarnessList => "harness.list",
            Self::ModelList { .. } => "model.list",
            Self::AccountList => "account.list",
            Self::AccountAdd { .. } => "account.add",
            Self::AccountRemove { .. } => "account.remove",
            Self::AccountSignInStart { .. } => "account.sign_in_start",
            Self::AccountSignInComplete { .. } => "account.sign_in_complete",
            Self::AccountUsage { .. } => "account.usage",
            Self::TurnUsageLimit { .. } => "turn.usage_limit",
            Self::McpList => "mcp.list",
            Self::McpSecretList => "mcp.secret_list",
            Self::McpAdd { .. } => "mcp.add",
            Self::McpRemove { .. } => "mcp.remove",
            Self::McpSignInStart { .. } => "mcp.sign_in_start",
            Self::McpSignInComplete { .. } => "mcp.sign_in_complete",
            Self::McpImport { .. } => "mcp.import",
            Self::McpSecretSet { .. } => "mcp.secret_set",
            Self::McpTransferKey => "mcp.transfer_key",
            Self::McpExport { .. } => "mcp.export",
            Self::McpImportBundle { .. } => "mcp.import_bundle",
            Self::GitWorktreeCreate { .. } => "git.worktree_create",
            Self::GitCheckpoints { .. } => "git.checkpoints",
            Self::GitDiff { .. } => "git.diff",
            Self::FileRead { .. } => "file.read",
            Self::GitRevert { .. } => "git.revert",
            Self::PrStatus { .. } => "pr.status",
            Self::PrSetAutofix { .. } => "pr.set_autofix",
            Self::PrMarkReady { .. } => "pr.mark_ready",
            Self::PrBind { .. } => "pr.bind",
            Self::PrAdd { .. } => "pr.add",
            Self::PrRemove { .. } => "pr.remove",
            Self::PtyOpen { .. } => "pty.open",
            Self::PtyAttach { .. } => "pty.attach",
            Self::PtyInput { .. } => "pty.input",
            Self::PtyResize { .. } => "pty.resize",
            Self::PtyClose { .. } => "pty.close",
            Self::PtyList => "pty.list",
            Self::ForwardList => "forward.list",
            Self::ForwardOpen { .. } => "forward.open",
            Self::ForwardClose { .. } => "forward.close",
            Self::SettingsGet { .. } => "settings.get",
            Self::SettingsSet { .. } => "settings.set",
            Self::SettingsSchema => "settings.schema",
            Self::SettingsTrustRepo { .. } => "settings.trust_repo",
            Self::Diagnostics => "diagnostics",
            Self::MemberList { .. } => "member.list",
            Self::MemberSetRole { .. } => "member.set_role",
            Self::MemberRemove { .. } => "member.remove",
            Self::InviteCreate { .. } => "invite.create",
            Self::InviteList => "invite.list",
            Self::InviteRevoke { .. } => "invite.revoke",
            Self::InviteAdmit { .. } => "invite.admit",
            Self::PresenceUpdate { .. } => "presence.update",
            Self::PairingStart { .. } => "pairing.start",
            Self::PairingClaim { .. } => "pairing.claim",
            Self::PairingConfirm { .. } => "pairing.confirm",
            Self::PairingCancel { .. } => "pairing.cancel",
            Self::DeviceList => "device.list",
            Self::DeviceRename { .. } => "device.rename",
            Self::DeviceRevoke { .. } => "device.revoke",
            Self::InviteKnock { .. } => "invite.knock",
            Self::MemberListAll => "member.list_all",
            Self::MemberSetCap { .. } => "member.set_cap",
            Self::MemberSetQuota { .. } => "member.set_quota",
            Self::ShareStop { .. } => "share.stop",
            Self::SharePtyView { .. } => "share.pty_view",
            Self::AuditList { .. } => "audit.list",
            Self::PushRegister { .. } => "push.register",
            Self::PushUnregister => "push.unregister",
            Self::RelayGrant => "relay.grant",
            Self::RelayStatus => "relay.status",
            Self::PushResolve { .. } => "push.resolve",
            Self::NetworkStatus => "network.status",
        }
    }
}
