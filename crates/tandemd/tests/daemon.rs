//! In-process daemon tests over memory transports: authorization, receipts, stubs, and what
//! happens to a subscriber that stops reading.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use std::sync::Arc;

use tandem_proto::{
    AccountId, AccountKind, ClientMsg, ErrorCode, Event, GoawayReason, HarnessKind, HarnessRef,
    InteractionMode, OpId, Rpc, RpcOk, RunOutcome, RuntimeMode, Selection, Seq, ServerMsg,
    ShellChange, ThreadId, TurnInput, codec,
};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::accounts::AccountsConfig;
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, ClientError, hello};
use tandemd::harness::fake::FakeHarness;
use tandemd::harness::{Caps, Harness};
use tandemd::link::{Inbound, Link};
use tandemd::serve::open_daemon_with;
use tandemd::transport::TandemPaths;

fn daemon(home: &Path) -> Daemon {
    daemon_with(home, Vec::new(), ActorConfig::default())
}

fn daemon_with(home: &Path, harnesses: Vec<Arc<dyn Harness>>, config: ActorConfig) -> Daemon {
    let paths = TandemPaths::new(home);
    paths.ensure_dirs().unwrap();
    // Accounts in a throwaway dir with CLIs that do not exist: never the real homes.
    let accounts = AccountsConfig::sandboxed(
        &home.join("accounts"),
        home.join("no-claude"),
        home.join("no-codex"),
    );
    open_daemon_with(&paths, harnesses, config, accounts).unwrap()
}

/// A daemon whose fake harness answers each of `turns` turns with streamed text.
fn fake_daemon(home: &Path, turns: usize) -> Daemon {
    let turn = FakeHarness::streaming_text("hello world", 2, Duration::from_millis(2));
    let fake: Arc<dyn Harness> = Arc::new(FakeHarness::new(Caps::default(), vec![turn; turns]));
    daemon_with(home, vec![fake], ActorConfig::default())
}

fn fake_selection() -> Selection {
    Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("fake".into()),
        },
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
    }
}

async fn connect_as(d: &Daemon, peer: PeerInfo) -> Result<Client, ClientError> {
    let (ours, theirs) = memory_pair(64 * 1024);
    let d = d.clone();
    tokio::spawn(async move { d.serve(theirs, peer).await });
    Client::connect(ours, hello("test", Vec::new())).await
}

async fn connect(d: &Daemon) -> Client {
    connect_as(d, PeerInfo::Memory).await.unwrap()
}

fn create() -> Rpc {
    Rpc::ThreadCreate {
        project_id: None,
        title: Some("t".into()),
        selection: None,
        worktree: false,
    }
}

async fn new_thread(c: &Client) -> ThreadId {
    match c.call(create()).await.unwrap() {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn a_peer_with_another_uid_is_refused_before_hello() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon(home.path());
    let uid = d.config().owner_uid;
    let peer = PeerInfo::Unix {
        uid: uid + 1,
        gid: 0,
        pid: None,
    };
    match connect_as(&d, peer).await {
        Err(ClientError::Goaway(g)) => assert_eq!(g.reason, GoawayReason::Revoked),
        other => panic!("expected a revoked goaway, got {other:?}"),
    }
    let peer = PeerInfo::Unix {
        uid,
        gid: 0,
        pid: None,
    };
    assert!(
        connect_as(&d, peer).await.is_ok(),
        "the owner's uid is let in"
    );
}

#[tokio::test]
async fn a_resent_op_id_returns_the_first_result() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon_with(
        home.path(),
        Vec::new(),
        ActorConfig {
            unload_after: Duration::from_millis(50),
            ..ActorConfig::default()
        },
    );
    let c = connect(&d).await;
    let op = Some(OpId::new());
    let first = c.call_with(op, create()).await.unwrap();
    let again = c.call_with(op, create()).await.unwrap();
    assert_eq!(first, again);
    let RpcOk::Thread { thread } = first else {
        panic!()
    };

    // Same for actor-decided commands: the second rename is answered from the receipt.
    let rename = |title: &str| Rpc::ThreadRename {
        thread_id: thread.thread_id,
        title: title.into(),
    };
    let op = Some(OpId::new());
    let a = c.call_with(op, rename("one")).await.unwrap();
    let b = c.call_with(op, rename("two")).await.unwrap();
    assert_eq!(a, b);
    // Once the actor unloaded (and its in-memory answers with it), the stored receipt answers.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while d.is_loaded(thread.thread_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "actor never unloaded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let c2 = connect(&d).await;
    assert_eq!(c2.call_with(op, rename("three")).await.unwrap(), a);

    let RpcOk::ThreadPage { threads, .. } = c
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: false,
            cursor: None,
            limit: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(threads.len(), 1, "one thread despite two creates");
    assert_eq!(threads[0].title, "one");
    assert_eq!(threads[0].head_seq, Seq(2), "created + one rename");

    let err = c.call_with(None, rename("x")).await.unwrap_err();
    assert_eq!(
        err.code,
        ErrorCode::InvalidArgument,
        "mutations need an op_id"
    );
}

