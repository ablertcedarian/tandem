import { createSignal, For, Show } from "solid-js";
import { useEnvironments } from "../../shell/context";
import { DevEnvForm } from "../../shell/DevEnvForm";
import { registerSettingsPage } from "../../shell/extensions";
import { setTheme, theme, type ThemePref } from "../../shell/theme";
import { loadDevConfigs, saveDevConfigs } from "../../state/environments";
import { Button, toast } from "../../ui";
import { DaemonSettings, DefaultsSettings, ProjectSettings } from "./daemon";
import { activeRoute } from "../../state/active-route";
import { enrollmentStore, loadRelayConfigs, removeRelayConfig } from "../join/keystore";
import { routeLine } from "../network/model";
import { RoutesEditor } from "../network/editor";

export { groupSettings } from "./model";

function Appearance() {
  const options: { value: ThemePref; label: string }[] = [
    { value: "system", label: "Match system" },
    { value: "light", label: "Light" },
    { value: "dark", label: "Dark" },
  ];
  return (
    <fieldset class="radio-group">
      <legend>Theme</legend>
      <For each={options}>
        {(o) => (
          <label class="radio">
            <input type="radio" name="theme" value={o.value} checked={theme() === o.value} onChange={() => setTheme(o.value)} />
            {o.label}
          </label>
        )}
      </For>
    </fieldset>
  );
}

function Environments() {
  const envs = useEnvironments();
  const [editing, setEditing] = createSignal<string | null>(null);
  const remote = (id: string) => loadRelayConfigs().find((c) => c.id === id);
  const remove = (id: string) => {
    const joined = remote(id);
    envs.remove(id);
    saveDevConfigs(loadDevConfigs().filter((c) => c.id !== id));
    // A joined or paired daemon: forget its saved config and the enrollment's secrets too.
    if (joined) {
      removeRelayConfig(id);
      void enrollmentStore()
        .forget(id)
        .catch((e: unknown) =>
          toast(`Removed ${joined.label}, but could not delete its saved keys: ${e instanceof Error ? e.message : String(e)}`, "warning"),
        );
    }
  };
  return (
    <>
      <ul class="plain-list">
        <For each={envs.list()} fallback={<li class="muted">None yet.</li>}>
          {(env) => (
            <li class="env-row" data-env={env.label}>
              <div class="row">
              <span class={`dot dot-${env.state()}`} />
              <strong>{env.label}</strong>
              <span class="muted">{env.lastError() ?? env.state()}</span>
              <Show when={activeRoute(env.id)}>
                {(r) => (
                  <span class="muted env-route" data-testid="env-route">
                    via {routeLine(r())}
                  </span>
                )}
              </Show>
              <Show when={remote(env.id)}>
                <Button size="sm" variant="ghost" onClick={() => setEditing(editing() === env.id ? null : env.id)} data-testid="env-routes">
                  Routes
                </Button>
              </Show>
              <Button size="sm" variant="ghost" onClick={() => (env.state() === "offline" ? env.connect() : env.disconnect())}>
                {env.state() === "offline" ? "Connect" : "Disconnect"}
              </Button>
              <Button size="sm" variant="danger" onClick={() => remove(env.id)}>
                Remove
              </Button>
              </div>
              <Show when={editing() === env.id && remote(env.id)}>
                {(cfg) => <RoutesEditor env={env} daemonId={cfg().daemon_id} />}
              </Show>
            </li>
          )}
        </For>
      </ul>
      <h2>Add a development daemon</h2>
      <DevEnvForm />
    </>
  );
}

export function register(): void {
  registerSettingsPage({ id: "appearance", title: "Appearance", scope: "device", order: 10, component: Appearance });
  registerSettingsPage({ id: "environments", title: "Environments", scope: "device", order: 20, component: Environments });
  registerSettingsPage({ id: "defaults", title: "New thread defaults", scope: "daemon", order: 5, component: DefaultsSettings });
  registerSettingsPage({ id: "daemon", title: "Daemon", scope: "daemon", order: 10, component: DaemonSettings });
  registerSettingsPage({ id: "project", title: "Project", scope: "project", order: 10, component: ProjectSettings });
}
