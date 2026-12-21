import { useNavigate } from "@solidjs/router";
import { createEffect, createSignal, For, on, onCleanup, onMount, Show } from "solid-js";
import { tauriApi } from "../../protocol/tauri";
import { threadPath, useEnvironments } from "../../shell/context";
import { registerPanel, registerSettingsPage } from "../../shell/extensions";
import { nativePhone } from "../../shell/layout";
import type { Environment } from "../../state/environment";
import { Button, toast } from "../../ui";
import { type DeviceToken, type PushTap, RegistrationLedger, routeForTap } from "./model";

export { RegistrationLedger, routeForTap, type DeviceToken, type PushTap } from "./model";

/** The phone app's push plugin (`apps/mobile/plugins/tandem-push`, Swift on iOS). */
const PLUGIN = "tandem-push";

async function requestToken(): Promise<DeviceToken> {
  const api = await tauriApi();
  return api.invoke<DeviceToken>(`plugin:${PLUGIN}|register`);
}

async function takePendingTap(): Promise<PushTap | null> {
  const api = await tauriApi();
  return api.invoke<PushTap | null>(`plugin:${PLUGIN}|take_pending_tap`);
}

async function onTap(cb: (t: PushTap) => void): Promise<() => void> {
  const core = await import("@tauri-apps/api/core");
  const listener = await core.addPluginListener<PushTap>(PLUGIN, "tap", cb);
  return () => void listener.unregister();
}

const [token, setToken] = createSignal<DeviceToken | null>(null);
const [status, setStatus] = createSignal<string>("not requested");
const ledger = new RegistrationLedger();
const triedThisConnection = new Set<string>();

const OFF_KEY = "tandem.push.off";
function offByUser(): boolean {
  try {
    return localStorage.getItem(OFF_KEY) === "1";
  } catch {
    return false;
  }
}
function setOffByUser(off: boolean): void {
  try {
    if (off) localStorage.setItem(OFF_KEY, "1");
    else localStorage.removeItem(OFF_KEY);
  } catch {
    // ignore
  }
}

/** Asks iOS for permission and a device token (user action from settings, or first launch). */
async function enable(): Promise<void> {
  setOffByUser(false);
  try {
    setStatus("asking…");
    const t = await requestToken();
    triedThisConnection.clear();
    setToken(t);
    setStatus("registered with Apple");
  } catch (e) {
    setStatus(`unavailable: ${(e as Error).message}`);
  }
}

/** `push.register` with one daemon, once per token change (the daemon keeps it per device). */
async function registerWith(env: Environment, t: DeviceToken): Promise<void> {
  if (!ledger.needs(env.id, t.token)) return;
  try {
    await env.call({ type: "push.register", platform: "apns", token: t.token, environment: t.environment, app_id: t.app_id }, { quiet: true });
    ledger.record(env.id, t.token);
  } catch {
    // `unimplemented` until the relay track lands, `forbidden` on a daemon that does not take
    // push from this principal: try again on the next connect.
  }
}

/**
 * Invisible coordinator: registers the token with every connected environment and routes taps.
 * Lives in the sidebar slot, which both shells keep mounted.
 */
function PushCoordinator() {
  const envs = useEnvironments();
  const navigate = useNavigate();
  const route = (tap: PushTap) => {
    // Until `push.resolve` exists (docs/M5-INTERFACES.md §10, open item) the opaque id is not
    // looked up: pick among daemons that took this phone's token, all of them if none has yet.
    const t = token();
    const registered = t ? envs.list().filter((e) => ledger.holds(e.id, t.token)) : [];
    const from = registered.length > 0 ? registered : envs.list();
    const candidates = from.flatMap((e) => e.threadList().map((thread) => ({ envId: e.id, thread })));
    const hit = routeForTap(tap, candidates);
    navigate(hit ? threadPath(hit.envId, hit.thread.thread_id) : "/");
  };
  // Ask iOS for notification permission only once there is a daemon to hear from: on a fresh
  // install the prompt would come before the user knows what tandem would notify them about.
  let asked = false;
  createEffect(() => {
    if (asked || offByUser() || envs.list().length === 0) return;
    asked = true;
    void enable();
  });
  onMount(() => {
    void takePendingTap()
      .then((t) => t && route(t))
      .catch(() => {});
    let off: (() => void) | null = null;
    void onTap(route)
      .then((f) => (off = f))
      .catch(() => {});
    onCleanup(() => off?.());
  });
  createEffect(
    on(
      () => [token(), envs.list().map((e) => e.state())] as const,
      ([t]) => {
        // One attempt per connection: a refusal (`unimplemented`, `forbidden`) is retried on
        // the next connect, not on every state change of every environment.
        for (const e of envs.list()) if (e.state() !== "connected") triedThisConnection.delete(e.id);
        if (!t) return;
        for (const e of envs.list()) {
          if (e.state() !== "connected" || triedThisConnection.has(e.id)) continue;
          triedThisConnection.add(e.id);
          void registerWith(e, t);
        }
      },
    ),
  );
  return null;
}

function PushSettings() {
  const envs = useEnvironments();
  return (
    <div class="stack">
      <p class="muted">
        Notifications say only "Approval needed", "Input needed", "Turn finished" or "Turn failed". Apple and the relay never see which thread or what it
        says; tapping one opens the app, which looks the thread up over the encrypted connection.
      </p>
      <p>
        Status: <span data-testid="push-status">{status()}</span>
      </p>
      <Show when={!token()}>
        <div>
          <Button onClick={() => void enable()}>Enable notifications</Button>
        </div>
      </Show>
      <Show when={token()}>
        <ul class="plain-list">
          <For each={envs.list()}>
            {(e) => (
              <li>
                {e.label}: {ledger.needs(e.id, token()!.token) ? "not registered yet" : "registered"}
              </li>
            )}
          </For>
        </ul>
        <div>
          <Button
            variant="ghost"
            onClick={() => {
              for (const e of envs.list()) {
                ledger.forget(e.id);
                void e.call({ type: "push.unregister" }, { quiet: true }).catch(() => {});
              }
              triedThisConnection.clear();
              setToken(null);
              setOffByUser(true);
              setStatus("off on this phone");
              toast("Notifications turned off for every daemon on this phone.", "info");
            }}
          >
            Turn off on this phone
          </Button>
        </div>
      </Show>
    </div>
  );
}

export function register(): void {
  if (!nativePhone()) return;
  registerPanel({ id: "push", slot: "sidebar", title: "Push", order: 2, component: PushCoordinator });
  registerSettingsPage({ id: "push", title: "Notifications (phone)", scope: "device", order: 25, component: PushSettings });
}
