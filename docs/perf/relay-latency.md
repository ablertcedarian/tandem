# Relay added latency (M5 relay track)

What the relay path adds over a direct connection, for one small RPC round trip.

## Method

`crates/tandemd/tests/relay_serve.rs::relay_added_latency` (ignored; run with
`cargo test --release -p tandemd --test relay_serve relay_added_latency -- --ignored --nocapture`,
`RELAY_BENCH_N` sets the count, default 2000):

- a real `tandemd serve` (no drivers) and an in-process `tandem-relay` on loopback;
- `relay.status` round trips, interleaved in 5 rounds, over
  - **direct**: the daemon's unix socket (the local client path), and
  - **relay**: `tandem-client` relay transport -> relay `/v1/connect` -> splice -> daemon socket,
    Noise_IKpsk2 transport messages under the mux;
- p50/p95/p99 per path; "added" = relay p50 - direct p50.

Shared 16-core dev box under load (load average ~24), so take medians across runs.

## Results (2026-12-04, release build, loopback)

| run | direct p50 / p95 / p99 (us) | relay p50 / p95 / p99 (us) | added p50 (us) |
|-----|-----------------------------|----------------------------|----------------|
| 1   | 57 / 125 / 900              | 248 / 778 / 1614           | 191            |
| 2   | 53 / 85 / 292               | 242 / 431 / 1011           | 189            |
| 3   | 61 / 136 / 462              | 261 / 410 / 871            | 200            |

**Median added latency: ~0.19 ms per round trip** on loopback: two extra WebSocket hops
(client -> relay -> daemon), the splice credit bookkeeping, and the Noise AEAD both ways. On
a real deployment the network RTT to the relay region dominates. That cost is the reason the
relay exists (reachability), and it is not measured here.

## Finding: Nagle cost 83 ms per round trip

The first measurement gave **relay p50 82,883 us** (added p50 82,827 us), which is two
delayed-ACK periods. `tandem_wire::pacing::tune_tcp` is still a stub (wire track), so no relay
socket had `TCP_NODELAY` set. Every small Noise message then waited out the peer's delayed ACK
at each hop. The relay listener, the daemon connector and the client transport now call
`set_nodelay(true)` themselves, and that is the whole fix. `tune_tcp` keeps owning
`TCP_NOTSENT_LOWAT` once the wire track lands it.

## Gates rerun on the release build (2026-12-04, fix pass)

`cargo build --release -p tandemd` first (workspace release binary, 118 MB with debuginfo, not
the musl build), box at load ~15.

- **bench/ssh** (`TANDEM_TEST_TANDEMD=target/release/tandemd`): cold attach with a live master
  p50 455 / p95 485 ms (the previous release rerun: 485 / 518), reattach p50 16 ms, spaced RTT
  p50 0.7 ms, approval during a 50 MB upload p95 19.0 ms (budget met). No regression; the
  earlier 691 ms figure came from the debug binary.
- **bench/ui** (Chromium): thread switch uncached/cached p95 37.8 / 20.6 ms, token -> pixels
  p95 31 ms, frame -> paint p95 17.5 ms, keystroke p95 17.8 ms, heap 17.4 MB. All within budget.

## Relay case of the approval-during-upload bench (M5 §1.4)

`relay_serve.rs::relay_approval_during_upload` (ignored; `cargo test --release -p tandemd
--test relay_serve relay_approval_during_upload -- --ignored --nocapture`): a device on the
native relay transport answers replay-harness approvals while a fresh 50 MB upload runs on the
same connection, answer times spread over the upload (golden-ratio steps), in-process relay with
the production limits (128 KiB splice credit, 50 Mbit/s per daemon).

| metric | value |
|---|---|
| spaced RTT p50 (harness.list) | 0.6 ms |
| approval reply, idle | 17.4 ms |
| 50 MB upload alone | 7,568 ms (6.9 MB/s: the 50 Mbit/s per-daemon budget) |
| approval reply during upload, n=15 | p50 53.5, p95 60.1, max 68.8 ms |
| approval -> request.resolved during upload | p50 35.5, p95 42.7 ms |

**Budget (RTT + 50 ms = 50.6 ms): missed by ~10 ms at p95** (one run so far). Every answer
was sent while its upload ran (13 of 15 finished before it). The upload is capped at
6.25 MB/s by the relay's byte budget, so every byte queued below the mux ahead of the answer
costs 0.16 µs/B: the 128 KiB splice credit alone is ~21 ms, and the rest is what sits in the
client's TCP send queue and the relay's receive buffer while the relay withholds reads for
credit. Not profiled yet, so that split is a hypothesis. The levers are the wire track's
`tune_tcp` (`TCP_NOTSENT_LOWAT`, still a stub) and drain-rate pacing on the relay client
transport (the `DrainPacer` idea), or a smaller splice window; the next step is to measure
queue depths at each hop before changing any of them.

### Integration (m5-int): budget met

Re-measured on m5-int with `tune_tcp` real on every relay socket: still missed (p95 57.1 ms
vs 50.7). A trace of the client link's `DrainPacer` during the upload (temporary eprintln of
budget / outstanding every 50 ms, 2,548 samples) showed why: the budget sat at 2.1-4.4 MB, so
the pacer never bound, and 330-525 KB was outstanding below the mux (53-84 ms at 6.25 MB/s).
The relay releases client bytes in bursts (token bucket + 128 KiB splice credit), so PONGs come
back in clumps; a rate sample between two PONGs 0.1 ms apart read as ~50x the real drain rate
and the max filter held it. Fix (`tandem_wire::pacing`): rate samples span at least
`RATE_WINDOW_US` (two probe gaps, 10 ms), and before the first full window only the first
acknowledgement may double the budget. Same trace after: budget mean 179 KB, outstanding mean
124 KB. The ssh simulation test still keeps every modelled pipe at >= 98.7 % utilisation.

| run (n=15) | approval reply during upload p50 / p95 / max | -> resolved p50 / p95 | 50 MB alone | budget (RTT + 50) |
|---|---|---|---|---|
| before (tune_tcp real) | 52.4 / 57.1 / 57.3 ms | 37.1 / 40.2 ms | 7,573 ms | 50.7: MISSED |
| after, traced | 31.7 / 37.4 / 39.6 ms | 15.2 / 23.2 ms | 7,585 ms | 50.7: met |
| after, untraced | 32.7 / 45.9 / 65.2 ms | 16.3 / 36.8 ms | 7,580 ms | 50.6: met |

Upload throughput is unchanged (the 50 Mbit/s budget is the bottleneck). The idle approval
itself is ~17 ms (the replay harness round trip), so the upload now adds ~15 ms at p50. The
65 ms max in the untraced run is one sample on the shared loaded box.

| after, n=60 (fixes round; new default) | 33.0 / 44.9 / 69.6 ms | 16.2 / 26.9 ms | 7,591 ms | 50.7: met |

The n=60 run (2026-12-04, `RELAY_BENCH_APPROVALS` now defaults to 60) meets the budget with
5.8 ms to spare; 49 of 60 answers finished while the upload ran. With n=15 runs at 37.4 /
45.9 / 37.6 / 51.9 ms the target is met on balance but marginal: the margin is about one
loaded-box hiccup.
