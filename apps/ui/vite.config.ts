import { defineConfig } from "vitest/config";
import solid from "vite-plugin-solid";
import { frozenPrototype } from "./vite.frozen-prototype";
import { devlog } from "./vite.devlog";
import { frameHost } from "./vite.frame-host";

export default defineConfig({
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
