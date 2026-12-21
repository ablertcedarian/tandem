use std::collections::HashMap;

use bytes::{Bytes, BytesMut};
use proptest::prelude::*;
use tandem_mux::frame::{OpenParams, ping_frame, window_frame};
use tandem_mux::mux::{DEAD_AFTER_MS, DEAD_AFTER_RELAY_MS, PING_INTERVAL_MS};
use tandem_mux::{
    CONTROL_CHANNEL, ChannelOptions, Flags, Frame, FrameType, INITIAL_WINDOW,
    MAX_COMPRESSIBLE_CHUNK, MAX_PAYLOAD, Mux, MuxError, MuxEvent, Priority, RESERVED_CONTROL,
    RESERVED_EVENTS, Side,
};

/// Moves every queued frame from `from` to `to` through the real byte codec.
fn deliver(from: &mut Mux, to: &mut Mux, now: u64) -> Result<usize, MuxError> {
    let mut buf = BytesMut::new();
    let mut n = 0;
    while let Some(f) = from.poll_transmit() {
        f.encode(&mut buf).unwrap();
        n += 1;
    }
    while let Some(f) = Frame::decode(&mut buf).unwrap() {
        to.handle_frame(f, now)?;
    }
    Ok(n)
}

fn pump(a: &mut Mux, b: &mut Mux) {
    while deliver(a, b, 0).unwrap() + deliver(b, a, 0).unwrap() > 0 {}
}

fn events(m: &mut Mux) -> Vec<MuxEvent> {
    std::iter::from_fn(|| m.poll_event()).collect()
}

fn opts(priority: Priority) -> ChannelOptions {
    ChannelOptions {
        priority,
        ..ChannelOptions::default()
    }
}

/// Client opens a channel, daemon accepts; returns the channel number.
fn open_pair(c: &mut Mux, d: &mut Mux, options: ChannelOptions) -> u32 {
    let ch = c.open(options, Bytes::from_static(b"label")).unwrap();
    pump(c, d);
    let Some(MuxEvent::Opened { channel, label, .. }) = d.poll_event() else {
        panic!("no Opened")
    };
    assert_eq!((channel, &label[..]), (ch, &b"label"[..]));
    d.accept(ch).unwrap();
    pump(c, d);
    assert_eq!(c.poll_event(), Some(MuxEvent::Accepted { channel: ch }));
    ch
}

fn new_pair() -> (Mux, Mux) {
    (Mux::new(Side::Client), Mux::new(Side::Daemon))
}

#[test]
fn lifecycle_open_message_close() {
    let (mut c, mut d) = new_pair();
    let ch = open_pair(&mut c, &mut d, opts(Priority::Events));
    // 1 and 2 are the daemon's reserved channels.
    assert_eq!(ch, 3);
    c.send(ch, Bytes::from_static(b"hello"), false).unwrap();
    d.send(ch, Bytes::from_static(b"back"), false).unwrap();
    pump(&mut c, &mut d);
    assert_eq!(
        events(&mut d),
        [MuxEvent::Message {
            channel: ch,
            payload: Bytes::from_static(b"hello"),
            compressed: false
        }]
    );
    assert!(
        matches!(&events(&mut c)[..], [MuxEvent::Message { payload, .. }] if payload == "back")
    );

    // Data queued before close still arrives, then the peer sees Closed exactly once.
    c.send(ch, Bytes::from_static(b"tail"), false).unwrap();
    c.close(ch).unwrap();
    assert_eq!(c.send(ch, Bytes::new(), false), Err(MuxError::Closed(ch)));
    pump(&mut c, &mut d);
    let ev = events(&mut d);
    assert!(matches!(&ev[0], MuxEvent::Message { payload, .. } if payload == "tail"));
    assert_eq!(ev[1], MuxEvent::Closed { channel: ch });
    assert!(events(&mut c).is_empty());
    // Both sides forgot the channel.
    assert_eq!(
        c.send(ch, Bytes::new(), false),
        Err(MuxError::UnknownChannel(ch))
    );
    assert_eq!(
        d.send(ch, Bytes::new(), false),
        Err(MuxError::UnknownChannel(ch))
    );
    // Numbers are never reused, and the daemon allocates even ones.
    assert_eq!(c.open(ChannelOptions::default(), Bytes::new()).unwrap(), 5);
    assert_eq!(d.open(ChannelOptions::default(), Bytes::new()).unwrap(), 4);
}

