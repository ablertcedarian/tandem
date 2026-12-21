//! M5 wire track, in process: the channel plan and zstd as the daemon actually routes them
//! (`docs/M5-INTERFACES.md` §1). A tap under the client's transport records every byte the
//! daemon sends (and, separately, every byte the client writes), so the tests check frames as
//! they were on the wire: which channel, whether COMPRESSED. The last tests drive pre-M5
//! channel numbering (client channels from 1, daemon channels from 2) against the new code.

use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use tandem_mux::{Flags, Frame, FrameType};
use tandem_proto::channels::ChannelClass;
use tandem_proto::{
    ClientMsg, ErrorCode, HarnessKind, HarnessRef, InteractionMode, Rpc, RpcOk, RuntimeMode,
    Selection, ServerMsg, ThreadId, TurnInput, caps, codec,
};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::accounts::AccountsConfig;
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, hello};
use tandemd::harness::fake::FakeHarness;
use tandemd::harness::{Caps, Harness};
use tandemd::link::{Inbound, Link};
use tandemd::serve::open_daemon_with;
use tandemd::transport::TandemPaths;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

fn fake_daemon(home: &Path) -> Daemon {
    let text = "the quick brown fox jumps over the lazy dog; ".repeat(40);
    let turn = FakeHarness::streaming_text(&text, 30, Duration::from_millis(1));
    let fake: Arc<dyn Harness> = Arc::new(FakeHarness::new(Caps::default(), vec![turn; 4]));
    let paths = TandemPaths::new(home);
    paths.ensure_dirs().unwrap();
    let accounts = AccountsConfig::sandboxed(
        &home.join("accounts"),
        home.join("no-claude"),
        home.join("no-codex"),
    );
    open_daemon_with(&paths, vec![fake], ActorConfig::default(), accounts).unwrap()
}

/// Records what is read through it (`seen`) and what is written through it (`sent`).
struct Tap<T> {
    inner: T,
    seen: Arc<Mutex<Vec<u8>>>,
    sent: Arc<Mutex<Vec<u8>>>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Tap<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        let new = buf.filled()[before..].to_vec();
        self.seen.lock().unwrap().extend_from_slice(&new);
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Tap<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = r {
            self.sent.lock().unwrap().extend_from_slice(&buf[..n]);
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn frames(bytes: &[u8]) -> Vec<Frame> {
    let mut buf = BytesMut::from(bytes);
    std::iter::from_fn(|| Frame::decode(&mut buf).unwrap()).collect()
}

type Bytes2 = Arc<Mutex<Vec<u8>>>;

async fn tapped(d: &Daemon, caps: Vec<String>) -> (Client, Bytes2) {
    let (c, seen, _) = tapped_both(d, caps).await;
    (c, seen)
}

/// Like `tapped`, also returning what the client wrote.
async fn tapped_both(d: &Daemon, caps: Vec<String>) -> (Client, Bytes2, Bytes2) {
    let (ours, theirs) = memory_pair(64 * 1024);
    let dd = d.clone();
    tokio::spawn(async move { dd.serve(theirs, PeerInfo::Memory).await });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let tap = Tap {
        inner: ours,
        seen: seen.clone(),
        sent: sent.clone(),
    };
    let mut h = hello("tap", Vec::new());
    h.caps = caps;
    (Client::connect(tap, h).await.unwrap(), seen, sent)
}

async fn streamed_turn(c: &mut Client) -> ThreadId {
    let selection = Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("fake".into()),
        },
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::FullAccess,
        interaction: InteractionMode::Default,
    };
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("wire".into()),
            selection: Some(selection),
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
            text: "go".into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    loop {
        let r = c
            .next_within(Duration::from_secs(20))
            .await
            .expect("run.completed");
        if let ServerMsg::Event(e) = &r.msg
            && matches!(e.event, tandem_proto::Event::RunCompleted { .. })
        {
            return t;
        }
    }
}

