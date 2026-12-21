//! Migration 0004: native session ids per harness/account and shim records survive a reopen.

use serde_json::json;
use tandem_proto::*;
use tandem_store::*;

fn open(dir: &tempfile::TempDir) -> Store {
    Store::open(dir.path().join("tandem.db"), StoreOptions::default()).unwrap()
}

async fn ops(store: &Store, projection_ops: Vec<ProjectionOp>) {
    store
        .commit(CommitBatch {
            projection_ops,
            ..CommitBatch::default()
        })
        .await
        .unwrap()
        .unwrap();
}

fn claude() -> HarnessRef {
    HarnessRef {
        kind: HarnessKind::Claude,
        agent: None,
    }
}

#[tokio::test]
async fn native_sessions_are_kept_per_harness_and_account_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let t = ThreadId::new();
    let (a, b) = (AccountId::new(), AccountId::new());
    let gemini = HarnessRef {
        kind: HarnessKind::Acp,
        agent: Some("gemini".into()),
    };
    {
        let store = open(&dir);
        let set = |h: HarnessRef, acct, id: Option<&str>| ProjectionOp::SetNativeSession {
            thread_id: t,
            harness: h,
            account_id: acct,
            native_session_id: id.map(str::to_owned),
            fork_at: None,
            at_ms: 5,
        };
        ops(
            &store,
            vec![
                set(claude(), a, Some("s-a")),
                set(claude(), b, Some("s-b0")),
                set(gemini.clone(), a, Some("g-a")),
            ],
        )
        .await;
        // Upsert replaces; None forgets.
        ops(
            &store,
            vec![set(claude(), b, Some("s-b1")), set(gemini, a, None)],
        )
        .await;
    }
    let store = open(&dir);
    let mut rows = store.native_sessions(t).await.unwrap();
    rows.sort_by(|x, y| x.native_session_id.cmp(&y.native_session_id));
    let got: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r.harness.clone(),
                r.account_id,
                r.native_session_id.as_str(),
            )
        })
        .collect();
    assert_eq!(got, vec![(claude(), a, "s-a"), (claude(), b, "s-b1")]);
    assert!(
        store
            .native_sessions(ThreadId::new())
            .await
            .unwrap()
            .is_empty()
    );
}

/// Migration 0006: a pending Claude fork point and a pending portable handoff survive a reopen.
#[tokio::test]
async fn fork_points_and_pending_handoffs_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let t = ThreadId::new();
    let a = AccountId::new();
    let set = |id: &str, fork: Option<&str>| ProjectionOp::SetNativeSession {
        thread_id: t,
        harness: claude(),
        account_id: a,
        native_session_id: Some(id.into()),
        fork_at: fork.map(str::to_owned),
        at_ms: 5,
    };
    let handoff = |from: Option<&str>| ProjectionOp::SetHandoff {
        thread_id: t,
        handoff_from: from.map(str::to_owned),
        at_ms: 6,
    };
    {
        let store = open(&dir);
        ops(
            &store,
            vec![
                set("s", Some("uuid-2")),
                handoff(Some("Codex (default account)")),
            ],
        )
        .await;
    }
    let store = open(&dir);
    let rows = store.native_sessions(t).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].fork_at.as_deref(), Some("uuid-2"));
    assert_eq!(
        store.handoff(t).await.unwrap().as_deref(),
        Some("Codex (default account)")
    );
    assert_eq!(store.handoff(ThreadId::new()).await.unwrap(), None);
    // The fork's first turn stores its own id with no fork point; a run takes the handoff.
    ops(&store, vec![set("fork", None), handoff(None)]).await;
    let rows = store.native_sessions(t).await.unwrap();
    assert_eq!(
        (
            rows[0].native_session_id.as_str(),
            rows[0].fork_at.as_deref()
        ),
        ("fork", None)
    );
    assert_eq!(store.handoff(t).await.unwrap(), None);
}

#[tokio::test]
async fn shim_records_round_trip_and_track_progress() {
    let dir = tempfile::tempdir().unwrap();
    let t = ThreadId::new();
    let row = ShimRow {
        thread_id: t,
        harness: claude(),
        account_id: AccountId::new(),
        socket: "/run/claude/shims/t.sock".into(),
        shim_pid: 41,
        child_pid: 42,
        native_session_id: Some("sess".into()),
        stdout_offset: 0,
        replay: json!({"keys": []}),
        driver: json!({"session_id": "sess"}),
        updated_ms: 1,
    };
    {
        let store = open(&dir);
        ops(&store, vec![ProjectionOp::UpsertShim(row.clone())]).await;
        ops(
            &store,
            vec![ProjectionOp::ShimProgress {
                thread_id: t,
                stdout_offset: 1234,
                replay: json!({"keys": [["k", "i"]]}),
                at_ms: 9,
            }],
        )
        .await;
    }
    let store = open(&dir);
    let got = store.shim(t).await.unwrap().unwrap();
    assert_eq!(
        got,
        ShimRow {
            stdout_offset: 1234,
            replay: json!({"keys": [["k", "i"]]}),
            updated_ms: 9,
            ..row
        }
    );
    assert_eq!(store.shims().await.unwrap().len(), 1);
    ops(&store, vec![ProjectionOp::RemoveShim { thread_id: t }]).await;
    assert!(store.shim(t).await.unwrap().is_none());
    assert!(store.shims().await.unwrap().is_empty());
}
