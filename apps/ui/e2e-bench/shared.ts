import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { expect, type Page } from "@playwright/test";
import type { RpcOk, ThreadSummary } from "../src/gen/proto";
import { repoRoot, type RpcClient } from "../e2e/daemon";

/**
 * Shared by bench/ui (`ui.spec.ts`) and bench/device (`../e2e-device/device.spec.ts`): the
 * bench daemon (`serve --bench-harness`), thread setup, and the page-side recorders that time
 * "frame received -> painted", "token -> pixels" and "keystroke -> paint". Moved here from
 * ui.spec.ts unchanged.
 */

export const BIN =
  process.env.TANDEMD_BIN ??
  (existsSync(join(repoRoot, "target/release/tandemd")) ? join(repoRoot, "target/release/tandemd") : join(repoRoot, "target/debug/tandemd"));

export const LONG_ITEMS = Number(process.env.BENCH_LONG_ITEMS ?? 10_000);
export const SWITCH_THREADS = 6;
export const SWITCH_BASE = 200;
/** The spec's window for paging the whole 10k thread in; shorter for quick profiling runs. */
/** BENCH_PROFILE=1: also report main-thread time by source while streaming. */
export const PROFILE = process.env.BENCH_PROFILE === "1";
/** BENCH_TRACE=<file>: a Chromium performance trace of the stream (Chromium only). */
export const TRACE = process.env.BENCH_TRACE;
/** BENCH_CSS: extra CSS injected before the stream (A/B experiments on one build). */
export const EXTRA_CSS = process.env.BENCH_CSS;
/** BENCH_AB_CSS / BENCH_AB_PAIRS: see the A/B block in the test. */
export const AB_CSS = process.env.BENCH_AB_CSS;
export const AB_PAIRS = Number(process.env.BENCH_AB_PAIRS ?? 3);
export const PAGE_WINDOW_MS = Number(process.env.BENCH_PAGE_SECONDS ?? 240) * 1000;

export interface Running {
  child: ChildProcess;
  url: string;
  token: string;
}

export function start(home: string): Promise<Running> {
  const token = randomBytes(24).toString("hex");
  const info = join(home, "run", "dev-ws.json");
  rmSync(info, { force: true });
  const child = spawn(BIN, ["--home", home, "serve", "--dev-ws", "0", "--dev-ws-token", token, "--no-drivers", "--bench-harness", "--session-idle-close-secs", "600"], {
    env: { ...process.env, RUST_LOG: process.env.RUST_LOG ?? "warn", HOME: join(home, "user"), TANDEM_ACCOUNTS_ROOT: join(home, "accounts") },
    stdio: ["ignore", "ignore", "inherit"],
  });
  return new Promise((resolve, reject) => {
    const end = Date.now() + 30_000;
    const poll = () => {
      if (child.exitCode !== null) return reject(new Error("tandemd exited"));
      if (existsSync(info)) {
        try {
          const j = JSON.parse(readFileSync(info, "utf8")) as { url: string };
          return resolve({ child, url: j.url, token });
        } catch {
          // Being written.
        }
      }
      if (Date.now() > end) return reject(new Error("no dev-ws.json"));
      setTimeout(poll, 50);
    };
    poll();
  });
}

export async function stop(d: Running): Promise<void> {
  d.child.kill("SIGTERM");
  await new Promise((r) => (d.child.exitCode !== null ? r(null) : d.child.once("exit", r)));
}

export const selection = { harness: { kind: "acp" as const, agent: "bench" }, mode: "full-access" as const };

export async function createThread(c: RpcClient, project: string, title: string): Promise<string> {
  const r = (await c.call({ type: "thread.create", project_id: project, title, selection, worktree: false })) as Extract<RpcOk, { type: "thread" }>;
  return r.thread.thread_id;
}

export async function threads(c: RpcClient): Promise<ThreadSummary[]> {
  const r = (await c.call({ type: "thread.list", limit: 500 })) as Extract<RpcOk, { type: "thread_page" }>;
  return r.threads;
}

/** Waits until every thread in `want` is idle with at least `minHead` events. */
export async function settled(c: RpcClient, want: Map<string, number>): Promise<void> {
  const end = Date.now() + 600_000;
  for (;;) {
    const all = await threads(c);
    const done = [...want].every(([id, min]) => {
      const t = all.find((x) => x.thread_id === id);
      return t && t.status === "idle" && t.head_seq >= min;
    });
    if (done) return;
    if (Date.now() > end) throw new Error("bench threads never settled");
    await new Promise((r) => setTimeout(r, 250));
  }
}

