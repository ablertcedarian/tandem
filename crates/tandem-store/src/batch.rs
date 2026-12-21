//! What an actor hands the writer: one atomic unit of durable state change.

use serde_json::Value;
use tandem_proto::*;

/// Committed in one transaction (possibly grouped with other batches). Events are published by
/// the actor only after the reply arrives.
#[derive(Debug, Default)]
pub struct CommitBatch {
    /// The thread whose `seq` the events extend; `None` for daemon-level changes (settings,
    /// accounts, projects).
    pub thread_id: Option<ThreadId>,
    /// Must continue the thread's sequence densely; the writer rejects gaps.
    pub events: Vec<EventEnvelope>,
    pub projection_ops: Vec<ProjectionOp>,
    pub chunks: Vec<ChunkWrite>,
    pub receipt: Option<Receipt>,
    pub effects: Vec<EffectRow>,
    /// Hashed and compressed off the writer thread by [`crate::prepare_blob`].
    pub blobs: Vec<PreparedBlob>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProjectionOp {
    UpsertProject(ProjectInfo),
    DeleteProject {
        project_id: ProjectId,
        at_ms: u64,
    },
    UpsertThread(ThreadSummary),
    MarkThreadVisited {
        thread_id: ThreadId,
        at_ms: u64,
    },
    DeleteThread {
        thread_id: ThreadId,
        at_ms: u64,
    },
    UpsertRun(RunRow),
    /// The single final write of an item (or a user message / comment, which complete at once).
    PutItem(ItemRow),
    /// Drop an item's streaming chunks once its row is written.
    DeleteChunks {
        item_id: ItemId,
    },
    UpsertPrincipal(PrincipalRow),
    UpsertMember(MemberRow),
    RemoveMember {
        member_id: MemberId,
        at_ms: u64,
    },
    UpsertInvite(InviteRow),
    UpsertAccount(AccountRow),
    RemoveAccount {
        account_id: AccountId,
    },
    /// `value: None` clears the key at that scope.
    SetSetting {
        scope: SettingsScope,
        key: String,
        value: Option<Value>,
        at_ms: u64,
    },
    /// An effect ran to completion; its outbox row is marked done.
    EffectDone {
        effect_id: [u8; 16],
    },
    /// An effect failed transiently; it becomes ready again at `available_ms`.
    EffectRetry {
        effect_id: [u8; 16],
        available_ms: u64,
    },
    /// Drop receipts older than `before_ms` (they answer re-sent ops for 24 h).
    PruneReceipts {
        before_ms: u64,
    },
    /// The harness session a thread resumes on `harness`/`account_id`; `None` forgets it.
    /// `fork_at`: the next session forks it after this native turn (Claude rollback).
    SetNativeSession {
        thread_id: ThreadId,
        harness: HarnessRef,
        account_id: AccountId,
        native_session_id: Option<String>,
        fork_at: Option<String>,
        at_ms: u64,
    },
    /// Where a run ended in its harness conversation (`TurnIdentified`): the session and the
    /// id of its last turn there, so a fork cut after the run can continue natively.
    SetRunNative {
        run_id: RunId,
        native_session: String,
        native_turn: String,
    },
    /// The harness turns a run ran, as the daemon logs them (JSON), for `thread.rewind`.
    SetRunTurns {
        run_id: RunId,
        turn_log: Value,
    },
    /// `thread.rewind`: the thread's items, their chunks and its runs from `from_ordinal` on
    /// leave the timeline.
    Rewind {
        thread_id: ThreadId,
        from_ordinal: u64,
    },
    /// The thread's next fresh session gets a portable handoff from `handoff_from` (a switch);
    /// `None` when a run took it.
    SetHandoff {
        thread_id: ThreadId,
        handoff_from: Option<String>,
        at_ms: u64,
    },
    /// A thread's session now runs under a shim (replaces any older record of the thread).
    UpsertShim(ShimRow),
    /// The shim output the thread has committed up to, and what to drop when replaying from it.
    ShimProgress {
        thread_id: ThreadId,
        stdout_offset: u64,
        replay: Value,
        at_ms: u64,
    },
    /// The thread's shim-held session ended (or cannot be re-attached).
    RemoveShim {
        thread_id: ThreadId,
    },
    // ---- M5 trust
    /// Devices, members with caps and quotas, invites, share switches, audit rows.
    Trust(crate::trust::TrustOp),
    // ---- M5 relay
    /// Push tokens (`push.register` / `push.unregister`).
    Push(crate::push::PushOp),
}

/// A thread's harness session id for one harness/account (SPEC §5 `--resume`, Codex thread).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSessionRow {
    pub thread_id: ThreadId,
    pub harness: HarnessRef,
    pub account_id: AccountId,
    pub native_session_id: String,
    /// The next session forks `native_session_id` after this native turn (Claude rollback).
    pub fork_at: Option<String>,
    pub updated_ms: u64,
}

