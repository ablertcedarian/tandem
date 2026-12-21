# bench/device results

## 2026-12-04, Linux devbox (emulated phone), load average 26-31 (other agents running)

`pnpm bench:device`, release `tandemd`, iPhone 15 viewport (393x659, DPR 3, touch), CPU
throttle 4 (Chromium: CDP; WebKit: duty cycle on the main thread only). p50 / p95 in ms.

WebKit's verdict is main-thread only: its throttle is a duty cycle on the main thread and
workers (decode, markdown) run at full speed, so worker-bound numbers are optimistic. Chromium's
CDP throttle covers workers too; real devices (bench/device/README.md) are the verdict.

| metric (phone budget) | WebKit (main thread only) | Chromium |
|---|---|---|
| thread switch uncached (600) | 62 / 142 | 67 / 245 |
| thread switch cached (200) | 19 / 33 | 41 / 87 |
| frame received -> painted (p95 <= 33.3) | 13 / 27 | 21 / **50 (over)** |
| token -> pixels, loopback (RTT + 60) | 25 / 43 | 32 / 60 |
| keystroke -> paint (33) | 12 / 24 | 11 / 22 |
| floor control: bare append -> paint | 9 / 20 | 12 / 25 |
| heap, 10k thread open / fully paged (100 MB) | n/a | 5.8 / 17.2 MB |

Chromium at 4x throttle misses frame -> paint p95 by 17 ms with a floor p95 of 25 ms; not
profiled yet (next step: split arrival -> frame start vs frame start -> paint with
`BENCH_PROFILE=1`-style instrumentation at the throttle). WebKit's duty cycle does not slow
workers, so its frame -> paint is optimistic for worker-bound work.

## bench/ui A/B for the clients change (desktop shell unaffected)

Same box and load, base `6e84291` (A) vs this branch (B), alternated A B A B, p95 ms:

| | swU | swC | token->px | frame->paint | key short | key 10k | heap open/all |
|---|---|---|---|---|---|---|---|
| Chromium A | 78 / 78 | 30 / 47 | 36 / 33 | 23 / 20 | 19 / 18 | 20 / 19 | 5.8 / 17.3 |
| Chromium B | 58 / 96 | 34 / 37 | 34 / 36 | 20 / 24 | 20 / 17 | 17 / 20 | 5.9 / 17.4 |
| WebKit A | 120 / 121 | 49 / 69 | 47 / 52 | 36 / 42 | 21 / 34 | 17 / 17 | - |
| WebKit B | 203 / 125 | 52 / 59 | 59 / 53 | 43 / 39 | 26 / 24 | 23 / 17 | - |

(two rounds per cell). With two rounds and no A/A floor this table alone is inconclusive
(WebKit swU went 120 -> 203 in one round), so the A/B was re-run below with medians.

### Re-run with medians (fixer pass, after the offline-queue fixes)

Base `6e84291` (A, `git archive` of `apps/ui` built separately) vs this branch (B), same
release `tandemd`, `BENCH_PAGE_SECONDS=60`, alternated A B per round, 3 rounds per cell, load
average 17-32 during the runs (cargo builds of other tracks ran too). Median of the per-round
p95, ms:

| | swU | swC | token->px | frame->paint | key short | key 10k | floor | heap open/all (MB) |
|---|---|---|---|---|---|---|---|---|
| Chromium A | 70 | 33 | 32 | 19 | 17 | 18 | 17 | 5.8 / 17.3 |
| Chromium B | 61 | 25 | 33 | 19 | 19 | 18 | 17 | 5.9 / 17.4 |
| WebKit A | 129 | 43 | 48 | 34 | 18 | 17 | 16 | - |
| WebKit B | 87 | 19 | 31 | 18 | 16 | 17 | 16 | - |

No metric is worse for B beyond a millisecond or two; B's WebKit rounds 2-3 happened to see
lower load (19-21) than A's (20-30), so B's WebKit gains are load, not the change. Verdict: no
regression at this load, still without an A/A floor; the +0.1 MB heap is the phone shell's
code in the bundle.
