import type { Diff, DiffLineKind, FileDiff, FileStatus } from "../../gen/proto";

/**
 * Turns a daemon diff (hunks computed in the daemon, SPEC §8) into fixed-height rows for the
 * virtualized pane, with old/new line numbers and an index into each side's highlighted text.
 */

export type Side = "old" | "new";

export type Row =
  | {
      kind: "file";
      file: number;
      path: string;
      oldPath: string | null;
      status: FileStatus;
      additions: number;
      deletions: number;
      binary: boolean;
      collapsed: boolean;
    }
  | { kind: "hunk"; file: number; header: string }
  | {
      kind: "line";
      file: number;
      line: DiffLineKind;
      text: string;
      oldNo: number | null;
      newNo: number | null;
      /** Which highlighted side renders it, and the index of the line in that side. */
      side: Side;
      index: number;
      anchor: string;
    }
  | { kind: "editor"; file: number; anchor: string }
  | { kind: "note"; file: number; text: string };

export const ROW_HEIGHT: Record<Row["kind"], number> = {
  file: 34,
  hunk: 24,
  line: 20,
  editor: 112,
  note: 28,
};

/** Each file's text per side, in row order, for the highlighter. */
export interface FileSides {
  old: string[];
  new: string[];
}

export function sidesOf(file: FileDiff): FileSides {
  const sides: FileSides = { old: [], new: [] };
  for (const h of file.hunks) {
    for (const l of h.lines) {
      if (l.kind === "remove") sides.old.push(l.text);
      else sides.new.push(l.text);
    }
  }
  return sides;
}

export function anchorOf(path: string, side: Side, lineNo: number): string {
  return `${path}:${side}:${lineNo}`;
}

export interface RowOptions {
  collapsed?: ReadonlySet<number>;
  /** The open comment editor, by line anchor. */
  editing?: string | null;
}

export function buildRows(diff: Diff, opts: RowOptions = {}): Row[] {
  const rows: Row[] = [];
  diff.files.forEach((f, file) => {
    const collapsed = opts.collapsed?.has(file) ?? false;
    rows.push({
      kind: "file",
      file,
      path: f.path,
      oldPath: f.old_path ?? null,
      status: f.status,
      additions: f.additions,
      deletions: f.deletions,
      binary: f.binary ?? false,
      collapsed,
    });
    if (collapsed) return;
    if (f.binary) {
      rows.push({ kind: "note", file, text: "Binary file not shown." });
      return;
    }
    if (f.hunks.length === 0) {
      rows.push({ kind: "note", file, text: f.status === "renamed" ? "Renamed without changes." : "No textual changes." });
      return;
    }
    let oldIdx = 0;
    let newIdx = 0;
    for (const h of f.hunks) {
      const range = (start: number, n: number) => (n === 1 ? `${start}` : `${start},${n}`);
      rows.push({
        kind: "hunk",
        file,
        header: `@@ -${range(h.old_start, h.old_lines)} +${range(h.new_start, h.new_lines)} @@${h.header ? ` ${h.header}` : ""}`,
      });
      let oldNo = h.old_start;
      let newNo = h.new_start;
      for (const l of h.lines) {
        let row: Extract<Row, { kind: "line" }>;
        if (l.kind === "remove") {
          row = { kind: "line", file, line: l.kind, text: l.text, oldNo, newNo: null, side: "old", index: oldIdx++, anchor: anchorOf(f.path, "old", oldNo) };
          oldNo++;
        } else if (l.kind === "add") {
          row = { kind: "line", file, line: l.kind, text: l.text, oldNo: null, newNo, side: "new", index: newIdx++, anchor: anchorOf(f.path, "new", newNo) };
          newNo++;
        } else {
          row = { kind: "line", file, line: l.kind, text: l.text, oldNo, newNo, side: "new", index: newIdx++, anchor: anchorOf(f.path, "new", newNo) };
          oldNo++;
          newNo++;
        }
        rows.push(row);
        if (opts.editing === row.anchor) rows.push({ kind: "editor", file, anchor: row.anchor });
      }
    }
  });
  return rows;
}

/** Prefix offsets for variable-height rows; `offsets[i]` is row i's top, the last entry the total. */
export function offsetsOf(rows: readonly Row[]): number[] {
  const out = new Array<number>(rows.length + 1);
  out[0] = 0;
  for (let i = 0; i < rows.length; i++) out[i + 1] = out[i]! + ROW_HEIGHT[rows[i]!.kind];
  return out;
}

/** Rows intersecting [top, top + height), plus `overscan` rows each side. */
export function visibleRange(offsets: readonly number[], top: number, height: number, overscan = 8): [number, number] {
  const n = offsets.length - 1;
  if (n <= 0) return [0, 0];
  // First row whose bottom is below `top`.
  let lo = 0;
  let hi = n - 1;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (offsets[mid + 1]! <= top) lo = mid + 1;
    else hi = mid;
  }
  let end = lo;
  while (end < n && offsets[end]! < top + height) end++;
  return [Math.max(0, lo - overscan), Math.min(n, end + overscan)];
}

const LANGS: Record<string, string> = {
  rs: "rust",
  ts: "typescript",
  tsx: "typescript",
  mts: "typescript",
  cts: "typescript",
  js: "javascript",
  jsx: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  json: "json",
  py: "python",
  go: "go",
  rb: "ruby",
  java: "java",
  kt: "kotlin",
  swift: "swift",
  c: "c",
  h: "c",
  cc: "cpp",
  cpp: "cpp",
  hpp: "cpp",
  cs: "csharp",
  css: "css",
  scss: "scss",
  html: "xml",
  xml: "xml",
  svg: "xml",
  md: "markdown",
  sh: "bash",
  bash: "bash",
  zsh: "bash",
  toml: "ini",
  ini: "ini",
  yaml: "yaml",
  yml: "yaml",
  sql: "sql",
  php: "php",
  lua: "lua",
  dockerfile: "dockerfile",
  makefile: "makefile",
};

/** highlight.js language for a path, or null for plain text. */
export function languageOf(path: string): string | null {
  const base = path.split("/").pop()!.toLowerCase();
  if (base === "dockerfile" || base === "makefile") return LANGS[base]!;
  const dot = base.lastIndexOf(".");
  if (dot < 0) return null;
  return LANGS[base.slice(dot + 1)] ?? null;
}

/** The composer context for a comment on one diff line. */
export function commentContext(path: string, lineNo: number, side: Side, code: string, comment: string): string {
  const fence = code.includes("```") ? "````" : "```";
  const where = side === "old" ? `${path} line ${lineNo} (removed line)` : `${path} line ${lineNo}`;
  return `Comment on ${where}:\n${fence}\n${code}\n${fence}\n${comment.trim()}`;
}

/** How a checkpoint reads in the revert picker: 0 is the thread's start, N is after turn N. */
export function checkpointLabel(ordinal: number): string {
  return ordinal === 0 ? "the start (before turn 1)" : `after turn ${ordinal}`;
}

/**
 * Later turns a revert to `to` removes from the conversation, as the user sees them. The daemon
 * has the exact count (runs that never reached the harness left no turn) and refuses before
 * touching files when the harness cannot roll back.
 */
export function turnsDropped(latest: number, to: number): number {
  return Math.max(0, latest - to);
}
