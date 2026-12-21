//! One live Claude session: NDJSON frames in, [`AdapterEvent`]s out (R1 §3–§7).
//!
//! The driver is a single event loop over (a) frames read from the CLI, (b) commands from the
//! actor and (c) deadlines. It never awaits a control reply inline: every request it sends is
//! remembered in `controls` and its reply is handled when the frame arrives, so replies can
//! never deadlock behind unread output. The one ordering constraint — `set_permission_mode`
//! must be confirmed before a turn's `user` frame (the turn cap, SPEC §10.3) — is a short
//! "blocked" state during which later commands wait in `deferred`.
//!
//! Design after T3 Code (MIT) `apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts`:
//! steering with `priority:"next"` (~15479), held results while a steer is pending (~13366),
//! wake turns (~6790), interrupt denial text (~13775), usage classification (~5311, ~5509).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jsonl_rpc::{ChildIo, ExitInfo, Grace, Line, LineReader, LineSender, LineWriter, Signal};
use serde_json::{Map, Value, json};
use tandem_proto::{
    ApprovalDecision, ApprovalOption, CommandInfo, Effort, ElicitationAction, FullAccessOverride,
    InteractionMode, ItemKind, ItemMeta, ItemStatus, ModelInfo, NoticeLevel, Question,
    QuestionOption, RequestAnswer, RequestKind, RuntimeMode,
};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::spawn::{effort_flag, from_permission_mode, permission_mode};
use super::usage::{self, TurnSignals};
use crate::harness::{
    AdapterEvent, Caps, NativeKey, SessionCommand, SessionEnd, TurnOutcome, TurnSpec,
};

/// Receives every line in both directions, in causal order (fixture recording).
pub trait Tap: Send + Sync {
    fn inbound(&self, line: &[u8]);
    fn outbound(&self, frame: &Value);
}

/// Mints request ids and message uuids. `prefix` is random per session in production and
/// fixed in replays, so recorded transcripts match byte for byte.
#[derive(Debug)]
pub struct Ids {
    prefix: String,
    n: AtomicU64,
}

impl Ids {
    pub fn random() -> Self {
        let mut b = [0u8; 4];
        // Uniqueness per session process is all Claude needs; a time/pid mix is enough.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            ^ (u128::from(std::process::id()) << 64);
        for (i, x) in b.iter_mut().enumerate() {
            *x = (seed >> (i * 13)) as u8 ^ (seed >> (64 + i * 7)) as u8;
        }
        Self::fixed(&b.iter().map(|x| format!("{x:02x}")).collect::<String>())
    }

    /// `prefix` is 8 hex digits.
    pub fn fixed(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            n: AtomicU64::new(1),
        }
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn request_id(&self) -> String {
        format!(
            "tdm-{}-{}",
            self.prefix,
            self.n.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// A v4-shaped uuid for `user` frames.
    pub fn uuid(&self) -> String {
        format!(
            "{}-0000-4000-8000-{:012x}",
            self.prefix,
            self.n.fetch_add(1, Ordering::Relaxed)
        )
    }
}

#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub max_line: usize,
    pub init_timeout: Duration,
    /// Deadline for the pre-turn `set_permission_mode` reply.
    pub mode_timeout: Duration,
    /// A second Stop this long after the first kills the process group (R1 §6.2).
    pub force_stop_after: Duration,
    pub grace: Grace,
    /// Ask `get_usage` after initialize and after each turn (subscription meters).
    pub fetch_usage: bool,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            max_line: jsonl_rpc::CLAUDE_MAX_LINE,
            init_timeout: Duration::from_secs(120),
            mode_timeout: Duration::from_secs(15),
            force_stop_after: Duration::from_secs(10),
            grace: Grace::default(),
            fetch_usage: true,
        }
    }
}

/// Called once with the model catalog and slash commands from `initialize`.
pub type OnStarted = Box<dyn FnOnce(&[ModelInfo], &[CommandInfo]) + Send + Sync>;

/// What a session starts with.
pub struct SessionInit {
    pub session_id: String,
    pub model: Option<String>,
    pub mode: RuntimeMode,
    pub interaction: InteractionMode,
    pub caps: Caps,
    pub ids: Ids,
    pub tap: Option<Arc<dyn Tap>>,
    /// Stream offset just past the last processed stdout line (for shim re-attach).
    pub offset: Arc<AtomicU64>,
    /// Called with the initialize reply's models and commands (the harness caches them).
    pub on_started: Option<OnStarted>,
    /// Files to delete when the session ends (the 0600 MCP config).
    pub cleanup: Vec<std::path::PathBuf>,
    /// Emitted once after `SessionStarted` (e.g. the managed-MCP warning).
    pub notices: Vec<(NoticeLevel, String)>,
    /// The user-level `settings.json` tandem writes "always allow" rules to for Claude: set
    /// for a shadow home, whose `settings.json` links to the shared one and which Claude
    /// refuses to write through. `None`: Claude writes `userSettings` itself.
    pub user_settings: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for SessionInit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionInit")
            .field("session_id", &self.session_id)
            .field("model", &self.model)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

/// Runs the session to completion over `io`, reading commands from and writing events to
/// `end`. Ends with `AdapterEvent::Exited`.
pub async fn run(io: ChildIo, end: SessionEnd, init: SessionInit, opts: SessionOptions) {
    let ChildIo {
        stdout,
        stdin,
        stderr,
        exit,
        control,
        stdout_offset,
    } = io;
    let (out, _writer) = LineWriter::spawn(stdin, 256);
    let (frames_tx, frames_rx) = mpsc::unbounded_channel::<Inbound>();
    let tap = init.tap.clone();
    let offset = init.offset.clone();
    let max_line = opts.max_line;
    tokio::spawn(async move {
        let mut reader = LineReader::with_offset(stdout, max_line, stdout_offset);
        loop {
            match reader.next_line().await {
                Ok(Some(Line::Data(bytes))) => {
                    if let Some(tap) = &tap {
                        tap.inbound(&bytes);
                    }
                    let parsed = serde_json::from_slice::<Value>(&bytes);
                    let at = reader.offset();
                    match parsed {
                        Ok(v) => {
                            if frames_tx.send(Inbound::Frame(v, at)).is_err() {
                                return;
                            }
                        }
                        // The SDK logs and skips non-JSON stdout (R1 §1).
                        Err(_) => {
                            tracing::debug!("claude: non-JSON stdout line skipped");
                            offset.store(at, Ordering::Release);
                        }
                    }
                }
                Ok(Some(Line::Oversize { len, .. })) => {
                    tracing::warn!(len, "claude: oversize line dropped");
                }
                Ok(None) | Err(_) => break,
            }
        }
        let _ = frames_tx.send(Inbound::Eof);
    });

    let mut d = Driver::new(out, end.events, init, opts, control, exit, stderr);
    d.main(end.commands, frames_rx).await;
}

enum Inbound {
    /// A decoded frame and the stream offset just past it.
    Frame(Value, u64),
    Eof,
}

/// A control request we sent and are waiting on.
#[derive(Debug)]
enum Control {
    Initialize,
    /// The pre-turn mode switch; the turn is written when it succeeds.
    TurnMode {
        turn: TurnSpec,
        mode: String,
    },
    /// M5: the pre-turn flag-layer permission rules of a capped turn (or their removal before
    /// an uncapped one); the mode switch follows when Claude confirms.
    TurnRules {
        turn: TurnSpec,
        capped: bool,
    },
    /// M5: the capped rules again, because `system/init` named native MCP servers the rules
    /// in force do not cover yet.
    RulesRefresh,
    SetMode {
        mode: String,
    },
    SetModel,
    ApplyEffort,
    Interrupt,
    StopTask {
        task_id: String,
    },
    GetUsage,
}

/// What the actor asked for that a can_use_tool request needs to answer it.
#[derive(Debug, Clone)]
struct OpenRequest {
    input: Value,
    tool_use_id: Option<String>,
    suggestions: Vec<Value>,
    kind: RequestKind,
    questions: Vec<Question>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    Tool,
}

#[derive(Debug)]
struct Block {
    kind: BlockKind,
    key: NativeKey,
    /// The complete `assistant` frame for this block has been seen.
    finished: bool,
}

#[derive(Debug, Default)]
struct Turn {
    /// `user` frames of this turn whose result has not arrived yet.
    pending_uuids: HashSet<String>,
    signals: TurnSignals,
    interrupt_at: Option<Instant>,
    /// `uuid` of the newest main-loop `assistant` frame: the turn's id, the cursor
    /// `--resume-session-at` cuts the transcript after.
    last_assistant: Option<String>,
}

struct Driver {
    out: LineSender,
    events: mpsc::Sender<AdapterEvent>,
    tap: Option<Arc<dyn Tap>>,
    ids: Ids,
    opts: SessionOptions,
    control: Arc<dyn jsonl_rpc::ProcessControl>,
    exit: jsonl_rpc::ExitWatch,
    stderr: jsonl_rpc::StderrTail,
    offset: Arc<AtomicU64>,

    session_id: String,
    model: Option<String>,
    mode: RuntimeMode,
    interaction: InteractionMode,
    caps: Caps,
    /// Claude's current permission mode as last confirmed.
    applied_mode: Option<String>,
    on_started: Option<OnStarted>,
    cleanup: Vec<std::path::PathBuf>,
    notices: Vec<(NoticeLevel, String)>,
    user_settings: Option<std::path::PathBuf>,

