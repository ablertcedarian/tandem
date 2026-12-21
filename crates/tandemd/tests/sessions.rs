//! Session durability through the replay harness (review B2 and the replay-harness gap): the
//! account an open runs on and the native session it resumes, across an idle unload, a daemon
//! restart and an account switch.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::json;
use tandem_proto::{
    AccountKind, Event, HarnessRef, InteractionMode, Rpc, RpcOk, RunOutcome, RuntimeMode,
    Selection, ServerMsg, ThreadId, TurnInput,
};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::accounts::AccountsConfig;
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, hello};
use tandemd::harness::replay::{ReplayHarness, ReplayOptions, Speed};
use tandemd::serve::{named_replay, open_daemon_with, replay_ref};
use tandemd::transport::TandemPaths;

/// One turn, then the close the actor sends when the session goes idle.
fn transcript(expect_open: Option<serde_json::Value>) -> serde_json::Value {
    let any_turn = json!({"type": "send_turn", "text": "$any", "attachments": "$any",
        "author": "$any", "cap": "$any", "interaction": "$any"});
    let mut meta = json!({"synthetic": true});
    if let Some(e) = expect_open {
        meta["expect_open"] = e;
    }
    json!({
        "harness": "fake", "protocol": "tandem.adapter.v1", "version": "1",
        "scenario": "resumable chat", "metadata": meta,
        "entries": [
            {"type": "emit_inbound", "frame": {"type": "session_started",
                "native_session_id": "native-1", "caps": {"modes": ["approval-required"]}}},
            {"type": "expect_outbound", "frame": any_turn},
            {"type": "emit_inbound", "frame": {"type": "turn_started", "native_turn_id": "t"}},
            {"type": "emit_inbound", "frame": {"type": "item_started", "key": "m",
                "kind": "assistant_message"}},
            {"type": "emit_inbound", "frame": {"type": "text_delta", "key": "m", "text": "ok"}},
            {"type": "emit_inbound", "frame": {"type": "item_completed", "key": "m",
                "status": "completed"}},
            {"type": "emit_inbound", "frame": {"type": "turn_completed",
                "outcome": {"type": "completed"}}},
            {"type": "expect_outbound", "frame": {"type": "close"}}
        ]
    })
}

fn fixture(dir: &Path, v: &serde_json::Value) -> PathBuf {
    let path = dir.join("resumable.json");
    std::fs::write(&path, serde_json::to_vec(v).unwrap()).unwrap();
    path
}

fn daemon(home: &Path, replay: &ReplayHarness, path: &Path) -> Daemon {
    let paths = TandemPaths::new(home);
    paths.ensure_dirs().unwrap();
    let accounts = AccountsConfig::sandboxed(
        &home.join("accounts"),
        home.join("no-claude"),
        home.join("no-codex"),
    );
    let config = ActorConfig {
        session_idle_close: Duration::from_millis(100),
        unload_after: Duration::from_millis(400),
        ..ActorConfig::default()
    };
    open_daemon_with(
        &paths,
        vec![named_replay(path, replay.clone())],
        config,
        accounts,
    )
    .unwrap()
}

async fn connect(d: &Daemon) -> Client {
    let (ours, theirs) = memory_pair(64 * 1024);
    let d = d.clone();
    tokio::spawn(async move { d.serve(theirs, PeerInfo::Memory).await });
    Client::connect(ours, hello("test", Vec::new()))
        .await
        .unwrap()
}

/// Sends a turn on a fresh, subscribed connection and waits for it to complete; the
/// connection is dropped afterwards so the actor may unload.
async fn run_turn(d: &Daemon, t: ThreadId) {
    let mut c = connect(d).await;
    c.call(Rpc::Subscribe {
        thread_id: t,
        from_seq: None,
    })
    .await
    .unwrap();
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: "hi".into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    loop {
        let msg = c
            .next_within(Duration::from_secs(10))
            .await
            .expect("run completes in time");
        if let ServerMsg::Event(env) = msg.msg
            && let Event::RunCompleted { outcome, .. } = env.event
        {
            assert_eq!(outcome, RunOutcome::Completed);
            c.call(Rpc::Unsubscribe { thread_id: t }).await.unwrap();
            return;
        }
    }
}

