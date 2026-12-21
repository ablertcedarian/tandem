import { defineConfig, devices } from "@playwright/test";

/** Its own port, so a preview server another checkout left running is never reused by mistake. */
const PORT = Number(process.env.TANDEM_E2E_PORT ?? process.env.E2E_PORT ?? 4318);

/**
 * UI benches, smoke tests and end-to-end flows against the production build (SPEC §13
 * `bench/ui`), in Chromium and WebKit. The synthetic daemon route needs no tandemd; the global
 * setup starts a real one (target/debug, built on demand, or TANDEMD_BIN) with the replay
 * fixtures in fixtures/ui as harnesses for the M3 flows, and the diff and terminal specs start
 * their own (e2e/daemon.ts).
 */
export default defineConfig({
  testDir: "e2e",
  globalSetup: "./e2e/global-setup.ts",
  timeout: 60_000,
  fullyParallel: true,
  workers: process.env.CI ? 2 : 4,
  reporter: [["list"]],
  use: {
    baseURL: `http://127.0.0.1:${PORT}`,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  webServer: {
    // The browser transport (WASM) first: e2e/direct.spec.ts drives remote environments with it.
    command: `pnpm build:web && pnpm preview --host 127.0.0.1 --port ${PORT} --strictPort`,
    url: `http://127.0.0.1:${PORT}`,
    reuseExistingServer: false,
    timeout: 600_000,
  },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
});
