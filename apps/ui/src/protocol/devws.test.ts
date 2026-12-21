import { describe, expect, it } from "vitest";
import type { ClientMsg, Rpc } from "../gen/proto";
import { encodePayload } from "./codec";
import { DevWsLink, type LinkClock, type SocketLike } from "./devws";
import { encodeFrame, FLAG_FIN, type Frame, FrameReader, FrameType, MAX_PAYLOAD } from "./frame";
import { PING_INTERVAL_MS } from "./mux";

class FakeSocket implements SocketLike {
  binaryType: BinaryType = "blob";
  readyState = 0;
  onopen: ((ev: Event) => unknown) | null = null;
  onmessage: ((ev: MessageEvent) => unknown) | null = null;
  onclose: ((ev: CloseEvent) => unknown) | null = null;
  onerror: ((ev: Event) => unknown) | null = null;
  sent: (string | Uint8Array)[] = [];
  closed = false;
  send(data: string | ArrayBufferView | ArrayBuffer) {
    this.sent.push(typeof data === "string" ? data : new Uint8Array(data as ArrayBuffer));
  }
  close() {
    this.closed = true;
  }
  open() {
    this.readyState = 1;
    this.onopen?.(new Event("open"));
  }
  deliver(...frames: Frame[]) {
    const parts = frames.map(encodeFrame);
    const buf = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let o = 0;
    for (const p of parts) {
      buf.set(p, o);
      o += p.length;
    }
    this.onmessage?.({ data: buf.buffer } as MessageEvent);
  }
  frames(): Frame[] {
    const r = new FrameReader();
    return this.sent.flatMap((s) => (typeof s === "string" ? [] : r.push(s)));
  }
}

function setup() {
  const socket = new FakeSocket();
  const got: Uint8Array[] = [];
  const status: string[] = [];
  const chan: string[] = [];
  const chanData: [string, Uint8Array][] = [];
  let tick: () => void = () => {};
  let now = 0;
  const clock: LinkClock = {
    now: () => now,
    every: (_ms, fn) => {
      tick = fn;
      return () => (tick = () => {});
    },
  };
  const link = new DevWsLink(
    "ws://127.0.0.1:7777",
    "secret-token",
    {
      payload: (b) => got.push(b),
      open: () => status.push("open"),
      closed: (r) => status.push(`closed:${r}`),
      channelOpened: (l) => chan.push(`open:${l}`),
      channelData: (l, b) => chanData.push([l, b]),
      channelClosed: (l) => chan.push(`closed:${l}`),
    },
    () => socket,
    clock,
  );
  return { socket, got, status, chan, chanData, link, advance: (ms: number) => ((now += ms), tick()) };
}

