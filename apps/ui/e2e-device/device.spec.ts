import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type CDPSession, expect, type Page, test } from "@playwright/test";
import { ensureDaemonBuilt, repoRoot, RpcClient } from "../e2e/daemon";
import { installRecorders, keystrokes } from "../e2e-bench/shared";
import { BIN, createThread, heapMb, LONG_ITEMS, makeRepo, PAGE_WINDOW_MS, type Running, settled, start, stats, stop, SWITCH_BASE, SWITCH_THREADS } from "../e2e-bench/shared";
import type { RpcOk } from "../src/gen/proto";

/**
 * bench/device (SPEC §0 phone column, §13): the bench/ui measurements on the **phone shell** at
 * an iPhone viewport (touch, DPR 3), with the main thread slowed to phone class:
 *
 * - Chromium: CDP `Emulation.setCPUThrottlingRate` (`BENCH_CPU_THROTTLE`, default 4: the
 *   DevTools "mid-tier mobile" preset). Throttles every thread of the page, workers included.
 * - WebKit (the iPhone's engine): no throttling API, so a duty-cycle load steals
 *   `1 - 1/rate` of the main thread (a 10 ms timer that busy-waits 7.5 ms at rate 4). Workers
 *   (the decode worker, markdown) run at full speed, so WebKit numbers are an optimistic bound
 *   for worker-heavy paths and a pessimistic one for frame phase (a change can wait for the
 *   current burn). Read them with the unthrottled `floor` control.
 *
 * Phone budgets (SPEC §0): frame received -> painted p95 ≤ 2 frames; token -> pixels ≤ RTT +
 * 60 ms (loopback here, RTT ≈ 0); keystroke -> paint ≤ 33 ms; thread switch cached / uncached
 * 200 / 600 ms; UI heap with the 10k-item thread ≤ 100 MB (Chromium only). Reported with a
 * verdict per budget, never gated (same policy as bench/ui). Real phones: bench/device/README.md.
 */

const THROTTLE = Number(process.env.BENCH_CPU_THROTTLE ?? 4);
const FRAME = 1000 / 60;
const BUDGET = { frameToPaintP95: 2 * FRAME, tokenToPixelsP95: 60, keystrokeP95: 33, switchCachedP95: 200, switchUncachedP95: 600, heapMb: 100 };

/** WebKit: the duty-cycle main-thread load (init script, before the app). */
function dutyCycle(rate: number) {
  if (!(rate > 1)) return;
  const period = 10;
  const busy = period * (1 - 1 / rate);
  const w = window as unknown as { __benchDuty: { stolenMs: number } };
  w.__benchDuty = { stolenMs: 0 };
  setInterval(() => {
    const t0 = performance.now();
    while (performance.now() - t0 < busy) {
      // burn
    }
    w.__benchDuty.stolenMs += performance.now() - t0;
  }, period);
}

async function throttle(page: Page, browser: string): Promise<CDPSession | null> {
  if (browser === "chromium") {
    const cdp = await page.context().newCDPSession(page);
    await cdp.send("Emulation.setCPUThrottlingRate", { rate: THROTTLE });
    return cdp;
  }
  await page.addInitScript(dutyCycle, THROTTLE);
  return null;
}

async function openPhone(page: Page, d: Running) {
  if (process.env.BENCH_DEBUG) page.on("console", (m) => console.log(`[page] ${m.type()} ${m.text()}`));
  await page.addInitScript(installRecorders, { profile: false });
  await page.goto(`/?layout=phone&dev=${encodeURIComponent(d.url)}&token=${encodeURIComponent(d.token)}`);
  await expect(page.locator(".phone-app")).toBeVisible({ timeout: 30_000 });
  await expect(page.getByTestId("env-state").first()).toContainText("connected", { timeout: 60_000 });
}

