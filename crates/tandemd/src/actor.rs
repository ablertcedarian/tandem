//! ThreadActor (SPEC §4.1): one tokio task per loaded thread serializes client commands,
//! adapter events and effect results. All logic lives in [`decide`], which does no I/O; the task
//! around it ([`task`]) commits the decision's batch, publishes its events after the commit, and
//! runs effects.
//!
//! `decide` takes the state by `&mut` instead of returning a new one: in-progress text can be
//! megabytes, and cloning it per token would dwarf everything else the actor does. A decision
//! whose commit fails is never rolled back in memory; the task unloads instead and the next
//! command reloads the thread from the store, which is the single source of truth.

pub mod ring;
pub mod shim;
pub mod task;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use tandem_proto::{
    Author, CheckpointInfo, CheckpointState, CommandInfo, ErrorCode, Event, ItemId, ItemKind,
    ItemMeta, ItemSnapshot, ItemStatus, NoticeLevel, OpId, OpenRequest, Principal, QueueEntry,
    RequestAnswer, RequestId, RequestKind, Resolution, Rpc, RpcError, RpcOk, RunId, RunOutcome,
    RuntimeMode, Seq, ThreadStatus, ThreadSummary, TokenUsage, TurnCap, TurnInput, WorktreeInfo,
};
use tandem_store::{ChunkPolicy, ChunkWrite, ProjectionOp, RunRow};

use crate::accounts::effective_account;
use crate::git::checkpoint::TurnLog;
use crate::harness::{
    AdapterEvent, Caps, KeptTurn, NativeKey, RollbackPlan, SessionCommand, TurnOutcome, TurnSpec,
};
use crate::outbox::Effect;

pub use task::{ActorContext, ActorMsg};

/// Unload after this long idle with no subscribers and no live harness.
pub const UNLOAD_AFTER: Duration = Duration::from_secs(600);
/// Live text deltas are coalesced per item and published at most once per tick.
pub const COALESCE_TICK: Duration = Duration::from_millis(16);
/// Resuming opens in a row that exit before the session starts, after which the stored id is
/// given up on (see [`ThreadState::failed_resumes`]).
pub const MAX_FAILED_RESUMES: u32 = 3;
/// Chunk flush cadence floor for in-progress items with and without viewers (SPEC §4.2). Size
/// is the actual trigger; see [`ChunkPolicy`].
pub const CHUNK_FLUSH_VIEWED: Duration = Duration::from_secs(1);
pub const CHUNK_FLUSH_UNVIEWED: Duration = Duration::from_millis(250);
/// Live ring caps (recent durable frames kept for subscribers that catch up from memory).
pub const LIVE_RING_IDLE_BYTES: usize = 256 * 1024;
pub const LIVE_RING_STREAMING_BYTES: usize = 4 * 1024 * 1024;
/// Longest accepted thread title, in bytes.
pub const MAX_TITLE: usize = 200;
/// A thread's title until someone (or the title model) names it.
pub const DEFAULT_TITLE: &str = "New thread";

/// An in-flight item. Finished bodies are read from the store, never kept here.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveItem {
    pub item_id: ItemId,
    pub native: Option<NativeKey>,
    pub run_id: Option<RunId>,
    pub ordinal: u64,
    pub kind: ItemKind,
    pub meta: ItemMeta,
    /// Text streamed so far (bytes); `persisted_len` of it is in `item_chunks`.
    pub text: String,
    pub persisted_len: u64,
    /// When the last chunk was written (or the item started).
    pub flushed_ms: u64,
}

impl LiveItem {
    pub fn snapshot(&self) -> ItemSnapshot {
        ItemSnapshot {
            item_id: self.item_id,
            run_id: self.run_id,
            ordinal: self.ordinal,
            kind: self.kind,
            status: ItemStatus::InProgress,
            author: None,
            meta: self.meta.clone(),
            text: self.text.clone(),
            text_len: self.text.len() as u64,
        }
    }
}

/// The run in progress.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveRun {
    pub run_id: RunId,
    pub ordinal: u64,
    pub initiator: Author,
    pub effective_mode: RuntimeMode,
    pub started_ms: u64,
    /// The harness confirmed the turn started.
    pub turn_started: bool,
    /// The task handed `SendTurn` to the session. Until then a stop cancels the run locally
    /// (it may be waiting on the session, the setup script or the start snapshot).
    pub dispatched: bool,
    pub usage: Option<TokenUsage>,
    /// Who asked to stop, for `RunOutcome::Interrupted { by }`.
    pub stopped_by: Option<Author>,
    /// Checkpoint ordinal this run captures when it ends (SPEC §8); `None` outside git.
    pub checkpoint: Option<u32>,
    /// The turn as sent, kept to send it again after a failed native resume.
    pub spec: Option<TurnSpec>,
    /// The session starts fresh on another harness or account: the task prefixes the turn
    /// with a portable handoff of the history before `ordinal` (SPEC §5, §6). Holds the
    /// transition named in the handoff header.
    pub handoff: Option<String>,
    /// Already retried by handoff after a failed native resume.
    pub resume_retried: bool,
    /// The harness turns this run ran, stored with the run when it ends (`thread.rewind`).
    pub turns: TurnLog,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionPhase {
    #[default]
    Closed,
    /// An `OpenSession` effect is running; harness commands wait for it.
    Opening,
    Open,
}

/// Everything `decide` may look at. Small by construction (SPEC §4.1 actor memory model):
/// metadata, open requests, the queue and in-progress text only.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadState {
    /// The account the next `selection.harness` lands on (`accounts.own_login_last`); set by
    /// the task for that one decision.
    pub switch_account: Option<tandem_proto::AccountId>,
    pub summary: ThreadSummary,
    pub head_seq: Seq,
    pub next_ordinal: u64,
    pub run: Option<ActiveRun>,
    pub live_items: Vec<LiveItem>,
    pub open_requests: HashMap<RequestId, OpenRequest>,
    /// Native key of each open request, for `SessionCommand::Answer`.
    pub request_keys: HashMap<RequestId, NativeKey>,
    pub queue: Vec<QueueEntry>,
    /// Capabilities of the selected harness (from the driver, refreshed by `SessionStarted`).
    pub caps: Caps,
    pub session: SessionPhase,
    /// The harness session the next open resumes: the one of the current selection.
    pub native_session_id: Option<String>,
    /// Persisted native session ids per (harness, account) (store `native_sessions`), so a
    /// thread resumes its conversation after an idle unload or a restart (review B2), and
    /// switching harness or account back and forth resumes the right one.
    pub native_sessions: HashMap<(tandem_proto::HarnessRef, tandem_proto::AccountId), String>,
    /// Persisted fork points of [`Self::native_sessions`] (store `native_sessions.fork_at`): a
    /// Claude revert that has not yet run its fork survives an unload or a restart.
    pub native_forks: HashMap<(tandem_proto::HarnessRef, tandem_proto::AccountId), String>,
    /// The open session reported `SessionStarted` (a resume that fails exits before it).
    pub session_started: bool,
    /// Opens in a row that exited before `SessionStarted` while resuming (in memory only).
    /// The id is kept through a few, since those are mostly crashes, a retired app-server or a
    /// refused lease; [`MAX_FAILED_RESUMES`] in a row means the harness cannot resume it, even
    /// without a [`AdapterEvent::ResumeNotFound`] this driver version recognizes.
    pub failed_resumes: u32,
    /// The harness's last final error (`AdapterEvent::Error`, no retry) in this session: when
    /// the harness then exits mid-turn, the run fails with this instead of a bare exit status.
    pub last_error: Option<String>,
    /// With `native_session_id`: the next session opens as a fork cut after this turn
    /// (`Caps::rollback_by_fork` reverts). Persisted with the session id until the fork's
    /// first turn stores its own id.
    pub fork_at: Option<String>,
    /// The harness and account the conversation last ran on, when the next session starts
    /// without it (a switch): the next turn carries a portable handoff from there. Persisted
    /// (store `thread_handoffs`) until a run takes it.
    pub handoff_from: Option<String>,
    /// The open session resumed `native_session_id` rather than starting fresh.
    pub session_resumed: bool,
    /// A title was asked for this actor's lifetime (one per thread while it is untitled).
    pub title_requested: bool,
    /// The model the open session runs, from `SessionStarted` and `ModelChanged` (in memory
    /// only): an effort change re-sends it when the selection names no model.
    pub session_model: Option<String>,
    /// Slash commands and skills from the latest `SessionStarted` (for `command.list`).
    pub commands: Vec<CommandInfo>,
    /// Subscribers right now; picks the chunk cadence.
    pub viewers: usize,
    /// The last run failed or was cut off; shown until the next run starts.
    pub last_outcome: Option<ThreadStatus>,
    pub deleted: bool,
    /// Size and age triggers for chunk writes; the cadence floor depends on `viewers`.
    pub chunk_policy: ChunkPolicy,
    /// The thread works inside a git work tree: turns capture checkpoints.
    pub git: bool,
    /// Checkpoints by ordinal (from the refs at load, then from captures).
    pub checkpoints: Vec<CheckpointInfo>,
    /// Highest ordinal handed to a run; its capture may still be on the lane.
    pub assigned_checkpoint: Option<u32>,
    /// Checkpoints of runs that never reached the harness (`Tandem-Turn: no`): the
    /// conversation has no turn for them, so a revert does not count them.
    pub no_turn: BTreeSet<u32>,
    /// The harness turns behind each checkpoint (from the refs at load, then from
    /// `TurnStarted`): which conversation they ran in and the ids the harness gave them. A
    /// turn the harness starts on its own (a refused steer run as a turn, a wake turn) counts
    /// toward the checkpoint captured next.
    pub turn_logs: BTreeMap<u32, TurnLog>,
    /// Latest usage the harness reported, kept across runs for the context % indicator.
    pub last_usage: Option<TokenUsage>,
    /// How the newest finished run ended (cleared when a run starts), for snapshots.
    pub last_run_outcome: Option<RunOutcome>,
    /// Where attachments are materialized as files for the harness
    /// (`<dir>/<sha256>/<name>`); the effect executor writes them before the turn is sent.
    pub attachments_dir: std::path::PathBuf,
    // ---- M5 trust
    /// The cap of the principal whose command is being decided (`None`: the owner). Set by
    /// the task from the trust directory right before each command.
    pub caller_cap: Option<TurnCap>,
    /// Caps of queued prompts a non-owner wrote or edited, by item id.
    pub queue_caps: HashMap<ItemId, TurnCap>,
    /// Recent comments by non-owners with their author's cap: an owner prompt that carries one
    /// (a composer chip) counts as that author's input (M5 §6).
    pub foreign_comments: Vec<(String, TurnCap)>,
}

/// Non-owner comments remembered for chip detection.
const FOREIGN_COMMENTS: usize = 200;

