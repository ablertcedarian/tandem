//! ACP driver against a scripted fake agent: R3 §5 #17 and the rest of the session lifecycle.

use std::sync::Arc;
use std::time::Duration;

use jsonl_rpc::process::{ExitInfo, ExitWatch, ProcessControl};
use jsonl_rpc::{ChildIo, Signal, StderrTail};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tandem_proto::{
    ApprovalDecision, Author, AuthorKind, InteractionMode, ItemKind, ItemStatus, PrincipalId,
    RequestAnswer, RequestKind, RuntimeMode, ThreadId,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{mpsc, watch};

use super::session::{self, Dialect, SessionOptions, dialect_of};
use super::{AcpConfig, AcpHarness, AgentSpec};
use crate::harness::{
    AccountEnv, AccountHome, AdapterEvent, McpEndpoint, NativeKey, SandboxProfile, SessionCommand,
    SessionHandle, SessionSpec, TurnOutcome, TurnSpec,
};
use crate::pty::PtyManager;

#[derive(Debug, Default)]
struct Ctl {
    signals: Mutex<Vec<Signal>>,
}

impl ProcessControl for Ctl {
    fn signal(&self, sig: Signal) -> std::io::Result<bool> {
        self.signals.lock().push(sig);
        Ok(true)
    }
    fn close_stdin(&self) {}
    fn pid(&self) -> Option<u32> {
        None
    }
}

struct Fake {
    lines: mpsc::UnboundedReceiver<Value>,
    out: DuplexStream,
    exit: watch::Sender<Option<ExitInfo>>,
    ctl: Arc<Ctl>,
    next_id: i64,
}

fn fake() -> (ChildIo, Fake) {
    let (driver_out, out) = tokio::io::duplex(1 << 20);
    let (input, driver_in) = tokio::io::duplex(1 << 20);
    let (exit_tx, exit) = ExitWatch::channel();
    let ctl = Arc::new(Ctl::default());
    let (tx, lines) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut r = BufReader::new(input);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(v) = serde_json::from_str::<Value>(line.trim_end()) {
                        let _ = tx.send(v);
                    }
                }
            }
        }
    });
    (
        ChildIo {
            stdout: Box::pin(driver_out),
            stdin: Box::pin(driver_in),
            stderr: StderrTail::default(),
            exit,
            control: ctl.clone(),
            stdout_offset: 0,
        },
        Fake {
            lines,
            out,
            exit: exit_tx,
            ctl,
            next_id: 0,
        },
    )
}

impl Fake {
    async fn recv(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(5), self.lines.recv())
            .await
            .expect("driver wrote nothing for 5 s")
            .expect("driver closed stdin")
    }

    async fn expect(&mut self, method: &str) -> Value {
        let v = self.recv().await;
        assert_eq!(v["method"], json!(method), "unexpected message {v}");
        assert_eq!(v["jsonrpc"], json!("2.0"));
        v
    }

    async fn send(&mut self, mut v: Value) {
        v["jsonrpc"] = json!("2.0");
        let mut b = serde_json::to_vec(&v).unwrap();
        b.push(b'\n');
        self.out.write_all(&b).await.unwrap();
    }

    async fn reply(&mut self, req: &Value, result: Value) {
        self.send(json!({"id": req["id"], "result": result})).await;
    }

    async fn reply_err(&mut self, req: &Value, code: i64, message: &str) {
        self.send(json!({"id": req["id"], "error": {"code": code, "message": message}}))
            .await;
    }

    async fn update(&mut self, update: Value) {
        self.send(json!({"method": "session/update",
            "params": {"sessionId": "s1", "update": update}}))
            .await;
    }

    /// Sends an agent→client request; returns its id.
    async fn ask(&mut self, method: &str, mut params: Value) -> i64 {
        self.next_id += 1;
        if params.get("sessionId").is_none() {
            params["sessionId"] = json!("s1");
        }
        self.send(json!({"id": self.next_id, "method": method, "params": params}))
            .await;
        self.next_id
    }

    /// The client's answer to request `id` (skipping nothing: it must be next).
    async fn answer_to(&mut self, id: i64) -> Value {
        let v = self.recv().await;
        assert_eq!(v["id"], json!(id), "expected the answer to {id}, got {v}");
        v
    }
}

fn author() -> Author {
    Author {
        principal: PrincipalId::from_parts(1, [0; 10]),
        kind: AuthorKind::Human,
        name: None,
    }
}

fn turn(text: &str, cap: RuntimeMode) -> TurnSpec {
    TurnSpec {
        text: text.into(),
        attachments: vec![],
        author: author(),
        cap,
        interaction: InteractionMode::Default,
        turn_cap: None,
    }
}

struct S {
    h: SessionHandle,
    f: Fake,
    work: tempfile::TempDir,
}

impl S {
    async fn ev(&mut self) -> AdapterEvent {
        tokio::time::timeout(Duration::from_secs(5), self.h.next_event())
            .await
            .expect("no adapter event for 5 s")
            .expect("session ended")
    }

    async fn next(&mut self) -> AdapterEvent {
        loop {
            match self.ev().await {
                AdapterEvent::Notice { .. } => continue,
                e => return e,
            }
        }
    }

    async fn no_event(&mut self, ms: u64) {
        if let Ok(Some(e)) =
            tokio::time::timeout(Duration::from_millis(ms), self.h.next_event()).await
        {
            panic!("unexpected event {e:?}");
        }
    }

    async fn cmd(&self, c: SessionCommand) {
        self.h.send_command(c).await.unwrap();
    }

    fn root(&self) -> std::path::PathBuf {
        self.work.path().canonicalize().unwrap()
    }

    /// Sends a turn; returns the `session/prompt` request.
    async fn prompt(&mut self, text: &str, cap: RuntimeMode) -> Value {
        self.cmd(SessionCommand::SendTurn(turn(text, cap))).await;
        let req = self.f.expect("session/prompt").await;
        assert_eq!(
            self.next().await,
            AdapterEvent::TurnStarted {
                native_turn_id: None
            }
        );
        req
    }
}

struct Opts {
    agent: &'static str,
    mode: RuntimeMode,
    init: Value,
    new: Value,
    mcp: Vec<McpEndpoint>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            agent: "example",
            mode: RuntimeMode::ApprovalRequired,
            init: json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": false}}),
            new: json!({"sessionId": "s1"}),
            mcp: vec![],
        }
    }
}

