//! One ACP agent process per session (R3 §3, SPEC §5).
//!
//! The reader never blocks: notifications and agent→client requests go to an [`Inbox`], and the
//! session task answers requests through oneshots, so a pending permission never stalls
//! `session/update`s (R3 §4.1). Replies to our own requests come back tagged through the same
//! inbox.
//!
//! Protocol generations: v1 is the default; `initialize` is shape-sniffed and an answer with an
//! `info` object is treated as v2 whatever `protocolVersion` says (R3 §3.1, T3
//! `packages/effect-acp/src/client.ts:1104-1125`). In v2 a `session/prompt` reply only
//! acknowledges the message; the turn ends with `state_update {state:"idle"}`.
//!
//! R3 §5 #17: pending permissions are answered `cancelled` on cancel; permission requests are
//! routed by `sessionId`, so they are accepted outside turns; steer is cancel + re-prompt;
//! HTTP MCP servers are dropped unless the agent advertises `mcpCapabilities.http`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::types as acp;
use futures::future::BoxFuture;
use jsonl_rpc::rpc::{NotificationSink, RequestHandler};
use jsonl_rpc::{ChildIo, ErrorObject, ExitInfo, Id, RpcConn, RpcError, RpcOptions};
use serde_json::{Value, json};
use tandem_proto::{
    ApprovalDecision, ApprovalOption, CommandInfo, Effort, FullAccessOverride, InteractionMode,
    ItemKind, ItemMeta, ItemStatus, ModelInfo, NoticeLevel, RequestAnswer, RequestKind,
    RuntimeMode, ThreadId, TokenUsage,
};
use tokio::sync::{mpsc, oneshot};

use super::fs::Confined;
use super::quirks::{self, Quirks};
use super::terminal::CreateSpec;
use crate::harness::codex::inbox::{Inbound, Inbox};
use crate::harness::{
    AdapterEvent, Caps, McpEndpoint, NativeKey, SessionCommand, SessionEnd, TurnOutcome, TurnSpec,
};
use crate::pty::PtyService;
use crate::pty::acp::{AcpError, AcpTerminals};

#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub init_timeout: Duration,
    pub request_timeout: Duration,
    /// How long a cancelled prompt may take to finish before the agent is killed (T3
    /// `AcpSessionRuntime.ts:2622-2680`).
    pub cancel_timeout: Duration,
    /// How long `SessionStarted` waits for the agent's first `available_commands_update`.
    pub commands_wait: Duration,
    pub grace: jsonl_rpc::Grace,
    pub client_name: String,
    pub client_version: String,
    /// The `tandemd` binary that serves `mcp-bridge`: gateway servers reach agents without
    /// HTTP MCP as stdio servers through it. `None` skips those servers (tests, replay).
    pub mcp_bridge: Option<PathBuf>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            init_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(120),
            cancel_timeout: Duration::from_secs(10),
            commands_wait: Duration::from_millis(300),
            grace: jsonl_rpc::Grace::default(),
            client_name: "tandem".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            mcp_bridge: None,
        }
    }
}

/// What a harness persists to re-attach to an agent that runs under `tandem-shim` (SPEC §4.4):
/// the agent's session id and `initialize` result, and the stdout offset to resume from.
#[derive(Debug, Default, Clone)]
pub struct Persisted {
    pub session_id: Option<String>,
    pub initialize: Option<Value>,
    pub offset: u64,
}

pub type PersistedState = Arc<parking_lot::Mutex<Persisted>>;

/// Re-attach to an agent an earlier daemon initialized and opened a session on.
#[derive(Debug, Clone)]
pub struct Reattach {
    pub session_id: String,
    /// The agent's original `initialize` result (dialect and capabilities).
    pub initialize: Value,
}

/// Request ids of a re-attached conn start here, far above anything the earlier conn sent.
pub const REATTACH_FIRST_ID: i64 = 1 << 40;

#[derive(Clone)]
pub struct SessionInit {
    pub thread: ThreadId,
    /// Configured agent id (quirk lookup, `HarnessRef.agent`).
    pub agent: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    /// Reasoning effort, sent as the agent's `thought_level` config option when it has one.
    pub effort: Option<Effort>,
    pub mode: RuntimeMode,
    pub interaction: InteractionMode,
    pub mcp: Vec<McpEndpoint>,
    pub resume: Option<String>,
    pub pty: Arc<dyn PtyService>,
    /// Environment for `terminal/create` commands (allowlisted, the agent's own).
    pub terminal_env: Vec<(String, String)>,
    /// The agent's OS sandbox, applied to its `terminal/create` commands too (SPEC §10.6);
    /// `None` when the agent itself runs unsandboxed.
    pub terminal_sandbox: Option<Arc<crate::sandbox::TerminalSandbox>>,
    pub caps: Caps,
    /// Kept up to date for re-attach (shim launcher only).
    pub persist: Option<PersistedState>,
    pub reattach: Option<Reattach>,
}

impl std::fmt::Debug for SessionInit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionInit")
            .field("thread", &self.thread)
            .field("agent", &self.agent)
            .field("cwd", &self.cwd)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

/// The ACP generation the agent answered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    V1,
    V2,
}

/// `initialize` params. v1 by default; `offer_v2` also carries the v2 field names so a v1
/// agent still understands it.
pub fn initialize_params(q: &Quirks, name: &str, version: &str) -> Value {
    let caps = json!({
        "fs": {"readTextFile": true, "writeTextFile": true},
        "terminal": true,
    });
    let info = json!({"name": name, "version": version});
    if q.offer_v2 {
        json!({"protocolVersion": 2, "info": info, "capabilities": {},
            "clientInfo": info, "clientCapabilities": caps})
    } else {
        json!({"protocolVersion": 1, "clientInfo": info, "clientCapabilities": caps})
    }
}

/// v2 is detected by shape: an `info` object in the answer (R3 §3.1).
pub fn dialect_of(init: &Value) -> Dialect {
    if init.get("info").is_some_and(Value::is_object) {
        Dialect::V2
    } else {
        Dialect::V1
    }
}

/// What the agent said it can do.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentCaps {
    pub name: Option<String>,
    pub load_session: bool,
    pub resume_session: bool,
    pub close_session: bool,
    pub mcp_http: bool,
    pub images: bool,
    pub needs_auth: bool,
}

pub fn agent_caps(d: Dialect, init: &Value) -> AgentCaps {
    match d {
        Dialect::V1 => {
            let r: Option<acp::InitializeResponse> = serde_json::from_value(init.clone()).ok();
            let c = r.as_ref().map(|r| &r.agent_capabilities);
            AgentCaps {
                name: r
                    .as_ref()
                    .and_then(|r| r.agent_info.as_ref().map(|i| i.name.clone())),
                load_session: c.is_some_and(|c| c.load_session),
                resume_session: false,
                close_session: false,
                mcp_http: c.is_some_and(|c| c.mcp_capabilities.http),
                images: c.is_some_and(|c| c.prompt_capabilities.image),
                needs_auth: r.is_some_and(|r| !r.auth_methods.is_empty()),
            }
        }
        Dialect::V2 => {
            let c = &init["capabilities"];
            let has = |v: &Value| !v.is_null() && v != &Value::Bool(false);
            AgentCaps {
                name: init["info"]["name"].as_str().map(str::to_owned),
                load_session: false,
                resume_session: has(&c["session"]["resume"]),
                close_session: has(&c["session"]["close"]),
                mcp_http: c["mcp"]["http"].as_bool().unwrap_or(false),
                images: c["prompt"]["image"].as_bool().unwrap_or(false),
                needs_auth: init["authMethods"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty()),
            }
        }
    }
}

/// `session/new.mcpServers`: http entries (with the gateway bearer) only when the agent
/// advertised HTTP MCP; others are reported as skipped (R3 §3.3, §5 #17).
///
/// An agent without HTTP MCP gets each server as a stdio server instead (stdio is every ACP
/// agent's baseline): `<bridge> mcp-bridge --url <url>`, the bearer in its `TANDEM_MCP_TOKEN`
/// (never argv). Without a bridge binary those servers are skipped.
pub fn mcp_servers(
    endpoints: &[McpEndpoint],
    http: bool,
    bridge: Option<&Path>,
) -> Result<(Vec<Value>, Vec<String>), std::io::Error> {
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for e in endpoints {
        if !http && bridge.is_none() {
            skipped.push(e.name.clone());
            continue;
        }
        let token = std::fs::read_to_string(&e.token_file)?;
        let token = token.trim();
        match bridge.filter(|_| !http) {
            Some(bin) => out.push(json!({"name": e.name, "command": bin,
                "args": ["mcp-bridge", "--url", e.url],
                "env": [{"name": crate::mcp::bridge::TOKEN_ENV, "value": token}]})),
            None => out.push(json!({"type": "http", "name": e.name, "url": e.url,
                "headers": [{"name": "Authorization", "value": format!("Bearer {token}")}]})),
        }
    }
    Ok((out, skipped))
}

fn kind_of(tool_kind: &str) -> ItemKind {
    match tool_kind {
        "execute" => ItemKind::Command,
        "edit" | "delete" | "move" => ItemKind::FileChange,
        "fetch" => ItemKind::WebSearch,
        "think" => ItemKind::Reasoning,
        _ => ItemKind::ToolCall,
    }
}

/// Records agy's `call_mcp_tool` wrapper as the MCP call it makes. agy sends these with kind
/// `execute`, title "MCP Tool <tool>" and `rawInput` `{ServerName, ToolName, Arguments}`, which
/// would otherwise read as a shell command. `None` for every other tool call.
fn wrapped_mcp_call(u: &Value) -> Option<ItemMeta> {
    if u["name"].as_str() != Some("call_mcp_tool") {
        return None;
    }
    let input = &u["rawInput"];
    Some(ItemMeta {
        mcp_server: Some(input["ServerName"].as_str()?.to_owned()),
        tool_name: Some(input["ToolName"].as_str()?.to_owned()),
        input: input.get("Arguments").filter(|v| !v.is_null()).cloned(),
        ..ItemMeta::default()
    })
}

