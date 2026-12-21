#!/usr/bin/env node
// Builds the browser transport (crates/tandem-client-wasm) into apps/ui/public/wasm/, so the
// apps/ui browser build can reach remote daemons over direct routes or the relay
// (src/features/join/wasm.ts). Used by the Playwright suite's web server (e2e/direct.spec.ts).
//
// Needs the wasm32-unknown-unknown target (rust-toolchain.toml) and the wasm-bindgen CLI at the
// version Cargo.lock pins: `wasm-bindgen` on PATH or TANDEM_WASM_BINDGEN=<path>. Install with
// `cargo install wasm-bindgen-cli --version <that version> --locked --root <dir>`.
// TANDEM_E2E_SKIP_WASM=1 skips the build (the direct-route e2e spec then skips itself).
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "../../..");
const out = resolve(here, "../public/wasm");

if (process.env.TANDEM_E2E_SKIP_WASM === "1") {
  rmSync(out, { recursive: true, force: true });
  console.log("build-wasm: skipped (TANDEM_E2E_SKIP_WASM=1)");
  process.exit(0);
}

const lock = readFileSync(join(root, "Cargo.lock"), "utf8");
const pinned = /\[\[package\]\]\nname = "wasm-bindgen"\nversion = "([^"]+)"/.exec(lock)?.[1];
const bindgen = process.env.TANDEM_WASM_BINDGEN || "wasm-bindgen";
let version = "";
try {
  version = execFileSync(bindgen, ["--version"], { encoding: "utf8" }).trim().split(/\s+/)[1] ?? "";
} catch {
  console.error(
    `build-wasm: the wasm-bindgen CLI (${pinned}) is needed for the browser transport. Put it on PATH or set TANDEM_WASM_BINDGEN; ` +
      `install: cargo install wasm-bindgen-cli --version ${pinned} --locked. TANDEM_E2E_SKIP_WASM=1 skips it.`,
  );
  process.exit(1);
}
if (pinned && version !== pinned) {
  console.error(`build-wasm: wasm-bindgen ${version} does not match Cargo.lock's ${pinned}`);
  process.exit(1);
}

const home = process.env.HOME ?? "";
const cargo = process.env.CARGO ?? (existsSync(join(home, ".cargo/bin/cargo")) ? join(home, ".cargo/bin/cargo") : "cargo");
execFileSync(cargo, ["build", "-p", "tandem-client-wasm", "--target", "wasm32-unknown-unknown", "--release"], {
  cwd: root,
  stdio: "inherit",
  env: { ...process.env, CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS ?? "3" },
});
const target = process.env.CARGO_TARGET_DIR ? resolve(process.env.CARGO_TARGET_DIR) : join(root, "target");
rmSync(out, { recursive: true, force: true });
mkdirSync(out, { recursive: true });
execFileSync(bindgen, ["--target", "web", "--out-dir", out, join(target, "wasm32-unknown-unknown/release/tandem_client_wasm.wasm")], { stdio: "inherit" });
console.log(`build-wasm: wrote ${out}`);
