import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import type { Page } from "@playwright/test";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { ClientMsg, Rpc, RpcOk, ServerMsg } from "../src/gen/proto";
import { newId } from "../src/lib/ids";
import { decodePayload, encodePayload } from "../src/protocol/codec";
import { DevWsLink } from "../src/protocol/devws";

/**
 * A real `tandemd` for UI tests: its own state directory, the dev WebSocket on a free port, and
 * a small Node client (the UI's own framing and mux code over Node's WebSocket) for setup RPCs.
 */

const here = dirname(fileURLToPath(import.meta.url));
export const repoRoot = resolve(here, "../../..");
export const tandemdBin = process.env.TANDEMD_BIN ?? join(repoRoot, "target/debug/tandemd");

export function ensureDaemonBuilt(): void {
  if (process.env.TANDEMD_BIN && existsSync(process.env.TANDEMD_BIN)) return;
  const home = process.env.HOME ?? "";
  const cargo = process.env.CARGO ?? (existsSync(join(home, ".cargo/bin/cargo")) ? join(home, ".cargo/bin/cargo") : "cargo");
  execFileSync(cargo, ["build", "-p", "tandemd", "--bin", "tandemd"], {
    cwd: repoRoot,
    stdio: "inherit",
    env: { ...process.env, CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS ?? "3" },
  });
}

export interface Daemon {
  url: string;
  token: string;
  home: string;
  /** The UI address that adds this daemon as an environment. */
  uiPath(path?: string): string;
  stop(): Promise<void>;
}

async function waitFor<T>(what: string, f: () => T | undefined, ms = 15_000): Promise<T> {
  const end = Date.now() + ms;
  for (;;) {
    const v = f();
    if (v !== undefined) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 50));
  }
}

/**
 * Starts `tandemd serve --dev-ws 0` in a temporary home. The real Claude/Codex/ACP drivers stay
 * off (`--no-drivers`): UI tests drive replay fixtures only and never spawn a user's CLI.
 */
export async function startDaemon(extraArgs: string[] = []): Promise<Daemon> {
  const home = mkdtempSync(join(tmpdir(), "tandem-e2e-"));
  const token = randomBytes(24).toString("hex");
  const child: ChildProcess = spawn(tandemdBin, ["--home", home, "serve", "--dev-ws", "0", "--dev-ws-token", token, "--no-drivers", ...extraArgs], {
    env: { ...process.env, RUST_LOG: process.env.RUST_LOG ?? "warn" },
    stdio: ["ignore", "ignore", "pipe"],
  });
  let stderr = "";
  child.stderr?.on("data", (d: Buffer) => (stderr += d.toString()));
  const info = await waitFor("dev-ws.json", () => {
    if (child.exitCode !== null) throw new Error(`tandemd exited: ${stderr}`);
    const p = join(home, "run", "dev-ws.json");
    if (!existsSync(p)) return undefined;
    try {
      return JSON.parse(readFileSync(p, "utf8")) as { url: string; token: string };
    } catch {
      return undefined;
    }
  }, 30_000);
  return {
    url: info.url,
    token,
    home,
    uiPath: (path = "/") => `${path}?dev=${encodeURIComponent(info.url)}&token=${token}`,
    stop: async () => {
      if (process.env.E2E_DEBUG) console.error(stderr);
      child.kill("SIGTERM");
      await new Promise((r) => (child.exitCode !== null ? r(null) : child.once("exit", r)));
      rmSync(home, { recursive: true, force: true });
    },
  };
}

/** Setup client: hello, then calls answered by id. */
export class RpcClient {
  readonly #link: DevWsLink;
  readonly #pending = new Map<number, { ok: (r: RpcOk) => void; err: (e: Error) => void }>();
  readonly #ready: Promise<void>;
  readonly shell: ServerMsg[] = [];
  /** Byte-stream channel events the daemon sent this client. */
  readonly channels: { label: string; kind: "open" | "data" | "closed"; bytes: number }[] = [];
  #next = 0;