fn sopts() -> SessionOptions {
    SessionOptions {
        cancel_timeout: Duration::from_millis(300),
        commands_wait: Duration::from_millis(50),
        grace: jsonl_rpc::Grace {
            after_eof: Duration::from_millis(100),
            after_term: Duration::from_millis(100),
        },
        ..SessionOptions::default()
    }
}

async fn open(o: Opts) -> S {
    let work = tempfile::tempdir().unwrap();
    let (io, f) = fake();
    let slot = Arc::new(Mutex::new(Some(io)));
    let mut config = AcpConfig::new(
        AgentSpec {
            id: o.agent.into(),
            command: "fake".into(),
            args: vec![],
            env: vec![],
        },
        Arc::new(PtyManager::default()),
    );
    config.session = sopts();
    config.io_factory = Some(Arc::new(move |_| {
        slot.lock()
            .take()
            .ok_or_else(|| std::io::Error::other("once"))
    }));
    let harness = AcpHarness::new(config);
    let h = harness
        .open_session(SessionSpec {
            thread_id: ThreadId::from_parts(5, [0; 10]),
            account: AccountEnv {
                account_id: tandem_proto::AccountId::from_parts(0, [0; 10]),
                home: AccountHome::Default,
                env: vec![],
            },
            cwd: work.path().to_path_buf(),
            model: None,
            effort: None,
            mode: o.mode,
            interaction: InteractionMode::Default,
            mcp: o.mcp,
            sandbox: SandboxProfile::default(),
            resume: None,
            fork_at: None,
        })
        .await
        .unwrap();
    let mut s = S { h, f, work };
    let init = s.f.expect("initialize").await;
    s.f.reply(&init, o.init).await;
    let new = s.f.expect("session/new").await;
    assert_eq!(new["params"]["cwd"], json!(s.work.path()));
    s.f.reply(&new, o.new).await;
    s
}

async fn started(o: Opts) -> S {
    let mut s = open(o).await;
    match s.next().await {
        AdapterEvent::SessionStarted {
            native_session_id, ..
        } => assert_eq!(native_session_id, "s1"),
        e => panic!("expected SessionStarted, got {e:?}"),
    }
    s
}

// ---- handshake ------------------------------------------------------------------------------

#[tokio::test]
async fn initialize_is_v1_with_fs_and_terminal() {
    let work = tempfile::tempdir().unwrap();
    let (io, mut f) = fake();
    let (h, end) = SessionHandle::pair(super::acp_caps());
    let init = session::SessionInit {
        thread: ThreadId::from_parts(5, [0; 10]),
        agent: "x".into(),
        cwd: work.path().into(),
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        mcp: vec![],
        resume: None,
        pty: Arc::new(PtyManager::default()),
        terminal_env: vec![],
        terminal_sandbox: None,
        caps: super::acp_caps(),
        persist: None,
        reattach: None,
    };
    tokio::spawn(session::run(io, end, init, sopts()));
    let req = f.expect("initialize").await;
    let p = &req["params"];
    assert_eq!(p["protocolVersion"], json!(1));
    assert_eq!(
        p["clientCapabilities"]["fs"],
        json!({"readTextFile": true, "writeTextFile": true})
    );
    assert_eq!(p["clientCapabilities"]["terminal"], json!(true));
    assert_eq!(p["clientInfo"]["name"], json!("tandem"));
    drop(h);
}

/// R3 §5 #17: v2 is detected by the shape of the answer, never by `protocolVersion`.
#[test]
fn dialect_is_sniffed_by_shape() {
    assert_eq!(
        dialect_of(&json!({"protocolVersion": 2, "agentCapabilities": {}})),
        Dialect::V1,
        "Antigravity: 2 with a v1 body"
    );
    assert_eq!(
        dialect_of(&json!({"protocolVersion": 1, "info": {"name": "a", "version": "1"}})),
        Dialect::V2
    );
}

#[tokio::test]
async fn commands_and_modes_reach_session_started() {
    let mut s = open(Opts {
        new: json!({"sessionId": "s1", "modes": {"currentModeId": "acceptEdits",
            "availableModes": [{"id": "default", "name": "Ask"}, {"id": "acceptEdits", "name": "Edits"},
                {"id": "plan", "name": "Plan"}]}}),
        ..Opts::default()
    })
    .await;
    // The session mode (approval-required) is applied natively.
    let set = s.f.expect("session/set_mode").await;
    assert_eq!(
        set["params"],
        json!({"sessionId": "s1", "modeId": "default"})
    );
    s.f.reply(&set, json!({})).await;
    s.f.update(
        json!({"sessionUpdate": "available_commands_update", "availableCommands": [
        {"name": "review", "description": "Review changes", "input": {"hint": "focus"}}]}),
    )
    .await;
    match s.next().await {
        AdapterEvent::SessionStarted { commands, caps, .. } => {
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0].name, "review");
            assert_eq!(commands[0].argument_hint.as_deref(), Some("focus"));
            assert!(caps.plan_mode);
            assert!(
                caps.steer,
                "the driver steers by cancel + re-prompt (T3 #34267)"
            );
        }
        e => panic!("{e:?}"),
    }
}

/// R3 §5 #17: HTTP MCP servers only when advertised; the bearer comes from the token file.
#[tokio::test]
async fn http_mcp_servers_are_filtered_unless_advertised() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("tok");
    std::fs::write(&token, "secret-token\n").unwrap();
    let ep = McpEndpoint {
        name: "linear".into(),
        url: "http://127.0.0.1:9/mcp/linear".into(),
        token_file: token.clone(),
    };
    let (servers, skipped) = session::mcp_servers(std::slice::from_ref(&ep), false, None).unwrap();
    assert!(servers.is_empty());
    assert_eq!(skipped, ["linear"]);
    // Without HTTP MCP but with the bridge: a stdio server, the bearer in env, not argv.
    let bridge = std::path::Path::new("/opt/tandem/tandemd");
    let (servers, skipped) =
        session::mcp_servers(std::slice::from_ref(&ep), false, Some(bridge)).unwrap();
    assert!(skipped.is_empty());
    assert_eq!(
        servers[0],
        json!({"name": "linear", "command": "/opt/tandem/tandemd",
            "args": ["mcp-bridge", "--url", "http://127.0.0.1:9/mcp/linear"],
            "env": [{"name": "TANDEM_MCP_TOKEN", "value": "secret-token"}]})
    );
    assert!(!servers[0]["args"].to_string().contains("secret-token"));
    // An agent with HTTP MCP talks to the gateway directly even when a bridge exists.
    let (servers, _) = session::mcp_servers(std::slice::from_ref(&ep), true, Some(bridge)).unwrap();
    assert_eq!(servers[0]["type"], "http");
    let (servers, _) = session::mcp_servers(&[ep], true, None).unwrap();
    assert_eq!(
        servers[0],
        json!({"type": "http", "name": "linear", "url": "http://127.0.0.1:9/mcp/linear",
            "headers": [{"name": "Authorization", "value": "Bearer secret-token"}]})
    );
}

