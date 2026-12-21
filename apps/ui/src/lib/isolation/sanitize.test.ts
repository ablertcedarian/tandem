// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import corpus from "../../../e2e/xss/corpus.json";
import { renderMarkdown } from "../../features/transcript/markdown/render";
import { ALLOW, safeUrl, sanitizeHtml } from "./sanitize";

const payloads = (corpus as { payloads: { name: string; input: string }[] }).payloads;

/** Every element and attribute must be on the allowlist; links must be safe. */
function audit(html: string): string[] {
  const problems: string[] = [];
  const t = document.createElement("template");
  t.innerHTML = html;
  for (const el of t.content.querySelectorAll("*")) {
    const tag = el.tagName.toLowerCase();
    const allowed = ALLOW[tag];
    if (!allowed) {
      problems.push(`tag <${tag}>`);
      continue;
    }
    for (const a of el.attributes) {
      if (!allowed.includes(a.name)) problems.push(`<${tag} ${a.name}>`);
      if (a.name === "href" && !safeUrl(a.value)) problems.push(`href ${a.value}`);
      if (a.name === "style" && !/^text-align:(left|right|center)$/.test(a.value)) problems.push(`style ${a.value}`);
      if (a.name === "class" && !/^language-[\w+#.-]{1,32}$/.test(a.value)) problems.push(`class ${a.value}`);
    }
  }
  return problems;
}

describe("XSS corpus against the markdown pipeline", () => {
  for (const p of payloads) {
    it(`markdown: ${p.name}`, () => {
      const html = renderMarkdown(p.input);
      expect(audit(html)).toEqual([]);
    });
    it(`raw html: ${p.name}`, () => {
      const html = sanitizeHtml(p.input);
      expect(audit(html)).toEqual([]);
    });
  }
});

describe("safeUrl", () => {
  it("allows http(s), mailto, anchors and relative paths", () => {
    for (const u of ["https://example.com/a?b#c", "http://x.test", "mailto:a@b.c", "#frag", "/path", "./rel", "../up"]) expect(safeUrl(u)).toBe(true);
  });
  it("refuses scripts, data, protocol-relative and obfuscated forms", () => {
    for (const u of ["javascript:alert(1)", "JAVASCRIPT:x", "java\tscript:x", " javascript:x", "data:text/html,x", "vbscript:x", "//evil.test", "/\\evil.test", "https:evil", "\u0001javascript:x", "file:///etc/passwd"])
      expect(safeUrl(u)).toBe(false);
  });
});

describe("allowlist shape", () => {
  it("has no attribute that can carry script or clobber the DOM", () => {
    for (const [tag, attrs] of Object.entries(ALLOW)) {
      for (const a of attrs) expect([tag, a]).not.toEqual([tag, expect.stringMatching(/^(on|id$|name$|src$|srcset$|formaction$|xlink)/)]);
    }
    for (const t of ["script", "style", "img", "iframe", "svg", "math", "form", "input", "object", "embed", "base", "meta", "link", "video", "audio", "template"])
      expect(ALLOW[t]).toBeUndefined();
  });
  it("keeps links in a new tab without opener", () => {
    const html = renderMarkdown("[a](https://example.com)");
    expect(html).toContain('target="_blank"');
    expect(html).toContain('rel="noopener noreferrer nofollow"');
  });
});
