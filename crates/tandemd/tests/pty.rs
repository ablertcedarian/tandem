//! Terminals through a whole in-process daemon (SPEC §8): `pty.*` RPCs, the per-viewer PTY
//! channel, snapshots on re-attach, several viewers on one PTY, byte-window flow control,
//! detach, exit, and detected ports on the shell stream.

use std::path::Path;
use std::time::Duration;

use tandem_proto::pty_wire::{self, PtyMessage};
use tandem_proto::{ErrorCode, PtyInfo, Rpc, RpcOk, ServerMsg, ShellChange, ThreadId};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::actor::task::ActorConfig;
use tandemd::client::{ChannelEvent, Client, hello};
use tandemd::serve::open_daemon;
use tandemd::transport::TandemPaths;

const T: Duration = Duration::from_secs(30);

fn daemon(home: &Path) -> Daemon {
    let paths = TandemPaths::new(home);
    paths.ensure_dirs().unwrap();
    open_daemon(&paths, Vec::new(), ActorConfig::default()).unwrap()
}

async fn connect(d: &Daemon) -> Client {
    let (ours, theirs) = memory_pair(64 * 1024);
    let d = d.clone();
    tokio::spawn(async move { d.serve(theirs, PeerInfo::Memory).await });
    Client::connect(ours, hello("test", Vec::new()))
        .await
        .unwrap()
}

async fn open(c: &Client, cwd: &Path) -> PtyInfo {
    let r = c
        .call(Rpc::PtyOpen {
            thread_id: None,
            cwd: Some(cwd.display().to_string()),
            cols: 80,
            rows: 24,
        })
        .await
        .unwrap();
    let RpcOk::Pty { pty } = r else {
        panic!("{r:?}")
    };
    pty
}

/// One viewer's channel as a client sees it.
struct View {
    channel: u32,
    screen: vt100::Parser,
    snapshots: usize,
    exit: Option<tandem_proto::PtyExitStatus>,
    closed: bool,
    raw: Vec<u8>,
}

impl View {
    fn new(channel: u32) -> Self {
        Self {
            channel,
            screen: vt100::Parser::new(
                std::num::NonZeroU16::new(24).unwrap(),
                std::num::NonZeroU16::new(80).unwrap(),
                100,
            ),
            snapshots: 0,
            exit: None,
            closed: false,
            raw: Vec::new(),
        }
    }

    fn apply(&mut self, payload: &[u8]) {
        match pty_wire::decode(payload).unwrap() {
            PtyMessage::Output(d) => {
                self.raw.extend_from_slice(d);
                self.screen.process(d);
            }
            PtyMessage::Snapshot { cols, rows, vt } => {
                self.snapshots += 1;
                self.screen = vt100::Parser::new(
                    std::num::NonZeroU16::new(rows).unwrap(),
                    std::num::NonZeroU16::new(cols).unwrap(),
                    100,
                );
                self.screen.process(vt);
            }
            PtyMessage::Resize { cols, rows } => self.screen.screen_mut().set_size(
                std::num::NonZeroU16::new(rows).unwrap(),
                std::num::NonZeroU16::new(cols).unwrap(),
            ),
            PtyMessage::Exit(e) => self.exit = Some(e),
        }
    }

    fn text(&self) -> String {
        self.screen.screen().contents()
    }
}

/// Waits for the channel labelled `label` to open.
async fn opened(c: &mut Client, label: &str) -> View {
    match c.next_channel_within(T).await.expect("channel opened") {
        ChannelEvent::Opened { channel, label: l } if l == label => View::new(channel),
        other => panic!("unexpected {other:?}"),
    }
}

/// Applies channel traffic (returning credit) until `pred` holds for one of `views`.
async fn pump_until(c: &mut Client, views: &mut [&mut View], pred: impl Fn(&[&mut View]) -> bool) {
    let deadline = tokio::time::Instant::now() + T;
    while !pred(views) {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(ev) = c.next_channel_within(left).await else {
            panic!(
                "timed out; screens: {:?}",
                views.iter().map(|v| v.text()).collect::<Vec<_>>()
            );
        };
        match ev {
            ChannelEvent::Data { channel, payload } => {
                if let Some(v) = views.iter_mut().find(|v| v.channel == channel) {
                    v.apply(&payload);
                }
                c.channel_consumed(channel, payload.len());
            }
            ChannelEvent::Closed { channel } => {
                if let Some(v) = views.iter_mut().find(|v| v.channel == channel) {
                    v.closed = true;
                }
            }
            ChannelEvent::Opened { .. } => panic!("unexpected open"),
        }
    }
}

