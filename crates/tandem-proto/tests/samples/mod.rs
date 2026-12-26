//! One representative instance of every catalog variant, with deterministic ids so the golden
//! files are stable.

use std::collections::BTreeMap;

use serde_json::json;
use tandem_proto::*;

const T0: u64 = 1_764_720_000_000; // 2025-12-03T00:00:00Z

macro_rules! ids {
    ($($f:ident: $t:ident = $n:expr;)*) => {$(
        pub fn $f() -> $t { $t::from_parts(T0 + $n, [$n as u8; 10]) }
    )*};
}

ids! {
    thread: ThreadId = 1;
    item: ItemId = 2;
    item2: ItemId = 3;
    run: RunId = 4;
    project: ProjectId = 5;
    account: AccountId = 6;
    request: RequestId = 7;
    op: OpId = 8;
    principal: PrincipalId = 9;
    member: MemberId = 10;
    invite: InviteId = 11;
    pty: PtyId = 12;
    channel: ChannelId = 13;
    guest: PrincipalId = 14;
    device_id: DeviceId = 15;
    pairing: PairingId = 16;
}

pub fn owner() -> Principal {
    Principal {
        id: principal(),
        kind: PrincipalKind::Owner,
        name: "user".into(),
    }
}

pub fn author() -> Author {
    owner().author()
}

fn claude() -> HarnessRef {
    HarnessRef {
        kind: HarnessKind::Claude,
        agent: None,
    }
}

pub fn selection() -> Selection {
    Selection {
        harness: claude(),
        account_id: Some(account()),
        model: Some("claude-opus-5-5".into()),
        effort: Some(Effort::High),
        mode: RuntimeMode::AutoAcceptEdits,
        interaction: InteractionMode::Default,
    }
}

fn worktree() -> WorktreeInfo {
    WorktreeInfo {
        path: "/home/user/.tandem/worktrees/fix-login".into(),
        branch: "tandem/fix-login".into(),
        base_branch: Some("main".into()),
    }
}

fn thread_summary() -> ThreadSummary {
    ThreadSummary {
        thread_id: thread(),
        project_id: Some(project()),
        title: "Fix login redirect".into(),
        status: ThreadStatus::Running,
        selection: selection(),
        head_seq: Seq(42),
        created_ms: T0,
        updated_ms: T0 + 60_000,
        pinned_ms: Some(T0 + 1_000),
        archived_ms: None,
        worktree: Some(worktree()),
        parent_thread_id: None,
        tainted: false,
        watchers: 2,
        taint_cap: None,
        recap: Some(ThreadRecap {
            goal: "Fix the login loop.".into(),
            state: "The redirect is fixed; tests pass.".into(),
            next: Some("Review the pull request.".into()),
            run_id: run(),
            made_ms: 1_700_000_000_000,
        }),
    }
}

fn project_info() -> ProjectInfo {
    ProjectInfo {
        project_id: project(),
        name: "tandem".into(),
        path: "/home/user/tandem".into(),
        created_ms: T0,
    }
}

fn input() -> TurnInput {
    TurnInput {
        text: "Run the tests and fix what fails.".into(),
        attachments: vec![Attachment {
            name: "screenshot.png".into(),
            mime: "image/png".into(),
            blob: blob(),
        }],
    }
}

fn blob() -> BlobRef {
    BlobRef {
        sha256: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into(),
        size: 48_213,
    }
}

fn meta() -> ItemMeta {
    ItemMeta {
        title: Some("Run tests".into()),
        tool_name: Some("Bash".into()),
        mcp_server: None,
        input: Some(json!({"command": "cargo test", "timeout": 120000})),
        paths: vec!["crates/tandem-proto/src/id.rs".into()],
        exit_code: Some(0),
        parent_item_id: None,
        task_id: Some("bg-1".into()),
    }
}

fn usage_snapshot() -> UsageSnapshot {
    UsageSnapshot {
        account_id: account(),
        windows: vec![
            UsageWindow {
                label: "5h".into(),
                used_percent: 37,
                reset_ms: Some(T0 + 3_600_000),
            },
            UsageWindow {
                label: "weekly".into(),
                used_percent: 12,
                reset_ms: None,
            },
        ],
        tokens: Some(usage()),
        as_of_ms: T0,
    }
}

fn item_snapshot() -> ItemSnapshot {
    ItemSnapshot {
        item_id: item(),
        run_id: Some(run()),
        ordinal: 7,
        kind: ItemKind::AssistantMessage,
        status: ItemStatus::InProgress,
        author: None,
        meta: ItemMeta::default(),
        text: "Looking at the failing test".into(),
        text_len: 27,
    }
}

fn open_request() -> OpenRequest {
    OpenRequest {
        request_id: request(),
        run_id: Some(run()),
        item_id: Some(item2()),
        kind: RequestKind::Command,
        title: "Run `rm -rf target`?".into(),
        detail: Some("cwd: /home/user/tandem".into()),
        options: vec![
            ApprovalOption {
                decision: ApprovalDecision::Accept,
                label: "Yes".into(),
                warning: None,
            },
            ApprovalOption {
                decision: ApprovalDecision::AcceptForSession,
                label: "Yes, don't ask again this session".into(),
                warning: Some("Applies to every rm".into()),
            },
            ApprovalOption {
                decision: ApprovalDecision::Decline,
                label: "No".into(),
                warning: None,
            },
        ],
        questions: vec![],
        full_access_override: Some(FullAccessOverride::AskRule),
        opened_ms: T0 + 5_000,
    }
}