fn request_kind_of(tool_kind: &str) -> RequestKind {
    match tool_kind {
        "execute" => RequestKind::Command,
        "edit" | "delete" | "move" => RequestKind::FileChange,
        "read" | "search" => RequestKind::FileRead,
        _ => RequestKind::Permission,
    }
}

/// Whether a mode lets tandem approve a tool call of `tool_kind` without asking.
/// `inside` says whether every location of the call is inside the worktree (`None` when the
/// call names no locations). Like Claude's acceptEdits and Codex's workspace-write sandbox,
/// automatic approval below full access never reaches outside the worktree, and an edit that
/// names no file is not auto-approved.
pub fn auto_approves(mode: RuntimeMode, tool_kind: &str, inside: Option<bool>) -> bool {
    match mode {
        RuntimeMode::FullAccess => true,
        RuntimeMode::Auto | RuntimeMode::AutoAcceptEdits => match tool_kind {
            "think" => true,
            "read" | "search" => inside != Some(false),
            "edit" => inside == Some(true),
            _ => false,
        },
        RuntimeMode::ApprovalRequired => false,
    }
}

/// A permission's command line, from `rawInput.command` (a string or an argv array).
fn command_line(raw_input: &Value) -> Option<String> {
    match raw_input.get("command")? {
        Value::String(s) => Some(s.trim().to_owned()),
        Value::Array(argv) => {
            let parts: Option<Vec<&str>> = argv.iter().map(Value::as_str).collect();
            Some(parts?.join(" "))
        }
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

/// Whether `terminal/create` of `command` + `args` runs the approved command line `approved`,
/// directly or as `sh -c <line>`.
fn runs_command(approved: &str, command: &str, args: &[String]) -> bool {
    let line = std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    if line == approved {
        return true;
    }
    let shell = Path::new(command)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| matches!(n, "sh" | "bash" | "zsh" | "dash"));
    shell
        && args.len() == 2
        && matches!(args[0].as_str(), "-c" | "-lc")
        && args[1].trim() == approved
}

/// Approval options for a permission request's ACP options.
pub fn approval_options(q: &Quirks, options: &[acp::PermissionOption]) -> Vec<ApprovalOption> {
    use acp::PermissionOptionKind as K;
    let mut out: Vec<ApprovalOption> = Vec::new();
    let mut push = |decision, label: &str, warning: Option<&str>| {
        if !out.iter().any(|o| o.decision == decision) {
            out.push(ApprovalOption {
                decision,
                label: label.into(),
                warning: warning.map(str::to_owned),
            });
        }
    };
    for o in options {
        match o.kind {
            K::AllowOnce => push(ApprovalDecision::Accept, &o.name, None),
            K::AllowAlways if q.allow_always_is_persistent => push(
                ApprovalDecision::AcceptAlways,
                &o.name,
                Some("The agent saves this as a rule for the workspace."),
            ),
            K::AllowAlways => push(ApprovalDecision::AcceptForSession, &o.name, None),
            K::RejectOnce | K::RejectAlways => push(ApprovalDecision::Decline, &o.name, None),
            _ => {}
        }
    }
    out
}

/// The option to select for a decision, with T3's fallbacks (R3 §3.4): "for this session"
/// prefers `allow_always` and falls back to `allow_once` (answering `cancelled` would stop a
/// turn the user approved). `None` means answer `cancelled`.
pub fn choose_option(
    q: &Quirks,
    options: &[acp::PermissionOption],
    decision: ApprovalDecision,
) -> Option<String> {
    use acp::PermissionOptionKind as K;
    let find = |kinds: &[K]| {
        kinds.iter().find_map(|k| {
            options
                .iter()
                .find(|o| o.kind == *k)
                .map(|o| o.option_id.clone())
        })
    };
    match decision {
        ApprovalDecision::Accept => find(&[K::AllowOnce, K::AllowAlways]),
        ApprovalDecision::AcceptForSession if q.allow_always_is_persistent => find(&[K::AllowOnce]),
        ApprovalDecision::AcceptForSession => find(&[K::AllowAlways, K::AllowOnce]),
        ApprovalDecision::AcceptAlways => find(&[K::AllowAlways, K::AllowOnce]),
        ApprovalDecision::Decline => find(&[K::RejectOnce, K::RejectAlways]),
        ApprovalDecision::Cancel => None,
    }
}

fn permission_response(option: Option<String>) -> Value {
    match option {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

/// Usage-limit classification of an agent error (R3 §3.4, T3 #38940).
pub fn is_quota_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "usage limit",
        "rate limit",
        "quota",
        "429",
        "too many requests",
        "limit reached",
        "credit balance",
    ]
    .iter()
    .any(|k| m.contains(k))
}

fn text_of(content: &Value) -> Option<String> {
    match content["type"].as_str() {
        Some("text") => content["text"].as_str().map(str::to_owned),
        _ => None,
    }
}

/// Final text of a tool call: its text content blocks and diffs, joined.
fn tool_text(content: &[Value]) -> Option<String> {
    let parts: Vec<String> = content
        .iter()
        .filter_map(|c| match c["type"].as_str() {
            Some("content") => text_of(&c["content"]),
            Some("diff") => c["path"].as_str().map(|p| format!("edited {p}")),
            _ => None,
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// The exit code agy writes at the top of a command's result ("Command exited with code 1.").
/// It reports the call itself as `completed` whatever the command returned, so without this a
/// failed command looks like a successful one. Only agy's own headers may come first: the
/// notice that a long result was cut, then how long a slow command ran ("Duration: 1m5s").
fn reported_exit_code(text: &str) -> Option<i32> {
    let mut lines = text.lines().map(str::trim_end);
    let mut line = lines.next()?;
    if line.starts_with("The tool's output was truncated ") {
        lines.next().filter(|l| l.is_empty())?;
        lines
            .next()
            .filter(|l| l.starts_with("Here is a preview ") && l.ends_with(" truncated:"))?;
        line = lines.next()?;
    }
    if line.starts_with("Duration: ") {
        line = lines.next()?;
    }
    line.strip_prefix("Command exited with code ")?
        .strip_suffix('.')?
        .parse()
        .ok()
}

// ---- connection plumbing ----------------------------------------------------------------------

struct Handler {
    inbox: Arc<Inbox>,
}

impl RequestHandler for Handler {
    fn handle(
        &self,
        method: String,
        _params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>> {
        Box::pin(async move { Err(ErrorObject::method_not_found(&method)) })
    }

    fn handle_request(
        &self,
        id: &Id,
        method: String,
        params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>> {
        let (tx, rx) = oneshot::channel();
        self.inbox.push(Inbound::Request {
            id: id.clone(),
            method: method.clone(),
            params: params.unwrap_or(Value::Null),
            reply: tx,
        });
        Box::pin(async move {
            match rx.await {
                Ok(r) => r,
                // The session ended: a permission is cancelled, everything else fails.
                Err(_) if method == "session/request_permission" => Ok(permission_response(None)),
                Err(_) => Err(ErrorObject::new(-32603, "session closed")),
            }
        })
    }

    /// Permission prompts wait on a person; they do not count toward the flood cap.
    fn parks(&self, method: &str) -> bool {
        method == "session/request_permission"
    }
}

struct Sink {
    inbox: Arc<Inbox>,
}

impl NotificationSink for Sink {
    fn notify(&self, method: String, params: Option<Value>, _raw: Value) {
        self.inbox.push(Inbound::Note {
            method,
            params: params.unwrap_or(Value::Null),
        });
    }

    fn closed(&self, exit: ExitInfo) {
        self.inbox.push(Inbound::ServerExited(exit));
    }
}

// ---- session state ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Initialize,
    New,
    Load,
    Prompt,
    SetMode(RuntimeMode),
    SetModel,
    SetEffort(Effort),
    Close,
}

enum Timer {
    CommandsWait,
    CancelDeadline(u64),
}

struct PendingRequest {
    reply: oneshot::Sender<Result<Value, ErrorObject>>,
    what: Pending,
    /// The request's title as shown to the user ("Run command").
    title: String,
}

enum Pending {
    Permission {
        options: Vec<acp::PermissionOption>,
        tool_kind: String,
        paths: Vec<PathBuf>,
        command: Option<String>,
        in_turn: bool,
    },
    Write {
        path: PathBuf,
        content: String,
    },
    Terminal(CreateSpec),
}

#[derive(Default)]
struct Turn {
    prompt_tag: Option<u64>,
    /// v2: the prompt was acknowledged; the turn ends on `state_update idle`.
    acknowledged: bool,
    cancelling: bool,
    cap: Option<RuntimeMode>,
    message: Option<NativeKey>,
    thought: Option<NativeKey>,
    plan: Option<NativeKey>,
    /// Command lines the user approved through `session/request_permission`; each one lets
    /// exactly one matching `terminal/create` run without a second prompt.
    granted_cmds: Vec<String>,
    granted_paths: HashSet<PathBuf>,
    seq: u32,
    /// M5: the turn's per-axis cap (`None`: uncapped owner turn).
    turn_cap: Option<tandem_proto::TurnCap>,
}

struct Session {
    init: SessionInit,
    opts: SessionOptions,
    quirks: &'static Quirks,
    conn: RpcConn,
    inbox: Arc<Inbox>,
    events: mpsc::Sender<AdapterEvent>,
    dialect: Dialect,
    agent: AgentCaps,
    session_id: Option<String>,
    started: bool,
    /// A `session/load` is in flight: until it answers, the agent replays the session's whole
    /// history as `session/update`s, which the thread already holds.
    loading: bool,
    done: bool,
    next_tag: u64,
    calls: HashMap<u64, Call>,
    timers: HashMap<u64, Timer>,
    mode: RuntimeMode,
    interaction: InteractionMode,
    native_modes: Vec<String>,
    native_mode: Option<String>,
    model: Option<String>,
    models: Vec<ModelInfo>,
    model_option: Option<String>,
    /// The `thought_level` config option: its id and advertised values.
    effort_option: Option<(String, Vec<String>)>,
    effort: Option<Effort>,
    commands: Vec<CommandInfo>,
    turn: Option<Turn>,
    turn_no: u32,
    queue: VecDeque<TurnSpec>,
    /// Steers held until the cancelled turn settles, oldest first. They continue the same run;
    /// only a stop or the end of the session drops them.
    steer_after: VecDeque<TurnSpec>,
    pending: BTreeMap<String, PendingRequest>,
    /// Items not completed yet, with the metadata last sent for them: an update replaces it
    /// whole, and a repeat of it is not sent again.
    open_items: BTreeMap<NativeKey, (ItemKind, ItemMeta)>,
    confined: Arc<Confined>,
    /// The daemon terminals (M4) behind `terminal/*`, one set per session.
    terminals: Arc<AcpTerminals>,
    /// Items completed in this turn or the one before, with their turn: an agent may still
    /// report on a call it already finished.
    finished: HashMap<NativeKey, u32>,
    exit: Option<ExitInfo>,
}

pub async fn run(io: ChildIo, end: SessionEnd, init: SessionInit, opts: SessionOptions) {
    let inbox = Arc::new(Inbox::default());
    let conn = RpcConn::start(
        io,
        Arc::new(Handler {
            inbox: inbox.clone(),
        }),
        Arc::new(Sink {
            inbox: inbox.clone(),
        }),
        RpcOptions {
            jsonrpc_member: true,
            request_timeout: Some(opts.request_timeout),
            max_line: 16 << 20,
            first_request_id: if init.reattach.is_some() {
                REATTACH_FIRST_ID
            } else {
                1
            },
            ..RpcOptions::default()
        },
    );
    let SessionEnd { commands, events } = end;
    let confined = match Confined::new(&init.cwd) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            let _ = events
                .send(AdapterEvent::Error {
                    message: format!("worktree {}: {e}", init.cwd.display()),
                    will_retry: false,
                })
                .await;
            let exit = conn.shutdown(opts.grace).await;
            let _ = events
                .send(AdapterEvent::Exited {
                    code: exit.code,
                    signal: exit.signal,
                })
                .await;
            return;
        }
    };
    let terminals = Arc::new(
        AcpTerminals::new(
            init.pty.clone(),
            Some(init.thread),
            confined.root().to_path_buf(),
        )
        .with_sandbox(init.terminal_sandbox.clone()),
    );
    let mut s = Session {
        quirks: quirks::lookup(&init.agent),
        mode: init.mode,
        interaction: init.interaction,
        model: init.model.clone(),
        init,
        opts,
        conn,
        inbox,
        events,
        dialect: Dialect::V1,
        agent: AgentCaps::default(),
        session_id: None,
        started: false,
        done: false,
        next_tag: 1,
        calls: HashMap::new(),
        timers: HashMap::new(),
        native_modes: Vec::new(),
        native_mode: None,
        models: Vec::new(),
        model_option: None,
        effort_option: None,
        effort: None,
        commands: Vec::new(),
        turn: None,
        turn_no: 0,
        queue: VecDeque::new(),
        steer_after: VecDeque::new(),
        pending: BTreeMap::new(),
        loading: false,
        open_items: BTreeMap::new(),
        confined,
        terminals,
        finished: HashMap::new(),
        exit: None,
    };
    s.main(commands).await;
}

impl Session {
    async fn emit(&self, ev: AdapterEvent) {
        let _ = self.events.send(ev).await;
    }

    async fn notice(&self, level: NoticeLevel, message: impl Into<String>) {
        self.emit(AdapterEvent::Notice {
            level,
            message: message.into(),
        })
        .await;
    }

    async fn call(&mut self, method: &str, params: Value, call: Call, timeout: Duration) {
        let tag = self.next_tag;
        self.next_tag += 1;
        self.calls.insert(tag, call);
        if call == Call::Prompt
            && let Some(t) = &mut self.turn
        {
            t.prompt_tag = Some(tag);
        }
        match self
            .conn
            .send_request(method, Some(params), Some(timeout))
            .await
        {
            Ok(fut) => {
                let inbox = self.inbox.clone();
                tokio::spawn(async move {
                    let result = fut.await;
                    inbox.push(Inbound::Reply { tag, result });
                });
            }
            Err(e) => self.inbox.push(Inbound::Reply {
                tag,
                result: Err(e),
            }),
        }
    }

    fn timer(&mut self, t: Timer, after: Duration) {
        let tag = self.next_tag;
        self.next_tag += 1;
        self.timers.insert(tag, t);
        let inbox = self.inbox.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            inbox.push(Inbound::Timer { tag });
        });
    }

    fn sid(&self) -> Value {
        json!(self.session_id.clone().unwrap_or_default())
    }

    async fn main(&mut self, mut commands: mpsc::Receiver<SessionCommand>) {
        match self.init.reattach.clone() {
            Some(r) => self.reattached(r).await,
            None => {
                let params = initialize_params(
                    self.quirks,
                    &self.opts.client_name,
                    &self.opts.client_version,
                );
                self.call(
                    "initialize",
                    params,
                    Call::Initialize,
                    self.opts.init_timeout,
                )
                .await;
            }
        }
        let mut commands_open = true;
        while !self.done {
            tokio::select! {
                biased;
                ev = self.inbox.next() => self.inbound(ev).await,
                cmd = commands.recv(), if commands_open && self.started => match cmd {
                    Some(c) => self.command(c).await,
                    // The daemon is exiting: the agent stays with its shim (SPEC §4.4).
                    None if crate::harness::daemon_exiting() => return,
                    None => {
                        commands_open = false;
                        self.close().await;
                    }
                },
            }
        }
    }

    async fn inbound(&mut self, ev: Inbound) {
        if let Some(p) = &self.init.persist {
            p.lock().offset = self.conn.stdout_offset();
        }
        match ev {
            Inbound::Note { method, params } => self.note(&method, params).await,
            Inbound::Request {
                id,
                method,
                params,
                reply,
            } => self.request(id, &method, params, reply).await,
            Inbound::Reply { tag, result } => {
                if let Some(call) = self.calls.remove(&tag) {
                    self.reply(tag, call, result).await;
                }
            }
            Inbound::Timer { tag } => {
                if let Some(t) = self.timers.remove(&tag) {
                    self.fire(t).await;
                }
            }
            Inbound::ServerExited(exit) => self.exited(exit).await,
            Inbound::Delta { .. } => {}
        }
    }

    // ---- startup --------------------------------------------------------------------------

    /// The agent process outlived the daemon (shim). Its connection is already initialized and
    /// its session open, so neither is repeated. Whatever turn was running belonged to the old
    /// daemon, which can no longer see its reply or answer its requests: it is cancelled
    /// (a notification, harmless when the agent is idle) and the session starts idle.
    async fn reattached(&mut self, r: Reattach) {
        self.dialect = dialect_of(&r.initialize);
        self.agent = agent_caps(self.dialect, &r.initialize);
        if let Some(name) = &self.agent.name {
            let q = quirks::lookup(name);
            if q != &quirks::DEFAULT {
                self.quirks = q;
            }
        }
        self.session_id = Some(r.session_id);
        let _ = self
            .conn
            .notify("session/cancel", Some(json!({"sessionId": self.sid()})))
            .await;
        self.start_session().await;
    }

    async fn reply(&mut self, tag: u64, call: Call, result: Result<Value, RpcError>) {
        match call {
            Call::Initialize => match result {
                Ok(v) => {
                    if let Some(p) = &self.init.persist {
                        p.lock().initialize = Some(v.clone());
                    }
                    self.dialect = dialect_of(&v);
                    self.agent = agent_caps(self.dialect, &v);
                    if let Some(name) = &self.agent.name {
                        let q = quirks::lookup(name);
                        if q != &quirks::DEFAULT {
                            self.quirks = q;
                        }
                    }
                    self.open_session().await;
                }
                Err(e) => self.fatal(format!("initialize failed: {e}")).await,
            },
            Call::New | Call::Load => match result {
                Ok(v) => self.session_ready(call, v).await,
                Err(e) if call == Call::Load => {
                    self.loading = false;
                    self.notice(
                        NoticeLevel::Warning,
                        format!("could not resume the agent session ({e}); starting a new one"),
                    )
                    .await;
                    self.new_session().await;
                }
                Err(RpcError::Remote(e)) if e.code == -32000 || self.agent.needs_auth => {
                    tracing::info!(agent = %self.init.agent, error = %e.message, "agent needs sign-in");
                    self.fatal(signed_out_message(&self.init.agent)).await
                }
                Err(e) => self.fatal(format!("session/new failed: {e}")).await,
            },
            Call::Prompt => self.prompt_reply(tag, result).await,
            Call::SetMode(mode) => match result {
                Ok(_) => {}
                Err(e) => {
                    self.notice(
                        NoticeLevel::Warning,
                        format!("the agent refused mode {mode:?}: {e}"),
                    )
                    .await
                }
            },
            Call::SetModel => match result {
                Ok(_) => {
                    if let Some(m) = &self.model {
                        self.emit(AdapterEvent::ModelChanged { model: m.clone() })
                            .await;
                    }
                }
                Err(e) => {
                    self.notice(NoticeLevel::Warning, format!("model change failed: {e}"))
                        .await
                }
            },
            Call::SetEffort(e) => {
                if let Err(err) = result {
                    self.effort = None;
                    self.notice(
                        NoticeLevel::Warning,
                        format!("the agent refused effort {e:?}: {err}"),
                    )
                    .await
                }
            }
            Call::Close => self.finish().await,
        }
    }

    async fn open_session(&mut self) {
        match self.init.resume.clone() {
            Some(id) if self.agent.load_session || self.agent.resume_session => {
                let (servers, _) = self.mcp().await;
                let method = if self.dialect == Dialect::V2 {
                    "session/resume"
                } else {
                    "session/load"
                };
                let params = json!({"sessionId": id, "cwd": self.init.cwd, "mcpServers": servers});
                self.session_id = Some(id);
                self.loading = true;
                self.call(method, params, Call::Load, self.opts.init_timeout)
                    .await;
            }
            Some(_) => {
                self.notice(
                    NoticeLevel::Warning,
                    "this agent cannot resume sessions; starting a new one (use handoff to carry the history)",
                )
                .await;
                self.new_session().await;
            }
            None => self.new_session().await,
        }
    }

    async fn mcp(&mut self) -> (Vec<Value>, Vec<String>) {
        match mcp_servers(
            &self.init.mcp,
            self.agent.mcp_http,
            self.opts.mcp_bridge.as_deref(),
        ) {
            Ok((servers, skipped)) => {
                if !skipped.is_empty() {
                    self.notice(
                        NoticeLevel::Warning,
                        format!(
                            "MCP servers skipped (the agent has no HTTP MCP support and no \
                             stdio bridge is configured): {}",
                            skipped.join(", ")
                        ),
                    )
                    .await;
                }
                (servers, skipped)
            }
            Err(e) => {
                self.notice(NoticeLevel::Warning, format!("MCP config unreadable: {e}"))
                    .await;
                (Vec::new(), Vec::new())
            }
        }
    }

    async fn new_session(&mut self) {
        let (servers, _) = self.mcp().await;
        let params = json!({"cwd": self.init.cwd, "mcpServers": servers});
        self.call("session/new", params, Call::New, self.opts.init_timeout)
            .await;
    }

    async fn session_ready(&mut self, call: Call, v: Value) {
        self.loading = false;
        if call == Call::New {
            match v["sessionId"].as_str() {
                Some(id) => self.session_id = Some(id.to_owned()),
                None => return self.fatal("session/new returned no sessionId".into()).await,
            }
        }
        if let Ok(m) = serde_json::from_value::<acp::SessionModeState>(v["modes"].clone()) {
            self.native_modes = m.available_modes.iter().map(|m| m.id.clone()).collect();
            self.native_mode = Some(m.current_mode_id.clone());
        }
        let catalog = session_models(&v);
        self.model_option = catalog.option_id;
        self.effort_option = catalog.effort_option;
        self.models = catalog.models;
        let current = catalog.current.clone().or(catalog.option_current.clone());
        if self.model.is_none() {
            self.model = catalog.option_current;
        }
        let current_model = catalog.current;
        if let Some(want) = self.init.model.clone()
            && current_model.as_deref() != Some(&want)
            && !self.models.is_empty()
        {
            match resolve_model(&want, &self.models, current.as_deref()) {
                Some(id) if current.as_deref() == Some(&id) => self.model = Some(id),
                Some(id) => self.send_model(&id).await,
                // A model the agent no longer offers (a saved default from an older catalog):
                // asking for it only earns an "unknown model" error.
                None => {
                    self.model = current;
                    let on = self
                        .model
                        .as_deref()
                        .map(|m| format!("; staying on {}", self.model_label(m)))
                        .unwrap_or_default();
                    self.notice(
                        NoticeLevel::Warning,
                        format!("this agent does not offer the model {want:?}{on}"),
                    )
                    .await;
                }
            }
        } else if self.model.is_none() {
            self.model = current_model;
        }
        if let Some(e) = self.init.effort {
            self.send_effort(e).await;
        }
        self.apply_mode(self.mode, self.interaction).await;
        self.timer(Timer::CommandsWait, self.opts.commands_wait);
    }

    async fn start_session(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        if let Some(p) = &self.init.persist {
            p.lock().session_id = self.session_id.clone();
        }
        let mut caps = self.init.caps.clone();
        caps.mcp_http = self.agent.mcp_http;
        caps.images = self.agent.images;
        caps.plan_mode = self.native_modes.iter().any(|m| m == "plan");
        caps.effort = self.effort_option.is_some();
        self.emit(AdapterEvent::SessionStarted {
            native_session_id: self.session_id.clone().unwrap_or_default(),
            model: self.model.clone(),
            caps,
            models: self.models.clone(),
            commands: self.commands.clone(),
        })
        .await;
    }

    async fn fire(&mut self, t: Timer) {
        match t {
            Timer::CommandsWait => self.start_session().await,
            Timer::CancelDeadline(turn) => {
                if self.turn.is_some() && self.turn_no == turn as u32 {
                    self.emit(AdapterEvent::Error {
                        message: "the agent did not stop within the cancel timeout; restarting it"
                            .into(),
                        will_retry: false,
                    })
                    .await;
                    self.end_turn(TurnOutcome::Interrupted).await;
                    let _ = self.conn.control().signal(jsonl_rpc::Signal::Kill);
                }
            }
        }
    }

    async fn fatal(&mut self, message: String) {
        self.emit(AdapterEvent::Error {
            message,
            will_retry: false,
        })
        .await;
        let exit = self.conn.shutdown(self.opts.grace).await;
        self.exit = Some(exit);
        self.finish().await;
    }

    // ---- modes and models -----------------------------------------------------------------

    async fn apply_mode(&mut self, mode: RuntimeMode, interaction: InteractionMode) {
        let Some(id) = quirks::mode_id(self.quirks, mode, interaction, &self.native_modes) else {
            return;
        };
        if self.native_mode.as_deref() == Some(id.as_str()) {
            return;
        }
        self.native_mode = Some(id.clone());
        let params = json!({"sessionId": self.sid(), "modeId": id});
        self.call(
            "session/set_mode",
            params,
            Call::SetMode(mode),
            self.opts.request_timeout,
        )
        .await;
    }

    /// Sets the agent's `thought_level` option; agents without one keep their own effort.
    async fn send_effort(&mut self, e: Effort) {
        let Some((id, values)) = self.effort_option.clone() else {
            return;
        };
        let Some(value) = thought_level(e, &values) else {
            return;
        };
        self.effort = Some(e);
        let params = json!({"sessionId": self.sid(), "configId": id, "value": value});
        self.call(
            "session/set_config_option",
            params,
            Call::SetEffort(e),
            self.opts.request_timeout,
        )
        .await;
    }

    fn model_label(&self, id: &str) -> String {
        self.models
            .iter()
            .find(|m| m.id == id)
            .map_or_else(|| id.to_owned(), |m| m.label.clone())
    }

    async fn send_model(&mut self, model: &str) {
        // A name the agent does not offer goes out as it is: the agent's error then says so.
        let resolved = resolve_model(model, &self.models, self.model.as_deref());
        let model = resolved.as_deref().unwrap_or(model);
        self.model = Some(model.to_owned());
        if let Some(opt) = self.model_option.clone() {
            let params = json!({"sessionId": self.sid(), "configId": opt, "value": model});
            self.call(
                "session/set_config_option",
                params,
                Call::SetModel,
                self.opts.request_timeout,
            )
            .await;
        } else if self.dialect == Dialect::V1 {
            let params = json!({"sessionId": self.sid(), "modelId": model});
            self.call(
                "session/set_model",
                params,
                Call::SetModel,
                self.opts.request_timeout,
            )
            .await;
        } else {
            self.notice(NoticeLevel::Warning, "this agent has no model selection")
                .await;
        }
    }

    // ---- commands -------------------------------------------------------------------------

    async fn command(&mut self, c: SessionCommand) {
        match c {
            SessionCommand::SendTurn(t) => {
                if self.turn.is_some() {
                    self.queue.push_back(t);
                } else {
                    self.start_turn(t).await;
                }
            }
            // ACP has no steering (T3 #34267): cancel and re-prompt.
            SessionCommand::Steer(t) => {
                if self.turn.is_some() {
                    self.steer_after.push_back(t);
                    self.cancel().await;
                } else {
                    self.start_turn(t).await;
                }
            }
            SessionCommand::Interrupt { cancel_queued } => {
                if cancel_queued {
                    self.queue.clear();
                    self.steer_after.clear();
                }
                if self.turn.is_some() {
                    self.cancel().await;
                }
            }
            SessionCommand::Answer { key, answer } => self.answer(&key.0, answer).await,
            SessionCommand::SetModel { model, effort } => {
                self.send_model(&model).await;
                if let Some(e) = effort
                    && self.effort != Some(e)
                {
                    self.send_effort(e).await;
                }
            }
            SessionCommand::SetMode { mode, interaction } => {
                self.mode = mode;
                self.interaction = interaction;
                if self.turn.is_none() {
                    self.apply_mode(mode, interaction).await;
                }
                self.emit(AdapterEvent::ModeChanged { mode }).await;
            }
            SessionCommand::StopTask { .. } => {
                self.notice(NoticeLevel::Info, "ACP agents have no background tasks")
                    .await;
            }
            // ACP has no rollback and never sets `caps.rollback`, so the actor never sends it.
            SessionCommand::Rollback { .. } => {}
            SessionCommand::Close => self.close().await,
        }
    }

    async fn start_turn(&mut self, t: TurnSpec) {
        let cap = t.cap.min(self.mode);
        self.turn_no += 1;
        let previous = self.turn_no - 1;
        self.finished.retain(|_, turn| *turn >= previous);
        self.turn = Some(Turn {
            cap: Some(cap),
            turn_cap: t.turn_cap,
            ..Turn::default()
        });
        // M5: a capped turn runs the agent supervised; tandem's own `fs/*`, `terminal/*` and
        // permission checks below apply the axes.
        let native = crate::trust::cap::native_mode(t.turn_cap.as_ref(), cap);
        self.apply_mode(native, t.interaction).await;
        let mut prompt = vec![json!({"type": "text", "text": t.text})];
        for path in &t.attachments {
            prompt.push(attachment_block(path, self.agent.images));
        }
        self.emit(AdapterEvent::TurnStarted {
            native_turn_id: None,
        })
        .await;
        let params = json!({"sessionId": self.sid(), "prompt": prompt});
        // Prompts can run for a long time; the cancel path bounds them instead.
        self.call(
            "session/prompt",
            params,
            Call::Prompt,
            Duration::from_secs(24 * 3600),
        )
        .await;
    }

    async fn cancel(&mut self) {
        let Some(turn) = &mut self.turn else { return };
        if turn.cancelling {
            return;
        }
        turn.cancelling = true;
        // The prompt request is always written before this notification (one ordered writer),
        // so the agent cannot drop the cancel as "before the prompt" (R3 §3.4).
        let _ = self
            .conn
            .notify("session/cancel", Some(json!({"sessionId": self.sid()})))
            .await;
        // R3 §5 #17 / T3 #43336: every pending permission is answered `cancelled`.
        self.withdraw_requests(|_| true).await;
        let n = self.turn_no as u64;
        self.timer(Timer::CancelDeadline(n), self.opts.cancel_timeout);
    }

    async fn prompt_reply(&mut self, tag: u64, result: Result<Value, RpcError>) {
        let Some(turn) = &mut self.turn else { return };
        if turn.prompt_tag != Some(tag) {
            return;
        }
        match result {
            Ok(v) => {
                if let Some(reason) = v["stopReason"].as_str() {
                    let outcome = self.stop_outcome(reason, None).await;
                    self.end_turn(outcome).await;
                } else if self.dialect == Dialect::V2 {
                    turn.acknowledged = true;
                } else {
                    self.end_turn(TurnOutcome::Completed).await;
                }
            }
            Err(e) => {
                let cancelling = turn.cancelling;
                let message = match &e {
                    RpcError::Remote(o) => match &o.data {
                        Some(d) => format!("{}: {d}", o.message),
                        None => o.message.clone(),
                    },
                    // The 24 h prompt bound: almost always a request nobody answered.
                    RpcError::Timeout => prompt_timeout_message(
                        agent_display_name(&self.init.agent),
                        self.pending.values().next().map(|p| p.title.as_str()),
                    ),
                    other => other.to_string(),
                };
                let outcome = if cancelling {
                    TurnOutcome::Interrupted
                } else if is_quota_error(&message) {
                    TurnOutcome::UsageLimit { reset_ms: None }
                } else {
                    TurnOutcome::Failed { message }
                };
                self.end_turn(outcome).await;
            }
        }
    }

    async fn stop_outcome(&mut self, reason: &str, error: Option<&Value>) -> TurnOutcome {
        match reason {
            "end_turn" => TurnOutcome::Completed,
            "cancelled" => TurnOutcome::Interrupted,
            "max_tokens" | "max_turn_requests" => {
                self.notice(
                    NoticeLevel::Warning,
                    format!("the agent stopped early ({reason})"),
                )
                .await;
                TurnOutcome::Completed
            }
            "refusal" => TurnOutcome::Failed {
                message: "the model refused to continue".into(),
            },
            _ => {
                let message = error
                    .and_then(|e| e["message"].as_str())
                    .unwrap_or(reason)
                    .to_owned();
                if is_quota_error(&message) {
                    TurnOutcome::UsageLimit { reset_ms: None }
                } else {
                    TurnOutcome::Failed { message }
                }
            }
        }
    }

    /// Settles everything the turn left open, then starts what comes next.
    async fn end_turn(&mut self, outcome: TurnOutcome) {
        let Some(turn) = self.turn.take() else { return };
        let status = match outcome {
            TurnOutcome::Completed => ItemStatus::Completed,
            TurnOutcome::Interrupted => ItemStatus::Interrupted,
            _ => ItemStatus::Failed,
        };
        let _ = (turn.message, turn.thought, turn.plan);
        for (key, (kind, _)) in std::mem::take(&mut self.open_items) {
            let s = if kind == ItemKind::AssistantMessage || kind == ItemKind::Plan {
                if status == ItemStatus::Failed {
                    ItemStatus::Completed
                } else {
                    status
                }
            } else {
                status
            };
            self.finished.insert(key.clone(), self.turn_no);
            self.emit(AdapterEvent::ItemCompleted {
                key,
                status: s,
                final_text: None,
                raw: None,
            })
            .await;
        }
        self.withdraw_requests(|p| matches!(p, Pending::Permission { in_turn: true, .. }))
            .await;
        // A steer belongs to the run it was sent into: the cancel + re-prompt is this driver's
        // own doing, so the turn is not reported as over. (Reporting it ended the user's run and
        // made the steer's turn look like one the agent started by itself.)
        if matches!(outcome, TurnOutcome::Interrupted | TurnOutcome::Completed)
            && let Some(next) = self.steer_after.pop_front()
        {
            self.start_turn(next).await;
            return;
        }
        self.emit(AdapterEvent::TurnCompleted { outcome }).await;
        if let Some(next) = self.steer_after.pop_front() {
            self.start_turn(next).await;
        } else if let Some(next) = self.queue.pop_front() {
            self.start_turn(next).await;
        } else {
            let (mode, interaction) = (self.mode, self.interaction);
            self.apply_mode(mode, interaction).await;
        }
    }

    async fn withdraw_requests(&mut self, which: impl Fn(&Pending) -> bool) {
        let keys: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| which(&p.what))
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            if let Some(p) = self.pending.remove(&key) {
                let answer = match p.what {
                    Pending::Permission { .. } => Ok(permission_response(None)),
                    _ => Err(ErrorObject::new(-32603, "cancelled")),
                };
                let _ = p.reply.send(answer);
                self.emit(AdapterEvent::RequestWithdrawn {
                    key: NativeKey(key),
                })
                .await;
            }
        }
    }

    async fn close(&mut self) {
        if self.done {
            return;
        }
        self.steer_after.clear();
        if self.turn.is_some() {
            self.cancel().await;
        }
        self.withdraw_requests(|_| true).await;
        self.terminals.release_all().await;
        if self.agent.close_session && self.session_id.is_some() {
            let params = json!({"sessionId": self.sid()});
            self.call("session/close", params, Call::Close, Duration::from_secs(5))
                .await;
        } else {
            self.finish().await;
        }
    }

    async fn finish(&mut self) {
        if self.done {
            return;
        }
        if self.turn.is_some() {
            self.end_turn(TurnOutcome::Interrupted).await;
        }
        let exit = match self.exit {
            Some(e) => e,
            None => self.conn.shutdown(self.opts.grace).await,
        };
        self.terminals.release_all().await;
        self.done = true;
        self.emit(AdapterEvent::Exited {
            code: exit.code,
            signal: exit.signal,
        })
        .await;
    }

    async fn exited(&mut self, exit: ExitInfo) {
        self.exit = Some(exit);
        if self.done {
            return;
        }
        let msg = match (exit.code, exit.signal) {
            (Some(c), _) => format!("the agent exited (exit code {c})"),
            (None, Some(s)) => format!("the agent was killed (signal {s})"),
            _ => "the agent exited".into(),
        };
        if self.turn.is_some() {
            let cancelling = self.turn.as_ref().is_some_and(|t| t.cancelling);
            let outcome = if cancelling {
                TurnOutcome::Interrupted
            } else {
                TurnOutcome::Failed {
                    message: msg.clone(),
                }
            };
            self.steer_after.clear();
            self.queue.clear();
            self.end_turn(outcome).await;
        }
        if !self.started {
            self.emit(AdapterEvent::Error {
                message: msg,
                will_retry: false,
            })
            .await;
        }
        self.withdraw_requests(|_| true).await;
        self.finish().await;
    }

    // ---- notifications ----------------------------------------------------------------------

    async fn note(&mut self, method: &str, params: Value) {
        match method {
            "session/update" => {
                if params["sessionId"].as_str() != self.session_id.as_deref() {
                    return;
                }
                self.update(params["update"].clone()).await;
            }
            // v2: the agent stopped waiting for one of its requests.
            "$/cancel_request" => {
                let id = params["requestId"].to_string();
                let key = format!("rpc:{id}");
                if let Some(p) = self.pending.remove(&key) {
                    let _ = p.reply.send(Ok(permission_response(None)));
                    self.emit(AdapterEvent::RequestWithdrawn {
                        key: NativeKey(key),
                    })
                    .await;
                }
            }
            _ => tracing::debug!(method, "unhandled ACP notification"),
        }
    }

    fn new_key(&mut self, prefix: &str) -> NativeKey {
        let turn = self.turn_no;
        let seq = match &mut self.turn {
            Some(t) => {
                t.seq += 1;
                t.seq
            }
            None => 0,
        };
        NativeKey(format!("{prefix}-{turn}-{seq}"))
    }

    async fn item_started(
        &mut self,
        key: NativeKey,
        kind: ItemKind,
        meta: ItemMeta,
        raw: Option<Value>,
    ) {
        self.open_items.insert(key.clone(), (kind, meta.clone()));
        self.emit(AdapterEvent::ItemStarted {
            key,
            kind,
            meta,
            parent: None,
            raw,
        })
        .await;
    }

    async fn item_completed(
        &mut self,
        key: NativeKey,
        status: ItemStatus,
        final_text: Option<String>,
        raw: Option<Value>,
    ) {
        if self.open_items.remove(&key).is_none() {
            return;
        }
        self.finished.insert(key.clone(), self.turn_no);
        self.emit(AdapterEvent::ItemCompleted {
            key,
            status,
            final_text,
            raw,
        })
        .await;
    }

    /// Closes the streaming message/thought (a tool call or a different stream starts).
    async fn settle_streams(&mut self, keep_message: bool, keep_thought: bool) {
        let (m, t) = match &mut self.turn {
            Some(turn) => (
                if keep_message {
                    None
                } else {
                    turn.message.take()
                },
                if keep_thought {
                    None
                } else {
                    turn.thought.take()
                },
            ),
            None => return,
        };
        for k in [m, t].into_iter().flatten() {
            self.item_completed(k, ItemStatus::Completed, None, None)
                .await;
        }
    }

    async fn chunk(&mut self, kind: ItemKind, text: String) {
        if self.turn.is_none() || text.is_empty() {
            return;
        }
        let is_msg = kind == ItemKind::AssistantMessage;
        self.settle_streams(is_msg, !is_msg).await;
        let existing = self.turn.as_ref().and_then(|t| {
            if is_msg {
                t.message.clone()
            } else {
                t.thought.clone()
            }
        });
        let key = match existing {
            Some(k) => k,
            None => {
                let k = self.new_key(if is_msg { "msg" } else { "thought" });
                if let Some(t) = &mut self.turn {
                    if is_msg {
                        t.message = Some(k.clone());
                    } else {
                        t.thought = Some(k.clone());
                    }
                }
                self.item_started(k.clone(), kind, ItemMeta::default(), None)
                    .await;
                k
            }
        };
        self.emit(AdapterEvent::TextDelta { key, text }).await;
    }

    async fn update(&mut self, u: Value) {
        let kind = u["sessionUpdate"].as_str().unwrap_or_default().to_owned();
        // A loading agent replays its history: the thread recorded those messages and tool
        // calls when they happened, and recording them again put hundreds of old items (old
        // failures included) into the next run. Session state still applies.
        if self.loading
            && !matches!(
                kind.as_str(),
                "available_commands_update" | "current_mode_update"
            )
        {
            return;
        }
        match kind.as_str() {
            "agent_message_chunk" | "agent_thought_chunk" => {
                let item = if kind == "agent_message_chunk" {
                    ItemKind::AssistantMessage
                } else {
                    ItemKind::Reasoning
                };
                if let Ok(c) = serde_json::from_value::<acp::ContentChunk>(u.clone()) {
                    if let acp::ContentBlock::Text(t) = c.content {
                        self.chunk(item, t.text).await;
                    }
                } else if let Some(t) = text_of(&u["content"]) {
                    self.chunk(item, t).await;
                }
            }
            // v2: a whole message at once.
            "agent_message" | "agent_thought" => {
                if self.turn.is_none() {
                    return;
                }
                let text: String = u["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(text_of)
                    .collect();
                self.settle_streams(false, false).await;
                let item = if kind == "agent_message" {
                    ItemKind::AssistantMessage
                } else {
                    ItemKind::Reasoning
                };
                let key = match u["messageId"].as_str() {
                    Some(id) => NativeKey(format!("msg-{id}")),
                    None => self.new_key("msg"),
                };
                self.item_started(key.clone(), item, ItemMeta::default(), None)
                    .await;
                self.emit(AdapterEvent::TextDelta {
                    key: key.clone(),
                    text: text.clone(),
                })
                .await;
                self.item_completed(key, ItemStatus::Completed, Some(text), None)
                    .await;
            }
            "tool_call" => self.tool_call(u, true).await,
            "tool_call_update" => self.tool_call(u, false).await,
            "plan" => {
                if self.turn.is_none() {
                    return;
                }
                let entries: Vec<String> = serde_json::from_value::<acp::Plan>(u.clone())
                    .map(|p| {
                        p.entries
                            .iter()
                            .map(|e| {
                                let mark = match e.status {
                                    acp::PlanEntryStatus::Completed => "[x]",
                                    acp::PlanEntryStatus::InProgress => "[~]",
                                    _ => "[ ]",
                                };
                                format!("{mark} {}", e.content)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let existing = self.turn.as_ref().and_then(|t| t.plan.clone());
                let key = match existing {
                    Some(k) => k,
                    None => {
                        let k = NativeKey(format!("plan-{}", self.turn_no));
                        if let Some(t) = &mut self.turn {
                            t.plan = Some(k.clone());
                        }
                        self.item_started(k.clone(), ItemKind::Plan, ItemMeta::default(), None)
                            .await;
                        k
                    }
                };
                self.emit(AdapterEvent::ItemUpdated {
                    key,
                    meta: ItemMeta {
                        title: Some(entries.join("\n")),
                        ..ItemMeta::default()
                    },
                })
                .await;
            }
            "available_commands_update" => {
                if let Ok(c) = serde_json::from_value::<acp::AvailableCommandsUpdate>(u.clone()) {
                    self.commands = c
                        .available_commands
                        .iter()
                        .map(|c| CommandInfo {
                            name: c.name.clone(),
                            description: Some(c.description.clone()).filter(|d| !d.is_empty()),
                            argument_hint: c
                                .input
                                .as_ref()
                                .and_then(|i| i["hint"].as_str().map(str::to_owned)),
                            skill: false,
                        })
                        .collect();
                    if !self.started && self.session_id.is_some() {
                        self.start_session().await;
                    }
                }
            }
            "current_mode_update" => {
                if let Ok(m) = serde_json::from_value::<acp::CurrentModeUpdate>(u.clone()) {
                    self.native_mode = Some(m.current_mode_id.clone());
                }
            }
            "usage_update" => {
                if let Ok(x) = serde_json::from_value::<acp::UsageUpdate>(u.clone()) {
                    self.emit(AdapterEvent::Usage {
                        usage: TokenUsage {
                            input: 0,
                            output: 0,
                            cached_input: 0,
                            reasoning: 0,
                            context_window: Some(x.size),
                            context_used: Some(x.used),
                        },
                    })
                    .await;
                }
            }
            // v2 turn state.
            "state_update" => {
                if u["state"] == "idle" && self.turn.is_some() {
                    let reason = u["stopReason"].as_str().unwrap_or("end_turn").to_owned();
                    let error = u.get("error").cloned();
                    let outcome = self.stop_outcome(&reason, error.as_ref()).await;
                    self.end_turn(outcome).await;
                }
            }
            "notice" => {
                if let Some(m) = u["message"].as_str().or(u["text"].as_str()) {
                    self.notice(NoticeLevel::Info, m.to_owned()).await;
                }
            }
            // User echoes, replay markers, session info and config changes need no event.
            _ => {}
        }
    }

    async fn tool_call(&mut self, u: Value, start: bool) {
        let Some(id) = u["toolCallId"].as_str().map(str::to_owned) else {
            return;
        };
        let key = NativeKey(id);
        // More about a call that already finished (agy fails a cancelled command, then sends its
        // result after the next turn began) is not a new call.
        let ended = matches!(
            u["status"].as_str(),
            Some("completed" | "failed" | "cancelled")
        );
        if (!start || ended)
            && !self.open_items.contains_key(&key)
            && self.finished.contains_key(&key)
        {
            return;
        }
        let tool_kind = u["kind"].as_str().unwrap_or("other").to_owned();
        let paths: Vec<String> = u["locations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l["path"].as_str().map(str::to_owned))
            .collect();
        // An update that leaves out the call's name still belongs to the MCP call it started as.
        let mcp = wrapped_mcp_call(&u).or_else(|| match self.open_items.get(&key) {
            Some((ItemKind::McpToolCall, last)) => Some(last.clone()),
            _ => None,
        });
        let kind = match mcp {
            Some(_) => ItemKind::McpToolCall,
            None => kind_of(&tool_kind),
        };
        let meta = mcp.unwrap_or_else(|| ItemMeta {
            title: u["title"].as_str().map(str::to_owned),
            tool_name: u["name"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| u["kind"].as_str().map(str::to_owned)),
            input: u.get("rawInput").filter(|v| !v.is_null()).cloned(),
            paths,
            ..ItemMeta::default()
        });
        if !self.open_items.contains_key(&key) {
            if self.turn.is_none() && !start {
                return;
            }
            self.settle_streams(false, false).await;
            self.item_started(key.clone(), kind, meta, Some(u.clone()))
                .await;
        } else if !start
            && (meta.title.is_some() || meta.input.is_some() || !meta.paths.is_empty())
            && self.open_items.get(&key).map(|(_, last)| last) != Some(&meta)
        {
            // agy repeats a call's whole input (a written file included) with every update.
            if let Some((_, open)) = self.open_items.get_mut(&key) {
                *open = meta.clone();
            }
            self.emit(AdapterEvent::ItemUpdated {
                key: key.clone(),
                meta,
            })
            .await;
        }
        let status = match u["status"].as_str() {
            Some("completed") => Some(ItemStatus::Completed),
            Some("failed") => Some(ItemStatus::Failed),
            Some("cancelled") => Some(ItemStatus::Interrupted),
            _ => None,
        };
        if let Some(mut status) = status {
            let content: Vec<Value> = u["content"].as_array().cloned().unwrap_or_default();
            let text = tool_text(&content);
            if let Some((ItemKind::Command, meta)) = self.open_items.get(&key)
                && let Some(code) = text.as_deref().and_then(reported_exit_code)
            {
                let meta = ItemMeta {
                    exit_code: Some(code),
                    ..meta.clone()
                };
                self.emit(AdapterEvent::ItemUpdated {
                    key: key.clone(),
                    meta,
                })
                .await;
                if code != 0 && status == ItemStatus::Completed {
                    status = ItemStatus::Failed;
                }
            }
            self.item_completed(key, status, text, Some(u)).await;
        }
    }

    // ---- agent requests ---------------------------------------------------------------------

    fn current_cap(&self) -> RuntimeMode {
        self.turn.as_ref().and_then(|t| t.cap).unwrap_or(self.mode)
    }

    /// How the turn cap decides a request on `axis` (`None`: uncapped, the mode decides).
    fn cap_decides(&self, axis: crate::trust::cap::Axis) -> Option<tandem_proto::CapLevel> {
        let cap = self.turn.as_ref()?.turn_cap?;
        Some(crate::trust::cap::decide(&cap, self.current_cap(), axis))
    }

    async fn request(
        &mut self,
        id: Id,
        method: &str,
        params: Value,
        reply: oneshot::Sender<Result<Value, ErrorObject>>,
    ) {
        if params.get("sessionId").and_then(Value::as_str) != self.session_id.as_deref()
            && self.session_id.is_some()
        {
            let _ = reply.send(Err(ErrorObject::new(-32602, "unknown sessionId")));
            return;
        }
        let key = format!("rpc:{}", serde_json::to_value(&id).unwrap_or(Value::Null));
        match method {
            "session/request_permission" => self.permission(key, params, reply).await,
            "fs/read_text_file" => {
                let r = serde_json::from_value::<acp::ReadTextFileRequest>(params)
                    .map_err(|e| ErrorObject::new(-32602, e.to_string()));
                let confined = self.confined.clone();
                tokio::spawn(async move {
                    let out = match r {
                        Ok(r) => tokio::task::spawn_blocking(move || {
                            confined
                                .read(&r.path, r.line, r.limit)
                                .map(|content| json!({"content": content}))
                                .map_err(|e| ErrorObject::new(-32002, e.to_string()))
                        })
                        .await
                        .unwrap_or_else(|e| Err(ErrorObject::new(-32603, e.to_string()))),
                        Err(e) => Err(e),
                    };
                    let _ = reply.send(out);
                });
            }
            "fs/write_text_file" => {
                let r = match serde_json::from_value::<acp::WriteTextFileRequest>(params) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = reply.send(Err(ErrorObject::new(-32602, e.to_string())));
                        return;
                    }
                };
                let path = match self.confined.resolve(&r.path, true) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = reply.send(Err(ErrorObject::new(-32002, e.to_string())));
                        return;
                    }
                };
                let granted = self
                    .turn
                    .as_ref()
                    .is_some_and(|t| t.granted_paths.contains(&path));
                // `Confined` keeps every write inside the worktree; a capped turn still treats
                // harness/git config there (`.claude/`, `.git/`, ...) as outside.
                let root = self.confined.root().to_path_buf();
                let axis = crate::trust::cap::write_axis(Some(&path), Some(&root), &root);
                let decided = self.cap_decides(axis);
                if decided == Some(tandem_proto::CapLevel::Deny) {
                    let _ = reply.send(Err(ErrorObject::new(
                        -32002,
                        "this write is not allowed in this session",
                    )));
                    self.emit(AdapterEvent::Notice {
                        level: NoticeLevel::Warning,
                        message: crate::trust::cap::denied_notice(axis, "fs/write_text_file"),
                    })
                    .await;
                    return;
                }
                let auto = match decided {
                    Some(level) => level == tandem_proto::CapLevel::Allow,
                    None => self.current_cap() >= RuntimeMode::AutoAcceptEdits,
                };
                if granted || auto {
                    self.do_write(path, r.content, reply);
                } else {
                    let detail = format!("{} ({} bytes)", path.display(), r.content.len());
                    self.emit(AdapterEvent::RequestOpened {
                        key: NativeKey(key.clone()),
                        kind: RequestKind::FileChange,
                        title: "Write file".into(),
                        detail: Some(detail),
                        options: decision_options(),
                        questions: vec![],
                        full_access_override: None,
                        item: None,
                        raw: None,
                    })
                    .await;
                    self.pending.insert(
                        key,
                        PendingRequest {
                            reply,
                            what: Pending::Write {
                                path,
                                content: r.content,
                            },
                            title: "Write file".into(),
                        },
                    );
                }
            }
            "terminal/create" => {
                let r = match serde_json::from_value::<acp::CreateTerminalRequest>(params) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = reply.send(Err(ErrorObject::new(-32602, e.to_string())));
                        return;
                    }
                };
                let cwd = match r.cwd.as_deref() {
                    None => self.confined.root().to_path_buf(),
                    Some(c) => match self.confined.resolve(c, false) {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = reply.send(Err(ErrorObject::new(-32002, e.to_string())));
                            return;
                        }
                    },
                };
                let spec = CreateSpec {
                    command: r.command.clone(),
                    args: r.args.clone(),
                    env: r
                        .env
                        .iter()
                        .map(|e| (e.name.clone(), e.value.clone()))
                        .collect(),
                    cwd,
                    output_limit: r.output_byte_limit.map(|l| l as usize),
                };
                // An approved permission covers exactly the command it showed, once.
                let granted = self.turn.as_mut().is_some_and(|t| {
                    match t
                        .granted_cmds
                        .iter()
                        .position(|c| runs_command(c, &r.command, &r.args))
                    {
                        Some(i) => {
                            t.granted_cmds.remove(i);
                            true
                        }
                        None => false,
                    }
                });
                let decided = self.cap_decides(crate::trust::cap::Axis::Exec);
                if decided == Some(tandem_proto::CapLevel::Deny) {
                    let _ = reply.send(Err(ErrorObject::new(
                        -32002,
                        "running commands is not allowed in this session",
                    )));
                    self.emit(AdapterEvent::Notice {
                        level: NoticeLevel::Warning,
                        message: crate::trust::cap::denied_notice(
                            crate::trust::cap::Axis::Exec,
                            &r.command,
                        ),
                    })
                    .await;
                    return;
                }
                let auto = match decided {
                    Some(level) => level == tandem_proto::CapLevel::Allow,
                    None => self.current_cap() >= RuntimeMode::Auto,
                };
                if granted || auto {
                    self.do_terminal(spec, reply);
                } else {
                    let line = std::iter::once(r.command.as_str())
                        .chain(r.args.iter().map(String::as_str))
                        .collect::<Vec<_>>()
                        .join(" ");
                    self.emit(AdapterEvent::RequestOpened {
                        key: NativeKey(key.clone()),
                        kind: RequestKind::Command,
                        title: "Run command".into(),
                        detail: Some(line),
                        options: decision_options(),
                        questions: vec![],
                        full_access_override: None,
                        item: None,
                        raw: None,
                    })
                    .await;
                    self.pending.insert(
                        key,
                        PendingRequest {
                            reply,
                            what: Pending::Terminal(spec),
                            title: "Run command".into(),
                        },
                    );
                }
            }
            "terminal/output" | "terminal/wait_for_exit" | "terminal/kill" | "terminal/release" => {
                let Some(tid) = params["terminalId"].as_str().map(str::to_owned) else {
                    let _ = reply.send(Err(ErrorObject::new(-32602, "terminalId missing")));
                    return;
                };
                let terms = self.terminals.clone();
                let method = method.to_owned();
                tokio::spawn(async move {
                    let r = terms
                        .handle(&method, json!({"terminalId": tid}))
                        .await
                        .map_err(acp_error);
                    let _ = reply.send(r);
                });
            }
            _ => {
                let _ = reply.send(Err(ErrorObject::method_not_found(method)));
            }
        }
    }

    fn do_write(
        &self,
        path: PathBuf,
        content: String,
        reply: oneshot::Sender<Result<Value, ErrorObject>>,
    ) {
        let confined = self.confined.clone();
        tokio::spawn(async move {
            let r = tokio::task::spawn_blocking(move || confined.write(&path, &content))
                .await
                .map_err(|e| ErrorObject::new(-32603, e.to_string()))
                .and_then(|r| r.map_err(|e| ErrorObject::new(-32002, e.to_string())))
                .map(|_| json!({}));
            let _ = reply.send(r);
        });
    }

    /// Runs an approved `terminal/create` on the daemon terminals. The command gets the agent's
    /// allowlisted environment with the request's variables on top, in the confined `cwd`.
    fn do_terminal(&self, spec: CreateSpec, reply: oneshot::Sender<Result<Value, ErrorObject>>) {
        let terms = self.terminals.clone();
        let params = spec.into_params(&self.init.terminal_env);
        tokio::spawn(async move {
            let r = terms
                .handle("terminal/create", params)
                .await
                .map_err(acp_error);
            let _ = reply.send(r);
        });
    }

    async fn permission(
        &mut self,
        key: String,
        params: Value,
        reply: oneshot::Sender<Result<Value, ErrorObject>>,
    ) {
        // v1 carries `toolCall`; v2 nests it under `subject`.
        let tool = if params["toolCall"].is_object() {
            params["toolCall"].clone()
        } else {
            params["subject"]["toolCall"].clone()
        };
        let options: Vec<acp::PermissionOption> = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| serde_json::from_value(o.clone()).ok())
            .collect();
        let tool_kind = tool["kind"].as_str().unwrap_or("other").to_owned();
        let paths: Vec<PathBuf> = tool["locations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l["path"].as_str().map(PathBuf::from))
            .collect();
        let command = command_line(&tool["rawInput"]);
        let in_turn = self.turn.is_some();
        let inside = (!paths.is_empty())
            .then(|| paths.iter().all(|p| self.confined.resolve(p, true).is_ok()));
        let root = self.confined.root().to_path_buf();
        let refs: Vec<&std::path::Path> = paths.iter().map(PathBuf::as_path).collect();
        let axis = crate::trust::cap::acp_axis(Some(&tool_kind), &refs, Some(&root), &root);
        // Reads, searches and thinking are not capped beyond the mode.
        let decided = (axis != crate::trust::cap::Axis::Free)
            .then(|| self.cap_decides(axis))
            .flatten();
        match decided {
            Some(tandem_proto::CapLevel::Deny) => {
                let opt = choose_option(self.quirks, &options, ApprovalDecision::Decline);
                let _ = reply.send(Ok(permission_response(opt)));
                self.emit(AdapterEvent::Notice {
                    level: NoticeLevel::Warning,
                    message: crate::trust::cap::denied_notice(axis, &tool_kind),
                })
                .await;
                return;
            }
            Some(tandem_proto::CapLevel::Allow) => {
                if let Some(opt) = choose_option(self.quirks, &options, ApprovalDecision::Accept) {
                    self.grant(&tool_kind, &paths, command.as_deref());
                    let _ = reply.send(Ok(permission_response(Some(opt))));
                    return;
                }
            }
            // Capped: anything else goes to the session's approvers, whatever the mode.
            Some(_) => {}
            None if auto_approves(self.current_cap(), &tool_kind, inside) => {
                if let Some(opt) = choose_option(self.quirks, &options, ApprovalDecision::Accept) {
                    self.grant(&tool_kind, &paths, command.as_deref());
                    let _ = reply.send(Ok(permission_response(Some(opt))));
                    return;
                }
            }
            None => {}
        }
        let title = tool["title"]
            .as_str()
            .or(params["title"].as_str())
            .unwrap_or("Permission requested")
            .to_owned();
        let detail = tool["rawInput"]
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                (!paths.is_empty()).then(|| {
                    paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
            });
        let item = tool["toolCallId"]
            .as_str()
            .map(|s| NativeKey(s.to_owned()))
            .filter(|k| self.open_items.contains_key(k));
        self.emit(AdapterEvent::RequestOpened {
            key: NativeKey(key.clone()),
            kind: request_kind_of(&tool_kind),
            title: title.clone(),
            detail,
            options: approval_options(self.quirks, &options),
            questions: vec![],
            full_access_override: (self.current_cap() == RuntimeMode::FullAccess)
                .then_some(FullAccessOverride::ProviderCheck),
            item,
            raw: Some(params.clone()),
        })
        .await;
        self.pending.insert(
            key,
            PendingRequest {
                reply,
                what: Pending::Permission {
                    options,
                    tool_kind,
                    paths,
                    command,
                    in_turn,
                },
                title,
            },
        );
    }

    fn grant(&mut self, tool_kind: &str, paths: &[PathBuf], command: Option<&str>) {
        let Some(t) = &mut self.turn else { return };
        match tool_kind {
            "execute" => {
                if let Some(c) = command {
                    t.granted_cmds.push(c.to_owned());
                }
            }
            "edit" | "delete" | "move" => {
                // Only worktree paths can be granted: fs/write_text_file resolves inside it.
                for p in paths {
                    if let Ok(resolved) = self.confined.resolve(p, true) {
                        t.granted_paths.insert(resolved);
                    }
                }
            }
            _ => {}
        }
    }

    async fn answer(&mut self, key: &str, answer: RequestAnswer) {
        let Some(p) = self.pending.remove(key) else {
            return; // already resolved or withdrawn
        };
        let (decision, feedback) = match answer {
            RequestAnswer::Approval { decision, feedback } => (decision, feedback),
            // A wrong-shaped answer approves nothing.
            _ => (ApprovalDecision::Cancel, None),
        };
        let accepted = matches!(
            decision,
            ApprovalDecision::Accept
                | ApprovalDecision::AcceptForSession
                | ApprovalDecision::AcceptAlways
        );
        match p.what {
            Pending::Permission {
                options,
                tool_kind,
                paths,
                command,
                ..
            } => {
                let opt = choose_option(self.quirks, &options, decision);
                if accepted && opt.is_some() {
                    self.grant(&tool_kind, &paths, command.as_deref());
                }
                let _ = p.reply.send(Ok(permission_response(opt)));
            }
            Pending::Write { path, content } => {
                if accepted {
                    self.do_write(path, content, p.reply);
                } else {
                    let _ = p
                        .reply
                        .send(Err(ErrorObject::new(-32002, "the user declined the write")));
                }
            }
            Pending::Terminal(spec) => {
                if accepted {
                    self.do_terminal(spec, p.reply);
                } else {
                    let _ = p.reply.send(Err(ErrorObject::new(
                        -32002,
                        "the user declined the command",
                    )));
                }
            }
        }
        // ACP has no steering: decline feedback follows as the next prompt.
        if !accepted && let Some(text) = feedback.filter(|f| !f.trim().is_empty()) {
            self.queue.push_front(TurnSpec {
                text: format!("I declined that request: {text}"),
                attachments: vec![],
                author: tandem_proto::Author {
                    principal: tandem_proto::PrincipalId::from_parts(0, [0; 10]),
                    kind: tandem_proto::AuthorKind::System,
                    name: None,
                },
                cap: self.current_cap(),
                interaction: self.interaction,
                turn_cap: None,
            });
        }
    }
}

