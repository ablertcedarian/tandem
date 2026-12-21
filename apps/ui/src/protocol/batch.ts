/**
 * One IPC message from the desktop shell carries every L3 payload that arrived in a frame
 * (`tandem_client::link::pack_batch`): `u32 count`, then per payload `u32 len | bytes`, little
 * endian. Splitting returns views into the one buffer, so nothing is copied.
 */
export function unpackBatch(buf: ArrayBuffer): Uint8Array[] {
  const view = new DataView(buf);
  if (buf.byteLength < 4) throw new Error("batch too short");
  const n = view.getUint32(0, true);
  const out: Uint8Array[] = [];
  let off = 4;
  for (let i = 0; i < n; i++) {
    if (off + 4 > buf.byteLength) throw new Error("batch truncated");
    const len = view.getUint32(off, true);
    off += 4;
    if (off + len > buf.byteLength) throw new Error("batch truncated");
    out.push(new Uint8Array(buf, off, len));
    off += len;
  }
  if (off !== buf.byteLength) throw new Error("batch has trailing bytes");
  return out;
}

/** Inverse of `unpackBatch` (tests and the synthetic bench). */
export function packBatch(payloads: Uint8Array[]): ArrayBuffer {
  const total = payloads.reduce((n, p) => n + 4 + p.length, 4);
  const out = new Uint8Array(total);
  const view = new DataView(out.buffer);
  view.setUint32(0, payloads.length, true);
  let off = 4;
  for (const p of payloads) {
    view.setUint32(off, p.length, true);
    out.set(p, off + 4);
    off += 4 + p.length;
  }
  return out.buffer;
}
