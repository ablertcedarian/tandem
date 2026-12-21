import { execFileSync } from "node:child_process";
import { readFileSync, existsSync } from "node:fs";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { createServer as createHttpsServer } from "node:https";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { extname, join, normalize } from "node:path";
import { expect, type Page, test } from "@playwright/test";
import type { RpcOk } from "../../src/gen/proto";
import { RpcClient, type RunningDaemon, ROOT } from "../daemon";
import { daemon } from "../m3/support";

/**
 * Guest web (SPEC §10.7): the separate Vite build in apps/guest-web, served the way the CDN will
 * serve it (versioned path, `/j` pointer, the headers from deploy/headers.template.json with the
 * build's CSP), driven against the real e2e tandemd through the relay-session adapter
 * (`connectRelaySession` over `DevRelaySession`, the stand-in for the WASM transport). No CSP
 * violation, no request leaves the origin except the daemon socket, and owner features are not
 * in the bundle.
 */

const GUEST = join(ROOT, "apps/guest-web");
const VERSION = "e2e";
const DIST = join(GUEST, "dist", VERSION);
let server: Server;
let tlsServer: Server;
/** The same build over https (self-signed), for what an `https:` guest page may open. */
let tlsOrigin = "";

// One build and one server for the file.
test.describe.configure({ mode: "serial" });
let origin = "";