#[tokio::test]
async fn catalog_calls_outside_m0_answer_unimplemented() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon(home.path());
    let c = connect(&d).await;
    let t = new_thread(&c).await;
    for rpc in [Rpc::ForwardOpen {
        port: 3000,
        host: None,
    }] {
        let err = c.call(rpc.clone()).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Unimplemented, "{rpc:?}");
    }
    assert!(!d.is_loaded(t) || d.loaded_threads() <= 1);
}

/// Drives a raw link until `want` matches a decoded message.
async fn read_until(
    link: &mut Link<impl tandemd::link::Stream>,
    mut want: impl FnMut(&ServerMsg) -> bool,
) -> ServerMsg {
    let mut inbound = Vec::new();
    loop {
        link.fill().unwrap();
        if link.writer.buffered() > 0 {
            link.writer.flush().await.unwrap();
        }
        let frame = tokio::time::timeout(Duration::from_secs(20), link.frames.recv())
            .await
            .expect("frame in time");
        link.on_frame(frame, &mut inbound);
        for ev in inbound.drain(..) {
            match ev {
                Inbound::Payload { payload: p, .. } => {
                    let msg: ServerMsg = codec::decode(&p).unwrap();
                    if want(&msg) {
                        return msg;
                    }
                }
                other => panic!("link ended: {other:?}"),
            }
        }
    }
}

fn call(link: &mut Link<impl tandemd::link::Stream>, id: u32, rpc: Rpc) {
    let msg = ClientMsg::Call {
        id,
        op_id: None,
        rpc,
    };
    link.send(Bytes::from(codec::encode(&msg).unwrap()))
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscriber_that_stops_reading_gets_one_resync_and_catches_up() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon(home.path());
    let writer = connect(&d).await;
    let thread = new_thread(&writer).await;

    // A client that subscribes and then stops reading its socket.
    let (ours, theirs) = memory_pair(4 * 1024);
    let dd = d.clone();
    tokio::spawn(async move { dd.serve(theirs, PeerInfo::Memory).await });
    let mut slow = Link::new(ours, tandem_mux::Side::Client).unwrap();
    // The channel plan without zstd: the stream arrives on channel 2, uncompressed.
    let mut h = hello("slow", Vec::new());
    h.caps = vec![tandem_proto::caps::CHANNELS.to_owned()];
    let h = ClientMsg::Hello(h);
    slow.send(Bytes::from(codec::encode(&h).unwrap())).unwrap();
    read_until(&mut slow, |m| matches!(m, ServerMsg::Welcome(_))).await;
    call(
        &mut slow,
        1,
        Rpc::Subscribe {
            thread_id: thread,
            from_seq: Some(Seq(1)),
        },
    );
    read_until(&mut slow, |m| matches!(m, ServerMsg::Ok { id: 1, .. })).await;

    // Durable events until the outbox overflows: 2,000 frames past what the socket, the
    // reader's channel and the mux already absorbed.
    let mut n = 0u64;
    while d.hub_metrics().resyncs.load(Ordering::Relaxed) == 0 {
        assert!(n < 20_000, "no resync after {n} events");
        writer
            .call(Rpc::ThreadPin {
                thread_id: thread,
                pinned: n.is_multiple_of(2),
            })
            .await
            .unwrap();
        n += 1;
    }
    assert!(
        n > 2_000,
        "overflowed after {n} events, below the frame cap"
    );

    // Reading again: whatever was in flight, then exactly one RESYNC, never a gap.
    let mut last = Seq(1);
    let resync = read_until(&mut slow, |m| match m {
        ServerMsg::Event(env) => {
            assert_eq!(env.seq, last.next(), "events before the resync are dense");
            last = env.seq;
            false
        }
        ServerMsg::Resync { .. } => true,
        _ => false,
    })
    .await;
    let ServerMsg::Resync { from_seq, .. } = resync else {
        unreachable!()
    };
    assert_eq!(
        from_seq, last,
        "resync restarts after the last delivered event"
    );

    // Resubscribing from there replays the rest from the store.
    call(
        &mut slow,
        2,
        Rpc::Subscribe {
            thread_id: thread,
            from_seq: Some(from_seq),
        },
    );
    let head = Seq(1 + n);
    let mut next = from_seq;
    read_until(&mut slow, |m| match m {
        ServerMsg::Event(env) => {
            assert_eq!(env.seq, next.next());
            next = env.seq;
            env.seq == head
        }
        ServerMsg::Snapshot { snapshot } => {
            // Too far behind for an event replay: a snapshot at the head is also correct.
            next = snapshot.head_seq;
            snapshot.head_seq == head
        }
        _ => false,
    })
    .await;
}

