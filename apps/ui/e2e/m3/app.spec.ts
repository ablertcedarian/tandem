import { expect, test } from "@playwright/test";
import { daemon, openApp, shot } from "./support";

test("onboarding: connect, see agents, start a scratch thread", async ({ page }, info) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Welcome to tandem" })).toBeVisible();
  await expect(page.getByRole("list", { name: "Getting started" })).toBeVisible();
  await shot(page, info, "onboarding-connect");
  const d = daemon();
  await page.getByLabel("Daemon URL").fill(d.url);
  await page.getByLabel("Token").fill(d.token);
  await page.getByLabel("Name", { exact: true }).fill("e2e daemon");
  await page.getByRole("button", { name: "Connect" }).click();
  await expect(page.getByTestId("env-state")).toContainText("connected");

  const agents = page.getByRole("list", { name: "Agents on e2e daemon" });
  await expect(agents.getByText("replay:ui-tour")).toBeVisible();
  await shot(page, info, "onboarding-agents");
  await page.getByRole("button", { name: "Start a scratch thread" }).click();
  await expect(page).toHaveURL(/\/t\/[0-9A-Z]{26}$/);
  await expect(page.getByRole("textbox", { name: "Message" })).toBeVisible();
});

test("environments: per-environment connection state in the sidebar", async ({ page }, info) => {
  await openApp(page);
  // A second environment that cannot connect does not disturb the first.
  await page.goto("/settings/environments");
  await page.getByLabel("Daemon URL").fill("ws://127.0.0.1:9");
  await page.getByLabel("Token").fill("x".repeat(32));
  await page.getByLabel("Name", { exact: true }).fill("unreachable");
  await page.getByRole("button", { name: "Connect", exact: true }).click();
  const bad = page.getByRole("region", { name: "unreachable" });
  await expect(bad.getByTestId("env-state")).toHaveText(/reconnecting|connecting|offline/);
  await expect(bad.getByRole("button", { name: "Reconnect" })).toBeVisible({ timeout: 10_000 });
  const good = page.locator(`section.env[data-state="connected"]`);
  await expect(good.getByTestId("env-state")).toContainText(/connected · \d+ ms|connected/);
  await shot(page, info, "environments");
});

test("settings: daemon page is driven by the daemon's schema", async ({ page }, info) => {
  await openApp(page, "/settings/daemon");
  await expect(page.getByRole("heading", { name: "Daemon", level: 1 })).toBeVisible();
  const mode = page.locator('[data-setting="defaults.mode"]');
  await expect(mode).toBeVisible();
  const select = mode.getByLabel("defaults.mode");
  const current = await select.inputValue();
  const next = current === "auto" ? "approval-required" : "auto";
  await select.selectOption(next);
  await expect(mode.getByText("set here")).toBeVisible();
  await shot(page, info, "settings-daemon");
  await page.reload();
  await expect(page.locator('[data-setting="defaults.mode"]').getByLabel("defaults.mode")).toHaveValue(next);
  // Put it back for other tests.
  await page.locator('[data-setting="defaults.mode"]').getByLabel("defaults.mode").selectOption(current);

  // Device page: what Enter does while a turn runs.
  await page.goto("/settings/composer");
  const enter = page.getByLabel("Enter while a turn runs");
  await enter.selectOption("steer");
  await page.reload();
  await expect(page.getByLabel("Enter while a turn runs")).toHaveValue("steer");
});

test("diagnostics: daemon report, checks, counters, log tail and client errors", async ({ page }, info) => {
  await openApp(page, "/diagnostics");
  await expect(page.getByRole("heading", { name: "Diagnostics", level: 1 })).toBeVisible();
  const card = page.locator("section.diag").first();
  await expect(card.getByTestId("diag-state")).toHaveText("connected");
  await expect(card.getByTestId("diag-uptime")).toHaveText(/\d+(s|m)/);
  await expect(card.getByRole("list", { name: "Checks" }).getByRole("listitem").first()).toBeVisible();
  await expect(card.locator("table.counters")).toContainText("actor.loads");
  await expect(card.getByTestId("daemon-log")).toBeVisible();
  await expect(page.getByRole("region", { name: "Client errors" })).toBeVisible();
  await shot(page, info, "diagnostics");
});
