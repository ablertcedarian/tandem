import type {
  AccountInfo,
  AccountKind,
  HarnessKind,
  HarnessRef,
  RunOutcome,
  ShellChange,
  SignInChallenge,
  SignInMethod,
  SignInState,
  UsageSnapshot,
} from "../../gen/proto";

/**
 * Pure helpers behind the accounts page (docs/ACCOUNTS.md): which sign-in methods an account
 * supports (matching `crates/tandemd/src/accounts/service.rs` `sign_in_start`), labels, and usage
 * meters.
 */

export function signInMethods(harness: HarnessKind, kind: AccountKind): SignInMethod[] {
  if (harness === "claude") {
    if (kind === "subscription") return ["browser"];
    if (kind === "api_key") return ["api_key", "browser"];
    if (kind === "headless_token") return ["api_key"];
    return [];
  }
  if (harness === "codex") {
    if (kind === "subscription") return ["device_code"];
    if (kind === "api_key") return ["api_key"];
    return [];
  }
  // Antigravity's Google sign-in (`agy acp --login`): open the URL, paste the code back.
  if (harness === "gemini") return kind === "subscription" ? ["browser"] : [];
  return [];
}

export function methodLabel(m: SignInMethod, kind: AccountKind): string {
  switch (m) {
    case "browser":
      return kind === "api_key" ? "Sign in to the Console" : "Sign in with browser";
    case "device_code":
      return "Sign in with a code";
    case "api_key":
      return kind === "headless_token" ? "Paste token" : "Paste API key";
  }
}

/** Kinds offered when adding an account for a harness. */
export function accountKinds(harness: HarnessKind): AccountKind[] {
  if (harness === "claude") return ["subscription", "api_key", "headless_token"];
  if (harness === "codex") return ["subscription", "api_key"];
  // Gemini has one account per machine (Antigravity's keychain login): the default one.
  return [];
}

export function kindLabel(k: AccountKind): string {
  return { subscription: "subscription", api_key: "API key", headless_token: "headless token", gateway: "gateway" }[k];
}

export function authLabel(a: AccountInfo): string {
  return { signed_in: "signed in", signed_out: "signed out", expired: "expired", unknown: "unknown" }[a.auth];
}

export function authClass(a: AccountInfo): string {
  return a.auth === "signed_in" ? "status-running" : a.auth === "expired" ? "status-error" : a.auth === "signed_out" ? "status-waiting" : "";
}

/** "in 3h 20m", "in 2d 4h", "now". */
export function formatReset(resetMs: number, nowMs: number): string {
  const mins = Math.max(0, Math.round((resetMs - nowMs) / 60_000));
  if (mins === 0) return "now";
  const d = Math.floor(mins / 1440);
  const h = Math.floor((mins % 1440) / 60);
  const m = mins % 60;
  if (d > 0) return `in ${d}d ${h}h`;
  if (h > 0) return `in ${h}h ${m}m`;
  return `in ${m}m`;
}

export interface Meter {
  label: string;
  percent: number;
  resets: string | null;
  level: "ok" | "warn" | "full";
}

export function meters(u: UsageSnapshot, nowMs: number): Meter[] {
  return u.windows.map((w) => {
    const percent = Math.min(100, Math.max(0, Math.round(w.used_percent)));
    return {
      label: w.label,
      percent,
      resets: w.reset_ms == null ? null : formatReset(w.reset_ms, nowMs),
      level: percent >= 100 ? "full" : percent >= 80 ? "warn" : "ok",
    };
  });
}

/** A pasted value must be non-empty; the page never echoes it back. */
export function canSubmitSecret(method: SignInMethod, value: string, pasteBack: boolean): boolean {
  if (method === "api_key" || pasteBack) return value.trim().length > 0;
  return true;
}

/**
 * What the accounts page shows, kept live from the shell stream: accounts, the latest usage
 * per account, and sign-ins the daemon is running (started from any device, answerable from
 * any device).
 */
export interface AccountsView {
  accounts: AccountInfo[];
  usage: Record<string, UsageSnapshot>;
  flows: Record<string, { challenge: SignInChallenge; state: SignInState }>;
}

export const emptyView: AccountsView = { accounts: [], usage: {}, flows: {} };

/** Folds one shell change into the view; changes for other features return it unchanged. */
export function applyShellChange(v: AccountsView, c: ShellChange): AccountsView {
  switch (c.type) {
    case "account_upsert": {
      const i = v.accounts.findIndex((a) => a.account_id === c.account.account_id);
      const accounts = i < 0 ? [...v.accounts, c.account] : v.accounts.map((a, j) => (j === i ? c.account : a));
      return { ...v, accounts };
    }
    case "account_removed": {
      const usage = { ...v.usage };
      const flows = { ...v.flows };
      delete usage[c.account_id];
      delete flows[c.account_id];
      return { accounts: v.accounts.filter((a) => a.account_id !== c.account_id), usage, flows };
    }
    case "usage":
      return { ...v, usage: { ...v.usage, [c.usage.account_id]: c.usage } };
    case "sign_in": {
      const flows = { ...v.flows };
      // Only a pending flow needs an answer; settled ones are reflected by `account_upsert`.
      if (c.state.type === "pending") flows[c.account_id] = { challenge: c.challenge, state: c.state };
      else delete flows[c.account_id];
      return { ...v, flows };
    }
    default:
      return v;
  }
}

function sameHarness(a: HarnessRef, b: HarnessRef): boolean {
  return a.kind === b.kind && (a.agent ?? null) === (b.agent ?? null);
}

/** Accounts a usage-limited thread can continue on: same harness, signed in, not the one that hit the limit. */
export function continueTargets(accounts: AccountInfo[], harness: HarnessRef, limited: string): AccountInfo[] {
  return accounts.filter((a) => a.account_id !== limited && a.auth === "signed_in" && sameHarness(a.harness, harness));
}

/** The usage-limit outcome of a run, if that is how it ended. */
export function usageLimit(o: RunOutcome | null): Extract<RunOutcome, { type: "usage_limit" }> | null {
  return o?.type === "usage_limit" ? o : null;
}

/** A failure that a fresh sign-in fixes: the daemon's "… is signed out …", or an agent's own auth error. */
export function needsSignIn(message: string): boolean {
  return /signed out|auth|log ?in|sign ?in|credential|api key/i.test(message);
}

/** "Gemini is signed out on this machine." from the daemon's message, or a generic line. */
export function signInHeadline(message: string): string {
  const m = /^(.+? is signed out on this machine\.)/.exec(message);
  return m ? m[1]! : "This agent needs to be signed in again.";
}

/**
 * A failed run's message in plain words. New daemons already say what happened; older ones sent
 * bare internals ("harness exited (code 1) during the turn", "request timed out"), reworded here.
 */
export function failedRunText(message: string, agent: string): string {
  const m = message.trim();
  const exited = /^harness exited(?: with)? \(?([^)]*?)\)?(?: during the turn)?$/i.exec(m);
  if (exited) return `${agent} stopped unexpectedly (${exited[1]}) during the turn.`;
  if (/^(the harness went away|the harness exited)$/i.test(m)) return `${agent} stopped responding during the turn.`;
  if (/^request timed out$/i.test(m))
    return `${agent} stopped waiting: a request timed out. If an approval was open, no one answered it in time.`;
  if (/^internal error$/i.test(m)) return "Something went wrong inside tandem.";
  return m;
}

/** What to do after a failed run, unless the message already says. */
export function failedRunHint(text: string): string | null {
  return /send a message|try again|sign it in/i.test(text) ? null : "Send a message to continue, or try again.";
}