/** Taps a thread in the phone list; resolves when its newest item shows `Step <last>`. */
async function phoneSwitch(page: Page, id: string, last: number): Promise<number> {
  if (!(await page.getByTestId("phone-thread-list").isVisible())) {
    await page.getByRole("button", { name: "Back to threads" }).click();
    await expect(page.getByTestId("phone-thread-list")).toBeVisible();
  }
  await expect(page.locator(`a.phone-thread[data-thread="${id}"]`)).toBeVisible({ timeout: 30_000 });
  return page.evaluate(
    ({ id, last }) =>
      new Promise<number>((resolve, reject) => {
        const row = document.querySelector<HTMLElement>(`a.phone-thread[data-thread="${id}"]`);
        if (!row) return reject(new Error(`no row for ${id}`));
        const t0 = performance.now();
        const done = () => {
          if (!location.pathname.endsWith(id)) return false;
          const items = document.querySelectorAll(".item");
          const m = items[items.length - 1]?.textContent?.match(/Step (\d+)/);
          return !!m && Number(m[1]) === last;
        };
        const timer = setTimeout(() => {
          obs.disconnect();
          reject(new Error(`switch to ${id} never showed Step ${last}`));
        }, 60_000);
        const obs = new MutationObserver(() => {
          if (!done()) return;
          obs.disconnect();
          clearTimeout(timer);
          // The first task after the next rendering update: painted.
          requestAnimationFrame(() => setTimeout(() => resolve(performance.now() - t0), 0));
        });
        obs.observe(document.body, { subtree: true, childList: true, characterData: true });
        row.click();
      }),
    { id, last },
  );
}

test.describe.configure({ mode: "serial" });

let home = "";
let daemon: Running | undefined;
let longThread = "";
const switchThreads: { id: string; last: number }[] = [];

test.beforeAll(async () => {
  test.setTimeout(900_000);
  ensureDaemonBuilt();
  home = mkdtempSync(join(tmpdir(), "tandem-bench-device-"));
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
  daemon = await start(home);
});

test.afterAll(async () => {
  if (daemon) await stop(daemon);
  if (home) rmSync(home, { recursive: true, force: true });
});