async fn fake_thread(c: &Client) -> ThreadId {
    match c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("t".into()),
            selection: Some(fake_selection()),
            worktree: false,
        })
        .await
        .unwrap()
    {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    }
}

fn turn(thread_id: ThreadId) -> Rpc {
    Rpc::TurnSend {
        thread_id,
        input: TurnInput {
            text: "hi".into(),
            attachments: Vec::new(),
        },
    }
}

async fn next_outcome(c: &mut Client) -> RunOutcome {
    loop {
        let msg = c
            .next_within(Duration::from_secs(5))
            .await
            .expect("run completes in time");
        if let ServerMsg::Event(env) = msg.msg
            && let Event::RunCompleted { outcome, .. } = env.event
        {
            return outcome;
        }
    }
}

/// The UI pipelines calls: a turn sent right behind an account switch must run on a new
/// session, not die with the old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_pipelined_behind_an_account_switch_completes() {
    let home = tempfile::tempdir().unwrap();
    let d = fake_daemon(home.path(), 12);
    let mut c = connect(&d).await;
    let t = fake_thread(&c).await;
    c.call(Rpc::Subscribe {
        thread_id: t,
        from_seq: None,
    })
    .await
    .unwrap();
    c.call(turn(t)).await.unwrap();
    assert_eq!(next_outcome(&mut c).await, RunOutcome::Completed);
    // Sessions only open on accounts that exist (M2): switch between two added ones.
    let mut ids = Vec::new();
    for label in ["one", "two"] {
        let ok = c
            .call(Rpc::AccountAdd {
                harness: HarnessRef {
                    kind: HarnessKind::Acp,
                    agent: Some("fake".into()),
                },
                label: label.into(),
                kind: AccountKind::Subscription,
            })
            .await
            .unwrap();
        let RpcOk::Account { account } = ok else {
            panic!("unexpected {ok:?}");
        };
        ids.push(account.account_id);
    }
    for i in 0..5 {
        let account_id: AccountId = ids[i % 2];
        let (switch, send) = tokio::join!(
            c.call(Rpc::SelectAccount {
                thread_id: t,
                account_id,
            }),
            c.call(turn(t)),
        );
        switch.unwrap();
        send.unwrap();
        assert_eq!(next_outcome(&mut c).await, RunOutcome::Completed);
    }
}

#[tokio::test]
async fn deleting_a_thread_removes_it_from_the_sidebar() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon(home.path());
    let mut c = connect(&d).await;
    c.call(Rpc::ShellSubscribe).await.unwrap();
    let t = new_thread(&c).await;
    c.call(Rpc::ThreadDelete { thread_id: t }).await.unwrap();
    loop {
        let msg = c
            .next_within(Duration::from_secs(5))
            .await
            .expect("ThreadRemoved in time");
        if let ServerMsg::Shell {
            change: ShellChange::ThreadRemoved { thread_id },
            ..
        } = msg.msg
        {
            assert_eq!(thread_id, t);
            break;
        }
    }
}

async fn new_project(c: &Client, dir: &Path) -> tandem_proto::ProjectInfo {
    let path = dir.to_string_lossy().into_owned();
    match c
        .call(Rpc::ProjectCreate { path, name: None })
        .await
        .unwrap()
    {
        RpcOk::Project { project } => project,
        other => panic!("unexpected {other:?}"),
    }
}

async fn project_names(c: &Client) -> Vec<String> {
    match c.call(Rpc::ProjectList).await.unwrap() {
        RpcOk::Projects { projects } => projects.into_iter().map(|p| p.name).collect(),
        other => panic!("unexpected {other:?}"),
    }
}

