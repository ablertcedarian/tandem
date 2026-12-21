#!/usr/bin/env node
// Checks a guest-web build against its hashes.json: every listed file exists with the listed
// SHA-256 and SRI, no unlisted file is present, and index.html's integrity attributes match.
//   node scripts/verify-hashes.mjs dist/<version>                 local build
//   node scripts/verify-hashes.mjs https://guest.example/v/<ver>/ a deployed copy
import { createHash } from "node:crypto";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";

const target = process.argv[2];
if (!target) {
  console.error("usage: verify-hashes.mjs <dist/version | https://origin/v/version/>");
  process.exit(2);
}
const remote = /^https?:\/\//.test(target);
const get = async (rel) => {
  if (!remote) return readFileSync(join(target, rel));
  const r = await fetch(new URL(rel, target.endsWith("/") ? target : `${target}/`));
  if (!r.ok) throw new Error(`${rel}: HTTP ${r.status}`);
  return Buffer.from(await r.arrayBuffer());
};
const manifest = JSON.parse((await get("hashes.json")).toString("utf8"));
const problems = [];
for (const [rel, want] of Object.entries(manifest.files)) {
  const buf = await get(rel).catch((e) => (problems.push(String(e)), null));
  if (!buf) continue;
  const sha256 = createHash("sha256").update(buf).digest("hex");
  const sri = `sha384-${createHash("sha384").update(buf).digest("base64")}`;
  if (sha256 !== want.sha256 || sri !== want.sri) problems.push(`${rel}: hash mismatch`);
}
if (!remote) {
  const walk = (d) => readdirSync(d).flatMap((n) => (statSync(join(d, n)).isDirectory() ? walk(join(d, n)) : [join(d, n)]));
  for (const f of walk(target)) {
    const rel = relative(target, f).split("\\").join("/");
    if (rel !== "hashes.json" && !manifest.files[rel]) problems.push(`${rel}: not listed in hashes.json`);
  }
}
const index = (await get("index.html")).toString("utf8");
for (const m of index.matchAll(/(?:src|href)="([^"]+)" integrity="([^"]+)"/g)) {
  const rel = m[1].slice(manifest.base.length);
  if (manifest.files[rel]?.sri !== m[2]) problems.push(`index.html integrity for ${rel} does not match`);
}
if (!/integrity=/.test(index)) problems.push("index.html has no integrity attributes");
if (problems.length) {
  console.error(problems.join("\n"));
  process.exit(1);
}
console.log(`ok: ${Object.keys(manifest.files).length} files of ${manifest.version} match hashes.json`);
