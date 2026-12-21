import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { type Browser, expect, type Page, test } from "@playwright/test";
import { type Daemon, FIXTURES, makeRepo, openThread, projectThread, repoRoot, RpcClient, startDaemon } from "./daemon";

/**
 * M5 trust in the desktop UI against a real `tandemd serve`, with two principals: the owner on
 * the dev WebSocket and an invited driver or viewer joining over the daemon's direct listener
 * (`--dev-ws` turns it on at a loopback route; `tandem-dev-peer` dials the link's routes:
 * Noise_IKpsk2 with the link's psk, knock, enrollment, then a device-psk bridge the second
 * browser context connects to). Covers the invite dialog, the
 * knock prompt, the members panel, "shared, N watching" with presence, author attribution,
 * taint and its clear, the PTY-view switch, the audit log, and pairing with the SAS prompt.
 */

const peerBin = process.env.TANDEM_DEV_PEER_BIN ?? join(repoRoot, "target/debug/tandem-dev-peer");
const SHOTS = join(repoRoot, "docs/screenshots/m5");

function ensurePeerBuilt(): void {
  if (process.env.TANDEM_DEV_PEER_BIN && existsSync(process.env.TANDEM_DEV_PEER_BIN)) return;
  const home = process.env.HOME ?? "";
  const cargo = process.env.CARGO ?? (existsSync(join(home, ".cargo/bin/cargo")) ? join(home, ".cargo/bin/cargo") : "cargo");
  execFileSync(cargo, ["build", "-p", "tandem-client", "--bin", "tandem-dev-peer"], {
    cwd: repoRoot,
    stdio: "inherit",
    env: { ...process.env, CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS ?? "3" },
  });
}

/** A `tandem-dev-peer` and its stdout events. */
class Peer {
  readonly events: Record<string, unknown>[] = [];
  readonly #child: ChildProcess;
  #stderr = "";
  constructor(_d: Daemon, link: string, name: string) {
    this.#child = spawn(peerBin, ["--link", link, "--name", name], {
      stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env, RUST_LOG: "warn" },
    });
    createInterface({ input: this.#child.stdout! }).on("line", (l) => {
      try {
        this.events.push(JSON.parse(l) as Record<string, unknown>);
      } catch {
        /* not ours */
      }
    });
    this.#child.stderr!.on("data", (b: Buffer) => (this.#stderr += b.toString()));
  }

  async next(event: string, ms = 30_000): Promise<Record<string, unknown>> {
    const end = Date.now() + ms;
    for (;;) {
      const e = this.events.find((x) => x.event === event);
      if (e) return e;
      if (this.#child.exitCode !== null) throw new Error(`tandem-dev-peer exited ${this.#child.exitCode}: ${JSON.stringify(this.events)} ${this.#stderr}`);
      if (Date.now() > end) throw new Error(`no ${event} from tandem-dev-peer: ${JSON.stringify(this.events)} ${this.#stderr}`);
      await new Promise((r) => setTimeout(r, 50));
    }
  }

  stop(): void {
    this.#child.kill("SIGTERM");
  }
}

async function shot(page: Page, name: string): Promise<void> {
  if (!process.env.E2E_SCREENSHOTS) return;
  mkdirSync(SHOTS, { recursive: true });
  await page.screenshot({ path: join(SHOTS, `${name}.png`) });
}

/** Opens `threadId` in a fresh browser context connected through the peer's bridge. */
async function openAs(browser: Browser, bridge: { url: string; token: string }, threadId: string): Promise<Page> {
  const ctx = await browser.newContext();
  const page = await ctx.newPage();
  await page.goto(`/?dev=${encodeURIComponent(bridge.url)}&token=${encodeURIComponent(bridge.token)}`);
  const envId = await page.evaluate((url) => {
    const list = JSON.parse(localStorage.getItem("tandem.devEnvironments") ?? "[]") as { id: string; url: string }[];
    return list.find((e) => e.url === url)?.id;
  }, bridge.url);
  if (!envId) throw new Error("bridge environment not registered");
  await page.goto(`/e/${envId}/t/${threadId}`);
  return page;
}

