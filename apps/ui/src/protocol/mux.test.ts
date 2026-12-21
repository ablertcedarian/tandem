import { describe, expect, it } from "vitest";
import { FLAG_FIN, type Frame, FrameType, MAX_PAYLOAD } from "./frame";
import { CONTROL_CHANNEL, INITIAL_WINDOW, MuxClient, PRIORITY_BULK } from "./mux";

function drain(m: MuxClient): Frame[] {
  const out: Frame[] = [];
  for (let f = m.pollTransmit(); f; f = m.pollTransmit()) out.push(f);
  return out;
}

const ack = (channel: number): Frame => ({ type: FrameType.OpenAck, flags: 0, channel, payload: new Uint8Array(0) });

describe("MuxClient channels", () => {
  it("holds DATA on a client channel until the daemon acknowledges OPEN", () => {
    const m = new MuxClient(0);
    const ch = m.open(new TextEncoder().encode("{}"), PRIORITY_BULK);
    m.send(ch, new Uint8Array(10));
    const first = drain(m);
    expect(first.map((f) => f.type)).toEqual([FrameType.Open]);
    expect(first[0]!.payload[0]).toBe(PRIORITY_BULK);
    expect(m.queuedBytes(ch)).toBe(10);
    m.handleFrame(ack(ch), 0);
    const second = drain(m);
    expect(second).toHaveLength(1);
    expect(second[0]).toMatchObject({ type: FrameType.Data, channel: ch, flags: FLAG_FIN });
  });

  it("sends control-channel calls ahead of a queued bulk upload", () => {
    const m = new MuxClient(0);
    const ch = m.open(new Uint8Array(0), PRIORITY_BULK);
    m.handleFrame(ack(ch), 0);
    drain(m);
    m.send(ch, new Uint8Array(MAX_PAYLOAD * 4));
    // One upload frame goes, then a call is queued: it must overtake the remaining upload frames.
    expect(m.pollTransmit()?.channel).toBe(ch);
    m.send(CONTROL_CHANNEL, new Uint8Array(5));
    expect(m.pollTransmit()?.channel).toBe(CONTROL_CHANNEL);
    expect(drain(m).every((f) => f.channel === ch)).toBe(true);
  });

  it("stops at the peer's credit and resumes on WINDOW", () => {
    const m = new MuxClient(0);
    const ch = m.open(new Uint8Array(0), PRIORITY_BULK);
    m.handleFrame(ack(ch), 0);
    drain(m);
    m.send(ch, new Uint8Array(INITIAL_WINDOW + MAX_PAYLOAD));
    const sent = drain(m).reduce((n, f) => n + f.payload.length, 0);
    expect(sent).toBe(INITIAL_WINDOW);
    const credit = new Uint8Array(4);
    new DataView(credit.buffer).setUint32(0, MAX_PAYLOAD);
    m.handleFrame({ type: FrameType.Window, flags: 0, channel: ch, payload: credit }, 0);
    expect(drain(m).reduce((n, f) => n + f.payload.length, 0)).toBe(MAX_PAYLOAD);
  });

  it("answers the daemon's CLOSE once and reports it", () => {
    const m = new MuxClient(0);
    const ch = m.open(new Uint8Array(0), PRIORITY_BULK);
    drain(m);
    const close: Frame = { type: FrameType.Close, flags: 0, channel: ch, payload: new Uint8Array(0) };
    m.handleFrame(close, 0);
    expect(drain(m)).toEqual([close]);
    expect(m.pollEvent()).toEqual({ kind: "closed", channel: ch });
    m.handleFrame(close, 0); // already forgotten: no second reply
    expect(drain(m)).toEqual([]);
  });

  it("credits a large message's fragments so it can complete past the window", () => {
    const m = new MuxClient(0);
    const data = (len: number, fin: boolean): Frame => ({ type: FrameType.Data, flags: fin ? FLAG_FIN : 0, channel: CONTROL_CHANNEL, payload: new Uint8Array(len) });
    // A daemon that sends only while it has credit, as tandem-mux does.
    let credit = INITIAL_WINDOW;
    const grants = () => {
      for (const f of drain(m)) if (f.type === FrameType.Window) credit += new DataView(f.payload.buffer, f.payload.byteOffset).getUint32(0);
    };
    // Small replies consumed, leaving unreturned credit below the batching threshold.
    for (let i = 0; i < 6; i++) {
      m.handleFrame(data(MAX_PAYLOAD, true), 0);
      credit -= MAX_PAYLOAD;
      const ev = m.pollEvent();
      if (ev?.kind === "message") m.consumed(CONTROL_CHANNEL, ev.payload.length);
      grants();
    }
    // One reply larger than the credit left, in MAX_PAYLOAD fragments.
    const total = INITIAL_WINDOW;
    let sent = 0;
    while (sent < total) {
      const len = Math.min(MAX_PAYLOAD, total - sent);
      expect(credit).toBeGreaterThanOrEqual(len); // would stall forever without fragment credit
      sent += len;
      credit -= len;
      m.handleFrame(data(len, sent === total), 0);
      grants();
    }
    const ev = m.pollEvent();
    expect(ev?.kind === "message" && ev.payload.length).toBe(total);
    m.consumed(CONTROL_CHANNEL, total);
    grants();
    // The window is the bound again: nothing granted twice.
    expect(credit).toBeLessThanOrEqual(INITIAL_WINDOW);
    expect(credit).toBeGreaterThan(INITIAL_WINDOW / 2);
  });

  it("takes the daemon's reserved channels 1 and 2 without an accept round trip", () => {
    const m = new MuxClient(0);
    const open = (channel: number): Frame => ({ type: FrameType.Open, flags: 0, channel, payload: new Uint8Array([0, 0, 0, 4, 0, 0]) });
    m.handleFrame(open(1), 0);
    m.handleFrame(open(2), 0);
    m.handleFrame({ type: FrameType.Data, flags: FLAG_FIN, channel: 2, payload: new Uint8Array(3) }, 0);
    const kinds: string[] = [];
    for (let e = m.pollEvent(); e; e = m.pollEvent()) kinds.push(`${e.kind}:${"channel" in e ? e.channel : ""}`);
    expect(kinds).toEqual(["opened:1", "opened:2", "message:2"]);
    m.accept(1); // no-op
    expect(drain(m).map((f) => [f.type, f.channel])).toEqual([
      [FrameType.OpenAck, 1],
      [FrameType.OpenAck, 2],
    ]);
    expect(m.isOpen(1)).toBe(true);
    expect(() => m.handleFrame(open(1), 0)).toThrow();
    // Client channels start at 3.
    expect(m.open(new Uint8Array(0))).toBe(3);
  });

  it("treats a pre-M5 daemon's first channel 2 as an ordinary channel", () => {
    const m = new MuxClient(0);
    // A PTY view (priority 2) on 2 with no channel 1 before it: the old daemon numbering.
    m.handleFrame({ type: FrameType.Open, flags: 0, channel: 2, payload: new Uint8Array([2, 0, 0, 4, 0, 0]) }, 0);
    const ev = m.pollEvent();
    expect(ev?.kind === "opened" && ev.channel).toBe(2);
    expect(drain(m)).toEqual([]); // not pre-accepted
    m.accept(2);
    expect(drain(m).map((f) => [f.type, f.channel])).toEqual([[FrameType.OpenAck, 2]]);
  });
});
