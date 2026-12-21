import { environments } from "./context";
import { addDesktopEnvironment, type DevEnvConfig, loadDesktopConfigs, loadDevConfigs, newDevConfig, saveDevConfigs } from "../state/environments";
import { isTauri } from "../protocol/tauri";
import { recordProgress } from "../state/sshprogress";
import { connectSavedRelayEnvironments } from "../features/join/relay";

/**
 * Connects the saved dev environments. `?dev=ws://host:port&token=…` adds one (handy for
 * Playwright and for links printed by `tandemd serve --dev-ws`); the token is then removed from the
 * address bar so it does not linger in history.
 */
export function connectSavedEnvironments(): void {
  const envs = environments;
  let configs: DevEnvConfig[] = loadDevConfigs();
  const url = new URL(window.location.href);
  const dev = url.searchParams.get("dev");
  if (dev) {
    const token = url.searchParams.get("token") ?? "";
    const existing = configs.find((c) => c.url === dev);
    if (existing) existing.token = token || existing.token;
    else configs = [...configs, newDevConfig(dev, token)];
    saveDevConfigs(configs);
    url.searchParams.delete("dev");
    url.searchParams.delete("token");
    window.history.replaceState(null, "", url);
  }
  for (const c of configs) envs.addDev(c);
  if (isTauri()) for (const c of loadDesktopConfigs()) addDesktopEnvironment(envs, c, recordProgress);
  // M5: daemons this device joined or paired with (direct or relay).
  connectSavedRelayEnvironments(envs);
}