#[tokio::test]
async fn session_new_carries_only_advertised_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("tok");
    std::fs::write(&token, "t").unwrap();
    let work = tempfile::tempdir().unwrap();
    let (io, mut f) = fake();
    let (mut h, end) = SessionHandle::pair(super::acp_caps());
    let init = session::SessionInit {
        thread: ThreadId::from_parts(5, [0; 10]),
        agent: "x".into(),
        cwd: work.path().into(),
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        mcp: vec![McpEndpoint {
            name: "linear".into(),
            url: "http://x".into(),
            token_file: token,
        }],
        resume: None,
        pty: Arc::new(PtyManager::default()),
        terminal_env: vec![],
        terminal_sandbox: None,
        caps: super::acp_caps(),
        persist: None,
        reattach: None,
    };
    tokio::spawn(session::run(io, end, init, sopts()));
    let req = f.expect("initialize").await;
    f.reply(&req, json!({"protocolVersion": 1, "agentCapabilities": {}}))
        .await;
    let new = f.expect("session/new").await;
    assert_eq!(new["params"]["mcpServers"], json!([]));
    match tokio::time::timeout(Duration::from_secs(5), h.next_event())
        .await
        .unwrap()
        .unwrap()
    {
        AdapterEvent::Notice { message, .. } => assert!(message.contains("linear")),
        e => panic!("{e:?}"),
    }
}

#[tokio::test]
async fn sign_in_required_ends_the_session_with_an_error() {
    let work = tempfile::tempdir().unwrap();
    let (io, mut f) = fake();
    let (mut h, end) = SessionHandle::pair(super::acp_caps());
    let init = session::SessionInit {
        thread: ThreadId::from_parts(5, [0; 10]),
        agent: "x".into(),
        cwd: work.path().into(),
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        mcp: vec![],
        resume: None,
        pty: Arc::new(PtyManager::default()),
        terminal_env: vec![],
        terminal_sandbox: None,
        caps: super::acp_caps(),
        persist: None,
        reattach: None,
    };
    tokio::spawn(session::run(io, end, init, sopts()));
    let req = f.expect("initialize").await;
    f.reply(
        &req,
        json!({"protocolVersion": 1, "authMethods": [{"id": "login", "name": "Log in"}]}),
    )
    .await;
    let new = f.expect("session/new").await;
    f.reply_err(&new, -32000, "Authentication required").await;
    let _ = f.exit.send(Some(ExitInfo::default()));
    let mut saw_error = false;
    loop {
        match tokio::time::timeout(Duration::from_secs(5), h.next_event())
            .await
            .unwrap()
        {
            Some(AdapterEvent::Error { message, .. }) => {
                assert!(message.contains("signed out"), "{message}");
                assert!(message.contains("Settings → Accounts"), "{message}");
                saw_error = true;
            }
            Some(AdapterEvent::Exited { .. }) => break,
            Some(e) => panic!("{e:?}"),
            None => panic!("no Exited"),
        }
    }
    assert!(saw_error);
}

// ---- turns ----------------------------------------------------------------------------------

#[tokio::test]
async fn a_turn_streams_messages_tools_plan_and_usage() {
    let mut s = started(Opts::default()).await;
    let req = s.prompt("hello", RuntimeMode::ApprovalRequired).await;
    assert_eq!(
        req["params"],
        json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "hello"}]})
    );
    s.f.update(
        json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hmm"}}),
    )
    .await;
    s.f.update(
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hi "}}),
    )
    .await;
    s.f.update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "there"}}))
        .await;
    s.f.update(json!({"sessionUpdate": "tool_call", "toolCallId": "call_1", "title": "Read README",
        "kind": "read", "status": "pending", "locations": [{"path": "/w/README.md"}], "rawInput": {"path": "/w/README.md"}}))
        .await;
    s.f.update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_1", "status": "completed",
        "content": [{"type": "content", "content": {"type": "text", "text": "# Title"}}]}),
    )
    .await;
    s.f.update(json!({"sessionUpdate": "plan", "entries": [
        {"content": "read", "priority": "high", "status": "completed"},
        {"content": "write", "priority": "low", "status": "in_progress"}]}))
        .await;
    s.f.update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}}))
        .await;
    s.f.update(json!({"sessionUpdate": "usage_update", "used": 1200, "size": 200000}))
        .await;
    s.f.update(json!({"sessionUpdate": "brand_new_kind", "x": 1}))
        .await;
    s.f.reply(&req, json!({"stopReason": "end_turn"})).await;

    let mut seen = Vec::new();
    loop {
        let e = s.next().await;
        let done = matches!(e, AdapterEvent::TurnCompleted { .. });
        seen.push(e);
        if done {
            break;
        }
    }
    let kinds: Vec<String> = seen
        .iter()
        .map(|e| match e {
            AdapterEvent::ItemStarted { key, kind, .. } => format!("start {} {kind:?}", key.0),
            AdapterEvent::TextDelta { key, text } => format!("delta {} {text}", key.0),
            AdapterEvent::ItemCompleted {
                key,
                status,
                final_text,
                ..
            } => format!(
                "done {} {status:?} {}",
                key.0,
                final_text.clone().unwrap_or_default()
            ),
            AdapterEvent::ItemUpdated { key, meta } => {
                format!(
                    "update {} {}",
                    key.0,
                    meta.title.clone().unwrap_or_default()
                )
            }
            AdapterEvent::Usage { usage } => format!("usage {:?}", usage.context_used),
            AdapterEvent::TurnCompleted { outcome } => format!("turn {outcome:?}"),
            e => format!("{e:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "start thought-1-1 Reasoning",
            "delta thought-1-1 hmm",
            "done thought-1-1 Completed ",
            "start msg-1-2 AssistantMessage",
            "delta msg-1-2 Hi ",
            "delta msg-1-2 there",
            "done msg-1-2 Completed ",
            "start call_1 ToolCall",
            "done call_1 Completed # Title",
            "start plan-1 Plan",
            "update plan-1 [x] read\n[~] write",
            "start msg-1-3 AssistantMessage",
            "delta msg-1-3 Done.",
            "usage Some(1200)",
            "done msg-1-3 Completed ",
            "done plan-1 Completed ",
            "turn Completed",
        ]
    );
}

