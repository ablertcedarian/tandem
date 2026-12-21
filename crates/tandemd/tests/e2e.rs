//! End to end against the real `tandemd` binary: a daemon in a temp dir, several clients over
//! the unix socket, the replay harness standing in for an agent.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tandem_proto::{
    ApprovalDecision, Event, HarnessKind, HarnessRef, InteractionMode, ItemStatus, RequestAnswer,
    ResumeCursor, Rpc, RpcOk, RunOutcome, RuntimeMode, Selection, Seq, ServerMsg, ThreadId,
    TurnInput,
};
use tandemd::client::{Client, ThreadView, apply_and_repair, hello};

const LONG_PROMPT: &str =
    "The header tests in crates/foo fail on CRLF input. Find out why and fix it.";
const DEADLINE: Duration = Duration::from_secs(60);

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(format!("{name}.json"))
}

struct Daemon {
    child: Child,
    home: PathBuf,
}

impl Daemon {
    fn start(home: &Path, speed: &str, extra: &[&str]) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_tandemd"))
            .arg("--home")
            .arg(home)
            .arg("serve")
            .arg("--no-drivers")
            .arg("--fixture")
            .arg(fixture("long-tools-approval"))
            .args(["--replay-speed", speed, "--session-idle-close-secs", "0"])
            .args(extra)
            // Accounts under the test dir with CLIs that do not exist: never the real homes.
            .env("HOME", home.join("user"))
            .env("TANDEM_ACCOUNTS_ROOT", home.join("accounts"))
            .env("TANDEM_CLAUDE_BIN", home.join("no-claude"))
            .env("TANDEM_CODEX_BIN", home.join("no-codex"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn tandemd");
        Self {
            child,
            home: home.to_owned(),
        }
    }

    fn socket(&self) -> PathBuf {
        self.home.join("run").join("daemon.sock")
    }

    async fn connect(&self, name: &str, resume: Vec<ResumeCursor>) -> Client {
        let start = Instant::now();
        loop {
            match Client::connect_unix(&self.socket(), hello(name, resume.clone())).await {
                Ok(c) => return c,
                Err(e) if start.elapsed() < Duration::from_secs(10) => {
                    let _ = e;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("could not connect: {e}"),
            }
        }
    }

    /// SIGKILL: nothing gets to flush or say goodbye.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.kill();
    }
}

fn selection() -> Selection {
    Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("replay:long-tools-approval".into()),
        },
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
    }
}

async fn create_thread(c: &Client) -> ThreadId {
    let ok = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("e2e".into()),
            selection: Some(selection()),
            worktree: false,
        })
        .await
        .expect("thread.create");
    let RpcOk::Thread { thread } = ok else {
        panic!("unexpected {ok:?}")
    };
    thread.thread_id
}

async fn subscribe(c: &Client, thread_id: ThreadId, from: u64) {
    c.call(Rpc::Subscribe {
        thread_id,
        from_seq: Some(Seq(from)),
    })
    .await
    .expect("subscribe");
}

async fn send(c: &Client, thread_id: ThreadId) {
    c.call(Rpc::TurnSend {
        thread_id,
        input: TurnInput {
            text: LONG_PROMPT.into(),
            attachments: Vec::new(),
        },
    })
    .await
    .expect("turn.send");
}

/// Reads and repairs until `stop` says so. With `approve`, accepts every request that opens.
async fn follow(
    c: &mut Client,
    thread_id: ThreadId,
    view: &mut ThreadView,
    approve: bool,
    mut stop: impl FnMut(&ThreadView, &ServerMsg) -> bool,
) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let rx = c
            .next_within(left)
            .await
            .unwrap_or_else(|| panic!("stream ended or stalled at seq {}", view.head_seq.0));
        apply_and_repair(c, thread_id, view, &rx.msg)
            .await
            .expect("repair");
        if approve
            && let ServerMsg::Event(env) = &rx.msg
            && let Event::RequestOpened { request } = &env.event
        {
            c.call(Rpc::RequestAnswer {
                thread_id,
                request_id: request.request_id,
                answer: RequestAnswer::Approval {
                    decision: ApprovalDecision::Accept,
                    feedback: None,
                },
            })
            .await
            .expect("answer");
        }
        if stop(view, &rx.msg) {
            return;
        }
    }
}

fn run_completed(_: &ThreadView, msg: &ServerMsg) -> bool {
    matches!(msg, ServerMsg::Event(env) if matches!(env.event, Event::RunCompleted { .. }))
}

