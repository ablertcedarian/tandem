import type { AuditAction, AuditEntry } from "../../gen/proto";

/** Audit rows as sentences (SPEC §10.3 "audit log of member actions"). */
export const ACTION_LABEL: Record<AuditAction, string> = {
  device_enrolled: "enrolled a device",
  device_revoked: "revoked a device",
  pairing_refused: "pairing refused",
  invite_created: "created an invite",
  invite_revoked: "revoked an invite",
  knocked: "knocked",
  admitted: "admitted",
  refused: "refused",
  joined: "joined",
  left: "left",
  role_changed: "changed a role",
  cap_changed: "changed a cap",
  quota_changed: "changed a quota",
  quota_exceeded: "hit a quota",
  prompted: "prompted",
  steered: "steered",
  stopped: "stopped a turn",
  approved: "approved",
  declined: "declined",
  answered: "answered",
  taint_cleared: "cleared the taint",
  pty_view_changed: "changed PTY viewing",
  sharing_stopped: "stopped sharing",
  port_shared: "shared a port",
  forbidden: "was refused",
  commented: "commented",
  queue_edited: "changed the queue",
  uploaded: "uploaded a file",
};

/** Actions that are someone being stopped or going over a limit (shown as warnings). */
export const WARNING_ACTIONS: ReadonlySet<AuditAction> = new Set(["forbidden", "pairing_refused", "quota_exceeded", "refused"]);

export type AuditFilter = "all" | "people" | "refusals";

export function filterEntries(entries: AuditEntry[], f: AuditFilter): AuditEntry[] {
  if (f === "refusals") return entries.filter((e) => WARNING_ACTIONS.has(e.action));
  if (f === "people") return entries.filter((e) => e.actor.kind !== "system");
  return entries;
}

/** Appends a page (newest first), dropping rows already held. */
export function mergePage(held: AuditEntry[], page: AuditEntry[]): AuditEntry[] {
  const seen = new Set(held.map((e) => e.audit_seq));
  return [...held, ...page.filter((e) => !seen.has(e.audit_seq))].sort((a, b) => b.audit_seq - a.audit_seq);
}

export function formatTime(ms: number): string {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}
