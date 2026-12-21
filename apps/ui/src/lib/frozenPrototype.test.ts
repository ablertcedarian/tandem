import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import vm from "node:vm";
import { describe, expect, it } from "vitest";
import { XTERM_BUNDLE, patchFrozenPrototype } from "../../vite.frozen-prototype";

const require = createRequire(import.meta.url);
// jsdom ships no types and only this test needs it.
const { JSDOM } = require("jsdom") as {
  JSDOM: new (html: string, opts: { runScripts: "outside-only" }) => { getInternalVMContext(): vm.Context };
};
const bundles = ["@xterm/xterm/lib/xterm.mjs", "@xterm/addon-webgl/lib/addon-webgl.mjs", "@xterm/addon-fit/lib/addon-fit.mjs"];

/** Evaluates an ES module bundle as a strict script in a DOM realm whose Object.prototype is frozen, like the Tauri window. */
function loadFrozen(code: string): void {
  const ctx = new JSDOM("<!doctype html>", { runScripts: "outside-only" }).getInternalVMContext();
  vm.runInContext("Object.freeze(Object.prototype)", ctx);
  // The bundles end with one `export{...}` statement; the module body before it is what runs at import.
  const body = code.replace(/export\s*\{[^}]*\};?\s*(\/\/# sourceMappingURL=.*)?\s*$/, "");
  vm.runInContext(`"use strict";${body}`, ctx);
}

describe("xterm under freezePrototype", () => {
  for (const name of bundles) {
    const path = require.resolve(name);
    const code = readFileSync(path, "utf8");

    it(`${name} is matched by the plugin`, () => {
      expect(XTERM_BUNDLE.test(path)).toBe(true);
    });

    it(`${name} loads once patched`, () => {
      expect(() => loadFrozen(patchFrozenPrototype(code, path))).not.toThrow();
    });
  }

  it("the unpatched core really throws (guards the test itself)", () => {
    const code = readFileSync(require.resolve("@xterm/xterm/lib/xterm.mjs"), "utf8");
    expect(() => loadFrozen(code)).toThrow(/read.?only|Cannot assign/i);
  });

  it("rejects an assignment shape it cannot rewrite", () => {
    expect(() => patchFrozenPrototype("a.b.toString=function(){};", "x.mjs")).toThrow(/unpatched/);
  });
});