fn decision_options() -> Vec<ApprovalOption> {
    vec![
        ApprovalOption {
            decision: ApprovalDecision::Accept,
            label: "Allow".into(),
            warning: None,
        },
        ApprovalOption {
            decision: ApprovalDecision::Decline,
            label: "Deny".into(),
            warning: None,
        },
    ]
}

/// The model catalog in a `session/new` (or `session/load`) answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionModels {
    /// Id of the stable `configOptions` entry of category "model", set through
    /// `session/set_config_option`; `None` means the unstable `session/set_model`.
    pub option_id: Option<String>,
    /// `currentValue` of that config option.
    pub option_current: Option<String>,
    /// `models.currentModelId` (unstable shape).
    pub current: Option<String>,
    pub models: Vec<ModelInfo>,
    /// The `configOptions` entry of category "thought_level" (Antigravity's "Thinking Level"):
    /// its id and advertised values. Every model then takes the efforts those values map to.
    pub effort_option: Option<(String, Vec<String>)>,
}

/// Effort values in agents' `thought_level` options, by tandem effort (first advertised wins).
fn effort_values(e: Effort) -> &'static [&'static str] {
    match e {
        Effort::Minimal => &["minimal", "low"],
        Effort::Low => &["low"],
        Effort::Medium => &["medium"],
        Effort::High => &["high"],
        Effort::Xhigh => &["xhigh", "extra", "max"],
        Effort::Max => &["max", "xhigh", "extra"],
    }
}

