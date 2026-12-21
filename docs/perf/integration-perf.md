# Integration perf pass

What the integration review (`docs/reviews/integration-review.md`, "Performance") found slow or
unmeasured, what changed, and the numbers before and after. All runs on the shared dev box
(x86_64, 16 vCPU, load average 40-48 during every run below, release builds unless stated), so
absolute numbers are noisy; each row says how it was measured. Nothing here is gated in CI (no
A/A noise floor yet).

## Summary

| area | before | after | budget / note |
|---|---|---|---|
| port scan, per scan, 561 pids | 38.0 ms p50 (full `/proc` sweep) | 0.22 ms p50 unchanged, 6.8 ms cold | every 2-8 s per open session |
| listener source alone | 20.0 ms p50 (`/proc/net/tcp{,6}`, 269 sockets) | 0.14 ms p50 (`NETLINK_SOCK_DIAG`) | |
| thread list incl. archived, 5k threads | 19.0 ms p50 | 0.13 ms p50 | sidebar "show archived" |
| title search, 5k threads | 0.6-2.2 ms | 1.0-1.7 ms | palette, bounded by LIMIT |
| uncached actor load, git part | 8.3 ms p50 (serial) | 6.5 ms p50 (overlapped) | thread switch |
| approval during 50 MB upload (bench/ssh) | p95 49-54 ms, max 255 ms | p95 26.6 ms, max 29.1 ms | RTT + 50 ms: met |
| `tandemd` RSS, idle, 20 loaded threads | not measured | 15.6 MiB | 60 MB: met |
| UI (bench/ui) | not measured | see sections 6 and 10 | frame -> paint and token -> pixels met in both engines (section 10); keystroke p95 at the 60 Hz floor |
| streaming turn on the wire, 64 KB synthetic (M5 wire) | 68,354 B per run | 16,763 B with zstd (-75 %) | +1.7 ms CPU per run, both ends (section 11) |
| SQLite, 64 KiB stream at speed 4 | 3.49 KB/KB (review) | 3.56 KB/KB | 3 KB/KB missed; restated budget met (section 7) |

## 1. Port scan (review A8)

**Before.** Every scan read `/proc/net/tcp{,6}`, then `stat` and `environ` of every process
on the box, then the fd links of every tagged process: 38.0 ms p50 / 46.5 ms p95 over 561
pids, every 2 s per open session. It also offered the harness CLI's own sockets (MCP, IDE
bridges).

**After** (`crates/tandemd/src/pty/ports.rs`, `pty/sockdiag.rs`):

- Only the process trees of live PTYs and harness sessions are walked
  (`/proc/<pid>/task/*/children`), harness roots' own sockets are never offered, and a quiet
  scan backs off up to 4 intervals.
- Listeners and their inodes and owner uids come from `NETLINK_SOCK_DIAG` with the LISTEN
  state filtered in the kernel. The first fix round still read `/proc/net/tcp{,6}` on every
  scan, which the review measured as nearly all of the remaining 20 ms: the kernel formats
  every TCP socket on the box in text (269 here) and that is system time.
- Socket links are read only when the listener set, the watched processes or the live PTYs
  and threads changed.
- **Orphans.** A server that leaves its tree before any scan sees it (an agent's
  `npm run dev &` from a shell that exits at once) is found when its listener appears: a
  listener of the user's uid that no watched process holds is looked for once by
  `TANDEM_PTY_ID`/`TANDEM_THREAD_ID` in the environment of the user's other processes, matched
  against the live PTYs and threads, and the owner is remembered (pid + start time). This
  restores what the old full sweep found, at the cost of one sweep per new unexplained
  listener instead of one per scan. Harness roots and the daemon are excluded even though they
  carry the tag. Tests: `servers_orphaned_before_the_first_scan_are_found_by_environment` (fake
  `/proc`), `orphaned_server_on_the_real_proc_is_detected` (real process, real netlink).

`cargo test --release -p tandemd --lib scan_cost -- --ignored --nocapture` (one PTY root with a
python http.server; 60 iterations each):

