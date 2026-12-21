//! The whole connection stack in memory: transport → Noise_IKpsk2 → framed zstd → mux.

use std::time::Duration;

use bytes::Bytes;
use tandem_mux::{CONTROL_CHANNEL, ChannelOptions, Mux, MuxEvent, Priority, Side};
use tandem_wire::framed::WRITE_HIGH_WATER;
use tandem_wire::noise::{generate_keypair, prologue};
use tandem_wire::transport::memory_pair;
use tandem_wire::{FrameReader, FrameWriter, NoiseKeys, NoiseStream, Transport};
use tokio::sync::mpsc;

enum Cmd {
    Open(ChannelOptions, Bytes),
    Send(u32, Bytes, bool),
}

fn apply(mux: &mut Mux, cmd: Cmd) {
    match cmd {
        Cmd::Open(o, label) => {
            mux.open(o, label).unwrap();
        }
        Cmd::Send(ch, p, z) => mux.send(ch, p, z).unwrap(),
    }
}

/// A minimal connection driver: a reader task feeds frames in, the main loop owns the mux and
/// the writer and pulls frames only while the write buffer is under the high-water mark.
fn spawn_driver<T: Transport>(
    t: T,
    side: Side,
) -> (
    mpsc::UnboundedSender<Cmd>,
    mpsc::UnboundedReceiver<MuxEvent>,
) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (r, w) = tokio::io::split(t);
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut reader = FrameReader::new(r, true).unwrap();
        while let Ok(Some(f)) = reader.read_frame().await {
            if frame_tx.send(f).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut mux = Mux::new(side);
        let mut writer = FrameWriter::new(w, true).unwrap();
        loop {
            while let Some(ev) = mux.poll_event() {
                if let MuxEvent::Opened { channel, .. } = &ev {
                    mux.accept(*channel).unwrap();
                }
                if let MuxEvent::Message {
                    channel, payload, ..
                } = &ev
                {
                    mux.consumed(*channel, payload.len() as u32).unwrap();
                }
                if ev_tx.send(ev).is_err() {
                    return;
                }
            }
            // Take whatever already arrived without blocking, so commands and peer frames are
            // handled between write batches even during a flood.
            let mut progressed = false;
            while let Ok(f) = frame_rx.try_recv() {
                mux.handle_frame(f, 0).unwrap();
                progressed = true;
            }
            while let Ok(c) = cmd_rx.try_recv() {
                apply(&mut mux, c);
                progressed = true;
            }
            if progressed {
                continue;
            }
            while writer.buffered() < WRITE_HIGH_WATER {
                let Some(f) = mux.poll_transmit() else { break };
                writer.feed(f).unwrap();
            }
            if writer.buffered() > 0 {
                writer.flush().await.unwrap();
                continue;
            }
            tokio::select! {
                f = frame_rx.recv() => match f {
                    Some(f) => mux.handle_frame(f, 0).unwrap(),
                    None => return,
                },
                c = cmd_rx.recv() => match c {
                    Some(c) => apply(&mut mux, c),
                    None => return,
                },
            }
        }
    });
    (cmd_tx, ev_rx)
}

async fn noise_pair(buffer: usize) -> (impl Transport, impl Transport) {
    let (cpriv, cpub) = generate_keypair().unwrap();
    let (dpriv, dpub) = generate_keypair().unwrap();
    let psk = [42u8; 32];
    let pro = prologue("01KBGR4F01E40R2081040G2081", "relay.tandem.dev");
    let ck = NoiseKeys {
        local_private: cpriv,
        remote_public: Some(dpub),
        psk,
        prologue: pro.clone(),
    };
    let dk = NoiseKeys {
        local_private: dpriv,
        remote_public: None,
        psk,
        prologue: pro,
    };
    let (a, b) = memory_pair(buffer);
    let daemon = tokio::spawn(async move { NoiseStream::accept(b, &dk, b"welcome").await });
    let (client, welcome) = NoiseStream::connect(a, &ck, b"hello").await.unwrap();
    let (daemon, hello) = daemon.await.unwrap().unwrap();
    assert_eq!((&hello[..], &welcome[..]), (&b"hello"[..], &b"welcome"[..]));
    assert_eq!(daemon.remote_static(), Some(cpub));
    assert_eq!(client.handshake_hash(), daemon.handshake_hash());
    (client, daemon)
}

