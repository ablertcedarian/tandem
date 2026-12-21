//! Side effects (SPEC §4.4): decided by an actor, persisted in the same batch as the events that
//! caused them, executed after commit. Process-bound effects (anything addressed to a live
//! process) are retired on restart instead of replayed, because the process they targeted is
//! gone.

use tandem_proto::{PushPhase, RunId, ThreadId};

use crate::harness::SessionCommand;

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Open (or re-attach to) the thread's harness session.
    OpenSession { thread_id: ThreadId },
    /// Forward a command to the live harness session.
    Harness {
        thread_id: ThreadId,
        command: SessionCommand,
    },
    /// Capture `refs/tandem/checkpoints/<thread>/<ordinal>` after a turn.
    CaptureCheckpoint {
        thread_id: ThreadId,
        run_id: RunId,
        ordinal: u32,
        /// The run reached the harness; `false` records that the conversation has no turn
        /// for it, so `git.revert` does not roll one back.
        turn: bool,
        /// The harness turns this checkpoint covers, kept with it for `git.revert`.
        log: crate::git::checkpoint::TurnLog,
    },
    /// The run ended before its turn reached the harness (stopped while the session opened,
    /// the setup script ran or the start snapshot was taken): drop its held `SendTurn` and
    /// kill the setup script it was waiting for.
    CancelTurn { thread_id: ThreadId, run_id: RunId },
    /// Snapshot the work tree before a turn starts (checkpoint 0 for a thread's first turn,
    /// else the turn's start snapshot). Harness commands wait until it is done.
    CheckpointStart {
        thread_id: ThreadId,
        run_id: RunId,
        ordinal: u32,
    },
    /// Name an untitled thread from its first message with the thread's own harness and
    /// account (`harness::title`); the result comes back as `Input::TitleGenerated`.
    GenerateTitle {
        thread_id: ThreadId,
        message: String,
    },
    /// Content-free push to the owner's devices.
    Push {
        thread_id: ThreadId,
        phase: PushPhase,
    },
}

impl Effect {
    pub fn process_bound(&self) -> bool {
        matches!(self, Self::Harness { .. })
    }

    /// `outbox.kind` code (append-only).
    pub fn kind_code(&self) -> i64 {
        match self {
            Self::OpenSession { .. } => 1,
            Self::Harness { .. } => 2,
            Self::CaptureCheckpoint { .. } => 3,
            Self::Push { .. } => 4,
            Self::CheckpointStart { .. } => 5,
            Self::CancelTurn { .. } => 6,
            Self::GenerateTitle { .. } => 7,
        }
    }
}
