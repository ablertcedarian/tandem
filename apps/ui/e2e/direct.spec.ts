import { mkdtempSync, rmSync } from "node:fs";
import { type AddressInfo, createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type BrowserContext, expect, type Page, test } from "@playwright/test";
import { type Daemon, makeRepo, projectThread, repoRoot, RpcClient, startDaemon } from "./daemon";

/**
 * Direct connections end to end (SPEC §10.1a, `docs/M5-INTERFACES.md` §15): a real
 * `tandemd serve` whose direct listener is turned on from Settings › Network access, and a
 * phone-sized browser that pairs over it with the WASM transport (`crates/tandem-client-wasm`:
 * WebSocket to the daemon itself, the relay's client protocol, Noise_IKpsk2), no relay at all.
 *
 * The owner binds two addresses (127.0.0.1 and 127.0.0.2: route 1 and route 2), pairs the
 * phone by link (the QR's text) with the SAS typed on the owner window, the phone streams a
 * turn and approves a command; then the owner turns route 1 off (the daemon closes the sessions
 * it carried), the phone falls back to route 2 by itself, and a prompt sent across the switch
 * is delivered exactly once (offline queue, op_id). Finally the phone adds its own route at the
 * top ("Add route"): a dead one, which the connection skips.
 *
 * Runs in Chromium and WebKit. Needs the WASM transport in the build (scripts/build-wasm.mjs,
 * run by the web server command); TANDEM_E2E_SKIP_WASM=1 skips this file.
 */

const FIXTURE = join(repoRoot, "fixtures/ui/ui-direct.json");
const PHONE = {
  viewport: { width: 390, height: 844 },
  deviceScaleFactor: 3,
  hasTouch: true,
  userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1",
};

async function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const s = createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => {
      const port = (s.address() as AddressInfo).port;
      s.close(() => resolve(port));
    });
  });
}

let d: Daemon;
let owner: RpcClient;
let work: string;

test.describe.configure({ mode: "serial" });

test.beforeAll(async ({ baseURL }) => {
  const r = await fetch(`${baseURL}/wasm/tandem_client_wasm.js`, { method: "HEAD" }).catch(() => null);
  const shipped = !!r?.ok && (r.headers.get("content-type") ?? "").includes("javascript");
  if (!shipped && process.env.TANDEM_E2E_SKIP_WASM === "1") return;
  if (!shipped) throw new Error("the build has no WASM transport: scripts/build-wasm.mjs did not run (see its notes)");
  d = await startDaemon(["--direct-from-settings", "--replay-speed", "1", "--fixture", FIXTURE]);
  owner = new RpcClient(d);
  work = mkdtempSync(join(tmpdir(), "tandem-direct-"));
});

test.afterAll(async () => {
  owner?.close();
  await d?.stop();
  if (work) rmSync(work, { recursive: true, force: true });
});

/** Saves the "Other addresses" field of Network access (Tailscale and LAN unticked). */
async function listenOn(page: Page, addrs: string): Promise<void> {
  const net = page.getByTestId("network-access");
  const ts = net.getByTestId("bind-tailscale");
  if (await ts.isChecked()) await ts.uncheck();
  const lan = net.getByTestId("bind-lan");
  if (await lan.isChecked()) await lan.uncheck();
  await net.getByTestId("bind-custom").fill(addrs);
  await net.getByTestId("bind-save").click();
  await expect(net.getByTestId("bind-save")).toBeDisabled();
}

