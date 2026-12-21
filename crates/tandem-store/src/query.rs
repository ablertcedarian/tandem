//! Reader-side query shapes.

use tandem_proto::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadListQuery {
    pub project_id: Option<ProjectId>,
    pub include_archived: bool,
    /// Opaque cursor from a previous page.
    pub cursor: Option<String>,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadPage {
    pub threads: Vec<ThreadSummary>,
    pub next_cursor: Option<String>,
}

/// Bounds for the newest-items window in a snapshot (cold open ≤ 100 KB compressed, SPEC §13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotWindow {
    pub max_items: u32,
    pub max_bytes: u64,
}

impl Default for SnapshotWindow {
    fn default() -> Self {
        Self {
            // A screenful and then some: opening a thread over a slow link should cost little;
            // older items page in as the transcript scrolls up.
            max_items: 60,
            max_bytes: 256 * 1024,
        }
    }
}

/// What the store knows about a thread. Open requests and the queue come from the actor (or
/// are rebuilt from events when it loads).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSnapshot {
    pub thread: ThreadSummary,
    pub head_seq: Seq,
    pub items: Vec<ItemSnapshot>,
    pub has_more_before: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EventsPage {
    pub events: Vec<EventEnvelope>,
    /// More events exist after the last one returned (page limit hit).
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemTextSlice {
    pub text: String,
    pub text_len: u64,
    pub complete: bool,
}
