import { type ChildProcess, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, type Page, test } from "@playwright/test";
import type { RpcOk } from "../../src/gen/proto";
import { RpcClient, type RunningDaemon, ROOT, tandemdBin } from "../daemon";

/**
 * Guest-content XSS corpus in CI (SPEC §10.7, `docs/M5-INTERFACES.md` §10): every payload of
 * `corpus.json` reaches the real UI from a real `tandemd serve` as agent markdown (a generated
 * replay fixture streams one assistant message per payload), and a sample of them as a user
 * prompt, a comment and a thread title. Nothing may execute (`top.__xss` records hits, dialogs
 * are recorded), nothing may load from `xss.invalid`, and the DOM must hold only allowlisted
 * markup. The ```html preview runs in a sandboxed frame without scripts; the interactive frame
 * host is checked to be cross-origin to the app.
 */

const corpus = JSON.parse(readFileSync(join(ROOT, "apps/ui/e2e/xss/corpus.json"), "utf8")) as { payloads: { name: string; input: string }[] };

function fixture(dir: string): string {
  const base = JSON.parse(readFileSync(join(ROOT, "fixtures/ui/ui-short.json"), "utf8")) as { entries: { type: string; frame?: { type: string } }[] };
  const head = base.entries.slice(0, 3); // session_started, expect prompt, turn_started
  const items = corpus.payloads.flatMap((p, i) => [
    { type: "emit_inbound", frame: { type: "item_started", key: `x${i}`, kind: "assistant_message" }, after_ms: 2 },
    { type: "emit_inbound", frame: { type: "text_delta", key: `x${i}`, text: `${p.input}\n\nEND-${i}` }, after_ms: 1 },
    { type: "emit_inbound", frame: { type: "item_completed", key: `x${i}`, status: "completed" }, after_ms: 1 },
  ]);
  const tail = base.entries.slice(-3); // turn_completed, expect close, exit
  const path = join(dir, "xss.json");
  writeFileSync(path, JSON.stringify({ ...base, scenario: "XSS corpus as agent output", entries: [...head, ...items, ...tail] }));
  return path;
}

interface Running {
  url: string;
  token: string;
  stop(): Promise<void>;
}

async function startXssDaemon(): Promise<Running> {
  const home = mkdtempSync(join(tmpdir(), "tandem-xss-"));
  const token = randomBytes(24).toString("hex");
  const fx = fixture(home);
  const child: ChildProcess = spawn(tandemdBin, ["--home", home, "serve", "--dev-ws", "0", "--dev-ws-token", token, "--no-drivers", "--replay-speed", "inf", "--fixture", fx], {
    env: { ...process.env, RUST_LOG: process.env.RUST_LOG ?? "warn" },
    stdio: ["ignore", "ignore", "pipe"],
  });
  let err = "";
  child.stderr?.on("data", (b: Buffer) => (err += b.toString()));
  const info = join(home, "run", "dev-ws.json");
  const end = Date.now() + 30_000;
  for (;;) {
    if (child.exitCode !== null) throw new Error(`tandemd exited: ${err}`);
    if (existsSync(info)) {
      try {
        const url = (JSON.parse(readFileSync(info, "utf8")) as { url: string }).url;
        return {
          url,
          token,
          stop: async () => {
            child.kill("SIGTERM");
            await new Promise((r) => (child.exitCode !== null ? r(null) : child.once("exit", r)));
            rmSync(home, { recursive: true, force: true });
          },
        };
      } catch {
        // being written
      }
    }
    if (Date.now() > end) throw new Error("no dev-ws.json");
    await new Promise((r) => setTimeout(r, 50));
  }
}

async function arm(page: Page): Promise<{ dialogs: string[]; evil: string[] }> {
  const dialogs: string[] = [];
  const evil: string[] = [];
  page.on("dialog", (d) => {
    dialogs.push(d.message());
    void d.dismiss();
  });
  // Playwright reports a request even when CSP blocks it before it leaves the browser (it then
  // fails with "csp"). Count only requests that went out: finished, or failed for another reason.
  page.on("requestfinished", (r) => {
    if (r.url().includes("xss.invalid")) evil.push(r.url());
  });
  page.on("requestfailed", (r) => {
    if (r.url().includes("xss.invalid") && r.failure()?.errorText !== "csp") evil.push(`${r.url()} (${r.failure()?.errorText})`);
  });
  await page.addInitScript(() => {
    const w = window as unknown as { __xssHits: string[]; __xss: (id: string) => void };
    w.__xssHits = [];
    w.__xss = (id: string) => w.__xssHits.push(id);
  });
  return { dialogs, evil };
}

/** Everything under `root` must be inert: no handlers, scripts, frames outside the isolation wrapper, unsafe links. */
async function auditDom(page: Page, selector: string): Promise<string[]> {
  return page.evaluate((sel) => {
    const out: string[] = [];
    for (const root of document.querySelectorAll(sel)) {
      for (const el of root.querySelectorAll("*")) {
        for (const a of el.attributes) {
          if (/^on/i.test(a.name)) out.push(`${el.tagName} ${a.name}`);
          if ((a.name === "href" || a.name === "src" || a.name === "action" || a.name === "formaction") && /^\s*(javascript|data|vbscript):/i.test(a.value)) out.push(`${el.tagName} ${a.name}=${a.value}`);
        }
        const tag = el.tagName.toLowerCase();
        if (["script", "object", "embed", "base", "meta", "link", "form", "svg", "math", "img", "video", "style"].includes(tag)) out.push(`<${tag}>`);
        if (tag === "iframe" && !el.closest(".isolated-frame-wrap")) out.push("<iframe> outside isolation");
      }
    }
    return out;
  }, selector);
}

