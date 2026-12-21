import { describe, expect, it } from "vitest";
import type { NetworkStatus, RouteHint } from "../../gen/proto";
import { addRoute, applyPrefs, phoneApp, bindProblem, bindsEverything, formatBind, moveRoute, NO_PREFS, pageCanOpen, parseBind, portProblem, removeRoute, remoteUsable, routeUrlProblem } from "./model";

const lan: RouteHint = { kind: "direct", via: "lan", url: "ws://192.168.1.5:47821" };
const ts: RouteHint = { kind: "direct", via: "tailscale", url: "ws://100.101.102.103:47821" };
const dns: RouteHint = { kind: "direct", via: "magic_dns", url: "ws://studio.tail1234.ts.net:47821" };
const lo: RouteHint = { kind: "direct", via: "loopback", url: "ws://127.0.0.1:47821" };

describe("bind choice", () => {
  it("round-trips the setting and defaults to tailscale", () => {
    expect(parseBind(null)).toEqual({ tailscale: true, lan: false, custom: [] });
    const c = parseBind("lan, 10.0.0.2 tailscale 10.0.0.2");
    expect(c).toEqual({ tailscale: true, lan: true, custom: ["10.0.0.2"] });
    expect(formatBind(c)).toBe("tailscale, lan, 10.0.0.2");
  });

  it("rejects nothing chosen and non-addresses; flags all-interface binds", () => {
    expect(bindProblem({ tailscale: false, lan: false, custom: [] })).toMatch(/at least one/);
    expect(bindProblem({ tailscale: false, lan: false, custom: ["example.com"] })).toMatch(/not an IP/);
    expect(bindProblem({ tailscale: false, lan: false, custom: ["fd7a:115c:a1e0::1", "127.0.0.2"] })).toBeNull();
    expect(bindsEverything(parseBind("0.0.0.0"))).toBe(true);
    expect(bindsEverything(parseBind("lan"))).toBe(false);
  });

  it("checks ports", () => {
    expect(portProblem("47821")).toBeNull();
    expect(portProblem("0")).toBeNull();
    expect(portProblem("80")).toMatch(/above 1023/);
    expect(portProblem("70000")).toMatch(/65535/);
    expect(portProblem("x")).toMatch(/number/);
  });
});

describe("route preferences (same rule as RoutePrefs::apply)", () => {
  it("keeps advertised routes by rank when nothing is set", () => {
    expect(applyPrefs([dns, ts, lan], NO_PREFS).map((r) => r.via)).toEqual(["lan", "tailscale", "magic_dns"]);
  });

  it("adds a route first, relabelled manual, and survives a new advertised list", () => {
    const eff = applyPrefs([lan, ts], NO_PREFS);
    const prefs = addRoute(NO_PREFS, eff, "ws://home.example:9000/");
    const after = applyPrefs([lan, ts], prefs);
    expect(after.map((r) => r.url)).toEqual(["ws://home.example:9000", lan.url, ts.url]);
    expect(after[0]!.via).toBe("manual");
    // Welcome replaces the advertised part only: the added route stays, a new address follows by rank.
    const welcome = applyPrefs([ts, dns], prefs);
    expect(welcome.map((r) => r.url)).toEqual(["ws://home.example:9000", ts.url, dns.url]);
    // Adding a route that is already listed changes nothing.
    expect(addRoute(prefs, after, lan.url)).toBe(prefs);
  });

  it("moves routes and removes only added ones", () => {
    const eff = applyPrefs([lan, ts], NO_PREFS);
    const order = moveRoute(eff, ts.url, -1);
    expect(order).toEqual([ts.url, lan.url]);
    expect(moveRoute(eff, lan.url, -1)).toEqual([lan.url, ts.url]);
    const prefs = { extra: [], order };
    expect(applyPrefs([lan, ts], prefs).map((r) => r.url)).toEqual([ts.url, lan.url]);
    const added = addRoute(prefs, applyPrefs([lan, ts], prefs), "ws://10.9.9.9:1");
    const removed = removeRoute(added, "ws://10.9.9.9:1");
    expect(applyPrefs([lan, ts], removed).map((r) => r.url)).toEqual([ts.url, lan.url]);
  });

  it("validates typed URLs", () => {
    expect(routeUrlProblem("ws://host:1")).toBeNull();
    expect(routeUrlProblem("wss://host.example")).toBeNull();
    expect(routeUrlProblem("http://host")).toMatch(/ws:\/\//);
    expect(routeUrlProblem("ws://u:p@host")).toMatch(/user/);
    expect(routeUrlProblem("ws://host/path")).toMatch(/no path/);
  });
});

describe("reachability", () => {
  it("knows what an https page may open and when routes are local only", () => {
    expect(pageCanOpen(lan.url, "http:")).toBe(true);
    expect(pageCanOpen(lan.url, "https:")).toBe(false);
    expect(pageCanOpen("wss://studio.tail1234.ts.net:47821", "https:")).toBe(true);
    expect(pageCanOpen(lo.url, "https:")).toBe(true);
    expect(remoteUsable([lo])).toBe(false);
    expect(remoteUsable([lo, ts])).toBe(true);
  });
});

describe("phone web app guidance", () => {
  const st = (over: Partial<NetworkStatus>): NetworkStatus => ({ enabled: true, listening: [], routes: [], tls: false, clients: 0, detected: [], ...over }) as NetworkStatus;

  it("says turn on, wait, install, or where to open it", () => {
    expect(phoneApp(false, st({ web: ["http://box.ts.net:47822/"] }))).toEqual({ state: "off" });
    expect(phoneApp(true, null)).toEqual({ state: "starting" });
    expect(phoneApp(true, st({}))).toEqual({ state: "starting" });
    expect(phoneApp(true, st({ listening: ["100.1.2.3:47821"] }))).toEqual({ state: "no_app" });
    const web = ["http://box.tail1234.ts.net:47822/", "http://100.1.2.3:47822/"];
    expect(phoneApp(true, st({ listening: ["100.1.2.3:47821"], web }))).toEqual({ state: "ready", urls: web });
    // The MagicDNS name comes first when the app is served on a Tailscale address.
    const ipOnly = ["http://100.1.2.3:47822", "http://192.168.1.5:47822"];
    const tailscale = { dns_name: "box.tail1234.ts.net.", ips: ["100.1.2.3"] };
    expect(phoneApp(true, st({ listening: ["100.1.2.3:47821"], web: ipOnly, tailscale }))).toEqual({
      state: "ready",
      urls: ["http://box.tail1234.ts.net:47822", ...ipOnly],
    });
    expect(phoneApp(true, st({ listening: ["192.168.1.5:47821"], web: ["http://192.168.1.5:47822"], tailscale }))).toEqual({
      state: "ready",
      urls: ["http://192.168.1.5:47822"],
    });
  });
});