async fn thread_ids(c: &Client) -> Vec<ThreadId> {
    let list = Rpc::ThreadList {
        project_id: None,
        include_archived: true,
        cursor: None,
        limit: None,
    };
    match c.call(list).await.unwrap() {
        RpcOk::ThreadPage { threads, .. } => threads.into_iter().map(|t| t.thread_id).collect(),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn a_project_is_renamed_and_removed_with_its_threads_but_not_its_files() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("keep.txt"), "mine").unwrap();
    let d = daemon(home.path());
    let mut c = connect(&d).await;
    c.call(Rpc::ShellSubscribe).await.unwrap();
    let project_id = new_project(&c, dir.path()).await.project_id;

    let rename = |name: &str| Rpc::ProjectRename {
        project_id,
        name: name.into(),
    };
    c.call(rename("  Website ")).await.unwrap();
    assert_eq!(project_names(&c).await, ["Website"]);
    let e = c.call(rename("  ")).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidArgument);

    let outside = new_thread(&c).await;
    let mut inside = Vec::new();
    for _ in 0..2 {
        let made = c
            .call(Rpc::ThreadCreate {
                project_id: Some(project_id),
                title: Some("t".into()),
                selection: None,
                worktree: false,
            })
            .await
            .unwrap();
        let RpcOk::Thread { thread } = made else {
            panic!("unexpected {made:?}")
        };
        inside.push(thread.thread_id);
    }
    c.call(Rpc::ThreadArchive {
        thread_id: inside[0],
        archived: true,
    })
    .await
    .unwrap();

    c.call(Rpc::ProjectDelete { project_id }).await.unwrap();
    assert!(project_names(&c).await.is_empty());
    assert_eq!(thread_ids(&c).await, [outside], "archived ones go too");
    assert!(dir.path().join("keep.txt").is_file(), "files stay");
    loop {
        let msg = c
            .next_within(Duration::from_secs(5))
            .await
            .expect("ProjectRemoved in time");
        if let ServerMsg::Shell {
            change: ShellChange::ProjectRemoved { project_id: gone },
            ..
        } = msg.msg
        {
            assert_eq!(gone, project_id);
            break;
        }
    }
    let e = c.call(Rpc::ProjectDelete { project_id }).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    // The folder can be added again, and starts empty.
    assert_ne!(new_project(&c, dir.path()).await.project_id, project_id);
    assert_eq!(thread_ids(&c).await, [outside]);
}

#[tokio::test]
async fn a_project_with_a_running_thread_is_not_removed() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let slow = FakeHarness::streaming_text("slow words here", 40, Duration::from_millis(250));
    let fake: Arc<dyn Harness> = Arc::new(FakeHarness::new(Caps::default(), vec![slow]));
    let d = daemon_with(home.path(), vec![fake], ActorConfig::default());
    let c = connect(&d).await;
    let project_id = new_project(&c, dir.path()).await.project_id;
    let mut ids = Vec::new();
    for title in ["quiet", "busy"] {
        let made = c
            .call(Rpc::ThreadCreate {
                project_id: Some(project_id),
                title: Some(title.into()),
                selection: Some(fake_selection()),
                worktree: false,
            })
            .await
            .unwrap();
        let RpcOk::Thread { thread } = made else {
            panic!("unexpected {made:?}")
        };
        ids.push(thread.thread_id);
    }
    c.call(turn(ids[1])).await.unwrap();
    let e = c.call(Rpc::ProjectDelete { project_id }).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict, "{e:?}");
    assert!(e.message.contains("busy"), "{}", e.message);
    assert_eq!(project_names(&c).await.len(), 1);
    assert_eq!(thread_ids(&c).await.len(), 2, "nothing was removed");
}

#[tokio::test]
async fn a_project_folder_may_start_with_a_tilde() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon(home.path());
    let c = connect(&d).await;
    let want = std::fs::canonicalize(std::env::var("HOME").unwrap()).unwrap();
    let p = new_project(&c, Path::new("~")).await;
    assert_eq!(Path::new(&p.path), want);
    let nope = Rpc::ProjectCreate {
        path: "~nobody/x".into(),
        name: None,
    };
    assert_eq!(
        c.call(nope).await.unwrap_err().code,
        ErrorCode::InvalidArgument
    );
}

/// A catch-up bigger than the outbox's byte cap would RESYNC to the same cursor forever; it
/// must fall back to a snapshot instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_catch_up_past_the_byte_cap_snapshots_instead_of_looping() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon(home.path());
    let mut c = connect(&d).await;
    let t = new_thread(&c).await;
    let big = "x".repeat(100_000);
    for _ in 0..100 {
        c.call(Rpc::CommentAdd {
            thread_id: t,
            anchor_item_id: None,
            text: big.clone(),
        })
        .await
        .unwrap();
    }
    let ok = c
        .call(Rpc::Subscribe {
            thread_id: t,
            from_seq: Some(Seq(1)),
        })
        .await
        .unwrap();
    assert!(matches!(ok, RpcOk::Subscribed { replay: false, .. }));
    loop {
        let msg = c
            .next_within(Duration::from_secs(5))
            .await
            .expect("a snapshot in time");
        match msg.msg {
            ServerMsg::Snapshot { snapshot } => {
                assert_eq!(snapshot.head_seq, Seq(101));
                break;
            }
            ServerMsg::Resync { .. } => panic!("catch-up overflowed its own outbox"),
            _ => {}
        }
    }
}

