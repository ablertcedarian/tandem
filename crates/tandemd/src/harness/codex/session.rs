//! One tandem thread on a shared Codex app-server: inbox entries and actor commands in,
//! [`AdapterEvent`]s out (SPEC §5, R3 §2).
//!
//! The session is a single event loop. It never awaits a reply inline: every request is written
//! in order with [`RpcConn::send_request`] and its reply comes back through the inbox as a
//! tagged [`Inbound::Reply`], so `turn/started` and even `turn/completed` may arrive before the
//! `turn/start` reply and both orders reconcile (R3 §5 #2).
//!
//! Design after T3 Code (MIT) `apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts`:
//! resume retries (8318-8366), pending root turns (8424-8467), steering (9087-9130), interrupt
//! deadline (7931-7942), approvals (2549-2590, 762-790), sub-agent routing (3622-3668).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use codex_proto::latest as cx;
use serde_json::{Value, json};
use tandem_proto::{
    ApprovalDecision, ApprovalOption, CommandInfo, Effort, ElicitationAction, FullAccessOverride,
    InteractionMode, ItemKind, ItemMeta, ItemStatus, ModelInfo, NoticeLevel, Question,
    QuestionOption, RequestAnswer, RequestKind, RuntimeMode, ThreadId,
};
use tokio::sync::{mpsc, oneshot};

use super::inbox::{Inbound, Inbox, Stream};
use super::server::{AppServer, refusal};
use super::spawn::{self, policy};
use super::usage;
use crate::harness::{
    AdapterEvent, Caps, NativeKey, SessionCommand, SessionEnd, TurnOutcome, TurnSpec,
};

#[derive(Debug, Clone)]
pub struct SessionOptions {
    /// Deadline on the `turn/interrupt` call itself (T3: 10 s).
    pub interrupt_timeout: Duration,
    /// After an interrupt, how long to wait for `turn/completed` before retiring the
    /// app-server (R3 §2.7).
    pub force_after: Duration,
    /// How long to wait for `thread/closed` before retrying a resume of a closing thread.
    pub closing_wait: Duration,
    /// `turn/start.summary` when the user set none ("auto"; R3 §5 #6).
    pub summary: String,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            interrupt_timeout: Duration::from_secs(10),
            force_after: Duration::from_secs(10),
            closing_wait: Duration::from_secs(10),
            summary: "auto".into(),
        }
    }
}

/// What a session starts with.
#[derive(Debug, Clone)]
pub struct SessionInit {
    pub thread: ThreadId,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub mode: RuntimeMode,
    pub interaction: InteractionMode,
    /// Per-thread `config` overrides (MCP endpoints, ...).
    pub config: Value,
    /// Codex thread id to resume.
    pub resume: Option<String>,
    pub caps: Caps,
    /// `thread/start` with `ephemeral: true`: the thread is never written to disk.
    pub ephemeral: bool,
}

/// Runs the session to completion. Ends with `AdapterEvent::Exited`.
pub async fn run(server: Arc<AppServer>, end: SessionEnd, init: SessionInit, opts: SessionOptions) {
    let inbox = Arc::new(Inbox::default());
    server.session_opened();
    let mut d = Driver::new(server.clone(), inbox, end.events, init, opts);
    d.main(end.commands).await;
    if let Some(t) = &d.thread {
        server.unregister(t);
    }
    server.session_closed();
}

#[derive(Debug)]
enum Call {
    Skills,
    Start,
    Resume {
        attempt: u32,
    },
    Unarchive,
    TurnStart,
    Steer {
        turn: TurnSpec,
    },
    Interrupt,
    Unsubscribe,
    /// `thread/turns/list` (newest first) to find the turn a count-only rollback of `turns`
    /// starts at.
    RollbackTurns {
        turns: u32,
    },
    /// `thread/revert`, dropping `turns` turns.
    Revert {
        turns: u32,
    },
}

#[derive(Debug)]
struct Turn {
    native: Option<String>,
    started_emitted: bool,
    start_pending: bool,
    interrupt_wanted: bool,
    interrupt_sent: bool,
    /// Generation of the force-retire timer armed by this turn's interrupt; a timer
    /// whose generation differs belongs to an earlier turn and is ignored.
    force_gen: u64,
    cap: RuntimeMode,
    plan_item: Option<NativeKey>,
}

#[derive(Debug)]
struct ItemState {
    text_len: usize,
    reasoning_part: i64,
    /// M5: a fileChange item's target paths, so a capped turn's patch approval (whose params
    /// carry no paths) is judged by where it writes. `None`: not a fileChange item, or one
    /// opened from a delta before its item/started.
    paths: Option<Vec<String>>,
}

#[derive(Debug)]
struct OpenReq {
    method: String,
    params: Value,
    reply: oneshot::Sender<Result<Value, jsonl_rpc::ErrorObject>>,
}

/// Timer tags: the low byte is the kind; for `TIMER_FORCE` the rest is the generation.
const TIMER_KIND_MASK: u64 = 0xff;
const TIMER_FORCE: u64 = 1;
const TIMER_CLOSING: u64 = 2;

struct Driver {
    server: Arc<AppServer>,
    inbox: Arc<Inbox>,
    events: mpsc::Sender<AdapterEvent>,
    opts: SessionOptions,
    init: SessionInit,

    thread: Option<String>,
    ready: bool,
    model: Option<String>,
    effort: Option<Effort>,
    mode: RuntimeMode,
    interaction: InteractionMode,
    skills: Vec<cx::SkillMetadata>,
    pending_start: Option<Value>,
    skills_pending: bool,

    next_tag: u64,
    calls: HashMap<u64, Call>,
    queue: VecDeque<TurnSpec>,
    /// Rollbacks that arrived before the thread was ready (the actor reopens a closed
    /// session to rewind it) or while another ran; sent in order once the thread is loaded,
    /// before any queued turn.
    pending_rollback: VecDeque<(u32, Option<String>)>,
    /// A rollback is in flight; queued turns wait for it.
    rolling_back: bool,
    held_steers: Vec<TurnSpec>,
    turn: Option<Turn>,
    tokens: usage::TokenMeter,
    /// M5: the per-axis cap of the turn started last (`None`: uncapped owner turn).
    turn_cap: Option<tandem_proto::TurnCap>,
    finished: HashSet<String>,
    items: HashMap<NativeKey, ItemState>,
    requests: HashMap<NativeKey, OpenReq>,
    rpc_keys: HashMap<String, NativeKey>,
    child_parent: HashMap<String, NativeKey>,
    /// Decline feedback waiting for its item to settle.
    pending_feedback: HashMap<NativeKey, String>,
    waiting_closed: Option<u32>,
    /// Monotonic counter for force-retire timers (see `Turn::force_gen`).
    force_gens: u64,
    unloaded: bool,
    closing: bool,
    done: bool,
}

fn key_of(id: &jsonl_rpc::Id) -> String {
    id.to_string()
}

impl Driver {
    fn new(
        server: Arc<AppServer>,
        inbox: Arc<Inbox>,
        events: mpsc::Sender<AdapterEvent>,
        init: SessionInit,
        opts: SessionOptions,
    ) -> Self {
        Self {
            server,
            inbox,
            events,
            opts,
            model: init.model.clone(),
            effort: init.effort,
            mode: init.mode,
            interaction: init.interaction,
            init,
            thread: None,
            ready: false,
            skills: Vec::new(),
            pending_start: None,
            skills_pending: false,
            next_tag: 1,
            calls: HashMap::new(),
            queue: VecDeque::new(),
            pending_rollback: VecDeque::new(),
            rolling_back: false,
            held_steers: Vec::new(),
            turn: None,
            tokens: usage::TokenMeter::default(),
            turn_cap: None,
            finished: HashSet::new(),
            items: HashMap::new(),
            requests: HashMap::new(),
            rpc_keys: HashMap::new(),
            child_parent: HashMap::new(),
            pending_feedback: HashMap::new(),
            waiting_closed: None,
            force_gens: 0,
            unloaded: false,
            closing: false,
            done: false,
        }
    }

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

    /// Writes a request now and routes its reply back through the inbox.
    async fn call(
        &mut self,
        method: &'static str,
        params: Value,
        call: Call,
        timeout: Option<Duration>,
    ) {
        let tag = self.next_tag;
        self.next_tag += 1;
        let timeout = timeout.or(self.server.conn().default_timeout());
        match self
            .server
            .conn()
            .send_request(method, Some(params), timeout)
            .await
        {
            Ok(fut) => {
                self.calls.insert(tag, call);
                let inbox = self.inbox.clone();
                tokio::spawn(async move {
                    let result = fut.await;
                    inbox.push(Inbound::Reply { tag, result });
                });
            }
            Err(e) => {
                self.calls.insert(tag, call);
                self.inbox.push(Inbound::Reply {
                    tag,
                    result: Err(e),
                });
            }
        }
    }

