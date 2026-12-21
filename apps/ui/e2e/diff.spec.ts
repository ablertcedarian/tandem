import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test } from "@playwright/test";
import { type Daemon, ensureDaemonBuilt, makeRepo, openThread, projectThread, RpcClient, screenshotDir, slowTurnFixture, startDaemon } from "./daemon";

/**
 * The diff pane against a real `tandemd` and a real repository (SPEC §8): daemon-computed
 * hunks, worker highlighting, virtualization of a 5,000-line file, and a line comment that
 * becomes a composer chip.
 */

test.describe.configure({ mode: "serial" });

let daemon: Daemon;
let rpc: RpcClient;
let threadId: string;
let turnThreadId: string;
let turnRepo: string;
let scratch: string;

test.beforeAll(async () => {
  test.setTimeout(600_000);
  ensureDaemonBuilt();
  scratch = mkdtempSync(join(tmpdir(), "tandem-e2e-repo-"));
  const repo = makeRepo(scratch);
  mkdirSync(join(scratch, "turn"));
  turnRepo = makeRepo(join(scratch, "turn"));
  // The replay turn stays open long enough for the test to edit a file mid-turn.
  daemon = await startDaemon(["--fixture", slowTurnFixture(scratch, 3000)]);
  rpc = new RpcClient(daemon);
  threadId = await projectThread(rpc, repo, "Diff review");
  turnThreadId = await projectThread(rpc, turnRepo, "Turn diff", "replay:slow-turn");
});

test.afterAll(async () => {
  rpc?.close();
  await daemon?.stop();
  if (scratch) rmSync(scratch, { recursive: true, force: true });
});

test("uncommitted and branch diffs, highlighted and virtualized; comments become chips", async ({ page }, info) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await openThread(page, daemon, threadId);
  await page.getByRole("button", { name: "Diff", exact: true }).click();
  const panel = page.locator(".diff-panel");
  await panel.getByRole("tab", { name: "Uncommitted" }).click();

  // Three files: the modified TypeScript, the new 5,000-line file and the deletion.
  await expect(panel.locator(".diff-summary")).toContainText("3 files");
  await expect(panel.locator(".diff-file", { hasText: "src/app.ts" })).toBeVisible();
  await expect(panel.locator(".diff-file", { hasText: "vendor/generated.txt" })).toBeVisible();
  await expect(panel.locator(".diff-add-count").first()).toBeVisible();

  // The edited line arrives from the daemon and the worker highlights it as TypeScript.
  const added = panel.locator(".diff-line.diff-add", { hasText: "return `hello ${name}`;" });
  await expect(added).toBeVisible();
  await expect(added.locator(".hljs-string, .hljs-subst").first()).toBeAttached();
  await expect(panel.locator(".diff-line.diff-remove", { hasText: "export const answer = 41;" })).toBeVisible();

  // 5,000 added lines, but only a window of rows is in the DOM.
  const total = Number(await panel.locator(".diff-scroll").getAttribute("data-rows"));
  expect(total).toBeGreaterThan(5000);
  expect(await panel.locator("[data-drow]").count()).toBeLessThan(150);
  await panel.locator(".diff-scroll").evaluate((el) => (el.scrollTop = el.scrollHeight));
  await expect(panel.locator(".diff-line", { hasText: "generated line 5000" })).toBeVisible();
  expect(await panel.locator("[data-drow]").count()).toBeLessThan(150);
  await panel.locator(".diff-scroll").evaluate((el) => (el.scrollTop = 0));

  // Comment on the added line: it becomes a chip in the composer and the line is marked.
  await added.hover();
  await added.locator(".diff-comment-btn").click();
  await panel.getByLabel("Line comment").fill("Keep the concatenation; this runs on old engines.");
  await panel.getByRole("button", { name: "Add to composer" }).click();
  const chip = page.locator(".composer-chip");
  await expect(chip).toHaveCount(1);
  await expect(chip).toContainText("app.ts:3");
  await expect(chip).toHaveAttribute("title", "src/app.ts:3 — Keep the concatenation; this runs on old engines.");
  await expect(panel.locator(".diff-line.has-comment")).toHaveCount(1);
  if (info.project.name === "chromium") await page.screenshot({ path: join(screenshotDir, "diff-uncommitted.png") });

  // Branch: the commit on `feature` since it left `main`, plus the uncommitted work.
  await panel.getByRole("tab", { name: "Branch" }).click();
  await expect(panel.locator(".diff-file", { hasText: "src/feature.rs" })).toBeVisible();
  await expect(panel.locator(".diff-line.diff-add", { hasText: "pub fn feature() -> u32 {" })).toBeVisible();
  await expect(panel.locator(".diff-line.diff-add .hljs-keyword").first()).toBeAttached();
  if (info.project.name === "chromium") await page.screenshot({ path: join(screenshotDir, "diff-branch.png") });

  // Turn: no agent turns ran in this thread.
  await panel.getByRole("tab", { name: "Turn" }).click();
  await expect(panel).toContainText("No turns have finished yet.");

  // Sending folds the chip into the message: the agent receives the file, line, code and note.
  await page.getByPlaceholder("Ask the agent…").fill("Please revert that line.");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(chip).toHaveCount(0);
  const sent = page.locator(".thread-main").getByText("Comment on src/app.ts line 3:", { exact: false });
  await expect(sent).toBeVisible();
  await expect(page.locator(".thread-main")).toContainText("Keep the concatenation; this runs on old engines.");
  await expect(page.locator(".thread-main")).toContainText("Please revert that line.");
});

test("turn diff shows only what changed during the turn", async ({ page }, info) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await openThread(page, daemon, turnThreadId);
  await page.getByRole("button", { name: "Diff", exact: true }).click();
  const panel = page.locator(".diff-panel");
  await panel.getByRole("tab", { name: "Turn" }).click();
  await expect(panel).toContainText("No turns have finished yet.");

  // Checkpoint 0 is taken before the turn starts; the edit lands while the turn runs.
  await page.getByPlaceholder("Ask the agent…").fill("Bump the answer.");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.locator(".thread-main")).toContainText("Working on it.");
  const file = join(turnRepo, "src/app.ts");
  writeFileSync(file, readFileSync(file, "utf8").replace("export const answer = 42;", "export const answer = 43;"));

  // When the turn's checkpoint lands, the pane refreshes by itself to turn 1's changes: the
  // one-line edit, not the uncommitted work that predates the turn.
  await expect(panel.getByLabel("Turn")).toHaveValue(/.+/, { timeout: 20_000 });
  await expect(panel.locator(".diff-summary")).toContainText("1 file", { timeout: 20_000 });
  await expect(panel.locator(".diff-line.diff-add", { hasText: "export const answer = 43;" })).toBeVisible();
  await expect(panel.locator(".diff-line.diff-remove", { hasText: "export const answer = 42;" })).toBeVisible();
  await expect(panel.locator(".diff-file", { hasText: "vendor/generated.txt" })).toHaveCount(0);
  if (info.project.name === "chromium") await page.screenshot({ path: join(screenshotDir, "diff-turn.png") });
});
