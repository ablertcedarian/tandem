//! Frame codec and mux throughput. Run with `cargo bench -p tandem-mux`.

use std::hint::black_box;

use bytes::{Bytes, BytesMut};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use tandem_mux::{ChannelOptions, Flags, Frame, FrameType, MAX_PAYLOAD, Mux, MuxEvent, Side};

/// Frames per iteration, so per-iteration overhead does not dominate small frames.
const BATCH: usize = 64;

fn codec(c: &mut Criterion) {
    let mut g = c.benchmark_group("frame");
    // A token delta, a typical event, and a full fragment.
    for size in [64, 1024, MAX_PAYLOAD] {
        let mut frame = Frame::new(FrameType::Data, 7, vec![0x5au8; size]);
        frame.flags = Flags::FIN;
        g.throughput(Throughput::Bytes((size * BATCH) as u64));
        g.bench_function(format!("encode/{size}"), |b| {
            let mut buf = BytesMut::with_capacity(frame.encoded_len() * BATCH);
            b.iter(|| {
                buf.clear();
                for _ in 0..BATCH {
                    black_box(&frame).encode(&mut buf).unwrap();
                }
            })
        });
        let mut encoded = BytesMut::new();
        for _ in 0..BATCH {
            frame.encode(&mut encoded).unwrap();
        }
        let encoded = encoded.freeze();
        g.bench_function(format!("decode/{size}"), |b| {
            b.iter(|| {
                let mut buf = BytesMut::from(&encoded[..]);
                while let Some(f) = Frame::decode(&mut buf).unwrap() {
                    black_box(f);
                }
            })
        });
    }
    g.finish();
}

/// One 1 MiB message through send → poll_transmit → encode → decode → handle_frame →
/// reassembly → consumed, the full per-byte path minus I/O.
fn mux_round_trip(c: &mut Criterion) {
    let mut g = c.benchmark_group("mux");
    let msg = Bytes::from(vec![1u8; 1 << 20]);
    g.throughput(Throughput::Bytes(msg.len() as u64));
    g.bench_function("round_trip/1MiB", |b| {
        let mut tx = Mux::new(Side::Client);
        let mut rx = Mux::new(Side::Daemon);
        let options = ChannelOptions {
            initial_window: 4 << 20,
            ..ChannelOptions::default()
        };
        let ch = tx.open(options, Bytes::new()).unwrap();
        rx.handle_frame(tx.poll_transmit().unwrap(), 0).unwrap();
        rx.poll_event();
        rx.accept(ch).unwrap();
        tx.handle_frame(rx.poll_transmit().unwrap(), 0).unwrap();
        tx.poll_event();
        let mut wire = BytesMut::new();
        b.iter(|| {
            tx.send(ch, msg.clone(), false).unwrap();
            while let Some(f) = tx.poll_transmit() {
                f.encode(&mut wire).unwrap();
            }
            while let Some(f) = Frame::decode(&mut wire).unwrap() {
                rx.handle_frame(f, 0).unwrap();
            }
            let Some(MuxEvent::Message { payload, .. }) = rx.poll_event() else {
                panic!("message not reassembled")
            };
            rx.consumed(ch, payload.len() as u32).unwrap();
            while let Some(f) = rx.poll_transmit() {
                tx.handle_frame(f, 0).unwrap();
            }
        })
    });
    g.finish();
}

criterion_group!(benches, codec, mux_round_trip);
criterion_main!(benches);