export function makeRepo(root: string): string {
  const dir = join(root, "repo");
  mkdirSync(dir, { recursive: true });
  const git = (...a: string[]) =>
    execFileSync("git", a, { cwd: dir, stdio: "ignore", env: { ...process.env, GIT_AUTHOR_NAME: "b", GIT_AUTHOR_EMAIL: "b@example.com", GIT_COMMITTER_NAME: "b", GIT_COMMITTER_EMAIL: "b@example.com" } });
  git("init", "-q", "-b", "main");
  writeFileSync(join(dir, "README.md"), "# bench\n");
  git("add", "-A");
  git("commit", "-q", "-m", "init");
  return dir;
}

export interface Stats {
  n: number;
  p50: number;
  p95: number;
  max: number;
}

export function stats(v: number[]): Stats {
  const s = [...v].sort((a, b) => a - b);
  const q = (p: number) => Math.round((s[Math.min(s.length - 1, Math.floor(s.length * p))] ?? NaN) * 10) / 10;
  return { n: s.length, p50: q(0.5), p95: q(0.95), max: Math.round((s[s.length - 1] ?? NaN) * 10) / 10 };
}

/**
 * Page-side recorders, installed before the app loads.
 *
 * "Painted" is the end of the rendering update that showed a change: the first task after the
 * frame whose rAF callbacks, style, layout and paint ran with the change in the DOM. A
 * MessageChannel message posted from inside a rendering update (rAF callbacks, ResizeObserver
 * callbacks) runs right after that update; one posted from any other task can run before the
 * next frame, so a change made outside a frame first waits for the next rAF and posts from
 * there (the requestPostAnimationFrame polyfill). `requestAnimationFrame` is wrapped so every
 * frame, the app's own callbacks included, marks the in-frame window. The older estimate (a
 * `setTimeout(0)` queued from the mutation) ran before the paint whenever the DOM changed in a
 * message task (the markdown worker's replies), so it is kept only as `legacy` for comparison.
 */