    controls: HashMap<String, Control>,
    /// Commands wait here while `blocked` names the reply they depend on.
    blocked: Option<(String, Instant)>,
    deferred: VecDeque<SessionCommand>,

    turn: Option<Turn>,
    compacting: bool,
    held_steers: Vec<TurnSpec>,
    /// Content blocks per assistant message id, by block index.
    blocks: HashMap<String, Vec<(u64, Block)>>,
    /// Current message id per stream (`parent_tool_use_id`, `None` = main loop).
    streams: HashMap<Option<String>, String>,
    /// Tool items still open, by tool_use id.
    open_tools: HashSet<String>,
    /// Tool uses we denied (their results complete as `Declined`).
    denied_tools: HashSet<String>,
    /// Background tasks with an open item.
    open_tasks: HashSet<String>,
    requests: HashMap<String, OpenRequest>,
    closing: bool,
    /// `ResumeNotFound` was reported (once is enough).
    resume_missing: bool,
    // ---- M5 trust (per-turn cap, SPEC §10.3)
    /// The running turn's per-axis cap (`None`: uncapped owner turn) and its effective mode.
    turn_cap: Option<tandem_proto::TurnCap>,
    turn_mode: RuntimeMode,
    /// Claude's working directory (the worktree), from `system/init`.
    cwd: Option<std::path::PathBuf>,
    /// Whether the capped-turn rules ([`crate::trust::cap::claude_flag_settings`]) are in
    /// Claude's flag settings layer now.
    rules_capped: bool,
    /// Native MCP servers Claude reported loading (`system/init`), and those the capped rules
    /// in force cover ([`crate::trust::cap::claude_flag_settings`]).
    mcp_servers: Vec<String>,
    rules_servers: Vec<String>,
}

impl Driver {
    fn new(
        out: LineSender,
        events: mpsc::Sender<AdapterEvent>,
        init: SessionInit,
        opts: SessionOptions,
        control: Arc<dyn jsonl_rpc::ProcessControl>,
        exit: jsonl_rpc::ExitWatch,
        stderr: jsonl_rpc::StderrTail,
    ) -> Self {
        Self {
            out,
            events,
            tap: init.tap,
            ids: init.ids,
            opts,
            control,
            exit,
            stderr,
            offset: init.offset,
            session_id: init.session_id,
            model: init.model,
            mode: init.mode,
            turn_cap: None,
            turn_mode: init.mode,
            cwd: None,
            rules_capped: false,
            mcp_servers: Vec::new(),
            rules_servers: Vec::new(),
            interaction: init.interaction,
            caps: init.caps,
            applied_mode: Some(permission_mode(init.mode, init.interaction).to_string()),
            on_started: init.on_started,
            cleanup: init.cleanup,
            notices: init.notices,
            user_settings: init.user_settings,
            controls: HashMap::new(),
            blocked: None,
            deferred: VecDeque::new(),
            turn: None,
            compacting: false,
            held_steers: Vec::new(),
            blocks: HashMap::new(),
            streams: HashMap::new(),
            open_tools: HashSet::new(),
            denied_tools: HashSet::new(),
            open_tasks: HashSet::new(),
            requests: HashMap::new(),
            closing: false,
            resume_missing: false,
        }
    }

    async fn main(
        &mut self,
        mut commands: mpsc::Receiver<SessionCommand>,
        mut frames: mpsc::UnboundedReceiver<Inbound>,
    ) {
        let init_id = self
            .request(
                Control::Initialize,
                json!({"subtype": "initialize",
                "perTaskStopAffordance": true,
                "promptSuggestions": false}),
            )
            .await;
        self.blocked = Some((init_id, Instant::now() + self.opts.init_timeout));
        let mut commands_open = true;
        loop {
            // Drain deferred commands once unblocked.
            while self.blocked.is_none() {
                match self.deferred.pop_front() {
                    Some(cmd) => self.command(cmd).await,
                    None => break,
                }
            }
            let deadline = self.next_deadline();
            tokio::select! {
                biased;
                frame = frames.recv() => match frame {
                    Some(Inbound::Frame(v, at)) => {
                        self.frame(v).await;
                        self.offset.store(at, Ordering::Release);
                    }
                    Some(Inbound::Eof) | None => break,
                },
                cmd = commands.recv(), if commands_open => match cmd {
                    Some(cmd) if self.blocked.is_some() => self.deferred.push_back(cmd),
                    Some(cmd) => self.command(cmd).await,
                    None if crate::harness::daemon_exiting() => {
                        // The daemon is exiting: leave the CLI to its shim, which keeps it
                        // running for the next daemon to re-attach (SPEC §4.4).
                        return;
                    }
                    None => {
                        // The actor dropped its handle: close gracefully.
                        commands_open = false;
                        self.close();
                    }
                },
                _ = sleep_until(deadline), if deadline.is_some() => self.on_deadline().await,
            }
        }
        self.finish().await;
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.blocked.as_ref().map(|(_, at)| *at)
    }

    async fn on_deadline(&mut self) {
        let Some((id, _)) = self.blocked.take() else {
            return;
        };
        match self.controls.remove(&id) {
            Some(Control::Initialize) => {
                self.emit(AdapterEvent::Error {
                    message: format!(
                        "Claude did not answer initialize within {:?}{}",
                        self.opts.init_timeout,
                        self.stderr_suffix()
                    ),
                    will_retry: false,
                })
                .await;
                let _ = self.control.signal(Signal::Terminate);
            }
            Some(Control::TurnMode { .. }) => {
                self.emit(AdapterEvent::TurnCompleted {
                    outcome: TurnOutcome::Failed {
                        message: "Claude did not confirm the turn's permission mode".into(),
                    },
                })
                .await;
            }
            Some(Control::TurnRules { .. }) => {
                self.emit(AdapterEvent::TurnCompleted {
                    outcome: TurnOutcome::Failed {
                        message: "Claude did not confirm the turn's permission rules".into(),
                    },
                })
                .await;
            }
            _ => {}
        }
    }

    // ---- output helpers ---------------------------------------------------------------

    async fn emit(&self, e: AdapterEvent) {
        let _ = self.events.send(e).await;
    }

    async fn write(&self, frame: Value) {
        if let Some(tap) = &self.tap {
            tap.outbound(&frame);
        }
        // A closed writer means the CLI is gone; the reader's EOF reports it.
        let _ = self.out.send_json(&frame).await;
    }

    async fn request(&mut self, kind: Control, body: Value) -> String {
        let id = self.ids.request_id();
        self.controls.insert(id.clone(), kind);
        self.write(json!({"type": "control_request", "request_id": id, "request": body}))
            .await;
        id
    }