#[test]
fn refused_open_delivers_nothing() {
    let (mut c, mut d) = new_pair();
    let ch = c.open(ChannelOptions::default(), Bytes::new()).unwrap();
    c.send(ch, Bytes::from_static(b"early"), false).unwrap();
    // Nothing but the OPEN leaves before the ack.
    let open = c.poll_transmit().unwrap();
    assert_eq!(open.ty, FrameType::Open);
    assert_eq!(c.poll_transmit(), None);
    d.handle_frame(open, 0).unwrap();
    assert!(matches!(d.poll_event(), Some(MuxEvent::Opened { .. })));
    d.close(ch).unwrap();
    pump(&mut c, &mut d);
    assert_eq!(events(&mut c), [MuxEvent::Closed { channel: ch }]);
    assert!(events(&mut d).is_empty());
    assert_eq!(c.queued_bytes(ch), None);
}

#[test]
fn simultaneous_close_settles() {
    let (mut c, mut d) = new_pair();
    let ch = open_pair(&mut c, &mut d, ChannelOptions::default());
    c.close(ch).unwrap();
    d.close(ch).unwrap();
    pump(&mut c, &mut d);
    assert!(events(&mut c).is_empty() && events(&mut d).is_empty());
    assert_eq!(c.queued_bytes(ch), None);
    assert_eq!(d.queued_bytes(ch), None);
}

#[test]
fn large_message_fragments_with_fin_on_last() {
    let (mut c, mut d) = new_pair();
    let ch = open_pair(&mut c, &mut d, ChannelOptions::default());
    let msg: Bytes = (0..100_000u32).map(|i| i as u8).collect::<Vec<_>>().into();
    c.send(ch, msg.clone(), false).unwrap();
    let frames: Vec<Frame> = std::iter::from_fn(|| c.poll_transmit()).collect();
    assert_eq!(frames.len(), 100_000usize.div_ceil(MAX_PAYLOAD));
    for (i, f) in frames.iter().enumerate() {
        assert!(f.payload.len() <= MAX_PAYLOAD);
        assert_eq!(f.flags.contains(Flags::FIN), i == frames.len() - 1);
    }
    for f in frames {
        d.handle_frame(f, 0).unwrap();
    }
    assert_eq!(
        events(&mut d),
        [MuxEvent::Message {
            channel: ch,
            payload: msg,
            compressed: false
        }]
    );
    // An empty message is one empty FIN frame.
    c.send(ch, Bytes::new(), false).unwrap();
    let f = c.poll_transmit().unwrap();
    assert!(f.payload.is_empty() && f.flags.contains(Flags::FIN));
}

#[test]
fn credit_stops_the_sender_until_consumed() {
    let (mut c, mut d) = new_pair();
    let ch = open_pair(&mut c, &mut d, ChannelOptions::default());
    let msg = 4096;
    let count = 3 * INITIAL_WINDOW as usize / msg;
    for _ in 0..count {
        c.send(ch, vec![7u8; msg].into(), false).unwrap();
    }
    pump(&mut c, &mut d);
    // Exactly one window of messages crossed; the rest waits for the slow consumer.
    let window_msgs = INITIAL_WINDOW as usize / msg;
    assert_eq!(events(&mut d).len(), window_msgs);
    assert_eq!(c.queued_bytes(ch), Some((count - window_msgs) * msg));

    // A small consume stays below the batching threshold and sends no WINDOW.
    d.consumed(ch, msg as u32).unwrap();
    assert_eq!(d.poll_transmit(), None);
    // Over-reporting is clamped to what was delivered.
    d.consumed(ch, u32::MAX).unwrap();
    pump(&mut c, &mut d);
    assert_eq!(events(&mut d).len(), window_msgs);
    d.consumed(ch, INITIAL_WINDOW).unwrap();
    pump(&mut c, &mut d);
    assert_eq!(events(&mut d).len(), count - 2 * window_msgs);
    assert_eq!(c.queued_bytes(ch), Some(0));
}

#[test]
fn messages_larger_than_the_window_complete() {
    let (mut c, mut d) = new_pair();
    let options = ChannelOptions {
        initial_window: 1000,
        ..ChannelOptions::default()
    };
    let ch = open_pair(&mut c, &mut d, options);
    c.send(ch, vec![1u8; 10].into(), false).unwrap();
    c.send(ch, vec![2u8; 5_000].into(), false).unwrap();
    pump(&mut c, &mut d);
    // While the app holds the first message the mux does not credit the second one's
    // fragments, so the peer stays within one window.
    let ev = events(&mut d);
    assert!(matches!(&ev[..], [MuxEvent::Message { payload, .. }] if payload.len() == 10));
    assert_eq!(c.queued_bytes(ch), Some(5_000 - 990));
    d.consumed(ch, 10).unwrap();
    pump(&mut c, &mut d);
    let ev = events(&mut d);
    assert!(matches!(&ev[..], [MuxEvent::Message { payload, .. }] if payload.len() == 5_000));
    // Consuming it repays the mux's own grants: credit settles back to one window, less at
    // most the quarter window still batched on the receiver.
    d.consumed(ch, 5_000).unwrap();
    pump(&mut c, &mut d);
    for _ in 0..20 {
        c.send(ch, vec![3u8; 100].into(), false).unwrap();
    }
    pump(&mut c, &mut d);
    let n = events(&mut d).len();
    assert!((7..=10).contains(&n), "{n} messages crossed");
}

