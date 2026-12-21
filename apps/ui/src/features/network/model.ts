import type { DetectedAddr, NetworkStatus, RouteHint, RouteVia } from "../../gen/proto";
import { parseJoinLink } from "../join/links";

/**
 * Routes and the direct listener's settings, as the UI shows and edits them (SPEC §10.1a,
 * `docs/M5-INTERFACES.md` §15). A route is one way to reach one daemon: its direct listener
 * over the LAN or Tailscale, or the relay. Routes are hints: whichever one answers, the Noise
 * handshake still has to reach the daemon's pinned key.
 */

export const VIA_LABEL: Record<RouteVia, string> = {
  loopback: "This machine",
  lan: "LAN",
  tailscale: "Tailscale",
  magic_dns: "MagicDNS",
  manual: "Added",
  relay: "Relay",
};

const RANK: Record<RouteVia, number> = { loopback: 0, lan: 1, tailscale: 2, magic_dns: 3, manual: 4, relay: 9 };

/** `host:port` of a route (what people recognize), without the scheme. */
export function routeHost(url: string): string {
  return url.replace(/^wss?:\/\//i, "").replace(/\/+$/, "");
}

/** One line for a route: "Tailscale · 100.101.102.103:47821". */
export function routeLine(r: RouteHint): string {
  return `${VIA_LABEL[r.via]} · ${routeHost(r.url)}${r.url.toLowerCase().startsWith("wss://") ? " (TLS)" : ""}`;
}

/** Who can use a route: a phone on the tailnet, on the same network, or anywhere. */
export function routeReach(r: RouteHint): string {
  switch (r.via) {
    case "loopback":
      return "only this machine";
    case "lan":
      return "devices on the same network";
    case "tailscale":
    case "magic_dns":
      return "your devices on your tailnet";
    case "manual":
      return "wherever that address reaches";
    case "relay":
      return "anywhere, through the relay";
  }
}

/** Whether a list of routes can be used from another device at all. */
export function remoteUsable(routes: readonly RouteHint[]): boolean {
  return routes.some((r) => r.via !== "loopback");
}

// ---- network.direct.bind -------------------------------------------------------------------

export interface BindChoice {
  tailscale: boolean;
  lan: boolean;
  /** Explicit IP addresses (`0.0.0.0`/`::` = all interfaces, only when the owner types it). */
  custom: string[];
}

const IPV4 = /^(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}$/;

export function isIp(s: string): boolean {
  const t = s.replace(/^\[|\]$/g, "");
  if (IPV4.test(t)) return true;
  // IPv6: hex groups and colons, at most one `::`; the daemon validates for real.
  return /^[0-9a-f:]+$/i.test(t) && t.includes(":") && (t.match(/::/g)?.length ?? 0) <= 1 && t.split(":").length <= 8;
}

/** Parses the setting (`tailscale`, `lan`, addresses; comma or space separated). */
export function parseBind(s: string | null | undefined): BindChoice {
  const words = (s ?? "tailscale").split(/[\s,]+/).filter(Boolean);
  const out: BindChoice = { tailscale: false, lan: false, custom: [] };
  for (const w of words) {
    const l = w.toLowerCase();
    if (l === "tailscale") out.tailscale = true;
    else if (l === "lan") out.lan = true;
    else if (!out.custom.includes(w)) out.custom.push(w);
  }
  return out;
}

export function formatBind(c: BindChoice): string {
  return [...(c.tailscale ? ["tailscale"] : []), ...(c.lan ? ["lan"] : []), ...c.custom].join(", ");
}

/** What is wrong with a choice before it is saved (the daemon checks again). */
export function bindProblem(c: BindChoice): string | null {
  if (!c.tailscale && !c.lan && c.custom.length === 0) return "Choose at least one interface.";
  const bad = c.custom.find((a) => !isIp(a));
  if (bad) return `${bad} is not an IP address.`;
  return null;
}

/** Whether the choice listens on every interface (only when typed explicitly). */
export function bindsEverything(c: BindChoice): boolean {
  return c.custom.some((a) => a === "0.0.0.0" || a === "::" || a === "[::]");
}

export function portProblem(s: string): string | null {
  if (!/^\d+$/.test(s.trim())) return "A port is a number.";
  const n = Number(s);
  if (n > 65535) return "Ports go up to 65535.";
  if (n !== 0 && n < 1024) return "Pick a port above 1023 (no root needed).";
  return null;
}

/** Detected addresses of one kind, for the interface choices. */
export function detectedOf(detected: readonly DetectedAddr[], via: RouteVia): DetectedAddr[] {
  return detected.filter((d) => d.via === via);
}

// ---- a device's own route preferences (M5 §15.7) ---------------------------------------------

/** The user's added routes and order for one daemon (`tandem_proto::relay::RoutePrefs`). */
export interface RoutePrefs {
  extra: RouteHint[];
  order: string[];
}

export const NO_PREFS: RoutePrefs = { extra: [], order: [] };

/** A route URL the user typed: `ws://` or `wss://`, a host, optional port, nothing else. */
export function routeUrlProblem(url: string): string | null {
  const t = url.trim();
  if (!/^wss?:\/\//i.test(t)) return "Start with ws:// or wss://";
  let u: URL;
  try {
    u = new URL(t);
  } catch {
    return "Not an address.";
  }
  if (!u.hostname) return "Add a host name or address.";
  if (u.username || u.password) return "No user names in a route.";
  if ((u.pathname && u.pathname !== "/") || u.search || u.hash) return "Just the host and port, no path.";
  return null;
}

/** Normalizes a typed route URL (no trailing slash). */
export function normalizeRouteUrl(url: string): string {
  return url.trim().replace(/\/+$/, "");
}

/** The same rule as the Rust `RoutePrefs::apply`: advertised plus added, the user's order first. */
export function applyPrefs(advertised: readonly RouteHint[], prefs: RoutePrefs): RouteHint[] {
  const out: RouteHint[] = [];
  const extra = prefs.extra.map((r): RouteHint => ({ kind: r.kind, via: r.kind === "relay" ? "relay" : "manual", url: r.url }));
  for (const r of [...advertised, ...extra]) if (!out.some((x) => x.url === r.url)) out.push(r);
  const key = (r: RouteHint): [number, number] => {
    const i = prefs.order.indexOf(r.url);
    return i >= 0 ? [i, 0] : [prefs.order.length, RANK[r.via]];
  };
  return out
    .map((r, i) => ({ r, i, k: key(r) }))
    .sort((a, b) => a.k[0] - b.k[0] || a.k[1] - b.k[1] || a.i - b.i)
    .map((x) => x.r);
}

/** Moves `url` up (-1) or down (+1) in the effective list; returns the new order (every URL). */
export function moveRoute(effective: readonly RouteHint[], url: string, delta: -1 | 1): string[] {
  const urls = effective.map((r) => r.url);
  const i = urls.indexOf(url);
  const j = i + delta;
  if (i < 0 || j < 0 || j >= urls.length) return urls;
  [urls[i], urls[j]] = [urls[j]!, urls[i]!];
  return urls;
}

/** Adds a route the user typed; it goes first unless they move it. */
export function addRoute(prefs: RoutePrefs, effective: readonly RouteHint[], url: string): RoutePrefs {
  const u = normalizeRouteUrl(url);
  if (effective.some((r) => r.url === u)) return prefs;
  return { extra: [...prefs.extra, { kind: "direct", via: "manual", url: u }], order: [u, ...effective.map((r) => r.url)] };
}

/** Removes a route the user added (advertised routes cannot be removed, only moved down). */
export function removeRoute(prefs: RoutePrefs, url: string): RoutePrefs {
  return { extra: prefs.extra.filter((r) => r.url !== url), order: prefs.order.filter((u) => u !== url) };
}

// ---- reachability from this device ---------------------------------------------------------

export type Reach = "reachable" | "unreachable" | "untestable";

/**
 * Whether this page may open a WebSocket to `url`: from an `https:` page only `wss://` or
 * loopback (mixed content). Native shells probe in Rust instead (`route_probe`).
 */
export function pageCanOpen(url: string, pageProtocol: string): boolean {
  if (pageProtocol !== "https:") return true;
  if (url.toLowerCase().startsWith("wss://")) return true;
  const host = routeHost(url).replace(/:\d+$/, "");
  return host === "127.0.0.1" || host === "localhost" || host === "[::1]";
}

/** The routes a pairing or invite link carries (empty when it does not parse). */
export function linkRoutesOf(link: string): RouteHint[] {
  try {
    return parseJoinLink(link, 0).routes;
  } catch {
    return [];
  }
}

// ---- the phone web app ------------------------------------------------------------------------

/**
 * What Network access tells someone who wants tandem on their phone: turn direct connections
 * on; wait for the listener; no web app installed in the daemon's home (the desktop app puts
 * it there when it connects over ssh); or the addresses to open in the phone's browser.
 */
export type PhoneApp = { state: "off" } | { state: "starting" } | { state: "no_app" } | { state: "ready"; urls: string[] };

export function phoneApp(enabled: boolean, status: NetworkStatus | null | undefined): PhoneApp {
  if (!enabled) return { state: "off" };
  if (!status?.enabled || status.listening.length === 0) return { state: "starting" };
  const urls = [...(status.web ?? [])];
  // The MagicDNS name is easier to type on a phone than a 100.x address: offer it first, on the
  // port of the address it stands for.
  const ts = status.tailscale;
  const dns = ts?.dns_name?.replace(/\.$/, "");
  const onTs = dns ? urls.find((u) => ts!.ips.some((ip) => webHost(u) === ip)) : undefined;
  const port = onTs && /:(\d+)\/?$/.exec(onTs)?.[1];
  if (dns && port) urls.unshift(`http://${dns}:${port}`);
  return urls.length ? { state: "ready", urls } : { state: "no_app" };
}

/** The bare host of a web app URL (`http://[fd7a::1]:47822` -> `fd7a::1`). */
function webHost(url: string): string {
  return url
    .replace(/^https?:\/\//i, "")
    .replace(/\/.*$/, "")
    .replace(/:\d+$/, "")
    .replace(/^\[(.*)\]$/, "$1");
}
