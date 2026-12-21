import { FilterXSS, escapeAttrValue } from "xss";

/**
 * The markdown sanitizer allowlist (SPEC §10.7 "markdown sanitized with a vetted allowlist").
 * Agent, guest and member text is untrusted. The markdown renderer runs with raw HTML disabled
 * and its output then passes this allowlist, so a parser bug alone cannot inject markup. What
 * passes: structural tags with no attributes, links to http(s)/mailto/in-page/relative targets
 * only, `language-*` classes on `code`, `text-align` on table cells and `start` on `ol`.
 * Nothing else: no `style` beyond alignment, no `id`/`name` (DOM clobbering), no images, media,
 * forms, frames, SVG or MathML, no event handlers, no `javascript:`/`data:`/`vbscript:` URLs.
 * `apps/ui/e2e/xss/corpus.json` runs against it in vitest and through the real transcript in
 * Playwright.
 */

/** Allowed link targets: http(s), mailto, in-page, and relative paths that cannot become `//host`. */
export const SAFE_URL = /^(?:https?:\/\/|mailto:|#|\/(?![/\\])|\.{1,2}\/)/i;

/** A URL the sanitizer lets through (also used by markdown-it's `validateLink`). */
export function safeUrl(url: string): boolean {
  const v = url.trim();
  // Backslashes turn into slashes in URL parsing (`/\evil.example`), control characters and
  // whitespace inside a scheme are stripped by browsers (`java\tscript:`).
  if (/[\\\u0000-\u001f\u007f\s]/.test(v)) return false;
  return SAFE_URL.test(v);
}

export const ALLOW: Readonly<Record<string, string[]>> = {
  a: ["href", "title", "target", "rel"],
  p: [],
  br: [],
  hr: [],
  h1: [],
  h2: [],
  h3: [],
  h4: [],
  h5: [],
  h6: [],
  strong: [],
  em: [],
  s: [],
  code: ["class"],
  pre: [],
  blockquote: [],
  ul: [],
  ol: ["start"],
  li: [],
  table: [],
  thead: [],
  tbody: [],
  tr: [],
  th: ["style"],
  td: ["style"],
};

const LANGUAGE_CLASS = /^language-[\w+#.-]{1,32}$/;
const ALIGN_STYLE = /^text-align:(left|right|center)$/;

const sanitizer = new FilterXSS({
  whiteList: ALLOW as Record<string, string[]>,
  stripIgnoreTag: true,
  stripIgnoreTagBody: ["script", "style", "iframe", "object", "embed", "template", "noscript", "svg", "math"],
  allowCommentTag: false,
  css: false,
  onTagAttr(tag, name, value) {
    const v = value.trim();
    if (tag === "a" && name === "href") return safeUrl(v) ? `href="${escapeAttrValue(v)}"` : "";
    if (tag === "a" && name === "target") return v === "_blank" ? 'target="_blank"' : "";
    if (tag === "a" && name === "rel") return 'rel="noopener noreferrer nofollow"';
    if (tag === "a" && name === "title") return `title="${escapeAttrValue(v)}"`;
    if (tag === "code" && name === "class") return LANGUAGE_CLASS.test(v) ? `class="${v}"` : "";
    if ((tag === "td" || tag === "th") && name === "style") return ALIGN_STYLE.test(v) ? `style="${v}"` : "";
    if (tag === "ol" && name === "start") return /^\d{1,9}$/.test(v) ? `start="${v}"` : "";
    return "";
  },
  onIgnoreTagAttr() {
    return "";
  },
});

/** Sanitizes HTML produced by the markdown renderer (or any other untrusted HTML) to the allowlist. */
export function sanitizeHtml(html: string): string {
  return sanitizer.process(html);
}
