import { type Accessor, createSignal } from "solid-js";
import { newId } from "../lib/ids";
import { decodeBridge } from "../protocol/client";
import { connectDesktop, type DesktopTarget, forwardClose, forwardOpen, openExternal, type Progress, tauriApi } from "../protocol/tauri";
import type { ThreadSummary } from "../gen/proto";
import { Environment, type EnvironmentInit, type ThreadListCache } from "./environment";
import { isPhone } from "../shell/layout";
import { offlineQueue } from "./offline";
import { transcriptCache } from "./transcript-cache";
import { directPorts, forwardedPorts, type PortAccess } from "./ports";

/** A dev WebSocket environment as stored in device settings. */
export interface DevEnvConfig {
  id: string;
  label: string;
  url: string;
  token: string;
}

/** A machine reached through the desktop shell (ssh alias or the Mac's local daemon). */
export interface DesktopEnvConfig {
  id: string;
  label: string;
  target: DesktopTarget;
}

const STORAGE_KEY = "tandem.devEnvironments";
const DESKTOP_KEY = "tandem.desktopEnvironments";

/** Every environment this client knows, keyed by EnvironmentId. */
export class EnvironmentRegistry {
  readonly #envs = new Map<string, Environment>();
  readonly list: Accessor<Environment[]>;
  readonly #setList: (v: Environment[]) => void;

