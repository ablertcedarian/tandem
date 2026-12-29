import { describe, expect, it } from "vitest";
import type { EventEnvelope, ItemSnapshot, ThreadSnapshot, ThreadSummary } from "../../gen/proto";
import { ThreadModel } from "../../state/thread";
import { rewindCanRestoreFiles, rewindOffer, rewindPoints, rewindSummary } from "./rewind";

const TID = "01KBGR4F01E40R2081040G2081";
const RUN1 = "01KBGR4F04EG2881040G208104";
const RUN2 = "01KBGR4F04EG2881040G208105";

const summary: ThreadSummary = {
  thread_id: TID,
  title: "t",
  status: "idle",
  selection: { harness: { kind: "claude" }, mode: "approval-required" },
  head_seq: 10,
  created_ms: 0,
  updated_ms: 0,
};

function item(id: string, kind: ItemSnapshot["kind"], ordinal: number, run: string | null, status: ItemSnapshot["status"] = "completed"): ItemSnapshot {
  return { item_id: id, run_id: run, ordinal, kind, status, meta: {}, text: id, text_len: id.length };
}

function snapshot(items: ItemSnapshot[], active_run: string | null = null): ThreadSnapshot {
  return { thread: summary, head_seq: 10, items, open_requests: [], queue: [], has_more_before: false, active_run };
}

function ev(seq: number, event: EventEnvelope["event"]): EventEnvelope {
  return { thread_id: TID, seq, at_ms: 1000 + seq, event };
}

/** Prompt p1 (run 1), reply, prompt p2 (run 2), a steer s2 in run 2, reply. */
function timeline(active: string | null = null, lastStatus: ItemSnapshot["status"] = "completed"): ThreadModel {
  const t = new ThreadModel(TID);
  t.applySnapshot(
    snapshot(
      [
        item("p1", "user_message", 0, RUN1),
        item("r1", "assistant_message", 1, RUN1),
        item("p2", "user_message", 2, RUN2),
        item("s2", "user_message", 3, RUN2),
        item("r2", "assistant_message", 4, RUN2, lastStatus),
      ],
      active,
    ),
  );
  return t;
}

describe("Rewind to here", () => {
  it("is offered on prompts that started a turn only", () => {
    const t = timeline();
    expect(rewindOffer(t, t.item("p1")!)).toEqual({ offered: true, disabled: null });
    expect(rewindOffer(t, t.item("p2")!)).toEqual({ offered: true, disabled: null });
    expect(rewindOffer(t, t.item("s2")!).offered).toBe(false);
    expect(rewindOffer(t, t.item("r1")!).offered).toBe(false);
  });

  it("says why it is unavailable while a turn or later work is running", () => {
    const running = timeline(RUN2, "in_progress");
    expect(rewindOffer(running, running.item("p1")!)).toEqual({ offered: true, disabled: null, stops: true });
    const background = timeline(null, "in_progress");
    expect(rewindOffer(background, background.item("p2")!)).toEqual({ offered: true, disabled: "Work after this message is still running" });
  });

  it("lists the prompts to go back to, newest first", () => {
    const t = timeline();
    expect(rewindPoints(t).map((i) => i.id)).toEqual(["p2", "p1"]);
  });

  it("knows a live prompt by the run it started", () => {
    const t = timeline();
    t.applyEvent(ev(11, { type: "message.user", item_id: "p3", input: { text: "more" } }));
    expect(rewindOffer(t, t.item("p3")!).offered).toBe(false);
    t.applyEvent(ev(12, { type: "run.started", run_id: "run3", item_id: "p3", initiator: { principal: "p", kind: "human" }, effective_mode: "auto" }));
    expect(rewindOffer(t, t.item("p3")!)).toEqual({ offered: true, disabled: null, stops: true });
    t.applyEvent(ev(13, { type: "run.completed", run_id: "run3", outcome: { type: "completed" } }));
    expect(rewindOffer(t, t.item("p3")!)).toEqual({ offered: true, disabled: null });
  });

  it("offers restoring files only in project threads and says what happens", () => {
    expect(rewindCanRestoreFiles(summary)).toBe(false);
    expect(rewindCanRestoreFiles({ ...summary, project_id: "01KBGR4F06EG2881040G208106" })).toBe(true);
    expect(rewindCanRestoreFiles(null)).toBe(false);
    expect(rewindSummary(false)).toContain("Files are not changed.");
    expect(rewindSummary(false, true)).toContain("The running turn is stopped first.");
    expect(rewindSummary(true)).toContain("Files go back to how they were before it.");
  });
});
