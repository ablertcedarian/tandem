import { FLAG_COMPRESSED, FLAG_FIN, type Frame, FrameError, FrameType, MAX_PAYLOAD } from "./frame";
import type { FrameInflater } from "./zstd";

/**
 * Client side of the L2 multiplexer, sans-IO like crates/tandem-mux/src/mux.rs: frames go in
 * through `handleFrame`, frames to write come out of `pollTransmit`, time is passed in. It covers
 * what a browser dev client needs: fragmentation, per-channel credits, PING/PONG and dead-peer
 * detection, accepting daemon-opened channels and GOAWAY.
 *
 * M5 channel plan (docs/M5-INTERFACES.md §1): channels 1 (`tandem.control`) and 2
 * (`tandem.events`) are the daemon's when `channels.v1` was agreed: it opens them right after
 * `Welcome` and may send on them at once (they are accepted here without a round trip). Only 1
 * marks the plan (daemons allocate even numbers); 2 is reserved only right behind it, otherwise it
 * is a pre-M5 daemon's first ordinary channel and waits for `accept`. Client channels start at 3.
 * With `zstd` (an inflater passed in), COMPRESSED frames are decoded before credit and
 * reassembly, as the Rust reader does; without one a COMPRESSED frame is a protocol error.
 */

export const INITIAL_WINDOW = 256 * 1024;
export const PING_INTERVAL_MS = 10_000;
export const DEAD_AFTER_MS = 30_000;
export const CONTROL_CHANNEL = 0;
/** The daemon's reserved channels under `channels.v1` (crates/tandem-mux `RESERVED_*`). */
export const RESERVED_CONTROL = 1;
export const RESERVED_EVENTS = 2;
export const CONTROL_LABEL = "tandem.control";
export const EVENTS_LABEL = "tandem.events";
/** Reassembly cap; a peer that streams a message larger than this is cut off. */
export const MAX_MESSAGE = 64 * 1024 * 1024;

export type MuxEvent =
  | { kind: "opened"; channel: number; label: Uint8Array; priority: number }
  | { kind: "accepted"; channel: number }
  | { kind: "message"; channel: number; payload: Uint8Array }
  | { kind: "closed"; channel: number }
  | { kind: "rtt"; millis: number }
  | { kind: "goaway"; payload: Uint8Array }
  | { kind: "peer_dead" };

export class MuxError extends Error {
  override name = "MuxError";
}

interface Channel {
  /** Bytes we may still send. */
  sendWindow: number;
  /** Bytes the peer may still send us. */
  recvWindow: number;
  /** Consumed bytes not yet returned as credit. */
  unacked: number;
  /** Bytes of delivered messages not yet reported consumed. */
  held: number;
  /** Credit returned on our own for fragments of messages delivered since; repaid from the next consumption. */
  debt: number;
  /** Bytes of the partial message already returned as credit. */
  partialGranted: number;
  fragments: Uint8Array[];
  fragmentBytes: number;
  queue: Frame[];
  /** DATA may flow: always for the control channel and accepted peer channels, after OPEN_ACK for ours. */
  open: boolean;
  priority: number;
  /** One of the channel plan's reserved channels (accepted on arrival). */
  reserved?: boolean;
}

function newChannel(open = true, priority = 0): Channel {
  return {
    priority,
    sendWindow: INITIAL_WINDOW,
    recvWindow: INITIAL_WINDOW,
    unacked: 0,
    held: 0,
    debt: 0,
    partialGranted: 0,
    fragments: [],
    fragmentBytes: 0,
    queue: [],
    open,
  };
}

/** Scheduler priorities, as in crates/tandem-mux/src/frame.rs `Priority`. */
export const PRIORITY_CONTROL = 0;
export const PRIORITY_EVENTS = 1;
export const PRIORITY_PTY = 2;
export const PRIORITY_BULK = 3;

function u32be(v: number): Uint8Array {
  const b = new Uint8Array(4);
  new DataView(b.buffer).setUint32(0, v);
  return b;
}

export class MuxClient {
  readonly #channels = new Map<number, Channel>([[CONTROL_CHANNEL, newChannel()]]);
  readonly #control: Frame[] = [];
  readonly #events: MuxEvent[] = [];
  #nextChannel = 3; // client channels are odd; 1 is the daemon's reserved control channel
  #lastRecv: number;
  #pingNonce = 0;
  #pingOut: { nonce: number; at: number } | null = null;
  #dead = false;
  #goaway = false;

  readonly #inflater: FrameInflater | null;

  constructor(nowMs: number, inflater: FrameInflater | null = null) {
    this.#lastRecv = nowMs;
    this.#inflater = inflater;
  }

  /** Bytes of COMPRESSED frames received (before decoding) and what they decoded to. */
  readonly compressedIn = { wire: 0, plain: 0 };

