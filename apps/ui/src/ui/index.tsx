import {
  type Accessor,
  createEffect,
  createSignal,
  createUniqueId,
  For,
  Index,
  type JSX,
  onCleanup,
  Show,
  splitProps,
  on,
} from "solid-js";
import { Portal } from "solid-js/web";

import { Icon } from "./brand";

export { EmptyState, Icon, type IconName, OrbitArt, OrbitMark } from "./brand";
export { EditableTitle } from "./editable-title";

/** The component kit: small, unstyled-by-default primitives themed through CSS variables. */

type ButtonVariant = "primary" | "secondary" | "ghost" | "danger";

export function Button(props: JSX.ButtonHTMLAttributes<HTMLButtonElement> & { variant?: ButtonVariant; size?: "sm" | "md" }) {
  const [own, rest] = splitProps(props, ["variant", "size", "class", "type"]);
  return (
    <button
      type={own.type ?? "button"}
      class={`btn btn-${own.variant ?? "secondary"} btn-${own.size ?? "md"} ${own.class ?? ""}`}
      {...rest}
    />
  );
}

export function Input(props: JSX.InputHTMLAttributes<HTMLInputElement> & { label?: string; hint?: string }) {
  const [own, rest] = splitProps(props, ["label", "hint", "class", "id"]);
  const id = own.id ?? createUniqueId();
  return (
    <div class="field">
      <Show when={own.label}>
        <label for={id} class="field-label">
          {own.label}
        </label>
      </Show>
      <input id={id} class={`input ${own.class ?? ""}`} {...rest} />
      <Show when={own.hint}>
        <span class="field-hint">{own.hint}</span>
      </Show>
    </div>
  );
}

export function TextArea(props: JSX.TextareaHTMLAttributes<HTMLTextAreaElement>) {
  const [own, rest] = splitProps(props, ["class"]);
  return <textarea class={`input textarea ${own.class ?? ""}`} {...rest} />;
}

/** Keyboard shortcut chip, e.g. `<Kbd keys={["Mod", "K"]} />`; `Mod` is ⌘ on Apple platforms. */
export function Kbd(props: { keys: string[] }) {
  const apple = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);
  const label = (k: string) => (k === "Mod" ? (apple ? "⌘" : "Ctrl") : k === "Shift" && apple ? "⇧" : k === "Alt" && apple ? "⌥" : k);
  return (
    <span class="kbd-group">
      <For each={props.keys}>{(k) => <kbd class="kbd">{label(k)}</kbd>}</For>
    </span>
  );
}

export interface ListProps<T> {
  items: readonly T[];
  key: (item: T) => string;
  children: (item: T, selected: Accessor<boolean>) => JSX.Element;
  selected?: string | null;
  onSelect?: (item: T) => void;
  label: string;
  empty?: JSX.Element;
}

/** A listbox with roving selection: arrow keys, Home/End, Enter to activate. */
export function List<T>(props: ListProps<T>) {
  const [focusKey, setFocusKey] = createSignal<string | null>(null);
  // The keyboard cursor follows the selection: when the selection moves (to another row, or to
  // another list entirely, as with the sidebar's Pinned and project groups), drop the old cursor
  // so no stale row stays highlighted.
  createEffect(on(() => props.selected, () => setFocusKey(null), { defer: true }));
  const current = () => focusKey() ?? props.selected ?? null;
  const move = (delta: number) => {
    const items = props.items;
    if (items.length === 0) return;
    const at = items.findIndex((i) => props.key(i) === current());
    const next = items[Math.max(0, Math.min(items.length - 1, at < 0 ? 0 : at + delta))]!;
    setFocusKey(props.key(next));
    document.getElementById(`opt-${props.key(next)}`)?.scrollIntoView({ block: "nearest" });
  };
  const onKeyDown = (e: KeyboardEvent) => {
    const keys: Record<string, () => void> = {
      ArrowDown: () => move(1),
      ArrowUp: () => move(-1),
      Home: () => move(-Infinity),
      End: () => move(Infinity),
      Enter: () => {
        const item = props.items.find((i) => props.key(i) === current());
        if (item) props.onSelect?.(item);
      },
    };
    const fn = keys[e.key];
    if (fn) {
      e.preventDefault();
      fn();
    }
  };
  return (
    <Show when={props.items.length > 0} fallback={props.empty}>
      <ul class="list" role="listbox" tabindex="0" aria-label={props.label} onKeyDown={onKeyDown} aria-activedescendant={current() ? `opt-${current()}` : undefined}>
        <For each={props.items}>
          {(item) => {
            const selected = () => props.key(item) === current();
            return (
              <li
                id={`opt-${props.key(item)}`}
                role="option"
                class="list-item"
                classList={{ "is-selected": selected(), "is-active": props.key(item) === props.selected }}
                aria-selected={selected()}
                onClick={() => {
                  setFocusKey(null);
                  props.onSelect?.(item);
                }}
              >
                {props.children(item, selected)}
              </li>
            );
          }}
        </For>
      </ul>
    </Show>
  );
}