#[test]
fn small_windows_still_make_progress() {
    let (mut c, mut d) = new_pair();
    let options = ChannelOptions {
        initial_window: 1000,
        ..ChannelOptions::default()
    };
    let ch = open_pair(&mut c, &mut d, options);
    c.send(ch, vec![1u8; 50_000].into(), false).unwrap();
    let mut got = 0;
    for _ in 0..200 {
        pump(&mut c, &mut d);
        // Credit is consumed per frame; hand it back as the app would.
        d.consumed(ch, 1000).unwrap();
        for e in events(&mut d) {
            if let MuxEvent::Message { payload, .. } = e {
                got += payload.len();
            }
        }
    }
    assert_eq!(got, 50_000);
}

#[test]
fn credit_violation_is_fatal() {
    let mut d = Mux::new(Side::Daemon);
    let params = OpenParams {
        priority: Priority::Bulk,
        secret: false,
        initial_window: 100,
        label: Bytes::new(),
    };
    d.handle_frame(Frame::new(FrameType::Open, 3, params.encode()), 0)
        .unwrap();
    // DATA before the ack is a protocol error.
    assert!(matches!(
        d.handle_frame(Frame::new(FrameType::Data, 3, vec![0u8; 10]), 0),
        Err(MuxError::Protocol(_))
    ));
    d.accept(3).unwrap();
    let mut fin = |len| {
        let mut f = Frame::new(FrameType::Data, 3, vec![0u8; len]);
        f.flags = Flags::FIN;
        d.handle_frame(f, 0)
    };
    fin(60).unwrap();
    assert_eq!(fin(41), Err(MuxError::CreditViolation(3)));
    // A WINDOW that would inflate credit past the cap is rejected too.
    let mut c = Mux::new(Side::Client);
    assert_eq!(
        c.handle_frame(window_frame(CONTROL_CHANNEL, 40 << 20), 0),
        Err(MuxError::CreditViolation(CONTROL_CHANNEL))
    );
}

#[test]
fn flooding_bulk_cannot_delay_control_beyond_one_frame() {
    let (mut c, mut d) = new_pair();
    let bulk = open_pair(&mut c, &mut d, opts(Priority::Bulk));
    let pty = open_pair(&mut c, &mut d, opts(Priority::Pty));
    c.send(bulk, vec![0u8; 8 << 20].into(), false).unwrap();
    c.send(pty, vec![1u8; 1 << 20].into(), false).unwrap();
    // The writer is busy with one frame when the approval reply is queued.
    let in_flight = c.poll_transmit().unwrap();
    assert_eq!(in_flight.channel, pty);
    c.send(CONTROL_CHANNEL, Bytes::from_static(b"approve"), false)
        .unwrap();
    let next = c.poll_transmit().unwrap();
    assert_eq!(
        (next.channel, &next.payload[..]),
        (CONTROL_CHANNEL, &b"approve"[..])
    );
    // Credit-blocked bulk does not starve anything either: drain everything the windows allow.
    let rest: Vec<Frame> = std::iter::from_fn(|| c.poll_transmit()).collect();
    let pty_bytes: usize = rest
        .iter()
        .filter(|f| f.channel == pty)
        .map(|f| f.payload.len())
        .sum();
    assert_eq!(pty_bytes + in_flight.payload.len(), INITIAL_WINDOW as usize);
    // All PTY frames precede all bulk frames.
    let first_bulk = rest.iter().position(|f| f.channel == bulk).unwrap();
    assert!(rest[first_bulk..].iter().all(|f| f.channel == bulk));
}

#[test]
fn classes_are_strictly_ordered() {
    let (mut c, mut d) = new_pair();
    let order = [Priority::Bulk, Priority::Pty, Priority::Events];
    let chans: Vec<u32> = order
        .iter()
        .map(|p| open_pair(&mut c, &mut d, opts(*p)))
        .collect();
    let secret = open_pair(
        &mut c,
        &mut d,
        ChannelOptions {
            priority: Priority::Bulk,
            secret: true,
            ..ChannelOptions::default()
        },
    );
    for ch in &chans {
        c.send(*ch, vec![0u8; 100].into(), false).unwrap();
    }
    c.send(secret, vec![0u8; 100].into(), false).unwrap();
    let sent: Vec<u32> = std::iter::from_fn(|| c.poll_transmit())
        .map(|f| f.channel)
        .collect();
    // Secret rides the control class despite asking for bulk.
    assert_eq!(sent, [secret, chans[2], chans[1], chans[0]]);
}