test("XSS corpus: agent markdown, prompts, comments and titles stay inert", async ({ page }, info) => {
  test.setTimeout(120_000);
  const d = await startXssDaemon();
  try {
    const seen = await arm(page);
    const c = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
    const title = `<img src=x onerror="top.__xss('title')"> ${info.project.name}`;
    const t = (await c.call({ type: "thread.create", project_id: null, title, selection: { harness: { kind: "acp", agent: "replay:xss" }, mode: "full-access", interaction: "default" } })) as Extract<RpcOk, { type: "thread" }>;
    const tid = t.thread.thread_id;
    await c.call({ type: "comment.add", thread_id: tid, text: `<script>top.__xss('comment')</script>[c](javascript:top.__xss('comment-link'))` });
    await page.goto(`/?dev=${encodeURIComponent(d.url)}&token=${encodeURIComponent(d.token)}`);
    await expect(page.getByTestId("env-state").first()).toContainText("connected", { timeout: 15_000 });
    await page.locator(`[data-thread="${tid}"] a`).first().click();

    const box = page.getByRole("textbox", { name: "Message" });
    await box.fill(`<svg onload="top.__xss('prompt')"></svg> [p](javascript:top.__xss('prompt-link'))`);
    await box.press("Enter");
    const last = corpus.payloads.length - 1;
    const transcript = page.locator(".thread-main");
    await expect(transcript).toContainText(`END-${last}`, { timeout: 60_000 });

    // Walk the virtualized transcript top to bottom so every payload renders, auditing each screen.
    const problems = new Set<string>();
    const vlist = page.getByTestId("vlist").first();
    await vlist.evaluate((el) => (el.scrollTop = 0));
    for (let step = 0; step < 400; step++) {
      await page.waitForTimeout(40);
      for (const p of await auditDom(page, ".thread-main, .thread-header, .sidebar")) problems.add(p);
      const atEnd = await vlist.evaluate((el) => {
        const before = el.scrollTop;
        el.scrollTop += el.clientHeight * 0.8;
        return el.scrollTop === before;
      });
      if (atEnd) break;
    }
    expect([...problems]).toEqual([]);

    // The html fence preview: a sandboxed static frame.
    const toggle = page.getByRole("button", { name: "Preview HTML" }).first();
    await toggle.scrollIntoViewIfNeeded({ timeout: 10_000 });
    await toggle.click();
    const frame = page.locator(".isolated-frame-wrap iframe").first();
    await expect(frame).toHaveAttribute("sandbox", "");
    await expect(frame).toHaveAttribute("referrerpolicy", "no-referrer");
    await page.waitForTimeout(500);

    expect(await auditDom(page, ".thread-main, .thread-header, .sidebar")).toEqual([]);
    expect(await page.evaluate(() => (window as unknown as { __xssHits: string[] }).__xssHits)).toEqual([]);
    expect(seen.dialogs).toEqual([]);
    expect(seen.evil).toEqual([]);
    expect(await page.title()).not.toContain("<img");
    c.close();
  } finally {
    await d.stop();
  }
});

test("interactive frame host: scripts run cross-origin, cannot reach the app or the network", async ({ page }) => {
  const seen = await arm(page);
  await page.goto("/");
  const result = await page.evaluate(async () => {
    const frame = document.createElement("iframe");
    frame.setAttribute("sandbox", "allow-scripts");
    frame.setAttribute("referrerpolicy", "no-referrer");
    frame.src = new URL("frame-host.html", document.baseURI).href;
    document.body.appendChild(frame);
    const report = new Promise<Record<string, string>>((resolve) => {
      addEventListener("message", (e) => {
        if (e.source === frame.contentWindow && e.data && e.data.type === "report") resolve(e.data.r);
      });
    });
    await new Promise<void>((resolve) =>
      addEventListener("message", function ready(e) {
        if (e.source === frame.contentWindow && e.data?.type === "tandem:ready") {
          removeEventListener("message", ready);
          resolve();
        }
      }),
    );
    const probe = `<script>
      const r = {};
      const t = (k, f) => { try { r[k] = String(f()); } catch (e) { r[k] = "blocked:" + e.name; } };
      t("parentDom", () => parent.document.title);
      t("topXss", () => top.__xss("frame"));
      t("storage", () => localStorage.length);
      t("cookie", () => document.cookie);
      t("tauri", () => typeof parent.__TAURI_INTERNALS__);
      t("origin", () => origin);
      fetch("https://xss.invalid/f").then(() => { r.fetch = "ok"; done(); }, (e) => { r.fetch = "blocked"; done(); });
      function done() { parent.postMessage({ type: "report", r }, "*"); }
    </script>`;
    frame.contentWindow!.postMessage({ type: "tandem:render", html: probe }, "*");
    return report;
  });
  expect(result.parentDom).toMatch(/^blocked/);
  expect(result.topXss).toMatch(/^blocked/);
  expect(result.storage).toMatch(/^blocked/);
  expect(result.cookie).toMatch(/^blocked|^$/);
  expect(result.tauri).toMatch(/^blocked/);
  expect(result.origin).toBe("null");
  expect(result.fetch).toBe("blocked");
  expect(await page.evaluate(() => (window as unknown as { __xssHits: string[] }).__xssHits)).toEqual([]);
  expect(seen.evil).toEqual([]);
});
