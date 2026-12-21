import { createEffect } from "solid-js";
import type { Rpc, RpcOk, ThreadSummary } from "../../gen/proto";
import type { TandemNotification } from "../notifications/model";

/**
 * Desktop-shell glue (SPEC §11.2, §11.5, R6 §3.21), written against small injected APIs so it
 * runs in tests without Tauri: native notifications, the dock badge, the updater and the
 * power assertion for the Mac's local daemon.
 */

/** `@tauri-apps/plugin-notification`, the parts used here. */
export interface NotificationApi {
  isPermissionGranted(): Promise<boolean>;
  requestPermission(): Promise<"granted" | "denied" | "default" | string>;
  sendNotification(n: { title: string; body?: string; group?: string }): void;
}

/**
 * A `Notifier` that shows native notifications. Permission is asked once, on the first
 * notification; when denied, the web fallback (if any) is used instead. Clicking a native
 * notification focuses the app (the OS does that), but the plugin reports no click on
 * desktop, so the thread is not opened.
 */
export function nativeNotifier(api: NotificationApi, fallback?: (n: TandemNotification, open: () => void) => void) {
  let allowed: Promise<boolean> | null = null;
  const permission = () =>
    (allowed ??= api
      .isPermissionGranted()
      .then((ok) => ok || api.requestPermission().then((p) => p === "granted"))
      .catch(() => false));
  return (n: TandemNotification, open: () => void): void => {
    void permission().then((ok) => {
      if (ok) api.sendNotification({ title: n.title, body: n.body, group: n.tag });
      else fallback?.(n, open);
    });
  };
}

/** Coalesces badge updates: the shell is called only when the number changes. */
export function badgeUpdater(set: (count: number) => Promise<unknown>): (count: number) => void {
  let last = -1;
  return (count) => {
    if (count === last) return;
    last = count;
    void set(count).catch(() => {});
  };
}

/** `@tauri-apps/plugin-updater`'s `Update`, the parts used here. */
export interface PendingUpdate {
  version: string;
  currentVersion: string;
  body?: string | null;
  downloadAndInstall(onEvent?: (e: { event: "Started" | "Progress" | "Finished"; data?: { contentLength?: number; chunkLength?: number } }) => void): Promise<void>;
}

export interface UpdaterApi {
  check(): Promise<PendingUpdate | null>;
  relaunch(): Promise<void>;
}

export interface UpdaterClock {
  setInterval(fn: () => void, ms: number): unknown;
  clearInterval(handle: unknown): void;
}

export type UpdaterState =
  | { phase: "idle" }
  | { phase: "available"; update: PendingUpdate }
  | { phase: "installing"; version: string; done: number; total: number | null }
  | { phase: "error"; message: string };

/** How often the app looks for an update after the check at launch. */
export const UPDATE_INTERVAL_MS = 6 * 60 * 60 * 1000;

/**
 * SPEC §11.5: check at launch and every {@link UPDATE_INTERVAL_MS}; an update found is offered
 * (never installed silently); "install" downloads, verifies (the plugin checks the signature
 * against the pinned key), installs and relaunches. A failed check stays quiet and retries on
 * the next tick; a failed install is reported.
 */
export class Updater {
  #state: UpdaterState = { phase: "idle" };
  #timer: unknown = null;
  #dismissed: string | null = null;

  constructor(
    private readonly api: UpdaterApi,
    private readonly onState: (s: UpdaterState) => void,
    private readonly clock: UpdaterClock = { setInterval: (f, ms) => setInterval(f, ms), clearInterval: (h) => clearInterval(h as never) },
  ) {}

  get state(): UpdaterState {
    return this.#state;
  }

  start(): void {
    void this.check();
    this.#timer = this.clock.setInterval(() => void this.check(), UPDATE_INTERVAL_MS);
  }

