import { type Accessor, createSignal } from "solid-js";

/** Leave the thread itself at least this wide when a right-hand panel grows. */
export const THREAD_MIN = 360;

export interface PaneWidth {
  width: Accessor<number>;
  set: (px: number) => void;
  reset: () => void;
  /** Pointer-drag on a handle at the panel's left edge (the panel sits right of it). */
  startDrag: (e: PointerEvent) => void;
  readonly default: number;
}

/** Clamps to [min, max], and so the thread keeps `THREAD_MIN` of `viewport` px. */
export function clampPane(px: number, min: number, max: number, fallback: number, viewport = Number.POSITIVE_INFINITY): number {
  if (!Number.isFinite(px)) return fallback;
  const room = Math.max(min, viewport - THREAD_MIN);
  return Math.round(Math.max(min, Math.min(max, room, px)));
}

/** A per-device, persisted width for a panel that is resized from its left edge. */
export function paneWidth(key: string, def: number, min: number, max: number): PaneWidth {
  const viewport = () => (typeof window === "undefined" ? Number.POSITIVE_INFINITY : window.innerWidth);
  const load = () => {
    try {
      const v = globalThis.localStorage?.getItem(key);
      return v == null ? def : clampPane(Number(v), min, max, def);
    } catch {
      return def;
    }
  };
  const [width, setWidth] = createSignal(load());
  const set = (px: number) => {
    const w = clampPane(px, min, max, def, viewport());
    setWidth(w);
    try {
      globalThis.localStorage?.setItem(key, String(w));
    } catch {
      /* per-device convenience only */
    }
  };
  const startDrag = (e: PointerEvent) => {
    e.preventDefault();
    const handle = e.currentTarget as HTMLElement;
    const panel = handle.parentElement as HTMLElement;
    const rect = panel.getBoundingClientRect();
    // The thread column beside it keeps THREAD_MIN; whatever it has beyond that is ours to take.
    const column = panel.parentElement?.querySelector<HTMLElement>(".thread-column");
    const slack = column ? Math.max(0, column.getBoundingClientRect().width - THREAD_MIN) : Number.POSITIVE_INFINITY;
    const cap = Math.max(width(), rect.width + slack);
    handle.setPointerCapture(e.pointerId);
    document.body.classList.add("resizing-pane");
    const move = (m: PointerEvent) => set(Math.min(rect.right - m.clientX, cap));
    const done = () => {
      handle.removeEventListener("pointermove", move);
      handle.removeEventListener("pointerup", done);
      handle.removeEventListener("pointercancel", done);
      document.body.classList.remove("resizing-pane");
    };
    handle.addEventListener("pointermove", move);
    handle.addEventListener("pointerup", done);
    handle.addEventListener("pointercancel", done);
  };
  return { width, set, reset: () => set(def), startDrag, default: def };
}

/** The right-hand panel (side chat, Files, Diff, …) and the terminal split. */
export const asideWidth = paneWidth("tandem.asideWidth", 340, 260, 1000);
export const terminalWidth = paneWidth("tandem.terminalWidth", 560, 280, 1400);
