import type { AccountInfo, HarnessKind, HarnessRef, RuntimeMode, TokenUsage } from "../../gen/proto";
import { encodeId, idBytesFromParts } from "../../lib/ids";

/** R6 §3.13 labels; Auto is labelled slower because Codex reviews each tool call with a model. */
export const MODE_LABEL: Record<RuntimeMode, string> = {
  "approval-required": "Supervised",
  "auto-accept-edits": "Auto-accept edits",
  auto: "Auto (model-reviewed, slower)",
  "full-access": "Full access",
};

const KIND_LABEL: Record<HarnessKind, string> = { claude: "Claude Code", codex: "Codex", acp: "ACP", gemini: "Gemini" };

/** A stable string for a harness reference (`claude`, `acp:gemini`). */
export function harnessKey(h: HarnessRef | null | undefined): string {
  if (!h) return "";
  return h.agent ? `${h.kind}:${h.agent}` : h.kind;
}

export function parseHarnessKey(key: string): HarnessRef {
  const at = key.indexOf(":");
  if (at < 0) return { kind: key as HarnessKind };
  return { kind: key.slice(0, at) as HarnessKind, agent: key.slice(at + 1) };
}

export function harnessLabel(h: HarnessRef): string {
  if (h.kind === "acp" && h.agent) return h.agent;
  return KIND_LABEL[h.kind] ?? h.kind;
}

/** Share of the context window in use, or null when the harness has not said. */
export function contextFraction(u: TokenUsage | null | undefined): { fraction: number; used: number; window: number } | null {
  if (!u || u.context_window == null || u.context_used == null || u.context_window <= 0) return null;
  return { fraction: Math.min(1, u.context_used / u.context_window), used: u.context_used, window: u.context_window };
}

export function formatTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(n >= 10_000 ? 0 : 1)}k`;
  return String(n);
}

/**
 * Fallback for daemons without `account.list` (pre-M2): their account 0 is
 * `AccountId::from_parts(0, [0; 10])` for every harness. Daemons that list accounts name each
 * harness's default account themselves (`is_default`), and that id always wins.
 */
export const LEGACY_ACCOUNT0_ID = encodeId(idBytesFromParts(0, new Uint8Array(10)));

/** The default account id for `harness`: the daemon's `is_default` row, else the legacy id. */
export function defaultAccountId(accounts: readonly AccountInfo[] | undefined, harness: HarnessRef | undefined): string {
  const row = (accounts ?? []).find((a) => a.is_default && harnessKey(a.harness) === harnessKey(harness));
  return row?.account_id ?? LEGACY_ACCOUNT0_ID;
}
