import { describe, expect, it } from "vitest";
import type { ThreadSummary } from "../../gen/proto";
import { RegistrationLedger, routeForTap } from "./model";

const t = (id: string, status: ThreadSummary["status"], updated: number): ThreadSummary => ({
  thread_id: id,
  title: id,
  status,
  selection: { harness: { kind: "claude" }, mode: "auto" },
  head_seq: 1,
  created_ms: 0,
  updated_ms: updated,
});

describe("push taps", () => {
  it("opens the newest thread in the tapped phase across environments", () => {
    const c = [
      { envId: "A", thread: t("a1", "waiting_for_approval", 10) },
      { envId: "B", thread: t("b1", "waiting_for_approval", 20) },
      { envId: "B", thread: t("b2", "running", 30) },
    ];
    expect(routeForTap({ opaque: "x", phase: "waiting_for_approval" }, c)?.thread.thread_id).toBe("b1");
    expect(routeForTap({ opaque: "x", phase: "waiting_for_input" }, c)).toBeNull();
    expect(routeForTap({ opaque: "x", phase: "running" }, c)).toBeNull();
  });

  it("registers a token once per environment and again when it changes", () => {
    const m = new Map<string, string>();
    const l = new RegistrationLedger({ getItem: (k) => m.get(k) ?? null, setItem: (k, v) => void m.set(k, v) });
    expect(l.needs("E", "tok", 0)).toBe(true);
    l.record("E", "tok", 0);
    expect(l.needs("E", "tok", 1000)).toBe(false);
    expect(l.needs("E", "tok2", 1000)).toBe(true);
    expect(l.needs("E", "tok", 8 * 24 * 3600 * 1000)).toBe(true);
  });

  it("knows which daemons hold the token (tap candidates)", () => {
    const m = new Map<string, string>();
    const l = new RegistrationLedger({ getItem: (k) => m.get(k) ?? null, setItem: (k, v) => void m.set(k, v) });
    l.record("E", "tok", 0);
    expect(l.holds("E", "tok")).toBe(true);
    expect(l.holds("E", "other")).toBe(false);
    expect(l.holds("F", "tok")).toBe(false);
  });
});

describe("client device platform", () => {
  it("reports the desktop shell's real OS", async () => {
    const { desktopPlatform } = await import("../../shell/layout");
    expect(desktopPlatform("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15")).toBe("macos");
    expect(desktopPlatform("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15")).toBe("linux");
    expect(desktopPlatform("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Edg/120")).toBe("windows");
  });
});
