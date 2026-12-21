import { describe, expect, it } from "vitest";
import { splitMarkdownBlocks } from "./blocks";
import { MarkdownScheduler } from "./client";
import type { MdRequest } from "./protocol";
import { BlockRenderer, renderMarkdown } from "./render";

describe("splitMarkdownBlocks", () => {
  it("cuts at blank lines that close a block", () => {
    expect(splitMarkdownBlocks("# Title\n\npara one\nline two\n\nend")).toEqual(["# Title\n\n", "para one\nline two\n\n", "end"]);
    // A list marker after a blank line may continue an earlier list, so it never starts a block.
    expect(splitMarkdownBlocks("para\n\n- a\n- b\n\nend")).toEqual(["para\n\n- a\n- b\n\n", "end"]);
  });

  it("keeps fenced code with blank lines and loose lists together", () => {
    const code = "```ts\nconst a = 1;\n\nconst b = 2;\n```\n\nafter";
    expect(splitMarkdownBlocks(code)).toEqual(["```ts\nconst a = 1;\n\nconst b = 2;\n```\n\n", "after"]);
    const loose = "1. one\n\n2. two\n\n   indented\n\nnext";
    expect(splitMarkdownBlocks(loose)).toEqual(["1. one\n\n2. two\n\n   indented\n\n", "next"]);
  });

  it("refuses to split text with document-wide syntax", () => {
    expect(splitMarkdownBlocks("see [x][1]\n\n[1]: https://a.example")).toBeNull();
    expect(splitMarkdownBlocks("note[^1]\n\n[^1]: foot")).toBeNull();
    expect(splitMarkdownBlocks("a\r\nb")).toBeNull();
  });

  it("splitting renders the same HTML as the whole text", () => {
    const texts = [
      "# H\n\nSome *em* and `code`.\n\n```\nx\n\ny\n```\n\n> quote\n> more\n\n| a | b |\n|---|--:|\n| 1 | 2 |\n",
      "- a\n\n  - nested\n\n- b\n\npara\n\n***\n\nend",
    ];
    for (const t of texts) {
      expect(splitMarkdownBlocks(t)!.map(renderMarkdown).join("")).toBe(renderMarkdown(t));
    }
  });
});

