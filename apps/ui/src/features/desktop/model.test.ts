import { createRoot, createSignal } from "solid-js";
import { createRequire } from "node:module";
import { describe, expect, it, vi } from "vitest";
import type { ThreadSummary } from "../../gen/proto";
import type { TandemNotification } from "../notifications/model";
import { badgeCount, markSeen, updateUnseen } from "../notifications/model";
import { badgeUpdater, externalLinkUrl, type LinkClick, nativeNotifier, type PendingUpdate, trackKeepAwake, UPDATE_INTERVAL_MS, Updater, type UpdaterState, wantsKeepAwake } from "./model";

const n: TandemNotification = { kind: "turnCompleted", title: "Fix CI finished", body: "devbox", envId: "E", threadId: "T", tag: "E:T" };

function thread(over: Partial<ThreadSummary> = {}): ThreadSummary {
  return { thread_id: "T", title: "t", status: "idle", selection: { harness: { kind: "claude" }, mode: "auto" }, head_seq: 1, created_ms: 0, updated_ms: 0, ...over };
}

describe("native notifications", () => {
  it("asks once, then shows native notifications", async () => {
    const api = { isPermissionGranted: vi.fn(async () => false), requestPermission: vi.fn(async () => "granted"), sendNotification: vi.fn() };
    const notify = nativeNotifier(api);
    notify(n, () => {});
    notify({ ...n, title: "second" }, () => {});
    await vi.waitFor(() => expect(api.sendNotification).toHaveBeenCalledTimes(2));
    expect(api.requestPermission).toHaveBeenCalledTimes(1);
    expect(api.sendNotification).toHaveBeenCalledWith({ title: "Fix CI finished", body: "devbox", group: "E:T" });
  });

  it("falls back to the web notifier when denied", async () => {
    const api = { isPermissionGranted: vi.fn(async () => false), requestPermission: vi.fn(async () => "denied"), sendNotification: vi.fn() };
    const fallback = vi.fn();
    nativeNotifier(api, fallback)(n, () => {});
    await vi.waitFor(() => expect(fallback).toHaveBeenCalledTimes(1));
    expect(api.sendNotification).not.toHaveBeenCalled();
  });
});

describe("dock badge", () => {
  it("counts waiting threads plus turns finished unseen", () => {
    let unseen: ReadonlySet<string> = new Set();
    const ctx = { envId: "E", focusedThread: null };
    unseen = updateUnseen(unseen, thread({ status: "running" }), thread({ status: "idle" }), ctx);
    expect([...unseen]).toEqual(["E:T"]);
    // Looking at it, or a new turn, clears it; a finish on screen never sets it.
    expect(markSeen(unseen, "E", "T").size).toBe(0);
    expect(updateUnseen(unseen, thread({ status: "idle" }), thread({ status: "running" }), ctx).size).toBe(0);
    expect(updateUnseen(new Set(), thread({ status: "running" }), thread({ status: "idle" }), { envId: "E", focusedThread: "T" }).size).toBe(0);
    expect(updateUnseen(new Set(), undefined, thread({ status: "idle" }), ctx).size).toBe(0);
    expect(badgeCount(2, unseen)).toBe(3);
  });

  it("calls the shell only when the number changes", () => {
    const set = vi.fn(async () => {});
    const badge = badgeUpdater(set);
    badge(0);
    badge(2);
    badge(2);
    badge(0);
    expect(set.mock.calls.map((c) => (c as unknown[])[0])).toEqual([0, 2, 0]);
  });
});

describe("updater", () => {
  function fakeUpdate(version: string, fail = false): PendingUpdate {
    return {
      version,
      currentVersion: "0.0.1",
      downloadAndInstall: vi.fn(async (on) => {
        on?.({ event: "Started", data: { contentLength: 100 } });
        on?.({ event: "Progress", data: { chunkLength: 60 } });
        on?.({ event: "Progress", data: { chunkLength: 40 } });
        if (fail) throw new Error("signature mismatch");
        on?.({ event: "Finished" });
      }),
    };
  }

  it("checks at launch and periodically, offers, installs and relaunches", async () => {
    let tick: (() => void) | null = null;
    const clock = { setInterval: vi.fn((f: () => void, ms: number) => ((tick = f), expect(ms).toBe(UPDATE_INTERVAL_MS), 1)), clearInterval: vi.fn() };
    const offers: (PendingUpdate | null)[] = [null, fakeUpdate("0.0.2")];
    const api = { check: vi.fn(async () => offers.shift() ?? null), relaunch: vi.fn(async () => {}) };
    const states: UpdaterState[] = [];
    const u = new Updater(api, (s) => states.push(s), clock);
    u.start();
    await vi.waitFor(() => expect(api.check).toHaveBeenCalledTimes(1));
    expect(u.state.phase).toBe("idle");
    tick!();
    await vi.waitFor(() => expect(u.state.phase).toBe("available"));
    await u.install();
    expect(api.relaunch).toHaveBeenCalledTimes(1);
    const installing = states.filter((s) => s.phase === "installing");
    expect(installing.at(-1)).toMatchObject({ version: "0.0.2", done: 100, total: 100 });
    u.stop();
    expect(clock.clearInterval).toHaveBeenCalledWith(1);
  });

  it("reports a failed install and does not relaunch; Later hides that version", async () => {
    const api = { check: vi.fn(async () => fakeUpdate("0.0.3", true)), relaunch: vi.fn(async () => {}) };
    const u = new Updater(api, () => {}, { setInterval: () => 1, clearInterval: () => {} });
    await u.check();
    await u.install();
    expect(u.state).toEqual({ phase: "error", message: "signature mismatch" });
    expect(api.relaunch).not.toHaveBeenCalled();
    await u.check();
    expect(u.state.phase).toBe("available");
    u.dismiss();
    await u.check();
    expect(u.state.phase).toBe("idle");
  });

  it("stays quiet when the feed is unreachable", async () => {
    const api = { check: vi.fn(async () => Promise.reject(new Error("offline"))), relaunch: vi.fn(async () => {}) };
    const u = new Updater(api, () => {}, { setInterval: () => 1, clearInterval: () => {} });
    await u.check();
    expect(u.state.phase).toBe("idle");
  });
});

