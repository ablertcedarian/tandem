import { readFileSync, rmSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test } from "@playwright/test";
import { type Daemon, ensureDaemonBuilt, makeRepo, openThread, projectThread, RpcClient, screenshotDir, slowTurnFixture, startDaemon } from "./daemon";

/**
 * Revert and worktree creation from the diff pane against a real `tandemd` (SPEC §8): pick a
 * checkpoint, confirm, see the files go back; a revert the daemon refuses shows its reason and
 * leaves the files alone; a thread gets its own worktree before its first turn, and the daemon's
 * refusal after one is shown.
 */

test.describe.configure({ mode: "serial" });

let daemon: Daemon;
let rpc: RpcClient;
let scratch: string;

test.beforeAll(async () => {
  test.setTimeout(600_000);
  ensureDaemonBuilt();
  scratch = mkdtempSync(join(tmpdir(), "tandem-e2e-git-"));
  daemon = await startDaemon(["--fixture", slowTurnFixture(scratch, 200)]);
  rpc = new RpcClient(daemon);
});

test.afterAll(async () => {
  rpc?.close();
  await daemon?.stop();
  if (scratch) rmSync(scratch, { recursive: true, force: true });
});

test("revert to a checkpoint restores files; a refused revert shows why", async ({ page }, info) => {
  mkdirSync(join(scratch, "revert"));
  const repo = makeRepo(join(scratch, "revert"));
  const thread = await projectThread(rpc, repo, "Revert me", "replay:slow-turn");
  await page.setViewportSize({ width: 1440, height: 900 });
  await openThread(page, daemon, thread);
  await page.getByRole("button", { name: "Diff", exact: true }).click();
  const panel = page.locator(".diff-panel");

  await page.getByPlaceholder("Ask the agent…").fill("Do the thing.");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.locator(".thread-main")).toContainText("Working on it.");
  await panel.getByRole("tab", { name: "Turn" }).click();
  await expect(panel.getByLabel("Turn")).toHaveValue(/.+/, { timeout: 20_000 });

  // After the turn, the user edits a file; reverting to "after turn 1" undoes that edit.
  const file = join(repo, "src/app.ts");
  const afterTurn = readFileSync(file, "utf8");
  writeFileSync(file, afterTurn.replace("export const answer = 42;", "export const answer = 99;"));
  await panel.getByRole("button", { name: "Revert…" }).click();
  const dialog = page.getByRole("dialog", { name: "Revert to a checkpoint" });
  await expect(dialog.getByRole("radio")).toHaveCount(2);
  await dialog.getByRole("radio").first().check();
  await dialog.getByRole("button", { name: "Revert to after turn 1" }).click();
  await expect(dialog).toBeHidden();
  await expect.poll(() => readFileSync(file, "utf8")).toBe(afterTurn);

  // Back to the start would drop turn 1, which this harness cannot roll back: refused before
  // any file changes, with the daemon's reason.
  writeFileSync(file, afterTurn.replace("export const answer = 42;", "export const answer = 7;"));
  const edited = readFileSync(file, "utf8");
  await panel.getByRole("button", { name: "Revert…" }).click();
  await dialog.getByRole("radio").last().check();
  await expect(dialog.getByTestId("revert-drops")).toContainText("1 later turn is removed");
  await dialog.getByRole("button", { name: "Revert to the start (before turn 1)" }).click();
  await expect(dialog.getByRole("alert")).toContainText("cannot roll back its conversation");
  expect(readFileSync(file, "utf8")).toBe(edited);
  if (info.project.name === "chromium") await page.screenshot({ path: join(screenshotDir, "revert-refused.png") });
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
});

test("worktree for a new thread; refused once the thread has run", async ({ page }) => {
  mkdirSync(join(scratch, "wt"));
  const repo = makeRepo(join(scratch, "wt"));
  const fresh = await projectThread(rpc, repo, "Fresh thread", "replay:slow-turn");
  await page.setViewportSize({ width: 1440, height: 900 });
  await openThread(page, daemon, fresh);
  await page.getByRole("button", { name: "Diff", exact: true }).click();
  const panel = page.locator(".diff-panel");
  await panel.getByRole("button", { name: "Worktree…" }).click();
  const dialog = page.getByRole("dialog", { name: "Work in a new worktree" });
  await dialog.getByLabel("Branch").fill("e2e/isolated");
  await dialog.getByRole("button", { name: "Create worktree" }).click();
  await expect(dialog).toBeHidden();
  await expect(panel.getByTestId("thread-worktree")).toContainText("e2e/isolated");
  await expect(panel.getByRole("button", { name: "Worktree…" })).toHaveCount(0);
  const list = await rpc.call({ type: "thread.list", include_archived: false });
  const wt = list.type === "thread_page" ? list.threads.find((t) => t.thread_id === fresh)?.worktree : null;
  expect(wt?.branch).toBe("e2e/isolated");

  // A thread that already ran a turn cannot move into a worktree; the daemon says so.
  const ran = await projectThread(rpc, repo, "Ran already", "replay:slow-turn");
  await openThread(page, daemon, ran);
  await page.getByPlaceholder("Ask the agent…").fill("Go.");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.locator(".thread-main")).toContainText("Working on it.");
  await page.getByRole("button", { name: "Diff", exact: true }).click();
  await panel.getByRole("button", { name: "Worktree…" }).click();
  await dialog.getByRole("button", { name: "Create worktree" }).click();
  await expect(dialog.getByRole("alert")).toContainText("Not created:");
});
