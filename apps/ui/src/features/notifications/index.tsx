import { useLocation, useNavigate } from "@solidjs/router";
import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { threadPath, useEnvironments } from "../../shell/context";
import { registerPanel, registerSettingsPage } from "../../shell/extensions";
import { type DevicePrefs, prefs, updatePrefs } from "../../state/device";
import type { Environment } from "../../state/environment";
import { Button } from "../../ui";
import { attentionCount, badgeCount, badgeTitle, markSeen, notificationFor, type TandemNotification, updateUnseen } from "./model";

export { attentionCount, badgeCount, badgeTitle, notificationFor } from "./model";

/**
 * Delivers a notification. The browser build uses the Web Notifications API; a desktop shell
 * replaces it with `setNotifier` (native notifications, dock badge) without touching this feature.
 */
export type Notifier = (n: TandemNotification, open: () => void) => void;

export const webNotifier: Notifier = (n, open) => {
  if (typeof Notification === "undefined" || Notification.permission !== "granted") return;
  const shown = new Notification(n.title, { body: n.body, tag: n.tag });
  shown.onclick = () => {
    window.focus();
    open();
    shown.close();
  };
};

let notifier: Notifier = webNotifier;

export function setNotifier(fn: Notifier): void {
  notifier = fn;
}

/** Where the attention count goes besides the window title (the desktop's dock badge). */
let badgeSink: (count: number) => void = () => {};

export function setBadgeSink(fn: (count: number) => void): void {
  badgeSink = fn;
}

const [unseen, setUnseen] = createSignal<ReadonlySet<string>>(new Set());
/** Turns that finished while their thread was not on screen (`env:thread`). */
export const unseenFinished = unseen;

const MAX_RECENT = 50;
const [recent, setRecent] = createSignal<TandemNotification[]>([]);
/** Notifications this window raised, newest last (shown in settings; read by end-to-end tests). */
export const recentNotifications = recent;

function currentThread(pathname: string): { env: string; thread: string } | null {
  const m = /^\/e\/([^/]+)\/t\/([^/]+)/.exec(pathname);
  return m ? { env: decodeURIComponent(m[1]!), thread: decodeURIComponent(m[2]!) } : null;
}

/** Watches every environment's thread summaries and raises notifications on status changes. */
function NotificationCoordinator() {
  const envs = useEnvironments();
  const location = useLocation();
  const navigate = useNavigate();
  const [focused, setFocused] = createSignal(typeof document === "undefined" || document.hasFocus());
  const onFocus = () => setFocused(true);
  const onBlur = () => setFocused(false);
  window.addEventListener("focus", onFocus);
  window.addEventListener("blur", onBlur);
  onCleanup(() => {
    window.removeEventListener("focus", onFocus);
    window.removeEventListener("blur", onBlur);
  });

  const watched = new Map<Environment, () => void>();
  createEffect(() => {
    const list = envs.list();
    for (const [env, stop] of watched) {
      if (!list.includes(env)) {
        stop();
        watched.delete(env);
      }
    }
    for (const env of list) {
      if (watched.has(env)) continue;
      watched.set(
        env,
        env.onSummary((prev, next) => {
          const here = currentThread(location.pathname);
          const focusedThread = focused() && !document.hidden && here?.env === env.id ? here.thread : null;
          setUnseen((u) => updateUnseen(u, prev, next, { envId: env.id, focusedThread }));
          const n = notificationFor(prev, next, {
            envId: env.id,
            envLabel: env.label,
            focusedThread,
            prefs: prefs().notify,
          });
          if (!n) return;
          setRecent((r) => [...r.slice(-(MAX_RECENT - 1)), n]);
          notifier(n, () => navigate(threadPath(n.envId, n.threadId)));
        }),
      );
    }
  });
  onCleanup(() => {
    for (const stop of watched.values()) stop();
  });

  // Looking at a thread clears its "finished" mark.
  createEffect(() => {
    const here = currentThread(location.pathname);
    if (here && focused()) setUnseen((u) => markSeen(u, here.env, here.thread));
  });

  // Window title: how many threads wait on the user. Dock badge (desktop): those plus turns
  // that finished unseen.
  createEffect(() => {
    const waiting = envs.list().reduce((sum, env) => sum + attentionCount(env.threadList()), 0);
    document.title = badgeTitle("tandem", waiting);
    badgeSink(badgeCount(waiting, unseen()));
  });
  return null;
}

function Toggle(props: { label: string; checked: boolean; disabled?: boolean; onChange: (v: boolean) => void }) {
  return (
    <label class="checkbox">
      <input type="checkbox" checked={props.checked} disabled={props.disabled} onChange={(e) => props.onChange(e.currentTarget.checked)} />
      {props.label}
    </label>
  );
}

function NotificationSettings() {
  const [permission, setPermission] = createSignal(typeof Notification === "undefined" ? "unsupported" : Notification.permission);
  const set = (patch: Partial<DevicePrefs["notify"]>) => updatePrefs((p) => ({ ...p, notify: { ...p.notify, ...patch } }));
  return (
    <div class="stack">
      <Toggle label="Desktop notifications" checked={prefs().notify.enabled} onChange={(v) => set({ enabled: v })} />
      <fieldset class="stack indent" disabled={!prefs().notify.enabled}>
        <Toggle label="When a turn finishes" checked={prefs().notify.turnCompleted} onChange={(v) => set({ turnCompleted: v })} />
        <Toggle label="When an agent needs approval or an answer" checked={prefs().notify.needsInput} onChange={(v) => set({ needsInput: v })} />
        <Toggle label="When a thread fails" checked={prefs().notify.failed} onChange={(v) => set({ failed: v })} />
      </fieldset>
      <p class="muted small">
        Browser permission: <strong data-testid="notify-permission">{permission()}</strong>. Nothing is shown for the thread you are looking at.
      </p>
      <Show when={permission() === "default"}>
        <Button size="sm" onClick={() => void Notification.requestPermission().then(setPermission)}>
          Allow notifications
        </Button>
      </Show>
      <Show when={recent().length > 0}>
        <h2>Recent</h2>
        <ul class="plain-list" aria-label="Recent notifications">
          <For each={[...recent()].reverse().slice(0, 10)}>{(n) => <li data-kind={n.kind}>{n.title}</li>}</For>
        </ul>
      </Show>
    </div>
  );
}

export function register(): void {
  registerPanel({ id: "notifications", slot: "sidebar", title: "Notifications", order: 1, component: NotificationCoordinator });
  registerSettingsPage({ id: "notifications", title: "Notifications", scope: "device", order: 25, component: NotificationSettings });
  (globalThis as { __tandemNotifications?: () => TandemNotification[] }).__tandemNotifications = recent;
}
