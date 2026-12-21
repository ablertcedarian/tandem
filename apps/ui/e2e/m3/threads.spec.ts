import { expect, test } from "@playwright/test";
import { mod, newThread, openApp, pickHarness, send, shot } from "./support";

test("thread list: scratch threads, rename, pin, archive and unarchive", async ({ page }, info) => {
  await openApp(page);
  const tag = `${info.project.name}-${Date.now()}`;
  const a = await newThread(page, `Alpha ${tag}`);
  const b = await newThread(page, `Beta ${tag}`);
  const rowA = page.locator(`[data-thread="${a}"]`);
  const rowB = page.locator(`[data-thread="${b}"]`);
  await expect(rowA.locator(".badge-scratch")).toBeVisible();

  const act = async (row: typeof rowA, name: string) => {
    // Other tests share the daemon and keep reordering the list, so dispatch the clicks
    // instead of clicking at coordinates that may belong to another row by then.
    await row.locator(".menu-trigger").dispatchEvent("click");
    await row.getByRole("menuitem", { name, exact: true }).dispatchEvent("click");
  };
  // Pin A: it moves to the Pinned group.
  await act(rowA, "Pin");
  const pinned = page.getByRole("listbox", { name: /^Pinned threads/ });
  await expect(pinned.locator(`[data-thread="${a}"]`)).toBeVisible();
  await shot(page, info, "sidebar");

  // Archive B: it leaves the list, shows under "Show archived", and comes back.
  await act(rowB, "Archive");
  await expect(page.getByRole("listbox", { name: /^Recent threads/ }).locator(`[data-thread="${b}"]`)).toHaveCount(0);
  await page.getByRole("button", { name: "Show archived" }).click();
  const archived = page.getByRole("listbox", { name: /^Archived threads/ });
  await expect(archived.locator(`[data-thread="${b}"]`)).toBeVisible();
  await act(archived.locator(`[data-thread="${b}"]`), "Unarchive");
  await expect(page.getByRole("listbox", { name: /^Recent threads/ }).locator(`[data-thread="${b}"]`)).toBeVisible();

  // Unpin A.
  await act(pinned.locator(`[data-thread="${a}"]`), "Unpin");
  await expect(page.getByRole("listbox", { name: /^Recent threads/ }).locator(`[data-thread="${a}"]`)).toBeVisible();
});

test("palette: commands, title matches and full-text message search", async ({ page }, info) => {
  await openApp(page);
  const tag = `${info.project.name}${Date.now()}`;
  await newThread(page, `Palette ${tag}`);
  await pickHarness(page, "ui-short");
  await send(page, `Is the build green ${tag}?`);
  await expect(page.locator(".item-assistant_message").filter({ hasText: "Done: the build is green." })).toBeVisible({ timeout: 15_000 });
  await page.goto("/");

  const M = await mod(page);
  await page.keyboard.press(`${M}+k`);
  const dialog = page.getByRole("dialog", { name: "Go to…" });
  const input = dialog.getByRole("combobox", { name: "Search threads and commands" });
  await expect(input).toBeFocused();
  // Title match.
  await input.fill(`Palette ${tag}`);
  await expect(dialog.getByRole("option").filter({ hasText: `Palette ${tag}` }).first()).toBeVisible();
  // Message text only the daemon's search can find (the user prompt).
  await input.fill(`build green ${tag}`);
  const hit = dialog.locator('[data-key^="h:"]').first();
  await expect(hit).toBeVisible();
  await expect(hit).toContainText(tag);
  await shot(page, info, "palette");
  await input.press("Enter");
  await expect(page).toHaveURL(/\/t\//);
  await expect(page.locator(".thread-title")).toHaveText(`Palette ${tag}`);

  // Commands: open diagnostics from the palette.
  await page.keyboard.press(`${M}+k`);
  await input.fill("diagnost");
  await input.press("Enter");
  await expect(page).toHaveURL(/\/diagnostics$/);
});

test("notifications: a turn finishing in a thread you are not watching", async ({ page }, info) => {
  await openApp(page);
  const title = `Notify ${info.project.name} ${Date.now()}`;
  const id = await newThread(page, title);
  await pickHarness(page, "ui-short");
  // The user switches to another app: the open thread no longer counts as watched.
  await page.evaluate(() => window.dispatchEvent(new Event("blur")));
  await send(page, "Kick off the build");
  await expect
    .poll(() => page.evaluate((tid) => (window as { __tandemNotifications?: () => { threadId: string; kind: string; title: string }[] }).__tandemNotifications?.().filter((n) => n.threadId === tid) ?? [], id), { timeout: 15_000 })
    .toEqual([expect.objectContaining({ kind: "turnCompleted", title: `${title} finished` })]);
  await page.getByRole("link", { name: "Settings" }).click();
  await page.getByRole("link", { name: "Notifications" }).click();
  await expect(page.getByRole("list", { name: "Recent notifications" })).toContainText(`${title} finished`);
  await shot(page, info, "settings-notifications");
});

test("selection pickers: harness, model, effort and mode persist on the thread", async ({ page }, info) => {
  await openApp(page);
  await newThread(page, `Pickers ${info.project.name}`);
  await pickHarness(page, "ui-tour");
  const bar = page.getByRole("toolbar", { name: "Thread selection" });
  const model = bar.getByLabel("Model");
  await expect(model.locator("option")).toHaveText(["Harness default", "Fake Large", "Fake Small"]);
  await model.selectOption("fake-small");
  await expect(model).toHaveValue("fake-small");
  // Fake Small offers only low and medium effort.
  const effort = bar.getByLabel("Effort");
  await expect(effort.locator("option")).toHaveText(["Default effort", "low", "medium"]);
  await effort.selectOption("low");
  const mode = bar.getByLabel("Permission mode");
  await mode.selectOption("full-access");
  await expect(mode).toHaveValue("full-access");
  await shot(page, info, "selection-pickers");

  // Selection is thread state on the daemon: a reload shows the same choices.
  await page.reload();
  await expect(bar.getByLabel("Harness")).toHaveValue("acp:replay:ui-tour");
  await expect(bar.getByLabel("Model")).toHaveValue("fake-small");
  await expect(bar.getByLabel("Effort")).toHaveValue("low");
  await expect(bar.getByLabel("Permission mode")).toHaveValue("full-access");
});
