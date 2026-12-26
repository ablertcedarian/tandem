import type { ItemKind, ItemStatus } from "../../gen/proto";

/**
 * Turns the flat item list into transcript rows (R6 §3.14): consecutive work items of one run
 * fold into an activity group, and items a native subagent produced nest under it, read-only
 * (R6 §3.12). Pure, so the folding rules are unit-tested without a DOM.
 */

/** Work items that fold into activity groups. Messages, plans and notices never fold. */
export const ACTIVITY_KINDS: ReadonlySet<ItemKind> = new Set<ItemKind>([
  "reasoning",
  "tool_call",
  "command",
  "file_change",
  "mcp_tool_call",
  "web_search",
]);

export interface RowInput {
  id: string;
  kind: ItemKind;
  status: ItemStatus;
  runId: string | null;
  parentId: string | null;
  /** Produced an artifact version (features/artifacts): never folds into a group or hides. */
  pinned?: boolean;
}

export type Row =
  | { type: "item"; id: string; key: string; nested: boolean }
  | { type: "group"; id: string; key: string; items: string[]; expanded: boolean; live: boolean };

export interface Folded {
  rows: Row[];
  /** Subagent item id → the ids of items it produced, in order. */
  children: Map<string, string[]>;
}

/**
 * `expanded` holds explicit user toggles by group id; a group nobody toggled is open while its
 * run is live and it is the newest row (so running work streams in view), and folded otherwise.
 */
/**
 * Activity-log modes (R6 #42): "all" shows every work item; "hide_successful" drops work items
 * that completed successfully, keeping running, failed, declined and interrupted ones.
 * Messages, plans, notices and approvals never fold or hide, so the last assistant message and
 * every open approval stay visible.
 */
export type ActivityMode = "all" | "hide_successful";

export function foldRows(
  all: readonly RowInput[],
  activeRun: string | null,
  expanded: ReadonlyMap<string, boolean>,
  mode: ActivityMode = "all",
): Folded {
  const folds = (i: RowInput) => ACTIVITY_KINDS.has(i.kind) && !i.pinned;
  const items = mode === "hide_successful" ? all.filter((i) => !(folds(i) && i.status === "completed")) : all;
  const subagents = new Set(items.filter((i) => i.kind === "subagent").map((i) => i.id));
  const children = new Map<string, string[]>();
  const top: RowInput[] = [];
  for (const i of items) {
    if (i.parentId && subagents.has(i.parentId)) {
      const list = children.get(i.parentId) ?? [];
      list.push(i.id);
      children.set(i.parentId, list);
    } else top.push(i);
  }
  const rows: Row[] = [];
  let k = 0;
  while (k < top.length) {
    const first = top[k]!;
    if (!folds(first)) {
      rows.push({ type: "item", id: first.id, key: first.id, nested: false });
      k++;
      continue;
    }
    let end = k + 1;
    while (end < top.length && folds(top[end]!) && top[end]!.runId === first.runId) end++;
    const run = top.slice(k, end);
    if (run.length === 1) {
      rows.push({ type: "item", id: first.id, key: first.id, nested: false });
    } else {
      const id = `g:${first.id}`;
      const trailing = end === top.length;
      const live = trailing && first.runId !== null && first.runId === activeRun;
      const open = expanded.get(id) ?? false;
      rows.push({ type: "group", id, key: id, items: run.map((r) => r.id), expanded: open, live });
      if (open) for (const r of run) rows.push({ type: "item", id: r.id, key: r.id, nested: true });
    }
    k = end;
  }
  return { rows, children };
}

const NOUN: Partial<Record<ItemKind, [string, string]>> = {
  reasoning: ["thought", "thoughts"],
  tool_call: ["tool call", "tool calls"],
  command: ["command", "commands"],
  file_change: ["edit", "edits"],
  mcp_tool_call: ["MCP call", "MCP calls"],
  web_search: ["search", "searches"],
};

