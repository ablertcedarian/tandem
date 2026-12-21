/**
 * Client-side UUIDv7 ids in tandem's wire spelling: 26 Crockford base32 characters, most
 * significant bits first (crates/tandem-proto/src/id.rs). The client mints `op_id`s itself so a
 * mutation can be re-sent unchanged after a reconnect and deduplicated by the daemon.
 */

const ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const DECODE = new Map<string, number>();
for (let i = 0; i < ALPHABET.length; i++) {
  DECODE.set(ALPHABET[i]!, i);
  DECODE.set(ALPHABET[i]!.toLowerCase(), i);
}

export const ID_TEXT_LEN = 26;

/** Mirrors `uuid::Builder::from_unix_timestamp_millis`, which the Rust fixtures use. */
export function idBytesFromParts(unixMs: number, rand: Uint8Array): Uint8Array {
  if (rand.length !== 10) throw new Error("rand must be 10 bytes");
  const b = new Uint8Array(16);
  let ms = unixMs;
  for (let i = 5; i >= 0; i--) {
    b[i] = ms % 256;
    ms = Math.floor(ms / 256);
  }
  b.set(rand, 6);
  b[6] = (rand[0]! & 0x0f) | 0x70;
  b[8] = (rand[2]! & 0x3f) | 0x80;
  return b;
}

export function encodeId(bytes: Uint8Array): string {
  if (bytes.length !== 16) throw new Error("id must be 16 bytes");
  // 130 text bits over 128 value bits: the first character carries only the top 3 bits.
  let out = "";
  let acc = 0;
  let bits = 2; // two implicit leading zero bits
  for (const byte of bytes) {
    acc = (acc << 8) | byte;
    bits += 8;
    while (bits >= 5) {
      bits -= 5;
      out += ALPHABET[(acc >> bits) & 0x1f];
    }
    acc &= (1 << bits) - 1;
  }
  return out;
}

/** Returns the 16 bytes of a valid UUIDv7 id, or `null` for anything else. */
export function decodeId(text: string): Uint8Array | null {
  if (text.length !== ID_TEXT_LEN) return null;
  const out = new Uint8Array(16);
  let acc = 0;
  let bits = -2; // drop the two implicit leading zero bits
  let o = 0;
  for (let i = 0; i < text.length; i++) {
    const d = DECODE.get(text[i]!);
    if (d === undefined || (i === 0 && d > 7)) return null;
    acc = (acc << 5) | d;
    bits += 5;
    if (bits >= 8) {
      bits -= 8;
      out[o++] = (acc >> bits) & 0xff;
      acc &= (1 << bits) - 1;
    }
  }
  if (out[6]! >> 4 !== 7) return null;
  return out;
}

export function idUnixMs(text: string): number | null {
  const b = decodeId(text);
  if (!b) return null;
  let ms = 0;
  for (let i = 0; i < 6; i++) ms = ms * 256 + b[i]!;
  return ms;
}

export function newId(now: number = Date.now()): string {
  const rand = new Uint8Array(10);
  crypto.getRandomValues(rand);
  return encodeId(idBytesFromParts(now, rand));
}
