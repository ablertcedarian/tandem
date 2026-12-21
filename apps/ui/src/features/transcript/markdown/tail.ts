/**
 * Where text streamed past the worker's last render goes until the worker catches up.
 *
 * The suffix continues the line it belongs to when that line is in a text block (a paragraph,
 * list item, table cell or an open code block). It never goes inside inline elements (code,
 * links, emphasis), where it would take their styling, nor inside headings or other closed
 * blocks; a suffix that starts a new block (after a blank line, after a heading or a closed code
 * fence) shows as its own plain pre-wrapped block after the last one instead.
 */

/** Block elements the search for the line to continue may descend into. */
const DESCEND = new Set(["BLOCKQUOTE", "UL", "OL", "LI", "P", "TABLE", "THEAD", "TBODY", "TR", "TD", "TH", "PRE", "DIV"]);
/** Blocks whose last line a suffix may continue. `CODE` counts only inside `PRE`. */
const TEXT_HOST = new Set(["P", "LI", "TD", "TH", "CODE"]);
/** Class of the plain block a suffix that starts a new block is shown in. */
export const TAIL_BLOCK = "md-tail";

/**
 * The part of `text` the worker has not rendered yet: what follows `rendered` when `text`
 * continues it (a streaming answer), else nothing (the text was cut back; wait for the worker).
 */
export function streamedSuffix(rendered: string, text: string): string {
  return text.length > rendered.length && text.startsWith(rendered) ? text.slice(rendered.length) : "";
}

function skipped(c: ChildNode, tail: Text | null): boolean {
  if (c === tail) return true;
  if (c.nodeType === 3) return !/\S/.test((c as Text).data);
  return c.nodeType === 1 && (c as Element).classList.contains(TAIL_BLOCK);
}

/**
 * The deepest block holding the last line of `root`'s last block. It is a text host (see
 * `TEXT_HOST`) when the suffix may continue it; otherwise (a heading, rule or table is last) the
 * suffix starts a new block. `tail` and an earlier tail block are ignored.
 */
export function tailHost(root: HTMLElement, tail: Text | null): HTMLElement {
  let node = root;
  for (;;) {
    let c = node.lastChild;
    while (c && skipped(c, tail)) c = c.previousSibling;
    if (!c || c.nodeType !== 1) return node;
    const tag = (c as Element).tagName;
    if (DESCEND.has(tag) || (tag === "CODE" && node.tagName === "PRE")) node = c as HTMLElement;
    else return node;
  }
}

function fences(src: string): number {
  return src.match(/^ {0,3}(```|~~~)/gm)?.length ?? 0;
}

/** Whether `suffix` begins a new markdown block rather than continuing `host`'s last line. */
function startsBlock(host: HTMLElement, rendered: string, suffix: string): boolean {
  if (!TEXT_HOST.has(host.tagName)) return true;
  if (host.tagName === "CODE") {
    if (fences(rendered) % 2 === 1) return false; // inside an open fence: blank lines are code
    if (/(^|\n) {0,3}(```|~~~)[ \t]*\n?$/.test(rendered)) return true; // right after a closing fence
  }
  // A blank line at or after the junction ends the block.
  const before = rendered.slice(-3);
  const re = /\n[ \t]*\n/g;
  const joined = before + suffix;
  for (let m = re.exec(joined); m; m = re.exec(joined)) if (m.index + m[0].length > before.length) return true;
  return rendered.length > 0 && /\n[ \t]*\n$/.test(rendered);
}

function drop(tail: Text | null): void {
  if (!tail) return;
  const parent = tail.parentElement;
  tail.remove();
  if (parent?.classList.contains(TAIL_BLOCK) && !parent.firstChild) parent.remove();
}

/**
 * Shows `suffix` (the text past `rendered`, the source of the blocks in `root`) as one raw text
 * node at the end of `root`'s last block; returns the node to pass back next time (null when
 * there is nothing to show). Growing suffixes append in place.
 */
export function placeTail(root: HTMLElement, tail: Text | null, suffix: string, rendered = ""): Text | null {
  if (!suffix) {
    drop(tail);
    return null;
  }
  let host = tailHost(root, tail);
  let shown = suffix;
  if (startsBlock(host, rendered, suffix)) {
    shown = suffix.replace(/^\s*\n/, "");
    if (!shown) {
      drop(tail);
      return null;
    }
    const lastBlock = (root.lastElementChild as HTMLElement | null) ?? root;
    const at = lastBlock.classList.contains(TAIL_BLOCK) ? root : lastBlock;
    const current = tail?.parentElement;
    if (current?.classList.contains(TAIL_BLOCK) && current.parentNode === at) host = current;
    else {
      host = root.ownerDocument.createElement("div");
      host.className = TAIL_BLOCK;
      at.appendChild(host);
    }
  }
  if (tail && tail.parentNode === host) {
    const have = tail.data;
    if (have !== shown) {
      if (shown.startsWith(have)) tail.appendData(shown.slice(have.length));
      else tail.data = shown;
    }
    return tail;
  }
  drop(tail);
  const node = root.ownerDocument.createTextNode(shown);
  host.appendChild(node);
  return node;
}
