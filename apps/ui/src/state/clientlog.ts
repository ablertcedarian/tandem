import { createSignal } from "solid-js";

/** Errors this client showed, with trace ids, for the diagnostics view (SPEC §11.4). */
export interface ClientLogEntry {
  atMs: number;
  env: string;
  message: string;
}

const MAX_ENTRIES = 200;
const [entries, setEntries] = createSignal<ClientLogEntry[]>([]);

export const clientLog = entries;

export function logClientError(env: string, message: string, now = Date.now()): void {
  setEntries((list) => [...list.slice(-(MAX_ENTRIES - 1)), { atMs: now, env, message }]);
}

export function clearClientLog(): void {
  setEntries([]);
}
