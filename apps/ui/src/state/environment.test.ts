import { describe, expect, it } from "vitest";
import type { ClientMsg, ServerMsg, ThreadSnapshot, Welcome } from "../gen/proto";
import type { LinkEvents } from "../protocol/client";
import { type EnvClock, Environment, RpcFailure, effectivePins, sortThreads } from "./environment";
import { forwardedPorts } from "./ports";
import type { TranscriptCache } from "./transcript-cache";

const TID = "01KBGR4F01E40R2081040G2081";
const IID = "01KBGR4F02E81840G2081040G2";

const welcome: ServerMsg = {
  type: "welcome",
  proto: 1,
  daemon_version: "0.1.0",
  daemon_id: "D",
  caps: [],
  principal: { id: "P", kind: "owner", name: "me" },
  roles: [{ role: "owner" }],
} satisfies { type: "welcome" } & Welcome;

const snap: ThreadSnapshot = {
  thread: {
    thread_id: TID,
    title: "t",
    status: "running",
    selection: { harness: { kind: "claude" }, mode: "auto" },
    head_seq: 5,
    created_ms: 0,
    updated_ms: 0,
  },
  head_seq: 5,
  items: [{ item_id: IID, ordinal: 0, kind: "assistant_message", status: "in_progress", meta: {}, text: "abc", text_len: 3 }],
  open_requests: [],
  queue: [],
  has_more_before: false,
};

/** A scripted daemon: records what the client sends, lets the test push replies. */
class Harness {
  sent: ClientMsg[][] = [];
  events: LinkEvents[] = [];
  timers: { fn: () => void; ms: number }[] = [];
  now = 0;
  readonly clock: EnvClock = {
    now: () => this.now,
    setTimeout: (fn, ms) => this.timers.push({ fn, ms }),
    clearTimeout: () => {},
    random: () => 0.5,
  };
  readonly env: Environment;
  errors: string[] = [];

  constructor(transcripts?: TranscriptCache) {
    this.env = new Environment({
      id: "E",
      label: "dev",
      clock: this.clock,
      transcripts,
      onError: (m) => this.errors.push(m),
      connector: (events) => {
        const log: ClientMsg[] = [];
        this.sent.push(log);
        this.events.push(events);
        return { send: (m) => log.push(m), close: () => {} };
      },
    });
  }

  get conn() {
    return this.events[this.events.length - 1]!;
  }
  get out() {
    return this.sent[this.sent.length - 1]!;
  }
  open() {
    this.conn.status("open");
  }
  push(...msgs: ServerMsg[]) {
    this.conn.messages(msgs, 0);
  }
  calls() {
    return this.out.filter((m): m is Extract<ClientMsg, { type: "call" }> => m.type === "call");
  }
  reply(rpcType: string, result: Extract<ServerMsg, { type: "ok" }>["result"]) {
    const call = this.calls().find((c) => c.rpc.type === rpcType);
    if (!call) throw new Error(`no ${rpcType} call`);
    this.push({ type: "ok", id: call.id, result });
  }
}

describe("Environment detected ports", () => {
  it("loads forward.list after Welcome and follows shell changes", async () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    const f = { port: 5173, host: "127.0.0.1", channel_id: TID, detected: true, label: "node", thread_id: TID, pid: 42 };
    h.reply("forward.list", { type: "forwards", forwards: [f] });
    await Promise.resolve();
    expect(h.env.forwards()).toEqual([f]);
    h.push({ type: "shell", gseq: 1, change: { type: "forwards", forwards: [] } });
    expect(h.env.forwards()).toEqual([]);
    // No channel support on this transport.
    expect(h.env.channel("x", { data: () => {}, closed: () => {} })).toBeNull();
  });
});

