import type { ClientMsg, ServerMsg, UploadRequest } from "../gen/proto";

/** Messages between the main thread and the decode worker. */

export type ToWorker =
  /** Whole L3 payloads from a transport the main thread owns (Tauri channel, synthetic bench). */
  | { t: "payloads"; env: string; payloads: ArrayBuffer[] }
  /** One frame's payloads from the desktop shell, packed by `tandem_client::link::pack_batch`. */
  | { t: "packed"; env: string; buf: ArrayBuffer }
  /** Link state of a transport owned outside the worker; passed back after the data before it. */
  | { t: "link_status"; env: string; status: LinkStatus; reason?: string }
  /** Dev transport: the worker owns the WebSocket so framing and JSON parsing stay off the UI thread. */
  | { t: "connect"; env: string; url: string; token: string }
  | { t: "send"; env: string; msg: ClientMsg }
  | { t: "disconnect"; env: string }
  /** Raw channels (PTY views): input, credit for rendered bytes, detach. */
  | { t: "chan_send"; env: string; label: string; data: ArrayBuffer }
  | { t: "chan_ack"; env: string; label: string; bytes: number }
  | { t: "chan_close"; env: string; label: string }
  /** Large attachment: the worker sends it on a bulk upload channel. */
  | { t: "upload"; env: string; id: number; req: UploadRequest; data: ArrayBuffer }
  /** bench/ui: report when payloads carrying `~T<µs>~` stamps arrive (see `perf.ts`). */
  | { t: "perf" };

export type LinkStatus = "connecting" | "open" | "closed";

export type FromWorker =
  | { t: "batch"; env: string; msgs: ServerMsg[]; errors: string[]; receivedMs: number }
  | { t: "status"; env: string; status: LinkStatus; reason?: string }
  | { t: "rtt"; env: string; millis: number }
  | { t: "chan_open"; env: string; label: string }
  | { t: "chan_data"; env: string; label: string; data: ArrayBuffer }
  | { t: "chan_closed"; env: string; label: string }
  | { t: "upload_done"; env: string; id: number; msg?: ServerMsg; error?: string }
  /** bench/ui: `[stamp µs, arrival epoch ms]` for every stamp in payloads since the last report. */
  | { t: "perf_arrivals"; env: string; arrivals: [number, number][] };