impl ThreadState {
    pub fn new(summary: ThreadSummary, caps: Caps) -> Self {
        Self {
            head_seq: summary.head_seq,
            summary,
            next_ordinal: 0,
            run: None,
            live_items: Vec::new(),
            open_requests: HashMap::new(),
            request_keys: HashMap::new(),
            queue: Vec::new(),
            caps,
            session: SessionPhase::Closed,
            native_session_id: None,
            native_sessions: HashMap::new(),
            native_forks: HashMap::new(),
            session_started: false,
            failed_resumes: 0,
            last_error: None,
            fork_at: None,
            handoff_from: None,
            session_resumed: false,
            title_requested: false,
            session_model: None,
            commands: Vec::new(),
            viewers: 0,
            last_outcome: None,
            deleted: false,
            chunk_policy: ChunkPolicy::default(),
            git: false,
            checkpoints: Vec::new(),
            assigned_checkpoint: None,
            no_turn: BTreeSet::new(),
            turn_logs: BTreeMap::new(),
            last_usage: None,
            last_run_outcome: None,
            attachments_dir: std::env::temp_dir().join("tandem-attachments"),
            caller_cap: None,
            switch_account: None,
            queue_caps: HashMap::new(),
            foreign_comments: Vec::new(),
        }
    }

    /// Lowers the thread's taint cap to include `cap` (sets the taint first time), emitting
    /// `thread.tainted` when anything changed (M5 §6).
    fn taint(&mut self, d: &mut Decision, cap: TurnCap) {
        let new = self.summary.taint_cap.map_or(cap, |c| c.min(cap));
        if self.summary.tainted && self.summary.taint_cap == Some(new) {
            return;
        }
        self.summary.tainted = true;
        self.summary.taint_cap = Some(new);
        d.events.push(Event::ThreadTainted {
            tainted: true,
            cap: Some(new),
        });
    }

    /// The cap of an owner prompt that carries a non-owner's comment text (a chip).
    fn chip_cap(&self, text: &str) -> Option<TurnCap> {
        self.foreign_comments
            .iter()
            .filter(|(c, _)| c.trim().len() >= 4 && text.contains(c.trim()))
            .map(|(_, cap)| *cap)
            .reduce(TurnCap::min)
    }

    /// The ordinal the next run's checkpoint gets: checkpoint 0 is the state before the first
    /// turn, checkpoint n the state after turn n.
    pub fn next_checkpoint(&self) -> u32 {
        let captured = self.checkpoints.last().map(|c| c.ordinal);
        captured.max(self.assigned_checkpoint).map_or(1, |o| o + 1)
    }

    pub fn active_run(&self) -> Option<RunId> {
        self.run.as_ref().map(|r| r.run_id)
    }

    pub fn live_item(&self, item_id: ItemId) -> Option<&LiveItem> {
        self.live_items.iter().find(|i| i.item_id == item_id)
    }

    /// The (harness, account) the selection runs on: the key of [`Self::native_sessions`].
    pub fn native_key(&self) -> (tandem_proto::HarnessRef, tandem_proto::AccountId) {
        let sel = &self.summary.selection;
        (
            sel.harness.clone(),
            crate::accounts::effective_account(sel.account_id, &sel.harness),
        )
    }

    /// The selection's persisted native session, as the next session's resume target.
    pub fn restore_native_session(&mut self) {
        let key = self.native_key();
        self.native_session_id = self.native_sessions.get(&key).cloned();
        self.fork_at = self
            .native_session_id
            .as_ref()
            .and_then(|_| self.native_forks.get(&key).cloned());
    }

    /// Remembers (or with `None` forgets) the selection's native session id, durably. A plain
    /// id drops any pending fork point.
    fn set_native_session(&mut self, d: &mut Decision, id: Option<String>, now: u64) {
        self.persist_native(d, id, None, now);
    }

    /// Remembers the selection's native session id and the turn its next session forks after
    /// (Claude rollback), durably; `id: None` forgets both.
    fn persist_native(
        &mut self,
        d: &mut Decision,
        id: Option<String>,
        fork_at: Option<String>,
        now: u64,
    ) {
        let key = self.native_key();
        let fork_at = fork_at.filter(|_| id.is_some());
        let changed = self.native_sessions.get(&key) != id.as_ref()
            || self.native_forks.get(&key) != fork_at.as_ref();
        self.native_session_id = id.clone();
        self.fork_at = fork_at.clone();
        if !changed {
            return;
        }
        match &id {
            Some(id) => {
                self.native_sessions.insert(key.clone(), id.clone());
            }
            None => {
                self.native_sessions.remove(&key);
            }
        }
        match &fork_at {
            Some(at) => {
                self.native_forks.insert(key.clone(), at.clone());
            }
            None => {
                self.native_forks.remove(&key);
            }
        }
        d.ops.push(ProjectionOp::SetNativeSession {
            thread_id: self.summary.thread_id,
            harness: key.0,
            account_id: key.1,
            native_session_id: id,
            fork_at,
            at_ms: now,
        });
    }

    /// Sets (or with `None` clears) the portable handoff the next fresh session gets, durably.
    fn set_handoff(&mut self, d: &mut Decision, from: Option<String>, now: u64) {
        if self.handoff_from == from {
            return;
        }
        self.handoff_from = from.clone();
        d.ops.push(ProjectionOp::SetHandoff {
            thread_id: self.summary.thread_id,
            handoff_from: from,
            at_ms: now,
        });
    }

    /// Nothing is running, waiting or streaming: the session may close and the actor unload.
    pub fn is_quiet(&self) -> bool {
        self.run.is_none() && self.live_items.is_empty() && self.queue.is_empty()
    }

    fn item_by_key(&mut self, key: &NativeKey) -> Option<&mut LiveItem> {
        self.live_items
            .iter_mut()
            .find(|i| i.native.as_ref() == Some(key))
    }

    fn take_ordinal(&mut self) -> u64 {
        let o = self.next_ordinal;
        self.next_ordinal += 1;
        o
    }

    fn derive_status(&self) -> ThreadStatus {
        if self.run.is_none() {
            return self.last_outcome.unwrap_or(ThreadStatus::Idle);
        }
        let waiting_input = self
            .open_requests
            .values()
            .any(|r| matches!(r.kind, RequestKind::UserInput | RequestKind::McpElicitation));
        if waiting_input {
            ThreadStatus::WaitingForInput
        } else if !self.open_requests.is_empty() {
            ThreadStatus::WaitingForApproval
        } else {
            ThreadStatus::Running
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Command {
        principal: Principal,
        op_id: Option<OpId>,
        rpc: Rpc,
    },
    Adapter(AdapterEvent),
    /// An effect finished (harness session opened, ...).
    EffectDone {
        effect: Effect,
        result: Result<(), String>,
    },
    /// The chunk-flush timer fired.
    Tick,
    /// The session idle timer fired: close a warm session the thread no longer uses.
    IdleClose,
    /// A checkpoint capture finished (whatever its state).
    Checkpoint(CheckpointInfo),
    /// Something worth a thread notice happened outside the harness (a setup script failed).
    Notice {
        level: NoticeLevel,
        message: String,
    },
    /// The title model named the thread (SPEC §12 titles); applied only while the thread
    /// still has its default title.
    TitleGenerated {
        title: String,
    },
    /// A fresh recap of the thread (`harness::recap`). Not activity: it moves nothing in lists.
    Recapped {
        recap: tandem_proto::ThreadRecap,
    },
    /// A git command (`git.revert`, `git.worktree_create`) whose file work the task already
    /// did; `decide` records the outcome and replies.
    Git {
        principal: Principal,
        op_id: Option<OpId>,
        outcome: GitOutcome,
    },
    // ---- M5 trust
    /// Trust events to record on the thread (`member.*`, `thread.pty_view`), by `principal`.
    Events {
        principal: Principal,
        events: Vec<Event>,
    },
    /// A non-owner's attachment reached the thread outside a command: taint with its cap.
    Taint {
        cap: TurnCap,
    },
}

/// What the task's git work for a command came to.
#[derive(Debug, Clone, PartialEq)]
pub enum GitOutcome {
    /// Files are back at checkpoint `to_ordinal`; the conversation drops `rollback`'s turns
    /// (`None`: no turn to drop).
    Reverted {
        to_ordinal: u32,
        rollback: Option<RollbackPlan>,
    },
    /// `thread.rewind`: the transcript drops the items from `ordinal` (the user message
    /// `item_id`, whose `text` goes back to the client) and the conversation `rollback`'s
    /// turns. `checkpoint`: a git thread also forgets its checkpoints after this one (and its
    /// files are back at it when `files`).
    Rewound {
        item_id: ItemId,
        ordinal: u64,
        text: String,
        rollback: Option<RollbackPlan>,
        checkpoint: Option<u32>,
        files: bool,
    },
    WorktreeCreated(WorktreeInfo),
    /// Refused or failed before anything changed.
    Rejected(RpcError),
}

/// Checks a `git.revert` before any file is touched (SPEC §8: "Rollback rejected before
/// touching files when the harness can't roll back its conversation"). Returns what the
/// conversation must drop (`None` when nothing), for [`crate::harness::Harness::check_rollback`]
/// and then `SessionCommand::Rollback`.
///
/// The turns are those the harness ran after the target: per checkpoint, the turn log when
/// there is one (real harness turns with their ids, including turns the harness started on its
/// own), else one turn per run that reached the harness. Every dropped turn must belong to the
/// conversation the thread runs now (same harness, account and native session) and that
/// harness must roll back; `state.caps` are the selected harness's.
pub fn revert_plan(state: &ThreadState, to_ordinal: u32) -> Result<Option<RollbackPlan>, RpcError> {
    revert_plan_for(state, to_ordinal, "files were not reverted")
}

/// [`revert_plan`] with refusals ending in `outcome` (a rewind that keeps the files says the
/// conversation was not reverted).
pub fn revert_plan_for(
    state: &ThreadState,
    to_ordinal: u32,
    outcome: &str,
) -> Result<Option<RollbackPlan>, RpcError> {
    if state.run.is_some() {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            "stop the running turn before reverting",
        ));
    }
    if !state.git {
        return Err(RpcError::new(
            ErrorCode::Unsupported,
            "this thread does not work in a git repository",
        ));
    }
    let Some(target) = state.checkpoints.iter().find(|c| c.ordinal == to_ordinal) else {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("no checkpoint {to_ordinal}"),
        ));
    };
    if target.state != CheckpointState::Captured {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "checkpoint {to_ordinal} was not captured ({:?})",
                target.state
            ),
        ));
    }
    let latest = state.checkpoints.last().map_or(0, |c| c.ordinal);
    let slot = |o: u32| match state.turn_logs.get(&o).filter(|l| !l.is_empty()) {
        Some(log) => Slot::Log(std::borrow::Cow::Borrowed(log)),
        None if o <= latest && !state.no_turn.contains(&o) => Slot::Unlogged,
        None => Slot::NoTurn,
    };
    let mut ordinals: BTreeSet<u32> = (to_ordinal + 1..=latest).collect();
    ordinals.extend(state.turn_logs.range(to_ordinal + 1..).map(|(o, _)| *o));
    let dropped = ordinals.into_iter().map(|o| (o, slot(o))).collect();
    let mut kept: BTreeSet<u32> = state
        .checkpoints
        .iter()
        .map(|c| c.ordinal)
        .filter(|o| (1..=to_ordinal).contains(o))
        .collect();
    kept.extend(state.turn_logs.range(..=to_ordinal).map(|(o, _)| *o));
    let kept = kept.into_iter().rev().map(slot).collect();
    rollback_plan(state, dropped, kept, outcome)
}

