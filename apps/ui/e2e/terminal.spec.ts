import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, type Page, test } from "@playwright/test";
import { type Daemon, ensureDaemonBuilt, makeRepo, openThread, projectThread, RpcClient, screenshotDir, startDaemon } from "./daemon";

/**
 * The terminal drawer against a real `tandemd` (SPEC §8): a daemon PTY rendered by xterm.js,
 * shared live between two pages, surviving a reload through the daemon's screen snapshot, and a
 * dev server's port detected from /proc and offered as a link.
 */

test.describe.configure({ mode: "serial" });

let daemon: Daemon;
let rpc: RpcClient;
let threadId: string;
let scratch: string;

test.beforeAll(async () => {
  test.setTimeout(600_000);
  ensureDaemonBuilt();
  scratch = mkdtempSync(join(tmpdir(), "tandem-e2e-repo-"));
  const repo = makeRepo(scratch);
  daemon = await startDaemon();
  rpc = new RpcClient(daemon);
  threadId = await projectThread(rpc, repo, "Terminal");
});

test.afterAll(async () => {
  rpc?.close();
  await daemon?.stop();
  if (scratch) rmSync(scratch, { recursive: true, force: true });
});

/** The screen text of the drawer's active terminal, through xterm's buffer. */
async function screen(page: Page): Promise<string> {
  return page.evaluate(() => {
    const host = document.querySelector(".terminal-pane:not(.hidden) .terminal-host") as HTMLElement | null;
    const id = host?.dataset.pty;
    return id ? (window.__tandemTerminals?.[id]?.text() ?? "") : "";
  });
}

/** The drawer's tab strip (the composer has Write/Preview tabs of its own since M3). */
const terminals = (page: Page) => page.getByRole("tablist", { name: "Terminals" });

async function openDrawer(page: Page) {
  await openThread(page, daemon, threadId);
  await page.getByRole("button", { name: "Terminal", exact: true }).click();
  await expect(page.locator(".terminal-host")).toHaveCount(1);
}

async function typeLine(page: Page, line: string) {
  await page.locator(".terminal-pane:not(.hidden) .terminal-host").click();
  await page.keyboard.type(line);
  await page.keyboard.press("Enter");
}

test("shared, reattachable terminal with port detection", async ({ browser }, info) => {
  test.setTimeout(120_000);
  const a = await browser.newPage({ viewport: { width: 1280, height: 860 } });
  await openDrawer(a);

  // The first visit opened a daemon terminal; shell arithmetic proves a real shell ran it.
  await typeLine(a, "echo hello-$((6*7))");
  await expect.poll(() => screen(a), { timeout: 20_000 }).toMatch(/^hello-42$/m);
  if (info.project.name === "chromium") {
    expect(await a.evaluate(() => Object.values(window.__tandemTerminals ?? {})[0]?.renderer)).toBe("webgl");
  }

  // A second client attaches to the same terminal: the snapshot brings the earlier output.
  const b = await browser.newPage({ viewport: { width: 1280, height: 860 } });
  await openDrawer(b);
  await expect(terminals(b).getByRole("tab")).toHaveCount(1);
  await expect.poll(() => screen(b), { timeout: 20_000 }).toMatch(/^hello-42$/m);

  // Typing in one shows in both.
  await typeLine(b, "echo from-$((100+23))");
  await expect.poll(() => screen(b), { timeout: 20_000 }).toMatch(/^from-123$/m);
  await expect.poll(() => screen(a), { timeout: 20_000 }).toMatch(/^from-123$/m);

  // Reload: the terminal is still running in the daemon and comes back with its screen.
  await a.reload();
  await a.getByRole("button", { name: "Terminal", exact: true }).click();
  await expect.poll(() => screen(a), { timeout: 20_000 }).toMatch(/^from-123$/m);
  await expect(terminals(a).getByRole("tab")).toHaveCount(1);

  // A dev server: the daemon finds its listening port and both pages offer it.
  await typeLine(a, "python3 -m http.server 0 --bind 127.0.0.1");
  const port = a.locator(".terminal-port");
  await expect(port).toHaveCount(1, { timeout: 20_000 });
  const text = (await port.innerText()).trim();
  const n = Number(/:(\d+)/.exec(text)?.[1]);
  expect(n).toBeGreaterThan(0);
  await expect(port).toHaveAttribute("href", `http://localhost:${n}`);
  await expect(b.locator(".terminal-port")).toContainText(`:${n}`);
  await expect.poll(() => screen(a), { timeout: 20_000 }).toContain(`port ${n}`);
  if (info.project.name === "chromium") await a.screenshot({ path: join(screenshotDir, "terminal-drawer.png") });

  // Clicking the chip opens the server where this browser reaches the daemon (the dev
  // WebSocket's host here; a forwarded local port over ssh), and the page answers.
  const [popup] = await Promise.all([a.waitForEvent("popup"), port.click()]);
  await popup.waitForLoadState();
  expect(popup.url()).toBe(`http://127.0.0.1:${n}/`);
  await expect(popup.locator("body")).toContainText("Directory listing");
  await popup.close();

  // Stopping the server withdraws the port.
  await a.locator(".terminal-pane:not(.hidden) .terminal-host").click();
  await a.keyboard.press("Control+C");
  await expect(port).toHaveCount(0, { timeout: 20_000 });

  // Closing the tab ends the terminal for everyone.
  await terminals(a).getByRole("button", { name: /^Close / }).click();
  await expect.poll(async () => {
    const ok = await rpc.call({ type: "pty.list" });
    return ok.type === "ptys" ? ok.ptys.filter((p) => !p.exit).length : -1;
  }).toBe(0);
  await a.close();
  await b.close();
});
