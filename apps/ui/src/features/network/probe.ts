import { isTauri, tauriApi } from "../../protocol/tauri";
import { pageCanOpen, type Reach } from "./model";

/**
 * Is a route reachable from this device? Native shells ask Rust (`route_probe`: a TCP connect,
 * 2 s). Browsers open the route's WebSocket (`/v1/connect?d=<daemon>`, subprotocol
 * `tandem-relay.v1`) and close it as soon as it opens, before sending anything: the daemon's
 * pre-auth limits count it like any other knock, and nothing secret is involved.
 */
export async function probeRoute(url: string, daemonId: string | undefined, timeoutMs = 2500): Promise<Reach> {
  if (isTauri()) {
    try {
      const api = await tauriApi();
      return (await api.invoke<boolean>("route_probe", { url })) ? "reachable" : "unreachable";
    } catch {
      return "unreachable";
    }
  }
  if (typeof WebSocket === "undefined" || !pageCanOpen(url, location.protocol)) return "untestable";
  return new Promise<Reach>((resolve) => {
    let done = false;
    let ws: WebSocket;
    const finish = (r: Reach) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      try {
        ws.close();
      } catch {
        // already closed
      }
      resolve(r);
    };
    const timer = setTimeout(() => finish("unreachable"), timeoutMs);
    try {
      ws = new WebSocket(`${url.replace(/\/+$/, "")}/v1/connect?d=${encodeURIComponent(daemonId ?? "")}`, "tandem-relay.v1");
    } catch {
      clearTimeout(timer);
      resolve("unreachable");
      return;
    }
    ws.onopen = () => finish("reachable");
    ws.onerror = () => finish("unreachable");
    ws.onclose = () => finish("unreachable");
  });
}