| | p50 ms | p95 ms |
|---|---|---|
| old full sweep | 37.99 | 46.51 |
| new scan, cold (fresh scanner: tree walk + one orphan sweep over the user's 60 listeners) | 6.76 | 7.68 |
| new scan, unchanged (steady state) | 0.22 | 0.27 |
| listeners only, `/proc/net/tcp{,6}` | 19.97 | 25.02 |
| listeners only, `NETLINK_SOCK_DIAG` | 0.14 | 0.17 |

A Linux kernel without `inet_diag`, or a fake `/proc` in tests, falls back to the text files.

**macOS** (`pty/ports_macos.rs`): the trees from libproc, the user's listeners from one
`lsof -a -iTCP -sTCP:LISTEN -u <uid>` run, out-of-tree owners by `KERN_PROCARGS2`
environment, so orphans are found with no memory. Compile-checked for `aarch64-apple-darwin`
by `crates/tandemd/tests/macos_ports_check.sh` (which caught that tandemd did not depend on
`libc` and that the module's `unsafe` blocks were denied by the workspace lint: the macOS build
was broken). Not run or timed: that needs the Mac.

## 2. Thread lists and title search

**Before.** `threads_recent` and `threads_list` were keyed on `archived_ms`, so lists that
include archived threads, and title search, scanned every thread and sorted, with a
`max(seq)` seek per row.

**After** (migration `0005_perf_integration.sql`): both indexes are keyed on
`(archived_ms IS NOT NULL)`, then `updated_ms DESC`, so each group is in list order and the
readers merge the live and archived groups (`UNION ALL ... ORDER BY`, a MERGE in the plan).
Nothing follows `updated_ms`: the lists break ties by ascending rowid, which is the index's
implicit next key. The first fix round appended `deleted_ms, title` to `threads_recent` (to
filter title search on the index); that put a temp B-tree sort back into the hot live-only
sidebar list, the archived lists and the search, and `hot_queries_search_an_index` was red.
It is back to two columns and the plan test covers all five list and search queries.

`cargo test --release -p tandem-store --lib list_cost -- --ignored --nocapture` (5k threads,
every fifth archived, 200 events each; before = migrations 0001-0003 with the old SQL):

| query | rows | before p50 ms | after p50 ms |
|---|---|---|---|
| recent, with archived, first page | 101 | 19.010 | 0.127 |
| project, with archived, first page | 100 | 0.221 | 0.268 |
| title search, many matches | 20 | 2.157 | 0.963 |
| title search, one match | 1 | 0.712 | 1.697 |
| title search, no match | 0 | 0.600 | 1.618 |

Title search with few or no matches walks the index and reads each thread's row (about 1 ms
more than the old table scan at 5k threads). A separate covering index would cost one more
index page per commit on every thread update; for a palette query bounded by its `LIMIT` and
well under a frame, that write cost is not worth it.

## 3. Actor load (git)

`Actor::load` runs its two store reads and the two git processes (`rev-parse`, then the
checkpoint refs) concurrently instead of one after another.
`cargo test --release -p tandemd --lib load_git_cost -- --ignored --nocapture` (20
checkpoints): rev-parse 3.99 ms p50, for-each-ref 3.94 ms p50; serial 8.31 ms p50 / 16.28 ms
p95, overlapped 6.47 ms p50 / 14.34 ms p95. The two git calls depend on each other (the refs
need the repository), so the saving is the store reads and `thread_cwd` overlapping them.

## 4. Approval latency during a 50 MB upload

**Before.** Each blob was one row: the 50 MB blob commit held the single SQLite writer, and an
approval landing then waited behind it (bench/ssh p95 49.1 ms; review rerun 54.4 ms; max 255
ms).

**After.** Blobs of 1 MiB or more are written as zstd files in `<db>.blobs/`, fsynced, on the
blocking pool; the row commit records only that (`blobs.in_file`). Each put writes its own
temp file (the first round shared one temp path between concurrent puts of the same blob,
which could truncate a file already renamed into place); stale temp files are removed at open.

`cargo bench -p tandem-client --bench ssh` (loopback sshd, workspace release tandemd):

| scenario | n | p50 ms | p95 ms | max ms |
|---|---|---|---|---|
| approval reply, during 50 MB upload | 25 | 20.4 | 26.6 | 29.1 |
| approval -> request.resolved, during 50 MB upload | 25 | 3.8 | 11.1 | 20.3 |
| approval reply, idle | 5 | 17.1 | 17.6 | 17.6 |
| RPC round trip, spaced 25 ms | 50 | 0.8 | 1.5 | 3.5 |
| cold attach, live ControlMaster | 20 | 485.1 | 518.0 | 531.1 |

All 25 loaded answers were sent while their upload was still streaming or committing. Budget
RTT + 50 ms: met with room (was met by 1 ms). The ~17 ms floor is the client's 16 ms frame
pacing (`bench/ssh/README.md`). Cold attach is slower than the 2026-12-03 runs (285-420 ms p95);
this pass did not touch that path, and the box was at load 40+. Still far inside 1.5 s + 3 RTT.

## 5. Daemon RSS

`replay --target rss` (new; real `tandemd` release binary, 20 threads each with one completed
short-chat turn, then idle):

| phase | VmRSS | anon | file |
|---|---|---|---|
| started, no threads | 12.4 MiB | 1.2 | 11.1 |
| turns just completed | 15.6 MiB | 2.8 | 12.9 |
| idle 10 s, client attached | 15.6 MiB | 2.8 | 12.9 |
| idle, no clients | 15.6 MiB | 2.8 | 12.9 |

Budget ≤ 60 MB: met by a wide margin. No before number (no bench existed).

## 6. UI (bench/ui)

New: `apps/ui/e2e-bench/ui.spec.ts` with `tandemd serve --bench-harness` (`bench/ui/README.md`).
One run per browser, headless, on the loaded box; dev WebSocket on loopback, so RTT ≈ 0.