    fn timer(&self, tag: u64, after: Duration) {
        let inbox = self.inbox.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            inbox.push(Inbound::Timer { tag });
        });
    }

    async fn main(&mut self, mut commands: mpsc::Receiver<SessionCommand>) {
        self.begin().await;
        let mut commands_open = true;
        while !self.done {
            tokio::select! {
                biased;
                ev = self.inbox.next() => self.on_inbound(ev).await,
                cmd = commands.recv(), if commands_open => match cmd {
                    Some(cmd) => self.on_command(cmd).await,
                    None => {
                        // The actor went away: close like an explicit Close.
                        commands_open = false;
                        self.on_command(SessionCommand::Close).await;
                    }
                },
            }
        }
    }

    // ---- startup ------------------------------------------------------------------------

    fn thread_params(&self) -> (Value, Value, &'static str, &'static str) {
        let p = policy(self.mode);
        (
            self.init.config.clone(),
            p.approval,
            p.sandbox_mode,
            p.reviewer,
        )
    }

    async fn begin(&mut self) {
        // Skills (Codex's `/`-commands) for this cwd, in parallel with the thread start.
        self.skills_pending = true;
        let cwd = self.init.cwd.display().to_string();
        self.call(
            "skills/list",
            json!({"cwds": [cwd]}),
            Call::Skills,
            Some(self.server.options().discovery_timeout),
        )
        .await;
        match self.init.resume.clone() {
            Some(id) => self.resume(id, 0).await,
            None => self.start().await,
        }
    }

    async fn start(&mut self) {
        let (config, approval, sandbox, reviewer) = self.thread_params();
        let params = cx::ThreadStartParams {
            cwd: Some(self.init.cwd.display().to_string()),
            model: self.model.clone(),
            approval_policy: Some(approval),
            approvals_reviewer: Some(cx::ApprovalsReviewer::from(reviewer)),
            sandbox: Some(cx::SandboxMode::from(sandbox)),
            config: config.as_object().cloned(),
            thread_source: Some("user".into()),
            ephemeral: self.init.ephemeral.then_some(true),
            ..Default::default()
        };
        self.call("thread/start", to_value(&params), Call::Start, None)
            .await;
    }

    async fn resume(&mut self, id: String, attempt: u32) {
        self.server.register(&id, self.inbox.clone());
        self.thread = Some(id.clone());
        let (config, approval, sandbox, reviewer) = self.thread_params();
        let params = cx::ThreadResumeParams {
            thread_id: id,
            // History comes from tandem's store; payloads otherwise grow with the thread
            // (R3 §5 #7).
            exclude_turns: Some(true),
            cwd: Some(self.init.cwd.display().to_string()),
            model: self.model.clone(),
            approval_policy: Some(approval),
            approvals_reviewer: Some(cx::ApprovalsReviewer::from(reviewer)),
            sandbox: Some(cx::SandboxMode::from(sandbox)),
            config: config.as_object().cloned(),
            ..Default::default()
        };
        self.call(
            "thread/resume",
            to_value(&params),
            Call::Resume { attempt },
            None,
        )
        .await;
    }

    async fn on_thread_ready(&mut self, resp: &Value) {
        let thread = resp
            .get("thread")
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str);
        let Some(thread) = thread.map(str::to_owned) else {
            self.fail_start("thread/start reply has no thread id").await;
            return;
        };
        if self.thread.as_deref() != Some(&thread) {
            self.server.register(&thread, self.inbox.clone());
            self.thread = Some(thread);
        }
        if let Some(m) = resp.get("model").and_then(Value::as_str) {
            self.model = Some(m.to_string());
        }
        if self.effort.is_none() {
            self.effort = resp
                .get("reasoningEffort")
                .and_then(Value::as_str)
                .and_then(spawn::effort_from_codex);
        }
        self.unloaded = false;
        if self.ready {
            // A re-load after an unload: nothing to announce again.
            self.next_rollback().await;
            self.drain_queue().await;
            return;
        }
        self.pending_start = Some(resp.clone());
        self.maybe_started().await;
    }

    /// Announces the session once the thread is up and skills have answered (or failed).
    async fn maybe_started(&mut self) {
        if self.skills_pending || self.ready {
            return;
        }
        let Some(_) = self.pending_start.take() else {
            return;
        };
        self.ready = true;
        let models = models_from(&self.server.models());
        let commands = commands_from(&self.skills);
        self.emit(AdapterEvent::SessionStarted {
            native_session_id: self.thread.clone().unwrap_or_default(),
            model: self.model.clone(),
            caps: self.init.caps.clone(),
            models,
            commands,
        })
        .await;
        let limits = self.server.rate_limits().windows();
        if !limits.is_empty() {
            self.emit(AdapterEvent::RateLimits { windows: limits })
                .await;
        }
        self.next_rollback().await;
        self.drain_queue().await;
    }

    async fn resume_failed(&mut self, msg: &str) {
        if self.ready {
            self.notice(
                NoticeLevel::Error,
                format!("codex thread/resume failed: {msg}"),
            )
            .await;
            self.queue.clear();
        } else {
            self.fail_start(&format!("codex thread/resume failed: {msg}"))
                .await;
        }
    }

    async fn fail_start(&mut self, message: &str) {
        self.emit(AdapterEvent::Error {
            message: message.to_string(),
            will_retry: false,
        })
        .await;
        self.finish_session(Some(1), None).await;
    }

    // ---- commands -----------------------------------------------------------------------

    async fn on_command(&mut self, cmd: SessionCommand) {
        if self.closing {
            return;
        }
        match cmd {
            SessionCommand::SendTurn(t) => {
                self.queue.push_back(t);
                self.drain_queue().await;
            }
            SessionCommand::Steer(t) => self.steer(t).await,
            SessionCommand::Interrupt { cancel_queued } => {
                if cancel_queued {
                    self.queue.clear();
                    self.held_steers.clear();
                }
                self.interrupt().await;
            }
            SessionCommand::Answer { key, answer } => self.answer(key, answer).await,
            SessionCommand::SetModel { model, effort } => {
                // Applies from the next turn/start (overrides persist on the thread).
                self.model = Some(model.clone());
                if effort.is_some() {
                    self.effort = effort;
                }
                self.emit(AdapterEvent::ModelChanged { model }).await;
            }
            SessionCommand::SetMode { mode, interaction } => {
                self.mode = mode;
                self.interaction = interaction;
                self.emit(AdapterEvent::ModeChanged { mode }).await;
            }
            SessionCommand::StopTask { .. } => {
                self.notice(
                    NoticeLevel::Warning,
                    "Codex cannot stop a single background task; interrupt the turn instead",
                )
                .await;
            }
            SessionCommand::Rollback {
                turns,
                before_turn_id,
            } => {
                self.pending_rollback.push_back((turns, before_turn_id));
                self.next_rollback().await;
            }
            SessionCommand::Close => self.close().await,
        }
    }

    async fn drain_queue(&mut self) {
        if !self.ready
            || self.turn.is_some()
            || self.rolling_back
            || self.closing
            || self.waiting_closed.is_some()
        {
            return;
        }
        if self.unloaded {
            if let Some(id) = self.thread.clone() {
                self.resume(id, 0).await;
            }
            return;
        }
        if let Some(t) = self.queue.pop_front() {
            self.start_turn(t).await;
        }
    }

    fn current_model_entry(&self) -> Option<Value> {
        let model = self.model.as_deref()?;
        self.server.models().into_iter().find(|m| {
            m.get("id").and_then(Value::as_str) == Some(model)
                || m.get("model").and_then(Value::as_str) == Some(model)
        })
    }

    /// The effort to send, always explicit (R3 §5 #6): the selection, else the model's
    /// default, else medium.
    fn effort_param(&self) -> String {
        let entry = self.current_model_entry();
        let supported: Vec<String> = entry
            .as_ref()
            .and_then(|m| m.get("supportedReasoningEfforts"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|e| e.get("reasoningEffort").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        match self.effort {
            Some(e) => spawn::effort(e, &supported),
            None => entry
                .as_ref()
                .and_then(|m| m.get("defaultReasoningEffort"))
                .and_then(Value::as_str)
                .unwrap_or("medium")
                .to_string(),
        }
    }

    fn input_for(&self, t: &TurnSpec) -> Value {
        let mut input = spawn::user_input(&t.text, &t.attachments);
        // `/skill rest` at the start, or `$skill` at the start of any word (what the composer
        // inserts for a `CommandInfo` with `skill: true`), invokes a Codex skill.
        let leading = t
            .text
            .strip_prefix('/')
            .and_then(|r| r.split_whitespace().next());
        let dollars = t
            .text
            .split_whitespace()
            .filter_map(|w| w.strip_prefix('$'))
            .map(|w| w.trim_end_matches(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_')));
        let mut named: Vec<&str> = Vec::new();
        for name in leading.into_iter().chain(dollars) {
            if !named.contains(&name) {
                named.push(name);
            }
        }
        if let Value::Array(items) = &mut input {
            for name in named {
                if let Some(s) = self.skills.iter().find(|s| s.name == name && s.enabled) {
                    items.push(json!({"type": "skill", "name": s.name, "path": s.path}));
                }
            }
        }
        input
    }

    async fn start_turn(&mut self, t: TurnSpec) {
        let Some(thread) = self.thread.clone() else {
            self.queue.push_front(t);
            return;
        };
        // M5 (SPEC §10.3): a capped turn runs with `untrusted` approvals and a workspace-write
        // sandbox without network unless the cap allows it, so exec, network and writes
        // outside the worktree come back as requests that `on_request` decides by axis.
        self.turn_cap = t.turn_cap;
        let p = match &t.turn_cap {
            Some(cap) => capped_policy(cap, t.cap),
            None => policy(t.cap),
        };
        let effort = self.effort_param();
        let model = self.model.clone();
        let mut params = cx::TurnStartParams {
            thread_id: thread,
            input: serde_json::from_value(self.input_for(&t)).unwrap_or_default(),
            cwd: Some(self.init.cwd.display().to_string()),
            model: model.clone(),
            effort: Some(effort.clone()),
            summary: Some(cx::ReasoningSummary::from(self.opts.summary.as_str())),
            approval_policy: Some(p.approval),
            approvals_reviewer: Some(cx::ApprovalsReviewer::from(p.reviewer)),
            sandbox_policy: serde_json::from_value(p.sandbox_policy).ok(),
            ..Default::default()
        };
        if let Some(model) = &model {
            params.collaboration_mode =
                serde_json::from_value(spawn::collaboration_mode(t.interaction, model, &effort))
                    .ok();
        }
        self.turn = Some(Turn {
            native: None,
            started_emitted: false,
            start_pending: true,
            interrupt_wanted: false,
            interrupt_sent: false,
            force_gen: 0,
            cap: t.cap,
            plan_item: None,
        });
        self.call("turn/start", to_value(&params), Call::TurnStart, None)
            .await;
    }

    async fn steer(&mut self, t: TurnSpec) {
        let Some(turn) = &self.turn else {
            // Nothing running: a steer is a new turn.
            self.queue.push_back(t);
            self.drain_queue().await;
            return;
        };
        let Some(native) = turn.native.clone() else {
            // `expectedTurnId` is required; wait for the id (R3 §2.6).
            self.held_steers.push(t);
            return;
        };
        let params = cx::TurnSteerParams {
            thread_id: self.thread.clone().unwrap_or_default(),
            expected_turn_id: native,
            input: serde_json::from_value(self.input_for(&t)).unwrap_or_default(),
            ..Default::default()
        };
        self.call(
            "turn/steer",
            to_value(&params),
            Call::Steer { turn: t },
            None,
        )
        .await;
    }

    async fn interrupt(&mut self) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let Some(native) = turn.native.clone() else {
            turn.interrupt_wanted = true;
            return;
        };
        if turn.interrupt_sent {
            return;
        }
        turn.interrupt_sent = true;
        self.force_gens += 1;
        turn.force_gen = self.force_gens;
        let force_tag = TIMER_FORCE | (self.force_gens << 8);
        let params = cx::TurnInterruptParams {
            thread_id: self.thread.clone().unwrap_or_default(),
            turn_id: native,
            ..Default::default()
        };
        let t = Some(self.opts.interrupt_timeout);
        self.call("turn/interrupt", to_value(&params), Call::Interrupt, t)
            .await;
        self.timer(force_tag, self.opts.force_after);
    }

    async fn close(&mut self) {
        self.closing = true;
        self.queue.clear();
        if self.turn.is_some() {
            self.end_turn(TurnOutcome::Interrupted).await;
        }
        match self.thread.clone() {
            Some(thread) if !self.unloaded && self.server.exited().is_none() => {
                let params = cx::ThreadUnsubscribeParams {
                    thread_id: thread,
                    ..Default::default()
                };
                self.call(
                    "thread/unsubscribe",
                    to_value(&params),
                    Call::Unsubscribe,
                    Some(Duration::from_secs(10)),
                )
                .await;
            }
            _ => self.finish_session(Some(0), None).await,
        }
    }

    // ---- inbound ------------------------------------------------------------------------

    async fn on_inbound(&mut self, ev: Inbound) {
        match ev {
            Inbound::Reply { tag, result } => {
                if let Some(call) = self.calls.remove(&tag) {
                    self.on_reply(call, result).await;
                }
            }
            Inbound::Note { method, params } => self.on_note(&method, params).await,
            Inbound::Delta {
                thread_id,
                item_id,
                stream,
                text,
            } => self.on_delta(&thread_id, &item_id, stream, text).await,
            Inbound::Request {
                id,
                method,
                params,
                reply,
            } => self.on_request(id, method, params, reply).await,
            Inbound::Timer { tag } => self.on_timer(tag).await,
            Inbound::ServerExited(exit) => {
                if self.done {
                    return;
                }
                if self.turn.is_some() {
                    self.end_turn(TurnOutcome::Failed {
                        message: format!("codex app-server exited ({exit})"),
                    })
                    .await;
                }
                if !self.closing {
                    self.emit(AdapterEvent::Error {
                        message: format!("codex app-server exited ({exit})"),
                        will_retry: false,
                    })
                    .await;
                }
                self.finish_session(exit.code, exit.signal).await;
            }
        }
    }

    async fn on_reply(&mut self, call: Call, result: Result<Value, jsonl_rpc::RpcError>) {
        match call {
            Call::Skills => {
                self.skills_pending = false;
                if let Ok(v) = result
                    && let Ok(resp) = serde_json::from_value::<cx::SkillsListResponse>(v)
                {
                    self.skills = resp.data.into_iter().flat_map(|e| e.skills).collect();
                }
                self.maybe_started().await;
            }
            Call::Start => match result {
                Ok(v) => self.on_thread_ready(&v).await,
                Err(e) => {
                    self.fail_start(&format!("codex thread/start failed: {e}"))
                        .await
                }
            },
            Call::Resume { attempt } => match result {
                Ok(v) => self.on_thread_ready(&v).await,
                Err(e) => {
                    let msg = e.to_string();
                    let lower = msg.to_ascii_lowercase();
                    let id = self.thread.clone().unwrap_or_default();
                    if attempt < 2 && lower.contains("archived") {
                        // R3 §5 #4: unarchive, then resume again.
                        self.call(
                            "thread/unarchive",
                            json!({"threadId": id}),
                            Call::Unarchive,
                            None,
                        )
                        .await;
                    } else if attempt < 2 && lower.contains("closing") {
                        // Wait for `thread/closed`, then resume again.
                        self.waiting_closed = Some(attempt + 1);
                        self.timer(TIMER_CLOSING, self.opts.closing_wait);
                    } else {
                        if resume_target_missing(&lower) {
                            // Codex has no rollout for the thread: the actor forgets the id.
                            self.emit(AdapterEvent::ResumeNotFound {
                                native_session_id: id.clone(),
                            })
                            .await;
                        }
                        self.resume_failed(&msg).await;
                    }
                }
            },
            Call::Unarchive => {
                let id = self.thread.clone().unwrap_or_default();
                match result {
                    Ok(_) => self.resume(id, 1).await,
                    Err(e) => {
                        self.fail_start(&format!("codex thread/unarchive failed: {e}"))
                            .await
                    }
                }
            }
            Call::TurnStart => match result {
                Ok(v) => {
                    let id = v
                        .get("turn")
                        .and_then(|t| t.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let status = v
                        .get("turn")
                        .and_then(|t| t.get("status"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let Some(id) = id else { return };
                    if self.finished.contains(&id) {
                        // turn/completed beat the reply (R3 §5 #2); or Codex returned an
                        // earlier run's id (T3 8449-8461). Either way, nothing to adopt.
                        return;
                    }
                    if let Some(turn) = &mut self.turn {
                        turn.start_pending = false;
                        if turn.native.is_none() {
                            turn.native = Some(id.clone());
                        }
                    }
                    self.on_turn_known().await;
                    if matches!(status, "completed" | "interrupted" | "failed") {
                        let turn = v.get("turn").cloned().unwrap_or(Value::Null);
                        self.complete_turn_from(&turn).await;
                    }
                }
                Err(e) => {
                    let message = e.to_string();
                    let outcome = match &e {
                        jsonl_rpc::RpcError::Remote(obj)
                            if usage::is_quota_error(&json!({"message": obj.message})) =>
                        {
                            TurnOutcome::UsageLimit {
                                reset_ms: self.server.rate_limits().reset_ms(),
                            }
                        }
                        _ => TurnOutcome::Failed {
                            message: format!("codex turn/start failed: {message}"),
                        },
                    };
                    // Codex refused the turn: no turn exists in its thread, so none is
                    // reported started (a revert must not count it).
                    self.end_turn(outcome).await;
                }
            },
            Call::Steer { turn } => {
                if let Err(e) = result {
                    // The turn ended or is not steerable: run the input as the next turn.
                    tracing::debug!(error = %e, "codex turn/steer refused; queueing as a turn");
                    self.queue.push_front(turn);
                    self.drain_queue().await;
                }
            }
            Call::Interrupt => {
                if let Err(e) = result {
                    tracing::warn!(error = %e, "codex turn/interrupt failed");
                }
            }
            Call::Unsubscribe => {
                self.finish_session(Some(0), None).await;
            }
            Call::RollbackTurns { turns } => {
                let before = result.as_ref().ok().and_then(|v| {
                    v["data"]
                        .as_array()?
                        .get(turns as usize - 1)?
                        .get("id")?
                        .as_str()
                        .map(str::to_owned)
                });
                match before {
                    Some(before) => self.revert(turns, before).await,
                    None => {
                        let why = match result {
                            Err(e) => e.to_string(),
                            Ok(_) => format!("Codex has fewer than {turns} turns in this thread"),
                        };
                        self.notice(
                            NoticeLevel::Error,
                            format!("the conversation was not rolled back: {why}"),
                        )
                        .await;
                        self.rollback_done().await;
                    }
                }
            }
            Call::Revert { turns } => {
                if let Err(e) = result {
                    // The actor checked the turn list before reverting anything; Codex refusing
                    // now means the thread changed underneath.
                    self.notice(
                        NoticeLevel::Error,
                        format!(
                            "Codex did not drop the last {turns} turn(s) of its conversation: {e}"
                        ),
                    )
                    .await;
                }
                self.rollback_done().await;
            }
        }
    }

    async fn rollback_done(&mut self) {
        self.rolling_back = false;
        self.next_rollback().await;
        self.drain_queue().await;
    }

    /// `git.revert` (SPEC §8): drops turns from the conversation with
    /// `thread/revert{beforeTurnId}`. The actor names the oldest dropped turn when it knows
    /// every dropped turn's id (and checked them against `thread/turns/list` before restoring
    /// files); otherwise the turn is found by counting `turns` back with `thread/turns/list`.
    /// Waits for the thread to be loaded: a thread Codex unloaded is resumed first.
    async fn next_rollback(&mut self) {
        if self.rolling_back || !self.ready || self.closing || self.waiting_closed.is_some() {
            return;
        }
        let Some(thread) = self.thread.clone() else {
            return;
        };
        if self.unloaded {
            if !self.pending_rollback.is_empty() {
                self.resume(thread, 0).await;
            }
            return;
        }
        let Some((turns, before)) = self.pending_rollback.pop_front() else {
            return;
        };
        if turns == 0 {
            return Box::pin(self.next_rollback()).await;
        }
        self.rolling_back = true;
        match before {
            Some(before) => self.revert(turns, before).await,
            None => {
                let params = json!({
                    "threadId": thread,
                    "limit": turns,
                    "sortDirection": "desc",
                    "itemsView": "notLoaded",
                });
                self.call(
                    "thread/turns/list",
                    params,
                    Call::RollbackTurns { turns },
                    None,
                )
                .await;
            }
        }
    }

    async fn revert(&mut self, turns: u32, before: String) {
        let thread = self.thread.clone().unwrap_or_default();
        let params = json!({"threadId": thread, "beforeTurnId": before});
        self.call("thread/revert", params, Call::Revert { turns }, None)
            .await;
    }

    async fn on_timer(&mut self, tag: u64) {
        match tag & TIMER_KIND_MASK {
            TIMER_FORCE => {
                // Only the timer armed by the current turn's interrupt may retire the
                // shared app-server; a stale one from an earlier turn is ignored.
                let generation = tag >> 8;
                let stuck = self
                    .turn
                    .as_ref()
                    .is_some_and(|t| t.interrupt_sent && t.force_gen == generation);
                if stuck {
                    // R3 §2.7: an interrupt that never completes retires the app-server.
                    self.emit(AdapterEvent::Error {
                        message:
                            "Codex did not finish the interrupted turn; restarting its app-server"
                                .into(),
                        will_retry: false,
                    })
                    .await;
                    self.end_turn(TurnOutcome::Interrupted).await;
                    self.server.retire_now();
                }
            }
            TIMER_CLOSING => {
                if let Some(attempt) = self.waiting_closed.take() {
                    let id = self.thread.clone().unwrap_or_default();
                    self.resume(id, attempt).await;
                }
            }
            _ => {}
        }
    }

    fn is_own(&self, thread: Option<&str>) -> bool {
        match (thread, &self.thread) {
            (Some(t), Some(own)) => t == own,
            (None, _) => true,
            _ => false,
        }
    }

    fn item_key(&self, thread: &str, item: &str) -> NativeKey {
        if self.is_own(Some(thread)) {
            NativeKey(item.to_string())
        } else {
            NativeKey(format!("{thread}/{item}"))
        }
    }

    async fn on_turn_known(&mut self) {
        let Some(turn) = &mut self.turn else { return };
        let emit_started = !turn.started_emitted;
        turn.started_emitted = true;
        let native = turn.native.clone();
        let interrupt = turn.interrupt_wanted && !turn.interrupt_sent;
        if emit_started {
            self.emit(AdapterEvent::TurnStarted {
                native_turn_id: native,
            })
            .await;
        }
        if interrupt {
            self.interrupt().await;
        }
        for t in std::mem::take(&mut self.held_steers) {
            self.steer(t).await;
        }
    }

    async fn on_note(&mut self, method: &str, params: Value) {
        let thread = params
            .get("threadId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let own = self.is_own(thread.as_deref());
        match method {
            "turn/started" => {
                let id = params
                    .get("turn")
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if !own {
                    return;
                }
                let Some(id) = id else { return };
                if self.finished.contains(&id) {
                    return;
                }
                match &mut self.turn {
                    Some(t) if t.native.is_none() => t.native = Some(id),
                    Some(_) => {}
                    None => {
                        // A turn Codex started itself (auto-continuation, resumed run).
                        self.turn = Some(Turn {
                            native: Some(id),
                            started_emitted: false,
                            start_pending: false,
                            interrupt_wanted: false,
                            interrupt_sent: false,
                            force_gen: 0,
                            cap: self.mode,
                            plan_item: None,
                        });
                    }
                }
                self.on_turn_known().await;
            }
            "turn/completed" => {
                if !own {
                    return;
                }
                let turn = params.get("turn").cloned().unwrap_or(Value::Null);
                self.complete_turn_from(&turn).await;
            }
            "item/started" | "item/completed" => {
                let Some(raw) = params.get("item").cloned() else {
                    return;
                };
                let thread = thread.unwrap_or_default();
                let item: cx::ThreadItem = serde_json::from_value(raw.clone())
                    .unwrap_or(cx::ThreadItem::Unknown(raw.clone()));
                self.track_children(&item);
                if method == "item/started" {
                    self.item_started(&thread, &item, raw).await;
                } else {
                    self.item_completed(&thread, &item, raw).await;
                }
            }
            "item/reasoning/summaryPartAdded" => {
                let thread = thread.unwrap_or_default();
                let item = params.get("itemId").and_then(Value::as_str).unwrap_or("");
                let idx = params
                    .get("summaryIndex")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let key = self.item_key(&thread, item);
                if let Some(st) = self.items.get_mut(&key)
                    && idx != st.reasoning_part
                    && st.text_len > 0
                {
                    st.reasoning_part = idx;
                    st.text_len += 2;
                    self.emit(AdapterEvent::TextDelta {
                        key,
                        text: "\n\n".into(),
                    })
                    .await;
                }
            }
            "turn/plan/updated" => {
                if !own {
                    return;
                }
                self.plan_updated(&params).await;
            }
            "thread/tokenUsage/updated" => {
                if !own {
                    return;
                }
                let id = params.get("turnId").and_then(Value::as_str);
                let running = self.turn.as_ref().and_then(|t| t.native.as_deref());
                let turn = running.filter(|r| id.is_none_or(|id| id == *r));
                if let Some(u) = params
                    .get("tokenUsage")
                    .and_then(|tu| self.tokens.update(turn, tu))
                {
                    self.emit(AdapterEvent::Usage { usage: u }).await;
                }
            }
            "account/rateLimits/updated" => {
                let windows = self.server.rate_limits().windows();
                self.emit(AdapterEvent::RateLimits { windows }).await;
            }
            "error" => {
                if !own {
                    return;
                }
                let message = params
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("codex error")
                    .to_string();
                // `willRetry: true` is Codex backing off on its own (429/overload): not
                // terminal, and never a reason to interrupt (R3 §5 #3, T3 #41249).
                let will_retry = params
                    .get("willRetry")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.emit(AdapterEvent::Error {
                    message,
                    will_retry,
                })
                .await;
            }
            "serverRequest/resolved" => {
                let id = params.get("requestId").map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                });
                if let Some(key) = id.and_then(|id| self.rpc_keys.remove(&id)) {
                    // Codex settled it (turn ended, withdrawn): drop our handler; its waiter
                    // answers a refusal Codex ignores (R3 §5 #10, T3 #35804).
                    self.requests.remove(&key);
                    self.emit(AdapterEvent::RequestWithdrawn { key }).await;
                }
            }
            "model/rerouted" => {
                if !own {
                    return;
                }
                if let Some(to) = params.get("toModel").and_then(Value::as_str) {
                    self.model = Some(to.to_string());
                    self.emit(AdapterEvent::ModelChanged {
                        model: to.to_string(),
                    })
                    .await;
                }
            }
            "thread/compacted" => {
                if own {
                    self.notice(NoticeLevel::Info, "Context compacted").await;
                }
            }
            "warning" | "configWarning" | "deprecationNotice" => {
                let msg = ["message", "summary", "details"]
                    .iter()
                    .find_map(|k| params.get(*k).and_then(Value::as_str))
                    .unwrap_or(method)
                    .to_string();
                self.notice(NoticeLevel::Warning, msg).await;
            }
            "mcpServer/startupStatus/updated" => {
                if !own {
                    return;
                }
                if params.get("status").and_then(Value::as_str) == Some("failed") {
                    let name = params.get("name").and_then(Value::as_str).unwrap_or("?");
                    let reauth = params.get("failureReason").and_then(Value::as_str)
                        == Some("reauthenticationRequired");
                    let msg = if reauth {
                        format!("MCP server {name} needs sign-in; sign in via tandem")
                    } else {
                        let err = params.get("error").and_then(Value::as_str).unwrap_or("");
                        format!("MCP server {name} failed to start {err}")
                            .trim()
                            .to_string()
                    };
                    self.notice(NoticeLevel::Warning, msg).await;
                }
            }
            "thread/closed" => {
                if !own {
                    return;
                }
                if let Some(attempt) = self.waiting_closed.take() {
                    let id = self.thread.clone().unwrap_or_default();
                    self.resume(id, attempt).await;
                } else if !self.closing {
                    // Unloaded underneath us: the next turn re-loads it.
                    self.unloaded = true;
                }
            }
            "thread/status/changed" => {
                if own
                    && params
                        .get("status")
                        .and_then(|s| s.get("type"))
                        .and_then(Value::as_str)
                        == Some("systemError")
                {
                    self.notice(
                        NoticeLevel::Error,
                        "Codex reported a system error for this thread",
                    )
                    .await;
                }
            }
            "thread/archived" if own => {
                self.notice(NoticeLevel::Info, "Thread archived in Codex")
                    .await;
            }
            _ => {}
        }
    }

    async fn complete_turn_from(&mut self, turn: &Value) {
        let id = turn.get("id").and_then(Value::as_str).map(str::to_owned);
        if let Some(id) = &id
            && self.finished.contains(id)
        {
            return;
        }
        match &mut self.turn {
            Some(t) => {
                if let (Some(native), Some(id)) = (&t.native, &id)
                    && native != id
                {
                    // Another turn's completion (a stale run): not ours.
                    return;
                }
                if t.native.is_none() {
                    t.native = id.clone();
                }
            }
            None => return,
        }
        if self.turn.as_ref().is_some_and(|t| !t.started_emitted) {
            self.on_turn_known().await;
        }
        let outcome = usage::outcome(turn, &self.server.rate_limits());
        self.end_turn(outcome).await;
    }

    /// Settles everything a turn left open and reports its outcome (SPEC §5: every terminal
    /// path settles tools and requests).
    async fn end_turn(&mut self, outcome: TurnOutcome) {
        let Some(turn) = self.turn.take() else { return };
        self.pending_feedback.clear();
        if let Some(id) = &turn.native {
            self.finished.insert(id.clone());
        }
        let status = match outcome {
            TurnOutcome::Completed => ItemStatus::Completed,
            _ => ItemStatus::Interrupted,
        };
        let mut open: Vec<NativeKey> = self.items.keys().cloned().collect();
        open.sort();
        for key in open {
            self.items.remove(&key);
            self.emit(AdapterEvent::ItemCompleted {
                key,
                status,
                final_text: None,
                raw: None,
            })
            .await;
        }
        if let Some(key) = turn.plan_item {
            self.emit(AdapterEvent::ItemCompleted {
                key,
                status: ItemStatus::Completed,
                final_text: None,
                raw: None,
            })
            .await;
        }
        let mut reqs: Vec<NativeKey> = self.requests.keys().cloned().collect();
        reqs.sort();
        for key in reqs {
            if let Some(r) = self.requests.remove(&key) {
                let _ = r.reply.send(refusal(&r.method));
            }
            self.rpc_keys.retain(|_, k| *k != key);
            self.emit(AdapterEvent::RequestWithdrawn { key }).await;
        }
        if !turn.started_emitted && turn.native.is_some() {
            // Started in Codex, ended before its start reached us. A turn whose id never
            // arrived (refused, or cut off before `turn/start` answered) is not reported
            // started: whether Codex holds it is unknown, and a revert checks Codex's own
            // turn list before relying on it.
            self.emit(AdapterEvent::TurnStarted {
                native_turn_id: turn.native.clone(),
            })
            .await;
        }
        self.emit(AdapterEvent::TurnCompleted { outcome }).await;
        // Steers that never found their turn run next.
        let held = std::mem::take(&mut self.held_steers);
        for (i, t) in held.into_iter().enumerate() {
            self.queue.insert(i, t);
        }
        self.drain_queue().await;
    }

    async fn finish_session(&mut self, code: Option<i32>, signal: Option<i32>) {
        if self.done {
            return;
        }
        self.done = true;
        for (_, r) in self.requests.drain() {
            let _ = r.reply.send(refusal(&r.method));
        }
        self.emit(AdapterEvent::Exited { code, signal }).await;
    }

    // ---- items ----------------------------------------------------------------------------

    fn track_children(&mut self, item: &cx::ThreadItem) {
        let own = self.thread.clone().unwrap_or_default();
        let (key, children): (String, Vec<String>) = match item {
            cx::ThreadItem::CollabAgentToolCall(c) => (c.id.clone(), c.receiver_thread_ids.clone()),
            cx::ThreadItem::SubAgentActivity(s) => (s.id.clone(), vec![s.agent_thread_id.clone()]),
            _ => return,
        };
        for child in children {
            if child.is_empty() || child == own {
                continue;
            }
            self.server.alias(&child, &own);
            self.child_parent
                .entry(child)
                .or_insert_with(|| NativeKey(key.clone()));
        }
    }

    async fn item_started(&mut self, thread: &str, item: &cx::ThreadItem, raw: Value) {
        let Some((kind, meta)) = describe(item) else {
            return;
        };
        let id = raw.get("id").and_then(Value::as_str).unwrap_or_default();
        let key = self.item_key(thread, id);
        if self.items.contains_key(&key) {
            return;
        }
        let parent = if self.is_own(Some(thread)) {
            None
        } else {
            self.child_parent.get(thread).cloned()
        };
        let paths = match item {
            // Sources and move destinations, so a rename out of the worktree counts too.
            cx::ThreadItem::FileChange(f) => Some(
                f.changes
                    .iter()
                    .flat_map(|c| {
                        let moved = match &c.kind {
                            cx::PatchChangeKind::Update(u) => u.move_path.clone(),
                            _ => None,
                        };
                        std::iter::once(c.path.clone()).chain(moved)
                    })
                    .collect(),
            ),
            _ => None,
        };
        self.items.insert(
            key.clone(),
            ItemState {
                text_len: 0,
                reasoning_part: 0,
                paths,
            },
        );
        self.emit(AdapterEvent::ItemStarted {
            key,
            kind,
            meta,
            parent,
            raw: Some(raw),
        })
        .await;
    }

    async fn item_completed(&mut self, thread: &str, item: &cx::ThreadItem, raw: Value) {
        if describe(item).is_none() {
            return;
        }
        let id = raw.get("id").and_then(Value::as_str).unwrap_or_default();
        let key = self.item_key(thread, id);
        if !self.items.contains_key(&key) {
            // Completed without a start (missed or never sent): open it first.
            self.item_started(thread, item, raw.clone()).await;
        }
        self.items.remove(&key);
        let (status, final_text, update) = settle(item);
        if let Some(meta) = update {
            self.emit(AdapterEvent::ItemUpdated {
                key: key.clone(),
                meta,
            })
            .await;
        }
        self.emit(AdapterEvent::ItemCompleted {
            key: key.clone(),
            status,
            final_text,
            raw: Some(raw),
        })
        .await;
        self.send_feedback(&key).await;
    }

    async fn on_delta(&mut self, thread: &str, item: &str, stream: Stream, text: String) {
        if text.is_empty() {
            return;
        }
        let key = self.item_key(thread, item);
        if !self.items.contains_key(&key) {
            // A delta before its item/started: open an item of the stream's kind.
            let kind = match stream {
                Stream::Agent => ItemKind::AssistantMessage,
                Stream::ReasoningSummary(_) | Stream::ReasoningText(_) => ItemKind::Reasoning,
                Stream::Plan => ItemKind::Plan,
                Stream::CommandOutput => ItemKind::Command,
                Stream::FileChangeOutput => ItemKind::FileChange,
            };
            let parent = if self.is_own(Some(thread)) {
                None
            } else {
                self.child_parent.get(thread).cloned()
            };
            self.items.insert(
                key.clone(),
                ItemState {
                    text_len: 0,
                    reasoning_part: 0,
                    paths: None,
                },
            );
            self.emit(AdapterEvent::ItemStarted {
                key: key.clone(),
                kind,
                meta: ItemMeta::default(),
                parent,
                raw: None,
            })
            .await;
        }
        if let Some(st) = self.items.get_mut(&key) {
            st.text_len += text.len();
        }
        // Appends only, never a re-snapshot of the growing text (R3 §5 #9, T3 #38244).
        self.emit(AdapterEvent::TextDelta { key, text }).await;
    }

    async fn plan_updated(&mut self, params: &Value) {
        let turn_id = params
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or("turn");
        let key = NativeKey(format!("plan:{turn_id}"));
        let steps = params.get("plan").cloned().unwrap_or(Value::Null);
        let rendered = render_plan(&steps, params.get("explanation").and_then(Value::as_str));
        let meta = ItemMeta {
            title: Some("Plan".into()),
            input: Some(json!({"plan": steps, "explanation": params.get("explanation")})),
            ..ItemMeta::default()
        };
        let Some(turn) = &mut self.turn else { return };
        if turn.plan_item.is_none() {
            turn.plan_item = Some(key.clone());
            self.emit(AdapterEvent::ItemStarted {
                key: key.clone(),
                kind: ItemKind::Plan,
                meta: meta.clone(),
                parent: None,
                raw: Some(params.clone()),
            })
            .await;
        }
        self.emit(AdapterEvent::ItemUpdated {
            key: key.clone(),
            meta: ItemMeta {
                title: Some(rendered),
                ..meta
            },
        })
        .await;
    }

    // ---- requests -------------------------------------------------------------------------

    async fn on_request(
        &mut self,
        id: jsonl_rpc::Id,
        method: String,
        params: Value,
        reply: oneshot::Sender<Result<Value, jsonl_rpc::ErrorObject>>,
    ) {
        let thread = params
            .get("threadId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let cap = self.turn.as_ref().map(|t| t.cap).unwrap_or(self.mode);
        let item = params
            .get("itemId")
            .and_then(Value::as_str)
            .map(|i| self.item_key(&thread, i));
        let key = NativeKey(format!("rpc:{}", key_of(&id)));
        let patch_paths = item
            .as_ref()
            .and_then(|k| self.items.get(k))
            .and_then(|st| st.paths.as_deref());
        if let Some(turn_cap) = self.turn_cap
            && let Some(axis) = codex_axis(&method, &params, patch_paths, &self.init.cwd)
        {
            use crate::trust::cap;
            match cap::decide(&turn_cap, cap, axis) {
                tandem_proto::CapLevel::Allow => {
                    let accept = RequestAnswer::Approval {
                        decision: ApprovalDecision::Accept,
                        feedback: None,
                    };
                    let _ = reply.send(Ok(response_for(&method, &params, &accept)));
                    return;
                }
                tandem_proto::CapLevel::Deny => {
                    let decline = RequestAnswer::Approval {
                        decision: ApprovalDecision::Decline,
                        feedback: None,
                    };
                    let _ = reply.send(Ok(response_for(&method, &params, &decline)));
                    self.notice(NoticeLevel::Warning, cap::denied_notice(axis, &method))
                        .await;
                    return;
                }
                // Asked through tandem below, never auto-accepted by full access.
                tandem_proto::CapLevel::Ask => {}
            }
        }
        let opened = match method.as_str() {
            "item/commandExecution/requestApproval" => {
                // Full access: Codex still asks for commands it deems dangerous; accept those,
                // but keep asking for managed-network host approvals (T3 behaviour).
                if cap == RuntimeMode::FullAccess
                    && self.turn_cap.is_none()
                    && params
                        .get("networkApprovalContext")
                        .is_none_or(Value::is_null)
                {
                    let _ = reply.send(Ok(json!({"decision": "accept"})));
                    return;
                }
                command_request(&params, cap)
            }
            "item/fileChange/requestApproval" => Some(Opened {
                kind: RequestKind::FileChange,
                title: "Apply file changes".into(),
                detail: params
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        params
                            .get("grantRoot")
                            .and_then(Value::as_str)
                            .map(|r| format!("Allow writes under {r}"))
                    }),
                options: basic_options(),
                questions: vec![],
                full_access_override: None,
            }),
            "item/permissions/requestApproval" => Some(Opened {
                kind: RequestKind::Permission,
                title: "Grant additional permissions".into(),
                detail: Some(
                    params
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            params
                                .get("permissions")
                                .map(Value::to_string)
                                .unwrap_or_default()
                        }),
                ),
                options: vec![
                    opt(ApprovalDecision::Accept, "Allow for this turn"),
                    opt(ApprovalDecision::AcceptForSession, "Allow for this session"),
                    opt(ApprovalDecision::Decline, "Deny"),
                ],
                questions: vec![],
                full_access_override: None,
            }),
            "item/tool/requestUserInput" => Some(Opened {
                kind: RequestKind::UserInput,
                title: "Codex has a question".into(),
                detail: None,
                options: vec![],
                questions: questions(&params),
                full_access_override: None,
            }),
            "mcpServer/elicitation/request" => {
                let mode = params.get("mode").and_then(Value::as_str).unwrap_or("");
                let server = params
                    .get("serverName")
                    .and_then(Value::as_str)
                    .unwrap_or("MCP");
                let message = params
                    .get("message")
                    .or_else(|| params.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let detail = match params.get("url").and_then(Value::as_str) {
                    Some(url) if mode == "url" => format!("{message}\n{url}"),
                    _ => message,
                };
                Some(Opened {
                    kind: RequestKind::McpElicitation,
                    title: format!("{server} asks for input"),
                    detail: Some(detail),
                    options: vec![],
                    questions: vec![],
                    full_access_override: None,
                })
            }
            _ => None,
        };
        let Some(o) = opened else {
            let _ = reply.send(refusal(&method));
            return;
        };
        self.rpc_keys.insert(key_of(&id), key.clone());
        self.requests.insert(
            key.clone(),
            OpenReq {
                method,
                params: params.clone(),
                reply,
            },
        );
        self.emit(AdapterEvent::RequestOpened {
            key,
            kind: o.kind,
            title: o.title,
            detail: o.detail,
            options: o.options,
            questions: o.questions,
            full_access_override: o.full_access_override,
            item,
            raw: Some(params),
        })
        .await;
    }

    async fn answer(&mut self, key: NativeKey, answer: RequestAnswer) {
        let Some(req) = self.requests.remove(&key) else {
            self.notice(NoticeLevel::Info, "That request was already resolved")
                .await;
            return;
        };
        self.rpc_keys.retain(|_, k| *k != key);
        let feedback = match &answer {
            RequestAnswer::Approval {
                decision: ApprovalDecision::Decline,
                feedback,
            } => feedback.clone(),
            _ => None,
        };
        let resp = response_for(&req.method, &req.params, &answer);
        let item = req.params.get("itemId").and_then(Value::as_str).map(|i| {
            let thread = req
                .params
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
            self.item_key(thread, i)
        });
        let _ = req.reply.send(Ok(resp));
        // Codex has no feedback field on a decline: the text follows as a steer once Codex
        // has settled the declined item (so it lands after the decline, deterministically).
        if let Some(text) = feedback.filter(|f| !f.trim().is_empty()) {
            match item {
                Some(item) if self.turn.is_some() => {
                    self.pending_feedback.insert(item, text);
                }
                _ => {}
            }
        }
    }

    async fn send_feedback(&mut self, item: &NativeKey) {
        let Some(text) = self.pending_feedback.remove(item) else {
            return;
        };
        if self.turn.is_none() {
            return;
        }
        let author = tandem_proto::Author {
            principal: tandem_proto::PrincipalId::from_parts(0, [0; 10]),
            kind: tandem_proto::AuthorKind::System,
            name: None,
        };
        let cap = self.turn.as_ref().map(|t| t.cap).unwrap_or(self.mode);
        self.steer(TurnSpec {
            text: format!("I declined that request: {text}"),
            attachments: vec![],
            author,
            cap,
            interaction: self.interaction,
            turn_cap: None,
        })
        .await;
    }
}

struct Opened {
    kind: RequestKind,
    title: String,
    detail: Option<String>,
    options: Vec<ApprovalOption>,
    questions: Vec<Question>,
    full_access_override: Option<FullAccessOverride>,
}

fn opt(decision: ApprovalDecision, label: &str) -> ApprovalOption {
    ApprovalOption {
        decision,
        label: label.into(),
        warning: None,
    }
}

fn basic_options() -> Vec<ApprovalOption> {
    vec![
        opt(ApprovalDecision::Accept, "Yes"),
        opt(ApprovalDecision::AcceptForSession, "Yes, for this session"),
        opt(ApprovalDecision::Decline, "No, continue without it"),
        opt(ApprovalDecision::Cancel, "No, and stop the turn"),
    ]
}

fn command_request(params: &Value, cap: RuntimeMode) -> Option<Opened> {
    let command = params.get("command").and_then(Value::as_str).unwrap_or("");
    let reason = params.get("reason").and_then(Value::as_str);
    let mut options = Vec::new();
    // `availableDecisions` lists what Codex accepts for this prompt; default to all four.
    let avail: Vec<String> = params
        .get("availableDecisions")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|d| match d {
                    Value::String(s) => s.clone(),
                    Value::Object(o) => o.keys().next().cloned().unwrap_or_default(),
                    _ => String::new(),
                })
                .collect()
        })
        .unwrap_or_else(|| {
            ["accept", "acceptForSession", "decline", "cancel"]
                .map(String::from)
                .to_vec()
        });
    for d in &avail {
        match d.as_str() {
            "accept" => options.push(opt(ApprovalDecision::Accept, "Yes")),
            "acceptForSession" => options.push(opt(
                ApprovalDecision::AcceptForSession,
                "Yes, for this session",
            )),
            "acceptWithExecpolicyAmendment" => {
                let prefix = params
                    .get("proposedExecpolicyAmendment")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                options.push(opt(
                    ApprovalDecision::AcceptAlways,
                    &format!("Yes, and don't ask again for `{prefix}`"),
                ));
            }
            "decline" => options.push(opt(ApprovalDecision::Decline, "No, continue without it")),
            "cancel" => options.push(opt(ApprovalDecision::Cancel, "No, and stop the turn")),
            _ => {}
        }
    }
    let network = params
        .get("networkApprovalContext")
        .filter(|v| !v.is_null());
    let title = if network.is_some() {
        "Allow network access".to_string()
    } else {
        "Run command".to_string()
    };
    let mut detail = command.to_string();
    if let Some(r) = reason {
        detail = if detail.is_empty() {
            r.to_string()
        } else {
            format!("{detail}\n{r}")
        };
    }
    Some(Opened {
        kind: RequestKind::Command,
        title,
        detail: Some(detail),
        options,
        questions: vec![],
        full_access_override: (cap == RuntimeMode::FullAccess)
            .then_some(FullAccessOverride::ProviderCheck),
    })
}