/// Checks a `thread.rewind` to before the run that starts at item ordinal `from` in a thread
/// without git checkpoints: the conversation drops that run's turns and every later run's,
/// from the turn logs the runs stored (store `runs.turn_log`). `runs` are the thread's, oldest
/// first. A run from before turn logs counts as one turn named by its fork point, if it has
/// one; Codex then refuses for want of turn ids, Claude can still cut after it.
pub fn rewind_plan(
    state: &ThreadState,
    runs: &[tandem_store::RunNativeRow],
    from: u64,
) -> Result<Option<RollbackPlan>, RpcError> {
    if state.run.is_some() {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            "stop the running turn before reverting",
        ));
    }
    let slot = |r: &tandem_store::RunNativeRow| -> Slot<'static> {
        if let Some(log) = r
            .turn_log
            .as_ref()
            .and_then(|v| serde_json::from_value::<TurnLog>(v.clone()).ok())
        {
            return if log.is_empty() {
                Slot::NoTurn
            } else {
                Slot::Log(std::borrow::Cow::Owned(log))
            };
        }
        match (&r.native_session, &r.native_turn) {
            (Some(s), Some(t)) => Slot::Log(std::borrow::Cow::Owned(TurnLog {
                session: Some(s.clone()),
                native_turns: vec![t.clone()],
                ..TurnLog::default()
            })),
            _ => Slot::Unlogged,
        }
    };
    // Runs are numbered from 1 in messages, as checkpoints are.
    let dropped = (1u32..)
        .zip(runs)
        .filter(|(_, r)| r.ordinal >= from)
        .map(|(n, r)| (n, slot(r)))
        .collect();
    let kept = runs
        .iter()
        .filter(|r| r.ordinal < from)
        .rev()
        .map(slot)
        .collect();
    rollback_plan(state, dropped, kept, "the conversation was not reverted")
}

/// One turn slot of a rollback: a checkpoint's turns, or a run's.
#[derive(Debug, Clone)]
enum Slot<'a> {
    /// The harness turns logged for it.
    Log(std::borrow::Cow<'a, TurnLog>),
    /// It reached the harness, but its turns were never logged: one turn without an id.
    Unlogged,
    /// Nothing of it reached the harness.
    NoTurn,
}

/// The rollback that drops the `dropped` slots (oldest first, numbered for messages) and keeps
/// `kept` (newest first). Refusals end with `outcome` ("files were not reverted").
fn rollback_plan(
    state: &ThreadState,
    dropped: Vec<(u32, Slot<'_>)>,
    kept: Vec<Slot<'_>>,
    outcome: &str,
) -> Result<Option<RollbackPlan>, RpcError> {
    let sel = &state.summary.selection;
    let account = effective_account(sel.account_id, &sel.harness);
    let mut turns = 0u32;
    let mut ids = Vec::new();
    let mut all_ids = true;
    let mut session: Option<&str> = None;
    let refuse = |why: String| {
        Err(RpcError::new(
            ErrorCode::Unsupported,
            format!("{why}, so {outcome}"),
        ))
    };
    for (o, slot) in &dropped {
        match slot {
            Slot::Log(log) => {
                if log.mixed {
                    return refuse(format!(
                        "checkpoint {o} holds turns of more than one conversation"
                    ));
                }
                let other_harness = log.harness.as_ref().is_some_and(|h| *h != sel.harness);
                let other_account = log.account.is_some_and(|a| a != account);
                if other_harness || other_account {
                    return refuse(format!(
                        "turn {o} ran on another {}; its conversation cannot be rolled back here",
                        if other_harness { "agent" } else { "account" }
                    ));
                }
                if let Some(s) = log.session.as_deref() {
                    let current = session.or(state.native_session_id.as_deref());
                    // A fork-rollback harness cuts the kept turn's own session, whichever
                    // sessions the dropped turns ran in.
                    if !state.caps.rollback_by_fork && current.is_some_and(|c| c != s) {
                        return refuse(format!(
                            "turn {o} ran in an earlier {} session, which cannot be rolled back from here",
                            crate::harness::agent_name(&sel.harness)
                        ));
                    }
                    session = Some(s);
                }
                turns += log.turns();
                ids.extend(log.native_turns.iter().cloned());
                all_ids &= log.untracked == 0;
            }
            Slot::Unlogged => {
                turns += 1;
                all_ids = false;
            }
            Slot::NoTurn => {}
        }
    }
    if turns == 0 {
        return Ok(None);
    }
    if !state.caps.rollback {
        return refuse(format!(
            "{} cannot roll back its conversation",
            crate::harness::agent_name(&sel.harness)
        ));
    }
    let fork = state.caps.rollback_by_fork;
    let session = if fork { None } else { session };
    let mut keep_session: Option<&str> = None;
    // The newest kept turn: what the conversation must end with after the rollback.
    let mut keep = KeptTurn::Nothing;
    for slot in &kept {
        match slot {
            Slot::Log(log) if log.untracked == 0 => {
                keep = KeptTurn::Turn(log.native_turns.last().cloned().unwrap_or_default());
                keep_session = log.session.as_deref();
                break;
            }
            Slot::Log(_) | Slot::Unlogged => {
                keep = KeptTurn::Unknown;
                break;
            }
            Slot::NoTurn => {}
        }
    }
    let session = if fork {
        match &keep {
            // Nothing kept: the next turn starts a fresh session.
            KeptTurn::Nothing => session.or(state.native_session_id.as_deref()).unwrap_or(""),
            KeptTurn::Turn(_) => match keep_session {
                Some(s) => s,
                None => return refuse("the session of the newest kept turn is unknown".into()),
            },
            KeptTurn::Unknown => {
                return refuse(
                    "tandem does not know the agent's id for the newest kept turn, so it cannot \
                     cut the conversation there"
                        .into(),
                );
            }
        }
    } else {
        match session.or(state.native_session_id.as_deref()) {
            Some(s) => s,
            None => {
                return refuse(
                    "tandem does not know which agent session these turns ran in".into(),
                );
            }
        }
    };
    Ok(Some(RollbackPlan {
        session: session.to_owned(),
        turns,
        drop_turns: if all_ids { ids } else { Vec::new() },
        keep,
    }))
}

/// Live text appended to an in-progress item; published from memory without a seq.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveDelta {
    pub item_id: ItemId,
    pub offset: u64,
    pub text: String,
}

/// What `decide` returns. The task commits `events` (with the next seqs), `ops`, the final rows
/// of `finished` items and `chunks` in one batch, then publishes `deltas` and `events` and
/// replies.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Decision {
    pub events: Vec<Event>,
    pub effects: Vec<Effect>,
    /// Reply for a command input; stored as its receipt when the command had an `op_id`.
    pub reply: Option<Result<RpcOk, RpcError>>,
    pub deltas: Vec<LiveDelta>,
    pub ops: Vec<ProjectionOp>,
    /// Items that completed: their single final row (SPEC §4.2).
    pub finished: Vec<ItemSnapshot>,
    pub chunks: Vec<ChunkWrite>,
}

impl Decision {
    fn reply(r: Result<RpcOk, RpcError>) -> Self {
        Self {
            reply: Some(r),
            ..Self::default()
        }
    }

    fn err(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::reply(Err(RpcError::new(code, message)))
    }

    /// Appends `other`, which was decided after `self` (adapter events batched into one commit).
    pub fn merge(&mut self, other: Decision) {
        self.events.extend(other.events);
        self.effects.extend(other.effects);
        if self.reply.is_none() {
            self.reply = other.reply;
        }
        self.deltas.extend(other.deltas);
        self.ops.extend(other.ops);
        self.finished.extend(other.finished);
        self.chunks.extend(other.chunks);
    }

    /// Anything for the writer.
    pub fn is_durable(&self) -> bool {
        !(self.events.is_empty()
            && self.ops.is_empty()
            && self.finished.is_empty()
            && self.chunks.is_empty())
    }
}

const ACK: RpcOk = RpcOk::Ack { seq: None };

/// Pure transition function (no I/O; ids and `now_ms` are its only non-input values).
pub fn decide(state: &mut ThreadState, input: Input, now_ms: u64) -> Decision {
    let d = match input {
        Input::Command { principal, rpc, .. } => {
            if state.deleted {
                Decision::err(ErrorCode::NotFound, "thread was deleted")
            } else {
                command(state, &principal, rpc, now_ms)
            }
        }
        Input::Adapter(ev) => adapter(state, ev, now_ms),
        Input::EffectDone { effect, result } => effect_done(state, effect, result, now_ms),
        Input::Tick => tick(state, now_ms),
        Input::Checkpoint(info) => checkpoint(state, info),
        Input::Notice { level, message } => simple(Event::ThreadNotice { level, message }),
        Input::TitleGenerated { title } => {
            let title: String = title.trim().chars().take(MAX_TITLE).collect();
            // Someone renamed it meanwhile, or nothing usable came back.
            if state.summary.title != DEFAULT_TITLE
                || title.is_empty()
                || title == DEFAULT_TITLE
                || title.contains(['\n', '\r'])
            {
                return Decision::default();
            }
            state.summary.title = title.clone();
            state.summary.updated_ms = now_ms;
            simple(Event::ThreadRenamed { title })
        }
        Input::Recapped { recap } => {
            // Lands on the summary only; the commit stores and publishes the changed summary.
            state.summary.recap = Some(recap);
            Decision::default()
        }
        Input::Git { outcome, .. } => git_outcome(state, outcome, now_ms),
        Input::Events { events, .. } => Decision {
            events,
            ..Decision::reply(Ok(ACK))
        },
        Input::Taint { cap } => {
            let mut d = Decision::default();
            state.taint(&mut d, cap);
            d
        }
        Input::IdleClose => {
            let mut d = Decision::default();
            if state.is_quiet() && state.session != SessionPhase::Closed {
                // Keeps `native_session_id`: the next turn resumes the same conversation.
                d.effects.push(close_session(state));
            }
            d
        }
    };
    let status = state.derive_status();
    if status != state.summary.status {
        state.summary.status = status;
        state.summary.updated_ms = now_ms;
    }
    d
}

/// Settles what a dead process left behind (SPEC §4.4 startup): in-progress items end
/// interrupted at their persisted text, open requests resolve `interrupted`, the run completes
/// `interrupted`. Queued prompts are kept.
pub fn recover(state: &mut ThreadState, now_ms: u64) -> Decision {
    let mut d = Decision::default();
    settle_items(state, &mut d, ItemStatus::Interrupted, false);
    if let Some(run) = state.run.take() {
        settle_requests(state, &mut d, Resolution::Interrupted);
        finish_run(
            state,
            &mut d,
            run,
            RunOutcome::Interrupted { by: None },
            now_ms,
        );
        state.last_outcome = Some(ThreadStatus::Interrupted);
    } else {
        settle_requests(state, &mut d, Resolution::Interrupted);
    }
    state.session = SessionPhase::Closed;
    let status = state.derive_status();
    if status != state.summary.status {
        state.summary.status = status;
        state.summary.updated_ms = now_ms;
    }
    d
}