    async fn respond_ok(&self, request_id: &str, response: Value) {
        self.write(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": request_id, "response": response}}))
            .await;
    }

    async fn respond_err(&self, request_id: &str, error: &str) {
        self.write(json!({"type": "control_response", "response": {
            "subtype": "error", "request_id": request_id, "error": error}}))
            .await;
    }

    fn stderr_suffix(&self) -> String {
        self.stderr
            .error_line()
            .map(|l| format!(": {l}"))
            .unwrap_or_default()
    }

    // ---- commands ---------------------------------------------------------------------

    async fn command(&mut self, cmd: SessionCommand) {
        if self.closing && !matches!(cmd, SessionCommand::Close) {
            return;
        }
        match cmd {
            SessionCommand::SendTurn(turn) => self.start_turn(turn, false).await,
            SessionCommand::Steer(turn) => {
                if self.turn.is_none() {
                    // Nothing to steer into: it is an ordinary turn.
                    self.start_turn(turn, false).await;
                } else if self.compacting {
                    // `priority:"next"` during auto-compaction restarts it (T3 #25796).
                    self.held_steers.push(turn);
                } else {
                    self.start_turn(turn, true).await;
                }
            }
            SessionCommand::Interrupt { cancel_queued } => self.interrupt(cancel_queued).await,
            SessionCommand::Answer { key, answer } => self.answer(key, answer).await,
            SessionCommand::SetModel { model, effort } => {
                self.request(
                    Control::SetModel,
                    json!({"subtype": "set_model", "model": model}),
                )
                .await;
                if let Some(effort) = effort {
                    self.set_effort(effort).await;
                }
            }
            SessionCommand::SetMode { mode, interaction } => {
                self.mode = mode;
                self.interaction = interaction;
                let wanted = permission_mode(mode, interaction).to_string();
                // A running turn keeps its cap; the new mode applies from the next turn on
                // unless nothing is running.
                if self.turn.is_none() {
                    self.request(
                        Control::SetMode {
                            mode: wanted.clone(),
                        },
                        json!({"subtype": "set_permission_mode", "mode": wanted}),
                    )
                    .await;
                }
            }
            SessionCommand::StopTask { task_id } => {
                self.request(
                    Control::StopTask {
                        task_id: task_id.clone(),
                    },
                    json!({"subtype": "stop_task", "task_id": task_id}),
                )
                .await;
            }
            // `caps.rollback` is not set yet, so the actor never sends it (M4 handoff).
            SessionCommand::Rollback { .. } => {}
            SessionCommand::Close => self.close(),
        }
    }

    async fn set_effort(&mut self, effort: Effort) {
        // Session-scoped flag layer (verified live on 2.1.332: `get_settings` then reports
        // the new effortLevel).
        self.request(
            Control::ApplyEffort,
            json!({"subtype": "apply_flag_settings",
                   "settings": {"effortLevel": effort_flag(effort)}}),
        )
        .await;
    }

    /// Applies the turn cap (`set_permission_mode`, SPEC §10.3), then writes the `user` frame
    /// when Claude confirms. A steer into a running turn skips the mode switch: the daemon only
    /// allows it when the session is already at or below the steerer's cap.
    async fn start_turn(&mut self, turn: TurnSpec, steer: bool) {
        if steer {
            self.write_user(turn, true).await;
            return;
        }
        // M5: a capped turn first puts ask rules for every exec, network and write tool in
        // Claude's flag settings layer (ask rules beat allow rules from the user's, project's
        // and local settings) and turns hooks off (a PreToolUse hook could approve a tool
        // before the permission prompt tool is asked); the next uncapped turn removes them.
        let capped = turn.turn_cap.is_some();
        if capped != self.rules_capped || (capped && self.rules_servers != self.mcp_servers) {
            let servers = self.mcp_servers.clone();
            let id = self
                .request(
                    Control::TurnRules { turn, capped },
                    json!({"subtype": "apply_flag_settings",
                           "settings": crate::trust::cap::claude_flag_settings(capped, &servers)}),
                )
                .await;
            self.blocked = Some((id, Instant::now() + self.opts.mode_timeout));
            return;
        }
        self.send_turn_mode(turn).await;
    }

    /// The pre-turn `set_permission_mode`; the turn is written when Claude confirms it.
    async fn send_turn_mode(&mut self, turn: TurnSpec) {
        let capped = self.mode.capped(Some(turn.cap));
        let effective = self.caps.effective_mode(capped);
        // M5: a capped turn runs supervised so every exec, network and write request reaches
        // `can_use_tool`, where the cap's axes decide it.
        self.turn_cap = turn.turn_cap;
        self.turn_mode = effective;
        let native = crate::trust::cap::native_mode(turn.turn_cap.as_ref(), effective);
        let mode = permission_mode(native, turn.interaction).to_string();
        let id = self
            .request(
                Control::TurnMode {
                    turn,
                    mode: mode.clone(),
                },
                json!({"subtype": "set_permission_mode", "mode": mode}),
            )
            .await;
        self.blocked = Some((id, Instant::now() + self.opts.mode_timeout));
    }

    async fn write_user(&mut self, turn: TurnSpec, steer: bool) {
        let uuid = self.ids.uuid();
        let content = user_content(&turn);
        let mut frame = json!({
            "type": "user",
            "message": {"role": "user", "content": content},
            "parent_tool_use_id": null,
            "uuid": uuid,
            "origin": {"kind": "human"},
        });
        if steer {
            frame["priority"] = json!("next");
        }
        self.write(frame).await;
        match &mut self.turn {
            Some(t) if steer => {
                t.pending_uuids.insert(uuid);
            }
            _ => {
                let mut t = Turn::default();
                t.pending_uuids.insert(uuid.clone());
                self.turn = Some(t);
                self.emit(AdapterEvent::TurnStarted {
                    native_turn_id: Some(uuid),
                })
                .await;
            }
        }
    }

    async fn interrupt(&mut self, cancel_queued: bool) {
        let Some(turn) = self.turn.as_mut() else {
            // Stop is gated on a started turn; background tasks stop via stop_task.
            return;
        };
        turn.signals.interrupted = true;
        match turn.interrupt_at {
            Some(at) if at.elapsed() >= self.opts.force_stop_after => {
                self.emit(AdapterEvent::Notice {
                    level: NoticeLevel::Warning,
                    message: "Claude did not stop; terminating its process group".into(),
                })
                .await;
                let _ = self.control.signal(Signal::Terminate);
                return;
            }
            Some(_) => {}
            None => turn.interrupt_at = Some(Instant::now()),
        }
        self.held_steers.clear();
        self.request(
            Control::Interrupt,
            json!({"subtype": "interrupt", "cancel_queued": cancel_queued}),
        )
        .await;
        // Deny prompts the interrupt leaves open (T3 Adapter ~13775).
        let open: Vec<String> = self.requests.keys().cloned().collect();
        for id in open {
            if let Some(req) = self.requests.remove(&id) {
                let mut resp = json!({"behavior": "deny",
                    "message": "User cancelled tool execution.", "interrupt": true});
                if let Some(t) = &req.tool_use_id {
                    resp["toolUseID"] = json!(t);
                    self.denied_tools.insert(t.clone());
                }
                self.respond_ok(&id, resp).await;
                self.emit(AdapterEvent::RequestWithdrawn { key: NativeKey(id) })
                    .await;
            }
        }
    }

    async fn answer(&mut self, key: NativeKey, answer: RequestAnswer) {
        let Some(req) = self.requests.remove(&key.0) else {
            self.emit(AdapterEvent::Notice {
                level: NoticeLevel::Warning,
                message: format!("answer for unknown or settled request {}", key.0),
            })
            .await;
            return;
        };
        let response = match (&req.kind, answer) {
            (RequestKind::McpElicitation, RequestAnswer::Elicitation { action, content }) => {
                let action = match action {
                    ElicitationAction::Accept => "accept",
                    ElicitationAction::Decline => "decline",
                    ElicitationAction::Cancel => "cancel",
                };
                let mut r = json!({"action": action});
                if let Some(c) = content {
                    r["content"] = c;
                }
                r
            }
            (RequestKind::McpElicitation, _) => json!({"action": "decline"}),
            (RequestKind::UserInput, RequestAnswer::Input { answers, .. }) => {
                let mut map = Map::new();
                for q in &req.questions {
                    let v = answers.get(&q.id).cloned().unwrap_or(Value::Null);
                    let text = match v {
                        Value::String(s) => s,
                        Value::Array(items) => items
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", "),
                        Value::Null => continue,
                        other => other.to_string(),
                    };
                    map.insert(q.prompt.clone(), Value::String(text));
                }
                let mut input = req.input.clone();
                if let Value::Object(o) = &mut input {
                    o.insert("answers".into(), Value::Object(map));
                }
                allow(&req, input, None)
            }
            (_, RequestAnswer::Approval { decision, feedback }) => match decision {
                ApprovalDecision::Accept => allow(&req, req.input.clone(), None),
                ApprovalDecision::AcceptForSession | ApprovalDecision::AcceptAlways => {
                    let session_only = decision == ApprovalDecision::AcceptForSession;
                    let through_tandem = self.user_settings.is_some();
                    if !session_only && let Some(path) = &self.user_settings {
                        let user: Vec<Value> = req
                            .suggestions
                            .iter()
                            .filter(|s| {
                                s.get("destination").and_then(Value::as_str) == Some("userSettings")
                            })
                            .cloned()
                            .collect();
                        let saved = if user.is_empty() {
                            Ok(())
                        } else {
                            let path = path.clone();
                            tokio::task::spawn_blocking(move || apply_user_rules(&path, &user))
                                .await
                                .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
                        };
                        if let Err(e) = saved {
                            self.notice(
                                NoticeLevel::Warning,
                                format!(
                                    "could not save the rule to your Claude user settings ({e}); \
                                     it applies to this session only"
                                ),
                            )
                            .await;
                        }
                    }
                    let updates =
                        rewrite_permission_updates(&req.suggestions, session_only, through_tandem);
                    allow(&req, req.input.clone(), Some(updates))
                }
                ApprovalDecision::Decline | ApprovalDecision::Cancel => {
                    if let Some(t) = &req.tool_use_id {
                        self.denied_tools.insert(t.clone());
                    }
                    let message = feedback
                        .filter(|f| !f.trim().is_empty())
                        .unwrap_or_else(|| "The user declined this tool call.".into());
                    let mut r = json!({"behavior": "deny", "message": message,
                        "interrupt": decision == ApprovalDecision::Cancel,
                        "decisionClassification": "user_reject"});
                    if let Some(t) = &req.tool_use_id {
                        r["toolUseID"] = json!(t);
                    }
                    r
                }
            },
            // An answer of the wrong shape declines rather than guessing.
            (_, _) => json!({"behavior": "deny", "message": "The user declined this request."}),
        };
        self.respond_ok(&key.0, response).await;
    }

    fn close(&mut self) {
        if self.closing {
            return;
        }
        self.closing = true;
        // stdin EOF is the only graceful end (R1 §2.4, R2 C.5.1): never kill a CLI that may
        // be refreshing its OAuth token.
        self.out.close();
        let control = self.control.clone();
        let mut exit = self.exit.clone();
        let grace = self.opts.grace;
        tokio::spawn(async move {
            jsonl_rpc::shutdown_gracefully(control.as_ref(), &mut exit, grace).await;
        });
    }

    // ---- frames -----------------------------------------------------------------------

