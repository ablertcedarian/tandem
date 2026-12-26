import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { defineConfig } from "vitest/config";
import solid from "vite-plugin-solid";
import { frozenPrototype } from "./vite.frozen-prototype";
import { devlog } from "./vite.devlog";
import { frameHost } from "./vite.frame-host";

/** Content hash of the WASM transport, so browsers can keep it without asking again. */
function wasmVersion(): string {
  try {
    const h = createHash("sha256");
    for (const f of ["tandem_client_wasm.js", "tandem_client_wasm_bg.wasm"]) h.update(readFileSync(new URL(`./public/wasm/${f}`, import.meta.url)));
    return h.digest("hex").slice(0, 16);
  } catch {
    return ""; // not built (tests, dev without it)
  }
}

export default defineConfig({
  define: { __WASM_VERSION__: JSON.stringify(wasmVersion()) },
  plugins: [frozenPrototype(), devlog(), frameHost(), solid()],
  worker: { format: "es" },
  build: { target: "es2022", sourcemap: true },
  server: { port: 5173, strictPort: true },
  preview: { port: 4173, strictPort: true },
  test: {
    include: ["src/**/*.test.{ts,tsx}"],
    environment: "node",
    testTimeout: 30_000,
  },
});