fn command(state: &mut ThreadState, principal: &Principal, rpc: Rpc, now: u64) -> Decision {
    let author = principal.author();
    match rpc {
        Rpc::ThreadRename { title, .. } => {
            let title = title.trim();
            if title.is_empty() || title.len() > MAX_TITLE || title.contains(['\n', '\r']) {
                return Decision::err(
                    ErrorCode::InvalidArgument,
                    format!("a title is one line of 1 to {MAX_TITLE} bytes"),
                );
            }
            if title == state.summary.title {
                return Decision::reply(Ok(ACK));
            }
            state.summary.title = title.to_owned();
            state.summary.updated_ms = now;
            simple(Event::ThreadRenamed {
                title: title.to_owned(),
            })
        }
        Rpc::ThreadPin { pinned, .. } => {
            if state.summary.pinned_ms.is_some() == pinned {
                return Decision::reply(Ok(ACK));
            }
            state.summary.pinned_ms = pinned.then_some(now);
            simple(Event::ThreadPinned { pinned })
        }
        Rpc::ThreadArchive { archived, .. } => {
            if state.summary.archived_ms.is_some() == archived {
                return Decision::reply(Ok(ACK));
            }
            state.summary.archived_ms = archived.then_some(now);
            simple(Event::ThreadArchived { archived })
        }
        Rpc::ThreadDelete { .. } => {
            if state.run.is_some() {
                return Decision::err(ErrorCode::Conflict, "stop the running turn first");
            }
            state.deleted = true;
            let mut d = simple(Event::ThreadDeleted);
            d.ops.push(ProjectionOp::DeleteThread {
                thread_id: state.summary.thread_id,
                at_ms: now,
            });
            if state.session != SessionPhase::Closed {
                d.effects.push(close_session(state));
            }
            d
        }
        Rpc::ThreadClearTaint { .. } => {
            if !state.summary.tainted {
                return Decision::reply(Ok(ACK));
            }
            state.summary.tainted = false;
            state.summary.taint_cap = None;
            simple(Event::ThreadTainted {
                tainted: false,
                cap: None,
            })
        }
        Rpc::ThreadSelect { .. } => Decision {
            ops: vec![ProjectionOp::MarkThreadVisited {
                thread_id: state.summary.thread_id,
                at_ms: now,
            }],
            ..Decision::reply(Ok(ACK))
        },
        Rpc::TurnSend { input, .. } => turn_send(state, author, input, now),
        Rpc::TurnSteer { input, .. } => {
            if let Err(e) = check_input(&input) {
                return Decision::reply(Err(e));
            }
            // M5 §6: a non-owner steers into a running turn only when that turn's cap is at
            // or below the steerer's; otherwise the prompt queues as its own capped turn.
            let steer_cap = state.caller_cap.or_else(|| state.chip_cap(&input.text));
            let fits = |run: &ActiveRun| match steer_cap {
                None => true,
                Some(c) => run
                    .spec
                    .as_ref()
                    .and_then(|s| s.turn_cap)
                    .is_some_and(|rc| rc.within(c)),
            };
            match &state.run {
                None => turn_send(state, author, input, now),
                Some(run) if run.turn_started && state.caps.steer && !fits(run) => {
                    enqueue_capped(state, author, input, now, steer_cap)
                }
                Some(run) if run.turn_started && state.caps.steer => {
                    let item_id = ItemId::new();
                    let mut d = Decision::reply(Ok(RpcOk::TurnAccepted {
                        item_id,
                        queued: false,
                    }));
                    if let Some(c) = steer_cap {
                        state.taint(&mut d, c);
                    }
                    user_message(state, &mut d, item_id, &author, &input, now);
                    let mut spec = turn_spec(state, &author, &input);
                    spec.turn_cap = state.run.as_ref().and_then(|r| r.spec.as_ref()?.turn_cap);
                    d.effects.push(harness(state, SessionCommand::Steer(spec)));
                    d
                }
                // Steering is cancel + re-prompt elsewhere; until the turn started (or when the
                // harness cannot steer) the prompt waits as a new turn.
                Some(_) => enqueue_capped(state, author, input, now, steer_cap),
            }
        }
        Rpc::TurnStop { run_id, .. } => {
            let Some(run) = &mut state.run else {
                return Decision::err(ErrorCode::Conflict, "no turn is running");
            };
            if run_id.is_some_and(|id| id != run.run_id) {
                return Decision::err(ErrorCode::Conflict, "that turn already ended");
            }
            if !run.turn_started {
                if run.dispatched {
                    return Decision::err(
                        ErrorCode::Conflict,
                        "the turn is just starting; stop it again in a moment",
                    );
                }
                // Still held here (session opening, setup script, start snapshot): the harness
                // never sees it, so it ends now.
                let run = state.run.take().expect("checked above");
                let mut d = Decision::reply(Ok(ACK));
                d.effects.push(Effect::CancelTurn {
                    thread_id: state.summary.thread_id,
                    run_id: run.run_id,
                });
                settle_requests(state, &mut d, Resolution::Interrupted);
                state.last_outcome = None;
                finish_run(
                    state,
                    &mut d,
                    run,
                    RunOutcome::Interrupted { by: Some(author) },
                    now,
                );
                start_next(state, &mut d, now);
                return d;
            }
            run.stopped_by = Some(author);
            Decision {
                effects: vec![harness(
                    state,
                    SessionCommand::Interrupt {
                        cancel_queued: true,
                    },
                )],
                ..Decision::reply(Ok(ACK))
            }
        }
        Rpc::TaskStop { item_id, .. } => {
            let Some(item) = state.live_item(item_id) else {
                return Decision::err(ErrorCode::NotFound, "no such running item");
            };
            let Some(task_id) = item.meta.task_id.clone() else {
                return Decision::err(
                    ErrorCode::InvalidArgument,
                    "that item is not a background task",
                );
            };
            if !state.caps.stop_task {
                return Decision::err(
                    ErrorCode::Unsupported,
                    format!(
                        "{} cannot stop a single background task; stop the turn instead",
                        crate::harness::agent_name(&state.summary.selection.harness)
                    ),
                );
            }
            if state.session == SessionPhase::Closed {
                return Decision::err(ErrorCode::Conflict, "the session has ended");
            }
            Decision {
                effects: vec![harness(state, SessionCommand::StopTask { task_id })],
                ..Decision::reply(Ok(ACK))
            }
        }
        Rpc::CommandList { .. } => Decision::reply(Ok(RpcOk::Commands {
            commands: state.commands.clone(),
        })),
        Rpc::QueueRemove { item_id, .. } => {
            let before = state.queue.len();
            state.queue.retain(|e| e.item_id != item_id);
            if state.queue.len() == before {
                return Decision::err(ErrorCode::NotFound, "no such queued prompt");
            }
            queue_changed(state)
        }
        Rpc::QueueEdit { item_id, input, .. } => {
            if let Err(e) = check_input(&input) {
                return Decision::reply(Err(e));
            }
            // An owner edit carrying a member's comment text counts as that member's input.
            let edit_cap = state.caller_cap.or_else(|| state.chip_cap(&input.text));
            let Some(entry) = state.queue.iter_mut().find(|e| e.item_id == item_id) else {
                return Decision::err(ErrorCode::NotFound, "no such queued prompt");
            };
            entry.input = input;
            let mut d = queue_changed(state);
            if let Some(c) = edit_cap {
                // The edited entry runs under the editor's cap, `min` the author's (M5 §6).
                let entry_cap = state.queue_caps.get(&item_id).map_or(c, |e| e.min(c));
                state.queue_caps.insert(item_id, entry_cap);
                state.taint(&mut d, c);
            }
            d
        }
        Rpc::QueueReorder { order, .. } => {
            let mut sorted: Vec<_> = order.clone();
            sorted.sort();
            let mut current: Vec<_> = state.queue.iter().map(|e| e.item_id).collect();
            current.sort();
            if sorted != current {
                return Decision::err(
                    ErrorCode::InvalidArgument,
                    "order must list every queued prompt exactly once",
                );
            }
            state
                .queue
                .sort_by_key(|e| order.iter().position(|id| *id == e.item_id));
            queue_changed(state)
        }
        Rpc::QueueSendNow { item_id, .. } => {
            let Some(pos) = state.queue.iter().position(|e| e.item_id == item_id) else {
                return Decision::err(ErrorCode::NotFound, "no such queued prompt");
            };
            let entry = state.queue.remove(pos);
            state.queue.insert(0, entry);
            let mut d = queue_changed(state);
            if let Some(c) = state.queue_caps.get(&item_id).copied() {
                state.taint(&mut d, c);
            }
            if let Some(c) = state.caller_cap {
                let entry_cap = state.queue_caps.get(&item_id).map_or(c, |e| e.min(c));
                state.queue_caps.insert(item_id, entry_cap);
                state.taint(&mut d, c);
            }
            match &mut state.run {
                None => {
                    let next = state.queue.remove(0);
                    let mut start = Decision::default();
                    start_run(state, &mut start, next, now);
                    d.events.extend(start.events);
                    d.effects.extend(start.effects);
                    d.ops.extend(start.ops);
                    d.finished.extend(start.finished);
                }
                Some(run) if run.turn_started => {
                    run.stopped_by = Some(author);
                    d.effects.push(harness(
                        state,
                        SessionCommand::Interrupt {
                            cancel_queued: true,
                        },
                    ));
                }
                Some(_) => {
                    return Decision::err(ErrorCode::Conflict, "the turn has not started yet");
                }
            }
            d
        }
        Rpc::RequestAnswer {
            request_id, answer, ..
        } => {
            // Free text to the agent from a non-owner is input (M5 §6); a plain approval is not.
            let input = match &answer {
                RequestAnswer::Input { .. } => true,
                RequestAnswer::Elicitation { content, .. } => content.is_some(),
                RequestAnswer::Approval { feedback, .. } => {
                    feedback.as_deref().is_some_and(|f| !f.trim().is_empty())
                }
            };
            let cap = state.caller_cap.filter(|_| input);
            // The steer rule (SPEC §10.3) holds for answers too: a non-owner's free text goes
            // into the running turn only when that turn's cap is at or below the answerer's
            // (taint lowers only later turns). A plain approve/decline still passes.
            if let Some(c) = cap {
                let fits = state
                    .run
                    .as_ref()
                    .and_then(|r| r.spec.as_ref()?.turn_cap)
                    .is_some_and(|rc| rc.within(c));
                if !fits {
                    return Decision::err(
                        ErrorCode::Forbidden,
                        "this turn runs above your cap: answer without text, or ask the owner",
                    );
                }
            }
            let mut d = answer_request(state, author, request_id, answer);
            if let Some(c) = cap
                && matches!(d.reply, Some(Ok(_)))
            {
                state.taint(&mut d, c);
            }
            d
        }
        Rpc::CommentAdd {
            anchor_item_id,
            text,
            ..
        } => {
            if text.trim().is_empty() {
                return Decision::err(ErrorCode::InvalidArgument, "empty comment");
            }
            if let Some(c) = state.caller_cap {
                state.foreign_comments.push((text.clone(), c));
                if state.foreign_comments.len() > FOREIGN_COMMENTS {
                    state.foreign_comments.remove(0);
                }
            }
            let item_id = ItemId::new();
            let ordinal = state.take_ordinal();
            let mut d = simple(Event::CommentAdded {
                item_id,
                anchor_item_id,
                text: text.clone(),
            });
            d.finished.push(ItemSnapshot {
                item_id,
                run_id: None,
                ordinal,
                kind: ItemKind::Comment,
                status: ItemStatus::Completed,
                author: Some(author),
                meta: ItemMeta {
                    parent_item_id: anchor_item_id,
                    ..ItemMeta::default()
                },
                text_len: text.len() as u64,
                text,
            });
            d
        }
        Rpc::SelectModel { model, .. } => {
            let mut sel = state.summary.selection.clone();
            sel.model = Some(model.clone());
            let mut d = selection(state, sel, now);
            if state.session != SessionPhase::Closed && state.caps.set_model_mid_session {
                let effort = state.summary.selection.effort;
                d.effects
                    .push(harness(state, SessionCommand::SetModel { model, effort }));
            }
            d
        }
        Rpc::SelectEffort { effort, .. } => {
            let mut sel = state.summary.selection.clone();
            sel.effort = effort;
            let model = sel.model.clone().or_else(|| state.session_model.clone());
            let mut d = selection(state, sel, now);
            // A live session takes the new effort now, through the model change it rides on
            // (`SetModel` with the model it already runs). "Default effort" has nothing to
            // send: the session keeps its current level until it reopens.
            if state.session != SessionPhase::Closed
                && state.caps.effort
                && state.caps.set_model_mid_session
                && let (Some(model), Some(effort)) = (model, effort)
            {
                d.effects.push(harness(
                    state,
                    SessionCommand::SetModel {
                        model,
                        effort: Some(effort),
                    },
                ));
            }
            d
        }
        Rpc::SelectMode { mode, .. } => {
            let mut sel = state.summary.selection.clone();
            sel.mode = mode;
            selection(state, sel, now)
        }
        Rpc::SelectInteraction { interaction, .. } => {
            let mut sel = state.summary.selection.clone();
            sel.interaction = interaction;
            selection(state, sel, now)
        }
        Rpc::SelectHarness { harness: h, .. } => {
            let mut sel = state.summary.selection.clone();
            if sel.harness != h {
                // An account and a model belong to one harness, so the old ones never carry
                // over: the new harness starts on its own default model.
                sel.account_id = state.switch_account.take();
                sel.model = None;
            }
            sel.harness = h;
            switch_session(state, sel, now)
        }
        Rpc::SelectAccount { account_id, .. } => {
            let mut sel = state.summary.selection.clone();
            sel.account_id = Some(account_id);
            switch_session(state, sel, now)
        }
        other => Decision::reply(Err(RpcError::unimplemented(&other))),
    }
}