#[test]
fn round_robin_within_a_class() {
    let (mut c, mut d) = new_pair();
    let a = open_pair(&mut c, &mut d, opts(Priority::Bulk));
    let b = open_pair(&mut c, &mut d, opts(Priority::Bulk));
    c.send(a, vec![0u8; 4 * MAX_PAYLOAD].into(), false).unwrap();
    c.send(b, vec![0u8; 4 * MAX_PAYLOAD].into(), false).unwrap();
    let sent: Vec<u32> = std::iter::from_fn(|| c.poll_transmit())
        .map(|f| f.channel)
        .collect();
    assert_eq!(sent, [a, b, a, b, a, b, a, b]);
}

#[test]
fn secret_channels_refuse_compression_both_ways() {
    let (mut c, mut d) = new_pair();
    assert_eq!(
        c.send(CONTROL_CHANNEL, Bytes::from_static(b"x"), true),
        Err(MuxError::SecretCompressed(CONTROL_CHANNEL))
    );
    let mut f = Frame::new(FrameType::Data, CONTROL_CHANNEL, &b"x"[..]);
    f.flags = Flags::FIN.with(Flags::COMPRESSED);
    assert_eq!(
        d.handle_frame(f, 0),
        Err(MuxError::SecretCompressed(CONTROL_CHANNEL))
    );

    // Compressible frames on ordinary channels are capped so zstd output fits a frame.
    let ch = open_pair(&mut c, &mut d, ChannelOptions::default());
    c.send(ch, vec![0u8; 40_000].into(), true).unwrap();
    let frames: Vec<Frame> = std::iter::from_fn(|| c.poll_transmit()).collect();
    assert!(
        frames
            .iter()
            .all(|f| f.flags.contains(Flags::COMPRESSED)
                && f.payload.len() <= MAX_COMPRESSIBLE_CHUNK)
    );
    for f in frames {
        d.handle_frame(f, 0).unwrap();
    }
    assert!(matches!(
        &events(&mut d)[..],
        [MuxEvent::Message { compressed: true, payload, .. }] if payload.len() == 40_000
    ));
}

#[test]
fn ping_pong_rtt_and_dead_peer() {
    let (mut c, mut d) = new_pair();
    c.on_tick(1_000);
    assert_eq!(c.poll_transmit(), None);
    c.on_tick(1_000 + PING_INTERVAL_MS);
    let ping = c.poll_transmit().unwrap();
    assert_eq!(ping.ty, FrameType::Ping);
    // Only one ping in flight.
    c.on_tick(2_000 + PING_INTERVAL_MS);
    assert_eq!(c.poll_transmit(), None);
    d.handle_frame(ping, 11_100).unwrap();
    let pong = d.poll_transmit().unwrap();
    assert_eq!(pong.ty, FrameType::Pong);
    c.handle_frame(pong, 11_042).unwrap();
    assert_eq!(c.poll_event(), Some(MuxEvent::Rtt { millis: 42 }));
    // A stray pong does not produce a second sample.
    c.handle_frame(ping_frame(FrameType::Pong, 999), 11_050)
        .unwrap();
    assert_eq!(c.poll_event(), None);

    c.on_tick(11_050 + DEAD_AFTER_MS - 1);
    assert_eq!(c.poll_event(), None);
    c.on_tick(11_050 + DEAD_AFTER_MS);
    assert_eq!(c.poll_event(), Some(MuxEvent::PeerDead));
    c.on_tick(11_050 + DEAD_AFTER_MS + 5_000);
    assert_eq!(c.poll_event(), None, "reported once");

    let mut r = Mux::new(Side::Client);
    r.set_dead_after(DEAD_AFTER_RELAY_MS);
    r.on_tick(0);
    r.on_tick(DEAD_AFTER_RELAY_MS);
    assert_eq!(
        events(&mut r).last(),
        Some(&MuxEvent::PeerDead),
        "relay timer applies"
    );
}

