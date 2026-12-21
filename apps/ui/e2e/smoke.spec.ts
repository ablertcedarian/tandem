import { expect, test } from "@playwright/test";

/**
 * Renders a 10k-item synthetic thread, streams a turn at 100 tokens/s and records long tasks and
 * frame gaps. It reports rather than gates the timings: SPEC §13 wants an A/A noise floor before
 * any timing becomes a CI gate. What it does assert is behavioral: the list is virtualized, the
 * newest item is in view, and streamed text reaches the DOM.
 */

interface Perf {
  longTasks: number[];
  frameGaps: number[];
}

declare global {
  interface Window {
    __perf: Perf;
  }
}

test("10k-item thread renders virtualized and streams", async ({ page }, info) => {
  await page.addInitScript(() => {
    const perf: Perf = { longTasks: [], frameGaps: [] };
    window.__perf = perf;
    try {
      new PerformanceObserver((list) => {
        for (const e of list.getEntries()) perf.longTasks.push(Math.round(e.duration));
      }).observe({ type: "longtask", buffered: true });
    } catch {
      // WebKit has no Long Tasks API; frame gaps below still cover it.
    }
    let last = performance.now();
    const tick = (now: number) => {
      perf.frameGaps.push(now - last);
      last = now;
      requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  });

  const t0 = Date.now();
  await page.goto("/bench/transcript?items=10000");
  await expect(page.getByRole("heading", { name: "Synthetic thread (10000 items)" })).toBeVisible();
  const rows = page.locator("[data-vrow]");
  await expect(rows.first()).toBeVisible();
  const openMs = Date.now() - t0;

  // Virtualized: a small window of rows exists, not ten thousand.
  const mounted = await rows.count();
  expect(mounted).toBeGreaterThan(3);
  expect(mounted).toBeLessThan(150);

  // Follow mode: the newest item is mounted and the list is scrolled to the bottom.
  const list = page.locator(".vlist");
  const distanceFromBottom = () => list.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop);
  await expect.poll(distanceFromBottom).toBeLessThan(5);
  const lastStep = page.locator(".item").filter({ hasText: "Step 9997" });
  await expect(lastStep).toBeVisible();

  // Markdown rendered by the worker replaced the plain fallback for visible rows.
  await expect(page.locator(".md-block h3").last()).toBeVisible();

  // Stream a turn at 100 tokens/s and watch the text arrive.
  const openLongTasks = await page.evaluate(() => [...window.__perf.longTasks]);
  await page.evaluate(() => {
    window.__perf.longTasks.length = 0;
    window.__perf.frameGaps.length = 0;
  });
  await page.evaluate(() => window.__tandemBench!.stream(100, 2000));
  const streamed = page.locator(".item-assistant_message").last();
  await expect(streamed).not.toHaveClass(/is-streaming/);
  const text = (await streamed.innerText()).trim();
  expect(text.split(/\s+/).length).toBeGreaterThan(50);
  await expect.poll(distanceFromBottom).toBeLessThan(5);

  // Scroll to the top: the window moves, the row count stays bounded.
  await list.evaluate((el) => (el.scrollTop = 0));
  await expect(page.getByRole("heading", { name: "Step 1", exact: true })).toBeVisible();
  expect(await rows.count()).toBeLessThan(150);

  const perf = await page.evaluate(() => window.__perf);
  const gaps = perf.frameGaps.slice(1).sort((a, b) => a - b);
  const p = (q: number) => Math.round(gaps[Math.min(gaps.length - 1, Math.floor(gaps.length * q))] ?? 0);
  const report = {
    browser: info.project.name,
    openMs,
    mountedRows: mounted,
    longTasksDuringOpen: openLongTasks,
    longTasksWhileStreaming: perf.longTasks.length,
    longestTaskMs: Math.max(0, ...perf.longTasks),
    frames: gaps.length,
    frameGapP50: p(0.5),
    frameGapP95: p(0.95),
    framesOver50ms: gaps.filter((g) => g > 50).length,
  };
  info.annotations.push({ type: "perf", description: JSON.stringify(report) });
  console.log(`[bench/ui] ${JSON.stringify(report)}`);
});
