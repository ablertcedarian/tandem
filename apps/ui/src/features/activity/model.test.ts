import { describe, expect, it } from "vitest";
import { activityVerb, formatElapsed, formatTokens } from "./model";

describe("activity line", () => {
  it("names what the agent is doing", () => {
    expect(activityVerb("running", [])).toBe("Thinking");
    expect(activityVerb("waiting_for_approval", [{ kind: "command", status: "in_progress", parent: null }])).toBe("Waiting for your approval");
    expect(
      activityVerb("running", [
        { kind: "command", status: "in_progress", parent: "sub" },
        { kind: "reasoning", status: "in_progress", parent: null },
      ]),
    ).toBe("Thinking");
    expect(activityVerb("running", [{ kind: "command", status: "in_progress", parent: null }])).toBe("Running a command");
    // A finished step followed by nothing new: still thinking about the next one.
    expect(activityVerb("running", [{ kind: "command", status: "completed", parent: null }])).toBe("Thinking");
    // Stops at the turn's prompt.
    expect(
      activityVerb("running", [
        { kind: "user_message", status: "completed", parent: null },
        { kind: "command", status: "in_progress", parent: null },
      ]),
    ).toBe("Thinking");
  });
  it("formats time and tokens", () => {
    expect(formatElapsed(9_400)).toBe("9s");
    expect(formatElapsed(65_000)).toBe("1m 05s");
    expect(formatElapsed(3_720_000)).toBe("1h 02m");
    expect(formatTokens(850)).toBe("850");
    expect(formatTokens(1_200)).toBe("1.2k");
    expect(formatTokens(34_400)).toBe("34k");
    expect(formatTokens(1_500_000)).toBe("1.5M");
  });
});
