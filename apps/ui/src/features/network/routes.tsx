import { createSignal, For, Show } from "solid-js";
import type { RouteHint } from "../../gen/proto";
import { Button } from "../../ui";
import { type Reach, routeHost, routeReach, VIA_LABEL } from "./model";
import { probeRoute } from "./probe";

const REACH_LABEL: Record<Reach, string> = {
  reachable: "reachable from here",
  unreachable: "not reachable from here",
  untestable: "cannot test from a browser",
};

/** A route list (QR, invite, Network access): kind, address, who can use it, optional test. */
export function RouteList(props: { routes: readonly RouteHint[]; daemonId?: string; testable?: boolean; active?: string; testid?: string; empty?: string }) {
  const [reach, setReach] = createSignal<Record<string, Reach | "testing">>({});
  const test = async (url: string) => {
    setReach((m) => ({ ...m, [url]: "testing" }));
    const r = await probeRoute(url, props.daemonId);
    setReach((m) => ({ ...m, [url]: r }));
  };
  return (
    <ul class="plain-list route-list" data-testid={props.testid ?? "route-list"}>
      <For each={props.routes} fallback={<li class="muted small">{props.empty ?? "No routes."}</li>}>
        {(r) => (
          <li class="route-row small" data-route={r.url} data-via={r.via} data-active={props.active === r.url ? "yes" : undefined}>
            <span class={`badge route-via route-${r.kind}`}>{VIA_LABEL[r.via]}</span> <code>{routeHost(r.url)}</code>
            <Show when={r.url.toLowerCase().startsWith("wss://")}>
              <span class="muted"> TLS</span>
            </Show>
            <span class="muted"> · {routeReach(r)}</span>
            <Show when={props.active === r.url}>
              <strong class="route-active"> · in use</strong>
            </Show>
            <Show when={props.testable}>
              {" "}
              <Show
                when={reach()[r.url] && reach()[r.url] !== "testing"}
                fallback={
                  <Button size="sm" variant="ghost" disabled={reach()[r.url] === "testing"} onClick={() => void test(r.url)} data-testid="route-test">
                    {reach()[r.url] === "testing" ? "Testing…" : "Test"}
                  </Button>
                }
              >
                <span class={`route-reach reach-${reach()[r.url]}`} data-testid="route-reach">
                  {REACH_LABEL[reach()[r.url] as Reach]}
                </span>
              </Show>
            </Show>
          </li>
        )}
      </For>
    </ul>
  );
}