export function installRecorders(opts: { profile: boolean }) {
  const w = window as unknown as Record<string, unknown>;
  w.__tandemPerf = { arrivals: [] };
  type Rec = { dom: number; paint: number; legacy: number; frame: number; inFrame: boolean };
  const seen = new Map<number, Rec>();
  w.__benchStamps = seen;
  const longTasks: number[] = [];
  const gaps: number[] = [];
  const self = { ms: 0 };
  w.__benchFrames = { longTasks, gaps, on: false, self };
  try {
    new PerformanceObserver((l) => {
      for (const e of l.getEntries()) longTasks.push(e.duration);
    }).observe({ type: "longtask", buffered: false });
  } catch {
    // WebKit: no Long Tasks API.
  }
  const epoch = () => performance.timeOrigin + performance.now();
  // In-frame window: from the first rAF callback of a frame to the task after its rendering.
  let inFrame = false;
  let frameStart = 0;
  const after = new MessageChannel();
  const afterQueue: (() => void)[] = [];
  after.port1.onmessage = () => {
    const q = afterQueue.splice(0);
    for (const f of q) f();
  };
  const postAfterFrame = (f: () => void) => {
    afterQueue.push(f);
    after.port2.postMessage(0);
  };
  const native = window.requestAnimationFrame.bind(window);
  const markFrame = (t: number) => {
    if (inFrame) return;
    inFrame = true;
    frameStart = performance.timeOrigin + t;
    postAfterFrame(() => (inFrame = false));
  };
  window.requestAnimationFrame = (cb: FrameRequestCallback) =>
    native((t) => {
      markFrame(t);
      const t0 = performance.now();
      cb(t);
      if ((w.__benchFrames as { on: boolean }).on && cb !== frame) (prof[`raf`] ??= []).push(performance.now() - t0);
    });
  // BENCH_PROFILE: main-thread time by source while streaming (worker message handlers by
  // worker name, rAF callbacks, ResizeObserver callbacks), to find what delays frames.
  const prof: Record<string, number[]> = {};
  w.__benchProfile = prof;
  const timed = <A extends unknown[]>(key: string, f: (...a: A) => void) =>
    function (this: unknown, ...a: A) {
      const t0 = performance.now();
      try {
        f.apply(this, a);
      } finally {
        if ((w.__benchFrames as { on: boolean }).on) (prof[key] ??= []).push(performance.now() - t0);
      }
    };
  if (opts.profile) {
    const NativeWorker = window.Worker;
    window.Worker = class extends NativeWorker {
      constructor(url: string | URL, opts?: WorkerOptions) {
        super(url, opts);
        const name = opts?.name ?? "worker";
        let handler: ((ev: MessageEvent) => void) | null = null;
        super.onmessage = (ev: MessageEvent) => handler && timed(`task:${name}`, handler).call(this, ev);
        Object.defineProperty(this, "onmessage", { get: () => handler, set: (h) => (handler = h) });
      }
    };
    const NativeRO = window.ResizeObserver;
    window.ResizeObserver = class extends NativeRO {
      constructor(cb: ResizeObserverCallback) {
        super(timed("resizeObserver", cb));
      }
    };
  }
  // Frame gaps while streaming only: a rAF loop left running keeps Chromium producing a frame
  // every vsync, which changes when an idle page paints a keystroke (bench overhead).
  let last = performance.now();
  let looping = false;
  let first = true;
  const frame = (t: number) => {
    if (!(w.__benchFrames as { on: boolean }).on) {
      looping = false;
      return;
    }
    if (!first) gaps.push(t - last);
    first = false;
    const start = performance.timeOrigin + t;
    postAfterFrame(() => (prof.frame ??= []).push(epoch() - start));
    last = t;
    window.requestAnimationFrame(frame);
  };
  (w.__benchFrames as { start: () => void }).start = () => {
    (w.__benchFrames as { on: boolean }).on = true;
    if (looping) return;
    looping = true;
    first = true;
    window.requestAnimationFrame(frame);
  };
  const re = /~T(\d{13,17})~/g;
  const scan = (text: string | null) => {
    if (!text || !text.includes("~T")) return;
    const now = epoch();
    const fresh: Rec[] = [];
    for (const m of text.matchAll(re)) {
      const s = Number(m[1]);
      if (!seen.has(s)) {
        const rec = { dom: now, paint: NaN, legacy: NaN, frame: inFrame ? frameStart : NaN, inFrame };
        seen.set(s, rec);
        fresh.push(rec);
      }
    }
    if (fresh.length === 0) return;
    setTimeout(() => {
      const t = epoch();
      for (const r of fresh) r.legacy = t;
    }, 0);
    const painted = () => {
      const t = epoch();
      for (const r of fresh) r.paint = t;
    };
    if (inFrame) postAfterFrame(painted);
    else
      native((t) => {
        markFrame(t);
        for (const r of fresh) r.frame = performance.timeOrigin + t;
        postAfterFrame(painted);
      });
  };
  // Keystrokes: the frame after the event, then the task after that frame's rendering.
  w.__benchNextPaint = (cb: (frame: number, paint: number) => void) =>
    native((t) => {
      markFrame(t);
      postAfterFrame(() => cb(performance.timeOrigin + t, epoch()));
    });
  const start = () =>
    new MutationObserver((records) => {
      const t0 = performance.now();
      for (const r of records) {
        if (r.type === "characterData") scan(r.target.textContent);
        for (const n of r.addedNodes) scan(n.textContent);
      }
      self.ms += performance.now() - t0;
    }).observe(document.documentElement, { subtree: true, childList: true, characterData: true });
  if (document.documentElement) start();
  else addEventListener("DOMContentLoaded", start);
}

export async function openApp(page: Page, d: Running) {
  if (process.env.BENCH_DEBUG) page.on("console", (m) => console.log(`[page] ${m.type()} ${m.text()}`));
  await page.addInitScript(installRecorders, { profile: PROFILE });
  await page.goto(`/?dev=${encodeURIComponent(d.url)}&token=${encodeURIComponent(d.token)}`);
  await expect(page.getByTestId("env-state").first()).toContainText("connected", { timeout: 30_000 });
}