/** Modal dialog on the native `<dialog>` element: focus trap, Escape and top layer for free. */
export function Dialog(props: { open: boolean; onClose: () => void; title: string; children: JSX.Element; footer?: JSX.Element }) {
  let el!: HTMLDialogElement;
  createEffect(() => {
    if (props.open && !el.open) el.showModal?.();
    else if (!props.open && el.open) el.close();
  });
  return (
    <dialog
      ref={el}
      class="dialog"
      aria-label={props.title}
      onClose={() => props.onClose()}
      onClick={(e) => {
        if (e.target === el) props.onClose(); // backdrop click
      }}
    >
      <Show when={props.open}>
        <header class="dialog-header">
          <h2>{props.title}</h2>
          <Button variant="ghost" size="sm" aria-label="Close" onClick={() => props.onClose()}>
            <Icon name="close" size={14} />
          </Button>
        </header>
        <div class="dialog-body">{props.children}</div>
        <Show when={props.footer}>
          <footer class="dialog-footer">{props.footer}</footer>
        </Show>
      </Show>
    </dialog>
  );
}

export type ToastLevel = "info" | "success" | "warning" | "error";
interface Toast {
  id: number;
  level: ToastLevel;
  message: string;
  /** How many times this same message arrived while shown. */
  count: number;
  leaving: boolean;
  ms: number;
}

const [toasts, setToasts] = createSignal<Toast[]>([]);
let toastSeq = 0;
const toastTimers = new Map<number, ReturnType<typeof setTimeout>>();
/** How long each level stays. Errors stay longer but still clear; 0 means until dismissed. */
export const TOAST_MS: Record<ToastLevel, number> = { info: 4000, success: 4000, warning: 7000, error: 12000 };
const TOAST_MAX = 4;
const TOAST_EXIT_MS = 180;

function armToast(id: number, ms: number): void {
  clearTimeout(toastTimers.get(id));
  toastTimers.delete(id);
  if (ms > 0) toastTimers.set(id, setTimeout(() => dismissToast(id), ms));
}

/**
 * Shows a transient notice. The same message again (e.g. a reconnecting daemon repeating its
 * error) bumps a count on the shown toast and restarts its timer instead of stacking.
 */
export function toast(message: string, level: ToastLevel = "info", ms = TOAST_MS[level]): number {
  const same = toasts().find((t) => !t.leaving && t.message === message && t.level === level);
  if (same) {
    setToasts((ts) => ts.map((t) => (t.id === same.id ? { ...t, count: t.count + 1, ms } : t)));
    armToast(same.id, ms);
    return same.id;
  }
  const id = ++toastSeq;
  setToasts((ts) => [...ts, { id, level, message, count: 1, leaving: false, ms }]);
  armToast(id, ms);
  // Too many: the oldest leave (gracefully) first.
  const live = toasts().filter((t) => !t.leaving);
  for (const t of live.slice(0, Math.max(0, live.length - TOAST_MAX))) dismissToast(t.id);
  return id;
}

/** Fades the toast out, then removes it. */
export function dismissToast(id: number): void {
  clearTimeout(toastTimers.get(id));
  toastTimers.delete(id);
  if (!toasts().some((t) => t.id === id && !t.leaving)) return;
  setToasts((ts) => ts.map((t) => (t.id === id ? { ...t, leaving: true } : t)));
  setTimeout(() => setToasts((ts) => ts.filter((t) => t.id !== id)), TOAST_EXIT_MS);
}

export function dismissAllToasts(): void {
  for (const t of toasts()) dismissToast(t.id);
}

/** Visible for tests. */
export const currentToasts = toasts;

export function Toaster() {
  const live = () => toasts().filter((t) => !t.leaving).length;
  return (
    <Portal>
      <div class="toaster" role="region" aria-label="Notifications" aria-live="polite">
        <For each={toasts()}>
          {(t) => (
            <div
              class={`toast toast-${t.level}`}
              classList={{ "is-leaving": t.leaving }}
              role={t.level === "error" ? "alert" : "status"}
              // Hovering holds it so it can be read; leaving restarts the clock.
              onMouseEnter={() => armToast(t.id, 0)}
              onMouseLeave={() => !t.leaving && armToast(t.id, t.ms)}
            >
              <span class="toast-dot" aria-hidden="true" />
              <span class="toast-message">
                {t.message}
                <Show when={t.count > 1}>
                  <span class="toast-count"> ×{t.count}</span>
                </Show>
              </span>
              <button class="toast-close" aria-label="Dismiss" onClick={() => dismissToast(t.id)}>
                <Icon name="close" size={12} />
              </button>
            </div>
          )}
        </For>
        <Show when={live() > 1}>
          <button type="button" class="link-button small toast-clear" onClick={dismissAllToasts}>
            Clear all
          </button>
        </Show>
      </div>
    </Portal>
  );
}

