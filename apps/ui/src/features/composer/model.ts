import type { CommandInfo } from "../../gen/proto";

/** Pasting at least this much text turns it into a file attachment (R6 §3.15). */
export const PASTE_ATTACH_BYTES = 32 * 1024;
/** Prompt text limit; longer text should be attached instead. */
export const MAX_PROMPT_CHARS = 120_000;
/** Matches the daemon's MAX_ATTACHMENTS. */
export const MAX_ATTACHMENTS = 100;

export interface Trigger {
  char: "/" | "$";
  /** Text after the trigger character up to the caret. */
  query: string;
  /** Index of the trigger character. */
  start: number;
}

/**
 * The completion menu trigger under the caret: `/command` only at the very start of the prompt
 * (harnesses read slash commands there), `$skill` at the start of any word.
 * `$5` is a currency amount, not a skill. Ported from t3code apps/web/src/composer-logic.ts
 * (detectComposerTrigger).
 */
export function triggerAt(text: string, caret: number): Trigger | null {
  let i = caret;
  while (i > 0 && !/\s/.test(text[i - 1]!)) i--;
  const token = text.slice(i, caret);
  if (token.length === 0) return null;
  const char = token[0];
  if (char === "/" && i === 0) return { char, query: token.slice(1), start: i };
  if (char === "$" && !/^\d/.test(token.slice(1))) return { char, query: token.slice(1), start: i };
  return null;
}

/** Commands for the trigger, prefix matches first, then substring matches. */
export function filterCommands(commands: readonly CommandInfo[], trigger: Trigger, limit = 50): CommandInfo[] {
  const wantSkill = trigger.char === "$";
  const q = trigger.query.toLowerCase();
  const pool = commands.filter((c) => !!c.skill === wantSkill);
  const prefix = pool.filter((c) => c.name.toLowerCase().startsWith(q));
  const inner = pool.filter((c) => !c.name.toLowerCase().startsWith(q) && (c.name.toLowerCase().includes(q) || (q.length >= 3 && (c.description ?? "").toLowerCase().includes(q))));
  return [...prefix, ...inner].slice(0, limit);
}

/** Replaces the trigger token with the chosen command and a trailing space. */
export function applyCompletion(text: string, caret: number, trigger: Trigger, name: string): { text: string; caret: number } {
  const insert = `${trigger.char}${name} `;
  let end = caret;
  while (end < text.length && !/\s/.test(text[end]!)) end++;
  const next = text.slice(0, trigger.start) + insert + text.slice(end).replace(/^ /, "");
  return { text: next, caret: trigger.start + insert.length };
}

export interface RecallState {
  /** Index into the history, counting back from the newest; -1 when editing the draft. */
  index: number;
  /** What the user had typed before recalling. */
  draft: string;
}

export const RECALL_IDLE: RecallState = { index: -1, draft: "" };

/**
 * ArrowUp/ArrowDown prompt recall (R6 §3.15): up walks to older prompts, down walks back and
 * finally restores the unsent draft. Returns null when the key should not be handled.
 */
export function recallStep(history: readonly string[], state: RecallState, dir: "up" | "down", current: string): { state: RecallState; text: string } | null {
  if (dir === "up") {
    const next = state.index + 1;
    if (next >= history.length) return null;
    const draft = state.index === -1 ? current : state.draft;
    return { state: { index: next, draft }, text: history[history.length - 1 - next]! };
  }
  if (state.index === -1) return null;
  const next = state.index - 1;
  if (next === -1) return { state: RECALL_IDLE, text: state.draft };
  return { state: { index: next, draft: state.draft }, text: history[history.length - 1 - next]! };
}

/** A name for pasted text that became an attachment. */
export function pastedName(now: Date = new Date()): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  return `pasted-${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}.txt`;
}

export function formatBytes(n: number): string {
  if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  if (n >= 1024) return `${Math.round(n / 1024)} KB`;
  return `${n} B`;
}
