import { readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { Ajv, type ValidateFunction } from "ajv";
import { createGenerator } from "ts-json-schema-generator";
import { beforeAll, describe, expect, it } from "vitest";
import type { ClientMsg, ServerMsg } from "../gen/proto";
import { RPC_TYPES } from "../state/rpc-kinds";
import { decodePayload, encodePayload } from "./codec";

/**
 * TS half of the golden round trip (SPEC §2): every message Rust encoded into
 * crates/tandem-proto/tests/golden must decode against the generated TS types. The types are
 * turned into a JSON Schema with `additionalProperties: false`, so a field the TS side does not
 * know, a missing required field or a wrong tag fails here, not in a user's transcript.
 */

const GOLDEN = resolve(__dirname, "../../../../crates/tandem-proto/tests/golden");
const PROTO_TS = resolve(__dirname, "../gen/proto.ts");
const CLIENT_DIRS = ["rpc", "client"];
const SERVER_DIRS = ["ok", "event", "server", "extra"];

type Schema = { definitions?: Record<string, { anyOf?: { properties?: { type?: { const?: string } } }[] }> };

function schemaFor(type: string): Schema & object {
  return createGenerator({
    path: PROTO_TS,
    type,
    skipTypeCheck: true,
    additionalProperties: false,
    expose: "export",
    topRef: false,
    jsDoc: "none",
  }).createSchema(type) as Schema & object;
}

function fixtures(dir: string): { name: string; bytes: Buffer }[] {
  return readdirSync(join(GOLDEN, dir))
    .filter((f) => f.endsWith(".json"))
    .sort()
    .map((f) => ({ name: `${dir}/${f}`, bytes: readFileSync(join(GOLDEN, dir, f)) }));
}

/** The `type` tags a union in the schema can take. */
function tags(schema: Schema, def: string): string[] {
  return (schema.definitions?.[def]?.anyOf ?? []).map((v) => v.properties?.type?.const ?? "?").sort();
}

function tagged(bytes: Buffer): Uint8Array {
  const out = new Uint8Array(bytes.length + 1);
  out.set(bytes, 1);
  return out;
}

let client: ValidateFunction;
let server: ValidateFunction;
let clientSchema: Schema;
let serverSchema: Schema;

beforeAll(() => {
  const ajv = new Ajv({ strict: false, allErrors: true });
  clientSchema = schemaFor("ClientMsg");
  serverSchema = schemaFor("ServerMsg");
  client = ajv.compile(clientSchema);
  server = ajv.compile(serverSchema);
});

describe("golden fixtures decode against the generated TS types", () => {
  for (const dir of CLIENT_DIRS) {
    for (const { name, bytes } of fixtures(dir)) {
      it(`ClientMsg ${name}`, () => {
        const value = JSON.parse(bytes.toString("utf8")) as ClientMsg;
        expect(client(value), JSON.stringify(client.errors, null, 1)).toBe(true);
        // What the TS encoder writes is what Rust wrote.
        const reencoded = encodePayload(value);
        expect(JSON.parse(new TextDecoder().decode(reencoded.subarray(1)))).toEqual(value);
      });
    }
  }

  for (const dir of SERVER_DIRS) {
    for (const { name, bytes } of fixtures(dir)) {
      it(`ServerMsg ${name}`, () => {
        const msg: ServerMsg = decodePayload(tagged(bytes));
        expect(server(msg), JSON.stringify(server.errors, null, 1)).toBe(true);
        expect(JSON.parse(JSON.stringify(msg))).toEqual(JSON.parse(bytes.toString("utf8")));
      });
    }
  }

  it("the validator is strict: unknown fields and wrong tags fail", () => {
    const { bytes } = fixtures("server").find((f) => f.name.endsWith("delta.json"))!;
    const delta = JSON.parse(bytes.toString("utf8")) as Record<string, unknown>;
    expect(server(delta)).toBe(true);
    expect(server({ ...delta, surprise: 1 })).toBe(false);
    expect(server({ ...delta, type: "deltas" })).toBe(false);
    expect(server({ ...delta, offset: "27" })).toBe(false);
  });
});

describe("golden coverage", () => {
  type Tagged = { type: string; rpc?: { type: string }; result?: { type: string }; event?: { type: string } };
  /** The tag of the variant a fixture samples: the RPC, result or event inside its envelope. */
  const fileTags = (dir: string, inner = true) =>
    fixtures(dir)
      .map(({ bytes }) => JSON.parse(bytes.toString("utf8")) as Tagged)
      .map((v) => (inner ? (v.rpc?.type ?? v.result?.type ?? v.event?.type ?? v.type) : v.type))
      .sort();

  it("has one sample per RPC, and the mutation table names every RPC", () => {
    expect(fileTags("rpc")).toEqual(tags(clientSchema, "Rpc"));
    expect([...RPC_TYPES].sort()).toEqual(tags(clientSchema, "Rpc"));
  });

  it("has one sample per result, event and server message", () => {
    expect(fileTags("ok")).toEqual(tags(serverSchema, "RpcOk"));
    expect(fileTags("event")).toEqual(tags(serverSchema, "Event"));
    const serverTags = (serverSchema as { anyOf?: { properties?: { type?: { const?: string } } }[] }).anyOf!.map(
      (v) => v.properties?.type?.const,
    );
    expect(fileTags("server", false)).toEqual([...serverTags].sort());
  });
});
