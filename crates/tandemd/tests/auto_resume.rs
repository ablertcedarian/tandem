//! `runs.auto_resume` (SPEC §4.4) and `power.keep_awake` (SPEC §11.2) through the daemon.
//!
//! Each "life" of the daemon runs on its own tokio runtime; dropping the runtime drops every
//! task without a goodbye, which is what a crash looks like to the store: the thread's run is
//! still `running` when the next daemon opens it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tandem_proto::{
    HarnessKind, HarnessRef, InteractionMode, ItemKind, Rpc, RpcOk, RuntimeMode, Selection,
    SettingsScope, ThreadId, ThreadStatus, TurnInput,
};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::accounts::AccountsConfig;
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, hello};
use tandemd::harness::fake::{FakeHarness, FakeTurn};
use tandemd::harness::{AdapterEvent, Caps, Harness};
use tandemd::serve::open_daemon_with;
use tandemd::transport::TandemPaths;

const CONTINUE: &str = "Continue where you left off.";

/// A harness whose every turn starts and then never ends (until the daemon dies).
fn hanging() -> Arc<dyn Harness> {
    let turn = FakeTurn {
        events: vec![
            (
                Duration::ZERO,
                AdapterEvent::TurnStarted {
                    native_turn_id: None,
                },
            ),
            (
                Duration::from_secs(3600),
                AdapterEvent::TurnStarted {
                    native_turn_id: None,
                },
            ),
        ],
    };
    Arc::new(FakeHarness::new(Caps::default(), vec![turn; 4]))
}

fn open(home: &Path) -> Daemon {
    let paths = TandemPaths::new(home);
    paths.ensure_dirs().unwrap();
    let accounts = AccountsConfig::sandboxed(
        &home.join("accounts"),
        home.join("no-claude"),
        home.join("no-codex"),
    );
    open_daemon_with(&paths, vec![hanging()], ActorConfig::default(), accounts).unwrap()
}

async fn connect(d: &Daemon) -> Client {
    let (ours, theirs) = memory_pair(64 * 1024);
    let d = d.clone();
    tokio::spawn(async move { d.serve(theirs, PeerInfo::Memory).await });
    Client::connect(ours, hello("test", Vec::new()))
        .await
        .unwrap()
}

fn selection() -> Selection {
    Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("fake".into()),
        },
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::FullAccess,
        interaction: InteractionMode::Default,
    }
}

async fn status(c: &Client, t: ThreadId) -> ThreadStatus {
    let RpcOk::ThreadPage { threads, .. } = c
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: true,
            cursor: None,
            limit: Some(100),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    threads
        .into_iter()
        .find(|s| s.thread_id == t)
        .expect("thread listed")
        .status
}

async fn wait_status(c: &Client, t: ThreadId, want: ThreadStatus) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let s = status(c, t).await;
        if s == want {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "stuck at {s:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// User messages of the thread, oldest first.
async fn prompts(c: &Client, t: ThreadId) -> Vec<String> {
    let RpcOk::History { items, .. } = c
        .call(Rpc::ThreadHistory {
            thread_id: t,
            before_ordinal: u64::MAX >> 12,
            limit: 200,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let mut items: Vec<_> = items
        .into_iter()
        .filter(|i| i.kind == ItemKind::UserMessage)
        .collect();
    items.sort_by_key(|i| i.ordinal);
    items.into_iter().map(|i| i.text).collect()
}

/// One daemon life on its own runtime; returns whatever `f` returns, then "crashes".
fn life<T: Send + 'static>(
    home: &Path,
    f: impl FnOnce(Daemon) -> futures::future::BoxFuture<'static, T> + Send + 'static,
) -> T {
    let home = home.to_owned();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let out = rt.block_on(async move { f(open(&home)).await });
        rt.shutdown_timeout(Duration::from_secs(5));
        out
    })
    .join()
    .unwrap()
}

