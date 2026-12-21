# Benches

Every SPEC §0 budget maps to a named bench (SPEC §13). A CI gate is added for a budget only after
its A/A noise floor has been measured on the CI machine. Benches never print placeholder numbers:
a measurement whose daemon pieces are not built yet exits with status 2 and names what is
missing.

Status: **runs** means it produces real numbers today, **gated** means the bench exists and
refuses at runtime until a dependency lands, and **planned** means the bench is not written yet
(its milestone is given).

## §0 budget → bench

| §0 budget | Target | Bench | Status |
|---|---|---|---|
| daemon: adapter event in → frame out (excl. one 16 ms tick) | p99 ≤ 5 ms | `bench/replay --target daemon` (probe stamp at emit → client receive, paired by order / `(item_id, offset)`) | runs |
| client: frame received → painted | desktop p95 ≤ 1 frame + 4 ms, phone p95 ≤ 2 frames | `bench/ui` (Playwright, Chromium + WebKit, daemon timestamps on frames); phone: `bench/device` | runs (missed: Chromium p95 52 ms, `docs/perf/integration-perf.md`; device M5) |
| end to end, harness token → pixels | ≤ RTT + 40 ms (phone RTT + 60 ms) | `bench/ui` with `serve --bench-harness` (tokens stamped at emit) over the dev WS transport; phone: `bench/device` | runs (missed: Chromium p95 66 ms on loopback; device M5) |
| composer keystroke → paint | ≤ 16 ms (phone ≤ 33 ms) | `bench/ui`; phone: `bench/device` | runs (p95 19-25 ms, missed narrowly; device M5) |
| thread switch, cached / uncached | 100 / 300 ms (phone 200 / 600 ms) | `bench/ui` sidebar switch first visit vs revisit; phone: `bench/device` | runs (uncached p95 142-266 ms met; cached Chromium p95 108 ms missed; device M5) |
| cold attach over SSH with live ControlMaster | ≤ 1.5 s + 3 RTT | `bench/ssh` (loopback sshd + ControlMaster, RTT-normalized) | runs (p95 285 ms on loopback, `bench/ssh/README.md`) |
| `tandemd` RSS, idle, 20 loaded threads | ≤ 60 MB | `bench/replay --target rss` (real binary, 20 threads with one turn each, idle); the subscriber-count slope and reconnect storm (`bench/daemon`) are not built | runs (15.6 MiB) |
| UI heap, 10k-item thread | ≤ 150 MB (phone ≤ 100 MB) | `bench/ui` heap after GC (Chromium); phone: `bench/device` | runs (5.7 MB with the thread open; fully paged-in heap not reached, no soak slope; device M5) |
| SQLite bytes written per KB streamed text (WAL + checkpoint) | ≤ 3 KB | `bench/replay --target daemon` (store writer threads' `/proc` `write_bytes`, self-tested against tmpfs) | runs (over budget on the shipped fixtures, see below) |
| approval latency while a 50 MB upload runs | ≤ RTT + 50 ms | `bench/ssh` (upload on the Bulk mux priority, approval on Control) | runs (p95 26.6 ms, max 29 ms on loopback since large blobs are files, `docs/perf/integration-perf.md`) |

**bench/ui** runs: `bench/ui/README.md` (the spec is `apps/ui/e2e-bench/ui.spec.ts`,
`pnpm bench:ui` in `apps/ui`). First results and what they mean are in
`docs/perf/integration-perf.md` section 6. The older `apps/ui/e2e/smoke.spec.ts` (M0, a
synthetic in-page transcript without tandemd) is not a budget measurement.

Budgets elsewhere in the SPEC that bench/replay also covers:

| Budget | Bench | Status |
|---|---|---|
| commit p99 ≤ 3 ms (§4.1) | `bench/replay --target daemon` (what each actor waited on its commit, group commit included) | runs |
| cold open ≤ 100 KB compressed on the wire (§13, R4 §8.7) | `bench/replay --target daemon` (snapshot subscribe and full replay from seq 0 after the run; zstd per `--wire-caps`, default `channels.v1` + `zstd` since M5; `--wire-caps none` gives the pre-M5 wire) | runs |
| slow subscriber gets one RESYNC, never a gap (§4.3) | `crates/tandemd/tests/daemon.rs` (stalled raw client, 2,000+ events) | test; latency-isolation bench planned |
| crash mid-stream restores to persisted length (§4.2) | `crates/tandemd/tests/e2e.rs` (SIGKILL mid-stream, restart, resume) | test |

## bench/replay

```sh
cargo run --release -p replay-bench --bin replay -- [--target harness|daemon|wal|drivers|rss] \
    [--fixture fixtures/x.json ...] [--speed inf|1|10] [--iterations 20] [--json] \
    [--synthetic-kb 64 [--synthetic-rate 4000] [--synthetic-delta 40] [--synthetic-only]]
```

- `--target harness` (runs today): each fixture goes through
  `tandemd::harness::replay::ReplayHarness` to an `Autopilot` consumer. It checks that the
  fixture is self-consistent (each command it expects is sent, and each event arrives intact) and
  reports the streamed text bytes (the denominator of the SQLite budget), how far playback ran
  over the recording at finite speeds, and the harness→consumer hop (p50/p99/max). The hop is the
  floor under the daemon's in→out number.
- `--target daemon`: an in-process tandemd (one per fixture, replay harness registered as
  `acp:replay:<stem>`) and a headless client over a memory transport speaking the real protocol.
  Each iteration creates a thread, subscribes, sends the fixture's prompt and gives the answers
  the fixture expects; the replay checks every command the daemon sends, so a wrong drive fails
  the run. It reports in→out latency (durable frames and live deltas; delta numbers include up
  to one 16 ms coalescing tick), wire bytes per run and for a cold open, SQLite bytes written
  per run and per KB streamed (the store's writer threads only, checkpoint included; pass
  `--db-dir` on a real block device, `write_bytes` is refused on tmpfs), and commit latency.
  A run that ends `failed` fails the bench. `background-task` stops its background item with
  `task.stop` after the turn completes and ends when that item does. The procedure is in
  `bench/replay/src/daemon.rs`.
- `--target wal`: the same daemon and drive, but every WAL frame of every commit is charged to
  the table or index it wrote (`tandem_store::walstat`), with a read transaction pinning the WAL
  for the window. Reports bytes per run, per commit, per durable event and per KB of text, the
  checkpoint copy (once per run, per window, and modelled for 30/120/300 s cadences at finite
  speeds), and breakdowns by b-tree and commit kind; the totals are checked against the store
  threads' `wchar`. `--synthetic-kb N` adds a generated long stream (a new text per iteration).
  Results and the procedure: `docs/perf/store-write-amp.md`.
- `--target drivers`: the recorded Claude, Codex and ACP fixtures (`fixtures/{claude,codex,acp}`)
  through the real drivers and their fake-process replayers, at wire speed. Each session is
  split at `SessionStarted`: `start` (spawn, handshake; for ACP it includes the driver's
  300 ms `commands_wait`, because the recorded agents never send `available_commands_update`),
  `turn` (to the last adapter event before `Exited`: the scripted prompt, answers, cancel) and
  `session` (both). `per_line_us` is `turn` p50 over every inbound line, an upper bound on the
  driver's cost per line. The shutdown grace (about 2 s for Codex and ACP) is printed as "with
  shutdown" and not counted. A replay that diverges from its recording fails the bench.
- `--target rss`: starts the real `tandemd` (`--tandemd`, default `target/release/tandemd`) in
  a temp home with the replay harness, runs one turn of the fixture (default
  `fixtures/short-chat.json`) in each of `--threads` threads (default 20), then samples
  `/proc/<pid>/status` and `smaps` at idle with and without a client. The budget check is
  `VmRSS` minus the database file mapping (page cache). Linux only.

M0 numbers (dev box VM, release build, `--speed inf --iterations 20`, ext4, four runs; ranges
are across runs):

| fixture | durable p50 / p99 | commit p50 / p99 | commits per run | wire/run | cold open (snapshot / replay) | SQLite written |
|---|---|---|---|---|---|---|
| long-tools-approval (1.6 KB text) | 0.46-0.50 / 0.85-4.31 ms | 0.21-0.24 / 1.04-4.05 ms | 5 | 9.1 KB | 4.3 / 6.8 KB | 290-299 KB/run = 176-181 KB per KB |
| short-chat (112 B text) | 0.29-0.32 / 0.59-4.09 ms | 0.23-0.27 / 1.31-3.94 ms | 2 | 1.9 KB | 1.1 / 2.0 KB | 158-165 KB/run = 1,410-1,474 KB per KB |
| background-task (306 B text) | 0.32-0.35 / 1.68-4.24 ms | 0.21-0.23 / 1.53-3.91 ms | 3 | 3.5 KB | 1.6 / 3.1 KB | 191-193 KB/run = 624-630 KB per KB |

Ready adapter events are decided together and committed as one batch, which took
long-tools-approval from ~27 commits and 546 KB per run to 5 commits and ~294 KB. Commit p99 is
the near-max of 40-100 samples and still crosses 3 ms in some runs on this VM; the A/A noise
floor is not measured yet, so nothing is gated. At `--speed 1` events arrive spaced out and
batch little (long-tools-approval: 20 commits, 668 KB/run, durable p99 3.8 ms, commit p99
3.6 ms).

The SQLite ratio is over budget: these fixtures stream little text, so the WAL pages each
durable commit writes (events, items, runs, thread row, receipts and their indexes) and their
checkpoint copy dominate. The perf-store track (1 KiB pages, fewer per-commit pages) cut it
2.8-3.5x: 71-74 KB/KB for long-tools-approval and ~500 for short-chat (`write_bytes`, 150
iterations), with latency unchanged; `docs/perf/store-write-amp.md` has the attribution, each
change's numbers, and a proposed per-event + per-KB restatement of the budget. At `--speed 1` every
delta goes out as its own frame, so wire bytes per run grow about 4.5x (42 KB for
long-tools-approval) until frames are compressed.

Fixtures live in `fixtures/` (protocol `tandem.adapter.v1`; see `fixtures/README.md`). The
default speed is `inf` ("wire speed", SPEC §13). Use `--speed 1` to replay the recorded cadence.
