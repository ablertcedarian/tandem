// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { currentToasts, dismissAllToasts, TOAST_MS, toast } from "./index";

describe("toasts", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => {
    dismissAllToasts();
    vi.runAllTimers();
    vi.useRealTimers();
  });

  it("merges a repeated message into one toast with a count", () => {
    const a = toast("box: socket error", "error");
    const b = toast("box: socket error", "error");
    expect(b).toBe(a);
    expect(currentToasts().map((t) => [t.message, t.count])).toEqual([["box: socket error", 2]]);
  });

  it("clears errors on their own, fading out first", () => {
    toast("box: socket error", "error");
    vi.advanceTimersByTime(TOAST_MS.error);
    expect(currentToasts()[0]?.leaving).toBe(true);
    vi.advanceTimersByTime(500);
    expect(currentToasts()).toEqual([]);
  });

  it("keeps at most four on screen, oldest leaving first", () => {
    for (let i = 0; i < 6; i++) toast(`n${i}`);
    expect(currentToasts().filter((t) => !t.leaving).map((t) => t.message)).toEqual(["n2", "n3", "n4", "n5"]);
  });
});