#[test]
fn interrupted_runs_resume_on_start_up_to_the_crash_loop_cap() {
    let home = tempfile::tempdir().unwrap();
    let thread = life(home.path(), |d| {
        Box::pin(async move {
            let c = connect(&d).await;
            c.call(Rpc::SettingsSet {
                scope: SettingsScope::Daemon,
                key: "runs.auto_resume".into(),
                value: serde_json::json!(true),
            })
            .await
            .unwrap();
            let RpcOk::Thread { thread } = c
                .call(Rpc::ThreadCreate {
                    project_id: None,
                    title: Some("t".into()),
                    selection: Some(selection()),
                    worktree: false,
                })
                .await
                .unwrap()
            else {
                panic!()
            };
            let t = thread.thread_id;
            c.call(Rpc::TurnSend {
                thread_id: t,
                input: TurnInput {
                    text: "build it".into(),
                    attachments: Vec::new(),
                },
            })
            .await
            .unwrap();
            wait_status(&c, t, ThreadStatus::Running).await;
            t
        })
    });

    // Three crashes in a row: each restart settles the run and resumes it.
    for attempt in 1..=3 {
        let (resumed, prompts_now) = life(home.path(), move |d| {
            Box::pin(async move {
                let resumed = d.auto_resume_interrupted().await;
                let c = connect(&d).await;
                if !resumed.is_empty() {
                    wait_status(&c, thread, ThreadStatus::Running).await;
                }
                (resumed, prompts(&c, thread).await)
            })
        });
        assert_eq!(resumed, [thread], "attempt {attempt}");
        assert_eq!(prompts_now[0], "build it");
        assert_eq!(prompts_now.len(), 1 + attempt, "{prompts_now:?}");
        assert!(prompts_now[1..].iter().all(|p| p == CONTINUE));
    }

    // The fourth crash in a row hits the cap: the run is settled but left for the user.
    let (resumed, st, prompts_now) = life(home.path(), move |d| {
        Box::pin(async move {
            let resumed = d.auto_resume_interrupted().await;
            let c = connect(&d).await;
            (resumed, status(&c, thread).await, prompts(&c, thread).await)
        })
    });
    assert!(resumed.is_empty());
    assert_eq!(st, ThreadStatus::Interrupted);
    assert_eq!(prompts_now.len(), 4);

    // The user resumes by hand and that run ends normally: the count starts over, so the next
    // crash is resumed again.
    life(home.path(), move |d| {
        Box::pin(async move {
            let c = connect(&d).await;
            c.call(Rpc::TurnSend {
                thread_id: thread,
                input: TurnInput {
                    text: "go on".into(),
                    attachments: Vec::new(),
                },
            })
            .await
            .unwrap();
            wait_status(&c, thread, ThreadStatus::Running).await;
            c.call(Rpc::TurnStop {
                thread_id: thread,
                run_id: None,
            })
            .await
            .unwrap();
            wait_status(&c, thread, ThreadStatus::Idle).await;
            c.call(Rpc::TurnSend {
                thread_id: thread,
                input: TurnInput {
                    text: "again".into(),
                    attachments: Vec::new(),
                },
            })
            .await
            .unwrap();
            wait_status(&c, thread, ThreadStatus::Running).await;
        })
    });
    let resumed = life(home.path(), |d| {
        Box::pin(async move { d.auto_resume_interrupted().await })
    });
    assert_eq!(
        resumed,
        [thread],
        "a run that ended on its own resets the cap"
    );
}

#[test]
fn auto_resume_is_off_by_default() {
    let home = tempfile::tempdir().unwrap();
    let thread = life(home.path(), |d| {
        Box::pin(async move {
            let c = connect(&d).await;
            let RpcOk::Thread { thread } = c
                .call(Rpc::ThreadCreate {
                    project_id: None,
                    title: Some("t".into()),
                    selection: Some(selection()),
                    worktree: false,
                })
                .await
                .unwrap()
            else {
                panic!()
            };
            c.call(Rpc::TurnSend {
                thread_id: thread.thread_id,
                input: TurnInput {
                    text: "x".into(),
                    attachments: Vec::new(),
                },
            })
            .await
            .unwrap();
            wait_status(&c, thread.thread_id, ThreadStatus::Running).await;
            thread.thread_id
        })
    });
    let (resumed, prompts_now) = life(home.path(), move |d| {
        Box::pin(async move {
            let resumed = d.auto_resume_interrupted().await;
            let c = connect(&d).await;
            (resumed, prompts(&c, thread).await)
        })
    });
    assert!(resumed.is_empty());
    assert_eq!(prompts_now, ["x"]);
}

/// `power.keep_awake`: the inhibitor is held exactly while a turn is in flight.
#[tokio::test]
async fn keep_awake_holds_while_a_turn_runs() {
    let home = tempfile::tempdir().unwrap();
    let d = open(home.path());
    let marker = home.path().join("inhibits");
    let ka = d.start_keep_awake(Some(tandemd::power::InhibitCommand {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!("echo on >> {}; cat > /dev/null", marker.display()),
        ],
    }));
    let mut held = ka.held();
    let c = connect(&d).await;
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("t".into()),
            selection: Some(selection()),
            worktree: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let t = thread.thread_id;
    assert!(!*held.borrow());
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: "x".into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), held.wait_for(|h| *h))
        .await
        .unwrap()
        .unwrap();
    // Turning the setting off releases the lock at once, mid-turn.
    c.call(Rpc::SettingsSet {
        scope: SettingsScope::Daemon,
        key: "power.keep_awake".into(),
        value: serde_json::json!(false),
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), held.wait_for(|h| !*h))
        .await
        .unwrap()
        .unwrap();
    c.call(Rpc::SettingsSet {
        scope: SettingsScope::Daemon,
        key: "power.keep_awake".into(),
        value: serde_json::Value::Null,
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), held.wait_for(|h| *h))
        .await
        .unwrap()
        .unwrap();
    c.call(Rpc::TurnStop {
        thread_id: t,
        run_id: None,
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), held.wait_for(|h| !*h))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
}
