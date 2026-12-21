# bench/device

The SPEC §0 **phone** budgets for the phone shell (`apps/ui/src/shell/phone`), in two forms:

1. **Emulated** (runs anywhere, here on the Linux devbox): WebKit and Chromium at an iPhone 15
   viewport (393×659 CSS px, DPR 3, touch), main thread slowed to phone class, against a real
   `tandemd serve --bench-harness`.
2. **Real device**: the phone app (or Safari on the phone) with `recorder.js` injected before
   the app, read out through Safari Web Inspector.

| metric | SPEC §0 phone budget |
|---|---|
| client: frame received → painted | p95 ≤ 2 frames (33.3 ms) |
| harness token → pixels | ≤ RTT + 60 ms |
| composer keystroke → paint | ≤ 33 ms |
| thread switch, cached / uncached | 200 / 600 ms |
| UI heap, 10k-item thread | ≤ 100 MB |

Numbers are reported with a verdict per budget, never gated (same policy as bench/ui: no A/A
noise floor yet).

## Emulated

```sh
cargo build --release -p tandemd          # the spec prefers target/release/tandemd
cd apps/ui && pnpm bench:device           # webkit-iphone and chromium-iphone
pnpm bench:device --project webkit-iphone # one engine
```

- spec: `apps/ui/e2e-device/device.spec.ts`; config: `apps/ui/playwright.device.config.ts`;
  daemon setup and recorders shared with bench/ui (`apps/ui/e2e-bench/shared.ts`).
- Same data as bench/ui: a 10k-item thread and six ~200-item threads written by the bench
  harness, the daemon restarted so first visits are uncached; a 300-token stream at
  100 tokens/s into the 10k thread; keystrokes on a short and on the 10k thread.
- Switches are **taps in the phone thread list** (back to the list, tap the row) until the
  thread screen paints its newest item.
- CPU: `BENCH_CPU_THROTTLE` (default 4, the DevTools "mid-tier mobile" factor).
  - Chromium: CDP `Emulation.setCPUThrottlingRate` (all of the page's threads, workers too).
  - WebKit: no throttling API exists, so an init script steals `1 − 1/rate` of the main thread
    with a 10 ms timer that busy-waits (7.5 ms at rate 4). Workers run at full speed. This is
    a rough model: a change can wait for the current burn (pessimistic for frame phase), while
    worker work is not slowed (optimistic for decode and markdown). The report's
    `floorChangeToPaintMs` (a bare overlay's text append → painted, same throttle) is the
    engine-plus-throttle floor to read the app's numbers against.
- Heap is Chromium only (CDP); WebKit exposes no heap API here.
- Output: one JSON line per engine (`[bench/device] {...}`) and `target/bench-device-<project>.json`.

Load matters: WebKit on this Linux box draws in software; note `uptime` with each run.

## Real device (iPhone)

Mac steps (docs/IOS-RELEASE.md sections 1-5 first):

1. On the Mac, run a daemon with the bench harness and the relay link on (the phone app reaches
   daemons only through the relay; relay settings are the relay track's `relay.*`):
   ```sh
   cargo build --release -p tandemd
   target/release/tandemd --home /tmp/bench-home serve --bench-harness
   ```
   Pair the phone with it (desktop → Devices → Pair a phone, then Join or pair → Scan QR code
   on the phone). Create a thread with the `bench` ACP agent and send `items 10000` once; wait
   until it is idle. Create six more threads with `items 200`.
2. Build the phone app with the recorder and run it on the device:
   ```sh
   cd apps/mobile
   pnpm tauri ios dev --device --features bench-recorder
   ```
   (`bench-recorder` appends `bench/device/recorder.js` to the app's initialization script; it
   is never part of a release build.)
3. Safari on the Mac → Develop → *your iPhone* → tandem. In the phone app:
   - open six threads once (uncached), then each again three times (cached);
   - open the 10k thread and send `stream 300 100`;
   - type a sentence in the composer.
4. In the Web Inspector console: `__benchDevice.report()`. Copy the JSON line into
   `docs/perf/` with the device model, iOS version, battery state (Low Power Mode off) and
   whether it was plugged in. `__benchDevice.reset()` starts over.

`recorder.js` measures device-local segments (frame → paint, keystroke, switch) without clock
sync. Token → pixels needs the phone's and the daemon host's clocks to agree (both on NTP); the
report labels it `tokenToPixelsMs_needsSyncedClocks`, and its RTT part is the real network's.

Heap on a device: Web Inspector → Timelines → JavaScript Allocations, snapshot with the 10k
thread open (budget 100 MB).

Low-end Android (SPEC §13 names one) follows when the Android app exists; the same recorder
works there through `chrome://inspect`.
