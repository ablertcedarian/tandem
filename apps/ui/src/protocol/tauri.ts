import type { BlobRef, RouteHint, UploadRequest } from "../gen/proto";
import { decodePayload, encodePayload } from "./codec";
import type { ChannelBackend, ChannelHandle, ChannelSink, Link } from "./client";

/**
 * Desktop transport (SPEC §12): the Tauri shell owns ssh / the local socket and the mux
 * (`crates/tandem-client`), and hands this webview **one raw IPC message per frame** holding every
 * L3 payload that arrived in it. Those buffers go straight to the decode Worker (transferred,
 * not copied); sends leave as raw invoke bodies. Hello, resume and backoff stay in the
 * `Environment`, exactly as over the dev WebSocket.
 */

/** Where the shell should connect. */
export type DesktopTarget = { kind: "ssh"; alias: string; remote_home?: string } | { kind: "local" };

/** Connect progress from `tandem_client::env::Progress`. */
export type Progress =
  | { step: "resolving" }
  | { step: "master"; reused: boolean; ms: number }
  | { step: "probing" }
  | { step: "probed"; target: string | null; have: boolean; ms: number }
  | { step: "uploading"; bytes: number }
  | { step: "sent"; sent: number; total: number }
  | { step: "uploaded"; ms: number }
  | { step: "attaching" }
  | { step: "attached"; total_ms: number };

export type StatusEvent =
  | { type: "progress"; progress: Progress }
  /** `route`: remote environments only (`relay_env_connect`), the route this connection took. */
  | { type: "open"; route?: RouteHint }
  | { type: "rtt"; millis: number }
  | { type: "closed"; reason: string };

/** An askpass prompt (`crates/tandem-client/src/askpass.rs`). `text` is remote text: plain text only. */
export interface PromptView {
  id: number;
  host: string;
  kind:
    | { type: "host_key"; fingerprint: string | null; key_type: string | null }
    | { type: "passphrase" }
    | { type: "password" }
    | { type: "code" }
    | { type: "confirm" }
    | { type: "notice" }
    | { type: "other" };
  text: string;
  /** Only for passwords whose prompt names the connection's resolved target (never a bastion). */
  rememberable: boolean;
}

/** What the prompt channel carries (`apps/desktop/src-tauri/src/state.rs` `PromptEvent`). */
export type PromptEvent = ({ type: "prompt" } & PromptView) | { type: "withdrawn"; id: number };

export type PromptAnswer =
  | { type: "secret"; value: string; remember?: boolean }
  | { type: "accept_host_key" }
  | { type: "confirm" }
  | { type: "cancel" };

/** The two Tauri primitives this module needs, injectable so tests run without Tauri. */
export interface ChannelLike<T> {
  onmessage: (msg: T) => void;
}
export interface TauriApi {
  invoke<R>(cmd: string, args?: unknown, options?: { headers: Record<string, string> }): Promise<R>;
  channel<T>(): ChannelLike<T>;
}

/** Sinks the shell's batches and link states go to (the shared `DecodeBridge`). */
export interface BatchSink {
  ingestPacked(env: string, buf: ArrayBuffer): void;
  status(env: string, status: "connecting" | "open" | "closed", reason?: string): void;
  rtt(env: string, millis: number): void;
  /** Raw channel bytes (PTY views), `null` when the daemon closed it. */
  channelEvent(env: string, label: string, data: Uint8Array | null): void;
  bindChannel(env: string, label: string, sink: ChannelSink, backend: ChannelBackend): ChannelHandle;
}

/** Raw-channel event kinds on `onChan` (`apps/desktop/src-tauri/src/commands.rs` `chan`). */
const CHAN_OPENED = 0;
const CHAN_DATA = 1;
const CHAN_CLOSED = 2;

/** Splits one `onChan` message: `u8 kind | u32 LE label length | label | data`. */
const utf8 = new TextDecoder();

export function decodeChanEvent(buf: ArrayBuffer): { kind: number; label: string; data: Uint8Array } | null {
  if (buf.byteLength < 5) return null;
  const view = new DataView(buf);
  const kind = view.getUint8(0);
  const len = view.getUint32(1, true);
  if (5 + len > buf.byteLength) return null;
  const label = utf8.decode(new Uint8Array(buf, 5, len));
  return { kind, label, data: new Uint8Array(buf, 5 + len) };
}

export function isTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

let api: Promise<TauriApi> | undefined;

/** The real Tauri API (loaded lazily so browser builds never touch it). */
export function tauriApi(): Promise<TauriApi> {
  return (api ??= import("@tauri-apps/api/core").then((core) => ({
    invoke: (cmd, args, options) => core.invoke(cmd, args as never, options),
    channel: <T,>() => new core.Channel<T>(),
  })));
}

/**
 * Opens one connection through the shell. Called by the `Environment` for every (re)connect;
 * `onProgress` receives the ssh steps for the connect UI.
 */
