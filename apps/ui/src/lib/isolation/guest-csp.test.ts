// The guest web CSP the CDN adds as a header (infra/relay/terraform `guest_csp`) must be the
// guest build's own policy (apps/guest-web `guestCsp()`) plus `frame-ancestors 'none'`: the
// browser enforces both the header and the page's meta CSP, so any directive the header lacks
// falls back to `default-src 'none'` and breaks the isolated frame host, media or workers.
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

const root = resolve(__dirname, "../../../../..");

function directives(policy: string): Map<string, string> {
  const out = new Map<string, string>();
  for (const d of policy.split(";").map((s) => s.trim()).filter(Boolean)) {
    const [name = "", ...values] = d.split(/\s+/);
    out.set(name, values.join(" "));
  }
  return out;
}

function buildPolicy(): string {
  const src = readFileSync(resolve(root, "apps/guest-web/vite.config.ts"), "utf8");
  const body = src.slice(src.indexOf("export function guestCsp()"));
  const list = body.slice(body.indexOf("return ["), body.indexOf('].join("; ")'));
  const parts = [...list.matchAll(/^\s*(["`])(.+?)\1,\s*$/gm)].map((m) => m[2] ?? "");
  expect(parts.length).toBeGreaterThan(10);
  return parts.map((p) => p.replace("${connectSrc()}", "wss://{relay}")).join("; ");
}

function terraformDefault(): string {
  const tf = readFileSync(resolve(root, "infra/relay/terraform/variables.tf"), "utf8");
  const block = tf.slice(tf.indexOf('variable "guest_csp"'));
  const m = /default\s*=\s*"([^"]+)"/.exec(block);
  if (!m?.[1]) throw new Error("no guest_csp default");
  return m[1];
}

describe("guest web CSP header", () => {
  it("is the build's policy plus frame-ancestors, directive for directive", () => {
    const header = directives(terraformDefault());
    const build = directives(buildPolicy());
    expect(header.get("frame-ancestors")).toBe("'none'");
    header.delete("frame-ancestors");
    expect(Object.fromEntries(header)).toEqual(Object.fromEntries(build));
  });
});
