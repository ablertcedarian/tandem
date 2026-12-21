import type { RpcError } from "../gen/proto";

/**
 * Webview diagnostics into the desktop shell's log file (`~/Library/Logs/tandem/desktop.log`,
 * `apps/desktop/src-tauri/src/logfile.rs`): console warnings and errors, uncaught exceptions,
 * unhandled rejections and failed RPCs. A launched app has no devtools open, so without this a
 * blank thread list leaves nothing to read afterwards.
 *
 * Installed by its own entry module (`src/desktoplog-start.ts`, listed before `main.tsx` in
 * `index.html`), so an exception while the app's module graph evaluates is still caught; for the
 * same reason this module imports nothing at load time.
 *
 * Desktop only: `installDesktopLog` does nothing outside Tauri (the same bundle is the phone web
 * app), and until it runs every function here is a no-op. What goes out is what the webview would
 * print itself: strings, error names, messages and stacks, RPC method types and error codes.
 * Objects are reduced to their type name, so a logged payload, token or message body never
 * reaches the file.
 */

export type LogLevel = "error" | "warn" | "info";
export type LogSink = (level: LogLevel, message: string) => void;

/** Lines per window before dropping; a render loop that throws must not flood IPC or the file. */
const BURST = 60;
const WINDOW_MS = 60_000;
/** Per argument; the shell clips whole lines too. */
const ARG_MAX = 4_000;

let sink: LogSink | null = null;

/** Sends one line to the log, if installed. */
export function desktopLog(level: LogLevel, message: string): void {
  sink?.(level, message);
}

/** A daemon `err` reply: the method and the error, never the request or its arguments. */
export function logRpcFailure(env: string, method: string, error: RpcError): void {
  const trace = error.trace_id ? ` (trace ${error.trace_id})` : "";
  desktopLog(error.code === "unimplemented" ? "info" : "warn", `[${env}] rpc ${method} failed: ${error.code}: ${error.message}${trace}`);
}

/** Routes lines to `sink` (tests); `null` turns logging off again. */
export function setDesktopLogSink(next: LogSink | null): void {
  sink = next;
}

/** At most `burst` lines per `windowMs`; the next line after a drop says how many were lost. */
export function rateLimited(inner: LogSink, now: () => number = Date.now, burst = BURST, windowMs = WINDOW_MS): LogSink {
  let windowStart = -Infinity;
  let sent = 0;
  let dropped = 0;
  return (level, message) => {
    const t = now();
    if (t - windowStart >= windowMs) {
      windowStart = t;
      sent = 0;
    }
    if (sent >= burst) {
      dropped++;
      return;
    }
    sent++;
    if (dropped > 0) {
      inner("warn", `(${dropped} webview log lines dropped)`);
      dropped = 0;
    }
    inner(level, message);
  };
}

/** One console argument as text. Objects other than errors keep only their type name. */
export function describeArg(arg: unknown): string {
  let out: string;
  if (typeof arg === "string") out = arg;
  else if (arg instanceof Error) out = arg.stack?.includes(arg.message) ? arg.stack : `${arg.name}: ${arg.message}${arg.stack ? `\n${arg.stack}` : ""}`;
  else if (arg === null || arg === undefined || typeof arg === "number" || typeof arg === "boolean" || typeof arg === "bigint") out = String(arg);
  else if (typeof arg === "function") out = "[function]";
  else out = `[${Object.prototype.toString.call(arg).slice(8, -1)}]`;
  return out.length > ARG_MAX ? `${out.slice(0, ARG_MAX)}…` : out;
}

/**
 * Starts forwarding (desktop only, once). Console output still reaches the console; a failed
 * send is dropped silently, since reporting it through the console would loop.
 */
export function installDesktopLog(): void {
  // Same check as `protocol/tauri.ts` `isTauri`, without importing it (see above).
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window) || sink) return;
  const core = import("@tauri-apps/api/core");
  setDesktopLogSink(
    rateLimited((level, message) => {
      core.then((c) => c.invoke("log_webview", { level, message })).catch(() => {});
    }),
  );
  for (const level of ["error", "warn"] as const) {
    const original = console[level].bind(console);
    console[level] = (...args: unknown[]) => {
      original(...args);
      desktopLog(level, args.map(describeArg).join(" "));
    };
  }
  window.addEventListener("error", (e) => {
    // The position only when there is no stack to carry it (cross-origin or non-Error throws).
    const stack = e.error instanceof Error && e.error.stack;
    const where = !stack && e.filename ? ` at ${e.filename}:${e.lineno}:${e.colno}` : "";
    desktopLog("error", `uncaught: ${e.error === undefined ? e.message : describeArg(e.error)}${where}`);
  });
  window.addEventListener("unhandledrejection", (e) => {
    desktopLog("error", `unhandled rejection: ${describeArg(e.reason)}`);
  });
  desktopLog("info", `webview started (${navigator.userAgent})`);
}
