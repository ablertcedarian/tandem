// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";
import { bindHost, createIsolatedFrame, FORBIDDEN_SANDBOX, frameCsp, frameHostUrl, isolatedDocument, sandboxTokens } from "./frame";

describe("isolated frames", () => {
  it("never grants same-origin, top navigation, popups escape, forms or modals", () => {
    for (const scripts of [false, true]) {
      const tokens = sandboxTokens({ scripts }).split(/\s+/).filter(Boolean);
      for (const t of tokens) expect(FORBIDDEN_SANDBOX).not.toContain(t);
      expect(tokens).not.toContain("allow-same-origin");
    }
  });

  it("static previews have no scripts and no network", () => {
    const csp = frameCsp();
    expect(csp).toContain("script-src 'none'");
    expect(csp).toContain("connect-src 'none'");
    expect(csp).toContain("default-src 'none'");
    expect(csp).toContain("form-action 'none'");
    expect(csp).toContain("base-uri 'none'");
    expect(csp).not.toMatch(/https?:/);
  });

  it("puts the CSP before any content", () => {
    const doc = isolatedDocument('<meta http-equiv="Content-Security-Policy" content="default-src *"><script>x</script>');
    const first = doc.indexOf("Content-Security-Policy");
    expect(doc.slice(first - 40, first)).toContain("<meta");
    expect(doc.indexOf("default-src 'none'")).toBeLessThan(doc.indexOf("default-src *"));
  });

  it("static frames are srcdoc with an empty sandbox; interactive ones load the frame host", () => {
    const f = createIsolatedFrame("<b>x</b>");
    expect(f.getAttribute("sandbox")).toBe("");
    expect(f.srcdoc).toContain("<b>x</b>");
    expect(f.getAttribute("referrerpolicy")).toBe("no-referrer");
    const g = createIsolatedFrame("<b>y</b>", { scripts: true });
    expect(g.getAttribute("sandbox")).toBe("allow-scripts");
    expect(g.src).toMatch(/frame-host\.html$/);
    expect(g.srcdoc).toBe("");
  });

  it("answers only its own frame, and only allowlisted methods", () => {
    const frame = createIsolatedFrame("x", { scripts: true });
    document.body.appendChild(frame);
    const resize = vi.fn();
    const openLink = vi.fn();
    const post = vi.fn();
    Object.defineProperty(frame, "contentWindow", { value: { postMessage: post } });
    const off = bindHost(frame, { resize, openLink });
    const send = (data: unknown, source: unknown = frame.contentWindow) => window.dispatchEvent(new MessageEvent("message", { data, source: source as Window }));
    send({ jsonrpc: "2.0", method: "ui/notifications/size-changed", params: { height: 321 } });
    expect(resize).toHaveBeenCalledWith(321);
    send({ jsonrpc: "2.0", method: "ui/notifications/size-changed", params: { height: 5 } }, window);
    expect(resize).toHaveBeenCalledTimes(1);
    send({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "shell" } });
    expect(post).toHaveBeenLastCalledWith({ jsonrpc: "2.0", id: 1, error: { code: -32601, message: "method not available to isolated content" } }, "*");
    send({ jsonrpc: "2.0", id: 2, method: "ui/open-link", params: { url: "javascript:alert(1)" } });
    expect(openLink).not.toHaveBeenCalled();
    send({ jsonrpc: "2.0", id: 3, method: "ui/open-link", params: { url: "https://example.com" } });
    expect(openLink).toHaveBeenCalledWith("https://example.com");
    off();
  });
});

describe("frame host location", () => {
  it("is next to the bundle on the web and the tandem-frame scheme in the shells", () => {
    expect(frameHostUrl()).toBe(`${location.origin}/frame-host.html`);
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    try {
      expect(frameHostUrl()).toBe("tandem-frame://localhost/frame-host.html");
    } finally {
      delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
    }
  });
});
