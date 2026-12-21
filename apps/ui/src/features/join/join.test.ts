import { describe, expect, it } from "vitest";
import type { ClientMsg, Enrollment, ServerMsg, Welcome } from "../../gen/proto";
import type { LinkEvents } from "../../protocol/client";
import { enrollmentKey, MemoryKeyStore, type RelayEnvConfig, webEnrollments } from "./keystore";
import { GRANT_REFRESH_MS, refreshGrant } from "./relay";
import { cleanName, encodeJoinLink, guestNameProblem, LinkError, parseJoinLink, webJoinLink } from "./links";
import { JoinFlow } from "./model";

const KEY = "A".repeat(43); // 32 bytes base64url
const D = "01KBGR4F01E40R2081040G2081";
const ID2 = "01KBGR4F02E81840G2081040G2";
const pairing = { v: 1, relay: "wss://relay.example", d: D, dk: KEY, p: ID2, s: KEY, g: "grant.sig", n: "user's devbox" };
const invite = { v: 1, relay: "wss://relay.example", d: D, dk: KEY, i: ID2, s: KEY, g: "grant.sig", n: "Ann", role: "driver" as const, exp: 2_000_000_000 };

describe("join links", () => {
  it("opens pairings and invites from the web app a daemon serves (/join#…)", () => {
    const pair = encodeJoinLink(pairing, "tandem://pair");
    const web = webJoinLink("http://100.101.102.103:47822", pair)!;
    expect(web.startsWith("http://100.101.102.103:47822/join#")).toBe(true);
    const p = parseJoinLink(web);
    expect(p.kind).toBe("pairing");
    expect(p.href.startsWith("tandem://pair#")).toBe(true);
    const inv = parseJoinLink(webJoinLink("http://[fd7a::1]:47822/", encodeJoinLink(invite))!, 1_000);
    expect(inv.kind).toBe("invite");
    expect(webJoinLink("tandem://x", pair)).toBeNull();
    expect(() => parseJoinLink("http://evil.example/other#" + pair.split("#")[1])).toThrow(LinkError);
  });
  it("parses pairing and invite links in every accepted form", () => {
    const p = parseJoinLink(encodeJoinLink(pairing, "tandem://pair"));
    expect(p).toMatchObject({ kind: "pairing", p: ID2, d: D, n: "user's devbox" });
    const frag = encodeJoinLink(invite).split("#")[1]!;
    for (const form of [`https://guest.example/j#${frag}`, `tandem://join#${frag}`, `#${frag}`]) {
      expect(parseJoinLink(form, 1)).toMatchObject({ kind: "invite", i: ID2, role: "driver", fragment: frag });
    }
  });

  it("rejects damaged, foreign, expired and insecure links", () => {
    const bad = [
      "https://guest.example/j",
      "https://evil.example/x#abc",
      "tandem://pair#!!!",
      encodeJoinLink({ ...pairing, v: 2 }, "tandem://pair"),
      encodeJoinLink({ ...pairing, relay: "ws://relay.example" }, "tandem://pair"),
      encodeJoinLink({ ...pairing, relay: "wss://u:p@relay.example" }, "tandem://pair"),
      encodeJoinLink({ ...pairing, dk: "short" }, "tandem://pair"),
      encodeJoinLink({ ...pairing, d: "lowercase-id" }, "tandem://pair"),
      encodeJoinLink({ ...invite, exp: 10 }),
    ];
    for (const l of bad) expect(() => parseJoinLink(l, 1_000), l).toThrow(LinkError);
  });

  it("reads direct routes, with or without a relay, in priority order", () => {
    const lan = { kind: "direct", via: "lan", url: "ws://192.168.1.5:47821" };
    const ts = { kind: "direct", via: "tailscale", url: "ws://100.101.102.103:47821" };
    const bad = [
      { kind: "direct", via: "lan", url: "http://192.168.1.5" },
      { kind: "direct", via: "lan", url: "ws://u:p@192.168.1.5" },
      { kind: "direct", via: "lan", url: "ws://192.168.1.5/x?y" },
      { kind: "warp", via: "lan", url: "ws://192.168.1.6" },
      "ws://192.168.1.7",
    ];
    const direct = parseJoinLink(encodeJoinLink({ ...pairing, relay: "", r: [ts, ...bad, lan, lan] } as never, "tandem://pair"));
    expect(direct.relay).toBe("");
    expect(direct.routes).toEqual([lan, ts]);
    const both = parseJoinLink(encodeJoinLink({ ...invite, r: [ts] } as never));
    expect(both.routes.map((r) => r.via)).toEqual(["tailscale", "relay"]);
    // Neither a relay nor a usable direct route: nothing to connect to.
    expect(() => parseJoinLink(encodeJoinLink({ ...pairing, relay: "", r: bad } as never, "tandem://pair"))).toThrow(/no way to reach/);
  });

  it("cleans display names and checks guest names", () => {
    expect(cleanName("Bob‮\u0007 evil")).toBe("Bob evil");
    expect(guestNameProblem("ok name")).toBeNull();
    expect(guestNameProblem("")).not.toBeNull();
    expect(guestNameProblem("a‮b")).not.toBeNull();
  });
});

