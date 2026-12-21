//! Integer codes for enums stored in INTEGER columns. Codes are part of the on-disk format:
//! append new ones, never renumber or reuse.

use tandem_proto::{
    AccountKind, Event, HarnessKind, ItemKind, ItemStatus, PrincipalKind, Role, ThreadStatus,
};

pub trait Code: Sized + Copy {
    fn code(self) -> i64;
    fn from_code(code: i64) -> Option<Self>;
}

macro_rules! codes {
    ($($t:ident { $($v:ident = $c:literal),* $(,)? })*) => {$(
        impl Code for $t {
            fn code(self) -> i64 {
                match self { $($t::$v => $c,)* }
            }
            fn from_code(code: i64) -> Option<Self> {
                match code { $($c => Some($t::$v),)* _ => None }
            }
        }
    )*};
}

codes! {
    ItemKind {
        UserMessage = 1, AssistantMessage = 2, Reasoning = 3, Plan = 4, ToolCall = 5,
        Command = 6, FileChange = 7, McpToolCall = 8, WebSearch = 9, Subagent = 10,
        Comment = 11, Notice = 12, Error = 13,
    }
    ItemStatus { InProgress = 1, Completed = 2, Failed = 3, Declined = 4, Interrupted = 5 }
    ThreadStatus {
        Idle = 1, Running = 2, WaitingForApproval = 3, WaitingForInput = 4, Interrupted = 5,
        Error = 6,
    }
    HarnessKind { Claude = 1, Codex = 2, Acp = 3, Gemini = 4 }
    AccountKind { Subscription = 1, ApiKey = 2, HeadlessToken = 3, Gateway = 4 }
    Role { Owner = 1, Driver = 2, Approver = 3, Commenter = 4, Viewer = 5 }
    PrincipalKind {
        Owner = 1, OwnerDevice = 2, Member = 3, Guest = 4, Agent = 5, System = 6, Pending = 7,
    }
}

/// `events.kind` for an event.
pub fn event_kind(e: &Event) -> i64 {
    match e {
        Event::ThreadCreated { .. } => 1,
        Event::ThreadRenamed { .. } => 2,
        Event::ThreadPinned { .. } => 3,
        Event::ThreadArchived { .. } => 4,
        Event::ThreadDeleted => 5,
        Event::ThreadTainted { .. } => 6,
        Event::ThreadWorktree { .. } => 7,
        Event::ThreadNotice { .. } => 8,
        Event::SelectionChanged { .. } => 9,
        Event::MessageUser { .. } => 20,
        Event::CommentAdded { .. } => 21,
        Event::QueueChanged { .. } => 22,
        Event::RunStarted { .. } => 30,
        Event::RunCompleted { .. } => 31,
        Event::ItemStarted { .. } => 40,
        Event::ItemUpdated { .. } => 41,
        Event::ItemCompleted { .. } => 42,
        Event::RequestOpened { .. } => 50,
        Event::RequestResolved { .. } => 51,
        Event::CheckpointCaptured { .. } => 60,
        Event::GitReverted { .. } => 61,
        Event::ThreadRewound { .. } => 62,
        Event::MemberJoined { .. } => 70,
        Event::MemberRoleChanged { .. } => 71,
        Event::MemberLeft { .. } => 72,
        // M5
        Event::MemberCapChanged { .. } => 73,
        Event::ThreadPtyView { .. } => 10,
    }
}

/// `runs.status`.
pub mod run_status {
    pub const RUNNING: i64 = 1;
    pub const COMPLETED: i64 = 2;
    pub const INTERRUPTED: i64 = 3;
    pub const FAILED: i64 = 4;
    pub const USAGE_LIMIT: i64 = 5;
}

/// `outbox.status`.
pub mod effect_status {
    pub const PENDING: i64 = 1;
    pub const LEASED: i64 = 2;
    pub const DONE: i64 = 3;
    /// Process-bound effect found after a restart; never executed.
    pub const RETIRED: i64 = 4;
}

/// `receipts.status`.
pub mod receipt_status {
    pub const OK: i64 = 1;
    pub const ERR: i64 = 2;
}

/// `settings.scope`.
pub mod settings_scope {
    pub const DAEMON: i64 = 0;
    pub const PROJECT: i64 = 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn check<T: Code + PartialEq + std::fmt::Debug>(all: &[T]) {
        let mut seen = HashSet::new();
        for &v in all {
            assert!(seen.insert(v.code()), "duplicate code for {v:?}");
            assert_eq!(T::from_code(v.code()), Some(v));
        }
        assert_eq!(T::from_code(0), None);
    }

    #[test]
    fn codes_round_trip_and_are_unique() {
        use ItemKind as K;
        check(&[
            K::UserMessage,
            K::AssistantMessage,
            K::Reasoning,
            K::Plan,
            K::ToolCall,
            K::Command,
            K::FileChange,
            K::McpToolCall,
            K::WebSearch,
            K::Subagent,
            K::Comment,
            K::Notice,
            K::Error,
        ]);
        use ItemStatus as S;
        check(&[
            S::InProgress,
            S::Completed,
            S::Failed,
            S::Declined,
            S::Interrupted,
        ]);
        use ThreadStatus as T;
        check(&[
            T::Idle,
            T::Running,
            T::WaitingForApproval,
            T::WaitingForInput,
            T::Interrupted,
            T::Error,
        ]);
        check(&[
            HarnessKind::Claude,
            HarnessKind::Codex,
            HarnessKind::Acp,
            HarnessKind::Gemini,
        ]);
        use AccountKind as A;
        check(&[A::Subscription, A::ApiKey, A::HeadlessToken, A::Gateway]);
        check(&[
            Role::Owner,
            Role::Driver,
            Role::Approver,
            Role::Commenter,
            Role::Viewer,
        ]);
        use PrincipalKind as P;
        check(&[
            P::Owner,
            P::OwnerDevice,
            P::Member,
            P::Guest,
            P::Agent,
            P::System,
        ]);
    }
}
