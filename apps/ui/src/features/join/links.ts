import type { Role, RouteHint, RouteKind, RouteVia } from "../../gen/proto";

/**
 * Pairing and invite links (`docs/M5-INTERFACES.md` §3.7, `tandem_proto::relay::{PairingLink,
 * InviteLink}`). The secret lives only in the fragment: `tandem://pair#<b64url(json)>`,
 * `https://<guest origin>/j#<b64url(json)>` and `tandem://join#<b64url(json)>`. This parser
 * checks shape only (lengths, alphabets, schemes); the Noise handshake against the pinned `dk`
 * is what authenticates the daemon, and the daemon's invite record decides the role.
 *
 * A link names its routes (§15): `r`, the daemon's direct addresses (LAN, Tailscale), and
 * `relay` when a relay is configured (empty otherwise). Routes are hints only: whichever one
 * answers, the handshake still has to reach the pinned `dk`.
 */

export interface PairingLinkPayload {
  kind: "pairing";
  v: number;
  /** The relay, or "" without one. */
  relay: string;
  /** Direct routes (`r` on the wire). */
  r?: RouteHint[];
  d: string;
  dk: string;
  p: string;
  s: string;
  g: string;
  n: string;
}

export interface InviteLinkPayload {
  kind: "invite";
  v: number;
  relay: string;
  r?: RouteHint[];
  d: string;
  dk: string;
  i: string;
  s: string;
  g: string;
  n: string;
  /** Informational only. */
  role: Role;
  /** Unix seconds, informational. */
  exp: number;
}

export type JoinLink = (PairingLinkPayload | InviteLinkPayload) & {
  /** The fragment as given (what `RelaySession.fromLink` takes). */
  fragment: string;
  /** The whole link, normalized (what the native connector takes). */
  href: string;
  /** Every route (`r` plus the relay), in priority order. Never empty. */
  routes: RouteHint[];
};

export class LinkError extends Error {
  override name = "LinkError";
}

const CROCKFORD_ID = /^[0-9A-HJKMNP-TV-Z]{26}$/;
const B64URL = /^[A-Za-z0-9_-]+$/;
const ROLES: readonly Role[] = ["owner", "driver", "approver", "commenter", "viewer"];

function b64urlDecode(s: string): Uint8Array {
  if (!B64URL.test(s)) throw new LinkError("not base64url");
  const pad = s.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((s.length + 3) % 4);
  let bin: string;
  try {
    bin = atob(pad);
  } catch {
    throw new LinkError("not base64url");
  }
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function key32(s: unknown, what: string): string {
  if (typeof s !== "string" || b64urlDecode(s).length !== 32) throw new LinkError(`${what} must be 32 bytes`);
  return s;
}

function id(s: unknown, what: string): string {
  if (typeof s !== "string" || !CROCKFORD_ID.test(s)) throw new LinkError(`bad ${what}`);
  return s;
}

/** Display names are shown, never interpreted: one line, no control or bidi characters, ≤ 80 chars. */
export function cleanName(s: unknown, fallback = "tandem"): string {
  if (typeof s !== "string") return fallback;
  // eslint-disable-next-line no-control-regex
  const one = s.replace(/[\u0000-\u001f\u007f-\u009f؜‎‏‪-‮⁦-⁩]/g, "").trim();
  return one.slice(0, 80) || fallback;
}

/** Validates a guest name before `invite.knock` (the daemon checks again). */
export function guestNameProblem(name: string): string | null {
  if (!name.trim()) return "Enter a name the owner will recognize.";
  if (name.length > 64) return "Keep it under 64 characters.";
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f-\u009f؜‎‏‪-‮⁦-⁩]/.test(name)) return "No control or text-direction characters.";
  return null;
}

function grant(g: unknown): string {
  if (typeof g !== "string" || g.length === 0 || g.length > 4096) throw new LinkError("missing route grant");
  return g;
}

const KINDS: readonly RouteKind[] = ["direct", "relay"];
const VIAS: readonly RouteVia[] = ["loopback", "lan", "tailscale", "magic_dns", "manual", "relay"];
const RANK: Record<RouteVia, number> = { loopback: 0, lan: 1, tailscale: 2, magic_dns: 3, manual: 4, relay: 9 };

/** A direct route: `ws://` or `wss://`, no credentials, path, query or fragment. Malformed ones are dropped. */
function routeHint(x: unknown): RouteHint | null {
  if (!x || typeof x !== "object") return null;
  const { kind, via, url } = x as Record<string, unknown>;
  if (!KINDS.includes(kind as RouteKind) || !VIAS.includes(via as RouteVia) || typeof url !== "string" || url.length > 512) return null;
  let u: URL;
  try {
    u = new URL(url);
  } catch {
    return null;
  }
  if (u.protocol !== "ws:" && u.protocol !== "wss:") return null;
  if (u.username || u.password || u.search || u.hash || (u.pathname !== "/" && u.pathname !== "")) return null;
  return { kind: kind as RouteKind, via: via as RouteVia, url };
}

/** Routes from `r` and `relay`, well formed, in default priority order, without duplicates. */
export function linkRoutes(relay: string, r: unknown): RouteHint[] {
  const out: RouteHint[] = [];
  for (const x of Array.isArray(r) ? r.slice(0, 32) : []) {
    const h = routeHint(x);
    if (h && !out.some((o) => o.url === h.url)) out.push(h);
  }
  if (relay && !out.some((o) => o.url === relay)) out.push({ kind: "relay", via: "relay", url: relay });
  return out.sort((a, b) => RANK[a.via] - RANK[b.via]);
}

