import type { ApprovalDecision, ApprovalOption, OpenRequest, Question, RequestAnswer, RequestKind, Resolution } from "../../gen/proto";

/** R6 §3.13 request kinds, as the UI names them. */
export const KIND_LABEL: Record<RequestKind, string> = {
  command: "Run a command",
  "file-read": "Read a file",
  "file-change": "Change files",
  "mcp-elicitation": "MCP server asks",
  permission: "Permission",
  "user-input": "Question",
};

const DECISION_LABEL: Record<ApprovalDecision, string> = {
  accept: "Allow",
  acceptForSession: "Allow for this session",
  acceptAlways: "Always allow",
  decline: "Deny",
  cancel: "Cancel",
};

/** Kinds answered with an approval decision (the rest are questions and elicitations). */
export function isApproval(kind: RequestKind): boolean {
  return kind !== "user-input" && kind !== "mcp-elicitation";
}

/** The harness's own option labels when it sent any, else the standard set for the kind. */
export function approvalOptions(req: OpenRequest): ApprovalOption[] {
  if (req.options?.length) return req.options;
  const base: ApprovalDecision[] = ["accept", "acceptForSession", "decline"];
  return base.map((decision) => ({ decision, label: DECISION_LABEL[decision] }));
}

export function decisionLabel(d: ApprovalDecision): string {
  return DECISION_LABEL[d];
}

/** Draft answers for a question form: question id → selected labels or free text. */
export type Draft = Record<string, { selected: string[]; text: string }>;

export function emptyDraft(questions: readonly Question[]): Draft {
  const d: Draft = {};
  for (const q of questions) d[q.id] = { selected: [], text: "" };
  return d;
}

/**
 * The `answers` map for `RequestAnswer::Input`: a single-select question answers with its label
 * (or the free text when nothing was picked), a multi-select one with the list of labels plus
 * any free text.
 */
export function buildInputAnswer(questions: readonly Question[], draft: Draft): { answers: Record<string, unknown>; missing: string[] } {
  const answers: Record<string, unknown> = {};
  const missing: string[] = [];
  for (const q of questions) {
    const d = draft[q.id] ?? { selected: [], text: "" };
    const text = d.text.trim();
    if (q.multi_select) {
      const list = [...d.selected, ...(text ? [text] : [])];
      if (list.length === 0) missing.push(q.id);
      answers[q.id] = list;
    } else {
      const v = d.selected[0] ?? text;
      if (!v) missing.push(q.id);
      answers[q.id] = v;
    }
  }
  return { answers, missing };
}

/** "Allowed by user", "Withdrawn by the agent", ... for the one-answer-wins display. */
export function describeResolution(r: Resolution): string {
  switch (r.type) {
    case "withdrawn":
      return "Withdrawn by the agent";
    case "interrupted":
      return "Cancelled: the turn ended";
    case "answered": {
      const who = r.by.name ?? (r.by.kind === "human" ? "someone" : r.by.kind);
      return `${answerVerb(r.answer)} by ${who}`;
    }
  }
}

function answerVerb(a: RequestAnswer): string {
  switch (a.type) {
    case "approval":
      if (a.decision === "decline") return a.feedback ? "Denied with feedback" : "Denied";
      if (a.decision === "cancel") return "Cancelled";
      return a.decision === "accept" ? "Allowed" : `${DECISION_LABEL[a.decision]}`;
    case "input":
      return "Answered";
    case "elicitation":
      return a.action === "accept" ? "Accepted" : a.action === "decline" ? "Declined" : "Cancelled";
  }
}
