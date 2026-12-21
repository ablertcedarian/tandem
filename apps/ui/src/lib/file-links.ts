/**
 * File links in agent text. Agents print `file:///abs/path`, `/abs/path`, `./rel.md` or bare
 * `docs/PLAN.md` as markdown link targets; none of them mean anything to the app's own origin.
 * The markdown renderer rewrites them to an in-page fragment, `#tandem-file=<encoded path>`,
 * which passes the sanitizer like any `#frag`, and the transcript opens such links in the Files
 * panel (`file.read`, confined to the thread's directory by the daemon).
 */

export const FILE_HREF_PREFIX = "#tandem-file=";

/** A URL scheme (`https:`, `mailto:`, `c:` is a Windows drive and is handled as a path). */
const SCHEME = /^[a-z][a-z0-9+.-]*:/i;

/**
 * The file path a markdown link target names, or null when it is not a file link (http(s),
 * mailto, in-page fragments, protocol-relative URLs, other schemes). Query strings and
 * fragments are dropped (`PLAN.md#L10` opens `PLAN.md`).
 */
export function linkTargetPath(url: string): string | null {
  const v = url.trim();
  if (!v || /[\u0000-\u001f\u007f]/.test(v)) return null;
  if (/^file:/i.test(v)) {
    try {
      const u = new URL(v);
      if (u.host && u.host !== "localhost") return null;
      const p = decodeURIComponent(u.pathname);
      // file:///C:/x on Windows
      return /^\/[a-z]:\//i.test(p) ? p.slice(1) : p || null;
    } catch {
      return null;
    }
  }
  if (v.startsWith("#") || v.startsWith("//") || v.startsWith("\\")) return null;
  if (SCHEME.test(v) && !/^[a-z]:[\\/]/i.test(v)) return null;
  let p = v.replace(/[?#].*$/, "");
  try {
    p = decodeURIComponent(p);
  } catch {
    // keep as written
  }
  return p || null;
}

export function toFileHref(path: string): string {
  return FILE_HREF_PREFIX + encodeURIComponent(path);
}

/** The path behind a rewritten link's `href` attribute, or null. */
export function fromFileHref(href: string | null | undefined): string | null {
  if (!href?.startsWith(FILE_HREF_PREFIX)) return null;
  try {
    return decodeURIComponent(href.slice(FILE_HREF_PREFIX.length)) || null;
  } catch {
    return null;
  }
}

/** Resolves `target` against the directory of `from` (both `/`-separated); absolute targets stay. */
export function resolveRelative(from: string, target: string): string {
  if (target.startsWith("/") || /^[a-z]:[\\/]/i.test(target)) return target;
  const parts = from.split("/").slice(0, -1);
  for (const seg of target.split("/")) {
    if (seg === "" || seg === ".") continue;
    if (seg === "..") {
      if (parts.length && parts[parts.length - 1] !== "..") parts.pop();
      else parts.push("..");
    } else parts.push(seg);
  }
  return parts.join("/");
}

export type FileView = "markdown" | "html" | "svg" | "text";

/** How the Files panel shows a file, from its path and the daemon's mime guess. */
export function viewOf(path: string, mime: string): FileView {
  const lower = path.toLowerCase();
  if (mime === "text/markdown" || /\.(md|markdown|mdx)$/.test(lower)) return "markdown";
  if (mime === "text/html" || /\.html?$/.test(lower)) return "html";
  if (mime === "image/svg+xml" || lower.endsWith(".svg")) return "svg";
  return "text";
}
