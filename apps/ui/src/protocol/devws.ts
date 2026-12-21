import { encodeFrame, FrameReader } from "./frame";
import type { ClientMsg, UploadRequest } from "../gen/proto";
import { encodePayload } from "./codec";
import { CONTROL_CHANNEL, CONTROL_LABEL, MuxClient, PRIORITY_BULK, PRIORITY_PTY, RESERVED_CONTROL } from "./mux";
import { isChannelZero } from "./secret-rpcs";
import { FrameInflater } from "./zstd";

/** L2 caps this link adds to the `Hello` it carries (`zstd`: daemon-to-client, see zstd.ts). */
export const LINK_CAPS: readonly string[] = ["channels.v1", "zstd"];

/** Upload DATA is sent in messages of this size (the mux splits them into 16 KiB frames). */
export const UPLOAD_CHUNK = 64 * 1024;

/** The daemon's one reply on an upload channel (an encoded ServerMsg), or why there is none. */
export type UploadOutcome = { ok: true; payload: Uint8Array } | { ok: false; reason: string };

/** The subset of WebSocket the link uses, so tests can drive it without a server. */
export interface SocketLike {
  binaryType: BinaryType;
  readonly readyState: number;
  onopen: ((ev: Event) => unknown) | null;
  onmessage: ((ev: MessageEvent) => unknown) | null;
  onclose: ((ev: CloseEvent) => unknown) | null;
  onerror: ((ev: Event) => unknown) | null;
  send(data: string | ArrayBufferView | ArrayBuffer): void;
  close(code?: number, reason?: string): void;
}

export interface LinkHandlers {
  /** A complete L3 payload from any channel. */
  payload(bytes: Uint8Array): void;
  open(): void;
  closed(reason: string): void;
  rtt?(millis: number): void;
  /**
   * Byte-stream channels the daemon opens (PTY views, SPEC §8), keyed by their label (a proto
   * `ChannelId`). Their messages keep their credit until `consumed` is called, so the receiving
   * renderer, not this link, sets the pace.
   */
  channelOpened?(label: string): void;
  channelData?(label: string, bytes: Uint8Array): void;
  channelClosed?(label: string): void;
}

export interface LinkClock {
  now(): number;
  every(ms: number, fn: () => void): () => void;
}

const realClock: LinkClock = {
  now: () => Date.now(),
  every: (ms, fn) => {
    const h = setInterval(fn, ms);
    return () => clearInterval(h);
  },
};

/**
 * Dev-only loopback WebSocket transport (SPEC §3 L0): binary messages carry the L2 byte stream,
 * and the bearer token goes first as a text message (`DevWsListener` in tandem-wire). The link
 * speaks the M5 channel plan: it adds `channels.v1` and `zstd` to the `Hello`, sends calls on channel 1 once
 * the daemon opened `tandem.control` (secret-class calls, `CHANNEL_ZERO_RPCS`, stay on 0), and
 * every L3 channel's payloads join one stream (replies are matched by id, whatever channel they
 * arrive on; every other ServerMsg names its own thread).
 */
export class DevWsLink {
  readonly #socket: SocketLike;
  readonly #mux: MuxClient;
  readonly #reader = new FrameReader();
  readonly #stopTick: () => void;
  /** Raw channels by mux number ↔ label. */
  readonly #raw = new Map<number, string>();
  readonly #byLabel = new Map<string, number>();
  readonly #uploads = new Map<number, (r: UploadOutcome) => void>();
  #closed = false;
  /** The daemon opened `tandem.control`: non-secret calls go on channel 1. */
  #plan = false;