describe("Environment port forwards", () => {
  it("forgets forwards when the link closes or on disconnect", async () => {
    const opened: number[] = [];
    const ports = forwardedPorts({
      open: async (port) => (opened.push(port), port),
      close: async () => {},
      openExternal: () => {},
    });
    const events: LinkEvents[] = [];
    const env = new Environment({
      id: "E",
      label: "ssh",
      ports,
      clock: { now: () => 0, setTimeout: () => 0, clearTimeout: () => {}, random: () => 0.5 },
      connector: (e) => (events.push(e), { send: () => {}, close: () => {} }),
    });
    env.connect();
    events[0]!.status("open");
    events[0]!.messages([welcome], 0);
    await env.ports.reach(3000);
    expect(env.ports.open().get(3000)).toBe(3000);
    events[0]!.status("closed", "network down");
    expect(env.ports.open().size).toBe(0);
    await env.ports.reach(3000);
    expect(env.ports.open().size).toBe(1);
    env.disconnect();
    expect(env.ports.open().size).toBe(0);
    expect(opened).toEqual([3000, 3000]);
  });
});

describe("Environment daemon settings", () => {
  it("follows every daemon-scope settings reply", async () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    expect(h.env.daemonSettings()).toBeNull();
    const doc = (on: boolean, scope: { type: "daemon" } | { type: "project"; project_id: string }) => ({
      type: "settings" as const,
      settings: { scope, values: {}, effective: { "power.keep_awake": on }, sources: {} },
    });
    const set = h.env.call({ type: "settings.set", scope: { type: "daemon" }, key: "power.keep_awake", value: false });
    h.reply("settings.set", doc(false, { type: "daemon" }));
    await set;
    expect(h.env.daemonSettings()?.["power.keep_awake"]).toBe(false);
    const get = h.env.call({ type: "settings.get", scope: { type: "project", project_id: "P" } });
    h.reply("settings.get", doc(true, { type: "project", project_id: "P" }));
    await get;
    expect(h.env.daemonSettings()?.["power.keep_awake"]).toBe(false);
  });
});

