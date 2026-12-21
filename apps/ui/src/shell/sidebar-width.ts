import { createSignal } from "solid-js";

/** Per-device sidebar width, dragged from its right edge; double-click resets it. */
const KEY = "tandem.sidebarWidth";
export const SIDEBAR_DEFAULT = 272;
export const SIDEBAR_MIN = 200;
export const SIDEBAR_MAX = 560;

export function clampWidth(px: number): number {
  if (!Number.isFinite(px)) return SIDEBAR_DEFAULT;
  return Math.round(Math.min(SIDEBAR_MAX, Math.max(SIDEBAR_MIN, px)));
}

function load(): number {
  try {
    const v = globalThis.localStorage?.getItem(KEY);
    return v == null ? SIDEBAR_DEFAULT : clampWidth(Number(v));
  } catch {
    return SIDEBAR_DEFAULT;
  }
}

function save(px: number): void {
  try {
    globalThis.localStorage?.setItem(KEY, String(px));
  } catch {
    /* per-device convenience only */
  }
}

const [width, setWidthSignal] = createSignal(load());

export const sidebarWidth = width;

export function setSidebarWidth(px: number): void {
  const w = clampWidth(px);
  setWidthSignal(w);
  save(w);
}

/** Pointer-drag handler for the resize handle: `left` is the sidebar's left edge in px. */
export function startSidebarDrag(e: PointerEvent, left: number): void {
  e.preventDefault();
  const handle = e.currentTarget as HTMLElement;
  handle.setPointerCapture(e.pointerId);
  document.body.classList.add("resizing-sidebar");
  const move = (m: PointerEvent) => setSidebarWidth(m.clientX - left);
  const done = () => {
    handle.removeEventListener("pointermove", move);
    handle.removeEventListener("pointerup", done);
    handle.removeEventListener("pointercancel", done);
    document.body.classList.remove("resizing-sidebar");
  };
  handle.addEventListener("pointermove", move);
  handle.addEventListener("pointerup", done);
  handle.addEventListener("pointercancel", done);
}

/** Per-device: whether the sidebar is collapsed to a thin rail (⌘B, or its collapse button). */
const COLLAPSED_KEY = "tandem.sidebarCollapsed";
function loadCollapsed(): boolean {
  try {
    return globalThis.localStorage?.getItem(COLLAPSED_KEY) === "1";
  } catch {
    return false;
  }
}
const [collapsed, setCollapsedSignal] = createSignal(loadCollapsed());
export const sidebarCollapsed = collapsed;
export function setSidebarCollapsed(v: boolean): void {
  setCollapsedSignal(v);
  try {
    globalThis.localStorage?.setItem(COLLAPSED_KEY, v ? "1" : "0");
  } catch {
    /* per-device convenience only */
  }
}
export function toggleSidebar(): void {
  setSidebarCollapsed(!collapsed());
}
