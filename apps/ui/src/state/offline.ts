import { type Accessor, createSignal } from "solid-js";
import type { Rpc, RpcError } from "../gen/proto";
import { isChannelZero } from "../protocol/secret-rpcs";

/**
 * The offline queue (SPEC §10.7, `docs/M5-INTERFACES.md` §10). While a phone is disconnected (or
 * killed and relaunched), the mutations the user made keep the `op_id` minted when they acted,
 * stay in a persisted queue, show as pending, and go out in order after the next `Welcome`.
 * The daemon dedups mutations per principal by `op_id` for 24 h (SPEC §3), so a re-send of
 * something that already ran is answered from that record instead of running twice.
 *
 * The `Environment` owns sending (`EnvironmentInit.outbox`); this file owns what survives a
 * restart and what the user sees:
 *
 * - `added` when a mutation is created, `sent` each time it goes on the wire, `settled` with
 *   the reply. Entries leave the queue when settled, except failures the user should see
 *   (`stale`, `failed`), which stay until dismissed.
 * - `restore` hands the entries back to a new `Environment` on launch. An entry that was sent
 *   once but has no reply and whose first send is older than {@link DEDUP_SAFE_MS} is not
 *   re-sent: the daemon may have forgotten its `op_id` and could run it a second time. It is
 *   shown as `expired` instead, for the user to retry or drop.
 * - Approvals answered offline are ordinary `request.answer` calls; an `already_resolved`
 *   reply (someone else answered first) marks them `stale`.
 *
 * Only user-visible thread mutations are kept ({@link QUEUED_RPCS}): every one names a thread, so
 * the thread's queue strip shows (and can dismiss) it, and every one is a thread-actor commit
 * that writes an `op_id` receipt, so a re-send after a restart is answered from the receipt.
 * Everything else (settings, accounts, MCP, push registration, and above all the secret-class
 * calls on channel 0) is never written here: it keeps its `op_id` and in-session re-send in the
 * `Environment`, and is forgotten when the app closes.
 *
 * Storage is the app's own synchronous storage (localStorage; in the Tauri phone app that is
 * the WKWebView's persistent store), so the queue is available before the first frame. Entries
 * larger than {@link MAX_ENTRY_BYTES} (inline attachments) stay in memory only.
 */

/** The daemon keeps `op_id`s for 24 h; re-sends of a sent entry stop an hour before that. */
export const DEDUP_SAFE_MS = 23 * 60 * 60 * 1000;
/** Persisted entries are capped so the queue never fills app storage. */
export const MAX_ENTRY_BYTES = 128 * 1024;
export const MAX_ENTRIES = 200;

export type QueuedStatus =
  /** Waiting for a connection, or sent and waiting for its reply. */
  | "pending"
  /** The request it answered was already resolved (or the thing it acted on is gone). */
  | "stale"
  /** The daemon refused it. */
  | "failed"
  /** Sent once, no reply, and too old to re-send safely (see `DEDUP_SAFE_MS`). */
  | "expired";

export interface QueuedOp {
  opId: string;
  rpc: Rpc;
  /** When the user acted (ms since epoch). */
  at: number;
  /** First time it went on the wire, if ever. */
  firstSentMs?: number;
  status: QueuedStatus;
  error?: string;
}

/** What `Environment` reports to, and restores from (`EnvironmentInit.outbox`). */
export interface Outbox {
  /** Entries to send after the first `Welcome` (in this order), restored at construction. */
  restore(): { opId: string; rpc: Rpc }[];
  added(opId: string, rpc: Rpc): void;
  sent(opId: string): void;
  settled(opId: string, outcome: { ok: true } | { ok: false; error: RpcError }): void;
}

export interface OutboxStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

/** The mutations this queue persists (see above). */
export const QUEUED_RPCS: ReadonlySet<Rpc["type"]> = new Set<Rpc["type"]>(["turn.send", "turn.steer", "turn.stop", "request.answer", "comment.add"]);

/** Whether `rpc` is kept across restarts. Channel-0 (secret) calls never are. */
export function isQueued(rpc: Rpc): boolean {
  return QUEUED_RPCS.has(rpc.type) && !isChannelZero(rpc);
}

/** Errors after which re-sending is pointless and the user should see why. */
const STALE_CODES = new Set(["already_resolved", "not_found", "conflict"]);

function storage(): OutboxStorage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Short human label of a queued mutation for the pending list. */
export function describeOp(rpc: Rpc): string {
  switch (rpc.type) {
    case "turn.send":
      return `Prompt: ${truncate(rpc.input.text)}`;
    case "turn.steer":
      return `Steer: ${truncate(rpc.input.text)}`;
    case "turn.stop":
      return "Stop the turn";
    case "request.answer":
      return `Answer: ${rpc.answer.type}`;
    case "comment.add":
      return "Comment";
    default:
      return rpc.type;
  }
}

function truncate(s: string, n = 60): string {
  const one = s.replace(/\s+/g, " ").trim();
  return one.length > n ? `${one.slice(0, n - 1)}…` : one || "(attachments)";
}

/** One environment's persisted queue. */
export class OfflineQueue implements Outbox {
  readonly entries: Accessor<QueuedOp[]>;
  readonly #set: (v: QueuedOp[]) => void;
  readonly #key: string;
  readonly #storage: OutboxStorage | null;
  readonly #now: () => number;
  /** Entries too large to persist; known only to this process. */
  readonly #memoryOnly = new Set<string>();
  #list: QueuedOp[];

