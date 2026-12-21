//! Migration 0010: runs keep their turn logs, and a rewind takes items and runs off the timeline
//! without their events reading as in-progress items afterwards.

mod common;

use common::*;
use serde_json::json;
use tandem_proto::*;
use tandem_store::*;

fn run(thread_id: ThreadId, ordinal: u64) -> RunRow {
    RunRow {
        run_id: RunId::new(),
        thread_id,
        ordinal,
        account_id: None,
        initiator: None,
        effective_mode: RuntimeMode::ApprovalRequired,
        started_ms: 1,
        ended_ms: Some(2),
        outcome: Some(RunOutcome::Completed),
        usage: None,
    }
}

#[tokio::test]
async fn rewind_drops_items_runs_and_their_in_progress_ghosts() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("tandem.db"), StoreOptions::default()).unwrap();
    let t = ThreadId::new();
    commit(&store, create_thread(t, None, 1)).await.unwrap();

    // Two turns: user 0, reply 1, user 2, reply 3.
    let ids: Vec<ItemId> = (0..4).map(|_| ItemId::new()).collect();
    let runs = [run(t, 0), run(t, 2)];
    let mut events = Vec::new();
    let mut ops: Vec<ProjectionOp> = runs.iter().cloned().map(ProjectionOp::UpsertRun).collect();
    for (i, id) in ids.iter().enumerate() {
        let seq = 2 + 2 * i as u64;
        events.push(started(t, seq, *id, i as u64));
        events.push(completed(t, seq + 1, *id, 1));
        ops.push(ProjectionOp::PutItem(ItemRow {
            thread_id: t,
            item: item(*id, i as u64, "x"),
            last_seq: Seq(seq + 1),
            body_blob: None,
        }));
    }
    let log = json!({"session": "s1", "native_turns": ["t1"]});
    ops.push(ProjectionOp::SetRunTurns {
        run_id: runs[0].run_id,
        turn_log: log.clone(),
    });
    let batch = CommitBatch {
        thread_id: Some(t),
        events,
        projection_ops: ops,
        ..CommitBatch::default()
    };
    commit(&store, batch).await.unwrap();

    let natives = store.run_natives(t).await.unwrap();
    assert_eq!(natives[0].turn_log, Some(log));
    assert_eq!(natives[1].turn_log, None, "never logged");
    let found = store.item(t, ids[2]).await.unwrap().unwrap();
    assert_eq!(found.item.ordinal, 2);
    assert!(store.item(ThreadId::new(), ids[2]).await.unwrap().is_none());

    let batch = CommitBatch {
        thread_id: Some(t),
        events: vec![env(
            t,
            10,
            Event::ThreadRewound {
                item_id: ids[2],
                ordinal: 2,
            },
        )],
        projection_ops: vec![ProjectionOp::Rewind {
            thread_id: t,
            from_ordinal: 2,
        }],
        ..CommitBatch::default()
    };
    commit(&store, batch).await.unwrap();

    let snap = store
        .snapshot(t, SnapshotWindow::default())
        .await
        .unwrap()
        .unwrap();
    let kept: Vec<_> = snap.items.iter().map(|i| i.item_id).collect();
    assert_eq!(kept, ids[..2]);
    assert_eq!(store.run_natives(t).await.unwrap().len(), 1);
    assert!(store.item(t, ids[2]).await.unwrap().is_none());
    // Their `item.started` events are still in the log, but not in progress.
    assert!(store.in_progress_items(t).await.unwrap().is_empty());

    // The freed ordinals take new items and runs.
    let again = ItemId::new();
    let batch = CommitBatch {
        thread_id: Some(t),
        events: vec![started(t, 11, again, 2), completed(t, 12, again, 1)],
        projection_ops: vec![
            ProjectionOp::UpsertRun(run(t, 2)),
            ProjectionOp::PutItem(ItemRow {
                thread_id: t,
                item: item(again, 2, "y"),
                last_seq: Seq(12),
                body_blob: None,
            }),
        ],
        ..CommitBatch::default()
    };
    commit(&store, batch).await.unwrap();
    let snap = store
        .snapshot(t, SnapshotWindow::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snap.items.last().unwrap().item_id, again);
}
