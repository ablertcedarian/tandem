import { expect, test } from "@playwright/test";
import { newThread, openApp, pickHarness, send, shot } from "./support";

test("approvals and questions: every request kind, deny with feedback, one answer wins", async ({ page, browser }, info) => {
  await openApp(page);
  const threadId = await newThread(page, `Approvals ${info.project.name}`);
  await pickHarness(page, "ui-approvals");

  // A second client (another device of the same owner) watches the same thread.
  const other = await browser.newPage();
  await openApp(other);
  await other.locator(`[data-thread="${threadId}"] a`).click();

  await send(page, "Clean up and rename the parser");
  const dock = page.getByRole("region", { name: "Waiting for you" });
  const otherDock = other.getByRole("region", { name: "Waiting for you" });

  // 1. Command approval with the harness's own option labels.
  const cmd = dock.locator('[data-kind="command"]');
  await expect(cmd).toContainText("Run `rm -rf target`?");
  await expect(cmd).toContainText("cwd: /work/repo");
  await expect(cmd.getByRole("button", { name: "Yes, and don't ask again for rm" })).toBeVisible();
  await expect(otherDock.locator('[data-kind="command"]')).toBeVisible();
  await expect(page).toHaveTitle(/^\(\d+\) tandem/);
  await shot(page, info, "approval-command");
  await cmd.getByRole("button", { name: "Yes", exact: true }).click();
  // One answer wins: the other client sees who answered.
  await expect(otherDock.locator('[data-kind="command"]')).toHaveCount(0);
  await expect(otherDock.getByRole("list", { name: "Recently answered" })).toContainText("Allowed by");

  // 2. File change: deny with feedback.
  const edit = dock.locator('[data-kind="file-change"]');
  await expect(edit).toContainText("Rename parse() to parse_header()");
  await edit.getByRole("button", { name: "Deny with feedback…" }).click();
  await edit.getByLabel("Feedback for the agent").fill("Keep the old name");
  await shot(page, info, "approval-deny-feedback");
  await edit.getByRole("button", { name: "Deny and send" }).click();
  await expect(dock.getByRole("list", { name: "Recently answered" })).toContainText("Denied with feedback by");

  // 3. File read with the standard options.
  const read = dock.locator('[data-kind="file-read"]');
  await expect(read).toContainText("Read ~/.ssh/config");
  await read.getByRole("button", { name: "Allow for this session" }).click();

  // 4. Permission asked despite full access (an ask rule).
  const perm = dock.locator('[data-kind="permission"]');
  await expect(perm).toContainText("Asked despite full access: one of your rules says to ask.");
  await perm.getByRole("button", { name: "Deny", exact: true }).click();

  // 5. Questions: single select, multi select, free text; missing answers are flagged.
  const q = dock.locator('[data-kind="user-input"]');
  await expect(q).toContainText("Which database should the tests use?");
  await q.getByRole("button", { name: "Submit answer" }).click();
  await expect(q.locator(".question.is-missing")).toHaveCount(3);
  await q.getByRole("radio", { name: /Postgres/ }).check();
  await q.getByRole("checkbox", { name: "linux" }).check();
  await q.getByRole("checkbox", { name: "macos" }).check();
  await q.getByLabel("Answer: Anything else?").fill("run them nightly");
  await shot(page, info, "question-form");
  await q.getByRole("button", { name: "Submit answer" }).click();

  // 6. MCP elicitation.
  const mcp = dock.locator('[data-kind="mcp-elicitation"]');
  await expect(mcp).toContainText("deploy-server wants a target environment");
  await mcp.getByLabel("Response content").fill('{"env": "staging"}');
  await mcp.getByRole("button", { name: "Accept" }).click();

  // The fixture only finishes when every answer matched what it expects.
  await expect(page.locator(".item-assistant_message").filter({ hasText: "All six requests answered." })).toBeVisible({ timeout: 15_000 });
  await expect(dock).toHaveCount(0);
  await page.getByRole("button", { name: "Approvals", exact: true }).click();
  const aside = page.getByRole("complementary", { name: "Approvals" });
  await expect(aside.getByRole("listitem")).toHaveCount(6);
  await expect(aside).toContainText("Accepted by");
  await expect(aside).toContainText("Answered by");
  await shot(page, info, "approvals-resolved");
  await other.close();
});