fn simple(event: Event) -> Decision {
    Decision {
        events: vec![event],
        ..Decision::reply(Ok(ACK))
    }
}

fn harness(state: &ThreadState, command: SessionCommand) -> Effect {
    Effect::Harness {
        thread_id: state.summary.thread_id,
        command,
    }
}

/// Closes the session in the same decision that asks the driver to: the task detaches the old
/// handle when it runs the effect, so a turn decided right after opens a fresh session (with
/// the current selection) instead of going to one that is shutting down.
fn close_session(state: &mut ThreadState) -> Effect {
    state.session = SessionPhase::Closed;
    harness(state, SessionCommand::Close)
}

/// At most this many files per prompt (R6 §3.15).
pub const MAX_ATTACHMENTS: usize = 100;

/// Shape checks only; that every blob exists is checked by the daemon before the call reaches
/// the actor, since that needs the store.
fn check_input(input: &TurnInput) -> Result<(), RpcError> {
    if input.attachments.len() > MAX_ATTACHMENTS {
        return Err(RpcError::new(
            ErrorCode::InvalidArgument,
            format!("at most {MAX_ATTACHMENTS} attachments per prompt"),
        ));
    }
    for a in &input.attachments {
        if !is_sha256_hex(&a.blob.sha256) {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "attachment hash must be 64 lowercase hex digits",
            ));
        }
    }
    // A prompt may be only attachments (a pasted file, an image).
    if input.text.trim().is_empty() && input.attachments.is_empty() {
        return Err(RpcError::new(ErrorCode::InvalidArgument, "empty prompt"));
    }
    Ok(())
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A file name safe to create inside the attachment's own directory: no separators, no
/// leading dots, no control characters, at most 100 bytes.
pub fn attachment_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.');
    let mut out = String::new();
    for c in trimmed.chars() {
        if out.len() + c.len_utf8() > 100 {
            break;
        }
        out.push(c);
    }
    if out.is_empty() {
        "attachment".into()
    } else {
        out
    }
}

fn selection(state: &mut ThreadState, sel: tandem_proto::Selection, now: u64) -> Decision {
    if sel == state.summary.selection {
        return Decision::reply(Ok(ACK));
    }
    state.summary.selection = sel.clone();
    state.summary.updated_ms = now;
    simple(Event::SelectionChanged { selection: sel })
}

/// "Codex (account 0190…)": where a conversation ran, for a handoff header.
fn selection_label(sel: &tandem_proto::Selection) -> String {
    let harness = match (&sel.harness.kind, &sel.harness.agent) {
        (tandem_proto::HarnessKind::Claude, _) => "Claude".to_owned(),
        (tandem_proto::HarnessKind::Codex, _) => "Codex".to_owned(),
        (tandem_proto::HarnessKind::Acp, Some(a)) => format!("ACP agent {a}"),
        (tandem_proto::HarnessKind::Acp, None) => "ACP agent".to_owned(),
        (tandem_proto::HarnessKind::Gemini, _) => "Gemini".to_owned(),
    };
    let account = effective_account(sel.account_id, &sel.harness);
    let default = crate::accounts::default_account_id(&sel.harness);
    if account == default {
        format!("{harness} (default account)")
    } else {
        format!("{harness} (account {account})")
    }
}

/// The selection's native conversation is gone: the next (fresh) session gets the thread's
/// history by portable handoff (SPEC §6) instead of starting blank.
fn lost_conversation(state: &mut ThreadState, d: &mut Decision, now: u64) {
    if state.handoff_from.is_none() {
        let from = format!(
            "{} (its native conversation could not be resumed)",
            selection_label(&state.summary.selection)
        );
        state.set_handoff(d, Some(from), now);
    }
}

/// Harness and account changes need a new session; it opens with the next turn.
fn switch_session(state: &mut ThreadState, sel: tandem_proto::Selection, now: u64) -> Decision {
    if state.run.is_some() {
        return Decision::err(
            ErrorCode::Conflict,
            "the agent or account can change only between turns; wait for this one to finish or stop it",
        );
    }
    let other_harness = sel.harness != state.summary.selection.harness;
    let from = selection_label(&state.summary.selection);
    let mut d = selection(state, sel, now);
    if d.events.is_empty() {
        return d;
    }
    if state.session != SessionPhase::Closed {
        d.effects.push(close_session(state));
    }
    // A native session id never goes to another harness, nor (until verified, SPEC §6) to
    // another account of the same one: the next session starts fresh and gets a portable
    // handoff. The task refreshes `caps` and `commands` for the new selection.
    if other_harness || !state.caps.native_cross_account_resume {
        if state.handoff_from.as_deref() == Some(selection_label(&state.summary.selection).as_str())
        {
            // Back where the turns last ran, before any turn elsewhere: resume that
            // conversation (persisted per harness and account) instead of handing off.
            state.set_handoff(&mut d, None, now);
            state.restore_native_session();
        } else {
            state.native_session_id = None;
            state.fork_at = None;
            // Switching back and forth before a turn hands off from where the turns ran.
            let from = state.handoff_from.clone().unwrap_or(from);
            state.set_handoff(&mut d, Some(from), now);
        }
    }
    if other_harness {
        state.session_model = None;
        state.commands.clear();
    }
    d
}

fn turn_send(state: &mut ThreadState, author: Author, input: TurnInput, now: u64) -> Decision {
    if let Err(e) = check_input(&input) {
        return Decision::reply(Err(e));
    }
    // A non-owner's prompt (or an owner prompt carrying a member's comment chip) taints the
    // thread and runs under that author's cap (M5 §6).
    let cap = state.caller_cap.or_else(|| state.chip_cap(&input.text));
    if let Some(c) = cap {
        // `thread.tainted` first: the run's cap already includes it.
        let mut d = Decision::default();
        state.taint(&mut d, c);
        d.merge(turn_send_inner(state, author, input, now, Some(c)));
        return d;
    }
    turn_send_inner(state, author, input, now, None)
}

fn turn_send_inner(
    state: &mut ThreadState,
    author: Author,
    input: TurnInput,
    now: u64,
    cap: Option<TurnCap>,
) -> Decision {
    if state.run.is_some() {
        let d = enqueue(state, author, input, now);
        if let (Some(c), Some(Ok(RpcOk::TurnAccepted { item_id, .. }))) = (cap, &d.reply) {
            state.queue_caps.insert(*item_id, c);
        }
        return d;
    }
    if !state.queue.is_empty() {
        // Prompts left queued by a crash or a session that failed to open: a new prompt joins
        // the back and the queue resumes from its head, so nothing waits behind a stalled queue.
        let mut d = enqueue(state, author, input, now);
        if let (Some(c), Some(Ok(RpcOk::TurnAccepted { item_id, .. }))) = (cap, &d.reply) {
            state.queue_caps.insert(*item_id, c);
        }
        start_next(state, &mut d, now);
        return d;
    }
    let item_id = ItemId::new();
    if let Some(c) = cap {
        state.queue_caps.insert(item_id, c);
    }
    let mut d = Decision::reply(Ok(RpcOk::TurnAccepted {
        item_id,
        queued: false,
    }));
    let entry = QueueEntry {
        item_id,
        author,
        input,
        queued_ms: now,
    };
    start_run(state, &mut d, entry, now);
    d
}

fn enqueue(state: &mut ThreadState, author: Author, input: TurnInput, now: u64) -> Decision {
    let item_id = ItemId::new();
    state.queue.push(QueueEntry {
        item_id,
        author,
        input,
        queued_ms: now,
    });
    let mut d = queue_changed(state);
    d.reply = Some(Ok(RpcOk::TurnAccepted {
        item_id,
        queued: true,
    }));
    d
}

/// [`enqueue`] for a prompt that may carry a non-owner's cap: taints and remembers the cap.
fn enqueue_capped(
    state: &mut ThreadState,
    author: Author,
    input: TurnInput,
    now: u64,
    cap: Option<TurnCap>,
) -> Decision {
    let mut d = Decision::default();
    if let Some(c) = cap {
        state.taint(&mut d, c);
    }
    let q = enqueue(state, author, input, now);
    if let (Some(c), Some(Ok(RpcOk::TurnAccepted { item_id, .. }))) = (cap, &q.reply) {
        state.queue_caps.insert(*item_id, c);
    }
    d.merge(q);
    d
}

fn queue_changed(state: &ThreadState) -> Decision {
    simple(Event::QueueChanged {
        queue: state.queue.clone(),
    })
}

