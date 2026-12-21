import type { Author, Principal, Role, Welcome } from "../gen/proto";

/**
 * The connection's role per thread, from `Welcome` (SPEC §10.3). Clients check roles only for
 * UX (hide what the daemon would refuse); `authorize` in the daemon decides.
 */

export type ThreadAction = "read" | "presence" | "comment" | "prompt" | "control" | "answer" | "approve" | "manage";

/** Mirrors `ActionCategory::allowed_for` (tandem-proto `principal.rs`) for the UI's actions. */
const ALLOWED: Record<Role, ReadonlySet<ThreadAction>> = {
  owner: new Set(["read", "presence", "comment", "prompt", "control", "answer", "approve", "manage"]),
  driver: new Set(["read", "presence", "comment", "prompt", "control", "answer"]),
  approver: new Set(["read", "presence", "comment", "approve"]),
  commenter: new Set(["read", "presence", "comment"]),
  viewer: new Set(["read", "presence"]),
};

export function isOwnerPrincipal(p: Principal | null | undefined): boolean {
  return p?.kind === "owner" || p?.kind === "owner_device";
}

/** The role this connection holds on `threadId`; `null` when it holds none (or no Welcome yet). */
export function roleIn(welcome: Welcome | null, threadId: string): Role | null {
  if (!welcome) return null;
  if (isOwnerPrincipal(welcome.principal)) return "owner";
  let best: Role | null = null;
  for (const g of welcome.roles) {
    if (g.thread_id == null || g.thread_id === threadId) {
      if (g.role === "owner") return "owner";
      if (best === null || RANK[g.role] > RANK[best]) best = g.role;
    }
  }
  return best;
}

const RANK: Record<Role, number> = { viewer: 0, commenter: 1, approver: 2, driver: 3, owner: 4 };

export function may(role: Role | null, action: ThreadAction): boolean {
  return role !== null && ALLOWED[role].has(action);
}

export const ROLE_LABEL: Record<Role, string> = {
  owner: "Owner",
  driver: "Driver",
  approver: "Approver",
  commenter: "Commenter",
  viewer: "Viewer",
};

/** One line of what a role can do, for pickers and the "joined as" note. */
export const ROLE_HINT: Record<Role, string> = {
  owner: "everything",
  driver: "prompt, steer, stop and answer questions",
  approver: "answer permission prompts",
  commenter: "comment",
  viewer: "watch",
};

// Bidi embeddings/overrides/isolates and marks, plus every other control or format character
// (C0, C1, zero-width, line/paragraph separators). Names are shown on one line, as text.
const UNSAFE_RANGES: readonly (readonly [number, number])[] = [
  [0x0000, 0x001f],
  [0x007f, 0x009f],
  [0x061c, 0x061c],
  [0x200b, 0x200f],
  [0x2028, 0x202e],
  [0x2060, 0x2069],
  [0xfeff, 0xfeff],
  [0xfff9, 0xfffb],
];

function unsafe(code: number): boolean {
  return UNSAFE_RANGES.some(([a, b]) => code >= a && code <= b);
}

export const MAX_NAME = 64;

/**
 * A person's display name as the UI shows it: one line, no bidi or control characters, bounded
 * (SPEC §10.4). The daemon validates names at enrollment; this is the client's second fence for
 * names that arrive any other way.
 */
export function displayName(name: string | null | undefined, fallback = "someone"): string {
  let spaced = "";
  for (const ch of name ?? "") spaced += unsafe(ch.codePointAt(0)!) ? " " : ch;
  const clean = spaced.replace(/\s+/g, " ").trim();
  if (!clean) return fallback;
  const chars = Array.from(clean);
  return chars.length > MAX_NAME ? `${chars.slice(0, MAX_NAME - 1).join("")}…` : clean;
}

/** Whether `author` is this connection's own principal. */
export function isMe(welcome: Welcome | null, author: Author | null | undefined): boolean {
  return !!welcome && !!author && author.principal === welcome.principal.id;
}