#[tokio::test]
async fn open_type_reattach_and_close() {
    let dir = tempfile::tempdir().unwrap();
    let d = daemon(dir.path());
    let mut a = connect(&d).await;
    let info = open(&a, dir.path()).await;
    assert_eq!((info.cols, info.rows), (80, 24));
    assert_eq!(info.cwd, dir.path().display().to_string());
    let mut va = opened(&mut a, &info.channel_id.to_string()).await;

    // Keystrokes on the channel (no op_id per key) and through the RPC both reach the shell.
    a.channel_send(va.channel, pty_wire::output(b"echo from-$((6*7))\r"));
    pump_until(&mut a, &mut [&mut va], |v| v[0].text().contains("from-42")).await;
    a.call(Rpc::PtyInput {
        pty_id: info.pty_id,
        data: "echo via-rpc\r".into(),
    })
    .await
    .unwrap();
    pump_until(&mut a, &mut [&mut va], |v| {
        v[0].text().matches("via-rpc").count() >= 2
    })
    .await;

    // A second client attaches: it gets the screen so far as a snapshot, then live bytes.
    let mut b = connect(&d).await;
    let r = b
        .call(Rpc::PtyAttach {
            pty_id: info.pty_id,
        })
        .await
        .unwrap();
    let RpcOk::Pty { pty: binfo } = r else {
        panic!("{r:?}")
    };
    assert_ne!(binfo.channel_id, info.channel_id, "one channel per viewer");
    let mut vb = opened(&mut b, &binfo.channel_id.to_string()).await;
    pump_until(&mut b, &mut [&mut vb], |v| v[0].snapshots == 1).await;
    assert!(vb.text().contains("from-42") && vb.text().contains("via-rpc"));
    assert!(
        vb.raw.is_empty(),
        "history arrives as a snapshot, not a replay"
    );

    // Input from either viewer shows up on both.
    b.channel_send(vb.channel, pty_wire::output(b"echo shared-view\r"));
    pump_until(&mut b, &mut [&mut vb], |v| {
        v[0].text().matches("shared-view").count() >= 2
    })
    .await;
    pump_until(&mut a, &mut [&mut va], |v| {
        v[0].text().matches("shared-view").count() >= 2
    })
    .await;

    // Resize by one viewer reaches the other.
    a.call(Rpc::PtyResize {
        pty_id: info.pty_id,
        cols: 100,
        rows: 30,
    })
    .await
    .unwrap();
    pump_until(&mut b, &mut [&mut vb], |v| {
        v[0].screen.screen().size().1.get() == 100
    })
    .await;

    // pty.list sees it; detach (closing the channel) leaves it running.
    let RpcOk::Ptys { ptys } = a.call(Rpc::PtyList).await.unwrap() else {
        panic!()
    };
    assert_eq!(ptys.len(), 1);
    assert_eq!((ptys[0].cols, ptys[0].rows), (100, 30));
    b.channel_close(vb.channel);
    a.channel_send(va.channel, pty_wire::output(b"echo after-detach\r"));
    pump_until(&mut a, &mut [&mut va], |v| {
        v[0].text().matches("after-detach").count() >= 2
    })
    .await;

    // Exit: every viewer gets the status, then the channel closes.
    a.channel_send(va.channel, pty_wire::output(b"exit 5\r"));
    pump_until(&mut a, &mut [&mut va], |v| v[0].closed).await;
    assert_eq!(va.exit.unwrap().code, Some(5));
    let RpcOk::Ptys { ptys } = a.call(Rpc::PtyList).await.unwrap() else {
        panic!()
    };
    assert_eq!(ptys[0].exit.unwrap().code, Some(5), "kept until closed");
    a.call(Rpc::PtyClose {
        pty_id: info.pty_id,
    })
    .await
    .unwrap();
    let RpcOk::Ptys { ptys } = a.call(Rpc::PtyList).await.unwrap() else {
        panic!()
    };
    assert!(ptys.is_empty());
    let err = a
        .call(Rpc::PtyAttach {
            pty_id: info.pty_id,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

/// A client that stops returning credit: the program is not paced, the daemon holds at most
/// the window plus `PTY_HIGH_WATER` for it, and when the client catches up it gets a snapshot
/// of the final screen instead of megabytes of backlog.
#[tokio::test]
async fn slow_viewer_skips_ahead_with_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let d = daemon(dir.path());
    let mut a = connect(&d).await;
    let info = open(&a, dir.path()).await;
    let mut va = opened(&mut a, &info.channel_id.to_string()).await;
    a.channel_send(
        va.channel,
        pty_wire::output(b"head -c 8000000 /dev/zero | tr '\\0' z; echo; echo FLOOD-DONE\r"),
    );
    // Don't return credit until the flood is over.
    let pty = d.terminals().unwrap().clone();
    // The typed command line contains the marker too; the output is a line of its own.
    let done = |t: &str| t.lines().any(|l| l.trim() == "FLOOD-DONE");
    let mut held = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while tokio::time::Instant::now() < deadline {
        if done(&pty.screen_text(info.pty_id).unwrap()) {
            break;
        }
        while let Some(ChannelEvent::Data { channel, payload }) =
            a.next_channel_within(Duration::from_millis(5)).await
        {
            held.push((channel, payload));
        }
    }
    assert!(done(&pty.screen_text(info.pty_id).unwrap()));
    while let Some(ChannelEvent::Data { channel, payload }) =
        a.next_channel_within(Duration::from_millis(50)).await
    {
        held.push((channel, payload));
    }
    let received: usize = held.iter().map(|(_, p)| p.len()).sum();
    assert!(
        received <= 256 * 1024 + 64 * 1024,
        "the window bounds what was sent without credit ({received} bytes)"
    );
    for (channel, payload) in held {
        va.apply(&payload);
        a.channel_consumed(channel, payload.len());
    }
    pump_until(&mut a, &mut [&mut va], |v| {
        done(&v[0].text()) && v[0].snapshots >= 1
    })
    .await;
    let total_raw = va.raw.len();
    assert!(
        total_raw < 4_000_000,
        "most of the 8 MB flood was skipped ({total_raw} bytes)"
    );
    a.call(Rpc::PtyClose {
        pty_id: info.pty_id,
    })
    .await
    .unwrap();
    pump_until(&mut a, &mut [&mut va], |v| v[0].closed).await;
}

/// A paste far bigger than the PTY's input queue into a program that is not reading yet: the
/// daemon holds the channel's credit instead of dropping input, so every byte arrives.
#[tokio::test]
async fn a_big_paste_into_a_busy_program_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let d = daemon(dir.path());
    let mut a = connect(&d).await;
    let info = open(&a, dir.path()).await;
    let mut va = opened(&mut a, &info.channel_id.to_string()).await;
    // Raw mode: the tty neither edits nor echoes, and blocks the writer once its buffer is
    // full. The program sleeps first, so the paste backs up into the daemon.
    a.channel_send(
        va.channel,
        pty_wire::output(b"stty raw -echo; echo RE''ADY; sleep 2; head -c 3000000 | wc -c\r"),
    );
    pump_until(&mut a, &mut [&mut va], |v| {
        v[0].text().lines().any(|l| l.trim() == "READY")
    })
    .await;
    let chunk = vec![b'x'; 4096];
    let mut sent = 0;
    while sent < 3_000_000 {
        let n = chunk.len().min(3_000_000 - sent);
        a.channel_send(va.channel, pty_wire::output(&chunk[..n]));
        sent += n;
    }
    pump_until(&mut a, &mut [&mut va], |v| {
        v[0].text().lines().any(|l| l.trim() == "3000000")
    })
    .await;
    a.call(Rpc::PtyClose {
        pty_id: info.pty_id,
    })
    .await
    .unwrap();
}

/// A mutation re-sent with its op_id after a reconnect runs once (SPEC §3): a second
/// `pty.open` attaches to the shell the first one spawned, a second `pty.input` types nothing.
#[tokio::test]
async fn resent_pty_mutations_run_once() {
    let dir = tempfile::tempdir().unwrap();
    let d = daemon(dir.path());
    let mut a = connect(&d).await;
    let op = tandem_proto::OpId::new();
    let open_rpc = Rpc::PtyOpen {
        thread_id: None,
        cwd: Some(dir.path().display().to_string()),
        cols: 80,
        rows: 24,
    };
    let RpcOk::Pty { pty: first } = a.call_with(Some(op), open_rpc.clone()).await.unwrap() else {
        panic!()
    };
    let mut va = opened(&mut a, &first.channel_id.to_string()).await;
    // The reply was lost; the client reconnects and sends the same op again.
    let mut b = connect(&d).await;
    let RpcOk::Pty { pty: again } = b.call_with(Some(op), open_rpc).await.unwrap() else {
        panic!()
    };
    assert_eq!(again.pty_id, first.pty_id, "no second shell");
    let mut vb = opened(&mut b, &again.channel_id.to_string()).await;
    let RpcOk::Ptys { ptys } = b.call(Rpc::PtyList).await.unwrap() else {
        panic!()
    };
    assert_eq!(ptys.len(), 1);

    let input_op = tandem_proto::OpId::new();
    let input = Rpc::PtyInput {
        pty_id: first.pty_id,
        data: "echo once-$((20+3))\r".into(),
    };
    a.call_with(Some(input_op), input.clone()).await.unwrap();
    b.call_with(Some(input_op), input).await.unwrap();
    a.call(Rpc::PtyInput {
        pty_id: first.pty_id,
        data: "echo END-$((1+1))\r".into(),
    })
    .await
    .unwrap();
    pump_until(&mut a, &mut [&mut va], |v| {
        v[0].text().lines().any(|l| l.trim() == "END-2")
    })
    .await;
    let runs = va.text().lines().filter(|l| l.trim() == "once-23").count();
    assert_eq!(runs, 1, "{}", va.text());
    pump_until(&mut b, &mut [&mut vb], |v| v[0].snapshots >= 1).await;
    a.call(Rpc::PtyClose {
        pty_id: first.pty_id,
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn bad_requests() {
    let dir = tempfile::tempdir().unwrap();
    let d = daemon(dir.path());
    let a = connect(&d).await;
    let err = a
        .call(Rpc::PtyOpen {
            thread_id: None,
            cwd: Some("relative/dir".into()),
            cols: 80,
            rows: 24,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    let err = a
        .call(Rpc::PtyOpen {
            thread_id: None,
            cwd: None,
            cols: 0,
            rows: 24,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    let err = a
        .call(Rpc::PtyOpen {
            thread_id: Some(ThreadId::new()),
            cwd: None,
            cols: 80,
            rows: 24,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound, "unknown thread");
    let err = a
        .call(Rpc::PtyResize {
            pty_id: tandem_proto::PtyId::new(),
            cols: 1,
            rows: 1,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    let RpcOk::Forwards { forwards } = a.call(Rpc::ForwardList).await.unwrap() else {
        panic!()
    };
    assert!(forwards.is_empty());
}

#[tokio::test]
async fn detected_ports_reach_the_shell_stream() {
    if std::process::Command::new("python3")
        .arg("-V")
        .output()
        .is_err()
    {
        eprintln!("skipping: no python3");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = daemon(dir.path());
    let mut a = connect(&d).await;
    a.call(Rpc::ShellSubscribe).await.unwrap();
    let info = open(&a, dir.path()).await;
    let _va = opened(&mut a, &info.channel_id.to_string()).await;
    a.call(Rpc::PtyInput {
        pty_id: info.pty_id,
        data: "python3 -c \"import socket,time;s=socket.socket();s.bind(('127.0.0.1',0));s.listen();print('PORT',s.getsockname()[1],flush=True);time.sleep(60)\"\r".into(),
    })
    .await
    .unwrap();
    let pty = d.terminals().unwrap().clone();
    let mut port = 0u16;
    for _ in 0..500 {
        let text = pty.screen_text(info.pty_id).unwrap();
        if let Some(p) = text
            .lines()
            .find_map(|l| l.strip_prefix("PORT "))
            .and_then(|p| p.trim().parse().ok())
        {
            port = p;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_ne!(port, 0);
    // The periodic scan (2 s) publishes the change on the shell stream.
    let deadline = tokio::time::Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = a.next_within(left).await.expect("forwards change").msg;
        if let ServerMsg::Shell {
            change: ShellChange::Forwards { forwards },
            ..
        } = msg
            && let Some(f) = forwards.iter().find(|f| f.port == port)
        {
            assert_eq!(f.pty_id, Some(info.pty_id));
            break;
        }
    }
    let RpcOk::Forwards { forwards } = a.call(Rpc::ForwardList).await.unwrap() else {
        panic!()
    };
    assert!(forwards.iter().any(|f| f.port == port && f.detected));
    a.call(Rpc::PtyClose {
        pty_id: info.pty_id,
    })
    .await
    .unwrap();
}
