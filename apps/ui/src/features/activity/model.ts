import type { ItemKind, ItemStatus, ThreadStatus } from "../../gen/proto";

/**
 * The running turn's status line (like Claude Code's "✻ Thinking… 12s · ↓ 1.2k tokens"): what
 * the agent is doing now, how long the turn has run, and how much it has written.
 */

export interface ActivityItem {
  kind: ItemKind;
  status: ItemStatus;
  parent: string | null;
}

const VERB: Partial<Record<ItemKind, string>> = {
  reasoning: "Thinking",
  assistant_message: "Writing",
  plan: "Planning",
  tool_call: "Working",
  command: "Running a command",
  file_change: "Editing files",
  mcp_tool_call: "Using a tool",
  web_search: "Searching the web",
  subagent: "Waiting on a subagent",
};

/** What the agent is doing: the newest top-level item still in progress, newest first. */
export function activityVerb(status: ThreadStatus | undefined, newestFirst: Iterable<ActivityItem>): string {
  if (status === "waiting_for_approval") return "Waiting for your approval";
  if (status === "waiting_for_input") return "Waiting for your answer";
  let seen = 0;
  for (const i of newestFirst) {
    if (++seen > 40) break;
    if (i.kind === "user_message") break;
    if (i.status === "in_progress" && !i.parent) return VERB[i.kind] ?? "Working";
  }
  return "Thinking";
}

/** `9s`, `1m 05s`, `1h 02m`. */
export function formatElapsed(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(m / 60)}h ${String(m % 60).padStart(2, "0")}m`;
}

/** `850`, `1.2k`, `34k`, `1.5M`. */
export function formatTokens(n: number): string {
  if (n < 1000) return String(n);
  if (n < 10_000) return `${(n / 1000).toFixed(1).replace(/\.0$/, "")}k`;
  if (n < 1_000_000) return `${Math.round(n / 1000)}k`;
  return `${(n / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
}
