/** Pure helpers of the side chat (`thread.aside`), kept apart from the panel for tests. */

export interface Exchange {
  id: number;
  question: string;
  /** When it was asked (`Date.now()`), for the waiting timer. */
  askedMs?: number;
  answer?: string;
  error?: string;
  /** The answer came from a fork of the thread's own session (else a handoff). */
  native?: boolean;
  sent?: boolean;
}

/** How much of a side chat's earlier exchanges a follow-up carries (about 30k tokens). */
export const HISTORY_BYTES = 128 * 1024;

const bytes = (s: string) => new TextEncoder().encode(s).length;

/**
 * The text a side question sends: earlier answered exchanges of this side chat first (the aside
 * session is thrown away after each answer, so follow-ups carry them), then the question. The
 * whole stays within `max` bytes by leaving out the oldest exchanges; the question never shrinks.
 */
export function asideText(earlier: readonly Exchange[], question: string, max = HISTORY_BYTES): string {
  const q = question.trim();
  const done = earlier.filter((e) => e.answer !== undefined).map((e) => `Q: ${e.question.trim()}\nA: ${e.answer!.trim()}`);
  if (done.length === 0) return q;
  // Room for the wording around the exchanges.
  let room = max - bytes(q) - 160;
  let from = done.length;
  while (from > 0) {
    room -= bytes(done[from - 1]!) + 2;
    if (room < 0) break;
    from--;
  }
  if (from === done.length) return q;
  const note = from > 0 ? " (its oldest questions are left out)" : "";
  return `Earlier in this side chat${note}:\n\n${done.slice(from).join("\n\n")}\n\nFollow-up: ${q}`;
}

/** The byte limit a machine's refusal of a side question names (older daemons take 32 KiB). */
export function asideLimit(message: string): number | null {
  const m = /side question is at most (\d+) bytes/.exec(message);
  return m ? Number(m[1]) : null;
}

/** A side chat's tab: its first question, or its number while it is empty. */
export function chatTitle(list: readonly Exchange[], n: number): string {
  const first = list[0]?.question.trim().replace(/\s+/g, " ");
  if (!first) return `Chat ${n}`;
  return first.length > 18 ? `${first.slice(0, 17).trimEnd()}…` : first;
}

/** What "Send to thread" posts: the side question and its answer as one message. */
export function threadMessage(e: Exchange): string {
  return `From a side question:\n\n> ${e.question.trim().replace(/\n/g, "\n> ")}\n\n${(e.answer ?? "").trim()}`;
}
