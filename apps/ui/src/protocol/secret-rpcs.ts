import type { Rpc } from "../gen/proto";

/**
 * RPCs the client sends on channel 0 (secret class, never compressed) once `channels.v1` is
 * negotiated: the call carries a secret (`Rpc::carries_secret`) or its reply does
 * (`Rpc::reply_is_secret`), so the reply comes back on channel 0 too (docs/M5-INTERFACES.md
 * §1.2). TS has no classifier copy; `secret-rpcs.test.ts` compares this list with
 * crates/tandem-proto/tests/golden/channels/secret_rpcs.json, which Rust generates from the
 * classifiers. Owner: wire track (`mux.ts` routes by it).
 */
export const CHANNEL_ZERO_RPCS: ReadonlySet<Rpc["type"]> = new Set<Rpc["type"]>([
  "account.sign_in_complete",
  "account.sign_in_start",
  "invite.create",
  "invite.knock",
  "mcp.add",
  "mcp.export",
  "mcp.import_bundle",
  "mcp.secret_set",
  "mcp.sign_in_complete",
  "mcp.sign_in_start",
  "pairing.claim",
  "pairing.confirm",
  "pairing.start",
  "relay.grant",
]);

/** Whether `rpc` goes on channel 0 under the M5 channel plan. */
export function isChannelZero(rpc: Rpc): boolean {
  return CHANNEL_ZERO_RPCS.has(rpc.type);
}
