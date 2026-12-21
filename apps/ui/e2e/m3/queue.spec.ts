import { expect, test } from "@playwright/test";
import { mod, newThread, openApp, pickHarness, send, shot } from "./support";

test("queue vs steer while a turn runs, edit the queue, then stop", async ({ page }, info) => {
  await openApp(page);
  await newThread(page, `Queue ${info.project.name}`);
  await pickHarness(page, "ui-queue");
  await send(page, "Write the release notes");
  const box = page.getByRole("textbox", { name: "Message" });
  await expect(page.getByRole("button", { name: "■ Stop" })).toBeVisible();

  // Enter while running queues (the default); the queue shows under the composer.
  await box.fill("Then bump the version");
  await box.press("Enter");
  const queue = page.getByRole("list", { name: "Queued prompts" });
  await expect(queue.getByRole("listitem")).toHaveCount(1);
  await expect(queue).toContainText("Then bump the version");
  await queue.getByRole("button", { name: "Edit" }).click();
  await queue.getByLabel("Edit queued prompt").fill("Then bump the minor version");
  await queue.getByRole("button", { name: "Save" }).click();
  await expect(queue).toContainText("Then bump the minor version");
  await shot(page, info, "composer-queue");

  // Mod+Enter steers the running turn (the fixture blocks until the steer arrives).
  await box.fill("Mention the CRLF fix first");
  await box.press(`${await mod(page)}+Enter`);
  await expect(page.locator(".item-assistant_message").filter({ hasText: "Steer received, adjusting." })).toBeVisible({ timeout: 15_000 });

  // The turn ends; the queued prompt runs next.
  await expect(queue).toHaveCount(0, { timeout: 15_000 });
  await expect(page.locator(".item-user_message").filter({ hasText: "Then bump the minor version" })).toBeVisible();
  await expect(page.locator(".item-assistant_message").filter({ hasText: "Working on the queued prompt" })).toBeVisible();

  // Stop interrupts it.
  await page.getByRole("button", { name: "■ Stop" }).click();
  await expect(page.getByRole("button", { name: "■ Stop" })).toHaveCount(0, { timeout: 15_000 });
  await expect(page.locator(".item-assistant_message").last()).toContainText("interrupted");
});
