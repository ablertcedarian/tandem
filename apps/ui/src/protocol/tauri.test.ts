import { describe, expect, it } from "vitest";
import { packBatch, unpackBatch } from "./batch";
import { decodePayload, encodePayload } from "./codec";
import { type BatchSink, type ChannelLike, connectDesktop, fingerprintsMatch, type PromptView, subscribePrompts, type TauriApi } from "./tauri";

class FakeTauri implements TauriApi {
  calls: { cmd: string; args: unknown; headers?: Record<string, string> }[] = [];
  channels: ChannelLike<unknown>[] = [];
  replies = new Map<string, unknown>();
  invoke<R>(cmd: string, args?: unknown, options?: { headers: Record<string, string> }): Promise<R> {
    this.calls.push({ cmd, args, headers: options?.headers });
    return Promise.resolve(this.replies.get(cmd) as R);
  }
  channel<T>(): ChannelLike<T> {
    const ch: ChannelLike<T> = { onmessage: () => {} };
    this.channels.push(ch as ChannelLike<unknown>);
    return ch;
  }
}

function sink() {
  const log: string[] = [];
  const buffers: ArrayBuffer[] = [];
  const s: BatchSink = {
    ingestPacked: (env, buf) => {
      log.push(`batch:${env}`);
      buffers.push(buf);
    },
    status: (env, st, reason) => log.push(`status:${env}:${st}${reason ? `:${reason}` : ""}`),
    rtt: (env, ms) => log.push(`rtt:${env}:${ms}`),
    channelEvent: (env, label, data) => log.push(`chan:${env}:${label}:${data ? Array.from(data).join(",") : "closed"}`),
    bindChannel: (env, label, _sink, backend) => {
      log.push(`bind:${env}:${label}`);
      return backend;
    },
  };
  return { s, log, buffers };
}

describe("packed frame batches", () => {
  it("round-trips and splits without copying", () => {
    const ps = [new Uint8Array([1, 2, 3]), new Uint8Array(0), new Uint8Array(70_000).fill(9)];
    const buf = packBatch(ps);
    const back = unpackBatch(buf);
    expect(back.map((b) => b.length)).toEqual([3, 0, 70_000]);
    expect(back[0]!.buffer).toBe(buf);
    expect(Array.from(back[0]!)).toEqual([1, 2, 3]);
  });

  it("rejects truncated or padded buffers", () => {
    const buf = packBatch([new Uint8Array([1, 2])]);
    expect(() => unpackBatch(buf.slice(0, buf.byteLength - 1))).toThrow();
    const padded = new Uint8Array(buf.byteLength + 1);
    padded.set(new Uint8Array(buf));
    expect(() => unpackBatch(padded.buffer)).toThrow();
    expect(() => unpackBatch(new ArrayBuffer(2))).toThrow();
  });

  it("matches the Rust layout (tandem_client::link::pack_batch)", () => {
    // u32 count = 2, then [u32 len=1, 0x61], [u32 len=0]
    const rust = new Uint8Array([2, 0, 0, 0, 1, 0, 0, 0, 0x61, 0, 0, 0, 0]);
    const out = unpackBatch(rust.buffer);
    expect(out.length).toBe(2);
    expect(out[0]![0]).toBe(0x61);
    expect(out[1]!.length).toBe(0);
  });
});