| metric | Chromium p50 / p95 | WebKit p50 / p95 | budget |
|---|---|---|---|
| thread switch, uncached | 78 / 142 ms | 93 / 266 ms | 300 ms: met |
| thread switch, cached | 32 / 108 ms | 35 / 59 ms | 100 ms: **Chromium p95 missed** |
| open the 10k-item thread, uncached | 43 ms | 96 ms | |
| harness token → pixels, 100 tok/s into 10k items | 46 / 66 ms | 91 / 136 ms | RTT + 40 ms: **missed** |
| client frame received → painted | 36 / 52 ms | 83 / 122 ms | 1 frame + 4 ms: **missed** |
| frame gaps while streaming | 16.7 / 16.8 ms, 0 > 50 ms | 43 / 76 ms, 19 > 50 ms | |
| long tasks while streaming | 0 | 0 | |
| keystroke → paint, short thread | 11.7 / 24.9 ms | 9 / 19 ms | 16 ms: **p95 missed** |
| keystroke → paint, 10k-item thread | 11.1 / 18.9 ms | 10 / 18 ms | 16 ms: **p95 missed** |
| JS heap after GC, 10k-item thread open | 5.7 MB | n/a | 150 MB: met |

Reading them:

- **The IndexedDB transcript cache is not needed for the budget measured here**: uncached
  switches are 142 / 266 ms p95 against 300 ms, with the daemon's load (store + git) included.
  The cached miss is an in-memory revisit (no fetch), so a disk cache would not help it; the
  time is rendering.
- **Frame → paint** misses by about 2x in Chromium with no long tasks and steady 16.7 ms frame
  gaps, so the cost sits between payload arrival in the decode worker and the commit: likely
  the worker → main-thread hop plus a coalescing wait of up to one frame before the DOM update.
  Not investigated further in this pass.
- **Keystroke** p95 misses are within a few ms of the budget in both browsers on a box at load
  40+.
- **The fully-paged 10k heap** was not reached: paging all history did not finish within the
  spec's 240 s window (`pagedAllHistory: false`), so only the open-thread heap is reported.

Open, with reasons: the UI misses above are measured but not fixed in this pass; they need
profiling of the UI render path (Chromium performance traces), which is UI work beyond the
daemon-side perf items this track owned. No phone numbers (`bench/device`, M5). Followed up in
section 10, which also found that this table's frame -> paint figures were underestimates.

## 7. SQLite write budget (restated)

`replay --target wal --synthetic-kb 64 --synthetic-only --speed 4 --iterations 10` (ext4):
144.1 KiB WAL + 83.6 KiB checkpoint per run = **3.56 KB per KB streamed**, 6 durable events
and 10.4 commits per run. At wire speed the same stream is 1.61 KB/KB (fewer chunk commits).
File-backed blobs do not change these (they start at 1 MiB).