  constructor(envId: string, opts: { storage?: OutboxStorage | null; now?: () => number } = {}) {
    this.#key = `tandem.outbox.${envId}`;
    this.#storage = opts.storage === undefined ? storage() : opts.storage;
    this.#now = opts.now ?? Date.now;
    this.#list = this.#load();
    const [entries, set] = createSignal<QueuedOp[]>(this.#list);
    this.entries = entries;
    this.#set = set;
  }

  /** Entries still waiting to go out or for their reply. */
  pending(): QueuedOp[] {
    return this.entries().filter((e) => e.status === "pending");
  }

  /** Entries the user should look at (stale, failed, expired). */
  problems(): QueuedOp[] {
    return this.entries().filter((e) => e.status !== "pending");
  }

  restore(): { opId: string; rpc: Rpc }[] {
    const now = this.#now();
    let changed = false;
    const out: { opId: string; rpc: Rpc }[] = [];
    this.#list = this.#list.map((e) => {
      if (e.status !== "pending") return e;
      if (e.firstSentMs !== undefined && now - e.firstSentMs > DEDUP_SAFE_MS) {
        changed = true;
        return { ...e, status: "expired", error: "sent over a day ago without a reply; it may have run" };
      }
      out.push({ opId: e.opId, rpc: e.rpc });
      return e;
    });
    if (changed) this.#commit();
    return out;
  }

  added(opId: string, rpc: Rpc): void {
    if (!isQueued(rpc)) return;
    if (this.#list.some((e) => e.opId === opId)) return;
    const entry: QueuedOp = { opId, rpc, at: this.#now(), status: "pending" };
    if (JSON.stringify(entry).length > MAX_ENTRY_BYTES) this.#memoryOnly.add(opId);
    this.#list = [...this.#list, entry];
    this.#commit();
  }

  sent(opId: string): void {
    const e = this.#list.find((x) => x.opId === opId);
    if (!e || e.firstSentMs !== undefined) return;
    this.#replace(opId, { ...e, firstSentMs: this.#now() });
  }

  settled(opId: string, outcome: { ok: true } | { ok: false; error: RpcError }): void {
    const e = this.#list.find((x) => x.opId === opId);
    if (!e) return;
    if (outcome.ok) {
      this.#remove(opId);
      return;
    }
    const code = outcome.error.code;
    // A turn that already finished cannot be stopped: nothing for the user to do.
    if (e.rpc.type === "turn.stop" && STALE_CODES.has(code)) return this.#remove(opId);
    this.#replace(opId, { ...e, status: STALE_CODES.has(code) ? "stale" : "failed", error: outcome.error.message });
  }

  /** Drops an entry the user dismissed (or cancelled before it went out). */
  dismiss(opId: string): void {
    this.#remove(opId);
  }

  #replace(opId: string, next: QueuedOp): void {
    this.#list = this.#list.map((e) => (e.opId === opId ? next : e));
    this.#commit();
  }

  #remove(opId: string): void {
    this.#memoryOnly.delete(opId);
    this.#list = this.#list.filter((e) => e.opId !== opId);
    this.#commit();
  }

  #load(): QueuedOp[] {
    try {
      const raw: unknown = JSON.parse(this.#storage?.getItem(this.#key) ?? "[]");
      if (!Array.isArray(raw)) return [];
      const kept = (raw as QueuedOp[]).filter(
        (e) =>
          e && typeof e.opId === "string" && typeof e.rpc === "object" && e.rpc !== null && typeof e.at === "number" && isQueued(e.rpc),
      );
      // Entries an older build persisted that this one would not (secret-class calls among
      // them) are wiped from disk now, not at the next write.
      if (kept.length !== raw.length) {
        if (kept.length === 0) this.#storage?.removeItem(this.#key);
        else this.#storage?.setItem(this.#key, JSON.stringify(kept));
      }
      return kept;
    } catch {
      return [];
    }
  }

  #commit(): void {
    // Settled problems beyond the cap go first, then the oldest.
    if (this.#list.length > MAX_ENTRIES) {
      const pending = this.#list.filter((e) => e.status === "pending");
      const rest = this.#list.filter((e) => e.status !== "pending");
      this.#list = [...rest.slice(Math.max(0, rest.length - Math.max(0, MAX_ENTRIES - pending.length))), ...pending].slice(-MAX_ENTRIES);
      this.#list.sort((a, b) => a.at - b.at);
    }
    this.#set?.(this.#list);
    const keep = this.#list.filter((e) => !this.#memoryOnly.has(e.opId));
    try {
      if (keep.length === 0) this.#storage?.removeItem(this.#key);
      else this.#storage?.setItem(this.#key, JSON.stringify(keep));
    } catch {
      // Full or blocked storage: the queue still works for this session.
    }
  }
}

/** Queues by environment id, created on first use; one per environment for the whole window. */
const queues = new Map<string, OfflineQueue>();

export function offlineQueue(envId: string): OfflineQueue {
  let q = queues.get(envId);
  if (!q) queues.set(envId, (q = new OfflineQueue(envId)));
  return q;
}
