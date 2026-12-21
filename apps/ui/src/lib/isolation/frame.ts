import "./isolation.css";

/**
 * Content isolation for HTML that tandem did not write (SPEC §10.7): `html_render` output, MCP
 * Apps `ui://` resources, and any agent or guest HTML. Such HTML never touches the app's DOM. It
 * renders in an `<iframe sandbox>` **without `allow-same-origin`**, so the frame runs in a fresh
 * opaque origin: it cannot read the app's DOM, storage, cookies or IndexedDB, cannot reach the
 * Tauri IPC (the shell only answers the app's own origin, and the capability file grants the main
 * window only), and every request it makes carries `Origin: null`.
 *
 * Inside the frame a CSP is fixed before any content (a `<meta http-equiv>` as the first element
 * of `<head>`; content can only add stricter policies, never relax this one) and, where the
 * engine supports it, repeated in the iframe's `csp` attribute (Chromium's embedded enforcement):
 * no network at all (`connect-src`, `img-src`, `font-src`, `media-src` limited to `data:`/`blob:`),
 * no nested frames, no forms, no `<base>`, no plugins. Scripts are allowed only when the caller
 * asks for an interactive frame (`html_render`, MCP Apps); static previews get none.
 *
 * The frame talks to the host only by `postMessage`, which `bindHost` filters: messages are
 * accepted only from this frame's `contentWindow`, and only an allowlist of methods is answered
 * (size changes, and link opening through a host-side confirmation). Nothing is forwarded to the
 * daemon or to native code.
 */

export interface FramePolicy {
  /** Run the content's scripts (interactive `html_render` / MCP Apps). Default false. */
  scripts?: boolean;
}

/** The CSP every isolated document runs under. */
export function frameCsp(policy: FramePolicy = {}): string {
  return [
    "default-src 'none'",
    policy.scripts ? "script-src 'unsafe-inline'" : "script-src 'none'",
    "style-src 'unsafe-inline'",
    "img-src data: blob:",
    "font-src data:",
    "media-src data: blob:",
    "connect-src 'none'",
    "frame-src 'none'",
    "child-src 'none'",
    "worker-src 'none'",
    "object-src 'none'",
    "form-action 'none'",
    "base-uri 'none'",
  ].join("; ");
}

/** `sandbox` tokens: never `allow-same-origin`, `allow-top-navigation*`, `allow-popups-to-escape-sandbox`, forms or modals. */
export function sandboxTokens(policy: FramePolicy = {}): string {
  return policy.scripts ? "allow-scripts" : "";
}

/** Rejects tokens that would break the isolation if a caller ever passed them. */
export const FORBIDDEN_SANDBOX = ["allow-same-origin", "allow-top-navigation", "allow-top-navigation-by-user-activation", "allow-popups-to-escape-sandbox", "allow-forms", "allow-modals", "allow-downloads"];

function escapeAttr(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/</g, "&lt;");
}

/** Posts the document height (MCP Apps `ui/notifications/size-changed`); appended to interactive content. */
export const SIZE_REPORTER = `<script>(()=>{const post=()=>parent.postMessage({jsonrpc:"2.0",method:"ui/notifications/size-changed",params:{height:document.documentElement.scrollHeight}},"*");addEventListener("load",post);new ResizeObserver(post).observe(document.documentElement);})();</script>`;

/**
 * The `srcdoc` for a static preview of untrusted `html`: the CSP meta first, then the content as
 * is. The content is not parsed or rewritten here; isolation comes from the sandbox and the CSP.
 * A srcdoc document also inherits the embedding page's CSP, so it can only get stricter.
 */
export function isolatedDocument(html: string, policy: FramePolicy = {}): string {
  const csp = `<meta http-equiv="Content-Security-Policy" content="${escapeAttr(frameCsp(policy))}">`;
  const head = `<meta charset="utf-8"><meta name="referrer" content="no-referrer">${csp}<meta name="color-scheme" content="light dark">`;
  return `<!doctype html><html><head>${head}</head><body>${html}</body></html>`;
}

declare global {
  interface Window {
    /** Set by a native shell that serves the frame host on its own scheme (`tandem-frame://`). */
    __TANDEM_FRAME_HOST__?: string;
  }
}

/**
 * Where interactive content runs: a fixed "frame host" document served **with its own CSP
 * header** (scripts inline only, no network, `frame-ancestors` limited to the app), loaded
 * sandboxed without `allow-same-origin`. A srcdoc frame would inherit the app's strict CSP and
 * could not run the content's scripts, and relaxing the app's CSP is not an option.
 * - desktop/phone: the shell's `tandem-frame://` scheme (`window.__TANDEM_FRAME_HOST__`);
 * - web and guest web: `frame-host.html` next to the app, whose CSP header the CDN sets
 *   (`apps/guest-web/deploy/headers.json`).
 */
export function frameHostUrl(): string {
  if (typeof window !== "undefined" && window.__TANDEM_FRAME_HOST__) return window.__TANDEM_FRAME_HOST__;
  // The Tauri shells serve it on their `tandem-frame:` scheme (frame_host.rs): WebKit (macOS, iOS,
  // Linux) takes custom schemes as is; WebView2 and Android map them to http://<scheme>.localhost.
  if (typeof window !== "undefined" && "__TAURI_INTERNALS__" in window) {
    return /Windows|Android/.test(navigator.userAgent) ? "http://tandem-frame.localhost/frame-host.html" : "tandem-frame://localhost/frame-host.html";
  }
  // Next to the bundle (the guest web serves it under its versioned path, `/v/<version>/`).
  const base = typeof location !== "undefined" ? location.origin : "http://localhost";
  return new URL(`${import.meta.env.BASE_URL ?? "/"}frame-host.html`, base).href;
}

