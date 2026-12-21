import { existsSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "@playwright/test";
import { daemon, newThread, openApp, pickHarness, send, shot } from "./support";

test("transcript: activity groups, tool output, subagent, context meter, markdown, sticky bottom", async ({ page }, info) => {
  await openApp(page);
  await newThread(page, `Tour ${info.project.name}`);
  await pickHarness(page, "ui-tour");
  await send(page, "Why do the CRLF header tests fail?");

  // The user's prompt shows at once; the run streams in.
  await expect(page.locator(".item-user_message").last()).toContainText("Why do the CRLF header tests fail?");
  const answer = page.locator(".item-assistant_message").filter({ hasText: "All 12 header tests pass now." });
  await expect(answer).toBeVisible({ timeout: 20_000 });

  // Markdown: table and code block rendered.
  await expect(answer.locator("table")).toBeVisible();
  await expect(answer.locator("pre code")).toContainText("strip_suffix");

  // Work items folded into one activity group once the run finished.
  const group = page.locator(".group-header").first();
  await expect(group).toContainText(/1 thought|1 command|1 edit|1 tool call/);
  await expect(page.locator(".item-command")).toHaveCount(0);
  await group.click();
  const cmd = page.locator(".item-command");
  await expect(cmd).toBeVisible();
  await expect(cmd).toContainText("cargo test -p foo");
  await expect(cmd).toContainText("case_11 ... ok");
  await expect(cmd).toContainText("exit 0");

  // Subagent: read-only, its own items nested under it.
  const sub = page.locator(".item-subagent");
  await expect(sub).toContainText("Explore the other parsers");
  await sub.getByRole("button", { name: /Show|steps|items|Expand/i }).first().click();
  await expect(sub.locator(".subagent-children")).toContainText("Only the header parser splits on bare newlines.");
  await expect(sub.locator(".subagent-children")).toContainText("Grep split_header");

  // Activity-log mode: "Hide successful steps" drops completed work, keeps the answer.
  const modeToggle = page.getByTestId("activity-mode");
  await modeToggle.click();
  await expect(modeToggle).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator(".item-command")).toHaveCount(0);
  await expect(answer).toBeVisible();
  await modeToggle.click();
  await expect(modeToggle).toHaveAttribute("aria-pressed", "false");
  await expect(page.locator(".group-header").first()).toBeVisible();

  // Context meter from the usage event: 50k of 200k.
  const meter = page.getByTestId("context-meter").getByRole("meter");
  await expect(meter).toHaveAttribute("aria-valuenow", "25");
  await shot(page, info, "transcript");

  // Sticky bottom: scrolling up shows "Jump to latest", which returns to the bottom.
  const list = page.locator(".vlist");
  await list.evaluate((el) => (el.scrollTop = 0));
  const jump = page.getByRole("button", { name: /Jump to latest/ });
  if ((await list.evaluate((el) => el.scrollHeight - el.clientHeight)) > 20) {
    await expect(jump).toBeVisible();
    await jump.click();
    await expect.poll(() => list.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop)).toBeLessThan(5);
  }
});

test("composer: / commands, $ skills, attachments on the bulk channel, long paste as file", async ({ page }, info) => {
  await openApp(page);
  await newThread(page, `Composer ${info.project.name}`);
  await pickHarness(page, "ui-tour");
  await send(page, "First turn");
  await expect(page.locator(".item-assistant_message").filter({ hasText: "All 12 header tests pass now." })).toBeVisible({ timeout: 20_000 });

  const box = page.getByRole("textbox", { name: "Message" });
  // Slash commands from the session's command list.
  await box.fill("/re");
  const commands = page.getByRole("listbox", { name: "Commands" });
  await expect(commands.getByRole("option")).toHaveText([/\/review/]);
  await box.press("Enter");
  await expect(box).toHaveValue("/review ");
  // Skills with $ (not offered as slash commands).
  await box.fill("then $");
  const skills = page.getByRole("listbox", { name: "Skills" });
  await expect(skills.getByRole("option")).toHaveText([/\$deploy/]);
  await skills.getByRole("option").first().dispatchEvent("mousedown");
  await expect(box).toHaveValue("then $deploy ");

  // Prompt recall: ArrowUp on an empty composer brings back the last prompt.
  await box.fill("");
  await box.press("ArrowUp");
  await expect(box).toHaveValue("First turn");
  await box.press("ArrowDown");
  await expect(box).toHaveValue("");

  // A 100 KB file goes over the bulk upload channel (above the inline limit).
  const big = Buffer.alloc(100 * 1024, "x");
  await page.getByTestId("attach-input").setInputFiles({ name: "big.log", mimeType: "text/plain", buffer: big });
  // A paste of 40 KB of text becomes an attachment instead of composer text.
  await box.focus();
  await page.evaluate(() => {
    const text = "y".repeat(40 * 1024);
    const dt = new DataTransfer();
    dt.setData("text/plain", text);
    const ta = document.querySelector<HTMLTextAreaElement>("textarea[aria-label=Message]")!;
    ta.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
  });
  const chips = page.getByRole("list", { name: "Attachments" }).getByRole("listitem");
  await expect(chips).toHaveCount(2);
  await expect(chips.nth(0)).toHaveAttribute("data-status", "ready");
  await expect(chips.nth(1)).toHaveAttribute("data-status", "ready");
  await expect(chips.nth(1)).toContainText(/pasted-.*\.txt/);
  await expect(box).toHaveValue("");

  // Markdown preview.
  await box.fill("Please read **both** files");
  await page.getByRole("tab", { name: "Preview" }).click();
  await expect(page.locator(".composer-preview strong")).toHaveText("both");
  await shot(page, info, "composer-attachments");
  await page.getByRole("tab", { name: "Write" }).click();
  await box.press("Enter");
  await expect(page.locator(".item-assistant_message").filter({ hasText: "Thanks, I read both attachments." })).toBeVisible({ timeout: 20_000 });

  // The daemon materialized both blobs for the harness, under their names.
  const dir = join(daemon().home, "state", "attachments");
  await expect.poll(() => (existsSync(dir) ? readdirSync(dir, { recursive: true }).map(String) : [])).toEqual(
    expect.arrayContaining([expect.stringMatching(/big\.log$/), expect.stringMatching(/pasted-.*\.txt$/)]),
  );
  // Context meter rose to 80% after the second turn's usage.
  await expect(page.getByTestId("context-meter").getByRole("meter")).toHaveAttribute("aria-valuenow", "80");
});
