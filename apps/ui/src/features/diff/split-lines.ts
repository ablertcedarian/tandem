/**
 * Splits highlight.js HTML (only `<span class="…">`, `</span>` and entity-escaped text) into one
 * HTML string per source line. A span that crosses a newline (block comments, template strings)
 * is closed at the end of the line and reopened on the next, so each line renders on its own.
 */
export function splitHighlightedLines(html: string): string[] {
  const lines: string[] = [];
  const open: string[] = [];
  let cur = "";
  let i = 0;
  while (i < html.length) {
    const c = html[i]!;
    if (c === "<") {
      const end = html.indexOf(">", i);
      if (end < 0) {
        cur += html.slice(i);
        break;
      }
      const tag = html.slice(i, end + 1);
      if (tag.startsWith("</")) open.pop();
      else open.push(tag);
      cur += tag;
      i = end + 1;
    } else if (c === "\n") {
      cur += "</span>".repeat(open.length);
      lines.push(cur);
      cur = open.join("");
      i++;
    } else {
      cur += c;
      i++;
    }
  }
  lines.push(cur);
  return lines;
}

/** Escapes text for use as HTML (the plain-text fallback). */
export function escapeHtml(s: string): string {
  return s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!);
}