describe("Environment connection", () => {
  it("sends Hello on open, subscribes after Welcome and applies the snapshot", async () => {
    const h = new Harness();
    h.env.connect();
    expect(h.env.state()).toBe("connecting");
    const thread = h.env.subscribe(TID);
    h.open();
    expect(h.env.state()).toBe("handshaking");
    expect(h.out[0]).toMatchObject({ type: "hello", proto_min: 1, proto_max: 1, resume: [] });
    h.push(welcome);
    expect(h.env.state()).toBe("connected");
    expect(h.calls().map((c) => c.rpc)).toEqual([
      { type: "subscribe", thread_id: TID, from_seq: null },
      { type: "shell.subscribe" },
      { type: "forward.list" },
    ]);
    // Reads carry no op_id.
    expect(h.calls().every((c) => !("op_id" in c))).toBe(true);
    h.reply("subscribe", { type: "subscribed", thread_id: TID, replay: false });
    h.push({ type: "snapshot", snapshot: snap });
    await Promise.resolve();
    expect(thread.subscription()).toBe("live");
    expect(thread.item(IID)?.text()).toBe("abc");
  });

  it("pages older items in, one page at a time, until there are none", async () => {
    const h = new Harness();
    h.env.connect();
    const thread = h.env.subscribe(TID);
    h.open();
    h.push(welcome);
    h.reply("subscribe", { type: "subscribed", thread_id: TID, replay: false });
    h.push({ type: "snapshot", snapshot: { ...snap, items: [{ ...snap.items[0]!, ordinal: 7 }], has_more_before: true } });
    const page = h.env.loadOlder(TID, 2);
    void h.env.loadOlder(TID, 2); // already loading: no second call
    const calls = h.calls().filter((c) => c.rpc.type === "thread.history");
    expect(calls.map((c) => c.rpc)).toEqual([{ type: "thread.history", thread_id: TID, before_ordinal: 7, limit: 2 }]);
    const old = (n: number) => ({ ...snap.items[0]!, item_id: `01KBGR4F02E81840G2081040A${n}`, ordinal: n, status: "completed" as const });
    h.reply("thread.history", { type: "history", items: [old(5), old(6)], has_more_before: false });
    await page;
    expect(thread.order()).toEqual([old(5).item_id, old(6).item_id, IID]);
    expect(thread.hasMoreBefore()).toBe(false);
    await h.env.loadOlder(TID, 2);
    expect(h.calls().filter((c) => c.rpc.type === "thread.history")).toHaveLength(1);
  });

  it("drops a history page whose window a snapshot replaced in flight, then pages the new window", async () => {
    const h = new Harness();
    h.env.connect();
    const thread = h.env.subscribe(TID);
    h.open();
    h.push(welcome);
    h.reply("subscribe", { type: "subscribed", thread_id: TID, replay: false });
    const at = (n: number) => ({ ...snap.items[0]!, item_id: `01KBGR4F02E81840G208${String(n).padStart(6, "0")}`, ordinal: n, status: "completed" as const });
    h.push({ type: "snapshot", snapshot: { ...snap, items: [at(5000)], has_more_before: true } });
    const page = h.env.loadOlder(TID, 2);
    const history = () => h.calls().filter((c) => c.rpc.type === "thread.history");
    expect(history().map((c) => c.rpc)).toMatchObject([{ before_ordinal: 5000 }]);
    // A resync lands a new tail window while the page for the old one is in flight.
    h.push({ type: "snapshot", snapshot: { ...snap, items: [at(9500)], has_more_before: true } });
    h.push({ type: "ok", id: history()[0]!.id, result: { type: "history", items: [at(4998), at(4999)], has_more_before: false } });
    await Promise.resolve();
    await Promise.resolve();
    expect(thread.order()).toEqual([at(9500).item_id]);
    expect(thread.hasMoreBefore()).toBe(true);
    // The dropped page is re-requested from the new window's top.
    expect(history().map((c) => c.rpc)).toMatchObject([{ before_ordinal: 5000 }, { before_ordinal: 9500 }]);
    h.push({ type: "ok", id: history()[1]!.id, result: { type: "history", items: [at(9498), at(9499)], has_more_before: true } });
    await page;
    expect(thread.order()).toEqual([at(9498).item_id, at(9499).item_id, at(9500).item_id]);
    expect(thread.hasMoreBefore()).toBe(true);
  });

  it("resolves and rejects calls by id", async () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    const ok = h.env.call({ type: "project.list" });
    const bad = h.env.call({ type: "harness.list" });
    h.reply("project.list", { type: "projects", projects: [] });
    const failing = h.calls().find((c) => c.rpc.type === "harness.list")!;
    h.push({ type: "err", id: failing.id, error: { code: "forbidden", message: "no", trace_id: "T1" } });
    await expect(ok).resolves.toEqual({ type: "projects", projects: [] });
    await expect(bad).rejects.toBeInstanceOf(RpcFailure);
    expect(h.errors).toEqual(["no (trace T1)"]);
  });

  it("re-sends un-acked mutations with the same op_id after reconnect and fails reads", async () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    const send = h.env.call({ type: "turn.send", thread_id: TID, input: { text: "hi" } });
    const read = h.env.call({ type: "project.list" });
    const first = h.calls().find((c) => c.rpc.type === "turn.send")!;
    expect(first.op_id).toHaveLength(26);

    h.conn.status("closed", "network");
    await expect(read).rejects.toThrow(/The connection was lost before the machine answered/);
    expect(h.env.state()).toBe("reconnecting");
    expect(h.timers).toHaveLength(1);
    h.timers.shift()!.fn();
    expect(h.events).toHaveLength(2);
    h.open();
    h.push(welcome);
    const again = h.calls().find((c) => c.rpc.type === "turn.send")!;
    expect(again.op_id).toBe(first.op_id);
    h.push({ type: "ok", id: again.id, result: { type: "turn_accepted", item_id: IID, queued: false } });
    await expect(send).resolves.toMatchObject({ type: "turn_accepted" });
  });

  it("resumes subscribed threads from their cursor and drops provisional tails", () => {
    const h = new Harness();
    h.env.connect();
    const thread = h.env.subscribe(TID);
    h.open();
    h.push(welcome);
    h.reply("subscribe", { type: "subscribed", thread_id: TID, replay: false });
    h.push(
      { type: "snapshot", snapshot: snap },
      { type: "event", thread_id: TID, seq: 6, at_ms: 1, event: { type: "thread.renamed", title: "r" } },
      { type: "delta", thread_id: TID, item_id: IID, offset: 3, text: "def" },
    );
    expect(thread.item(IID)?.text()).toBe("abcdef");

    h.conn.status("closed", "sleep");
    h.timers.shift()!.fn();
    h.open();
    expect(h.out[0]).toMatchObject({ type: "hello", resume: [{ thread_id: TID, from_seq: 6 }] });
    h.push(welcome);
    expect(thread.item(IID)?.text()).toBe("abc");
    const fetch = h.calls().find((c) => c.rpc.type === "item.text");
    expect(fetch?.rpc).toEqual({ type: "item.text", thread_id: TID, item_id: IID, from: 3 });
    // No explicit subscribe: Hello's resume cursor restarted the stream.
    expect(h.calls().some((c) => c.rpc.type === "subscribe")).toBe(false);
  });

  it("resubscribes on RESYNC and on a seq gap", () => {
    const h = new Harness();
    h.env.connect();
    h.env.subscribe(TID);
    h.open();
    h.push(welcome);
    h.reply("subscribe", { type: "subscribed", thread_id: TID, replay: false });
    h.push({ type: "snapshot", snapshot: snap });
    h.push({ type: "resync", thread_id: TID, from_seq: 5 });
    const subs = () => h.calls().filter((c) => c.rpc.type === "subscribe").map((c) => c.rpc);
    expect(subs()).toEqual([
      { type: "subscribe", thread_id: TID, from_seq: null },
      { type: "subscribe", thread_id: TID, from_seq: 5 },
    ]);
    h.push({ type: "event", thread_id: TID, seq: 9, at_ms: 1, event: { type: "thread.renamed", title: "r" } });
    expect(subs()).toHaveLength(3);
  });

  it("backs off with growing delays and stops after a revoking GOAWAY", () => {
    const h = new Harness();
    h.env.connect();
    const delays: number[] = [];
    for (let i = 0; i < 4; i++) {
      h.conn.status("closed", "refused");
      const t = h.timers.shift()!;
      delays.push(t.ms);
      t.fn();
    }
    expect(delays).toEqual([250, 500, 1000, 2000]);
    h.open();
    h.push({ type: "goaway", reason: "revoked" });
    h.conn.status("closed", "bye");
    expect(h.timers).toHaveLength(0);
    expect(h.env.state()).toBe("offline");
    expect(h.env.lastError()).toBe("This machine removed this device's access. Pair it again to connect.");
  });

  it("applies the shell stream in gseq order", () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    const a = { ...snap.thread, thread_id: "A", updated_ms: 1 };
    const b = { ...snap.thread, thread_id: "B", updated_ms: 2 };
    h.push({ type: "shell", gseq: 3, change: { type: "snapshot", threads: [a, b], projects: [] } });
    expect(h.env.threadList().map((t) => t.thread_id)).toEqual(["B", "A"]);
    h.push({ type: "shell", gseq: 2, change: { type: "thread_removed", thread_id: "A" } }); // stale
    h.push({ type: "shell", gseq: 4, change: { type: "thread_upsert", thread: { ...a, updated_ms: 9 } } });
    expect(h.env.threadList().map((t) => t.thread_id)).toEqual(["A", "B"]);
  });

  it("hands shell changes to listeners, in order and without stale ones", () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    const seen: string[] = [];
    const off = h.env.onShellChange((c) => seen.push(c.type));
    h.push({ type: "shell", gseq: 1, change: { type: "account_removed", account_id: "X" } });
    h.push({ type: "shell", gseq: 1, change: { type: "account_removed", account_id: "X" } }); // stale
    h.push({ type: "shell", gseq: 2, change: { type: "usage", usage: { account_id: "X", windows: [], as_of_ms: 1 } } });
    off();
    h.push({ type: "shell", gseq: 3, change: { type: "account_removed", account_id: "Y" } });
    expect(seen).toEqual(["account_removed", "usage"]);
  });
});