  stop(): void {
    if (this.#timer !== null) this.clock.clearInterval(this.#timer);
    this.#timer = null;
  }

  async check(): Promise<void> {
    if (this.#state.phase === "installing") return;
    try {
      const update = await this.api.check();
      if (update && update.version !== this.#dismissed) this.#set({ phase: "available", update });
    } catch {
      // Offline or feed down: try again on the next tick.
    }
  }

  /** "Later": hides this version until a newer one appears. */
  dismiss(): void {
    if (this.#state.phase === "available") this.#dismissed = this.#state.update.version;
    this.#set({ phase: "idle" });
  }

  async install(): Promise<void> {
    if (this.#state.phase !== "available") return;
    const update = this.#state.update;
    let done = 0;
    let total: number | null = null;
    this.#set({ phase: "installing", version: update.version, done, total });
    try {
      await update.downloadAndInstall((e) => {
        if (e.event === "Started") total = e.data?.contentLength ?? null;
        if (e.event === "Progress") done += e.data?.chunkLength ?? 0;
        this.#set({ phase: "installing", version: update.version, done, total });
      });
      await this.api.relaunch();
    } catch (e) {
      this.#set({ phase: "error", message: e instanceof Error ? e.message : String(e) });
    }
  }

  #set(s: UpdaterState): void {
    this.#state = s;
    this.onState(s);
  }
}

/** Whether the Mac should stay awake: a local daemon has a turn in flight and allows it. */
/** `power.keep_awake` from a daemon's effective settings; unknown (not read yet) is off. */
export function keepAwakeOn(effective: Readonly<Record<string, unknown>> | null): boolean {
  return effective != null && effective["power.keep_awake"] !== false;
}

export function wantsKeepAwake(locals: readonly { threads: readonly ThreadSummary[]; keepAwake: boolean }[]): boolean {
  return locals.some((e) => e.keepAwake && e.threads.some((t) => t.archived_ms == null && (t.status === "running" || t.status === "waiting_for_approval" || t.status === "waiting_for_input")));
}

/** What `trackKeepAwake` reads from an environment (`state/environment.ts`). */
export interface KeepAwakeEnv {
  readonly id: string;
  state(): string;
  threadList(): readonly ThreadSummary[];
  daemonSettings(): Readonly<Record<string, unknown>> | null;
  call(rpc: Rpc, opts?: { quiet?: boolean }): Promise<RpcOk>;
}

/**
 * Holds the power assertion while a local daemon runs turns and its `power.keep_awake` is on.
 * The setting is read once each time a daemon goes from idle to busy; a change made later in
 * Settings arrives through `daemonSettings` (every `settings.*` reply updates it) and is
 * applied at once. `apply` is called only when the wanted state changes. Call inside a root.
 */
export function trackKeepAwake(locals: () => readonly KeepAwakeEnv[], apply: (want: boolean) => void): void {
  const wasBusy = new Map<string, boolean>();
  createEffect(() => {
    for (const env of locals()) {
      const busy = env.state() === "connected" && wantsKeepAwake([{ threads: env.threadList(), keepAwake: true }]);
      if (busy && !wasBusy.get(env.id)) void env.call({ type: "settings.get", scope: { type: "daemon" } }, { quiet: true }).catch(() => {});
      wasBusy.set(env.id, busy);
    }
  });
  let held = false;
  createEffect(() => {
    const want = wantsKeepAwake(locals().map((e) => ({ threads: e.threadList(), keepAwake: keepAwakeOn(e.daemonSettings()) })));
    if (want === held) return;
    held = want;
    apply(want);
  });
}

/** The parts of a click the external-link decision needs (a `MouseEvent` fits). */
export interface LinkClick {
  defaultPrevented: boolean;
  button: number;
  target: EventTarget | null;
}

/**
 * The http(s) URL a click should open in the system browser, or null to leave the click to the
 * app. The desktop webview opens no window for `target="_blank"` and must never navigate away
 * to a remote page itself, so any link leaving `appOrigin` goes to the shell (`open_external`).
 */
export function externalLinkUrl(click: LinkClick, appOrigin: string): string | null {
  if (click.defaultPrevented || click.button !== 0) return null;
  const el = click.target as { closest?: (sel: string) => Element | null } | null;
  const a = el?.closest?.("a[href]") as HTMLAnchorElement | null | undefined;
  if (!a) return null;
  let url: URL;
  try {
    url = new URL(a.getAttribute("href") ?? "", appOrigin);
  } catch {
    return null;
  }
  if (url.protocol !== "https:" && url.protocol !== "http:") return null;
  if (url.origin === appOrigin && a.getAttribute("target") !== "_blank") return null;
  return url.href;
}
