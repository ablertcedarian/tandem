import { batch } from "solid-js";
import type { BlobRef, ClientMsg, RouteHint, ServerMsg, UploadRequest } from "../gen/proto";
import { packBatch } from "./batch";
import { encodePayload } from "./codec";
import { DevWsLink } from "./devws";
import { perfSink, scanTextStamps } from "./perf";
import { FrameScheduler } from "./scheduler";
import { connectDesktop, type TauriApi } from "./tauri";
import type { FromWorker, LinkStatus, ToWorker } from "./worker-protocol";

/** Receives one raw channel's messages (a PTY view, SPEC §8). */
export interface ChannelSink {
  data(bytes: Uint8Array): void;
  closed(): void;
}

/** Sends on, and returns credit for, one raw channel. */
export interface ChannelHandle {
  send(bytes: Uint8Array): void;
  /** Credit for bytes the sink finished processing (the render window). */
  ack(bytes: number): void;
  /** Detaches (closes the channel). */
  close(): void;
}

/** How a bound raw channel's input, credit and detach reach its transport. */
export type ChannelBackend = ChannelHandle;

/** What an environment store needs from a connection, whatever carries it. */
export interface Link {
  send(msg: ClientMsg): void;
  close(): void;
  /** Binds a daemon-opened raw channel by its label; absent on transports without channels. */
  channel?(label: string, sink: ChannelSink): ChannelHandle;
  /** Sends a large attachment on a bulk upload channel; links without one only take inline `blob.put`. */
  upload?(req: UploadRequest, data: Uint8Array): Promise<BlobRef>;
}

/** Messages that arrived on a channel before anyone bound it are kept up to this many bytes. */
const UNBOUND_LIMIT = 4 * 1024 * 1024;

type Unbound = { chunks: Uint8Array[]; bytes: number; closed: boolean };

export interface LinkEvents {
  /** Decoded messages, called inside one `batch()` per animation frame. */
  messages(msgs: ServerMsg[], receivedMs: number): void;
  status(status: LinkStatus, reason?: string): void;
  rtt?(millis: number): void;
  decodeError?(message: string): void;
}

type Pending = { env: string; msgs: ServerMsg[]; receivedMs: number };

/**
 * Main-thread side of the decode worker. One worker serves every environment; one frame
 * scheduler applies all of their batches together.
 */