fn questions(params: &Value) -> Vec<Question> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .map(|qs| {
            qs.iter()
                .map(|q| Question {
                    id: q
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    prompt: q
                        .get("question")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    header: q
                        .get("header")
                        .and_then(Value::as_str)
                        .filter(|h| !h.is_empty())
                        .map(str::to_owned),
                    options: q
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|os| {
                            os.iter()
                                .map(|o| QuestionOption {
                                    label: o
                                        .get("label")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                    description: o
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .filter(|d| !d.is_empty())
                                        .map(str::to_owned),
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    multi_select: false,
                    allow_free_text: q.get("isOther").and_then(Value::as_bool).unwrap_or(false)
                        || q.get("options").is_none_or(Value::is_null),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The JSON-RPC result for an answered request.
pub fn response_for(method: &str, params: &Value, answer: &RequestAnswer) -> Value {
    match (method, answer) {
        ("item/commandExecution/requestApproval", RequestAnswer::Approval { decision, .. }) => {
            let d = match decision {
                ApprovalDecision::Accept => json!("accept"),
                ApprovalDecision::AcceptForSession => json!("acceptForSession"),
                ApprovalDecision::AcceptAlways => match params.get("proposedExecpolicyAmendment") {
                    Some(a) if a.is_array() => {
                        json!({"acceptWithExecpolicyAmendment": {"execpolicy_amendment": a}})
                    }
                    _ => json!("acceptForSession"),
                },
                ApprovalDecision::Decline => json!("decline"),
                ApprovalDecision::Cancel => json!("cancel"),
            };
            json!({"decision": d})
        }
        ("item/fileChange/requestApproval", RequestAnswer::Approval { decision, .. }) => {
            let d = match decision {
                ApprovalDecision::Accept => "accept",
                ApprovalDecision::AcceptForSession | ApprovalDecision::AcceptAlways => {
                    "acceptForSession"
                }
                ApprovalDecision::Decline => "decline",
                ApprovalDecision::Cancel => "cancel",
            };
            json!({"decision": d})
        }
        ("item/permissions/requestApproval", RequestAnswer::Approval { decision, .. }) => {
            match decision {
                ApprovalDecision::Accept => {
                    json!({"permissions": granted(params), "scope": "turn"})
                }
                ApprovalDecision::AcceptForSession | ApprovalDecision::AcceptAlways => {
                    json!({"permissions": granted(params), "scope": "session"})
                }
                // Deny is an empty grant (T3 `CodexAdapterV2.ts:777-790`).
                _ => json!({"permissions": {}, "scope": "turn"}),
            }
        }
        ("item/tool/requestUserInput", RequestAnswer::Input { answers, .. }) => {
            let mut out = serde_json::Map::new();
            for (id, v) in answers {
                let list: Vec<Value> = match v {
                    Value::Array(a) => a
                        .iter()
                        .map(|x| match x {
                            Value::String(_) => x.clone(),
                            other => json!(other.to_string()),
                        })
                        .collect(),
                    Value::String(_) => vec![v.clone()],
                    Value::Null => vec![],
                    other => vec![json!(other.to_string())],
                };
                out.insert(id.clone(), json!({"answers": list}));
            }
            json!({"answers": out})
        }
        ("mcpServer/elicitation/request", RequestAnswer::Elicitation { action, content }) => {
            let url_mode = params.get("mode").and_then(Value::as_str) == Some("url");
            let action = match action {
                ElicitationAction::Accept => "accept",
                // URL mode: `cancel`, never `decline` — Codex's browser plugin stores a decline
                // as a thread-wide site denial (R3 §5 #13, T3 `CodexMcpElicitation.ts:186-191`).
                ElicitationAction::Decline if url_mode => "cancel",
                ElicitationAction::Decline => "decline",
                ElicitationAction::Cancel => "cancel",
            };
            let mut r = json!({"action": action});
            if action == "accept"
                && let Some(c) = content
            {
                r["content"] = c.clone();
            }
            r
        }
        ("mcpServer/elicitation/request", RequestAnswer::Approval { decision, .. }) => {
            let url_mode = params.get("mode").and_then(Value::as_str) == Some("url");
            let action = match decision {
                ApprovalDecision::Accept
                | ApprovalDecision::AcceptForSession
                | ApprovalDecision::AcceptAlways => "accept",
                ApprovalDecision::Decline if !url_mode => "decline",
                _ => "cancel",
            };
            json!({"action": action})
        }
        // An answer of the wrong shape: refuse without approving anything.
        (m, _) => refusal(m).unwrap_or(Value::Null),
    }
}

/// Grants what was requested (`permissions` echoes the request's profile).
fn granted(params: &Value) -> Value {
    params.get("permissions").cloned().unwrap_or(json!({}))
}

/// Item kind and start-time metadata; `None` for items tandem does not show (the user's own
/// prompt, which the actor already recorded).
fn describe(item: &cx::ThreadItem) -> Option<(ItemKind, ItemMeta)> {
    use cx::ThreadItem as T;
    let mut meta = ItemMeta::default();
    let kind = match item {
        T::UserMessage(_) | T::HookPrompt(_) => return None,
        T::AgentMessage(m) => {
            if matches!(m.phase, Some(cx::MessagePhase::Commentary)) {
                meta.title = Some("commentary".into());
            }
            ItemKind::AssistantMessage
        }
        T::Reasoning(_) => ItemKind::Reasoning,
        T::Plan(_) => ItemKind::Plan,
        T::CommandExecution(c) => {
            meta.title = Some(c.command.clone());
            meta.tool_name = Some("shell".into());
            meta.input = Some(json!({"command": c.command, "cwd": c.cwd}));
            ItemKind::Command
        }
        T::FileChange(f) => {
            meta.paths = f.changes.iter().map(|c| c.path.clone()).collect();
            meta.title = Some(match meta.paths.len() {
                1 => format!("Edit {}", meta.paths[0]),
                n => format!("Edit {n} files"),
            });
            ItemKind::FileChange
        }
        T::McpToolCall(m) => {
            meta.tool_name = Some(m.tool.clone());
            meta.mcp_server = Some(m.server.clone());
            meta.input = m.arguments.clone();
            meta.title = Some(format!("{}.{}", m.server, m.tool));
            ItemKind::McpToolCall
        }
        T::DynamicToolCall(d) => {
            meta.tool_name = Some(d.tool.clone());
            meta.input = d.arguments.clone();
            ItemKind::ToolCall
        }
        T::CollabAgentToolCall(c) => {
            meta.title = Some(c.tool.as_str().to_string());
            meta.input = c.prompt.clone().map(Value::String);
            ItemKind::Subagent
        }
        T::SubAgentActivity(s) => {
            meta.title = Some(s.agent_path.clone());
            ItemKind::Subagent
        }
        T::WebSearch(w) => {
            meta.title = Some(w.query.clone());
            ItemKind::WebSearch
        }
        T::EnteredReviewMode(_) | T::ExitedReviewMode(_) | T::ContextCompaction(_) => {
            ItemKind::Notice
        }
        other => {
            meta.tool_name = other.tag().map(str::to_owned);
            ItemKind::ToolCall
        }
    };
    Some((kind, meta))
}

/// Final status, authoritative text and a metadata update for a completed item.
fn settle(item: &cx::ThreadItem) -> (ItemStatus, Option<String>, Option<ItemMeta>) {
    use cx::ThreadItem as T;
    fn status(s: &str) -> ItemStatus {
        match s {
            "failed" => ItemStatus::Failed,
            "declined" => ItemStatus::Declined,
            _ => ItemStatus::Completed,
        }
    }
    match item {
        T::AgentMessage(m) => (ItemStatus::Completed, Some(m.text.clone()), None),
        T::Reasoning(r) => {
            let text = r
                .summary
                .as_ref()
                .filter(|s| !s.is_empty())
                .or(r.content.as_ref())
                .map(|parts| parts.join("\n\n"));
            (ItemStatus::Completed, text.filter(|t| !t.is_empty()), None)
        }
        T::Plan(p) => (ItemStatus::Completed, Some(p.text.clone()), None),
        T::CommandExecution(c) => {
            let update = c.exit_code.map(|code| ItemMeta {
                title: Some(c.command.clone()),
                tool_name: Some("shell".into()),
                input: Some(json!({"command": c.command, "cwd": c.cwd})),
                exit_code: Some(code as i32),
                ..ItemMeta::default()
            });
            (
                status(c.status.as_str()),
                c.aggregated_output.clone(),
                update,
            )
        }
        T::FileChange(f) => (status(f.status.as_str()), None, None),
        T::McpToolCall(m) => {
            let text = match (&m.error, &m.result) {
                (Some(e), _) => Some(e.message.clone()),
                (None, Some(r)) => {
                    let parts: Vec<String> = r
                        .content
                        .iter()
                        .filter_map(|c| c.get("text").and_then(Value::as_str).map(str::to_owned))
                        .collect();
                    (!parts.is_empty()).then(|| parts.join("\n"))
                }
                _ => None,
            };
            (status(m.status.as_str()), text, None)
        }
        T::DynamicToolCall(d) => (
            if d.success == Some(false) {
                ItemStatus::Failed
            } else {
                status(d.status.as_str())
            },
            None,
            None,
        ),
        T::EnteredReviewMode(r) => (ItemStatus::Completed, Some(r.review.clone()), None),
        T::ExitedReviewMode(r) => (ItemStatus::Completed, Some(r.review.clone()), None),
        T::ContextCompaction(_) => (
            ItemStatus::Completed,
            Some("Context compacted".into()),
            None,
        ),
        _ => (ItemStatus::Completed, None, None),
    }
}

fn render_plan(steps: &Value, explanation: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(e) = explanation.filter(|e| !e.is_empty()) {
        out.push_str(e);
        out.push('\n');
    }
    for s in steps.as_array().into_iter().flatten() {
        let mark = match s.get("status").and_then(Value::as_str) {
            Some("completed") => "[x]",
            Some("inProgress") => "[~]",
            _ => "[ ]",
        };
        let step = s.get("step").and_then(Value::as_str).unwrap_or("");
        out.push_str(&format!("{mark} {step}\n"));
    }
    out.trim_end().to_string()
}

/// Codex's `/`-commands: its enabled skills (`skills/list`).
pub fn commands_from(skills: &[cx::SkillMetadata]) -> Vec<CommandInfo> {
    skills
        .iter()
        .filter(|s| s.enabled)
        .map(|s| CommandInfo {
            name: s.name.clone(),
            description: s
                .short_description
                .clone()
                .or_else(|| Some(s.description.clone()))
                .filter(|d| !d.is_empty()),
            argument_hint: None,
            skill: true,
        })
        .collect()
}

/// `model/list` entries → tandem's catalog.
pub fn models_from(raw: &[Value]) -> Vec<ModelInfo> {
    raw.iter()
        .filter(|m| m.get("hidden").and_then(Value::as_bool) != Some(true))
        .filter_map(|m| {
            let id = m.get("id").and_then(Value::as_str)?.to_string();
            let label = m
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let mut efforts: Vec<Effort> = m
                .get("supportedReasoningEfforts")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|e| e.get("reasoningEffort").and_then(Value::as_str))
                        .filter_map(spawn::effort_from_codex)
                        .collect()
                })
                .unwrap_or_default();
            efforts.dedup();
            Some(ModelInfo {
                id,
                label,
                efforts,
                default_effort: m
                    .get("defaultReasoningEffort")
                    .and_then(Value::as_str)
                    .and_then(spawn::effort_from_codex),
                images: m
                    .get("inputModalities")
                    .and_then(Value::as_array)
                    .is_none_or(|a| a.iter().any(|x| x.as_str() == Some("image"))),
            })
        })
        .collect()
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// A `thread/resume` error (lowercased) that says Codex has no such thread: "no rollout found
/// for thread id …" (codex 0.173, checked against the binary) or "thread not found: …".
fn resume_target_missing(lower: &str) -> bool {
    lower.contains("no rollout found") || lower.contains("thread not found")
}

/// The Codex policy of a capped turn (M5 §6): approvals `untrusted` (anything beyond trusted
/// reads asks, and `on_request` decides by axis); a workspace-write sandbox from
/// auto-accept-edits up (read-only below), with network only when the cap allows it.
fn capped_policy(cap: &tandem_proto::TurnCap, effective: RuntimeMode) -> spawn::Policy {
    let network = crate::trust::cap::decide(cap, effective, crate::trust::cap::Axis::Network)
        == tandem_proto::CapLevel::Allow;
    let (sandbox_policy, sandbox_mode) =
        if cap.effective_mode(effective) >= RuntimeMode::AutoAcceptEdits {
            (
                json!({"type": "workspaceWrite", "networkAccess": network}),
                "workspace-write",
            )
        } else {
            (json!({"type": "readOnly"}), "read-only")
        };
    spawn::Policy {
        approval: json!("untrusted"),
        sandbox_policy,
        sandbox_mode,
        reviewer: "user",
    }
}

/// The cap axis of a Codex server request; `None` for requests the cap does not govern
/// (questions, elicitations).
///
/// A fileChange approval carries no paths (only `grantRoot`/`itemId`/`reason`), and with
/// approvals `untrusted` Codex asks for every patch, including ones outside the writable
/// roots; so the patch is judged by the paths of its fileChange item (`patch_paths`), and a
/// patch whose paths are unknown counts as a write outside the worktree.
fn codex_axis(
    method: &str,
    params: &Value,
    patch_paths: Option<&[String]>,
    cwd: &std::path::Path,
) -> Option<crate::trust::cap::Axis> {
    use crate::trust::cap::{Axis, write_axis};
    match method {
        "item/commandExecution/requestApproval" => Some(
            if params
                .get("networkApprovalContext")
                .is_some_and(|v| !v.is_null())
            {
                Axis::Network
            } else {
                Axis::Exec
            },
        ),
        "item/fileChange/requestApproval" => {
            let root = params.get("grantRoot").and_then(Value::as_str);
            let mut targets: Vec<&str> = root.into_iter().collect();
            match patch_paths {
                Some(paths) if !paths.is_empty() => {
                    targets.extend(paths.iter().map(String::as_str))
                }
                // Unknown paths: never assume the patch stays inside.
                _ => return Some(Axis::WritesOutside),
            }
            Some(
                if targets.iter().all(|p| {
                    write_axis(Some(std::path::Path::new(p)), Some(cwd), cwd) == Axis::WritesInside
                }) {
                    Axis::WritesInside
                } else {
                    Axis::WritesOutside
                },
            )
        }
        "item/tool/requestUserInput" | "mcpServer/elicitation/request" => None,
        // Additional permissions and anything new count as exec.
        _ => Some(Axis::Exec),
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;
    use tandem_proto::{CapLevel, TurnCap};

    #[test]
    fn capped_turns_run_untrusted_without_network() {
        let p = capped_policy(&TurnCap::NON_OWNER_DEFAULT, RuntimeMode::FullAccess);
        assert_eq!(p.approval, json!("untrusted"));
        assert_eq!(p.sandbox_policy["type"], "workspaceWrite");
        assert_eq!(p.sandbox_policy["networkAccess"], false);
        let open = TurnCap {
            mode: RuntimeMode::FullAccess,
            network: CapLevel::Allow,
            ..TurnCap::NON_OWNER_DEFAULT
        };
        assert_eq!(
            capped_policy(&open, RuntimeMode::FullAccess).sandbox_policy["networkAccess"],
            true
        );
        assert_eq!(
            capped_policy(&open, RuntimeMode::ApprovalRequired).sandbox_policy["type"],
            "readOnly"
        );
        let cwd = std::path::Path::new("/w");
        assert_eq!(
            codex_axis(
                "item/commandExecution/requestApproval",
                &json!({}),
                None,
                cwd
            ),
            Some(crate::trust::cap::Axis::Exec)
        );
        assert_eq!(
            codex_axis(
                "item/commandExecution/requestApproval",
                &json!({"networkApprovalContext": {"host": "x"}}),
                None,
                cwd
            ),
            Some(crate::trust::cap::Axis::Network)
        );
        assert_eq!(
            codex_axis(
                "item/fileChange/requestApproval",
                &json!({"grantRoot": "/etc"}),
                Some(&["/w/a.rs".to_string()]),
                cwd
            ),
            Some(crate::trust::cap::Axis::WritesOutside)
        );
        let inside = ["/w/src/a.rs".to_string(), "b.rs".to_string()];
        assert_eq!(
            codex_axis(
                "item/fileChange/requestApproval",
                &json!({}),
                Some(&inside),
                cwd
            ),
            Some(crate::trust::cap::Axis::WritesInside)
        );
        // A patch to ~/.bashrc, or one whose paths are unknown, is a write outside.
        let outside = ["/w/a.rs".to_string(), "/home/u/.bashrc".to_string()];
        assert_eq!(
            codex_axis(
                "item/fileChange/requestApproval",
                &json!({}),
                Some(&outside),
                cwd
            ),
            Some(crate::trust::cap::Axis::WritesOutside)
        );
        assert_eq!(
            codex_axis("item/fileChange/requestApproval", &json!({}), None, cwd),
            Some(crate::trust::cap::Axis::WritesOutside)
        );
        assert_eq!(
            codex_axis("item/tool/requestUserInput", &json!({}), None, cwd),
            None
        );
    }
}