function relayUrl(s: unknown): string {
  // No relay configured: the link carries direct routes only.
  if (s === undefined || s === null || s === "") return "";
  if (typeof s !== "string") throw new LinkError("bad relay");
  let u: URL;
  try {
    u = new URL(s);
  } catch {
    throw new LinkError("bad relay url");
  }
  // Plain ws:// only for a relay on this machine (development).
  const local = u.hostname === "localhost" || u.hostname === "127.0.0.1" || u.hostname === "[::1]";
  if (u.protocol !== "wss:" && !(u.protocol === "ws:" && local)) throw new LinkError("relay must be wss://");
  if (u.username || u.password) throw new LinkError("relay url must not carry credentials");
  return s;
}

/** Splits a pasted or scanned link into its kind and fragment. */
function split(input: string): { kind: "pairing" | "invite"; fragment: string } {
  const text = input.trim();
  const hash = text.indexOf("#");
  if (hash < 0) throw new LinkError("the link has no secret part (#…); copy the whole link");
  const head = text.slice(0, hash);
  const fragment = text.slice(hash + 1);
  if (/^tandem:\/\/pair\/?$/i.test(head)) return { kind: "pairing", fragment };
  if (/^tandem:\/\/join\/?$/i.test(head)) return { kind: "invite", fragment };
  if (head === "") return { kind: "invite", fragment };
  let u: URL;
  try {
    u = new URL(head);
  } catch {
    throw new LinkError("not a tandem link");
  }
  // Web links (the guest site, or the phone web app a daemon serves on its tailnet). Plain http
  // is fine: the link pins the daemon's key, so whoever serves the page cannot stand in for it.
  if (u.protocol === "https:" || u.protocol === "http:") {
    if (/\/j\/?$/.test(u.pathname)) return { kind: "invite", fragment };
    if (/\/join\/?$/.test(u.pathname)) return { kind: fragmentKind(fragment), fragment };
  }
  throw new LinkError("not a tandem link");
}

/** A `/join#…` web link carries either: a pairing names its pairing id (`p`). */
export function fragmentKind(fragment: string): "pairing" | "invite" {
  try {
    const json = JSON.parse(new TextDecoder().decode(b64urlDecode(fragment))) as Record<string, unknown>;
    return typeof json.p === "string" ? "pairing" : "invite";
  } catch {
    return "invite";
  }
}

/** The web form of a pairing or invite link: `<app>/join#<fragment>`, which a phone camera opens. */
export function webJoinLink(appUrl: string, link: string): string | null {
  const hash = link.indexOf("#");
  if (hash < 0) return null;
  try {
    const u = new URL(appUrl);
    if (u.protocol !== "http:" && u.protocol !== "https:") return null;
    return `${u.origin}${u.pathname.replace(/\/+$/, "")}/join#${link.slice(hash + 1)}`;
  } catch {
    return null;
  }
}

/** The `tandem://` form of a bare link fragment: `tandem://pair#…` or `tandem://join#…`. */
export function appLinkFor(fragment: string): string {
  return `tandem://${fragmentKind(fragment) === "pairing" ? "pair" : "join"}#${fragment}`;
}

/** Parses a pairing or invite link (or a bare invite fragment). Throws `LinkError`. */
export function parseJoinLink(input: string, nowSecs = Math.floor(Date.now() / 1000)): JoinLink {
  const { kind, fragment } = split(input);
  let json: Record<string, unknown>;
  try {
    json = JSON.parse(new TextDecoder().decode(b64urlDecode(fragment))) as Record<string, unknown>;
  } catch (e) {
    throw e instanceof LinkError ? e : new LinkError("the link is damaged");
  }
  if (!json || typeof json !== "object") throw new LinkError("the link is damaged");
  if (json.v !== 1) throw new LinkError(`unsupported link version ${String(json.v)}; update the app`);
  const relay = relayUrl(json.relay);
  const routes = linkRoutes(relay, json.r);
  if (routes.length === 0) throw new LinkError("the link names no way to reach the daemon");
  const r = routes.filter((x) => x.kind === "direct");
  const common = {
    v: 1,
    relay,
    r,
    routes,
    d: id(json.d, "daemon id"),
    dk: key32(json.dk, "daemon key"),
    s: key32(json.s, "secret"),
    g: grant(json.g),
    n: cleanName(json.n),
  };
  if (kind === "pairing") {
    const p = id(json.p, "pairing id");
    const href = `tandem://pair#${fragment}`;
    return { kind, ...common, p, fragment, href };
  }
  const role = ROLES.includes(json.role as Role) ? (json.role as Role) : "viewer";
  const exp = typeof json.exp === "number" && Number.isFinite(json.exp) ? json.exp : 0;
  if (exp > 0 && exp < nowSecs) throw new LinkError("this invite has expired; ask for a new one");
  const i = id(json.i, "invite id");
  return { kind, ...common, i, role, exp, fragment, href: `tandem://join#${fragment}` };
}

/** The same link with its direct routes (`r`) replaced, in the given order. */
export function linkWithRoutes(link: JoinLink, r: readonly RouteHint[]): string {
  const json = JSON.parse(new TextDecoder().decode(b64urlDecode(link.fragment))) as Record<string, unknown>;
  json.r = r.filter((x) => x.kind === "direct");
  const head = link.href.slice(0, link.href.indexOf("#"));
  return encodeJoinLink(json as unknown as Omit<PairingLinkPayload, "kind">, head);
}

/** Builds a link (tests and the dev tools): the inverse of `parseJoinLink`. */
export function encodeJoinLink(payload: Omit<PairingLinkPayload, "kind"> | Omit<InviteLinkPayload, "kind">, origin = "tandem://join"): string {
  const bytes = new TextEncoder().encode(JSON.stringify(payload));
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  const frag = btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  return `${origin}#${frag}`;
}