  constructor(
    url: string,
    token: string,
    readonly handlers: LinkHandlers,
    makeSocket: (url: string) => SocketLike = (u) => new WebSocket(u),
    readonly clock: LinkClock = realClock,
    /** L2 caps to offer; `[]` speaks as a pre-M5 client (everything on channel 0). */
    readonly caps: readonly string[] = LINK_CAPS,
  ) {
    this.#mux = new MuxClient(clock.now(), caps.includes("zstd") ? new FrameInflater() : null);
    this.#socket = makeSocket(url);
    this.#socket.binaryType = "arraybuffer";
    this.#socket.onopen = () => {
      this.#socket.send(token);
      handlers.open();
      this.#drain();
    };
    this.#socket.onmessage = (ev) => {
      if (!(ev.data instanceof ArrayBuffer)) return this.#finish("unexpected text message");
      try {
        for (const f of this.#reader.push(new Uint8Array(ev.data))) this.#mux.handleFrame(f, clock.now());
        this.#drain();
      } catch (e) {
        this.#finish(`protocol error: ${(e as Error).message}`);
      }
    };
    this.#socket.onclose = (ev) => this.#finish(ev.reason || `socket closed (${ev.code})`);
    this.#socket.onerror = () => this.#finish("socket error");
    this.#stopTick = clock.every(1000, () => {
      this.#mux.onTick(clock.now());
      this.#drain();
    });
  }

  /** Sends an already-encoded payload on channel 0 (no classification). */
  send(payload: Uint8Array): void {
    if (this.#closed) return;
    this.#mux.send(CONTROL_CHANNEL, payload);
    this.#drain();
  }

  /** Sends one message on the channel the plan gives it, adding this link's caps to a `Hello`. */
  sendMsg(msg: ClientMsg): void {
    if (this.#closed) return;
    if (msg.type === "hello") {
      const caps = [...msg.caps];
      for (const c of this.caps) if (!caps.includes(c)) caps.push(c);
      this.#mux.send(CONTROL_CHANNEL, encodePayload({ ...msg, caps }));
    } else {
      const channel = this.#plan && !isChannelZero(msg.rpc) ? RESERVED_CONTROL : CONTROL_CHANNEL;
      this.#mux.send(channel, encodePayload(msg));
    }
    this.#drain();
  }

  close(): void {
    this.#finish("closed by client");
  }

  /** Sends one message on a raw channel. */
  sendOn(label: string, payload: Uint8Array): void {
    const ch = this.#byLabel.get(label);
    if (this.#closed || ch === undefined) return;
    this.#mux.send(ch, payload);
    this.#drain();
  }

  /** Returns credit for bytes the consumer finished with. */
  consumed(label: string, bytes: number): void {
    const ch = this.#byLabel.get(label);
    if (this.#closed || ch === undefined) return;
    this.#mux.consumed(ch, bytes);
    this.#drain();
  }

  closeChannel(label: string): void {
    const ch = this.#byLabel.get(label);
    if (ch === undefined) return;
    this.#forget(ch);
    if (this.#closed) return;
    this.#mux.close(ch);
    this.#drain();
  }

  #forget(ch: number): string | undefined {
    const label = this.#raw.get(ch);
    this.#raw.delete(ch);
    if (label !== undefined) this.#byLabel.delete(label);
    return label;
  }

  /**
   * Sends `data` on its own bulk-priority channel (SPEC §3: bulk below control and events), so
   * calls and approvals overtake it. Resolves with the daemon's reply on that channel.
   */
  upload(req: UploadRequest, data: Uint8Array, done: (r: UploadOutcome) => void): void {
    if (this.#closed) return done({ ok: false, reason: "connection closed" });
    const label = new TextEncoder().encode(JSON.stringify(req));
    const channel = this.#mux.open(label, PRIORITY_BULK);
    this.#uploads.set(channel, done);
    for (let off = 0; off < data.length; off += UPLOAD_CHUNK) {
      this.#mux.send(channel, data.subarray(off, Math.min(data.length, off + UPLOAD_CHUNK)));
    }
    this.#drain();
  }

  #drain(): void {
    for (let ev = this.#mux.pollEvent(); ev; ev = this.#mux.pollEvent()) {
      switch (ev.kind) {
        case "message": {
          const label = this.#raw.get(ev.channel);
          if (label !== undefined) {
            this.handlers.channelData?.(label, ev.payload);
            break;
          }
          // Decoding happens synchronously in the worker, so the bytes are processed now.
          this.#mux.consumed(ev.channel, ev.payload.length);
          const upload = this.#uploads.get(ev.channel);
          if (upload) {
            this.#uploads.delete(ev.channel);
            upload({ ok: true, payload: ev.payload });
          } else this.handlers.payload(ev.payload);
          break;
        }
        case "opened":
          this.#mux.accept(ev.channel);
          if (ev.channel === RESERVED_CONTROL && new TextDecoder().decode(ev.label) === CONTROL_LABEL) this.#plan = true;
          if (ev.priority >= PRIORITY_PTY) {
            const label = new TextDecoder().decode(ev.label);
            this.#raw.set(ev.channel, label);
            this.#byLabel.set(label, ev.channel);
            this.handlers.channelOpened?.(label);
          }
          break;
        case "goaway":
          if (ev.payload.length > 0) this.handlers.payload(ev.payload);
          break;
        case "rtt":
          this.handlers.rtt?.(ev.millis);
          break;
        case "peer_dead":
          return this.#finish("peer stopped responding");
        case "closed": {
          const label = this.#forget(ev.channel);
          if (label !== undefined) this.handlers.channelClosed?.(label);
          const upload = this.#uploads.get(ev.channel);
          this.#uploads.delete(ev.channel);
          upload?.({ ok: false, reason: "the daemon refused the upload" });
          break;
        }
        case "accepted":
          break;
      }
    }
    if (this.#closed || this.#socket.readyState !== 1) return;
    for (let f = this.#mux.pollTransmit(); f; f = this.#mux.pollTransmit()) this.#socket.send(encodeFrame(f));
  }

  #finish(reason: string): void {
    if (this.#closed) return;
    this.#closed = true;
    this.#stopTick();
    for (const label of this.#byLabel.keys()) this.handlers.channelClosed?.(label);
    this.#raw.clear();
    this.#byLabel.clear();
    for (const done of this.#uploads.values()) done({ ok: false, reason });
    this.#uploads.clear();
    try {
      this.#socket.close(1000);
    } catch {
      // already closing
    }
    this.handlers.closed(reason);
  }
}
