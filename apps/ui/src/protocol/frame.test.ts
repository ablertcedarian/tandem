import { describe, expect, it } from "vitest";
import { encodeFrame, FLAG_FIN, type Frame, FrameError, FrameReader, FrameType, MAX_FRAME_BODY, MAX_PAYLOAD } from "./frame";
import { DEAD_AFTER_MS, INITIAL_WINDOW, MuxClient, MuxError, PING_INTERVAL_MS } from "./mux";

const bytes = (s: string) => new TextEncoder().encode(s);

describe("frame codec", () => {
  it("has the exact Rust layout", () => {
    // crates/tandem-mux/src/frame.rs `layout_is_exact`
    const out = encodeFrame({ type: FrameType.Data, flags: FLAG_FIN, channel: 300, payload: bytes("hi") });
    expect([...out]).toEqual([0, 0, 0, 6, 0, 1, 0xac, 0x02, 0x68, 0x69]);
  });

  it("decodes frames split across arbitrary chunks", () => {
    const frames: Frame[] = [
      { type: FrameType.Data, flags: FLAG_FIN, channel: 0, payload: bytes("one") },
      { type: FrameType.Window, flags: 0, channel: 2 ** 32 - 1, payload: new Uint8Array([0, 0, 1, 0]) },
      { type: FrameType.Data, flags: 0, channel: 5, payload: new Uint8Array(MAX_PAYLOAD).fill(7) },
    ];
    const stream = new Uint8Array(frames.reduce((n, f) => n + encodeFrame(f).length, 0));
    let o = 0;
    for (const f of frames) {
      const e = encodeFrame(f);
      stream.set(e, o);
      o += e.length;
    }
    const reader = new FrameReader();
    const got: Frame[] = [];
    for (let i = 0; i < stream.length; i += 7) got.push(...reader.push(stream.subarray(i, i + 7)));
    expect(got).toEqual(frames);
  });

  it("rejects bad lengths, types and varints instead of waiting", () => {
    const huge = new Uint8Array(4);
    new DataView(huge.buffer).setUint32(0, MAX_FRAME_BODY + 1);
    expect(() => new FrameReader().push(huge)).toThrow(FrameError);
    expect(() => new FrameReader().push(new Uint8Array([0, 0, 0, 3, 9, 0, 0]))).toThrow(/unknown frame type/);
    // overlong varint 0x80 0x00
    expect(() => new FrameReader().push(new Uint8Array([0, 0, 0, 4, 0, 0, 0x80, 0x00]))).toThrow(/varint/);
    expect(() => encodeFrame({ type: FrameType.Data, flags: 0, channel: 1, payload: new Uint8Array(MAX_PAYLOAD + 1) })).toThrow();
  });
});

function drain(mux: MuxClient): Frame[] {
  const out: Frame[] = [];
  for (let f = mux.pollTransmit(); f; f = mux.pollTransmit()) out.push(f);
  return out;
}