describe("renderMarkdown sanitizing (guest-content corpus)", () => {
  const corpus: [string, RegExp][] = [
    ["<script>alert(1)</script>", /<script/i],
    ["<img src=x onerror=alert(1)>", /<img/i],
    ["[x](javascript:alert(1))", /href="javascript/i],
    ["[x](JaVaScRiPt:alert(1))", /href="javascript/i],
    ["[x](data:text/html;base64,PHNjcmlwdD4=)", /href="data:/i],
    ["[x](vbscript:msgbox)", /href="vbscript/i],
    ["![pixel](https://tracker.example/p.gif)", /<img/i],
    ['<a href="#" onclick="x()">a</a>', /<[^>]*onclick/i],
    ["<iframe src=https://evil.example></iframe>", /<iframe/i],
    ['```"><script>x</script>\ncode\n```', /<script/i],
    ["<svg onload=alert(1)>", /<svg/i],
    ["<style>body{display:none}</style>", /<style/i],
    ["[x](//evil.example/path)", /href="\/\/evil/i],
  ];
  for (const [src, bad] of corpus) {
    it(`neutralizes ${JSON.stringify(src)}`, () => {
      expect(renderMarkdown(src)).not.toMatch(bad);
    });
  }

  it("keeps what markdown legitimately produces", () => {
    const html = renderMarkdown("**b** [link](https://example.com) `c`\n\n```ts\nx\n```\n\n| a |\n|:-:|\n| 1 |\n\n3. three");
    expect(html).toContain("<strong>b</strong>");
    expect(html).toContain('href="https://example.com"');
    expect(html).toContain('target="_blank"');
    expect(html).toContain('rel="noopener noreferrer nofollow"');
    expect(html).toContain('<code class="language-ts">');
    expect(html).toContain('style="text-align:center"');
    expect(html).toContain('<ol start="3">');
  });

  it("rewrites file links to in-app fragments without a new window", () => {
    const html = renderMarkdown("[plan](file:///Users/a/PLAN.md) [rel](docs/x.md) [up](../y.md) [web](https://a.example)");
    expect(html).toContain('href="#tandem-file=%2FUsers%2Fa%2FPLAN.md"');
    expect(html).toContain('href="#tandem-file=docs%2Fx.md"');
    expect(html).toContain('href="#tandem-file=..%2Fy.md"');
    expect(html.match(/target="_blank"/g)).toHaveLength(1);
    expect(renderMarkdown("![d](./d.svg)")).toContain('href="#tandem-file=.%2Fd.svg"');
    expect(renderMarkdown("[x](javascript:alert(1))")).not.toContain("href=");
  });

  it("turns images into links instead of loading them", () => {
    expect(renderMarkdown("![diagram](https://x.example/d.png)")).toContain('<a href="https://x.example/d.png"');
  });
});

describe("BlockRenderer", () => {
  it("re-parses only the growing tail of a streaming text", () => {
    const r = new BlockRenderer();
    const first = r.render("para one\n\npara two");
    expect(r.parsed).toBe(2);
    const second = r.render("para one\n\npara two grows");
    expect(r.parsed).toBe(3);
    expect(second[0]).toEqual(first[0]);
    expect(second[1]!.key).not.toBe(first[1]!.key);
  });

  it("keys repeated identical blocks distinctly", () => {
    const keys = new BlockRenderer().render("same\n\nsame\n\nsame").map((b) => b.key);
    expect(new Set(keys).size).toBe(3);
  });
});

describe("MarkdownScheduler", () => {
  function setup() {
    const posted: MdRequest[] = [];
    const frames: (() => void)[] = [];
    const s = new MarkdownScheduler((r) => posted.push(r), (cb) => frames.push(cb));
    const renderer = new BlockRenderer();
    const answer = (req: MdRequest) => s.receive({ id: req.id, key: req.key, blocks: renderer.render(req.text) });
    return { s, posted, frames, answer };
  }

  it("keeps one parse in flight per item and lets the latest text win", () => {
    const { s, posted, frames, answer } = setup();
    const seen: string[][] = [];
    const listen = (b: { html: string }[]) => seen.push(b.map((x) => x.html));
    s.request("i", "a", listen);
    s.request("i", "ab", listen);
    expect(frames).toHaveLength(1);
    frames.shift()!();
    expect(posted.map((p) => p.text)).toEqual(["ab"]);
    s.request("i", "abc", listen);
    s.request("i", "abcd", listen);
    frames.shift()!(); // busy: nothing new is posted
    expect(posted).toHaveLength(1);
    answer(posted[0]!);
    expect(seen).toEqual([["<p>ab</p>\n"]]);
    frames.shift()!();
    expect(posted.map((p) => p.text)).toEqual(["ab", "abcd"]);
  });

  it("reuses block objects so finished blocks keep their DOM", () => {
    const { s, posted, frames, answer } = setup();
    const results: { key: string }[][] = [];
    s.request("i", "one\n\ntwo", (b) => results.push(b));
    frames.shift()!();
    answer(posted[0]!);
    s.request("i", "one\n\ntwo three", (b) => results.push(b));
    frames.shift()!();
    answer(posted[1]!);
    expect(results[1]![0]).toBe(results[0]![0]);
    expect(results[1]![1]).not.toBe(results[0]![1]);
  });

  it("serves final texts from cache without a worker round trip", () => {
    const { s, posted, frames, answer } = setup();
    s.request("i", "done", () => {}, true);
    frames.shift()!();
    answer(posted[0]!);
    let got: unknown = null;
    s.request("j", "done", (b) => (got = b));
    expect(got).not.toBeNull();
    expect(frames).toHaveLength(0);
  });

  it("drops replies for released items", () => {
    const { s, posted, frames, answer } = setup();
    let calls = 0;
    s.request("i", "x", () => calls++);
    frames.shift()!();
    s.release("i");
    answer(posted[0]!);
    expect(calls).toBe(0);
  });

  it("re-renders streaming text at most once per interval, final text at once", () => {
    const posted: MdRequest[] = [];
    const frames: (() => void)[] = [];
    const timers: { cb: () => void; ms: number }[] = [];
    let now = 1000;
    const s = new MarkdownScheduler((r) => posted.push(r), (cb) => frames.push(cb), {
      streamIntervalMs: 100,
      now: () => now,
      setTimer: (cb, ms) => timers.push({ cb, ms }),
    });
    const renderer = new BlockRenderer();
    const answer = (req: MdRequest) => s.receive({ id: req.id, key: req.key, blocks: renderer.render(req.text) });
    s.request("i", "a", () => {});
    frames.shift()!();
    expect(posted.map((p) => p.text)).toEqual(["a"]);
    answer(posted[0]!);
    now += 16;
    s.request("i", "ab", () => {});
    frames.shift()!();
    expect(posted).toHaveLength(1); // too soon: waits for the interval
    expect(timers.map((t) => t.ms)).toEqual([84]);
    now += 84;
    s.request("i", "abc", () => {});
    timers.shift()!.cb();
    while (frames.length) frames.shift()!();
    expect(posted.map((p) => p.text)).toEqual(["a", "abc"]);
    answer(posted[1]!);
    now += 10;
    s.request("i", "abcd", () => {}, true);
    frames.shift()!();
    expect(posted.map((p) => p.text)).toEqual(["a", "abc", "abcd"]);
  });
});
