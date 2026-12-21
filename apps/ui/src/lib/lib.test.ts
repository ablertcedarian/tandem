import { describe, expect, it } from "vitest";
import { decodeId, encodeId, idBytesFromParts, idUnixMs, newId } from "./ids";
import { Lru } from "./lru";
import { sliceFromByte, truncateToBytes, utf8Length } from "./utf8";

const T0 = 1_764_720_000_000; // crates/tandem-proto/tests/samples/mod.rs

describe("ids", () => {
  it("matches the Rust fixture ids byte for byte", () => {
    // ThreadId::from_parts(T0 + 1, [1; 10]) and ItemId::from_parts(T0 + 2, [2; 10])
    expect(encodeId(idBytesFromParts(T0 + 1, new Uint8Array(10).fill(1)))).toBe("01KBGR4F01E40R2081040G2081");
    expect(encodeId(idBytesFromParts(T0 + 2, new Uint8Array(10).fill(2)))).toBe("01KBGR4F02E81840G2081040G2");
  });

  it("round-trips and exposes the timestamp", () => {
    const id = newId(T0 + 42);
    expect(id).toHaveLength(26);
    expect(idUnixMs(id)).toBe(T0 + 42);
    expect(encodeId(decodeId(id)!)).toBe(id);
    expect(decodeId(id.toLowerCase())).toEqual(decodeId(id));
  });

  it("sorts by creation time as strings", () => {
    const a = newId(T0);
    const b = newId(T0 + 1);
    expect(a < b).toBe(true);
  });

  it("rejects malformed and non-v7 ids", () => {
    expect(decodeId("01KBGR4F01E40R2081040G208")).toBeNull(); // 25 chars
    expect(decodeId("81KBGR4F01E40R2081040G2081")).toBeNull(); // overflows 128 bits
    expect(decodeId("01KBGR4F01E40R2081040G208I")).toBeNull(); // I is not Crockford
    const v4 = idBytesFromParts(T0, new Uint8Array(10));
    v4[6] = 0x40;
    expect(decodeId(encodeId(v4))).toBeNull();
  });
});

describe("utf8", () => {
  it("counts bytes like the daemon", () => {
    expect(utf8Length("abc")).toBe(3);
    expect(utf8Length("é")).toBe(2);
    expect(utf8Length("→")).toBe(3);
    expect(utf8Length("😀")).toBe(4);
    for (const s of ["hello wörld → 😀", "\ud800x", "日本語のテキスト"]) {
      expect(utf8Length(s)).toBe(new TextEncoder().encode(s).length);
    }
  });

  it("slices and truncates on byte offsets", () => {
    expect(sliceFromByte("aé😀b", 3)).toBe("😀b");
    expect(truncateToBytes("aé😀b", 7)).toBe("aé😀");
    expect(truncateToBytes("abc", 10)).toBe("abc");
  });
});

describe("Lru", () => {
  it("evicts least recently used entries past the weight capacity", () => {
    const lru = new Lru<string, string>(10, (v) => v.length);
    lru.set("a", "aaaa");
    lru.set("b", "bbbb");
    expect(lru.get("a")).toBe("aaaa"); // a is now most recent
    lru.set("c", "cccc");
    expect(lru.get("b")).toBeUndefined();
    expect(lru.get("a")).toBe("aaaa");
    expect(lru.total).toBe(8);
  });
});
