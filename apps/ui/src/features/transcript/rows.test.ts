import { describe, expect, it } from "vitest";
import { foldRows, type RowInput, sameRow, toolQuestions } from "./rows";

describe("sameRow", () => {
  const items = (statuses: RowInput["status"][]): RowInput[] => [
    { id: "u", kind: "user_message", status: "completed", runId: "r1", parentId: null },
    ...statuses.map((status, i) => ({ id: `t${i}`, kind: "reasoning" as const, status, runId: "r1", parentId: null })),
    { id: "a", kind: "assistant_message", status: "in_progress", runId: "r1", parentId: null },
  ];
  it("keeps rows whose rendering did not change across refolds", () => {
    const before = foldRows(items(["completed", "in_progress"]), "r1", new Map([["g:t0", true]])).rows;
    const after = foldRows(items(["completed", "completed"]), "r1", new Map([["g:t0", true]])).rows;
    expect(before.length).toBe(after.length);
    for (let i = 0; i < before.length; i++) expect(sameRow(before[i], after[i])).toBe(true);
  });
  it("notices a group opening or growing", () => {
    const closed = foldRows(items(["completed", "completed"]), "r1", new Map()).rows.find((r) => r.type === "group");
    const open = foldRows(items(["completed", "completed"]), "r1", new Map([["g:t0", true]])).rows.find((r) => r.type === "group");
    const grown = foldRows(items(["completed", "completed", "completed"]), "r1", new Map()).rows.find((r) => r.type === "group");
    expect(sameRow(closed, open)).toBe(false);
    expect(sameRow(closed, grown)).toBe(false);
    expect(sameRow(closed, undefined)).toBe(false);
  });
});

describe("artifact rows", () => {
  const run = (pinned: boolean): RowInput[] => [
    { id: "c1", kind: "command", status: "completed", runId: "r1", parentId: null },
    { id: "w", kind: "file_change", status: "completed", runId: "r1", parentId: null, pinned },
    { id: "c2", kind: "command", status: "completed", runId: "r1", parentId: null },
    { id: "c3", kind: "command", status: "completed", runId: "r1", parentId: null },
  ];
  it("an edit that made an artifact stays a row of its own, between groups", () => {
    expect(foldRows(run(false), null, new Map()).rows.map((r) => r.id)).toEqual(["g:c1"]);
    expect(foldRows(run(true), null, new Map()).rows.map((r) => r.id)).toEqual(["c1", "w", "g:c2"]);
  });
  it("and is not hidden with the successful steps", () => {
    expect(foldRows(run(true), null, new Map(), "hide_successful").rows.map((r) => r.id)).toEqual(["w"]);
  });
});

describe("question tool calls", () => {
  it("reads the questions and options of Gemini's ask_question", () => {
    const input = {
      questions: [
        { question: "Which path should we build?", options: ["WireGuard", "HTTPS"], is_multi_select: false },
        { question: "Which traffic?", options: [{ label: "Both" }, 3, ""], is_multi_select: true },
        { options: ["no question text"] },
      ],
    };
    expect(toolQuestions({ input })).toEqual([
      { question: "Which path should we build?", options: ["WireGuard", "HTTPS"], multi: false },
      { question: "Which traffic?", options: ["Both"], multi: true },
    ]);
  });
  it("leaves Claude's AskUserQuestion to its request card", () => {
    const input = { questions: [{ question: "Tea or coffee?", options: [{ label: "Tea" }], multiSelect: false }] };
    expect(toolQuestions({ tool_name: "AskUserQuestion", input })).toEqual([]);
  });
  it("is empty for other tool inputs", () => {
    expect(toolQuestions({ input: { command: "ls" } })).toEqual([]);
    expect(toolQuestions({ input: "questions" })).toEqual([]);
    expect(toolQuestions({ input: { questions: "x" } })).toEqual([]);
    expect(toolQuestions({})).toEqual([]);
  });
});
