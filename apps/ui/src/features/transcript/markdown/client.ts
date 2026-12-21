import { Lru } from "../../../lib/lru";
import type { MdReply, MdRequest } from "./protocol";
import type { RenderedBlock } from "./render";

/** Receives rendered blocks and the source text they were rendered from. */
type Listener = (blocks: RenderedBlock[], text: string) => void;

interface Slot {
  /** Text waiting to be sent; replaced by newer text (latest wins). */
  pending: { text: string; final: boolean } | null;
  inFlight: { id: number; text: string; final: boolean } | null;
  /** When the last non-final text was dispatched (streaming re-renders are rate limited). */
  lastStreamMs: number;
  listener: Listener;
  /** Block objects by key, reused so `<For>` keeps finished blocks' DOM. */
  interned: Map<string, RenderedBlock>;
}

/**
 * How often a streaming (not yet final) text is re-rendered. Streamed text shows at once as a
 * raw tail (`Markdown`), so formatting can trail it: each re-render replaces and repaints the
 * whole tail block, which at one per frame was most of the frame work of a long paragraph.
 */
export const STREAM_RENDER_INTERVAL_MS = 100;

export interface SchedulerOptions {
  /** Minimum time between dispatches of non-final text for one item (0: once per frame). */
  streamIntervalMs?: number;
  now?: () => number;
  setTimer?: (cb: () => void, ms: number) => void;
}

/**
 * Main-thread side of the markdown worker. Per item at most one parse is in flight and at most
 * one is dispatched per animation frame (and, while the text streams, per
 * `streamIntervalMs`); text that arrives meanwhile replaces the waiting text, so a fast stream
 * never builds a backlog. Finished results are cached by text so revisiting a thread needs no
 * worker round trip.
 */
export class MarkdownScheduler {
  readonly #slots = new Map<string, Slot>();
  readonly #done = new Lru<string, RenderedBlock[]>(2_000_000, (b) => b.reduce((n, x) => n + x.html.length, 0));
  #nextId = 0;
  #frameRequested = false;
  #timerAt = Infinity;
  readonly #streamIntervalMs: number;
  readonly #now: () => number;
  readonly #setTimer: (cb: () => void, ms: number) => void;

  constructor(
    readonly post: (req: MdRequest) => void,
    readonly requestFrame: (cb: () => void) => void = (cb) => requestAnimationFrame(() => cb()),
    opts: SchedulerOptions = {},
  ) {
    this.#streamIntervalMs = opts.streamIntervalMs ?? 0;
    this.#now = opts.now ?? (() => performance.now());
    this.#setTimer = opts.setTimer ?? ((cb, ms) => setTimeout(cb, ms));
  }

  /**
   * Asks for `text` rendered; `listener` gets every result for `key` until `release`. A `final`
   * text (the item completed) is cached for revisits.
   */
  request(key: string, text: string, listener: Listener, final = false): void {
    let slot = this.#slots.get(key);
    if (!slot) this.#slots.set(key, (slot = { pending: null, inFlight: null, lastStreamMs: -Infinity, listener, interned: new Map() }));
    slot.listener = listener;
    const cached = this.#done.get(text);
    if (cached) {
      slot.pending = null;
      listener(this.#intern(slot, cached), text);
      return;
    }
    slot.pending = { text, final };
    this.#schedule();
  }

  release(key: string): void {
    this.#slots.delete(key);
  }

  receive(reply: MdReply): void {
    const slot = this.#slots.get(reply.key);
    if (!slot || slot.inFlight?.id !== reply.id) return;
    const { text, final } = slot.inFlight;
    slot.inFlight = null;
    if (!reply.error) {
      if (final) this.#done.set(text, reply.blocks);
      // Paint even when newer text waits: under a steady stream there always is, and skipping
      // would starve the item of any update.
      slot.listener(this.#intern(slot, reply.blocks), text);
    }
    if (slot.pending !== null) this.#schedule();
  }

  #schedule(): void {
    if (this.#frameRequested) return;
    this.#frameRequested = true;
    this.requestFrame(() => this.flush());
  }

  flush(): void {
    this.#frameRequested = false;
    const now = this.#now();
    let wake = Infinity;
    for (const [key, slot] of this.#slots) {
      if (slot.pending === null || slot.inFlight !== null) continue;
      if (!slot.pending.final && this.#streamIntervalMs > 0) {
        const due = slot.lastStreamMs + this.#streamIntervalMs;
        if (now < due) {
          wake = Math.min(wake, due);
          continue;
        }
        slot.lastStreamMs = now;
      }
      const id = ++this.#nextId;
      slot.inFlight = { id, ...slot.pending };
      slot.pending = null;
      this.post({ id, key, text: slot.inFlight.text });
    }
    if (wake < this.#timerAt) {
      this.#timerAt = wake;
      this.#setTimer(() => {
        this.#timerAt = Infinity;
        this.#schedule();
      }, wake - now);
    }
  }

  #intern(slot: Slot, blocks: RenderedBlock[]): RenderedBlock[] {
    const next = new Map<string, RenderedBlock>();
    const out = blocks.map((b) => {
      const prev = slot.interned.get(b.key);
      const keep = prev && prev.html === b.html ? prev : b;
      next.set(b.key, keep);
      return keep;
    });
    slot.interned = next;
    return out;
  }
}

let shared: { scheduler: MarkdownScheduler } | undefined;

export function markdownScheduler(): MarkdownScheduler {
  if (!shared) {
    const worker = new Worker(new URL("./markdown.worker.ts", import.meta.url), { type: "module", name: "tandem-markdown" });
    const scheduler = new MarkdownScheduler((req) => worker.postMessage(req), undefined, { streamIntervalMs: STREAM_RENDER_INTERVAL_MS });
    worker.onmessage = (ev: MessageEvent<MdReply>) => scheduler.receive(ev.data);
    shared = { scheduler };
  }
  return shared.scheduler;
}
