import { createResource, createSignal, For, Show } from "solid-js";
import type { RouteHint } from "../../gen/proto";
import { activeRoute } from "../../state/active-route";
import type { Environment } from "../../state/environment";
import { Button, Icon, Input, toast } from "../../ui";
import { enrollmentStore, type EnrollmentStore, type RouteInfo } from "../join/keystore";
import { addRoute, moveRoute, type Reach, removeRoute, routeHost, routeReach, routeUrlProblem, VIA_LABEL } from "./model";
import { probeRoute } from "./probe";

/**
 * The routes of one remote environment, as this device uses them (M5 §15.7; like T3 Code's
 * "Add route"): the daemon's routes plus any the user added, in priority order, with the one
 * in use marked. Move a route up or down, add one (a port forward, another name for the
 * machine), remove one you added, test one. Saving reconnects the environment so the new order
 * applies at once; the preferences stay on this device and are never sent to the daemon.
 */
export function RoutesEditor(props: { env: Environment; daemonId?: string; store?: EnrollmentStore }) {
  const store = () => props.store ?? enrollmentStore();
  const [info, { mutate }] = createResource(() => props.env.id, (id) => store().routeInfo(id).catch(() => null));
  const [url, setUrl] = createSignal("");
  const [reach, setReach] = createSignal<Record<string, Reach | "testing">>({});
  const save = async (next: RouteInfo["prefs"]) => {
    try {
      const r = await store().setRoutePrefs(props.env.id, next);
      if (r) mutate(r);
      // Reconnect so the new order applies now (resume + op_id: nothing is lost or repeated).
      props.env.disconnect();
      props.env.connect();
    } catch (e) {
      toast(e instanceof Error ? e.message : String(e), "error");
    }
  };
  const test = async (u: string) => {
    setReach((m) => ({ ...m, [u]: "testing" }));
    const r = await probeRoute(u, props.daemonId ?? props.env.welcome()?.daemon_id);
    setReach((m) => ({ ...m, [u]: r }));
  };
  const added = (r: RouteHint) => (info()?.prefs.extra ?? []).some((x) => x.url === r.url);
  const problem = () => (url().trim() ? routeUrlProblem(url()) : null);
  return (
    <div class="route-editor" data-testid="route-editor">
      <Show when={info()} fallback={<p class="muted small">No stored routes for this environment.</p>}>
        {(i) => (
          <>
            <ol class="plain-list route-list">
              <For each={i().effective}>
                {(r, idx) => (
                  <li class="route-row small" data-route={r.url} data-active={activeRoute(props.env.id)?.url === r.url ? "yes" : undefined}>
                    <span class="muted">{idx() + 1}.</span>
                    <span class={`badge route-via route-${r.kind}`}>{VIA_LABEL[r.via]}</span>
                    <code>{routeHost(r.url)}</code>
                    <span class="muted">· {routeReach(r)}</span>
                    <Show when={activeRoute(props.env.id)?.url === r.url}>
                      <strong class="route-active">· in use</strong>
                    </Show>
                    <Button size="sm" variant="ghost" aria-label={`Move ${routeHost(r.url)} up`} disabled={idx() === 0} onClick={() => void save({ ...i().prefs, order: moveRoute(i().effective, r.url, -1) })}>
                      <Icon name="arrow-up" size={13} />
                    </Button>
                    <Button
                      size="sm"
                      variant="ghost"
                      aria-label={`Move ${routeHost(r.url)} down`}
                      disabled={idx() === i().effective.length - 1}
                      onClick={() => void save({ ...i().prefs, order: moveRoute(i().effective, r.url, 1) })}
                    >
                      <Icon name="arrow-down" size={13} />
                    </Button>
                    <Button size="sm" variant="ghost" disabled={reach()[r.url] === "testing"} onClick={() => void test(r.url)}>
                      Test
                    </Button>
                    <Show when={reach()[r.url] && reach()[r.url] !== "testing"}>
                      <span class={`route-reach reach-${reach()[r.url]}`}>{reach()[r.url] === "reachable" ? "reachable" : reach()[r.url] === "untestable" ? "cannot test here" : "unreachable"}</span>
                    </Show>
                    <Show when={added(r)}>
                      <Button size="sm" variant="danger" onClick={() => void save(removeRoute(i().prefs, r.url))}>
                        Remove
                      </Button>
                    </Show>
                  </li>
                )}
              </For>
            </ol>
            <form
              class="row"
              onSubmit={(e) => {
                e.preventDefault();
                if (problem() || !url().trim()) return;
                void save(addRoute(i().prefs, i().effective, url())).then(() => setUrl(""));
              }}
            >
              <Input label="Add route" placeholder="ws://my-mac.local:47821" value={url()} onInput={(e) => setUrl(e.currentTarget.value)} data-testid="route-add-url" />
              <Button size="sm" type="submit" disabled={!url().trim() || !!problem()} data-testid="route-add">
                Add route
              </Button>
              <Show when={i().prefs.order.length > 0}>
                <Button size="sm" variant="ghost" type="button" onClick={() => void save({ ...i().prefs, order: [] })}>
                  Default order
                </Button>
              </Show>
            </form>
            <Show when={problem()}>
              <p class="field-error small">{problem()}</p>
            </Show>
            <p class="muted small">Routes you add stay on this device. Whatever the route, the connection must reach this daemon's key, or it is refused.</p>
          </>
        )}
      </Show>
    </div>
  );
}
