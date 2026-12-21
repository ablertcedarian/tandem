import { describe, expect, it } from "vitest";
import { addComposerChip, clearComposerChips, composerChips, composerDraft, promptWithChips, removeComposerChip, setChipStorage, setComposerDraft } from "./composer-chips";

describe("composer chips", () => {
  it("are kept per thread and fold into the prompt", () => {
    const a = addComposerChip("env", "t1", { kind: "diff-comment", label: "a.rs:3", context: "Comment on a.rs line 3:\nfix" });
    addComposerChip("env", "t1", { kind: "diff-comment", label: "b.rs:9", context: "Comment on b.rs line 9:\nrename" });
    addComposerChip("env", "t2", { kind: "x", label: "other", context: "elsewhere" });
    expect(composerChips("env", "t1").map((c) => c.label)).toEqual(["a.rs:3", "b.rs:9"]);
    expect(promptWithChips(composerChips("env", "t1"), "  please  ")).toBe("Comment on a.rs line 3:\nfix\n\nComment on b.rs line 9:\nrename\n\nplease");
    removeComposerChip("env", "t1", a);
    expect(promptWithChips(composerChips("env", "t1"), "")).toBe("Comment on b.rs line 9:\nrename");
    clearComposerChips("env", "t1");
    expect(composerChips("env", "t1")).toEqual([]);
    expect(composerChips("env", "t2")).toHaveLength(1);
    expect(promptWithChips([], "  ")).toBe("");
  });

  it("survive a reload as a draft and are forgotten once sent", () => {
    const mem = new Map<string, string>();
    const store = {
      getItem: (k: string) => mem.get(k) ?? null,
      setItem: (k: string, v: string) => void mem.set(k, v),
      removeItem: (k: string) => void mem.delete(k),
    };
    setChipStorage(store);
    addComposerChip("e", "t", { kind: "diff-comment", label: "a.rs:3", context: "fix", anchor: "a.rs:new:3" });
    expect(mem.get("tandem.chips.e/t")).toContain("a.rs:3");
    // A reload: in-memory lists are gone, storage is not.
    setChipStorage(store);
    const back = composerChips("e", "t");
    expect(back.map((c) => [c.label, c.anchor])).toEqual([["a.rs:3", "a.rs:new:3"]]);
    removeComposerChip("e", "t", back[0]!.id);
    expect(mem.has("tandem.chips.e/t")).toBe(false);
    mem.set("tandem.chips.e/bad", "{not json");
    expect(composerChips("e", "bad")).toEqual([]);
    setChipStorage(null);
  });

  it("keep each thread's typed draft until it is sent", () => {
    const mem = new Map<string, string>();
    setChipStorage({
      getItem: (k: string) => mem.get(k) ?? null,
      setItem: (k: string, v: string) => void mem.set(k, v),
      removeItem: (k: string) => void mem.delete(k),
    });
    setComposerDraft("e", "a", "half a thought");
    setComposerDraft("e", "b", "other thread");
    expect(composerDraft("e", "a")).toBe("half a thought");
    expect(composerDraft("e", "b")).toBe("other thread");
    setComposerDraft("e", "a", "  ");
    expect(composerDraft("e", "a")).toBe("");
    expect(mem.has("tandem.draft.e/a")).toBe(false);
    setChipStorage(null);
  });
});
