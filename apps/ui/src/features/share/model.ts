import type { AccountInfo, CapLevel, InviteInfo, MemberInfo, NetworkStatus, PresencePeer, Quota, Role, Rpc, TurnCap } from "../../gen/proto";
import { displayName } from "../../state/roles";

/**
 * Pure parts of sharing (SPEC §10.2-10.4): invite form rules, caps and quotas as text, the
 * "shared, N watching" line and presence. The daemon enforces all of it; these only shape the UI.
 */

export interface InviteForm {
  role: Role;
  maxUses: number;
  ttlSecs: number;
  knock: boolean;
}

/** SPEC §10.2 defaults: viewer, 1 use, 24 h, knock on. */
export const INVITE_DEFAULTS: InviteForm = { role: "viewer", maxUses: 1, ttlSecs: 24 * 3600, knock: true };
/** Daemon limits (`trust::INVITE_MAX_USES`, `INVITE_MAX_TTL_SECS`). */
export const INVITE_MAX_USES = 100;
export const INVITE_MAX_TTL_SECS = 30 * 24 * 3600;

export const TTL_CHOICES: { value: string; label: string; secs: number }[] = [
  { value: "3600", label: "1 hour", secs: 3600 },
  { value: "86400", label: "24 hours", secs: 86400 },
  { value: "604800", label: "7 days", secs: 604800 },
  { value: "2592000", label: "30 days", secs: 2592000 },
];

/** Roles a non-owner can be invited as, most limited first. */
export const INVITE_ROLES: Role[] = ["viewer", "commenter", "approver", "driver"];

/** Driver and approver can act on the owner's machine; their invites always knock (SPEC §10.2). */
export function mustKnock(role: Role): boolean {
  return role === "driver" || role === "approver";
}

export function inviteFormError(f: InviteForm): string | null {
  if (!Number.isInteger(f.maxUses) || f.maxUses < 1 || f.maxUses > INVITE_MAX_USES) return `Uses must be 1 to ${INVITE_MAX_USES}.`;
  if (!Number.isInteger(f.ttlSecs) || f.ttlSecs < 60 || f.ttlSecs > INVITE_MAX_TTL_SECS) return "Expiry must be between a minute and 30 days.";
  if (!f.knock && mustKnock(f.role)) return "Drivers and approvers always knock: you approve each person who joins.";
  if (f.role === "owner") return "Owners are not invited.";
  return null;
}

export function inviteRpc(threadId: string, f: InviteForm): Extract<Rpc, { type: "invite.create" }> {
  return { type: "invite.create", threads: [threadId], role: f.role, max_uses: f.maxUses, ttl_secs: f.ttlSecs, knock: mustKnock(f.role) || f.knock };
}

/** Invites of this thread that can still be used. */
export function liveInvites(all: InviteInfo[], threadId: string, now: number): InviteInfo[] {
  return all.filter((i) => i.threads.includes(threadId) && !i.revoked && i.expires_ms > now && i.uses < i.max_uses);
}

/** "in 23 h", "in 9 min", "expired". */
export function remaining(untilMs: number, now: number): string {
  const s = Math.floor((untilMs - now) / 1000);
  if (s <= 0) return "expired";
  if (s < 60) return `in ${s} s`;
  if (s < 3600) return `in ${Math.floor(s / 60)} min`;
  if (s < 2 * 86400) return `in ${Math.floor(s / 3600)} h`;
  return `in ${Math.floor(s / 86400)} days`;
}

