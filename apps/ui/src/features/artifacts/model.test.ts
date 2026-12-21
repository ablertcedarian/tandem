import { describe, expect, it } from "vitest";
import type { ItemMeta } from "../../gen/proto";
import { applyEdits, collectArtifacts, editPayload, fileNameOf, findBlocks, resolveVersions, revertEdits, type SourceItem, typeOfPath } from "./model";

let ord = 0;
function item(kind: SourceItem["kind"], meta: ItemMeta, text = "", status: SourceItem["status"] = "completed"): SourceItem {
  ord++;
  return { id: `i${ord}`, ordinal: ord, kind, status, meta, text };
}
const write = (path: string, content: string) => item("file_change", { tool_name: "Write", paths: [path], input: { file_path: path, content } });
const edit = (path: string, old_string: string, new_string: string) =>
  item("file_change", { tool_name: "Edit", paths: [path], input: { file_path: path, old_string, new_string } });

describe("artifact detection", () => {
  it("types viewable files only", () => {
    expect(typeOfPath("/w/out/report.HTML")).toBe("html");
    expect(typeOfPath("diagram.svg")).toBe("svg");
    expect(typeOfPath("docs/PLAN.md")).toBe("markdown");
    expect(typeOfPath("src/main.rs")).toBeNull();
    expect(typeOfPath("Makefile")).toBeNull();
  });

  it("groups edits of one file into versions and replays them", () => {
    const items = [write("/w/a.html", "<h1>one</h1>"), item("command", { input: { command: "ls" } }), edit("/w/a.html", "one", "two"), edit("/w/a.html", "two", "three")];
    const { artifacts, byItem } = collectArtifacts(items);
    expect(artifacts).toHaveLength(1);
    const a = artifacts[0]!;
    expect(a).toMatchObject({ key: "file:/w/a.html", title: "a.html", type: "html", path: "/w/a.html" });
    expect(a.versions.map((v) => v.itemId)).toEqual([items[0]!.id, items[2]!.id, items[3]!.id]);
    expect(resolveVersions(a.versions)).toEqual(["<h1>one</h1>", "<h1>two</h1>", "<h1>three</h1>"]);
    expect(byItem.get(items[2]!.id)).toEqual(["file:/w/a.html"]);
    expect(byItem.has(items[1]!.id)).toBe(false);
  });

  it("skips failed and declined edits and non-viewable files", () => {
    const failed = item("file_change", { paths: ["x.html"], input: { file_path: "x.html", content: "x" } }, "", "declined");
    const code = write("src/lib.rs", "fn main() {}");
    expect(collectArtifacts([failed, code]).artifacts).toEqual([]);
  });

  it("undoes edits from the newest content on disk when there is no whole version", () => {
    const items = [edit("d.md", "draft", "final"), edit("d.md", "# T", "# Title")];
    const { artifacts } = collectArtifacts(items);
    expect(resolveVersions(artifacts[0]!.versions)).toEqual([null, null]);
    expect(resolveVersions(artifacts[0]!.versions, "# Title\nfinal text")).toEqual(["# T\nfinal text", "# Title\nfinal text"]);
  });

  it("files edited without content (Codex) resolve only the newest version", () => {
    const codex = item("file_change", { title: "Edit 2 files", paths: ["a.svg", "b.md"] });
    const { artifacts } = collectArtifacts([codex]);
    expect(artifacts.map((a) => a.key)).toEqual(["file:a.svg", "file:b.md"]);
    expect(resolveVersions(artifacts[0]!.versions, "<svg/>")).toEqual(["<svg/>"]);
  });

  it("finds complete documents in replies, versioned by title", () => {
    const doc = (t: string, body: string) => `Here:\n\n\`\`\`html\n<!DOCTYPE html>\n<html><head><title>${t}</title></head><body>${body}</body></html>\n\`\`\`\n`;
    const snippet = "```html\n<div>just a snippet</div>\n```";
    const svg = "```svg\n<svg viewBox=\"0 0 10 10\"><circle r=\"4\"/></svg>\n```";
    const a = item("assistant_message", {}, doc("Todo app", "v1") + snippet + "\n" + svg);
    const streaming = item("assistant_message", {}, doc("Todo app", "v-partial"), "in_progress");
    const b = item("assistant_message", {}, doc("Todo app", "v2"));
    const { artifacts, byItem } = collectArtifacts([a, streaming, b]);
    expect(artifacts.map((x) => [x.title, x.type, x.versions.length])).toEqual([
      ["Todo app", "html", 2],
      ["SVG image", "svg", 1],
    ]);
    expect(artifacts[0]!.versions[1]!.content).toContain("v2");
    expect(byItem.get(a.id)).toHaveLength(2);
    expect(byItem.has(streaming.id)).toBe(false);
  });

  it("ignores blocks that are not whole documents", () => {
    expect(findBlocks("```html\n<p>hi</p>\n```")).toEqual([]);
    expect(findBlocks("```js\nconst x = '<!doctype html>';\n```")).toEqual([]);
    expect(findBlocks("```\n<!doctype html><title>T</title>\n```")).toEqual([{ type: "html", body: "<!doctype html><title>T</title>", title: "T" }]);
  });
});

describe("edits", () => {
  it("reads Write, Edit and MultiEdit inputs for the file they name", () => {
    expect(editPayload({ input: { file_path: "a", content: "x" } }, "a")).toEqual({ content: "x", edits: null });
    expect(editPayload({ input: { file_path: "b", content: "x" } }, "a")).toEqual({ content: null, edits: null });
    expect(editPayload({ input: { file_path: "a", edits: [{ old_string: "1", new_string: "2" }, { old_string: "3", new_string: "4", replace_all: true }] } }, "a").edits).toEqual([
      { oldText: "1", newText: "2", all: false },
      { oldText: "3", newText: "4", all: true },
    ]);
    expect(editPayload({ input: "patch text" }, "a")).toEqual({ content: null, edits: null });
  });

  it("applies and reverts replacements, refusing ambiguity", () => {
    expect(applyEdits("a b a", [{ oldText: "a", newText: "c", all: true }])).toBe("c b c");
    expect(applyEdits("a b a", [{ oldText: "a", newText: "$&$&", all: false }])).toBe("$&$& b a");
    expect(applyEdits("x", [{ oldText: "y", newText: "z", all: false }])).toBeNull();
    expect(revertEdits("c b", [{ oldText: "a", newText: "c", all: false }])).toBe("a b");
    expect(revertEdits("c c", [{ oldText: "a", newText: "c", all: false }])).toBeNull();
  });
});

it("names files for download", () => {
  expect(fileNameOf({ title: "x", type: "html", path: "/w/out/r.html" })).toBe("r.html");
  expect(fileNameOf({ title: "Todo app: v2!", type: "html", path: null })).toBe("Todo-app-v2.html");
  expect(fileNameOf({ title: "///", type: "markdown", path: null })).toBe("artifact.md");
});