const welcome: ServerMsg = {
  type: "welcome",
  proto: 1,
  daemon_version: "0.1.0",
  daemon_id: D,
  caps: [],
  principal: { id: "PEND", kind: "pending", name: "pending" },
  roles: [],
} satisfies { type: "welcome" } & Welcome;

const enrollment: Enrollment = {
  device_id: ID2,
  principal: { id: "DEV", kind: "owner_device", name: "iPhone" },
  roles: [{ role: "owner" }],
  device_secret: KEY,
  grant: "g2",
  grant_expires_ms: 9e12,
};

function harness(link: string) {
  const sent: ClientMsg[] = [];
  let ev: LinkEvents | null = null;
  let closed = false;
  const stored: [string, Enrollment][] = [];
  const saved: RelayEnvConfig[] = [];
  const added: RelayEnvConfig[] = [];
  const flow = new JoinFlow(parseJoinLink(link, 1), {
    connection: () => ({
      connector: (events) => {
        ev = events;
        queueMicrotask(() => events.status("open"));
        return { send: (m) => sent.push(m), close: () => (closed = true) };
      },
      sas: async () => "7KQ2MX",
    }),
    enrollments: {
      store: async (id, e) => void stored.push([id, e]),
      has: async () => true,
      forget: async () => {},
      grantExpires: async () => null,
      setGrant: async () => {},
      setRoutes: async () => {},
      routeInfo: async () => null,
      setRoutePrefs: async () => null,
    },
    saveConfig: (c) => saved.push(c),
    addEnrolled: (c) => added.push(c),
    device: { name: "iPhone", kind: "phone", platform: "ios" },
    newId: () => "ENV1",
  });
  const tick = () => new Promise((r) => setTimeout(r, 0));
  const reply = (m: ServerMsg) => (ev as unknown as LinkEvents).messages([m], 0);
  const lastCall = () => sent.filter((m): m is Extract<ClientMsg, { type: "call" }> => m.type === "call").at(-1)!;
  return { flow, sent, stored, saved, added, tick, reply, lastCall, closed: () => closed };
}

describe("join flow", () => {
  it("pairing: claim, show the SAS, store the enrollment, reconnect enrolled", async () => {
    const h = harness(encodeJoinLink(pairing, "tandem://pair"));
    h.flow.start();
    await h.tick();
    h.reply(welcome);
    const claim = h.lastCall();
    expect(claim.rpc).toMatchObject({ type: "pairing.claim", pairing_id: ID2, device: { kind: "phone" } });
    h.reply({ type: "ok", id: claim.id, result: { type: "enroll", state: "awaiting_confirmation" } });
    await h.tick();
    await h.tick();
    expect(h.flow.phase()).toEqual({ kind: "awaiting_confirmation", sas: "7KQ2MX" });
    h.reply({ type: "enrolled", ...enrollment });
    await h.tick();
    expect(h.stored).toEqual([["ENV1", { type: "enrolled", ...enrollment }]]);
    expect(h.added).toMatchObject([{ id: "ENV1", daemon_id: D, dk: KEY, via: "pairing" }]);
    expect(h.flow.phase()).toEqual({ kind: "joined", envId: "ENV1" });
    expect(h.closed()).toBe(true);
  });

  it("invite with knock: waits for the owner, then refusal ends it", async () => {
    const h = harness(encodeJoinLink(invite));
    h.flow.start();
    await h.tick();
    h.reply(welcome);
    const knock = h.lastCall();
    expect(knock.rpc).toMatchObject({ type: "invite.knock", invite_id: ID2, name: "iPhone" });
    h.reply({ type: "ok", id: knock.id, result: { type: "enroll", state: "awaiting_owner" } });
    await h.tick();
    expect(h.flow.phase().kind).toBe("awaiting_owner");
    h.flow.cancel();
    expect(h.flow.phase().kind).toBe("failed");
    expect(h.added).toEqual([]);
  });

  it("a spent link reports expired", async () => {
    const h = harness(encodeJoinLink(invite));
    h.flow.start();
    await h.tick();
    h.reply(welcome);
    h.reply({ type: "err", id: h.lastCall().id, error: { code: "not_found", message: "no such invite" } });
    await h.tick();
    expect(h.flow.phase().kind).toBe("expired");
  });
});

