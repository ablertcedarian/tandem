/**
 * Delta offsets count UTF-8 bytes (tandem-proto README, rule 7) while JS strings count UTF-16
 * units, so every append needs the byte length of the new text. This runs on the streaming path,
 * hence a counting loop instead of allocating with TextEncoder.
 */
export function utf8Length(s: string): number {
  let n = 0;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c < 0x80) n += 1;
    else if (c < 0x800) n += 2;
    else if (c >= 0xd800 && c <= 0xdbff && i + 1 < s.length) {
      const d = s.charCodeAt(i + 1);
      if (d >= 0xdc00 && d <= 0xdfff) {
        n += 4;
        i++;
      } else n += 3; // lone surrogate encodes as U+FFFD
    } else n += 3;
  }
  return n;
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

/** The part of `s` from byte `from` on. Off the hot path: only overlap and truncation use it. */
export function sliceFromByte(s: string, from: number): string {
  if (from <= 0) return s;
  return decoder.decode(encoder.encode(s).subarray(from));
}

/** The first `len` bytes of `s`. */
export function truncateToBytes(s: string, len: number): string {
  if (len <= 0) return "";
  const bytes = encoder.encode(s);
  if (len >= bytes.length) return s;
  return decoder.decode(bytes.subarray(0, len));
}