/** Global key handler for shortcuts like Mod+K; cleaned up with the owner. */
export function useShortcut(keys: { key: string; mod?: boolean; shift?: boolean; alt?: boolean }, fn: (e: KeyboardEvent) => void) {
  const handler = (e: KeyboardEvent) => {
    const mod = e.metaKey || e.ctrlKey;
    // With Alt held, macOS reports the composed character in `key`, so letters match on `code`.
    const k = keys.key.toLowerCase();
    const keyMatches = e.key.toLowerCase() === k || (/^[a-z]$/.test(k) && e.code === `Key${k.toUpperCase()}`);
    if (keyMatches && mod === !!keys.mod && e.shiftKey === !!keys.shift && (keys.alt === undefined || e.altKey === keys.alt)) {
      e.preventDefault();
      fn(e);
    }
  };
  window.addEventListener("keydown", handler);
  onCleanup(() => window.removeEventListener("keydown", handler));
}

export interface SelectOption<T extends string> {
  value: T;
  label: string;
  disabled?: boolean;
}

/** A labelled native select: keyboard, screen readers and Playwright all know how to drive it. */
export function Select<T extends string>(props: {
  label: string;
  value: T | "";
  options: readonly SelectOption<T>[];
  onChange: (value: T) => void;
  disabled?: boolean;
  title?: string;
  class?: string;
  /** Hide the label visually but keep it for assistive tech. */
  compact?: boolean;
}) {
  const id = createUniqueId();
  return (
    <span class={`select ${props.compact ? "select-compact" : ""} ${props.class ?? ""}`} title={props.title}>
      <label for={id} classList={{ "sr-only": !!props.compact, "field-label": !props.compact }}>
        {props.label}
      </label>
      <select
        id={id}
        class="input select-input"
        value={props.value}
        disabled={props.disabled}
        onChange={(e) => props.onChange(e.currentTarget.value as T)}
      >
        <For each={props.options}>
          {(o) => (
            <option value={o.value} disabled={o.disabled} selected={o.value === props.value}>
              {o.label}
            </option>
          )}
        </For>
      </select>
    </span>
  );
}

export interface MenuItem {
  label: string;
  onSelect: () => void;
  danger?: boolean;
  disabled?: boolean;
}

/** A small popup menu anchored to a trigger button; closes on outside click and Escape. */
export function Menu(props: { label: string; items: () => MenuItem[]; trigger?: JSX.Element; class?: string }) {
  const [open, setOpen] = createSignal(false);
  let root!: HTMLSpanElement;
  const onDoc = (e: MouseEvent) => {
    if (!root.contains(e.target as Node)) setOpen(false);
  };
  createEffect(() => {
    if (open()) document.addEventListener("mousedown", onDoc);
    else document.removeEventListener("mousedown", onDoc);
  });
  onCleanup(() => document.removeEventListener("mousedown", onDoc));
  return (
    <span ref={root} class={`menu ${props.class ?? ""}`} onKeyDown={(e) => e.key === "Escape" && setOpen(false)}>
      <button
        type="button"
        class="btn btn-ghost btn-sm menu-trigger"
        aria-label={props.label}
        title={props.label}
        aria-haspopup="menu"
        aria-expanded={open()}
        onClick={(e) => {
          e.stopPropagation();
          e.preventDefault();
          setOpen((o) => !o);
        }}
      >
        {props.trigger ?? <Icon name="more" />}
      </button>
      <Show when={open()}>
        <div class="menu-popup" role="menu" aria-label={props.label}>
          {/* Index, not For: callers rebuild item objects on every update, and a remount between
              mousedown and click would swallow the click. */}
          <Index each={props.items()}>
            {(item) => (
              <button
                type="button"
                role="menuitem"
                class="menu-item"
                classList={{ "is-danger": !!item().danger }}
                disabled={item().disabled}
                onClick={(e) => {
                  e.stopPropagation();
                  e.preventDefault();
                  setOpen(false);
                  item().onSelect();
                }}
              >
                {item().label}
              </button>
            )}
          </Index>
        </div>
      </Show>
    </span>
  );
}