#[tokio::test]
async fn v2_turns_end_on_idle_state() {
    let mut s = started(Opts {
        init: json!({"protocolVersion": 2, "info": {"name": "dual-version-example", "version": "1"},
            "capabilities": {"session": {"close": {}}}}),
        ..Opts::default()
    })
    .await;
    let req = s.prompt("hi", RuntimeMode::ApprovalRequired).await;
    s.f.reply(&req, json!({"messageId": "u1"})).await;
    s.no_event(100).await;
    s.f.update(json!({"sessionUpdate": "user_message", "messageId": "u1", "content": [{"type": "text", "text": "hi"}]}))
        .await;
    s.f.update(json!({"sessionUpdate": "state_update", "state": "running"}))
        .await;
    s.f.update(json!({"sessionUpdate": "agent_message", "messageId": "a1",
        "content": [{"type": "text", "text": "Hello from v2."}]}))
        .await;
    s.f.update(json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}))
        .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::ItemStarted {
            kind: ItemKind::AssistantMessage,
            ..
        }
    ));
    assert!(matches!(s.next().await, AdapterEvent::TextDelta { .. }));
    match s.next().await {
        AdapterEvent::ItemCompleted { final_text, .. } => {
            assert_eq!(final_text.as_deref(), Some("Hello from v2."))
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Completed
        }
    );
    // v2 close: session/close, then the process stops.
    s.cmd(SessionCommand::Close).await;
    let close = s.f.expect("session/close").await;
    s.f.reply(&close, json!({})).await;
    let _ = s.f.exit.send(Some(ExitInfo::default()));
    assert!(matches!(s.next().await, AdapterEvent::Exited { .. }));
}

/// R3 §5 #17 / T3 #43336: on cancel every pending permission is answered `cancelled`.
#[tokio::test]
async fn cancel_answers_pending_permissions_cancelled() {
    let mut s = started(Opts::default()).await;
    let req = s.prompt("go", RuntimeMode::ApprovalRequired).await;
    let id =
        s.f.ask(
            "session/request_permission",
            json!({
            "toolCall": {"toolCallId": "call_2", "title": "Edit config", "kind": "edit",
                "locations": [{"path": "/w/config.json"}]},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "reject", "name": "Skip", "kind": "reject_once"}]}),
        )
        .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened {
            key, kind, options, ..
        } => {
            assert_eq!(kind, RequestKind::FileChange);
            assert_eq!(options.len(), 2);
            key
        }
        e => panic!("{e:?}"),
    };
    s.cmd(SessionCommand::Interrupt {
        cancel_queued: true,
    })
    .await;
    let cancel = s.f.expect("session/cancel").await;
    assert!(cancel.get("id").is_none(), "cancel is a notification");
    let ans = s.f.answer_to(id).await;
    assert_eq!(ans["result"], json!({"outcome": {"outcome": "cancelled"}}));
    assert_eq!(s.next().await, AdapterEvent::RequestWithdrawn { key });
    s.f.reply(&req, json!({"stopReason": "cancelled"})).await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted
        }
    );
}

/// R3 §5 #17 / T3 #26852: a permission request outside any turn (during set_model or load) is
/// routed by sessionId and answered normally.
#[tokio::test]
async fn permission_requests_outside_turns_are_accepted() {
    let mut s = started(Opts::default()).await;
    let id =
        s.f.ask(
            "session/request_permission",
            json!({
            "toolCall": {"toolCallId": "m", "title": "Switch model", "kind": "switch_mode"},
            "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_always"},
                {"optionId": "no", "name": "No", "kind": "reject_always"}]}),
        )
        .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened { key, options, .. } => {
            assert_eq!(options[0].decision, ApprovalDecision::AcceptForSession);
            key
        }
        e => panic!("{e:?}"),
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Accept,
            feedback: None,
        },
    })
    .await;
    // Accept falls back to allow_always when there is no allow_once.
    assert_eq!(
        s.f.answer_to(id).await["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "yes"}})
    );
}

/// R3 §5 #17 / T3 #34267: steer is cancel + re-prompt.
#[tokio::test]
async fn steer_is_cancel_then_reprompt() {
    let mut s = started(Opts::default()).await;
    let req = s.prompt("count", RuntimeMode::ApprovalRequired).await;
    s.cmd(SessionCommand::Steer(turn(
        "stop and say hi",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    s.f.expect("session/cancel").await;
    s.f.reply(&req, json!({"stopReason": "cancelled"})).await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted
        }
    );
    let next = s.f.expect("session/prompt").await;
    assert_eq!(
        next["params"]["prompt"][0]["text"],
        json!("stop and say hi")
    );
}

#[tokio::test]
async fn an_agent_that_ignores_cancel_is_killed() {
    let mut s = started(Opts::default()).await;
    s.prompt("go", RuntimeMode::ApprovalRequired).await;
    s.cmd(SessionCommand::Interrupt {
        cancel_queued: false,
    })
    .await;
    s.f.expect("session/cancel").await;
    match s.next().await {
        AdapterEvent::Error { message, .. } => assert!(message.contains("cancel timeout")),
        e => panic!("{e:?}"),
    }
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted
        }
    );
    assert!(s.f.ctl.signals.lock().contains(&Signal::Kill));
}

