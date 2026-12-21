import { describe, expect, it } from "vitest";
import { DecodeBridge } from "./client";
import type { FromWorker, ToWorker } from "./worker-protocol";

/** A worker stand-in: records posts, lets the test push worker → main messages. */
class FakeWorker {
  posted: ToWorker[] = [];
  onmessage: ((ev: MessageEvent<FromWorker>) => void) | null = null;
  postMessage(m: ToWorker) {
    this.posted.push(m);
  }
  emit(m: FromWorker) {
    this.onmessage?.({ data: m } as MessageEvent<FromWorker>);
  }
}

const bytes = (...b: number[]) => new Uint8Array(b).buffer;

describe("DecodeBridge channels", () => {
  it("buffers channel data until bound, then routes data, acks, input and close", () => {
    const w = new FakeWorker();
    const bridge = new DecodeBridge(w as unknown as Worker);
    const link = bridge.connectDev("E", "ws://x", "t");
    // Data before the RPC reply bound the label (the reply is applied a frame later).
    w.emit({ t: "chan_open", env: "E", label: "L" });
    w.emit({ t: "chan_data", env: "E", label: "L", data: bytes(0, 1) });
    const got: number[][] = [];
    let closed = 0;
    const h = link.channel!("L", { data: (b) => got.push([...b]), closed: () => closed++ });
    expect(got).toEqual([[0, 1]]);
    w.emit({ t: "chan_data", env: "E", label: "L", data: bytes(0, 2) });
    expect(got).toEqual([[0, 1], [0, 2]]);
    h.ack(3);
    h.send(new Uint8Array([0, 104]));
    expect(w.posted.slice(1)).toEqual([
      { t: "chan_ack", env: "E", label: "L", bytes: 3 },
      { t: "chan_send", env: "E", label: "L", data: bytes(0, 104) },
    ]);
    w.emit({ t: "chan_closed", env: "E", label: "L" });
    expect(closed).toBe(1);
    h.close();
    expect(w.posted.at(-1)).toEqual({ t: "chan_close", env: "E", label: "L" });
  });

  it("closes every bound channel when the connection drops", () => {
    const w = new FakeWorker();
    const bridge = new DecodeBridge(w as unknown as Worker);
    bridge.register("E", { messages: () => {}, status: () => {} });
    const link = bridge.connectDev("E", "ws://x", "t");
    let closed = 0;
    link.channel!("A", { data: () => {}, closed: () => closed++ });
    link.channel!("B", { data: () => {}, closed: () => closed++ });
    w.emit({ t: "status", env: "E", status: "closed", reason: "x" });
    expect(closed).toBe(2);
  });

  it("delivers an early close once bound", () => {
    const w = new FakeWorker();
    const bridge = new DecodeBridge(w as unknown as Worker);
    const link = bridge.connectDev("E", "ws://x", "t");
    w.emit({ t: "chan_data", env: "E", label: "L", data: bytes(3, 0x7b, 0x7d) });
    w.emit({ t: "chan_closed", env: "E", label: "L" });
    const seen: string[] = [];
    link.channel!("L", { data: () => seen.push("data"), closed: () => seen.push("closed") });
    expect(seen).toEqual(["data", "closed"]);
  });
});