  /** Opens a client channel (OPEN payload per `OpenParams`: priority, flags, window, label). */
  open(label: Uint8Array, priority = 1, secret = false): number {
    if (this.#goaway) throw new MuxError("connection is going away");
    const channel = this.#nextChannel;
    this.#nextChannel += 2;
    this.#channels.set(channel, newChannel(false, priority));
    const p = new Uint8Array(6 + label.length);
    p[0] = priority;
    p[1] = secret ? 1 : 0;
    p.set(u32be(INITIAL_WINDOW), 2);
    p.set(label, 6);
    this.#control.push({ type: FrameType.Open, flags: 0, channel, payload: p });
    return channel;
  }

  /** Queues one message, split into DATA frames of at most 16 KiB with FIN on the last. */
  send(channel: number, payload: Uint8Array): void {
    const ch = this.#channels.get(channel);
    if (!ch) throw new MuxError(`unknown channel ${channel}`);
    let off = 0;
    do {
      const end = Math.min(off + MAX_PAYLOAD, payload.length);
      ch.queue.push({
        type: FrameType.Data,
        flags: end === payload.length ? FLAG_FIN : 0,
        channel,
        payload: payload.subarray(off, end),
      });
      off = end;
    } while (off < payload.length);
  }

  /**
   * Returns credit for processed bytes. WINDOW frames go out in half-window batches so a stream
   * of small events does not answer every message with a frame.
   */
  consumed(channel: number, bytes: number): void {
    const ch = this.#channels.get(channel);
    if (!ch) return;
    const n = Math.min(bytes, ch.held);
    ch.held -= n;
    const repaid = Math.min(n, ch.debt);
    ch.debt -= repaid;
    ch.unacked += n - repaid;
    if (ch.held === 0) this.#grantPartial(ch);
    this.#maybeGrant(channel, ch);
  }

  /**
   * A message larger than the credit left could never complete if its fragments held credit
   * (the daemon stops sending, and nothing is consumed until the message completes), so
   * fragments are credited as they arrive, but only while nothing else on the channel is
   * unconsumed; MAX_MESSAGE bounds the reassembly buffer instead. As crates/tandem-mux
   * `Channel::grant_partial`.
   */
  #grantPartial(ch: Channel): void {
    const ungranted = ch.fragmentBytes - ch.partialGranted;
    if (ungranted <= 0) return;
    ch.partialGranted += ungranted;
    ch.unacked += ungranted;
  }