  constructor(d: Daemon) {
    let welcomed!: () => void;
    let failed!: (e: Error) => void;
    this.#ready = new Promise((ok, err) => ((welcomed = ok), (failed = err)));
    this.#link = new DevWsLink(d.url, d.token, {
      payload: (bytes) => {
        const m = decodePayload(bytes);
        if (m.type === "welcome") welcomed();
        else if (m.type === "ok") this.#pending.get(m.id)?.ok(m.result);
        else if (m.type === "err") this.#pending.get(m.id)?.err(new Error(`${m.error.code}: ${m.error.message}`));
        else if (m.type === "shell") this.shell.push(m);
      },
      open: () =>
        this.#send({
          type: "hello",
          proto_min: 1,
          proto_max: 1,
          client_version: "e2e",
          caps: [],
          device: { name: "e2e", kind: "cli", platform: "node" },
        }),
      closed: (reason) => failed(new Error(reason)),
      channelOpened: (label) => this.channels.push({ label, kind: "open", bytes: 0 }),
      channelData: (label, bytes) => this.channels.push({ label, kind: "data", bytes: bytes.length }),
      channelClosed: (label) => this.channels.push({ label, kind: "closed", bytes: 0 }),
    });
  }

  #send(m: ClientMsg) {
    this.#link.send(encodePayload(m));
  }

  async call(rpc: Rpc): Promise<RpcOk> {
    await Promise.race([
      this.#ready,
      new Promise((_, err) => setTimeout(() => err(new Error("no welcome from tandemd in 15 s")), 15_000)),
    ]);
    const id = ++this.#next;
    return new Promise((ok, err) => {
      const timer = setTimeout(() => err(new Error(`${rpc.type}: no answer in 30 s`)), 30_000);
      this.#pending.set(id, {
        ok: (r) => (clearTimeout(timer), ok(r)),
        err: (e) => (clearTimeout(timer), err(e)),
      });
      this.#send({ type: "call", id, op_id: newId(), rpc });
    });
  }

  close() {
    this.#link.close();
  }
}


function git(cwd: string, ...args: string[]) {
  execFileSync("git", args, {
    cwd,
    stdio: "ignore",
    env: { ...process.env, GIT_AUTHOR_NAME: "e2e", GIT_AUTHOR_EMAIL: "e2e@example.com", GIT_COMMITTER_NAME: "e2e", GIT_COMMITTER_EMAIL: "e2e@example.com" },
  });
}

function write(root: string, path: string, text: string) {
  mkdirSync(dirname(join(root, path)), { recursive: true });
  writeFileSync(join(root, path), text);
}

/**
 * A repository on `feature` (one commit ahead of `main`) with uncommitted edits: a modified
 * TypeScript file, a new 5,000-line file and a deleted file.
 */
export function makeRepo(root: string): string {
  const dir = join(root, "repo");
  mkdirSync(dir, { recursive: true });
  git(dir, "init", "-q", "-b", "main");
  write(dir, "src/app.ts", ["export function greet(name: string): string {", '  return "hello " + name;', "}", "", "export const answer = 41;", ""].join("\n"));
  write(dir, "README.md", "# demo\n");
  write(dir, "old.txt", "remove me\n");
  git(dir, "add", "-A");
  git(dir, "commit", "-q", "-m", "init");
  git(dir, "checkout", "-q", "-b", "feature");
  write(dir, "src/feature.rs", "pub fn feature() -> u32 {\n    42\n}\n");
  git(dir, "add", "-A");
  git(dir, "commit", "-q", "-m", "feature");
  write(
    dir,
    "src/app.ts",
    [
      "export function greet(name: string): string {",
      "  // Template literal instead of concatenation.",
      "  return `hello ${name}`;",
      "}",
      "",
      "export const answer = 42;",
      "",
    ].join("\n"),
  );
  write(dir, "vendor/generated.txt", Array.from({ length: 5000 }, (_, i) => `generated line ${i + 1}`).join("\n") + "\n");
  rmSync(join(dir, "old.txt"));
  return dir;
}