/**
 * Right-click menus. `openContextMenu` shows `items` at the pointer (the same items a row's
 * "…" menu offers); `ContextMenuHost`, mounted once by the shell, draws it. `installContextMenuGuard`
 * hides the webview's own menu (Reload, Inspect, Back…) everywhere except text fields and
 * selected text, where Copy and Paste matter; Shift+right-click still gets it.
 */
const [ctxMenu, setCtxMenu] = createSignal<{ x: number; y: number; items: MenuItem[] } | null>(null);

export function openContextMenu(e: MouseEvent, items: MenuItem[]): void {
  if (e.shiftKey || items.length === 0) return;
  e.preventDefault();
  e.stopPropagation();
  setCtxMenu({ x: e.clientX, y: e.clientY, items });
}

export function closeContextMenu(): void {
  setCtxMenu(null);
}

/** Whether the browser's own menu is useful here: editable fields and selected text. */
export function wantsNativeContextMenu(target: EventTarget | null): boolean {
  const el = target instanceof Element ? target : null;
  if (el?.closest("input, textarea, select, [contenteditable=''], [contenteditable='true'], .xterm")) return true;
  const sel = typeof window !== "undefined" ? window.getSelection() : null;
  return !!sel && !sel.isCollapsed && sel.toString().trim() !== "";
}

export function installContextMenuGuard(): () => void {
  const onMenu = (e: MouseEvent) => {
    if (e.defaultPrevented || e.shiftKey || wantsNativeContextMenu(e.target)) return;
    e.preventDefault();
    closeContextMenu();
  };
  document.addEventListener("contextmenu", onMenu);
  return () => document.removeEventListener("contextmenu", onMenu);
}

export function ContextMenuHost() {
  let popup: HTMLDivElement | undefined;
  const onDown = (e: MouseEvent) => {
    if (popup && !popup.contains(e.target as Node)) closeContextMenu();
  };
  const onKey = (e: KeyboardEvent) => e.key === "Escape" && closeContextMenu();
  createEffect(() => {
    if (ctxMenu()) {
      document.addEventListener("mousedown", onDown, true);
      document.addEventListener("keydown", onKey);
      window.addEventListener("blur", closeContextMenu);
      window.addEventListener("resize", closeContextMenu);
      document.addEventListener("scroll", closeContextMenu, true);
      // Keep it on screen: flip left/up when it would overflow.
      queueMicrotask(() => {
        const m = ctxMenu();
        if (!popup || !m) return;
        const r = popup.getBoundingClientRect();
        const x = m.x + r.width > window.innerWidth - 4 ? Math.max(4, m.x - r.width) : m.x;
        const y = m.y + r.height > window.innerHeight - 4 ? Math.max(4, m.y - r.height) : m.y;
        popup.style.left = `${x}px`;
        popup.style.top = `${y}px`;
        popup.querySelector<HTMLButtonElement>(".menu-item:not(:disabled)")?.focus();
      });
    } else {
      document.removeEventListener("mousedown", onDown, true);
      document.removeEventListener("keydown", onKey);
      window.removeEventListener("blur", closeContextMenu);
      window.removeEventListener("resize", closeContextMenu);
      document.removeEventListener("scroll", closeContextMenu, true);
    }
  });
  onCleanup(() => closeContextMenu());
  return (
    <Show when={ctxMenu()} keyed>
      {(m) => (
        <Portal>
          <div
            ref={popup}
            class="menu-popup context-menu"
            role="menu"
            style={{ left: `${m.x}px`, top: `${m.y}px` }}
            onContextMenu={(e) => e.preventDefault()}
          >
            <For each={m.items}>
              {(item) => (
                <button
                  type="button"
                  role="menuitem"
                  class="menu-item"
                  classList={{ "is-danger": !!item.danger }}
                  disabled={item.disabled}
                  onClick={() => {
                    closeContextMenu();
                    item.onSelect();
                  }}
                >
                  {item.label}
                </button>
              )}
            </For>
          </div>
        </Portal>
      )}
    </Show>
  );
}

/** A horizontal meter, e.g. context window use. */
export function Meter(props: { value: number; label: string; title?: string; warnAt?: number; dangerAt?: number }) {
  const pct = () => Math.max(0, Math.min(100, Math.round(props.value * 100)));
  const level = () => (pct() >= (props.dangerAt ?? 90) ? "danger" : pct() >= (props.warnAt ?? 75) ? "warning" : "ok");
  return (
    <span class={`meter meter-${level()}`} role="meter" aria-label={props.label} aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct()} title={props.title}>
      <span class="meter-bar">
        <span class="meter-fill" style={{ width: `${pct()}%` }} />
      </span>
      <span class="meter-text">{pct()}%</span>
    </span>
  );
}
