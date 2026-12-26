import { createEffect, createRoot, on } from "solid-js";
import { decodeBridge, connectNativeRelay, connectRelaySession, type KeyStore, type Link, type NativeRelaySource, nativeRelaySas, type RelaySessionLike } from "../../protocol/client";
import { isTauri, tauriApi } from "../../protocol/tauri";
import { clientDevice } from "../../shell/layout";
import type { Connector, Environment } from "../../state/environment";
import { type EnvironmentRegistry, localThreadCache } from "../../state/environments";
import { transcriptCache } from "../../state/transcript-cache";
import { offlineQueue } from "../../state/offline";
import { setActiveRoute } from "../../state/active-route";
import { type EnrollmentStore, enrollmentStore, loadRelayConfigs, type RelayEnvConfig, webKeyStore } from "./keystore";
import type { JoinLink } from "./links";

/**
 * Remote environments (`docs/M5-INTERFACES.md` §10, §15): a daemon reached over its direct
 * listener (LAN, Tailscale) or the relay, whichever route answers first, either while joining
 * (the link's pairing/invite psk, principal `Pending`) or after enrollment (the device psk).
 * Each `Welcome.routes` replaces the stored routes. Native shells run the transport in Rust (`relay_env_connect`); browsers use the
 * WASM `RelaySession` (relay track) through `connectRelaySession`.
 */

/** What a browser build installs to make relay sessions (the WASM module, or the dev stand-in). */
export type RelaySessionFactory = (args: {
  envId: string;
  daemonId: string;
  /** Present while joining; absent for an enrolled environment (keys come from `keyStore`). */
  link?: JoinLink;
  keyStore: KeyStore;
}) => RelaySessionLike | Promise<RelaySessionLike>;

let factory: RelaySessionFactory | null = null;

/** The factory still loading (the WASM transport): saved environments show at once and connect when it is ready. */
let pendingFactory: Promise<RelaySessionFactory | null> | null = null;

export function setRelaySessionFactory(f: RelaySessionFactory | null): void {
  factory = f;
}

export function setPendingRelaySessionFactory(p: Promise<RelaySessionFactory | null> | null): void {
  pendingFactory = p;
}

export function relayAvailable(): boolean {
  return isTauri() || factory !== null || pendingFactory !== null;
}

/** A connector for an `Environment` plus the SAS of its current handshake. */
export interface RelayConnection {
  connector: Connector;
  sas(): Promise<string | null>;
}

export function relayConnection(envId: string, daemonId: string, link?: JoinLink): RelayConnection {
  const bridge = decodeBridge();
  if (isTauri()) {
    const source: NativeRelaySource = link ? { kind: "link", link: link.href } : { kind: "enrollment" };
    return {
      connector: (events) => {
        bridge.register(envId, events);
        return deferred(tauriApi().then((api) => connectNativeRelay(api, bridge, envId, source, (r) => setActiveRoute(envId, r))));
      },
      sas: () => tauriApi().then((api) => nativeRelaySas(api, envId)),
    };
  }
  let session: RelaySessionLike | null = null;
  return {
    connector: (events) => {
      bridge.register(envId, events);
      const ready: Promise<RelaySessionFactory | null> | null = factory ? Promise.resolve(factory) : pendingFactory;
      if (!ready) {
        queueMicrotask(() => events.status("closed", "this build cannot reach remote daemons yet"));
        return { send() {}, close() {} };
      }
      return deferred(
        ready.then((f) => {
          if (!f) throw new Error("this build cannot reach remote daemons yet");
          return f({ envId, daemonId, link, keyStore: webKeyStore() });
        }).then((s) => {
          session = s;
          return connectRelaySession(bridge, envId, s, (r) => setActiveRoute(envId, r));
        }),
        (reason) => events.status("closed", reason),
      );
    },
    sas: async () => session?.sas() ?? null,
  };
}

/** A `Link` whose transport is still being created; sends made meanwhile go out once it exists. */
function deferred(make: Promise<Link>, failed?: (reason: string) => void): Link {
  let link: Link | null = null;
  let closed = false;
  const pending: Parameters<Link["send"]>[0][] = [];
  make.then(
    (l) => {
      if (closed) return l.close();
      link = l;
      for (const m of pending.splice(0)) l.send(m);
    },
    (e: unknown) => failed?.(e instanceof Error ? e.message : String(e)),
  );
  return {
    send: (msg) => (link ? link.send(msg) : void pending.push(msg)),
    close: () => {
      closed = true;
      link?.close();
    },
    upload: (req, data) => (link?.upload ? link.upload(req, data) : Promise.reject(new Error("this connection takes inline attachments only"))),
    channel: (label, sink) => (link?.channel ? link.channel(label, sink) : { send() {}, ack() {}, close() {} }),
  };
}

/**
 * Refresh the stored route grant once it expires within this long. Device grants last 90 days
 * (`DEVICE_GRANT_TTL_SECS`, capped by a guest's enrollment expiry), and a device whose grant
 * expired cannot reach the relay to ask for a new one: it would have to pair or join again.
 */
export const GRANT_REFRESH_MS = 30 * 24 * 3600 * 1000;

/**
 * On an enrolled connection: asks the daemon for a fresh grant (`relay.grant`) when the stored
 * one is within {@link GRANT_REFRESH_MS} of expiring, and stores it. `true` when it did.
 */
export async function refreshGrant(
  env: Pick<Environment, "call">,
  envId: string,
  store: Pick<EnrollmentStore, "grantExpires" | "setGrant">,
  now: number = Date.now(),
): Promise<boolean> {
  const expires = await store.grantExpires(envId);
  if (expires == null || expires - now > GRANT_REFRESH_MS) return false;
  const r = await env.call({ type: "relay.grant" }, { quiet: true });
  if (r.type !== "relay_grant" || r.expires_ms <= expires) return false;
  await store.setGrant(envId, r.grant, r.expires_ms);
  return true;
}

/** Adds an enrolled relay environment to the registry and connects it. */
export function addRelayEnvironment(registry: EnvironmentRegistry, cfg: RelayEnvConfig): Environment {
  const conn = relayConnection(cfg.id, cfg.daemon_id);
  const env = registry.add({
    id: cfg.id,
    label: cfg.label,
    connector: conn.connector,
    device: clientDevice(),
    cache: localThreadCache(cfg.id),
    transcripts: transcriptCache(cfg.id),
    outbox: offlineQueue(cfg.id),
  });
  // Every time the enrolled connection comes up, keep its route grant from running out.
  createRoot(() =>
    createEffect(
      on(env.state, (s) => {
        if (s !== "connected") {
          if (s === "offline" || s === "reconnecting") setActiveRoute(cfg.id, undefined);
          return;
        }
        void refreshGrant(env, cfg.id, enrollmentStore()).catch(() => {});
        const routes = env.welcome()?.routes ?? [];
        if (routes.length > 0) void enrollmentStore().setRoutes(cfg.id, routes).catch(() => {});
      }),
    ),
  );
  env.connect();
  return env;
}

/** Startup: reconnects every environment this device joined or paired with. */
export function connectSavedRelayEnvironments(registry: EnvironmentRegistry): void {
  if (!relayAvailable()) return;
  const now = Date.now();
  for (const cfg of loadRelayConfigs()) {
    if (cfg.expires_ms != null && cfg.expires_ms < now) continue;
    addRelayEnvironment(registry, cfg);
  }
}
