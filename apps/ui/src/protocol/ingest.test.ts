import { describe, expect, it, vi } from "vitest";
import type { ServerMsg } from "../gen/proto";
import { encodePayload } from "./codec";
import { coalesceDeltas, decodeBatch } from "./ingest";
import { FrameScheduler, nextFrame } from "./scheduler";

const d = (thread_id: string, item_id: string, offset: number, text: string): ServerMsg => ({
  type: "delta",
  thread_id,
  item_id,
  offset,
  text,
});

const tagged = (msg: unknown) => {
  const body = new TextEncoder().encode(JSON.stringify(msg));
  return new Uint8Array([0, ...body]);
};

describe("coalesceDeltas", () => {
  it("merges contiguous deltas per item, counting UTF-8 bytes", () => {
    const out = coalesceDeltas([d("t", "a", 0, "hé"), d("t", "b", 0, "x"), d("t", "a", 3, "llo"), d("t", "a", 6, "!")]);
    expect(out).toEqual([d("t", "a", 0, "héllo!"), d("t", "b", 0, "x")]);
  });

  it("does not merge across a gap or across an event for the same thread", () => {
    const event: ServerMsg = {
      type: "event",
      thread_id: "t",
      seq: 1,
      at_ms: 0,
      event: { type: "item.completed", item_id: "a", status: "completed", text_len: 2 },
    };
    expect(coalesceDeltas([d("t", "a", 0, "a"), d("t", "a", 5, "b")])).toHaveLength(2);
    expect(coalesceDeltas([d("t", "a", 0, "a"), event, d("t", "a", 1, "b")])).toHaveLength(3);
    // An event for another thread does not break the merge.
    expect(coalesceDeltas([d("t", "a", 0, "a"), { ...event, thread_id: "u" }, d("t", "a", 1, "b")])).toEqual([
      d("t", "a", 0, "ab"),
      { ...event, thread_id: "u" },
    ]);
  });
});

describe("decodeBatch", () => {
  it("decodes tagged JSON and reports bad payloads without dropping the rest", () => {
    const ok = tagged({ type: "resync", thread_id: "t", from_seq: 3 });
    const { msgs, errors } = decodeBatch([ok, new Uint8Array([1, 0x80]), new Uint8Array([0, 0x7b]), new Uint8Array(), tagged([1])]);
    expect(msgs).toEqual([{ type: "resync", thread_id: "t", from_seq: 3 }]);
    expect(errors).toHaveLength(4);
    expect(errors[0]).toMatch(/msgpack/);
  });

  it("round-trips the client encoder's framing", () => {
    const p = encodePayload({ type: "call", id: 1, rpc: { type: "shell.subscribe" } });
    expect(p[0]).toBe(0);
    expect(JSON.parse(new TextDecoder().decode(p.subarray(1)))).toEqual({ type: "call", id: 1, rpc: { type: "shell.subscribe" } });
  });
});

describe("nextFrame", () => {
  it("runs once on the frame, or on a timer when the page gets no frames", async () => {
    const frames: (() => void)[] = [];
    vi.stubGlobal("requestAnimationFrame", (cb: () => void) => frames.push(cb));
    vi.stubGlobal("cancelAnimationFrame", () => {});
    try {
      let runs = 0;
      nextFrame(() => runs++);
      frames[0]!();
      await new Promise((r) => setTimeout(r, 80));
      expect(runs).toBe(1);
      nextFrame(() => runs++); // hidden: no frame ever comes
      await new Promise((r) => setTimeout(r, 80));
      expect(runs).toBe(2);
      frames[1]!();
      expect(runs).toBe(2);
    } finally {
      vi.unstubAllGlobals();
    }
  });
});

describe("FrameScheduler", () => {
  it("applies everything queued between two frames in one run", () => {
    const frames: (() => void)[] = [];
    const runs: number[][] = [];
    const s = new FrameScheduler<number>((items) => runs.push(items), (cb) => frames.push(cb));
    s.push(1);
    s.push(2);
    s.push(3);
    expect(frames).toHaveLength(1);
    expect(runs).toEqual([]);
    frames.shift()!();
    expect(runs).toEqual([[1, 2, 3]]);
    s.push(4);
    expect(frames).toHaveLength(1);
    s.flush();
    expect(runs).toEqual([[1, 2, 3], [4]]);
    frames.shift()!(); // the stale frame callback finds nothing to do
    expect(runs).toHaveLength(2);
  });
});
