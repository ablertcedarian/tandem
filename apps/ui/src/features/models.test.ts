import { describe, expect, it } from "vitest";
import type { CommandInfo, OpenRequest, Question, SettingInfo, ThreadSummary } from "../gen/proto";
import { sha256Hex, sha256Sync, toBase64 } from "../lib/sha256";
import { DEFAULT_PREFS, parsePrefs } from "../state/device";
import { approvalOptions, buildInputAnswer, describeResolution, emptyDraft, isApproval } from "./approvals/model";
import { applyCompletion, filterCommands, PASTE_ATTACH_BYTES, pastedName, RECALL_IDLE, recallStep, triggerAt } from "./composer/model";
import { attentionCount, badgeTitle, notificationFor, type NotifyContext } from "./notifications/model";
import { matchScore, rank } from "./palette/model";
import { groupSettings } from "./settings/model";
import { contextFraction, defaultAccountId, formatTokens, harnessKey, LEGACY_ACCOUNT0_ID, parseHarnessKey } from "./selection/model";
import { foldRows, type RowInput, summarizeKinds, tailLines, toolTitle } from "./transcript/rows";

const enc = (s: string) => new TextEncoder().encode(s);

describe("sha256", () => {
  it("matches the FIPS 180-4 vectors", async () => {
    expect(sha256Sync(enc(""))).toBe("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    expect(sha256Sync(enc("abc"))).toBe("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    expect(sha256Sync(enc("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"))).toBe(
      "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
    );
    // Crosses the 55/56-byte padding boundary and several blocks.
    for (const n of [55, 56, 63, 64, 65, 1000]) {
      const data = new Uint8Array(n).map((_, i) => i * 7);
      expect(sha256Sync(data)).toBe(await sha256Hex(data));
    }
  });

  it("base64-encodes like btoa", () => {
    for (const s of ["", "f", "fo", "foo", "foob", "fooba", "foobar"]) expect(toBase64(enc(s))).toBe(btoa(s));
    const big = new Uint8Array(100_000).map((_, i) => i % 256);
    expect(toBase64(big)).toBe(Buffer.from(big).toString("base64"));
  });
});

describe("transcript rows", () => {
  const item = (id: string, kind: RowInput["kind"], runId: string | null = "r1", parentId: string | null = null): RowInput => ({ id, kind, status: "completed", runId, parentId });

  it("folds consecutive work items of one run into a group", () => {
    const items = [item("u", "user_message", null), item("a", "reasoning"), item("b", "command"), item("c", "file_change"), item("m", "assistant_message")];
    const { rows } = foldRows(items, null, new Map());
    expect(rows.map((r) => r.id)).toEqual(["u", "g:a", "m"]);
    expect(rows[1]).toMatchObject({ type: "group", items: ["a", "b", "c"], expanded: false, live: false });
  });

  it("starts groups collapsed, even the live one, until the user opens them", () => {
    const items = [item("a", "command"), item("b", "command")];
    expect(foldRows(items, "r1", new Map()).rows.map((r) => r.id)).toEqual(["g:a"]);
    expect(foldRows(items, "r1", new Map([["g:a", true]])).rows.map((r) => r.id)).toEqual(["g:a", "a", "b"]);
    expect(foldRows(items, "r1", new Map([["g:a", false]])).rows.map((r) => r.id)).toEqual(["g:a"]);
    expect(foldRows(items, null, new Map([["g:a", true]])).rows.map((r) => r.id)).toEqual(["g:a", "a", "b"]);
  });

  it("does not fold single items or across runs", () => {
    const items = [item("a", "command", "r1"), item("b", "command", "r2"), item("c", "tool_call", "r2")];
    expect(foldRows(items, null, new Map()).rows.map((r) => r.id)).toEqual(["a", "g:b"]);
  });

  it("hide-successful mode drops completed work but keeps failures, running work and messages", () => {
    const st = (r: RowInput, status: RowInput["status"]): RowInput => ({ ...r, status });
    const items = [
      item("u", "user_message", null),
      st(item("a", "command"), "completed"),
      st(item("b", "command"), "failed"),
      st(item("c", "tool_call"), "completed"),
      st(item("d", "command"), "in_progress"),
      item("m", "assistant_message"),
    ];
    expect(foldRows(items, null, new Map(), "all").rows.map((r) => r.id)).toEqual(["u", "g:a", "m"]);
    const hidden = foldRows(items, null, new Map(), "hide_successful").rows;
    expect(hidden.map((r) => r.id)).toEqual(["u", "g:b", "m"]);
    expect(hidden[1]).toMatchObject({ type: "group", items: ["b", "d"] });
  });

  it("nests a subagent's items under it", () => {
    const items = [item("s", "subagent"), item("x", "command", "r1", "s"), item("y", "assistant_message", "r1", "s"), item("m", "assistant_message")];
    const { rows, children } = foldRows(items, null, new Map());
    expect(rows.map((r) => r.id)).toEqual(["s", "m"]);
    expect(children.get("s")).toEqual(["x", "y"]);
  });

  it("summarizes, titles and tails", () => {
    expect(summarizeKinds(["command", "command", "file_change"])).toBe("2 commands, 1 edit");
    expect(toolTitle({ input: { command: ["git", "status"] } })).toBe("git status");
    expect(toolTitle({ tool_name: "read", mcp_server: "fs" })).toBe("fs.read");
    expect(toolTitle({ title: "Edit a.ts" })).toBe("Edit a.ts");
    expect(tailLines("1\n2\n3\n4\n", 2)).toEqual({ text: "3\n4\n", hidden: 2 });
    expect(tailLines("1\n2", 5)).toEqual({ text: "1\n2", hidden: 0 });
  });
});

describe("approvals", () => {
  const req = (over: Partial<OpenRequest> = {}): OpenRequest => ({ request_id: "R", kind: "command", title: "rm -rf build", opened_ms: 0, ...over });

  it("uses the harness's labels when given, else the standard set", () => {
    expect(approvalOptions(req()).map((o) => o.decision)).toEqual(["accept", "acceptForSession", "decline"]);
    const options = [{ decision: "acceptAlways" as const, label: "Yes, don't ask again for git" }];
    expect(approvalOptions(req({ options }))).toBe(options);
    expect(isApproval("file-change")).toBe(true);
    expect(isApproval("user-input")).toBe(false);
    expect(isApproval("mcp-elicitation")).toBe(false);
  });

  it("builds question answers and reports missing ones", () => {
    const qs: Question[] = [
      { id: "lang", prompt: "Language?", options: [{ label: "Rust" }, { label: "Go" }] },
      { id: "tags", prompt: "Tags?", multi_select: true, options: [{ label: "a" }, { label: "b" }] },
      { id: "why", prompt: "Why?" },
    ];
    const d = emptyDraft(qs);
    expect(buildInputAnswer(qs, d).missing).toEqual(["lang", "tags", "why"]);
    d.lang!.selected = ["Go"];
    d.tags!.selected = ["a", "b"];
    d.tags!.text = "c";
    d.why!.text = "  speed ";
    expect(buildInputAnswer(qs, d)).toEqual({ answers: { lang: "Go", tags: ["a", "b", "c"], why: "speed" }, missing: [] });
  });

  it("describes who answered", () => {
    const by = { principal: "P", kind: "human" as const, name: "user" };
    expect(describeResolution({ type: "answered", by, answer: { type: "approval", decision: "accept" } })).toBe("Allowed by user");
    expect(describeResolution({ type: "answered", by, answer: { type: "approval", decision: "decline", feedback: "no" } })).toBe("Denied with feedback by user");
    expect(describeResolution({ type: "answered", by: { principal: "Q", kind: "human" }, answer: { type: "input", answers: {} } })).toBe("Answered by someone");
    expect(describeResolution({ type: "withdrawn" })).toBe("Withdrawn by the agent");
  });
});

describe("composer", () => {
  const cmds: CommandInfo[] = [
    { name: "review", description: "Review the diff" },
    { name: "init", description: "Write AGENTS.md" },
    { name: "preview-pr" },
    { name: "deploy", skill: true, description: "Ship it" },
  ];

  it("finds / at the prompt start and $ at any word start", () => {
    expect(triggerAt("/rev", 4)).toEqual({ char: "/", query: "rev", start: 0 });
    expect(triggerAt("run /rev", 8)).toBeNull();
    expect(triggerAt("please $dep now", 11)).toEqual({ char: "$", query: "dep", start: 7 });
    expect(triggerAt("costs $5", 8)).toBeNull();
    expect(triggerAt("hello", 5)).toBeNull();
    expect(triggerAt("", 0)).toBeNull();
  });

  it("filters commands and skills separately, prefix first", () => {
    expect(filterCommands(cmds, { char: "/", query: "rev", start: 0 }).map((c) => c.name)).toEqual(["review", "preview-pr"]);
    expect(filterCommands(cmds, { char: "$", query: "", start: 0 }).map((c) => c.name)).toEqual(["deploy"]);
    expect(filterCommands(cmds, { char: "/", query: "agents", start: 0 }).map((c) => c.name)).toEqual(["init"]);
  });

  it("replaces the trigger token", () => {
    expect(applyCompletion("/rev", 4, { char: "/", query: "rev", start: 0 }, "review")).toEqual({ text: "/review ", caret: 8 });
    expect(applyCompletion("do $de now", 6, { char: "$", query: "de", start: 3 }, "deploy")).toEqual({ text: "do $deploy now", caret: 11 });
  });

  it("recalls prompts up and back down to the draft", () => {
    const history = ["first", "second"];
    const up1 = recallStep(history, RECALL_IDLE, "up", "draft")!;
    expect(up1.text).toBe("second");
    const up2 = recallStep(history, up1.state, "up", up1.text)!;
    expect(up2.text).toBe("first");
    expect(recallStep(history, up2.state, "up", up2.text)).toBeNull();
    const down1 = recallStep(history, up2.state, "down", "first")!;
    expect(down1.text).toBe("second");
    const down2 = recallStep(history, down1.state, "down", "second")!;
    expect(down2).toEqual({ state: RECALL_IDLE, text: "draft" });
    expect(recallStep(history, RECALL_IDLE, "down", "x")).toBeNull();
  });

  it("names pastes and keeps the 32 KiB threshold", () => {
    expect(PASTE_ATTACH_BYTES).toBe(32768);
    expect(pastedName(new Date(2026, 0, 2, 3, 4, 5))).toBe("pasted-20260102-030405.txt");
  });
});

describe("palette", () => {
  it("ranks prefix, word, substring, then subsequence matches", () => {
    expect(matchScore("New thread", "new")).toBe(0);
    expect(matchScore("Fix login bug", "nwthr")).toBeNull();
    expect(matchScore("New thread", "nwthr")).toBeGreaterThanOrEqual(10);
    const titles = ["Refactor parser", "parser bug", "the sparser", "p a r s e r"];
    expect(rank(titles, (t) => t, "parser")).toEqual(["parser bug", "Refactor parser", "the sparser", "p a r s e r"]);
    expect(rank(titles, (t) => t, "")).toEqual(titles);
  });
});

describe("notifications", () => {
  const t = (over: Partial<ThreadSummary> = {}): ThreadSummary => ({
    thread_id: "T",
    title: "Fix CI",
    status: "running",
    selection: { harness: { kind: "claude" }, mode: "auto" },
    head_seq: 1,
    created_ms: 0,
    updated_ms: 0,
    ...over,
  });
  const ctx: NotifyContext = { envId: "E", envLabel: "devbox", focusedThread: null, prefs: DEFAULT_PREFS.notify };

  it("notifies on finish, input needed and failure", () => {
    expect(notificationFor(t(), t({ status: "idle" }), ctx)).toMatchObject({ kind: "turnCompleted", title: "Fix CI finished", body: "devbox" });
    expect(notificationFor(t(), t({ status: "waiting_for_approval" }), ctx)?.kind).toBe("needsInput");
    expect(notificationFor(t(), t({ status: "waiting_for_input" }), ctx)?.title).toBe("Fix CI has a question for you");
    expect(notificationFor(t(), t({ status: "error" }), ctx)?.kind).toBe("failed");
  });

  it("stays quiet when it should", () => {
    expect(notificationFor(undefined, t({ status: "idle" }), ctx)).toBeNull();
    expect(notificationFor(t(), t({ status: "idle", archived_ms: 1 }), ctx)).toBeNull();
    expect(notificationFor(t(), t({ status: "idle" }), { ...ctx, focusedThread: "T" })).toBeNull();
    expect(notificationFor(t(), t({ status: "interrupted" }), ctx)).toBeNull();
    expect(notificationFor(t({ status: "idle" }), t({ status: "running" }), ctx)).toBeNull();
    expect(notificationFor(t(), t({ status: "idle" }), { ...ctx, prefs: { ...ctx.prefs, turnCompleted: false } })).toBeNull();
    expect(notificationFor(t(), t({ status: "idle" }), { ...ctx, prefs: { ...ctx.prefs, enabled: false } })).toBeNull();
    expect(notificationFor(t({ status: "waiting_for_approval" }), t({ status: "waiting_for_input" }), ctx)).toBeNull();
  });

  it("counts threads waiting on the user for the title badge", () => {
    expect(attentionCount([t({ status: "waiting_for_input" }), t({ status: "waiting_for_approval", archived_ms: 3 }), t()])).toBe(1);
    expect(badgeTitle("tandem", 2)).toBe("(2) tandem");
    expect(badgeTitle("tandem", 0)).toBe("tandem");
  });
});

describe("selection and prefs", () => {
  it("round-trips harness keys", () => {
    expect(harnessKey({ kind: "acp", agent: "gemini" })).toBe("acp:gemini");
    expect(parseHarnessKey("acp:gemini")).toEqual({ kind: "acp", agent: "gemini" });
    expect(parseHarnessKey("claude")).toEqual({ kind: "claude" });
    expect(harnessKey(null)).toBe("");
  });

  it("takes each harness's default account from account.list, not a hardcoded id", () => {
    const row = (id: string, kind: "claude" | "codex", is_default: boolean) =>
      ({ account_id: id, harness: { kind }, label: id, is_default }) as never;
    const accounts = [row("CLAUDE0", "claude", true), row("CODEX0", "codex", true), row("WORK", "claude", false)];
    expect(defaultAccountId(accounts, { kind: "codex" })).toBe("CODEX0");
    expect(defaultAccountId(accounts, { kind: "claude" })).toBe("CLAUDE0");
    // Daemons without account.list (pre-M2) fall back to their shared account 0.
    expect(defaultAccountId([], { kind: "claude" })).toBe(LEGACY_ACCOUNT0_ID);
    expect(defaultAccountId(undefined, { kind: "claude" })).toBe(LEGACY_ACCOUNT0_ID);
  });

  it("computes context use", () => {
    expect(contextFraction({ input: 0, output: 0, context_used: 50_000, context_window: 200_000 } as never)).toEqual({ fraction: 0.25, used: 50_000, window: 200_000 });
    expect(contextFraction({ input: 0, output: 0 } as never)).toBeNull();
    expect(formatTokens(1234)).toBe("1.2k");
    expect(formatTokens(200_000)).toBe("200k");
    expect(formatTokens(2_500_000)).toBe("2.5M");
  });

  it("parses device prefs defensively", () => {
    expect(parsePrefs(null)).toEqual(DEFAULT_PREFS);
    expect(parsePrefs("not json")).toEqual(DEFAULT_PREFS);
    expect(parsePrefs('{"enterWhileRunning":"steer","notify":{"failed":false}}')).toEqual({
      ...DEFAULT_PREFS,
      enterWhileRunning: "steer",
      notify: { ...DEFAULT_PREFS.notify, failed: false },
    });
  });

  it("groups daemon settings by their first key segment", () => {
    const s = (key: string): SettingInfo => ({ key, kind: { type: "bool" }, default: false, doc: "" });
    expect(groupSettings([s("defaults.harness"), s("defaults.mode"), s("telemetry"), s("share.allow")]).map(([g, l]) => [g, l.length])).toEqual([
      ["defaults", 2],
      ["general", 1],
      ["share", 1],
    ]);
  });
});

describe("default account id", () => {
  it("is the daemon's AccountId::from_parts(0, [0; 10])", async () => {
    const { encodeId, idBytesFromParts } = await import("../lib/ids");
    expect(encodeId(idBytesFromParts(0, new Uint8Array(10)))).toBe("0000000000E008000000000000");
  });
});