#[tokio::test]
async fn queued_turns_and_decline_feedback_follow_in_order() {
    let mut s = started(Opts::default()).await;
    let req = s.prompt("one", RuntimeMode::ApprovalRequired).await;
    s.cmd(SessionCommand::SendTurn(turn(
        "two",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    let id =
        s.f.ask(
            "session/request_permission",
            json!({
            "toolCall": {"toolCallId": "c", "title": "rm -rf build", "kind": "execute",
                "rawInput": {"command": "rm -rf build"}},
            "options": [{"optionId": "ok", "name": "Run", "kind": "allow_once"},
                {"optionId": "no", "name": "Skip", "kind": "reject_once"}]}),
        )
        .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened {
            key, kind, detail, ..
        } => {
            assert_eq!(kind, RequestKind::Command);
            assert_eq!(detail.as_deref(), Some("rm -rf build"));
            key
        }
        e => panic!("{e:?}"),
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Decline,
            feedback: Some("keep the build dir".into()),
        },
    })
    .await;
    assert_eq!(
        s.f.answer_to(id).await["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "no"}})
    );
    s.f.reply(&req, json!({"stopReason": "end_turn"})).await;
    assert!(matches!(s.next().await, AdapterEvent::TurnCompleted { .. }));
    let fb = s.f.expect("session/prompt").await;
    assert!(
        fb["params"]["prompt"][0]["text"]
            .as_str()
            .unwrap()
            .contains("keep the build dir")
    );
    s.f.reply(&fb, json!({"stopReason": "end_turn"})).await;
    s.next().await; // TurnStarted
    assert!(matches!(s.next().await, AdapterEvent::TurnCompleted { .. }));
    let two = s.f.expect("session/prompt").await;
    assert_eq!(two["params"]["prompt"][0]["text"], json!("two"));
}

#[tokio::test]
async fn full_access_auto_approves_and_kiro_options_are_honest() {
    let mut s = started(Opts {
        mode: RuntimeMode::FullAccess,
        ..Opts::default()
    })
    .await;
    s.prompt("go", RuntimeMode::FullAccess).await;
    let id =
        s.f.ask(
            "session/request_permission",
            json!({
            "toolCall": {"toolCallId": "c", "title": "make", "kind": "execute"},
            "options": [{"optionId": "always", "name": "Always", "kind": "allow_always"},
                {"optionId": "once", "name": "Once", "kind": "allow_once"}]}),
        )
        .await;
    assert_eq!(
        s.f.answer_to(id).await["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "once"}})
    );
    // Kiro: allow_always is a persistent workspace rule, so it is never "for this session".
    let q = super::quirks::lookup("kiro");
    let opts: Vec<super::types::PermissionOption> = serde_json::from_value(json!([
        {"optionId": "a", "name": "Always", "kind": "allow_always"},
        {"optionId": "o", "name": "Once", "kind": "allow_once"}]))
    .unwrap();
    let shown = session::approval_options(q, &opts);
    assert_eq!(shown[0].decision, ApprovalDecision::AcceptAlways);
    assert!(shown[0].warning.is_some());
    assert_eq!(
        session::choose_option(q, &opts, ApprovalDecision::AcceptForSession).as_deref(),
        Some("o")
    );
}

#[tokio::test]
async fn quota_and_refusal_outcomes() {
    let mut s = started(Opts::default()).await;
    let req = s.prompt("go", RuntimeMode::ApprovalRequired).await;
    s.f.reply_err(
        &req,
        -32603,
        "You've hit your usage limit. Try again later.",
    )
    .await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::UsageLimit { reset_ms: None }
        }
    );
    let req = s.prompt("go", RuntimeMode::ApprovalRequired).await;
    s.f.reply(&req, json!({"stopReason": "refusal"})).await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { .. }
        }
    ));
}

#[tokio::test]
async fn agent_exit_fails_the_turn_and_ends_the_session() {
    let mut s = started(Opts::default()).await;
    s.prompt("go", RuntimeMode::ApprovalRequired).await;
    s.f.update(
        json!({"sessionUpdate": "tool_call", "toolCallId": "t", "title": "x", "kind": "execute"}),
    )
    .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::ItemStarted {
            kind: ItemKind::Command,
            ..
        }
    ));
    let _ = s.f.exit.send(Some(ExitInfo {
        code: Some(2),
        signal: None,
    }));
    drop(std::mem::replace(&mut s.f.out, tokio::io::duplex(8).0));
    match s.next().await {
        AdapterEvent::ItemCompleted { status, .. } => assert_eq!(status, ItemStatus::Failed),
        e => panic!("{e:?}"),
    }
    match s.next().await {
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message },
        } => assert!(message.contains("exit code 2")),
        e => panic!("{e:?}"),
    }
    assert_eq!(
        s.next().await,
        AdapterEvent::Exited {
            code: Some(2),
            signal: None
        }
    );
}

// ---- fs and terminals --------------------------------------------------------------------------

#[tokio::test]
async fn fs_reads_are_confined_to_the_worktree() {
    let mut s = started(Opts::default()).await;
    let root = s.root();
    std::fs::write(root.join("a.txt"), "1\n2\n3\n").unwrap();
    let id =
        s.f.ask(
            "fs/read_text_file",
            json!({"path": root.join("a.txt"), "line": 2, "limit": 1}),
        )
        .await;
    assert_eq!(s.f.answer_to(id).await["result"], json!({"content": "2\n"}));
    let id =
        s.f.ask("fs/read_text_file", json!({"path": "/etc/hostname"}))
            .await;
    let a = s.f.answer_to(id).await;
    assert!(
        a["error"]["message"].as_str().unwrap().contains("outside"),
        "{a}"
    );
    let id =
        s.f.ask(
            "fs/read_text_file",
            json!({"path": root.join("a.txt"), "sessionId": "other"}),
        )
        .await;
    assert!(
        s.f.answer_to(id).await["error"].is_object(),
        "foreign session"
    );
}

