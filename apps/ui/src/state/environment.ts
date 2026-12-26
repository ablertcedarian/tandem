import { type Accessor, batch, createSignal, type Setter, type Signal, untrack } from "solid-js";
import type {
  BlobRef,
  ClientMsg,
  Enrollment,
  ForwardInfo,
  GoawayReason,
  Hello,
  Knock,
  ProjectInfo,
  ResumeCursor,
  Rpc,
  RpcError,
  RpcOk,
  ServerMsg,
  ShellChange,
  ThreadSnapshot,
  ThreadSummary,
  Welcome,
} from "../gen/proto";
import { newId } from "../lib/ids";
import { trace } from "../lib/devtrace";
import { sha256Hex, toBase64 } from "../lib/sha256";
import type { ChannelHandle, ChannelSink, Link, LinkEvents } from "../protocol/client";
import { desktopLog, logRpcFailure } from "./desktoplog";
import type { Outbox } from "./offline";
import { isMutation } from "./rpc-kinds";
import { directPorts, type PortAccess } from "./ports";
import { type ThreadEffect, ThreadModel } from "./thread";
import type { TranscriptCache } from "./transcript-cache";

export const PROTO_VERSION = 1;
export const CLIENT_VERSION = "0.0.0";

export type ConnState = "offline" | "connecting" | "handshaking" | "connected" | "reconnecting";

/** Opens one connection; the environment calls it again for every reconnect. */
export type Connector = (events: LinkEvents) => Link;

export interface EnvClock {
  now(): number;
  setTimeout(fn: () => void, ms: number): unknown;
  clearTimeout(handle: unknown): void;
  random(): number;
}