describe("sortThreads", () => {
  it("puts pinned threads first and hides archived ones", () => {
    const base = snap.thread;
    const list = sortThreads([
      { ...base, thread_id: "old", updated_ms: 1 },
      { ...base, thread_id: "new", updated_ms: 5 },
      { ...base, thread_id: "pin", updated_ms: 0, pinned_ms: 3 },
      { ...base, thread_id: "arch", updated_ms: 9, archived_ms: 4 },
    ]);
    expect(list.map((t) => t.thread_id)).toEqual(["pin", "new", "old"]);
  });

  it("keeps a pinned thread's sub-threads pinned with it", () => {
    const base = snap.thread;
    const list = sortThreads([
      { ...base, thread_id: "loose", updated_ms: 9 },
      { ...base, thread_id: "pin", updated_ms: 0, pinned_ms: 3 },
      { ...base, thread_id: "kid", updated_ms: 5, parent_thread_id: "pin" },
      { ...base, thread_id: "grand", updated_ms: 6, parent_thread_id: "kid" },
    ]);
    expect(list.map((t) => t.thread_id)).toEqual(["grand", "kid", "pin", "loose"]);
    expect([...effectivePins(list).keys()].sort()).toEqual(["grand", "kid", "pin"]);
  });
});

describe("Environment summaries and uploads", () => {
  const summary = (status: ThreadSnapshot["thread"]["status"], updated = 1) => ({ ...snap.thread, status, updated_ms: updated });

  it("tells listeners about summary changes with the previous value and caches the list", () => {
    const saved: unknown[][] = [];
    const h = new Harness();
    const env = new Environment({
      id: "E2",
      label: "dev",
      clock: h.clock,
      onError: () => {},
      cache: { load: () => [summary("idle", 0)], save: (t) => saved.push(t) },
      connector: (events) => {
        h.events.push(events);
        const log: ClientMsg[] = [];
        h.sent.push(log);
        return { send: (m) => log.push(m), close: () => {} };
      },
    });
    expect(env.threadList().map((t) => t.status)).toEqual(["idle"]);
    const seen: [string | undefined, string][] = [];
    const stop = env.onSummary((prev, next) => seen.push([prev?.status, next.status]));
    env.connect();
    h.open();
    h.push(welcome);
    h.push({ type: "shell", gseq: 1, change: { type: "snapshot", threads: [summary("running")], projects: [] } });
    h.push({ type: "shell", gseq: 2, change: { type: "thread_upsert", thread: summary("idle", 2) } });
    h.push({ type: "shell", gseq: 2, change: { type: "thread_upsert", thread: summary("error", 3) } }); // stale gseq: ignored
    expect(seen).toEqual([
      ["idle", "running"],
      ["running", "idle"],
    ]);
    stop();
    h.push({ type: "shell", gseq: 3, change: { type: "thread_upsert", thread: summary("running", 4) } });
    expect(seen).toHaveLength(2);
    expect(saved).toEqual([]);
    h.timers.find((t) => t.ms === 500)!.fn();
    expect(saved).toHaveLength(1);
  });

  it("sends small uploads inline as blob.put", async () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    const p = h.env.upload(new TextEncoder().encode("hello"), "text/plain");
    const call = h.calls().find((c) => c.rpc.type === "blob.put")!;
    expect(call.rpc).toEqual({ type: "blob.put", mime: "text/plain", data_base64: "aGVsbG8=" });
    expect(call.op_id).toHaveLength(26);
    h.push({ type: "ok", id: call.id, result: { type: "blob", blob: { sha256: "x", size: 5 } } });
    await expect(p).resolves.toEqual({ sha256: "x", size: 5 });
  });
});


