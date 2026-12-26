import type { ThreadRecap, ThreadStatus } from "../../gen/proto";

/** The newest run any loaded item belongs to: what a recap has to cover to be current. */
export function lastRunId(items: Iterable<{ runId: string | null } | undefined>): string | null {
  let last: string | null = null;
  for (const i of items) if (i?.runId) last = i.runId;
  return last;
}

/** The agent is working or waiting on an answer: the live view says more than a recap. */
export function recapHidden(status: ThreadStatus | undefined, activeRun: string | null): boolean {
  return activeRun !== null || status === "running" || status === "waiting_for_approval" || status === "waiting_for_input";
}

/** A turn ran after the recap was written (its update is on the way, or failed). */
export function recapStale(recap: ThreadRecap, lastRun: string | null): boolean {
  return lastRun !== null && lastRun !== recap.run_id;
}
