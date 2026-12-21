import type { Connect, Plugin } from "vite";

/**
 * Serves `/frame-host.html` with its own CSP header in `vite` dev and preview, as the daemon's
 * web server (crates/tandemd/src/direct/web.rs), the desktop's `tandem-frame:` scheme and the
 * guest web's CDN do (SPEC §10.7). Chromium enforces the frame's `csp` attribute only against a
 * response whose policy covers it, so without the header interactive frames do not load.
 */
export const FRAME_HOST_CSP =
  "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; " +
  "media-src data: blob:; connect-src 'none'; frame-src 'none'; worker-src 'none'; object-src 'none'; form-action 'none'; " +
  "base-uri 'none'; frame-ancestors 'self'";

export function frameHost(): Plugin {
  // Returns nothing: a function returned from these hooks would run as a post-middleware hook.
  const use = (server: { middlewares: Connect.Server }): void => {
    server.middlewares.use((req, res, next) => {
      if (req.url?.split("?")[0]?.endsWith("/frame-host.html")) res.setHeader("Content-Security-Policy", FRAME_HOST_CSP);
      next();
    });
  };
  return { name: "tandem-frame-host", configureServer: use, configurePreviewServer: use };
}
