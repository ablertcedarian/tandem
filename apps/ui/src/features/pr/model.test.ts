import { describe, expect, it } from "vitest";
import type { PullRequestInfo } from "../../gen/proto";
import {
  ago,
  anyAutofix,
  autofixStatus,
  checksSummary,
  isPrRef,
  logOf,
  numberOf,
  repoOf,
  reviewLabel,
  sourceLabel,
  stateLabel,
  toneOf,
  viewOf,
} from "./model";

const base: PullRequestInfo = {
  number: 42,
  url: "https://github.com/acme/app/pull/42",
  title: "Fix login",
  state: "open",
  is_draft: false,
  head_branch: "fix-login",
  head_sha: "abc1234",
  checks: { passed: 3, failed: 0, pending: 0, failing: [] },
  mergeable: "mergeable",
  feedback_count: 0,
};

describe("pr model", () => {
  it("picks the tone that most needs attention", () => {
    expect(toneOf(base)).toBe("ok");
    expect(toneOf({ ...base, is_draft: true })).toBe("draft");
    expect(toneOf({ ...base, checks: { ...base.checks, pending: 1 } })).toBe("pending");
    expect(toneOf({ ...base, checks: { ...base.checks, failed: 1, pending: 1, failing: ["t"] } })).toBe("failing");
    expect(toneOf({ ...base, mergeable: "conflicting", checks: { ...base.checks, failed: 1, failing: ["t"] } })).toBe("conflict");
    expect(toneOf({ ...base, state: "merged", mergeable: "conflicting" })).toBe("merged");
  });

  it("summarises checks, state and review", () => {
    expect(checksSummary({ ...base, checks: { passed: 3, failed: 1, pending: 2, failing: ["t"] } })).toBe("3 passed · 1 failing · 2 running");
    expect(checksSummary({ ...base, checks: { passed: 0, failed: 0, pending: 0, failing: [] } })).toBe("No checks");
    expect(stateLabel({ ...base, is_draft: true })).toBe("Draft");
    expect(stateLabel({ ...base, state: "closed" })).toBe("Closed");
    expect(reviewLabel({ ...base, review_decision: "CHANGES_REQUESTED" })).toBe("Changes requested");
    expect(reviewLabel(base)).toBeNull();
  });

  it("reads pull_request answers only", () => {
    expect(viewOf({ type: "ack" })).toBeNull();
    expect(viewOf({ type: "pull_request", autofix: { enabled: true, fixes: 1 }, note: "No pull request for this branch yet." })).toEqual({
      pr: null,
      autofix: { enabled: true, fixes: 1 },
      note: "No pull request for this branch yet.",
      prs: [],
    });
  });

  it("keeps the daemon's list, or makes one from an older daemon's single PR", () => {
    const infra = { ...base, number: 7, url: "https://github.com/acme/infra/pull/7" };
    const prs = [
      { url: base.url, source: "branch" as const, info: base, autofix: { enabled: false, fixes: 0 } },
      { url: infra.url, source: "opened" as const, info: infra, autofix: { enabled: true, fixes: 1 } },
    ];
    const v = viewOf({ type: "pull_request", pr: base, autofix: { enabled: false, fixes: 0 }, prs });
    expect(v?.prs).toEqual(prs);
    expect(anyAutofix(v)).toBe(true);
    const old = viewOf({ type: "pull_request", pr: base, autofix: { enabled: true, fixes: 0, bound_pr: 42 } });
    expect(old?.prs).toEqual([{ url: base.url, source: "added", info: base, autofix: { enabled: true, fixes: 0, bound_pr: 42 } }]);
    expect(viewOf({ type: "pull_request", pr: base, autofix: { enabled: false, fixes: 0 } })?.prs[0]?.source).toBe("branch");
    expect(anyAutofix(viewOf({ type: "pull_request", autofix: { enabled: false, fixes: 0 } }))).toBe(false);
    expect(anyAutofix(null)).toBe(false);
  });

  it("names a PR's repository, number and why it is listed", () => {
    expect(repoOf("https://github.com/acme/infra/pull/7")).toBe("acme/infra");
    expect(repoOf("https://ghe.corp/a/b/pull/12/files")).toBe("a/b");
    expect(repoOf("12")).toBe("12");
    expect(numberOf("https://github.com/acme/infra/pull/7")).toBe(7);
    expect(numberOf("nope")).toBeNull();
    expect(sourceLabel("opened")).toBe("opened here");
    expect(sourceLabel("mentioned")).toBe("linked here");
  });

  it("describes auto-fix and lists its log newest first", () => {
    const off = { enabled: false, fixes: 0 };
    expect(autofixStatus(off, base)).toBe("Off.");
    expect(autofixStatus({ enabled: true, fixes: 0 }, base)).toBe("Watching #42");
    expect(autofixStatus({ enabled: true, fixes: 0, watching: "Watching #42: all clear" }, base)).toBe("Watching #42: all clear");
    expect(autofixStatus({ ...off, watching: "Stopped: #42 was merged" }, { ...base, state: "merged" })).toBe("Stopped: #42 was merged");
    expect(autofixStatus(off, { ...base, state: "closed" })).toBe("#42 is closed: nothing to watch.");
    const log = [1, 2, 3].map((i) => ({ at_ms: i, kind: "fix" as const, text: `fix ${i}` }));
    expect(logOf({ enabled: true, fixes: 3, log }, 2).map((e) => e.text)).toEqual(["fix 3", "fix 2"]);
    expect(logOf(off)).toEqual([]);
  });

  it("says when, and accepts PR numbers and urls to bind", () => {
    const now = 1_000_000_000;
    expect(ago(now - 10_000, now)).toBe("just now");
    expect(ago(now - 5 * 60_000, now)).toBe("5 min ago");
    expect(ago(now - 3 * 3_600_000, now)).toBe("3 h ago");
    expect(isPrRef("12")).toBe(true);
    expect(isPrRef(" #12 ")).toBe(true);
    expect(isPrRef("https://github.com/acme/app/pull/3")).toBe(true);
    expect(isPrRef("#0")).toBe(false);
    expect(isPrRef("main")).toBe(false);
    expect(isPrRef("")).toBe(false);
  });
});