async fn wait_unloaded(d: &Daemon, before: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while d.actor_metrics().unloads.load(Ordering::Relaxed) <= before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "thread never unloaded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_survives_idle_unload_and_restart_and_follows_the_account() {
    let home = tempfile::tempdir().unwrap();
    let path = fixture(home.path(), &transcript(None));
    let opts = ReplayOptions {
        speed: Speed::INSTANT,
        probe: None,
    };
    let replay = ReplayHarness::from_file(&path, opts.clone()).unwrap();
    let harness: HarnessRef = replay_ref(&path);
    let d = daemon(home.path(), &replay, &path);
    let c = connect(&d).await;
    let t = match c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("t".into()),
            selection: Some(Selection {
                harness: harness.clone(),
                account_id: None,
                model: None,
                effort: None,
                mode: RuntimeMode::ApprovalRequired,
                interaction: InteractionMode::Default,
            }),
            worktree: false,
        })
        .await
        .unwrap()
    {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("{other:?}"),
    };
    drop(c);

    run_turn(&d, t).await;
    wait_unloaded(&d, 0).await;
    run_turn(&d, t).await;
    let opens = replay.opens();
    assert_eq!(opens.len(), 2);
    assert_eq!(opens[0].resume, None, "the first session is new");
    assert_eq!(
        opens[1].resume.as_deref(),
        Some("native-1"),
        "after an idle unload the thread resumes its conversation"
    );
    let default_account = opens[0].account.account_id;
    drop(d);

    // A daemon restart on the same home: the id comes back from the store.
    let replay = ReplayHarness::from_file(&path, opts.clone()).unwrap();
    let d = daemon(home.path(), &replay, &path);
    run_turn(&d, t).await;
    assert_eq!(replay.opens()[0].resume.as_deref(), Some("native-1"));

    // Another account of the harness starts its own conversation, on that account.
    let c = connect(&d).await;
    let RpcOk::Account { account } = c
        .call(Rpc::AccountAdd {
            harness: harness.clone(),
            label: "second".into(),
            kind: AccountKind::Subscription,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    c.call(Rpc::SelectAccount {
        thread_id: t,
        account_id: account.account_id,
    })
    .await
    .unwrap();
    drop(c);
    run_turn(&d, t).await;
    let opens = replay.opens();
    let last = opens.last().unwrap();
    assert_eq!(last.account.account_id, account.account_id);
    assert_ne!(last.account.account_id, default_account);
    assert_eq!(last.resume, None);
}

/// `metadata.expect_open` makes a fixture fail when the open does not resume what it expects.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expect_open_rejects_a_wrong_resume() {
    let home = tempfile::tempdir().unwrap();
    let path = fixture(
        home.path(),
        &transcript(Some(json!({"resume": "native-0", "home": "default"}))),
    );
    let replay = ReplayHarness::from_file(&path, ReplayOptions::default()).unwrap();
    let d = daemon(home.path(), &replay, &path);
    let mut c = connect(&d).await;
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: None,
            selection: Some(Selection {
                harness: replay_ref(&path),
                account_id: None,
                model: None,
                effort: None,
                mode: RuntimeMode::ApprovalRequired,
                interaction: InteractionMode::Default,
            }),
            worktree: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let t = thread.thread_id;
    c.call(Rpc::Subscribe {
        thread_id: t,
        from_seq: None,
    })
    .await
    .unwrap();
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: "hi".into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    loop {
        let msg = c.next_within(Duration::from_secs(10)).await.unwrap();
        if let ServerMsg::Event(env) = msg.msg
            && let Event::RunCompleted { outcome, .. } = env.event
        {
            assert!(matches!(outcome, RunOutcome::Failed { .. }), "{outcome:?}");
            break;
        }
    }
    let reports = replay.take_reports();
    assert!(
        reports[0]
            .open_mismatch
            .as_deref()
            .is_some_and(|m| m.contains("native-0")),
        "{reports:?}"
    );
}
