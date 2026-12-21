import { createSignal } from "solid-js";
import type { RouteHint } from "../gen/proto";

/**
 * The route each remote environment is connected over right now (M5-INTERFACES §15): set
 * when its transport opens (the native shells report `Open{route}`, the WASM session its
 * `route()`), cleared when it closes. Settings › Environments and the phone's environment list
 * show it.
 */
const [routes, setRoutes] = createSignal<Record<string, RouteHint | undefined>>({});

export function activeRoute(envId: string): RouteHint | undefined {
  return routes()[envId];
}

export function setActiveRoute(envId: string, route: RouteHint | undefined): void {
  setRoutes((m) => (m[envId]?.url === route?.url ? m : { ...m, [envId]: route }));
}