#[test]
fn channel_numbers_are_checked() {
    let mut d = Mux::new(Side::Daemon);
    let open = |ch| {
        let p = OpenParams {
            priority: Priority::Events,
            secret: false,
            initial_window: INITIAL_WINDOW,
            label: Bytes::new(),
        };
        Frame::new(FrameType::Open, ch, p.encode())
    };
    assert_eq!(
        d.handle_frame(open(2), 0),
        Err(MuxError::BadChannelNumber(2))
    );
    assert_eq!(
        d.handle_frame(open(0), 0),
        Err(MuxError::BadChannelNumber(0))
    );
    d.handle_frame(open(5), 0).unwrap();
    assert_eq!(
        d.handle_frame(open(3), 0),
        Err(MuxError::BadChannelNumber(3))
    );
    assert_eq!(
        d.handle_frame(open(5), 0),
        Err(MuxError::BadChannelNumber(5))
    );
    assert_eq!(d.close(CONTROL_CHANNEL), Err(MuxError::BadChannelNumber(0)));
    assert_eq!(
        d.handle_frame(Frame::new(FrameType::Close, 0, Bytes::new()), 0),
        Err(MuxError::BadChannelNumber(0))
    );
    assert!(matches!(
        d.handle_frame(Frame::new(FrameType::OpenAck, 9, Bytes::new()), 0),
        Err(MuxError::Protocol(_))
    ));
}

#[test]
fn goaway_stops_new_channels() {
    let (mut c, mut d) = new_pair();
    d.goaway(Bytes::from_static(b"{\"upgrade_required\":true}"))
        .unwrap();
    // The client opens before it sees GOAWAY; the daemon refuses without asking the app.
    let ch = c.open(ChannelOptions::default(), Bytes::new()).unwrap();
    pump(&mut c, &mut d);
    assert!(events(&mut d).is_empty());
    let ev = events(&mut c);
    assert!(ev.contains(&MuxEvent::Closed { channel: ch }));
    assert!(ev.iter().any(|e| matches!(e, MuxEvent::Goaway { .. })));
    assert_eq!(
        c.open(ChannelOptions::default(), Bytes::new()),
        Err(MuxError::GoingAway)
    );
    assert_eq!(
        d.open(ChannelOptions::default(), Bytes::new()),
        Err(MuxError::GoingAway)
    );
    // Channel 0 keeps working for the goodbye exchange.
    c.send(CONTROL_CHANNEL, Bytes::from_static(b"bye"), false)
        .unwrap();
    pump(&mut c, &mut d);
    assert!(matches!(&events(&mut d)[..], [MuxEvent::Message { .. }]));
}

#[test]
fn window_bounds_are_enforced() {
    let mut c = Mux::new(Side::Client);
    for w in [0, (16 << 20) + 1] {
        let o = ChannelOptions {
            initial_window: w,
            ..ChannelOptions::default()
        };
        assert!(matches!(
            c.open(o, Bytes::new()),
            Err(MuxError::Protocol(_))
        ));
    }
}

#[derive(Debug, Clone)]
struct Msg {
    chan: usize,
    len: usize,
    compressed: bool,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Any mix of messages over channels of any class and window arrives intact and in order
    /// per channel, with the byte stream cut at arbitrary points and credit returned lazily.
    #[test]
    fn messages_survive_fragmentation_and_flow_control(
        specs in proptest::collection::vec((0u8..4, any::<bool>(), 500u32..70_000), 1..5),
        msgs in proptest::collection::vec(
            (0usize..5, 0usize..60_000, any::<bool>())
                .prop_map(|(chan, len, compressed)| Msg { chan, len, compressed }),
            1..30,
        ),
        cuts in proptest::collection::vec(1usize..5000, 1..50),
        consume_every in 1usize..4,
    ) {
        let (mut c, mut d) = new_pair();
        let chans: Vec<(u32, bool)> = specs
            .iter()
            .map(|&(p, secret, w)| {
                let o = ChannelOptions {
                    priority: Priority::try_from(p).unwrap(),
                    secret,
                    initial_window: w,
                };
                (open_pair(&mut c, &mut d, o), secret)
            })
            .collect();
        let mut expected: HashMap<u32, Vec<Bytes>> = HashMap::new();
        for (i, m) in msgs.iter().enumerate() {
            let (ch, secret) = chans[m.chan % chans.len()];
            let payload: Bytes = (0..m.len).map(|j| (i * 31 + j) as u8).collect::<Vec<_>>().into();
            c.send(ch, payload.clone(), m.compressed && !secret).unwrap();
            expected.entry(ch).or_default().push(payload);
        }

        let mut got: HashMap<u32, Vec<Bytes>> = HashMap::new();
        let mut wire = BytesMut::new();
        let mut rx = BytesMut::new();
        let mut unconsumed: Vec<(u32, u32)> = Vec::new();
        let mut cut = cuts.iter().cycle();
        for round in 0..100_000 {
            while let Some(f) = c.poll_transmit() {
                f.encode(&mut wire).unwrap();
            }
            if wire.is_empty() && rx.is_empty() && c.poll_transmit().is_none() {
                // Stalled on credit: the app consumes everything it holds.
                if unconsumed.is_empty() {
                    break;
                }
                for (ch, n) in unconsumed.drain(..) {
                    d.consumed(ch, n).unwrap();
                }
            }
            // Deliver the stream in arbitrary chunks.
            let n = (*cut.next().unwrap()).min(wire.len());
            rx.extend_from_slice(&wire.split_to(n));
            while let Some(f) = Frame::decode(&mut rx).unwrap() {
                d.handle_frame(f, 0).unwrap();
            }
            while let Some(e) = d.poll_event() {
                if let MuxEvent::Message { channel, payload, .. } = e {
                    unconsumed.push((channel, payload.len() as u32));
                    got.entry(channel).or_default().push(payload);
                }
            }
            if round % consume_every == 0 {
                for (ch, n) in unconsumed.drain(..) {
                    d.consumed(ch, n).unwrap();
                }
            }
            while let Some(f) = d.poll_transmit() {
                c.handle_frame(f, 0).unwrap();
            }
        }
        prop_assert_eq!(got, expected);
    }