3 KB/KB cannot be met for short turns by any store (each durable commit writes at least 3
pages, `docs/perf/store-write-amp.md` section 5), and the per-KB slope of streamed text alone
is 2.6-2.7 KB/KB. Proposed SPEC §0 row, replacing "≤ 3 KB per KB streamed" (unchanged from
store-write-amp.md, restated here with this pass's measurement):

> SQLite bytes written (WAL + checkpoint) per turn ≤ **3 KB × KB of streamed text + 12 KiB ×
> durable events** (a per-commit page budget of 12 pages of 1 KiB per durable event, plus the
> per-KB allowance for long items; checkpoint counted once per turn).

This run: 227.7 KiB against an allowance of 3 × 64 + 12 × 6 = 264 KiB: met.

## 8. Harness drivers bench

`replay --target drivers` replays the recorded Claude, Codex and ACP fixtures through the real
drivers. Each session is split at `SessionStarted` (`DriveTiming`): `start` (spawn and
handshake), `turn` (to the last event before `Exited`), and the shutdown grace reported
separately. The first round measured open → last pre-`Exited` event, which for ACP included
the driver's 300 ms `commands_wait`: the recorded agents never send
`available_commands_update`, so the driver waits out the timer before reporting the session
(it does the same live). That is a real start-up wait, now shown in `start`, not driver cost.

| fixture set | turn p50 | per inbound line (upper bound) | start p50 |
|---|---|---|---|
| claude (6 fixtures) | 0.02-1.00 ms | 1-17 µs | 0.3-0.8 ms |
| codex (5 fixtures) | 0.28-2.33 ms | 4-16 µs | 1.4-2.1 ms |
| acp (3 fixtures) | 0.15-0.25 ms | 13-25 µs | 302 ms (commands_wait) |

ACP's per-line bound divides the turn by all 10-11 inbound lines (handshake lines included),
so it is the loosest. Codex and ACP replays then spend ~2 s in shutdown grace, which is not
counted.

## 9. Smaller items

- **`conn.rs`**: idle connections skip the `pty_views` lock instead of locking and scanning it
  on every loop iteration. `tandem-client` link labels are shared `Arc<str>` instead of a
  `String` clone per PTY message.
- **Desktop shell `on_chan` framing: not changed.** Each PTY payload is copied once into the
  `kind | label | data` message. `InvokeResponseBody::Raw` takes an owned `Vec<u8>`, so header
  and payload must share one allocation; avoiding the copy would mean two IPC messages per
  payload (each costing more than the copy) or decoding mux frames into buffers with header
  room inside `tandem-client`. The copy is at most one 16 KiB mux frame (`MAX_PAYLOAD`),
  a few microseconds, next to Tauri's own IPC copy of the same bytes. The UI side reuses one
  `TextDecoder` for labels.

## 10. UI client budgets (bench/ui, branch ui-perf)

Profile first, then one change at a time, each with bench/ui before/after. Every row is the
median over runs of each run's p95 (or p50) unless it says otherwise; runs on the shared box at
load 11-30 (each block says which). WebKit reports whole milliseconds (its timer resolution).
Rust untouched; `tandemd` release build.

### 10.1 The bench was measuring paint too early

"Painted" was a `setTimeout(0)` queued from the MutationObserver. When the DOM changes in a
message task instead of a frame, that timer runs before the next rendering update. That was
the case for 294-295 of 300 stamps in Chromium (93-98 in WebKit): the visible text came from
the markdown worker's reply. Now "painted" is the first task after the rendering update that
showed the change (rAF + MessageChannel, `requestAnimationFrame` wrapped so the app's own
frames count), and the report keeps the old estimate as `*Legacy*` for comparison. Same build,
3 runs each, load 14-17:

| frame received -> painted, p95 | old estimate | rendering-update estimate |
|---|---|---|
| Chromium | 34.4 / 34.8 / 34.9 ms | 51.3 / 51.4 / 51.5 ms |
| WebKit | 41 / 51 / 58 ms | 54 / 70 / 82 ms |

So the real baseline was about 16 ms worse than section 6 reported. Other bench corrections:
the recorder's frame-gap rAF loop now runs only while streaming. Left running, it kept Chromium
producing a frame every vsync, so an idle page's keystroke always waited for the next tick
(keystroke p50 9.5 -> 4.0 ms, p95 unchanged). The recorder's own MutationObserver time is
reported (`benchObserverMs`: 11-33 ms over a 3 s stream, under 0.1 ms per frame). Tooling added
for this work: hop split (worker -> main, main -> frame start, frame start -> painted),
`BENCH_PROFILE`, `BENCH_TRACE`, in-page ABBA A/B (`BENCH_AB_CSS`), and same-moment controls
(idle frame gaps, a bare overlay's append -> paint, a bare textarea's keystroke -> paint).
See `bench/ui/README.md`.

### 10.2 Where frame -> paint went, and the changes

Baseline split (Chromium, p50): arrival -> frame start 40.5 ms, frame start -> painted 2.2 ms,
worker -> main 0.1 ms. The store write landed in frame N. The markdown effect then waited for
frame N+1 to post the text to the markdown worker, and the reply replaced the tail block in a
later message task, which painted at the frame after that. Decode, structured clone, Solid
fan-out and layout were each well under a millisecond (Chromium trace:
BeginMainFrame avg 3.8 ms with tracing on; rAF callbacks 0.8, two layouts 0.4 each because
the ResizeObserver re-lays out, paint 0.5, a hover hit test 0.4).

| change | commit | metric | before | after |
|---|---|---|---|---|
| streamed text past the worker's last render goes into the tail block as a raw text node, in the same frame as the store write | 38560e2 | frame -> paint p95, Chromium / WebKit | 51.4 / 70 ms | 18.2 / 23.5 ms (2 runs, load 17-20) |
| | | token -> pixels p95, Chromium / WebKit | 65.4 / 77.4 ms | 31.4 / 35.2 ms |
| worker flushes at the end of the socket task instead of a `setTimeout(0)` | reverted | worker -> main p95, Chromium | 1.8 ms | 1.8 ms: no gain, not kept |
| streaming markdown re-rendered at most every 100 ms (final text at once) | 47fd09e | markdown replies per 300-token stream | 177 | 29 |
| | | main-thread frame time per stream, Chromium / WebKit | 518 / 437 ms | 411 / 321 ms |
| | | frame -> paint p95, Chromium / WebKit | 18.2 / 22-28 ms | 18.2 / 22 ms (3 runs, load 13-17; WebKit within noise) |
| `LP_NUM_THREADS=4` for WebKit's software GL (bench env, not app) | not kept | WebKit frame -> paint p95, ABAB x3, load 25-30 | 39 ms | 36 ms: noise |
| unconfirmed streaming tail dimmed by text colour instead of `opacity: 0.92` | 5b1bfd0 | WebKit in-page ABBA, 4 pairs, 1218 stamps per side, load 26 (two runs) | p50 14 / 15, p95 31 / 34 ms | p50 11 / 12, p95 20 / 33 ms |
| | | 3 runs, load 24-29, WebKit frame -> paint p95 / stream frame gaps p95 | 22 / 25 ms | 18 / 20 ms |

On the colour change, only p50 moved consistently (-3 ms in both ABBA runs). The WebKit p95 gain
is within noise: the second ABBA run shows 34 -> 33 ms, and the 3-run 22 -> 18 ms comparison
was not interleaved and ran at load 24-29, where WebKit's frame clock slips. It also changes
what the user sees a little: children that set their own colour (links, inline code) are no
longer dimmed while the text is unconfirmed.

WebKit on this box is software-composited (WPE with llvmpipe: during a stream the
compositor thread used 26 % of a core and the 16 llvmpipe threads about 180 % in total).
Its frame clock slips under load. A page with no app code, appending tokens at 100/s to a
growing, scrolling paragraph, measured 17-24 ms append -> paint p95 at load 15-20 and 20-52 ms
at load 25. The bench's controls show the same floor in each run: `floorChangeToPaintMs` was
16 ms p95. Removing `contain: strict` and splitting the paragraph made no difference in those
experiments.

### 10.3 Paging the 10k thread in

`pagedAllHistory` was never true because nothing called `thread.history`. Three fixes:
`Environment.loadOlder` pages 500 items at a time (one page in flight per thread); the
transcript asks for a page near the top; and VirtualList checks for the top on every scroll,
because a clamped programmatic scroll left its flag set and swallowed the user's scroll (725c349).
Paging then still stalled on its first 10k page in most runs. The browser mux returned credit
only for whole consumed messages, so a reply bigger than the credit left (a 500-item page is
about 150 KB; the window is 256 KiB) deadlocked the control channel. The same call on a fresh
connection answered in 4 ms. Fixed by porting tandem-mux's partial-message credit (94b61ff).
Desktop and phone use the Rust mux, which already had it. Now all 10,002 items page in within
2-3 s of the 240 s window; Chromium heap after GC is 17.3 MB fully paged in (5.8 MB with the
200-item window open).

### 10.4 Result (3 runs per engine, load 11-19, full 240 s paging window)

The verdicts hold at moderate load. An independent rerun at load 40-50 (one run per engine)
measured frame -> paint p95 20.2 ms in Chromium (just under 20.7) and 25 ms in WebKit (over),
with WebKit stream frame gaps p95 29 ms; token -> pixels stayed met (33.3 / 37 ms). WebKit on
this box draws in software and its frame clock slips above load ~25, so a WebKit "met" here
means met at load under ~20; read the floor controls next to it. "Painted" is main-thread paint
(the end of the rendering update), not presentation: compositing, raster and display come
after it (in Chromium usually about one more vsync), so on-screen times are later than these
numbers, and the 16 ms keystroke target is even further out of reach at presentation time.

| metric | Chromium p50 / p95 | WebKit p50 / p95 | budget |
|---|---|---|---|
| client frame received -> painted | 9.0 / 18.8 ms (runs 17.8, 18.8, 20.2) | 10 / 17 ms (17, 17, 18) | 1 frame + 4 ms = 20.7 ms: **met** |
| harness token -> pixels, 100 tok/s into 10k items | 19.1 / 32.1 ms | 18 / 30 ms | RTT (~0) + 40 ms: **met** |
| ... split: worker -> main / main -> frame start / frame start -> painted, p95 | 1.2 / 15.0 / 4.0 ms | 1 / 15 / 2 ms | |
| stream frame gaps p95 (idle control) | 16.7 (16.8) ms | 17 (17) ms | |
| control: bare overlay append -> painted | 9.1 / 16.5 ms | 9 / 16 ms | |
| keystroke -> paint, short thread | 4.2 / 17.9 ms | 10 / 17 ms | 16 ms: **not met** |
| keystroke -> paint, 10k-item thread | 7.3 / 18.0 ms | 9 / 16 ms | 16 ms: **not met** in Chromium; WebKit runs 16, 17, 16 |
| control: same typing into a bare `<textarea>` | 3.7 / 17.4 ms | 9 / 16 ms | |
| thread switch cached / uncached, p95 | 13.3 / 40.8 ms | 22 / 80 ms | 100 / 300 ms: met |
| heap after GC, 10k open / fully paged in | 5.8 / 17.3 MB | n/a | 150 MB: met |

Left open, with the reason: **keystroke -> paint p95 is at the 60 Hz floor.** A keystroke at a
random moment waits up to one frame (16.7 ms) for the next paint. A bare `<textarea>` with
nothing attached, typed into in the same run, measures 17.4 ms p95 in Chromium and 16 ms in
WebKit (17 ms in standalone runs). The composer adds about 0.5 ms in Chromium and nothing
measurable in WebKit. No app change can bring a wall-clock p95 from the event timestamp under
16 ms at 60 Hz. The spec needs one of three restatements: "painted in the first frame after
the event", a 120 Hz target, or p50. The target is unchanged here. One one-off failure of
`e2e/m3/transcript.spec.ts` "composer" in a full-suite run did not reproduce in two more
full runs and 16 repeats of that spec.

### 10.5 Review fixes

An independent review of this branch found one major and four minors; verified and fixed:

- **History vs snapshot race (major).** `loadOlder` applied its reply with no check, so a
  snapshot landing while a page was in flight (a resync after a seq gap, or the post-reconnect
  resubscribe) got the stale page put in front of the new tail window, leaving a silent gap
  that never filled (the reply's `has_more_before` also replaced the snapshot's). Now each
  request carries the thread's snapshot generation and the ordinal it paged before;
  `prependHistory` drops a page that no longer joins the oldest held item, and `loadOlder`
  re-pages from the new window's top. New test in `environment.test.ts` (fails without the fix).
- **Streamed tail inside inline elements and headings (minor).** The raw tail went into the
  innermost last element, so text after inline code showed inside the `<code>`, text after a
  link became part of the link, and a paragraph after a heading showed at heading size until
  the worker caught up. The tail now descends only through block containers (paragraphs, list
  items, table cells, quotes, and code inside `pre`), and a suffix that starts a new block
  (after a blank line, a heading or a closed code fence) shows as its own pre-wrapped
  `.md-tail` block after the last block. Blank lines inside an open fence stay in the code.
  Cases added to `tail.test.ts`.
- **Bench caveats (minors).** Load caveat and "main-thread paint, not presentation" added to
  10.4 and `bench/ui/README.md`; the colour-change p95 is restated as within noise (10.2). The
  bench now reports `eventTimingKeydownOver16`: keystrokes whose keydown -> next presentation
  (Event Timing, 8 ms granularity) took 16 ms or more, composer vs bare textarea. Playwright's
  WebKit exposes Event Timing too.

After the fixes (3 runs per engine, load 10-14; median of per-run p95, runs in brackets):

| metric | Chromium p95 | WebKit p95 | budget |
|---|---|---|---|
| client frame received -> painted | 17.6 ms (17.4, 18.1, 17.6) | 17 ms (17, 17, 18) | 20.7 ms: met at this load |
| harness token -> pixels | 31.1 ms (31.1, 31.6, 30.1) | 30 ms (29.8, 29.8, 30) | 40 ms: met |
| control: bare overlay append -> painted | 16.5 ms | 15 ms | |
| keystroke -> paint, short / 10k thread | 17.8 / 17.1 ms | 17 / 16 ms | 16 ms: not met |
| control: bare `<textarea>` | 16.2 ms (16.2, 15.6, 17.3) | 16 ms | |
| Event Timing keydown >= 16 ms, composer / bare | 24-27 of 108 (22-25 %) / 11-16 of 54 (20-30 %) | 34-37 of 108 (31-34 %) / 12-15 of 54 (22-28 %) | |
| thread switch cached / uncached | 12.4 / 39.0 ms | 17 / 72 ms | 100 / 300 ms: met |
| paging all 10,002 items / heap fully paged in | 2 s / 17.3 MB | 2 s / n/a | 240 s / 150 MB: met |

Frame -> paint and token -> pixels are unchanged by the tail fix (10.4: 18.8 / 17 and
32.1 / 30 ms). `stampsFirstShownOutsideFrame` was 0 in every run. At presentation time the
Chromium composer and bare textarea miss 16 ms on about the same share of keystrokes, which
supports the frame-floor reading in 10.4. In WebKit the composer's share is higher (about 33 %
vs 25 %) in all three runs; with 54 bare keystrokes per run and 8 ms buckets this is not
conclusive, but it is a lead for the keystroke target in WebKit, not proof that the composer
costs nothing there.

