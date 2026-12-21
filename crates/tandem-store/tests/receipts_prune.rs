//! The hourly receipt prune (`ProjectionOp::PruneReceipts`) runs on the writer thread inside a
//! normal group commit, so its cost is added to every batch committed with it. These tests time
//! it against a day of receipts (docs/perf/store-write-amp.md, change 4).

mod common;

use std::time::{Duration, Instant};

use common::*;
use rusqlite::{Connection, params};
use tandem_store::*;

const HOUR_MS: u64 = 3_600_000;
const NOW_MS: u64 = 100 * 24 * HOUR_MS;

/// A store holding `rows` receipts spread evenly over the last 25 hours (so one hour's worth is
/// past a 24 h cutoff), each with a `response_len`-byte reply.
fn seeded(rows: u64, response_len: usize, age_index: bool) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("t.db");
    drop(Store::open(&path, StoreOptions::default()).unwrap());
    let mut conn = Connection::open(&path).unwrap();
    let tx = conn.transaction().unwrap();
    {
        let mut insert = tx
            .prepare(
                "INSERT INTO receipts(principal_id, op_id, thread_id, result_seq, status, response, \
                 at_ms) VALUES (?1, ?2, NULL, ?3, 0, ?4, ?5)",
            )
            .unwrap();
        let principals: Vec<[u8; 16]> = (0..4u8).map(|i| [i; 16]).collect();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..rows {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut op = [0u8; 16];
            op[..8].copy_from_slice(&x.to_le_bytes());
            op[8..].copy_from_slice(&i.to_le_bytes());
            let response = vec![(i % 251) as u8; response_len];
            let at = NOW_MS - 25 * HOUR_MS + i * 25 * HOUR_MS / rows;
            insert
                .execute(params![
                    &principals[(i % 4) as usize][..],
                    &op[..],
                    i as i64,
                    response,
                    at as i64
                ])
                .unwrap();
        }
    }
    if !age_index {
        tx.execute_batch("DROP INDEX receipts_age").unwrap();
    }
    tx.commit().unwrap();
    drop(conn);
    let store = Store::open(&path, StoreOptions::default()).unwrap();
    (dir, store)
}

async fn count(store: &Store) -> u64 {
    let conn = Connection::open(store.path()).unwrap();
    conn.query_row("SELECT count(*) FROM receipts", [], |r| r.get::<_, i64>(0))
        .unwrap() as u64
}

/// Times one prune commit with `before_ms` at `cutoff`, and returns rows deleted.
async fn prune(store: &Store, cutoff: u64) -> (Duration, u64) {
    let before = count(store).await;
    let started = Instant::now();
    commit(
        store,
        CommitBatch {
            projection_ops: vec![ProjectionOp::PruneReceipts { before_ms: cutoff }],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    let took = started.elapsed();
    (took, before - count(store).await)
}

#[tokio::test]
async fn prune_deletes_exactly_the_expired_receipts() {
    let (_dir, store) = seeded(2_400, 64, true);
    let (_, deleted) = prune(&store, NOW_MS - 24 * HOUR_MS).await;
    assert_eq!(deleted, 96, "one hour of 25");
    let (_, again) = prune(&store, NOW_MS - 24 * HOUR_MS).await;
    assert_eq!(again, 0);
}

/// Report: prune latency at one day of receipts.
/// `cargo test --release -p tandem-store --test receipts_prune -- --ignored --nocapture`
#[tokio::test]
#[ignore = "report: run with --release -- --ignored --nocapture"]
async fn prune_latency_report() {
    for age_index in [true, false] {
        for rows in [10_000u64, 100_000] {
            let (_dir, store) = seeded(rows, 200, age_index);
            // The first prune deletes one hour's worth, as the daemon's hourly run does; the
            // next ones find nothing, which is what the scan costs on its own.
            let (t, d) = prune(&store, NOW_MS - 24 * HOUR_MS).await;
            let mut empty = Vec::new();
            for _ in 0..5 {
                empty.push(prune(&store, NOW_MS - 24 * HOUR_MS).await.0);
            }
            empty.sort();
            eprintln!(
                "receipts_age {}: {rows:>7} receipts: prune deleting {d} rows {t:?}; deleting \
                 none median {:?}",
                if age_index { "kept   " } else { "dropped" },
                empty[2]
            );
        }
    }
}
