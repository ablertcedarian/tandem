import { describe, expect, it } from "vitest";
import type { AuditEntry } from "../../gen/proto";
import { ACTION_LABEL, filterEntries, mergePage } from "./model";

const e = (seq: number, action: AuditEntry["action"], kind: AuditEntry["actor"]["kind"] = "guest"): AuditEntry => ({
  audit_seq: seq,
  at_ms: seq,
  actor: { principal: "P", kind, name: "Bob" },
  action,
});

describe("audit", () => {
  it("labels every action", () => {
    expect(ACTION_LABEL.taint_cleared).toBe("cleared the taint");
    expect(Object.values(ACTION_LABEL).every((l) => l.length > 0)).toBe(true);
  });

  it("filters refusals and people", () => {
    const rows = [e(3, "forbidden"), e(2, "prompted"), e(1, "invite_created", "system")];
    expect(filterEntries(rows, "refusals").map((r) => r.audit_seq)).toEqual([3]);
    expect(filterEntries(rows, "people").map((r) => r.audit_seq)).toEqual([3, 2]);
    expect(filterEntries(rows, "all")).toHaveLength(3);
  });

  it("merges pages newest first without duplicates", () => {
    expect(mergePage([e(5, "joined"), e(4, "prompted")], [e(4, "prompted"), e(3, "left")]).map((r) => r.audit_seq)).toEqual([5, 4, 3]);
  });
});
