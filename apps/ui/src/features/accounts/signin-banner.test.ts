import { describe, expect, it } from "vitest";
import { failedRunHint, failedRunText, needsSignIn, signInHeadline } from "./model";

describe("failed-run sign-in banner", () => {
  it("names the signed-out harness from the daemon's message", () => {
    const m = "Gemini is signed out on this machine. Sign it in again under Settings → Accounts, then send your message again.";
    expect(needsSignIn(m)).toBe(true);
    expect(signInHeadline(m)).toBe("Gemini is signed out on this machine.");
  });
  it("falls back to a generic headline for an agent's own auth error", () => {
    expect(needsSignIn("401 Unauthorized: invalid api key")).toBe(true);
    expect(signInHeadline("401 Unauthorized: invalid api key")).toBe("This agent needs to be signed in again.");
  });
  it("leaves other failures alone", () => {
    expect(needsSignIn("harness exited (code 1) during the turn")).toBe(false);
    expect(needsSignIn("Codex stopped unexpectedly (code 1) during the turn. Send a message to continue.")).toBe(false);
  });
});

describe("failed-run banner text", () => {
  it("rewords an older daemon's internals with the agent's name", () => {
    expect(failedRunText("harness exited (code 1) during the turn", "Codex")).toBe("Codex stopped unexpectedly (code 1) during the turn.");
    expect(failedRunText("harness exited with code 1", "Claude")).toBe("Claude stopped unexpectedly (code 1) during the turn.");
    expect(failedRunText("the harness went away", "Gemini")).toBe("Gemini stopped responding during the turn.");
    expect(failedRunText("request timed out", "Gemini")).toMatch(/^Gemini stopped waiting: a request timed out\./);
    expect(failedRunText("internal error", "Claude")).toBe("Something went wrong inside tandem.");
  });
  it("keeps the agent's own words", () => {
    expect(failedRunText("API Error: 529 Overloaded", "Claude")).toBe("API Error: 529 Overloaded");
  });
  it("adds a next step only when the message has none", () => {
    expect(failedRunHint("API Error: 529 Overloaded")).toBe("Send a message to continue, or try again.");
    expect(failedRunHint("Codex stopped unexpectedly (code 1) during the turn. Send a message to continue.")).toBeNull();
  });
});
