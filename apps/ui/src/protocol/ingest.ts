import type { ServerMsg } from "../gen/proto";
import { utf8Length } from "../lib/utf8";
import { decodePayload } from "./codec";

type Delta = Extract<ServerMsg, { type: "delta" }>;

export interface DecodedBatch {
  msgs: ServerMsg[];
  /** Payloads that failed to decode, reported instead of thrown so one bad frame cannot stall a batch. */
  errors: string[];
}

/** Decodes a batch of L3 payloads and merges contiguous deltas (see `coalesceDeltas`). */
export function decodeBatch(payloads: readonly Uint8Array[]): DecodedBatch {
  const msgs: ServerMsg[] = [];
  const errors: string[] = [];
  for (const p of payloads) {
    try {
      msgs.push(decodePayload(p));
    } catch (e) {
      errors.push((e as Error).message);
    }
  }
  return { msgs: coalesceDeltas(msgs), errors };
}

/**
 * Merges each delta into the previous delta for the same item when it continues it byte for byte
 * and no other message for that thread came between them, so a burst of tokens costs one signal
 * write per item per frame. Order relative to durable events is preserved: an event for a thread
 * closes all of that thread's open merges.
 */
export function coalesceDeltas(msgs: readonly ServerMsg[]): ServerMsg[] {
  const out: ServerMsg[] = [];
  // thread_id -> item_id -> index in `out` of the delta still open for merging
  const open = new Map<string, Map<string, { index: number; end: number }>>();
  for (const m of msgs) {
    if (m.type !== "delta") {
      const tid = (m as { thread_id?: unknown }).thread_id;
      if (typeof tid === "string") open.delete(tid);
      else if (m.type === "snapshot") open.delete(m.snapshot.thread.thread_id);
      out.push(m);
      continue;
    }
    let items = open.get(m.thread_id);
    if (!items) open.set(m.thread_id, (items = new Map()));
    const prev = items.get(m.item_id);
    if (prev && prev.end === m.offset) {
      const merged = out[prev.index] as Delta;
      out[prev.index] = { ...merged, text: merged.text + m.text };
      prev.end += utf8Length(m.text);
      continue;
    }
    items.set(m.item_id, { index: out.length, end: m.offset + utf8Length(m.text) });
    out.push(m);
  }
  return out;
}
