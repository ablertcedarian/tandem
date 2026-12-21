import type { Enrollment, RouteHint } from "../../gen/proto";
import type { KeyStore } from "../../protocol/client";
import { isTauri, tauriApi } from "../../protocol/tauri";
import type { JoinLink } from "./links";
import { applyPrefs, NO_PREFS, type RoutePrefs } from "../network/model";
import { servedBy, withServed } from "./served";

/** An enrolled environment's routes (Settings › Environments, M5 §15.7). */
export interface RouteInfo {
  /** The daemon's routes (its last `Welcome.routes`, else the link's), default order. */
  advertised: RouteHint[];
  /** What the user added and the order they chose; stays on this device. */
  prefs: RoutePrefs;
  /** What a connection tries, in priority order. */
  effective: RouteHint[];
  last_good?: RouteHint | null;
}

/**
 * Where enrollments live (`docs/M5-INTERFACES.md` §2, §10): the `device_secret` (the device psk
 * secret), the route grant and the device's X25519 static key are secrets.
 *
 * - Native apps (desktop, phone): the platform keychain behind three typed Tauri commands
 *   (`enrollment_store` / `enrollment_load` / `enrollment_forget`, `relay_env.rs`): iOS/macOS
 *   Keychain with `ThisDeviceOnly` accessibility. The device key never leaves Rust; the webview
 *   only hands over the `Enrollment` it received and learns whether one exists.
 * - Web (guest web, browser): IndexedDB through the `KeyStore` the WASM transport also uses for
 *   its X25519 key (non-extractable `CryptoKey` where WebCrypto X25519 exists).
 *
 * The non-secret part of a joined environment (id, daemon name, relay if any, daemon id, `dk`) is a
 * plain device setting (`RelayEnvConfig`, localStorage) so the sidebar can show it offline.
 */

export interface RelayEnvConfig {
  id: string;
  label: string;
  relay: string;
  daemon_id: string;
  /** The daemon's X25519 static key, base64url (pinned). */
  dk: string;
  /** How this device joined: its own owner device (pairing) or as a member/guest (invite). */
  via: "pairing" | "invite";
  /** Guest enrollments end with their invite. */
  expires_ms?: number | null;
}

const CONFIG_KEY = "tandem.relayEnvironments";

function storage(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export function loadRelayConfigs(s: Pick<Storage, "getItem"> | null = storage()): RelayEnvConfig[] {
  try {
    const raw: unknown = JSON.parse(s?.getItem(CONFIG_KEY) ?? "[]");
    return Array.isArray(raw)
      ? (raw as RelayEnvConfig[]).filter((c) => c && typeof c.id === "string" && typeof c.daemon_id === "string" && typeof c.relay === "string")
      : [];
  } catch {
    return [];
  }
}

export function saveRelayConfig(cfg: RelayEnvConfig, s: Pick<Storage, "getItem" | "setItem"> | null = storage()): void {
  const list = loadRelayConfigs(s).filter((c) => c.id !== cfg.id && c.daemon_id !== cfg.daemon_id);
  try {
    s?.setItem(CONFIG_KEY, JSON.stringify([...list, cfg]));
  } catch {
    // Device settings are a convenience; the keychain record is what matters.
  }
}

export function removeRelayConfig(id: string, s: Pick<Storage, "getItem" | "setItem"> | null = storage()): void {
  try {
    s?.setItem(CONFIG_KEY, JSON.stringify(loadRelayConfigs(s).filter((c) => c.id !== id)));
  } catch {
    // ignore
  }
}

/** IndexedDB key/value store for the web transport (one object store, structured-clone values). */
export class IndexedDbKeyStore implements KeyStore {
  readonly #db: Promise<IDBDatabase>;

  constructor(name = "tandem-keys", factory: IDBFactory = indexedDB) {
    this.#db = new Promise((resolve, reject) => {
      const req = factory.open(name, 1);
      req.onupgradeneeded = () => req.result.createObjectStore("kv");
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => reject(req.error ?? new Error("IndexedDB unavailable"));
    });
  }

  async #run<T>(mode: IDBTransactionMode, f: (s: IDBObjectStore) => IDBRequest): Promise<T> {
    const db = await this.#db;
    return new Promise<T>((resolve, reject) => {
      const tx = db.transaction("kv", mode);
      const req = f(tx.objectStore("kv"));
      tx.oncomplete = () => resolve(req.result as T);
      tx.onerror = () => reject(tx.error ?? new Error("IndexedDB transaction failed"));
      tx.onabort = () => reject(tx.error ?? new Error("IndexedDB transaction aborted"));
    });
  }

  get(key: string): Promise<unknown> {
    return this.#run("readonly", (s) => s.get(key));
  }

  async put(key: string, value: unknown): Promise<void> {
    await this.#run("readwrite", (s) => s.put(value, key));
  }

  async delete(key: string): Promise<void> {
    await this.#run("readwrite", (s) => s.delete(key));
  }
}

