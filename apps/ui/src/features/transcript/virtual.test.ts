import { describe, expect, it } from "vitest";
import { isAtBottom, VirtualLayout } from "./virtual";

const ids = (n: number, prefix = "i") => Array.from({ length: n }, (_, i) => `${prefix}${i}`);

describe("VirtualLayout", () => {
  it("computes offsets and finds the item at an offset", () => {
    const l = new VirtualLayout(() => 10);
    l.setIds(ids(5));
    expect(l.total).toBe(50);
    expect(l.offsetOf(3)).toBe(30);
    expect(l.indexAt(0)).toBe(0);
    expect(l.indexAt(29.9)).toBe(2);
    expect(l.indexAt(30)).toBe(3);
    expect(l.indexAt(1e9)).toBe(4);
    expect(l.indexAt(-5)).toBe(0);
  });

  it("applies measurements incrementally and agrees with a naive sum", () => {
    const l = new VirtualLayout((id) => (id.length % 3) * 7 + 20);
    const list = ids(1000);
    l.setIds(list);
    const sizes = list.map((id) => (id.length % 3) * 7 + 20);
    for (let k = 0; k < 300; k++) {
      const i = (k * 7919) % 1000;
      const h = 15 + ((k * 31) % 200);
      expect(l.measure(list[i]!, h)).toBe(h - sizes[i]!);
      sizes[i] = h;
    }
    let acc = 0;
    for (let i = 0; i < 1000; i++) {
      expect(l.offsetOf(i)).toBe(acc);
      expect(l.indexAt(acc)).toBe(i);
      acc += sizes[i]!;
    }
    expect(l.total).toBe(acc);
  });

  it("keeps measurements by id when items are prepended", () => {
    const l = new VirtualLayout(() => 10);
    l.setIds(["a", "b"]);
    l.measure("b", 100);
    l.setIds(["x", "y", "a", "b"]);
    expect(l.sizeOf(3)).toBe(100);
    expect(l.offsetOf(3)).toBe(30);
    expect(l.isMeasured("b")).toBe(true);
    l.setIds(["a"]); // b left the window: its measurement is forgotten
    expect(l.isMeasured("b")).toBe(false);
  });

  it("renders only the rows near the viewport of a 10k list", () => {
    const l = new VirtualLayout(() => 40);
    l.setIds(ids(10_000));
    const [start, end] = l.range(200_000, 800, 400);
    expect(start).toBe(Math.floor((200_000 - 400) / 40));
    expect(end).toBe(Math.floor((200_000 + 800 + 400) / 40) + 1);
    expect(end - start).toBeLessThan(50);
    expect(l.range(0, 800, 0)).toEqual([0, 21]);
  });

  it("ignores measurements of unknown ids", () => {
    const l = new VirtualLayout(() => 10);
    l.setIds(["a"]);
    expect(l.measure("zz", 50)).toBe(0);
    expect(l.total).toBe(10);
  });
});

describe("isAtBottom", () => {
  it("tolerates a few pixels of slack", () => {
    expect(isAtBottom(900, 100, 1000)).toBe(true);
    expect(isAtBottom(897, 100, 1000)).toBe(true);
    expect(isAtBottom(890, 100, 1000)).toBe(false);
  });
});
