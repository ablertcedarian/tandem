import type { ThreadSummary } from "../../gen/proto";
import type { ItemModel, ThreadModel } from "../../state/thread";

/**
 * "Rewind to here" (`thread.rewind`): which messages offer it and when it is unavailable. Only a
 * prompt that started a turn can be reverted to; the daemon cuts the conversation there.
 */
export type RewindOffer = { offered: false } | { offered: true; disabled: string | null; /** A turn is running: it is stopped first. */ stops?: boolean };

export function rewindOffer(thread: ThreadModel, item: ItemModel): RewindOffer {
  if (item.kind !== "user_message" || !item.runId) return { offered: false };
  const order = thread.order();
  const at = order.indexOf(item.id);
  if (at < 0) return { offered: false };
  // A steer joins a running turn: the turn's first item is the prompt that started it.
  const first = order.find((id) => thread.item(id)?.runId === item.runId);
  if (first !== item.id) return { offered: false };
  if (item.status() === "in_progress" || item.provisional()) return { offered: true, disabled: "This message is still being sent" };
  if (thread.activeRun()) {
    // Stopping the turn would start the next queued message.
    if (thread.queue().length > 0) return { offered: true, disabled: "Remove the queued messages first" };
    return { offered: true, disabled: null, stops: true };
  }
  if (order.slice(at + 1).some((id) => thread.item(id)?.status() === "in_progress")) {
    return { offered: true, disabled: "Work after this message is still running" };
  }
  return { offered: true, disabled: null };
}

/** The thread's prompts that can be rewound to, newest first, from the items held. */
export function rewindPoints(thread: ThreadModel): ItemModel[] {
  return thread
    .order()
    .map((id) => thread.item(id))
    .filter((i): i is ItemModel => !!i && rewindOffer(thread, i).offered)
    .reverse();
}

/** Files can be restored only in a thread that works in a project (its checkpoints are git). */
export function rewindCanRestoreFiles(summary: ThreadSummary | null): boolean {
  return !!summary && (!!summary.project_id || !!summary.worktree);
}

/** What the confirmation says will happen. */
export function rewindSummary(files: boolean, stops = false): string {
  const effect = files ? "Files go back to how they were before it." : "Files are not changed.";
  return `${stops ? "The running turn is stopped first. " : ""}This message and everything after it are removed from the conversation. ${effect} The message goes back into the composer to edit and send again.`;
}