/// With both caps: the handshake and secret-class traffic stay on channel 0 uncompressed, the
/// thread stream rides channel 2 compressed, replies to channel-1 calls come back on 1, and the
/// stream compresses well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_frames_stay_plain_on_zero_and_the_stream_compresses() {
    let home = tempfile::tempdir().unwrap();
    let d = fake_daemon(home.path());
    let (mut c, seen, sent) = tapped_both(&d, tandemd::link::wire_caps()).await;
    assert_eq!(c.welcome.caps, [caps::CHANNELS, caps::ZSTD]);
    streamed_turn(&mut c).await;
    // A secret-class call: it goes on 0 and its reply comes back on 0.
    let reply = c
        .call(Rpc::McpSecretSet {
            name: "k".into(),
            value: Some("hunter2-secret".into()),
        })
        .await;
    assert!(reply.is_ok(), "{reply:?}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Client to daemon: the secret value only ever crosses on channel 0, uncompressed (so it
    // is readable in the clear frame), and channel-1 calls are compressed.
    let up = frames(&sent.lock().unwrap());
    let up_data: Vec<&Frame> = up.iter().filter(|f| f.ty == FrameType::Data).collect();
    let secret_frames: Vec<&&Frame> = up_data
        .iter()
        .filter(|f| {
            f.payload
                .windows(b"hunter2-secret".len())
                .any(|w| w == b"hunter2-secret")
        })
        .collect();
    assert_eq!(secret_frames.len(), 1, "the secret call went out once");
    assert_eq!(secret_frames[0].channel, 0);
    assert!(!secret_frames[0].flags.contains(Flags::COMPRESSED));
    assert!(
        up_data
            .iter()
            .filter(|f| f.channel == 0)
            .all(|f| !f.flags.contains(Flags::COMPRESSED))
    );
    let calls: Vec<&&Frame> = up_data.iter().filter(|f| f.channel == 1).collect();
    assert!(calls.len() >= 2, "ordinary calls ride channel 1");
    assert!(calls.iter().all(|f| f.flags.contains(Flags::COMPRESSED)));
    let wire = frames(&seen.lock().unwrap());
    let data: Vec<&Frame> = wire.iter().filter(|f| f.ty == FrameType::Data).collect();
    let on = |ch: u32| data.iter().filter(move |f| f.channel == ch);
    assert!(
        on(0).all(|f| !f.flags.contains(Flags::COMPRESSED)),
        "channel 0 is never compressed"
    );
    // The Welcome is the first channel-0 frame, readable as is.
    let first = on(0).next().unwrap();
    assert!(matches!(
        codec::decode::<ServerMsg>(&first.payload).unwrap(),
        ServerMsg::Welcome(_)
    ));
    assert!(on(0).count() >= 2, "the secret call's reply came back on 0");
    let events: Vec<_> = on(2).collect();
    assert!(!events.is_empty());
    assert!(events.iter().all(|f| f.flags.contains(Flags::COMPRESSED)));
    assert!(on(1).all(|f| f.flags.contains(Flags::COMPRESSED)));
    assert!(
        on(1).count() >= 3,
        "replies to channel-1 calls ride channel 1"
    );
    // OPENs for 1 and 2 right behind the Welcome.
    let opens: Vec<u32> = wire
        .iter()
        .filter(|f| f.ty == FrameType::Open)
        .map(|f| f.channel)
        .collect();
    assert_eq!(&opens[..2], &[1, 2]);
    let stats = c.wire_stats();
    assert!(stats.compressed_in > 0, "{stats:?}");
}

/// A pre-M5 client (no caps) gets exactly the old wire: one channel, nothing compressed; and
/// streams of the same turn cost clearly more bytes than with zstd.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_clients_stay_on_channel_zero_uncompressed() {
    let home = tempfile::tempdir().unwrap();
    let d = fake_daemon(home.path());
    let (mut old, seen_old) = tapped(&d, Vec::new()).await;
    assert!(old.welcome.caps.is_empty());
    streamed_turn(&mut old).await;
    let old_wire = frames(&seen_old.lock().unwrap());
    assert!(
        old_wire
            .iter()
            .all(|f| f.channel == 0 && !f.flags.contains(Flags::COMPRESSED)),
        "old client saw a non-zero channel or compression"
    );
    let (mut new, seen_new) = tapped(&d, tandemd::link::wire_caps()).await;
    streamed_turn(&mut new).await;
    let (a, b) = (
        seen_old.lock().unwrap().len(),
        seen_new.lock().unwrap().len(),
    );
    assert!(b * 2 < a, "zstd {b} B vs plain {a} B");
    // Channels without zstd: the plan, nothing compressed.
    let (mut mid, seen_mid) = tapped(&d, vec![caps::CHANNELS.to_owned()]).await;
    assert_eq!(mid.welcome.caps, [caps::CHANNELS]);
    streamed_turn(&mut mid).await;
    let mid_wire = frames(&seen_mid.lock().unwrap());
    assert!(mid_wire.iter().any(|f| f.channel == 2));
    assert!(
        mid_wire
            .iter()
            .all(|f| !f.flags.contains(Flags::COMPRESSED))
    );
}