## 11. M5 wire: channel plan, zstd, paced writes (branch m5-wire)

SPEC §3 L2 as `docs/M5-INTERFACES.md` §1 states it. Channel 0 carries the handshake and the secret
class only. 1 is `tandem.control` (calls and their replies) and 2 is `tandem.events` (thread
streams). The daemon opens 1 and 2 right after Welcome, and they are usable without a round
trip. PTY and bulk use their own channels. Streaming zstd is a cap (`zstd` only together with
`channels.v1`). It uses one context per direction, flushed per frame, and is never used for
the secret class. Writes are paced. `tandem_wire::pacing::tune_tcp` sets `TCP_NOTSENT_LOWAT`
16 KiB plus `TCP_NODELAY`; it is built and unit-tested here, but no socket calls it yet: no relay
socket exists on this branch, and the relay track wires it in when it adds one (M5-INTERFACES
§1). The loopback dev WebSocket keeps plain `TCP_NODELAY`, so bench/ui measures the same socket
as before. Byte streams (ssh stdio, the attach bridge) get a `DrainPacer`, which caps the
encoded bytes not yet acknowledged by a mux PING probe at about `rate × (min RTT + 10 ms) × 1.25`.
When over budget, only control-class frames leave.

All runs below are on the loaded dev box (load 15-30). The base is `m5-base` built in a
separate target dir. Wire bytes and CPU come from `bench/replay --target daemon`, which takes
`--wire-caps none|channels|zstd` (default `zstd`).