/** In-memory fallback (private browsing without IndexedDB, tests). Lost on reload. */
export class MemoryKeyStore implements KeyStore {
  readonly #m = new Map<string, unknown>();
  async get(key: string): Promise<unknown> {
    return this.#m.get(key);
  }
  async put(key: string, value: unknown): Promise<void> {
    this.#m.set(key, value);
  }
  async delete(key: string): Promise<void> {
    this.#m.delete(key);
  }
}

let shared: KeyStore | undefined;

/** The window's web key store (IndexedDB, or memory when it is unavailable). */
export function webKeyStore(): KeyStore {
  if (shared) return shared;
  try {
    shared = typeof indexedDB !== "undefined" ? new IndexedDbKeyStore() : new MemoryKeyStore();
  } catch {
    shared = new MemoryKeyStore();
  }
  return shared;
}

/** Saves, loads and forgets the secret half of an enrollment for an environment. */
export interface EnrollmentStore {
  /** `link` is the one the device joined with: the web transport rebuilds its session from it and the stored keys. */
  store(envId: string, enrollment: Enrollment, link: JoinLink): Promise<void>;
  has(envId: string): Promise<boolean>;
  forget(envId: string): Promise<void>;
  /** When the stored route grant expires (ms since the epoch); `null` without an enrollment. */
  grantExpires(envId: string): Promise<number | null>;
  /** Keeps a fresher route grant from `relay.grant` (ignored when it is not fresher). */
  setGrant(envId: string, grant: string, expiresMs: number): Promise<void>;
  /** Keeps the routes the daemon advertised (`Welcome.routes`, M5 §15); an empty list keeps the stored ones. */
  setRoutes(envId: string, routes: RouteHint[]): Promise<void>;
  /** The environment's routes and this device's preferences; `null` without an enrollment. */
  routeInfo(envId: string): Promise<RouteInfo | null>;
  /** Replaces the preferences (routes the user added, their order); applies at the next connect. */
  setRoutePrefs(envId: string, prefs: RoutePrefs): Promise<RouteInfo | null>;
}

/** Native: the shell's keychain commands. The device key generated for the join stays in Rust. */
export const nativeEnrollments: EnrollmentStore = {
  async store(envId, enrollment, link) {
    const api = await tauriApi();
    // The link gives the route (relay, daemon id, pinned key); the enrollment the device psk and grant.
    await api.invoke("enrollment_store", { envId, enrollment, link: link.href });
  },
  async has(envId) {
    const api = await tauriApi();
    return api.invoke<boolean>("enrollment_load", { envId });
  },
  async forget(envId) {
    const api = await tauriApi();
    await api.invoke("enrollment_forget", { envId });
  },
  async grantExpires(envId) {
    const api = await tauriApi();
    return (await api.invoke<number | null>("enrollment_grant_expires", { envId })) ?? null;
  },
  async setGrant(envId, grant, expiresMs) {
    const api = await tauriApi();
    await api.invoke("enrollment_set_grant", { envId, grant, expiresMs });
  },
  async setRoutes(envId, routes) {
    if (routes.length === 0) return;
    const api = await tauriApi();
    await api.invoke("enrollment_set_routes", { envId, routes });
  },
  async routeInfo(envId) {
    const api = await tauriApi();
    return api.invoke<RouteInfo>("enrollment_routes", { envId });
  },
  async setRoutePrefs(envId, prefs) {
    const api = await tauriApi();
    return api.invoke<RouteInfo>("enrollment_set_route_prefs", { envId, prefs });
  },
};

/**
 * The web key-store schema shared with the WASM transport (`docs/M5-INTERFACES.md` §10,
 * "Guest key store"): `enrollment:<daemon_id>` holds a {@link WebEnrollmentRecord}, which
 * `RelaySession.fromEnrollment(daemon_id, keyStore)` reads to reconnect with the device psk
 * (label `device`, from `enrollment.device_secret`). `enrollment-env:<env_id>` maps an
 * environment to its daemon id. The single-use pairing/invite secret of the join link is never
 * stored. Keys the WASM module writes itself (its X25519 device key) live under `wasm:`.
 */