/**
 * A replay fixture (fixtures/README.md) for one turn that edits nothing itself but stays open
 * for `holdMs`, so a test can change the work tree between the turn's two checkpoints.
 */
export function slowTurnFixture(dir: string, holdMs: number): string {
  const path = join(dir, "slow-turn.json");
  const entries = [
    { type: "emit_inbound", frame: { type: "session_started", native_session_id: "slow-1", model: "fake-small", caps: { steer: true, images: false, modes: ["approval-required", "full-access"] } } },
    { type: "expect_outbound", label: "prompt", frame: { type: "send_turn", text: "$any", attachments: "$any", author: "$any", cap: "$any", interaction: "$any" } },
    { type: "emit_inbound", frame: { type: "turn_started", native_turn_id: "t1" }, after_ms: 50 },
    { type: "emit_inbound", frame: { type: "item_started", key: "msg-1", kind: "assistant_message" }, after_ms: 20 },
    { type: "emit_inbound", frame: { type: "text_delta", key: "msg-1", text: "Working on it." }, after_ms: 20 },
    { type: "emit_inbound", frame: { type: "item_completed", key: "msg-1", status: "completed" }, after_ms: holdMs },
    { type: "emit_inbound", frame: { type: "turn_completed", outcome: { type: "completed" } }, after_ms: 10 },
    { type: "expect_outbound", label: "close", frame: { type: "close" } },
    { type: "exit", status: "success" },
  ];
  writeFileSync(path, JSON.stringify({ harness: "fake", protocol: "tandem.adapter.v1", version: "1", scenario: "slow turn", metadata: { synthetic: true }, entries }, null, 1));
  return path;
}

/** A project for `repo` and a thread in it; returns the thread id. */
export async function projectThread(c: RpcClient, repo: string, title: string, agent?: string): Promise<string> {
  const p = await c.call({ type: "project.create", path: repo, name: "demo" });
  if (p.type !== "project") throw new Error(`project.create: ${p.type}`);
  const selection = agent ? { harness: { kind: "acp" as const, agent }, mode: "full-access" as const, interaction: "default" as const } : undefined;
  const t = await c.call({ type: "thread.create", project_id: p.project.project_id, title, selection, worktree: false });
  if (t.type !== "thread") throw new Error(`thread.create: ${t.type}`);
  return t.thread.thread_id;
}

/** Opens a thread in the UI: the `?dev=` link registers the daemon, then the thread route. */
export async function openThread(page: Page, d: Daemon, threadId: string): Promise<void> {
  await page.goto(d.uiPath("/"));
  const envId = await page.evaluate((url) => {
    const list = JSON.parse(localStorage.getItem("tandem.devEnvironments") ?? "[]") as { id: string; url: string }[];
    return list.find((e) => e.url === url)?.id;
  }, d.url);
  if (!envId) throw new Error("environment not registered");
  await page.goto(`/e/${envId}/t/${threadId}`);
}

export const screenshotDir = join(repoRoot, "docs/screenshots/m4");

/** Repository root (apps/ui/e2e → ../../..). */
export const ROOT = repoRoot;
/** The M3 flows' replay fixtures, registered as acp agents `replay:ui-*`. */
export const FIXTURES = ["ui-tour", "ui-approvals", "ui-queue", "ui-short"].map((n) => join(ROOT, "fixtures/ui", `${n}.json`));
export type RunningDaemon = Daemon;

/** The global daemon for the M3 flows: the UI replay fixtures as harnesses at recorded speed. */
export function startReplayDaemon(): Promise<RunningDaemon> {
  return startDaemon(["--replay-speed", "1", ...FIXTURES.flatMap((f) => ["--fixture", f])]);
}
