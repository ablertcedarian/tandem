import { describe, expect, it } from "vitest";
import fixture from "./fixtures/zstd-stream.json";
import { FLAG_COMPRESSED, FLAG_FIN, FrameType } from "./frame";
import { MuxClient, RESERVED_EVENTS } from "./mux";
import { FrameInflater } from "./zstd";

const b64 = (s: string): Uint8Array => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));

// Frames from tandem-wire's streaming encoder (crates/tandem-wire/tests/zstd_fixture.rs).
describe("zstd stream (fzstd) against the daemon's encoder", () => {
  it("decodes every frame in wire order, back-references included", () => {
    const inf = new FrameInflater();
    for (const f of fixture.frames) {
      expect(inf.inflate(b64(f.compressed), 16 * 1024)).toEqual(b64(f.plain));
    }
  });

  it("the mux decodes COMPRESSED frames before credit and reassembly", () => {
    const mux = new MuxClient(0, new FrameInflater());
    // The daemon's reserved events channel, opened right after Welcome.
    mux.handleFrame({ type: FrameType.Open, flags: 0, channel: 1, payload: openPayload("tandem.control") }, 0);
    mux.handleFrame({ type: FrameType.Open, flags: 0, channel: RESERVED_EVENTS, payload: openPayload("tandem.events") }, 0);
    for (const f of fixture.frames) {
      mux.handleFrame({ type: FrameType.Data, flags: FLAG_FIN | FLAG_COMPRESSED, channel: RESERVED_EVENTS, payload: b64(f.compressed) }, 1);
    }
    const got: Uint8Array[] = [];
    for (let e = mux.pollEvent(); e; e = mux.pollEvent()) if (e.kind === "message") got.push(e.payload);
    expect(got).toEqual(fixture.frames.map((f) => b64(f.plain)));
    expect(mux.compressedIn.plain).toBeGreaterThan(mux.compressedIn.wire);
  });

  it("refuses COMPRESSED frames without zstd and on the secret channel", () => {
    const f = fixture.frames[0]!;
    const plain = new MuxClient(0);
    expect(() => plain.handleFrame({ type: FrameType.Data, flags: FLAG_FIN | FLAG_COMPRESSED, channel: 0, payload: b64(f.compressed) }, 0)).toThrow(/without zstd/);
    const z = new MuxClient(0, new FrameInflater());
    expect(() => z.handleFrame({ type: FrameType.Data, flags: FLAG_FIN | FLAG_COMPRESSED, channel: 0, payload: b64(f.compressed) }, 0)).toThrow(/secret channel/);
  });
});

/** OPEN payload as crates/tandem-mux encodes it: priority, flags, window (u32 BE), label. */
function openPayload(label: string): Uint8Array {
  const l = new TextEncoder().encode(label);
  const p = new Uint8Array(6 + l.length);
  p[0] = label === "tandem.control" ? 0 : 1;
  p[1] = 0;
  new DataView(p.buffer).setUint32(2, 256 * 1024);
  p.set(l, 6);
  return p;
}
