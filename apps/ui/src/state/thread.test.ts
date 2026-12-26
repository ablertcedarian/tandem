import { createEffect, createRoot } from "solid-js";
import { describe, expect, it } from "vitest";
import type { EventEnvelope, ItemSnapshot, ServerMsg, ThreadSnapshot, ThreadSummary } from "../gen/proto";
import { ThreadModel } from "./thread";

const TID = "01KBGR4F01E40R2081040G2081";
const IID = "01KBGR4F02E81840G2081040G2";
const IID2 = "01KBGR4F03EC1R60R30C1G60R3";
const RUN = "01KBGR4F04EG2881040G208104";

const summary: ThreadSummary = {
  thread_id: TID,
  title: "t",
  status: "idle",
  selection: { harness: { kind: "claude" }, mode: "approval-required" },
  head_seq: 10,
  created_ms: 0,
  updated_ms: 0,
};

function item(id: string, text: string, ordinal: number, status: ItemSnapshot["status"] = "in_progress"): ItemSnapshot {
  return { item_id: id, ordinal, kind: "assistant_message", status, meta: {}, text, text_len: new TextEncoder().encode(text).length };
}

function snapshot(items: ItemSnapshot[], head = 10): ThreadSnapshot {
  return { thread: summary, head_seq: head, items, open_requests: [], queue: [], has_more_before: false };
}

function ev(seq: number, event: EventEnvelope["event"]): EventEnvelope {
  return { thread_id: TID, seq, at_ms: 1000 + seq, event };
}

function delta(offset: number, text: string, item_id = IID): Extract<ServerMsg, { type: "delta" }> {
  return { type: "delta", thread_id: TID, item_id, offset, text };
}

describe("ThreadModel seq stream", () => {
  it("applies a snapshot, then events in order, ignoring replayed duplicates", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([item(IID, "hi", 0, "completed")]));
    expect(t.headSeq).toBe(10);
    expect(t.order()).toEqual([IID]);
    expect(t.applyEvent(ev(9, { type: "thread.renamed", title: "old" }))).toEqual([]);
    expect(t.summary()?.title).toBe("t");
    t.applyEvent(ev(11, { type: "thread.renamed", title: "new" }));
    expect(t.summary()?.title).toBe("new");
    expect(t.headSeq).toBe(11);
  });

  it("bumps gitEpoch when a checkpoint is captured or files are reverted", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([]));
    expect(t.gitEpoch()).toBe(0);
    t.applyEvent(ev(11, { type: "checkpoint.captured", checkpoint: { ordinal: 1, run_id: RUN, ref_name: "refs/tandem/checkpoints/t/1", state: "captured", files_changed: 1, captured_ms: 0 } }));
    expect(t.gitEpoch()).toBe(1);
    t.applyEvent(ev(12, { type: "git.reverted", to_ordinal: 0 }));
    expect(t.gitEpoch()).toBe(2);
    t.applyEvent(ev(13, { type: "thread.renamed", title: "x" }));
    expect(t.gitEpoch()).toBe(2);
  });

  it("drops a rewound message and everything after it, and links prompts to their runs", () => {
    const IID3 = "01KBGR4F05EG2881040G208105";
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([item(IID, "first", 0, "completed")]));
    t.applyEvent(ev(11, { type: "message.user", item_id: IID2, input: { text: "again" } }));
    t.applyEvent(ev(12, { type: "run.started", run_id: RUN, item_id: IID2, initiator: { principal: "p", kind: "human" }, effective_mode: "auto" }));
    expect(t.item(IID2)?.runId).toBe(RUN);
    t.applyEvent(ev(13, { type: "item.started", item_id: IID3, run_id: RUN, ordinal: 2, kind: "assistant_message", meta: {} }));
    t.applyEvent(ev(14, { type: "item.completed", item_id: IID3, status: "completed", text_len: 0 }));
    t.applyEvent(ev(15, { type: "run.completed", run_id: RUN, outcome: { type: "failed", message: "x" } }));
    expect(t.order()).toEqual([IID, IID2, IID3]);
    const epoch = t.gitEpoch();
    t.applyEvent(ev(16, { type: "thread.rewound", item_id: IID2, ordinal: 1 }));
    expect(t.order()).toEqual([IID]);
    expect(t.item(IID3)).toBeUndefined();
    expect(t.lastOutcome()).toBeNull();
    expect(t.gitEpoch()).toBe(epoch + 1);
    // An item the window does not hold is found by ordinal.
    t.applyEvent(ev(17, { type: "thread.rewound", item_id: IID3, ordinal: 0 }));
    expect(t.order()).toEqual([]);
  });

  it("asks to resubscribe from its cursor when a seq is skipped", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([]));
    expect(t.applyEvent(ev(13, { type: "thread.renamed", title: "x" }))).toEqual([{ type: "resubscribe", from_seq: 10 }]);
    expect(t.headSeq).toBe(10);
    expect(t.subscription()).toBe("resyncing");
  });

  it("builds items from run and item events", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([]));
    t.applyEvent(ev(11, { type: "message.user", item_id: IID2, input: { text: "do it" } }));
    t.applyEvent(ev(12, { type: "run.started", run_id: RUN, initiator: { principal: "p", kind: "human" }, effective_mode: "auto" }));
    t.applyEvent(ev(13, { type: "item.started", item_id: IID, run_id: RUN, ordinal: 1, kind: "assistant_message", meta: {} }));
    t.applyDelta(delta(0, "Hello"));
    t.applyEvent(ev(14, { type: "item.completed", item_id: IID, status: "completed", text_len: 5 }));
    t.applyEvent(ev(15, { type: "run.completed", run_id: RUN, outcome: { type: "completed" } }));
    expect(t.order()).toEqual([IID2, IID]);
    expect(t.item(IID2)?.text()).toBe("do it");
    expect(t.item(IID)?.text()).toBe("Hello");
    expect(t.item(IID)?.status()).toBe("completed");
    expect(t.item(IID)?.provisional()).toBe(false);
    expect(t.activeRun()).toBeNull();
    expect(t.summary()?.status).toBe("idle");
    expect(t.lastOutcome()).toEqual({ type: "completed" });
  });

  it("remembers a usage-limited run until the next one starts", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([]));
    t.applyEvent(ev(11, { type: "run.started", run_id: RUN, initiator: { principal: "p", kind: "human" }, effective_mode: "auto" }));
    const limited = { type: "usage_limit" as const, account_id: "A", reset_ms: 99 };
    t.applyEvent(ev(12, { type: "run.completed", run_id: RUN, outcome: limited }));
    expect(t.lastOutcome()).toEqual(limited);
    t.applyEvent(ev(13, { type: "run.started", run_id: RUN, initiator: { principal: "p", kind: "human" }, effective_mode: "auto" }));
    expect(t.lastOutcome()).toBeNull();
  });

  it("tracks open requests", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([]));
    const request = { request_id: "r1", kind: "command" as const, title: "run ls", opened_ms: 1 };
    t.applyEvent(ev(11, { type: "request.opened", request }));
    expect(t.requests()).toEqual([request]);
    t.applyEvent(ev(12, { type: "request.resolved", request_id: "r1", resolution: { type: "withdrawn" } }));
    expect(t.requests()).toEqual([]);
  });
});