### 11.1 Profile first: the first pacer collapsed uploads

The first `DrainPacer` sent one probe per round trip with a budget of `rate × 5 ms`. Under
bench/ssh it cut the 50 MB upload from 74-186 MB/s (base) to 13-24 MB/s, even with no caps.
The approval p95 was 31-33 ms. There were two causes:

- A budget smaller than the bandwidth-delay product plus one acknowledgement interval shrinks
  geometrically.
- A writer that fills the whole budget in one burst with a single probe at its end leaves the
  pipe empty for a round trip. Throughput is then `budget / (budget/rate + rtt)`. A simulation
  at 5 MB/s and 20 ms showed 68 % utilisation.

The shipped pacer fixes both:

- Probes go every eighth of the budget, up to 8 in flight. A time-based probe is used only
  when none is in flight.
- The horizon covers min RTT plus the probe gap.
- Rates are sampled on a microsecond clock. Whole milliseconds latched the max filter onto
  doubled rates.

The unit simulation (`pacing::tests`) now holds 100 % steady-state utilisation from 1 MB/s at
2 ms to 100 MB/s at 0.3 ms and 2 MB/s at 150 ms. The queue stays at 14-26 ms, or at the
64 KiB floor on slow links.

### 11.2 bench/ssh (`cargo bench -p tandem-client --bench ssh`, loopback sshd)