export function connectDesktop(
  tauri: TauriApi,
  sink: BatchSink,
  env: string,
  target: DesktopTarget,
  onProgress?: (p: Progress) => void,
  onOpen?: (route?: RouteHint) => void,
): Link {
  let closed = false;
  const onBatch = tauri.channel<ArrayBuffer>();
  onBatch.onmessage = (buf) => {
    if (!closed) sink.ingestPacked(env, buf);
  };
  const onStatus = tauri.channel<StatusEvent>();
  onStatus.onmessage = (s) => {
    if (closed) return;
    switch (s.type) {
      case "progress":
        onProgress?.(s.progress);
        return;
      case "open":
        onOpen?.(s.route);
        sink.status(env, "open");
        return;
      case "rtt":
        sink.rtt(env, s.millis);
        return;
      case "closed":
        closed = true;
        sink.status(env, "closed", s.reason);
        return;
    }
  };
  const onChan = tauri.channel<ArrayBuffer>();
  onChan.onmessage = (buf) => {
    if (closed) return;
    const ev = decodeChanEvent(buf);
    if (!ev) return;
    if (ev.kind === CHAN_DATA) sink.channelEvent(env, ev.label, ev.data);
    else if (ev.kind === CHAN_CLOSED) sink.channelEvent(env, ev.label, null);
    // CHAN_OPENED needs nothing: a view binds by label when its `pty.open` reply names it.
    else if (ev.kind !== CHAN_OPENED) return;
  };
  sink.status(env, "connecting");
  tauri.invoke("env_connect", { envId: env, target, onBatch, onStatus, onChan }).catch((e: unknown) => {
    if (closed) return;
    closed = true;
    sink.status(env, "closed", String(e));
  });
  const headers = { "tandem-env": env };
  return {
    send(msg) {
      if (closed) return;
      tauri.invoke("env_send", encodePayload(msg), { headers }).catch(() => {
        // The status channel reports the end of the connection; a failed send is part of it.
      });
    },
    close() {
      if (closed) return;
      closed = true;
      void tauri.invoke("env_disconnect", { envId: env }).catch(() => {});
      sink.status(env, "closed", "closed by client");
    },
    channel(label: string, chanSink: ChannelSink): ChannelHandle {
      return sink.bindChannel(env, label, chanSink, {
        send(bytes) {
          if (closed) return;
          tauri.invoke("env_chan_send", bytes, { headers: { ...headers, "tandem-label": label } }).catch(() => {});
        },
        ack(bytes) {
          if (closed) return;
          tauri.invoke("env_chan_ack", { envId: env, label, bytes }).catch(() => {});
        },
        close() {
          if (closed) return;
          tauri.invoke("env_chan_close", { envId: env, label }).catch(() => {});
        },
      });
    },
    async upload(req: UploadRequest, data: Uint8Array): Promise<BlobRef> {
      const reply = await tauri.invoke<ArrayBuffer>("env_upload", data, {
        headers: { ...headers, "tandem-upload": JSON.stringify(req) },
      });
      const msg = decodePayload(new Uint8Array(reply));
      if (msg.type === "ok" && msg.result.type === "blob") return msg.result.blob;
      if (msg.type === "err") throw new Error(msg.error.message);
      throw new Error("unexpected upload reply");
    },
  };
}

/** Askpass prompts and answers. */
export function subscribePrompts(tauri: TauriApi, onPrompt: (p: PromptView) => void, onWithdrawn: (id: number) => void): void {
  const ch = tauri.channel<PromptEvent>();
  ch.onmessage = (ev) => {
    if (ev.type === "withdrawn") return onWithdrawn(ev.id);
    const { type: _tag, ...view } = ev;
    onPrompt(view);
  };
  void tauri.invoke("prompts_subscribe", { onPrompt: ch });
}

export function answerPrompt(tauri: TauriApi, id: number, answer: PromptAnswer): Promise<void> {
  return tauri.invoke("prompt_answer", { id, answer });
}

export function sshHosts(tauri: TauriApi): Promise<string[]> {
  return tauri.invoke("ssh_hosts");
}

/**
 * Host-key dialog helper: normalizes what the user pasted (with or without `SHA256:`, stray
 * spaces) and says whether it is the key ssh is showing. Nothing is accepted automatically: a
 * match only enables the Accept button's "verified" state.
 */
export function fingerprintsMatch(shown: string | null, pasted: string): boolean {
  if (!shown) return false;
  const norm = (s: string) => s.trim().replace(/\s+/g, "").replace(/^SHA256:/i, "").replace(/=+$/, "");
  const a = norm(shown);
  return a.length > 0 && a === norm(pasted);
}

export type LocalDaemonStatus = "not_registered" | "enabled" | "requires_approval" | "not_found" | "unsupported";

/** Registers the bundled daemon as a LaunchAgent (macOS SMAppService). */
export function enableLocalDaemon(tauri: TauriApi): Promise<LocalDaemonStatus> {
  return tauri.invoke("local_daemon_enable");
}

export function openLoginItems(tauri: TauriApi): Promise<void> {
  return tauri.invoke("local_daemon_open_settings");
}

/** Forwards a port on an ssh environment's loopback to this machine (`forward_open`). */
export function forwardOpen(tauri: TauriApi, alias: string, remotePort: number, local: "same" | "prefer"): Promise<number> {
  return tauri.invoke("forward_open", { alias, remotePort, local });
}

export function forwardClose(tauri: TauriApi, alias: string, remotePort: number): Promise<void> {
  return tauri.invoke("forward_close", { alias, remotePort });
}

/** Opens an http(s) page in the user's browser (the shell refuses anything else). */
export function openExternal(tauri: TauriApi, url: string): Promise<void> {
  return tauri.invoke("open_external", { url });
}

/** Holds or releases the Mac's power assertion; resolves to whether one is held. */
export function powerKeepAwake(tauri: TauriApi, active: boolean): Promise<boolean> {
  return tauri.invoke("power_keep_awake", { active });
}

/** Dock badge count (0 clears it). */
export function setBadge(tauri: TauriApi, count: number): Promise<void> {
  return tauri.invoke("set_badge", { count });
}

