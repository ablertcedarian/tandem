//! What the page size costs on the read side (docs/perf/store-write-amp.md). Smaller pages cut
//! the bytes every small commit writes; this reports what they do to the hot reads (snapshot,
//! history page, event replay, thread list, blob body) and the file size, for one thread of
//! 3,000 items and 50 sidebar threads. Report-only:
//!
//! ```sh
//! cargo test --release -p tandem-store --test page_size -- --ignored --nocapture
//! ```

mod common;

use std::time::{Duration, Instant};

use common::*;
use tandem_proto::*;
use tandem_store::*;

const ITEMS: u64 = 3_000;
const REPEAT: usize = 30;

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

async fn time<F, Fut, T>(f: F) -> Duration
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    f().await; // warm the cache
    let mut v = Vec::with_capacity(REPEAT);
    for _ in 0..REPEAT {
        let t = Instant::now();
        f().await;
        v.push(t.elapsed());
    }
    median(v)
}

/// Item text lengths: mostly short messages and tool output, some long answers, a few large
/// bodies that go to blobs.
fn text_len(ordinal: u64) -> usize {
    match ordinal % 20 {
        0 => 24 * 1024,
        1..=4 => 3_000,
        5..=9 => 900,
        _ => 200,
    }
}

#[tokio::test]
#[ignore = "report: run with --release -- --ignored --nocapture"]
async fn page_size_read_costs() {
    eprintln!("page  file KiB  snapshot  history  replay1k  threads  blob    (median of {REPEAT})");
    for page_size in [4096u32, 2048, 1024, 512] {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let path = dir.path().join("t.db");
        let store = Store::open(
            &path,
            StoreOptions {
                page_size,
                ..StoreOptions::default()
            },
        )
        .unwrap();
        for i in 0..50 {
            commit(&store, create_thread(ThreadId::new(), None, i))
                .await
                .unwrap();
        }
        let t = ThreadId::new();
        commit(&store, create_thread(t, None, 1_000)).await.unwrap();
        let mut seq = 1;
        let mut blob_item = None;
        for chunk in (0..ITEMS).collect::<Vec<_>>().chunks(100) {
            let mut batch = CommitBatch {
                thread_id: Some(t),
                ..CommitBatch::default()
            };
            for &ordinal in chunk {
                let a = ItemId::new();
                let text = prose(text_len(ordinal), ordinal);
                seq += 1;
                batch.events.push(started(t, seq, a, ordinal));
                seq += 1;
                batch.events.push(completed(t, seq, a, text.len() as u64));
                let (row, blob) = finalize_item(t, item(a, ordinal, &text), Seq(seq)).unwrap();
                if blob.is_some() {
                    blob_item = Some(a);
                }
                batch.projection_ops.push(ProjectionOp::PutItem(row));
                batch.blobs.extend(blob);
            }
            commit(&store, batch).await.unwrap();
        }
        store.checkpoint().await.unwrap();
        let file_kib = std::fs::metadata(&path).unwrap().len() / 1024;

        let snapshot = time(|| store.snapshot(t, SnapshotWindow::default())).await;
        let history = time(|| store.history(t, ITEMS / 2, 100)).await;
        let replay = time(|| store.events_after(t, Seq(seq - 1_000), 1_000, 4 << 20)).await;
        let threads = time(|| store.thread_list(ThreadListQuery::default())).await;
        let blob_item = blob_item.unwrap();
        let blob = time(|| store.item_text(blob_item, 0)).await;
        let snap = store
            .snapshot(t, SnapshotWindow::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap.head_seq, Seq(seq));
        assert_eq!(
            store
                .events_after(t, Seq(seq - 1_000), 1_000, 4 << 20)
                .await
                .unwrap()
                .events
                .len(),
            1_000
        );
        eprintln!(
            "{page_size:>4}  {file_kib:>8}  {:>8.2?}  {:>7.2?}  {:>8.2?}  {:>7.2?}  {:>6.2?}",
            snapshot, history, replay, threads, blob
        );
    }
}

/// A database created with 4 KiB pages keeps them when reopened with the 1 KiB default, and its
/// WAL size limit follows the real page size, not the default.
#[tokio::test]
async fn an_existing_database_keeps_its_page_size_and_wal_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let old = StoreOptions {
        page_size: 4096,
        ..StoreOptions::default()
    };
    drop(Store::open(&path, old).unwrap());

    let conn = rusqlite::Connection::open(&path).unwrap();
    configure(&conn, &StoreOptions::default()).unwrap();
    let page: u32 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    let limit: i64 = conn
        .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
        .unwrap();
    assert_eq!(page, 4096);
    assert_eq!(limit as u64, wal_size_limit(4096));

    let fresh = rusqlite::Connection::open(dir.path().join("new.db")).unwrap();
    configure(&fresh, &StoreOptions::default()).unwrap();
    let limit: i64 = fresh
        .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
        .unwrap();
    assert_eq!(limit as u64, wal_size_limit(PAGE_SIZE));
}
