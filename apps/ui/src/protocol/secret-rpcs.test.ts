import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";
import { CHANNEL_ZERO_RPCS } from "./secret-rpcs";

const FIXTURE = resolve(
  __dirname,
  "../../../../crates/tandem-proto/tests/golden/channels/secret_rpcs.json",
);

describe("channel-0 RPC list", () => {
  it("matches the list Rust generates from Rpc::carries_secret / reply_is_secret", () => {
    const fixture = JSON.parse(readFileSync(FIXTURE, "utf8")) as { channel_zero: string[] };
    expect([...CHANNEL_ZERO_RPCS].sort()).toEqual([...fixture.channel_zero].sort());
  });
});
