import type { ItemKind, ItemMeta, ItemStatus } from "../../gen/proto";

/**
 * Artifacts: standalone deliverables an agent produces in a thread (an HTML page or app, an SVG,
 * a Markdown document), shown as first-class objects with versions instead of only inline.
 *
 * They are detected here, client-side, from items the daemon already sends, so every harness
 * gets them without a protocol change:
 * - a file edit (`file_change`) of a viewable file (`.html`, `.svg`, `.md`, ...): one artifact
 *   per path, one version per edit. Content comes from the edit itself when it carries it
 *   (Claude's `Write` has the whole file, `Edit`/`MultiEdit` are replayed onto the previous
 *   version, or undone from the next one); otherwise the newest version is read from disk
 *   (`file.read`).
 * - a complete HTML document or SVG in a fenced block of an assistant reply: one artifact per
 *   `<title>` (later blocks with the same title are new versions), or per block when untitled.
 *
 * Pure and DOM-free, so the rules are unit-tested.
 */

export type ArtifactType = "html" | "svg" | "markdown";

/** One text replacement of an edit tool (`Edit`, or one entry of `MultiEdit`). */
export interface TextEdit {
  oldText: string;
  newText: string;
  all: boolean;
}

export interface ArtifactVersion {
  /** The item that produced this version. */
  itemId: string;
  ordinal: number;
  status: ItemStatus;
  /** The whole content when the item carries it (a `Write`, a fenced block). */
  content: string | null;
  /** Replacements to replay onto the previous version (Claude `Edit`/`MultiEdit`). */
  edits: TextEdit[] | null;
}

export interface Artifact {
  /** Stable per thread: `file:<path>` or `block:...`. */
  key: string;
  title: string;
  type: ArtifactType;
  /** The file it lives in (file artifacts only). */
  path: string | null;
  versions: ArtifactVersion[];
}

/** The parts of an item the detection reads (an `ItemModel` read once, or a snapshot). */
export interface SourceItem {
  id: string;
  ordinal: number;
  kind: ItemKind;
  status: ItemStatus;
  meta: ItemMeta;
  text: string;
}

const EXT: Record<string, ArtifactType> = {
  html: "html",
  htm: "html",
  xhtml: "html",
  svg: "svg",
  md: "markdown",
  markdown: "markdown",
  mdx: "markdown",
};

/** The artifact type of a file path, or null when the file is not shown as an artifact. */
export function typeOfPath(path: string): ArtifactType | null {
  const m = /\.([A-Za-z0-9]+)$/.exec(path.trim());
  return (m && EXT[m[1]!.toLowerCase()]) || null;
}

export function baseName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

/** Versions that count: running ones stream in, refused or failed edits never happened. */
function counts(status: ItemStatus): boolean {
  return status === "completed" || status === "in_progress";
}

function str(v: unknown): string | null {
  return typeof v === "string" ? v : null;
}

/** What an edit item's input says about the file at `path`: its whole content, or replacements. */
export function editPayload(meta: ItemMeta, path: string): { content: string | null; edits: TextEdit[] | null } {
  const input = meta.input as Record<string, unknown> | null | undefined;
  const none = { content: null, edits: null };
  if (!input || typeof input !== "object" || Array.isArray(input)) return none;
  // Only an item about this one file says anything about its content.
  const target = str(input.file_path) ?? str(input.path);
  if (target !== null && target !== path) return none;
  const content = str(input.content);
  if (content !== null) return { content, edits: null };
  const one = (e: Record<string, unknown>): TextEdit | null => {
    const oldText = str(e.old_string);
    const newText = str(e.new_string);
    return oldText !== null && newText !== null ? { oldText, newText, all: e.replace_all === true } : null;
  };
  if (Array.isArray(input.edits)) {
    const edits = input.edits.map((e) => (e && typeof e === "object" ? one(e as Record<string, unknown>) : null));
    return edits.every((e): e is TextEdit => e !== null) && edits.length > 0 ? { content: null, edits } : none;
  }
  const e = one(input);
  return e ? { content: null, edits: [e] } : none;
}

/** Applies replacements in order; null when one no longer matches (the file changed some other way). */
export function applyEdits(text: string, edits: readonly TextEdit[]): string | null {
  let out = text;
  for (const e of edits) {
    if (e.oldText === "") {
      if (out !== "") return null;
      out = e.newText;
      continue;
    }
    if (!out.includes(e.oldText)) return null;
    out = e.all ? out.split(e.oldText).join(e.newText) : out.replace(e.oldText, () => e.newText);
  }
  return out;
}

/** Undoes replacements (last first); null when the result is ambiguous or does not match. */
export function revertEdits(text: string, edits: readonly TextEdit[]): string | null {
  let out = text;
  for (let i = edits.length - 1; i >= 0; i--) {
    const e = edits[i]!;
    if (e.all || e.newText === "") return null;
    const at = out.indexOf(e.newText);
    // Two matches: which one the edit wrote is unknown.
    if (at < 0 || out.indexOf(e.newText, at + 1) >= 0) return null;
    out = out.slice(0, at) + e.oldText + out.slice(at + e.newText.length);
  }
  return out;
}

