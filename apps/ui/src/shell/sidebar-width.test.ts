import { describe, expect, it } from "vitest";
import { clampWidth, SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN, setSidebarWidth, sidebarWidth } from "./sidebar-width";

describe("sidebar width", () => {
  it("clamps to the allowed range and rounds", () => {
    expect(clampWidth(10)).toBe(SIDEBAR_MIN);
    expect(clampWidth(9999)).toBe(SIDEBAR_MAX);
    expect(clampWidth(300.6)).toBe(301);
    expect(clampWidth(Number.NaN)).toBe(SIDEBAR_DEFAULT);
  });

  it("stores what was set, clamped", () => {
    setSidebarWidth(5000);
    expect(sidebarWidth()).toBe(SIDEBAR_MAX);
    setSidebarWidth(320);
    expect(sidebarWidth()).toBe(320);
  });
});
