# bench/ui

The SPEC §0 client budgets against a real `tandemd`, in Chromium and WebKit. The spec lives
with the UI so it can import the generated protocol types and the e2e daemon helpers:

- spec: `apps/ui/e2e-bench/ui.spec.ts`
- config: `apps/ui/playwright.bench.config.ts` (builds the UI, serves `vite preview`, one test
  at a time)
- daemon side: `tandemd serve --bench-harness` registers the ACP agent `bench`
  (`crates/tandemd/src/harness/bench.rs`), which writes long threads and streams tokens
  stamped with their emit time. It spawns nothing.

```sh
cargo build --release -p tandemd          # the spec prefers target/release/tandemd
cd apps/ui && pnpm bench:ui               # both browsers; --project chromium for one
```

`TANDEMD_BIN` picks another binary; `BENCH_LONG_ITEMS` (default 10,000) sizes the long thread.

What it measures, per browser (procedure in the spec's header comment):

| metric | SPEC §0 budget |
|---|---|
| thread switch, uncached (first visit after a daemon restart) / cached (revisit) | 300 / 100 ms |
| harness token → pixels, 100 tok/s into the 10k-item thread (dev WS, loopback) | RTT + 40 ms |
| client frame received → painted, same stream | 1 frame + 4 ms |
| composer keystroke → paint, short thread and 10k-item thread | 16 ms |
| JS heap after GC, 10k-item thread open, then fully paged in (Chromium only) | 150 MB |

"Painted" is the end of the rendering update that showed the change: the first task after the
frame whose rAF callbacks, style, layout and paint ran with it (rAF + MessageChannel, with
`requestAnimationFrame` wrapped so the app's own frames count). Keystrokes run from the event's
timestamp. The report also splits frame -> paint into worker -> main thread, main thread ->
frame start and frame start -> painted, and carries same-moment controls: frame gaps while
idle, `floorChangeToPaintMs` (a bare overlay's text append -> painted) and
`keystrokeBareTextareaMs` (typing into a bare `<textarea>`), so a reader can tell what the box
and engine cost from what the app costs. On a 60 Hz frame clock, any change that arrives at a
random time waits up to one frame for the next paint; the controls show that floor.

"Painted" is main-thread paint, not presentation: compositing, raster and display come after
it and are not counted (in Chromium usually about one more vsync), so "token → pixels" and
"keystroke → paint" understate on-screen time. Where the engine exposes presentation time
(Event Timing: Chromium, and the Playwright WebKit build exposes it too), `eventTimingKeydownOver16`
counts keystrokes whose keydown → next presentation took 16 ms or more (the API rounds to 8 ms),
for the composer and for the bare textarea, so the floor comparison can be made at presentation
time too. Frame timing is
load-sensitive (WebKit on this Linux box draws in software and slips above load ~25), so read a
verdict together with the load the run saw and the floor controls.

Knobs (all optional): `BENCH_PAGE_SECONDS` (paging window, default 240), `BENCH_PROFILE=1`
(main-thread time by source while streaming), `BENCH_TRACE=<file>` (Chromium trace of the
stream), `BENCH_AB_CSS` / `BENCH_AB_PAIRS` (ABBA streams without/with extra CSS in one page),
`BENCH_DEBUG=1` (page console, paging progress).

Numbers are reported, never gated (no A/A noise floor yet). Results:
`docs/perf/integration-perf.md` (sections 6 and 10).
