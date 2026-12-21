import { createSignal, onCleanup, Show } from "solid-js";
import type { Environment } from "../../state/environment";
import { RpcFailure } from "../../state/environment";
import { Button, Input, toast } from "../../ui";
import { type DirectProgress, directProgress } from "./model";

/**
 * Links need a way to reach the daemon (M5-INTERFACES §15): its direct listener
 * (`network.direct.enabled`, LAN and Tailscale) or a relay (`relay.url`). The daemon answers
 * `conflict` naming both settings when it has neither; offer to turn on direct connections
 * (one click, no third party) or to set a relay right here.
 *
 * Turning direct connections on is not instant: the daemon's supervisor binds within a tick
 * (~2 s), and the default bind (`tailscale`) finds nothing on a machine without Tailscale. So
 * after enabling, this polls `network.status` until a direct route exists (then `onReady`
 * retries what the user was doing) or the daemon reports why not (`last_error`), shown here
 * with a way to use the LAN instead and a link to Settings › Network access.
 */
export function needsRoute(e: unknown): boolean {
  return e instanceof RpcFailure && e.error.code === "conflict" && /network\.direct|relay\.url/.test(e.error.message);
}

/** How long to wait for the listener to come up after turning it on. */
export const READY_TIMEOUT_MS = 8000;
const POLL_MS = 400;

export function RouteSetup(props: { env: Environment; onReady: () => void; what: string }) {
  const [url, setUrl] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [failed, setFailed] = createSignal<{ error: string; tailscale: boolean } | null>(null);
  let stopped = false;
  onCleanup(() => (stopped = true));
  const set = async (key: string, value: unknown): Promise<boolean> => {
    try {
      await props.env.call({ type: "settings.set", scope: { type: "daemon" }, key, value });
      return true;
    } catch (e) {
      toast(e instanceof Error ? e.message : String(e), "error");
      return false;
    }
  };
  const waitForRoutes = async () => {
    const started = Date.now();
    const until = started + READY_TIMEOUT_MS;
    let last: DirectProgress = { state: "waiting" };
    while (!stopped && Date.now() < until) {
      try {
        const r = await props.env.call({ type: "network.status" }, { quiet: true });
        last = directProgress(r.type === "network" ? r.status : null);
      } catch {
        last = { state: "waiting" };
      }
      if (last.state === "ready") return props.onReady();
      // An error right after a settings change may be the previous tick's: trust it only
      // once the supervisor has had a tick (2 s) with the new settings.
      if (last.state === "failed" && Date.now() - started > 2500) break;
      await new Promise((r) => setTimeout(r, POLL_MS));
    }
    if (stopped) return;
    setFailed(last.state === "failed" ? { error: last.error, tailscale: last.tailscale } : { error: "the daemon did not report a route in time", tailscale: true });
  };
  const enable = async (bind?: string) => {
    setBusy(true);
    setFailed(null);
    try {
      if (bind && !(await set("network.direct.bind", bind))) return;
      if (!(await set("network.direct.enabled", true))) return;
      await waitForRoutes();
    } finally {
      setBusy(false);
    }
  };
  const saveRelay = async () => {
    if (await set("relay.url", url().trim())) props.onReady();
  };
  return (
    <div class="form relay-url" data-testid="relay-url">
      <p class="small">
        {props.what} need a way to reach this daemon. Turn on direct connections (same network or Tailscale), or set a relay's address (Settings › Daemon).
      </p>
      <Button size="sm" variant="primary" disabled={busy()} onClick={() => void enable()} data-testid="direct-enable">
        {busy() ? "Turning on…" : "Turn on direct connections"}
      </Button>
      <Show when={failed()}>
        {(f) => (
          <div class="small" role="alert" data-testid="direct-enable-error">
            <p>
              Direct connections are on, but no route is available yet: {f().error}.{" "}
              <a href="/settings/network">Open Settings › Network access</a>
            </p>
            <Show when={!f().tailscale}>
              <Button size="sm" variant="secondary" disabled={busy()} onClick={() => void enable("lan")} data-testid="direct-use-lan">
                Use this network (LAN) instead
              </Button>
            </Show>
          </div>
        )}
      </Show>
      <Input label="Relay URL" placeholder="wss://relay.example.com" value={url()} onInput={(e) => setUrl(e.currentTarget.value)} />
      <Button size="sm" variant="secondary" disabled={!/^wss?:\/\//.test(url().trim())} onClick={() => void saveRelay()}>
        Save relay URL
      </Button>
    </div>
  );
}
