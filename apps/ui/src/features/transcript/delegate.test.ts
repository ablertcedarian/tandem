import { describe, expect, it } from "vitest";
import type { ItemMeta, ThreadSummary } from "../../gen/proto";
import { delegateBadge, delegatedTask, liveChildStatus } from "./delegate";

const meta = (input: unknown, extra: Partial<ItemMeta> = {}): ItemMeta =>
  ({ tool_name: "delegate_task", mcp_server: "tandem", input, ...extra }) as ItemMeta;

describe("delegated tasks", () => {
  it("reads the child thread, harness and model from the item", () => {
    const t = delegatedTask(meta({ child_thread_id: "T1", harness: "codex", model: "gpt-5.5", workspace: "worktree" }));
    expect(t).toEqual({ childThreadId: "T1", harness: "Codex", model: "gpt-5.5", workspace: "worktree" });
    expect(delegateBadge(t!)).toBe("Codex · gpt-5.5");
    const g = delegatedTask(meta({ child_thread_id: "T2", harness: "antigravity" }));
    expect(g?.harness).toBe("Gemini");
    expect(g?.workspace).toBe("shared");
    expect(delegateBadge(g!)).toBe("Gemini");
  });

  it("ignores native subagents and malformed input", () => {
    expect(delegatedTask({ title: "Explore" } as ItemMeta)).toBeNull();
    expect(delegatedTask(meta({ harness: "codex" }))).toBeNull();
    expect(delegatedTask(meta(null))).toBeNull();
    expect(delegatedTask(meta({ child_thread_id: "T" }, { mcp_server: "linear" }))).toBeNull();
  });

  it("shows the child's live status only while the item runs", () => {
    const child = { status: "waiting_for_approval" } as ThreadSummary;
    expect(liveChildStatus(child, true)).toEqual({ status: "waiting_for_approval", label: "needs approval" });
    expect(liveChildStatus(child, false)).toBeNull();
    expect(liveChildStatus({ status: "idle" } as ThreadSummary, true)).toBeNull();
    expect(liveChildStatus(undefined, true)).toBeNull();
  });
});
