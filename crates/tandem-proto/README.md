# tandem-proto

The L3 message catalog (SPEC §3): every RPC, result, durable event, live message, id and shared
enum that crosses the wire between `tandemd` and its clients. wasm-safe: no I/O, no tokio.

## Serde conventions (frozen in M0)

These rules are the contract with every client. Changing one is a protocol revision
(`PROTO_VERSION`), not a refactor.

1. **Encoding.** JSON (`serde_json` / `JSON.parse`), behind a one-byte codec tag
   (`0` = JSON, `1` = MessagePack, reserved). See `codec.rs`.
2. **Tagged unions.** Every enum with data is an object whose `"type"` field names the variant,
   with the variant's fields beside it: `{"type": "thread.rename", "thread_id": "...", "title": "..."}`.
   (SPEC calls this "externally tagged"; in serde terms it is `#[serde(tag = "type")]`.)
   A union never nests directly inside another union's fields without its own object, so tags
   never collide.
3. **Tag spelling.** RPCs and events use dotted `noun.verb` names (`turn.send`,
   `item.started`, `request.resolved`). Top-level messages, results and nested unions use
   `snake_case` (`call`, `ok`, `turn_accepted`, `usage_limit`).
4. **Field names** are `snake_case`.
5. **String enums** are plain JSON strings, `snake_case`, except the R6 §3.13 policy enums whose
   spellings are copied verbatim from T3 Code: `RuntimeMode` and `InteractionMode` and
   `RequestKind` are kebab-case (`"approval-required"`, `"file-change"`), `ApprovalDecision` is
   camelCase (`"acceptForSession"`).
6. **Ids** are 26-character Crockford base32 strings (alphabet `0-9A-Z` minus `ILOU`) of a
   UUIDv7, most significant bit first, so they sort by creation time. Decoders accept lowercase
   and reject non-v7 values. At rest they are 16-byte blobs.
7. **Numbers.** `seq`, byte offsets, `*_ms` timestamps (Unix milliseconds) and token counts are
   JSON numbers below 2^53 (TypeScript `number`). Byte offsets count UTF-8 bytes.
8. **Optional fields** are omitted when absent (`skip_serializing_if`); decoders treat a missing
   field and `null` the same. Empty lists that default may also be omitted.
9. **Unknown fields are ignored** on decode, so a newer peer may add fields; anything a peer must
   understand is gated by a capability in `Hello`/`Welcome`.
10. **Mutations carry `op_id`** in the `call` envelope; the daemon dedups per principal for 24 h.

## Shape of a connection

```text
client                                       daemon
{"type":"hello", proto_min, proto_max, …} →
                                           ← {"type":"welcome", principal, roles, …} | {"type":"goaway", …}
{"type":"call","id":1,"op_id":…,"rpc":{"type":"subscribe","thread_id":…,"from_seq":40}} →
                                           ← {"type":"ok","id":1,"result":{"type":"subscribed",…}}
                                           ← {"type":"snapshot",…} or replayed {"type":"event","seq":41,…}
                                           ← {"type":"delta","item_id":…,"offset":120,"text":"…"}   (no seq)
                                           ← {"type":"resync","from_seq":…}                          (fell behind)
```

## Tooling

- `cargo run -p tandem-proto --bin gen-ts` writes `apps/ui/src/gen/proto.ts` (specta). A test
  fails when the file is stale.
- `tests/golden/<dir>/<tag>.json` holds one encoded instance of every variant: `rpc/` and
  `client/` decode as `ClientMsg`; `ok/`, `event/`, `server/` and `extra/` decode as `ServerMsg`.
  Coverage is checked against specta's variant counts, so a new variant fails until it has a
  sample. Re-bless with `TANDEM_BLESS=1 cargo test -p tandem-proto`.
- Every `Rpc` has `category()` (the `ActionCategory` for `authorize`), `thread_id()` and
  `is_mutation()`; the matches are exhaustive so a new RPC must be classified to compile.