/**
 * Each version's content, as far as the items tell: whole contents as given, edits replayed
 * forward from a known version, and backward from `latest` (the newest content read from disk)
 * when given. Unknown versions are null.
 */
export function resolveVersions(versions: readonly ArtifactVersion[], latest?: string | null): (string | null)[] {
  const out: (string | null)[] = versions.map((v) => v.content);
  for (let i = 0; i < versions.length; i++) {
    if (out[i] !== null) continue;
    const edits = versions[i]!.edits;
    const prev = i > 0 ? out[i - 1] : null;
    if (edits && prev != null) out[i] = applyEdits(prev, edits);
  }
  const last = versions.length - 1;
  if (last >= 0 && out[last] === null && latest != null) out[last] = latest;
  for (let i = last; i > 0; i--) {
    if (out[i - 1] !== null) continue;
    const edits = versions[i]!.edits;
    const cur = out[i];
    if (edits && cur != null) out[i - 1] = revertEdits(cur, edits);
  }
  return out;
}

const FENCE = /^(`{3,}|~{3,})[ \t]*([A-Za-z0-9_+-]*)[^\n]*\n([\s\S]*?)\n\1[ \t]*$/gm;

/** A complete document worth its own artifact, not a snippet. */
function blockType(lang: string, body: string): ArtifactType | null {
  const l = lang.toLowerCase();
  const head = body.trimStart().slice(0, 400).toLowerCase();
  if ((l === "svg" || l === "xml" || l === "html" || l === "") && head.startsWith("<svg")) return "svg";
  if (l === "html" || l === "htm" || l === "") {
    if (/^(<!--[\s\S]*?-->\s*)*<!doctype html|^(<!--[\s\S]*?-->\s*)*<html[\s>]/.test(head)) return "html";
  }
  return null;
}

export function htmlTitle(body: string): string | null {
  const m = /<title[^>]*>([\s\S]*?)<\/title>/i.exec(body);
  const t = m?.[1]?.replace(/\s+/g, " ").trim();
  return t ? t.slice(0, 120) : null;
}

/** Complete HTML documents and SVGs in a reply's fenced blocks, in order. */
export function findBlocks(text: string): { type: ArtifactType; body: string; title: string | null }[] {
  const out: { type: ArtifactType; body: string; title: string | null }[] = [];
  for (const m of text.matchAll(FENCE)) {
    const body = m[3] ?? "";
    const type = blockType(m[2] ?? "", body);
    if (type) out.push({ type, body, title: htmlTitle(body) });
  }
  return out;
}

const DEFAULT_TITLE: Record<ArtifactType, string> = { html: "HTML page", svg: "SVG image", markdown: "Document" };

/** Per item: the artifact keys it produced a version of (the transcript draws a card for each). */
export type ArtifactIndex = Map<string, string[]>;

/** All artifacts of a thread, in order of first appearance, plus which items made which. */
export function collectArtifacts(items: readonly SourceItem[]): { artifacts: Artifact[]; byItem: ArtifactIndex } {
  const map = new Map<string, Artifact>();
  const byItem: ArtifactIndex = new Map();
  const add = (itemId: string, key: string, make: () => Omit<Artifact, "versions">, v: ArtifactVersion) => {
    let a = map.get(key);
    if (!a) {
      a = { ...make(), versions: [] };
      map.set(key, a);
    }
    a.versions.push(v);
    const keys = byItem.get(itemId) ?? [];
    if (!keys.includes(key)) keys.push(key);
    byItem.set(itemId, keys);
  };
  for (const item of items) {
    if (item.kind === "file_change" && counts(item.status)) {
      for (const path of item.meta.paths ?? []) {
        const type = typeOfPath(path);
        if (!type) continue;
        const { content, edits } = editPayload(item.meta, path);
        add(
          item.id,
          `file:${path}`,
          () => ({ key: `file:${path}`, title: baseName(path), type, path }),
          { itemId: item.id, ordinal: item.ordinal, status: item.status, content, edits },
        );
      }
    } else if (item.kind === "assistant_message" && item.status === "completed" && item.text.includes("```")) {
      findBlocks(item.text).forEach((b, n) => {
        const key = b.title ? `block:${b.type}:${b.title}` : `block:${item.id}:${n}`;
        add(
          item.id,
          key,
          () => ({ key, title: b.title ?? DEFAULT_TITLE[b.type], type: b.type, path: null }),
          { itemId: item.id, ordinal: item.ordinal, status: item.status, content: b.body, edits: null },
        );
      });
    }
  }
  return { artifacts: [...map.values()], byItem };
}

/** File name for download/open: the file's own name, or the title with the type's extension. */
export function fileNameOf(a: Pick<Artifact, "title" | "type" | "path">): string {
  if (a.path) return baseName(a.path);
  const ext = a.type === "markdown" ? "md" : a.type;
  const stem = a.title.replace(/[^A-Za-z0-9._ -]+/g, "").trim().replace(/\s+/g, "-").slice(0, 80) || "artifact";
  return `${stem}.${ext}`;
}

export function mimeOf(type: ArtifactType): string {
  return type === "html" ? "text/html" : type === "svg" ? "image/svg+xml" : "text/markdown";
}
