import type { RelaySessionLike } from "../../protocol/client";
import { isTauri } from "../../protocol/tauri";
import { environments } from "../../shell/context";
import { enrollmentKey, loadRelayConfigs, type WebEnrollmentRecord } from "./keystore";
import { linkWithRoutes } from "./links";
import { servedBy, withServed } from "./served";
import { connectSavedRelayEnvironments, relayAvailable, type RelaySessionFactory, setPendingRelaySessionFactory, setRelaySessionFactory } from "./relay";

/**
 * The WASM transport (`crates/tandem-client-wasm`: route open, Noise IKpsk2, mux) for browser
 * builds, served next to the bundle at `wasm/tandem_client_wasm.js` when the build ships it
 * (`apps/ui/scripts/build-wasm.mjs`). Tries the routes a page may open (from an `https:` page
 * only `wss://` and loopback; from `http://` pages, such as a dev server, `ws://` too). `null`
 * when this build has no WASM transport.
 */
export async function loadWasmFactory(base: string): Promise<RelaySessionFactory | null> {
  try {
    const url = new URL(`${base}wasm/tandem_client_wasm.js`, location.origin).href;
    const mod = (await import(/* @vite-ignore */ url)) as {
      default?: () => Promise<unknown>;
      RelaySession: {
        fromLink(fragment: string, keys: unknown): Promise<RelaySessionLike>;
        fromEnrollment?(daemonId: string, keys: unknown): Promise<RelaySessionLike>;
      };
    };
    await mod.default?.();
    return async ({ daemonId, link, keyStore }) => {
      // Joining: the link's pairing/invite psk. Enrolled: the device psk from the stored record.
      // The whole link: its scheme says pairing or invite (a bare fragment reads as an invite).
      // A page the daemon serves itself connects over its own origin first (served.ts).
      const served = await servedBy();
      if (link) {
        const href = served?.daemonId === link.d ? linkWithRoutes(link, withServed(link.r ?? [], link.d, served)) : link.href;
        return mod.RelaySession.fromLink(href, keyStore);
      }
      if (!mod.RelaySession.fromEnrollment) throw new Error("this build cannot reconnect an enrolled device yet");
      const rec = (await keyStore.get(enrollmentKey(daemonId))) as WebEnrollmentRecord | null | undefined;
      if (rec == null) throw new Error("no enrollment stored for this daemon; join again");
      const routes = withServed(rec.routes ?? [], daemonId, served);
      if (JSON.stringify(routes) !== JSON.stringify(rec.routes ?? [])) await keyStore.put(enrollmentKey(daemonId), { ...rec, routes });
      return mod.RelaySession.fromEnrollment(daemonId, keyStore);
    };
  } catch {
    return null;
  }
}

const wasmUrl = (): string => new URL(`${import.meta.env.BASE_URL}wasm/tandem_client_wasm.js`, location.origin).href;

let loading: Promise<boolean> | null = null;

/**
 * Loads the WASM transport once (browser builds; native shells have their own) and reconnects
 * the saved remote environments with it. `true` when remote daemons are reachable.
 */
export function ensureWasmTransport(): Promise<boolean> {
  if (loading) return loading;
  if (isTauri() || relayAvailable()) return Promise.resolve(relayAvailable());
  const factory = loadWasmFactory(import.meta.env.BASE_URL).then((f) => {
    setRelaySessionFactory(f);
    setPendingRelaySessionFactory(null);
    if (!f) loading = null;
    return f;
  });
  // Saved environments show (connecting) at once and connect when the transport is ready.
  setPendingRelaySessionFactory(factory);
  connectSavedRelayEnvironments(environments);
  loading = factory.then((f) => f !== null);
  return loading;
}

/** Whether this build ships the WASM transport (a HEAD request; nothing is compiled). */
export async function wasmShipped(): Promise<boolean> {
  if (isTauri()) return false;
  try {
    const r = await fetch(wasmUrl(), { method: "HEAD" });
    return r.ok && (r.headers.get("content-type") ?? "").includes("javascript");
  } catch {
    return false;
  }
}

/** Startup: load at once when this device has remote environments or opens a join link. */
export function wasmNeededAtStartup(): boolean {
  return loadRelayConfigs().length > 0 || /^\/(join|j)\/?$/.test(location.pathname);
}
