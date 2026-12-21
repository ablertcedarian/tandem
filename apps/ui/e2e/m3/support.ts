import { existsSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { expect, type Page, type TestInfo } from "@playwright/test";
import { ROOT } from "../daemon";

export const daemon = () => ({
  url: process.env.TANDEM_E2E_URL!,
  token: process.env.TANDEM_E2E_TOKEN!,
  home: process.env.TANDEM_E2E_HOME!,
});

export const SHOTS = join(ROOT, "docs/screenshots/m3");

/** Opens the app connected to the e2e daemon and waits for the environment to be live. */
export async function openApp(page: Page, path = "/"): Promise<void> {
  const d = daemon();
  const sep = path.includes("?") ? "&" : "?";
  await page.goto(`${path}${sep}dev=${encodeURIComponent(d.url)}&token=${encodeURIComponent(d.token)}`);
  await expect(page.getByTestId("env-state").first()).toContainText("connected", { timeout: 15_000 });
}

/** Creates a scratch thread from the sidebar's "+" menu and returns its id. */
export async function newThread(page: Page, title?: string): Promise<string> {
  const before = page.url();
  await page.getByRole("button", { name: "New thread" }).first().click();
  await page.getByRole("menuitem", { name: "New scratch thread" }).click();
  await expect.poll(() => page.url()).not.toBe(before);
  await expect(page).toHaveURL(/\/e\/[^/]+\/t\/[0-9A-Z]{26}$/);
  const id = page.url().split("/t/")[1]!;
  await expect(page.locator(`[data-thread="${id}"]`)).toBeVisible();
  if (title) await renameThread(page, id, title);
  return id;
}

export async function renameThread(page: Page, threadId: string, title: string): Promise<void> {
  const row = page.locator(`[data-thread="${threadId}"]`);
  // Dispatched clicks: parallel tests reorder the shared thread list under the mouse.
  await row.locator(".menu-trigger").dispatchEvent("click");
  await row.getByRole("menuitem", { name: "Rename…" }).dispatchEvent("click");
  const dialog = page.getByRole("dialog", { name: "Rename thread" });
  await dialog.getByLabel("Title").fill(title);
  await dialog.getByRole("button", { name: "Rename" }).click();
  await expect(row).toContainText(title);
}

/** Picks a replay fixture as the thread's harness (before the first turn). */
export async function pickHarness(page: Page, fixture: string): Promise<void> {
  const select = page.getByRole("toolbar", { name: "Thread selection" }).getByLabel("Harness");
  await expect(select.locator(`option[value="acp:replay:${fixture}"]`)).toHaveCount(1);
  await select.selectOption(`acp:replay:${fixture}`);
  await expect(select).toHaveValue(`acp:replay:${fixture}`);
}

export async function send(page: Page, text: string): Promise<void> {
  const box = page.getByRole("textbox", { name: "Message" });
  await box.fill(text);
  await box.press("Enter");
  await expect(box).toHaveValue("");
}

/** Saves a screenshot under docs/screenshots/m3 (Chromium only, so the files stay stable). */
export async function shot(page: Page, info: TestInfo, name: string): Promise<void> {
  if (info.project.name !== "chromium") return;
  if (!existsSync(SHOTS)) mkdirSync(SHOTS, { recursive: true });
  await page.screenshot({ path: join(SHOTS, `${name}.png`) });
}

export const mod = (page: Page) => page.evaluate(() => (/Mac|iPhone|iPad/.test(navigator.platform) ? "Meta" : "Control"));
