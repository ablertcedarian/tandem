import { describe, expect, it } from "vitest";
import { fixedRowWindow, rowOffsets } from "./rows";

describe("phone list window", () => {
  it("offsets are prefix sums", () => {
    expect(rowOffsets([44, 60, 60])).toEqual({ offsets: [0, 44, 104], total: 164 });
  });
  it("renders only rows near the viewport", () => {
    const heights = [44, ...Array.from({ length: 10_000 }, () => 60)];
    const w = fixedRowWindow(heights, 60 * 5000, 800, 4);
    expect(w.indices.length).toBeLessThan(30);
    expect(w.indices[0]).toBeGreaterThan(4990);
    expect(w.total).toBe(44 + 600_000);
  });
  it("handles the top and an empty list", () => {
    expect(fixedRowWindow([], 0, 500).indices).toEqual([]);
    expect(fixedRowWindow([44, 60, 60], 0, 500).indices).toEqual([0, 1, 2]);
  });
});
