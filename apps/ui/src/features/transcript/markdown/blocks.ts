/**
 * Cuts Markdown at blank lines that close every open block, so each piece renders exactly as it
 * would inside the whole text. While an answer streams, only the last block changes; finished
 * blocks keep their parsed HTML and their DOM. Returns null when the text uses syntax that ties
 * blocks together (reference definitions, footnotes, raw HTML, display math), and the caller
 * renders the whole text instead.
 *
 * Ported from T3 Code (MIT) apps/web/src/components/chat/markdownStreamBlocks.ts, minus the
 * heading-slug and insight-callout rules: our renderer emits no heading ids and no callouts.
 */

const DOCUMENT_WIDE_SYNTAX = /^ {0,3}(?:<[A-Za-z!?/]|:::|\$\$|\\\[)|\[\^/m;
// Link definitions apply document-wide, even inside quotes or list items.
const REFERENCE_DEFINITION =
  /^[ \t]*(?:(?:>|[-*+](?=[ \t])|\d{1,9}[.)](?=[ \t]))[ \t]*)*\[(?:\\[\s\S]|[^[\]\\])+\]:/m;
// A backtick fence's info string cannot contain a backtick, so "```a``` is inline" is a code span.
const FENCE = /^ {0,3}(`{3,}(?![^`\n]*`)|~{3,})/;
const BLANK_LINE = /^[ \t]*$/;
// After a blank line these still continue the previous block: a list item or indented content.
const CONTINUATION = /^(?:[ \t]|(?:[-*+]|\d{1,9}[.)])(?:[ \t]|$))/;

export function splitMarkdownBlocks(text: string): string[] | null {
  if (text.startsWith("﻿") || text.includes("\r") || DOCUMENT_WIDE_SYNTAX.test(text) || REFERENCE_DEFINITION.test(text)) {
    return null;
  }
  const blocks: string[] = [];
  let blockStart = 0;
  let lineStart = 0;
  let fence: string | null = null;
  let fenceIndent = 0;
  let afterBlankLine = false;
  for (const line of text.split("\n")) {
    const opener = FENCE.exec(line)?.[1];
    if (fence !== null) {
      // A line left of an indented fence may end the list item holding it; stop splitting.
      if (/\S/.test(line.slice(0, fenceIndent))) break;
      if (
        opener &&
        opener[0] === fence[0] &&
        opener.length >= fence.length &&
        BLANK_LINE.test(line.slice(line.indexOf(opener) + opener.length))
      ) {
        fence = null;
      }
    } else if (BLANK_LINE.test(line)) {
      afterBlankLine = true;
    } else {
      if (afterBlankLine && lineStart > blockStart && !CONTINUATION.test(line)) {
        blocks.push(text.slice(blockStart, lineStart));
        blockStart = lineStart;
      }
      afterBlankLine = false;
      fence = opener ?? null;
      if (opener) fenceIndent = line.indexOf(opener);
    }
    lineStart += line.length + 1;
  }
  blocks.push(text.slice(blockStart));
  return blocks;
}

/** FNV-1a, enough to key a cache of block sources (collisions only cost a wrong cache key check). */
export function hashString(s: string): string {
  let h = 0x811c9dc5;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 0x01000193);
  }
  return `${(h >>> 0).toString(36)}.${s.length}`;
}
