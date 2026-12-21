import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { type AddressInfo, connect, createServer, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, type Page, test } from "@playwright/test";
import type { RpcOk } from "../../src/gen/proto";
import { FIXTURES, repoRoot, RpcClient, type RunningDaemon, tandemdBin } from "../daemon";
import { daemon } from "../m3/support";

/**
 * The phone shell (M5 clients, SPEC §10.7) against a real `tandemd serve` with the replay
 * fixtures as harnesses, at an iPhone viewport with touch: thread list, transcript, prompt
 * with an attachment, approve, model/mode and diff sheets, and the offline queue across a
 * daemon outage and an app reload (op_id re-send, exactly once).
 */

test.use({
  viewport: { width: 390, height: 844 },
  deviceScaleFactor: 3,
  hasTouch: true,
  userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1",
});

const sel = (agent: string) => ({ harness: { kind: "acp" as const, agent: `replay:${agent}` }, mode: "full-access" as const, interaction: "default" as const });

async function scratchThread(c: RpcClient, title: string, agent: string): Promise<string> {
  const t = (await c.call({ type: "thread.create", project_id: null, title, selection: sel(agent) })) as Extract<RpcOk, { type: "thread" }>;
  return t.thread.thread_id;
}

async function openPhone(page: Page, d: { url: string; token: string }): Promise<void> {
  await page.goto(`/?layout=phone&dev=${encodeURIComponent(d.url)}&token=${encodeURIComponent(d.token)}`);
  await expect(page.locator(".phone-app")).toBeVisible();
  await expect(page.getByTestId("env-state").first()).toContainText("connected", { timeout: 15_000 });
}

test("phone: list, transcript, prompt with attachment, approve, sheets", async ({ page }, info) => {
  const d = daemon();
  const c = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
  const title = `Phone ${info.project.name} ${Date.now()}`;
  const short = await scratchThread(c, title, "ui-short");
  const approvals = await scratchThread(c, `${title} approvals`, "ui-approvals");
  await openPhone(page, d);

  // The thread list is the home screen, virtualized (only rows in view are in the DOM).
  const list = page.getByTestId("phone-thread-list");
  await expect(list.locator(`[data-thread="${short}"]`)).toBeVisible();
  const rows = await list.locator(".phone-row-slot").count();
  const total = (await c.call({ type: "thread.list", limit: 500 })) as Extract<RpcOk, { type: "thread_page" }>;
  if (total.threads.length > 40) expect(rows).toBeLessThan(total.threads.length);

  // Tap a thread: transcript + composer on one screen, no sidebar.
  await list.locator(`[data-thread="${short}"]`).tap();
  await expect(page).toHaveURL(new RegExp(`/t/${short}$`));
  await expect(page.locator(".sidebar")).toHaveCount(0);
  await expect(page.locator(".phone-thread .thread-title")).toHaveText(title);

  // Prompt with an attachment.
  await page.getByTestId("attach-input").setInputFiles({ name: "notes.txt", mimeType: "text/plain", buffer: Buffer.from("phone attachment") });
  await expect(page.getByRole("list", { name: "Attachments" })).toContainText("notes.txt");
  const box = page.getByRole("textbox", { name: "Message" });
  await box.fill("Is the build green?");
  await box.press("Enter");
  await expect(page.locator(".phone-thread-main")).toContainText("Done: the build is green.", { timeout: 20_000 });

  // Model & mode and the panels open as full-screen sheets.
  await page.getByRole("button", { name: "Thread panels" }).tap();
  await page.getByRole("menuitem", { name: "Model & mode" }).tap();
  const sheet = page.getByRole("dialog", { name: "Model & mode" });
  await expect(sheet.getByRole("toolbar", { name: "Thread selection" })).toBeVisible();
  await sheet.getByRole("button", { name: "Close" }).tap();
  await page.getByRole("button", { name: "Thread panels" }).tap();
  await page.getByRole("menuitem", { name: "Diff" }).tap();
  await expect(page.getByRole("dialog", { name: "Diff" })).toBeVisible();
  await page.getByRole("dialog", { name: "Diff" }).getByRole("button", { name: "Close" }).tap();

  // Back to the list, then approve a request on the other thread.
  await page.getByRole("button", { name: "Back to threads" }).tap();
  await list.locator(`[data-thread="${approvals}"]`).tap();
  await box.fill("Clean up and rename the parser");
  await box.press("Enter");
  const dock = page.getByRole("region", { name: "Waiting for you" });
  const cmd = dock.locator('[data-kind="command"]');
  await expect(cmd).toContainText("Run `rm -rf target`?", { timeout: 20_000 });
  await cmd.getByRole("button", { name: "Yes", exact: true }).tap();
  await expect(dock.getByRole("list", { name: "Recently answered" })).toContainText("Allowed by");
  if (info.project.name === "chromium") await page.screenshot({ path: info.outputPath("phone-approval.png") });
  c.close();
});

