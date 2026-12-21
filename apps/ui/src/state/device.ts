import { createSignal } from "solid-js";

/**
 * Per-device preferences (SPEC §9 "device" scope): they never reach the daemon, so they live in
 * localStorage and fall back to defaults when storage is blocked.
 */
export interface DevicePrefs {
  /** What Enter does while a turn runs: queue the prompt behind it, or steer the running turn. */
  enterWhileRunning: "queue" | "steer";
  /** Desktop notifications (R6 §3.21). */
  notify: {
    enabled: boolean;
    turnCompleted: boolean;
    needsInput: boolean;
    failed: boolean;
  };
  /** Onboarding finished or dismissed. */
  onboarded: boolean;
}

export const DEFAULT_PREFS: DevicePrefs = {
  enterWhileRunning: "queue",
  notify: { enabled: true, turnCompleted: true, needsInput: true, failed: true },
  onboarded: false,
};

const KEY = "tandem.device";

function storage(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export function parsePrefs(raw: string | null): DevicePrefs {
  if (!raw) return structuredClone(DEFAULT_PREFS);
  try {
    const v = JSON.parse(raw) as Partial<DevicePrefs>;
    return {
      enterWhileRunning: v.enterWhileRunning === "steer" ? "steer" : "queue",
      notify: { ...DEFAULT_PREFS.notify, ...(typeof v.notify === "object" && v.notify ? v.notify : {}) },
      onboarded: v.onboarded === true,
    };
  } catch {
    return structuredClone(DEFAULT_PREFS);
  }
}

const [prefs, setPrefsSignal] = createSignal<DevicePrefs>(parsePrefs(storage()?.getItem(KEY) ?? null));

export { prefs };

export function updatePrefs(fn: (p: DevicePrefs) => DevicePrefs): void {
  const next = fn(prefs());
  setPrefsSignal(next);
  try {
    storage()?.setItem(KEY, JSON.stringify(next));
  } catch {
    // Storage full or blocked: the preference lasts for this session only.
  }
}
