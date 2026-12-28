import type { ThreadSummary } from "../gen/proto";
import type { Environment } from "../state/environment";
import { toast } from "../ui";
import { rememberEnv } from "../features/start/model";

/** Creates a thread; without a project it is a scratch thread (no repository, R6 §3.19). */
export async function createThread(env: Environment, projectId: string | null): Promise<string | null> {
  // A call waits for the machine to come back; with one that cannot be reached, a new thread
  // would look stuck for as long as that takes.
  const problem = env.state() === "connected" ? null : env.lastError();
  if (problem) {
    toast(`${env.label} is not connected: ${problem}`, "warning");
    return null;
  }
  try {
    const ok = await env.call({ type: "thread.create", project_id: projectId });
    rememberEnv(env.id);
    return ok.type === "thread" ? ok.thread.thread_id : null;
  } catch (e) {
    toast(`Could not create the thread: ${(e as Error).message}`, "warning");
    return null;
  }
}

/**
 * Pin, archive and rename show at once and are undone if the daemon refuses: over a slow link
 * to a remote daemon, waiting for its echo made the sidebar feel stuck.
 */
async function optimistic(env: Environment, threadId: string, patch: Partial<ThreadSummary>, rpc: Parameters<Environment["call"]>[0], what: string): Promise<boolean> {
  const undo = env.patchSummary(threadId, patch);
  try {
    await env.call(rpc);
    return true;
  } catch (e) {
    undo();
    toast(`${what}: ${(e as Error).message}`, "warning");
    return false;
  }
}

export function setPinned(env: Environment, threadId: string, pinned: boolean): Promise<boolean> {
  return optimistic(env, threadId, { pinned_ms: pinned ? Date.now() : null }, { type: "thread.pin", thread_id: threadId, pinned }, pinned ? "Pin" : "Unpin");
}

export function setArchived(env: Environment, threadId: string, archived: boolean): Promise<boolean> {
  return optimistic(env, threadId, { archived_ms: archived ? Date.now() : null }, { type: "thread.archive", thread_id: threadId, archived }, archived ? "Archive" : "Unarchive");
}

export function renameThread(env: Environment, threadId: string, title: string): Promise<boolean> {
  const t = title.trim();
  if (!t) return Promise.resolve(false);
  return optimistic(env, threadId, { title: t }, { type: "thread.rename", thread_id: threadId, title: t }, "Rename");
}
