import type { ThreadStatus, ThreadSummary } from "../../gen/proto";
import type { DevicePrefs } from "../../state/device";

export type NotificationKind = "turnCompleted" | "needsInput" | "failed";

export interface TandemNotification {
  kind: NotificationKind;
  title: string;
  body: string;
  envId: string;
  threadId: string;
  /** Collapses repeats for the same thread (one live notification per thread). */
  tag: string;
}

export interface NotifyContext {
  envId: string;
  envLabel: string;
  /** The thread the user is looking at, when the window has focus. */
  focusedThread: string | null;
  prefs: DevicePrefs["notify"];
}

const WAITING: ReadonlySet<ThreadStatus> = new Set(["waiting_for_approval", "waiting_for_input"]);

/**
 * Which desktop notification a summary change deserves (R6 §3.21). Nothing on the first sighting
 * of a thread (a reconnect would replay every status), for archived threads, for the thread the
 * user is watching, or for a user's own interrupt.
 */
export function notificationFor(prev: ThreadSummary | undefined, next: ThreadSummary, ctx: NotifyContext): TandemNotification | null {
  if (!prev || !ctx.prefs.enabled) return null;
  if (prev.status === next.status) return null;
  if (next.archived_ms != null) return null;
  if (ctx.focusedThread === next.thread_id) return null;
  const title = next.title || "Untitled";
  const base = { envId: ctx.envId, threadId: next.thread_id, tag: `${ctx.envId}:${next.thread_id}` };
  if (WAITING.has(next.status) && !WAITING.has(prev.status)) {
    if (!ctx.prefs.needsInput) return null;
    const what = next.status === "waiting_for_approval" ? "needs your approval" : "has a question for you";
    return { ...base, kind: "needsInput", title: `${title} ${what}`, body: ctx.envLabel };
  }
  if (next.status === "error") {
    if (!ctx.prefs.failed) return null;
    return { ...base, kind: "failed", title: `${title} failed`, body: ctx.envLabel };
  }
  if (next.status === "idle" && (prev.status === "running" || WAITING.has(prev.status))) {
    if (!ctx.prefs.turnCompleted) return null;
    return { ...base, kind: "turnCompleted", title: `${title} finished`, body: ctx.envLabel };
  }
  return null;
}

/** Threads waiting on the user, for the window-title badge. */
export function attentionCount(threads: readonly ThreadSummary[]): number {
  return threads.filter((t) => t.archived_ms == null && WAITING.has(t.status)).length;
}

export function badgeTitle(base: string, count: number): string {
  return count > 0 ? `(${count}) ${base}` : base;
}

const BUSY: ReadonlySet<ThreadStatus> = new Set(["running", "waiting_for_approval", "waiting_for_input"]);

/**
 * Threads whose turn finished while the user was not looking at them (`env:thread` keys), for
 * the dock badge. A finish (busy → idle, error or interrupted) off-screen adds the thread; a new
 * turn or archiving removes it, and so does looking at it ({@link markSeen}).
 */
export function updateUnseen(
  unseen: ReadonlySet<string>,
  prev: ThreadSummary | undefined,
  next: ThreadSummary,
  ctx: { envId: string; focusedThread: string | null },
): ReadonlySet<string> {
  const key = `${ctx.envId}:${next.thread_id}`;
  const finished = !!prev && BUSY.has(prev.status) && !BUSY.has(next.status);
  const add = finished && next.archived_ms == null && ctx.focusedThread !== next.thread_id;
  const remove = BUSY.has(next.status) || next.archived_ms != null || ctx.focusedThread === next.thread_id;
  if (add && !unseen.has(key)) return new Set(unseen).add(key);
  if (remove && !add && unseen.has(key)) {
    const n = new Set(unseen);
    n.delete(key);
    return n;
  }
  return unseen;
}

export function markSeen(unseen: ReadonlySet<string>, envId: string, threadId: string): ReadonlySet<string> {
  const key = `${envId}:${threadId}`;
  if (!unseen.has(key)) return unseen;
  const n = new Set(unseen);
  n.delete(key);
  return n;
}

/** The dock badge: threads waiting on the user plus turns that finished unseen. */
export function badgeCount(waiting: number, unseen: ReadonlySet<string>): number {
  return waiting + unseen.size;
}