const realClock: EnvClock = {
  now: () => Date.now(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
  random: Math.random,
};

/** A connection counts as stable (and resets the backoff) after this long. */
const STABLE_MS = 10_000;
const BACKOFF_MS = [250, 500, 1_000, 2_000, 4_000, 8_000];
const BACKOFF_CAP_MS = 10_000;
/** How often changed conversations are written to the on-device cache. */
const SAVE_EVERY_MS = 3_000;
/** Threads loaded ahead of time after a launch. */
const WARM_THREADS = 5;

export class RpcFailure extends Error {
  override name = "RpcFailure";
  constructor(readonly error: RpcError) {
    super(error.trace_id ? `${error.message} (trace ${error.trace_id})` : error.message);
  }
}

interface PendingCall {
  rpc: Rpc;
  opId: string | null;
  sent: boolean;
  quiet: boolean;
  resolve(ok: RpcOk): void;
  reject(err: Error): void;
}

/** Attachments up to this size go inline as `blob.put`; larger ones use an upload channel. */
export const INLINE_UPLOAD_MAX = 48 * 1024;
/** Items per `thread.history` page (the daemon caps a page at 500). */
export const HISTORY_PAGE = 500;

/** Called with the previous summary (`undefined` on first sighting) and the new one. */
export type SummaryListener = (prev: ThreadSummary | undefined, next: ThreadSummary) => void;

/** Persists the sidebar list so it renders while the daemon is unreachable (SPEC §11.1). */
export interface ThreadListCache {
  load(): ThreadSummary[];
  save(threads: ThreadSummary[]): void;
}

export interface EnvironmentInit {
  id: string;
  label: string;
  connector: Connector;
  device?: Hello["device"];
  clock?: EnvClock;
  /** Errors from calls nobody awaits (background fetches, resubscribes). */
  onError?: (message: string) => void;
  cache?: ThreadListCache;
  /** Keeps recently opened conversations on this device, so they draw before the daemon answers. */
  transcripts?: TranscriptCache;
  /** How the user's browser reaches ports on the daemon's machine; default: localhost. */
  ports?: PortAccess;
  /** The desktop app's own machine's daemon (the Mac's LaunchAgent). */
  local?: boolean;
  /**
   * M5 clients: persists mutations across restarts (`state/offline.ts`). Restored entries are
   * re-sent with their original `op_id` after the first `Welcome`.
   */
  outbox?: Outbox;
}

/**
 * Client state for one daemon (an environment, SPEC §11.1), keyed by EnvironmentId. It owns the
 * connection lifecycle (Hello with resume cursors, backoff, op_id re-send), the sidebar shell
 * stream, and the thread models it has subscribed to.
 */
/** What a daemon's goaway means to the user when it sent no message of its own. */
const GOAWAY_TEXT: Record<GoawayReason, string> = {
  upgrade_required: "This app and the machine's tandem daemon are different versions. Update the older one, then reconnect.",
  shutting_down: "The tandem daemon on this machine shut down. Reconnect once it is running again.",
  revoked: "This machine removed this device's access. Pair it again to connect.",
  restarting: "The tandem daemon on this machine is restarting; reconnecting shortly.",
  reconnect: "The machine asked this app to reconnect.",
};

export class Environment {
  readonly id: string;
  readonly label: string;
  readonly state: Accessor<ConnState>;
  readonly welcome: Accessor<Welcome | null>;
  readonly rtt: Accessor<number | null>;
  readonly lastError: Accessor<string | null>;
  readonly threadList: Accessor<ThreadSummary[]>;
  readonly projects: Accessor<ProjectInfo[]>;
  /** Dev-server ports detected on the daemon (SPEC §8), from the shell stream. */
  readonly forwards: Accessor<ForwardInfo[]>;
  readonly #setForwardList: Setter<ForwardInfo[]>;
  /** Reaching those ports from this machine (forwards over ssh, SPEC §9). */
  readonly ports: PortAccess;
  /**
   * The daemon's effective daemon-scope settings as last seen in any `settings.*` reply of this
   * client (`null` until one arrives), so a Settings change reaches every reader at once.
   */
  readonly daemonSettings: Accessor<Readonly<Record<string, unknown>> | null>;
  readonly #setDaemonSettings: Setter<Readonly<Record<string, unknown>> | null>;
  /** The daemon runs on the machine this app runs on (desktop "This Mac"). */
  readonly local: boolean;
  readonly #setState: Setter<ConnState>;
  readonly #setWelcome: Setter<Welcome | null>;
  readonly #setRtt: Setter<number | null>;
  readonly #setLastError: Setter<string | null>;
  readonly #setThreadList: Setter<ThreadSummary[]>;
  readonly #setProjects: Setter<ProjectInfo[]>;
  readonly #connector: Connector;
  readonly #clock: EnvClock;
  readonly #device: Hello["device"];
  readonly #onError: (message: string) => void;
  readonly #threads = new Map<string, ThreadModel>();
  /** Threads with a `thread.history` page in flight. */
  readonly #historyLoading = new Set<string>();
  readonly #wanted = new Set<string>();
  /** Views showing each thread (the transcript holds the one it shows). */
  readonly #held = new Map<string, number>();
  /** Threads no view shows but kept subscribed, most recent first (`release`, `prefetch`). */
  #recent: string[] = [];
  /** Lists shared by every thread view (`cached`): value, fetch time, in-flight fetch. */
  readonly #lists = new Map<string, { value: Signal<unknown>; at: number; epoch: number; inflight: boolean }>();
  /** Bumped on every connect, so cached lists refetch after a reconnect. */
  #epoch = 0;
  readonly #summaries = new Map<string, ThreadSummary>();
  readonly #projectMap = new Map<string, ProjectInfo>();
  readonly #pending = new Map<number, PendingCall>();
  readonly #listeners = new Set<SummaryListener>();
  readonly #cache: ThreadListCache | undefined;
  #cacheTimer: unknown = null;
  readonly #transcripts: TranscriptCache | undefined;
  /** Threads whose on-device copy is being read; their subscribe waits for it. */
  readonly #seeding = new Set<string>();
  /** Threads the current connection's Hello resumed. */
  #resumed = new Set<string>();
  /** Threads that changed since their copy was saved. */
  readonly #unsaved = new Set<string>();
  #saveTimer: unknown = null;
  /** The most recent threads were subscribed ahead of time (once per launch). */
  #warmed = false;
  readonly #shellListeners = new Set<(change: ShellChange) => void>();
  readonly #knockListeners = new Set<(knock: Knock) => void>();
  readonly #outbox: Outbox | undefined;
  readonly #enrolledListeners = new Set<(e: Enrollment) => void>();
  #gseq = -1;
  #nextId = 0;
  #link: Link | null = null;
  #attempt = 0;
  #welcomedAt = 0;
  #retry: unknown = null;
  #stopped = true;

  constructor(init: EnvironmentInit) {
    this.id = init.id;
    this.label = init.label;
    this.#connector = init.connector;
    this.#clock = init.clock ?? realClock;
    this.#device = init.device ?? { name: "browser", kind: "web", platform: "web" };
    this.#onError = init.onError ?? ((m) => console.warn(`[${init.label}] ${m}`));
    [this.state, this.#setState] = createSignal<ConnState>("offline");
    [this.welcome, this.#setWelcome] = createSignal<Welcome | null>(null);
    [this.rtt, this.#setRtt] = createSignal<number | null>(null);
    [this.lastError, this.#setLastError] = createSignal<string | null>(null);
    [this.threadList, this.#setThreadList] = createSignal<ThreadSummary[]>([]);
    [this.projects, this.#setProjects] = createSignal<ProjectInfo[]>([]);
    [this.forwards, this.#setForwardList] = createSignal<ForwardInfo[]>([]);
    this.ports = init.ports ?? directPorts("localhost");
    [this.daemonSettings, this.#setDaemonSettings] = createSignal<Readonly<Record<string, unknown>> | null>(null);
    this.local = init.local ?? false;
    this.#cache = init.cache;
    this.#transcripts = init.transcripts;
    this.#outbox = init.outbox;
    for (const r of init.outbox?.restore() ?? []) this.#restoreQueued(r.opId, r.rpc);
    const cached = init.cache?.load() ?? [];
    for (const t of cached) this.#summaries.set(t.thread_id, t);
    if (cached.length > 0) this.#setThreadList(sortThreads(cached));
  }

  #setForwards(list: ForwardInfo[]): void {
    this.#setForwardList(list);
    // A dev server that stopped listening takes its forward with it.
    this.ports.sync(list.filter((f) => f.detected).map((f) => f.port));
  }

  /** Every summary the daemon knows, archived ones included. */
  allThreads(): ThreadSummary[] {
    return [...this.#summaries.values()];
  }

  /**
   * Shows a summary change right away, before the daemon confirms it (its `thread_upsert`
   * replaces this). Returns a function that puts the old summary back, for when the call fails.
   */
  patchSummary(threadId: string, patch: Partial<ThreadSummary>): () => void {
    const before = this.#summaries.get(threadId);
    if (!before) return () => {};
    const apply = (t: ThreadSummary) => {
      this.#summaries.set(threadId, t);
      this.#threads.get(threadId)?.setSummary(t);
      this.#setThreadList(sortThreads([...this.#summaries.values()]));
    };
    apply({ ...before, ...patch });
    return () => {
      const now = this.#summaries.get(threadId);
      // Only undo our own guess, not something the daemon sent since.
      if (now && Object.entries(patch).every(([k, v]) => now[k as keyof ThreadSummary] === v)) apply({ ...now, ...pick(before, Object.keys(patch)) });
    };
  }

  /** Watches thread summaries (status changes drive notifications). Returns an unsubscribe. */
  onSummary(fn: SummaryListener): () => void {
    this.#listeners.add(fn);
    return () => this.#listeners.delete(fn);
  }

  /**
   * Stores an attachment on the daemon. Small files go inline; larger ones on a bulk upload
   * channel so they never delay calls or approvals.
   */
  async upload(data: Uint8Array, mime: string): Promise<BlobRef> {
    if (data.length <= INLINE_UPLOAD_MAX || !this.#link?.upload) {
      const ok = await this.call({ type: "blob.put", mime, data_base64: toBase64(data) });
      if (ok.type !== "blob") throw new Error(`The machine sent an unexpected reply (${ok.type}); it may run a different tandem version`);
      return ok.blob;
    }
    if (this.state() !== "connected") throw new Error(`Not connected to ${this.label}. Try again once it reconnects.`);
    const sha256 = await sha256Hex(data);
    return this.#link.upload({ mime, size: data.length, sha256 }, data);
  }

  /**
   * Binds a raw channel the daemon opened for this connection (a PTY view named by
   * `PtyInfo.channel_id`). `null` when not connected or the transport has no channels.
   */
  channel(label: string, sink: ChannelSink): ChannelHandle | null {
    return this.#link?.channel?.(label, sink) ?? null;
  }

  connect(): void {
    this.#stopped = false;
    if (this.#link) return;
    this.#open();
  }

  disconnect(): void {
    this.#stopped = true;
    if (this.#retry !== null) this.#clock.clearTimeout(this.#retry);
    this.#retry = null;
    const link = this.#link;
    this.#link = null;
    link?.close();
    this.#closed("disconnected");
    this.#setLastError(null);
    this.#setState("offline");
  }

  /** The thread's model, created empty on first use (renders cached/empty until subscribed). */
  thread(id: string): ThreadModel {
    let t = this.#threads.get(id);
    if (!t) {
      t = new ThreadModel(id, this.#summaries.get(id) ?? null);
      this.#threads.set(id, t);
    }
    return t;
  }

  subscribe(threadId: string): ThreadModel {
    const t = this.thread(threadId);
    if (this.#wanted.has(threadId)) return t;
    this.#wanted.add(threadId);
    if (this.#transcripts && !t.hasCursor) void this.#seed(t, this.#transcripts);
    else if (this.state() === "connected") this.#sendSubscribe(t);
    return t;
  }

  /** Draws the on-device copy of a thread, then catches up from it. */
  async #seed(t: ThreadModel, cache: TranscriptCache): Promise<void> {
    if (this.#seeding.has(t.id)) return;
    this.#seeding.add(t.id);
    t.setSubscription("subscribing");
    const snap = await cache.load(t.id).catch(() => null);
    this.#seeding.delete(t.id);
    if (snap && !t.hasCursor) {
      // The list's summary may be newer than the copy's.
      const summary = this.#summaries.get(t.id);
      batch(() => {
        // Queued until the connection is up, like any call.
        this.#run(t, t.applySnapshot(snap));
        if (summary) t.setSummary(summary);
        t.setSubscription("subscribing");
      });
    }
    if (this.#wanted.has(t.id) && this.state() === "connected") this.#sendSubscribe(t);
  }

  /** Saves changed conversations on this device now (also when the page is being hidden). */
  flushTranscripts(): void {
    if (this.#saveTimer !== null) this.#clock.clearTimeout(this.#saveTimer);
    this.#saveTimer = null;
    if (!this.#transcripts) return;
    const snaps: ThreadSnapshot[] = [];
    for (const id of [...this.#unsaved]) {
      const snap = this.#threads.get(id)?.toSnapshot();
      this.#unsaved.delete(id);
      if (snap) snaps.push(snap);
    }
    if (snaps.length > 0) void this.#transcripts.save(snaps);
  }

  #changed(threadId: string): void {
    if (!this.#transcripts) return;
    this.#unsaved.add(threadId);
    this.#saveTimer ??= this.#clock.setTimeout(() => {
      this.#saveTimer = null;
      this.flushTranscripts();
    }, SAVE_EVERY_MS);
  }

  #forget(threadId: string): void {
    this.#unsaved.delete(threadId);
    void this.#transcripts?.remove(threadId);
  }

  /** Forgets every conversation kept on this device (the machine was removed or access revoked). */
  forgetTranscripts(): void {
    this.#unsaved.clear();
    void this.#transcripts?.clear();
  }

  /** Once per launch: subscribes the threads the user is most likely to open next. */
  #warm(): void {
    if (this.#warmed || !this.#transcripts) return;
    this.#warmed = true;
    this.#clock.setTimeout(() => {
      if (this.state() !== "connected") return void (this.#warmed = false);
      const free = Math.min(WARM_THREADS, Environment.KEEP_RECENT - this.#recent.length);
      const next = this.threadList().filter((t) => !this.#wanted.has(t.thread_id)).slice(0, Math.max(0, free));
      for (const t of next.reverse()) this.prefetch(t.thread_id);
    }, 300);
  }

  /**
   * A view starts showing a thread: subscribe (or keep the subscription it already has).
   * Pair with `release`. Switching away keeps the last few threads live, so going back shows
   * them at once with nothing to catch up: over SSH each round trip can cost hundreds of ms.
   */
  hold(threadId: string): ThreadModel {
    this.#held.set(threadId, (this.#held.get(threadId) ?? 0) + 1);
    this.#recent = this.#recent.filter((id) => id !== threadId);
    return this.subscribe(threadId);
  }

  release(threadId: string): void {
    const n = (this.#held.get(threadId) ?? 0) - 1;
    if (n > 0) {
      this.#held.set(threadId, n);
      return;
    }
    this.#held.delete(threadId);
    this.#keepRecent(threadId);
  }

  /** Starts loading a thread the user is about to open (hovering it in the sidebar). */
  prefetch(threadId: string): void {
    if (this.#held.has(threadId)) return;
    this.subscribe(threadId);
    this.#keepRecent(threadId);
  }

  #keepRecent(threadId: string): void {
    this.#recent = [threadId, ...this.#recent.filter((id) => id !== threadId)];
    while (this.#recent.length > Environment.KEEP_RECENT) {
      const old = this.#recent.pop()!;
      if (!this.#held.has(old)) this.unsubscribe(old);
    }
  }

  /** Threads kept subscribed after their view closes. */
  static readonly KEEP_RECENT = 8;

  /**
   * A list every thread view needs (harnesses, accounts, models, commands), shared across
   * views and kept between thread switches. Returns the last value at once (undefined until the
   * first fetch lands) and refetches in the background when it is older than `maxAgeMs` or the
   * connection was re-established since. Read it in a reactive scope.
   */
  cached<T>(key: string, fetch: () => Promise<T>, maxAgeMs = 60_000): T | undefined {
    let entry = this.#lists.get(key);
    if (!entry) {
      entry = { value: createSignal<unknown>(undefined, { equals: false }), at: 0, epoch: -1, inflight: false };
      this.#lists.set(key, entry);
    }
    const e = entry;
    const value = e.value[0]() as T | undefined;
    if (this.state() === "connected" && !e.inflight && (e.epoch !== this.#epoch || this.#clock.now() - e.at > maxAgeMs)) {
      e.inflight = true;
      const epoch = this.#epoch;
      untrack(() =>
        fetch().then(
          (v) => {
            e.value[1](() => v);
            e.at = this.#clock.now();
            e.epoch = epoch;
          },
          () => {
            // Keep what we had; try again on the next read after a while.
            e.at = this.#clock.now();
            e.epoch = epoch;
          },
        ).finally(() => {
          e.inflight = false;
        }),
      );
    }
    return value;
  }

  /** Marks a cached list stale so its next read refetches (e.g. commands once a run starts). */
  invalidate(key: string): void {
    const e = this.#lists.get(key);
    if (!e) return;
    e.epoch = -1;
    e.value[1]((v) => v); // wake readers (equals: false) so they refetch
  }

  /** Fetches tool output a snapshot left out, now that its row is on screen. */
  loadText(threadId: string, itemId: string): void {
    const t = this.#threads.get(threadId);
    if (!t || this.state() !== "connected") return;
    const effects = t.loadDeferred(itemId);
    if (effects.length) this.#run(t, effects);
  }

  unsubscribe(threadId: string): void {
    if (!this.#wanted.delete(threadId)) return;
    this.thread(threadId).setSubscription("idle");
    if (this.state() === "connected") void this.call({ type: "unsubscribe", thread_id: threadId }, { quiet: true }).catch(() => {});
  }

  /**
   * Pages older items of a subscribed thread in (`thread.history`, newest first from before the
   * oldest item held). One page per thread at a time; resolves when it is applied, or at once
   * when there is nothing older or a page is already loading.
   */
  async loadOlder(threadId: string, limit = HISTORY_PAGE): Promise<void> {
    const t = this.#threads.get(threadId);
    if (!t || !t.hasMoreBefore() || this.#historyLoading.has(threadId) || this.state() !== "connected") return;
    const first = t.order()[0];
    const oldest = first !== undefined ? t.item(first) : undefined;
    if (!oldest) return;
    this.#historyLoading.add(threadId);
    const from = { gen: t.snapshotGen, beforeOrdinal: oldest.ordinal };
    let stale = false;
    try {
      const ok = await this.call({ type: "thread.history", thread_id: threadId, before_ordinal: from.beforeOrdinal, limit }, { quiet: true });
      if (ok.type === "history") stale = !batch(() => t.prependHistory(ok.items, ok.has_more_before, from));
    } catch (e) {
      this.#onError(`history failed: ${(e as Error).message}`);
    } finally {
      this.#historyLoading.delete(threadId);
    }
    // A snapshot replaced the window while the page was in flight; page from its new top instead,
    // since the view may already sit at the top and not ask again.
    if (stale && this.#threads.get(threadId) === t) await this.loadOlder(threadId, limit);
  }

  /**
   * Sends an RPC. Mutations get an `op_id` and outlive a dropped connection: they are re-sent with
   * the same `op_id` after the next Welcome so the daemon can dedup them. Reads in flight when a
   * connection drops fail with `unavailable`.
   */
  call(rpc: Rpc, opts: { quiet?: boolean } = {}): Promise<RpcOk> {
    const p = this.#call(rpc, opts);
    if (import.meta.env.DEV) {
      const start = performance.now();
      const env = this.label;
      p.then(
        (ok) => trace("rpc", { env, rpc: rpc.type, ms: Math.round(performance.now() - start), ok: ok.type }),
        (e: Error) => trace("rpc", { env, rpc: rpc.type, ms: Math.round(performance.now() - start), err: e.message }),
      );
    }
    // Account changes make the cached account and model lists stale.
    if (isMutation(rpc) && rpc.type.startsWith("account.")) {
      void p.then(
        () => {
          for (const key of this.#lists.keys()) if (key === "account.list" || key.startsWith("model.list:")) this.invalidate(key);
        },
        () => {},
      );
    }
    return p;
  }

  #call(rpc: Rpc, opts: { quiet?: boolean }): Promise<RpcOk> {
    return new Promise<RpcOk>((resolve, reject) => {
      const entry: PendingCall = {
        rpc,
        opId: isMutation(rpc) ? newId(this.#clock.now()) : null,
        sent: false,
        quiet: opts.quiet ?? false,
        resolve,
        reject,
      };
      if (entry.opId) this.#outbox?.added(entry.opId, rpc);
      const id = ++this.#nextId;
      this.#pending.set(id, entry);
      if (this.state() === "connected") this.#sendCall(id, entry);
    });
  }

  /** Decoded server messages, already inside a `batch()` when they come from the bridge. */
  receive(msgs: readonly ServerMsg[]): void {
    batch(() => {
      for (const m of msgs) this.#handle(m);
    });
  }

  /** Link callbacks for a connector. */
  linkEvents(): LinkEvents {
    return {
      messages: (msgs) => this.receive(msgs),
      status: (status, reason) => {
        if (status === "open") {
          this.#setState("handshaking");
          this.#send(this.#hello());
        } else if (status === "closed") {
          this.#link = null;
          this.#closed(reason ?? "connection closed");
          this.#scheduleReconnect();
        }
      },
      rtt: (ms) => this.#setRtt(ms),
      decodeError: (m) => {
        desktopLog("error", `[${this.id}] decode error: ${m}`);
        this.#onError(`decode error: ${m}`);
      },
    };
  }

  #open(): void {
    this.#setState(this.#attempt === 0 ? "connecting" : "reconnecting");
    this.#link = this.#connector(this.linkEvents());
  }

  #hello(): ClientMsg {
    const resume: ResumeCursor[] = [];
    this.#resumed = new Set();
    for (const id of this.#wanted) {
      const t = this.#threads.get(id);
      if (!t?.hasCursor) continue;
      resume.push({ thread_id: id, from_seq: t.headSeq });
      this.#resumed.add(id);
    }
    return {
      type: "hello",
      proto_min: PROTO_VERSION,
      proto_max: PROTO_VERSION,
      client_version: CLIENT_VERSION,
      caps: [],
      device: this.#device,
      resume,
    };
  }

  #closed(reason: string): void {
    const wasLive = this.state() === "connected";
    desktopLog(this.#stopped ? "info" : "warn", `[${this.id}] connection closed${wasLive ? "" : " before welcome"}: ${reason}`);
    // Forwards die with the connection (ssh master) or are closed by the disconnect.
    this.ports.reset();
    if (wasLive && this.#clock.now() - this.#welcomedAt >= STABLE_MS) this.#attempt = 0;
    if (!this.#stopped) this.#setLastError(reason);
    this.#setWelcome(null);
    for (const [id, p] of this.#pending) {
      if (p.opId) {
        p.sent = false; // re-sent with the same op_id after the next Welcome
      } else if (p.sent) {
        this.#pending.delete(id);
        p.reject(new RpcFailure({ code: "unavailable", message: `The connection was lost before the machine answered (${reason}). Try again once it reconnects.` }));
      }
    }
    for (const id of this.#wanted) this.#threads.get(id)?.setSubscription("resyncing");
  }

  #scheduleReconnect(): void {
    if (this.#stopped) {
      this.#setState("offline");
      return;
    }
    this.#setState("reconnecting");
    const base = BACKOFF_MS[Math.min(this.#attempt, BACKOFF_MS.length - 1)]!;
    const delay = Math.min(BACKOFF_CAP_MS, base * (0.8 + 0.4 * this.#clock.random()));
    this.#attempt++;
    this.#retry = this.#clock.setTimeout(() => {
      this.#retry = null;
      if (!this.#stopped && !this.#link) this.#open();
    }, delay);
  }

  #handle(m: ServerMsg): void {
    if (import.meta.env.DEV && (m.type === "snapshot" || m.type === "goaway" || m.type === "err"))
      trace("msg", { env: this.label, type: m.type, items: m.type === "snapshot" ? m.snapshot.items.length : undefined, bytes: m.type === "snapshot" ? JSON.stringify(m).length : undefined, byKind: m.type === "snapshot" ? m.snapshot.items.reduce<Record<string, number[]>>((a, i) => { const k = (a[i.kind] ??= [0, 0, 0]); k[0]! += 1; k[1]! += i.text.length; k[2]! += JSON.stringify(i.meta).length; return a; }, {}) : undefined });
    switch (m.type) {
      case "welcome":
        return this.#onWelcome(m);
      case "goaway":
        // `reconnect`: come back now (after `Enrolled`, or the relay's hourly cut).
        this.#stopped = m.reason !== "restarting" && m.reason !== "shutting_down" && m.reason !== "reconnect";
        this.#setLastError(m.message ?? GOAWAY_TEXT[m.reason]);
        if (m.reason === "revoked") this.forgetTranscripts();
        return;
      case "ok":
      case "err": {
        const p = this.#pending.get(m.id);
        if (!p) return;
        this.#pending.delete(m.id);
        if (p.opId) this.#outbox?.settled(p.opId, m.type === "ok" ? { ok: true } : { ok: false, error: m.error });
        if (m.type === "ok") {
          const r = m.result;
          if (r.type === "settings" && r.settings.scope.type === "daemon") this.#setDaemonSettings(r.settings.effective);
          p.resolve(r);
        }
        else {
          // Quiet ones too: a failed subscribe or history page is what leaves a thread blank.
          logRpcFailure(this.id, p.rpc.type, m.error);
          if (!p.quiet && m.error.code !== "unimplemented") this.#onError(new RpcFailure(m.error).message);
          p.reject(new RpcFailure(m.error));
        }
        return;
      }
      case "snapshot": {
        const t = this.thread(m.snapshot.thread.thread_id);
        this.#summaries.set(t.id, m.snapshot.thread);
        this.#changed(t.id);
        return this.#run(t, t.applySnapshot(m.snapshot));
      }
      case "event": {
        const t = this.#threads.get(m.thread_id);
        if (!t) return;
        this.#run(t, t.applyEvent(m));
        this.#changed(t.id);
        return;
      }
      case "delta": {
        const t = this.#threads.get(m.thread_id);
        if (t) this.#run(t, t.applyDelta(m));
        return;
      }
      case "resync": {
        const t = this.#threads.get(m.thread_id);
        if (t) this.#run(t, t.resync(m.from_seq));
        return;
      }
      case "shell":
        return this.#onShell(m.gseq, m.change);
      case "presence":
        this.#threads.get(m.thread_id)?.setPresence(m.peers);
        return;
      case "knock": {
        // Owner side of an invite with knock on (M5 share feature answers with `invite.admit`).
        const { type: _, ...knock } = m;
        for (const fn of [...this.#knockListeners]) fn(knock);
        return;
      }
      case "enrolled":
        for (const fn of [...this.#enrolledListeners]) fn(m);
        return;
    }
  }

  #onWelcome(w: Welcome): void {
    this.#epoch++;
    // The daemon version is the first thing to check when a client and its daemon disagree.
    desktopLog("info", `[${this.id}] welcome: daemon ${w.daemon_version}, proto ${w.proto}`);
    this.#setWelcome(w);
    this.#setState("connected");
    this.#setLastError(null);
    this.#welcomedAt = this.#clock.now();
    // Resumed threads replay from their cursor; tails streamed before the drop are unconfirmed.
    for (const id of this.#wanted) {
      if (this.#seeding.has(id)) continue; // subscribes once its copy is read
      const t = this.thread(id);
      if (this.#resumed.has(id)) {
        t.setSubscription("subscribing");
        this.#run(t, t.dropProvisional());
      } else this.#sendSubscribe(t);
    }
    this.#gseq = -1;
    void this.call({ type: "shell.subscribe" }, { quiet: true }).catch(() => {});
    // Detected ports are not in the shell snapshot; changes arrive as `forwards`.
    void this.call({ type: "forward.list" }, { quiet: true }).then(
      (ok) => {
        if (ok.type === "forwards") this.#setForwards(ok.forwards);
      },
      () => {},
    );
    for (const [id, p] of [...this.#pending]) if (!p.sent) this.#sendCall(id, p);
  }

  /**
   * Every shell change after the gseq check (account, usage, sign-in and MCP pushes), for
   * features that keep their own view of them. Returns the unsubscribe function.
   */
  onShellChange(fn: (change: ShellChange) => void): () => void {
    this.#shellListeners.add(fn);
    return () => this.#shellListeners.delete(fn);
  }

  /** Knocks on this daemon's invites (owners only; M5). Returns the unsubscribe function. */
  onKnock(fn: (knock: Knock) => void): () => void {
    this.#knockListeners.add(fn);
    return () => this.#knockListeners.delete(fn);
  }

  /**
   * M5 joining side: the daemon's `Enrolled` (secret, channel 0) after a pairing or knock was
   * admitted; a `Goaway{reconnect}` follows. Returns the unsubscribe function.
   */
  onEnrolled(fn: (e: Enrollment) => void): () => void {
    this.#enrolledListeners.add(fn);
    return () => this.#enrolledListeners.delete(fn);
  }

  /**
   * Drops a queued mutation that has not gone out yet (the user discarded it from the offline
   * queue). Returns false if it is already on the wire; its reply then settles it.
   */
  cancelQueued(opId: string): boolean {
    for (const [id, p] of this.#pending) {
      if (p.opId !== opId) continue;
      if (p.sent) return false;
      this.#pending.delete(id);
      p.reject(new RpcFailure({ code: "conflict", message: "discarded" }));
      return true;
    }
    return true;
  }

  /** A mutation from a previous launch: nobody awaits it; the outbox shows its outcome. */
  #restoreQueued(opId: string, rpc: Rpc): void {
    const id = ++this.#nextId;
    this.#pending.set(id, { rpc, opId, sent: false, quiet: true, resolve: () => {}, reject: () => {} });
  }

  #onShell(gseq: number, change: ShellChange): void {
    if (change.type !== "snapshot" && gseq <= this.#gseq) return;
    this.#gseq = gseq;
    const changed: [ThreadSummary | undefined, ThreadSummary][] = [];
    for (const fn of [...this.#shellListeners]) {
      try {
        fn(change);
      } catch (e) {
        this.#onError(`shell listener failed: ${(e as Error).message}`);
      }
    }
    switch (change.type) {
      case "snapshot": {
        const before = new Map(this.#summaries);
        this.#summaries.clear();
        this.#projectMap.clear();
        for (const t of change.threads) this.#summaries.set(t.thread_id, t);
        for (const p of change.projects) this.#projectMap.set(p.project_id, p);
        for (const t of change.threads) {
          this.#threads.get(t.thread_id)?.setSummary(t);
          changed.push([before.get(t.thread_id), t]);
        }
        // Threads deleted, or no longer shared with us, while this device was away.
        void this.#transcripts?.retain(new Set(this.#summaries.keys()));
        break;
      }
      case "thread_upsert":
        changed.push([this.#summaries.get(change.thread.thread_id), change.thread]);
        this.#summaries.set(change.thread.thread_id, change.thread);
        this.#threads.get(change.thread.thread_id)?.setSummary(change.thread);
        break;
      case "thread_removed":
        this.#summaries.delete(change.thread_id);
        this.#forget(change.thread_id);
        break;
      case "project_upsert":
        this.#projectMap.set(change.project.project_id, change.project);
        break;
      case "project_removed":
        this.#projectMap.delete(change.project_id);
        break;
      case "forwards":
        this.#setForwards(change.forwards);
        return;
    }
    this.#setThreadList(sortThreads([...this.#summaries.values()]));
    this.#setProjects([...this.#projectMap.values()].sort((a, b) => a.name.localeCompare(b.name)));
    if (change.type === "snapshot") this.#warm();
    for (const [prev, next] of changed) for (const fn of this.#listeners) fn(prev, next);
    if (this.#cache && this.#cacheTimer === null) {
      this.#cacheTimer = this.#clock.setTimeout(() => {
        this.#cacheTimer = null;
        this.#cache?.save([...this.#summaries.values()]);
      }, 500);
    }
  }

  #sendSubscribe(t: ThreadModel): void {
    t.setSubscription("subscribing");
    const rpc: Rpc = { type: "subscribe", thread_id: t.id, from_seq: t.hasCursor ? t.headSeq : null };
    this.call(rpc, { quiet: true }).then(
      () => {
        if (t.subscription() === "subscribing") t.setSubscription("live");
      },
      (e: Error) => {
        t.setSubscription("idle");
        this.#wanted.delete(t.id);
        if (!(e instanceof RpcFailure && e.error.code === "unimplemented")) this.#onError(`subscribe failed: ${e.message}`);
      },
    );
  }

  #run(t: ThreadModel, effects: ThreadEffect[]): void {
    for (const e of effects) {
      if (e.type === "resubscribe") {
        if (this.state() !== "connected") continue; // Hello's resume cursor covers it
        t.setSubscription("resyncing");
        this.call({ type: "subscribe", thread_id: t.id, from_seq: e.from_seq }, { quiet: true }).then(
          () => t.setSubscription("live"),
          (err: Error) => this.#onError(`resubscribe failed: ${err.message}`),
        );
      } else {
        this.call({ type: "item.text", thread_id: t.id, item_id: e.item_id, from: e.from }, { quiet: true }).then(
          (ok) => {
            if (ok.type !== "item_text") return;
            batch(() => this.#run(t, t.applyItemText(ok)));
            this.#changed(t.id);
          },
          () => {
            const item = t.item(e.item_id);
            if (item) item.fetching = false;
          },
        );
      }
    }
  }

  #sendCall(id: number, p: PendingCall): void {
    // Re-key under a fresh id: ids are per connection, op_ids are forever.
    if (p.sent || this.#pending.get(id) !== p) return;
    this.#pending.delete(id);
    const fresh = ++this.#nextId;
    this.#pending.set(fresh, p);
    p.sent = true;
    if (p.opId) this.#outbox?.sent(p.opId);
    this.#send(p.opId ? { type: "call", id: fresh, op_id: p.opId, rpc: p.rpc } : { type: "call", id: fresh, rpc: p.rpc });
  }

  #send(msg: ClientMsg): void {
    this.#link?.send(msg);
  }
}

/**
 * When each thread counts as pinned: its own pin, else the pin of its nearest pinned ancestor,
 * so a pinned thread's sub-threads (subagents, forks) stay with it, including ones started later.
 */
export function effectivePins(threads: ThreadSummary[]): Map<string, number> {
  const byId = new Map(threads.map((t) => [t.thread_id, t]));
  const out = new Map<string, number>();
  for (const t of threads) {
    const seen = new Set<string>();
    let cur: ThreadSummary | undefined = t;
    while (cur && !seen.has(cur.thread_id)) {
      if (cur.pinned_ms != null) {
        out.set(t.thread_id, cur.pinned_ms);
        break;
      }
      seen.add(cur.thread_id);
      cur = cur.parent_thread_id ? byId.get(cur.parent_thread_id) : undefined;
    }
  }
  return out;
}

/** Pinned first (most recently pinned on top), then most recently updated. */
export function sortThreads(threads: ThreadSummary[]): ThreadSummary[] {
  const pins = effectivePins(threads);
  return threads
    .filter((t) => t.archived_ms == null)
    .sort((a, b) => {
      const pa = pins.get(a.thread_id) ?? -1;
      const pb = pins.get(b.thread_id) ?? -1;
      if ((pa >= 0) !== (pb >= 0)) return pa >= 0 ? -1 : 1;
      if (pa !== pb) return pb - pa;
      return b.updated_ms - a.updated_ms;
    });
}

function pick<T extends object>(o: T, keys: string[]): Partial<T> {
  const out: Partial<T> = {};
  for (const k of keys) (out as Record<string, unknown>)[k] = (o as Record<string, unknown>)[k];
  return out;
}
