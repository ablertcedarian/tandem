import { defineConfig, devices } from "@playwright/test";

const PORT = Number(process.env.TANDEM_BENCH_PORT ?? 4328);

/**
 * bench/ui (SPEC §13): the §0 client budgets against a real tandemd (release build by default)
 * with the bench harness (`serve --bench-harness`), in Chromium and WebKit, one test at a time.
 * Reports numbers; gates nothing (no A/A noise floor yet). See bench/ui/README.md.
 */
export default defineConfig({
  testDir: "e2e-bench",
  timeout: 300_000,
  fullyParallel: false,
  workers: 1,
  reporter: [["list"]],
  use: { baseURL: `http://127.0.0.1:${PORT}`, trace: "off" },
  webServer: {
    command: `pnpm build && pnpm preview --host 127.0.0.1 --port ${PORT} --strictPort`,
    url: `http://127.0.0.1:${PORT}`,
    reuseExistingServer: false,
    timeout: 180_000,
  },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
});