/// A client that pipelines far more calls than the in-flight cap before reading anything still
/// gets every reply, in some order, once it reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_past_the_in_flight_cap_wait_and_are_all_answered() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon(home.path());
    let (ours, theirs) = memory_pair(4 * 1024);
    let dd = d.clone();
    tokio::spawn(async move { dd.serve(theirs, PeerInfo::Memory).await });
    let mut link = Link::new(ours, tandem_mux::Side::Client).unwrap();
    // A pre-M5 client: everything on channel 0.
    let mut h = hello("pipeliner", Vec::new());
    h.caps.clear();
    let h = ClientMsg::Hello(h);
    link.send(Bytes::from(codec::encode(&h).unwrap())).unwrap();
    read_until(&mut link, |m| matches!(m, ServerMsg::Welcome(_))).await;
    let n = (tandemd::conn::MAX_IN_FLIGHT * 8) as u32;
    for id in 1..=n {
        call(
            &mut link,
            id,
            Rpc::ThreadList {
                project_id: None,
                include_archived: false,
                cursor: None,
                limit: None,
            },
        );
    }
    let mut answered = std::collections::BTreeSet::new();
    read_until(&mut link, |m| {
        if let ServerMsg::Ok { id, .. } = m {
            answered.insert(*id);
        }
        answered.len() == n as usize
    })
    .await;
}

/// Review (fixer): the sessionless `command.list` lookup runs off the thread actor, so a
/// slow harness does not stall the thread's other calls, and a lookup that found nothing is
/// not repeated on every `/` keystroke.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_list_lookup_does_not_block_the_thread() {
    use std::sync::atomic::AtomicUsize;
    for empty in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let fake: Arc<dyn Harness> = Arc::new(
            FakeHarness::new(Caps::default(), Vec::new()).with_slow_commands(
                Duration::from_secs(3),
                empty,
                calls.clone(),
            ),
        );
        let d = daemon_with(home.path(), vec![fake], ActorConfig::default());
        let c = Arc::new(connect(&d).await);
        let t = fake_thread(&c).await;
        let pending = {
            let c = c.clone();
            tokio::spawn(async move { c.call(Rpc::CommandList { thread_id: t }).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Another call on the same thread is answered while the lookup is still running.
        let started = std::time::Instant::now();
        let second = {
            let c = c.clone();
            tokio::spawn(async move { c.call(Rpc::CommandList { thread_id: t }).await })
        };
        tokio::time::timeout(
            Duration::from_secs(2),
            c.call(Rpc::Subscribe {
                thread_id: t,
                from_seq: None,
            }),
        )
        .await
        .expect("the thread answered during the lookup")
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!pending.is_finished(), "the lookup is still running");
        for h in [pending, second] {
            let RpcOk::Commands { commands } = h.await.unwrap().unwrap() else {
                panic!()
            };
            assert_eq!(commands.is_empty(), empty);
        }
        // Answered from what the lookup found, even when it found nothing.
        c.call(Rpc::CommandList { thread_id: t }).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "empty={empty}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_list_reports_what_the_session_offered() {
    let home = tempfile::tempdir().unwrap();
    let d = fake_daemon(home.path(), 1);
    let mut c = connect(&d).await;
    let t = fake_thread(&c).await;
    let list = || Rpc::CommandList { thread_id: t };
    // Review minor: `/` works before the first turn; the harness lists the account's
    // commands without a session.
    let RpcOk::Commands { commands } = c.call(list()).await.unwrap() else {
        panic!()
    };
    let names: Vec<_> = commands.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["compact"], "before any session");
    c.call(Rpc::Subscribe {
        thread_id: t,
        from_seq: None,
    })
    .await
    .unwrap();
    c.call(turn(t)).await.unwrap();
    assert_eq!(next_outcome(&mut c).await, RunOutcome::Completed);
    let RpcOk::Commands { commands } = c.call(list()).await.unwrap() else {
        panic!()
    };
    let names: Vec<_> = commands.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["compact"]);
}