fn question_request() -> OpenRequest {
    OpenRequest {
        request_id: request(),
        run_id: Some(run()),
        item_id: None,
        kind: RequestKind::UserInput,
        title: "Which database?".into(),
        detail: None,
        options: vec![],
        questions: vec![Question {
            id: "db".into(),
            prompt: "Which database should the store use?".into(),
            header: Some("Storage".into()),
            options: vec![
                QuestionOption {
                    label: "SQLite".into(),
                    description: Some("embedded".into()),
                },
                QuestionOption {
                    label: "Postgres".into(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_free_text: true,
        }],
        full_access_override: None,
        opened_ms: T0 + 6_000,
    }
}

fn queue_entry() -> QueueEntry {
    QueueEntry {
        item_id: item2(),
        author: author(),
        input: input(),
        queued_ms: T0 + 7_000,
    }
}

fn usage() -> TokenUsage {
    TokenUsage {
        input: 12_000,
        output: 900,
        cached_input: 10_500,
        reasoning: 300,
        context_window: Some(200_000),
        context_used: Some(48_000),
    }
}

fn account_info() -> AccountInfo {
    AccountInfo {
        account_id: account(),
        harness: claude(),
        label: "Work Max".into(),
        kind: AccountKind::Subscription,
        auth: AuthState::SignedIn,
        identity: Some("user@example.com".into()),
        is_default: true,
    }
}

fn mcp_server() -> McpServerInfo {
    McpServerInfo {
        name: "linear".into(),
        scope: McpScope::Global,
        transport: McpTransport::Http {
            url: "https://mcp.linear.app/mcp".into(),
            headers: vec![],
        },
        status: McpStatus::NeedsSignIn,
        tool_count: 23,
        source: Some("~/.claude.json".into()),
        shared_with_members: false,
        error: None,
    }
}

fn checkpoint() -> CheckpointInfo {
    CheckpointInfo {
        run_id: run(),
        ordinal: 3,
        ref_name: format!("refs/tandem/checkpoints/{}/3", thread()),
        state: CheckpointState::Captured,
        files_changed: 2,
        captured_ms: T0 + 9_000,
    }
}

fn pty_info() -> PtyInfo {
    PtyInfo {
        pty_id: pty(),
        channel_id: channel(),
        cols: 120,
        rows: 32,
        thread_id: Some(thread()),
        cwd: "/home/user/tandem".into(),
        title: Some("zsh".into()),
        exit: Some(PtyExitStatus {
            code: Some(0),
            signal: None,
        }),
    }
}

fn forward() -> ForwardInfo {
    ForwardInfo {
        port: 5173,
        host: "127.0.0.1".into(),
        channel_id: channel(),
        label: Some("vite".into()),
        detected: true,
        thread_id: Some(thread()),
        pty_id: Some(pty()),
        pid: Some(4242),
    }
}

fn invite_info() -> InviteInfo {
    InviteInfo {
        invite_id: invite(),
        threads: vec![thread()],
        role: Role::Viewer,
        max_uses: 1,
        uses: 0,
        expires_ms: T0 + 86_400_000,
        knock: true,
        revoked: false,
        link: Some("https://join.tandem.dev/j#v1.redacted".into()),
    }
}

fn guest_principal() -> Principal {
    Principal {
        id: guest(),
        kind: PrincipalKind::Guest,
        name: "Bob".into(),
    }
}

fn device() -> DeviceInfo {
    DeviceInfo {
        name: "user's MacBook".into(),
        kind: ClientKind::Desktop,
        platform: "macos-arm64".into(),
    }
}

/// Every `Rpc` variant.
pub fn rpcs() -> Vec<Rpc> {
    let t = thread();
    let p = project();
    vec![
        Rpc::ProjectCreate {
            path: "/home/user/tandem".into(),
            name: Some("tandem".into()),
        },
        Rpc::ProjectList,
        Rpc::ProjectRename {
            project_id: p,
            name: "tandem (main)".into(),
        },
        Rpc::ProjectDelete { project_id: p },
        Rpc::ThreadCreate {
            project_id: Some(p),
            title: None,
            selection: Some(selection()),
            worktree: true,
        },
        Rpc::ThreadList {
            project_id: Some(p),
            include_archived: false,
            cursor: Some("c2VxOjQy".into()),
            limit: Some(50),
        },
        Rpc::ThreadRename {
            thread_id: t,
            title: "Fix login redirect".into(),
        },
        Rpc::ThreadPin {
            thread_id: t,
            pinned: true,
        },
        Rpc::ThreadArchive {
            thread_id: t,
            archived: true,
        },
        Rpc::ThreadDelete { thread_id: t },
        Rpc::ThreadSearch {
            query: "redirect".into(),
            project_id: None,
            limit: Some(20),
        },
        Rpc::ThreadSelect { thread_id: t },
        Rpc::ThreadHistory {
            thread_id: t,
            before_ordinal: 100,
            limit: 50,
        },
        Rpc::ThreadClearTaint { thread_id: t },
        Rpc::Subscribe {
            thread_id: t,
            from_seq: Some(Seq(40)),
        },
        Rpc::Unsubscribe { thread_id: t },
        Rpc::ShellSubscribe,
        Rpc::ItemText {
            thread_id: t,
            item_id: item(),
            from: 1024,
        },
        Rpc::TurnSend {
            thread_id: t,
            input: input(),
        },
        Rpc::TurnSteer {
            thread_id: t,
            input: TurnInput {
                text: "Skip the e2e suite".into(),
                attachments: vec![],
            },
        },
        Rpc::TurnStop {
            thread_id: t,
            run_id: Some(run()),
        },
        Rpc::TaskStop {
            thread_id: t,
            item_id: item(),
        },
        Rpc::CommandList { thread_id: t },
        Rpc::QueueEdit {
            thread_id: t,
            item_id: item2(),
            input: input(),
        },
        Rpc::QueueRemove {
            thread_id: t,
            item_id: item2(),
        },
        Rpc::QueueReorder {
            thread_id: t,
            order: vec![item2(), item()],
        },
        Rpc::QueueSendNow {
            thread_id: t,
            item_id: item2(),
        },
        Rpc::BlobPut {
            mime: "text/plain".into(),
            data_base64: "aGVsbG8=".into(),
            thread_id: None,
        },
        Rpc::CommentAdd {
            thread_id: t,
            anchor_item_id: Some(item()),
            text: "nice catch".into(),
        },
        Rpc::RequestAnswer {
            thread_id: t,
            request_id: request(),
            answer: RequestAnswer::Approval {
                decision: ApprovalDecision::AcceptForSession,
                feedback: None,
            },
        },
        Rpc::SelectHarness {
            thread_id: t,
            harness: HarnessRef {
                kind: HarnessKind::Acp,
                agent: Some("gemini".into()),
            },
        },
        Rpc::SelectAccount {
            thread_id: t,
            account_id: account(),
        },
        Rpc::SelectModel {
            thread_id: t,
            model: "gpt-5.5-codex".into(),
        },
        Rpc::SelectEffort {
            thread_id: t,
            effort: Some(Effort::Xhigh),
        },
        Rpc::SelectMode {
            thread_id: t,
            mode: RuntimeMode::ApprovalRequired,
        },
        Rpc::SelectInteraction {
            thread_id: t,
            interaction: InteractionMode::Plan,
        },
        Rpc::HarnessList,
        Rpc::ModelList {
            account_id: account(),
            harness: Some(claude()),
        },
        Rpc::AccountList,
        Rpc::AccountAdd {
            harness: HarnessRef {
                kind: HarnessKind::Codex,
                agent: None,
            },
            label: "Personal Pro".into(),
            kind: AccountKind::Subscription,
        },
        Rpc::AccountRemove {
            account_id: account(),
        },
        Rpc::AccountSignInStart {
            account_id: account(),
            method: SignInMethod::DeviceCode,
        },
        Rpc::AccountSignInComplete {
            account_id: account(),
            flow_id: "flow-1".into(),
            secret: None,
        },
        Rpc::AccountUsage {
            account_id: account(),
        },
        Rpc::McpList,
        Rpc::McpAdd {
            name: "github".into(),
            scope: McpScope::Project { project_id: p },
            transport: McpTransport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "@modelcontextprotocol/server-github".into()],
                env: vec![EnvVar {
                    name: "GITHUB_TOKEN".into(),
                    value: "${GITHUB_TOKEN}".into(),
                }],
            },
        },
        Rpc::McpRemove {
            name: "github".into(),
            scope: McpScope::Global,
        },
        Rpc::McpSignInStart {
            name: "linear".into(),
        },
        Rpc::McpSignInComplete {
            name: "linear".into(),
            flow_id: "flow-2".into(),
            callback_url: "http://127.0.0.1:43123/cb?code=abc&state=xyz".into(),
        },
        Rpc::McpImport {
            dry_run: true,
            trust: vec!["sentry".into()],
        },
        Rpc::GitWorktreeCreate {
            thread_id: t,
            branch: Some("tandem/fix-login".into()),
            base: Some("main".into()),
        },
        Rpc::GitCheckpoints { thread_id: t },
        Rpc::GitDiff {
            thread_id: t,
            target: DiffTarget::Turn { run_id: run() },
        },
        Rpc::GitRevert {
            thread_id: t,
            to_ordinal: 2,
        },
        Rpc::PtyOpen {
            thread_id: Some(t),
            cwd: None,
            cols: 120,
            rows: 32,
        },
        Rpc::PtyAttach { pty_id: pty() },
        Rpc::PtyInput {
            pty_id: pty(),
            data: "ls -la\r".into(),
        },
        Rpc::PtyResize {
            pty_id: pty(),
            cols: 100,
            rows: 40,
        },
        Rpc::PtyClose { pty_id: pty() },
        Rpc::PtyList,
        Rpc::ForwardList,
        Rpc::ForwardOpen {
            port: 5173,
            host: None,
        },
        Rpc::ForwardClose { port: 5173 },
        Rpc::SettingsGet {
            scope: SettingsScope::Daemon,
        },
        Rpc::SettingsSet {
            scope: SettingsScope::Project { project_id: p },
            key: "worktree.per_thread".into(),
            value: json!(true),
        },
        Rpc::MemberList { thread_id: t },
        Rpc::MemberSetRole {
            member_id: member(),
            role: Role::Driver,
        },
        Rpc::MemberRemove {
            member_id: member(),
        },
        Rpc::InviteCreate {
            threads: vec![t],
            role: Role::Viewer,
            max_uses: 1,
            ttl_secs: 86_400,
            knock: true,
        },
        Rpc::InviteList,
        Rpc::InviteRevoke {
            invite_id: invite(),
        },
        Rpc::InviteAdmit {
            invite_id: invite(),
            principal_id: guest(),
            admit: true,
            persistent: false,
        },
        Rpc::PresenceUpdate {
            thread_id: t,
            viewing_item: Some(item()),
            typing: true,
        },
        // M3 additions: appended so existing golden ids stay put.
        Rpc::SettingsSchema,
        Rpc::Diagnostics,
        Rpc::TurnUsageLimit {
            thread_id: t,
            action: UsageLimitAction::ContinueOnAccount {
                account_id: account(),
            },
        },
        Rpc::McpSecretSet {
            name: "github/token".into(),
            value: Some("redacted-sample".into()),
        },
        Rpc::McpTransferKey,
        Rpc::McpExport {
            public_key: "QJ2VY3SRMJXHG5DFOJ2GK3TUMVZXI5DFON2A".into(),
            names: vec!["linear".into()],
        },
        Rpc::McpImportBundle {
            bundle: "AAAAMGJ1bmRsZQ".into(),
            overwrite: true,
        },
        Rpc::SettingsTrustRepo {
            project_id: p,
            sha256: Some("9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into()),
        },
        // M5 additions: appended so existing golden ids stay put.
        Rpc::PairingStart {
            name_hint: Some("user's iPhone".into()),
        },
        Rpc::PairingClaim {
            pairing_id: pairing(),
            device: phone(),
        },
        Rpc::PairingConfirm {
            pairing_id: pairing(),
            sas: "4F7K2Q".into(),
        },
        Rpc::PairingCancel {
            pairing_id: pairing(),
        },
        Rpc::DeviceList,
        Rpc::DeviceRename {
            device_id: device_id(),
            name: "work phone".into(),
        },
        Rpc::DeviceRevoke {
            device_id: device_id(),
        },
        Rpc::InviteKnock {
            invite_id: invite(),
            name: "Bob".into(),
            device: device(),
            requested_role: Some(Role::Viewer),
        },
        Rpc::MemberListAll,
        Rpc::MemberSetCap {
            member_id: member(),
            cap: TurnCap {
                network: CapLevel::Allow,
                ..TurnCap::NON_OWNER_DEFAULT
            },
        },
        Rpc::MemberSetQuota {
            member_id: member(),
            quota: Quota {
                turns_per_hour: Some(10),
                tokens_per_day: None,
            },
        },
        Rpc::ShareStop { thread_id: t },
        Rpc::SharePtyView {
            thread_id: t,
            allowed: true,
        },
        Rpc::AuditList {
            thread_id: Some(t),
            before: Some(500),
            limit: Some(100),
        },
        Rpc::PushRegister {
            platform: PushPlatform::Apns,
            token: "redacted-apns-token".into(),
            environment: PushEnvironment::Sandbox,
            app_id: "dev.tandem.app".into(),
        },
        Rpc::PushUnregister,
        Rpc::RelayGrant,
        Rpc::RelayStatus,
        Rpc::PushResolve {
            opaque: "q0W9s2Lk7xYz".into(),
        },
        // ---- direct connections
        Rpc::NetworkStatus,
        // ---- pull requests
        Rpc::PrStatus {
            thread_id: t,
            refresh: true,
        },
        Rpc::PrSetAutofix {
            thread_id: t,
            enabled: true,
            pr: Some("https://github.com/acme/app/pull/42".into()),
        },
        Rpc::PrMarkReady {
            thread_id: t,
            ready: true,
            pr: Some("https://github.com/acme/app/pull/42".into()),
        },
        Rpc::PrBind {
            thread_id: t,
            pr: Some("https://github.com/acme/app/pull/42".into()),
        },
        Rpc::PrAdd {
            thread_id: t,
            pr: "https://github.com/acme/infra/pull/7".into(),
        },
        Rpc::PrRemove {
            thread_id: t,
            url: "https://github.com/acme/infra/pull/7".into(),
        },
        // ---- M6 fork and side questions
        Rpc::ThreadFork {
            thread_id: t,
            item_id: Some(item()),
        },
        Rpc::ThreadAside {
            thread_id: t,
            text: "btw, which file holds the router?".into(),
        },
        Rpc::ThreadRewind {
            thread_id: t,
            item_id: item(),
            files: true,
        },
        Rpc::FileRead {
            thread_id: t,
            path: "docs/PLAN.md".into(),
            max_bytes: Some(1 << 20),
        },
        Rpc::McpSecretList,
    ]
}

/// Every `RpcOk` variant.
pub fn oks() -> Vec<RpcOk> {
    vec![
        RpcOk::Ack { seq: Some(Seq(43)) },
        RpcOk::Project {
            project: project_info(),
        },
        RpcOk::Projects {
            projects: vec![project_info()],
        },
        RpcOk::Thread {
            thread: thread_summary(),
        },
        RpcOk::ThreadPage {
            threads: vec![thread_summary()],
            next_cursor: Some("c2VxOjQy".into()),
        },
        RpcOk::SearchResults {
            hits: vec![SearchHit {
                thread_id: thread(),
                item_id: Some(item()),
                title: "Fix login redirect".into(),
                snippet: "…the <b>redirect</b> loops when…".into(),
            }],
        },
        RpcOk::History {
            items: vec![item_snapshot()],
            has_more_before: true,
        },
        RpcOk::Subscribed {
            thread_id: thread(),
            replay: true,
        },
        RpcOk::ItemText {
            item_id: item(),
            from: 1024,
            text: "rest of the text".into(),
            text_len: 1040,
            complete: false,
        },
        RpcOk::TurnAccepted {
            item_id: item2(),
            queued: true,
        },
        RpcOk::Blob { blob: blob() },
        RpcOk::Harnesses {
            harnesses: vec![HarnessInfo {
                harness: claude(),
                installed: true,
                version: Some("2.3.1".into()),
                meets_floor: true,
                caps: vec!["steer".into(), "plan_mode".into(), "images".into()],
            }],
        },
        RpcOk::Models {
            models: vec![ModelInfo {
                id: "claude-opus-5-5".into(),
                label: "Opus 5.5".into(),
                efforts: vec![Effort::Low, Effort::Medium, Effort::High, Effort::Max],
                default_effort: Some(Effort::High),
                images: true,
            }],
        },
        RpcOk::Commands {
            commands: vec![CommandInfo {
                name: "review".into(),
                description: Some("Review the current diff".into()),
                argument_hint: Some("[focus]".into()),
                skill: false,
            }],
        },
        RpcOk::Accounts {
            accounts: vec![account_info()],
        },
        RpcOk::Account {
            account: account_info(),
        },
        RpcOk::SignIn {
            challenge: SignInChallenge {
                flow_id: "flow-1".into(),
                url: Some("https://auth.openai.com/codex/device".into()),
                user_code: Some("ABCD-EFGH".into()),
                paste_back: false,
                expires_ms: T0 + 900_000,
            },
        },
        RpcOk::Usage {
            usage: usage_snapshot(),
        },
        RpcOk::McpServers {
            servers: vec![mcp_server()],
        },
        RpcOk::McpServer {
            server: mcp_server(),
        },
        RpcOk::McpImport {
            report: McpImportReport {
                added: vec!["linear".into()],
                updated: vec!["github".into()],
                skipped: vec![McpImportSkip {
                    name: "local-db".into(),
                    reason: "plaintext secret in env".into(),
                }],
                needs_trust: vec!["sentry".into()],
            },
        },
        RpcOk::Worktree {
            worktree: worktree(),
        },
        RpcOk::Checkpoints {
            checkpoints: vec![checkpoint()],
        },
        RpcOk::Diff {
            diff: Diff {
                target: DiffTarget::Branch {
                    base: Some("main".into()),
                },
                files: vec![FileDiff {
                    path: "src/login.rs".into(),
                    old_path: None,
                    status: FileStatus::Modified,
                    additions: 1,
                    deletions: 1,
                    binary: false,
                    hunks: vec![Hunk {
                        old_start: 10,
                        old_lines: 3,
                        new_start: 10,
                        new_lines: 3,
                        header: "fn redirect()".into(),
                        lines: vec![
                            DiffLine {
                                kind: DiffLineKind::Context,
                                text: "let url = base();".into(),
                            },
                            DiffLine {
                                kind: DiffLineKind::Remove,
                                text: "url.push('/')".into(),
                            },
                            DiffLine {
                                kind: DiffLineKind::Add,
                                text: "url.trim_end('/')".into(),
                            },
                        ],
                    }],
                }],
                truncated: false,
            },
        },
        RpcOk::Pty { pty: pty_info() },
        RpcOk::Ptys {
            ptys: vec![pty_info()],
        },
        RpcOk::Forward { forward: forward() },
        RpcOk::Forwards {
            forwards: vec![forward()],
        },
        RpcOk::Settings {
            settings: SettingsDoc {
                scope: SettingsScope::Daemon,
                values: BTreeMap::from([("defaults.mode".into(), json!("auto"))]),
                effective: BTreeMap::from([
                    ("defaults.mode".into(), json!("auto")),
                    ("worktree.per_thread".into(), json!(false)),
                ]),
                sources: BTreeMap::from([
                    ("defaults.mode".into(), SettingSource::Daemon),
                    ("worktree.per_thread".into(), SettingSource::Repo),
                ]),
                repo: Some(RepoSettings {
                    path: "/home/u/src/app/tandem.json".into(),
                    sha256: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                        .into(),
                    values: BTreeMap::from([("worktree.per_thread".into(), json!(false))]),
                    trusted: true,
                    errors: vec!["power.keep_awake: daemon-only setting".into()],
                }),
            },
        },
        RpcOk::Members {
            members: vec![MemberInfo {
                member_id: member(),
                principal: guest_principal(),
                thread_id: thread(),
                role: Role::Commenter,
                joined_ms: T0 + 10_000,
                online: true,
                cap: Some(TurnCap {
                    exec: CapLevel::Deny,
                    ..TurnCap::NON_OWNER_DEFAULT
                }),
                quota: Some(Quota {
                    turns_per_hour: Some(20),
                    tokens_per_day: Some(2_000_000),
                }),
                usage: Some(MemberUsage {
                    turns_last_hour: 3,
                    tokens_today: 120_000,
                }),
            }],
            share: Some(ShareSettings { pty_view: true }),
        },
        RpcOk::Invite {
            invite: invite_info(),
        },
        RpcOk::Invites {
            invites: vec![InviteInfo {
                link: None,
                ..invite_info()
            }],
        },
        // M3 additions: appended so existing golden ids stay put.
        RpcOk::SettingsSchema {
            settings: vec![SettingInfo {
                key: "defaults.mode".into(),
                kind: SettingKind::OneOf {
                    choices: vec!["approval-required".into(), "auto".into()],
                },
                nullable: false,
                project: true,
                default: json!("auto"),
                doc: "Runtime mode for new threads.".into(),
            }],
        },
        RpcOk::Diagnostics {
            report: DiagnosticsReport {
                daemon_version: "0.0.1".into(),
                daemon_id: "D7XK4".into(),
                uptime_ms: 61_000,
                loaded_threads: 2,
                connections: 1,
                checks: vec![DiagnosticCheck {
                    name: "claude".into(),
                    ok: true,
                    detail: "/usr/local/bin/claude".into(),
                }],
                counters: BTreeMap::from([("hub.resyncs".into(), 0)]),
                log_tail: vec!["WARN tandemd: accept failed".into()],
            },
        },
        RpcOk::McpTransferKey {
            public_key: "QJ2VY3SRMJXHG5DFOJ2GK3TUMVZXI5DFON2A".into(),
        },
        RpcOk::McpBundle {
            bundle: "AAAAMGJ1bmRsZQ".into(),
            servers: vec!["linear".into()],
            skipped: vec![McpImportSkip {
                name: "local-db".into(),
                reason: "project-scoped servers stay on their daemon".into(),
            }],
        },
        // M5 additions.
        RpcOk::PairingOffer {
            offer: PairingOffer {
                pairing_id: pairing(),
                link: "tandem://pair#redacted".into(),
                expires_ms: T0 + 600_000,
            },
        },
        RpcOk::Enroll {
            state: EnrollState::AwaitingConfirmation,
        },
        RpcOk::Devices {
            devices: vec![device_record()],
        },
        RpcOk::Audit {
            entries: vec![AuditEntry {
                audit_seq: 499,
                at_ms: T0 + 12_000,
                actor: author(),
                action: AuditAction::RoleChanged,
                thread_id: Some(thread()),
                target: Some(member().to_string()),
                detail: Some("viewer -> approver".into()),
            }],
            next_before: Some(499),
        },
        RpcOk::RelayGrant {
            grant: "eyJ2IjoxfQ.c2ln".into(),
            expires_ms: T0 + 90 * 86_400_000,
        },
        RpcOk::Relay {
            status: relay_status(),
        },
        RpcOk::PushTarget {
            thread_id: thread(),
            phase: PushPhase::WaitingForApproval,
        },
        // ---- direct connections
        RpcOk::Network {
            status: NetworkStatus {
                enabled: true,
                listening: vec!["100.101.102.103:47821".into()],
                tls: false,
                routes: routes(),
                clients: 2,
                last_error: None,
                detected: vec![
                    DetectedAddr {
                        iface: "tailscale0".into(),
                        ip: "100.101.102.103".into(),
                        via: RouteVia::Tailscale,
                        bound: true,
                    },
                    DetectedAddr {
                        iface: "eth0".into(),
                        ip: "192.168.1.20".into(),
                        via: RouteVia::Lan,
                        bound: false,
                    },
                ],
                tailscale: Some(TailscaleInfo {
                    dns_name: Some("devbox.tail1234.ts.net".into()),
                    ips: vec!["100.101.102.103".into()],
                }),
                web: vec!["http://100.101.102.103:47822".into()],
            },
        },
        RpcOk::PullRequest {
            pr: Some(PullRequestInfo {
                number: 42,
                url: "https://github.com/acme/app/pull/42".into(),
                title: "Fix login".into(),
                state: PrState::Open,
                is_draft: true,
                head_branch: "tandem/fix-login".into(),
                head_sha: "9f2c1e0".into(),
                checks: PrChecks {
                    passed: 3,
                    failed: 1,
                    pending: 1,
                    failing: vec!["test (ubuntu)".into()],
                },
                mergeable: PrMergeable::Mergeable,
                review_decision: Some("REVIEW_REQUIRED".into()),
                feedback_count: 2,
            }),
            autofix: AutofixInfo {
                enabled: true,
                fixes: 1,
                last_fix_ms: Some(1_700_000_000_000),
                last_reason: Some("1 failing check".into()),
                watching: Some("Watching #42".into()),
                last_poll_ms: Some(1_700_000_060_000),
                bound_pr: Some(42),
                log: vec![
                    AutofixEvent {
                        at_ms: 1_700_000_000_000,
                        kind: AutofixEventKind::Started,
                        text: "Turned on".into(),
                    },
                    AutofixEvent {
                        at_ms: 1_700_000_000_000,
                        kind: AutofixEventKind::Fix,
                        text: "1 failing check: test (ubuntu)".into(),
                    },
                ],
            },
            note: None,
            prs: vec![
                PullRequestEntry {
                    url: "https://github.com/acme/app/pull/42".into(),
                    source: PrSource::Branch,
                    info: Some(PullRequestInfo {
                        number: 42,
                        url: "https://github.com/acme/app/pull/42".into(),
                        title: "Fix login".into(),
                        state: PrState::Open,
                        is_draft: true,
                        head_branch: "tandem/fix-login".into(),
                        head_sha: "9f2c1e0".into(),
                        checks: PrChecks {
                            passed: 3,
                            failed: 1,
                            pending: 1,
                            failing: vec!["test (ubuntu)".into()],
                        },
                        mergeable: PrMergeable::Mergeable,
                        review_decision: Some("REVIEW_REQUIRED".into()),
                        feedback_count: 2,
                    }),
                    note: None,
                    autofix: AutofixInfo {
                        enabled: true,
                        fixes: 1,
                        last_fix_ms: Some(1_700_000_000_000),
                        last_reason: Some("1 failing check".into()),
                        watching: Some("Watching #42".into()),
                        last_poll_ms: Some(1_700_000_060_000),
                        bound_pr: None,
                        log: vec![
                            AutofixEvent {
                                at_ms: 1_700_000_000_000,
                                kind: AutofixEventKind::Started,
                                text: "Turned on".into(),
                            },
                            AutofixEvent {
                                at_ms: 1_700_000_000_000,
                                kind: AutofixEventKind::Fix,
                                text: "1 failing check: test (ubuntu)".into(),
                            },
                        ],
                    },
                },
                PullRequestEntry {
                    url: "https://github.com/acme/infra/pull/7".into(),
                    source: PrSource::Added,
                    info: None,
                    note: Some("Could not resolve to a PullRequest".into()),
                    autofix: AutofixInfo::default(),
                },
            ],
        },
        // ---- M6 fork and side questions
        RpcOk::Forked {
            thread: thread_summary(),
            prompt: Some("Try the other approach".into()),
        },
        RpcOk::Aside {
            text: "The router lives in src/router.rs.".into(),
            native: true,
        },
        RpcOk::Rewound {
            text: "Try the other approach".into(),
            files: false,
        },
        RpcOk::File {
            file: FileContent {
                path: "docs/PLAN.md".into(),
                size: 18,
                mime: "text/markdown".into(),
                body: FileBody::Text {
                    text: "# Plan\n\n- [ ] ship\n".into(),
                },
            },
        },
        RpcOk::McpSecrets {
            secrets: vec![McpSecretInfo {
                name: "oauth/global/linear".into(),
                kind: McpSecretKind::SignIn,
                used_by: vec!["linear".into()],
                expires_ms: Some(1_700_000_000_000),
            }],
            store: "Secret Service".into(),
        },
    ]
}

/// A daemon's routes: Tailscale by address and by name, then the relay.
fn routes() -> Vec<RouteHint> {
    vec![
        RouteHint {
            kind: RouteKind::Direct,
            via: RouteVia::Tailscale,
            url: "ws://100.101.102.103:47821".into(),
        },
        RouteHint {
            kind: RouteKind::Direct,
            via: RouteVia::MagicDns,
            url: "ws://devbox.tail1234.ts.net:47821".into(),
        },
        RouteHint {
            kind: RouteKind::Relay,
            via: RouteVia::Relay,
            url: "wss://relay.example".into(),
        },
    ]
}

fn phone() -> DeviceInfo {
    DeviceInfo {
        name: "user's iPhone".into(),
        kind: ClientKind::Phone,
        platform: "ios".into(),
    }
}

fn device_record() -> DeviceRecord {
    DeviceRecord {
        device_id: device_id(),
        principal: Principal {
            id: principal(),
            kind: PrincipalKind::OwnerDevice,
            name: "user's iPhone".into(),
        },
        info: phone(),
        key_fingerprint: "7K2Q-9DXM-A1BC-4".into(),
        created_ms: T0 + 1_000,
        last_seen_ms: Some(T0 + 20_000),
        expires_ms: None,
        online: true,
        push: Some(PushPlatform::Apns),
    }
}

fn relay_status() -> RelayStatus {
    RelayStatus {
        state: RelayLinkState::Online,
        url: Some("wss://relay.tandem.dev".into()),
        daemon_id: "01JD2Z8Q4M5N6P7R8S9T0V1W2X".into(),
        clients: 2,
        last_error: None,
    }
}

/// Every `Event` variant.
pub fn events() -> Vec<Event> {
    vec![
        Event::ThreadCreated {
            project_id: Some(project()),
            title: "New thread".into(),
            selection: selection(),
            parent_thread_id: None,
        },
        Event::ThreadRenamed {
            title: "Fix login redirect".into(),
        },
        Event::ThreadPinned { pinned: true },
        Event::ThreadArchived { archived: false },
        Event::ThreadDeleted,
        Event::ThreadTainted {
            tainted: true,
            cap: Some(TurnCap::NON_OWNER_DEFAULT),
        },
        Event::ThreadWorktree {
            worktree: worktree(),
        },
        Event::ThreadNotice {
            level: NoticeLevel::Warning,
            message: "claude exited; resume available".into(),
        },
        Event::SelectionChanged {
            selection: Selection {
                mode: RuntimeMode::FullAccess,
                ..selection()
            },
        },
        Event::MessageUser {
            item_id: item2(),
            input: input(),
        },
        Event::CommentAdded {
            item_id: item2(),
            anchor_item_id: Some(item()),
            text: "nice catch".into(),
        },
        Event::QueueChanged {
            queue: vec![queue_entry()],
        },
        Event::RunStarted {
            run_id: run(),
            item_id: Some(item2()),
            initiator: author(),
            effective_mode: RuntimeMode::AutoAcceptEdits,
            cap: None,
        },
        Event::RunCompleted {
            run_id: run(),
            outcome: RunOutcome::UsageLimit {
                account_id: account(),
                reset_ms: Some(T0 + 3_600_000),
            },
            usage: Some(usage()),
        },
        Event::ItemStarted {
            item_id: item(),
            run_id: Some(run()),
            ordinal: 8,
            kind: ItemKind::Command,
            meta: meta(),
        },
        Event::ItemUpdated {
            item_id: item(),
            meta: ItemMeta {
                exit_code: Some(1),
                ..meta()
            },
        },
        Event::ItemCompleted {
            item_id: item(),
            status: ItemStatus::Failed,
            text_len: 2048,
        },
        Event::RequestOpened {
            request: open_request(),
        },
        Event::RequestResolved {
            request_id: request(),
            resolution: Resolution::Answered {
                answer: RequestAnswer::Input {
                    answers: BTreeMap::from([("db".into(), json!("SQLite"))]),
                    attachments: BTreeMap::new(),
                },
                by: author(),
            },
        },
        Event::CheckpointCaptured {
            checkpoint: checkpoint(),
        },
        Event::GitReverted { to_ordinal: 2 },
        Event::ThreadRewound {
            item_id: item(),
            ordinal: 12,
        },
        Event::MemberJoined {
            member_id: member(),
            principal: guest_principal(),
            role: Role::Viewer,
        },
        Event::MemberRoleChanged {
            member_id: member(),
            role: Role::Approver,
        },
        Event::MemberLeft {
            member_id: member(),
        },
        // M5 additions: appended so existing golden ids stay put.
        Event::MemberCapChanged {
            member_id: member(),
            cap: TurnCap::NON_OWNER_DEFAULT,
        },
        Event::ThreadPtyView { allowed: true },
    ]
}

pub fn envelope(seq: u64, event: Event) -> EventEnvelope {
    EventEnvelope {
        thread_id: thread(),
        seq: Seq(seq),
        at_ms: T0 + seq * 100,
        author: Some(author()),
        op_id: Some(op()),
        event,
    }
}

/// Every `ClientMsg` variant.
pub fn client_msgs() -> Vec<ClientMsg> {
    vec![
        ClientMsg::Hello(Hello {
            proto_min: 1,
            proto_max: PROTO_VERSION,
            client_version: "0.0.1".into(),
            caps: vec![caps::ZSTD.into()],
            device: device(),
            resume: vec![ResumeCursor {
                thread_id: thread(),
                from_seq: Seq(40),
            }],
        }),
        ClientMsg::Call {
            id: 1,
            op_id: Some(op()),
            rpc: Rpc::TurnSend {
                thread_id: thread(),
                input: input(),
            },
        },
    ]
}

/// Every `ServerMsg` variant.
pub fn server_msgs() -> Vec<ServerMsg> {
    vec![
        ServerMsg::Welcome(Welcome {
            proto: PROTO_VERSION,
            daemon_version: "0.0.1".into(),
            daemon_id: "D8ZR2N6X4V0Q1M3K5J7H9G2F4E".into(),
            caps: vec![caps::ZSTD.into()],
            principal: owner(),
            roles: vec![RoleGrant {
                thread_id: None,
                role: Role::Owner,
            }],
            routes: Vec::new(),
        }),
        ServerMsg::Goaway(Goaway {
            reason: GoawayReason::UpgradeRequired,
            min_client: Some("0.2.0".into()),
            message: None,
        }),
        ServerMsg::Ok {
            id: 1,
            result: RpcOk::TurnAccepted {
                item_id: item2(),
                queued: false,
            },
        },
        ServerMsg::Err {
            id: 2,
            error: RpcError {
                code: ErrorCode::Unimplemented,
                message: "git.revert is not implemented yet".into(),
                trace_id: Some("01JB8K2W3X".into()),
            },
        },
        ServerMsg::Snapshot {
            snapshot: ThreadSnapshot {
                thread: thread_summary(),
                head_seq: Seq(42),
                items: vec![item_snapshot()],
                open_requests: vec![question_request()],
                queue: vec![queue_entry()],
                active_run: Some(run()),
                has_more_before: false,
                last_outcome: None,
                usage: Some(TokenUsage {
                    input: 1200,
                    output: 300,
                    cached_input: 800,
                    reasoning: 0,
                    context_window: Some(200_000),
                    context_used: Some(41_000),
                }),
            },
        },
        ServerMsg::Event(envelope(
            43,
            Event::ItemCompleted {
                item_id: item(),
                status: ItemStatus::Completed,
                text_len: 27,
            },
        )),
        ServerMsg::Delta {
            thread_id: thread(),
            item_id: item(),
            offset: 27,
            text: ", then the fix.".into(),
        },
        ServerMsg::Resync {
            thread_id: thread(),
            from_seq: Seq(42),
        },
        ServerMsg::Shell {
            gseq: 9001,
            change: ShellChange::ThreadUpsert {
                thread: thread_summary(),
            },
        },
        ServerMsg::Presence {
            thread_id: thread(),
            peers: vec![PresencePeer {
                principal_id: guest(),
                name: "Bob".into(),
                client: ClientKind::Web,
                viewing_item: Some(item()),
                typing: false,
                idle_since_ms: None,
            }],
        },
        ServerMsg::Knock(Knock {
            invite_id: invite(),
            principal_id: guest(),
            name: "Bob".into(),
            requested_role: Role::Driver,
            at_ms: T0 + 11_000,
            device: Some(DeviceInfo {
                name: "Bob's laptop".into(),
                kind: ClientKind::Web,
                platform: "web".into(),
            }),
            key_fingerprint: Some("7K2Q-9DXM-A1BC-4".into()),
        }),
        ServerMsg::Enrolled(Enrollment {
            device_id: device_id(),
            principal: guest_principal(),
            roles: vec![RoleGrant {
                thread_id: Some(thread()),
                role: Role::Viewer,
            }],
            device_secret: "redacted-sample-secret".into(),
            grant: "eyJ2IjoxfQ.c2ln".into(),
            grant_expires_ms: T0 + 90 * 86_400_000,
            expires_ms: Some(T0 + 86_400_000),
        }),
    ]
}

/// Variants of nested enums the top-level samples above do not otherwise reach.
fn sign_in(state: SignInState) -> ShellChange {
    ShellChange::SignIn {
        account_id: account(),
        challenge: SignInChallenge {
            flow_id: "flow-1".into(),
            url: Some("https://claude.ai/oauth/authorize?x".into()),
            user_code: None,
            paste_back: true,
            expires_ms: T0 + 600_000,
        },
        state,
    }
}

pub fn extra_server_msgs() -> Vec<(String, ServerMsg)> {
    let shells = vec![
        ShellChange::Snapshot {
            threads: vec![thread_summary()],
            projects: vec![project_info()],
        },
        ShellChange::ThreadRemoved {
            thread_id: thread(),
        },
        ShellChange::ProjectUpsert {
            project: project_info(),
        },
        ShellChange::ProjectRemoved {
            project_id: project(),
        },
        ShellChange::AccountUpsert {
            account: account_info(),
        },
        ShellChange::AccountRemoved {
            account_id: account(),
        },
        ShellChange::Usage {
            usage: usage_snapshot(),
        },
        ShellChange::McpUpsert {
            server: mcp_server(),
        },
        ShellChange::Forwards {
            forwards: vec![forward()],
        },
        sign_in(SignInState::Pending),
        sign_in(SignInState::Completed {
            identity: Some("org-1".into()),
        }),
        sign_in(SignInState::Failed {
            message: "this login is already used by account Work".into(),
        }),
        sign_in(SignInState::Expired),
        // M5 additions.
        ShellChange::PairingPending {
            request: PairingRequest {
                pairing_id: pairing(),
                device: phone(),
                key_fingerprint: "7K2Q-9DXM-A1BC-4".into(),
                at_ms: T0 + 30_000,
            },
        },
        ShellChange::PairingResolved {
            pairing_id: pairing(),
            state: EnrollState::Admitted,
        },
        ShellChange::DeviceUpsert {
            device: device_record(),
        },
        ShellChange::DeviceRemoved {
            device_id: device_id(),
        },
        ShellChange::Relay {
            status: relay_status(),
        },
    ];
    let outcomes = vec![
        RunOutcome::Completed,
        RunOutcome::Interrupted { by: Some(author()) },
        RunOutcome::Failed {
            message: "harness exited with code 1".into(),
        },
    ];
    let resolutions = vec![
        Resolution::Withdrawn,
        Resolution::Interrupted,
        Resolution::Answered {
            answer: RequestAnswer::Elicitation {
                action: ElicitationAction::Accept,
                content: Some(json!({"repo": "tandem"})),
            },
            by: author(),
        },
    ];
    let mut out = Vec::new();
    for (i, change) in shells.into_iter().enumerate() {
        out.push((
            format!("shell_{i}"),
            ServerMsg::Shell {
                gseq: 9002 + i as u64,
                change,
            },
        ));
    }
    for (i, outcome) in outcomes.into_iter().enumerate() {
        out.push((
            format!("run_outcome_{i}"),
            ServerMsg::Event(envelope(
                50 + i as u64,
                Event::RunCompleted {
                    run_id: run(),
                    outcome,
                    usage: None,
                },
            )),
        ));
    }
    for (i, resolution) in resolutions.into_iter().enumerate() {
        out.push((
            format!("resolution_{i}"),
            ServerMsg::Event(envelope(
                60 + i as u64,
                Event::RequestResolved {
                    request_id: request(),
                    resolution,
                },
            )),
        ));
    }
    // ---- direct connections: a Welcome that advertises routes
    out.push((
        "welcome_routes".into(),
        ServerMsg::Welcome(Welcome {
            proto: PROTO_VERSION,
            daemon_version: "0.0.1".into(),
            daemon_id: "D8ZR2N6X4V0Q1M3K5J7H9G2F4E".into(),
            caps: vec![caps::CHANNELS.into(), caps::ZSTD.into()],
            principal: owner(),
            roles: Vec::new(),
            routes: routes(),
        }),
    ));
    out
}