    /// Feeding garbage never panics and never buffers past one legal frame.
    #[test]
    fn decoder_rejects_or_waits_on_garbage(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
        let mut buf = BytesMut::from(&bytes[..]);
        let mut d = Mux::new(Side::Daemon);
        while let Ok(Some(f)) = Frame::decode(&mut buf) {
            let _ = d.handle_frame(f, 0);
        }
    }
}

#[test]
fn closing_before_the_ack_sends_no_data() {
    let (mut c, mut d) = new_pair();
    let ch = c.open(ChannelOptions::default(), Bytes::new()).unwrap();
    c.send(ch, Bytes::from_static(b"never"), false).unwrap();
    c.close(ch).unwrap();
    let sent: Vec<FrameType> = std::iter::from_fn(|| c.poll_transmit())
        .map(|f| {
            let ty = f.ty;
            d.handle_frame(f, 0).unwrap();
            ty
        })
        .collect();
    assert_eq!(sent, [FrameType::Open, FrameType::Close]);
    pump(&mut c, &mut d);
    let ev = events(&mut d);
    assert!(matches!(
        ev[..],
        [MuxEvent::Opened { .. }, MuxEvent::Closed { .. }]
    ));
    // The daemon's answer settles the client without surfacing anything.
    assert!(events(&mut c).is_empty());
    assert_eq!(c.queued_bytes(ch), None);
}

// ---- M5 wire: reserved channels, pacing gate, compressed credit

fn reserved_opts(priority: Priority) -> ChannelOptions {
    ChannelOptions {
        priority,
        secret: false,
        initial_window: INITIAL_WINDOW,
    }
}

/// The daemon's channels 1 and 2 are usable before the client's OPEN_ACK (DATA right behind
/// the OPEN), the client takes them without the application accepting, and neither side may
/// open them otherwise.
#[test]
fn reserved_channels_open_without_a_round_trip() {
    let (mut c, mut d) = new_pair();
    d.open_reserved(
        RESERVED_CONTROL,
        reserved_opts(Priority::Control),
        Bytes::from_static(b"tandem.control"),
    )
    .unwrap();
    d.open_reserved(
        RESERVED_EVENTS,
        reserved_opts(Priority::Events),
        Bytes::from_static(b"tandem.events"),
    )
    .unwrap();
    // Queued before any ACK came back, and it leaves at once.
    d.send(RESERVED_EVENTS, Bytes::from_static(b"snapshot"), true)
        .unwrap();
    deliver(&mut d, &mut c, 0).unwrap();
    let evs = events(&mut c);
    assert!(matches!(&evs[0], MuxEvent::Opened { channel: 1, .. }));
    assert!(matches!(&evs[1], MuxEvent::Opened { channel: 2, .. }));
    assert!(matches!(
        &evs[2],
        MuxEvent::Message { channel: 2, compressed: true, payload } if &payload[..] == b"snapshot"
    ));
    // Accept is a no-op; the ACKs the client mux queued are absorbed by the daemon.
    c.accept(RESERVED_CONTROL).unwrap();
    c.send(RESERVED_CONTROL, Bytes::from_static(b"call"), true)
        .unwrap();
    deliver(&mut c, &mut d, 0).unwrap();
    let evs = events(&mut d);
    assert!(evs.contains(&MuxEvent::Accepted { channel: 1 }));
    assert!(evs.iter().any(|e| matches!(e,
        MuxEvent::Message { channel: 1, payload, .. } if &payload[..] == b"call")));
    // Clients number their own channels from 3, daemons from 4.
    assert_eq!(c.open(opts(Priority::Bulk), Bytes::new()).unwrap(), 3);
    assert_eq!(d.open(opts(Priority::Pty), Bytes::new()).unwrap(), 4);
    // Only the daemon opens reserved channels, once.
    assert_eq!(
        c.open_reserved(
            RESERVED_CONTROL,
            reserved_opts(Priority::Control),
            Bytes::new()
        ),
        Err(MuxError::NotReserved(RESERVED_CONTROL))
    );
    assert_eq!(
        d.open_reserved(
            RESERVED_CONTROL,
            reserved_opts(Priority::Control),
            Bytes::new()
        ),
        Err(MuxError::NotReserved(RESERVED_CONTROL))
    );
    assert_eq!(
        d.open_reserved(7, reserved_opts(Priority::Control), Bytes::new()),
        Err(MuxError::NotReserved(7))
    );
    // Once the daemon opened the plan, a client cannot open channel 1 at it.
    let p = OpenParams {
        priority: Priority::Control,
        secret: false,
        initial_window: INITIAL_WINDOW,
        label: Bytes::new(),
    };
    assert_eq!(
        d.handle_frame(Frame::new(FrameType::Open, 1, p.encode()), 0),
        Err(MuxError::BadChannelNumber(1))
    );
    assert!(c.is_plan_channel(RESERVED_CONTROL) && c.is_plan_channel(RESERVED_EVENTS));
    // A daemon cannot open a reserved channel twice at the client.
    assert_eq!(
        c.handle_frame(Frame::new(FrameType::Open, 1, p.encode()), 0),
        Err(MuxError::BadChannelNumber(1))
    );
}

