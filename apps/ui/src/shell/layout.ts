import { type Accessor, createSignal } from "solid-js";
import type { DeviceInfo } from "../gen/proto";

/**
 * Which shell the window renders (`docs/M5-INTERFACES.md` §10): the desktop shell (sidebar,
 * thread column, side panels) or the phone shell (one screen at a time: thread list, then a
 * thread with its panels as sheets). The phone app and the guest web build force `phone` on
 * small screens; otherwise it follows the viewport width, so a narrow desktop window or a phone
 * browser gets the phone shell too.
 *
 * Overrides, strongest first: `window.__TANDEM_LAYOUT__` (set by a native shell before the
 * bundle runs), `?layout=phone|desktop` (kept for the tab in sessionStorage; Playwright and
 * bench/device use it), then `(max-width: 720px)`.
 */
export type Layout = "desktop" | "phone";

export const PHONE_QUERY = "(max-width: 720px)";
const SESSION_KEY = "tandem.layout";

declare global {
  interface Window {
    __TANDEM_LAYOUT__?: Layout;
    /** Set by the phone app's native shell (apps/mobile): the platform it runs on. */
    __TANDEM_PLATFORM__?: "ios" | "android";
  }
}

function forced(): Layout | null {
  if (typeof window === "undefined") return null;
  if (window.__TANDEM_LAYOUT__ === "phone" || window.__TANDEM_LAYOUT__ === "desktop") return window.__TANDEM_LAYOUT__;
  try {
    const q = new URL(window.location.href).searchParams.get("layout");
    if (q === "phone" || q === "desktop") {
      sessionStorage.setItem(SESSION_KEY, q);
      return q;
    }
    const s = sessionStorage.getItem(SESSION_KEY);
    if (s === "phone" || s === "desktop") return s;
  } catch {
    // Blocked storage: fall through to the viewport.
  }
  return null;
}

function create(): Accessor<Layout> {
  const pinned = forced();
  if (pinned) return () => pinned;
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") return () => "desktop";
  const mq = window.matchMedia(PHONE_QUERY);
  const [layout, setLayout] = createSignal<Layout>(mq.matches ? "phone" : "desktop");
  mq.addEventListener?.("change", (e) => setLayout(e.matches ? "phone" : "desktop"));
  return layout;
}

let current: Accessor<Layout> | undefined;

/** The window's layout signal (created on first use). */
export function layout(): Layout {
  return (current ??= create())();
}

export const isPhone = (): boolean => layout() === "phone";

/** The phone app's native shell (Tauri iOS/Android), as opposed to a phone browser. */
export function nativePhone(): "ios" | "android" | null {
  return typeof window !== "undefined" ? (window.__TANDEM_PLATFORM__ ?? null) : null;
}

/** The desktop shell's OS, from the webview (WKWebView, WebView2, WebKitGTK all report it). */
export function desktopPlatform(ua: string = typeof navigator !== "undefined" ? navigator.userAgent : ""): string {
  if (/Mac OS X|Macintosh/.test(ua)) return "macos";
  if (/Windows/.test(ua)) return "windows";
  if (/Linux|X11/.test(ua)) return "linux";
  return "desktop";
}

/** What this client tells a daemon about itself (`Hello.device`, `pairing.claim`, `invite.knock`). */
export function clientDevice(name?: string): DeviceInfo {
  const platform = nativePhone();
  if (platform) return { name: name ?? (platform === "ios" ? "iPhone" : "Android phone"), kind: "phone", platform };
  if (typeof window !== "undefined" && "__TAURI_INTERNALS__" in window) return { name: name ?? "Desktop", kind: "desktop", platform: desktopPlatform() };
  return { name: name ?? "Browser", kind: "web", platform: "web" };
}

/** Test hook: re-reads the overrides (vitest switches layouts between cases). */
export function resetLayoutForTests(): void {
  current = undefined;
}