fn user_message(
    state: &mut ThreadState,
    d: &mut Decision,
    item_id: ItemId,
    author: &Author,
    input: &TurnInput,
    now: u64,
) {
    let ordinal = state.take_ordinal();
    d.events.push(Event::MessageUser {
        item_id,
        input: input.clone(),
    });
    d.finished.push(ItemSnapshot {
        item_id,
        run_id: state.active_run(),
        ordinal,
        kind: ItemKind::UserMessage,
        status: ItemStatus::Completed,
        author: Some(author.clone()),
        meta: ItemMeta::default(),
        text: input.text.clone(),
        text_len: input.text.len() as u64,
    });
    state.summary.updated_ms = now;
}

fn turn_spec(state: &ThreadState, author: &Author, input: &TurnInput) -> TurnSpec {
    let sel = &state.summary.selection;
    TurnSpec {
        text: input.text.clone(),
        attachments: input
            .attachments
            .iter()
            .map(|a| {
                state
                    .attachments_dir
                    .join(&a.blob.sha256)
                    .join(attachment_file_name(&a.name))
            })
            .collect(),
        author: author.clone(),
        // Owners have no cap; M5 passes the initiator's cap here (SPEC §10.3).
        cap: state.caps.effective_mode(sel.mode.capped(None)),
        interaction: sel.interaction,
        turn_cap: None,
    }
}

/// Starts `entry` as the next run: user message, `run.started`, and the turn for the harness
/// (opening the session first when there is none).
fn start_run(state: &mut ThreadState, d: &mut Decision, entry: QueueEntry, now: u64) {
    let run_id = RunId::new();
    let mut spec = turn_spec(state, &entry.author, &entry.input);
    // M5 §6: the initiator's cap, lowered by the thread's taint cap.
    let entry_cap = state.queue_caps.remove(&entry.item_id);
    spec.turn_cap = match (entry_cap, state.summary.taint_cap) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(c) = spec.turn_cap {
        let sel = &state.summary.selection;
        spec.cap = state.caps.effective_mode(sel.mode.capped(Some(c.mode)));
    }
    let pending_handoff = state.handoff_from.clone();
    state.set_handoff(d, None, now);
    let run = ActiveRun {
        run_id,
        ordinal: state.next_ordinal,
        initiator: entry.author.clone(),
        effective_mode: spec.cap,
        started_ms: now,
        turn_started: false,
        dispatched: false,
        usage: None,
        stopped_by: None,
        checkpoint: state.git.then(|| state.next_checkpoint()),
        spec: Some(spec.clone()),
        // Only a session that starts fresh needs the history.
        handoff: pending_handoff
            .filter(|_| state.native_session_id.is_none())
            .map(|from| format!("{from} → {}", selection_label(&state.summary.selection))),
        resume_retried: false,
        turns: TurnLog::default(),
    };
    if run.checkpoint.is_some() {
        state.assigned_checkpoint = run.checkpoint;
    }
    d.ops.push(ProjectionOp::UpsertRun(RunRow {
        run_id,
        thread_id: state.summary.thread_id,
        ordinal: run.ordinal,
        account_id: state.summary.selection.account_id,
        initiator: Some(entry.author.principal),
        effective_mode: run.effective_mode,
        started_ms: now,
        ended_ms: None,
        outcome: None,
        usage: None,
    }));
    state.run = Some(run);
    state.last_outcome = None;
    state.last_run_outcome = None;
    user_message(state, d, entry.item_id, &entry.author, &entry.input, now);
    d.events.push(Event::RunStarted {
        run_id,
        item_id: Some(entry.item_id),
        initiator: entry.author,
        effective_mode: spec.cap,
        cap: spec.turn_cap,
    });
    if state.session == SessionPhase::Closed {
        state.session = SessionPhase::Opening;
        state.session_started = false;
        d.effects.push(Effect::OpenSession {
            thread_id: state.summary.thread_id,
        });
    }
    if let Some(ordinal) = state.run.as_ref().and_then(|r| r.checkpoint) {
        // Before the turn reaches the harness: the task holds harness commands until the
        // snapshot is taken, so the agent cannot change a file first.
        d.effects.push(Effect::CheckpointStart {
            thread_id: state.summary.thread_id,
            run_id,
            ordinal,
        });
    }
    d.effects
        .push(harness(state, SessionCommand::SendTurn(spec)));
}

/// A provider's own approval in a turn that runs in full access, with an "Allow" to give.
fn provider_check_in_full_access(state: &ThreadState, request: &OpenRequest) -> bool {
    let mode = state.run.as_ref().map_or_else(
        || state.caps.effective_mode(state.summary.selection.mode),
        |r| r.effective_mode,
    );
    request.full_access_override == Some(tandem_proto::FullAccessOverride::ProviderCheck)
        && mode == RuntimeMode::FullAccess
        && request
            .options
            .iter()
            .any(|o| o.decision == tandem_proto::ApprovalDecision::Accept)
}

fn answer_request(
    state: &mut ThreadState,
    author: Author,
    request_id: RequestId,
    answer: RequestAnswer,
) -> Decision {
    let Some(request) = state.open_requests.get(&request_id) else {
        // The request log is durable; a request we do not hold either never existed or already
        // resolved, and first-answer-wins says the latter answers `already_resolved`.
        return Decision::err(
            ErrorCode::AlreadyResolved,
            "request is not open (already resolved or unknown)",
        );
    };
    let fits = match (&answer, request.kind) {
        (RequestAnswer::Approval { .. }, k) => {
            !matches!(k, RequestKind::UserInput | RequestKind::McpElicitation)
        }
        (RequestAnswer::Input { .. }, k) => k == RequestKind::UserInput,
        (RequestAnswer::Elicitation { .. }, k) => k == RequestKind::McpElicitation,
    };
    if !fits {
        return Decision::err(
            ErrorCode::InvalidArgument,
            format!("answer does not fit a {:?} request", request.kind),
        );
    }
    state.open_requests.remove(&request_id);
    let key = state.request_keys.remove(&request_id);
    let mut d = simple(Event::RequestResolved {
        request_id,
        resolution: Resolution::Answered {
            answer: answer.clone(),
            by: author,
        },
    });
    if let Some(key) = key {
        d.effects
            .push(harness(state, SessionCommand::Answer { key, answer }));
    }
    d
}