describe("desktop environment configs", async () => {
  const { loadDesktopConfigs, saveDesktopConfigs, newSshConfig, findSshConfig } = await import("./environments");
  it("persist ssh and local targets and drop malformed entries", () => {
    const store = new Map<string, string>();
    const storage = { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => void store.set(k, v) };
    const a = newSshConfig("devbox");
    saveDesktopConfigs([a, { id: "l", label: "This Mac", target: { kind: "local" } }], storage);
    expect(loadDesktopConfigs(storage).map((c) => c.label)).toEqual(["devbox", "This Mac"]);
    store.set("tandem.desktopEnvironments", JSON.stringify([{ id: "x", target: { kind: "ssh" } }, null, a]));
    expect(loadDesktopConfigs(storage)).toEqual([a]);
    store.set("tandem.desktopEnvironments", "{not json");
    expect(loadDesktopConfigs(storage)).toEqual([]);
  });
  it("keep one entry per machine and find an alias already added", () => {
    const store = new Map<string, string>();
    const storage = { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => void store.set(k, v) };
    const a = newSshConfig("box");
    const dup = newSshConfig("Box ");
    saveDesktopConfigs([a, dup, { id: "l1", label: "This Mac", target: { kind: "local" } }, { id: "l2", label: "Mac", target: { kind: "local" } }], storage);
    expect(loadDesktopConfigs(storage).map((c) => c.id)).toEqual([a.id, "l1"]);
    expect(findSshConfig("BOX", storage)?.id).toBe(a.id);
    expect(findSshConfig("devbox", storage)).toBeUndefined();
  });
});