describe("MuxClient", () => {
  it("fragments large messages with FIN on the last frame and reassembles them", () => {
    const sender = new MuxClient(0);
    const payload = new Uint8Array(MAX_PAYLOAD * 2 + 10).map((_, i) => i % 251);
    sender.send(0, payload);
    const frames = drain(sender);
    expect(frames.map((f) => [f.payload.length, f.flags])).toEqual([
      [MAX_PAYLOAD, 0],
      [MAX_PAYLOAD, 0],
      [10, FLAG_FIN],
    ]);
    const receiver = new MuxClient(0);
    for (const f of frames) receiver.handleFrame(f, 1);
    const ev = receiver.pollEvent();
    expect(ev).toEqual({ kind: "message", channel: 0, payload });
  });

  it("holds DATA until the peer grants credit", () => {
    const mux = new MuxClient(0);
    const chunk = new Uint8Array(MAX_PAYLOAD);
    for (let i = 0; i < INITIAL_WINDOW / MAX_PAYLOAD + 1; i++) mux.send(0, chunk);
    expect(drain(mux)).toHaveLength(INITIAL_WINDOW / MAX_PAYLOAD);
    mux.handleFrame({ type: FrameType.Window, flags: 0, channel: 0, payload: new Uint8Array([0, 0, 0x40, 0]) }, 1);
    expect(drain(mux)).toHaveLength(1);
  });

  it("returns credit in half-window batches and enforces the peer's credit", () => {
    const mux = new MuxClient(0);
    mux.handleFrame({ type: FrameType.Data, flags: FLAG_FIN, channel: 0, payload: new Uint8Array(INITIAL_WINDOW / 2) }, 1);
    mux.consumed(0, INITIAL_WINDOW / 2 - 1);
    expect(drain(mux)).toEqual([]);
    mux.consumed(0, 1);
    const [w] = drain(mux);
    expect(w?.type).toBe(FrameType.Window);
    expect(new DataView(w!.payload.buffer).getUint32(0)).toBe(INITIAL_WINDOW / 2);

    const greedy = new MuxClient(0);
    const big = new Uint8Array(MAX_PAYLOAD);
    expect(() => {
      // Whole messages nobody consumed: no credit comes back, so the peer runs out.
      for (let i = 0; i <= INITIAL_WINDOW / MAX_PAYLOAD; i++) greedy.handleFrame({ type: FrameType.Data, flags: FLAG_FIN, channel: 0, payload: big }, 1);
    }).toThrow(/credit/);
  });

  it("answers PING, measures RTT and detects a dead peer", () => {
    const mux = new MuxClient(0);
    const nonce = new Uint8Array([0, 0, 0, 0, 0, 0, 0, 9]);
    mux.handleFrame({ type: FrameType.Ping, flags: 0, channel: 0, payload: nonce }, 5);
    expect(drain(mux)).toEqual([{ type: FrameType.Pong, flags: 0, channel: 0, payload: nonce }]);

    mux.onTick(5 + PING_INTERVAL_MS);
    const [ping] = drain(mux);
    expect(ping?.type).toBe(FrameType.Ping);
    mux.handleFrame({ type: FrameType.Pong, flags: 0, channel: 0, payload: ping!.payload }, 5 + PING_INTERVAL_MS + 40);
    expect(mux.pollEvent()).toEqual({ kind: "rtt", millis: 40 });

    const quiet = new MuxClient(0);
    quiet.onTick(DEAD_AFTER_MS);
    expect(quiet.pollEvent()).toEqual({ kind: "peer_dead" });
    quiet.onTick(DEAD_AFTER_MS * 2);
    expect(quiet.pollEvent()).toBeUndefined();
  });

  it("accepts even daemon channels and rejects wrong parity", () => {
    const mux = new MuxClient(0);
    const open = new Uint8Array([1, 0, 0, 0, 4, 0, ...bytes("thread")]);
    mux.handleFrame({ type: FrameType.Open, flags: 0, channel: 2, payload: open }, 1);
    expect(mux.pollEvent()).toEqual({ kind: "opened", channel: 2, label: bytes("thread"), priority: 1 });
    mux.accept(2);
    expect(drain(mux)[0]?.type).toBe(FrameType.OpenAck);
    expect(() => mux.handleFrame({ type: FrameType.Open, flags: 0, channel: 3, payload: open }, 1)).toThrow(MuxError);
    // The daemon granted only 1024 bytes on channel 2.
    mux.send(2, new Uint8Array(1025));
    expect(drain(mux)).toEqual([]);
  });

  it("opens odd client channels", () => {
    const mux = new MuxClient(0);
    // 1 is the daemon's reserved control channel (channel plan).
    expect(mux.open(bytes("a"))).toBe(3);
    expect(mux.open(bytes("b"))).toBe(5);
    const [f] = drain(mux);
    expect(f?.type).toBe(FrameType.Open);
    expect(new DataView(f!.payload.buffer).getUint32(2)).toBe(INITIAL_WINDOW);
  });
});