describe("web enrollment store", () => {
  it("keys the record by daemon id for RelaySession.fromEnrollment and never keeps the link secret", async () => {
    const keys = new MemoryKeyStore();
    const store = webEnrollments(keys);
    const link = parseJoinLink(encodeJoinLink(invite));
    await store.store("env1", enrollment, link);
    const relayRoute = { kind: "relay", via: "relay", url: invite.relay };
    expect(await keys.get(enrollmentKey(D))).toEqual({ relay: invite.relay, routes: [relayRoute], daemon_id: D, dk: KEY, enrollment });
    // Each Welcome's routes replace the stored ones; an empty list keeps them.
    const lan = { kind: "direct" as const, via: "lan" as const, url: "ws://192.168.1.5:47821" };
    await store.setRoutes("env1", []);
    expect(((await keys.get(enrollmentKey(D))) as { routes: unknown }).routes).toEqual([relayRoute]);
    await store.setRoutes("env1", [lan]);
    expect(((await keys.get(enrollmentKey(D))) as { routes: unknown }).routes).toEqual([lan]);
    expect(await keys.get(`link:env1`)).toBeUndefined();
    expect(await store.has("env1")).toBe(true);
    await store.forget("env1");
    expect(await store.has("env1")).toBe(false);
    expect(await keys.get(enrollmentKey(D))).toBeUndefined();
  });
});

describe("route grant refresh", () => {
  it("asks relay.grant when the stored grant is near expiry, keeps the fresher one, and leaves fresh grants alone", async () => {
    const keys = new MemoryKeyStore();
    const store = webEnrollments(keys);
    const now = 1_000_000_000_000;
    const link = parseJoinLink(encodeJoinLink(invite));
    await store.store("env1", { ...enrollment, grant: "old", grant_expires_ms: now + GRANT_REFRESH_MS + 1 }, link);
    const calls: string[] = [];
    const env = {
      call: async (rpc: { type: string }) => {
        calls.push(rpc.type);
        return { type: "relay_grant" as const, grant: "fresh", expires_ms: now + 90 * 86_400_000 };
      },
    };
    // Fresh enough: no call.
    expect(await refreshGrant(env as never, "env1", store, now)).toBe(false);
    expect(calls).toEqual([]);
    // Within the window: one call, the new grant stored where RelaySession.fromEnrollment reads it.
    expect(await refreshGrant(env as never, "env1", store, now + 2)).toBe(true);
    expect(calls).toEqual(["relay.grant"]);
    expect(await store.grantExpires("env1")).toBe(now + 90 * 86_400_000);
    const rec = (await keys.get(enrollmentKey(D))) as { enrollment: Enrollment };
    expect(rec.enrollment.grant).toBe("fresh");
    // An older grant never replaces a newer one.
    await store.setGrant("env1", "stale", now);
    expect(((await keys.get(enrollmentKey(D))) as { enrollment: Enrollment }).enrollment.grant).toBe("fresh");
    // No enrollment: nothing to refresh.
    expect(await refreshGrant(env as never, "nope", store, now)).toBe(false);
  });
});

describe("served web app routes", () => {
  it("puts the page's own origin first only for the daemon that serves it", async () => {
    const { withServed } = await import("./served");
    const { linkWithRoutes } = await import("./links");
    const served = { daemonId: D, route: { kind: "direct" as const, via: "manual" as const, url: "ws://100.1.2.3:47822" } };
    const ts = { kind: "direct" as const, via: "tailscale" as const, url: "ws://100.1.2.3:47821" };
    expect(withServed([ts], D, served).map((r) => r.url)).toEqual(["ws://100.1.2.3:47822", "ws://100.1.2.3:47821"]);
    expect(withServed([served.route, ts], D, served)).toHaveLength(2);
    expect(withServed([ts], ID2, served)).toEqual([ts]);
    expect(withServed([ts], D, null)).toEqual([ts]);
    const link = parseJoinLink(encodeJoinLink({ ...pairing, r: [ts] }, "tandem://pair"));
    const again = parseJoinLink(linkWithRoutes(link, withServed(link.r ?? [], link.d, served)));
    expect(again.kind).toBe("pairing");
    expect(again.r?.map((r) => r.url)).toContain("ws://100.1.2.3:47822");
    expect(again.s).toBe(link.s);
  });
});