test.beforeAll(async () => {
  execFileSync(process.execPath, [join(ROOT, "apps/ui/node_modules/vite/bin/vite.js"), "build", "--config", "vite.config.ts", "--logLevel", "warn"], {
    cwd: GUEST,
    stdio: "inherit",
    env: { ...process.env, GUEST_VERSION: VERSION, VITE_GUEST_DEV: "1", GUEST_RELAY_ORIGIN: "ws://127.0.0.1:*" },
  });
  const manifest = JSON.parse(readFileSync(join(DIST, "hashes.json"), "utf8")) as { csp: string };
  const tpl = JSON.parse(readFileSync(join(GUEST, "deploy/headers.template.json"), "utf8")) as Record<string, Record<string, string>>;
  const fill = (h: Record<string, string>) => Object.fromEntries(Object.entries(h).map(([k, v]) => [k, v.replace("{{CSP}}", manifest.csp)]));
  const common = fill(tpl.common!);
  const app = fill(tpl.app!);
  const frameHost = fill(tpl.frameHost!);
  delete common["Strict-Transport-Security"]; // plain http on loopback
  const types: Record<string, string> = { ".js": "text/javascript", ".css": "text/css", ".html": "text/html; charset=utf-8", ".json": "application/json", ".wasm": "application/wasm" };
  const handler = (req: IncomingMessage, res: ServerResponse) => {
    const path = new URL(req.url ?? "/", "http://x").pathname;
    let file: string | null = null;
    let cache = tpl.cache!.pointer!;
    if (path.startsWith(`/v/${VERSION}/`)) {
      file = normalize(join(DIST, path.slice(`/v/${VERSION}/`.length)));
      if (!file.startsWith(DIST)) file = null;
      cache = tpl.cache!.versioned!;
    } else if (path === "/j" || path === "/" || path === "/index.html") file = join(DIST, "index.html");
    // SPA routes other than /j are not served by the bucket; the guest only lands on /j.
    if (!file || !existsSync(file)) {
      res.writeHead(404, common);
      return res.end("not found");
    }
    const isFrameHost = file.endsWith("frame-host.html");
    res.writeHead(200, { ...common, ...(isFrameHost ? frameHost : app), "Cache-Control": cache, "Content-Type": types[extname(file)] ?? "application/octet-stream" });
    res.end(readFileSync(file));
  };
  const certDir = mkdtempSync(join(tmpdir(), "guest-tls-"));
  execFileSync("openssl", ["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "1", "-subj", "/CN=127.0.0.1", "-keyout", join(certDir, "key.pem"), "-out", join(certDir, "cert.pem")], { stdio: "ignore" });
  const listen = (s: Server, scheme: string) =>
    new Promise<string>((resolve) =>
      s.listen(0, "127.0.0.1", () => {
        const a = s.address();
        resolve(`${scheme}://127.0.0.1:${typeof a === "object" && a ? a.port : 0}`);
      }),
    );
  server = createServer(handler);
  tlsServer = createHttpsServer({ key: readFileSync(join(certDir, "key.pem")), cert: readFileSync(join(certDir, "cert.pem")) }, handler) as unknown as Server;
  origin = await listen(server, "http");
  tlsOrigin = await listen(tlsServer, "https");
});

test.afterAll(async () => {
  await new Promise<void>((r) => server.close(() => r()));
  await new Promise<void>((r) => tlsServer.close(() => r()));
});

/** Whether this build ships the WASM transport (apps/ui scripts/build-wasm.mjs). */
const shipsWasm = () => existsSync(join(DIST, "wasm", "tandem_client_wasm.js"));

async function watch(page: Page): Promise<{ violations: () => Promise<string[]>; foreign: string[] }> {
  const foreign: string[] = [];
  page.on("request", (r) => {
    const u = new URL(r.url());
    if (u.origin !== origin && !(u.hostname === "127.0.0.1" && u.protocol === "ws:")) foreign.push(r.url());
  });
  await page.addInitScript(() => {
    const w = window as unknown as { __csp: string[] };
    w.__csp = [];
    document.addEventListener("securitypolicyviolation", (e) => w.__csp.push(`${e.violatedDirective} ${e.blockedURI}`));
  });
  return { violations: () => page.evaluate(() => (window as unknown as { __csp: string[] }).__csp), foreign };
}

test.describe("phone viewport", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true });

  test("guest web: strict CSP, relay-session adapter to a real daemon, guest feature set only", async ({ page }, info) => {
    const d = daemon();
    const c = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
    const title = `Guest ${info.project.name} ${Date.now()}`;
    const t = (await c.call({ type: "thread.create", project_id: null, title, selection: { harness: { kind: "acp", agent: "replay:ui-short" }, mode: "full-access", interaction: "default" } })) as Extract<RpcOk, { type: "thread" }>;
    const w = await watch(page);
    await page.goto(`${origin}/?devrelay=${encodeURIComponent(d.url)}&token=${encodeURIComponent(d.token)}`);
    await expect(page.getByTestId("env-state").first()).toContainText("connected", { timeout: 15_000 });
    expect(page.url()).not.toContain("token=");
    await expect(page.getByTestId("guest-about")).toHaveCount(0); // home shows the list once an env exists
    await page.getByTestId("phone-thread-list").locator(`[data-thread="${t.thread.thread_id}"]`).tap();
    const box = page.getByRole("textbox", { name: "Message" });
    await box.fill("Is the build green?");
    await box.press("Enter");
    await expect(page.locator(".phone-thread-main")).toContainText("Done: the build is green.", { timeout: 20_000 });
    // Owner-only features are not in this bundle: no model/mode sheet, no terminal, no share.
    await page.getByRole("button", { name: "Thread panels" }).tap();
    await expect(page.getByRole("menuitem", { name: "Model & mode" })).toHaveCount(0);
    await expect(page.getByRole("menuitem", { name: "Terminal" })).toHaveCount(0);
    await expect(page.getByRole("menuitem", { name: "Diff" })).toHaveCount(1);
    expect(await w.violations()).toEqual([]);
    expect(w.foreign).toEqual([]);
    c.close();
  });
});

