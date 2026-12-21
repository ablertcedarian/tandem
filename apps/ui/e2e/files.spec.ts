import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test } from "@playwright/test";
import { type Daemon, ensureDaemonBuilt, makeRepo, openThread, projectThread, RpcClient, startDaemon } from "./daemon";

/**
 * The Files pane against a real `tandemd`: `file.read` confined to the thread's checkout,
 * markdown rendered with a raw toggle, relative links followed inside the pane, HTML only in a
 * script-less isolated frame, and escapes refused.
 */

test.describe.configure({ mode: "serial" });

let daemon: Daemon;
let rpc: RpcClient;
let threadId: string;
let scratch: string;

test.beforeAll(async () => {
  test.setTimeout(600_000);
  ensureDaemonBuilt();
  scratch = mkdtempSync(join(tmpdir(), "tandem-e2e-files-"));
  const repo = makeRepo(scratch);
  writeFileSync(join(repo, "PLAN.md"), "# The plan\n\n- [x] read files\n\nSee [the readme](./README.md).\n");
  writeFileSync(join(repo, "report.html"), "<h1 id=h>Report</h1><script>document.getElementById('h').textContent='ran'</script>");
  writeFileSync(join(scratch, "secret.txt"), "outside\n");
  daemon = await startDaemon();
  rpc = new RpcClient(daemon);
  threadId = await projectThread(rpc, repo, "Files");
});

test.afterAll(async () => {
  rpc?.close();
  await daemon?.stop();
  if (scratch) rmSync(scratch, { recursive: true, force: true });
});

test("opens markdown rendered and raw, follows relative links, isolates HTML, refuses escapes", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await openThread(page, daemon, threadId);
  await page.getByRole("button", { name: "Files", exact: true }).click();
  const panel = page.locator(".files-panel");
  const path = panel.getByLabel("File path");

  await path.fill("PLAN.md");
  await path.press("Enter");
  await expect(panel.locator(".files-md h1")).toHaveText("The plan");
  await panel.getByRole("tab", { name: "Raw" }).click();
  await expect(panel.locator(".files-text")).toContainText("# The plan");
  await panel.getByRole("tab", { name: "Rendered" }).click();

  await panel.getByRole("link", { name: "the readme" }).click();
  await expect(panel.locator(".files-name")).toHaveText("README.md");
  await expect(panel.locator(".files-md h1")).toHaveText("demo");

  await path.fill("report.html");
  await path.press("Enter");
  const frame = panel.locator("iframe.isolated-frame");
  await expect(frame).toHaveAttribute("sandbox", "");
  await expect(frame.contentFrame().locator("h1")).toHaveText("Report");

  await path.fill("../secret.txt");
  await path.press("Enter");
  await expect(panel).toContainText("outside the thread's directory");
});
