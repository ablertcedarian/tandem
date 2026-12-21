import { describe, expect, it } from "vitest";
import { fromFileHref, linkTargetPath, resolveRelative, toFileHref, viewOf } from "./file-links";

describe("linkTargetPath", () => {
  it("takes file URLs and paths", () => {
    expect(linkTargetPath("file:///Users/a/repo/PLAN.md")).toBe("/Users/a/repo/PLAN.md");
    expect(linkTargetPath("file:///Users/a/my%20notes.md")).toBe("/Users/a/my notes.md");
    expect(linkTargetPath("file://localhost/tmp/x.md")).toBe("/tmp/x.md");
    expect(linkTargetPath("file:///C:/repo/x.md")).toBe("C:/repo/x.md");
    expect(linkTargetPath("/abs/path.ts")).toBe("/abs/path.ts");
    expect(linkTargetPath("./rel.md")).toBe("./rel.md");
    expect(linkTargetPath("docs/PLAN.md#L10")).toBe("docs/PLAN.md");
    expect(linkTargetPath("../up.md?x=1")).toBe("../up.md");
  });

  it("leaves web links, fragments and other schemes alone", () => {
    for (const u of ["https://example.com/a.md", "http://x.test", "mailto:a@b.c", "#frag", "//evil.test/x", "javascript:alert(1)", "data:text/html,x", "file://evil.host/share/x", "", "a\u0000b"])
      expect(linkTargetPath(u)).toBeNull();
  });
});

describe("file hrefs", () => {
  it("round-trip through the fragment form", () => {
    const p = "/Users/a/b c/#weird?.md";
    const href = toFileHref(p);
    expect(href.startsWith("#tandem-file=")).toBe(true);
    expect(/[\s"'<>]/.test(href)).toBe(false);
    expect(fromFileHref(href)).toBe(p);
    expect(fromFileHref("#other")).toBeNull();
    expect(fromFileHref(null)).toBeNull();
  });
});

describe("resolveRelative", () => {
  it("resolves against the file's directory", () => {
    expect(resolveRelative("docs/PLAN.md", "./img/a.svg")).toBe("docs/img/a.svg");
    expect(resolveRelative("docs/PLAN.md", "../README.md")).toBe("README.md");
    expect(resolveRelative("PLAN.md", "notes.md")).toBe("notes.md");
    expect(resolveRelative("docs/PLAN.md", "/abs.md")).toBe("/abs.md");
    expect(resolveRelative("PLAN.md", "../../x.md")).toBe("../../x.md");
  });
});

describe("viewOf", () => {
  it("picks a view", () => {
    expect(viewOf("a.md", "text/markdown")).toBe("markdown");
    expect(viewOf("a.HTML", "application/octet-stream")).toBe("html");
    expect(viewOf("a.svg", "image/svg+xml")).toBe("svg");
    expect(viewOf("a.rs", "text/plain")).toBe("text");
  });
});