    async fn frame(&mut self, v: Value) {
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "control_response" => self.control_response(&v).await,
            "control_request" => self.control_request(&v).await,
            "control_cancel_request" => {
                if let Some(id) = v.get("request_id").and_then(Value::as_str)
                    && self.requests.remove(id).is_some()
                {
                    self.emit(AdapterEvent::RequestWithdrawn {
                        key: NativeKey(id.into()),
                    })
                    .await;
                }
            }
            "stream_event" => self.stream_event(&v).await,
            "assistant" => self.assistant(&v).await,
            "user" => self.user_frame(&v).await,
            "result" => self.result(&v).await,
            "system" => self.system(&v).await,
            "rate_limit_event" => {
                if let Some(info) = v.get("rate_limit_info") {
                    self.rate_limit_info(info).await;
                }
            }
            "conversation_reset" => {
                if let Some(id) = v.get("new_conversation_id").and_then(Value::as_str) {
                    self.session_id = id.to_string();
                }
                self.emit(AdapterEvent::Notice {
                    level: NoticeLevel::Info,
                    message: "Claude started a new conversation (/clear)".into(),
                })
                .await;
            }
            // keep_alive, command_lifecycle, tool_progress, prompt_suggestion, ... (the set
            // grows; unknown types are ignored, R1 §1).
            _ => {}
        }
    }

    async fn control_response(&mut self, v: &Value) {
        let Some(resp) = v.get("response") else {
            return;
        };
        let Some(id) = resp.get("request_id").and_then(Value::as_str) else {
            return;
        };
        let ok = resp.get("subtype").and_then(Value::as_str) == Some("success");
        let body = resp.get("response").cloned().unwrap_or(Value::Null);
        let error = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_string();
        let Some(kind) = self.controls.remove(id) else {
            return;
        };
        if self.blocked.as_ref().is_some_and(|(b, _)| b == id) {
            self.blocked = None;
        }
        match kind {
            Control::Initialize => {
                if ok {
                    self.initialized(&body).await;
                } else {
                    self.emit(AdapterEvent::Error {
                        message: format!("Claude initialize failed: {error}"),
                        will_retry: false,
                    })
                    .await;
                    self.close();
                }
            }
            Control::TurnMode { turn, mode } => {
                if ok {
                    self.mode_confirmed(&mode).await;
                    self.write_user(turn, false).await;
                } else {
                    // Without the cap in force the turn must not run (SPEC §10.3).
                    self.emit(AdapterEvent::TurnCompleted {
                        outcome: TurnOutcome::Failed {
                            message: format!(
                                "could not apply the turn's permission mode {mode}: {error}"
                            ),
                        },
                    })
                    .await;
                }
            }
            Control::RulesRefresh => {
                if !ok {
                    // A native MCP server without its ask rule in a capped turn: stop the
                    // turn rather than let an owner allow rule run it unasked.
                    self.notice(
                        NoticeLevel::Warning,
                        format!("could not extend the shared-turn rules to MCP servers: {error}"),
                    )
                    .await;
                    self.interrupt(false).await;
                }
            }
            Control::TurnRules { turn, capped } => {
                if ok {
                    self.rules_capped = capped;
                    self.rules_servers = if capped {
                        self.mcp_servers.clone()
                    } else {
                        Vec::new()
                    };
                    self.send_turn_mode(turn).await;
                } else if capped {
                    // Without the rules the user's allow rules could run tools unasked.
                    self.emit(AdapterEvent::TurnCompleted {
                        outcome: TurnOutcome::Failed {
                            message: format!(
                                "could not apply the turn's permission rules: {error}"
                            ),
                        },
                    })
                    .await;
                } else {
                    // The capped rules stay: the owner is asked more, never less.
                    self.notice(
                        NoticeLevel::Warning,
                        format!("could not remove the shared-turn permission rules: {error}"),
                    )
                    .await;
                    self.send_turn_mode(turn).await;
                }
            }
            Control::SetMode { mode } => {
                if ok {
                    self.mode_confirmed(&mode).await;
                } else {
                    self.notice(
                        NoticeLevel::Warning,
                        format!("mode change refused: {error}"),
                    )
                    .await;
                }
            }
            Control::SetModel => {
                if ok {
                    if let Some(m) = body.get("model").and_then(Value::as_str) {
                        self.model = Some(m.to_string());
                        self.emit(AdapterEvent::ModelChanged { model: m.into() })
                            .await;
                    }
                } else {
                    self.notice(
                        NoticeLevel::Warning,
                        format!("model change refused: {error}"),
                    )
                    .await;
                }
            }
            Control::ApplyEffort => {
                if !ok {
                    self.notice(
                        NoticeLevel::Warning,
                        format!("effort change refused: {error}"),
                    )
                    .await;
                }
            }
            Control::Interrupt => {
                if !ok {
                    self.notice(NoticeLevel::Warning, format!("interrupt refused: {error}"))
                        .await;
                }
            }
            Control::StopTask { task_id } => {
                if !ok {
                    self.notice(
                        NoticeLevel::Warning,
                        format!("could not stop task {task_id}: {error}"),
                    )
                    .await;
                }
            }
            Control::GetUsage => {
                if ok && let Some(windows) = usage::windows_from_get_usage(&body) {
                    self.emit(AdapterEvent::RateLimits { windows }).await;
                }
            }
        }
    }

    async fn notice(&self, level: NoticeLevel, message: String) {
        self.emit(AdapterEvent::Notice { level, message }).await;
    }

    async fn mode_confirmed(&mut self, mode: &str) {
        if self.applied_mode.as_deref() != Some(mode) {
            self.applied_mode = Some(mode.to_string());
            if let Some((m, _)) = from_permission_mode(mode) {
                self.emit(AdapterEvent::ModeChanged { mode: m }).await;
            }
        }
    }

    async fn initialized(&mut self, body: &Value) {
        let models = parse_models(body);
        let commands = parse_commands(body);
        if let Some(f) = self.on_started.take() {
            f(&models, &commands);
        }
        self.emit(AdapterEvent::SessionStarted {
            native_session_id: self.session_id.clone(),
            model: self.model.clone(),
            caps: self.caps.clone(),
            models,
            commands,
        })
        .await;
        for (level, message) in std::mem::take(&mut self.notices) {
            self.emit(AdapterEvent::Notice { level, message }).await;
        }
        if let Some(mode) = body.get("current_permission_mode").and_then(Value::as_str) {
            self.applied_mode = Some(mode.to_string());
        }
        // Prompts issued before we attached (re-attach after a daemon restart, R1 §3.1).
        if let Some(pending) = body
            .get("pending_permission_requests")
            .and_then(Value::as_array)
        {
            for p in pending.clone() {
                let id = p
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let req = p.get("request").cloned().unwrap_or(p.clone());
                if let Some(id) = id {
                    self.can_use_tool(&id, &req).await;
                }
            }
        }
        if self.opts.fetch_usage {
            self.request(
                Control::GetUsage,
                json!({"subtype": "get_usage", "skip_behaviors": true}),
            )
            .await;
        }
    }

    async fn control_request(&mut self, v: &Value) {
        let Some(id) = v.get("request_id").and_then(Value::as_str) else {
            return;
        };
        let req = v.get("request").cloned().unwrap_or(Value::Null);
        match req.get("subtype").and_then(Value::as_str).unwrap_or("") {
            "can_use_tool" => self.can_use_tool(id, &req).await,
            "elicitation" => self.elicitation(id, &req).await,
            // We register no hooks, declare no in-process MCP servers and no dialog kinds;
            // everything else gets an error so the CLI never waits on us (R1 §3.3).
            other => {
                self.respond_err(id, &format!("unsupported_request: {other}"))
                    .await;
            }
        }
    }