describe("Environment thread retention and cached lists", () => {
  const ids = Array.from({ length: 12 }, (_, i) => `01KBGR4F01E40R2081040G2${String(100 + i)}`);
  const unsubs = (h: Harness) => h.calls().filter((c) => c.rpc.type === "unsubscribe").map((c) => (c.rpc as { thread_id: string }).thread_id);

  it("keeps recently viewed threads subscribed, and drops the oldest past the limit", () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    for (const id of ids.slice(0, Environment.KEEP_RECENT + 2)) {
      h.env.hold(id);
      h.env.release(id);
    }
    // Only the two oldest left; a revisit of a kept thread sends no new subscribe.
    expect(unsubs(h)).toEqual([ids[0], ids[1]]);
    const subs = () => h.calls().filter((c) => c.rpc.type === "subscribe").length;
    const before = subs();
    h.env.hold(ids[5]!);
    expect(subs()).toBe(before);
  });

  it("never drops a thread a view still holds, and prefetch subscribes ahead", () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    h.env.hold(ids[0]!);
    for (const id of ids.slice(1, Environment.KEEP_RECENT + 4)) h.env.prefetch(id);
    expect(unsubs(h)).not.toContain(ids[0]);
    expect(h.calls().some((c) => c.rpc.type === "subscribe" && (c.rpc as { thread_id: string }).thread_id === ids[3])).toBe(true);
  });

  it("serves a cached list at once, refetches when stale, after reconnects and after account changes", async () => {
    const h = new Harness();
    h.env.connect();
    h.open();
    h.push(welcome);
    let fetches = 0;
    const read = () => h.env.cached("account.list", async () => ++fetches, 1000);
    expect(read()).toBeUndefined();
    await Promise.resolve();
    await Promise.resolve();
    expect(read()).toBe(1);
    expect(fetches).toBe(1);
    h.now += 2000;
    expect(read()).toBe(1); // stale value now, fresh one on the way
    await Promise.resolve();
    await Promise.resolve();
    expect(read()).toBe(2);
    void h.env.call({ type: "account.remove", account_id: "01KBGR4F01E40R2081040G2081" }).catch(() => {});
    h.reply("account.remove", { type: "done" } as never);
    for (let i = 0; i < 4; i++) await Promise.resolve();
    read();
    expect(fetches).toBe(3);
  });
});

/** An on-device cache in memory; `load` waits for `release` when `held`. */
class MemoryTranscripts implements TranscriptCache {
  readonly saved = new Map<string, ThreadSnapshot>();
  release: () => void = () => {};
  gate: Promise<void> = Promise.resolve();
  hold() {
    this.gate = new Promise((r) => (this.release = r));
  }
  async load(id: string) {
    await this.gate;
    return this.saved.get(id) ?? null;
  }
  async save(snaps: ThreadSnapshot[]) {
    for (const s of snaps) this.saved.set(s.thread.thread_id, s);
  }
  async remove(id: string) {
    this.saved.delete(id);
  }
  async retain(keep: ReadonlySet<string>) {
    for (const id of [...this.saved.keys()]) if (!keep.has(id)) this.saved.delete(id);
  }
  async clear() {
    this.saved.clear();
  }
}