/// A run's place in its thread and in its harness conversation (`thread.fork`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunNativeRow {
    pub run_id: RunId,
    pub ordinal: u64,
    /// The run has not ended.
    pub running: bool,
    pub native_session: Option<String>,
    pub native_turn: Option<String>,
    /// The harness turns the run ran ([`ProjectionOp::SetRunTurns`]); `None` before they were
    /// logged.
    pub turn_log: Option<Value>,
}

/// A finished item as stored, with its body's blob when it moved out of the row
/// (`thread.fork` copies it as is).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredItem {
    pub item: ItemSnapshot,
    /// Set when the body is in `blobs`: `item.text` is then only a preview.
    pub body_blob: Option<[u8; 32]>,
}

/// A live shim-held harness session (SPEC §4.4), re-attached at daemon startup.
#[derive(Debug, Clone, PartialEq)]
pub struct ShimRow {
    pub thread_id: ThreadId,
    pub harness: HarnessRef,
    pub account_id: AccountId,
    pub socket: String,
    pub shim_pid: u32,
    pub child_pid: u32,
    pub native_session_id: Option<String>,
    /// Just past the last stdout byte whose effects are committed.
    pub stdout_offset: u64,
    /// The actor's replay ledger for output after `stdout_offset` (JSON).
    pub replay: Value,
    /// Driver-specific re-attach state (JSON).
    pub driver: Value,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRow {
    pub run_id: RunId,
    pub thread_id: ThreadId,
    pub ordinal: u64,
    pub account_id: Option<AccountId>,
    pub initiator: Option<PrincipalId>,
    pub effective_mode: RuntimeMode,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
    /// `None` while running.
    pub outcome: Option<RunOutcome>,
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ItemRow {
    pub thread_id: ThreadId,
    pub item: ItemSnapshot,
    pub last_seq: Seq,
    /// Set when the body moved to `blobs`; `item.text` is then empty.
    pub body_blob: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkWrite {
    pub item_id: ItemId,
    /// Byte offset of `text` within the item.
    pub offset: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    pub principal_id: PrincipalId,
    pub op_id: OpId,
    pub thread_id: Option<ThreadId>,
    pub result_seq: Option<Seq>,
    pub ok: bool,
    /// Encoded reply, replayed verbatim when the op is re-sent.
    pub response: Vec<u8>,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectRow {
    pub effect_id: [u8; 16],
    pub thread_id: ThreadId,
    pub kind: i64,
    /// Tied to a live process (send to harness, PTY write): retired, not replayed, after restart.
    pub process_bound: bool,
    pub available_ms: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrincipalRow {
    pub principal: Principal,
    pub noise_static: Option<[u8; 32]>,
    pub enrolled_ms: u64,
    pub revoked_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemberRow {
    pub member_id: MemberId,
    pub thread_id: ThreadId,
    pub principal_id: PrincipalId,
    pub role: Role,
    pub joined_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InviteRow {
    pub info: InviteInfo,
    pub created_by: PrincipalId,
    /// Hash of the link secret; the secret is never stored.
    pub secret_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountRow {
    pub info: AccountInfo,
    /// Shadow home; `None` uses the harness's default home (account 0).
    pub home: Option<String>,
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedBlob {
    pub hash: [u8; 32],
    /// The compressed body, or empty when `in_file`.
    pub zstd: Vec<u8>,
    pub raw_len: u64,
    /// Stored as a file in the store's blob directory ([`crate::blob_file`]), written and
    /// fsynced before this row commits.
    pub in_file: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitOutcome {
    /// The thread's head after this batch, when it had events.
    pub head_seq: Option<Seq>,
    /// Global sequence of the batch's last event.
    pub last_gseq: Option<u64>,
}
