import { type Accessor, type Component, createSignal } from "solid-js";
import type { Environment } from "../state/environment";

/**
 * Shell extension points (SPEC §12). Features never import each other or edit the shell; they
 * register panels, settings pages and routes here, and the shell renders whatever is registered
 * for a slot in `order`.
 */

export type PanelSlot =
  /** Left sidebar below the environment switcher. */
  | "sidebar"
  /** Home screen when no thread is open. */
  | "home"
  /** The thread's main column (the transcript). */
  | "thread-main"
  /** Under the main column (the composer). */
  | "thread-footer"
  /** Right-hand tabbed panel (approvals, diff, share, ...). */
  | "thread-aside"
  /** Small status chips in the thread header, before the panel toggles (the PR chip). */
  | "thread-header"
  /** Bottom drawer (terminal). */
  | "thread-bottom";

export interface ThreadContext {
  env: Environment;
  threadId: string;
}

export interface PanelDef {
  id: string;
  slot: PanelSlot;
  title: string;
  order?: number;
  /** Thread slots receive `ThreadContext`; others receive `{}`. */
  component: Component<Partial<ThreadContext>>;
}

export type SettingsScope = "device" | "daemon" | "project";

export interface SettingsPageDef {
  id: string;
  title: string;
  scope: SettingsScope;
  order?: number;
  component: Component;
}

export interface RouteDef {
  path: string;
  component: Component;
}

function registry<T extends { id?: string; path?: string; order?: number }>() {
  const [items, setItems] = createSignal<T[]>([]);
  const keyOf = (t: T) => t.id ?? t.path ?? "";
  return {
    items: items as Accessor<T[]>,
    add(item: T) {
      setItems((list) =>
        [...list.filter((x) => keyOf(x) !== keyOf(item)), item].sort((a, b) => (a.order ?? 100) - (b.order ?? 100)),
      );
    },
    remove(key: string) {
      setItems((list) => list.filter((x) => keyOf(x) !== key));
    },
  };
}

const panels = registry<PanelDef>();
const settingsPages = registry<SettingsPageDef>();
const routes = registry<RouteDef>();

export const registerPanel = panels.add;
export const unregisterPanel = panels.remove;
export const registerSettingsPage = settingsPages.add;
export const registerRoute = routes.add;

export function panelsFor(slot: PanelSlot): PanelDef[] {
  return panels.items().filter((p) => p.slot === slot);
}

/** A feature's request to show one of the thread's right-hand panels (`thread-aside`). */
export interface AsideRequest {
  id: string;
  /** Free-form input for the panel, e.g. the text to start a side question with. */
  seed?: string;
  /** Distinguishes repeated requests for the same panel. */
  n: number;
}

const [asideRequest, setAsideRequest] = createSignal<AsideRequest | null>(null);
let asideRequests = 0;

/** Opens the `thread-aside` panel `id` in the current thread view (features cannot reach the shell's state). */
export function openAside(id: string, seed?: string): void {
  setAsideRequest({ id, seed, n: ++asideRequests });
}

/** The latest `openAside` request; the shell opens the panel, the panel may read `seed`. */
export const requestedAside = asideRequest;

export const allSettingsPages = settingsPages.items;
export const extraRoutes = routes.items;

/**
 * The file each thread's Files panel shows, keyed by environment and thread. The transcript
 * sets it when a file link is clicked; the Files panel reads it and fetches with `file.read`.
 */
const [openFiles, setOpenFiles] = createSignal<ReadonlyMap<string, string>>(new Map());
const fileKey = (envId: string, threadId: string) => `${envId}\u0000${threadId}`;
export function threadFile(envId: string, threadId: string): string | null {
  return openFiles().get(fileKey(envId, threadId)) ?? null;
}
export function setThreadFile(envId: string, threadId: string, path: string): void {
  setOpenFiles((m) => new Map(m).set(fileKey(envId, threadId), path));
}
/** Shows `path` in the thread's Files panel and brings the panel forward. */
export function openThreadFile(envId: string, threadId: string, path: string): void {
  setThreadFile(envId, threadId, path);
  openAside("files");
}

/**
 * The artifact each thread's Artifacts panel shows (features/artifacts), keyed like the open
 * file: the artifact's key, and a version index when the user picked an older one (null follows
 * the newest version as the agent updates it).
 */
export interface ArtifactSelection {
  key: string;
  version: number | null;
}
const [openArtifacts, setOpenArtifacts] = createSignal<ReadonlyMap<string, ArtifactSelection | null>>(new Map());
export function threadArtifact(envId: string, threadId: string): ArtifactSelection | null {
  return openArtifacts().get(fileKey(envId, threadId)) ?? null;
}
export function setThreadArtifact(envId: string, threadId: string, sel: ArtifactSelection | null): void {
  setOpenArtifacts((m) => new Map(m).set(fileKey(envId, threadId), sel));
}
/** Shows an artifact (at `version`, or following the newest) and brings the Artifacts panel forward. */
export function openThreadArtifact(envId: string, threadId: string, key: string, version: number | null = null): void {
  setThreadArtifact(envId, threadId, { key, version });
  openAside("artifacts");
}