| run | approval during 50 MB upload p50 / p95 / max | approval -> resolved p95 | upload alone | spaced RTT p50 |
|---|---|---|---|---|
| base 1 | 21.7 / 25.5 / 25.7 ms | 8.4 ms | 98 MB/s | 0.6 ms |
| base 2 | 20.1 / 28.9 / 39.3 ms | 25.5 ms | 74 MB/s | 0.8 ms |
| base 3 | 19.3 / 23.2 / 24.1 ms | 17.8 ms | 186 MB/s | 0.7 ms |
| m5-wire, zstd, 1 | 20.7 / 26.5 / 63.8 ms | 20.9 ms | 105 MB/s | 0.8 ms |
| m5-wire, zstd, 2 | 21.3 / 27.4 / 27.8 ms | 11.3 ms | 60 MB/s | 0.8 ms |
| m5-wire, zstd, 3 | 21.1 / 29.0 / 38.9 ms | 25.0 ms | 89 MB/s | 1.1 ms |
| m5-wire, `TANDEM_WIRE_CAPS=none` | 20.8 / 29.6 / 31.6 ms | 19.2 ms | 102 MB/s | 0.8 ms |

The budget of RTT + 50 ms is met in every run, at p95 26-30 ms against about 51 ms. Upload
throughput is within the base's spread, which is mostly box noise. Cold attach with a live
master was 508-583 ms p95, against a base of 472-843 ms.

On loopback the pacing cannot show a win. The ~17 ms approval floor is the client's 16 ms
frame pacing, and loopback ssh never builds megabytes of queue. The pacer is there for real
links, where ssh's 2 MiB channel window plus TCP would otherwise sit ahead of an approval.

### 11.3 Bytes on the wire and CPU (`bench/replay --target daemon --iterations 5`)

| case | base | none | channels.v1 | channels.v1 + zstd |
|---|---|---|---|---|
| short-chat, per run | 1880 B | 1880 B | 1880 B | 710 B |
| background-task, per run | 3454 B | 3454 B | 3454 B | 1235 B |
| long-tools-approval, per run | 9120 B | 9120 B | 9120 B | 2952 B |
| long-tools-approval, cold open snapshot / full replay | 4391 / 6801 B | same | same | 1852 / 1901 B |
| streaming turn, 64 KB synthetic (`--synthetic-kb 64 --synthetic-only`) | | 68,354 B | 68,354 B | 16,763 B |
| CPU per run, 64 KB synthetic (daemon + client, `getrusage`) | | 9.1 ms | 10.1 ms | 10.8 ms |
| CPU per run, long-tools-approval | | 4.7 ms | 4.8 ms | 6.1 ms |

Wire bytes without zstd are identical to base. The channel plan moves frames between channels
but adds no bytes per message. The 2 OPENs and their ACKs are counted inside the per-run
figure, which already includes connection setup. zstd cuts a streaming turn by 75 % and the
recorded fixtures by 62-68 %. The CPU cost is about 1.7 ms per 64 KB turn for both ends
together (about 26 µs per KB).

That figure includes the daemon decoding each shared outbox frame so that
`projection::keep_out_of_compression` can run. It is decoded only when zstd is on, and that
detector was still a stub that returned false when this was measured: the trust track's real
detector made it about 5x dearer (see "M5 integration fixes" at the end). A byte-level check, like the one already used to
classify the knock and `sign_in` frames, would remove the decode. Separating its cost from
zstd's own was not measured.

Memory: the encoder window is limited to 2^18 B (256 KiB) and decoders refuse windows above
2^20. That makes per-connection zstd state a fixed, small amount instead of the level-default
8 MiB window. It was not measured separately.

### 11.4 bench/ui (Chromium, 3 runs each, base vs m5-wire, load 15-30)

| metric, p95 | base | m5-wire |
|---|---|---|
| thread switch uncached | 64.7 / 33.5 / 40 ms | 67.1 / 47.4 / 44.1 ms |
| thread switch cached | 32.9 / 13 / 25 ms | 33.4 / 33.2 / 16 ms |
| token -> pixels | 32.5 / 33.1 / 32 ms | 34.5 / 32.8 / 33 ms |
| frame -> paint | 18.7 / 19.5 / 18.3 ms | 21.7 / 18.1 / 18.6 ms |

There is no regression beyond run-to-run noise. The dev-WebSocket client uses `channels.v1`
but not zstd: the TS side has no zstd decoder yet (see open items).

### 11.5 Open