describe("DevWsLink", () => {
  it("sends the bearer token first, then framed L3 payloads on channel 0", () => {
    const { socket, link, status } = setup();
    expect(socket.binaryType).toBe("arraybuffer");
    const hello = encodePayload({
      type: "hello",
      proto_min: 1,
      proto_max: 1,
      client_version: "0",
      caps: [],
      device: { name: "b", kind: "web", platform: "web" },
    });
    link.send(hello); // queued until the socket opens
    expect(socket.sent).toEqual([]);
    socket.open();
    expect(socket.sent[0]).toBe("secret-token");
    expect(status).toEqual(["open"]);
    expect(socket.frames()).toEqual([{ type: FrameType.Data, flags: FLAG_FIN, channel: 0, payload: hello }]);
  });

  it("reassembles fragmented payloads, answers PING and accepts daemon channels", () => {
    const { socket, got } = setup();
    socket.open();
    const big = new Uint8Array(MAX_PAYLOAD + 5).fill(3);
    socket.deliver(
      { type: FrameType.Data, flags: 0, channel: 0, payload: big.subarray(0, MAX_PAYLOAD) },
      { type: FrameType.Ping, flags: 0, channel: 0, payload: new Uint8Array(8).fill(1) },
    );
    expect(got).toEqual([]);
    socket.deliver({ type: FrameType.Data, flags: FLAG_FIN, channel: 0, payload: big.subarray(MAX_PAYLOAD) });
    expect(got).toEqual([big]);
    socket.deliver({ type: FrameType.Open, flags: 0, channel: 4, payload: new Uint8Array([1, 0, 0, 4, 0, 0]) });
    expect(socket.frames().map((f) => f.type)).toEqual([FrameType.Pong, FrameType.OpenAck]);
  });

  it("closes on protocol errors and on a silent peer", () => {
    const a = setup();
    a.socket.open();
    a.socket.onmessage?.({ data: new Uint8Array([0, 0, 0, 3, 42, 0, 0]).buffer } as MessageEvent);
    expect(a.status.at(-1)).toMatch(/^closed:protocol error/);
    expect(a.socket.closed).toBe(true);

    const b = setup();
    b.socket.open();
    b.advance(PING_INTERVAL_MS);
    expect(b.socket.frames().map((f) => f.type)).toEqual([FrameType.Ping]);
    b.advance(30_000);
    expect(b.status.at(-1)).toBe("closed:peer stopped responding");
  });

  it("routes PTY channels by label and leaves their credit to the consumer", () => {
    const { socket, got, chan, chanData, link } = setup();
    socket.open();
    const label = new TextEncoder().encode("01JF0000000000000000000000");
    const open = new Uint8Array(6 + label.length);
    open.set([2, 0, 0, 4, 0, 0]); // Priority::Pty, 256 KiB window
    open.set(label, 6);
    socket.deliver({ type: FrameType.Open, flags: 0, channel: 2, payload: open });
    expect(chan).toEqual(["open:01JF0000000000000000000000"]);
    // 130 KiB of output: more than half the window, but nothing is credited until consumed.
    const out = new Uint8Array(MAX_PAYLOAD).fill(7);
    const frames: Frame[] = [];
    for (let i = 0; i < 8; i++) frames.push({ type: FrameType.Data, flags: FLAG_FIN, channel: 2, payload: out });
    socket.deliver(...frames);
    expect(got).toEqual([]);
    expect(chanData.length).toBe(8);
    expect(socket.frames().filter((f) => f.type === FrameType.Window)).toEqual([]);
    link.consumed("01JF0000000000000000000000", 8 * MAX_PAYLOAD);
    const windows = socket.frames().filter((f) => f.type === FrameType.Window);
    expect(windows.length).toBe(1);
    expect(windows[0]!.channel).toBe(2);
    // Input goes out on the channel; closing detaches.
    link.sendOn("01JF0000000000000000000000", new Uint8Array([0, 104, 105]));
    expect(socket.frames().at(-1)).toEqual({ type: FrameType.Data, flags: FLAG_FIN, channel: 2, payload: new Uint8Array([0, 104, 105]) });
    link.closeChannel("01JF0000000000000000000000");
    expect(socket.frames().at(-1)!.type).toBe(FrameType.Close);
    link.sendOn("01JF0000000000000000000000", new Uint8Array([0]));
    expect(socket.frames().at(-1)!.type).toBe(FrameType.Close);
  });

  it("reports raw channels closed by the daemon or by the connection ending", () => {
    const { socket, chan, link } = setup();
    socket.open();
    const mk = (n: number, l: string) => {
      const label = new TextEncoder().encode(l);
      const p = new Uint8Array(6 + label.length);
      p.set([2, 0, 0, 4, 0, 0]);
      p.set(label, 6);
      return { type: FrameType.Open, flags: 0, channel: n, payload: p };
    };
    socket.deliver(mk(2, "a"), mk(4, "b"));
    socket.deliver({ type: FrameType.Close, flags: 0, channel: 2, payload: new Uint8Array(0) });
    expect(chan).toEqual(["open:a", "open:b", "closed:a"]);
    link.close();
    expect(chan).toEqual(["open:a", "open:b", "closed:a", "closed:b"]);
  });

  it("uploads on a bulk channel after OPEN_ACK and resolves with the daemon's reply", () => {
    const { socket, link } = setup();
    socket.open();
    const outcomes: unknown[] = [];
    const data = new Uint8Array(70_000).fill(7);
    link.upload({ mime: "text/plain", size: data.length, sha256: "ab".repeat(32) }, data, (r) => outcomes.push(r));
    const opened = socket.frames().filter((f) => f.type === FrameType.Open);
    expect(opened).toHaveLength(1);
    const ch = opened[0]!.channel;
    expect(ch % 2).toBe(1);
    expect(JSON.parse(new TextDecoder().decode(opened[0]!.payload.subarray(6)))).toEqual({ mime: "text/plain", size: 70_000, sha256: "ab".repeat(32) });
    expect(socket.frames().some((f) => f.type === FrameType.Data && f.channel === ch)).toBe(false);
    socket.deliver({ type: FrameType.OpenAck, flags: 0, channel: ch, payload: new Uint8Array(0) });
    const sent = socket
      .frames()
      .filter((f) => f.type === FrameType.Data && f.channel === ch)
      .reduce((n, f) => n + f.payload.length, 0);
    expect(sent).toBe(70_000);
    const reply = encodePayload({ type: "ok", id: 0, result: { type: "blob", blob: { sha256: "ab".repeat(32), size: 70_000 } } } as never);
    socket.deliver({ type: FrameType.Data, flags: FLAG_FIN, channel: ch, payload: reply });
    expect(outcomes).toEqual([{ ok: true, payload: reply }]);
  });

  it("fails an upload the daemon closes without a reply, and all uploads on disconnect", () => {
    const { socket, link } = setup();
    socket.open();
    const outcomes: { ok: boolean }[] = [];
    link.upload({ mime: "a/b", size: 1, sha256: "00".repeat(32) }, new Uint8Array(1), (r) => outcomes.push(r));
    link.upload({ mime: "a/b", size: 1, sha256: "11".repeat(32) }, new Uint8Array(1), (r) => outcomes.push(r));
    const [a] = socket.frames().filter((f) => f.type === FrameType.Open);
    socket.deliver({ type: FrameType.Close, flags: 0, channel: a!.channel, payload: new Uint8Array(0) });
    expect(outcomes).toEqual([{ ok: false, reason: expect.any(String) }]);
    link.close();
    expect(outcomes).toHaveLength(2);
    expect(outcomes[1]!.ok).toBe(false);
  });

  it("speaks the channel plan: offers channels.v1, calls on 1 once opened, secrets on 0", () => {
    const { socket, link, got } = setup();
    socket.open();
    const hello: ClientMsg = {
      type: "hello",
      proto_min: 1,
      proto_max: 1,
      client_version: "0",
      caps: [],
      device: { name: "b", kind: "web", platform: "web" },
    };
    link.sendMsg(hello);
    const call = (id: number, rpc: Rpc): ClientMsg => ({ type: "call", id, rpc });
    // Before the daemon opened channel 1, calls go on 0.
    link.sendMsg(call(1, { type: "harness.list" }));
    const label = (s: string, prio: number) => {
      const l = new TextEncoder().encode(s);
      const p = new Uint8Array(6 + l.length);
      p[0] = prio;
      new DataView(p.buffer).setUint32(2, 256 * 1024);
      p.set(l, 6);
      return p;
    };
    // The daemon opens 1 and 2 and sends at once (no OPEN_ACK round trip).
    socket.deliver(
      { type: FrameType.Open, flags: 0, channel: 1, payload: label("tandem.control", 0) },
      { type: FrameType.Open, flags: 0, channel: 2, payload: label("tandem.events", 1) },
      { type: FrameType.Data, flags: FLAG_FIN, channel: 2, payload: new Uint8Array([0, 123, 125]) },
    );
    expect(got).toEqual([new Uint8Array([0, 123, 125])]);
    link.sendMsg(call(2, { type: "harness.list" }));
    link.sendMsg(call(3, { type: "mcp.secret_set", name: "k", value: "v" }));
    const data = socket.frames().filter((f) => f.type === FrameType.Data);
    const decode = (f: Frame) => JSON.parse(new TextDecoder().decode(f.payload.subarray(1)));
    expect(data.map((f) => f.channel)).toEqual([0, 0, 1, 0]);
    expect(decode(data[0]!).caps).toEqual(["channels.v1", "zstd"]);
    expect(decode(data[2]!).id).toBe(2);
    expect(decode(data[3]!).rpc.type).toBe("mcp.secret_set");
    // The reserved channels were acknowledged by the mux itself.
    expect(socket.frames().filter((f) => f.type === FrameType.OpenAck).map((f) => f.channel)).toEqual([1, 2]);
  });
});
