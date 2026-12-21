import { describe, expect, it } from "vitest";
import { decodePty, encodeInput, exitText, PtyWireError } from "./wire";

describe("PTY channel messages", () => {
  it("decodes every daemon message", () => {
    expect(decodePty(new Uint8Array([0, 104, 105]))).toEqual({ type: "output", data: new Uint8Array([104, 105]) });
    expect(decodePty(new Uint8Array([1, 0, 120, 0, 40, 27, 91, 72]))).toEqual({
      type: "snapshot",
      cols: 120,
      rows: 40,
      vt: new Uint8Array([27, 91, 72]),
    });
    expect(decodePty(new Uint8Array([2, 1, 0, 0, 30]))).toEqual({ type: "resize", cols: 256, rows: 30 });
    const exit = new TextEncoder().encode('{"code":3}');
    expect(decodePty(new Uint8Array([3, ...exit]))).toEqual({ type: "exit", status: { code: 3 } });
  });

  it("rejects malformed messages", () => {
    expect(() => decodePty(new Uint8Array([]))).toThrow(PtyWireError);
    expect(() => decodePty(new Uint8Array([9]))).toThrow(/unknown/);
    expect(() => decodePty(new Uint8Array([1, 0]))).toThrow(/truncated/);
  });

  it("encodes input as UTF-8 behind the output tag", () => {
    expect(encodeInput("é\r")).toEqual(new Uint8Array([0, 0xc3, 0xa9, 13]));
    expect(encodeInput(new Uint8Array([1, 2]))).toEqual(new Uint8Array([0, 1, 2]));
  });

  it("describes exits", () => {
    expect(exitText({ code: 0 })).toBe("exited with code 0");
    expect(exitText({ signal: 9 })).toBe("terminated by signal 9");
  });
});
