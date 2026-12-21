# SQLite write amplification (perf-store track)

SPEC §0 budgets **≤ 3 KB written per KB of streamed text (WAL + checkpoint)**. After M0 the store
wrote 177 to 1,410 KB per KB on the replay fixtures. This page records how that was measured, where
the bytes went, what was changed (one change at a time, with numbers), and a restated budget,
because 3 KB/KB cannot hold for short turns.

Box: dev VM, ext4 on virtio, release builds, other tracks building at the same time (latency is
noisy; byte counts are deterministic to within a page or two).

## 1. Tooling

**`tandem_store::walstat`** (diagnostics only; nothing on the commit path calls it):

- `read_wal(path)` parses the committed frames of a WAL file: page number, commit mark and page-type
  byte per frame. Salts and the cumulative checksum are verified, so it can read a live store's
  WAL (a frame still being written fails its checksum and ends the log).
- `page_map(conn)` asks `dbstat` which b-tree owns each page (`<free>` for freelist pages).
- `attribute(frames, map)` charges every frame of every commit to its table or index, and counts
  frames whose page type contradicts the owner (a page that changed hands; an error bound).

**`bench/replay --target wal`** drives the same in-process daemon and headless client as
`--target daemon`, then per fixture:

1. runs one warm-up iteration and a full checkpoint;
2. holds a read transaction for the measured window, so no checkpoint copies anything back and the
   WAL keeps every frame;
3. after each iteration, reads the new frames and attributes them with a fresh page map;
4. releases the pin, checkpoints, and checks the attribution against the kernel: the writer and
   checkpointer threads' `wchar` must equal WAL frames + distinct pages × page size. It matched to
   within 0.1 KiB per run on every run below.

