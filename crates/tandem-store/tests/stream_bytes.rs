//! Write amplification and commit latency of streamed text (SPEC §0: ≤ 3 KB written per KB
//! streamed, WAL + checkpoint; §4.1: commit p99 ≤ 3 ms).
//!
//! Bytes are the `wchar` of the store's writer and checkpointer threads
//! (`/proc/self/task/<tid>/io`): every WAL frame and every page a checkpoint copies to the main
//! file. Per thread, so tests running in parallel in this process do not pollute the count. The
//! database lives under `CARGO_TARGET_TMPDIR` (a real disk; `/tmp` may be tmpfs).
#![cfg(target_os = "linux")]

mod common;

use std::time::{Duration, Instant};

use common::*;
use tandem_proto::*;
use tandem_store::*;

const TOTAL: usize = 200 * 1024;
const DELTA: usize = 100;

#[derive(Debug)]
struct Run {
    kb_per_kb: f64,
    commits: usize,
}

/// Streams `TOTAL` bytes in `DELTA`-byte deltas from a simulated harness emitting `rate` bytes
/// per second, flushing chunks when `policy` says so, then completes the item (body to a blob,
/// chunks deleted) and checkpoints.
async fn stream(rate: u64, policy: ChunkPolicy) -> Run {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let store = Store::open(dir.path().join("tandem.db"), StoreOptions::default()).unwrap();
    let (t, a) = (ThreadId::new(), ItemId::new());
    let mut first = create_thread(t, None, 1);
    first.events.push(started(t, 2, a, 0));
    commit(&store, first).await.unwrap();
    store.checkpoint().await.unwrap();
    let base = store.io_stats().expect("linux /proc io accounting");

    let text = prose(TOTAL, 11);
    let delta_time = Duration::from_secs_f64(DELTA as f64 / rate as f64);
    let mut commits = 0;
    let (mut sent, mut flushed) = (0, 0);
    let mut since_flush = Duration::ZERO;
    while sent < TOTAL {
        sent = (sent + DELTA).min(TOTAL);
        since_flush += delta_time;
        if sent < TOTAL && policy.due(sent - flushed, since_flush) {
            commit(
                &store,
                CommitBatch {
                    chunks: vec![ChunkWrite {
                        item_id: a,
                        offset: flushed as u64,
                        text: text[flushed..sent].into(),
                    }],
                    ..CommitBatch::default()
                },
            )
            .await
            .unwrap();
            commits += 1;
            flushed = sent;
            since_flush = Duration::ZERO;
        }
    }
    let (row, blob) = finalize_item(t, item(a, 0, &text), Seq(3)).unwrap();
    commit(
        &store,
        CommitBatch {
            thread_id: Some(t),
            events: vec![completed(t, 3, a, TOTAL as u64)],
            projection_ops: vec![ProjectionOp::PutItem(row)],
            blobs: blob.into_iter().collect(),
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    let ckpt = store.checkpoint().await.unwrap();
    assert!(
        !ckpt.busy && ckpt.checkpointed == ckpt.wal_frames,
        "{ckpt:?}"
    );
    assert!(store.item_chunks(a).await.unwrap().is_empty());
    assert_eq!(store.item_text(a, 0).await.unwrap().unwrap().text, text);

    let io = store.io_stats().unwrap();
    Run {
        kb_per_kb: (io.wchar - base.wchar) as f64 / TOTAL as f64,
        commits: commits + 1,
    }
}

fn percentile(sorted: &[Duration], p: usize) -> Duration {
    sorted[(sorted.len() * p).div_ceil(100).max(1) - 1]
}

#[tokio::test]
async fn streamed_text_stays_within_the_write_budget() {
    // The gate: streams from slow (400 B/s, ~100 tokens/s) to fast (4 KB/s, ~1,000 tokens/s)
    // flushed by the store's policy. Slow streams are where the age trigger cuts small chunks.
    let mut gated = Vec::new();
    for rate in [400, 1_000, 4_000] {
        let r = stream(rate, ChunkPolicy::default()).await;
        eprintln!(
            "gate: {rate:>5} B/s, ChunkPolicy::default(): {:.2} KB written per KB streamed, {} \
             commits",
            r.kb_per_kb, r.commits
        );
        gated.push((rate, r));
    }

    // Context, not gated: the bare SPEC cadence. Every commit rewrites at least one page, so
    // small frequent flushes are far over budget.
    let spec_viewed = ChunkPolicy {
        min_interval: Duration::from_secs(1),
        min_bytes: 0,
        max_age: Duration::MAX,
    };
    let spec_unviewed = ChunkPolicy {
        min_interval: Duration::from_millis(250),
        ..spec_viewed
    };
    for (name, rate, policy) in [
        ("spec 1 s", 400, spec_viewed),
        ("spec 1 s", 4_000, spec_viewed),
        ("spec 250 ms", 4_000, spec_unviewed),
    ] {
        let r = stream(rate, policy).await;
        eprintln!(
            "info: {rate:>5} B/s, {name:<12}: {:>5.2} KB/KB, {:>4} commits",
            r.kb_per_kb, r.commits
        );
    }

    for (rate, r) in gated {
        assert!(
            r.kb_per_kb <= 3.0,
            "{rate} B/s: {:.2} KB written per KB streamed (budget 3)",
            r.kb_per_kb
        );
    }
}

/// Reports commit latency over a realistic mix (item starts, 200-byte chunk flushes, item
/// finalizations), committed one at a time like a single busy actor.
#[tokio::test]
async fn commit_latency_report() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let store = Store::open(dir.path().join("tandem.db"), StoreOptions::default()).unwrap();
    let t = ThreadId::new();
    commit(&store, create_thread(t, None, 1)).await.unwrap();
    let mut seq = 1;
    let mut latencies = Vec::new();
    for ordinal in 0..100u64 {
        let a = ItemId::new();
        seq += 1;
        let mut batches = vec![CommitBatch {
            thread_id: Some(t),
            events: vec![started(t, seq, a, ordinal)],
            ..CommitBatch::default()
        }];
        let text = prose(4_000, ordinal);
        for (i, piece) in text.as_bytes().chunks(200).enumerate() {
            batches.push(CommitBatch {
                chunks: vec![ChunkWrite {
                    item_id: a,
                    offset: (i * 200) as u64,
                    text: String::from_utf8(piece.to_vec()).unwrap(),
                }],
                ..CommitBatch::default()
            });
        }
        seq += 1;
        let (row, blob) = finalize_item(t, item(a, ordinal, &text), Seq(seq)).unwrap();
        batches.push(CommitBatch {
            thread_id: Some(t),
            events: vec![completed(t, seq, a, text.len() as u64)],
            projection_ops: vec![ProjectionOp::PutItem(row)],
            blobs: blob.into_iter().collect(),
            ..CommitBatch::default()
        });
        for b in batches {
            let started_at = Instant::now();
            commit(&store, b).await.unwrap();
            latencies.push(started_at.elapsed());
        }
    }
    latencies.sort();
    eprintln!(
        "commit latency over {} commits: p50 {:?}, p99 {:?}, max {:?} (budget p99 3 ms; \
         unoptimized builds are slower)",
        latencies.len(),
        percentile(&latencies, 50),
        percentile(&latencies, 99),
        latencies.last().unwrap()
    );
    let snap = store
        .snapshot(t, SnapshotWindow::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snap.head_seq, Seq(seq));
    assert_eq!(snap.items.len(), 100);
}

/// Report-only sweep of `ChunkPolicy` size and age triggers against stream rate, for choosing
/// the durability window (docs/perf/store-write-amp.md):
/// `cargo test --release -p tandem-store --test stream_bytes -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "report: run with --release -- --ignored --nocapture"]
async fn chunk_policy_sweep() {
    eprintln!("min_bytes  max_age  |  400 B/s  1000 B/s  4000 B/s  (KB written per KB)");
    for min_bytes in [4 * 1024, 8 * 1024, 16 * 1024, 32 * 1024] {
        for max_age in [5, 10, 30] {
            let policy = ChunkPolicy {
                min_interval: Duration::from_secs(1),
                min_bytes,
                max_age: Duration::from_secs(max_age),
            };
            let mut row = format!("{:>6} KiB  {max_age:>5} s  |", min_bytes / 1024);
            for rate in [400, 1_000, 4_000] {
                row += &format!("  {:>7.2}", stream(rate, policy).await.kb_per_kb);
            }
            eprintln!("{row}");
        }
    }
}