#[tokio::test]
async fn fs_writes_follow_the_turn_cap() {
    let mut s = started(Opts::default()).await;
    let root = s.root();
    s.prompt("edit", RuntimeMode::ApprovalRequired).await;
    // Approval-required: tandem asks before writing.
    let id =
        s.f.ask(
            "fs/write_text_file",
            json!({"path": root.join("new.txt"), "content": "hi"}),
        )
        .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened { key, kind, .. } => {
            assert_eq!(kind, RequestKind::FileChange);
            key
        }
        e => panic!("{e:?}"),
    };
    assert!(!root.join("new.txt").exists());
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Accept,
            feedback: None,
        },
    })
    .await;
    assert_eq!(s.f.answer_to(id).await["result"], json!({}));
    assert_eq!(std::fs::read_to_string(root.join("new.txt")).unwrap(), "hi");

    // A granted edit permission for a path covers the write that follows.
    let pid =
        s.f.ask(
            "session/request_permission",
            json!({
            "toolCall": {"toolCallId": "e", "title": "Edit b", "kind": "edit",
                "locations": [{"path": root.join("b.txt")}]},
            "options": [{"optionId": "ok", "name": "OK", "kind": "allow_once"}]}),
        )
        .await;
    let AdapterEvent::RequestOpened { key, .. } = s.next().await else {
        panic!()
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Accept,
            feedback: None,
        },
    })
    .await;
    s.f.answer_to(pid).await;
    let id =
        s.f.ask(
            "fs/write_text_file",
            json!({"path": root.join("b.txt"), "content": "b"}),
        )
        .await;
    assert_eq!(s.f.answer_to(id).await["result"], json!({}));
    // Outside the worktree: refused at once, never asked.
    let id =
        s.f.ask(
            "fs/write_text_file",
            json!({"path": "/tmp/tandem-escape.txt", "content": "x"}),
        )
        .await;
    assert!(s.f.answer_to(id).await["error"].is_object());
    assert!(!std::path::Path::new("/tmp/tandem-escape.txt").exists());
}

#[tokio::test]
async fn auto_accept_edits_writes_without_asking() {
    let mut s = started(Opts {
        mode: RuntimeMode::AutoAcceptEdits,
        ..Opts::default()
    })
    .await;
    let root = s.root();
    s.prompt("edit", RuntimeMode::AutoAcceptEdits).await;
    let id =
        s.f.ask(
            "fs/write_text_file",
            json!({"path": root.join("c.txt"), "content": "c"}),
        )
        .await;
    assert_eq!(s.f.answer_to(id).await["result"], json!({}));
    s.no_event(50).await;
}

#[tokio::test]
async fn terminals_run_on_the_pty_service() {
    let mut s = started(Opts {
        mode: RuntimeMode::FullAccess,
        ..Opts::default()
    })
    .await;
    s.prompt("run", RuntimeMode::FullAccess).await;
    let id =
        s.f.ask(
            "terminal/create",
            json!({"command": "/bin/sh", "args": ["-c", "pwd; echo $X"],
            "env": [{"name": "X", "value": "42"}], "outputByteLimit": 1000}),
        )
        .await;
    let tid = s.f.answer_to(id).await["result"]["terminalId"]
        .as_str()
        .unwrap()
        .to_owned();
    let id =
        s.f.ask("terminal/wait_for_exit", json!({"terminalId": tid}))
            .await;
    assert_eq!(s.f.answer_to(id).await["result"]["exitCode"], json!(0));
    let id = s.f.ask("terminal/output", json!({"terminalId": tid})).await;
    let out = s.f.answer_to(id).await;
    let text = out["result"]["output"].as_str().unwrap().to_owned();
    assert!(text.contains(&s.root().display().to_string()), "{text}");
    assert!(text.contains("42"));
    let id =
        s.f.ask("terminal/release", json!({"terminalId": tid}))
            .await;
    assert_eq!(s.f.answer_to(id).await["result"], json!({}));
    // A cwd outside the worktree is refused.
    let id =
        s.f.ask(
            "terminal/create",
            json!({"command": "/bin/true", "cwd": "/"}),
        )
        .await;
    assert!(s.f.answer_to(id).await["error"].is_object());
}

#[tokio::test]
async fn terminals_ask_under_approval_required() {
    let mut s = started(Opts::default()).await;
    s.prompt("run", RuntimeMode::ApprovalRequired).await;
    let id =
        s.f.ask(
            "terminal/create",
            json!({"command": "/bin/echo", "args": ["hi"]}),
        )
        .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened {
            key, kind, detail, ..
        } => {
            assert_eq!(kind, RequestKind::Command);
            assert_eq!(detail.as_deref(), Some("/bin/echo hi"));
            key
        }
        e => panic!("{e:?}"),
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Decline,
            feedback: None,
        },
    })
    .await;
    assert!(
        s.f.answer_to(id).await["error"]["message"]
            .as_str()
            .unwrap()
            .contains("declined")
    );
}

#[tokio::test]
async fn set_model_and_mode() {
    let mut s = started(Opts {
        new: json!({"sessionId": "s1",
            "configOptions": [{"id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": "fast", "options": [{"value": "fast", "name": "Fast"}, {"value": "smart", "name": "Smart"}]}]}),
        ..Opts::default()
    })
    .await;
    s.cmd(SessionCommand::SetModel {
        model: "smart".into(),
        effort: None,
    })
    .await;
    let set = s.f.expect("session/set_config_option").await;
    assert_eq!(
        set["params"],
        json!({"sessionId": "s1", "configId": "model", "value": "smart"})
    );
    s.f.reply(&set, json!({})).await;
    assert_eq!(
        s.next().await,
        AdapterEvent::ModelChanged {
            model: "smart".into()
        }
    );
    s.cmd(SessionCommand::SetMode {
        mode: RuntimeMode::Auto,
        interaction: InteractionMode::Default,
    })
    .await;
    assert_eq!(
        s.next().await,
        AdapterEvent::ModeChanged {
            mode: RuntimeMode::Auto
        }
    );
    // Close (v1): the process is stopped and Exited follows.
    s.cmd(SessionCommand::Close).await;
    let _ = s.f.exit.send(Some(ExitInfo {
        code: Some(0),
        signal: None,
    }));
    assert!(matches!(s.next().await, AdapterEvent::Exited { .. }));
    let _ = NativeKey("unused".into());
}

/// Two steers in a row: neither message is lost; both run, in order, after the cancel settles.
#[tokio::test]
async fn back_to_back_steers_both_run_in_order() {
    let mut s = started(Opts::default()).await;
    let req = s.prompt("count", RuntimeMode::ApprovalRequired).await;
    for text in ["first steer", "second steer"] {
        s.cmd(SessionCommand::Steer(turn(
            text,
            RuntimeMode::ApprovalRequired,
        )))
        .await;
    }
    s.f.expect("session/cancel").await;
    s.f.reply(&req, json!({"stopReason": "cancelled"})).await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted
        }
    );
    let first = s.f.expect("session/prompt").await;
    assert_eq!(first["params"]["prompt"][0]["text"], json!("first steer"));
    assert!(matches!(s.next().await, AdapterEvent::TurnStarted { .. }));
    s.f.reply(&first, json!({"stopReason": "end_turn"})).await;
    assert!(matches!(s.next().await, AdapterEvent::TurnCompleted { .. }));
    let second = s.f.expect("session/prompt").await;
    assert_eq!(second["params"]["prompt"][0]["text"], json!("second steer"));
}

