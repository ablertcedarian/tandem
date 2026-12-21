import type { DeviceRecord, PrincipalKind } from "../../gen/proto";

/** The SAS alphabet (`tandem_wire::sas_code`): Crockford base32, 6 characters. */
const SAS_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
export const SAS_LENGTH = 6;

/**
 * What the owner typed, as the daemon compares it: upper case, separators dropped, and the
 * Crockford look-alikes folded (O → 0, I and L → 1). `null` until it is 6 valid characters.
 */
export function normalizeSas(input: string): string | null {
  const s = input
    .toUpperCase()
    .replace(/[\s-]/g, "")
    .replace(/O/g, "0")
    .replace(/[IL]/g, "1");
  if (s.length !== SAS_LENGTH) return null;
  for (const ch of s) if (!SAS_ALPHABET.includes(ch)) return null;
  return s;
}

export const KIND_LABEL: Partial<Record<PrincipalKind, string>> = {
  owner_device: "your device",
  member: "member",
  guest: "guest",
};

/** Your own devices first, then members, then guests; newest first within each. */
export function sortDevices(list: DeviceRecord[]): DeviceRecord[] {
  const rank = (d: DeviceRecord) => (d.principal.kind === "owner_device" ? 0 : d.principal.kind === "member" ? 1 : 2);
  return [...list].sort((a, b) => rank(a) - rank(b) || b.created_ms - a.created_ms);
}

export function upsertDevice(list: DeviceRecord[], d: DeviceRecord): DeviceRecord[] {
  return sortDevices([...list.filter((x) => x.device_id !== d.device_id), d]);
}

/** "just now", "5 min ago", "3 h ago", "2 days ago". */
export function ago(ms: number | null | undefined, now: number): string {
  if (ms == null) return "never";
  const s = Math.max(0, Math.floor((now - ms) / 1000));
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} days ago`;
}
