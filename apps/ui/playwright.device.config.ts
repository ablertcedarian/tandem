import { defineConfig, devices } from "@playwright/test";

const PORT = Number(process.env.TANDEM_BENCH_PORT ?? 4338);

/** iPhone-class viewport for both engines (WebKit is the iPhone's; Chromium adds CDP CPU throttling). */
const iphone = devices["iPhone 15"];
const phone = { viewport: iphone.viewport, deviceScaleFactor: iphone.deviceScaleFactor, isMobile: true, hasTouch: true, userAgent: iphone.userAgent };

/**
 * bench/device (SPEC §0 phone column, §13): the phone shell at an iPhone viewport with the CPU
 * slowed to phone class, against a real tandemd with the bench harness. Reports numbers and a
 * verdict per phone budget; gates nothing. See bench/device/README.md.
 */
export default defineConfig({
  testDir: "e2e-device",
  timeout: 900_000,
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
    { name: "webkit-iphone", use: { ...phone, browserName: "webkit" } },
    { name: "chromium-iphone", use: { ...phone, browserName: "chromium" } },
  ],
});
