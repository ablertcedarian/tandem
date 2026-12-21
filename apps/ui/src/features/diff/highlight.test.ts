import { describe, expect, it } from "vitest";
import { Highlighter, type HighlightRequest } from "./highlight";

class FakeWorker {
  onmessage: ((ev: MessageEvent) => void) | null = null;
  readonly asked: HighlightRequest[] = [];
  postMessage(req: HighlightRequest) {
    this.asked.push(req);
  }
  answer(i: number, html: string[]) {
    this.onmessage?.({ data: { id: this.asked[i]!.id, html } } as MessageEvent);
  }
  terminate() {}
}

describe("Highlighter", () => {
  it("asks once per key, serves results, and forgets them on clear", () => {
    const w = new FakeWorker();
    const hl = new Highlighter(w as unknown as Worker);
    const lines = () => ["let a = 1;", "<b>"];
    expect(hl.line("1:0:new", "typescript", lines, 1, "<b>")).toBe("&lt;b&gt;");
    hl.line("1:0:new", "typescript", lines, 0, "let a = 1;");
    expect(w.asked).toHaveLength(1);
    w.answer(0, ['<span class="hljs-keyword">let</span> a = 1;', "&lt;b&gt;"]);
    expect(hl.line("1:0:new", "typescript", lines, 0, "let a = 1;")).toContain("hljs-keyword");

    // A reply that lands after clear (for a diff no longer shown) is dropped.
    hl.line("1:1:new", "typescript", lines, 0, "x");
    hl.clear();
    w.answer(1, ["stale"]);
    expect(hl.line("1:1:new", "typescript", lines, 0, "x")).toBe("x");
    expect(hl.line("1:0:new", "typescript", lines, 0, "let a = 1;")).toBe("let a = 1;");
    expect(w.asked).toHaveLength(4);
  });

  it("leaves plain text alone without a language", () => {
    const w = new FakeWorker();
    const hl = new Highlighter(w as unknown as Worker);
    expect(hl.line("k", null, () => ["a & b"], 0, "a & b")).toBe("a &amp; b");
    expect(w.asked).toHaveLength(0);
  });
});
