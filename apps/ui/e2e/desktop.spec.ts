import { expect, type Page, test } from "@playwright/test";

/**
 * The desktop-only UI with the Tauri IPC mocked in the page (no WebKitGTK app needed): the
 * "Add machine" connect can be cancelled, and the updater offers an update found at launch,
 * installs it and relaunches. Every command the webview sends is recorded.
 */

interface Call {
  cmd: string;
  args: Record<string, unknown> | null;
}

async function mockTauri(page: Page, opts: { update: boolean }) {
  await page.addInitScript((o) => {
    const calls: { cmd: string; args: unknown }[] = [];
    (window as unknown as { __calls: typeof calls }).__calls = calls;
    let next = 1;
    const plain = (a: unknown) => {
      if (!a || typeof a !== "object" || a instanceof ArrayBuffer || ArrayBuffer.isView(a)) return null;
      const out: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(a as Record<string, unknown>)) out[k] = v && typeof v === "object" && "onmessage" in (v as object) ? "<channel>" : v;
      return out;
    };
    (window as unknown as { __TAURI_INTERNALS__: unknown }).__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: "main" }, currentWebview: { windowLabel: "main", label: "main" } },
      transformCallback: (cb: (v: unknown) => void) => {
        const id = next++;
        (window as unknown as Record<string, unknown>)[`_${id}`] = cb;
        return id;
      },
      unregisterCallback: () => {},
      convertFileSrc: (p: string) => p,
      invoke: async (cmd: string, args: Record<string, unknown> | undefined) => {
        calls.push({ cmd, args: plain(args) });
        switch (cmd) {
          case "ssh_hosts":
            return ["devbox"];
          case "env_connect":
            // The connect never finishes on its own: ssh is "waiting".
            (args!.onStatus as { onmessage: (s: unknown) => void }).onmessage({ type: "progress", progress: { step: "resolving" } });
            return null;
          case "plugin:updater|check":
            return o.update ? { rid: 7, currentVersion: "0.0.1", version: "0.0.2", body: "Fixes." } : null;
          case "plugin:updater|download_and_install": {
            const ch = args!.onEvent as { onmessage: (e: unknown) => void };
            ch.onmessage({ event: "Started", data: { contentLength: 10 } });
            ch.onmessage({ event: "Progress", data: { chunkLength: 10 } });
            ch.onmessage({ event: "Finished" });
            return null;
          }
          default:
            return null;
        }
      },
    };
  }, opts);
}

const calls = (page: Page) => page.evaluate(() => (window as unknown as { __calls: Call[] }).__calls);

test("Add machine: a connect in progress can be cancelled", async ({ page }) => {
  await mockTauri(page, { update: false });
  await page.goto("/");
  const card = page.locator(".add-machine");
  await card.getByRole("button", { name: "devbox" }).click();
  const row = card.getByTestId("add-machine-progress");
  await expect(row).toContainText("devbox: reading ssh config");
  await expect.poll(async () => (await calls(page)).filter((c) => c.cmd === "env_connect").length).toBe(1);
  const connect = (await calls(page)).find((c) => c.cmd === "env_connect")!;
  expect(connect.args?.target).toEqual({ kind: "ssh", alias: "devbox" });
  expect(await page.evaluate(() => JSON.parse(localStorage.getItem("tandem.desktopEnvironments") ?? "[]").length)).toBe(1);

  await row.getByRole("button", { name: "Cancel" }).click();
  await expect(row).toHaveCount(0);
  const disconnect = (await calls(page)).find((c) => c.cmd === "env_disconnect");
  expect(disconnect?.args?.envId).toBe(connect.args?.envId);
  expect(await page.evaluate(() => localStorage.getItem("tandem.desktopEnvironments"))).toBe("[]");
  // Gone after a reload too.
  await page.reload();
  await expect(page.locator(".add-machine")).toBeVisible();
  expect((await calls(page)).filter((c) => c.cmd === "env_connect")).toHaveLength(0);
});

test("updater: checked at launch, offered, installed, relaunched", async ({ page }) => {
  await mockTauri(page, { update: true });
  await page.goto("/");
  const banner = page.getByTestId("update-banner");
  await expect(banner).toContainText("tandem 0.0.2 is available (you have 0.0.1)");
  expect((await calls(page)).filter((c) => c.cmd === "plugin:updater|check")).toHaveLength(1);
  await banner.getByRole("button", { name: "Install and restart" }).click();
  await expect.poll(async () => (await calls(page)).map((c) => c.cmd)).toContain("plugin:process|restart");
  const cmds = (await calls(page)).map((c) => c.cmd);
  expect(cmds.indexOf("plugin:updater|download_and_install")).toBeLessThan(cmds.indexOf("plugin:process|restart"));
});

test("updater: Later hides the offer", async ({ page }) => {
  await mockTauri(page, { update: true });
  await page.goto("/");
  const banner = page.getByTestId("update-banner");
  await banner.getByRole("button", { name: "Later" }).click();
  await expect(banner).toHaveCount(0);
  expect((await calls(page)).map((c) => c.cmd)).not.toContain("plugin:updater|download_and_install");
});