describe("ThreadModel delta reconciliation", () => {
  it("appends at the local byte length and drops overlap", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([item(IID, "héllo", 0)]));
    const it0 = t.item(IID)!;
    expect(it0.bytes).toBe(6);
    t.applyDelta(delta(6, " wörld"));
    expect(it0.text()).toBe("héllo wörld");
    t.applyDelta(delta(6, " wörld")); // duplicate
    t.applyDelta(delta(10, "rld!")); // overlaps "rld", extends by "!"
    expect(it0.text()).toBe("héllo wörld!");
    expect(it0.provisional()).toBe(true);
  });

  it("fetches a gap once, stashes later deltas and replays them after the fetch", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([item(IID, "abc", 0)]));
    expect(t.applyDelta(delta(5, "fg"))).toEqual([{ type: "fetch_text", item_id: IID, from: 3 }]);
    expect(t.applyDelta(delta(7, "hi"))).toEqual([]); // fetch already in flight
    expect(t.item(IID)!.text()).toBe("abc");
    t.applyItemText({ type: "item_text", item_id: IID, from: 3, text: "de", text_len: 5, complete: false });
    expect(t.item(IID)!.text()).toBe("abcdefghi");
    // "de" is confirmed by the daemon, "fghi" came from live deltas.
    expect(t.item(IID)!.committed).toBe(5);
    expect(t.item(IID)!.provisional()).toBe(true);
  });

  it("holds deltas that race ahead of item.started", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([]));
    t.applyDelta(delta(0, "early "));
    t.applyDelta(delta(6, "bird"));
    expect(t.order()).toEqual([]);
    t.applyEvent(ev(11, { type: "item.started", item_id: IID, ordinal: 0, kind: "assistant_message", meta: {} }));
    expect(t.item(IID)!.text()).toBe("early bird");
  });

  it("repairs a short body at completion and trims an overshoot", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([item(IID, "abc", 0), item(IID2, "abcdef", 1)]));
    expect(t.applyEvent(ev(11, { type: "item.completed", item_id: IID, status: "completed", text_len: 6 }))).toEqual([
      { type: "fetch_text", item_id: IID, from: 3 },
    ]);
    t.applyEvent(ev(12, { type: "item.completed", item_id: IID2, status: "completed", text_len: 4 }));
    expect(t.item(IID2)!.text()).toBe("abcd");
  });

  it("fetches the rest of a large body that a snapshot sent as a prefix", () => {
    const t = new ThreadModel(TID);
    const big = { ...item(IID, "prefix", 0, "completed"), text_len: 100 };
    expect(t.applySnapshot(snapshot([big]))).toEqual([{ type: "fetch_text", item_id: IID, from: 6 }]);
  });

  it("leaves finished tool output out until its row is drawn, then fetches it once", () => {
    const t = new ThreadModel(TID);
    const cmd = { ...item(IID, "", 0, "completed"), kind: "command" as const, text_len: 5000 };
    const running = { ...item(IID2, "", 1, "in_progress"), kind: "command" as const, text_len: 40 };
    expect(t.applySnapshot(snapshot([cmd, running]))).toEqual([{ type: "fetch_text", item_id: IID2, from: 0 }]);
    expect(t.loadDeferred(IID)).toEqual([{ type: "fetch_text", item_id: IID, from: 0 }]);
    expect(t.loadDeferred(IID)).toEqual([]);
  });

  it("drops provisional tails on resync and resumes from the cursor", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([item(IID, "committed", 0), item(IID2, "done", 1, "completed")]));
    t.applyDelta(delta(9, " tail"));
    expect(t.item(IID)!.text()).toBe("committed tail");
    const effects = t.resync(12);
    expect(t.item(IID)!.text()).toBe("committed");
    expect(t.item(IID2)!.text()).toBe("done");
    expect(effects).toEqual([
      { type: "fetch_text", item_id: IID, from: 9 },
      { type: "resubscribe", from_seq: 10 },
    ]);
  });

  it("re-asks when a fetch reply starts past the (truncated) local text", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([item(IID, "ab", 0)]));
    t.item(IID)!.fetching = true;
    expect(t.applyItemText({ type: "item_text", item_id: IID, from: 5, text: "x", text_len: 6, complete: false })).toEqual([
      { type: "fetch_text", item_id: IID, from: 2 },
    ]);
  });
});