/** `mm:ss` countdown for a pairing link. */
export function countdown(untilMs: number, now: number): string {
  const s = Math.max(0, Math.ceil((untilMs - now) / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

export const CAP_LEVELS: CapLevel[] = ["deny", "ask", "allow"];
export const CAP_LABEL: Record<CapLevel, string> = { deny: "Deny", ask: "Ask", allow: "Allow" };
export const CAP_AXES: { key: "exec" | "network" | "writes_outside_worktree"; label: string }[] = [
  { key: "exec", label: "Run commands" },
  { key: "network", label: "Network" },
  { key: "writes_outside_worktree", label: "Write outside the worktree" },
];

/** `TurnCap::NON_OWNER_DEFAULT` (tandem-proto `model.rs`). */
export const NON_OWNER_DEFAULT: TurnCap = { mode: "auto-accept-edits", exec: "ask", network: "ask", writes_outside_worktree: "ask" };

/** "commands ask · network ask · outside writes deny" (axes at allow are left out). */
export function capSummary(cap: TurnCap | null | undefined): string {
  const c = cap ?? NON_OWNER_DEFAULT;
  const short: Record<string, string> = { exec: "commands", network: "network", writes_outside_worktree: "outside writes" };
  const parts = CAP_AXES.filter((a) => c[a.key] !== "allow").map((a) => `${short[a.key]} ${c[a.key]}`);
  return parts.length ? parts.join(" · ") : "no limits beyond the session mode";
}

export function withAxis(cap: TurnCap | null | undefined, axis: (typeof CAP_AXES)[number]["key"], level: CapLevel): TurnCap {
  return { ...(cap ?? NON_OWNER_DEFAULT), [axis]: level };
}

/** Parses the quota fields: empty = unlimited, otherwise a whole number ≥ 0. */
export function parseQuota(turns: string, tokens: string): Quota | string {
  const one = (v: string, what: string): number | null | string => {
    const t = v.trim();
    if (!t) return null;
    if (!/^\d+$/.test(t)) return `${what} must be a whole number (empty = unlimited).`;
    return Number(t);
  };
  const a = one(turns, "Turns per hour");
  if (typeof a === "string") return a;
  const b = one(tokens, "Tokens per day");
  if (typeof b === "string") return b;
  return { turns_per_hour: a, tokens_per_day: b };
}

export function quotaSummary(q: Quota | null | undefined): string {
  const parts: string[] = [];
  if (q?.turns_per_hour != null) parts.push(`${q.turns_per_hour} turns/h`);
  if (q?.tokens_per_day != null) parts.push(`${formatTokens(q.tokens_per_day)} tokens/day`);
  return parts.length ? parts.join(", ") : "unlimited";
}

export function formatTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n % 1_000_000 ? 1 : 0)}M`;
  if (n >= 10_000) return `${Math.round(n / 1000)}k`;
  return String(n);
}

/** Members other than the owner, one row per principal (newest role wins). */
export function shareMembers(members: MemberInfo[]): MemberInfo[] {
  return members.filter((m) => m.role !== "owner" && m.principal.kind !== "owner" && m.principal.kind !== "owner_device");
}

/** The banner's text, or `null` when the thread is not shared and nobody else watches. */
export function sharedLine(opts: { watchers: number; members: number; peers: number }): string | null {
  const watching = Math.max(opts.watchers, opts.peers);
  if (opts.members === 0 && watching <= 1) return null;
  return watching > 0 ? `Shared · ${watching} watching` : "Shared";
}

/** Other people here, typing first, with safe one-line names. */
export function otherPeers(peers: PresencePeer[], meId: string | undefined): (PresencePeer & { label: string })[] {
  return peers
    .filter((p) => p.principal_id !== meId)
    .map((p) => ({ ...p, label: displayName(p.name) }))
    .sort((a, b) => Number(!!b.typing) - Number(!!a.typing) || a.label.localeCompare(b.label));
}

/** Two letters for an avatar. */
export function initials(label: string): string {
  const words = label.split(/\s+/).filter(Boolean);
  const first = words[0]?.[0] ?? "?";
  const second = words.length > 1 ? words[words.length - 1]![0]! : (words[0]?.[1] ?? "");
  return (first + second).toUpperCase();
}

/**
 * Consumer subscriptions are personal: letting others prompt them can conflict with the
 * provider's terms (SPEC §0 honest limits). Unknown (the default login) counts as consumer.
 */
export function consumerAccount(account: AccountInfo | undefined): boolean {
  return !account || account.kind === "subscription" || account.kind === "headless_token";
}

/** What the route-setup prompt concluded from one `network.status` after turning direct connections on. */
export type DirectProgress = { state: "ready" } | { state: "waiting" } | { state: "failed"; error: string; tailscale: boolean };

export function directProgress(s: NetworkStatus | null): DirectProgress {
  if (s?.enabled && s.routes.some((r) => r.kind === "direct")) return { state: "ready" };
  if (s?.enabled && s.last_error) return { state: "failed", error: s.last_error, tailscale: !!s.tailscale };
  return { state: "waiting" };
}