const ALL_EFFORTS: [Effort; 6] = [
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
    Effort::Max,
];

/// The advertised value for `e`, else the nearest lower effort's (an agent without "max"
/// gets its highest level below it).
pub fn thought_level(e: Effort, advertised: &[String]) -> Option<String> {
    let find = |e: Effort| {
        effort_values(e).iter().find_map(|v| {
            advertised
                .iter()
                .find(|a| a.eq_ignore_ascii_case(v))
                .cloned()
        })
    };
    ALL_EFFORTS
        .iter()
        .rev()
        .filter(|x| **x <= e)
        .find_map(|x| find(*x))
}

/// The tandem efforts an agent's `thought_level` values offer (each value once, by its own
/// name: "xhigh" is Xhigh, not Max).
pub fn efforts_of(advertised: &[String]) -> Vec<Effort> {
    ALL_EFFORTS
        .into_iter()
        .filter(|e| {
            effort_values(*e)
                .first()
                .is_some_and(|v| advertised.iter().any(|a| a.eq_ignore_ascii_case(v)))
                || (*e == Effort::Xhigh
                    && advertised.iter().any(|a| a.eq_ignore_ascii_case("extra")))
        })
        .collect()
}

/// The catalog id for the model a thread asks for. Threads carry ids, but a name is matched too:
/// a saved default can outlive the catalog it came from (agy renamed "Gemini Neon" to per-effort
/// ids such as "gemini-4-neon-high", labelled "Gemini Neon (High)"), and a model can be asked for
/// by a short name ("carbon"). In order: an exact label, the current model when it is a variant
/// of that name ("<name> (...)"), the one model whose id or label contains it. `None` when the
/// agent offers nothing by that name, or several models and no way to choose.
pub fn resolve_model(want: &str, models: &[ModelInfo], current: Option<&str>) -> Option<String> {
    if models.iter().any(|m| m.id == want) {
        return Some(want.to_owned());
    }
    if let Some(m) = models.iter().find(|m| m.label.eq_ignore_ascii_case(want)) {
        return Some(m.id.clone());
    }
    let w = want.to_ascii_lowercase();
    let variant = format!("{w} (");
    if let Some(m) = models.iter().find(|m| {
        Some(m.id.as_str()) == current && m.label.to_ascii_lowercase().starts_with(&variant)
    }) {
        return Some(m.id.clone());
    }
    let mut hits = models.iter().filter(|m| {
        m.id.to_ascii_lowercase().contains(&w) || m.label.to_ascii_lowercase().contains(&w)
    });
    match (hits.next(), hits.next()) {
        (Some(m), None) => Some(m.id.clone()),
        _ => None,
    }
}

