import { A } from "@solidjs/router";
import { createEffect, createResource, createSignal, For, on, onCleanup, Show } from "solid-js";
import type { NetworkStatus, SettingsDoc } from "../../gen/proto";
import { useEnvironments } from "../../shell/context";
import { registerSettingsPage } from "../../shell/extensions";
import type { Environment } from "../../state/environment";
import { isOwnerPrincipal } from "../../state/roles";
import { Button, Input, Select, toast } from "../../ui";
import { type BindChoice, bindProblem, bindsEverything, detectedOf, formatBind, parseBind, phoneApp, portProblem } from "./model";
import { RouteList } from "./routes";
import "./network.css";

export { RouteList } from "./routes";

/**
 * Settings › Network access (SPEC §10.1a, `docs/M5-INTERFACES.md` §15): let paired devices
 * and invitees reach this daemon directly over Tailscale or the LAN. Off by default. The owner
 * picks the interfaces (Tailscale, LAN, explicit addresses) and the port; the page shows what
 * the daemon detected (MagicDNS name, addresses), what it listens on, the routes links will
 * carry, and whether each route answers from this device. The relay is one more route type,
 * configured under Settings › Daemon (`relay.url`); it is off unless set.
 */

const POLL_MS = 3000;

function str(doc: SettingsDoc | null | undefined, key: string): string | null {
  const v = doc?.effective[key];
  return typeof v === "string" ? v : v == null ? null : String(v);
}