    async fn can_use_tool(&mut self, id: &str, req: &Value) {
        if self.requests.contains_key(id) {
            // Duplicate delivery (initialize replay + live): render once.
            return;
        }
        self.ensure_turn().await;
        let tool = req
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let input = req.get("input").cloned().unwrap_or(json!({}));
        let tool_use_id = req
            .get("tool_use_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let suggestions = req
            .get("permission_suggestions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(cap) = self.turn_cap {
            use crate::trust::cap::{self, Axis};
            let cwd = self.cwd.clone().unwrap_or_default();
            let axis = cap::claude_axis(&tool, &input, self.cwd.as_deref(), &cwd);
            if axis != Axis::Free {
                let open = OpenRequest {
                    input: input.clone(),
                    tool_use_id: tool_use_id.clone(),
                    suggestions: Vec::new(),
                    kind: RequestKind::Permission,
                    questions: Vec::new(),
                };
                match cap::decide(&cap, self.turn_mode, axis) {
                    tandem_proto::CapLevel::Allow => {
                        self.respond_ok(id, allow(&open, input, None)).await;
                        return;
                    }
                    tandem_proto::CapLevel::Deny => {
                        if let Some(t) = &tool_use_id {
                            self.denied_tools.insert(t.clone());
                        }
                        let mut r = json!({"behavior": "deny",
                            "message": format!("{tool} is not allowed in this session ({}).", axis.label()),
                            "decisionClassification": "user_reject"});
                        if let Some(t) = &tool_use_id {
                            r["toolUseID"] = json!(t);
                        }
                        self.respond_ok(id, r).await;
                        self.notice(NoticeLevel::Warning, cap::denied_notice(axis, &tool))
                            .await;
                        return;
                    }
                    tandem_proto::CapLevel::Ask => {}
                }
            }
        }
        let s = |k: &str| req.get(k).and_then(Value::as_str).map(str::to_owned);
        let (kind, questions) = match tool.as_str() {
            "AskUserQuestion" => (RequestKind::UserInput, parse_questions(&input)),
            "Bash" | "BashOutput" => (RequestKind::Command, vec![]),
            "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => (RequestKind::FileChange, vec![]),
            "Read" | "Glob" | "Grep" | "LS" => (RequestKind::FileRead, vec![]),
            _ => (RequestKind::Permission, vec![]),
        };
        let title = s("title")
            .or_else(|| s("display_name"))
            .unwrap_or_else(|| default_title(&tool, &input));
        let detail = match tool.as_str() {
            "ExitPlanMode" => input.get("plan").and_then(Value::as_str).map(str::to_owned),
            _ => s("description").or_else(|| s("decision_reason")),
        };
        let mut options = Vec::new();
        if kind != RequestKind::UserInput {
            let no_always = req
                .get("suppress_always_allow_rule")
                .and_then(Value::as_bool)
                == Some(true);
            options.push(ApprovalOption {
                decision: ApprovalDecision::Accept,
                label: if tool == "ExitPlanMode" {
                    "Approve plan".into()
                } else {
                    "Allow once".into()
                },
                warning: None,
            });
            if !suggestions.is_empty() && !no_always {
                options.push(ApprovalOption {
                    decision: ApprovalDecision::AcceptForSession,
                    label: "Allow for this session".into(),
                    warning: None,
                });
                options.push(ApprovalOption {
                    decision: ApprovalDecision::AcceptAlways,
                    label: suggestion_label(&suggestions),
                    warning: None,
                });
            }
            options.push(ApprovalOption {
                decision: ApprovalDecision::Decline,
                label: "Deny".into(),
                warning: None,
            });
        }
        let full_access_override = (self.applied_mode.as_deref() == Some("bypassPermissions"))
            .then(
                || match req.get("decision_reason_type").and_then(Value::as_str) {
                    Some("rule") => FullAccessOverride::AskRule,
                    _ => FullAccessOverride::ProviderCheck,
                },
            );
        self.requests.insert(
            id.to_string(),
            OpenRequest {
                input,
                tool_use_id: tool_use_id.clone(),
                suggestions,
                kind,
                questions: questions.clone(),
            },
        );
        self.emit(AdapterEvent::RequestOpened {
            key: NativeKey(id.into()),
            kind,
            title,
            detail,
            options,
            questions,
            full_access_override,
            item: tool_use_id.map(NativeKey),
            raw: Some(req.clone()),
        })
        .await;
    }

    async fn elicitation(&mut self, id: &str, req: &Value) {
        let s = |k: &str| req.get(k).and_then(Value::as_str).map(str::to_owned);
        self.requests.insert(
            id.to_string(),
            OpenRequest {
                input: req.clone(),
                tool_use_id: None,
                suggestions: vec![],
                kind: RequestKind::McpElicitation,
                questions: vec![],
            },
        );
        let server = s("mcp_server_name").unwrap_or_else(|| "MCP server".into());
        self.emit(AdapterEvent::RequestOpened {
            key: NativeKey(id.into()),
            kind: RequestKind::McpElicitation,
            title: s("title").unwrap_or_else(|| format!("{server} asks for input")),
            detail: s("message").or_else(|| s("url")),
            options: vec![],
            questions: vec![],
            full_access_override: None,
            item: None,
            raw: Some(req.clone()),
        })
        .await;
    }

    /// Output with no turn of ours running starts a wake turn (background work finished and
    /// Claude continued on its own, R1 §6.4).
    async fn ensure_turn(&mut self) {
        if self.turn.is_none() {
            self.turn = Some(Turn::default());
            self.emit(AdapterEvent::TurnStarted {
                native_turn_id: None,
            })
            .await;
        }
    }

    async fn stream_event(&mut self, v: &Value) {
        let Some(ev) = v.get("event") else {
            return;
        };
        let parent = v
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(id) = ev.pointer("/message/id").and_then(Value::as_str) {
                    self.ensure_turn().await;
                    self.streams.insert(parent, id.to_string());
                }
            }
            "content_block_start" => {
                let Some(msg) = self.streams.get(&parent).cloned() else {
                    return;
                };
                let index = ev.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(cb) = ev.get("content_block") else {
                    return;
                };
                self.block_started(&msg, index, cb, parent.as_deref(), None)
                    .await;
            }
            "content_block_delta" => {
                let Some(msg) = self.streams.get(&parent) else {
                    return;
                };
                let index = ev.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(key) = self.blocks.get(msg).and_then(|bs| {
                    bs.iter()
                        .find(|(i, b)| *i == index && b.kind != BlockKind::Tool)
                        .map(|(_, b)| b.key.clone())
                }) else {
                    return;
                };
                let delta = ev.get("delta").cloned().unwrap_or(Value::Null);
                let text = match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => delta.get("text"),
                    Some("thinking_delta") => delta.get("thinking"),
                    _ => None,
                };
                if let Some(text) = text.and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    self.emit(AdapterEvent::TextDelta {
                        key,
                        text: text.to_string(),
                    })
                    .await;
                }
            }
            _ => {}
        }
    }

    /// Opens the item for one content block. `full` is the block from an `assistant` frame
    /// when there was no streaming start for it.
    async fn block_started(
        &mut self,
        msg: &str,
        index: u64,
        cb: &Value,
        parent: Option<&str>,
        full: Option<&Value>,
    ) -> Option<NativeKey> {
        let ty = cb.get("type").and_then(Value::as_str).unwrap_or("");
        let parent_key = parent.map(|p| NativeKey(p.to_string()));
        let (kind, item_kind, key, meta) = match ty {
            "text" => (
                BlockKind::Text,
                ItemKind::AssistantMessage,
                NativeKey(format!("{msg}#{index}")),
                ItemMeta::default(),
            ),
            "thinking" | "redacted_thinking" => (
                BlockKind::Thinking,
                ItemKind::Reasoning,
                NativeKey(format!("{msg}#{index}")),
                ItemMeta::default(),
            ),
            "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                let id = cb.get("id").and_then(Value::as_str)?.to_string();
                let name = cb.get("name").and_then(Value::as_str).unwrap_or("tool");
                let (item_kind, meta) = tool_meta(name, full.and_then(|b| b.get("input")));
                self.open_tools.insert(id.clone());
                (BlockKind::Tool, item_kind, NativeKey(id), meta)
            }
            _ => return None,
        };
        self.blocks.entry(msg.to_string()).or_default().push((
            index,
            Block {
                kind,
                key: key.clone(),
                finished: false,
            },
        ));
        self.emit(AdapterEvent::ItemStarted {
            key: key.clone(),
            kind: item_kind,
            meta,
            parent: parent_key,
            raw: None,
        })
        .await;
        Some(key)
    }

    async fn assistant(&mut self, v: &Value) {
        self.ensure_turn().await;
        let Some(message) = v.get("message") else {
            return;
        };
        let msg_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parent = v
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(err) = v.get("error").and_then(Value::as_str)
            && matches!(
                err,
                "authentication_failed" | "oauth_org_not_allowed" | "account_on_hold"
            )
            && let Some(t) = self.turn.as_mut()
        {
            t.signals.auth_error = Some(err.to_string());
        }
        if let Some(info) = v.pointer("/api_error_params/rate_limit_info") {
            self.rate_limit_info(info).await;
        }
        if parent.is_none()
            && let Some(uuid) = v.get("uuid").and_then(Value::as_str)
            && let Some(t) = self.turn.as_mut()
        {
            t.last_assistant = Some(uuid.to_owned());
        }
        let synthetic = message.get("model").and_then(Value::as_str) == Some("<synthetic>");
        let aborted = v.get("aborted").and_then(Value::as_bool) == Some(true);
        let content = message
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for block in &content {
            let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
            if synthetic && ty == "text" {
                // CLI notices and API errors (R1 §4.2).
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                self.notice(NoticeLevel::Warning, text.to_string()).await;
                continue;
            }
            let bkind = match ty {
                "text" => BlockKind::Text,
                "thinking" | "redacted_thinking" => BlockKind::Thinking,
                "tool_use" | "server_tool_use" | "mcp_tool_use" => BlockKind::Tool,
                _ => continue,
            };
            // Match the first unfinished streamed block of this kind (and id, for tools).
            let tool_id = block.get("id").and_then(Value::as_str);
            let found = self.blocks.get_mut(&msg_id).and_then(|bs| {
                bs.iter_mut()
                    .find(|(_, b)| {
                        !b.finished
                            && b.kind == bkind
                            && (bkind != BlockKind::Tool || Some(b.key.0.as_str()) == tool_id)
                    })
                    .map(|(_, b)| {
                        b.finished = true;
                        b.key.clone()
                    })
            });
            let key = match found {
                Some(k) => k,
                None => {
                    let index = self.blocks.get(&msg_id).map_or(0, |bs| bs.len() as u64);
                    let Some(k) = self
                        .block_started(&msg_id, index, block, parent.as_deref(), Some(block))
                        .await
                    else {
                        continue;
                    };
                    if let Some(bs) = self.blocks.get_mut(&msg_id)
                        && let Some((_, b)) = bs.last_mut()
                    {
                        b.finished = true;
                    }
                    k
                }
            };
            match bkind {
                BlockKind::Tool => {
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let (_, meta) = tool_meta(name, block.get("input"));
                    self.emit(AdapterEvent::ItemUpdated { key, meta }).await;
                }
                BlockKind::Text | BlockKind::Thinking => {
                    let text = block
                        .get(if bkind == BlockKind::Text {
                            "text"
                        } else {
                            "thinking"
                        })
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    self.emit(AdapterEvent::ItemCompleted {
                        key,
                        status: if aborted {
                            ItemStatus::Interrupted
                        } else {
                            ItemStatus::Completed
                        },
                        final_text: text,
                        raw: Some(v.clone()),
                    })
                    .await;
                }
            }
        }
    }

    async fn user_frame(&mut self, v: &Value) {
        if v.get("isReplay").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let Some(content) = v.pointer("/message/content").and_then(Value::as_array) else {
            return;
        };
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                continue;
            };
            if !self.open_tools.remove(id) {
                continue;
            }
            let is_error = block.get("is_error").and_then(Value::as_bool) == Some(true);
            let status = if self.denied_tools.remove(id) {
                ItemStatus::Declined
            } else if is_error {
                ItemStatus::Failed
            } else {
                ItemStatus::Completed
            };
            let raw = v
                .get("tool_use_result")
                .cloned()
                .unwrap_or_else(|| v.clone());
            self.emit(AdapterEvent::ItemCompleted {
                key: NativeKey(id.to_string()),
                status,
                final_text: Some(tool_result_text(block.get("content"))),
                raw: Some(raw),
            })
            .await;
        }
    }

    async fn system(&mut self, v: &Value) {
        let s = |k: &str| v.get(k).and_then(Value::as_str);
        match s("subtype").unwrap_or("") {
            "init" => {
                if let Some(cwd) = s("cwd") {
                    self.cwd = Some(std::path::PathBuf::from(cwd));
                }
                if let Some(m) = s("model")
                    && self.model.as_deref() != Some(m)
                {
                    self.model = Some(m.to_string());
                    self.emit(AdapterEvent::ModelChanged { model: m.into() })
                        .await;
                }
                if let Some(mode) = s("permissionMode") {
                    self.mode_confirmed(mode).await;
                }
                let mut servers: Vec<String> = v
                    .get("mcp_servers")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m.get("name").and_then(Value::as_str))
                    .filter(|n| *n != "tandem")
                    .map(str::to_owned)
                    .collect();
                servers.sort();
                servers.dedup();
                self.mcp_servers = servers;
                // The first capped turn's rules went out before Claude said what it loaded
                // (init follows the first message): cover the servers now, before the model
                // can ask for one of their tools.
                if self.rules_capped && self.rules_servers != self.mcp_servers {
                    self.rules_servers = self.mcp_servers.clone();
                    let settings =
                        crate::trust::cap::claude_flag_settings(true, &self.rules_servers);
                    self.request(
                        Control::RulesRefresh,
                        json!({"subtype": "apply_flag_settings", "settings": settings}),
                    )
                    .await;
                }
            }
            "status" => {
                if let Some(mode) = s("permissionMode") {
                    self.mode_confirmed(mode).await;
                }
                let compacting = s("status") == Some("compacting");
                if compacting && !self.compacting {
                    self.notice(NoticeLevel::Info, "Compacting the conversation".into())
                        .await;
                }
                let was = self.compacting;
                self.compacting = compacting;
                if was && !compacting {
                    for turn in std::mem::take(&mut self.held_steers) {
                        self.start_turn(turn, self.turn.is_some()).await;
                    }
                }
            }
            "compact_boundary" => {
                let pre = v
                    .pointer("/compact_metadata/pre_tokens")
                    .and_then(Value::as_u64);
                self.notice(
                    NoticeLevel::Info,
                    match pre {
                        Some(n) => format!("Conversation compacted ({n} tokens summarized)"),
                        None => "Conversation compacted".into(),
                    },
                )
                .await;
            }
            "api_retry" => {
                let attempt = v.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                let max = v.get("max_retries").and_then(Value::as_u64).unwrap_or(0);
                let err = s("error").unwrap_or("API error");
                self.emit(AdapterEvent::Error {
                    message: format!("{err} (retry {attempt}/{max})"),
                    will_retry: true,
                })
                .await;
            }
            "task_started" => {
                let Some(task_id) = s("task_id") else {
                    return;
                };
                self.open_tasks.insert(task_id.to_string());
                let kind = if v.get("subagent_type").is_some_and(|x| !x.is_null()) {
                    ItemKind::Subagent
                } else {
                    ItemKind::Command
                };
                self.emit(AdapterEvent::ItemStarted {
                    key: NativeKey(format!("task:{task_id}")),
                    kind,
                    meta: ItemMeta {
                        title: s("description").map(str::to_owned),
                        task_id: Some(task_id.to_string()),
                        ..ItemMeta::default()
                    },
                    parent: s("tool_use_id").map(|t| NativeKey(t.to_string())),
                    raw: Some(v.clone()),
                })
                .await;
            }
            "task_notification" => {
                let Some(task_id) = s("task_id") else {
                    return;
                };
                if !self.open_tasks.remove(task_id) {
                    return;
                }
                let status = match s("status") {
                    Some("completed") => ItemStatus::Completed,
                    Some("stopped") => ItemStatus::Interrupted,
                    _ => ItemStatus::Failed,
                };
                self.emit(AdapterEvent::ItemCompleted {
                    key: NativeKey(format!("task:{task_id}")),
                    status,
                    final_text: s("summary").map(str::to_owned),
                    raw: Some(v.clone()),
                })
                .await;
            }
            "session_writes_lost" => {
                self.notice(
                    NoticeLevel::Warning,
                    format!(
                        "Claude could not write its transcript ({}); resume may lose history",
                        s("error_code").unwrap_or("disk error")
                    ),
                )
                .await;
            }
            _ => {}
        }
    }

    async fn rate_limit_info(&mut self, info: &Value) {
        if usage::info_blocks(info)
            && let Some(t) = self.turn.as_mut()
        {
            t.signals.rejected = Some(usage::info_reset_ms(info));
        }
        let windows = usage::windows_from_rate_limit_info(info);
        if !windows.is_empty() {
            self.emit(AdapterEvent::RateLimits { windows }).await;
        }
    }

    async fn result(&mut self, v: &Value) {
        if usage::resume_target_missing(v) {
            self.report_resume_missing().await;
        }
        if notification_only(v) {
            // Claude delivering background-task notifications left in the transcript (a resume
            // or fork of a session that had them) closes a "turn" of its own with no model call.
            // It is not a turn of ours: ending one on it would end it with no reply.
            return;
        }
        self.ensure_turn().await;
        if let Some(u) = usage::token_usage_from_result(v, self.model.as_deref()) {
            self.emit(AdapterEvent::Usage { usage: u }).await;
        }
        let echoed: Vec<String> = v
            .get("user_message_uuids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .or_else(|| {
                v.get("user_message_uuid")
                    .and_then(Value::as_str)
                    .map(|u| vec![u.to_owned()])
            })
            .unwrap_or_default();
        let queued = v
            .get("queued_turn_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        for u in &echoed {
            turn.pending_uuids.remove(u);
        }
        let interrupted = turn.signals.interrupted;
        // A steer still pending, or turns Claude queued itself, mean this result closes a
        // segment, not the turn (T3 ~13366). An interrupt with cancel_queued ends it anyway.
        if !interrupted && (!turn.pending_uuids.is_empty() || queued > 0) {
            return;
        }
        let Some(turn) = self.turn.take() else {
            return;
        };
        let outcome = usage::classify_result(v, &turn.signals, now_ms());
        self.settle_open_items(match outcome {
            TurnOutcome::Completed => ItemStatus::Completed,
            TurnOutcome::Interrupted => ItemStatus::Interrupted,
            _ => ItemStatus::Failed,
        })
        .await;
        if let Some(id) = turn.last_assistant {
            self.emit(AdapterEvent::TurnIdentified { native_turn_id: id })
                .await;
        }
        self.emit(AdapterEvent::TurnCompleted { outcome }).await;
        if self.opts.fetch_usage && !self.closing {
            self.request(
                Control::GetUsage,
                json!({"subtype": "get_usage", "skip_behaviors": true}),
            )
            .await;
        }
    }

    /// Every terminal path settles tools and requests (SPEC §5 turn semantics). Background
    /// tasks are left open: they outlive the turn by design.
    async fn settle_open_items(&mut self, status: ItemStatus) {
        let mut open: Vec<NativeKey> = Vec::new();
        for bs in self.blocks.values() {
            for (_, b) in bs {
                if !b.finished && b.kind != BlockKind::Tool {
                    open.push(b.key.clone());
                }
            }
        }
        self.blocks.clear();
        self.streams.clear();
        for key in open {
            self.emit(AdapterEvent::ItemCompleted {
                key,
                status,
                final_text: None,
                raw: None,
            })
            .await;
        }
        let tools: Vec<String> = self.open_tools.drain().collect();
        let tool_status = if status == ItemStatus::Completed {
            // A tool without a result at a completed turn never ran to an answer.
            ItemStatus::Interrupted
        } else {
            status
        };
        for id in tools {
            self.emit(AdapterEvent::ItemCompleted {
                key: NativeKey(id),
                status: tool_status,
                final_text: None,
                raw: None,
            })
            .await;
        }
        self.denied_tools.clear();
        let reqs: Vec<String> = self.requests.keys().cloned().collect();
        for id in reqs {
            self.requests.remove(&id);
            self.emit(AdapterEvent::RequestWithdrawn { key: NativeKey(id) })
                .await;
        }
    }

    /// Claude has no conversation with the id it was told to `--resume` (SPEC §5; research
    /// 01 §4.6): the actor forgets the stored id.
    async fn report_resume_missing(&mut self) {
        if std::mem::replace(&mut self.resume_missing, true) {
            return;
        }
        self.emit(AdapterEvent::ResumeNotFound {
            native_session_id: self.session_id.clone(),
        })
        .await;
    }

    async fn finish(&mut self) {
        let mut exit = self.exit.clone();
        let info: ExitInfo = exit
            .wait_timeout(Duration::from_secs(2))
            .await
            .unwrap_or_default();
        // Older CLIs only say it on stderr.
        if self.stderr.excerpt().contains(usage::NO_CONVERSATION) {
            self.report_resume_missing().await;
        }
        if self.turn.take().is_some() {
            let outcome = if self.closing {
                TurnOutcome::Interrupted
            } else {
                TurnOutcome::Failed {
                    message: format!("Claude exited ({info}){}", self.stderr_suffix()),
                }
            };
            let status = if self.closing {
                ItemStatus::Interrupted
            } else {
                ItemStatus::Failed
            };
            self.settle_open_items(status).await;
            self.emit(AdapterEvent::TurnCompleted { outcome }).await;
        } else if !self.closing && !info.success() {
            self.emit(AdapterEvent::Error {
                message: format!("Claude exited ({info}){}", self.stderr_suffix()),
                will_retry: false,
            })
            .await;
        }
        for f in &self.cleanup {
            let _ = std::fs::remove_file(f);
        }
        self.emit(AdapterEvent::Exited {
            code: info.code,
            signal: info.signal,
        })
        .await;
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// A `result` that only closes Claude's delivery of background-task notifications: origin
/// `task-notification` and no model turn (seen on claude 2.1.332 when resuming a session whose
/// background agents were orphaned).
fn notification_only(v: &Value) -> bool {
    v.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification")
        && v.get("num_turns").and_then(Value::as_u64) == Some(0)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The `message.content` of a `user` frame. Attachments are files the harness can read, so they
/// go in as `@path` mentions in a leading block; the prompt is the **last** text block because
/// Claude only expands a `/command` there (R1 §5).
fn user_content(turn: &TurnSpec) -> Value {
    if turn.attachments.is_empty() {
        return Value::String(turn.text.clone());
    }
    let mentions: Vec<String> = turn
        .attachments
        .iter()
        .map(|p| format!("@{}", p.display()))
        .collect();
    json!([
        {"type": "text", "text": format!("Attached files: {}", mentions.join(" "))},
        {"type": "text", "text": turn.text},
    ])
}

fn allow(req: &OpenRequest, input: Value, updates: Option<Vec<Value>>) -> Value {
    let mut r = json!({"behavior": "allow", "updatedInput": input});
    if let Some(u) = updates {
        r["updatedPermissions"] = Value::Array(u);
        r["decisionClassification"] = json!("user_permanent");
    } else {
        r["decisionClassification"] = json!("user_temporary");
    }
    if let Some(t) = &req.tool_use_id {
        r["toolUseID"] = json!(t);
    }
    r
}

/// "Allow for session" scopes every suggestion to the session. "Always" keeps every
/// destination, except that `userSettings` becomes `session` when tandem writes the user's
/// settings itself (`through_tandem`: a shadow home, whose linked `settings.json` Claude
/// refuses to write through); [`apply_user_rules`] has saved those rules already.
fn rewrite_permission_updates(
    suggestions: &[Value],
    session_only: bool,
    through_tandem: bool,
) -> Vec<Value> {
    suggestions
        .iter()
        .cloned()
        .map(|mut s| {
            let dest = s.get("destination").and_then(Value::as_str);
            if session_only || (through_tandem && dest == Some("userSettings")) {
                s["destination"] = json!("session");
            }
            s
        })
        .collect()
}

/// Saves "always" permission updates in a Claude `settings.json` the way Claude would
/// (`permissions.allow|deny|ask` rule strings, `permissions.additionalDirectories`), keeping
/// everything else in the file. Written to a temporary file and renamed, so a crash never
/// leaves half a settings file. Writers in this process are serialised (every Claude session
/// shares one user settings file), each uses its own temporary name, and the rename goes to
/// the file a symlink chain ends at, so a dotfile-managed link stays a link.
pub fn apply_user_rules(path: &std::path::Path, updates: &[Value]) -> std::io::Result<()> {
    static WRITERS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let _guard = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    let resolved = match std::fs::canonicalize(path) {
        Ok(p) => p,
        // A missing file (or a dangling link) is created where `path` points.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => resolve_dangling(path),
        Err(e) => return Err(e),
    };
    let path = resolved.as_path();
    let bad = |e: String| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
    let mut doc: Value = match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .map_err(|e| bad(format!("{} is not JSON: {e}", path.display())))?,
        Ok(_) => json!({}),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e),
    };
    if !doc.is_object() {
        return Err(bad(format!("{} is not a JSON object", path.display())));
    }
    if !doc["permissions"].is_object() {
        doc["permissions"] = json!({});
    }
    let mut push = |key: &str, value: String| {
        let list = &mut doc["permissions"][key];
        if !list.is_array() {
            *list = json!([]);
        }
        let list = list.as_array_mut().expect("just made an array");
        if !list.iter().any(|v| v.as_str() == Some(value.as_str())) {
            list.push(Value::String(value));
        }
    };
    for u in updates {
        match u.get("type").and_then(Value::as_str) {
            Some("addRules") => {
                let behavior = match u.get("behavior").and_then(Value::as_str) {
                    Some(b @ ("allow" | "deny" | "ask")) => b,
                    _ => continue,
                };
                for r in u
                    .get("rules")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(tool) = r.get("toolName").and_then(Value::as_str) else {
                        continue;
                    };
                    let rule = match r.get("ruleContent").and_then(Value::as_str) {
                        Some(c) => format!("{tool}({c})"),
                        None => tool.to_owned(),
                    };
                    push(behavior, rule);
                }
            }
            Some("addDirectories") => {
                for d in u
                    .get("directories")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(d) = d.as_str() {
                        push("additionalDirectories", d.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".settings.json.tandem-{}-{seq}",
        std::process::id()
    ));
    let text = serde_json::to_string_pretty(&doc).map_err(|e| bad(e.to_string()))?;
    std::fs::write(&tmp, text + "\n")?;
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Follows a symlink chain whose final target does not exist yet (at most 40 hops, like the
/// kernel), so creating the file keeps every link in place.
fn resolve_dangling(path: &std::path::Path) -> std::path::PathBuf {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::read_link(&p) {
            Ok(t) if t.is_absolute() => p = t,
            Ok(t) => p = p.parent().unwrap_or(std::path::Path::new(".")).join(t),
            Err(_) => break,
        }
    }
    p
}

fn suggestion_label(suggestions: &[Value]) -> String {
    let rules: Vec<String> = suggestions
        .iter()
        .filter_map(|s| s.get("rules").and_then(Value::as_array))
        .flatten()
        .filter_map(|r| {
            let tool = r.get("toolName").and_then(Value::as_str)?;
            Some(match r.get("ruleContent").and_then(Value::as_str) {
                Some(c) => format!("{tool}({c})"),
                None => tool.to_string(),
            })
        })
        .collect();
    if rules.is_empty() {
        "Always allow".into()
    } else {
        format!("Always allow {}", rules.join(", "))
    }
}

fn default_title(tool: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(Value::as_str);
    match tool {
        "Bash" => s("command").map_or_else(|| "Run a command".into(), |c| format!("Run `{c}`")),
        "Edit" | "MultiEdit" | "Write" => {
            s("file_path").map_or_else(|| format!("{tool} a file"), |p| format!("{tool} {p}"))
        }
        "ExitPlanMode" => "Approve the plan".into(),
        "AskUserQuestion" => "Claude has a question".into(),
        other => format!("Use {other}"),
    }
}

/// Item kind and metadata for a tool by name.
fn tool_meta(name: &str, input: Option<&Value>) -> (ItemKind, ItemMeta) {
    let mut meta = ItemMeta {
        tool_name: Some(name.to_string()),
        input: input.cloned(),
        ..ItemMeta::default()
    };
    let s = |k: &str| input.and_then(|i| i.get(k)).and_then(Value::as_str);
    let kind = match name {
        "Bash" => {
            meta.title = s("description").or(s("command")).map(str::to_owned);
            ItemKind::Command
        }
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
            if let Some(p) = s("file_path").or(s("notebook_path")) {
                meta.paths = vec![p.to_string()];
            }
            ItemKind::FileChange
        }
        "WebSearch" | "WebFetch" => ItemKind::WebSearch,
        "Task" | "Agent" => {
            meta.title = s("description").map(str::to_owned);
            ItemKind::Subagent
        }
        "ExitPlanMode" => ItemKind::Plan,
        n if n.starts_with("mcp__") => {
            meta.mcp_server = n.split("__").nth(1).map(str::to_owned);
            ItemKind::McpToolCall
        }
        _ => {
            if let Some(p) = s("file_path").or(s("path")) {
                meta.paths = vec![p.to_string()];
            }
            ItemKind::ToolCall
        }
    };
    (kind, meta)
}

fn tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn parse_questions(input: &Value) -> Vec<Question> {
    input
        .get("questions")
        .and_then(Value::as_array)
        .map(|qs| {
            qs.iter()
                .filter_map(|q| {
                    let prompt = q.get("question").and_then(Value::as_str)?.to_string();
                    Some(Question {
                        // Claude keys answers by question text.
                        id: prompt.clone(),
                        prompt,
                        header: q.get("header").and_then(Value::as_str).map(str::to_owned),
                        options: q
                            .get("options")
                            .and_then(Value::as_array)
                            .map(|os| {
                                os.iter()
                                    .filter_map(|o| {
                                        Some(QuestionOption {
                                            label: o.get("label").and_then(Value::as_str)?.into(),
                                            description: o
                                                .get("description")
                                                .and_then(Value::as_str)
                                                .map(str::to_owned),
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                        multi_select: q.get("multiSelect").and_then(Value::as_bool) == Some(true),
                        allow_free_text: true,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_effort(s: &str) -> Option<Effort> {
    Some(match s {
        "minimal" => Effort::Minimal,
        "low" => Effort::Low,
        "medium" => Effort::Medium,
        "high" => Effort::High,
        "xhigh" => Effort::Xhigh,
        "max" => Effort::Max,
        _ => return None,
    })
}

/// `initialize.models[]` → [`ModelInfo`] (`value` is the id to pass to `set_model`).
pub fn parse_models(body: &Value) -> Vec<ModelInfo> {
    body.get("models")
        .and_then(Value::as_array)
        .map(|ms| {
            ms.iter()
                .filter_map(|m| {
                    let id = m.get("value").and_then(Value::as_str)?.to_string();
                    let efforts: Vec<Effort> = m
                        .get("supportedEffortLevels")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .filter_map(parse_effort)
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(ModelInfo {
                        label: m
                            .get("displayName")
                            .and_then(Value::as_str)
                            .unwrap_or(&id)
                            .to_string(),
                        id,
                        efforts,
                        default_effort: None,
                        images: true,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `initialize.commands[]` (slash commands and skills) → [`CommandInfo`].
pub fn parse_commands(body: &Value) -> Vec<CommandInfo> {
    body.get("commands")
        .and_then(Value::as_array)
        .map(|cs| {
            cs.iter()
                .filter_map(|c| {
                    Some(CommandInfo {
                        name: c
                            .get("name")
                            .and_then(Value::as_str)?
                            .trim_start_matches('/')
                            .to_string(),
                        description: c
                            .get("description")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        argument_hint: c
                            .get("argumentHint")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        // Claude runs skills as slash commands; `initialize` does not mark them.
                        skill: false,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resuming a session whose background agents were orphaned: Claude first closes its
    /// delivery of their notifications with results of its own, which are not our turn's end.
    #[test]
    fn a_notification_only_result_is_not_a_turn() {
        let notice = json!({"type": "result", "subtype": "success", "num_turns": 0,
            "origin": {"kind": "task-notification"}, "result": ""});
        assert!(notification_only(&notice));
        let ours = json!({"type": "result", "subtype": "success", "num_turns": 1,
            "origin": {"kind": "human"}, "result": "answer"});
        assert!(!notification_only(&ours));
        let woke = json!({"type": "result", "num_turns": 2, "origin": {"kind": "task-notification"}});
        assert!(!notification_only(&woke), "a notification that ran the model is a real turn");
    }

    #[test]
    fn ids_are_deterministic_with_a_fixed_prefix() {
        let ids = Ids::fixed("00000000");
        assert_eq!(ids.request_id(), "tdm-00000000-1");
        assert_eq!(ids.uuid(), "00000000-0000-4000-8000-000000000002");
        assert_eq!(Ids::random().prefix().len(), 8);
    }

    /// Review B12: "always allow" on a shadow-home account lands in the user's settings.
    #[test]
    fn always_rules_are_saved_to_user_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"model": "opus", "permissions": {"allow": ["Read"], "defaultMode": "default"}}"#,
        )
        .unwrap();
        let updates = vec![
            json!({"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ls:*"},
                   {"toolName": "Read"}], "behavior": "allow", "destination": "userSettings"}),
            json!({"type": "addRules", "rules": [{"toolName": "WebFetch"}],
                   "behavior": "deny", "destination": "userSettings"}),
            json!({"type": "addDirectories", "directories": ["/srv/data"],
                   "destination": "userSettings"}),
            json!({"type": "setMode", "mode": "acceptEdits", "destination": "userSettings"}),
        ];
        apply_user_rules(&path, &updates).unwrap();
        apply_user_rules(&path, &updates).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["model"], "opus", "other settings kept");
        assert_eq!(
            v["permissions"]["defaultMode"], "default",
            "the mode is not changed"
        );
        assert_eq!(v["permissions"]["allow"], json!(["Read", "Bash(ls:*)"]));
        assert_eq!(v["permissions"]["deny"], json!(["WebFetch"]));
        assert_eq!(
            v["permissions"]["additionalDirectories"],
            json!(["/srv/data"])
        );
        // A missing file is created; a broken one is left alone.
        let fresh = dir.path().join("new.json");
        apply_user_rules(&fresh, &updates[..1]).unwrap();
        assert!(
            std::fs::read_to_string(&fresh)
                .unwrap()
                .contains("Bash(ls:*)")
        );
        std::fs::write(&path, "{not json").unwrap();
        assert!(apply_user_rules(&path, &updates).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
    }

    /// Review: concurrent approvals on two threads both land, and a two-level dotfile
    /// symlink chain stays a chain.
    #[cfg(unix)]
    #[test]
    fn concurrent_rules_all_land_and_links_survive() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-settings.json");
        std::fs::write(&real, "{}").unwrap();
        let mid = dir.path().join("mid.json");
        std::os::unix::fs::symlink(&real, &mid).unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(&mid, &link).unwrap();
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let link = link.clone();
                std::thread::spawn(move || {
                    let u = json!({"type": "addRules", "behavior": "allow",
                        "rules": [{"toolName": format!("Tool{i}")}]});
                    apply_user_rules(&link, &[u])
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            std::fs::symlink_metadata(&mid)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(v["permissions"]["allow"].as_array().unwrap().len(), 16);
        // A dangling chain is created at its end.
        let gone = dir.path().join("gone.json");
        let dlink = dir.path().join("dangling.json");
        std::os::unix::fs::symlink(&gone, &dlink).unwrap();
        apply_user_rules(
            &dlink,
            &[json!({"type": "addRules", "behavior": "allow",
            "rules": [{"toolName": "Read"}]})],
        )
        .unwrap();
        assert!(
            std::fs::symlink_metadata(&dlink)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(std::fs::read_to_string(&gone).unwrap().contains("Read"));
    }

    #[test]
    fn updates_are_rewritten() {
        let s = vec![
            json!({"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ls:*"}],
                   "behavior": "allow", "destination": "userSettings"}),
            json!({"type": "addRules", "rules": [{"toolName": "Read"}],
                   "behavior": "allow", "destination": "localSettings"}),
        ];
        // Default home: Claude saves user rules itself.
        let always = rewrite_permission_updates(&s, false, false);
        assert_eq!(always[0]["destination"], "userSettings");
        assert_eq!(always[1]["destination"], "localSettings");
        // Shadow home: tandem saved them; the CLI applies them for the session.
        let always = rewrite_permission_updates(&s, false, true);
        assert_eq!(always[0]["destination"], "session");
        assert_eq!(always[1]["destination"], "localSettings");
        let session = rewrite_permission_updates(&s, true, true);
        assert!(session.iter().all(|u| u["destination"] == "session"));
        assert_eq!(suggestion_label(&s), "Always allow Bash(ls:*), Read");
    }

    #[test]
    fn tool_kinds() {
        assert_eq!(tool_meta("Bash", None).0, ItemKind::Command);
        let (k, m) = tool_meta("mcp__linear__create_issue", None);
        assert_eq!(k, ItemKind::McpToolCall);
        assert_eq!(m.mcp_server.as_deref(), Some("linear"));
        let (k, m) = tool_meta("Edit", Some(&json!({"file_path": "/a/b.rs"})));
        assert_eq!(k, ItemKind::FileChange);
        assert_eq!(m.paths, vec!["/a/b.rs".to_string()]);
    }

    #[test]
    fn content_puts_prompt_last() {
        let turn = TurnSpec {
            text: "/review now".into(),
            attachments: vec!["/tmp/a.png".into()],
            author: tandem_proto::Author {
                principal: tandem_proto::PrincipalId::from_parts(1, [0; 10]),
                kind: tandem_proto::AuthorKind::Human,
                name: None,
            },
            cap: RuntimeMode::FullAccess,
            interaction: InteractionMode::Default,
            turn_cap: None,
        };
        let c = user_content(&turn);
        assert_eq!(c[1]["text"], "/review now");
        assert_eq!(c[0]["text"], "Attached files: @/tmp/a.png");
    }
}