export class DecodeBridge {
  readonly #worker: Worker;
  readonly #envs = new Map<string, LinkEvents>();
  readonly #sinks = new Map<string, Map<string, ChannelSink>>();
  readonly #unbound = new Map<string, Map<string, Unbound>>();
  readonly #uploads = new Map<number, { resolve(b: BlobRef): void; reject(e: Error): void }>();
  #uploadSeq = 0;
  readonly #scheduler = new FrameScheduler<Pending>((items) => {
    batch(() => {
      for (const p of items) this.#envs.get(p.env)?.messages(p.msgs, p.receivedMs);
    });
  });

  constructor(worker?: Worker) {
    this.#worker =
      worker ?? new Worker(new URL("./decode.worker.ts", import.meta.url), { type: "module", name: "tandem-decode" });
    this.#worker.onmessage = (ev: MessageEvent<FromWorker>) => this.#receive(ev.data);
    if (perfSink()) this.#post({ t: "perf" });
  }

  register(env: string, events: LinkEvents): void {
    this.#envs.set(env, events);
  }

  /** Dev transport: the worker opens the WebSocket. */
  connectDev(env: string, url: string, token: string): Link {
    this.#post({ t: "connect", env, url, token });
    return {
      send: (msg) => this.#post({ t: "send", env, msg }),
      close: () => this.#post({ t: "disconnect", env }),
      channel: (label, sink) =>
        this.bindChannel(env, label, sink, {
          send: (bytes) => {
            const data = bytes.slice().buffer;
            this.#worker.postMessage({ t: "chan_send", env, label, data } satisfies ToWorker, [data]);
          },
          ack: (bytes) => this.#post({ t: "chan_ack", env, label, bytes }),
          close: () => this.#post({ t: "chan_close", env, label }),
        }),
      upload: (req, data) =>
        new Promise<BlobRef>((resolve, reject) => {
          const id = ++this.#uploadSeq;
          this.#uploads.set(id, { resolve, reject });
          // Copy so the caller keeps its bytes; the copy's buffer is transferred, not cloned.
          const buf = data.slice().buffer as ArrayBuffer;
          this.#worker.postMessage({ t: "upload", env, id, req, data: buf } satisfies ToWorker, [buf]);
        }),
    };
  }

  /**
   * Binds `sink` to raw channel `label` of `env`; bytes that arrived before it was bound are
   * replayed. `backend` carries input, credit and detach to the transport (the decode worker's
   * dev link, or the desktop shell).
   */
  bindChannel(env: string, label: string, sink: ChannelSink, backend: ChannelBackend): ChannelHandle {
    let sinks = this.#sinks.get(env);
    if (!sinks) this.#sinks.set(env, (sinks = new Map()));
    sinks.set(label, sink);
    const early = this.#unbound.get(env)?.get(label);
    if (early) {
      this.#unbound.get(env)!.delete(label);
      for (const c of early.chunks) sink.data(c);
      if (early.closed) {
        sinks.delete(label);
        sink.closed();
      }
    }
    return {
      send: (bytes) => backend.send(bytes),
      ack: (bytes) => backend.ack(bytes),
      close: () => {
        if (this.#sinks.get(env)?.get(label) === sink) this.#sinks.get(env)!.delete(label);
        backend.close();
      },
    };
  }

  /** Bytes (or, with `null`, the close) of raw channel `label`, from whichever transport. */
  channelEvent(env: string, label: string, data: Uint8Array | null): void {
    const sink = this.#sinks.get(env)?.get(label);
    if (sink) {
      if (data) sink.data(data);
      else {
        this.#sinks.get(env)!.delete(label);
        sink.closed();
      }
      return;
    }
    let unbound = this.#unbound.get(env);
    if (!unbound) this.#unbound.set(env, (unbound = new Map()));
    let u = unbound.get(label);
    if (!u) unbound.set(label, (u = { chunks: [], bytes: 0, closed: false }));
    if (!data) {
      u.closed = true;
      return;
    }
    if (u.bytes + data.length > UNBOUND_LIMIT) {
      // Nobody is coming for it; drop rather than grow. The credit stays withheld, so the
      // daemon stops sending and resyncs whoever binds later.
      return;
    }
    u.chunks.push(data);
    u.bytes += data.length;
  }

  /** Raw L3 payloads from a transport owned elsewhere (Tauri channel, synthetic bench). */
  ingest(env: string, payloads: Uint8Array[]): void {
    const buffers = payloads.map((p) =>
      p.byteOffset === 0 && p.byteLength === p.buffer.byteLength ? (p.buffer as ArrayBuffer) : p.slice().buffer,
    );
    this.#worker.postMessage({ t: "payloads", env, payloads: buffers } satisfies ToWorker, buffers);
  }

  /** One packed frame batch from the desktop shell; the buffer is transferred, not copied. */
  ingestPacked(env: string, buf: ArrayBuffer): void {
    this.#worker.postMessage({ t: "packed", env, buf } satisfies ToWorker, [buf]);
  }

  /** Link state of a transport owned outside the worker, delivered in order with its data. */
  status(env: string, status: LinkStatus, reason?: string): void {
    this.#post({ t: "link_status", env, status, reason });
  }

  rtt(env: string, millis: number): void {
    this.#receive({ t: "rtt", env, millis });
  }

  #post(msg: ToWorker): void {
    this.#worker.postMessage(msg);
  }

  #receive(m: FromWorker): void {
    const env = this.#envs.get(m.env);
    switch (m.t) {
      case "batch": {
        for (const e of m.errors) env?.decodeError?.(e);
        const sink = perfSink();
        if (sink) {
          const at = performance.timeOrigin + performance.now();
          sink.main ??= [];
          for (const msg of m.msgs) if (msg.type === "delta") scanTextStamps(msg.text, at, sink.main);
        }
        if (m.msgs.length > 0) this.#scheduler.push({ env: m.env, msgs: m.msgs, receivedMs: m.receivedMs });
        return;
      }
      case "status":
        // Apply what already arrived before reporting the link state, keeping order.
        this.#scheduler.flush();
        if (m.status === "closed") {
          for (const sink of this.#sinks.get(m.env)?.values() ?? []) sink.closed();
          this.#sinks.delete(m.env);
          this.#unbound.delete(m.env);
        }
        env?.status(m.status, m.reason);
        return;
      case "chan_open":
        return;
      case "chan_data":
        return this.channelEvent(m.env, m.label, new Uint8Array(m.data));
      case "chan_closed":
        return this.channelEvent(m.env, m.label, null);
      case "rtt":
        env?.rtt?.(m.millis);
        return;
      case "upload_done": {
        const p = this.#uploads.get(m.id);
        if (!p) return;
        this.#uploads.delete(m.id);
        if (m.msg?.type === "ok" && m.msg.result.type === "blob") p.resolve(m.msg.result.blob);
        else if (m.msg?.type === "err") p.reject(new Error(m.msg.error.message));
        else p.reject(new Error(m.error ?? "upload failed"));
        return;
      }
      case "perf_arrivals":
        perfSink()?.arrivals.push(...m.arrivals);
        return;
    }
  }
}

