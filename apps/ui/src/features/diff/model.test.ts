import { describe, expect, it } from "vitest";
import type { Diff } from "../../gen/proto";
import { buildRows, checkpointLabel, commentContext, languageOf, offsetsOf, ROW_HEIGHT, sidesOf, turnsDropped, visibleRange } from "./model";
import { escapeHtml, splitHighlightedLines } from "./split-lines";

const diff: Diff = {
  target: { type: "uncommitted" },
  truncated: false,
  files: [
    {
      path: "src/a.rs",
      status: "modified",
      additions: 2,
      deletions: 1,
      binary: false,
      hunks: [
        {
          old_start: 10,
          old_lines: 3,
          new_start: 10,
          new_lines: 4,
          header: "fn main()",
          lines: [
            { kind: "context", text: "let a = 1;" },
            { kind: "remove", text: "let b = 2;" },
            { kind: "add", text: "let b = 3;" },
            { kind: "add", text: "let c = 4;" },
            { kind: "context", text: "}" },
          ],
        },
      ],
    },
    { path: "logo.png", status: "added", additions: 0, deletions: 0, binary: true, hunks: [] },
  ],
};

describe("diff rows", () => {
  it("numbers old and new lines and indexes each side", () => {
    const rows = buildRows(diff);
    expect(rows.map((r) => r.kind)).toEqual(["file", "hunk", "line", "line", "line", "line", "line", "file", "note"]);
    expect(rows[1]).toMatchObject({ kind: "hunk", header: "@@ -10,3 +10,4 @@ fn main()" });
    const lines = rows.filter((r) => r.kind === "line");
    expect(lines.map((l) => [l.oldNo, l.newNo, l.side, l.index])).toEqual([
      [10, 10, "new", 0],
      [11, null, "old", 0],
      [null, 11, "new", 1],
      [null, 12, "new", 2],
      [12, 13, "new", 3],
    ]);
    expect(sidesOf(diff.files[0]!)).toEqual({ old: ["let b = 2;"], new: ["let a = 1;", "let b = 3;", "let c = 4;", "}"] });
    expect(lines[1]!.anchor).toBe("src/a.rs:old:11");
  });

  it("collapses files and inserts the comment editor under its line", () => {
    expect(buildRows(diff, { collapsed: new Set([0]) }).map((r) => r.kind)).toEqual(["file", "file", "note"]);
    const rows = buildRows(diff, { editing: "src/a.rs:new:11" });
    const i = rows.findIndex((r) => r.kind === "editor");
    expect(rows[i - 1]).toMatchObject({ kind: "line", newNo: 11 });
  });

  it("virtualizes by prefix offsets", () => {
    const big: Diff = {
      ...diff,
      files: [
        {
          path: "big.txt",
          status: "added",
          additions: 10000,
          deletions: 0,
          binary: false,
          hunks: [{ old_start: 0, old_lines: 0, new_start: 1, new_lines: 10000, header: "", lines: Array.from({ length: 10000 }, (_, i) => ({ kind: "add" as const, text: `line ${i}` })) }],
        },
      ],
    };
    const rows = buildRows(big);
    const off = offsetsOf(rows);
    expect(off.at(-1)).toBe(ROW_HEIGHT.file + ROW_HEIGHT.hunk + 10000 * ROW_HEIGHT.line);
    const [a, b] = visibleRange(off, 100_000, 600, 5);
    expect(b - a).toBeLessThan(50);
    expect(off[a]!).toBeLessThanOrEqual(100_000);
    expect(off[b]!).toBeGreaterThanOrEqual(100_600);
    expect(visibleRange(off, 0, 600, 0)[0]).toBe(0);
    expect(visibleRange([0], 0, 600)).toEqual([0, 0]);
  });

  it("picks languages and formats comments", () => {
    expect(languageOf("crates/x/src/lib.rs")).toBe("rust");
    expect(languageOf("App.TSX")).toBe("typescript");
    expect(languageOf("Dockerfile")).toBe("dockerfile");
    expect(languageOf("README")).toBeNull();
    expect(commentContext("src/a.rs", 11, "new", "let b = 3;", " use 2 ")).toBe("Comment on src/a.rs line 11:\n```\nlet b = 3;\n```\nuse 2");
    expect(commentContext("a.md", 3, "old", "```", "x")).toContain("````\n```\n````");
  });
});

describe("splitHighlightedLines", () => {
  it("closes and reopens spans that cross lines", () => {
    const html = '<span class="hljs-comment">/* a\nb */</span> <span class="hljs-keyword">fn</span>\nx';
    expect(splitHighlightedLines(html)).toEqual([
      '<span class="hljs-comment">/* a</span>',
      '<span class="hljs-comment">b */</span> <span class="hljs-keyword">fn</span>',
      "x",
    ]);
  });

  it("handles nesting and trailing newlines", () => {
    const html = '<span class="a"><span class="b">x\ny</span>z</span>\n';
    expect(splitHighlightedLines(html)).toEqual(['<span class="a"><span class="b">x</span></span>', '<span class="a"><span class="b">y</span>z</span>', ""]);
  });

  it("escapes plain text", () => {
    expect(escapeHtml(`<a href="x">&'`)).toBe("&lt;a href=&quot;x&quot;&gt;&amp;&#39;");
  });
});

describe("revert picker", () => {
  it("labels checkpoints and counts dropped turns", () => {
    expect(checkpointLabel(0)).toBe("the start (before turn 1)");
    expect(checkpointLabel(3)).toBe("after turn 3");
    expect(turnsDropped(3, 1)).toBe(2);
    expect(turnsDropped(3, 3)).toBe(0);
    expect(turnsDropped(0, 2)).toBe(0);
  });
});
