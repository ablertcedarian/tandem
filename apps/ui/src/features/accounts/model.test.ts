import { describe, expect, it } from "vitest";
import type { AccountInfo } from "../../gen/proto";
import {
  accountKinds,
  applyShellChange,
  authLabel,
  canSubmitSecret,
  continueTargets,
  emptyView,
  formatReset,
  meters,
  methodLabel,
  signInMethods,
  usageLimit,
} from "./model";

describe("accounts model", () => {
  it("offers the sign-in methods the daemon supports", () => {
    expect(signInMethods("claude", "subscription")).toEqual(["browser"]);
    expect(signInMethods("claude", "api_key")).toEqual(["api_key", "browser"]);
    expect(signInMethods("claude", "headless_token")).toEqual(["api_key"]);
    expect(signInMethods("codex", "subscription")).toEqual(["device_code"]);
    expect(signInMethods("codex", "api_key")).toEqual(["api_key"]);
    expect(signInMethods("acp", "subscription")).toEqual([]);
    expect(signInMethods("gemini", "subscription")).toEqual(["browser"]);
    expect(signInMethods("gemini", "api_key")).toEqual([]);
    expect(accountKinds("gemini")).toEqual([]);
    expect(accountKinds("codex")).toEqual(["subscription", "api_key"]);
    expect(methodLabel("api_key", "headless_token")).toBe("Paste token");
    expect(methodLabel("browser", "api_key")).toBe("Sign in to the Console");
  });

  it("formats resets and meters", () => {
    const now = 1_000_000_000;
    expect(formatReset(now, now)).toBe("now");
    expect(formatReset(now + 5 * 60_000, now)).toBe("in 5m");
    expect(formatReset(now + (3 * 60 + 20) * 60_000, now)).toBe("in 3h 20m");
    expect(formatReset(now + (2 * 1440 + 4 * 60) * 60_000, now)).toBe("in 2d 4h");
    expect(formatReset(now - 1, now)).toBe("now");
    const m = meters(
      {
        account_id: "A",
        as_of_ms: now,
        windows: [
          { label: "5h", used_percent: 42.4, reset_ms: now + 60 * 60_000 },
          { label: "weekly", used_percent: 85 },
          { label: "opus weekly", used_percent: 130 },
        ],
      },
      now,
    );
    expect(m).toEqual([
      { label: "5h", percent: 42, resets: "in 1h 0m", level: "ok" },
      { label: "weekly", percent: 85, resets: null, level: "warn" },
      { label: "opus weekly", percent: 100, resets: null, level: "full" },
    ]);
  });

  it("labels auth and gates pasted secrets", () => {
    const a: AccountInfo = { account_id: "A", harness: { kind: "claude" }, label: "w", kind: "subscription", auth: "signed_out" };
    expect(authLabel(a)).toBe("signed out");
    expect(canSubmitSecret("api_key", " ", false)).toBe(false);
    expect(canSubmitSecret("api_key", "k", false)).toBe(true);
    expect(canSubmitSecret("browser", "", true)).toBe(false);
    expect(canSubmitSecret("device_code", "", false)).toBe(true);
  });

  it("keeps the view live from shell changes", () => {
    const acct = (id: string, auth: AccountInfo["auth"] = "signed_out"): AccountInfo => ({
      account_id: id,
      harness: { kind: "claude" },
      label: id,
      kind: "subscription",
      auth,
      is_default: false,
    });
    let v = applyShellChange(emptyView, { type: "account_upsert", account: acct("A") });
    v = applyShellChange(v, { type: "account_upsert", account: acct("B") });
    v = applyShellChange(v, { type: "account_upsert", account: acct("A", "signed_in") });
    expect(v.accounts.map((a) => [a.account_id, a.auth])).toEqual([
      ["A", "signed_in"],
      ["B", "signed_out"],
    ]);
    v = applyShellChange(v, { type: "usage", usage: { account_id: "A", windows: [], as_of_ms: 5 } });
    expect(v.usage.A?.as_of_ms).toBe(5);
    // A sign-in started on another device shows up, and goes away once settled.
    const challenge = { flow_id: "f", url: "https://x", paste_back: true, expires_ms: 9 };
    v = applyShellChange(v, { type: "sign_in", account_id: "B", challenge, state: { type: "pending" } });
    expect(v.flows.B?.challenge.flow_id).toBe("f");
    v = applyShellChange(v, { type: "sign_in", account_id: "B", challenge, state: { type: "completed", identity: "b@x" } });
    expect(v.flows.B).toBeUndefined();
    v = applyShellChange(v, { type: "account_removed", account_id: "A" });
    expect(v.accounts.map((a) => a.account_id)).toEqual(["B"]);
    expect(v.usage.A).toBeUndefined();
    expect(applyShellChange(v, { type: "thread_removed", thread_id: "t" })).toBe(v);
  });

  it("offers usage-limit continuations on other signed-in accounts of the same harness", () => {
    const mk = (id: string, kind: "claude" | "codex", auth: AccountInfo["auth"]): AccountInfo => ({
      account_id: id,
      harness: { kind },
      label: id,
      kind: "subscription",
      auth,
      is_default: false,
    });
    const all = [mk("A", "claude", "signed_in"), mk("B", "claude", "signed_in"), mk("C", "claude", "signed_out"), mk("D", "codex", "signed_in")];
    expect(continueTargets(all, { kind: "claude" }, "A").map((a) => a.account_id)).toEqual(["B"]);
    expect(usageLimit({ type: "completed" })).toBeNull();
    expect(usageLimit({ type: "usage_limit", account_id: "A", reset_ms: 7 })?.reset_ms).toBe(7);
    expect(usageLimit(null)).toBeNull();
  });
});
