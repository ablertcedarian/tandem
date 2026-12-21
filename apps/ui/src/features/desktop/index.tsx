import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { useEnvironments } from "../../shell/context";
import { registerPanel } from "../../shell/extensions";
import { isTauri, openExternal, powerKeepAwake, setBadge, tauriApi } from "../../protocol/tauri";
import { Button, toast } from "../../ui";
import { setBadgeSink, setNotifier, webNotifier } from "../notifications";
import { badgeUpdater, externalLinkUrl, nativeNotifier, trackKeepAwake, Updater, type UpdaterState } from "./model";

/**
 * What only the desktop app does (nothing renders in a browser):
 * - native notifications through `tauri-plugin-notification` and the dock badge (R6 §3.21);
 * - the updater: check at launch and every 6 h, offer, install, relaunch (SPEC §11.5);
 * - the Mac's power assertion while its local daemon runs turns and `power.keep_awake` is on
 *   (SPEC §11.2).
 */

function UpdateBanner(props: { state: UpdaterState; onInstall: () => void; onLater: () => void }) {
  return (
    <Show when={props.state.phase !== "idle"}>
      <div class="update-banner" role="status" data-testid="update-banner">
        <Show when={props.state.phase === "available" && props.state}>
          {(s) => (
            <>
              <span>
                tandem {s().update.version} is available (you have {s().update.currentVersion}).
              </span>
              <Button size="sm" variant="primary" onClick={props.onInstall}>
                Install and restart
              </Button>
              <Button size="sm" variant="ghost" onClick={props.onLater}>
                Later
              </Button>
            </>
          )}
        </Show>
        <Show when={props.state.phase === "installing" && props.state}>
          {(s) => (
            <span>
              Installing tandem {s().version}
              {s().total ? ` (${Math.round((100 * s().done) / s().total!)}%)` : "…"}
            </span>
          )}
        </Show>
        <Show when={props.state.phase === "error" && props.state}>
          {(s) => (
            <>
              <span>Update failed: {s().message}</span>
              <Button size="sm" variant="ghost" onClick={props.onLater}>
                Dismiss
              </Button>
            </>
          )}
        </Show>
      </div>
    </Show>
  );
}

function DesktopShell() {
  const envs = useEnvironments();
  const [update, setUpdate] = createSignal<UpdaterState>({ phase: "idle" });
  let updater: Updater | null = null;

  onMount(() => {
    void tauriApi().then((tauri) => {
      void import("@tauri-apps/plugin-notification").then((plugin) => setNotifier(nativeNotifier(plugin, webNotifier)));
      setBadgeSink(badgeUpdater((n) => setBadge(tauri, n)));
    });
    updater = new Updater(
      {
        check: () => import("@tauri-apps/plugin-updater").then((m) => m.check()),
        relaunch: () => import("@tauri-apps/plugin-process").then((m) => m.relaunch()),
      },
      setUpdate,
    );
    updater.start();
  });
  onCleanup(() => updater?.stop());

  // Links out of the app (sign-in pages, docs, links in agent replies) open in the system
  // browser: the webview opens no window for target=_blank and must not navigate away itself.
  // On window, so it runs after Solid's delegated (document) handlers: links that open the page
  // themselves (MCP and account sign-in) prevent the default and are not opened twice.
  const onLinkClick = (e: MouseEvent) => {
    const url = externalLinkUrl(e, location.origin);
    if (!url) return;
    e.preventDefault();
    void tauriApi()
      .then((tauri) => openExternal(tauri, url))
      .catch((err: unknown) => toast(`Could not open ${url}: ${String(err)}`, "warning"));
  };
  window.addEventListener("click", onLinkClick);
  onCleanup(() => window.removeEventListener("click", onLinkClick));

  // Power assertion for the Mac's own daemon (SPEC §11.2).
  trackKeepAwake(
    () => envs.list().filter((e) => e.local),
    (want) =>
      void tauriApi()
        .then((tauri) => powerKeepAwake(tauri, want))
        .catch((e: unknown) => toast(`Could not keep this Mac awake: ${String(e)}`, "warning")),
  );

  return (
    <UpdateBanner
      state={update()}
      onInstall={() => void updater?.install()}
      onLater={() => updater?.dismiss()}
    />
  );
}

export function register(): void {
  if (!isTauri()) return;
  registerPanel({ id: "desktop", slot: "sidebar", title: "Desktop", order: 0, component: DesktopShell });
}