export interface WebEnrollmentRecord {
  /** The relay, or "" without one. */
  relay: string;
  /** Every route (the link's, then each `Welcome.routes`), priority order. */
  routes?: RouteHint[];
  /** This device's own routes and order (`tandem_proto::relay::RoutePrefs`), applied by the WASM session. */
  prefs?: RoutePrefs;
  daemon_id: string;
  /** The daemon's pinned X25519 static key, base64url. */
  dk: string;
  enrollment: Enrollment;
}

export const enrollmentKey = (daemonId: string): string => `enrollment:${daemonId}`;
const envKey = (envId: string): string => `enrollment-env:${envId}`;

/** Web: IndexedDB records in the schema above. */
export function webEnrollments(keys: KeyStore = webKeyStore()): EnrollmentStore {
  const daemonOf = async (envId: string) => (await keys.get(envKey(envId))) as string | undefined;
  return {
    store: async (envId, enrollment, link) => {
      const routes = withServed(link.routes, link.d, await servedBy());
      const record: WebEnrollmentRecord = { relay: link.relay, routes, daemon_id: link.d, dk: link.dk, enrollment };
      await keys.put(enrollmentKey(link.d), record);
      await keys.put(envKey(envId), link.d);
    },
    has: async (envId) => {
      const d = await daemonOf(envId);
      return d !== undefined && (await keys.get(enrollmentKey(d))) != null;
    },
    forget: async (envId) => {
      const d = await daemonOf(envId);
      if (d !== undefined) await keys.delete(enrollmentKey(d));
      await keys.delete(envKey(envId));
    },
    grantExpires: async (envId) => {
      const d = await daemonOf(envId);
      const rec = d === undefined ? undefined : ((await keys.get(enrollmentKey(d))) as WebEnrollmentRecord | undefined);
      return rec?.enrollment.grant_expires_ms ?? null;
    },
    setGrant: async (envId, grant, expiresMs) => {
      const d = await daemonOf(envId);
      const rec = d === undefined ? undefined : ((await keys.get(enrollmentKey(d))) as WebEnrollmentRecord | undefined);
      if (!rec || !grant || expiresMs < rec.enrollment.grant_expires_ms) return;
      await keys.put(enrollmentKey(rec.daemon_id), { ...rec, enrollment: { ...rec.enrollment, grant, grant_expires_ms: expiresMs } });
    },
    setRoutes: async (envId, routes) => {
      const d = await daemonOf(envId);
      const rec = d === undefined ? undefined : ((await keys.get(enrollmentKey(d))) as WebEnrollmentRecord | undefined);
      if (!rec || routes.length === 0) return;
      routes = withServed(routes, rec.daemon_id, await servedBy());
      if (JSON.stringify(rec.routes ?? []) === JSON.stringify(routes)) return;
      await keys.put(enrollmentKey(rec.daemon_id), { ...rec, routes });
    },
    routeInfo: async (envId) => {
      const rec = await recordOf(envId);
      return rec ? webRouteInfo(rec) : null;
    },
    setRoutePrefs: async (envId, prefs) => {
      const rec = await recordOf(envId);
      if (!rec) return null;
      const next = { ...rec, prefs: { extra: prefs.extra.slice(0, 16), order: prefs.order.slice(0, 64) } };
      if (webRouteInfo(next).effective.length === 0) throw new Error("that would leave no route to the daemon");
      await keys.put(enrollmentKey(rec.daemon_id), next);
      return webRouteInfo(next);
    },
  };
  async function recordOf(envId: string): Promise<WebEnrollmentRecord | undefined> {
    const d = await daemonOf(envId);
    return d === undefined ? undefined : ((await keys.get(enrollmentKey(d))) as WebEnrollmentRecord | undefined);
  }
}

/** Route info of a web record: advertised = its routes plus the relay, in default order. */
export function webRouteInfo(rec: Pick<WebEnrollmentRecord, "relay" | "routes" | "prefs">): RouteInfo {
  const advertised = [...(rec.routes ?? [])];
  if (rec.relay && !advertised.some((r) => r.kind === "relay")) advertised.push({ kind: "relay", via: "relay", url: rec.relay });
  const prefs = rec.prefs ?? NO_PREFS;
  return { advertised, prefs, effective: applyPrefs(advertised, prefs) };
}

export function enrollmentStore(): EnrollmentStore {
  return isTauri() ? nativeEnrollments : webEnrollments();
}
