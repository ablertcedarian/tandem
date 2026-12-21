//! Crash-mid-stream recovery (SPEC §4.2): a daemon killed with SIGKILL while an item streams
//! must come back with the item's text restored from its chunks, up to at least every chunk
//! whose commit was acknowledged.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use common::*;
use tandem_proto::*;
use tandem_store::*;

const DB_ENV: &str = "TANDEM_CRASH_DB";
const THREAD_ENV: &str = "TANDEM_CRASH_THREAD";
const ITEM_ENV: &str = "TANDEM_CRASH_ITEM";

/// Chunk `i` of the streamed item; both processes derive the text from the index alone.
fn chunk_text(i: u64) -> String {
    prose(480, i)
}

/// The child half: streams chunks forever, acknowledging each committed one on stdout, until
/// the parent kills it. Ignored so it only runs when the parent asks for it.
#[tokio::test]
#[ignore = "child process of crash_mid_stream_restores_the_item"]
async fn crash_child_streams_until_killed() {
    let db = std::env::var(DB_ENV).expect("run by the parent test");
    let thread: ThreadId = std::env::var(THREAD_ENV).unwrap().parse().unwrap();
    let item: ItemId = std::env::var(ITEM_ENV).unwrap().parse().unwrap();
    let store = Store::open(&db, StoreOptions::default()).unwrap();
    let mut first = create_thread(thread, None, 1);
    first.events.push(started(thread, 2, item, 0));
    commit(&store, first).await.unwrap();

    let mut offset = 0u64;
    let mut stdout = std::io::stdout();
    let mut i = 0u64;
    loop {
        let text = chunk_text(i);
        let len = text.len() as u64;
        commit(
            &store,
            CommitBatch {
                chunks: vec![ChunkWrite {
                    item_id: item,
                    offset,
                    text,
                }],
                ..CommitBatch::default()
            },
        )
        .await
        .unwrap();
        offset += len;
        i += 1;
        writeln!(stdout, "COMMITTED {offset}").unwrap();
        stdout.flush().unwrap();
    }
}

#[tokio::test]
async fn crash_mid_stream_restores_the_item() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tandem.db");
    let (thread, item) = (ThreadId::new(), ItemId::new());
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "crash_child_streams_until_killed",
            "--ignored",
            "--nocapture",
        ])
        .env(DB_ENV, &db)
        .env(THREAD_ENV, thread.to_string())
        .env(ITEM_ENV, item.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut acked = 0u64;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut commits = 0;
    while commits < 200 {
        let line = lines
            .next()
            .expect("child exited before streaming")
            .unwrap();
        if let Some(n) = line.strip_prefix("COMMITTED ") {
            acked = n.parse().unwrap();
            commits += 1;
        }
    }
    // SIGKILL: no destructors, no clean close of the database, likely mid-transaction.
    child.kill().unwrap();
    child.wait().unwrap();

    let store = Store::open(&db, StoreOptions::default()).unwrap();
    let restored = store.in_progress_items(thread).await.unwrap();
    assert_eq!(restored.len(), 1, "the streaming item survives the crash");
    let restored = &restored[0];
    assert_eq!(restored.item_id, item);
    assert_eq!(restored.status, ItemStatus::InProgress);
    assert!(
        restored.text_len >= acked,
        "lost acknowledged text: {} < {acked}",
        restored.text_len
    );
    let mut expected = String::new();
    let mut i = 0;
    while expected.len() < restored.text.len() {
        expected.push_str(&chunk_text(i));
        i += 1;
    }
    assert_eq!(
        restored.text, expected,
        "restored text is an exact chunk prefix"
    );

    // Reconnecting clients truncate to this persisted length.
    let slice = store.item_text(item, 0).await.unwrap().unwrap();
    assert_eq!(slice.text_len, restored.text_len);
    assert!(!slice.complete);

    // The restarted actor settles the item; its chunks go away with the final write.
    let mut done = restored.clone();
    done.status = ItemStatus::Interrupted;
    let (row, blob) = finalize_item(thread, done, Seq(3)).unwrap();
    commit(
        &store,
        CommitBatch {
            thread_id: Some(thread),
            events: vec![env(
                thread,
                3,
                Event::ItemCompleted {
                    item_id: item,
                    status: ItemStatus::Interrupted,
                    text_len: restored.text_len,
                },
            )],
            projection_ops: vec![ProjectionOp::PutItem(row)],
            blobs: blob.into_iter().collect(),
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    assert!(store.in_progress_items(thread).await.unwrap().is_empty());
    assert!(store.item_chunks(item).await.unwrap().is_empty());
    let settled = store.item_text(item, 0).await.unwrap().unwrap();
    assert_eq!(settled.text, restored.text);
    assert!(settled.complete);
}
