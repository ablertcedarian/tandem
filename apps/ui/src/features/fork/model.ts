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

/**
 * The text a side question sends: earlier answered exchanges of this side chat first (the aside
 * session is thrown away after each answer, so follow-ups carry them), then the question.
 */
export function asideText(earlier: readonly Exchange[], question: string): string {
  const done = earlier.filter((e) => e.answer !== undefined);
  if (done.length === 0) return question.trim();
  const history = done.map((e) => `Q: ${e.question.trim()}\nA: ${e.answer!.trim()}`).join("\n\n");
  return `Earlier in this side chat:\n\n${history}\n\nFollow-up: ${question.trim()}`;
}

/** What "Send to thread" posts: the side question and its answer as one message. */
export function threadMessage(e: Exchange): string {
  return `From a side question:\n\n> ${e.question.trim().replace(/\n/g, "\n> ")}\n\n${(e.answer ?? "").trim()}`;
}