/** A daemon whose home and dev-ws port survive a restart (the offline test stops and starts it). */
class Restartable {
  readonly home = mkdtempSync(join(tmpdir(), "tandem-phone-"));
  readonly token = randomBytes(24).toString("hex");
  port = 0;
  url = "";
  #child: ChildProcess | null = null;

  /** `drivers`: the real Claude/Codex drivers on the fake CLIs in `<home>/bin` (tests/serve_drivers.rs style). */
  constructor(readonly drivers = false) {
    if (drivers) installFakeClis(join(this.home, "bin"));
  }

  async start(): Promise<void> {
    const tandemHome = this.drivers ? join(this.home, "tandem") : this.home;
    const info = join(tandemHome, "run", "dev-ws.json");
    rmSync(info, { force: true });
    const common = ["--home", tandemHome, "serve", "--dev-ws", String(this.port), "--dev-ws-token", this.token];
    const args = this.drivers
      ? [...common, "--shim", shimBinary(), "--no-systemd-scope"]
      : [...common, "--no-drivers", "--replay-speed", "1", ...FIXTURES.flatMap((f) => ["--fixture", f])];
    const env: NodeJS.ProcessEnv = { ...process.env, RUST_LOG: process.env.RUST_LOG ?? "warn" };
    if (this.drivers) {
      Object.assign(env, { HOME: join(this.home, "user"), TANDEM_ACCOUNTS_ROOT: join(this.home, "accounts"), TANDEM_CLAUDE_BIN: join(this.home, "bin", "claude"), TANDEM_CODEX_BIN: join(this.home, "bin", "codex") });
      for (const k of ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY", "CODEX_HOME", "CLAUDE_CONFIG_DIR"]) delete env[k];
    }
    const child = spawn(tandemdBin, args, { env, stdio: ["ignore", "ignore", "pipe"] });
    let err = "";
    child.stderr?.on("data", (b: Buffer) => (err += b.toString()));
    this.#child = child;
    const end = Date.now() + 30_000;
    for (;;) {
      if (child.exitCode !== null) throw new Error(`tandemd exited: ${err}`);
      if (existsSync(info)) {
        try {
          this.url = (JSON.parse(readFileSync(info, "utf8")) as { url: string }).url;
          this.port = Number(new URL(this.url).port);
          return;
        } catch {
          // being written
        }
      }
      if (Date.now() > end) throw new Error("no dev-ws.json");
      await new Promise((r) => setTimeout(r, 50));
    }
  }

  async stop(): Promise<void> {
    const c = this.#child;
    this.#child = null;
    if (!c) return;
    c.kill("SIGTERM");
    await new Promise((r) => (c.exitCode !== null ? r(null) : c.once("exit", r)));
  }

  async dispose(): Promise<void> {
    await this.stop();
    if (this.drivers) {
      // The shims outlive the daemon by design (they hold the CLIs); stop the ones under this home.
      try {
        execFileSync("pkill", ["-f", `tandem-shim.*${this.home}`], { stdio: "ignore" });
      } catch {
        // none left
      }
    }
    rmSync(this.home, { recursive: true, force: true });
  }
}

/** `tandem-shim` next to tandemd, built on demand (the driver path launches CLIs through it). */
function shimBinary(): string {
  const bin = join(repoRoot, "target/debug/tandem-shim");
  const home = process.env.HOME ?? "";
  const cargo = process.env.CARGO ?? (existsSync(join(home, ".cargo/bin/cargo")) ? join(home, ".cargo/bin/cargo") : "cargo");
  execFileSync(cargo, ["build", "-p", "tandem-shim", "--bin", "tandem-shim"], { cwd: repoRoot, stdio: "inherit", env: { ...process.env, CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS ?? "3" } });
  return bin;
}

/** The fake `claude`/`codex` CLIs of crates/tandemd/tests/fixtures/serve, as serve_drivers.rs installs them. */
function installFakeClis(bin: string): void {
  mkdirSync(bin, { recursive: true });
  const src = join(repoRoot, "crates/tandemd/tests/fixtures/serve");
  for (const [from, to] of [["fake_claude.py", "claude"], ["fake_codex.py", "codex"]] as const) {
    copyFileSync(join(src, from), join(bin, to));
    chmodSync(join(bin, to), 0o755);
  }
  writeFileSync(join(bin, "fake.json"), JSON.stringify({ claude_fixture: join(repoRoot, "fixtures/claude/ok-turn.ndjson"), codex_fixture: join(repoRoot, "fixtures/codex/ok-turn.ndjson") }));
}

/** Prompts the fake Claude CLI received (`calls.jsonl`, one `turn` entry per user message). */
function claudeTurns(bin: string): string[] {
  const file = join(bin, "calls.jsonl");
  if (!existsSync(file)) return [];
  return readFileSync(file, "utf8")
    .split("\n")
    .filter(Boolean)
    .map((l) => JSON.parse(l) as { cli?: string; turn?: string })
    .filter((c) => c.cli === "claude" && typeof c.turn === "string")
    .map((c) => c.turn!);
}

test("phone: offline queue survives an outage and an app reload, re-sent once by op_id", async ({ page }, info) => {
  test.setTimeout(120_000);
  const d = new Restartable();
  try {
    await d.start();
    const c = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
    const tid = await scratchThread(c, `Offline ${info.project.name}`, "ui-short");
    c.close();
    await openPhone(page, d);
    await page.getByTestId("phone-thread-list").locator(`[data-thread="${tid}"]`).tap();
    await expect(page.locator(".phone-thread .thread-title")).toHaveText(`Offline ${info.project.name}`);

    // The daemon goes away; the user keeps typing.
    await d.stop();
    await expect(page.locator(".phone-thread .dot-connected")).toHaveCount(0, { timeout: 15_000 });
    const box = page.getByRole("textbox", { name: "Message" });
    await box.fill("Queued while offline");
    await box.press("Enter");
    const queue = page.getByTestId("offline-queue");
    await expect(queue).toContainText("Prompt: Queued while offline");
    await expect(queue).toContainText("waiting for connection");

    // The app is killed and relaunched while still offline: the queue is still there.
    await page.reload();
    await expect(page.getByTestId("offline-queue")).toContainText("Prompt: Queued while offline");

    // The daemon comes back on the same address: the queued prompt goes out once and runs.
    await d.start();
    await expect(page.locator(".phone-thread-main")).toContainText("Done: the build is green.", { timeout: 30_000 });
    await expect(page.getByTestId("offline-queue")).toHaveCount(0);

    const c2 = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
    const h = (await c2.call({ type: "thread.history", thread_id: tid, before_ordinal: 1_000_000_000, limit: 100 })) as Extract<RpcOk, { type: "history" }>;
    const prompts = h.items.filter((i) => i.kind === "user_message");
    expect(prompts.map((p) => p.text)).toEqual(["Queued while offline"]);
    c2.close();
  } finally {
    await d.dispose();
  }
});

test("phone with the real Claude driver: a prompt queued offline reaches the CLI exactly once", async ({ page }, info) => {
  test.setTimeout(180_000);
  const d = new Restartable(true);
  try {
    await d.start();
    const c = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
    const title = `Driver ${info.project.name}`;
    const t = (await c.call({ type: "thread.create", project_id: null, title, selection: { harness: { kind: "claude" }, mode: "approval-required", interaction: "default" } })) as Extract<RpcOk, { type: "thread" }>;
    const tid = t.thread.thread_id;
    c.close();
    await openPhone(page, d);
    await page.getByTestId("phone-thread-list").locator(`[data-thread="${tid}"]`).tap();
    await expect(page.locator(".phone-thread .thread-title")).toHaveText(title);

    // A first prompt goes straight to the driver.
    const box = page.getByRole("textbox", { name: "Message" });
    await box.fill("hello driver");
    await box.press("Enter");
    await expect(page.locator(".phone-thread-main .item-assistant_message").last()).toContainText("ok", { timeout: 60_000 });

    // Offline: the prompt waits in the queue, survives a reload, then goes out once by op_id.
    await d.stop();
    await expect(page.locator(".phone-thread .dot-connected")).toHaveCount(0, { timeout: 15_000 });
    await box.fill("queued for the driver");
    await box.press("Enter");
    await expect(page.getByTestId("offline-queue")).toContainText("Prompt: queued for the driver");
    await page.reload();
    await expect(page.getByTestId("offline-queue")).toContainText("Prompt: queued for the driver");
    await d.start();
    await expect(page.getByTestId("offline-queue")).toHaveCount(0, { timeout: 60_000 });
    await expect.poll(() => claudeTurns(join(d.home, "bin")), { timeout: 60_000 }).toEqual(["hello driver", "queued for the driver"]);
    await expect(page.locator(".phone-thread-main .item-assistant_message")).toHaveCount(2, { timeout: 30_000 });

    const c2 = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
    const h = (await c2.call({ type: "thread.history", thread_id: tid, before_ordinal: 1_000_000_000, limit: 100 })) as Extract<RpcOk, { type: "history" }>;
    expect(h.items.filter((i) => i.kind === "user_message").map((p) => p.text)).toEqual(["hello driver", "queued for the driver"]);
    c2.close();
  } finally {
    await d.dispose();
  }
});

/**
 * A TCP proxy in front of the daemon's dev WebSocket (the socket lives in the decode worker,
 * which Playwright's WebSocket routing does not reach). `cut()` stops forwarding daemon-to-phone
 * bytes on the open connections, for good: calls still reach the daemon, replies never come
 * back. New connections pass everything.
 */
async function lossyProxy(target: string): Promise<{ url: string; cut(): void; close(): Promise<void> }> {
  const t = new URL(target);
  const cutSockets = new Set<Socket>();
  const open = new Set<Socket>();
  const srv = createServer((client) => {
    const upstream = connect(Number(t.port), t.hostname);
    open.add(client);
    open.add(upstream);
    client.on("data", (b) => upstream.write(b));
    upstream.on("data", (b) => {
      if (!cutSockets.has(client)) client.write(b);
    });
    const end = () => {
      client.destroy();
      upstream.destroy();
      open.delete(client);
      open.delete(upstream);
      cutSockets.delete(client);
    };
    client.on("close", end).on("error", end);
    upstream.on("close", end).on("error", end);
  });
  await new Promise<void>((r) => srv.listen(0, "127.0.0.1", r));
  const port = (srv.address() as AddressInfo).port;
  const u = new URL(target);
  u.port = String(port);
  return {
    url: u.toString(),
    cut: () => {
      for (const s of open) cutSockets.add(s);
    },
    close: async () => {
      for (const s of open) s.destroy();
      await new Promise((r) => srv.close(r));
    },
  };
}

test("phone with the real Claude driver: a prompt whose reply was lost is re-sent after a relaunch and runs once", async ({ page }, info) => {
  test.setTimeout(180_000);
  const d = new Restartable(true);
  const marker = "reply lost on the way back";
  try {
    await d.start();
    const proxy = await lossyProxy(d.url);
    const c = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
    const title = `Lost reply ${info.project.name}`;
    const t = (await c.call({ type: "thread.create", project_id: null, title, selection: { harness: { kind: "claude" }, mode: "approval-required", interaction: "default" } })) as Extract<RpcOk, { type: "thread" }>;
    const tid = t.thread.thread_id;
    c.close();
    await openPhone(page, { url: proxy.url, token: d.token });
    await page.getByTestId("phone-thread-list").locator(`[data-thread="${tid}"]`).tap();
    await expect(page.locator(".phone-thread .thread-title")).toHaveText(title);

    // The daemon commits the prompt and the CLI runs the turn; the phone never hears back.
    proxy.cut();
    const box = page.getByRole("textbox", { name: "Message" });
    await box.fill(marker);
    await box.press("Enter");
    await expect.poll(() => claudeTurns(join(d.home, "bin")), { timeout: 60_000 }).toEqual([marker]);
    await expect(page.getByTestId("offline-queue")).toContainText(`Prompt: ${marker}`);

    // The app is killed and relaunched: the entry (sent once, no reply) is restored from storage
    // and re-sent with its op_id; the daemon answers from its receipt instead of running it again.
    await page.reload();
    await expect(page.locator(".phone-thread .dot-connected")).toHaveCount(1, { timeout: 15_000 });
    await expect(page.locator(".phone-thread-main .item-assistant_message")).toHaveCount(1, { timeout: 30_000 });
    await expect(page.getByTestId("offline-queue")).toHaveCount(0, { timeout: 30_000 });
    await page.waitForTimeout(2_000);
    expect(claudeTurns(join(d.home, "bin"))).toEqual([marker]);
    const c2 = new RpcClient({ url: d.url, token: d.token } as RunningDaemon);
    const h = (await c2.call({ type: "thread.history", thread_id: tid, before_ordinal: 1_000_000_000, limit: 100 })) as Extract<RpcOk, { type: "history" }>;
    expect(h.items.filter((i) => i.kind === "user_message").map((p) => p.text)).toEqual([marker]);
    c2.close();
    await proxy.close();
  } finally {
    await d.dispose();
  }
});