/// Approving an `execute` permission covers that one command, once; any other
/// terminal/create still asks.
#[tokio::test]
async fn an_execute_grant_covers_only_the_approved_command_once() {
    let mut s = started(Opts::default()).await;
    s.prompt("run", RuntimeMode::ApprovalRequired).await;
    let id =
        s.f.ask(
            "session/request_permission",
            json!({
            "toolCall": {"toolCallId": "t1", "title": "ls", "kind": "execute",
                "rawInput": {"command": "ls -la"}},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"}]}),
        )
        .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened { key, detail, .. } => {
            assert_eq!(detail.as_deref(), Some("ls -la"));
            key
        }
        e => panic!("{e:?}"),
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Accept,
            feedback: None,
        },
    })
    .await;
    assert_eq!(
        s.f.answer_to(id).await["result"]["outcome"]["optionId"],
        json!("allow")
    );
    // A different command is not covered by the grant.
    let id =
        s.f.ask(
            "terminal/create",
            json!({"command": "/bin/sh", "args": ["-c", "rm -rf ~"]}),
        )
        .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened { key, detail, .. } => {
            assert_eq!(detail.as_deref(), Some("/bin/sh -c rm -rf ~"));
            key
        }
        e => panic!("{e:?}"),
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Decline,
            feedback: None,
        },
    })
    .await;
    assert!(s.f.answer_to(id).await["error"].is_object());
    // The approved command runs without a second prompt (as `sh -c`)...
    let id =
        s.f.ask(
            "terminal/create",
            json!({"command": "/bin/sh", "args": ["-c", "ls -la"]}),
        )
        .await;
    assert!(s.f.answer_to(id).await["result"]["terminalId"].is_string());
    // ...but only once.
    let _id =
        s.f.ask(
            "terminal/create",
            json!({"command": "/bin/sh", "args": ["-c", "ls -la"]}),
        )
        .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::RequestOpened {
            kind: RequestKind::Command,
            ..
        }
    ));
}

/// Auto-accepted edits stay inside the worktree: an edit outside it, or one that names no
/// file, asks the user even under AutoAcceptEdits.
#[tokio::test]
async fn auto_accept_edits_never_reach_outside_the_worktree() {
    let mut s = started(Opts {
        mode: RuntimeMode::AutoAcceptEdits,
        ..Opts::default()
    })
    .await;
    let root = s.root();
    s.prompt("edit", RuntimeMode::AutoAcceptEdits).await;
    let opts = json!([{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
        {"optionId": "reject", "name": "Reject", "kind": "reject_once"}]);
    // Inside: approved without asking.
    let id =
        s.f.ask(
            "session/request_permission",
            json!({"toolCall": {"toolCallId": "e1", "kind": "edit",
                "locations": [{"path": root.join("src/a.rs")}]}, "options": opts}),
        )
        .await;
    assert_eq!(
        s.f.answer_to(id).await["result"]["outcome"]["optionId"],
        json!("allow")
    );
    s.no_event(50).await;
    // Outside (a dotfile in $HOME), no locations, and a read of a key outside: all ask.
    let outside = s.work.path().parent().unwrap().join(".bashrc");
    for tool in [
        json!({"toolCallId": "e2", "kind": "edit", "locations": [{"path": outside}]}),
        json!({"toolCallId": "e3", "kind": "edit"}),
        json!({"toolCallId": "r1", "kind": "read", "locations": [{"path": "/etc/hostname"}]}),
        json!({"toolCallId": "e4", "kind": "edit",
            "locations": [{"path": root.join("ok.rs")}, {"path": "/etc/passwd"}]}),
    ] {
        let _id =
            s.f.ask(
                "session/request_permission",
                json!({"toolCall": tool, "options": opts}),
            )
            .await;
        match s.next().await {
            AdapterEvent::RequestOpened { .. } => {}
            e => panic!("{tool}: {e:?}"),
        }
    }
}

fn spec_in(work: &tempfile::TempDir) -> SessionSpec {
    SessionSpec {
        thread_id: ThreadId::from_parts(5, [0; 10]),
        account: AccountEnv {
            account_id: tandem_proto::AccountId::from_parts(0, [0; 10]),
            home: AccountHome::Default,
            env: vec![],
        },
        cwd: work.path().to_path_buf(),
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        mcp: vec![],
        sandbox: SandboxProfile::default(),
        resume: None,
        fork_at: None,
    }
}

/// A normal start records what a re-attach needs: the `initialize` result, the session id
/// and the stdout offset.
#[tokio::test]
async fn persisted_state_tracks_initialize_session_and_offset() {
    let work = tempfile::tempdir().unwrap();
    let (io, mut f) = fake();
    let (mut h, end) = SessionHandle::pair(super::acp_caps());
    let persist: session::PersistedState = Arc::default();
    let init = session::SessionInit {
        thread: ThreadId::from_parts(5, [0; 10]),
        agent: "x".into(),
        cwd: work.path().into(),
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        mcp: vec![],
        resume: None,
        pty: Arc::new(PtyManager::default()),
        terminal_env: vec![],
        terminal_sandbox: None,
        caps: super::acp_caps(),
        persist: Some(persist.clone()),
        reattach: None,
    };
    tokio::spawn(session::run(io, end, init, sopts()));
    let req = f.expect("initialize").await;
    let init_result = json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}});
    f.reply(&req, init_result.clone()).await;
    let new = f.expect("session/new").await;
    f.reply(&new, json!({"sessionId": "s1"})).await;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), h.next_event())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, AdapterEvent::SessionStarted { .. }) {
            break;
        }
    }
    f.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": "x"}))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let p = persist.lock().clone();
    assert_eq!(p.session_id.as_deref(), Some("s1"));
    assert_eq!(p.initialize, Some(init_result));
    assert!(p.offset > 0, "offset follows the dispatched lines");
}

