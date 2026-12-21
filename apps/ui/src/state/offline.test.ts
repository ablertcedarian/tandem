import { describe, expect, it } from "vitest";
import type { ClientMsg, ServerMsg, Welcome } from "../gen/proto";
import type { LinkEvents } from "../protocol/client";
import { type EnvClock, Environment } from "./environment";
import { DEDUP_SAFE_MS, describeOp, MAX_ENTRY_BYTES, OfflineQueue, type OutboxStorage } from "./offline";

const TID = "01KBGR4F01E40R2081040G2081";
const welcome: ServerMsg = {
  type: "welcome",
  proto: 1,
  daemon_version: "0.1.0",
  daemon_id: "D",
  caps: [],
  principal: { id: "P", kind: "owner", name: "me" },
  roles: [{ role: "owner" }],
} satisfies { type: "welcome" } & Welcome;

class MemStorage implements OutboxStorage {
  m = new Map<string, string>();
  getItem(k: string) {
    return this.m.get(k) ?? null;
  }
  setItem(k: string, v: string) {
    this.m.set(k, v);
  }
  removeItem(k: string) {
    this.m.delete(k);
  }
}

/** One Environment on a scripted link, with the outbox on shared storage ("the phone's disk"). */
function boot(storage: MemStorage, now: { t: number }) {
  const sent: ClientMsg[][] = [];
  const events: LinkEvents[] = [];
  const clock: EnvClock = { now: () => now.t, setTimeout: () => 0, clearTimeout: () => {}, random: () => 0.5 };
  const outbox = new OfflineQueue("E", { storage, now: () => now.t });
  const env = new Environment({
    id: "E",
    label: "phone",
    clock,
    outbox,
    onError: () => {},
    connector: (ev) => {
      const log: ClientMsg[] = [];
      sent.push(log);
      events.push(ev);
      return { send: (m) => log.push(m), close: () => {} };
    },
  });
  const calls = (i: number) => (sent[i] ?? []).filter((m): m is Extract<ClientMsg, { type: "call" }> => m.type === "call");
  const open = () => {
    env.connect();
    const ev = events[events.length - 1]!;
    ev.status("open");
    env.receive([welcome]);
    return ev;
  };
  return { env, outbox, sent, events, calls, open };
}

const prompt = { type: "turn.send" as const, thread_id: TID, input: { text: "fix the build" } };
const approve = { type: "request.answer" as const, thread_id: TID, request_id: "R", answer: { type: "approval" as const, decision: "accept" as const } };