  #maybeGrant(channel: number, ch: Channel): void {
    if (ch.unacked < INITIAL_WINDOW / 2) return;
    this.#control.push({ type: FrameType.Window, flags: 0, channel, payload: u32be(ch.unacked) });
    ch.recvWindow += ch.unacked;
    ch.unacked = 0;
  }

  close(channel: number): void {
    if (channel === CONTROL_CHANNEL || !this.#channels.delete(channel)) return;
    this.#control.push({ type: FrameType.Close, flags: 0, channel, payload: new Uint8Array(0) });
  }

  handleFrame(f: Frame, nowMs: number): void {
    this.#lastRecv = nowMs;
    switch (f.type) {
      case FrameType.Data:
        return this.#data(f);
      case FrameType.Open: {
        const reserved =
          f.channel === RESERVED_CONTROL ||
          (f.channel === RESERVED_EVENTS && this.#channels.get(RESERVED_CONTROL)?.reserved === true);
        if (reserved ? this.#channels.has(f.channel) : f.channel === CONTROL_CHANNEL || f.channel % 2 === 1) {
          throw new MuxError(`peer used channel number ${f.channel} of the wrong parity`);
        }
        if (f.payload.length < 6) throw new FrameError("malformed Open payload");
        const ch = newChannel(true, f.payload[0] ?? PRIORITY_EVENTS);
        if (reserved) ch.reserved = true;
        ch.sendWindow = new DataView(f.payload.buffer, f.payload.byteOffset, f.payload.length).getUint32(2);
        this.#channels.set(f.channel, ch);
        if (reserved) {
          // Pre-accepted: the daemon may already be sending on it.
          this.#control.push({ type: FrameType.OpenAck, flags: 0, channel: f.channel, payload: new Uint8Array(0) });
        }
        this.#events.push({ kind: "opened", channel: f.channel, label: f.payload.subarray(6), priority: f.payload[0]! });
        return;
      }
      case FrameType.OpenAck: {
        const ch = this.#channels.get(f.channel);
        if (ch) ch.open = true;
        this.#events.push({ kind: "accepted", channel: f.channel });
        return;
      }
      case FrameType.Close:
        // Answer a peer's CLOSE so it can forget the channel too (crates/tandem-mux `on_close`).
        if (this.#channels.delete(f.channel)) {
          this.#control.push({ type: FrameType.Close, flags: 0, channel: f.channel, payload: new Uint8Array(0) });
        }
        this.#events.push({ kind: "closed", channel: f.channel });
        return;
      case FrameType.Window: {
        if (f.payload.length !== 4) throw new FrameError("malformed Window payload");
        const ch = this.#channels.get(f.channel);
        if (ch) ch.sendWindow += new DataView(f.payload.buffer, f.payload.byteOffset, 4).getUint32(0);
        return;
      }
      case FrameType.Ping:
        this.#control.push({ type: FrameType.Pong, flags: 0, channel: 0, payload: f.payload });
        return;
      case FrameType.Pong: {
        if (f.payload.length !== 8 || !this.#pingOut) return;
        const nonce = new DataView(f.payload.buffer, f.payload.byteOffset, 8).getBigUint64(0);
        if (nonce === BigInt(this.#pingOut.nonce)) {
          this.#events.push({ kind: "rtt", millis: nowMs - this.#pingOut.at });
          this.#pingOut = null;
        }
        return;
      }
      case FrameType.Goaway:
        this.#goaway = true;
        this.#events.push({ kind: "goaway", payload: f.payload });
        return;
    }
  }

  /** Accepts a daemon-opened channel (reserved channels were accepted on arrival). */
  accept(channel: number): void {
    const ch = this.#channels.get(channel);
    if (!ch) throw new MuxError(`unknown channel ${channel}`);
    if (ch.reserved) return;
    this.#control.push({ type: FrameType.OpenAck, flags: 0, channel, payload: new Uint8Array(0) });
  }

  pollEvent(): MuxEvent | undefined {
    return this.#events.shift();
  }

  /**
   * Control frames first, then DATA by channel priority (control channel, then bulk uploads
   * last) while credit lasts, so an upload never delays a call or an approval answer.
   */
  pollTransmit(): Frame | undefined {
    const c = this.#control.shift();
    if (c) return c;
    let best: Channel | undefined;
    for (const ch of this.#channels.values()) {
      const next = ch.queue[0];
      if (!ch.open || !next || next.payload.length > ch.sendWindow) continue;
      if (!best || ch.priority < best.priority) best = ch;
    }
    if (!best) return undefined;
    const next = best.queue.shift()!;
    best.sendWindow -= next.payload.length;
    return next;
  }

  /** Whether `channel` exists and may carry DATA. */
  isOpen(channel: number): boolean {
    return this.#channels.get(channel)?.open ?? false;
  }

  /** Bytes queued on a channel and not yet handed out by `pollTransmit`. */
  queuedBytes(channel: number): number {
    return this.#channels.get(channel)?.queue.reduce((n, f) => n + f.payload.length, 0) ?? 0;
  }


  /** Sends a PING after an idle interval and reports a dead peer once. */
  onTick(nowMs: number): void {
    if (this.#dead) return;
    const idle = nowMs - this.#lastRecv;
    if (idle >= DEAD_AFTER_MS) {
      this.#dead = true;
      this.#events.push({ kind: "peer_dead" });
      return;
    }
    if (idle >= PING_INTERVAL_MS && !this.#pingOut) {
      const nonce = ++this.#pingNonce;
      const p = new Uint8Array(8);
      new DataView(p.buffer).setBigUint64(0, BigInt(nonce));
      this.#pingOut = { nonce, at: nowMs };
      this.#control.push({ type: FrameType.Ping, flags: 0, channel: 0, payload: p });
    }
  }

  #data(f: Frame): void {
    if (f.flags & FLAG_COMPRESSED) {
      if (!this.#inflater) throw new MuxError("compressed frame on a connection without zstd");
      if (f.channel === CONTROL_CHANNEL) throw new MuxError("compressed frame on the secret channel");
      let plain: Uint8Array;
      try {
        plain = this.#inflater.inflate(f.payload, MAX_PAYLOAD);
      } catch (e) {
        throw new MuxError(`zstd: ${(e as Error).message}`);
      }
      this.compressedIn.wire += f.payload.length;
      this.compressedIn.plain += plain.length;
      f = { ...f, flags: f.flags & ~FLAG_COMPRESSED, payload: plain };
    }
    const ch = this.#channels.get(f.channel);
    if (!ch) throw new MuxError(`unknown channel ${f.channel}`);
    ch.recvWindow -= f.payload.length;
    if (ch.recvWindow < 0) throw new MuxError(`peer exceeded its credit on channel ${f.channel}`);
    ch.fragmentBytes += f.payload.length;
    if (ch.fragmentBytes > MAX_MESSAGE) throw new MuxError(`message on channel ${f.channel} is too large`);
    if (!(f.flags & FLAG_FIN)) {
      ch.fragments.push(f.payload);
      if (ch.held === 0) this.#grantPartial(ch);
      this.#maybeGrant(f.channel, ch);
      return;
    }
    let payload = f.payload;
    if (ch.fragments.length > 0) {
      ch.fragments.push(f.payload);
      payload = new Uint8Array(ch.fragmentBytes);
      let o = 0;
      for (const part of ch.fragments) {
        payload.set(part, o);
        o += part.length;
      }
      ch.fragments = [];
    }
    ch.fragmentBytes = 0;
    ch.debt += ch.partialGranted;
    ch.partialGranted = 0;
    ch.held += payload.length;
    this.#events.push({ kind: "message", channel: f.channel, payload });
  }
}