/// Models: the stable `configOptions` (category "model") or the unstable `models`.
pub fn session_models(v: &Value) -> SessionModels {
    let mut out = SessionModels::default();
    for o in v["configOptions"].as_array().into_iter().flatten() {
        if o["category"] == "model" {
            out.option_id = o["id"].as_str().map(str::to_owned);
            out.models = o["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| Some(model_info(m["value"].as_str()?, m["name"].as_str())))
                .collect();
            out.option_current = o["currentValue"].as_str().map(str::to_owned);
        }
        if o["category"] == "thought_level"
            && let Some(id) = o["id"].as_str()
        {
            let values = o["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v["value"].as_str().map(str::to_owned))
                .collect();
            out.effort_option = Some((id.to_owned(), values));
        }
    }
    if out.models.is_empty()
        && let Some(list) = v["models"]["availableModels"].as_array()
    {
        out.models = list
            .iter()
            .filter_map(|m| Some(model_info(m["modelId"].as_str()?, m["name"].as_str())))
            .collect();
    }
    out.current = v["models"]["currentModelId"].as_str().map(str::to_owned);
    if let Some((_, values)) = &out.effort_option {
        let efforts = efforts_of(values);
        for m in &mut out.models {
            m.efforts = efforts.clone();
        }
    }
    out
}

pub fn model_info(id: &str, name: Option<&str>) -> ModelInfo {
    ModelInfo {
        id: id.to_owned(),
        label: name.unwrap_or(id).to_owned(),
        efforts: vec![],
        default_effort: None,
        images: false,
    }
}

/// A prompt block for an attachment: an image block when the agent takes images, otherwise a
/// `resource_link` the agent can read (every agent must accept links).
pub fn attachment_block(path: &Path, images: bool) -> Value {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("attachment")
        .to_owned();
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    };
    if images
        && let Some(mime) = mime
        && let Ok(bytes) = std::fs::read(path)
    {
        use base64_engine::encode;
        return json!({"type": "image", "mimeType": mime, "data": encode(&bytes),
            "uri": format!("file://{}", path.display())});
    }
    json!({"type": "resource_link", "name": name, "uri": format!("file://{}", path.display())})
}

/// Minimal standard base64 (no extra dependency for one encoder).
mod base64_engine {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(b: &[u8]) -> String {
        let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
        for c in b.chunks(3) {
            let n = (c[0] as u32) << 16
                | (*c.get(1).unwrap_or(&0) as u32) << 8
                | *c.get(2).unwrap_or(&0) as u32;
            out.push(T[(n >> 18) as usize & 63] as char);
            out.push(T[(n >> 12) as usize & 63] as char);
            out.push(if c.len() > 1 {
                T[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if c.len() > 2 {
                T[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    #[cfg(test)]
    #[test]
    fn rfc4648_vectors() {
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"f"), "Zg==");
        assert_eq!(encode(b"fo"), "Zm8=");
        assert_eq!(encode(b"foo"), "Zm9v");
        assert_eq!(encode(b"foobar"), "Zm9vYmFy");
    }
}

fn acp_error(e: AcpError) -> ErrorObject {
    ErrorObject::new(e.code, e.message)
}

/// The agent by the name the app uses.
fn agent_display_name(agent: &str) -> &str {
    match agent {
        crate::harness::gemini::AGENT_ID => "Gemini",
        other => other,
    }
}

/// A turn's prompt ran into its 24 h bound: name the request that was left waiting, if any.
pub(super) fn prompt_timeout_message(agent: &str, waiting: Option<&str>) -> String {
    match waiting {
        Some(title) => format!(
            "No one answered \"{title}\" within 24 hours, so the turn stopped. Send a message to continue."
        ),
        None => format!(
            "{agent} did not finish the turn within 24 hours, so it was stopped. Send a message to continue."
        ),
    }
}

/// What a thread shows when its agent refuses to start a session for want of sign-in: the
/// harness by the name the app uses, and what to do. The UI keys its "Open Accounts" button on
/// "signed out".
pub(crate) fn signed_out_message(agent: &str) -> String {
    let name = agent_display_name(agent);
    format!(
        "{name} is signed out on this machine. Sign it in again under Settings → Accounts, \
         then send your message again."
    )
}