describe("offline queue", () => {
  it("keeps a mutation made offline across an app restart and sends it once after Welcome", () => {
    const disk = new MemStorage();
    const now = { t: 1_000 };
    const a = boot(disk, now);
    void a.env.call(prompt).catch(() => {});
    expect(a.outbox.pending()).toHaveLength(1);
    expect(a.sent).toHaveLength(0); // never connected

    // The app is killed and relaunched: a new Environment on the same storage.
    const b = boot(disk, now);
    expect(b.outbox.pending().map((e) => e.rpc.type)).toEqual(["turn.send"]);
    b.open();
    const out = b.calls(0).filter((c) => c.rpc.type === "turn.send");
    expect(out).toHaveLength(1);
    expect(out[0]!.op_id).toBe(a.outbox.entries()[0]!.opId);
    b.env.receive([{ type: "ok", id: out[0]!.id, result: { type: "ack", seq: 3 } }]);
    expect(b.outbox.entries()).toEqual([]);
    expect(disk.m.size).toBe(0);
  });

  it("re-sends with the same op_id after a reconnect, in the order the user acted", () => {
    const disk = new MemStorage();
    const s = boot(disk, { t: 5 });
    const first = s.open();
    void s.env.call(prompt).catch(() => {});
    void s.env.call(approve).catch(() => {});
    const before = s.calls(0).filter((c) => c.op_id);
    first.status("closed", "network");
    s.open();
    const after = s.calls(1).filter((c) => c.op_id);
    expect(after.map((c) => c.op_id)).toEqual(before.map((c) => c.op_id));
    expect(after.map((c) => c.rpc.type)).toEqual(["turn.send", "request.answer"]);
  });

  it("marks an approval answered offline stale when someone answered first", () => {
    const s = boot(new MemStorage(), { t: 5 });
    void s.env.call(approve).catch(() => {});
    s.open();
    const c = s.calls(0).find((m) => m.rpc.type === "request.answer")!;
    s.env.receive([{ type: "err", id: c.id, error: { code: "already_resolved", message: "already answered by alice" } }]);
    expect(s.outbox.problems()).toMatchObject([{ status: "stale", error: "already answered by alice" }]);
  });

  it("does not re-send a sent entry the daemon may have forgotten (24 h dedup window)", () => {
    const disk = new MemStorage();
    const now = { t: 0 };
    const a = boot(disk, now);
    a.open();
    void a.env.call(prompt).catch(() => {});
    expect(a.outbox.entries()[0]!.firstSentMs).toBe(0);
    now.t = DEDUP_SAFE_MS + 1;
    const b = boot(disk, now);
    b.open();
    expect(b.calls(0).filter((c) => c.rpc.type === "turn.send")).toHaveLength(0);
    expect(b.outbox.problems()).toMatchObject([{ status: "expired" }]);
  });

  it("discarding an unsent entry drops it before it goes out", () => {
    const s = boot(new MemStorage(), { t: 1 });
    void s.env.call(prompt).catch(() => {});
    const op = s.outbox.entries()[0]!.opId;
    expect(s.env.cancelQueued(op)).toBe(true);
    s.outbox.dismiss(op);
    s.open();
    expect(s.calls(0).filter((c) => c.rpc.type === "turn.send")).toHaveLength(0);
  });

  it("keeps oversized entries in memory only", () => {
    const disk = new MemStorage();
    const q = new OfflineQueue("E", { storage: disk });
    q.added("A", { type: "turn.send", thread_id: TID, input: { text: "x".repeat(MAX_ENTRY_BYTES + 10) } });
    expect(q.pending()).toHaveLength(1);
    expect(disk.m.size).toBe(0);
  });

  it("reads are not queued", () => {
    const s = boot(new MemStorage(), { t: 1 });
    void s.env.call({ type: "thread.list" }).catch(() => {});
    expect(s.outbox.entries()).toEqual([]);
  });

  it("labels entries for the pending list", () => {
    expect(describeOp(prompt)).toBe("Prompt: fix the build");
    expect(describeOp(approve)).toBe("Answer: approval");
  });

  it("never persists secret-class or non-thread mutations, and wipes ones an older build stored", () => {
    const storage = new MemStorage();
    const q = new OfflineQueue("E", { storage, now: () => 1 });
    q.added("op-secret", { type: "mcp.secret_set", name: "gh", key: "TOKEN", value: "hunter2" } as never);
    q.added("op-sign", { type: "account.sign_in_complete", account_id: "A", flow_id: "F", input: "sk-xyz" } as never);
    q.added("op-push", { type: "push.register", platform: "apns", token: "t", environment: "production", app_id: "x" } as never);
    expect(q.entries()).toEqual([]);
    expect(storage.m.size).toBe(0);
    q.added("op-prompt", prompt);
    expect(JSON.parse(storage.m.get("tandem.outbox.E")!)).toHaveLength(1);

    storage.setItem(
      "tandem.outbox.F",
      JSON.stringify([
        { opId: "old", rpc: { type: "mcp.secret_set", name: "gh", key: "K", value: "v" }, at: 1, status: "failed" },
        { opId: "ok", rpc: prompt, at: 2, status: "pending" },
      ]),
    );
    const f = new OfflineQueue("F", { storage, now: () => 3 });
    expect(f.entries().map((e) => e.opId)).toEqual(["ok"]);
    expect(storage.getItem("tandem.outbox.F")).not.toContain("secret_set");
  });
});
