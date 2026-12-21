import { describe, expect, it } from "vitest";
import type { InviteInfo, MemberInfo, PresencePeer } from "../../gen/proto";
import {
  capSummary,
  directProgress,
  consumerAccount,
  initials,
  INVITE_DEFAULTS,
  inviteFormError,
  inviteRpc,
  liveInvites,
  otherPeers,
  parseQuota,
  quotaSummary,
  remaining,
  shareMembers,
  sharedLine,
  withAxis,
} from "./model";

describe("invites", () => {
  it("defaults to viewer, one use, 24 h, knock on", () => {
    expect(INVITE_DEFAULTS).toEqual({ role: "viewer", maxUses: 1, ttlSecs: 86400, knock: true });
    expect(inviteFormError(INVITE_DEFAULTS)).toBeNull();
    expect(inviteRpc("T", INVITE_DEFAULTS)).toEqual({ type: "invite.create", threads: ["T"], role: "viewer", max_uses: 1, ttl_secs: 86400, knock: true });
  });

  it("drivers and approvers always knock", () => {
    expect(inviteFormError({ ...INVITE_DEFAULTS, role: "driver", knock: false })).toMatch(/always knock/);
    expect(inviteRpc("T", { ...INVITE_DEFAULTS, role: "approver", knock: false }).knock).toBe(true);
    expect(inviteRpc("T", { ...INVITE_DEFAULTS, role: "viewer", knock: false }).knock).toBe(false);
  });

  it("bounds uses and expiry", () => {
    expect(inviteFormError({ ...INVITE_DEFAULTS, maxUses: 0 })).toMatch(/Uses/);
    expect(inviteFormError({ ...INVITE_DEFAULTS, maxUses: 101 })).toMatch(/Uses/);
    expect(inviteFormError({ ...INVITE_DEFAULTS, ttlSecs: 31 * 86400 })).toMatch(/Expiry/);
  });

  it("lists only usable invites of the thread", () => {
    const inv = (p: Partial<InviteInfo>): InviteInfo => ({ invite_id: "I", threads: ["T"], role: "viewer", max_uses: 1, uses: 0, expires_ms: 2000, knock: true, ...p });
    const all = [inv({}), inv({ invite_id: "used", uses: 1 }), inv({ invite_id: "gone", revoked: true }), inv({ invite_id: "old", expires_ms: 500 }), inv({ invite_id: "other", threads: ["U"] })];
    expect(liveInvites(all, "T", 1000).map((i) => i.invite_id)).toEqual(["I"]);
  });

  it("says when things expire", () => {
    expect(remaining(1000, 2000)).toBe("expired");
    expect(remaining(31_000, 1000)).toBe("in 30 s");
    expect(remaining(10 * 60_000, 0)).toBe("in 10 min");
    expect(remaining(24 * 3600_000, 0)).toBe("in 24 h");
    expect(remaining(7 * 86400_000, 0)).toBe("in 7 days");
  });
});

describe("caps and quotas", () => {
  it("summarizes the axes that are not allow", () => {
    expect(capSummary(null)).toBe("commands ask · network ask · outside writes ask");
    expect(capSummary({ mode: "full-access", exec: "allow", network: "deny", writes_outside_worktree: "allow" })).toBe("network deny");
    expect(capSummary({ mode: "full-access", exec: "allow", network: "allow", writes_outside_worktree: "allow" })).toMatch(/no limits/);
    expect(withAxis(null, "exec", "deny")).toEqual({ mode: "auto-accept-edits", exec: "deny", network: "ask", writes_outside_worktree: "ask" });
  });

  it("parses quotas, empty meaning unlimited", () => {
    expect(parseQuota("", "")).toEqual({ turns_per_hour: null, tokens_per_day: null });
    expect(parseQuota(" 5 ", "200000")).toEqual({ turns_per_hour: 5, tokens_per_day: 200000 });
    expect(parseQuota("-1", "")).toMatch(/whole number/);
    expect(parseQuota("", "1e6")).toMatch(/Tokens/);
    expect(quotaSummary(null)).toBe("unlimited");
    expect(quotaSummary({ turns_per_hour: 5, tokens_per_day: 2_000_000 })).toBe("5 turns/h, 2M tokens/day");
  });

  it("warns on consumer subscriptions", () => {
    const acct = (kind: "subscription" | "api_key" | "headless_token" | "gateway") => ({
      account_id: "A",
      harness: { kind: "claude" as const },
      label: "x",
      kind,
      auth: "signed_in" as const,
    });
    expect(consumerAccount(undefined)).toBe(true);
    expect(consumerAccount(acct("subscription"))).toBe(true);
    expect(consumerAccount(acct("headless_token"))).toBe(true);
    expect(consumerAccount(acct("api_key"))).toBe(false);
    expect(consumerAccount(acct("gateway"))).toBe(false);
  });
});

describe("banner and presence", () => {
  it("says shared and how many watch", () => {
    expect(sharedLine({ watchers: 1, members: 0, peers: 1 })).toBeNull();
    expect(sharedLine({ watchers: 2, members: 0, peers: 1 })).toBe("Shared · 2 watching");
    expect(sharedLine({ watchers: 0, members: 1, peers: 0 })).toBe("Shared");
    expect(sharedLine({ watchers: 1, members: 1, peers: 3 })).toBe("Shared · 3 watching");
  });

  it("lists other people, typing first, with safe names", () => {
    const peer = (id: string, name: string, typing = false): PresencePeer => ({ principal_id: id, name, client: "web", typing });
    const out = otherPeers([peer("me", "Me"), peer("b", "Bob"), peer("a", `Al${String.fromCharCode(0x202e)}ice`, true)], "me");
    expect(out.map((p) => p.label)).toEqual(["Al ice", "Bob"]);
    expect(initials("Al ice")).toBe("AI");
    expect(initials("bob")).toBe("BO");
  });

  it("leaves the owner out of the people list", () => {
    const m = (kind: MemberInfo["principal"]["kind"], role: MemberInfo["role"]): MemberInfo => ({
      member_id: kind,
      principal: { id: kind, kind, name: kind },
      thread_id: "T",
      role,
      joined_ms: 0,
    });
    expect(shareMembers([m("owner", "owner"), m("guest", "viewer"), m("member", "driver")]).map((x) => x.member_id)).toEqual(["guest", "member"]);
  });
});

describe("directProgress", () => {
  const base = { enabled: true, listening: [], routes: [] };
  it("waits until a direct route exists or the daemon says why not", () => {
    expect(directProgress(null)).toEqual({ state: "waiting" });
    expect(directProgress({ ...base, enabled: false, last_error: "old" })).toEqual({ state: "waiting" });
    expect(directProgress(base)).toEqual({ state: "waiting" });
    expect(directProgress({ ...base, routes: [{ kind: "relay", via: "relay", url: "wss://r" }] })).toEqual({ state: "waiting" });
    expect(directProgress({ ...base, routes: [{ kind: "direct", via: "tailscale", url: "ws://100.1.2.3:47821" }] })).toEqual({ state: "ready" });
  });
  it("reports the error and whether Tailscale was detected", () => {
    const err = "no Tailscale address on this machine (is Tailscale up?)";
    expect(directProgress({ ...base, last_error: err })).toEqual({ state: "failed", error: err, tailscale: false });
    expect(directProgress({ ...base, last_error: "bind 1.2.3.4:1: in use", tailscale: { dns_name: null, ips: [] } })).toEqual({
      state: "failed",
      error: "bind 1.2.3.4:1: in use",
      tailscale: true,
    });
  });
});
