import { describe, expect, it } from "vitest";
import type { ProjectInfo, ThreadSummary } from "../../gen/proto";
import { ancestorsOf, groupByProject, isWorking, removalSummary, threadTree } from "./model";

const t = (id: string, extra: Partial<ThreadSummary> = {}) => ({ thread_id: id, title: id, ...extra }) as ThreadSummary;
const p = (id: string, name: string) => ({ project_id: id, name, path: `/x/${name}`, created_ms: 0 }) as ProjectInfo;

describe("groupByProject", () => {
  it("groups by project, keeps empty projects, and puts the rest under No project", () => {
    const g = groupByProject([t("a", { project_id: "p1" }), t("b"), t("c", { project_id: "gone" }), t("d", { project_id: "p1" })], [p("p1", "app"), p("p2", "docs")]);
    expect(g.map((x) => [x.label, x.threads.map((y) => y.thread_id)])).toEqual([
      ["app", ["a", "d"]],
      ["docs", []],
      ["No project", ["b", "c"]],
    ]);
  });
});

describe("threadTree", () => {
  const threads = [t("root"), t("other"), t("kid", { parent_thread_id: "root" }), t("grand", { parent_thread_id: "kid" }), t("orphan", { parent_thread_id: "missing" })];

  it("nests sub-threads under their parents", () => {
    expect(threadTree(threads, new Set())).toEqual([
      { id: "root", depth: 0, kids: 1 },
      { id: "kid", depth: 1, kids: 1 },
      { id: "grand", depth: 2, kids: 0 },
      { id: "other", depth: 0, kids: 0 },
      { id: "orphan", depth: 0, kids: 0 },
    ]);
  });

  it("hides the children of collapsed threads", () => {
    expect(threadTree(threads, new Set(["root"])).map((r) => r.id)).toEqual(["root", "other", "orphan"]);
  });

  it("survives a parent cycle", () => {
    const cyc = [t("a", { parent_thread_id: "b" }), t("b", { parent_thread_id: "a" })];
    expect(threadTree(cyc, new Set()).map((r) => r.id).sort()).toEqual(["a", "b"]);
  });

  it("finds ancestors", () => {
    expect(ancestorsOf("grand", threads)).toEqual(["kid", "root"]);
  });
});

describe("removing", () => {
  it("only a thread with a turn under way blocks it", () => {
    for (const status of ["running", "waiting_for_approval", "waiting_for_input"] as const) expect(isWorking(t("a", { status }))).toBe(true);
    for (const status of ["idle", "interrupted"] as const) expect(isWorking(t("a", { status }))).toBe(false);
  });
  it("says what goes with a project", () => {
    expect(removalSummary(0)).toContain("archived");
    expect(removalSummary(1)).toContain("its thread,");
    expect(removalSummary(3)).toContain("3 threads");
  });
});