/** "3 commands, 2 edits" for a group header, most frequent first. */
export function summarizeKinds(kinds: readonly ItemKind[]): string {
  const counts = new Map<ItemKind, number>();
  for (const k of kinds) counts.set(k, (counts.get(k) ?? 0) + 1);
  return [...counts.entries()]
    .sort((a, b) => b[1] - a[1])
    .map(([k, n]) => {
      const [one, many] = NOUN[k] ?? [k, k];
      return `${n} ${n === 1 ? one : many}`;
    })
    .join(", ");
}

/** A one-line description of a tool item from its metadata. */
export function toolTitle(meta: { title?: string | null; tool_name?: string | null; input?: unknown; paths?: string[]; mcp_server?: string | null }): string {
  if (meta.title) return meta.title;
  const input = meta.input as Record<string, unknown> | string | null | undefined;
  if (typeof input === "string") return input;
  if (input && typeof input === "object") {
    for (const key of ["command", "cmd", "file_path", "path", "pattern", "query", "url", "description"]) {
      const v = input[key];
      if (typeof v === "string" && v) return v;
      if (Array.isArray(v) && v.every((x) => typeof x === "string")) return v.join(" ");
    }
  }
  if (meta.paths?.length) return meta.paths.join(", ");
  if (meta.tool_name) return meta.mcp_server ? `${meta.mcp_server}.${meta.tool_name}` : meta.tool_name;
  return "";
}

export interface ToolQuestion {
  question: string;
  options: string[];
  multi: boolean;
}

/**
 * The questions a tool call puts to the user, when its input is a question tool's (Gemini's
 * `ask_question`: `{questions: [{question, options, is_multi_select}]}`). Such a call ends the
 * agent's turn and the user's next message is the answer, so the row has to show what was asked.
 * Claude's `AskUserQuestion` has the same input but is answered in its request card.
 */
export function toolQuestions(meta: { tool_name?: string | null; input?: unknown }): ToolQuestion[] {
  if (meta.tool_name === "AskUserQuestion") return [];
  const input = meta.input as { questions?: unknown } | null | undefined;
  if (!input || typeof input !== "object" || !Array.isArray(input.questions)) return [];
  const out: ToolQuestion[] = [];
  for (const q of input.questions as unknown[]) {
    if (!q || typeof q !== "object") continue;
    const r = q as Record<string, unknown>;
    if (typeof r.question !== "string" || !r.question.trim()) continue;
    const options = Array.isArray(r.options)
      ? r.options
          .map((o) => (typeof o === "string" ? o : o && typeof o === "object" && typeof (o as { label?: unknown }).label === "string" ? ((o as { label: string }).label) : ""))
          .filter((o) => o.trim())
      : [];
    out.push({ question: r.question, options, multi: r.is_multi_select === true || r.multiSelect === true });
  }
  return out;
}

/** The last `n` lines of streaming output (running commands show their tail). */
export function tailLines(text: string, n: number): { text: string; hidden: number } {
  let end = text.length;
  if (text.endsWith("\n")) end--;
  let at = end;
  let lines = 0;
  while (at > 0 && lines < n) {
    at = text.lastIndexOf("\n", at - 1);
    if (at < 0) break;
    lines++;
  }
  if (at <= 0) return { text, hidden: 0 };
  const hidden = text.slice(0, at).split("\n").length;
  return { text: text.slice(at + 1), hidden };
}

/**
 * Whether two folds of the same row render the same. Rows are rebuilt on every change to the
 * thread; the transcript keeps a row's view (and its local state, such as an open "Thought")
 * unless this says it changed.
 */
export function sameRow(a: Row | undefined, b: Row | undefined): boolean {
  if (a === b) return true;
  if (!a || !b || a.type !== b.type || a.id !== b.id) return false;
  if (a.type === "item") return a.nested === (b as typeof a).nested;
  const g = b as typeof a;
  return a.expanded === g.expanded && a.live === g.live && a.items.length === g.items.length && a.items.every((x, i) => x === g.items[i]);
}