test("guest web: invite landing keeps the secret out of the address bar", async ({ page, browserName }) => {
  const w = await watch(page);
  const payload = { v: 1, relay: "ws://127.0.0.1:1", d: "01KBGR4F01E40R2081040G2081", dk: "A".repeat(43), i: "01KBGR4F02E81840G2081040G2", s: "A".repeat(43), g: "grant.sig", n: "Ann's devbox", role: "viewer", exp: 4_000_000_000 };
  const frag = Buffer.from(JSON.stringify(payload)).toString("base64url");
  await page.goto(`${origin}/j#${frag}`);
  await expect(page.getByRole("heading", { name: "Join or pair" })).toBeVisible();
  await expect(page.getByText("Ann's devbox")).toBeVisible();
  expect(page.url()).not.toContain("#");
  await page.getByLabel("Your name (shown to the owner)").fill("Guest Gail");
  await page.getByRole("button", { name: "Join" }).click();
  if (shipsWasm()) {
    // The transport dials the relay the link names (a closed loopback port the test build's
    // CSP allows), fails, and keeps retrying with Cancel on screen.
    await expect(page.getByRole("button", { name: "Cancel" })).toBeVisible({ timeout: 20_000 });
    await expect(page.locator("main")).toContainText("Connecting to Ann's devbox…");
    // Chromium reports the refused socket at once ("relay closed (1006) (retrying)"); WebKit
    // leaves it pending, so there the page just keeps connecting. The status line is
    // re-rendered on every attempt: poll the page text, not one node.
    if (browserName === "chromium") {
      await expect.poll(() => page.locator("main").innerText(), { timeout: 20_000 }).toMatch(/closed \(\d+\) \(retrying\)/);
    }
    await expect(page.getByRole("alert").filter({ hasText: "cannot reach remote daemons" })).toHaveCount(0);
  } else {
    // TANDEM_E2E_SKIP_WASM=1: it says it cannot reach remote daemons instead of failing silently.
    await expect(page.getByRole("alert").filter({ hasText: "cannot reach remote daemons" })).toBeVisible({ timeout: 20_000 });
  }
  await page.waitForTimeout(2_000); // let the transport try, so a blocked connection would show below
  expect(await w.violations()).toEqual([]);
  expect(w.foreign).toEqual([]);
  const csp = (await page.request.get(`${origin}/j`)).headers()["content-security-policy"] ?? "";
  expect(csp).toContain("default-src 'none'");
  expect(csp).toContain("frame-ancestors 'none'");
  expect(csp).toContain("script-src 'self' 'wasm-unsafe-eval';");
});

test.describe("https page", () => {
  test.use({ ignoreHTTPSErrors: true });

  test("guest web: a relay-less invite with only ws:// direct routes says no route this page can open", async ({ page }) => {
    test.skip(!shipsWasm(), "needs the WASM transport (TANDEM_E2E_SKIP_WASM=1)");
    const payload = {
      v: 1,
      relay: "",
      d: "01KBGR4F01E40R2081040G2081",
      dk: "A".repeat(43),
      i: "01KBGR4F02E81840G2081040G2",
      s: "A".repeat(43),
      g: "grant.sig",
      n: "Ann's devbox",
      role: "viewer",
      exp: 4_000_000_000,
      r: [
        { kind: "direct", via: "lan", url: "ws://192.0.2.10:47821" },
        { kind: "direct", via: "tailscale", url: "ws://100.64.9.9:47821" },
      ],
    };
    const frag = Buffer.from(JSON.stringify(payload)).toString("base64url");
    await page.goto(`${tlsOrigin}/j#${frag}`);
    await expect(page.getByRole("heading", { name: "Join or pair" })).toBeVisible();
    await page.getByLabel("Your name (shown to the owner)").fill("Guest Gail");
    await page.getByRole("button", { name: "Join" }).click();
    // Mixed-content rules forbid ws:// from an https page: the transport opens nothing and says so.
    await expect(page.getByText(/no route this page can open/).first()).toBeVisible({ timeout: 20_000 });
    await expect(page.getByRole("button", { name: "Cancel" })).toBeVisible();
  });
});

test("guest web: published hashes match the build", () => {
  const out = execFileSync(process.execPath, [join(GUEST, "scripts/verify-hashes.mjs"), DIST], { encoding: "utf8" });
  expect(out).toContain("match hashes.json");
});