let shared: DecodeBridge | undefined;

export function decodeBridge(): DecodeBridge {
  return (shared ??= new DecodeBridge());
}

// ---- M5 clients: relay links (docs/M5-INTERFACES.md §10) ----------------------------------

/**
 * Async key/value storage for a relay transport's long-lived secrets: the device's X25519
 * static key and its `Enrollment` (device psk secret, route grant), per daemon. Values are
 * structured-cloneable, so a non-extractable WebCrypto `CryptoKey` can be stored as is.
 * The web implementation is IndexedDB (`features/join/keystore.ts`); the native apps keep the
 * same records in the platform keychain behind `enrollment_store`/`enrollment_load`.
 */
export interface KeyStore {
  get(key: string): Promise<unknown>;
  put(key: string, value: unknown): Promise<void>;
  delete(key: string): Promise<void>;
}

export type RelaySessionStatus = "connecting" | "open" | "reconnecting" | "closed";

/**
 * The browser relay transport (`crates/tandem-client-wasm`, relay track) as this UI uses it:
 * relay `open` + Noise IKpsk2 + mux inside; whole L3 payloads in, packed frame batches
 * (`tandem_client::link::pack_batch`) out. `RelaySession.fromLink(fragment, keyStore)` builds
 * one from an invite/pairing fragment or, after enrollment, from the stored device keys.
 */
export interface RelaySessionLike {
  connect(): Promise<void>;
  /** One L3 payload including its codec tag; channel 0 vs 1 is decided inside. */
  send(payload: Uint8Array): void;
  onBatch(cb: (packed: Uint8Array) => void): void;
  onStatus(cb: (s: RelaySessionStatus, reason?: string) => void): void;
  /** 6-character SAS of the current handshake (pairing and knock screens). */
  sas(): string;
  /** The route in use or being tried (M5 §15); absent on stand-ins. */
  route?(): RouteHint | undefined;
  close(): void;
}

/** Where `onBatch`/`onStatus` of a relay link are delivered (the decode bridge). */
export interface RelaySink {
  ingestPacked(env: string, buf: ArrayBuffer): void;
  status(env: string, status: LinkStatus, reason?: string): void;
}

/**
 * Wraps a relay session as the `Link` an `Environment` drives. The environment owns retries:
 * when the session reports `reconnecting` or `closed` the link reports `closed` and drops the
 * session; the environment's connector makes a fresh one (new handshake, L3 resume with
 * `Hello{resume}` and op_id re-sends). Relay sessions carry no raw channels or bulk uploads yet,
 * so attachments go inline (`blob.put`) and PTY views are not offered.
 */
export function connectRelaySession(sink: RelaySink, env: string, session: RelaySessionLike, onOpen?: (route?: RouteHint) => void): Link {
  let closed = false;
  const finish = (reason: string) => {
    if (closed) return;
    closed = true;
    sink.status(env, "closed", reason);
    try {
      session.close();
    } catch {
      // Already gone.
    }
  };
  session.onBatch((packed) => {
    if (closed) return;
    const own = packed.byteOffset === 0 && packed.byteLength === packed.buffer.byteLength ? packed : packed.slice();
    sink.ingestPacked(env, own.buffer as ArrayBuffer);
  });
  session.onStatus((s, reason) => {
    if (closed) return;
    if (s === "open") {
      onOpen?.(session.route?.());
      sink.status(env, "open");
    } else if (s === "connecting") sink.status(env, "connecting");
    else finish(reason ?? (s === "reconnecting" ? "relay connection lost" : "relay closed"));
  });
  sink.status(env, "connecting");
  session.connect().catch((e: unknown) => finish(e instanceof Error ? e.message : String(e)));
  return {
    send(msg) {
      if (!closed) session.send(encodePayload(msg));
    },
    close() {
      finish("closed by client");
    },
  };
}

