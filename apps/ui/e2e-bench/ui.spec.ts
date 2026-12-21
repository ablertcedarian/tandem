import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test } from "@playwright/test";
import { ensureDaemonBuilt, repoRoot, RpcClient } from "../e2e/daemon";
import type { RpcOk } from "../src/gen/proto";
import { AB_CSS, AB_PAIRS, BIN, EXTRA_CSS, LONG_ITEMS, PAGE_WINDOW_MS, type Running, SWITCH_BASE, SWITCH_THREADS, type Stats, TRACE, createThread, heapMb, keystrokes, makeRepo, openApp, settled, start, stats, stop, switchTo } from "./shared";

/**
 * bench/ui (SPEC §0 client budgets, §13). A real tandemd with the bench harness: one project
 * (a git repository, so thread loads run their git lookups), a 10k-item thread and six
 * ~200-item threads, written by the harness and then the daemon restarted so no thread is
 * loaded. Measures, per browser:
 *
 * - thread switch, uncached (first visit after start: daemon load + snapshot + render) and
 *   cached (revisit in the same session);
 * - opening the 10k-item thread, then a 300-token stream at 100 tokens/s into it: harness
 *   token -> pixels (the bench harness stamps every token with its emit time) and client
 *   frame received -> painted (the decode worker reports when each stamp's payload arrived;
 *   `src/protocol/perf.ts`), plus long tasks and frame gaps while streaming;
 * - composer keystroke -> paint on a short thread and on the 10k-item thread;
 * - JS heap after GC with the 10k-item thread open, then with all of its history paged in
 *   (Chromium: CDP; WebKit has no heap API here).
 *
 * "Painted" is the first task after the rendering update that showed the change (see
 * `installRecorders`); same-moment controls (idle frame gaps, a bare overlay's append -> paint,
 * a bare textarea's keystroke -> paint) separate the engine's and box's floor from the app.
 * Numbers are reported, never gated. Results: docs/perf/integration-perf.md.
 */

test.describe.configure({ mode: "serial" });

let home = "";
let daemon: Running | undefined;
let longThread = "";
const switchThreads: { id: string; last: number }[] = [];

test.beforeAll(async () => {
  test.setTimeout(900_000);
  ensureDaemonBuilt();
  home = mkdtempSync(join(tmpdir(), "tandem-bench-ui-"));
  const repo = makeRepo(home);
  const first = await start(home);
  const c = new RpcClient({ url: first.url, token: first.token, home, uiPath: () => "", stop: async () => {} });
  const p = (await c.call({ type: "project.create", path: repo, name: "bench" })) as Extract<RpcOk, { type: "project" }>;
  const project = p.project.project_id;
  const want = new Map<string, number>();
  longThread = await createThread(c, project, `long ${LONG_ITEMS}`);
  await c.call({ type: "turn.send", thread_id: longThread, input: { text: `items ${LONG_ITEMS}`, attachments: [] } });
  want.set(longThread, LONG_ITEMS);
  for (let i = 0; i < SWITCH_THREADS; i++) {
    const n = SWITCH_BASE + i;
    const id = await createThread(c, project, `switch ${i}`);
    await c.call({ type: "turn.send", thread_id: id, input: { text: `items ${n}`, attachments: [] } });
    switchThreads.push({ id, last: n - 1 });
    want.set(id, n);
  }
  await settled(c, want);
  c.close();
  await stop(first);
  // Restarted: no thread is loaded, so first visits pay the daemon's load too.
  daemon = await start(home);
});

test.afterAll(async () => {
  if (daemon) await stop(daemon);
  if (home) rmSync(home, { recursive: true, force: true });
});

