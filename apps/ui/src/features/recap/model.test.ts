import { describe, expect, it } from "vitest";
import { lastRunId, recapHidden, recapStale } from "./model";

const recap = { goal: "g", state: "s", run_id: "r2", made_ms: 1 };

describe("recap", () => {
  it("is current only while it covers the newest run", () => {
    const items = [{ runId: "r1" }, { runId: "r2" }, { runId: null }, undefined];
    expect(lastRunId(items)).toBe("r2");
    expect(recapStale(recap, lastRunId(items))).toBe(false);
    expect(recapStale(recap, lastRunId([...items, { runId: "r3" }]))).toBe(true);
    expect(recapStale(recap, lastRunId([]))).toBe(false);
  });

  it("steps aside while the agent works or waits", () => {
    expect(recapHidden("idle", null)).toBe(false);
    expect(recapHidden("error", null)).toBe(false);
    expect(recapHidden("idle", "r3")).toBe(true);
    expect(recapHidden("waiting_for_approval", null)).toBe(true);
  });
});