/// A call that carries a secret but arrives on the compressible control channel (a client bug)
/// is answered `InvalidArgument` on that channel and not processed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_call_on_the_control_channel_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let d = fake_daemon(home.path());
    let (ours, theirs) = memory_pair(64 * 1024);
    let dd = d.clone();
    tokio::spawn(async move { dd.serve(theirs, PeerInfo::Memory).await });
    let mut link = Link::new(ours, tandem_mux::Side::Client).unwrap();
    let mut h = hello("buggy", Vec::new());
    h.caps = vec![caps::CHANNELS.to_owned()];
    link.send(Bytes::from(codec::encode(&ClientMsg::Hello(h)).unwrap()))
        .unwrap();
    let mut inbound = Vec::new();
    let mut sent = false;
    loop {
        if link.plan() && !sent {
            let call = ClientMsg::Call {
                id: 7,
                op_id: Some(tandem_proto::OpId::new()),
                rpc: Rpc::McpSecretSet {
                    name: "leak".into(),
                    value: Some("s3cret".into()),
                },
            };
            // Force it onto channel 1, as a buggy client would.
            link.send_class(
                ChannelClass::Control,
                codec::encode(&call).unwrap().into(),
                false,
            )
            .unwrap();
            sent = true;
        }
        link.fill().unwrap();
        if link.writer.buffered() > 0 {
            link.writer.flush().await.unwrap();
        }
        let frame = tokio::time::timeout(Duration::from_secs(10), link.frames.recv())
            .await
            .expect("frame in time");
        link.on_frame(frame, &mut inbound);
        for ev in inbound.drain(..) {
            if let Inbound::Payload {
                channel, payload, ..
            } = ev
                && let ServerMsg::Err { id: 7, error } = codec::decode(&payload).unwrap()
            {
                assert_eq!(channel, 1, "answered on the channel it came on");
                assert_eq!(error.code, ErrorCode::InvalidArgument);
                return;
            }
        }
    }
}

/// The blob ref the daemon computes for `bytes`, via a throwaway store.
async fn blob_ref_of(bytes: &[u8]) -> tandem_proto::BlobRef {
    let dir = tempfile::tempdir().unwrap();
    let store = tandem_store::Store::open(dir.path().join("x.db"), Default::default()).unwrap();
    store.blob_put(bytes.to_vec()).await.unwrap()
}