test("phone pairs over the direct listener, streams, approves, and falls back from route 1 to route 2", async ({ browser, browserName }, info) => {
  test.skip(!d, "TANDEM_E2E_SKIP_WASM=1: no WASM transport in this build");
  test.setTimeout(240_000);
  const threadId = await projectThread(owner, makeRepo(mkdtempSync(join(work, `${browserName}-`))), `Direct ${browserName}`, "replay:ui-direct");
  const port = await freePort();
  const route1 = `ws://127.0.0.1:${port}`;
  const route2 = `ws://127.0.0.2:${port}`;

  // ---- Owner: Settings › Network access. Off by default; choose interfaces and port, turn on.
  const ownerCtx: BrowserContext = await browser.newContext();
  const op = await ownerCtx.newPage();
  await op.goto(d.uiPath("/settings/network"));
  const net = op.getByTestId("network-access");
  await expect(net).toBeVisible({ timeout: 20_000 });
  await expect(net.getByTestId("direct-toggle")).not.toBeChecked();
  await expect(net.getByTestId("network-routes")).toContainText("None");
  await listenOn(op, "127.0.0.1, 127.0.0.2");
  await net.getByTestId("direct-port").fill(String(port));
  await net.getByRole("button", { name: "Save port" }).click();
  await net.getByTestId("direct-toggle").check();
  const routes = net.getByTestId("network-routes");
  await expect(routes.locator(`[data-route="${route1}"]`)).toBeVisible({ timeout: 20_000 });
  await expect(routes.locator(`[data-route="${route2}"]`)).toBeVisible();
  await expect(net.getByTestId("network-status")).toContainText(`127.0.0.1:${port}`);
  // Reachability from this window (the browser opens the route's WebSocket and closes it).
  await routes.locator(`[data-route="${route1}"]`).getByTestId("route-test").click();
  await expect(routes.locator(`[data-route="${route1}"]`).getByTestId("route-reach")).toHaveText("reachable from here");

  // ---- Owner: pair a device. The QR (and its link) carries both routes.
  await op.goto("/settings/devices");
  await op.getByLabel("Device name (optional)").fill("Test iPhone");
  await op.getByTestId("pair-start").click();
  await expect(op.getByTestId("pairing-qr")).toBeVisible();
  const link = await op.getByTestId("pairing-link").inputValue();
  expect(link).toMatch(/^tandem:\/\/pair#/);
  const qrRoutes = op.getByTestId("pairing-routes");
  await expect(qrRoutes.locator("[data-route]")).toHaveCount(2);
  await expect(qrRoutes.locator("[data-route]").first()).toHaveAttribute("data-route", route1);
  // Both are loopback here, so the page says a phone could not use them.
  await expect(op.getByTestId("pairing-local-only")).toBeVisible();

  // ---- Phone: paste the link (what the QR scanner fills in), pair with the SAS.
  const phoneCtx = await browser.newContext(PHONE);
  const pp = await phoneCtx.newPage();
  if (process.env.E2E_DEBUG) pp.on("console", (m) => console.log(`[phone] ${m.type()} ${m.text()}`));
  await pp.goto("/join?layout=phone");
  await pp.locator("#join-link").fill(link);
  await expect(pp.getByTestId("join-routes").locator("[data-route]")).toHaveCount(2);
  await pp.getByRole("button", { name: "Pair", exact: true }).click();
  const sasEl = pp.getByTestId("join-sas");
  await expect(sasEl).toHaveText(/^[0-9A-Z]{6}$/, { timeout: 30_000 });
  const sas = (await sasEl.textContent())!.trim();
  await expect(op.getByTestId("sas-prompt")).toContainText("wants to become one of your devices", { timeout: 20_000 });
  await op.getByTestId("sas-input").fill(sas);
  await op.getByTestId("sas-confirm").click();
  await expect(op.getByTestId("pairing-result")).toContainText("Paired");
  await expect(pp.getByTestId("join-progress")).toHaveAttribute("data-phase", "joined", { timeout: 30_000 });
  await pp.getByRole("button", { name: "Open" }).click();

  // The enrolled phone reconnects with its device key over route 1 (first in priority).
  const envRow = pp.locator(".phone-env").first();
  await expect(envRow.getByTestId("env-state")).toHaveText("connected", { timeout: 30_000 });
  await expect(envRow.getByTestId("env-route")).toHaveAttribute("data-route", route1);
  await expect(envRow.getByTestId("env-route")).toContainText("This machine");

  // ---- Stream a turn and approve its command, from the phone.
  const list = pp.getByTestId("phone-thread-list");
  await list.locator(`[data-thread="${threadId}"]`).click();
  const box = pp.getByRole("textbox", { name: "Message" });
  await box.fill("Run the tests");
  await box.press("Enter");
  await expect(pp.locator(".phone-thread-main")).toContainText("Streaming over the direct route: checking the tests first.", { timeout: 30_000 });
  const dock = pp.getByRole("region", { name: "Waiting for you" });
  const cmd = dock.locator('[data-kind="command"]');
  await expect(cmd).toContainText("Run `cargo test`?", { timeout: 20_000 });
  await cmd.getByRole("button", { name: "Yes", exact: true }).click();
  await expect(pp.locator(".phone-thread-main")).toContainText("Approved and green.", { timeout: 20_000 });
  if (browserName === "chromium") await pp.screenshot({ path: info.outputPath("direct-phone-turn.png") });

  // ---- Route 1 dies: the owner turns 127.0.0.1 off; the daemon closes the sessions it carried.
  await op.goto("/settings/network");
  await expect(op.getByTestId("network-access")).toBeVisible({ timeout: 20_000 });
  await listenOn(op, "127.0.0.2");
  await expect(op.getByTestId("network-routes").locator(`[data-route="${route1}"]`)).toHaveCount(0, { timeout: 20_000 });
  // A prompt sent across the switch: queued while down, re-sent once by op_id after.
  await box.fill("Second prompt");
  await box.press("Enter");
  await pp.getByRole("button", { name: "Back to threads" }).click();
  await expect(envRow.getByTestId("env-state")).toHaveText("connected", { timeout: 45_000 });
  await expect(envRow.getByTestId("env-route")).toHaveAttribute("data-route", route2, { timeout: 45_000 });
  await list.locator(`[data-thread="${threadId}"]`).click();
  await expect(pp.locator(".phone-thread-main")).toContainText("Second turn arrived once.", { timeout: 30_000 });
  await expect(pp.locator('.item-user_message:has-text("Second prompt")')).toHaveCount(1);
  // The daemon's own record agrees: one user message per prompt.
  const history = JSON.stringify(await owner.call({ type: "thread.history", thread_id: threadId, before_ordinal: 1_000_000, limit: 500 }));
  expect(history.split('"Second prompt"').length - 1).toBe(1);

  // ---- The phone's own routes: Settings › Environments shows the route in use and lets the
  // user add one at the top. A dead one is skipped; the connection stays on route 2.
  await pp.goto("/settings/environments");
  const row = pp.locator(".env-row").first();
  await expect(row.getByTestId("env-route")).toContainText(`127.0.0.2:${port}`, { timeout: 20_000 });
  await row.getByTestId("env-routes").click();
  const editor = row.getByTestId("route-editor");
  await expect(editor.locator(`[data-route="${route2}"]`)).toHaveAttribute("data-active", "yes");
  await editor.getByTestId("route-add-url").fill("ws://127.0.0.3:1");
  await editor.getByTestId("route-add").click();
  await expect(editor.locator("[data-route]").first()).toHaveAttribute("data-route", "ws://127.0.0.3:1");
  await expect(row.getByTestId("env-route")).toContainText(`127.0.0.2:${port}`, { timeout: 30_000 });
  await expect(editor.locator(`[data-route="${route2}"]`)).toHaveAttribute("data-active", "yes");

  await phoneCtx.close();
  await ownerCtx.close();
});
