import type { ClientMsg, ServerMsg } from "../gen/proto";

/**
 * L3 payload codec (crates/tandem-proto/src/codec.rs): one tag byte, then the body. Only JSON
 * exists today; the tag lets a channel move to MessagePack later without a protocol revision.
 */
export const CODEC_JSON = 0;
export const CODEC_MSGPACK = 1;

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

export class CodecError extends Error {
  override name = "CodecError";
}

export function encodePayload(msg: ClientMsg): Uint8Array {
  const body = encoder.encode(JSON.stringify(msg));
  const out = new Uint8Array(body.length + 1);
  out[0] = CODEC_JSON;
  out.set(body, 1);
  return out;
}

/**
 * Decodes one server payload. The shape is trusted (the daemon serializes from the same catalog
 * the types are generated from, and the golden test checks the two agree); only the envelope is
 * validated here so a corrupt frame fails loudly instead of poisoning a store.
 */
export function decodePayload(payload: Uint8Array): ServerMsg {
  if (payload.length === 0) throw new CodecError("empty payload");
  const tag = payload[0];
  if (tag === CODEC_MSGPACK) throw new CodecError("msgpack codec is not supported by this build");
  if (tag !== CODEC_JSON) throw new CodecError(`unknown codec tag ${tag}`);
  let value: unknown;
  try {
    value = JSON.parse(decoder.decode(payload.subarray(1)));
  } catch (e) {
    throw new CodecError(`invalid json payload: ${(e as Error).message}`);
  }
  if (typeof value !== "object" || value === null || typeof (value as { type?: unknown }).type !== "string") {
    throw new CodecError("payload is not a tagged message");
  }
  return value as ServerMsg;
}
