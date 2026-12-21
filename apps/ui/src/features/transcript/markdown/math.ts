import type MarkdownIt from "markdown-it";

type Md = InstanceType<typeof MarkdownIt>;
type StateInline = Parameters<Parameters<Md["inline"]["ruler"]["before"]>[2]>[0];
type StateBlock = Parameters<Parameters<Md["block"]["ruler"]["before"]>[2]>[0];

/**
 * TeX math in agent text: `$…$`, `\(…\)` inline and `$$…$$`, `\[…\]` on their own lines.
 * Without this, markdown reads `_{a}…}_` as emphasis and `\(` as an escaped parenthesis, so
 * formulas lose their underscores and backslashes. The TeX is kept verbatim and emitted as
 * `<code class="language-math">` (inside `<pre>` for display math, `language-math-display`
 * for `$$…$$` inside a sentence), which the HTML sanitizer
 * already allows; the transcript then renders it as MathML (`render-math.ts`), and anything
 * Temml cannot parse stays readable as code. ```math fences render the same way.
 */

const escape = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");

/** Inline `$…$`: no space just inside the dollars, and no digit right after the closing one ("$5 and $10"). */
function findDollarClose(src: string, from: number): number {
  for (let i = from; i < src.length; i++) {
    const c = src[i];
    if (c === "\\") {
      i++;
      continue;
    }
    if (c === "\n" && src[i + 1] === "\n") return -1;
    if (c === "$") {
      if (/\s/.test(src[i - 1] ?? "") || i === from) return -1;
      if (/\d/.test(src[i + 1] ?? "")) return -1;
      return i;
    }
  }
  return -1;
}

function mathInline(state: StateInline, silent: boolean): boolean {
  const src = state.src;
  const pos = state.pos;
  let open: string;
  let close: string;
  if (src.startsWith("$$", pos)) [open, close] = ["$$", "$$"];
  else if (src[pos] === "$") [open, close] = ["$", "$"];
  else if (src.startsWith("\\(", pos)) [open, close] = ["\\(", "\\)"];
  else if (src.startsWith("\\[", pos)) [open, close] = ["\\[", "\\]"];
  else return false;
  // An escaped dollar (`\$`) never reaches here: the escape rule runs on the backslash first.
  const start = pos + open.length;
  let end: number;
  if (open === "$") {
    if (/\s/.test(src[start] ?? " ")) return false;
    end = findDollarClose(src, start);
  } else {
    end = src.indexOf(close, start);
  }
  if (end < 0) return false;
  const tex = src.slice(start, end).trim();
  if (!tex) return false;
  if (!silent) {
    const token = state.push("math_inline", "code", 0);
    token.content = tex;
    token.markup = open;
    token.info = open === "$$" || open === "\\[" ? "display" : "";
  }
  state.pos = end + close.length;
  return true;
}

function mathBlock(state: StateBlock, startLine: number, endLine: number, silent: boolean): boolean {
  const lineText = (n: number) => state.src.slice(state.bMarks[n]! + state.tShift[n]!, state.eMarks[n]);
  if (state.sCount[startLine]! - state.blkIndent >= 4) return false;
  const first = lineText(startLine);
  const open = first.startsWith("$$") ? "$$" : first.startsWith("\\[") ? "\\[" : null;
  if (!open) return false;
  const close = open === "$$" ? "$$" : "\\]";
  let rest = first.slice(open.length);
  let line = startLine;
  const parts: string[] = [];
  let found = false;
  // Closed on the first line: `$$ x $$`. Anything after the closer means it was inline text.
  const sameLine = rest.indexOf(close);
  if (sameLine >= 0) {
    if (rest.slice(sameLine + close.length).trim()) return false;
    parts.push(rest.slice(0, sameLine));
    found = true;
  } else {
    parts.push(rest);
    while (++line < endLine) {
      if (state.sCount[line]! < state.blkIndent && state.src.slice(state.bMarks[line], state.eMarks[line]).trim()) break;
      rest = lineText(line);
      const at = rest.indexOf(close);
      if (at >= 0) {
        if (rest.slice(at + close.length).trim()) return false;
        parts.push(rest.slice(0, at));
        found = true;
        break;
      }
      parts.push(rest);
    }
  }
  if (!found) return false;
  const tex = parts.join("\n").trim();
  if (!tex) return false;
  if (silent) return true;
  state.line = line + 1;
  const token = state.push("math_block", "pre", 0);
  token.block = true;
  token.content = tex;
  token.markup = open;
  token.map = [startLine, state.line];
  return true;
}

export const mathPlugin = (md: Md): void => {
  md.inline.ruler.before("escape", "math_inline", mathInline);
  md.block.ruler.before("fence", "math_block", mathBlock, { alt: ["paragraph", "reference", "blockquote", "list"] });
  md.renderer.rules.math_inline = (tokens, idx) => {
    const t = tokens[idx]!;
    // `$$…$$` written inside a sentence still displays on its own line.
    const cls = t.info === "display" ? "language-math-display" : "language-math";
    return `<code class="${cls}">${escape(t.content)}</code>`;
  };
  md.renderer.rules.math_block = (tokens, idx) => `<pre><code class="language-math">${escape(tokens[idx]!.content)}</code></pre>\n`;
};