async fn next_message(rx: &mut mpsc::UnboundedReceiver<MuxEvent>) -> (u32, Bytes, bool) {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out")
            .expect("driver ended");
        if let MuxEvent::Message {
            channel,
            payload,
            compressed,
        } = ev
        {
            return (channel, payload, compressed);
        }
    }
}

#[tokio::test]
async fn messages_cross_noise_zstd_and_mux() {
    let (client, daemon) = noise_pair(64 * 1024).await;
    let (ctx, mut crx) = spawn_driver(client, Side::Client);
    let (dtx, mut drx) = spawn_driver(daemon, Side::Daemon);

    ctx.send(Cmd::Send(
        CONTROL_CHANNEL,
        Bytes::from_static(b"Hello{}"),
        false,
    ))
    .unwrap();
    assert_eq!(
        next_message(&mut drx).await,
        (CONTROL_CHANNEL, Bytes::from_static(b"Hello{}"), false)
    );
    ctx.send(Cmd::Open(
        ChannelOptions::default(),
        Bytes::from_static(b"thread"),
    ))
    .unwrap();
    let event: Bytes = br#"{"type":"event","seq":1,"text":"the quick brown fox"}"#
        .repeat(5_000)
        .into();
    // Channel 3 is the client's first (1 and 2 are reserved for the daemon).
    ctx.send(Cmd::Send(3, event.clone(), true)).unwrap();
    let (ch, got, compressed) = next_message(&mut drx).await;
    assert_eq!((ch, compressed), (3, true));
    assert_eq!(got, event);
    dtx.send(Cmd::Send(3, Bytes::from_static(b"ack"), true))
        .unwrap();
    assert_eq!(
        next_message(&mut crx).await,
        (3, Bytes::from_static(b"ack"), true)
    );
}

#[tokio::test]
async fn bulk_flood_does_not_hold_back_control_end_to_end() {
    let (client, daemon) = noise_pair(16 * 1024).await;
    let (ctx, _crx) = spawn_driver(client, Side::Client);
    let (_dtx, mut drx) = spawn_driver(daemon, Side::Daemon);

    // A window big enough that only the scheduler, not credit, can keep control ahead.
    let bulk = ChannelOptions {
        priority: Priority::Bulk,
        initial_window: 16 << 20,
        ..ChannelOptions::default()
    };
    ctx.send(Cmd::Open(bulk, Bytes::new())).unwrap();
    let (msgs, size) = (64, 32 * 1024);
    // Incompressible, so wire bytes match plaintext: the latency bound is in wire bytes, and
    // zeros would fit the whole flood into one write batch.
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..msgs {
        let noise: Vec<u8> = (0..size)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        ctx.send(Cmd::Send(3, noise.into(), true)).unwrap();
    }
    // Let the flood get going before the approval is queued.
    let (ch, _, _) = next_message(&mut drx).await;
    assert_eq!(ch, 3);
    ctx.send(Cmd::Send(
        CONTROL_CHANNEL,
        Bytes::from_static(b"approve"),
        false,
    ))
    .unwrap();
    let mut bulk_before = 0;
    loop {
        let (ch, p, _) = next_message(&mut drx).await;
        if ch == CONTROL_CHANNEL {
            assert_eq!(&p[..], b"approve");
            break;
        }
        bulk_before += 1;
    }
    // What gets ahead is what was already below the mux (a 64 KiB write batch, the pipe, the
    // receiver's queue) plus the test task's own wake-up lag; the single-threaded runtime makes
    // that count deterministic (13 today). FIFO would have put all 63 remaining messages first.
    assert!(
        bulk_before < 24,
        "{bulk_before} bulk messages overtook the approval"
    );
    for _ in 0..msgs - 1 - bulk_before {
        let (ch, p, _) = next_message(&mut drx).await;
        assert_eq!((ch, p.len()), (3, size));
    }
}
