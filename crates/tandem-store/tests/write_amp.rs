//! Per-commit page budgets (docs/perf/store-write-amp.md): which tables and indexes one commit
//! writes, read back from the WAL with `tandem_store::walstat`. Each case settles the WAL with
//! a full checkpoint first, so the next commit restarts it and the WAL holds exactly that
//! commit's frames.

mod common;

use common::*;
use rusqlite::{Connection, OpenFlags};
use tandem_proto::*;
use tandem_store::walstat::{self, Attribution};
use tandem_store::*;

struct Warm {
    _dir: tempfile::TempDir,
    store: Store,
    thread: ThreadId,
    seq: u64,
    ordinal: u64,
}

/// A store holding one thread with 200 finished items, so b-trees have their working depth.
async fn warm() -> Warm {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db"), StoreOptions::default()).unwrap();
    let thread = ThreadId::new();
    commit(&store, create_thread(thread, None, 1))
        .await
        .unwrap();
    let mut seq = 1;
    let mut batch = CommitBatch {
        thread_id: Some(thread),
        ..CommitBatch::default()
    };
    for ordinal in 0..200 {
        let a = ItemId::new();
        let text = prose(600, ordinal);
        seq += 1;
        batch.events.push(started(thread, seq, a, ordinal));
        seq += 1;
        batch
            .events
            .push(completed(thread, seq, a, text.len() as u64));
        let (row, _) = finalize_item(thread, item(a, ordinal, &text), Seq(seq)).unwrap();
        batch.projection_ops.push(ProjectionOp::PutItem(row));
    }
    commit(&store, batch).await.unwrap();
    Warm {
        _dir: dir,
        store,
        thread,
        seq,
        ordinal: 200,
    }
}

/// Commits `batch` alone in a freshly restarted WAL and charges its frames.
async fn frames_of(store: &Store, batch: CommitBatch) -> Attribution {
    let ck = store.checkpoint().await.unwrap();
    assert!(!ck.busy && ck.checkpointed == ck.wal_frames, "{ck:?}");
    commit(store, batch).await.unwrap();
    let log = walstat::read_wal(&store.wal_path()).unwrap().unwrap();
    assert_eq!(log.page_size, PAGE_SIZE);
    let conn = Connection::open_with_flags(store.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let at = walstat::attribute(&log.frames, &walstat::page_map(&conn).unwrap());
    assert_eq!(at.commits.len(), 1, "{at:?}");
    at
}

fn touched(at: &Attribution) -> Vec<&str> {
    at.by_btree.keys().map(String::as_str).collect()
}

/// `item.started` is the most frequent commit of a streaming turn: its event row, the
/// `(thread_id, seq)` key, the in-progress marker and at most page 1 (file growth). It no
/// longer advances `threads.head_seq`, and readers still see the new head.
#[tokio::test]
async fn an_item_started_commit_writes_only_the_log() {
    let mut w = warm().await;
    w.seq += 1;
    let batch = CommitBatch {
        thread_id: Some(w.thread),
        events: vec![started(w.thread, w.seq, ItemId::new(), w.ordinal)],
        ..CommitBatch::default()
    };
    let at = frames_of(&w.store, batch).await;
    eprintln!("item.started: {} frames {:?}", at.frames, at.by_btree);
    assert!(!touched(&at).contains(&"threads"), "{at:?}");
    assert!(at.frames <= 4, "{at:?}");

    let snap = w
        .store
        .snapshot(w.thread, SnapshotWindow::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snap.head_seq, Seq(w.seq));
    assert_eq!(snap.thread.head_seq, Seq(w.seq));
    let list = w
        .store
        .thread_list(ThreadListQuery::default())
        .await
        .unwrap();
    assert_eq!(list.threads[0].head_seq, Seq(w.seq));
}

/// A status flip rewrites the thread row only; the list indexes move only when their columns
/// (`updated_ms`, `archived_ms`, `project_id`, `pinned_ms`) actually change.
#[tokio::test]
async fn a_status_change_leaves_the_thread_indexes_alone() {
    let w = warm().await;
    let mut s = summary(w.thread, None, 1);
    s.status = ThreadStatus::Running;
    let status_only = CommitBatch {
        projection_ops: vec![ProjectionOp::UpsertThread(s.clone())],
        ..CommitBatch::default()
    };
    let at = frames_of(&w.store, status_only).await;
    assert_eq!(touched(&at), ["threads"], "{at:?}");

    s.updated_ms = 2;
    let moved = CommitBatch {
        projection_ops: vec![ProjectionOp::UpsertThread(s.clone())],
        ..CommitBatch::default()
    };
    let at = frames_of(&w.store, moved).await;
    assert_eq!(
        touched(&at),
        ["threads", "threads_list", "threads_recent"],
        "{at:?}"
    );
    let list = w
        .store
        .thread_list(ThreadListQuery::default())
        .await
        .unwrap();
    assert_eq!(list.threads[0].updated_ms, 2);
    assert_eq!(list.threads[0].status, ThreadStatus::Running);

    s.pinned_ms = Some(5);
    let pinned = CommitBatch {
        projection_ops: vec![ProjectionOp::UpsertThread(s)],
        ..CommitBatch::default()
    };
    let at = frames_of(&w.store, pinned).await;
    assert_eq!(touched(&at), ["threads", "threads_pinned"], "{at:?}");
}

/// A command's commit (its event plus receipt) no longer pays for `events_op`, which no query
/// reads. `receipts_age` stays: the hourly prune needs it (tests/receipts_prune.rs).
#[tokio::test]
async fn a_command_commit_skips_the_dropped_index() {
    let mut w = warm().await;
    w.seq += 1;
    let op = OpId::new();
    let mut ev = env(
        w.thread,
        w.seq,
        Event::ThreadRenamed {
            title: "renamed".into(),
        },
    );
    ev.op_id = Some(op);
    let batch = CommitBatch {
        thread_id: Some(w.thread),
        events: vec![ev],
        receipt: Some(Receipt {
            principal_id: PrincipalId::new(),
            op_id: op,
            thread_id: Some(w.thread),
            result_seq: Some(Seq(w.seq)),
            ok: true,
            response: b"{}".to_vec(),
            at_ms: 10,
        }),
        ..CommitBatch::default()
    };
    let at = frames_of(&w.store, batch).await;
    eprintln!("command: {} frames {:?}", at.frames, at.by_btree);
    assert!(!touched(&at).contains(&"events_op"), "{at:?}");
    assert!(touched(&at).contains(&"receipts_age"), "{at:?}");
    assert!(at.frames <= 6, "{at:?}");
}

/// `item.completed` with its final row: the event, the row and its two keys.
#[tokio::test]
async fn an_item_completed_commit_stays_within_its_page_budget() {
    let mut w = warm().await;
    let a = ItemId::new();
    w.seq += 1;
    commit(
        &w.store,
        CommitBatch {
            thread_id: Some(w.thread),
            events: vec![started(w.thread, w.seq, a, w.ordinal)],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    let text = prose(600, 7);
    w.seq += 1;
    let (row, _) = finalize_item(w.thread, item(a, w.ordinal, &text), Seq(w.seq)).unwrap();
    let batch = CommitBatch {
        thread_id: Some(w.thread),
        events: vec![completed(w.thread, w.seq, a, text.len() as u64)],
        projection_ops: vec![ProjectionOp::PutItem(row)],
        ..CommitBatch::default()
    };
    let at = frames_of(&w.store, batch).await;
    eprintln!("item.completed: {} frames {:?}", at.frames, at.by_btree);
    assert!(at.frames <= 7, "{at:?}");
}
