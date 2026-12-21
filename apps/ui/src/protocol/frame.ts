/**
 * L2 frame codec, byte-for-byte the layout of crates/tandem-mux/src/frame.rs:
 * `u32 len (BE, counts bytes after itself) | u8 type | u8 flags | varint channel | payload`.
 * The browser needs it only for the dev WebSocket transport; in Tauri the Rust client terminates
 * L2 and hands the webview whole L3 payloads.
 */

export const MAX_PAYLOAD = 16 * 1024;
const MAX_VARINT = 5;
export const MAX_FRAME_BODY = 2 + MAX_VARINT + MAX_PAYLOAD;

export const FrameType = {
  Data: 0,
  Open: 1,
  OpenAck: 2,
  Close: 3,
  Window: 4,
  Ping: 5,
  Pong: 6,
  Goaway: 7,
} as const;
export type FrameType = (typeof FrameType)[keyof typeof FrameType];

export const FLAG_FIN = 0x01;
export const FLAG_COMPRESSED = 0x02;

export interface Frame {
  type: FrameType;
  flags: number;
  channel: number;
  payload: Uint8Array;
}

export class FrameError extends Error {
  override name = "FrameError";
}

export function varintLength(v: number): number {
  let n = 1;
  while (v >= 0x80) {
    v = Math.floor(v / 128);
    n++;
  }
  return n;
}

export function encodeFrame(f: Frame): Uint8Array {
  if (f.payload.length > MAX_PAYLOAD) {
    throw new FrameError(`payload of ${f.payload.length} bytes exceeds the frame limit`);
  }
  if (!Number.isInteger(f.channel) || f.channel < 0 || f.channel > 0xffffffff) {
    throw new FrameError(`bad channel ${f.channel}`);
  }
  const body = 2 + varintLength(f.channel) + f.payload.length;
  const out = new Uint8Array(4 + body);
  new DataView(out.buffer).setUint32(0, body);
  out[4] = f.type;
  out[5] = f.flags;
  let i = 6;
  let v = f.channel;
  while (v >= 0x80) {
    out[i++] = (v & 0x7f) | 0x80;
    v = Math.floor(v / 128);
  }
  out[i++] = v;
  out.set(f.payload, i);
  return out;
}

/** LEB128 u32 with the Rust decoder's rules: no truncation, no overlong forms, no overflow. */
function readVarint(buf: Uint8Array, start: number, end: number): [value: number, next: number] {
  let v = 0;
  for (let i = 0; i < MAX_VARINT; i++) {
    const at = start + i;
    if (at >= end) throw new FrameError("malformed channel varint");
    const b = buf[at]!;
    if (i === MAX_VARINT - 1 && b > 0x0f) throw new FrameError("malformed channel varint");
    v += (b & 0x7f) * 2 ** (7 * i);
    if ((b & 0x80) === 0) {
      if (i > 0 && b === 0) throw new FrameError("malformed channel varint");
      return [v, at + 1];
    }
  }
  throw new FrameError("malformed channel varint");
}

/**
 * Incremental decoder for a byte stream that arrives in arbitrary chunks. A length outside the
 * legal range is an error rather than a wait, so a corrupt stream cannot make it buffer forever.
 */
export class FrameReader {
  #buf = new Uint8Array(0);
  #start = 0;
  #end = 0;

  push(chunk: Uint8Array): Frame[] {
    this.#append(chunk);
    const frames: Frame[] = [];
    for (;;) {
      const avail = this.#end - this.#start;
      if (avail < 4) break;
      const view = new DataView(this.#buf.buffer, this.#buf.byteOffset + this.#start, 4);
      const body = view.getUint32(0);
      if (body < 3 || body > MAX_FRAME_BODY) {
        throw new FrameError(`frame length ${body} is outside 3..=${MAX_FRAME_BODY}`);
      }
      if (avail < 4 + body) break;
      const s = this.#start + 4;
      const end = s + body;
      const type = this.#buf[s]!;
      if (type > FrameType.Goaway) throw new FrameError(`unknown frame type ${type}`);
      const flags = this.#buf[s + 1]!;
      const [channel, p] = readVarint(this.#buf, s + 2, end);
      // Copy out: the payload must outlive the reader's buffer, which gets compacted.
      frames.push({ type: type as FrameType, flags, channel, payload: this.#buf.slice(p, end) });
      this.#start = end;
    }
    return frames;
  }

  #append(chunk: Uint8Array): void {
    const live = this.#end - this.#start;
    if (this.#buf.length - this.#end >= chunk.length) {
      this.#buf.set(chunk, this.#end);
      this.#end += chunk.length;
      return;
    }
    const need = live + chunk.length;
    const next = need <= this.#buf.length ? this.#buf : new Uint8Array(Math.max(need, this.#buf.length * 2, 4096));
    if (next === this.#buf) this.#buf.copyWithin(0, this.#start, this.#end);
    else next.set(this.#buf.subarray(this.#start, this.#end), 0);
    next.set(chunk, live);
    this.#buf = next;
    this.#start = 0;
    this.#end = need;
  }
}