/** Clicks a thread's sidebar row; resolves when its newest item shows `Step <last>`. */
export function switchTo(page: Page, id: string, last: number): Promise<number> {
  return page.evaluate(
    ({ id, last }) =>
      new Promise<number>((resolve, reject) => {
        const row = document.querySelector<HTMLElement>(`.thread-row[data-thread="${id}"]`);
        if (!row) return reject(new Error(`no row for ${id}`));
        const target = row.closest<HTMLElement>("a,button,[role=link],[role=button]") ?? row.querySelector<HTMLElement>("a,button") ?? row;
        const t0 = performance.now();
        const done = () => {
          if (!location.pathname.endsWith(id)) return false;
          const items = document.querySelectorAll(".item");
          const lastEl = items[items.length - 1];
          const m = lastEl?.textContent?.match(/Step (\d+)/);
          return !!m && Number(m[1]) === last;
        };
        const timer = setTimeout(() => {
          obs.disconnect();
          reject(new Error(`switch to ${id} never showed Step ${last}`));
        }, 30_000);
        const obs = new MutationObserver(() => {
          if (!done()) return;
          obs.disconnect();
          clearTimeout(timer);
          setTimeout(() => resolve(performance.now() - t0), 0);
        });
        obs.observe(document.body, { subtree: true, childList: true, characterData: true });
        target.click();
      }),
    { id, last },
  );
}

/**
 * Types `text` into the composer. Per keystroke: event timestamp -> painted (see
 * `installRecorders`), split into the wait for the next frame and the frame itself; plus Event
 * Timing entries over 16 ms where supported (the browser's own presentation time).
 */
export async function keystrokes(page: Page, text: string, label = "Message"): Promise<{ est: number[]; wait: number[]; frame: number[]; legacy: number[]; eventTiming: number[]; keydownTiming: number[]; supported: boolean }> {
  await page.evaluate(() => {
    type K = { est: number[]; wait: number[]; frame: number[]; legacy: number[]; et: number[]; kd: number[]; supported: boolean; on: boolean };
    const w = window as unknown as { __keys: K; __benchNextPaint: (cb: (frame: number, paint: number) => void) => void };
    const fresh = !w.__keys;
    const keys: K = { est: [], wait: [], frame: [], legacy: [], et: [], kd: [], supported: false, on: true };
    w.__keys = keys;
    if (!fresh) return;
    try {
      new PerformanceObserver((l) => {
        for (const e of l.getEntries()) {
          if (!w.__keys.on || !(e.name === "keydown" || e.name === "keypress" || e.name === "input")) continue;
          w.__keys.et.push(e.duration);
          // keydown: one per keystroke, timestamp -> next presentation (8 ms granularity).
          if (e.name === "keydown") w.__keys.kd.push(e.duration);
        }
      }).observe({ type: "event", durationThreshold: 16, buffered: false } as PerformanceObserverInit);
      keys.supported = true;
    } catch {
      // No Event Timing in this engine.
    }
    document.addEventListener(
      "keydown",
      (ev) => {
        const k = w.__keys;
        if (!k.on) return;
        const t0 = performance.timeOrigin + ev.timeStamp;
        w.__benchNextPaint((frame, paint) => {
          k.est.push(paint - t0);
          k.wait.push(frame - t0);
          k.frame.push(paint - frame);
        });
        requestAnimationFrame(() => setTimeout(() => k.legacy.push(performance.timeOrigin + performance.now() - t0), 0));
      },
      { capture: true },
    );
  });
  await page.evaluate(() => {
    const w = window as unknown as { __keys: { supported: boolean } };
    w.__keys.supported = "PerformanceEventTiming" in window;
  });
  const box = page.getByRole("textbox", { name: label });
  await box.click();
  await page.keyboard.type(text, { delay: 40 });
  await page.waitForTimeout(300);
  const r = await page.evaluate(() => {
    const k = (window as unknown as { __keys: { est: number[]; wait: number[]; frame: number[]; legacy: number[]; et: number[]; kd: number[]; supported: boolean; on: boolean } }).__keys;
    k.on = false;
    return k;
  });
  await box.fill("");
  return { est: r.est, wait: r.wait, frame: r.frame, legacy: r.legacy, eventTiming: r.et, keydownTiming: r.kd, supported: r.supported };
}

export async function heapMb(page: Page): Promise<number | null> {
  if (page.context().browser()?.browserType().name() !== "chromium") return null;
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("HeapProfiler.enable");
  for (let i = 0; i < 3; i++) await cdp.send("HeapProfiler.collectGarbage");
  const { usedSize } = (await cdp.send("Runtime.getHeapUsage")) as { usedSize: number };
  await cdp.detach();
  return Math.round((usedSize / 1048576) * 10) / 10;
}