/// Pre-M5 numbering against the new mux: an old client allocates from 1 and an old daemon from
/// 2. Without the channel plan those are ordinary channels: the daemon takes the client's
/// upload on 1 (and then cannot reserve 1), the client waits to accept the daemon's PTY on 2.
#[test]
fn pre_m5_peers_keep_channels_1_and_2() {
    let bulk = OpenParams {
        priority: Priority::Bulk,
        secret: false,
        initial_window: INITIAL_WINDOW,
        label: Bytes::from_static(b"upload"),
    };
    let mut d = Mux::new(Side::Daemon);
    d.handle_frame(Frame::new(FrameType::Open, 1, bulk.encode()), 0)
        .unwrap();
    assert!(matches!(
        d.poll_event(),
        Some(MuxEvent::Opened { channel: 1, .. })
    ));
    assert!(!d.is_plan_channel(1));
    d.accept(1).unwrap();
    let ack = d.poll_transmit().unwrap();
    assert_eq!((ack.ty, ack.channel), (FrameType::OpenAck, 1));
    let mut data = Frame::new(FrameType::Data, 1, Bytes::from_static(b"bytes"));
    data.flags = Flags::FIN;
    d.handle_frame(data, 0).unwrap();
    assert!(matches!(
        d.poll_event(),
        Some(MuxEvent::Message { channel: 1, payload, .. }) if &payload[..] == b"bytes"
    ));
    assert_eq!(
        d.open_reserved(1, reserved_opts(Priority::Control), Bytes::new()),
        Err(MuxError::NotReserved(1))
    );

    let pty = OpenParams {
        priority: Priority::Pty,
        secret: false,
        initial_window: INITIAL_WINDOW,
        label: Bytes::from_static(b"pty:view"),
    };
    let mut c = Mux::new(Side::Client);
    c.handle_frame(Frame::new(FrameType::Open, 2, pty.encode()), 0)
        .unwrap();
    assert!(matches!(
        c.poll_event(),
        Some(MuxEvent::Opened { channel: 2, .. })
    ));
    assert!(!c.is_plan_channel(2) && !c.is_open(2));
    assert!(c.poll_transmit().is_none(), "not pre-accepted");
    c.accept(2).unwrap();
    let ack = c.poll_transmit().unwrap();
    assert_eq!((ack.ty, ack.channel), (FrameType::OpenAck, 2));
    // An old daemon's next channel is 4, then 6: ordinary too.
    c.handle_frame(Frame::new(FrameType::Open, 4, pty.encode()), 0)
        .unwrap();
}