function NetworkAccessFor(props: { env: Environment }) {
  const env = props.env;
  const [tick, setTick] = createSignal(0);
  const timer = setInterval(() => setTick((t) => t + 1), POLL_MS);
  onCleanup(() => clearInterval(timer));
  const [status] = createResource(
    () => (env.state() === "connected" ? tick() + 1 : false),
    async () => {
      const r = await env.call({ type: "network.status" }, { quiet: true });
      return r.type === "network" ? r.status : null;
    },
  );
  const [doc, { mutate }] = createResource(
    () => env.state() === "connected",
    async (ok) => {
      if (!ok) return null;
      const r = await env.call({ type: "settings.get", scope: { type: "daemon" } }, { quiet: true });
      return r.type === "settings" ? r.settings : null;
    },
  );
  // The last answer stays on screen while the next one loads.
  const [last, setLast] = createSignal<NetworkStatus | null>(null);
  createEffect(on(status, (s) => s && setLast(s)));
  const [choice, setChoice] = createSignal<BindChoice | null>(null);
  const [customText, setCustomText] = createSignal<string | null>(null);
  const [port, setPort] = createSignal<string | null>(null);
  const savedBind = () => parseBind(str(doc(), "network.direct.bind"));
  const bind = () => choice() ?? savedBind();
  const custom = () => customText() ?? savedBind().custom.join(", ");
  const draft = (): BindChoice => ({ ...bind(), custom: custom().split(/[\s,]+/).filter(Boolean) });
  const dirty = () => formatBind(draft()) !== formatBind(savedBind());
  const savedPort = () => str(doc(), "network.direct.port") ?? "47821";
  const enabled = () => doc()?.effective["network.direct.enabled"] === true;
  const relay = () => str(doc(), "relay.url");

  const set = async (key: string, value: unknown, what: string) => {
    try {
      const r = await env.call({ type: "settings.set", scope: { type: "daemon" }, key, value });
      if (r.type === "settings") mutate(r.settings);
      setTick((t) => t + 1);
      toast(what, "success", 1500);
      return true;
    } catch (e) {
      toast(e instanceof Error ? e.message : String(e), "error");
      return false;
    }
  };
  const saveBind = async () => {
    const d = draft();
    const problem = bindProblem(d);
    if (problem) return toast(problem, "warning");
    if (await set("network.direct.bind", formatBind(d), "Interfaces saved")) {
      setChoice(null);
      setCustomText(null);
    }
  };
  const savePort = async () => {
    const p = port();
    if (p === null) return;
    const problem = portProblem(p);
    if (problem) return toast(problem, "warning");
    if (await set("network.direct.port", p.trim(), "Port saved")) setPort(null);
  };
  const st = () => last();
  const ts = () => st()?.tailscale ?? null;
  const tsAddrs = () => detectedOf(st()?.detected ?? [], "tailscale");
  const lanAddrs = () => detectedOf(st()?.detected ?? [], "lan");
  const phone = () => phoneApp(enabled(), st());
  const webUrls = () => {
    const p = phone();
    return p.state === "ready" ? p.urls : null;
  };

  return (
    <Show when={env.state() === "connected"} fallback={<p class="muted">{env.label} is {env.state()}.</p>}>
      <Show when={doc()} fallback={<p class="muted">Loading…</p>}>
        <section class="settings-section network-access" data-testid="network-access" data-enabled={enabled() ? "yes" : "no"}>
          <div class="network-phone" data-testid="network-phone" data-state={phone().state}>
            <Show when={phone().state === "off"}>
              <p class="small">
                <strong>Use tandem on your phone:</strong> turn on direct connections and open the web app in the phone's browser
                {savedBind().tailscale ? " over Tailscale" : ""}.
              </p>
              <Button size="sm" variant="primary" onClick={() => void set("network.direct.enabled", true, "Direct connections on")} data-testid="network-turn-on">
                {savedBind().tailscale ? "Turn on over Tailscale" : "Turn on"}
              </Button>
            </Show>
            <Show when={phone().state === "starting"}>
              <p class="muted small">Starting the listener…</p>
            </Show>
            <Show when={phone().state === "no_app"}>
              <p class="muted small" data-testid="network-web-missing">
                No phone web app on this machine yet: the tandem desktop app installs it when it connects here over ssh.
              </p>
            </Show>
            <Show when={webUrls()}>
              {(urls) => (
                <div class="small" data-testid="network-web">
                  <p>
                    <strong>On your phone</strong> (on the same tailnet or network), open:
                  </p>
                  <ul class="network-web-urls">
                    <For each={urls()}>
                      {(u) => (
                        <li>
                          <code class="mono">{u}</code>
                        </li>
                      )}
                    </For>
                  </ul>
                  <p class="muted">
                    Then pair it: <A href="/settings/devices">Settings › Devices</A> › Pair a device, and scan the code with the phone's camera.
                  </p>
                </div>
              )}
            </Show>
          </div>
          <label class="checkbox network-toggle">
            <input
              type="checkbox"
              checked={enabled()}
              data-testid="direct-toggle"
              onChange={(e) => void set("network.direct.enabled", e.currentTarget.checked, e.currentTarget.checked ? "Direct connections on" : "Direct connections off")}
            />
            <span>
              <strong>Let my devices connect directly</strong>
              <span class="muted small"> over Tailscale or this network, end-to-end encrypted, no relay in between</span>
            </span>
          </label>
          <p class="muted small">
            Only paired devices and people you invite can get in: every connection proves it holds a pairing, invite or device key before the daemon says anything. Off, nothing
            listens.
          </p>

          <fieldset class="network-ifaces" data-testid="network-ifaces">
            <legend>Listen on</legend>
            <label class="checkbox">
              <input type="checkbox" checked={bind().tailscale} onChange={(e) => setChoice({ ...draft(), tailscale: e.currentTarget.checked })} data-testid="bind-tailscale" />
              <span>
                <strong>Tailscale</strong>{" "}
                <span class="muted small">
                  <Show when={ts()} fallback="not running on this machine">
                    {[ts()!.dns_name, ...tsAddrs().map((d) => d.ip)].filter(Boolean).join(" · ")}
                  </Show>
                </span>
              </span>
            </label>
            <label class="checkbox">
              <input type="checkbox" checked={bind().lan} onChange={(e) => setChoice({ ...draft(), lan: e.currentTarget.checked })} data-testid="bind-lan" />
              <span>
                <strong>This network (LAN)</strong>{" "}
                <span class="muted small">
                  <Show when={lanAddrs().length > 0} fallback="no private address found">
                    {lanAddrs()
                      .map((d) => (d.iface ? `${d.ip} (${d.iface})` : d.ip))
                      .join(" · ")}
                  </Show>
                </span>
              </span>
            </label>
            <Input
              label="Other addresses (comma separated)"
              placeholder="192.168.1.20, fd12::5"
              value={custom()}
              onInput={(e) => setCustomText(e.currentTarget.value)}
              data-testid="bind-custom"
            />
            <Show when={bindsEverything(draft())}>
              <p class="warning small">0.0.0.0 or :: listens on every interface, including public ones.</p>
            </Show>
            <Show when={bindProblem(draft())}>
              <p class="field-error">{bindProblem(draft())}</p>
            </Show>
            <Button size="sm" variant="primary" disabled={!dirty() || !!bindProblem(draft())} onClick={() => void saveBind()} data-testid="bind-save">
              Save interfaces
            </Button>
          </fieldset>

          <div class="row">
            <Input label="Port" inputmode="numeric" value={port() ?? savedPort()} onInput={(e) => setPort(e.currentTarget.value)} data-testid="direct-port" />
            <Button size="sm" variant="secondary" disabled={port() === null || port() === savedPort()} onClick={() => void savePort()}>
              Save port
            </Button>
          </div>

          <div class="network-status" data-testid="network-status">
            <p class="small">
              <Show when={enabled()} fallback="Not listening.">
                <Show when={(st()?.listening ?? []).length > 0} fallback="Not listening yet.">
                  Listening on <code>{st()!.listening.join(", ")}</code>
                  {st()!.tls ? " with TLS" : ""} · {st()!.clients} connected
                </Show>
              </Show>
            </p>
            <Show when={st()?.last_error}>
              <p class="warning small" data-testid="network-error">
                {st()!.last_error}
              </p>
            </Show>
          </div>

          <h3>Routes in new pairing codes and invites</h3>
          <RouteList routes={st()?.routes ?? []} daemonId={env.welcome()?.daemon_id} testable testid="network-routes" empty="None: turn on direct connections or set a relay." />
          <p class="muted small">
            Relay: <Show when={relay()} fallback="off (direct routes only; set relay.url under Settings › Daemon to add it)">{relay()}</Show>
          </p>
        </section>
      </Show>
    </Show>
  );
}

function NetworkAccessPage() {
  const envs = useEnvironments();
  const owned = () => envs.list().filter((e) => isOwnerPrincipal(e.welcome()?.principal));
  const [envId, setEnvId] = createSignal("");
  const env = () => owned().find((e) => e.id === envId()) ?? owned().find((e) => e.state() === "connected") ?? owned()[0];
  return (
    <Show when={env()} keyed fallback={<p class="muted">Connect to a daemon you own first.</p>}>
      {(e) => (
        <>
          <Show when={owned().length > 1}>
            <Select label="Environment" value={e.id} options={owned().map((o) => ({ value: o.id, label: `${o.label} (${o.state()})` }))} onChange={setEnvId} />
          </Show>
          <NetworkAccessFor env={e} />
        </>
      )}
    </Show>
  );
}

export function register(): void {
  registerSettingsPage({ id: "network", title: "Network access", scope: "daemon", order: 30, component: NetworkAccessPage });
}