  constructor(readonly onError: (env: string, message: string) => void = () => {}) {
    const [list, setList] = createSignal<Environment[]>([]);
    this.list = list;
    this.#setList = setList;
    // Phones kill hidden pages without notice: save what changed while we still can.
    if (typeof document !== "undefined")
      document.addEventListener("visibilitychange", () => {
        if (document.visibilityState === "hidden") for (const env of this.#envs.values()) env.flushTranscripts();
      });
    if (typeof window !== "undefined")
      window.addEventListener("pagehide", () => {
        for (const env of this.#envs.values()) env.flushTranscripts();
      });
  }

  get(id: string): Environment | undefined {
    return this.#envs.get(id);
  }

  add(init: Omit<EnvironmentInit, "onError">): Environment {
    this.#envs.get(init.id)?.disconnect();
    const env = new Environment({ ...init, onError: (m) => this.onError(init.label, m) });
    this.#envs.set(init.id, env);
    this.#setList([...this.#envs.values()]);
    return env;
  }

  remove(id: string): void {
    this.#envs.get(id)?.disconnect();
    this.#envs.get(id)?.forgetTranscripts();
    if (this.#envs.delete(id)) this.#setList([...this.#envs.values()]);
  }

  /** A daemon reached over the dev WebSocket (`tandemd serve --dev-ws`), decoded in the worker. */
  addDev(cfg: DevEnvConfig): Environment {
    const bridge = decodeBridge();
    const env = this.add({
      id: cfg.id,
      label: cfg.label,
      connector: (events) => {
        bridge.register(cfg.id, events);
        return bridge.connectDev(cfg.id, cfg.url, cfg.token);
      },
      cache: localThreadCache(cfg.id),
      transcripts: transcriptCache(cfg.id),
      ports: directPorts(devHost(cfg.url)),
      // The offline queue is the phone's (SPEC §10.7): a dev daemon opened in the phone layout.
      outbox: isPhone() ? offlineQueue(cfg.id) : undefined,
    });
    env.connect();
    return env;
  }
}

/** Where a dev WebSocket daemon's ports are: the WebSocket's host. */
function devHost(url: string): string {
  try {
    return new URL(url).hostname || "localhost";
  } catch {
    return "localhost";
  }
}

/** Ports of a desktop-shell environment: forwarded over ssh, direct for the Mac's daemon. */
export function desktopPorts(target: DesktopTarget): PortAccess {
  const external = (url: string) =>
    void tauriApi()
      .then((api) => openExternal(api, url))
      .catch((e: unknown) => {
        const why = e instanceof Error ? e.message : String(e);
        // Loaded lazily: the UI kit needs a DOM, and this module also runs in tests without one.
        void import("../ui").then(({ toast }) => toast(`Could not open ${url} in your browser: ${why}`, "error"));
      });
  if (target.kind === "local") return directPorts("localhost", external);
  return forwardedPorts({
    open: (port, local) => tauriApi().then((api) => forwardOpen(api, target.alias, port, local)),
    close: (port) => tauriApi().then((api) => forwardClose(api, target.alias, port)),
    openExternal: external,
  });
}

/**
 * Adds a desktop-shell environment to `registry`: the shell runs ssh (or opens the local socket)
 * and forwards frame batches to the decode worker; the `Environment` drives Hello, resume and
 * reconnects as for any other link.
 */
export function addDesktopEnvironment(
  registry: EnvironmentRegistry,
  cfg: DesktopEnvConfig,
  onProgress?: (env: string, p: Progress) => void,
): Environment {
  const bridge = decodeBridge();
  const env = registry.add({
    id: cfg.id,
    label: cfg.label,
    connector: (events) => {
      bridge.register(cfg.id, events);
      let link: ReturnType<typeof connectDesktop> | null = null;
      let closedEarly = false;
      const pending: Parameters<ReturnType<typeof connectDesktop>["send"]>[0][] = [];
      void tauriApi().then((api) => {
        if (closedEarly) return;
        link = connectDesktop(api, bridge, cfg.id, cfg.target, (p) => onProgress?.(cfg.id, p));
        for (const m of pending.splice(0)) link.send(m);
      });
      return {
        send: (msg) => (link ? link.send(msg) : void pending.push(msg)),
        close: () => {
          closedEarly = true;
          link?.close();
        },
        upload: (req, data) => (link?.upload ? link.upload(req, data) : Promise.reject(new Error(`Not connected to ${cfg.label}. Try again once it reconnects.`))),
        // A view binds only after its `pty.open` reply, which needs the link to exist.
        channel: (label, sink) => (link?.channel ? link.channel(label, sink) : { send() {}, ack() {}, close() {} }),
      };
    },
    cache: localThreadCache(cfg.id),
    transcripts: transcriptCache(cfg.id),
    ports: desktopPorts(cfg.target),
    local: cfg.target.kind === "local",
  });
  env.connect();
  return env;
}

export function loadDesktopConfigs(storage: Pick<Storage, "getItem"> | null = safeStorage()): DesktopEnvConfig[] {
  try {
    const parsed: unknown = JSON.parse(storage?.getItem(DESKTOP_KEY) ?? "[]");
    if (!Array.isArray(parsed)) return [];
    const valid = (parsed as DesktopEnvConfig[]).filter(
      (c) => c && typeof c.id === "string" && (c.target?.kind === "local" || (c.target?.kind === "ssh" && typeof c.target.alias === "string")),
    );
    // One entry per machine: earlier builds let the same alias be added twice.
    const seen = new Set<string>();
    return valid.filter((c) => {
      const key = desktopTargetKey(c.target);
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    });
  } catch {
    return [];
  }
}

/** Identifies the machine a desktop config reaches; two configs with one key are one machine. */
export function desktopTargetKey(target: DesktopEnvConfig["target"]): string {
  return target.kind === "local" ? "local" : `ssh:${target.alias.trim().toLowerCase()}`;
}

/** The saved config that already reaches this ssh alias, if any. */
export function findSshConfig(alias: string, storage: Pick<Storage, "getItem"> | null = safeStorage()): DesktopEnvConfig | undefined {
  const key = desktopTargetKey({ kind: "ssh", alias });
  return loadDesktopConfigs(storage).find((c) => desktopTargetKey(c.target) === key);
}

export function saveDesktopConfigs(configs: DesktopEnvConfig[], storage: Pick<Storage, "setItem"> | null = safeStorage()): void {
  try {
    storage?.setItem(DESKTOP_KEY, JSON.stringify(configs));
  } catch {
    // Device settings are a convenience.
  }
}

/** Forgets a saved desktop environment (a cancelled "Add machine", a removed machine). */
export function removeDesktopConfig(id: string, storage: Pick<Storage, "getItem" | "setItem"> | null = safeStorage()): DesktopEnvConfig[] {
  const left = loadDesktopConfigs(storage).filter((c) => c.id !== id);
  saveDesktopConfigs(left, storage);
  return left;
}

export function newSshConfig(alias: string, label?: string): DesktopEnvConfig {
  return { id: newId(), label: label?.trim() || alias, target: { kind: "ssh", alias } };
}

export function newLocalConfig(): DesktopEnvConfig {
  return { id: newId(), label: "This Mac", target: { kind: "local" } };
}

/** Device-local copy of an environment's thread list (titles and status only). */
export function localThreadCache(envId: string, storage: Pick<Storage, "getItem" | "setItem"> | null = safeStorage()): ThreadListCache {
  const key = `tandem.threads.${envId}`;
  return {
    load() {
      try {
        const parsed: unknown = JSON.parse(storage?.getItem(key) ?? "[]");
        return Array.isArray(parsed) ? (parsed as ThreadSummary[]).filter((t) => t && typeof t.thread_id === "string") : [];
      } catch {
        return [];
      }
    },
    save(threads) {
      try {
        storage?.setItem(key, JSON.stringify(threads.slice(0, 500)));
      } catch {
        // full or blocked storage: the cache is a convenience
      }
    },
  };
}

function safeStorage(): Storage | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

export function loadDevConfigs(): DevEnvConfig[] {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    const parsed: unknown = raw ? JSON.parse(raw) : [];
    return Array.isArray(parsed) ? (parsed as DevEnvConfig[]).filter((c) => c && typeof c.url === "string") : [];
  } catch {
    return [];
  }
}

export function saveDevConfigs(configs: DevEnvConfig[]): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(configs));
  } catch {
    // Device settings are a convenience; a blocked storage just means no persistence.
  }
}

export function newDevConfig(url: string, token: string, label?: string): DevEnvConfig {
  return { id: newId(), label: label?.trim() || new URL(url).host, url, token };
}
