mod common;

use common::*;
use serde_json::json;
use tandem_proto::*;
use tandem_store::*;

fn open(dir: &tempfile::TempDir) -> Store {
    Store::open(dir.path().join("tandem.db"), StoreOptions::default()).unwrap()
}

#[tokio::test]
async fn thread_lifecycle_round_trips_through_readers() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let t = ThreadId::new();
    let out = commit(&store, create_thread(t, None, 10)).await.unwrap();
    assert_eq!(out.head_seq, Some(Seq(1)));

    // A user message completes at once.
    let user = ItemId::new();
    let mut user_item = item(user, 0, "hello");
    user_item.kind = ItemKind::UserMessage;
    commit(
        &store,
        CommitBatch {
            thread_id: Some(t),
            events: vec![env(
                t,
                2,
                Event::MessageUser {
                    item_id: user,
                    input: TurnInput {
                        text: "hello".into(),
                        attachments: vec![],
                    },
                },
            )],
            projection_ops: vec![ProjectionOp::PutItem(ItemRow {
                thread_id: t,
                item: user_item.clone(),
                last_seq: Seq(2),
                body_blob: None,
            })],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();

    // An assistant item streams through chunks, then is written once.
    let a = ItemId::new();
    commit(
        &store,
        CommitBatch {
            thread_id: Some(t),
            events: vec![started(t, 3, a, 1)],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    for (offset, text) in [(0, "Hi "), (3, "there, "), (10, "friend")] {
        commit(
            &store,
            CommitBatch {
                chunks: vec![ChunkWrite {
                    item_id: a,
                    offset,
                    text: text.into(),
                }],
                ..CommitBatch::default()
            },
        )
        .await
        .unwrap();
    }
    let partial = store.item_text(a, 3).await.unwrap().unwrap();
    assert_eq!(partial.text, "there, friend");
    assert_eq!(partial.text_len, 16);
    assert!(!partial.complete);

    let (row, blob) = finalize_item(t, item(a, 1, "Hi there, friend"), Seq(4)).unwrap();
    assert!(blob.is_none());
    let out = commit(
        &store,
        CommitBatch {
            thread_id: Some(t),
            events: vec![completed(t, 4, a, 16)],
            projection_ops: vec![ProjectionOp::PutItem(row)],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(out.head_seq, Some(Seq(4)));
    assert!(store.item_chunks(a).await.unwrap().is_empty());
    let full = store.item_text(a, 0).await.unwrap().unwrap();
    assert_eq!(full.text, "Hi there, friend");
    assert!(full.complete);

    let snap = store
        .snapshot(t, SnapshotWindow::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snap.head_seq, Seq(4));
    assert_eq!(snap.thread.head_seq, Seq(4));
    assert_eq!(snap.thread.selection, selection());
    assert_eq!(snap.items.len(), 2);
    assert_eq!(snap.items[0], user_item);
    assert_eq!(snap.items[1].text, "Hi there, friend");
    assert!(!snap.has_more_before);

    let page = store.events_after(t, Seq(1), 2, usize::MAX).await.unwrap();
    assert_eq!(
        page.events.iter().map(|e| e.seq.0).collect::<Vec<_>>(),
        [2, 3]
    );
    assert!(page.more);
    let page = store.events_after(t, Seq(3), 10, usize::MAX).await.unwrap();
    assert_eq!(page.events.len(), 1);
    assert!(!page.more);
    // The byte bound still returns one event so a reader always makes progress.
    let page = store.events_after(t, Seq(0), 10, 1).await.unwrap();
    assert_eq!(page.events.len(), 1);
    assert!(page.more);
    assert!(store.in_progress_items(t).await.unwrap().is_empty());
}

#[tokio::test]
async fn snapshot_window_and_history_page_backwards() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let t = ThreadId::new();
    commit(&store, create_thread(t, None, 1)).await.unwrap();
    let ops = (0..10)
        .map(|i| {
            ProjectionOp::PutItem(ItemRow {
                thread_id: t,
                item: item(ItemId::new(), i, &format!("item {i}")),
                last_seq: Seq(1),
                body_blob: None,
            })
        })
        .collect();
    commit(
        &store,
        CommitBatch {
            projection_ops: ops,
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();

    let window = SnapshotWindow {
        max_items: 4,
        max_bytes: u64::MAX,
    };
    let snap = store.snapshot(t, window).await.unwrap().unwrap();
    let ordinals = |items: &[ItemSnapshot]| items.iter().map(|i| i.ordinal).collect::<Vec<_>>();
    assert_eq!(ordinals(&snap.items), [6, 7, 8, 9]);
    assert!(snap.has_more_before);

    let (older, more) = store.history(t, 6, 4).await.unwrap();
    assert_eq!(ordinals(&older), [2, 3, 4, 5]);
    assert!(more);
    let (oldest, more) = store.history(t, 2, 4).await.unwrap();
    assert_eq!(ordinals(&oldest), [0, 1]);
    assert!(!more);

    // The byte bound cuts the window too ("item N" is 6 bytes).
    let window = SnapshotWindow {
        max_items: 100,
        max_bytes: 12,
    };
    let snap = store.snapshot(t, window).await.unwrap().unwrap();
    assert_eq!(ordinals(&snap.items), [8, 9]);
    assert!(snap.has_more_before);
}

#[tokio::test]
async fn bad_batches_fail_alone_inside_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let (t1, t2) = (ThreadId::new(), ThreadId::new());
    // Queued back to back without awaiting, so they share group transactions.
    let good1 = store.commit(create_thread(t1, None, 1));
    let gap = store.commit(CommitBatch {
        thread_id: Some(t1),
        events: vec![env(t1, 5, Event::ThreadRenamed { title: "x".into() })],
        ..CommitBatch::default()
    });
    let mixed = store.commit(CommitBatch {
        thread_id: Some(t1),
        events: vec![env(t2, 2, Event::ThreadRenamed { title: "x".into() })],
        ..CommitBatch::default()
    });
    let orphan = store.commit(CommitBatch {
        events: vec![env(t2, 1, Event::ThreadDeleted)],
        ..CommitBatch::default()
    });
    let good2 = store.commit(create_thread(t2, None, 2));

    assert!(good1.await.unwrap().is_ok());
    assert!(matches!(
        gap.await.unwrap(),
        Err(StoreError::SeqGap {
            expected: 2,
            got: 5,
            ..
        })
    ));
    assert!(matches!(mixed.await.unwrap(), Err(StoreError::Invalid(_))));
    assert!(matches!(orphan.await.unwrap(), Err(StoreError::Invalid(_))));
    assert_eq!(good2.await.unwrap().unwrap().head_seq, Some(Seq(1)));

    let events = store
        .events_after(t1, Seq(0), 100, usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        events.events.len(),
        1,
        "the failed batch left nothing behind"
    );
}

#[tokio::test]
async fn receipts_make_resent_ops_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let principal = PrincipalId::new();
    let op = OpId::new();
    let t = ThreadId::new();
    let batch = |at_ms| {
        let mut b = create_thread(t, None, 1);
        b.events[0].op_id = Some(op);
        b.receipt = Some(Receipt {
            principal_id: principal,
            op_id: op,
            thread_id: Some(t),
            result_seq: Some(Seq(1)),
            ok: true,
            response: b"{\"type\":\"thread\"}".to_vec(),
            at_ms,
        });
        b
    };
    {
        let store = open(&dir);
        commit(&store, batch(100)).await.unwrap();
        let stored = store.receipt(principal, op).await.unwrap().unwrap();
        assert_eq!(stored.response, b"{\"type\":\"thread\"}");
        assert_eq!(stored.result_seq, Some(Seq(1)));
        assert!(stored.ok);

        // Same op again, even with seqs that would otherwise be valid: refused with the
        // original receipt, nothing written.
        let mut again = batch(200);
        again.events[0].seq = Seq(2);
        let Err(StoreError::DuplicateOp(dup)) = commit(&store, again).await else {
            panic!("resent op was applied");
        };
        assert_eq!(*dup, stored);
        // Another principal's op with the same id is independent.
        let mut other = batch(300);
        other.events[0].seq = Seq(2);
        other.receipt.as_mut().unwrap().principal_id = PrincipalId::new();
        commit(&store, other).await.unwrap();
    }
    // Receipts are durable: a restarted daemon still dedups.
    let store = open(&dir);
    let mut again = batch(400);
    again.events[0].seq = Seq(3);
    assert!(matches!(
        commit(&store, again).await,
        Err(StoreError::DuplicateOp(_))
    ));
    let events = store
        .events_after(t, Seq(0), 100, usize::MAX)
        .await
        .unwrap();
    assert_eq!(events.events.len(), 2);

    commit(
        &store,
        CommitBatch {
            projection_ops: vec![ProjectionOp::PruneReceipts { before_ms: 150 }],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    assert!(store.receipt(principal, op).await.unwrap().is_none());
}

#[tokio::test]
async fn concurrent_commits_share_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let threads: Vec<_> = (0..50).map(|_| ThreadId::new()).collect();
    let mut tasks = Vec::new();
    for &t in &threads {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            commit(&store, create_thread(t, None, 1)).await.unwrap();
            for seq in 2..=20 {
                commit(
                    &store,
                    CommitBatch {
                        thread_id: Some(t),
                        events: vec![env(
                            t,
                            seq,
                            Event::ThreadPinned {
                                pinned: seq % 2 == 0,
                            },
                        )],
                        ..CommitBatch::default()
                    },
                )
                .await
                .unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let stats = store.stats();
    assert_eq!(stats.batches, 50 * 20);
    assert!(
        stats.groups < stats.batches,
        "no grouping happened: {stats:?}"
    );
    assert!(stats.groups * 64 >= stats.batches);
    for t in threads {
        let snap = store
            .snapshot(t, SnapshotWindow::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap.head_seq, Seq(20));
    }
}

#[tokio::test]
async fn large_bodies_live_in_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let t = ThreadId::new();
    commit(&store, create_thread(t, None, 1)).await.unwrap();
    let a = ItemId::new();
    let body = format!("é{}", prose(100_000, 7));
    commit(
        &store,
        CommitBatch {
            chunks: vec![ChunkWrite {
                item_id: a,
                offset: 0,
                text: body[..1000].into(),
            }],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    let (row, blob) = tokio::task::spawn_blocking({
        let body = body.clone();
        move || finalize_item(t, item(a, 0, &body), Seq(1)).unwrap()
    })
    .await
    .unwrap();
    let blob = blob.expect("large body goes to a blob");
    assert!(row.item.text.is_empty());
    assert!(blob.zstd.len() < body.len() / 2, "prose should compress");
    commit(
        &store,
        CommitBatch {
            projection_ops: vec![ProjectionOp::PutItem(row)],
            blobs: vec![blob.clone()],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    assert!(store.item_chunks(a).await.unwrap().is_empty());

    let snap = store
        .snapshot(t, SnapshotWindow::default())
        .await
        .unwrap()
        .unwrap();
    let shown = &snap.items[0];
    assert_eq!(shown.text_len, body.len() as u64);
    assert!(shown.text.len() <= 4096 && body.starts_with(&shown.text));
    assert!(shown.text.len() > 4000);

    let tail = store.item_text(a, 90_000).await.unwrap().unwrap();
    assert_eq!(tail.text, body[90_000..]);
    assert!(tail.complete);
    // Byte 1 is inside "é".
    assert!(matches!(
        store.item_text(a, 1).await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(
        store.blob_get(blob.hash).await.unwrap().unwrap(),
        body.as_bytes()
    );
}

#[tokio::test]
async fn blob_put_is_content_addressed() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let raw = prose(50_000, 3).into_bytes();
    let r1 = store.blob_put(raw.clone()).await.unwrap();
    let r2 = store.blob_put(raw.clone()).await.unwrap();
    assert_eq!(r1, r2);
    assert_eq!(r1.size, 50_000);
    let hash = prepare_blob(&raw).unwrap().hash;
    assert_eq!(r1.sha256, hex(&hash));
    assert_eq!(store.blob_get(hash).await.unwrap().unwrap(), raw);
    assert!(store.blob_get([0; 32]).await.unwrap().is_none());
}

/// A large upload goes to a file next to the database, written before its (tiny) row commits:
/// the shared writer never spends a multi-megabyte transaction on it, and the WAL does not
/// carry (then checkpoint) the bytes.
#[tokio::test]
async fn large_blobs_are_stored_as_files_off_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tandem.db");
    let store = open(&dir);
    // Incompressible, like most uploads.
    let mut raw = vec![0u8; tandem_store::FILE_BLOB_MIN + 12_345];
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for b in &mut raw {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    let wal = || std::fs::metadata(db.with_extension("db-wal")).map_or(0, |m| m.len());
    let before = wal();
    let r = store.blob_put(raw.clone()).await.unwrap();
    let hash = prepare_blob(&raw).unwrap().hash;
    assert_eq!(r.sha256, hex(&hash));
    let file = tandem_store::blob_file(&tandem_store::blob_dir(&db), &hash);
    assert!(file.exists(), "{}", file.display());
    assert!(
        wal().saturating_sub(before) < 64 * 1024,
        "the blob went through the WAL: {} bytes",
        wal().saturating_sub(before)
    );
    assert_eq!(store.blob_size(hash).await.unwrap(), Some(raw.len() as u64));
    assert_eq!(store.blob_get(hash).await.unwrap().unwrap(), raw);
    // Again: content-addressed, same file.
    assert_eq!(store.blob_put(raw.clone()).await.unwrap(), r);
    // Below the threshold it stays a row.
    let small = prose(50_000, 9).into_bytes();
    let h2 = prepare_blob(&small).unwrap().hash;
    store.blob_put(small.clone()).await.unwrap();
    assert!(!tandem_store::blob_file(&tandem_store::blob_dir(&db), &h2).exists());
    assert_eq!(store.blob_get(h2).await.unwrap().unwrap(), small);
    // Survives a reopen.
    drop(store);
    let store = open(&dir);
    assert_eq!(store.blob_get(hash).await.unwrap().unwrap(), raw);
}

/// Concurrent uploads of the same large content (one file attached twice, two clients) each
/// write their own temp file: none fails, none sees a half-written frame, and the blob reads
/// back whole. They used to share one temp path, so a second writer truncated the file the
/// first had just renamed into place, and its own rename then failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_puts_of_one_large_blob_all_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tandem.db");
    let store = open(&dir);
    for round in 0..4u64 {
        let mut raw = vec![0u8; tandem_store::FILE_BLOB_MIN * 2 + 777];
        let mut x = 0x2545_f491_4f6c_dd1du64 ^ round;
        for b in &mut raw {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let raw = std::sync::Arc::new(raw);
        let puts: Vec<_> = (0..8)
            .map(|_| {
                let (store, raw) = (store.clone(), raw.clone());
                tokio::spawn(async move { store.blob_put(raw.to_vec()).await })
            })
            .collect();
        let hash = prepare_blob(&raw).unwrap().hash;
        for p in puts {
            let r = p.await.unwrap().expect("concurrent blob_put");
            assert_eq!(r.sha256, hex(&hash));
            // Whatever any writer is doing, the stored blob decodes whole.
            assert_eq!(store.blob_get(hash).await.unwrap().unwrap(), *raw);
        }
    }
    // No temp files left behind.
    let left: Vec<_> = std::fs::read_dir(tandem_store::blob_dir(&db))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// Temp files a crash left in the blob directory are removed when the store opens.
#[tokio::test]
async fn open_sweeps_stale_blob_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tandem.db");
    drop(open(&dir));
    let blobs = tandem_store::blob_dir(&db);
    std::fs::create_dir_all(&blobs).unwrap();
    let stale = blobs.join(".0011223344556677.999.0.tmp");
    std::fs::write(&stale, b"half a frame").unwrap();
    let _store = open(&dir);
    assert!(!stale.exists());
}

#[tokio::test]
async fn thread_list_pages_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let project = ProjectId::new();
    let mut ops = Vec::new();
    let mut in_project = Vec::new();
    for i in 0..7u64 {
        let t = ThreadId::new();
        // Two share an updated_ms, to exercise the tie-break.
        let mut s = summary(t, Some(project), 100 + i.min(4));
        if i == 6 {
            s.archived_ms = Some(500);
        }
        ops.push(ProjectionOp::UpsertThread(s));
        in_project.push(t);
    }
    let scratch = ThreadId::new();
    ops.push(ProjectionOp::UpsertThread(summary(scratch, None, 1_000)));
    let deleted = ThreadId::new();
    ops.push(ProjectionOp::UpsertThread(summary(
        deleted,
        Some(project),
        2_000,
    )));
    ops.push(ProjectionOp::DeleteThread {
        thread_id: deleted,
        at_ms: 2_001,
    });
    commit(
        &store,
        CommitBatch {
            projection_ops: ops,
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();

    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .thread_list(ThreadListQuery {
                project_id: Some(project),
                include_archived: false,
                cursor: cursor.clone(),
                limit: 2,
            })
            .await
            .unwrap();
        assert!(page.threads.len() <= 2);
        seen.extend(page.threads.iter().map(|t| (t.updated_ms, t.thread_id)));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let ids: Vec<_> = seen.iter().map(|(_, t)| *t).collect();
    let mut expected: Vec<_> = in_project[..6].to_vec();
    expected.reverse();
    // Inserted in rowid order; equal updated_ms (indexes 4 and 5) keep ascending rowid.
    expected.swap(0, 1);
    assert_eq!(ids, expected);

    let all = store
        .thread_list(ThreadListQuery {
            include_archived: true,
            limit: 100,
            ..ThreadListQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(all.threads.len(), 8);
    assert_eq!(all.threads[0].thread_id, scratch);
    assert!(all.threads.iter().all(|t| t.thread_id != deleted));
    assert!(all.next_cursor.is_none());

    assert!(matches!(
        store
            .thread_list(ThreadListQuery {
                cursor: Some("nope".into()),
                ..ThreadListQuery::default()
            })
            .await,
        Err(StoreError::Invalid(_))
    ));
}

#[tokio::test]
async fn outbox_retires_process_bound_effects_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let t = ThreadId::new();
    let effect = |id: u8, process_bound| EffectRow {
        effect_id: [id; 16],
        thread_id: t,
        kind: 7,
        process_bound,
        available_ms: 10,
        payload: vec![id],
    };
    {
        let store = open(&dir);
        commit(
            &store,
            CommitBatch {
                effects: vec![effect(1, true), effect(2, false), effect(3, false)],
                ..CommitBatch::default()
            },
        )
        .await
        .unwrap();
        assert!(store.ready_effects(5, 10).await.unwrap().is_empty());
        assert_eq!(store.ready_effects(10, 10).await.unwrap().len(), 3);
    }
    let store = open(&dir);
    let ready = store.ready_effects(10, 10).await.unwrap();
    assert_eq!(ready, vec![effect(2, false), effect(3, false)]);

    commit(
        &store,
        CommitBatch {
            projection_ops: vec![
                ProjectionOp::EffectDone { effect_id: [2; 16] },
                ProjectionOp::EffectRetry {
                    effect_id: [3; 16],
                    available_ms: 50,
                },
            ],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    assert!(store.ready_effects(49, 10).await.unwrap().is_empty());
    let retried = store.ready_effects(50, 10).await.unwrap();
    assert_eq!(retried.len(), 1);
    assert_eq!(retried[0].effect_id, [3; 16]);
}

#[tokio::test]
async fn settings_are_scoped_and_clearable() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let project = ProjectId::new();
    let set = |scope: SettingsScope, key: &str, value: Option<serde_json::Value>| {
        ProjectionOp::SetSetting {
            scope,
            key: key.into(),
            value,
            at_ms: 1,
        }
    };
    commit(
        &store,
        CommitBatch {
            projection_ops: vec![
                set(SettingsScope::Daemon, "ui.theme", Some(json!("dark"))),
                set(
                    SettingsScope::Daemon,
                    "turn.mode",
                    Some(json!({"a": [1, 2]})),
                ),
                set(
                    SettingsScope::Project {
                        project_id: project,
                    },
                    "ui.theme",
                    Some(json!("light")),
                ),
            ],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    let daemon = store.settings(SettingsScope::Daemon).await.unwrap();
    assert_eq!(daemon.len(), 2);
    assert_eq!(daemon["turn.mode"], json!({"a": [1, 2]}));
    let proj = store
        .settings(SettingsScope::Project {
            project_id: project,
        })
        .await
        .unwrap();
    assert_eq!(proj["ui.theme"], json!("light"));

    commit(
        &store,
        CommitBatch {
            projection_ops: vec![set(SettingsScope::Daemon, "ui.theme", None)],
            ..CommitBatch::default()
        },
    )
    .await
    .unwrap();
    let daemon = store.settings(SettingsScope::Daemon).await.unwrap();
    assert_eq!(daemon.keys().collect::<Vec<_>>(), ["turn.mode"]);
}

#[tokio::test]
async fn principal_rejoining_revives_its_membership() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tandem.db");
    let store = Store::open(&path, StoreOptions::default()).unwrap();
    let (t, p) = (ThreadId::new(), PrincipalId::new());
    let member = |member_id| MemberRow {
        member_id,
        thread_id: t,
        principal_id: p,
        role: Role::Viewer,
        joined_ms: 1,
    };
    let first = MemberId::new();
    let second = MemberId::new();
    for ops in [
        vec![ProjectionOp::UpsertMember(member(first))],
        vec![ProjectionOp::RemoveMember {
            member_id: first,
            at_ms: 2,
        }],
        vec![ProjectionOp::UpsertMember(MemberRow {
            role: Role::Driver,
            ..member(second)
        })],
    ] {
        commit(
            &store,
            CommitBatch {
                projection_ops: ops,
                ..CommitBatch::default()
            },
        )
        .await
        .unwrap();
    }
    drop(store);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let rows: Vec<(Vec<u8>, i64, Option<i64>)> = conn
        .prepare("SELECT member_id, role, removed_ms FROM members")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows, vec![(second.to_bytes().to_vec(), 2, None)]);
}

/// Back-to-back commits keep every PASSIVE checkpoint from finishing; without escalating, the
/// WAL never restarts and grows without bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wal_stays_bounded_under_steady_commits() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let item = ItemId::new();
    let text = "x".repeat(3000);
    let wal = store.path().with_extension("db-wal");
    // ~4 frames per commit: 16,000 frames unbounded.
    let mut peak_frames = 0;
    let mut peak_bytes = 0;
    for i in 0..4000u64 {
        store
            .commit(CommitBatch {
                chunks: vec![ChunkWrite {
                    item_id: item,
                    offset: i * 3000,
                    text: text.clone(),
                }],
                ..CommitBatch::default()
            })
            .await
            .unwrap()
            .unwrap();
        peak_frames = peak_frames.max(store.stats().wal_frames);
        peak_bytes = peak_bytes.max(std::fs::metadata(&wal).unwrap().len());
    }
    eprintln!(
        "peak wal frames {peak_frames}, peak wal file {} KiB, checkpoints {}",
        peak_bytes / 1024,
        store.stats().checkpoints
    );
    // Escalation starts at 4x CHECKPOINT_PAGES; commits keep landing while it runs. On an
    // idle box the peak is ~4,600 frames; under heavy CPU contention (load 70 on 16 cores) it
    // reached ~7,600, so the bound is 2x the escalation point, still half the unbounded 16,000.
    assert!(
        peak_frames < 2 * RESTART_PAGES,
        "wal reached {peak_frames} frames"
    );
    assert!(
        peak_bytes <= 2 * wal_size_limit(PAGE_SIZE),
        "wal file reached {peak_bytes} bytes"
    );
}

#[tokio::test]
async fn accounts_round_trip_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let a = AccountRow {
        info: AccountInfo {
            account_id: AccountId::from_parts(1, [1; 10]),
            harness: HarnessRef {
                kind: HarnessKind::Claude,
                agent: None,
            },
            label: "Work".into(),
            kind: AccountKind::Subscription,
            auth: AuthState::SignedIn,
            identity: Some("org-1".into()),
            is_default: false,
        },
        home: Some("/state/tandem/claude/a".into()),
        created_ms: 5,
    };
    let mut b = a.clone();
    b.info.account_id = AccountId::from_parts(2, [2; 10]);
    b.info.harness = HarnessRef {
        kind: HarnessKind::Acp,
        agent: Some("gemini".into()),
    };
    b.info.kind = AccountKind::ApiKey;
    b.info.auth = AuthState::Unknown;
    b.info.identity = None;
    b.home = None;
    b.created_ms = 6;
    let batch = |ops| CommitBatch {
        projection_ops: ops,
        ..CommitBatch::default()
    };
    commit(
        &store,
        batch(vec![
            ProjectionOp::UpsertAccount(b.clone()),
            ProjectionOp::UpsertAccount(a.clone()),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(store.accounts().await.unwrap(), vec![a.clone(), b.clone()]);

    let mut a2 = a.clone();
    a2.info.auth = AuthState::Expired;
    a2.info.label = "Work 2".into();
    commit(
        &store,
        batch(vec![
            ProjectionOp::UpsertAccount(a2.clone()),
            ProjectionOp::RemoveAccount {
                account_id: b.info.account_id,
            },
        ]),
    )
    .await
    .unwrap();
    assert_eq!(store.accounts().await.unwrap(), vec![a2]);
}

#[tokio::test]
async fn open_run_count_reads_beside_a_running_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tandem.db");
    assert_eq!(
        tandem_store::open_run_count(&path).unwrap(),
        0,
        "missing file"
    );
    let store = open(&dir);
    assert_eq!(tandem_store::open_run_count(store.path()).unwrap(), 0);
    let raw = rusqlite::Connection::open(store.path()).unwrap();
    for (id, ended) in [(1u8, Some(5i64)), (2, None), (3, None)] {
        raw.execute(
            "INSERT INTO runs (run_id, thread_id, ordinal, status, started_ms, ended_ms, meta) \
             VALUES (?1, ?2, ?3, 0, 1, ?4, ?5)",
            rusqlite::params![vec![id], vec![9u8], id, ended, b"{}".to_vec()],
        )
        .unwrap();
    }
    assert_eq!(tandem_store::open_run_count(store.path()).unwrap(), 2);
}
