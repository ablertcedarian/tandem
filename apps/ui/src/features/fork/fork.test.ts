import { describe, expect, it } from "vitest";
import { asideText, type Exchange, threadMessage } from "./model";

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

  it("sends a question and its answer to the thread as one message", () => {
    expect(threadMessage({ id: 1, question: "two\nlines", answer: " The answer. " })).toBe("From a side question:\n\n> two\n> lines\n\nThe answer.");
  });
});