let d: Daemon;
let owner: RpcClient;
let work: string;
const peers: Peer[] = [];

test.beforeAll(async () => {
  ensurePeerBuilt();
  d = await startDaemon(["--replay-speed", "1", "--fixture", FIXTURES[3]!]);
  owner = new RpcClient(d);
  work = mkdtempSync(join(tmpdir(), "tandem-share-"));
});

test.afterAll(async () => {
  for (const p of peers) p.stop();
  owner?.close();
  await d?.stop();
  if (work) rmSync(work, { recursive: true, force: true });
});

test.describe.configure({ mode: "serial" });
// Two principals over one daemon: Chromium covers the flows (WebKit runs the rest of the suite).
test.skip(({ browserName }) => browserName !== "chromium", "Chromium covers the two-principal flows");

test("owner invites a driver: knock, presence, attribution, taint, members, audit", async ({ page, browser }) => {
  const threadId = await projectThread(owner, makeRepo(work), "Shared session", "replay:ui-short");
  await openThread(page, d, threadId);
  await expect(page.getByRole("textbox", { name: "Message" })).toBeVisible();

  // Invite dialog: the direct listener (loopback, from `--dev-ws`) is a route, so no relay is needed.
  await page.getByRole("button", { name: "Share", exact: true }).click();
  const panel = page.getByTestId("share-panel");
  await expect(panel.getByTestId("consumer-warning")).toBeVisible();
  await panel.getByTestId("invite-open").click();
  const dialog = page.getByRole("dialog", { name: "Invite people" });
  await expect(dialog.getByRole("radio", { name: /Viewer/ })).toBeChecked();
  await expect(dialog.getByLabel("Uses")).toHaveValue("1");
  await expect(dialog.getByLabel("Expires after")).toHaveValue("86400");
  await dialog.getByRole("radio", { name: /Driver/ }).check();
  const knock = dialog.getByRole("checkbox", { name: /Knock/ });
  await expect(knock).toBeChecked();
  await expect(knock).toBeDisabled();
  await expect(dialog.getByTestId("relay-url")).toHaveCount(0);
  await dialog.getByTestId("invite-create").click();
  const link = await dialog.getByTestId("invite-link").inputValue();
  expect(link).toMatch(/^tandem:\/\/join#/);
  await shot(page, "invite-link");
  await dialog.getByRole("button", { name: "Done" }).click();
  await expect(panel.getByText(/0\/1 used/)).toBeVisible();

  // The invitee connects with the link's psk and knocks; the owner's prompt shows who and as what.
  const bob = new Peer(d, link, "Bob");
  peers.push(bob);
  expect((await bob.next("claimed")).state).toBe("awaiting_owner");
  const prompt = page.getByTestId("knock-prompt");
  await expect(prompt).toContainText("Bob");
  await expect(prompt).toContainText("Driver");
  await expect(prompt).toContainText("Shared session");
  await shot(page, "knock-prompt");
  await page.getByTestId("knock-admit").click();
  await expect(prompt).toBeHidden();
  const enrolled = await bob.next("enrolled");
  expect((enrolled.principal as { kind: string }).kind).toBe("guest");
  const bridge = (await bob.next("listening")) as unknown as { url: string; token: string };

  // Members panel: Bob, a guest driver, with usage and limits.
  const member = panel.locator('[data-member="Bob"]');
  await expect(member).toBeVisible();
  await expect(member.locator(".badge")).toHaveText("guest");
  await expect(member.getByLabel("Role of Bob")).toHaveValue("driver");

  // Bob's window: the same session, as a driver, through Noise.
  const guest = await openAs(browser, bridge, threadId);
  await expect(guest.getByTestId("my-role")).toContainText("Driver");
  await expect(guest.getByRole("textbox", { name: "Message" })).toBeVisible();
  // Presence both ways and the shared banner on the owner's side.
  await expect(page.getByTestId("share-state")).toContainText(/Shared · 2 watching/, { timeout: 20_000 });
  await expect(page.locator('.presence-peer[data-peer="Bob"]')).toBeVisible({ timeout: 20_000 });
  await expect(guest.locator(".presence-peer").first()).toBeVisible({ timeout: 20_000 });
  // Typing shows on the other side.
  await guest.getByRole("textbox", { name: "Message" }).pressSequentially("Please run");
  await expect(page.locator('.presence-peer[data-peer="Bob"]')).toContainText("typing", { timeout: 20_000 });

  // Bob prompts: the owner sees his name on the message, and the thread is tainted.
  await guest.getByRole("textbox", { name: "Message" }).fill("Please run the build");
  await guest.getByRole("textbox", { name: "Message" }).press("Enter");
  const msg = page.locator('.item-user_message:has-text("Please run the build")');
  await expect(msg.locator(".item-label")).toContainText("Bob");
  await expect(msg.locator(".author-kind")).toHaveText("guest");
  await expect(guest.locator('.item-user_message:has-text("Please run the build") .item-label')).toHaveText("You");
  await expect(page.getByText("Done: the build is green.")).toBeVisible({ timeout: 20_000 });
  await expect(guest.getByText("Done: the build is green.")).toBeVisible({ timeout: 20_000 });
  const taint = page.getByTestId("taint");
  await expect(taint).toContainText("commands ask");
  await expect(guest.getByTestId("taint")).toContainText("until the owner clears it");
  await expect(guest.getByTestId("taint").getByRole("button")).toHaveCount(0);
  await shot(page, "shared-thread-owner");
  await shot(guest, "shared-thread-guest");
  await taint.getByRole("button", { name: "Clear taint" }).click();
  await expect(taint).toBeHidden();
  await expect(guest.getByTestId("taint")).toBeHidden();

  // Limits: a cap and a quota for Bob, and the PTY-view switch.
  await member.getByRole("button", { name: "Limits" }).click();
  await member.getByLabel("Run commands for Bob").selectOption("deny");
  await expect(member.getByText(/commands deny/)).toBeVisible();
  await member.getByLabel("Turns per hour").fill("5");
  await member.getByRole("button", { name: "Save quota" }).click();
  await expect(member.getByText(/quota 5 turns\/h/)).toBeVisible();
  await expect(member.getByText(/1 turns last hour/)).toBeVisible();
  await panel.getByTestId("pty-view").check();
  await expect(panel.getByTestId("pty-view")).toBeChecked();

  // Audit log for this session: knock, admit, Bob's prompt, the cleared taint, the limits.
  await page.goto(`/settings/audit?thread=${threadId}`);
  const audit = page.getByTestId("audit");
  for (const a of ["knocked", "admitted", "prompted", "taint_cleared", "cap_changed", "quota_changed", "pty_view_changed"]) {
    await expect(audit.locator(`tr[data-action="${a}"]`).first()).toBeVisible();
  }
  await expect(audit.locator('tr[data-action="prompted"]').first()).toContainText("Bob");
  await shot(page, "audit-log");
  await guest.context().close();
});

test("an invited viewer watches without a composer", async ({ page, browser }) => {
  const threadId = await projectThread(owner, makeRepo(mkdtempSync(join(work, "v-"))), "Watched session", "replay:ui-short");
  const inv = await owner.call({ type: "invite.create", threads: [threadId], role: "viewer", max_uses: 1, ttl_secs: 600, knock: false });
  if (inv.type !== "invite" || !inv.invite.link) throw new Error("invite");
  const vic = new Peer(d, inv.invite.link, "Vic");
  peers.push(vic);
  // Knock off: admitted at once.
  await vic.next("enrolled");
  const bridge = (await vic.next("listening")) as unknown as { url: string; token: string };
  await openThread(page, d, threadId);
  const viewer = await openAs(browser, bridge, threadId);
  await expect(viewer.getByTestId("my-role")).toContainText("Viewer");
  await expect(viewer.getByTestId("composer-readonly")).toContainText("Viewer");
  await expect(viewer.getByRole("textbox", { name: "Message" })).toHaveCount(0);
  // The owner prompts; the viewer sees the stream, attributed to the owner by name.
  await page.getByRole("textbox", { name: "Message" }).fill("Ship it");
  await page.getByRole("textbox", { name: "Message" }).press("Enter");
  await expect(viewer.getByText("Done: the build is green.")).toBeVisible({ timeout: 20_000 });
  await expect(page.locator('.item-user_message:has-text("Ship it") .item-label')).toHaveText("You");
  await expect(viewer.locator('.item-user_message:has-text("Ship it") .item-label')).not.toHaveText("You");
  await expect(page.locator('.presence-peer[data-peer="Vic"]')).toBeVisible({ timeout: 20_000 });
  // The Share panel on the viewer's side says what it joined as; no owner controls.
  await viewer.getByRole("button", { name: "Share", exact: true }).click();
  await expect(viewer.getByTestId("share-panel")).toContainText("You joined as Viewer");
  await expect(viewer.getByTestId("invite-open")).toHaveCount(0);
  await viewer.context().close();
});

test("pairing a device: QR and link, SAS typed on the trusted window", async ({ page }) => {
  await openThread(page, d, await projectThread(owner, makeRepo(mkdtempSync(join(work, "p-"))), "Pairing", "replay:ui-short"));
  await page.goto("/settings/devices");
  await page.getByLabel("Device name (optional)").fill("Alex's phone");
  await page.getByTestId("pair-start").click();
  await expect(page.getByTestId("pairing-qr")).toBeVisible();
  await expect(page.getByTestId("pairing-countdown")).toHaveText(/^(10:00|9:\d\d)$/);
  const link = await page.getByTestId("pairing-link").inputValue();
  expect(link).toMatch(/^tandem:\/\/pair#/);
  await shot(page, "pairing-qr");

  // A wrong code refuses the pairing (one try).
  const wrong = new Peer(d, link, "Mallory");
  peers.push(wrong);
  const claimed = await wrong.next("claimed");
  expect(claimed.state).toBe("awaiting_confirmation");
  const sasPrompt = page.getByTestId("sas-prompt");
  await expect(sasPrompt).toContainText("Mallory");
  const sas = String(claimed.sas);
  const bad = sas.startsWith("0") ? `1${sas.slice(1)}` : `0${sas.slice(1)}`;
  await page.getByTestId("sas-input").fill(bad);
  await page.getByTestId("sas-confirm").click();
  await expect(page.getByTestId("pairing-result")).toContainText("Refused");
  await expect.poll(() => wrong.events.some((e) => e.event === "refused")).toBe(true);

  // The right code enrolls the device.
  await page.getByTestId("pair-start").click();
  const link2 = await page.getByTestId("pairing-link").inputValue();
  const alex = new Peer(d, link2, "Alex's phone");
  peers.push(alex);
  const c2 = await alex.next("claimed");
  await expect(page.getByTestId("sas-prompt")).toContainText("Alex's phone");
  await shot(page, "sas-prompt");
  await page.getByTestId("sas-input").fill(String(c2.sas).toLowerCase());
  await page.getByTestId("sas-confirm").click();
  expect(((await alex.next("enrolled")).principal as { kind: string }).kind).toBe("owner_device");
  await expect(page.getByTestId("pairing-result")).toContainText("Paired");
  const row = page.getByTestId("devices").locator(`[data-device="Alex's phone"]`);
  await expect(row).toBeVisible();
  await expect(row).toContainText("your device");
  // Rename and revoke.
  await row.getByRole("button", { name: "Rename" }).click();
  await row.getByLabel("Device name").fill("Alex's old phone");
  await row.getByRole("button", { name: "Save" }).click();
  const renamed = page.getByTestId("devices").locator(`[data-device="Alex's old phone"]`);
  await expect(renamed).toBeVisible();
  await renamed.getByRole("button", { name: "Revoke" }).click();
  await renamed.getByRole("button", { name: "Revoke now" }).click();
  await expect(renamed).toBeHidden();
});
