import { describe, expect, it } from "vitest";
import { clampPane, THREAD_MIN } from "./pane-width";

describe("clampPane", () => {
  it("stays within its bounds and leaves the thread room", () => {
    expect(clampPane(100, 260, 1000, 340)).toBe(260);
    expect(clampPane(5000, 260, 1000, 340)).toBe(1000);
    expect(clampPane(800, 260, 1000, 340, 1000)).toBe(1000 - THREAD_MIN);
    expect(clampPane(Number.NaN, 260, 1000, 340)).toBe(340);
    // A tiny window still gets the minimum.
    expect(clampPane(800, 260, 1000, 340, 400)).toBe(260);
  });
});