describe("desktop transport", () => {
  it("connects through env_connect and forwards batches and states in order", () => {
    const t = new FakeTauri();
    const { s, log, buffers } = sink();
    connectDesktop(t, s, "e1", { kind: "ssh", alias: "devbox" });
    expect(t.calls[0]!.cmd).toBe("env_connect");
    const args = t.calls[0]!.args as { envId: string; target: unknown };
    expect(args.envId).toBe("e1");
    expect(args.target).toEqual({ kind: "ssh", alias: "devbox" });
    const [onBatch, onStatus] = t.channels;
    onStatus!.onmessage({ type: "progress", progress: { step: "resolving" } });
    onStatus!.onmessage({ type: "open" });
    const buf = packBatch([new Uint8Array([0, 123])]);
    onBatch!.onmessage(buf);
    onStatus!.onmessage({ type: "rtt", millis: 7 });
    onStatus!.onmessage({ type: "closed", reason: "daemon closed the connection" });
    // Late messages after close are ignored.
    onBatch!.onmessage(packBatch([]));
    expect(log).toEqual(["status:e1:connecting", "status:e1:open", "batch:e1", "rtt:e1:7", "status:e1:closed:daemon closed the connection"]);
    expect(buffers[0]).toBe(buf);
  });

  it("sends raw L3 payloads with the env header and decodes upload replies", async () => {
    const t = new FakeTauri();
    const { s } = sink();
    const link = connectDesktop(t, s, "e2", { kind: "local" });
    link.send({ type: "call", id: 4, rpc: { type: "harness.list" } } as never);
    const send = t.calls.find((c) => c.cmd === "env_send")!;
    expect(send.headers).toEqual({ "tandem-env": "e2" });
    expect(decodePayload(send.args as Uint8Array)).toMatchObject({ type: "call", id: 4 } as never);
    const blob = { sha256: "ab".repeat(32), size: 3, mime: "text/plain" };
    const reply = encodePayload({ type: "ok", id: 0, result: { type: "blob", blob } } as never);
    t.replies.set("env_upload", reply.slice().buffer);
    const got = await link.upload!({ mime: "text/plain", size: 3, sha256: "ab".repeat(32) }, new Uint8Array([1, 2, 3]));
    expect(got).toEqual(blob);
    const up = t.calls.find((c) => c.cmd === "env_upload")!;
    expect(JSON.parse(up.headers!["tandem-upload"]!)).toMatchObject({ size: 3 });
    link.close();
    expect(t.calls.at(-1)!.cmd).toBe("env_disconnect");
    link.send({ type: "call", id: 5, rpc: { type: "harness.list" } } as never);
    expect(t.calls.filter((c) => c.cmd === "env_send").length).toBe(1);
  });

  it("routes PTY channel bytes apart from batches and sends input, credit and detach back", () => {
    const t = new FakeTauri();
    const { s, log } = sink();
    const link = connectDesktop(t, s, "e4", { kind: "local" });
    const onChan = t.channels[2]!;
    // u8 kind | u32 LE label length | label | data (Rust `commands::chan::encode`).
    const ev = (kind: number, label: string, data: number[] = []) => {
      const l = new TextEncoder().encode(label);
      const out = new Uint8Array(5 + l.length + data.length);
      out[0] = kind;
      new DataView(out.buffer).setUint32(1, l.length, true);
      out.set(l, 5);
      out.set(data, 5 + l.length);
      return out.buffer;
    };
    onChan.onmessage(ev(0, "7"));
    onChan.onmessage(ev(1, "7", [27, 65]));
    onChan.onmessage(ev(2, "7"));
    expect(log.filter((l) => l.startsWith("chan:"))).toEqual(["chan:e4:7:27,65", "chan:e4:7:closed"]);
    const h = link.channel!("7", { data: () => {}, closed: () => {} });
    h.send(new Uint8Array([108, 115]));
    h.ack(2);
    h.close();
    const send = t.calls.find((c) => c.cmd === "env_chan_send")!;
    expect(send.headers).toEqual({ "tandem-env": "e4", "tandem-label": "7" });
    expect(t.calls.find((c) => c.cmd === "env_chan_ack")!.args).toEqual({ envId: "e4", label: "7", bytes: 2 });
    expect(t.calls.find((c) => c.cmd === "env_chan_close")!.args).toEqual({ envId: "e4", label: "7" });
  });

  it("reports a failed env_connect as closed", async () => {
    const t = new FakeTauri();
    t.invoke = (cmd: string) => (cmd === "env_connect" ? Promise.reject(new Error("bad alias")) : Promise.resolve(undefined as never));
    const { s, log } = sink();
    connectDesktop(t, s, "e3", { kind: "ssh", alias: "-oProxyCommand=x" });
    await Promise.resolve();
    await Promise.resolve();
    expect(log.at(-1)).toBe("status:e3:closed:Error: bad alias");
  });
});

describe("fingerprint compare", () => {
  it("normalizes what users paste", () => {
    const fp = "SHA256:Ab12+cd/EF34";
    expect(fingerprintsMatch(fp, "SHA256:Ab12+cd/EF34")).toBe(true);
    expect(fingerprintsMatch(fp, "  Ab12+cd/EF34= ")).toBe(true);
    expect(fingerprintsMatch(fp, "Ab12+cd/EF35")).toBe(false);
    expect(fingerprintsMatch(fp, "ab12+cd/ef34")).toBe(false);
    expect(fingerprintsMatch(null, "x")).toBe(false);
    expect(fingerprintsMatch("SHA256:", "")).toBe(false);
  });
});

describe("askpass prompt channel", () => {
  it("splits prompts from withdrawals", () => {
    const t = new FakeTauri();
    const shown: PromptView[] = [];
    const gone: number[] = [];
    subscribePrompts(t, (p) => shown.push(p), (id) => gone.push(id));
    expect(t.calls[0]!.cmd).toBe("prompts_subscribe");
    const ch = t.channels[0]!;
    ch.onmessage({ type: "prompt", id: 7, host: "devbox", kind: { type: "notice" }, text: "Confirm user presence", rememberable: false });
    ch.onmessage({ type: "withdrawn", id: 7 });
    expect(shown).toEqual([{ id: 7, host: "devbox", kind: { type: "notice" }, text: "Confirm user presence", rememberable: false }]);
    expect(gone).toEqual([7]);
  });
});