fn adapter(state: &mut ThreadState, ev: AdapterEvent, now: u64) -> Decision {
    let mut d = Decision::default();
    match ev {
        AdapterEvent::SessionStarted {
            native_session_id,
            caps,
            commands,
            model,
            ..
        } => {
            state.session_model = model;
            // Resuming keeps the id (a fork takes a new one, from a cut it already checked).
            state.session_resumed = state.native_session_id.as_deref() == Some(&native_session_id);
            state.native_session_id = Some(native_session_id);
            state.session_started = true;
            state.failed_resumes = 0;
            state.fork_at = None;
            state.caps = caps;
            state.commands = commands;
        }
        AdapterEvent::TurnStarted { native_turn_id } => {
            // A fork-rollback harness (Claude) names a turn by its last main-loop assistant
            // message, reported by `TurnIdentified` as the turn ends. The id it starts a turn
            // with (the prompt's uuid) is no cut point: `--resume-session-at` and the rollback
            // check both need the assistant message, so recording it here would make every
            // Claude revert fail its check.
            let native_turn_id = native_turn_id.filter(|_| !state.caps.rollback_by_fork);
            if state.run.is_none() {
                // A turn the harness started on its own (Claude carrying on after a background
                // task finished): it gets a run of its own, so the thread shows it running and
                // can stop it, its result does not close the next user's run, and a message
                // sent meanwhile waits in the queue instead of joining it.
                self_started_run(state, &mut d, now);
            }
            let first = match &mut state.run {
                Some(run) => !std::mem::replace(&mut run.turn_started, true),
                // A turn the harness started on its own.
                None => true,
            };
            if first {
                // Named as soon as the harness has the turn, not when the run ends: a first
                // run can take hours, and the thread would be "New thread" all that time.
                let message = state
                    .run
                    .as_ref()
                    .and_then(|r| r.spec.as_ref())
                    .map(|spec| spec.text.clone());
                request_title(state, &mut d, message.as_deref());
            }
            let sel = &state.summary.selection;
            let account = effective_account(sel.account_id, &sel.harness);
            if let Some(run) = &mut state.run
                && (first || native_turn_id.is_some())
            {
                run.turns.record(
                    &sel.harness,
                    Some(account),
                    state.native_session_id.as_deref(),
                    native_turn_id.as_deref(),
                );
            }
            if state.git && (first || native_turn_id.is_some()) {
                let ordinal = state
                    .run
                    .as_ref()
                    .and_then(|r| r.checkpoint)
                    .unwrap_or_else(|| state.next_checkpoint());
                let sel = &state.summary.selection;
                let account = effective_account(sel.account_id, &sel.harness);
                state.turn_logs.entry(ordinal).or_default().record(
                    &sel.harness,
                    Some(account),
                    state.native_session_id.as_deref(),
                    native_turn_id.as_deref(),
                );
            }
            // Persisted once a turn ran: a session without one has nothing to resume (Claude
            // writes no transcript, Codex no rollout, until the first turn).
            if let Some(id) = state.native_session_id.clone() {
                state.set_native_session(&mut d, Some(id), now);
            }
        }
        AdapterEvent::TurnIdentified { native_turn_id } => {
            // Where the run ended in its conversation: a `thread.fork` cut after it continues
            // natively from here.
            if let (Some(run), Some(session)) = (&state.run, &state.native_session_id) {
                d.ops.push(ProjectionOp::SetRunNative {
                    run_id: run.run_id,
                    native_session: session.clone(),
                    native_turn: native_turn_id.clone(),
                });
            }
            if let Some(run) = &mut state.run {
                run.turns.identify(&native_turn_id);
            }
            if state.git {
                let ordinal = state
                    .run
                    .as_ref()
                    .and_then(|r| r.checkpoint)
                    .unwrap_or_else(|| state.next_checkpoint());
                if let Some(log) = state.turn_logs.get_mut(&ordinal) {
                    log.identify(&native_turn_id);
                }
            }
        }
        AdapterEvent::ItemStarted {
            key,
            kind,
            mut meta,
            parent,
            ..
        } => {
            if state.item_by_key(&key).is_some() {
                return d;
            }
            if let Some(parent) = parent {
                meta.parent_item_id = state.item_by_key(&parent).map(|p| p.item_id);
            }
            let item = LiveItem {
                item_id: ItemId::new(),
                native: Some(key),
                run_id: state.active_run(),
                ordinal: state.take_ordinal(),
                kind,
                meta: meta.clone(),
                text: String::new(),
                persisted_len: 0,
                flushed_ms: now,
            };
            d.events.push(Event::ItemStarted {
                item_id: item.item_id,
                run_id: item.run_id,
                ordinal: item.ordinal,
                kind,
                meta,
            });
            state.live_items.push(item);
        }
        AdapterEvent::TextDelta { key, text } => {
            if let Some(item) = state.item_by_key(&key)
                && !text.is_empty()
            {
                let offset = item.text.len() as u64;
                item.text.push_str(&text);
                d.deltas.push(LiveDelta {
                    item_id: item.item_id,
                    offset,
                    text,
                });
            }
        }
        AdapterEvent::ItemUpdated { key, meta } => {
            if let Some(item) = state.item_by_key(&key) {
                item.meta = meta.clone();
                d.events.push(Event::ItemUpdated {
                    item_id: item.item_id,
                    meta,
                });
            }
        }
        AdapterEvent::ItemCompleted {
            key,
            status,
            final_text,
            ..
        } => {
            let Some(pos) = state
                .live_items
                .iter()
                .position(|i| i.native.as_ref() == Some(&key))
            else {
                return d;
            };
            let mut item = state.live_items.remove(pos);
            if let Some(full) = final_text {
                match full.strip_prefix(item.text.as_str()) {
                    // The streamed text was a prefix: send the rest as a normal delta.
                    Some(rest) if !rest.is_empty() => d.deltas.push(LiveDelta {
                        item_id: item.item_id,
                        offset: item.text.len() as u64,
                        text: rest.to_owned(),
                    }),
                    Some(_) => {}
                    // Replaced outright: `text_len` differs and clients refetch.
                    None => {}
                }
                item.text = full;
            }
            complete_item(&mut d, item, status);
        }
        AdapterEvent::RequestOpened {
            key,
            kind,
            title,
            detail,
            options,
            questions,
            full_access_override,
            item,
            ..
        } => {
            let item_id = item.and_then(|k| state.item_by_key(&k).map(|i| i.item_id));
            let request = OpenRequest {
                request_id: RequestId::new(),
                run_id: state.active_run(),
                item_id,
                kind,
                title,
                detail,
                options,
                questions,
                full_access_override,
                opened_ms: now,
            };
            state.request_keys.insert(request.request_id, key);
            state
                .open_requests
                .insert(request.request_id, request.clone());
            let request_id = request.request_id;
            let auto = provider_check_in_full_access(state, &request);
            d.events.push(Event::RequestOpened { request });
            if auto {
                // Full access means no approvals: a check the agent makes on its own in its
                // bypass mode (Claude's command-safety prompts, an ACP agent that asks anyway)
                // is allowed here. The user's own ask rules (`AskRule`) still ask.
                let tandem = Author {
                    principal: tandem_proto::PrincipalId::new(),
                    kind: tandem_proto::AuthorKind::System,
                    name: Some("full access".into()),
                };
                let answer = RequestAnswer::Approval {
                    decision: tandem_proto::ApprovalDecision::Accept,
                    feedback: None,
                };
                let a = answer_request(state, tandem, request_id, answer);
                d.events.extend(a.events);
                d.effects.extend(a.effects);
            }
        }
        AdapterEvent::RequestWithdrawn { key } => {
            let found = state
                .request_keys
                .iter()
                .find(|(_, k)| **k == key)
                .map(|(id, _)| *id);
            if let Some(request_id) = found {
                state.request_keys.remove(&request_id);
                state.open_requests.remove(&request_id);
                d.events.push(Event::RequestResolved {
                    request_id,
                    resolution: Resolution::Withdrawn,
                });
            }
        }
        AdapterEvent::Usage { usage } => {
            if let Some(run) = &mut state.run {
                run.usage = Some(usage.clone());
            }
            state.last_usage = Some(usage);
        }
        AdapterEvent::ModelChanged { model } => {
            // The model the session already ran (an effort change re-sends it) is no change:
            // pinning it would turn "Harness default" into an explicit model.
            let unchanged = state.session_model.as_deref() == Some(model.as_str());
            state.session_model = Some(model.clone());
            if !unchanged && state.summary.selection.model.as_deref() != Some(model.as_str()) {
                let mut sel = state.summary.selection.clone();
                sel.model = Some(model);
                d = selection(state, sel, now);
                d.reply = None;
            }
        }
        AdapterEvent::TurnCompleted { outcome } => {
            if let TurnOutcome::Failed { message } = &outcome
                && crate::harness::handoff::resume_failed(message)
                && retry_by_handoff(state, &mut d, message, state.session_resumed, now)
            {
                return d;
            }
            if let Some(run) = state.run.take() {
                // Work outliving the turn (background tasks) keeps streaming into its items;
                // requests, though, cannot outlive the turn that asked them.
                settle_requests(state, &mut d, Resolution::Interrupted);
                let outcome = match outcome {
                    TurnOutcome::Completed => RunOutcome::Completed,
                    TurnOutcome::Interrupted => RunOutcome::Interrupted {
                        by: run.stopped_by.clone(),
                    },
                    TurnOutcome::Failed { message } => RunOutcome::Failed { message },
                    TurnOutcome::UsageLimit { reset_ms } => RunOutcome::UsageLimit {
                        account_id: state.summary.selection.account_id.unwrap_or_default(),
                        reset_ms,
                    },
                };
                state.last_outcome = match outcome {
                    RunOutcome::Failed { .. } => Some(ThreadStatus::Error),
                    _ => None,
                };
                finish_run(state, &mut d, run, outcome, now);
                start_next(state, &mut d, now);
            }
        }
        AdapterEvent::Notice { level, message } => {
            d.events.push(Event::ThreadNotice { level, message });
        }
        AdapterEvent::Error {
            message,
            will_retry,
        } => {
            let level = if will_retry {
                NoticeLevel::Warning
            } else {
                state.last_error = Some(message.clone());
                NoticeLevel::Error
            };
            d.events.push(Event::ThreadNotice { level, message });
        }
        AdapterEvent::Exited { code, signal } => {
            state.session = SessionPhase::Closed;
            // Belongs to this session only, whether or not a run was going.
            let last_error = state.last_error.take();
            if !state.session_started && state.native_session_id.is_some() {
                // The resume never got as far as a started session. Without a definite "no such
                // conversation" (`ResumeNotFound`) that is most likely transient (a crash during
                // startup, an app-server retired for an upgrade, a refused lease): keep the id,
                // unless it keeps happening.
                state.failed_resumes += 1;
                if state.failed_resumes >= MAX_FAILED_RESUMES {
                    state.failed_resumes = 0;
                    state.set_native_session(&mut d, None, now);
                    lost_conversation(state, &mut d, now);
                    d.events.push(Event::ThreadNotice {
                        level: NoticeLevel::Warning,
                        message: format!(
                            "{} could not reopen the previous conversation {MAX_FAILED_RESUMES} times in a row, so the next turn starts a new one with this thread's history",
                            crate::harness::agent_name(&state.summary.selection.harness)
                        ),
                    });
                }
            } else if state.native_sessions.get(&state.native_key())
                != state.native_session_id.as_ref()
            {
                // The session ended before any turn ran in it (its id is stored only then), so
                // the harness has nothing to resume under that id. Back to what is stored: the
                // previous conversation, a pending fork point (a Claude revert), or a fresh start.
                state.restore_native_session();
            }
            // Otherwise the id is kept: after a crash the next turn resumes the conversation.
            state.session_started = false;
            settle_items(state, &mut d, ItemStatus::Interrupted, true);
            settle_requests(state, &mut d, Resolution::Interrupted);
            if let Some(run) = state.run.take() {
                let how = match (code, signal) {
                    (_, Some(s)) => format!("signal {s}"),
                    (Some(c), None) => format!("code {c}"),
                    (None, None) => "no status".to_owned(),
                };
                let message = last_error.unwrap_or_else(|| {
                    format!(
                        "{} stopped unexpectedly ({how}) during the turn. Send a message to continue.",
                        crate::harness::agent_name(&state.summary.selection.harness)
                    )
                });
                state.last_outcome = Some(ThreadStatus::Error);
                finish_run(state, &mut d, run, RunOutcome::Failed { message }, now);
                start_next(state, &mut d, now);
            }
        }
        AdapterEvent::ResumeNotFound { native_session_id } => {
            if state.native_session_id.as_deref() == Some(native_session_id.as_str()) {
                state.failed_resumes = 0;
                state.set_native_session(&mut d, None, now);
                lost_conversation(state, &mut d, now);
                d.events.push(Event::ThreadNotice {
                    level: NoticeLevel::Warning,
                    message: format!(
                        "{} no longer has the previous conversation, so the next turn starts a new one with this thread's history",
                        crate::harness::agent_name(&state.summary.selection.harness)
                    ),
                });
            }
        }
        AdapterEvent::RateLimits { .. } | AdapterEvent::ModeChanged { .. } => {}
    }
    d
}

fn complete_item(d: &mut Decision, item: LiveItem, status: ItemStatus) {
    d.events.push(Event::ItemCompleted {
        item_id: item.item_id,
        status,
        text_len: item.text.len() as u64,
    });
    d.finished.push(ItemSnapshot {
        status,
        ..item.snapshot()
    });
}

/// Ends every in-progress item. `flush_pending` keeps unpersisted text (a live harness ended);
/// recovery passes false because that text died with the previous process.
fn settle_items(
    state: &mut ThreadState,
    d: &mut Decision,
    status: ItemStatus,
    flush_pending: bool,
) {
    for mut item in state.live_items.drain(..) {
        if !flush_pending {
            item.text.truncate(item.persisted_len as usize);
        }
        complete_item(d, item, status);
    }
}

fn settle_requests(state: &mut ThreadState, d: &mut Decision, resolution: Resolution) {
    let mut ids: Vec<_> = state.open_requests.keys().copied().collect();
    ids.sort();
    for request_id in ids {
        state.open_requests.remove(&request_id);
        state.request_keys.remove(&request_id);
        d.events.push(Event::RequestResolved {
            request_id,
            resolution: resolution.clone(),
        });
    }
}

/// Asks once for a title for a thread still called `DEFAULT_TITLE`, from the text of the first
/// turn that reached the harness (SPEC §12 M1).
fn request_title(state: &mut ThreadState, d: &mut Decision, message: Option<&str>) {
    let Some(message) = message.filter(|m| !m.trim().is_empty()) else {
        return;
    };
    if state.title_requested || state.summary.title != DEFAULT_TITLE {
        return;
    }
    state.title_requested = true;
    d.effects.push(Effect::GenerateTitle {
        thread_id: state.summary.thread_id,
        message: message.to_owned(),
    });
}

fn finish_run(
    state: &mut ThreadState,
    d: &mut Decision,
    run: ActiveRun,
    outcome: RunOutcome,
    now: u64,
) {
    // A run rebuilt after a restart lost its log: left unset, a rewind counts it as one turn
    // without an id instead of none.
    if !run.turns.is_empty() || !run.turn_started {
        match serde_json::to_value(&run.turns) {
            Ok(turn_log) => d.ops.push(ProjectionOp::SetRunTurns {
                run_id: run.run_id,
                turn_log,
            }),
            Err(e) => tracing::warn!(error = %e, "encoding a run's turn log failed"),
        }
    }
    d.ops.push(ProjectionOp::UpsertRun(RunRow {
        run_id: run.run_id,
        thread_id: state.summary.thread_id,
        ordinal: run.ordinal,
        account_id: state.summary.selection.account_id,
        initiator: Some(run.initiator.principal),
        effective_mode: run.effective_mode,
        started_ms: run.started_ms,
        ended_ms: Some(now),
        outcome: Some(outcome.clone()),
        usage: run.usage.clone(),
    }));
    state.last_run_outcome = Some(outcome.clone());
    // Normally asked for when the turn started; this covers a run whose start did not ask.
    if run.turn_started {
        request_title(state, d, run.spec.as_ref().map(|spec| spec.text.as_str()));
    }
    d.events.push(Event::RunCompleted {
        run_id: run.run_id,
        outcome,
        usage: run.usage,
    });
    if let Some(ordinal) = run.checkpoint {
        // The files are captured either way (the next turn's diff starts here); only the
        // conversation lacks a turn when the harness never got this one.
        let turn = run.turn_started;
        if !turn {
            state.no_turn.insert(ordinal);
        }
        d.effects.push(Effect::CaptureCheckpoint {
            thread_id: state.summary.thread_id,
            run_id: run.run_id,
            ordinal,
            turn,
            log: state.turn_logs.get(&ordinal).cloned().unwrap_or_default(),
        });
    }
}