/// A pre-M5 client numbers its first channel 1 (the M3 UI and the base tandem-client did). Its
/// upload on channel 1 must still work against the M5 daemon: the frames for channel 1 are
/// written and read raw here, exactly as the old numbering puts them on the wire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pre_m5_client_uploads_on_channel_one() {
    let home = tempfile::tempdir().unwrap();
    let d = fake_daemon(home.path());
    let (ours, theirs) = memory_pair(64 * 1024);
    let dd = d.clone();
    tokio::spawn(async move { dd.serve(theirs, PeerInfo::Memory).await });
    let mut link = Link::new(ours, tandem_mux::Side::Client).unwrap();
    let mut h = hello("old-ui", Vec::new());
    h.caps.clear();
    link.send(Bytes::from(codec::encode(&ClientMsg::Hello(h)).unwrap()))
        .unwrap();
    let body: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let expected = blob_ref_of(&body).await;
    let req = tandem_proto::UploadRequest {
        mime: "application/octet-stream".into(),
        size: body.len() as u64,
        sha256: expected.sha256.clone(),
        thread_id: None,
    };
    let open = tandem_mux::OpenParams {
        priority: tandem_mux::Priority::Bulk,
        secret: false,
        initial_window: tandem_mux::INITIAL_WINDOW,
        label: Bytes::from(serde_json::to_vec(&req).unwrap()),
    };
    link.fill().unwrap();
    link.writer
        .feed(Frame::new(FrameType::Open, 1, open.encode()))
        .unwrap();
    link.writer.flush().await.unwrap();
    let mut acked = false;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), link.frames.recv())
            .await
            .expect("frame in time")
            .expect("link open")
            .unwrap();
        if frame.channel == 1 {
            match frame.ty {
                FrameType::OpenAck => {
                    acked = true;
                    let chunks: Vec<&[u8]> = body.chunks(16 * 1024).collect();
                    for (i, chunk) in chunks.iter().enumerate() {
                        let mut f = Frame::new(FrameType::Data, 1, Bytes::copy_from_slice(chunk));
                        if i + 1 == chunks.len() {
                            f.flags = Flags::FIN;
                        }
                        link.writer.feed(f).unwrap();
                    }
                    link.writer.flush().await.unwrap();
                }
                FrameType::Data => {
                    assert!(acked);
                    let reply: ServerMsg = codec::decode(&frame.payload).unwrap();
                    let ServerMsg::Ok {
                        result: RpcOk::Blob { blob },
                        ..
                    } = reply
                    else {
                        panic!("unexpected {reply:?}")
                    };
                    assert_eq!(blob, expected);
                    return;
                }
                FrameType::Close => panic!("the daemon closed the old client's upload channel"),
                _ => {}
            }
            continue;
        }
        let mut inbound = Vec::new();
        link.on_frame(Some(Ok(frame)), &mut inbound);
        for ev in inbound {
            if let Inbound::Closed(why) = ev {
                panic!("connection closed: {why}");
            }
        }
        link.fill().unwrap();
        if link.writer.buffered() > 0 {
            link.writer.flush().await.unwrap();
        }
    }
}

/// A pre-M5 daemon numbers its first channel 2 (a PTY view). The M5 client link must treat it
/// as an ordinary channel: surface the OPEN, wait for the application's accept, and hand its
/// bytes over as channel data, not as an L3 events payload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pre_m5_daemon_opens_a_pty_view_on_channel_two() {
    let (ours, theirs) = memory_pair(64 * 1024);
    let mut link = Link::new(ours, tandem_mux::Side::Client).unwrap();
    let (r, w) = tokio::io::split(theirs);
    let mut old_r = tandem_wire::FrameReader::new(r, false).unwrap();
    let mut old_w = tandem_wire::FrameWriter::new(w, false).unwrap();
    let pty = tandem_mux::OpenParams {
        priority: tandem_mux::Priority::Pty,
        secret: false,
        initial_window: tandem_mux::INITIAL_WINDOW,
        label: Bytes::from_static(b"pty:view"),
    };
    old_w
        .feed(Frame::new(FrameType::Open, 2, pty.encode()))
        .unwrap();
    old_w.flush().await.unwrap();
    let next = |link: &mut Link<_>| {
        let f = link.frames.try_recv().ok();
        let mut out = Vec::new();
        if let Some(f) = f {
            link.on_frame(Some(f), &mut out);
        }
        out
    };
    let mut got = Vec::new();
    for _ in 0..200 {
        got.extend(next(&mut link));
        if !got.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        matches!(&got[..], [Inbound::Opened { channel: 2, label }] if &label[..] == b"pty:view"),
        "{got:?}"
    );
    assert!(!link.plan());
    link.mux.accept(2).unwrap();
    link.fill().unwrap();
    link.writer.flush().await.unwrap();
    let ack = tokio::time::timeout(Duration::from_secs(5), old_r.read_frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!((ack.ty, ack.channel), (FrameType::OpenAck, 2));
    let mut data = Frame::new(FrameType::Data, 2, Bytes::from_static(b"\x1b[1mprompt$ "));
    data.flags = Flags::FIN;
    old_w.feed(data).unwrap();
    old_w.flush().await.unwrap();
    let mut got = Vec::new();
    for _ in 0..200 {
        got.extend(next(&mut link));
        if !got.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        matches!(&got[..], [Inbound::ChannelData { channel: 2, payload }] if &payload[..] == b"\x1b[1mprompt$ "),
        "{got:?}"
    );
}