- **TS zstd.** Adding `fzstd` to `apps/ui` was refused by the permission check in this
  session, so it needs the user's approval. Until then the UI offers only `channels.v1`, which
  the spec allows ("a client that cannot run zstd just omits the cap").
- **keep_out decode.** Replace it with a byte-level detector once the trust track defines the
  rule.
- **Pacer on real links.** It is tuned by simulation and loopback only. A run over a real WAN
  ssh link would confirm the queue bound. `tune_tcp` is untested on macOS: the option exists
  there, but no Mac was available.

## Cross-track touch points

Small additive edits outside this track's area, so merge after the driver tracks or expect
trivial conflicts: `with_pid` in `harness/{claude,codex,acp}/mod.rs` and `AppServer::pid`
(the session's process is the port-scan root), and `drive_timed`/`DriveTiming` plus a
`timing` field on `ReplayOutcome` in the three drivers' `fixture.rs` (bench only).

## M5 integration (`m5-int`, 2026-12-04)

Box load ~15 throughout; release `tandemd` from `cargo build --release -p tandemd`.

- **TS zstd** (open item above): done. `apps/ui` decodes with `fzstd` 0.1.1
  (`src/protocol/zstd.ts`) and the dev WS link offers `zstd`; the fixture comes from the Rust
  writer, so both ends are checked against the same stream.
- **Relay approval during a 50 MB upload**: p95 57.1 -> 37.4 / 45.9 ms (budget 50.6) after the
  pacer's rate samples were windowed (`docs/perf/relay-latency.md`, "Integration"). A
  reviewer's two reruns gave 51.9 (missed) and 37.6 ms: met in 3 of 4 n=15 runs, marginal.
  See "M5 integration fixes" below for the n=60 result.
- **bench/ssh** (`TANDEM_TEST_TANDEMD=<abs>/target/release/tandemd`): cold attach with a live
  master p50 498.5 / p95 517.8 ms (budget 1.5 s + 3 RTT met; previous release reruns 485-518),
  reattach p50 22.9 ms, spaced RTT p50 0.8 ms, approval during a 50 MB upload p95 19.6 ms
  (previous 19.0; budget met), 50 MB upload alone 353 ms. No regression from the pacer change.
- **bench/ui** (Chromium, two runs): thread switch uncached p95 51.8 / 35.0 ms, cached
  12.8 / 12.4 ms (budgets 300 / 100), token -> pixels p95 30.5 / 31.9 ms, frame -> paint p95
  17.6 ms, keystroke p95 16.8-17.2 ms, heap 17.6 MB all paged. No regression (previous: 37.8 /
  20.6, 31, 17.5, 17.8 ms, 17.4 MB). Keystroke -> paint p95 is *not* within its 16 ms budget:
  it sits at the 60 Hz frame floor (16.7-17.2 ms), the same as a bare textarea (section 10).
  WebKit (reviewer rerun at the same head): switch uncached / cached p95 69 / 16 ms, token ->
  pixels 29.7 ms, frame -> paint 17 ms, keystroke 17 ms (floor).

## M5 integration fixes (2026-12-04)

Box load ~15; release `tandemd`.

- **keep_out decode removed.** `projection::keep_out_of_compression_encoded` runs the secret
  detector on the encoded JSON frame bytes (first-byte filter, then the same patterns with
  JSON escapes accounted for), so `conn::send_outbound` no longer decodes shared outbox frames
  when zstd is on. Replay CPU per 64 KB streaming turn, both ends, three runs: channels.v1
  8.51 / 8.34 / 8.71 ms, zstd 11.02 / 10.97 / 10.95 ms, so zstd now costs ~2.5 ms per turn
  (the reviewer measured 3.5 ms with the decode; the 1.7 ms in 11.3 was with the stub
  detector). Recorded fixtures, channels vs zstd: long-tools 4.65 vs 6.34 ms, short-chat
  2.80 vs 3.89 ms, background 3.48 vs 4.89 ms. `perf` shows zstd compress / decompress as the
  remainder; the decode is gone from the profile.
- **Relay approval during a 50 MB upload, n=60:** p50 33.0 / p95 44.9 / max 69.6 ms, resolved
  p50 16.2 / p95 26.9 ms, upload alone 7,591 ms, budget 50.7 ms: met (marginal on n=15 runs,
  see `relay-latency.md`).
- **bench/ssh:** cold attach with live master p50 508.5 / p95 542.2 ms (budget 1,502 met),
  reattach p50 17.2 ms, spaced RTT p50 0.8 ms, approval during a 50 MB upload p95 20.0 ms,
  upload alone 343 ms. No regression (previous p95 517.8 / 19.6 ms; the 542 ms cold attach is
  within the earlier 485-531 ms max spread on this box).
- **bench/ui:** Chromium switch uncached / cached p95 55.2 / 12.2 ms, token -> pixels 32 ms,
  frame -> paint 18.2 ms, keystroke 17.0-17.4 ms (60 Hz floor), heap 17.6 MB. WebKit 77 / 18,
  31, 17, 16-17 ms. No regression beyond the run-to-run noise in 11.4.
