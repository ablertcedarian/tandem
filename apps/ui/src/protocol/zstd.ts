import { Decompress } from "fzstd";

/**
 * The receive side of the connection's streaming zstd context (docs/M5-INTERFACES.md §1.1):
 * the daemon compresses every COMPRESSED frame through one zstd stream per connection and
 * direction, flushed at the end of each frame, so each frame's payload holds whole zstd blocks
 * and decodes on its own, in wire order, against the history of the frames before it. `fzstd`
 * (pure JS, ~8 KB) keeps that history across pushes.
 *
 * Only the daemon-to-client direction is compressed by this client's choice: it offers `zstd`
 * so the daemon may compress, and sends its own frames uncompressed (the flag is per frame).
 */
export class FrameInflater {
  readonly #stream: Decompress;
  #out: Uint8Array[] = [];

  constructor() {
    this.#stream = new Decompress((chunk) => {
      // fzstd may hand out views into its window; keep a copy.
      this.#out.push(chunk.slice());
    });
  }

  /** Decodes one COMPRESSED frame's payload. */
  inflate(payload: Uint8Array, maxLen: number): Uint8Array {
    this.#out = [];
    this.#stream.push(payload);
    const parts = this.#out;
    this.#out = [];
    const len = parts.reduce((n, p) => n + p.length, 0);
    if (len === 0) {
      // Every frame ends at a block boundary (flushed per frame), so a frame that yields
      // nothing means the stream went out of step.
      throw new Error("compressed frame decoded to nothing");
    }
    if (len > maxLen) throw new Error(`compressed frame decodes to ${len} bytes (max ${maxLen})`);
    if (parts.length === 1) return parts[0]!;
    const all = new Uint8Array(len);
    let o = 0;
    for (const p of parts) {
      all.set(p, o);
      o += p.length;
    }
    return all;
  }
}