fn assert_dense(view: &ThreadView) {
    for (i, env) in view.events.iter().enumerate() {
        assert_eq!(env.seq, Seq(i as u64 + 1), "seqs must be dense from 1");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_see_the_same_turn_and_a_killed_client_resumes() {
    let home = tempfile::tempdir().unwrap();
    let daemon = Daemon::start(home.path(), "3", &[]);
    let mut a = daemon.connect("a", Vec::new()).await;
    let mut b = daemon.connect("b", Vec::new()).await;
    let mut c = daemon.connect("c", Vec::new()).await;
    let thread = create_thread(&a).await;
    for client in [&a, &b, &c] {
        subscribe(client, thread, 0).await;
    }
    send(&a, thread).await;

    let ta = tokio::spawn(async move {
        let mut v = ThreadView::default();
        follow(&mut a, thread, &mut v, true, run_completed).await;
        v
    });
    let tb = tokio::spawn(async move {
        let mut v = ThreadView::default();
        follow(&mut b, thread, &mut v, false, run_completed).await;
        v
    });

    // Client c goes away mid-stream (after some text streamed, before the run ends) ...
    let mut vc = ThreadView::default();
    follow(&mut c, thread, &mut vc, false, |v, _| {
        v.events.len() >= 8 && v.texts().iter().any(|(_, t, done)| !done && t.len() > 20)
    })
    .await;
    let killed_at = vc.head_seq;
    drop(c);
    tokio::time::sleep(Duration::from_millis(400)).await;
    // ... and comes back with a resume cursor in its Hello, keeping only confirmed text.
    vc.drop_provisional();
    let mut c = daemon
        .connect(
            "c",
            vec![ResumeCursor {
                thread_id: thread,
                from_seq: killed_at,
            }],
        )
        .await;
    follow(&mut c, thread, &mut vc, false, run_completed).await;

    let va = ta.await.unwrap();
    let vb = tb.await.unwrap();
    assert_dense(&va);
    assert!(va.events.len() > 15, "{} events", va.events.len());
    assert_eq!(va.events, vb.events, "a and b see identical durable events");
    assert_eq!(va.events, vc.events, "the resumed client converges");
    assert_eq!(va.texts(), vb.texts());
    assert_eq!(va.texts(), vc.texts());
    assert!(va.texts().iter().all(|(_, _, done)| *done));
    assert!(
        va.events.iter().any(|e| matches!(
            &e.event,
            Event::RunCompleted {
                outcome: RunOutcome::Completed,
                ..
            }
        )),
        "the approved turn completes"
    );
    let answer = va.texts().last().unwrap().1.clone();
    assert!(
        answer.len() > 1000,
        "final answer streamed: {} bytes",
        answer.len()
    );

    // The texts match what the store returns for each item.
    for (item_id, text, _) in va.texts() {
        let ok = c
            .call(Rpc::ItemText {
                thread_id: thread,
                item_id,
                from: 0,
            })
            .await
            .unwrap();
        let RpcOk::ItemText { text: stored, .. } = ok else {
            panic!("unexpected {ok:?}")
        };
        assert_eq!(stored, text);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_killed_mid_stream_recovers_on_restart() {
    let home = tempfile::tempdir().unwrap();
    let chunk_flags = ["--chunk-min-bytes", "1", "--chunk-interval-ms", "50"];
    let mut daemon = Daemon::start(home.path(), "1", &chunk_flags);
    let mut c = daemon.connect("c", Vec::new()).await;
    let thread = create_thread(&c).await;
    subscribe(&c, thread, 0).await;
    send(&c, thread).await;

    let mut view = ThreadView::default();
    follow(&mut c, thread, &mut view, false, |v, _| {
        v.texts().iter().any(|(_, t, done)| !done && t.len() >= 40)
    })
    .await;
    // Give the chunk timer time to persist what streamed, then pull the plug.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (live_id, seen) = view
        .texts()
        .into_iter()
        .find(|(_, _, done)| !done)
        .map(|(id, t, _)| (id, t))
        .unwrap();
    daemon.kill();
    drop(c);
    let before = view.head_seq;

    let daemon = Daemon::start(home.path(), "1", &chunk_flags);
    view.drop_provisional();
    let mut c = daemon
        .connect(
            "c",
            vec![ResumeCursor {
                thread_id: thread,
                from_seq: before,
            }],
        )
        .await;
    follow(&mut c, thread, &mut view, false, run_completed).await;

    assert_dense(&view);
    let after: Vec<_> = view.events.iter().filter(|e| e.seq > before).collect();
    assert!(
        after.iter().any(|e| matches!(
            e.event,
            Event::ItemCompleted { item_id, status: ItemStatus::Interrupted, .. } if item_id == live_id
        )),
        "the streaming item ends interrupted: {:?}",
        after.iter().map(|e| e.event.type_name()).collect::<Vec<_>>()
    );
    assert!(after.iter().any(|e| matches!(
        e.event,
        Event::RunCompleted {
            outcome: RunOutcome::Interrupted { by: None },
            ..
        }
    )));
    let recovered = &view.items[&live_id].text;
    assert!(!recovered.is_empty(), "chunks persisted before the kill");
    assert!(
        recovered.starts_with(seen.as_str()) || seen.starts_with(recovered.as_str()),
        "recovered text is the persisted prefix: {recovered:?} vs seen {seen:?}"
    );

    // The thread is usable afterwards.
    let ok = c
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: false,
            cursor: None,
            limit: None,
        })
        .await
        .unwrap();
    let RpcOk::ThreadPage { threads, .. } = ok else {
        panic!("unexpected {ok:?}")
    };
    assert_eq!(threads[0].head_seq, view.head_seq);
    assert_eq!(threads[0].status, tandem_proto::ThreadStatus::Interrupted);
}