fn checkpoint(state: &mut ThreadState, info: CheckpointInfo) -> Decision {
    match state
        .checkpoints
        .binary_search_by_key(&info.ordinal, |c| c.ordinal)
    {
        Ok(i) => state.checkpoints[i] = info.clone(),
        Err(i) => state.checkpoints.insert(i, info.clone()),
    }
    simple(Event::CheckpointCaptured { checkpoint: info })
}

/// Forgets the checkpoints after `to_ordinal` (their refs are deleted by the task).
fn drop_checkpoints_after(state: &mut ThreadState, to_ordinal: u32) {
    state.checkpoints.retain(|c| c.ordinal <= to_ordinal);
    state.no_turn.retain(|o| *o <= to_ordinal);
    state.turn_logs.retain(|o, _| *o <= to_ordinal);
    state.assigned_checkpoint = Some(to_ordinal);
}

/// Has the harness drop `rollback`'s turns from its conversation (`None`: nothing to drop).
fn roll_back(state: &mut ThreadState, d: &mut Decision, rollback: Option<RollbackPlan>, now: u64) {
    if let Some(plan) = rollback.clone()
        && state.caps.rollback_by_fork
    {
        // The harness cuts its conversation when the session next opens: resume the kept
        // turn's session forked after it, or start fresh when no turn is kept.
        // Durably: an unload or a restart before the next turn still forks (or starts
        // fresh), never resumes the reverted turns.
        match plan.keep {
            KeptTurn::Turn(id) => {
                state.persist_native(d, Some(plan.session), Some(id), now);
            }
            _ => state.set_native_session(d, None, now),
        }
        if state.session != SessionPhase::Closed {
            d.effects.push(close_session(state));
        }
    } else if let Some(plan) = rollback {
        if state.native_session_id.is_none() {
            // Known from the checkpoints (the actor reloaded since): the session to
            // rewind, and the one the next turn resumes.
            state.native_session_id = Some(plan.session.clone());
        }
        if state.session == SessionPhase::Closed {
            // The conversation lives in the harness's session: open it to rewind.
            state.session = SessionPhase::Opening;
            state.session_started = false;
            d.effects.push(Effect::OpenSession {
                thread_id: state.summary.thread_id,
            });
        }
        let before_turn_id = plan.before_turn_id();
        d.effects.push(harness(
            state,
            SessionCommand::Rollback {
                turns: plan.turns,
                before_turn_id,
            },
        ));
    }
}

fn git_outcome(state: &mut ThreadState, outcome: GitOutcome, now: u64) -> Decision {
    match outcome {
        GitOutcome::Rejected(e) => Decision::reply(Err(e)),
        GitOutcome::Reverted {
            to_ordinal,
            rollback,
        } => {
            drop_checkpoints_after(state, to_ordinal);
            let mut d = simple(Event::GitReverted { to_ordinal });
            roll_back(state, &mut d, rollback, now);
            d
        }
        GitOutcome::Rewound {
            item_id,
            ordinal,
            text,
            rollback,
            checkpoint,
            files,
        } => {
            let mut d = Decision::reply(Ok(RpcOk::Rewound { text, files }));
            if let Some(to_ordinal) = checkpoint {
                drop_checkpoints_after(state, to_ordinal);
                if files {
                    d.events.push(Event::GitReverted { to_ordinal });
                }
            }
            d.events.push(Event::ThreadRewound { item_id, ordinal });
            d.ops.push(ProjectionOp::Rewind {
                thread_id: state.summary.thread_id,
                from_ordinal: ordinal,
            });
            // The rewound message and everything after it are gone: the next item takes its
            // place.
            state.next_ordinal = state.next_ordinal.min(ordinal);
            state.summary.updated_ms = now;
            roll_back(state, &mut d, rollback, now);
            d
        }
        GitOutcome::WorktreeCreated(worktree) => {
            state.summary.worktree = Some(worktree.clone());
            state.summary.updated_ms = now;
            state.git = true;
            state.checkpoints.clear();
            state.no_turn.clear();
            state.turn_logs.clear();
            state.assigned_checkpoint = None;
            let mut d = Decision {
                events: vec![Event::ThreadWorktree {
                    worktree: worktree.clone(),
                }],
                ..Decision::reply(Ok(RpcOk::Worktree { worktree }))
            };
            if state.session != SessionPhase::Closed {
                d.effects.push(close_session(state));
            }
            // The conversation ran in the old directory; harnesses key sessions by directory.
            state.set_native_session(&mut d, None, now);
            d
        }
    }
}

/// A run for a turn the harness started itself: no user message, no checkpoint of its own
/// (it changes files under the previous run's), already dispatched and started.
fn self_started_run(state: &mut ThreadState, d: &mut Decision, now: u64) {
    let run_id = RunId::new();
    let effective_mode = state.caps.effective_mode(state.summary.selection.mode);
    let initiator = Author {
        principal: tandem_proto::PrincipalId::new(),
        kind: tandem_proto::AuthorKind::System,
        name: Some("background task".into()),
    };
    let run = ActiveRun {
        run_id,
        ordinal: state.next_ordinal,
        initiator: initiator.clone(),
        effective_mode,
        started_ms: now,
        turn_started: false,
        dispatched: true,
        usage: None,
        stopped_by: None,
        checkpoint: None,
        spec: None,
        handoff: None,
        resume_retried: false,
        turns: TurnLog::default(),
    };
    d.ops.push(ProjectionOp::UpsertRun(RunRow {
        run_id,
        thread_id: state.summary.thread_id,
        ordinal: run.ordinal,
        account_id: state.summary.selection.account_id,
        initiator: None,
        effective_mode,
        started_ms: now,
        ended_ms: None,
        outcome: None,
        usage: None,
    }));
    state.run = Some(run);
    state.last_outcome = None;
    state.last_run_outcome = None;
    d.events.push(Event::RunStarted {
        run_id,
        item_id: None,
        initiator,
        effective_mode,
        cap: None,
    });
}

fn start_next(state: &mut ThreadState, d: &mut Decision, now: u64) {
    if state.queue.is_empty() {
        return;
    }
    let next = state.queue.remove(0);
    d.events.push(Event::QueueChanged {
        queue: state.queue.clone(),
    });
    start_run(state, d, next, now);
}

fn effect_done(
    state: &mut ThreadState,
    effect: Effect,
    result: Result<(), String>,
    now: u64,
) -> Decision {
    let mut d = Decision::default();
    match (effect, result) {
        (Effect::OpenSession { .. }, Ok(())) => {
            // Not `session_started = false` here: the harness may have reported its start
            // before the open effect finished (Claude answers initialize first).
            state.session = SessionPhase::Open;
        }
        (Effect::OpenSession { .. }, Err(message)) => {
            state.session = SessionPhase::Closed;
            let resumed = state.native_session_id.is_some();
            if crate::harness::handoff::resume_failed(&message)
                && retry_by_handoff(state, &mut d, &message, resumed, now)
            {
                return d;
            }
            d.events.push(Event::ThreadNotice {
                level: NoticeLevel::Error,
                message: format!(
                    "Could not start {}: {message}",
                    crate::harness::agent_name(&state.summary.selection.harness)
                ),
            });
            if let Some(run) = state.run.take() {
                settle_requests(state, &mut d, Resolution::Interrupted);
                state.last_outcome = Some(ThreadStatus::Error);
                finish_run(state, &mut d, run, RunOutcome::Failed { message }, now);
            }
        }
        (_, Ok(())) => {}
        (_, Err(message)) => d.events.push(Event::ThreadNotice {
            level: NoticeLevel::Warning,
            message,
        }),
    }
    d
}

/// SPEC §6: native resume failed (Codex `invalid_encrypted_content` after an account switch,
/// a session the account cannot see). Once per run, the same turn goes again to a fresh
/// session, prefixed with a portable handoff. `false` when there is nothing to retry.
fn retry_by_handoff(
    state: &mut ThreadState,
    d: &mut Decision,
    message: &str,
    resumed: bool,
    now: u64,
) -> bool {
    let Some(run) = state.run.as_mut() else {
        return false;
    };
    if run.resume_retried || run.spec.is_none() || !resumed {
        return false;
    }
    run.resume_retried = true;
    run.turn_started = false;
    run.dispatched = false;
    run.handoff = Some(format!(
        "{} after its native resume failed",
        selection_label(&state.summary.selection)
    ));
    let spec = run.spec.clone().expect("checked above");
    // The failed turn belonged to the abandoned session.
    if let Some(o) = run.checkpoint {
        state.turn_logs.remove(&o);
    }
    settle_requests(state, d, Resolution::Interrupted);
    d.events.push(Event::ThreadNotice {
        level: NoticeLevel::Warning,
        message: format!(
            "the harness could not resume its conversation ({}); continuing in a new session \
             with a handoff of this thread's history",
            message.chars().take(200).collect::<String>()
        ),
    });
    // Durably: the stored conversation cannot be resumed, so a reload must not try it again.
    state.set_native_session(d, None, now);
    if state.session != SessionPhase::Closed {
        d.effects.push(close_session(state));
    }
    state.session = SessionPhase::Opening;
    d.effects.push(Effect::OpenSession {
        thread_id: state.summary.thread_id,
    });
    d.effects
        .push(harness(state, SessionCommand::SendTurn(spec)));
    true
}

/// Writes `item_chunks` for in-progress text that [`ChunkPolicy`] says is due.
fn tick(state: &mut ThreadState, now: u64) -> Decision {
    let policy = state.effective_chunk_policy();
    let mut d = Decision::default();
    for item in &mut state.live_items {
        let pending = item.text.len() - item.persisted_len as usize;
        let since = Duration::from_millis(now.saturating_sub(item.flushed_ms));
        if policy.due(pending, since) {
            d.chunks.push(ChunkWrite {
                item_id: item.item_id,
                offset: item.persisted_len,
                text: item.text[item.persisted_len as usize..].to_owned(),
            });
            item.persisted_len = item.text.len() as u64;
            item.flushed_ms = now;
        }
    }
    d
}

impl ThreadState {
    /// The chunk policy in effect: SPEC §4.2's cadence (1 s with viewers, 250 ms without) is
    /// the floor; the configured size and age triggers decide.
    pub fn effective_chunk_policy(&self) -> ChunkPolicy {
        let floor = if self.viewers > 0 {
            CHUNK_FLUSH_VIEWED
        } else {
            CHUNK_FLUSH_UNVIEWED
        };
        ChunkPolicy {
            min_interval: self.chunk_policy.min_interval.min(floor),
            ..self.chunk_policy
        }
    }
}

#[cfg(test)]
mod tests;