/**
 * Creates the iframe element for untrusted `html` (not yet attached). Static previews are a
 * srcdoc document; interactive ones load the frame host and receive the HTML by postMessage
 * once it says it is ready (from this frame's window only).
 */
export function createIsolatedFrame(html: string, policy: FramePolicy = {}, title = "Untrusted content", host: Window = window): HTMLIFrameElement {
  const tokens = sandboxTokens(policy);
  for (const t of tokens.split(/\s+/)) if (FORBIDDEN_SANDBOX.includes(t)) throw new Error(`sandbox token ${t} is not allowed`);
  const frame = document.createElement("iframe");
  frame.className = "isolated-frame";
  frame.title = title;
  // Set before the document so the very first one is already sandboxed.
  frame.setAttribute("sandbox", tokens);
  frame.setAttribute("csp", frameCsp(policy));
  frame.setAttribute("referrerpolicy", "no-referrer");
  frame.setAttribute("allow", "");
  frame.setAttribute("credentialless", "");
  if (!policy.scripts) {
    frame.srcdoc = isolatedDocument(html, policy);
    return frame;
  }
  const onReady = (ev: MessageEvent) => {
    if (ev.source === null || ev.source !== frame.contentWindow) return;
    const d = ev.data as { type?: unknown } | null;
    if (!d || d.type !== "tandem:ready") return;
    host.removeEventListener("message", onReady);
    frame.contentWindow?.postMessage({ type: "tandem:render", html: html + SIZE_REPORTER }, "*");
  };
  // `host` is the window the frame is attached in (the app's, or a tab it opened).
  host.addEventListener("message", onReady);
  frame.src = frameHostUrl();
  return frame;
}

/** What a frame may ask the host for. */
export interface HostHandlers {
  /** The frame's document height (interactive frames report it). */
  resize?(height: number): void;
  /** A link the content wants opened; the host confirms with the user before opening it. */
  openLink?(url: string): void;
}

/** Methods answered by `bindHost`; anything else gets JSON-RPC "method not found". */
export const HOST_METHODS = ["ui/notifications/size-changed", "ui/open-link", "ui/initialize"] as const;

const MAX_HEIGHT = 4000;

/**
 * Listens to `frame`'s postMessages (MCP Apps JSON-RPC 2.0 shape). Only messages whose
 * `source` is this frame's window are considered; requests outside `HOST_METHODS` are refused.
 * Returns the unsubscribe function.
 */
export function bindHost(frame: HTMLIFrameElement, handlers: HostHandlers, win: Window = window): () => void {
  const listener = (ev: MessageEvent) => {
    if (ev.source === null || ev.source !== frame.contentWindow) return;
    const msg = ev.data as { jsonrpc?: unknown; id?: unknown; method?: unknown; params?: unknown } | null;
    if (!msg || typeof msg !== "object" || msg.jsonrpc !== "2.0" || typeof msg.method !== "string") return;
    const reply = (body: Record<string, unknown>) => {
      if (msg.id === undefined) return;
      // The frame's origin is opaque ("null"); "*" is the only target that reaches it, and the
      // reply carries nothing but the frame's own request id and a fixed result.
      frame.contentWindow?.postMessage({ jsonrpc: "2.0", id: msg.id, ...body }, "*");
    };
    const params = (msg.params ?? {}) as Record<string, unknown>;
    switch (msg.method) {
      case "ui/notifications/size-changed": {
        const h = Number(params.height);
        if (Number.isFinite(h) && h > 0) handlers.resize?.(Math.min(MAX_HEIGHT, Math.ceil(h)));
        return;
      }
      case "ui/open-link": {
        const url = typeof params.url === "string" ? params.url : "";
        if (/^https?:\/\//i.test(url) && handlers.openLink) {
          handlers.openLink(url);
          reply({ result: {} });
        } else reply({ error: { code: -32602, message: "only http(s) links, after the user confirms" } });
        return;
      }
      case "ui/initialize":
        reply({ result: { protocolVersion: "2025-06-18", hostCapabilities: { openLinks: !!handlers.openLink }, hostContext: {} } });
        return;
      default:
        reply({ error: { code: -32601, message: "method not available to isolated content" } });
    }
  };
  win.addEventListener("message", listener);
  return () => win.removeEventListener("message", listener);
}

/**
 * Adds a "Preview" button after every ```html code block under `root` (agent HTML in the
 * transcript). The preview is a static isolated frame: no scripts, no network. Idempotent.
 */
export function enhanceHtmlPreviews(root: HTMLElement): void {
  for (const code of root.querySelectorAll<HTMLElement>("pre > code.language-html")) {
    const pre = code.parentElement!;
    if (pre.dataset.preview) continue;
    pre.dataset.preview = "1";
    const button = document.createElement("button");
    button.type = "button";
    button.className = "btn btn-ghost btn-sm html-preview-toggle";
    button.textContent = "Preview HTML";
    button.addEventListener("click", () => {
      const open = pre.nextElementSibling?.classList.contains("isolated-frame-wrap");
      if (open) {
        pre.nextElementSibling!.remove();
        button.textContent = "Preview HTML";
        return;
      }
      const wrap = document.createElement("div");
      wrap.className = "isolated-frame-wrap";
      wrap.appendChild(createIsolatedFrame(code.textContent ?? "", {}, "HTML preview (isolated)"));
      pre.after(wrap);
      button.textContent = "Hide preview";
    });
    pre.before(button);
  }
}
