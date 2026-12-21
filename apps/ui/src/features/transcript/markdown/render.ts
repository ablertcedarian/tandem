import MarkdownIt from "markdown-it";
import { linkTargetPath, toFileHref } from "../../../lib/file-links";
import { safeUrl, sanitizeHtml } from "../../../lib/isolation/sanitize";
import { Lru } from "../../../lib/lru";
import { hashString, splitMarkdownBlocks } from "./blocks";
import { mathPlugin } from "./math";

/**
 * Markdown to sanitized HTML, run inside the markdown worker. Agent and guest text is untrusted
 * (SPEC §10.7): markdown-it runs with raw HTML disabled, and its output then passes an allowlist
 * sanitizer, so a parser bug alone cannot inject markup.
 */

const md = new MarkdownIt({ html: false, linkify: true, typographer: false, breaks: false });
md.use(mathPlugin);

/** Web links stay as they are; file links (`file://`, paths) become `#tandem-file=` fragments. */
function linkHref(url: string): { href: string; file: boolean } {
  if (/^(?:https?:|mailto:|#)/i.test(url.trim())) return { href: url, file: false };
  const path = linkTargetPath(url);
  return path ? { href: toFileHref(path), file: true } : { href: url, file: false };
}

md.validateLink = (url) => safeUrl(url) || linkTargetPath(url) !== null;

// Remote images would load from arbitrary hosts the moment a transcript renders (tracking,
// IP leaks), so they become plain links the user can choose to open.
md.renderer.rules.image = (tokens, idx) => {
  const t = tokens[idx]!;
  const src = String(t.attrGet("src") ?? "");
  const alt = t.children?.map((c) => c.content).join("") || src;
  return `<a href="${md.utils.escapeHtml(linkHref(src).href)}">${md.utils.escapeHtml(alt)}</a>`;
};

const defaultLinkOpen =
  md.renderer.rules.link_open ?? ((tokens, idx, options, _env, self) => self.renderToken(tokens, idx, options));
md.renderer.rules.link_open = (tokens, idx, options, env, self) => {
  const t = tokens[idx]!;
  const { href, file } = linkHref(String(t.attrGet("href") ?? ""));
  t.attrSet("href", href);
  // File links open in the Files panel (the transcript handles the click), not a new window.
  if (!file) {
    t.attrSet("target", "_blank");
    t.attrSet("rel", "noopener noreferrer nofollow");
  }
  return defaultLinkOpen(tokens, idx, options, env, self);
};

export function renderMarkdown(src: string): string {
  return sanitizeHtml(md.render(src));
}

export { sanitizeHtml };

export interface RenderedBlock {
  /** Stable across re-renders of a growing text: hash of the source plus its occurrence index. */
  key: string;
  html: string;
}

/**
 * Renders a text block by block with a parse cache shared across items, so re-rendering a
 * streaming answer re-parses only its last block (T3 keeps ~500k characters; so do we).
 */
export class BlockRenderer {
  readonly #cache = new Lru<string, string>(500_000, (html) => html.length);
  parsed = 0;

  render(text: string): RenderedBlock[] {
    const sources = splitMarkdownBlocks(text) ?? [text];
    const seen = new Map<string, number>();
    return sources.map((src) => {
      const h = hashString(src);
      const n = seen.get(h) ?? 0;
      seen.set(h, n + 1);
      let html = this.#cache.get(src);
      if (html === undefined) {
        html = renderMarkdown(src);
        this.parsed++;
        this.#cache.set(src, html);
      }
      return { key: `${h}#${n}`, html };
    });
  }
}