test("bench/device", async ({ page }, info) => {
  test.setTimeout(900_000);
  const d = daemon!;
  const browser = info.project.name.startsWith("chromium") ? "chromium" : "webkit";
  const cdp = await throttle(page, browser);
  await openPhone(page, d);

  const uncached: number[] = [];
  for (const t of switchThreads) uncached.push(await phoneSwitch(page, t.id, t.last));
  const cached: number[] = [];
  for (let round = 0; round < 3; round++) for (const t of switchThreads) cached.push(await phoneSwitch(page, t.id, t.last));

  const keysShort = await keystrokes(page, "the quick brown fox jumps over the lazy dog 0123456789");

  const open10k = await phoneSwitch(page, longThread, LONG_ITEMS - 1);
  const heapOpen = await heapMb(page);

  // Engine floor at this throttle: timer tasks append to a bare overlay, timed to painted.
  const floor = await page.evaluate(
    () =>
      new Promise<number[]>((resolve) => {
        const w = window as unknown as { __benchNextPaint: (cb: (frame: number, paint: number) => void) => void };
        const out: number[] = [];
        const el = document.createElement("div");
        el.style.cssText = "position:fixed;left:8px;bottom:8px;width:200px;height:40px;overflow:hidden;font:12px monospace;pointer-events:none";
        document.body.append(el);
        let i = 0;
        const tick = () => {
          const t0 = performance.timeOrigin + performance.now();
          el.append(`f${i} `);
          w.__benchNextPaint((_f, paint) => {
            out.push(paint - t0);
            if (out.length === 200) {
              el.remove();
              resolve(out);
            }
          });
          if (++i < 200) setTimeout(tick, 10);
        };
        tick();
      }),
  );

  await page.evaluate(() => {
    const w = window as unknown as { __benchFrames: { longTasks: number[]; gaps: number[]; start: () => void } };
    w.__benchFrames.longTasks.length = 0;
    w.__benchFrames.gaps.length = 0;
    w.__benchFrames.start();
  });
  const box = page.getByRole("textbox", { name: "Message" });
  await box.fill("stream 300 100");
  await box.press("Enter");
  await expect(page.locator(".item-assistant_message").last()).toContainText("w299", { timeout: 120_000 });
  await expect(page.locator(".item.is-streaming")).toHaveCount(0, { timeout: 60_000 });
  await page.waitForTimeout(300);
  const raw = await page.evaluate(() => {
    const w = window as unknown as {
      __tandemPerf: { arrivals: [number, number][] };
      __benchStamps: Map<number, { paint: number }>;
      __benchFrames: { longTasks: number[]; gaps: number[]; on: boolean };
      __benchDuty?: { stolenMs: number };
    };
    w.__benchFrames.on = false;
    return { arrivals: w.__tandemPerf.arrivals, stamps: [...w.__benchStamps.entries()], gaps: w.__benchFrames.gaps, longTasks: w.__benchFrames.longTasks, duty: w.__benchDuty?.stolenMs ?? null };
  });
  const arrival = new Map(raw.arrivals.map(([s, at]) => [s, at] as const));
  const tokenToPixels: number[] = [];
  const frameToPaint: number[] = [];
  for (const [s, r] of raw.stamps) {
    tokenToPixels.push(r.paint - s / 1000);
    const a = arrival.get(s);
    if (a !== undefined) frameToPaint.push(r.paint - a);
  }

  const keysLong = await keystrokes(page, "the quick brown fox jumps over the lazy dog 0123456789");

  // Page the 10k thread's history in, then the heap again (Chromium).
  const list = page.locator(".vlist").first();
  const pageStart = Date.now();
  let pagedAll = false;
  while (Date.now() - pageStart < PAGE_WINDOW_MS) {
    await list.evaluate((el) => (el.scrollTop = 0));
    await page.waitForTimeout(120);
    if (await page.getByRole("heading", { name: "Step 0", exact: true }).count()) {
      pagedAll = true;
      break;
    }
  }
  const heapAll = await heapMb(page);
  if (cdp) await cdp.detach();

  const f2p = stats(frameToPaint);
  const t2p = stats(tokenToPixels);
  const keys = stats([...keysShort.est, ...keysLong.est]);
  const sw = { cached: stats(cached), uncached: stats(uncached) };
  const verdict = (v: number | null, budget: number) => (v === null || Number.isNaN(v) ? "n/a" : v <= budget ? "within" : "over");
  const report = {
    browser: info.project.name,
    tandemd: BIN.replace(repoRoot + "/", ""),
    viewport: page.viewportSize(),
    cpuThrottle: THROTTLE,
    throttleMethod: browser === "chromium" ? "cdp" : "duty-cycle",
    dutyCycleStolenMs: raw.duty === null ? null : Math.round(raw.duty),
    threadSwitchUncachedMs: sw.uncached,
    threadSwitchCachedMs: sw.cached,
    open10kUncachedMs: Math.round(open10k),
    frameToPaintMs: f2p,
    tokenToPixelsMs: t2p,
    keystrokeMs: keys,
    keystrokeShortThreadMs: stats(keysShort.est),
    keystrokeLongThreadMs: stats(keysLong.est),
    floorChangeToPaintMs: stats(floor),
    streamFrameGapMs: stats(raw.gaps),
    streamLongTasks: raw.longTasks.length,
    stampsSeen: raw.stamps.length,
    heap10kOpenMb: heapOpen,
    heap10kAllPagedMb: heapAll,
    pagedAllHistory: pagedAll,
    budgets: BUDGET,
    verdicts: {
      frameToPaintP95: verdict(f2p.p95, BUDGET.frameToPaintP95),
      tokenToPixelsP95: verdict(t2p.p95, BUDGET.tokenToPixelsP95),
      keystrokeP95: verdict(keys.p95, BUDGET.keystrokeP95),
      switchCachedP95: verdict(sw.cached.p95, BUDGET.switchCachedP95),
      switchUncachedP95: verdict(sw.uncached.p95, BUDGET.switchUncachedP95),
      heap10kOpen: verdict(heapOpen, BUDGET.heapMb),
    },
  };
  info.annotations.push({ type: "bench/device", description: JSON.stringify(report) });
  console.log(`[bench/device] ${JSON.stringify(report)}`);
  writeFileSync(join(repoRoot, "target", `bench-device-${info.project.name}.json`), JSON.stringify(report, null, 2));
  expect(raw.stamps.length).toBeGreaterThan(250);
});
