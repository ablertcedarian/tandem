//! Durable thread events (SPEC §4.2). Each is committed with the next per-thread `seq` before it
//! is published. Live text deltas are not events; see [`crate::msg::ServerMsg::Delta`].

use serde::{Deserialize, Serialize};
use specta::Type;

use crate::enums::*;
use crate::id::*;
use crate::model::*;
use crate::principal::{Author, Principal};

/// Envelope stored in the log and sent to subscribers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct EventEnvelope {
    pub thread_id: ThreadId,
    pub seq: Seq,
    #[specta(type = u32)]
    pub at_ms: u64,
    /// Who caused it; `None` for harness- or daemon-originated events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Author>,
    /// The client mutation that caused it, so the sender can retire its optimistic copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<OpId>,
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "thread.created")]
    ThreadCreated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<ProjectId>,
        title: String,
        selection: Selection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_thread_id: Option<ThreadId>,
    },
    #[serde(rename = "thread.renamed")]
    ThreadRenamed { title: String },
    #[serde(rename = "thread.pinned")]
    ThreadPinned { pinned: bool },
    #[serde(rename = "thread.archived")]
    ThreadArchived { archived: bool },
    #[serde(rename = "thread.deleted")]
    ThreadDeleted,
    #[serde(rename = "thread.tainted")]
    ThreadTainted {
        tainted: bool,
        /// The cap every turn keeps while tainted: the lowest non-owner cap seen since the
        /// owner last cleared the taint (M5).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cap: Option<TurnCap>,
    },
    #[serde(rename = "thread.worktree")]
    ThreadWorktree { worktree: WorktreeInfo },
    #[serde(rename = "thread.notice")]
    ThreadNotice { level: NoticeLevel, message: String },
    #[serde(rename = "selection.changed")]
    SelectionChanged { selection: Selection },

    #[serde(rename = "message.user")]
    MessageUser { item_id: ItemId, input: TurnInput },
    #[serde(rename = "comment.added")]
    CommentAdded {
        item_id: ItemId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor_item_id: Option<ItemId>,
        text: String,
    },
    #[serde(rename = "queue.changed")]
    QueueChanged { queue: Vec<QueueEntry> },

    #[serde(rename = "run.started")]
    RunStarted {
        run_id: RunId,
        /// The user message that started the turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<ItemId>,
        initiator: Author,
        /// min(session mode, initiator cap), as actually enforced.
        effective_mode: RuntimeMode,
        /// The per-axis cap the turn runs under (initiator's cap, lowered by taint); `None`
        /// for an uncapped owner turn (M5).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cap: Option<TurnCap>,
    },
    #[serde(rename = "run.completed")]
    RunCompleted {
        run_id: RunId,
        outcome: RunOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
    },

    #[serde(rename = "item.started")]
    ItemStarted {
        item_id: ItemId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<RunId>,
        #[specta(type = u32)]
        ordinal: u64,
        kind: ItemKind,
        meta: ItemMeta,
    },
    /// Metadata changed mid-item (tool status, exit code, paths).
    #[serde(rename = "item.updated")]
    ItemUpdated { item_id: ItemId, meta: ItemMeta },
    #[serde(rename = "item.completed")]
    ItemCompleted {
        item_id: ItemId,
        status: ItemStatus,
        /// Final byte length; a client whose local copy differs fetches `item.text`.
        #[specta(type = u32)]
        text_len: u64,
    },

    #[serde(rename = "request.opened")]
    RequestOpened { request: OpenRequest },
    #[serde(rename = "request.resolved")]
    RequestResolved {
        request_id: RequestId,
        resolution: Resolution,
    },

    #[serde(rename = "checkpoint.captured")]
    CheckpointCaptured { checkpoint: CheckpointInfo },
    #[serde(rename = "git.reverted")]
    GitReverted { to_ordinal: u32 },
    /// `thread.rewind`: the items from `ordinal` on (the user message `item_id` and everything
    /// after it) left the thread; the next item takes `ordinal` again.
    #[serde(rename = "thread.rewound")]
    ThreadRewound {
        item_id: ItemId,
        #[specta(type = u32)]
        ordinal: u64,
    },

    #[serde(rename = "member.joined")]
    MemberJoined {
        member_id: MemberId,
        principal: Principal,
        role: Role,
    },
    #[serde(rename = "member.role_changed")]
    MemberRoleChanged { member_id: MemberId, role: Role },
    #[serde(rename = "member.left")]
    MemberLeft { member_id: MemberId },

    // ---- M5
    #[serde(rename = "member.cap_changed")]
    MemberCapChanged { member_id: MemberId, cap: TurnCap },
    /// The owner allowed or withdrew PTY viewing for this session's non-owner members.
    #[serde(rename = "thread.pty_view")]
    ThreadPtyView { allowed: bool },
}

impl Event {
    /// The wire tag (`"item.started"`, ...), also the store's event kind name.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::ThreadCreated { .. } => "thread.created",
            Self::ThreadRenamed { .. } => "thread.renamed",
            Self::ThreadPinned { .. } => "thread.pinned",
            Self::ThreadArchived { .. } => "thread.archived",
            Self::ThreadDeleted => "thread.deleted",
            Self::ThreadTainted { .. } => "thread.tainted",
            Self::ThreadWorktree { .. } => "thread.worktree",
            Self::ThreadNotice { .. } => "thread.notice",
            Self::SelectionChanged { .. } => "selection.changed",
            Self::MessageUser { .. } => "message.user",
            Self::CommentAdded { .. } => "comment.added",
            Self::QueueChanged { .. } => "queue.changed",
            Self::RunStarted { .. } => "run.started",
            Self::RunCompleted { .. } => "run.completed",
            Self::ItemStarted { .. } => "item.started",
            Self::ItemUpdated { .. } => "item.updated",
            Self::ItemCompleted { .. } => "item.completed",
            Self::RequestOpened { .. } => "request.opened",
            Self::RequestResolved { .. } => "request.resolved",
            Self::CheckpointCaptured { .. } => "checkpoint.captured",
            Self::GitReverted { .. } => "git.reverted",
            Self::ThreadRewound { .. } => "thread.rewound",
            Self::MemberJoined { .. } => "member.joined",
            Self::MemberRoleChanged { .. } => "member.role_changed",
            Self::MemberLeft { .. } => "member.left",
            Self::MemberCapChanged { .. } => "member.cap_changed",
            Self::ThreadPtyView { .. } => "thread.pty_view",
        }
    }

    /// The item this event touches, for the store's `events.item_id` column.
    pub fn item_id(&self) -> Option<ItemId> {
        match self {
            Self::MessageUser { item_id, .. }
            | Self::CommentAdded { item_id, .. }
            | Self::ItemStarted { item_id, .. }
            | Self::ItemUpdated { item_id, .. }
            | Self::ItemCompleted { item_id, .. } => Some(*item_id),
            Self::RequestOpened { request } => request.item_id,
            _ => None,
        }
    }
}
