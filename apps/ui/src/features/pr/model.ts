import type { AutofixEvent, AutofixInfo, PrSource, PullRequestEntry, PullRequestInfo, RpcOk } from "../../gen/proto";

/** What `pr.*` answers, as the PR feature keeps it: the first PR (for the chip) and the list. */
export interface PrView {
  pr: PullRequestInfo | null;
  autofix: AutofixInfo;
  note: string | null;
  prs: PullRequestEntry[];
}

export const NO_AUTOFIX: AutofixInfo = { enabled: false, fixes: 0 };

export function viewOf(ok: RpcOk): PrView | null {
  if (ok.type !== "pull_request") return null;
  const pr = ok.pr ?? null;
  // A daemon from before PR lists answers with one PR only.
  const one: PullRequestEntry[] = pr ? [{ url: pr.url, source: ok.autofix.bound_pr ? "added" : "branch", info: pr, autofix: ok.autofix }] : [];
  return { pr, autofix: ok.autofix, note: ok.note ?? null, prs: ok.prs?.length ? ok.prs : one };
}

/** Whether any PR of the thread has Auto-fix on. */
export function anyAutofix(v: PrView | null): boolean {
  return !!v?.prs.some((e) => e.autofix.enabled);
}

const SOURCE: Record<PrSource, string> = { branch: "this branch", opened: "opened here", added: "added", mentioned: "linked here" };

/** Why a PR is listed, in two words. */
export function sourceLabel(s: PrSource): string {
  return SOURCE[s];
}

/** `owner/repo` from a PR url, or the url when it is not one. */
export function repoOf(url: string): string {
  const m = /^https:\/\/[^/]+\/([^/]+\/[^/]+)\/pull\/\d+/.exec(url);
  return m?.[1] ?? url;
}

/** The number in a PR url, for a card `gh` could not read. */
export function numberOf(url: string): number | null {
  const m = /\/pull\/(\d+)/.exec(url);
  return m ? Number(m[1]) : null;
}

export type PrTone = "ok" | "pending" | "failing" | "draft" | "merged" | "closed" | "conflict";

/** One word for the chip's colour: what most needs attention first. */
export function toneOf(pr: PullRequestInfo): PrTone {
  if (pr.state === "merged") return "merged";
  if (pr.state === "closed") return "closed";
  if (pr.mergeable === "conflicting") return "conflict";
  if (pr.checks.failed > 0) return "failing";
  if (pr.checks.pending > 0) return "pending";
  if (pr.is_draft) return "draft";
  return "ok";
}

/** `3 passed · 1 failing · 2 running`, or `No checks`. */
export function checksSummary(pr: PullRequestInfo): string {
  const c = pr.checks;
  const parts = [
    c.passed ? `${c.passed} passed` : "",
    c.failed ? `${c.failed} failing` : "",
    c.pending ? `${c.pending} running` : "",
  ].filter(Boolean);
  return parts.length ? parts.join(" · ") : "No checks";
}

/** The state word next to the number: Draft, Open, Merged, Closed. */
export function stateLabel(pr: PullRequestInfo): string {
  if (pr.state === "merged") return "Merged";
  if (pr.state === "closed") return "Closed";
  return pr.is_draft ? "Draft" : "Open";
}

const REVIEW: Record<string, string> = {
  APPROVED: "Approved",
  CHANGES_REQUESTED: "Changes requested",
  REVIEW_REQUIRED: "Review required",
};

export function reviewLabel(pr: PullRequestInfo): string | null {
  return pr.review_decision ? (REVIEW[pr.review_decision] ?? pr.review_decision.toLowerCase().replace(/_/g, " ")) : null;
}

/** How often the chip asks for status while a thread is open. */
export const POLL_MS = 30_000;

/** `just now`, `5 min ago`, `3 h ago`, or a date: when an auto-fix event happened. */
export function ago(ms: number, now = Date.now()): string {
  const s = Math.max(0, Math.round((now - ms) / 1000));
  if (s < 45) return "just now";
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min ago`;
  const h = Math.round(m / 60);
  if (h < 24) return `${h} h ago`;
  return new Date(ms).toLocaleDateString();
}

/** The auto-fix log, newest first, as the panel lists it. */
export function logOf(a: AutofixInfo, max = 8): AutofixEvent[] {
  return (a.log ?? []).slice(-max).reverse();
}

/** The line under the Auto-fix switch: what it is doing, or what it would watch. */
export function autofixStatus(a: AutofixInfo, pr: PullRequestInfo): string {
  if (a.enabled) return a.watching ?? `Watching #${pr.number}`;
  if (pr.state === "open") return "Off.";
  if (a.watching?.startsWith("Stopped")) return a.watching;
  return `#${pr.number} is ${pr.state}: nothing to watch.`;
}

/** A `pr.add` input that the daemon will take: `12`, `#12` or a PR url. */
export function isPrRef(s: string): boolean {
  const t = s.trim();
  return /^#?\d+$/.test(t) && !/^#?0+$/.test(t) ? true : /^https:\/\/\S+\/pull\/\d+/.test(t);
}