describe("fine-grained signals", () => {
  it("a streamed token re-runs only that item's text observers", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([item(IID, "a", 0), item(IID2, "b", 1)]));
    const runs = { order: 0, a: 0, b: 0, status: 0 };
    const dispose = createRoot((d) => {
      createEffect(() => (t.order(), runs.order++));
      createEffect(() => (t.item(IID)!.text(), runs.a++));
      createEffect(() => (t.item(IID2)!.text(), runs.b++));
      createEffect(() => (t.item(IID)!.status(), runs.status++));
      return d;
    });
    t.applyDelta(delta(1, "1"));
    t.applyDelta(delta(2, "2"));
    expect(runs).toEqual({ order: 1, a: 3, b: 1, status: 1 });
    dispose();
  });
});

describe("ThreadModel on-device copy", () => {
  it("round-trips the thread and resumes from the same seq", () => {
    const a = new ThreadModel(TID);
    const out = { ...item(IID2, "", 1, "completed"), kind: "command" as const, text_len: 9_000 };
    a.applySnapshot({ ...snapshot([item(IID, "hi", 0, "completed"), out]), open_requests: [], active_run: RUN });
    const b = new ThreadModel(TID);
    const effects = b.applySnapshot(JSON.parse(JSON.stringify(a.toSnapshot())) as ThreadSnapshot);
    expect(effects).toEqual([]);
    expect(b.order()).toEqual([IID, IID2]);
    expect(b.item(IID)!.text()).toBe("hi");
    expect(b.item(IID2)!.deferred).toBe(true);
    expect([b.headSeq, b.hasCursor, b.activeRun()]).toEqual([10, true, RUN]);
    b.applyEvent(ev(11, { type: "thread.renamed", title: "new" }));
    expect(b.summary()!.title).toBe("new");
  });

  it("leaves out unconfirmed text, and long tool output until it is drawn", () => {
    const t = new ThreadModel(TID);
    const cmd = { ...item(IID2, "x".repeat(5_000), 1, "completed"), kind: "command" as const };
    t.applySnapshot(snapshot([item(IID, "abc", 0), cmd]));
    t.applyDelta(delta(3, "def"));
    const [live, tool] = t.toSnapshot()!.items;
    expect([live!.text, live!.text_len]).toEqual(["abc", 3]);
    expect([tool!.text, tool!.text_len]).toEqual(["", 5_000]);
  });

  it("asks again for the rest of a message that was still being fetched", () => {
    const t = new ThreadModel(TID);
    t.applySnapshot(snapshot([{ ...item(IID, "abc", 0, "completed"), text_len: 8 }]));
    const again = new ThreadModel(TID);
    expect(again.applySnapshot(t.toSnapshot()!)).toEqual([{ type: "fetch_text", item_id: IID, from: 3 }]);
  });

  it("has nothing to save before the first snapshot, and keeps only the newest items", () => {
    const t = new ThreadModel(TID, summary);
    expect(t.toSnapshot()).toBeNull();
    t.applySnapshot(snapshot(Array.from({ length: 200 }, (_, i) => item(`I${i}`, "m", i, "completed"))));
    const s = t.toSnapshot()!;
    expect(s.items.length).toBe(80);
    expect([s.items[79]!.item_id, s.has_more_before]).toEqual(["I199", true]);
  });
});
