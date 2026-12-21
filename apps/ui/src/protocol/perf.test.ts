import { describe, expect, it } from "vitest";
import { scanStamps } from "./perf";

describe("scanStamps", () => {
  it("finds every complete stamp", () => {
    const bytes = new TextEncoder().encode('{"text":"w1~T1733300000123456~ w2~T1733300000123999~ ~T12x~ ~T~ ~T99');
    const out: [number, number][] = [];
    scanStamps(bytes, 5, out);
    expect(out).toEqual([
      [1733300000123456, 5],
      [1733300000123999, 5],
    ]);
  });
});