const settle = () => new Promise((r) => setTimeout(r, 0));
const done: ThreadSnapshot = { ...snap, items: [{ ...snap.items[0]!, status: "completed" }] };
const subscribes = (h: Harness) => h.calls().flatMap((c) => (c.rpc.type === "subscribe" ? [[c.rpc.thread_id, c.rpc.from_seq]] : []));

describe("Environment on-device conversations", () => {
  it("draws a saved conversation before connecting, and resumes it in the Hello", async () => {
    const cache = new MemoryTranscripts();
    cache.saved.set(TID, done);
    const h = new Harness(cache);
    const t = h.env.hold(TID);
    await settle();
    expect(t.item(IID)!.text()).toBe("abc");
    h.env.connect();
    h.open();
    expect(h.out[0]).toMatchObject({ type: "hello", resume: [{ thread_id: TID, from_seq: 5 }] });
    h.push(welcome);
    expect(subscribes(h)).toEqual([]);
  });

  it("subscribes from the copy when it is read only after the Welcome", async () => {
    const cache = new MemoryTranscripts();
    cache.saved.set(TID, done);
    cache.hold();
    const h = new Harness(cache);
    h.env.hold(TID);
    h.env.connect();
    h.open();
    h.push(welcome);
    expect(h.out[0]).toMatchObject({ resume: [] });
    expect(subscribes(h)).toEqual([]);
    cache.release();
    await settle();
    expect(subscribes(h)).toEqual([[TID, 5]]);
  });

  it("subscribes from a copy read between the Hello and the Welcome", async () => {
    const cache = new MemoryTranscripts();
    cache.saved.set(TID, done);
    cache.hold();
    const h = new Harness(cache);
    h.env.hold(TID);
    h.env.connect();
    h.open();
    cache.release();
    await settle();
    h.push(welcome);
    expect(subscribes(h)).toEqual([[TID, 5]]);
  });

  it("asks for everything when nothing is saved", async () => {
    const h = new Harness(new MemoryTranscripts());
    h.env.connect();
    h.open();
    h.push(welcome);
    h.env.hold(TID);
    await settle();
    expect(subscribes(h)).toEqual([[TID, null]]);
  });

  it("saves what changed, and forgets deleted and unlisted threads", async () => {
    const cache = new MemoryTranscripts();
    cache.saved.set("GONE", done);
    const h = new Harness(cache);
    h.env.connect();
    h.open();
    h.push(welcome);
    h.env.hold(TID);
    await settle();
    h.push({ type: "snapshot", snapshot: done }, { type: "event", thread_id: TID, seq: 6, at_ms: 1, event: { type: "thread.renamed", title: "later" } });
    h.env.flushTranscripts();
    expect(cache.saved.get(TID)).toMatchObject({ head_seq: 6, thread: { title: "later" } });
    h.push({ type: "shell", gseq: 1, change: { type: "snapshot", threads: [snap.thread], projects: [] } });
    expect([...cache.saved.keys()]).toEqual([TID]);
    h.push({ type: "shell", gseq: 2, change: { type: "thread_removed", thread_id: TID } });
    expect(cache.saved.size).toBe(0);
  });

  it("clears them when this device's access is revoked", async () => {
    const cache = new MemoryTranscripts();
    cache.saved.set(TID, done);
    const h = new Harness(cache);
    h.env.connect();
    h.open();
    h.push({ type: "goaway", reason: "revoked" });
    expect(cache.saved.size).toBe(0);
  });

  it("loads the most recent threads ahead of time, once", async () => {
    const h = new Harness(new MemoryTranscripts());
    h.env.connect();
    h.open();
    h.push(welcome);
    const threads = Array.from({ length: 9 }, (_, i) => ({ ...snap.thread, thread_id: `T${i}`, updated_ms: i }));
    h.push({ type: "shell", gseq: 1, change: { type: "snapshot", threads, projects: [] } });
    for (const t of h.timers.splice(0)) t.fn();
    await settle();
    expect(subscribes(h).map(([id]) => id)).toEqual(["T4", "T5", "T6", "T7", "T8"]);
  });
});