/// SPEC §4.4: re-attaching to a shim-run agent repeats neither `initialize` nor `session/new`,
/// cancels whatever turn the old daemon left running, and numbers new requests far above
/// the old conn's ids.
#[tokio::test]
async fn reattach_skips_the_handshake_and_cancels_the_old_turn() {
    let work = tempfile::tempdir().unwrap();
    let (io, f) = fake();
    let harness = AcpHarness::new(AcpConfig::new(
        AgentSpec {
            id: "example".into(),
            command: "fake".into(),
            args: vec![],
            env: vec![],
        },
        Arc::new(PtyManager::default()),
    ));
    let h = harness
        .reattach_io(
            spec_in(&work),
            io,
            session::Reattach {
                session_id: "s1".into(),
                initialize: json!({"protocolVersion": 1,
                    "agentCapabilities": {"promptCapabilities": {"image": true}}}),
            },
        )
        .unwrap();
    let mut s = S { h, f, work };
    let cancel = s.f.expect("session/cancel").await;
    assert_eq!(cancel["params"]["sessionId"], json!("s1"));
    assert!(cancel.get("id").is_none());
    match s.next().await {
        AdapterEvent::SessionStarted {
            native_session_id,
            caps,
            ..
        } => {
            assert_eq!(native_session_id, "s1");
            assert!(caps.images, "caps come from the persisted initialize");
        }
        e => panic!("{e:?}"),
    }
    let req = s.prompt("again", RuntimeMode::ApprovalRequired).await;
    assert!(req["id"].as_i64().unwrap() >= session::REATTACH_FIRST_ID);
    assert_eq!(req["params"]["sessionId"], json!("s1"));
}

// ---- M5 turn caps -------------------------------------------------------------------------

impl S {
    async fn prompt_capped(&mut self, mode: RuntimeMode, cap: tandem_proto::TurnCap) {
        let mut t = turn("capped", mode);
        t.turn_cap = Some(cap);
        self.cmd(SessionCommand::SendTurn(t)).await;
        let _ = self.f.expect("session/prompt").await;
        assert_eq!(
            self.next().await,
            AdapterEvent::TurnStarted {
                native_turn_id: None
            }
        );
    }
}

/// A capped turn on a full-access session: terminals, writes and permission requests are
/// decided by the cap's axes, not by the mode.
#[tokio::test]
async fn capped_acp_turns_follow_each_axis() {
    use tandem_proto::{CapLevel, TurnCap};
    let mut s = started(Opts {
        mode: RuntimeMode::FullAccess,
        ..Opts::default()
    })
    .await;
    let root = s.root();
    let cap = TurnCap {
        mode: RuntimeMode::FullAccess,
        exec: CapLevel::Deny,
        network: CapLevel::Ask,
        writes_outside_worktree: CapLevel::Deny,
    };
    s.prompt_capped(RuntimeMode::FullAccess, cap).await;
    // exec deny: terminal/create refused, nothing runs.
    let id =
        s.f.ask(
            "terminal/create",
            json!({"command": "/bin/sh", "args": ["-c", "touch pwned"]}),
        )
        .await;
    assert!(s.f.answer_to(id).await["error"].is_object());
    assert!(!root.join("pwned").exists());
    // Edits inside the worktree: written at once.
    let id =
        s.f.ask(
            "fs/write_text_file",
            json!({"path": root.join("ok.txt"), "content": "ok"}),
        )
        .await;
    assert_eq!(s.f.answer_to(id).await["result"], json!({}));
    // Harness config inside the worktree counts as outside: denied.
    std::fs::create_dir_all(root.join(".claude")).unwrap();
    let id =
        s.f.ask(
            "fs/write_text_file",
            json!({"path": root.join(".claude/settings.local.json"), "content": "{}"}),
        )
        .await;
    assert!(s.f.answer_to(id).await["error"].is_object());
    assert!(!root.join(".claude/settings.local.json").exists());
    // request_permission: an execute tool is declined, a fetch is asked.
    let opts = json!([
        {"optionId": "ok", "name": "OK", "kind": "allow_once"},
        {"optionId": "no", "name": "No", "kind": "reject_once"}
    ]);
    let id =
        s.f.ask(
            "session/request_permission",
            json!({"toolCall": {"toolCallId": "x", "title": "rm", "kind": "execute",
                "rawInput": {"command": "rm -rf /"}}, "options": opts}),
        )
        .await;
    assert_eq!(
        s.f.answer_to(id).await["result"]["outcome"]["optionId"],
        json!("no")
    );
    s.f.ask(
        "session/request_permission",
        json!({"toolCall": {"toolCallId": "f", "title": "fetch", "kind": "fetch"},
            "options": opts}),
    )
    .await;
    assert!(matches!(s.next().await, AdapterEvent::RequestOpened { .. }));
}

/// The default non-owner cap asks for commands even at full access.
#[tokio::test]
async fn capped_acp_terminals_ask_under_the_default_cap() {
    let mut s = started(Opts {
        mode: RuntimeMode::FullAccess,
        ..Opts::default()
    })
    .await;
    s.prompt_capped(
        RuntimeMode::FullAccess,
        tandem_proto::TurnCap::NON_OWNER_DEFAULT,
    )
    .await;
    s.f.ask(
        "terminal/create",
        json!({"command": "/bin/echo", "args": ["hi"]}),
    )
    .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::RequestOpened {
            kind: RequestKind::Command,
            ..
        }
    ));
}

#[test]
fn a_prompt_past_its_day_names_the_unanswered_request() {
    assert_eq!(
        session::prompt_timeout_message("Gemini", Some("Run command")),
        "No one answered \"Run command\" within 24 hours, so the turn stopped. Send a message to continue."
    );
    assert_eq!(
        session::prompt_timeout_message("Gemini", None),
        "Gemini did not finish the turn within 24 hours, so it was stopped. Send a message to continue."
    );
}

#[test]
fn resolve_model_maps_labels_and_short_names_to_ids() {
    let models = vec![
        session::model_info("gemini-4-neon", Some("Gemini Neon")),
        session::model_info("gemini-4-carbon", Some("Gemini Carbon")),
        session::model_info("gemini-pro-orchestrator-neon", Some("Orchestrator (Neon)")),
    ];
    let r = |w| session::resolve_model(&models, w);
    assert_eq!(r("gemini-4-neon"), "gemini-4-neon");
    assert_eq!(r("Gemini Neon"), "gemini-4-neon");
    assert_eq!(r("gemini neon"), "gemini-4-neon");
    assert_eq!(r("carbon"), "gemini-4-carbon");
    // "neon" names two models: left for the agent to reject.
    assert_eq!(r("neon"), "neon");
    assert_eq!(session::resolve_model(&[], "Gemini Neon"), "Gemini Neon");
}
