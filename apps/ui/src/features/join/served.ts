import type { RouteHint } from "../../gen/proto";
import { isTauri } from "../../protocol/tauri";

/**
 * The phone web app a daemon serves (`network.web.*`, `crates/tandemd/src/direct/web.rs`):
 * its origin also accepts the direct listener's `/v1/connect`, and browsers may refuse a
 * plain-http page's connections to other ports or hosts (private network rules). So when the
 * page was loaded from the daemon a link or enrollment is for, its own origin is tried first.
 * Safe whatever the page claims: every route still has to complete the Noise handshake
 * against the daemon key the link pinned.
 */
export interface Served {
  daemonId: string;
  route: RouteHint;
}

let cached: Promise<Served | null> | null = null;

export function servedBy(): Promise<Served | null> {
  if (cached) return cached;
  cached = (async () => {
    if (isTauri() || typeof location === "undefined") return null;
    if (location.protocol !== "http:" && location.protocol !== "https:") return null;
    try {
      const r = await fetch(new URL(`${import.meta.env.BASE_URL}tandem-web.json`, location.origin), { cache: "no-store" });
      if (!r.ok || !(r.headers.get("content-type") ?? "").includes("json")) return null;
      const j = (await r.json()) as { daemon_id?: unknown };
      if (typeof j.daemon_id !== "string" || !j.daemon_id) return null;
      const scheme = location.protocol === "https:" ? "wss" : "ws";
      return { daemonId: j.daemon_id, route: { kind: "direct", via: "manual", url: `${scheme}://${location.host}` } };
    } catch {
      return null;
    }
  })();
  return cached;
}

/** `routes` with the page's own origin first when the page is served by `daemonId`. */
export function withServed(routes: readonly RouteHint[], daemonId: string, served: Served | null): RouteHint[] {
  if (!served || served.daemonId !== daemonId) return [...routes];
  return [served.route, ...routes.filter((r) => r.url !== served.route.url)];
}

/** For tests. */
export function resetServed(v: Promise<Served | null> | null = null): void {
  cached = v;
}