It reports durable events, commits and frames per commit, WAL bytes per run / commit / durable
event / KB of text, the checkpoint copy (once per run, over the whole window, and modelled for a
30 / 120 / 300 s checkpoint cadence at finite `--speed`: a modelled checkpoint fires when the
interval has passed since the last one or the WAL reaches `CHECKPOINT_PAGES` frames, like the
store's), and breakdowns by b-tree and by commit kind (the set of b-trees a commit touched).

`--synthetic-kb N [--synthetic-rate B/s --synthetic-delta B]` adds a generated single-message
stream (prose-like text, 40-byte deltas, 4,000 B/s by default). For `--target wal` each iteration
gets its own text, because bodies are content-addressed and a repeated body would skip its blob
write.

```sh
cargo build --release -p replay-bench
R=target/release/replay; D=--db-dir=target/benchdb    # a real disk, not tmpfs
$R --target wal --iterations 20 $D                                   # fixtures, wire speed
$R --target wal --iterations 5 --speed 1 --fixture fixtures/long-tools-approval.json $D
$R --target wal --iterations 3 --speed 1 --synthetic-kb 64 --synthetic-only $D
$R --target wal --iterations 3 --speed 4 --synthetic-kb 256 --synthetic-only $D
```

Store-level reports: `cargo test --release -p tandem-store --test stream_bytes -- --nocapture`
(gate + SPEC cadence), `... -- --ignored --nocapture` (chunk policy sweep), and `--test page_size
-- --ignored --nocapture` (read cost per page size). `tests/write_amp.rs` pins per-commit page
budgets in CI.

## 2. Baseline (M0: 4 KiB pages, chunks at 32 KiB / 30 s, checkpoint every 30 s)

Wire speed, 20 iterations (synthetic: 3 iterations at speed 1). "ckpt" is the checkpoint copy if
the daemon checkpointed once per run; the 20-run window figure is in parentheses.

| fixture | text | durable events / commits per run | frames per commit | WAL per commit | WAL per run | ckpt per run | WAL + ckpt |
|---|---|---|---|---|---|---|---|
| background-task | 306 B | 10 / 4.2 | 10.3 | 41.5 KiB | 176 KiB | 80 (9.6) KiB | 858 KB/KB |
| long-tools-approval | 1.6 KB | 22 / 6.0 | 10.8 | 43.4 KiB | 263 KiB | 92 (17.8) KiB | 220 KB/KB |
| short-chat | 112 B | 6 / 3.0 | 11.9 | 47.7 KiB | 143 KiB | 75 (7.4) KiB | 1,992 KB/KB |
| synthetic 64 KiB @ 4 KB/s | 64 KiB | 6 / 6.0 | 10.0 | 40.2 KiB | 241 KiB | 113 (52) KiB | 5.5 KB/KB |
| long-tools-approval, speed 1 | 1.6 KB | 22 / 21 | 5.9 | 23.8 KiB | 500 KiB | 84 KiB (26 at 120 s cadence) | 327 KB/KB (at 120 s) |

Where the frames went (long-tools-approval; share of WAL frames):

| b-tree | wire speed | speed 1 |
|---|---|---|
| `events` + `sqlite_autoindex_events_1` (thread_id, seq) | 24.5% | 35.4% |
| `threads` row | 9.1% | **16.9%** (the per-commit `head_seq` update) |
| `threads_list` + `threads_recent` | 15.4% | 8.0% |
| `items` + its two keys | 20.0% | 20.2% |
| `receipts` + `receipts_age` | 10.7% | 4.8% |
| `events_op` | 4.6% | 2.4% |
| `events_item_started` | 3.1% | 5.6% |
| `runs` + two keys, `sqlite_autoindex_threads_1` | 7.7% | 4.0% |
| page 1 (`sqlite_schema`: file size in the header) | 4.6% | 2.4% |

The diagnosis: each commit touches 6 to 14 b-trees and changes a few dozen bytes in each, but
writes every touched page whole, to the WAL and again at the checkpoint. Bytes are pages × page
size; text volume hardly matters for these fixtures.

## 3. Changes, one at a time

Each row adds one change to the previous; WAL KiB per run (wire speed, 20 iterations), and for the
two realistic workloads the full WAL + per-run checkpoint figure.

| # | change | background / long-tools / short-chat | synthetic 64 KiB, speed 1 | long-tools, speed 1 (WAL) |
|---|---|---|---|---|
| 0 | baseline | 176 / 263 / 143 | 5.54 KB/KB | 500 KiB |
| 1 | **1 KiB pages** (`StoreOptions::page_size`, new databases) | 57.5 / 95.7 / 46.3 | 2.56 KB/KB | 157 KiB |
| 2 | **head from the log**: drop the per-commit `UPDATE threads SET head_seq`; readers take `max(seq)` (one index seek) | 56.7 / 94.6 / 46.3 | 2.53 | 141 KiB |
| 3 | **guarded thread upsert**: set indexed columns only when they change | 54.8 / 91.9 / 45.3 | 2.52 | 140 KiB |
| 4 | **drop `events_op`** (migration 0003; no reader uses it) | 52.5 / 88.9 / 43.5 | — | 145 KiB |
| 5 | checkpoint every 120 s: **rejected**, kept at 30 s (power-loss window; see note) | — | — | ckpt 26.5 → 20.3 KiB/run modelled |
| 6 | **chunks at 8 KiB / 30 s** (was 32 KiB / 30 s) | (included in row 4) | 3.49 (chunks now cover all 64 KiB, not half) | (included in row 4) |

Rows 4 and 6 were re-measured together after review (receipts_age restored, 8 KiB / 30 s); a first
pass that also dropped `receipts_age` and used 8 KiB / 10 s measured 50.3 / 85.4 / 40.3 KiB and
135 KiB.

Notes per change:

1. **Page size.** 2 KiB and 512 B pages were measured too:

   | page | WAL per run (bg / long / short) | synthetic WAL + ckpt | snapshot | history | replay 1k events | thread list | file |
   |---|---|---|---|---|---|---|---|
   | 4096 | 176 / 263 / 143 | 5.54 KB/KB | 0.91 ms | 0.39 ms | 1.43 ms | 0.20 ms | 6.8 MiB |
   | 2048 | 97 / 155 / 80 | 3.55 | 0.89 ms | 0.40 ms | 1.48 ms | 0.18 ms | 6.5 MiB |
   | **1024** | 58 / 96 / 46 | 2.56 | 0.80 ms | 0.40 ms | 1.39 ms | 0.20 ms | 6.3 MiB |
   | 512 | 37 / 65 / 28 | 2.04 | 1.34 ms | 0.45 ms | 1.65 ms | 0.27 ms | 6.5 MiB |

   Reads are from `tests/page_size.rs` (one thread of 3,000 items, 50 sidebar threads, median of
   30). 1 KiB cuts writes 2.7-3.1x with no read cost; 512 B cuts more but slows the snapshot by
   ~50%. Frames per commit rise (11 → 15: deeper trees, more overflow) but bytes fall. Existing
   databases keep 4 KiB until rebuilt (`VACUUM` outside WAL mode); none exist outside dev boxes yet.
   Device bytes follow: the daemon bench's `write_bytes` dropped by the same factor (section 4).
2. **Head from the log.** The thread row page was rewritten on every commit with events: 16.9% of
   frames at the recorded cadence. `threads.head_seq` is now written only with the summary and may
   lag; `thread_cols!` selects the head from `events` (plan test still SEARCH-only).
3. **Guarded upsert.** SQLite rewrites an index entry whenever its column is assigned, even to the
   same value (checked with a 3,000-row table: `SET a=1, b=1` on unchanged values writes 3 pages).
   Small gain because `updated_ms` really changes on most status flips; see proposal 5.
4. **Dropped index.** `events_op` cost one page on every command commit and no query reads it.
   `receipts_age` was dropped in a first pass and restored: only the hourly prune reads it, but
   without it that prune scans every receipt on the writer thread inside a group commit. Measured
   with `tests/receipts_prune.rs` (200-byte responses, release, loaded box), a prune that deletes
   nothing takes ~1 ms with the index and 8 ms / 260 ms at 10k / 100k receipts without it, against
   a 3 ms commit p99. (A prune that deletes an hour's worth, 400 / 4,000 rows, takes 15 / 140-230 ms
   even with the index; that is M0 behaviour, listed under section 6.)
5. **Checkpoint cadence: kept at 30 s.** The store runs WAL with `synchronous=NORMAL`, where the WAL
   is fsynced only by a checkpoint. Commits since the last checkpoint survive a daemon crash but
   not a power cut or OS crash, and durable events are published right after commit (SPEC §4.2),
   so after a power cut the daemon can restart up to one interval behind events clients already
   saw and reuse their seqs. The interval is therefore the power-loss window. Modelled from the
   speed-1 long-tools run (20 iterations of ~11 s), with the 1,000-frame size trigger applied as
   the daemon does (it fires after ~95 s of this load, so 300 s is never reached):

   | interval | power-loss window | ckpt per run | saved vs 30 s | share of WAL + ckpt |
   |---|---|---|---|---|
   | **30 s** | 30 s | 26.5 KiB | — | — |
   | 120 s | 120 s (~95 s here: size trigger) | 20.3 KiB | 6.2 KiB (23%) | 3.6% |
   | 300 s | 300 s (~95 s here) | 20.3 KiB | 6.2 KiB | 3.6% |

   A first pass quoted 18.2 / 16.6 KiB at 120 / 300 s from a model that ignored the size trigger.
   Under 4% of a turn's bytes does not pay for a 4x longer window, so the interval stays at 30 s
   (documented on `CHECKPOINT_EVERY`). If the SPEC owner wants the bytes, the safer form is a
   longer interval plus a PASSIVE checkpoint (or WAL fsync) at turn completion, so the window never
   covers a finished turn.
6. **Chunk policy.** With 1 KiB pages a chunk commit is cheap enough to lower the size trigger
   from 32 KiB to 8 KiB, which bounds a daemon-crash loss of in-progress text by 8 KiB at any rate
   above ~270 B/s (age trigger unchanged at 30 s). A 10 s age trigger was tried first and rejected:
   at 400 B/s it cuts 4 KiB chunks and writes 3.20 KB/KB, over budget. Store-level sweep (200 KiB
   stream, KB written per KB):

   | min_bytes / max_age | 400 B/s | 1,000 B/s | 4,000 B/s |
   |---|---|---|---|
   | 4 KiB / 10 s | 3.20 | 3.10 | 3.10 |
   | 8 KiB / 10 s (rejected) | 3.20 | 2.63 | 2.63 |
   | **8 KiB / 30 s** | 2.63 | 2.63 | 2.63 |
   | 16 KiB / 30 s | 2.65 | 2.46 | 2.46 |
   | 32 KiB / 30 s (old) | 2.65 | 2.25 | 2.40 |
   | SPEC 1 s / 250 ms, no size trigger (4 KiB pages: 5.9-27 / 23) | 15.0 | — | 3.20 / 5.88 |

   `streamed_text_stays_within_the_write_budget` now gates the default policy at 400, 1,000 and
   4,000 B/s (2.63 KB/KB at each). The synthetic 64 KiB turn at speed 1 costs 3.49 KB/KB in total
   (was 2.44) because the old policy deferred the second half of the text to the final write (a
   crash at second 15 lost 28 KiB); chunked text costs ~2.3 KB per KB however it is cut (written
   once to the WAL, copied once by the checkpoint, plus overflow headers). That turn is still
   inside the restated budget (section 5). This is the durability-versus-bytes knob the SPEC owner
   should set.

Not changed, with the data that argued against:

- **Commit batching.** At wire speed ready events already share a commit. At the recorded cadence
  (long-tools: 21 commits for 22 durable events) only 1 of the 17 gaps between durable events
  is ≤ 2 ms and 3 are ≤ 16 ms, so any commit window inside the 5 ms in→out budget saves almost
  nothing, and a 16 ms one would save ~15% of commits while adding up to 16 ms to durable frames.
- **`events_item_started`** (5.6% at speed 1) is the cheapest in-progress marker crash recovery
  has: one small partial-index page per `item.started`; any replacement writes a page too or turns
  every thread load into a scan of its events.
- **`runs` as `WITHOUT ROWID`** would save one page per run (0.8%): not worth a table rebuild.

## 4. Result and latency

Final configuration (changes 1-4 and 6; checkpoint every 30 s, `receipts_age` kept):

| workload | WAL per run | ckpt per run (once per run) | WAL + ckpt | vs baseline |
|---|---|---|---|---|
| background-task | 52.5 KiB | 26.6 KiB | 264 KB/KB | 3.2x less |
| long-tools-approval | 88.9 KiB | 42.0 KiB | 81 KB/KB | 2.7x |
| short-chat | 43.5 KiB | 23.9 KiB | 617 KB/KB | 3.2x |
| long-tools-approval, speed 1 | 145 KiB | 26.5 KiB at 30 s cadence | 107 KB/KB | 3.1x (baseline at 120 s) |
| synthetic 64 KiB, speed 1 | 144 KiB | 80 KiB | 3.49 KB/KB | 1.6x |
| synthetic 16 / 64 / 256 KiB, speed 4 | 74 / 146 / 469 KiB | 38 / 85 / 286 KiB | 7.0 / 3.6 / 2.95 KB/KB | 2.5x / 1.5x / 1.1x |

Per-commit WAL frames at speed 1 (1 KiB each): `item.started` 3-4, `item.completed` 6-7, a command
with its receipt 3, a run start or end ~8 (`tests/write_amp.rs` gates the first three).

Daemon bench (`--target daemon`, 150 iterations, three interleaved runs per build; ranges across
runs):

| | durable in→out p50 / p99 | commit p50 / p99 | `write_bytes` per KB (long-tools / short-chat) |
|---|---|---|---|
| baseline | 0.48-0.50 / 2.61-4.25 ms (long-tools), 0.28 / 2.46-3.28 ms (short) | 0.21-0.22 / 1.95-2.62 ms | 189-191 / 1,465-1,469 |
| final | 0.47 / 2.57-3.75 ms (long-tools), 0.26-0.28 / 2.01-3.03 ms (short) | 0.20-0.22 / 1.72-2.56 ms | 71-74 / 498-509 |

The daemon bench was run on the first-pass configuration (120 s checkpoints, 8 KiB / 10 s
chunks, `receipts_age` dropped); the final one adds one index page per command commit, which is
inside that noise. Latency is unchanged within the noise of a shared box, inside the 5 ms in→out budget and the 3 ms
commit budget. Device-level `write_bytes` fell by the same factor as `wchar`.

## 5. Restated budget (proposal for the SPEC owner)

3 KB/KB is unreachable for short turns, whatever the store does: the cheapest durable commit
(`item.started`) writes 3 pages, which at 1 KiB pages is ≥ 3 KiB in the WAL plus up to 3 KiB at
the checkpoint. short-chat publishes 6 durable events for 112 bytes of text, so even a perfect
store writes ≥ 18-36 KiB, i.e. ≥ 160-320 KB per KB. The per-KB figure only means something for
the text part of long items.

Measured split (final configuration, synthetic turns at speed 4, checkpoint once per run):

- **marginal cost of streamed text: 2.6-2.7 KB per KB** (16 → 64 KiB: 2.63; 64 → 256 KiB: 2.73).
  Baseline had the same slope (2.58); its problem was the fixed part.
- **fixed cost: ~62 KiB per turn of 6 durable events, ~10 KiB per durable event** (baseline
  ~190 KiB, ~32 KiB per event).

Proposed SPEC §0 row, replacing "≤ 3 KB per KB streamed":

> SQLite bytes written (WAL + checkpoint) per turn ≤ **3 KB × KB of streamed text + 12 KiB × durable
> events** (12 pages of 1 KiB per durable event, checkpoint counted once per turn).

Every measured workload passes it (bytes per run vs allowance): background-task 75 / 121 KiB,
long-tools 126 / 269, short-chat 63 / 72, long-tools at speed 1 171 / 269, synthetic 64 KiB
221 / 264, synthetic 256 KiB 761 / 840. The baseline failed every one (short-chat 218 / 72).
`bench/replay --target wal` measures both terms; CI gates belong on `tests/write_amp.rs` (per
commit pages) and `tests/stream_bytes.rs` (per-KB slope) once the A/A noise floor is known.

## 6. Further options, not built (largest first)

1. **Compress chunks.** Chunk pages are ~42% of the 64 KiB synthetic turn's bytes. zstd on prose is
   ~3-4x, so roughly -0.9 KB/KB on long streams. Needs a new column (`item_chunks.text` is STRICT
   TEXT) and compression off the writer thread, as blobs already do.
2. **Keep the chunks as the body.** The final write re-stores the text (as a ~4x smaller blob,
   copied again at the checkpoint): ~0.5 KB/KB. Changes SPEC §4.2's "single final write".
3. **One b-tree for events.** `events` + its `(thread_id, seq)` key are 43% of frames at the
   recorded cadence. A rowid derived from (thread, seq) would drop the second b-tree, but changes
   `gseq` (frozen: `CommitOutcome::last_gseq`) and needs a table rebuild; `WITHOUT ROWID` does not
   work with 1 KiB pages (index-page local payload ≤ 231 B, events average ~500 B, so most would
   overflow).
4. **Status flips bump `updated_ms`** in `decide`, which moves the thread in both list indexes
   (7.6% of frames at speed 1). If the sidebar order followed user-visible activity only (prompts,
   run start/end), most of that would go. Actor semantics, not a store change.
5. **Bound the hourly receipt prune** (latency, not bytes; M0 behaviour). With `receipts_age` the
   scan is cheap, but deleting an hour's receipts in one commit is not: 400 rows took ~15 ms and
   4,000 rows 140-230 ms (`tests/receipts_prune.rs`), and every batch grouped with it waits.
   Deleting in bounded key batches over several commits (e.g. 200 rows each) would keep it under
   the 3 ms commit p99; it needs `PruneReceipts` to report rows deleted so the daemon can loop.
