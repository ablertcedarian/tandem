//! Fixtures shared by the store's integration tests.
#![allow(dead_code)]

use tandem_proto::*;
use tandem_store::*;

pub fn selection() -> Selection {
    Selection {
        harness: HarnessRef {
            kind: HarnessKind::Claude,
            agent: None,
        },
        account_id: None,
        model: Some("sonnet".into()),
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
    }
}

pub fn summary(
    thread_id: ThreadId,
    project_id: Option<ProjectId>,
    updated_ms: u64,
) -> ThreadSummary {
    ThreadSummary {
        thread_id,
        project_id,
        title: format!("thread {thread_id}"),
        status: ThreadStatus::Idle,
        selection: selection(),
        head_seq: Seq(1),
        created_ms: updated_ms,
        updated_ms,
        pinned_ms: None,
        archived_ms: None,
        worktree: None,
        parent_thread_id: None,
        tainted: false,
        watchers: 0,
        taint_cap: None,
        recap: None,
    }
}

pub fn env(thread_id: ThreadId, seq: u64, event: Event) -> EventEnvelope {
    EventEnvelope {
        thread_id,
        seq: Seq(seq),
        at_ms: 1_000 + seq,
        author: None,
        op_id: None,
        event,
    }
}

/// `thread.created` at seq 1 plus the thread row.
pub fn create_thread(
    thread_id: ThreadId,
    project_id: Option<ProjectId>,
    updated_ms: u64,
) -> CommitBatch {
    CommitBatch {
        thread_id: Some(thread_id),
        events: vec![env(
            thread_id,
            1,
            Event::ThreadCreated {
                project_id,
                title: "t".into(),
                selection: selection(),
                parent_thread_id: None,
            },
        )],
        projection_ops: vec![ProjectionOp::UpsertThread(summary(
            thread_id, project_id, updated_ms,
        ))],
        ..CommitBatch::default()
    }
}

pub fn started(thread_id: ThreadId, seq: u64, item_id: ItemId, ordinal: u64) -> EventEnvelope {
    env(
        thread_id,
        seq,
        Event::ItemStarted {
            item_id,
            run_id: None,
            ordinal,
            kind: ItemKind::AssistantMessage,
            meta: ItemMeta::default(),
        },
    )
}

pub fn completed(thread_id: ThreadId, seq: u64, item_id: ItemId, text_len: u64) -> EventEnvelope {
    env(
        thread_id,
        seq,
        Event::ItemCompleted {
            item_id,
            status: ItemStatus::Completed,
            text_len,
        },
    )
}

pub fn item(item_id: ItemId, ordinal: u64, text: &str) -> ItemSnapshot {
    ItemSnapshot {
        item_id,
        run_id: None,
        ordinal,
        kind: ItemKind::AssistantMessage,
        status: ItemStatus::Completed,
        author: None,
        meta: ItemMeta::default(),
        text: text.into(),
        text_len: text.len() as u64,
    }
}

/// Deterministic English-like prose: a fixed vocabulary drawn by an LCG, with sentence and
/// paragraph breaks, so compression ratios resemble model output rather than repeated bytes.
pub fn prose(len: usize, seed: u64) -> String {
    const WORDS: &[&str] = &[
        "the",
        "daemon",
        "writes",
        "each",
        "chunk",
        "once",
        "and",
        "a",
        "client",
        "reads",
        "thread",
        "from",
        "its",
        "snapshot",
        "while",
        "agent",
        "streams",
        "text",
        "into",
        "store",
        "function",
        "returns",
        "error",
        "when",
        "file",
        "is",
        "missing",
        "we",
        "should",
        "check",
        "test",
        "pass",
        "because",
        "index",
        "query",
        "plan",
        "uses",
        "commit",
        "latency",
        "budget",
        "under",
        "load",
        "with",
        "many",
        "subscribers",
        "run",
        "`cargo test`",
        "result",
        "value",
        "path",
        "config",
        "update",
        "not",
        "but",
        "this",
        "that",
        "for",
        "in",
        "of",
        "to",
        "it",
        "build",
        "fix",
        "change",
        "line",
        "code",
    ];
    let mut out = String::with_capacity(len + 16);
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut words_in_sentence = 0;
    while out.len() < len {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let w = WORDS[(x >> 33) as usize % WORDS.len()];
        out.push_str(w);
        words_in_sentence += 1;
        if words_in_sentence > 8 && (x >> 20).is_multiple_of(7) {
            out.push_str(if (x >> 12).is_multiple_of(5) {
                ".\n\n"
            } else {
                ". "
            });
            words_in_sentence = 0;
        } else {
            out.push(' ');
        }
    }
    out.truncate(len);
    out
}

pub async fn commit(store: &Store, batch: CommitBatch) -> Result<CommitOutcome, StoreError> {
    store.commit(batch).await.expect("writer dropped the reply")
}