/**
 * A `RelaySessionLike` over the dev WebSocket (`tandemd serve --dev-ws`): the same adapter path
 * as the WASM relay session (whole payloads in, packed batches out, one batch per animation
 * frame), without a relay or Noise. The guest web build uses it in development and in its
 * end-to-end tests until `tandem-client-wasm` lands; `sas()` is a fixed placeholder.
 */
export class DevRelaySession implements RelaySessionLike {
  #link: DevWsLink | null = null;
  #batch: ((packed: Uint8Array) => void) | null = null;
  #status: ((s: RelaySessionStatus, reason?: string) => void) | null = null;
  #queue: Uint8Array[] = [];
  #scheduled = false;

  constructor(
    readonly url: string,
    readonly token: string,
  ) {}

  connect(): Promise<void> {
    this.#status?.("connecting");
    return new Promise((resolve, reject) => {
      let opened = false;
      this.#link = new DevWsLink(this.url, this.token, {
        payload: (bytes) => {
          this.#queue.push(bytes.slice());
          if (this.#scheduled) return;
          this.#scheduled = true;
          const flush = () => {
            this.#scheduled = false;
            const batch = this.#queue.splice(0);
            if (batch.length > 0) this.#batch?.(new Uint8Array(packBatch(batch)));
          };
          if (typeof requestAnimationFrame === "function") requestAnimationFrame(flush);
          else setTimeout(flush, 0);
        },
        open: () => {
          opened = true;
          this.#status?.("open");
          resolve();
        },
        closed: (reason) => {
          this.#status?.("closed", reason);
          if (!opened) reject(new Error(reason));
        },
      });
    });
  }

  send(payload: Uint8Array): void {
    this.#link?.send(payload);
  }

  onBatch(cb: (packed: Uint8Array) => void): void {
    this.#batch = cb;
  }

  onStatus(cb: (s: RelaySessionStatus, reason?: string) => void): void {
    this.#status = cb;
  }

  sas(): string {
    return "DEVWS0";
  }

  close(): void {
    const l = this.#link;
    this.#link = null;
    l?.close();
  }
}

/** What the native relay connector (`relay_env.rs`) connects with. */
export type NativeRelaySource =
  /** A pairing or invite link (`tandem://pair#…`, `tandem://join#…`, `https://…/j#…`): connects as Pending. */
  | { kind: "link"; link: string }
  /** A stored enrollment (keychain), by environment id. */
  | { kind: "enrollment" };

/**
 * A relay connection run by the desktop or phone shell (`relay_env_connect`, Rust
 * `tandem-client::relay`): the same raw IPC boundary as ssh environments (`env_send`,
 * `env_upload`, `env_chan_*`, `env_disconnect` by environment id), so it reuses the desktop
 * link and swaps only the connect command.
 */
export function connectNativeRelay(
  tauri: TauriApi,
  sink: Parameters<typeof connectDesktop>[1],
  env: string,
  source: NativeRelaySource,
  onOpen?: (route?: RouteHint) => void,
): Link {
  const api: TauriApi = {
    ...tauri,
    invoke: <T,>(cmd: string, args?: unknown, options?: { headers: Record<string, string> }) => {
      if (cmd !== "env_connect") return tauri.invoke<T>(cmd, args, options);
      const a = (args ?? {}) as Record<string, unknown>;
      return tauri.invoke<T>("relay_env_connect", { envId: env, source, onBatch: a.onBatch, onStatus: a.onStatus, onChan: a.onChan });
    },
  };
  // The target is unused by relay_env_connect; the source above names the route.
  return connectDesktop(api, sink, env, { kind: "local" }, undefined, onOpen);
}

/** The SAS of a native relay connection's current handshake (pairing/knock screens). */
export function nativeRelaySas(tauri: TauriApi, env: string): Promise<string | null> {
  return tauri.invoke<string | null>("relay_env_sas", { envId: env });
}
