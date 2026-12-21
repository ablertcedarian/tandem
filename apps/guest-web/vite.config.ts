import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { Plugin, UserConfig } from "vite";

/**
 * Guest web build (SPEC §10.7, `docs/M5-INTERFACES.md` §10): the invite-join and viewer/driver
 * subset of apps/ui as a static site for a versioned, immutable bucket path behind a CDN.
 *
 * - Assets are emitted under `dist/<version>/` with `base = /v/<version>/`; `deploy/publish.sh`
 *   uploads that directory once (never overwritten) and points `/j` at its `index.html`.
 * - Strict CSP: `default-src 'none'`, scripts from this origin only (plus `wasm-unsafe-eval` for
 *   the relay transport), `connect-src` the relay only, no third-party anything. The same policy
 *   is in a `<meta>` (defence in depth) and in `deploy/headers.json` for the CDN, which adds
 *   `frame-ancestors 'none'` (not allowed in a meta policy).
 * - Content hashes: `hashes.json` lists SHA-256 and SRI (sha384) of every file; the entry script
 *   and stylesheet carry `integrity`. `scripts/verify-hashes.mjs` re-checks a deployed copy.
 *
 * Built with apps/ui's toolchain: this file imports vite-plugin-solid from apps/ui/node_modules.
 */

const here = dirname(fileURLToPath(import.meta.url));
const ui = resolve(here, "../ui");
const uiModules = join(ui, "node_modules");

function version(): string {
  if (process.env.GUEST_VERSION) return process.env.GUEST_VERSION;
  const pkg = JSON.parse(readFileSync(join(here, "package.json"), "utf8")) as { version: string };
  let sha = "dev";
  try {
    sha = execFileSync("git", ["rev-parse", "--short=12", "HEAD"], { cwd: here, encoding: "utf8" }).trim();
  } catch {
    // Not a git checkout: the version alone.
  }
  return `${pkg.version}-${sha}`;
}

/** The relay origin(s) the page may connect to: `GUEST_RELAY_ORIGIN` (comma-separated wss:// origins). */
function connectSrc(): string {
  const relay = (process.env.GUEST_RELAY_ORIGIN ?? "wss://relay.tandem.invalid").split(",").map((s) => s.trim()).filter(Boolean);
  for (const r of relay) if (!/^wss:\/\/[a-z0-9.-]+(:\d+)?$/i.test(r) && !/^ws:\/\/127\.0\.0\.1:\*$/.test(r)) throw new Error(`GUEST_RELAY_ORIGIN: ${r} is not a wss:// origin`);
  return relay.join(" ");
}

export function guestCsp(): string {
  return [
    "default-src 'none'",
    "script-src 'self' 'wasm-unsafe-eval'",
    "style-src 'self'",
    // Solid writes `style` attributes for positions and sizes (virtual lists); attributes cannot run script.
    "style-src-attr 'unsafe-inline'",
    "img-src 'self' data: blob:",
    "font-src 'self'",
    `connect-src 'self' ${connectSrc()}`,
    "worker-src 'self'",
    // The isolated frames: about:srcdoc previews and the frame host next to the bundle.
    "frame-src 'self'",
    "child-src 'self'",
    "manifest-src 'self'",
    "media-src 'self' blob:",
    "object-src 'none'",
    "base-uri 'none'",
    "form-action 'none'",
  ].join("; ");
}

function sri(buf: Buffer): string {
  return `sha384-${createHash("sha384").update(buf).digest("base64")}`;
}

function walk(dir: string): string[] {
  return readdirSync(dir).flatMap((n) => {
    const p = join(dir, n);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });
}

/** CSP into index.html; after the bundle is written: SRI on the entry tags, then hashes.json. */
function guestPlugin(ver: string, outDir: string): Plugin {
  return {
    name: "tandem-guest",
    transformIndexHtml: {
      order: "pre",
      handler: (html) => html.replace("%TANDEM_CSP%", guestCsp()),
    },
    closeBundle() {
      const indexPath = join(outDir, "index.html");
      let html = readFileSync(indexPath, "utf8");
      const base = `/v/${ver}/`;
      html = html.replace(/<(script|link)([^>]*?)(src|href)="([^"]+)"([^>]*)>/g, (all, tag: string, pre: string, attr: string, url: string, post: string) => {
        if (!url.startsWith(base) || /integrity=/.test(all)) return all;
        if (tag === "link" && !/rel="(stylesheet|modulepreload)"/.test(all)) return all;
        const file = join(outDir, url.slice(base.length));
        return `<${tag}${pre}${attr}="${url}" integrity="${sri(readFileSync(file))}"${post}>`;
      });
      writeFileSync(indexPath, html);
      const files: Record<string, { sha256: string; sri: string; bytes: number }> = {};
      for (const f of walk(outDir).sort()) {
        const rel = relative(outDir, f).split("\\").join("/");
        if (rel === "hashes.json") continue;
        const buf = readFileSync(f);
        files[rel] = { sha256: createHash("sha256").update(buf).digest("hex"), sri: sri(buf), bytes: buf.length };
      }
      const manifest = { version: ver, base, csp: guestCsp(), files };
      writeFileSync(join(outDir, "hashes.json"), `${JSON.stringify(manifest, null, 1)}\n`);
    },
  };
}

export default async (): Promise<UserConfig> => {
  const solid = (await import(join(uiModules, "vite-plugin-solid/dist/esm/index.mjs"))).default as () => Plugin;
  const ver = version();
  const outDir = resolve(here, "dist", ver);
  return {
    root: here,
    base: `/v/${ver}/`,
    publicDir: join(ui, "public"),
    plugins: [solid(), guestPlugin(ver, outDir)],
    resolve: {
      alias: [
        { find: /^solid-js(\/.*)?$/, replacement: `${join(uiModules, "solid-js")}$1` },
        { find: /^@solidjs\/router$/, replacement: join(uiModules, "@solidjs/router") },
      ],
      dedupe: ["solid-js"],
    },
    define: {
      "import.meta.env.VITE_GUEST_VERSION": JSON.stringify(ver),
    },
    worker: { format: "es" },
    build: {
      target: "es2022",
      outDir,
      emptyOutDir: true,
      sourcemap: false,
      // No inlined assets: every byte is a file listed in hashes.json, and CSP needs no data: scripts.
      assetsInlineLimit: 0,
      modulePreload: { polyfill: false },
    },
    server: { port: 5183, strictPort: true, fs: { allow: [here, ui] } },
  };
};
