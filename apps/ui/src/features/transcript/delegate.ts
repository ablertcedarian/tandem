import type { ItemMeta, ThreadStatus, ThreadSummary } from "../../gen/proto";

/**
 * A `delegate_task` subagent item (tandem's cross-harness delegation, SPEC §7): the daemon
 * posts it in the parent transcript with `tool_name: "delegate_task"` and the child thread in
 * `input`. Native subagents return `null`.
 */
export interface DelegatedTask {
  childThreadId: string;
  /** "Claude", "Codex", "Gemini" or the ACP agent's id. */
  harness: string;
  model: string | null;
  /** "shared" (the parent's checkout, supervised) or "worktree". */
  workspace: "shared" | "worktree";
}

const HARNESS_LABEL: Record<string, string> = {
  claude: "Claude",
  codex: "Codex",
  antigravity: "Gemini",
  agy: "Gemini",
  gemini: "Gemini",
  "gemini-cli": "Gemini",
};

export function delegatedTask(meta: ItemMeta): DelegatedTask | null {
  if (meta.tool_name !== "delegate_task" || meta.mcp_server !== "tandem") return null;
  const input = meta.input as Record<string, unknown> | null | undefined;
  if (!input || typeof input !== "object") return null;
  const child = input.child_thread_id;
  if (typeof child !== "string" || !child) return null;
  const harness = typeof input.harness === "string" ? input.harness : "agent";
  return {
    childThreadId: child,
    harness: HARNESS_LABEL[harness.toLowerCase()] ?? harness,
    model: typeof input.model === "string" && input.model ? input.model : null,
    workspace: input.workspace === "worktree" ? "worktree" : "shared",
  };
}

/** The badge text: harness, and model when one was asked for. */
export function delegateBadge(t: DelegatedTask): string {
  return t.model ? `${t.harness} · ${t.model}` : t.harness;
}

const LIVE: Partial<Record<ThreadStatus, string>> = {
  running: "running",
  waiting_for_approval: "needs approval",
  waiting_for_input: "needs input",
};

/**
 * What the child is doing right now, from its thread summary, while the parent's item is still
 * in progress (`null` once the item settled or the child is unknown here). `status` is the
 * thread status, which names the badge's CSS class.
 */
export function liveChildStatus(
  child: ThreadSummary | undefined,
  itemInProgress: boolean,
): { status: ThreadStatus; label: string } | null {
  if (!child || !itemInProgress) return null;
  const label = LIVE[child.status];
  return label ? { status: child.status, label } : null;
}
