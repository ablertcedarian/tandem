import type { PushEnvironment, PushPhase, ThreadStatus, ThreadSummary } from "../../gen/proto";

/**
 * Content-free push on the phone (SPEC §10.7, `docs/M5-INTERFACES.md` §3.5). The native plugin
 * (`apps/mobile/plugins/tandem-push`) asks iOS for an APNs device token; the app registers it
 * with each daemon over the end-to-end session (`push.register`). A notification carries only a
 * fixed phase text and an opaque id; on tap the app reconnects and finds the thread itself over
 * E2E. Nothing about a thread ever goes through Apple or the relay in clear.
 */

export interface DeviceToken {
  token: string;
  environment: PushEnvironment;
  /** The app's bundle id (APNs topic). */
  app_id: string;
}

/** What the plugin reports when the user taps a notification. */
export interface PushTap {
  opaque: string;
  phase: PushPhase;
}

/** Which thread statuses a phase points at, most specific first. */
const PHASE_STATUSES: Partial<Record<PushPhase, ThreadStatus[]>> = {
  waiting_for_approval: ["waiting_for_approval"],
  waiting_for_input: ["waiting_for_input"],
  failed: ["error", "interrupted"],
  completed: ["idle"],
};

export interface TapCandidate {
  envId: string;
  thread: ThreadSummary;
}

/**
 * Picks the thread a tapped notification most likely means, from what the app can see over E2E:
 * the most recently updated thread in the phase's status, across environments. Used until the
 * daemon resolves the opaque id itself (open question in the report: `push.resolve`).
 */
export function routeForTap(tap: PushTap, candidates: TapCandidate[]): TapCandidate | null {
  const statuses = PHASE_STATUSES[tap.phase];
  if (!statuses) return null;
  let best: TapCandidate | null = null;
  for (const c of candidates) {
    if (!statuses.includes(c.thread.status) || c.thread.archived_ms != null) continue;
    if (!best || c.thread.updated_ms > best.thread.updated_ms) best = c;
  }
  return best;
}

/** Remembers which token each environment last accepted, so registration happens once per change. */
export class RegistrationLedger {
  readonly #key = "tandem.push.registered";
  constructor(readonly storage: Pick<Storage, "getItem" | "setItem"> | null = safeStorage()) {}

  #load(): Record<string, { token: string; at: number }> {
    try {
      const v: unknown = JSON.parse(this.storage?.getItem(this.#key) ?? "{}");
      return v && typeof v === "object" ? (v as Record<string, { token: string; at: number }>) : {};
    } catch {
      return {};
    }
  }

  /** True when `envId` must be told about `token` (new, changed, or older than a week). */
  needs(envId: string, token: string, now = Date.now()): boolean {
    const r = this.#load()[envId];
    return !r || r.token !== token || now - r.at > 7 * 24 * 3600 * 1000;
  }

  /** True when `envId` accepted `token` (at any time): the daemons a tap can come from. */
  holds(envId: string, token: string): boolean {
    return this.#load()[envId]?.token === token;
  }

  record(envId: string, token: string, now = Date.now()): void {
    const all = this.#load();
    all[envId] = { token, at: now };
    try {
      this.storage?.setItem(this.#key, JSON.stringify(all));
    } catch {
      // Registering again next launch is harmless.
    }
  }

  forget(envId: string): void {
    const all = this.#load();
    delete all[envId];
    try {
      this.storage?.setItem(this.#key, JSON.stringify(all));
    } catch {
      // ignore
    }
  }
}

function safeStorage(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}
