import { describe, expect, it } from "vitest";
import { asideLimit, asideText, chatTitle, type Exchange, threadMessage } from "./model";

describe("side chat", () => {
  it("asks a first question as is", () => {
    expect(asideText([], "  which file has the router?\n")).toBe("which file has the router?");
  });

  it("carries answered exchanges into a follow-up, skipping pending and failed ones", () => {
    const earlier: Exchange[] = [
      { id: 1, question: "where is auth?", answer: "src/auth.rs" },
      { id: 2, question: "still thinking" },
      { id: 3, question: "broken", error: "unavailable" },
    ];
    expect(asideText(earlier, "and tests?")).toBe("Earlier in this side chat:\n\nQ: where is auth?\nA: src/auth.rs\n\nFollow-up: and tests?");
  });

  it("leaves out the oldest exchanges when the side chat outgrows the limit, never the question", () => {
    const earlier: Exchange[] = [1, 2, 3].map((n) => ({ id: n, question: `q${n}`, answer: `${n}`.repeat(400) }));
    const text = asideText(earlier, "next?", 1100);
    expect(new TextEncoder().encode(text).length).toBeLessThanOrEqual(1100);
    expect(text).toContain("oldest questions are left out");
    expect(text).not.toContain("Q: q1\n");
    expect(text).toContain("Q: q3\n");
    expect(text.endsWith("Follow-up: next?")).toBe(true);
    expect(asideText(earlier, "x".repeat(2000), 1100)).toBe("x".repeat(2000));
  });

  it("reads the limit from a refusal", () => {
    expect(asideLimit("a side question is at most 32768 bytes")).toBe(32768);
    expect(asideLimit("the account is signed out")).toBeNull();
  });

  it("names a tab after its first question", () => {
    expect(chatTitle([], 2)).toBe("Chat 2");
    expect(chatTitle([{ id: 1, question: "where\n is auth?" }], 1)).toBe("where is auth?");
    expect(chatTitle([{ id: 1, question: "a question that goes on for quite a while" }], 1)).toBe("a question that g…");
  });

  it("sends a question and its answer to the thread as one message", () => {
    expect(threadMessage({ id: 1, question: "two\nlines", answer: " The answer. " })).toBe("From a side question:\n\n> two\n> lines\n\nThe answer.");
  });
});