test("bench/ui", async ({ page }, info) => {
  test.setTimeout(600_000);
  const d = daemon!;
  await openApp(page, d);
  for (const t of switchThreads) await expect(page.locator(`.thread-row[data-thread="${t.id}"]`)).toBeVisible({ timeout: 30_000 });

  // Thread switch: first visits, then revisits.
  const uncached: number[] = [];
  for (const t of switchThreads) uncached.push(await switchTo(page, t.id, t.last));
  const cached: number[] = [];
  for (let round = 0; round < 3; round++) for (const t of switchThreads) cached.push(await switchTo(page, t.id, t.last));

  const keysShort = await keystrokes(page, "the quick brown fox jumps over the lazy dog 0123456789");
  // Control: the same typing into a bare <textarea> overlaid on the same page (no app handlers on
  // it, no reactive work): what vsync phase alone costs at this moment.
  await page.evaluate(() => {
    const t = document.createElement("textarea");
    t.setAttribute("aria-label", "bench-bare");
    t.rows = 3;
    t.style.cssText = "position:fixed;right:8px;top:8px;width:240px;z-index:9999";
    t.addEventListener("keydown", (e) => e.stopPropagation());
    document.body.append(t);
  });
  const keysBare = await keystrokes(page, "the quick brown fox jumps over the lazy dog 0123456789", "bench-bare");
  await page.evaluate(() => document.querySelector('[aria-label="bench-bare"]')?.remove());

  // The 10k-item thread: open, stream into it, heap.
  const open10k = await switchTo(page, longThread, LONG_ITEMS - 1);
  const heapOpen = await heapMb(page);
  if (EXTRA_CSS) await page.addStyleTag({ content: EXTRA_CSS });
  // Controls, same page and moment: frame gaps with the 10k thread open and idle, and the
  // engine's own floor for "text changed -> painted": 300 timer tasks at 100/s each append a
  // token to a small fixed overlay (no app code involved), timed to the next painted frame.
  const control = await page.evaluate(
    () =>
      new Promise<{ idleGaps: number[]; floor: number[] }>((resolve) => {
        const w = window as unknown as { __benchNextPaint: (cb: (frame: number, paint: number) => void) => void };
        const idleGaps: number[] = [];
        const floor: number[] = [];
        let last = performance.now();
        const f = (t: number) => {
          idleGaps.push(t - last);
          last = t;
          if (idleGaps.length < 90) requestAnimationFrame(f);
          else startFloor();
        };
        requestAnimationFrame(f);
        const startFloor = () => {
          const el = document.createElement("div");
          el.style.cssText = "position:fixed;left:8px;bottom:8px;width:320px;height:60px;overflow:hidden;font:12px monospace;pointer-events:none";
          document.body.append(el);
          let i = 0;
          const tick = () => {
            const t0 = performance.timeOrigin + performance.now();
            el.append(`f${i} `);
            w.__benchNextPaint((_frame, paint) => {
              floor.push(paint - t0);
              if (floor.length === 300) {
                el.remove();
                resolve({ idleGaps: idleGaps.slice(1), floor });
              }
            });
            if (++i < 300) setTimeout(tick, 10);
          };
          tick();
        };
      }),
  );
  await page.evaluate(() => {
    const w = window as unknown as { __benchFrames: { longTasks: number[]; gaps: number[]; on: boolean } };
    w.__benchFrames.longTasks.length = 0;
    w.__benchFrames.gaps.length = 0;
    (w.__benchFrames as unknown as { start: () => void }).start();
  });
  const box = page.getByRole("textbox", { name: "Message" });
  await box.fill("stream 300 100");
  const browser = page.context().browser();
  const tracing = TRACE && info.project.name === "chromium" && browser;
  if (tracing) await browser.startTracing(page, { path: TRACE, categories: ["devtools.timeline", "disabled-by-default-devtools.timeline", "blink", "cc", "viz", "benchmark"] });
  await box.press("Enter");
  const streamed = page.locator(".item-assistant_message").last();
  await expect(streamed).toContainText("w299", { timeout: 60_000 });
  await expect(page.locator(".item.is-streaming")).toHaveCount(0, { timeout: 30_000 });
  if (tracing) await browser.stopTracing();
  await page.waitForTimeout(200);
  const raw = await page.evaluate(() => {
    const w = window as unknown as {
      __tandemPerf: { arrivals: [number, number][]; main?: [number, number][] };
      __benchStamps: Map<number, { dom: number; paint: number; legacy: number; frame: number; inFrame: boolean }>;
      __benchFrames: { longTasks: number[]; gaps: number[]; on: boolean; self: { ms: number } };
    };
    w.__benchFrames.on = false;
    return {
      arrivals: w.__tandemPerf.arrivals,
      mainArrivals: w.__tandemPerf.main ?? [],
      stamps: [...w.__benchStamps.entries()],
      longTasks: w.__benchFrames.longTasks,
      gaps: w.__benchFrames.gaps,
      observerMs: w.__benchFrames.self.ms,
      profile: (w as unknown as { __benchProfile: Record<string, number[]> }).__benchProfile,
    };
  });
  const arrival = new Map(raw.arrivals.map(([s, at]) => [s, at] as const));
  const tokenToPixels: number[] = [];
  const tokenToDom: number[] = [];
  const frameToPaint: number[] = [];
  const frameToPaintLegacy: number[] = [];
  // frame received -> painted, split: arrival -> start of the frame that showed it (waiting:
  // the worker hop, any coalescing, the wait for vsync) and that frame's start -> painted.
  const arrivalToFrame: number[] = [];
  // ... and the first part again: worker arrival -> main thread (worker coalescing + postMessage).
  const mainAt = new Map(raw.mainArrivals.map(([s, at]) => [s, at] as const));
  const workerToMain: number[] = [];
  const mainToFrame: number[] = [];
  const frameStartToPaint: number[] = [];
  let outsideFrame = 0;
  for (const [s, r] of raw.stamps) {
    const emit = s / 1000;
    tokenToPixels.push(r.paint - emit);
    tokenToDom.push(r.dom - emit);
    if (!r.inFrame) outsideFrame++;
    const a = arrival.get(s);
    if (a !== undefined) {
      frameToPaint.push(r.paint - a);
      frameToPaintLegacy.push(r.legacy - a);
      arrivalToFrame.push(r.frame - a);
      const m = mainAt.get(s);
      if (m !== undefined) {
        workerToMain.push(m - a);
        mainToFrame.push(r.frame - m);
      }
      frameStartToPaint.push(r.paint - r.frame);
    }
  }
  // BENCH_AB_CSS: alternating streams without (A) and with (B) the CSS in one page, ABBA order,
  // so the box's load drift cancels; frame -> paint per variant.
  let ab: { A: Stats; B: Stats; css: string } | null = null;
  if (AB_CSS) {
    const sets: Record<"A" | "B", number[]> = { A: [], B: [] };
    let n = 300;
    for (let pair = 0; pair < AB_PAIRS; pair++) {
      for (const v of pair % 2 === 0 ? (["A", "B"] as const) : (["B", "A"] as const)) {
        n++;
        await page.evaluate(
          ({ css }) => {
            document.getElementById("bench-ab")?.remove();
            if (css) document.head.append(Object.assign(document.createElement("style"), { id: "bench-ab", textContent: css }));
          },
          { css: v === "B" ? AB_CSS : "" },
        );
        const before = await page.evaluate(() => [...(window as unknown as { __benchStamps: Map<number, unknown> }).__benchStamps.keys()].length);
        await box.fill(`stream ${n} 100`);
        await box.press("Enter");
        await expect(page.locator(".item-assistant_message").last()).toContainText(`w${n - 1}`, { timeout: 60_000 });
        await expect(page.locator(".item.is-streaming")).toHaveCount(0, { timeout: 30_000 });
        await page.waitForTimeout(200);
        const got = await page.evaluate((before) => {
          const w = window as unknown as { __tandemPerf: { arrivals: [number, number][] }; __benchStamps: Map<number, { paint: number }> };
          const at = new Map(w.__tandemPerf.arrivals);
          return [...w.__benchStamps.entries()].slice(before).flatMap(([s, r]) => (at.has(s) ? [r.paint - at.get(s)!] : []));
        }, before);
        sets[v].push(...got);
      }
    }
    await page.evaluate(() => document.getElementById("bench-ab")?.remove());
    ab = { A: stats(sets.A), B: stats(sets.B), css: AB_CSS };
  }

  const keysLong = await keystrokes(page, "the quick brown fox jumps over the lazy dog 0123456789");

  // Page in all of the 10k thread's history, then measure the heap again.
  const list = page.locator(".vlist").first();
  const pageStart = Date.now();
  let pagedAll = false;
  while (Date.now() - pageStart < PAGE_WINDOW_MS) {
    await list.evaluate((el) => (el.scrollTop = 0));
    await page.waitForTimeout(80);
    if (process.env.BENCH_DEBUG) console.log(await list.evaluate((el) => `${Math.round(el.scrollTop)} ${el.scrollHeight} ${el.querySelector(".vlist-row h3")?.textContent}`));
    if (await page.getByRole("heading", { name: "Step 0", exact: true }).count()) {
      pagedAll = true;
      break;
    }
  }
  const heapAll = await heapMb(page);

  const report = {
    browser: info.project.name,
    tandemd: BIN.replace(repoRoot + "/", ""),
    threadSwitchUncachedMs: stats(uncached),
    threadSwitchCachedMs: stats(cached),
    open10kUncachedMs: Math.round(open10k),
    tokenToPixelsMs: stats(tokenToPixels),
    tokenToDomMs: stats(tokenToDom),
    frameToPaintMs: stats(frameToPaint),
    frameToPaintLegacyEstimateMs: stats(frameToPaintLegacy),
    arrivalToFrameStartMs: stats(arrivalToFrame),
    frameStartToPaintMs: stats(frameStartToPaint),
    workerToMainMs: stats(workerToMain),
    mainToFrameStartMs: stats(mainToFrame),
    stampsFirstShownOutsideFrame: outsideFrame,
    benchObserverMs: Math.round(raw.observerMs * 10) / 10,
    ab,
    profile: Object.fromEntries(Object.entries(raw.profile).map(([k, v]) => [k, { ...stats(v), totalMs: Math.round(v.reduce((a, b) => a + b, 0)) }])),
    stampsSeen: raw.stamps.length,
    streamLongTasks: raw.longTasks.length,
    streamLongestTaskMs: Math.round(Math.max(0, ...raw.longTasks)),
    streamFrameGapMs: stats(raw.gaps),
    idleFrameGapMs: stats(control.idleGaps),
    floorChangeToPaintMs: stats(control.floor),
    streamFramesOver50ms: raw.gaps.filter((g) => g > 50).length,
    keystrokeShortThreadMs: stats(keysShort.est),
    keystrokeLongThreadMs: stats(keysLong.est),
    keystrokeBareTextareaMs: stats(keysBare.est),
    keystrokeWaitForFrameMs: stats([...keysShort.wait, ...keysLong.wait]),
    keystrokeFrameMs: stats([...keysShort.frame, ...keysLong.frame]),
    keystrokeLegacyEstimateMs: stats([...keysShort.legacy, ...keysLong.legacy]),
    eventTimingOver16ms: keysShort.supported ? keysShort.eventTiming.length + keysLong.eventTiming.length : null,
    // Presentation-time control (Event Timing): keystrokes whose keydown -> next
    // presentation took >= 16 ms, composer vs the bare textarea, out of `keystrokes` each.
    eventTimingKeydownOver16: keysShort.supported
      ? {
          keystrokes: { composer: keysShort.est.length + keysLong.est.length, bare: keysBare.est.length },
          composer: keysShort.keydownTiming.length + keysLong.keydownTiming.length,
          bare: keysBare.keydownTiming.length,
          composerMaxMs: Math.max(0, ...keysShort.keydownTiming, ...keysLong.keydownTiming),
          bareMaxMs: Math.max(0, ...keysBare.keydownTiming),
        }
      : null,
    heap10kOpenMb: heapOpen,
    heap10kAllPagedMb: heapAll,
    pagedAllHistory: pagedAll,
    pageHistorySeconds: Math.round((Date.now() - pageStart) / 1000),
  };
  info.annotations.push({ type: "bench/ui", description: JSON.stringify(report) });
  console.log(`[bench/ui] ${JSON.stringify(report)}`);
  const out = join(repoRoot, "target", `bench-ui-${info.project.name}.json`);
  writeFileSync(out, JSON.stringify(report, null, 2));
  expect(raw.stamps.length).toBeGreaterThan(250);
});