/// Priority under load with a full pacing budget: PTY and bulk wait, control (incl. the secret
/// channel) still leaves, and events wait like PTY (bounded by the budget, not bypassing it).
#[test]
fn control_bypasses_a_full_writer_budget() {
    let (mut c, mut d) = new_pair();
    d.open_reserved(
        RESERVED_CONTROL,
        reserved_opts(Priority::Control),
        Bytes::new(),
    )
    .unwrap();
    d.open_reserved(
        RESERVED_EVENTS,
        reserved_opts(Priority::Events),
        Bytes::new(),
    )
    .unwrap();
    let pty = d.open(opts(Priority::Pty), Bytes::new()).unwrap();
    pump(&mut d, &mut c);
    for ev in events(&mut c) {
        if let MuxEvent::Opened { channel, .. } = ev {
            c.accept(channel).unwrap();
        }
    }
    pump(&mut c, &mut d);
    let _ = events(&mut d);
    d.send(pty, vec![7u8; 200_000].into(), true).unwrap();
    d.send(RESERVED_EVENTS, vec![1u8; 100].into(), true)
        .unwrap();
    d.send(RESERVED_CONTROL, Bytes::from_static(b"reply"), true)
        .unwrap();
    d.send(CONTROL_CHANNEL, Bytes::from_static(b"secret"), false)
        .unwrap();
    let urgent: Vec<Frame> =
        std::iter::from_fn(|| d.poll_transmit_below(Priority::Control)).collect();
    let chans: Vec<u32> = urgent.iter().map(|f| f.channel).collect();
    // Secret first on the tie (channel 0 was queued after channel 1), then nothing below
    // control.
    assert_eq!(chans, [CONTROL_CHANNEL, RESERVED_CONTROL]);
    // Once the budget frees up, events precede PTY.
    let next = d.poll_transmit().unwrap();
    assert_eq!(next.channel, RESERVED_EVENTS);
    assert_eq!(d.poll_transmit().unwrap().channel, pty);
}

/// Credit accounting with fragments of compressible messages: credits count plaintext, a
/// message bigger than the window still completes, and the window stays the bound.
#[test]
fn compressed_fragments_count_plaintext_credit() {
    let (mut c, mut d) = new_pair();
    let small = ChannelOptions {
        priority: Priority::Events,
        secret: false,
        initial_window: 40_000,
    };
    let ch = open_pair(&mut c, &mut d, small);
    // 100 kB message, window 40 kB: fragments of MAX_COMPRESSIBLE_CHUNK, credited as they go.
    let msg: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    c.send(ch, msg.clone().into(), true).unwrap();
    c.send(ch, Bytes::from_static(b"second"), true).unwrap();
    let mut got = Vec::new();
    for _ in 0..200 {
        let mut moved = deliver(&mut c, &mut d, 0).unwrap();
        for ev in events(&mut d) {
            if let MuxEvent::Message {
                payload,
                compressed,
                channel,
            } = ev
            {
                assert!(compressed);
                d.consumed(channel, payload.len() as u32).unwrap();
                got.push(payload);
            }
        }
        moved += deliver(&mut d, &mut c, 0).unwrap();
        if moved == 0 {
            break;
        }
    }
    assert_eq!(got.len(), 2);
    assert_eq!(&got[0][..], &msg[..]);
    assert_eq!(&got[1][..], b"second");
    // While the receiver holds a delivered message, fragments of the next one get no free
    // credit: the sender stops at the window.
    c.send(ch, vec![0u8; 30_000].into(), true).unwrap();
    c.send(ch, vec![0u8; 100_000].into(), true).unwrap();
    let mut sent = 0usize;
    for _ in 0..50 {
        let mut buf = BytesMut::new();
        while let Some(f) = c.poll_transmit() {
            if f.ty == FrameType::Data {
                sent += f.payload.len();
                assert!(f.payload.len() <= MAX_COMPRESSIBLE_CHUNK);
            }
            f.encode(&mut buf).unwrap();
        }
        while let Some(f) = Frame::decode(&mut buf).unwrap() {
            d.handle_frame(f, 0).unwrap();
        }
        // Nothing is consumed: hold everything.
        let _ = events(&mut d);
        deliver(&mut d, &mut c, 0).unwrap();
    }
    assert!(
        sent <= 40_000 + 30_000,
        "sent {sent} past the window while held"
    );
}

/// A drain probe is an ordinary PING: one at a time, answered, and reported as an RTT.
#[test]
fn probes_measure_round_trips() {
    let (mut c, mut d) = new_pair();
    let a = c.probe(10).unwrap();
    let b = c.probe(11).unwrap();
    deliver(&mut c, &mut d, 12).unwrap();
    deliver(&mut d, &mut c, 15).unwrap();
    assert_eq!(
        events(&mut c),
        [
            MuxEvent::ProbeAcked {
                nonce: a,
                millis: 5
            },
            MuxEvent::ProbeAcked {
                nonce: b,
                millis: 4
            }
        ]
    );
    // Bounded in flight; the keepalive PING is separate and still reports Rtt.
    for i in 0..tandem_mux::mux::MAX_PROBES {
        assert!(c.probe(20 + i as u64).is_some());
    }
    assert!(c.probe(30).is_none());
}
