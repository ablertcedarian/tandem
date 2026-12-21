import { type Accessor, createSignal } from "solid-js";
import { escapeHtml } from "./split-lines";

export interface HighlightRequest {
  id: number;
  lang: string | null;
  lines: string[];
}

export interface HighlightResponse {
  id: number;
  html: string[];
}

/**
 * Main-thread side of the highlight worker: asks once per (key) and exposes results through a
 * version signal, so visible rows re-render when their file's highlighting lands. Until then
 * rows render escaped plain text.
 */
export class Highlighter {
  readonly #worker: Worker | null;
  readonly #done = new Map<string, string[]>();
  readonly #asked = new Set<string>();
  readonly #pending = new Map<number, string>();
  readonly version: Accessor<number>;
  readonly #bump: () => void;
  #next = 0;

  constructor(worker?: Worker | null) {
    const [version, setVersion] = createSignal(0);
    this.version = version;
    this.#bump = () => setVersion((v) => v + 1);
    this.#worker =
      worker !== undefined
        ? worker
        : typeof Worker === "undefined"
          ? null
          : new Worker(new URL("./highlight.worker.ts", import.meta.url), { type: "module", name: "tandem-highlight" });
    if (this.#worker) {
      this.#worker.onmessage = (ev: MessageEvent<HighlightResponse>) => {
        const key = this.#pending.get(ev.data.id);
        if (key === undefined) return;
        this.#pending.delete(ev.data.id);
        this.#done.set(key, ev.data.html);
        this.#bump();
      };
    }
  }

  /** Highlighted HTML for line `index` of `key`, requesting the whole side on first use. */
  line(key: string, lang: string | null, lines: () => string[], index: number, text: string): string {
    this.version();
    const done = this.#done.get(key);
    if (done) return done[index] ?? escapeHtml(text);
    if (!this.#asked.has(key) && this.#worker && lang) {
      this.#asked.add(key);
      const id = ++this.#next;
      this.#pending.set(id, key);
      this.#worker.postMessage({ id, lang, lines: lines() } satisfies HighlightRequest);
    }
    return escapeHtml(text);
  }

  /** Drops cached and in-flight results, e.g. when a different diff replaces the old one. */
  clear(): void {
    this.#done.clear();
    this.#asked.clear();
    this.#pending.clear();
  }

  dispose(): void {
    this.#worker?.terminate();
  }
}
