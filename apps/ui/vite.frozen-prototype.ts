// The Tauri shells run with `app.security.freezePrototype` (Object.prototype frozen). xterm 6
// bundles VS Code's KeyCodeUtils namespace, which does `ns.toString = fn` on a plain object at
// module load. With a frozen prototype that strict-mode assignment throws ("override mistake"),
// the import fails and the whole window stays blank. `Object.defineProperty` creates the own
// property regardless, so the bundles are rewritten to use it, in the dev pre-bundle and in
// production builds alike.
import { readFile } from "node:fs/promises";
import type { DepOptimizationOptions, Plugin } from "vite";

// esbuild is Vite's dependency, not ours: take its plugin type from Vite's options.
type EsbuildPlugin = NonNullable<NonNullable<DepOptimizationOptions["esbuildOptions"]>["plugins"]>[number];

/** xterm's shipped ES module bundles (core and addons). */
export const XTERM_BUNDLE = /[\\/]@xterm[\\/][^\\/]+[\\/]lib[\\/][^\\/]+\.mjs$/;

/** `a.toString=b` followed by `;`, `,` or `}`; never `==`/`===` (the next char must start an identifier). */
const ASSIGN = /([A-Za-z_$][\w$]*)\.toString=([A-Za-z_$][\w$]*)(?=[;,}])/g;
const LEFTOVER = /\.toString=(?!=)/;

export function patchFrozenPrototype(code: string, id: string): string {
  const out = code.replace(
    ASSIGN,
    (_m, obj: string, fn: string) =>
      `Object.defineProperty(${obj},"toString",{value:${fn},writable:!0,configurable:!0,enumerable:!0})`,
  );
  // A future xterm that assigns differently must fail the build, not blank the shell at runtime.
  if (LEFTOVER.test(out)) {
    throw new Error(`${id}: unpatched \`.toString=\` assignment breaks under freezePrototype`);
  }
  return out;
}

const esbuildPlugin: EsbuildPlugin = {
  name: "tandem-frozen-prototype",
  setup(build) {
    build.onLoad({ filter: XTERM_BUNDLE }, async ({ path }) => ({
      contents: patchFrozenPrototype(await readFile(path, "utf8"), path),
      loader: "js",
    }));
  },
};

export function frozenPrototype(): Plugin {
  return {
    name: "tandem-frozen-prototype",
    enforce: "pre",
    // Dev: dependencies are pre-bundled by esbuild, where Vite transforms do not run.
    config: () => ({ optimizeDeps: { esbuildOptions: { plugins: [esbuildPlugin] } } }),
    // Build (and any unbundled dev load): plain transform.
    transform(code, id) {
      const path = id.split("?")[0] ?? id;
      return XTERM_BUNDLE.test(path) ? { code: patchFrozenPrototype(code, path), map: null } : null;
    },
  };
}