describe("keep awake", () => {
  it("holds while a local daemon that allows it has a turn in flight", () => {
    const busy = [thread({ status: "running" })];
    expect(wantsKeepAwake([{ threads: busy, keepAwake: true }])).toBe(true);
    expect(wantsKeepAwake([{ threads: busy, keepAwake: false }])).toBe(false);
    expect(wantsKeepAwake([{ threads: [thread({ status: "waiting_for_approval" })], keepAwake: true }])).toBe(true);
    expect(wantsKeepAwake([{ threads: [thread()], keepAwake: true }])).toBe(false);
    expect(wantsKeepAwake([{ threads: [thread({ status: "running", archived_ms: 1 })], keepAwake: true }])).toBe(false);
    expect(wantsKeepAwake([])).toBe(false);
  });

  it("releases as soon as Settings turns it off, and reads the setting only on idle to busy", async () => {
    const [threads, setThreads] = createSignal<ThreadSummary[]>([thread()]);
    const [eff, setEff] = createSignal<Record<string, unknown> | null>(null);
    const calls: string[] = [];
    const env = {
      id: "local",
      state: () => "connected",
      threadList: threads,
      daemonSettings: eff,
      call: vi.fn(async () => {
        calls.push("settings.get");
        setEff({ "power.keep_awake": true });
        return { type: "ack" } as const;
      }),
    };
    const applied: boolean[] = [];
    const dispose = createRoot((d) => {
      trackKeepAwake(() => [env], (w) => applied.push(w));
      return d;
    });
    expect(calls).toEqual([]);
    setThreads([thread({ status: "running" })]);
    await Promise.resolve();
    expect(calls).toEqual(["settings.get"]);
    expect(applied).toEqual([true]);
    // More list changes while busy do not re-read the setting.
    setThreads([thread({ status: "running", updated_ms: 5 })]);
    setThreads([thread({ status: "waiting_for_approval" })]);
    expect(calls).toHaveLength(1);
    // Settings → Daemon turns it off: the `settings.set` reply updates `daemonSettings`.
    setEff({ "power.keep_awake": false });
    expect(applied).toEqual([true, false]);
    setEff({ "power.keep_awake": true });
    expect(applied).toEqual([true, false, true]);
    setThreads([thread()]);
    expect(applied).toEqual([true, false, true, false]);
    setThreads([thread({ status: "running" })]);
    expect(calls).toHaveLength(2);
    dispose();
  });
});

// jsdom ships no types; only these tests need a DOM.
const { JSDOM } = createRequire(import.meta.url)("jsdom") as { JSDOM: new (html: string) => { window: { document: Document } } };

describe("external links", () => {
  const origin = "http://localhost:5173";
  const click = (html: string, over: Partial<LinkClick> = {}): LinkClick => {
    const doc = new JSDOM(`<body>${html}</body>`).window.document;
    return { defaultPrevented: false, button: 0, target: doc.querySelector("[data-hit]"), ...over };
  };

  it("sends remote pages and new-window links to the system browser", () => {
    expect(externalLinkUrl(click(`<a href="https://claude.ai/oauth/authorize?x=1" target="_blank"><span data-hit>Open</span></a>`), origin)).toBe(
      "https://claude.ai/oauth/authorize?x=1",
    );
    expect(externalLinkUrl(click(`<a data-hit href="https://docs.example.com/a">docs</a>`), origin)).toBe("https://docs.example.com/a");
    expect(externalLinkUrl(click(`<a data-hit href="/settings" target="_blank">s</a>`), origin)).toBe(`${origin}/settings`);
  });

  it("leaves in-app navigation, other schemes and handled clicks alone", () => {
    expect(externalLinkUrl(click(`<a data-hit href="/settings/accounts">a</a>`), origin)).toBeNull();
    expect(externalLinkUrl(click(`<a data-hit href="mailto:x@example.com">m</a>`), origin)).toBeNull();
    expect(externalLinkUrl(click(`<a data-hit href="javascript:alert(1)">j</a>`), origin)).toBeNull();
    expect(externalLinkUrl(click(`<button data-hit>b</button>`), origin)).toBeNull();
    expect(externalLinkUrl(click(`<a data-hit href="https://x.example">x</a>`, { defaultPrevented: true }), origin)).toBeNull();
    expect(externalLinkUrl(click(`<a data-hit href="https://x.example">x</a>`, { button: 1 }), origin)).toBeNull();
  });
});
