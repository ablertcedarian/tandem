# M5 interfaces (frozen at `m5-base`)

M5 (SPEC §14) is built by five parallel tracks that merge later: **wire**, **relay**, **trust**,
**sandbox** and **clients**. This page freezes the contracts between them. SPEC.md v0.3 stays
the source of truth (§3 wire, §10 relay/phone/multiplayer/sandbox, §15); research is in
`docs/research/05-remote-ssh-multiplayer.md` (R5). Where this page fixes a detail SPEC leaves
open, it says so.

`m5-base` added only the code these contracts need so every track compiles against them: proto
types and catalog entries (handlers answer `Unimplemented` through `Route::Planned`), classifier
and derivation functions both ends must agree on, and trait/function signatures whose bodies are
placeholders named as such ("Not built yet (M5 … track)"). Every placeholder fails closed.

## 0. Rules

The M0 rules (`docs/M0-INTERFACES.md` "Rules for parallel agents") still apply: stay in your
files, frozen means additive, proto changes come with `gen-ts` + re-blessed goldens + samples,
schema changes are new migrations, no `todo!()`, full quality bar. M5 additions:

1. **Owned files** are listed per track in §11. A file not listed belongs to nobody in M5: touch
   it only through the one-line hook its owner track documents here.
2. **Proto after `m5-base`.** Each track may still add variants and `#[serde(default)]` fields,
   appended at the **end** of the enum or struct, inside a `// ---- M5 <track>` block. Samples are
   appended at the end of their list (golden ids stay put). Never hand-merge `apps/ui/src/gen/
   proto.ts` or `crates/tandem-proto/tests/golden/**`: after a merge, regenerate
   (`cargo run -p tandem-proto --bin gen-ts`, `TANDEM_BLESS=1 cargo test -p tandem-proto`).
   New RPCs also need a row in `apps/ui/src/state/rpc-kinds.ts` (the typecheck enforces it) and
   in §1.2 below.
3. **Migrations.** The next numbers are taken now so tracks do not collide: `0007_trust.sql`
   (trust), `0008_push.sql` (relay: push tokens), `0009_spawns.sql` (sandbox, only if it needs
   one). Store event codes for the M5 events are already assigned (`member.cap_changed` = 73,
   `thread.pty_view` = 10, `PrincipalKind::Pending` = 7).
4. **Settings keys** (`tandemd/src/settings.rs`, a shared file): each track appends its keys in
   one block with its prefix: `relay.*` (relay), `share.*` and `quota.*` (trust),
   `sandbox.*` (sandbox), `push.*` (relay). No other edits to that file. Base already added
   `relay.url` (`wss://…` or null), which trust reads to build links and relay to connect.
5. **Keep a real-binary test.** Each track that adds a daemon path adds a case that runs the
   real `tandemd serve` over it (style of `crates/tandemd/tests/serve_drivers.rs`).
6. **Perf.** wire and clients profile first (`bench/replay` wire bytes, `bench/ssh`,
   `bench/ui`, new `bench/device`); `bench/ui` and `bench/ssh` must not regress (build
   `cargo build --release -p tandemd` first; the box is shared, take medians).
7. **Nothing deploys.** The relay track writes `infra/relay/**` Terraform and Cloud Run config
   only; creating the GCP project, `terraform apply`, Apple and Firebase setup are user steps
   (SPEC §15).

## 1. Wire: channel plan, compression, scheduling (track: wire)

### 1.1 Negotiation

- Caps (`tandem_proto::caps`): `channels.v1` (`CHANNELS`) and `zstd` (`ZSTD`). Each side lists
  what it supports in `Hello.caps` / `Welcome.caps`; the intersection applies.
- `channels.v1` agreed: right after sending `Welcome`, the daemon opens channel 1 (label
  `tandem.control`, `Priority::Control`, not secret) and channel 2 (label `tandem.events`,
  `Priority::Events`, not secret) and from then on routes by §1.2. The client sends calls on
  channel 1 (or 0 for secret calls) once it has seen OPEN for channel 1; until then, on 0.
  Without `channels.v1` everything stays on channel 0, uncompressed (today's behaviour; keeps
  pre-M5 clients and the M3 UI working during the merge).
- Channel numbers (as built, `tandem-mux` module docs): M5 clients allocate their own channels
  from 3, M5 daemons from 4, so 1 and 2 stay free for the plan. Channels 1/2 are reserved only
  on a connection that agreed `channels.v1`: a pre-M5 client's first upload/forward on 1 is an
  ordinary channel to the daemon (`Mux::open_reserved` then refuses 1), and a pre-M5 daemon's
  first PTY view on 2 is an ordinary channel to the client (an OPEN on 1 marks the plan, since
  daemons allocate even numbers; 2 is reserved only right behind it). `Mux::is_plan_channel`
  says which. Tests: `tandem-mux` `pre_m5_peers_keep_channels_1_and_2`, `tandemd/tests/wire_plan.rs`
  `a_pre_m5_client_uploads_on_channel_one`, `a_pre_m5_daemon_opens_a_pty_view_on_channel_two`.
- `zstd` agreed (and `channels.v1`): frames on compressible classes carry `Flags::COMPRESSED`
  and go through **one streaming zstd context per connection per direction**, flushed per frame
  (`tandem_wire::framed`, already built). Compression starts with the first frame after
  `Welcome`; channel 0 never sets the flag (the mux refuses it on secret channels:
  `MuxError::SecretCompressed`). Decompressed size per frame ≤ `MAX_PAYLOAD` (16 KiB). Level 3.
  A client that cannot run zstd (e.g. a guest WASM build without it) just omits the cap.
- Order of transforms on send: **projection (per principal, §7) → L3 encode → mux framing →
  zstd (per frame, wire order) → Noise (relay only)**. On receive the reverse. Contexts are per
  connection, so they are per recipient by construction.
- Pending principals (§5) never get channels 1/2: their whole connection stays on channel 0.
- **Compression side channel (residual risk, stated).** On an owner's connection, text a
  non-owner chose (prompts, comments, names) and agent output that may hold secrets the owner
  sees unredacted share one zstd context on channels 1/2/PTY. The relay sees ciphertext
  lengths, so a guest colluding with the relay operator has a CRIME-style length oracle. SPEC
  only excludes the explicit secret class. Mitigation (wire implements, trust supplies the
  detector): a frame for which `projection::keep_out_of_compression(msg)` is true (the
  projection's secret detector found a secret-shaped value) is sent **without** `COMPRESSED`
  and **without** being fed to the streaming context, for every recipient including owners.
  Base stub returns `false` (no non-owner can connect before trust lands). What remains is
  secrets the detector misses; the share dialog states it.

### 1.2 Which message goes where

The classifiers are code, used by both ends: `tandem_proto::channels::{server_class,
client_class, reply_class}`, `Rpc::carries_secret`, `RpcOk::carries_secret`,
`ShellChange::carries_secret`.

| ch | class | opened by | priority | zstd | carries |
|---|---|---|---|---|---|
| 0 | Secret | implicit | Control | never | Hello, Welcome, Goaway, `Enrolled`; calls with `Rpc::secret_class()` = `carries_secret` (`account.sign_in_complete`, `mcp.sign_in_complete`, `mcp.secret_set`, `mcp.add`, `mcp.import_bundle`, `pairing.confirm`, `pairing.claim`, `invite.knock`) or `reply_is_secret` (`account.sign_in_start`, `mcp.sign_in_start`, `mcp.export`, `pairing.start`, `pairing.claim`, `invite.knock`, `invite.create`, `relay.grant`) and **every reply to a call that arrived on 0**; `ShellChange::SignIn`; everything for a Pending principal |
| 1 | Control | daemon, after Welcome | Control | yes | all other calls and their `Ok`/`Err` replies; `Knock` |
| 2 | Events | daemon, after Welcome | Events | yes | `Snapshot`, `Event` (incl. `request.opened` approvals), `Delta`, `Resync`, `Shell` (except SignIn), `Presence` |
| PTY | Pty | daemon per view | Pty | yes | `pty_wire` (unchanged from M4) |
| upload/forward | Bulk | client per upload / forward | Bulk | never | `UploadRequest` uploads (M3); `forward.open` tunnels |

Reply routing (one rule, in `channels::reply_class`): **a reply goes back on the channel its
call came in on**, `Ok` and `Err` alike. Every RPC that can answer with a secret result
(`RpcOk::carries_secret`: `SignIn`, `McpBundle`, `PairingOffer`, `RelayGrant`, `Enroll`,
`Invite` from `invite.create`; `invite.list` never returns links) is `Rpc::reply_is_secret`, so
the client sends it on 0 and its reply comes back on 0. `tests/golden.rs`
(`secret_results_only_answer_channel_zero_calls`) keeps a table of (RPC → secret result): it
fails when a secret `RpcOk` variant has no row, a row's RPC is not `reply_is_secret`, or a
`reply_is_secret` RPC has no row; a track adding a producer adds its row. Defensive backstop: if a daemon bug ever answers a channel-1 call
with a secret result, `reply_class` still puts it on 0. Clients therefore match replies **by
`id` per connection, whatever channel they arrive on** (daemon, native client, TS and WASM all
do this); never per channel.

A call with `Rpc::carries_secret` that arrives on a compressed channel (a client bug) is
answered `InvalidArgument` on the channel it came on and **not processed**
(`channels::call_allowed_on`); its bytes already entered the compression context. Calls that
are only `reply_is_secret` are processed wherever they arrive (their reply goes on 0).

Ordering rules (there is none across channels; these replace it):
- Replies are matched by `id` per connection (above); ids stay unique per connection.
- `Ack{seq}` on channel 1 may arrive before the event with that `seq` on channel 2. A client
  that wants to see the effect waits on the stream for `seq`; it never assumes order.
- `Subscribed` (ch 1) may arrive before or after the `Snapshot`/replayed events (ch 2); the
  client treats the stream as authoritative and the reply only as "the subscription exists".
- `item.text` replies (ch 1) vs deltas (ch 2) are already reconciled by offset (§4.2).
- `Resync` and the snapshot that follows it are both on ch 2, so they stay ordered.

### 1.3 Scheduler

`Priority::{Control, Events, Pty, Bulk}` = SPEC's control/secret > approvals+events > PTY >
bulk. Channel 0 and 1 share Control (secret first on ties: `Mux::poll_transmit_below` serves a
queued secret channel ahead of the rest of the Control ring). Approvals are thread events and
keep their order on channel 2; the latency budget "approval while a 50 MB upload runs" is met
because uploads are Bulk.

### 1.4 Bounded bytes in flight

`tandem_wire::pacing` (stub in base): `tune_tcp(&TcpStream)` sets `TCP_NOTSENT_LOWAT`
(`NOTSENT_LOWAT` = 16 KiB) and `TCP_NODELAY`; the relay track calls it on every relay socket
(daemon and native client). `DrainPacer` paces the ssh stdio writer by measured drain rate
(credit returns and PONGs as the acknowledgement signal). `Link::fill` keeps its
`WRITE_HIGH_WATER` gate. The wire track owns the bodies and `bench/ssh` proves the approval
budget during a 50 MB upload. Over the relay, the per-connection splice credit (§3.1,
`SPLICE_WINDOW` = 128 KiB) is what bounds bytes below the mux: the daemon's relay adapter
reports "writable" to the `Link` only while its conn has credit, so at most 128 KiB of
already-scheduled PTY/bulk bytes can sit ahead of an approval in the relay and its sockets. The
relay track adds a relay case to the approval-during-upload bench (`bench/ssh` harness pointed
at a local relay; same budget).

### 1.5 Who implements what

- daemon: `tandemd/src/link.rs` (channel table, per-class send), `tandemd/src/conn.rs` (open
  ch 1/2 after Welcome, `reply_class` routing, outbox drain to ch 2).
- native client: `tandem-client/src/link.rs`, `client.rs` (route by label; send secret calls on
  0; batch boundary unchanged: one batch per frame per connection, `pack_batch`).
- TS: `apps/ui/src/protocol/{mux,frame,devws,tauri,batch,scheduler}.ts` — the dev WS path
  must speak the plan too (Playwright runs over it). TS has no classifier copy: the TS side
  sends calls on 0 by `CHANNEL_ZERO_RPCS` in `protocol/secret-rpcs.ts` (built in base;
  `mux.ts` imports it). Rust generates `tests/golden/channels/secret_rpcs.json` from
  `Rpc::carries_secret`/`reply_is_secret` over the samples (`secret_rpc_list_fixture_is_fresh`)
  and `secret-rpcs.test.ts` compares the TS list with it, so a variant added on the Rust side
  fails the TS check until the list follows.

## 2. Identity and keys (tracks: relay owns, trust consumes)

- Daemon keys in `~/.tandem/keys/` (`tandemd::relay::KEYS_DIR`), mode 0600: `daemon.ed25519`
  (relay registration, route grants) and `daemon.x25519` (Noise static).
- `daemon_id = tandem_proto::relay::daemon_id_for(ed25519_public)` (26-char Crockford of the
  first 16 bytes of SHA-256). It replaces the random `daemon_id` in `state/identity.json`
  (`serve::Identity`). **Built in base**: `serve::open_daemon_on` loads or creates the keys
  (`relay::keys::FileIdentity`: raw 32-byte Ed25519 seed and X25519 private key, files 0600 in
  a 0700 dir, refuses loose permissions or wrong sizes), migrates `identity.json` once (old
  random id kept as `legacy_daemon_id` for local caches; nothing remote was ever paired to it)
  and calls `Daemon::set_identity`. A real-binary test (`serve_drivers.rs`
  `m5_base_identity_relay_route_and_scoped_blobs`) checks the files, the `Welcome.daemon_id`
  and that it survives a restart.
- Trait `tandemd::relay::DaemonIdentity` (`daemon_id`, `ed25519_public`, `sign`,
  `x25519_public`, `x25519_private`), available as `Daemon::identity()` (`None` only for
  in-process test daemons, which then refuse to mint links). Trust uses it to mint grants
  (`relay::mint_grant`, built) and put `dk`/`d` in links, with `relay` = setting `relay.url`;
  relay uses it to register and as the Noise static. Neither track needs the other for it.
- Device static keys: X25519 per device, in the platform keychain (macOS/iOS Keychain
  ThisDeviceOnly, Android Keystore-wrapped file, IndexedDB for web guests, non-extractable
  where WebCrypto X25519 exists). Fingerprint: `tandem_proto::relay::key_fingerprint`.

## 3. Relay protocol v1 (track: relay)

Types: `tandem_proto::relay` (Rust-only, wasm-safe). Subprotocol `tandem-relay.v1`.
Text WebSocket messages are JSON control messages tagged by `"t"`; binary messages are data.

### 3.1 Daemon socket `GET /v1/daemon`

```
relay  -> {"t":"challenge","nonce":<b64url 32B>,"relay_host":"relay.example","relay_time_ms":..}
daemon -> {"t":"register","daemon_pub":<b64url ed25519>,"sig":<b64url Ed25519(register_message(relay_host, nonce))>,
           "registration_token":"...","version":"0.x"}
relay  -> {"t":"ready","daemon_id":..,"max_conns":64,"push":true,"oauth_redirect":"https://relay.example/v1/oauth/cb/<id>"}
        | {"t":"refused","reason":"bad_signature|bad_token|duplicate|version|rate_limited"}
```

- `register_message = "tandem-relay-register-v1\0" || u16 BE len || relay_host || nonce`.
- Registration token: minted for the owner's account allowlist; the relay holds only SHA-256
  hashes (Secret Manager, env `TANDEM_RELAY_TOKEN_HASHES`); sent on every registration (no
  database). Daemon stores it as a secret (`relay.registration_token`, secret ref).
- **Rendezvous by `daemon_id`**: in-memory map `daemon_id -> socket` on the single instance
  (Cloud Run min = max = 1, concurrency 1000, timeout 3600 s, CPU always allocated).
- **Liveness** of the daemon socket, both ways: WebSocket ping every `DAEMON_PING_MS` (10 s);
  a side that heard nothing (pong or data) for `DAEMON_DEAD_AFTER_MS` (25 s) closes it. The
  daemon then reconnects at once (backoff restarts at 1 s); the relay drops its map entry.
- **Duplicates**: a registration for a `daemon_id` that already has a socket:
  1. old socket was sent `goaway` (draining): the new one wins at once, the old is closed
     (make-before-break on the hourly cycle);
  2. otherwise the relay pings the old socket and waits `DUPLICATE_PROBE_MS` (5 s). No pong:
     the old socket is half-open (daemon crash, restart, sleep, network change); the relay
     closes it and accepts the new registration **silently** (no alert);
  3. pong: two live processes hold the same key. The new one is refused (`duplicate`), the old
     one gets `{"t":"alert","kind":"duplicate_registration"}` and surfaces it to the owner
     (`ShellChange::Relay` with `last_error`, plus a notice). The refused daemon shows
     `RelayLinkState::Refused` with `last_error = duplicate` and retries every
     `DUPLICATE_RETRY_MS` (30 s ± 20 %), so whichever process survives takes over within a
     probe plus a retry. A restart therefore costs at most ~5 s, never an alert.
- **Splice frames** (binary): `u8 kind | u32 BE conn_id | payload` (`SpliceFrame`): `OPEN=1`
  relay→daemon, payload JSON `OpenInfo{claims, ip_country?}`; `DATA=2` both ways, one Noise
  message (≤ 65,535 B); `CLOSE=3` both ways, `u16 BE code | reason` (codes `SpliceClose`:
  normal, client_gone, handshake, flow_control, rekey, going, stalled); `WINDOW=4` both ways,
  `u32 BE` bytes of extra credit.
- **Per-connection flow control** (all clients share one daemon socket, so a slow phone must
  not block the others): each direction of each `conn_id` starts with `SPLICE_WINDOW`
  (128 KiB) of `DATA` credit. Daemon→client: the relay returns credit (`WINDOW`) only after it
  has written the bytes to the client's socket (which has `TCP_NOTSENT_LOWAT`, §1.4), so it
  buffers at most 128 KiB per client; the daemon holds the rest in its own scheduler (where
  priorities apply). Client→daemon: the relay stops reading that client's WebSocket at zero
  credit (back-pressure lands on that client alone) and the daemon returns credit as its Noise
  reader consumes. **The relay never stops reading the daemon socket**; DATA beyond the credit
  is a protocol error (`CLOSE flow_control` for that conn only). A conn stuck at zero credit or
  unwritable for `DAEMON_DEAD_AFTER_MS` is closed (`stalled`); the client resumes at L3.
- Daemon reconnect: jittered backoff 1 s → 30 s (`duplicate`: fixed `DUPLICATE_RETRY_MS`); on
  reconnect every spliced client is gone and resumes at L3 (`Hello{resume}`, op_id re-send).
- **Relay host binding**: `relay_host` everywhere (registration signature, Noise prologue) is
  `tandem_proto::relay::canonical_host(url)`: lowercase `host[:port]`, no scheme, userinfo,
  path or default port (`wss://Relay.Example:443/x` → `relay.example`). The daemon uses the host
  of its configured `relay.url` and **refuses a `challenge` whose `relay_host` differs** (closes,
  backs off, `last_error = relay_host_mismatch`); clients use the host of the link's `relay`.

### 3.2 Client socket `GET /v1/connect?d=<daemon_id>`

```
client -> {"t":"open","grant":"<grant>","version":".."}
relay  -> {"t":"opened"} | {"t":"refused","reason":"offline|bad_grant|expired|busy|rate_limited"}
then binary: one Noise message per WebSocket message (no length prefix; the WS frames them)
```

The relay verifies the grant's Ed25519 signature with the daemon's registered key and its
`exp`, rate-limits per IP and per grant, then sends `OPEN` with the claims to the daemon and
splices `DATA` both ways. It never sees plaintext.

**Route grants** (SPEC leaves them open; R5 §2.4): `base64url(json(GrantClaims)) "."
base64url(Ed25519("tandem-grant-v1\0" || first part))`, `GrantClaims{v:1, d, kind:
device|pairing|invite, id, exp, n}`. Built: `tandemd::relay::{mint_grant, parse_grant}`.
Grants travel in links (pairing/invite) and in `Enrollment`; devices refresh with `relay.grant`.
Lifetimes (`tandem_proto::relay`): device grant `exp = min(now + 90 days, enrollment expiry)`
(`device_grant_exp`; a guest's key expires with its invite, so its grant never outlives it;
`Enrollment.grant_expires_ms` follows the same rule); pairing 10 min
(`PAIRING_GRANT_TTL_SECS`); invite = invite expiry.

### 3.3 Lifetimes and limits

- `GOAWAY_AFTER_MS` = 55 min (± up to 60 s jitter per socket): relay sends
  `{"t":"goaway","reason":"hourly","reconnect_in_ms":..}` to daemon and clients; both
  reconnect, and both self-reconnect at `SELF_RECONNECT_MS` = 58 min without one. Instance
  replacement sends `reason:"draining"`. The hourly cycle is tested in CI with the timers
  shrunk (test-only env on the relay).
- Daemon → client L3 also gets `Goaway{reason: Reconnect}` when the daemon itself asks a
  client to come back (after `Enrolled`).
- Limits: WS message ≤ 80 KiB; per-daemon `max_conns` 64 (config), of which non-device grants
  share three quarters and one grant subject (`kind` + `id`) holds at most
  `max_conns_per_grant` 8 (config) — a guest or link cannot lock the owner's devices out; idle close 75 s without
  traffic (mux PING every 10 s keeps client sessions alive; their dead-after is 25 s,
  `DEAD_AFTER_RELAY_MS`; the daemon socket has its own WS ping, §3.1); per-conn splice credit
  128 KiB each way (§3.1);
  per-daemon 50 Mbit/s token bucket. Logs: counts and latencies only, never grants, tokens or
  payloads.

### 3.4 Noise over the relay

- Pattern `Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s` (built: `tandem_wire::noise`). Client =
  initiator (knows `dk`), daemon = responder.
- Prologue: `tandem_wire::noise::prologue(daemon_id, relay_host)` (each part u16-length-
  prefixed), the same for pairing, invites and devices.
- psk (built: `tandem_wire::derive_psk(secret, &PskRef)`): `HKDF-SHA256(salt = "tandem-psk-v1",
  ikm = secret32, info = label || 0x00 || id)`, label `pairing` (secret = link `s`, id =
  pairing id), `invite` (link `s`, invite id) or `device` (`Enrollment.device_secret`, device
  id). Domain separation: a pairing secret cannot complete an invite handshake.
- The responder must load the psk **before** reading message 1 (IKpsk2 mixes it there): the
  relay connector takes `OpenInfo.claims.{kind,id}` → `PskRef`, asks
  `TrustDirectory::psk_for`, and closes the splice on `None`.
- Handshake payloads are empty; L2 starts after message 2 with `Hello` on channel 0. After the
  handshake the connector builds the stream with `PeerInfo::Noise{remote_static, psk,
  handshake_hash, route}` (`NoiseStream::set_peer`, or its own message-based adapter over
  `NoiseSession`) and calls `Daemon::serve(stream, peer)`.
- Prologue `relay_host` is `canonical_host` (§3.1), on both ends.
- SAS (built: `tandem_wire::sas_code(handshake_hash)`): 6 Crockford chars from
  `SHA-256("tandem-sas-v1\0" || h)`. Both ends have it: the daemon from
  `PeerInfo::Noise.handshake_hash`; the native client from its `RelayStream`, whose `peer()` is
  always `PeerInfo::Noise{remote_static: dk, psk, handshake_hash, route: canonical host}`
  (`tandem_client::relay::sas_of(&stream)`, built); the WASM `RelaySession` exposes `sas()`
  (§10).
- **No in-band rekey in v1.** A time-based trigger cannot be applied at the same message on both
  ends. Instead, a session sends at most `MAX_NOISE_MESSAGES` (2^32) transport messages per
  direction; at that count the sender closes the splice (`CLOSE rekey`) and the client reconnects
  with a fresh handshake and L3 resume. The hourly relay cycle renews keys long before;
  ChaCha20-Poly1305 nonces are 64-bit, so 2^32 is far inside the limit.

### 3.5 Push (content-free first)

- Phone registers with the **daemon** over E2E: `push.register{platform, token, environment,
  app_id}` (category OwnDevice). The relay track owns the handler and token storage
  (`0008_push.sql`, keyed by device id); `device.revoke` calls `relay::push::forget_device`.
- Trigger: the relay track subscribes to the shell stream (`ShellHub`) and sends on thread
  status transitions to `WaitingForApproval`, `WaitingForInput`, `Completed`, `Failed`
  (`PushPhase`), only to devices of principals that can see the thread, and not to a device
  currently connected and viewing it.
- Daemon → relay `{"t":"push", ...PushRequest}`: `{id, platform, token, environment, app_id,
  phase, opaque, collapse_id, priority}`; `opaque` is random per notification and maps back to
  the thread on the daemon (the app calls `subscribe` after resolving it over E2E);
  `collapse_id` is opaque per thread. Relay → daemon `{"t":"push_result","id",ok,error?}`
  (`unregistered` → daemon forgets the token). The relay renders a fixed alert per phase
  ("Approval needed", "Input needed", "Turn finished", "Turn failed"), nothing else. Rate
  limits: per daemon and per device token (relay config).
- APNs (token-based JWT, `.p8` in Secret Manager) and FCM HTTP v1 (service account) live only
  on the relay. Encrypted-payload push (NSE + App Group) is M6.

### 3.6 OAuth redirect through the relay

For MCP sign-ins started from a client that cannot take a loopback redirect (phone, guest of
the owner's own devices), the gateway uses `redirect_uri = Ready.oauth_redirect`
(`https://<relay>/v1/oauth/cb/<daemon_id>`). The relay forwards the browser's query string as
`{"t":"oauth_callback","id",query}` and renders a static page from the daemon's
`{"t":"oauth_callback_result","id",ok,message?}` (30 s timeout). The gateway matches `state`
to a pending flow; PKCE keeps a code seen by the relay useless. The gateway picks this redirect
when the calling connection's peer is `PeerInfo::Noise` (no proto change). The peer reaches the
handler through `ConnShared.peer` (built in base: `Daemon::serve` stores the transport's
`PeerInfo` on the connection; `dispatch` already gets `conn`). Owner: relay track, in
`mcp/oauth.rs` + the sign-in start path of `mcp/gateway.rs` (one function,
`redirect_for(peer)`, called from the `Rpc::McpSignInStart` arm with `&conn.peer`).

### 3.7 Links

- Pairing: `tandem://pair#` + base64url(json `PairingLink{v, relay, d, dk, p, s, g, n}`).
- Invite: `https://<guest origin>/j#` + base64url(json `InviteLink{v, relay, d, dk, i, s, g, n,
  role, exp}`); native clients also accept `tandem://join#...`. The role in the link is
  informational; the daemon's invite record decides (narrowing only).
- Secrets live only in fragments and QR codes; links are secret class on the wire.
- Both links also carry `r: Vec<RouteHint>` (direct routes, §15) and `relay` may be empty when
  no relay is configured; a link needs at least one route.

## 4. Proto additions (built in `m5-base`)

Ids: `DeviceId`, `PairingId`.

Enums: `PushPlatform{apns, fcm}`, `PushEnvironment{sandbox, production}`,
`CapLevel{deny < ask < allow}`, `EnrollState{awaiting_confirmation, awaiting_owner, admitted,
refused, expired}`, `RelayLinkState{off, connecting, online, refused, backoff}`,
`AuditAction{device_enrolled, device_revoked, pairing_refused, invite_created, invite_revoked,
knocked, admitted, refused, joined, left, role_changed, cap_changed, quota_changed,
quota_exceeded, prompted, steered, stopped, approved, declined, answered, taint_cleared,
pty_view_changed, sharing_stopped, port_shared, forbidden}`. `PrincipalKind::Pending`.
`GoawayReason::Reconnect`. `ErrorCode::QuotaExceeded`. Cap `caps::CHANNELS`.

Records (`model.rs`): `PairingOffer{pairing_id, link, expires_ms}`, `PairingRequest{pairing_id,
device, key_fingerprint, at_ms}`, `DeviceRecord{device_id, principal, info, key_fingerprint,
created_ms, last_seen_ms?, expires_ms?, online, push?}`, `Enrollment{device_id, principal,
roles, device_secret, grant, grant_expires_ms, expires_ms?}`, `TurnCap{mode, exec, network,
writes_outside_worktree}` with `NON_OWNER_DEFAULT` (auto-accept-edits, ask, ask, ask),
`UNCAPPED`, `min`, `within`, `effective_mode`; `Quota{turns_per_hour?, tokens_per_day?}`,
`MemberUsage{turns_last_hour, tokens_today}`, `ShareSettings{pty_view}`, `AuditEntry{audit_seq,
at_ms, actor, action, thread_id?, target?, detail?}`, `RelayStatus{state, url?, daemon_id,
clients, last_error?}`. Additive fields: `MemberInfo.{cap, quota, usage}`,
`Knock.{device, key_fingerprint}`, `Event::ThreadTainted.cap`, `Event::RunStarted.cap`.

RPCs (category; mutation?; owner track):

| RPC | fields | category | mut | result | track |
|---|---|---|---|---|---|
| `pairing.start` | `name_hint?` | Devices | y | `PairingOffer` | trust |
| `pairing.claim` | `pairing_id, device` | Enroll | y | `Enroll{state}` | trust |
| `pairing.confirm` | `pairing_id, sas` | Devices | y | `Ack` | trust |
| `pairing.cancel` | `pairing_id` | Devices | y | `Ack` | trust |
| `device.list` | — | Devices | n | `Devices` | trust |
| `device.rename` | `device_id, name` | Devices | y | `Ack` | trust |
| `device.revoke` | `device_id` | Devices | y | `Ack` | trust |
| `invite.knock` | `invite_id, name, device, requested_role?` | Enroll | y | `Enroll{state}` | trust |
| `member.list_all` | — | Members | n | `Members` | trust |
| `member.set_cap` | `member_id, cap` | Members | y | `Ack` | trust |
| `member.set_quota` | `member_id, quota` | Members | y | `Ack` | trust |
| `share.stop` | `thread_id` | Members | y | `Ack` | trust |
| `share.pty_view` | `thread_id, allowed` | Members | y | `Ack` | trust |
| `audit.list` | `thread_id?, before?, limit?` | Audit | n | `Audit{entries, next_before?}` | trust |
| `push.register` | `platform, token, environment, app_id` | OwnDevice | y | `Ack` | relay |
| `push.unregister` | — | OwnDevice | y | `Ack` | relay |
| `push.resolve` | `opaque` | OwnDevice | n | `PushTarget{thread_id, phase}` (added at integration; `NotFound` for another device's or an expired id) | relay |
| `relay.grant` | — | OwnDevice | n | `RelayGrant{grant, expires_ms}` (exp per `device_grant_exp`) | relay |
| `relay.status` | — | SettingsRead | n | `Relay{status}` | relay |
| `network.status` | — | SettingsRead | n | `Network{status}` (`NetworkStatus{enabled, listening, tls, routes, clients, last_error}`) | direct (§15) |

Base also appended `thread_id?` to `blob.put` and to `UploadRequest` (§5), and routes
`push.*`/`relay.*` to `rpc::Route::Relay` → `relay::handle` (`Unimplemented` in base).

Existing M0 RPCs whose handlers M5 builds (all trust): `member.list` (now also returns
`Members.share`), `member.set_role`, `member.remove`, `invite.create`, `invite.list`,
`invite.revoke`, `invite.admit`, `presence.update`, `thread.clear_taint` (exists; trust adds the
cap). `forward.open/close` stay with whoever builds daemon forwards (not M5-required; wire
provides the Bulk channel).

Server messages: `ServerMsg::Enrolled(Enrollment)` (secret; followed by
`Goaway{reconnect}`); `ShellChange::{PairingPending{request}, PairingResolved{pairing_id,
state}, DeviceUpsert{device}, DeviceRemoved{device_id}, Relay{status}}` (owner-only: the
projection drops them for everyone else). Events: `member.cap_changed{member_id, cap}`,
`thread.pty_view{allowed}`.

Flows:
- **Pairing** (SPEC §10.2): owner `pairing.start` → QR → device connects (psk pairing) as
  `Pending` → `pairing.claim` (`Enroll{awaiting_confirmation}`) → owners see `PairingPending`
  → owner types the code the device shows (`sas_code` of its handshake hash) into
  `pairing.confirm` → daemon compares with its own `sas_code` → `Enrolled` to the device,
  `PairingResolved{admitted}` + `DeviceUpsert` to owners → device reconnects with the device
  psk. Wrong code: `PairingResolved{refused}`, record burned, audit `pairing_refused`.
- **Invite** (SPEC §10.2): `invite.create` (defaults viewer, 1 use, 24 h, knock on;
  `knock:false` with role driver or approver is `InvalidArgument`) → link → client connects
  (psk invite) as `Pending` → `invite.knock` → knock off: admitted as guest at once; knock on:
  owners get `ServerMsg::Knock` → `invite.admit{admit, persistent}` → `Enrolled` (member
  device if persistent, guest key expiring with the invite otherwise).

## 5. Authorization (track: trust)

`authorize(principal, session: Option<&SessionAcl>, category)` keeps its signature.
`SessionAcl` gained `share: ShareSettings`. `ActionCategory` is now: `Read, Presence, Comment,
Prompt, Control, AnswerInput, Approve, ThreadManage, Select, Accounts, Mcp, GitRead, GitWrite,
TerminalRead, TerminalWrite, Forward, SettingsRead, SettingsWrite, Members` + M5 `Enroll,
OwnDevice, Devices, Audit`. `owner_only()`: Select, Accounts, Mcp, SettingsWrite, Members,
ThreadManage, Devices, Audit. `allowed_for(role)`: Enroll never (decided by principal kind),
OwnDevice always.

Policy the trust track builds:

| principal kind | thread-scoped categories | daemon-scoped categories |
|---|---|---|
| Owner, OwnerDevice | all | all |
| Member, Guest | `allowed_for(role)` from `SessionAcl.roles`; `TerminalRead` only with `share.pty_view` (never `TerminalWrite`) | Read (thread/project lists filtered to their sessions), OwnDevice; `pty.list` filtered to agent PTYs of their sessions with `pty_view` on |
| Pending | none | Enroll only |
| Agent (harness process tree, §8) | none | none |
| System | n/a (never on a connection) | n/a |

- Dispatch: `Daemon::dispatch` passes `daemon.trust().acl(thread)` for thread-scoped RPCs
  (today it passes `None`). The thread of a call is `Rpc::thread_id()`, except:
  - **PTY calls** (`pty.attach`, `pty.input`, `pty.resize`, `pty.close`): dispatch resolves
    `PtyService::thread_of(pty_id)` **before** `authorize`. It names the thread of *agent*
    PTYs only (ACP `terminal/create`, `PtySpec::agent`); the owner's own terminals
    (`pty.open`, with or without a `thread_id`: an interactive login shell whose output is not
    projected) and unknown ids resolve to no thread and stay daemon-scoped, i.e. owner-only for
    `TerminalRead`/`TerminalWrite`; `pty.list` filters a member's answer the same way.
    So a viewer with `share.pty_view` can `pty.attach` the agent's terminals of that session
    (SPEC §10.5) and nothing else; `pty.open` with a `thread_id` is `TerminalWrite`, owner-only.
  - **Attachments** (`blob.put`, bulk `UploadRequest`): both carry `thread_id?` (appended in
    base). With a thread they are `Prompt` on that thread (a driver can attach files, SPEC
    §10.7); without one they are daemon-scoped (owner only). Non-owner uploads also count
    against `quota.*` (bytes per day, trust picks the key) and the daemon's existing
    `MAX_UPLOAD` limit; the stored blob is referenced only from that thread's turns.
- Confinement (SPEC §10.5): file/diff/history reads (`git.diff`, `git.checkpoints`,
  `thread.history`, MCP `thread_read`) are refused outside the principal's sessions; paths
  canonicalized, no symlink escape.
- First valid answer wins (exists); `already_resolved` for later ones.
- Every refusal and every member action writes an `AuditEntry` (`0007_trust.sql`).

## 6. Turn cap, taint, quotas (track: trust)

- Effective cap of a turn: initiator's `TurnCap` (`MemberInfo.cap`, default
  `NON_OWNER_DEFAULT`; owner = `None`), lowered by the thread's taint cap (`TurnCap::min`).
  `TurnSpec.cap = effective_mode(session mode)` (as today) and **`TurnSpec.turn_cap`** (new,
  `Option<TurnCap>`, all 21 construction sites already pass `None`) carries the axes.
  `run.started.cap` records it.
- Per harness, natively per turn, in `harness/{claude,codex,acp}/session.rs` only:
  Claude: `set_permission_mode` before the turn plus per-axis permission rules (exec → Bash
  ask/deny, network → WebFetch/WebSearch ask/deny, writes outside → Edit/Write path rules);
  Codex: per-turn `approvalPolicy` + `sandboxPolicy` (`workspace-write` without network when
  network ≠ allow; `untrusted` approvals when exec = ask); ACP: `session/set_mode` plus
  tandem's own checks on `fs/*` and `terminal/*` (deny/ask by axis). Unknown requests count
  as `exec`. Deny = auto-decline with an audit row.
- MCP gateway (`mcp/policy.rs`, `mcp/gateway.rs::bind_turn`): `Initiator` gains the
  `TurnCap`; `bind_turn(thread, author, cap, turn_cap)`; network axis gates upstream servers
  that are not read-only, `request_secret` stays refused for non-owners.
- Steer (SPEC §10.3): allowed into a running turn only when the running turn's cap is
  `within` the steerer's cap; otherwise it queues as a new capped turn.
- Taint: the first non-owner input sets `thread.tainted{tainted: true, cap}`; later
  non-owner input lowers `cap` (new `thread.tainted` event); `thread.clear_taint` (owner)
  emits `{tainted: false, cap: None}`. While tainted, owner turns run with `turn_cap = cap`.
  **Input = any accepted call from a non-owner that puts its text or files where the agent
  reads them:** `turn.send`, `turn.steer`, `queue.edit` (the edited entry now runs under the
  **editor's** cap, `min` with the original author's: a driver editing the owner's queued
  prompt cannot launder guest text into an uncapped turn), `queue.send_now` of an entry a
  non-owner wrote or edited, `request.answer` with `Input` or `Elicitation` (free text to the
  agent), `request.answer` `Approve`/`Decline` with non-empty `feedback`, `blob.put`/uploads
  with a thread (attachments). `comment.add` alone does not taint: comments reach the agent
  only as composer chips inside a prompt (SPEC: "line comments become composer chips"), and an owner prompt that carries a chip
  written by a non-owner counts as that non-owner's input (the chip keeps its author).
  Not input: `subscribe`, `presence.update`, plain approvals without feedback, `turn.stop`,
  `task.stop`. The cap is the author's `TurnCap`.
- Quotas: checked when a member's `turn.send` is accepted and when a run completes (tokens);
  over quota → `ErrorCode::QuotaExceeded` and audit `quota_exceeded`. Usage attribution per
  member in `MemberInfo.usage`.
- Presence: `presence.update` → `ServerMsg::Presence` (ephemeral; heartbeat 10 s, expiry 30 s);
  guest names one line, no bidi/control characters (validated at knock).
- Desktop UI (trust): `apps/ui/src/features/share` (share dialog with the consumer-
  subscription warning, invites, knocks, members, caps, quotas, PTY view toggle, stop
  sharing), new `features/devices` (pair phone QR, SAS entry, device list), new
  `features/audit`. Registered through `features/index.ts` (one line each).

## 7. Projection (track: trust)

`tandemd/src/projection.rs` (signatures built, fail closed): `project(principal, scope, msg)
-> Projected{Same, Replaced(Box<ServerMsg>), Drop}`, `project_delta(..) -> Option<(offset,
text)>`, `project_reply(principal, scope, RpcOk) -> Option<RpcOk>`, `ProjectionScope{worktree,
home}`, `DELTA_HOLDBACK` = 512.

Hook points (owners keep the encode-once path; non-owner sinks get a per-principal encode,
cached per message so N sinks of one principal encode once):
1. `actor/task.rs` `subscribe` (snapshot or replayed frames), the commit fan-out loop, and
   `flush_deltas`.
2. `hub.rs` `ShellHub::publish` (with `ProjectionScope::daemon()`).
3. `conn.rs`: every RPC result passes `conn::reply_for(daemon, conn, thread, result)` (call site
   built in base; owners get the result unchanged, its base body fails closed for
   non-owners). Trust fills the body only (thread → `ProjectionScope`, then
   `project_reply`); wire keeps the call site when it reworks the loop.

Rules: redaction is best effort and stated as such in the UI; text redaction is
length-preserving (ASCII `*`), so offsets and `item.text` repair still agree; secret-shaped
values (`sk-ant-`, `ghp_`, `AKIA`, JWTs, PEM blocks, values of the owner's secret store), env
dumps, account ids, MCP configs and absolute paths outside the worktree are redacted;
owner-only shell changes and other sessions are dropped. The same detector answers
`projection::keep_out_of_compression(msg)` (§1.1; stub in base).

### 7.4 Connection-loop contract trust added (for the wire merge)

Trust had to touch three things in `conn.rs` beyond `reply_for`; each is pinned by a test in
`tandemd/tests/trust.rs` (and the real-`serve` knock test in `tests/serve_drivers.rs`), so a rework that drops one fails there:

1. **Noise proof before resolution.** `Daemon::serve` calls `trust::proof::first_message`
   on every `PeerInfo::Noise` stream before `resolve_principal`: a Noise_IKpsk2 responder
   finishes the handshake before it can detect a wrong psk, and `principal_for_noise`
   consumes a pairing's single use and an invite's use count. Any path that serves a Noise
   stream (relay connector, dev Noise listener, a reworked loop) goes through
   `Daemon::serve` or calls `first_message` itself. Pinned by the wrong-secret-then-right
   cases for pairing and invites.
2. **Direct queue.** `ConnShared.direct` carries messages that are not replies (`Knock`,
   `Enrolled`, a `Goaway`); the loop drains it each turn after replies. Pushed through
   `Daemon::push_direct`/`enrolled`/`close_principal`.
3. **`Enrolled` before a Reconnect GOAWAY.** A `Goaway{reason: Reconnect}` from the queue is
   sent only once `in_flight == 0` and the link's queue is empty, so the `Enrolled` (data on
   ch 0) is not overtaken by the mux control frame; other reasons (`Revoked`) go at once.
   Pinned by every enrollment in `tests/trust.rs` (the client reconnects with the device
   secret it got in `Enrolled`).

`projection::keep_out_of_compression(msg)` consults the daemon's known secrets (values set
with `mcp.secret_set`, `projection::set_known_secrets`), so wire can call it without the
trust directory.

## 8. Sandbox and spawn registry (track: sandbox)

Built signatures (`tandemd/src/sandbox/mod.rs`): `SpawnKind{Shim, Harness, AgentTerminal,
McpServer, Hook}`, `SpawnRecord{pid, start_time?, kind, thread_id?, harness?}`, `SpawnToken`,
`trait SpawnRegistry{register, unregister, ancestor_of(pid)}`, `SpawnGuard` (unregisters on
drop), `NoSpawns`, `principal_for_unix_peer(pid, owner, spawns)` (done: an owner-uid peer that
descends from a spawn becomes an `Agent` principal, id `agent_principal_id()`, which
`authorize` refuses everything), `PolicyInput`, `policy_for(&PolicyInput) ->
Option<SandboxSpec>` (stub: `None`).

- Registration sites (one line each, sandbox track): the shim launches in
  `harness/{claude,codex,acp}/mod.rs` and `harness/orphan.rs`, Codex app-server spawn, ACP
  terminals (`pty::acp`), MCP stdio upstreams (`mcp/upstream.rs`), worktree setup hooks
  (`git`). User PTYs are not registered. Re-attached shims are re-registered at startup from
  `shim_sessions.shim_pid`/`child_pid` (`Daemon::reattach_shims`).
- `ancestor_of` walks `/proc/<pid>/stat` ppid (Linux) or `sysctl kern.proc.pid` (macOS) to
  pid 1, matching pid + start time.
- Shim: `tandem_shim::sandbox::{SandboxSpec{backend, deny, deny_connect, writable, required},
  SandboxBackend{Bubblewrap, Landlock, SandboxExec}, SPEC_ARG}`; `ShimLaunch.sandbox:
  Option<SandboxSpec>` (always `None` until the track builds it). The launcher writes the
  spec to a 0600 file and passes `--sandbox-spec <file>`; the shim applies it before exec.
  Layered under the harness's own sandbox.
- **The owner's session sockets** (fix after integration review): a path deny-list is not
  enough while the harness can reach a process that runs commands for it *outside* the
  sandbox. `systemd-run --user …` (systemd user manager / session bus) started a process in
  `run-u*.service`, outside landlock, the agent scope and the shim's tree, which read
  `~/.tandem` and resolved as the owner on the daemon socket. `SandboxSpec` gained
  `deny_unix`, `allow_unix`, `deny_abstract` (`sandbox::session_sockets()`): all of
  `$XDG_RUNTIME_DIR` (bus, `systemd/private`, rootless docker/podman, keyring control, editor
  and terminal IPC) except `gnupg/` and `$SSH_AUTH_SOCK`, the `DBUS_SESSION_BUS_ADDRESS`
  targets, `/tmp/tmux-<uid>` and screen's directories. bubblewrap mounts a private writable
  tmpfs over each with the allowed sockets bound back; Seatbelt denies `network-outbound` to
  them and also denies `launchctl`, `open`, LaunchServices lookups and Apple Events (not run
  on a Mac yet: `tests/macos_sandbox_check.sh`). Landlock cannot mediate `connect(2)`, so the
  trampoline now forks (`tandem_shim::connect_guard`): the child applies landlock plus a
  seccomp filter that hands every `connect(2)` to the parent (`SECCOMP_RET_USER_NOTIF`; also
  `io_uring_setup` → `EPERM`, foreign ABIs killed) and execs the harness; the parent, a
  subreaper outside the sandbox, copies the address once, takes the caller's socket with
  `pidfd_getfd`, opens a path `O_PATH`, judges the opened inode (prefix and dev/ino of
  `deny`/`deny_connect`, `deny_unix` minus `allow_unix`) and connects through
  `/proc/self/fd/<n>`, so no argument is re-read after the check. This also makes
  `deny_connect` (the daemon socket) real under landlock. Startup files (`persistence_paths`:
  shell rc/profile files, `~/.ssh`, `~/.gitconfig`, `~/.config/{git,fish,systemd,autostart,
  environment.d}`, `~/.local/share/systemd`) are read-only to the harness; missing systemd and
  autostart directories are created first so the rule exists. Daemon-side "positive owner
  proof" was not added: any proof file the sandbox hides is readable by a process that got
  out, so closing the way out is the fix; the ancestry check stays as is.
- Secret Service on Linux when a session bus exists, else the 0600 file labeled
  plaintext-at-rest (SPEC §10.6), with a `doctor` check; `doctor` also reports the sandbox
  backend. The harness cannot reach the Secret Service (the session bus is refused above).
- Wiring: `serve` creates the registry and calls `Daemon::set_spawns` before accepting
  connections, and hands the same `Arc` to `DriverOptions`/`PtyManager`/the gateway.

## 9. Daemon hooks and `serve` wiring

`Daemon::{spawns, set_spawns, trust, set_trust}` (built; defaults `NoSpawns`, `NoTrust`).
`Daemon::serve` resolves the principal with `auth::resolve_principal(peer, PeerContext{owner_uid,
owner, spawns, trust})` (built). `trust::TrustDirectory` (built trait, `NoTrust` stand-in):
`psk_for(&PskRef)`, `principal_for_noise(remote_static, psk, handshake_hash, route)`,
`acl(thread)`, `turn_cap(principal, thread)`.

`Daemon::{identity, set_identity}` (built; `open_daemon_on` sets the `FileIdentity`, §2).
`ConnShared.peer` holds the transport's `PeerInfo` (built). `rpc::Route::Relay` sends the relay
RPCs to `relay::handle(daemon, conn, op_id, rpc)` after `authorize` (built, `Unimplemented`).

`serve.rs` (shared): each track adds exactly one call in `open_daemon_on`/`serve`, in this
order: sandbox `set_spawns(..)`, trust `set_trust(..)` (its constructor takes
`daemon.identity()`), relay `relay::start(daemon, settings)` (after the listeners are up; reads
`daemon.identity()`). Nothing else in `serve.rs` changes (the `Identity` migration is done).

## 10. Clients (track: clients)

- **Phone app** `apps/mobile/` (Tauri 2 iOS first, Android after): reuses `apps/ui` with a
  phone layout (responsive shell, `apps/ui/src/shell/*` phone variants behind a
  `layout = phone` signal; heavy views virtualized). Rust side uses `tandem-client::relay` and
  the same `ipc::Channel` packed-batch boundary as desktop. Push registration: native plugin →
  `push.register`. iOS build, signing, APNs entitlement and device runs are Mac steps
  (list them; build everything up to that point here).
- **Guest web** `apps/guest-web/`: separate Vite build of `apps/ui` with the guest feature set,
  published to a versioned, immutable bucket path behind a CDN (`infra/relay` holds the
  Terraform; relay track writes it, clients track supplies the build). Strict CSP (`default-src
  'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src wss://<relay>; ...`), no
  third-party scripts, content hashes published.
- **WASM transport** (`crates/tandem-client-wasm`, relay track): wasm-bindgen API the guest UI
  wraps as a `Link` (`apps/ui/src/protocol/client.ts`):
  ```ts
  class RelaySession {
    static fromLink(fragment: string, keyStore: KeyStore): Promise<RelaySession>;
    connect(): Promise<void>;          // relay open + Noise IKpsk2 + mux
    send(payload: Uint8Array): void;   // one L3 payload incl. codec tag; ch 0 vs 1 decided inside
    onBatch(cb: (packed: Uint8Array) => void): void; // tandem_client::link::pack_batch format
    onStatus(cb: (s: "connecting"|"open"|"reconnecting"|"closed", reason?: string) => void): void;
    sas(): string;                     // 6-char SAS of the current handshake (pairing/knock screens)
    close(): void;
  }
  ```
  `KeyStore` keeps the guest's X25519 key and enrollment in IndexedDB. Until it exists the
  guest UI develops against the dev WS transport. `apps/ui/src/protocol/client.ts` (exists;
  the environment-facing `Link` wrapper) is the clients track's: it adds the `RelaySession`
  adapter there; wire owns the transports underneath.
- **Joining side of pairing and invites** (clients; SPEC §10.2 "other own devices", "Desktop
  and phone clients can join another person's daemon by invite"): `apps/ui/src/features/join`
  (new): scan/paste a link, connect with the link psk as `Pending`, show the SAS while waiting
  (`pairing.claim` → `awaiting_confirmation`) or the knock state (`invite.knock` →
  `awaiting_owner`), handle `Enrolled` + `Goaway{reconnect}`. Enrollment storage
  (`device_secret`, grant, the device's X25519 key): macOS/iOS Keychain ThisDeviceOnly,
  Android Keystore-wrapped file, IndexedDB on web, behind one Tauri command set
  (`enrollment_store`/`enrollment_load`/`enrollment_forget`, built on the existing
  `apps/desktop/src-tauri/src/keychain.rs`). Desktop: the Tauri side that
  connects an environment through `tandem-client::relay` and stores enrollments
  (`apps/desktop/src-tauri/src/relay_env.rs`, new, plus its command registration) is clients
  too; the owner-side pairing UI (QR, SAS entry) stays trust's `features/devices`.
- **Offline queue** (clients; SPEC §10.7): while disconnected, the phone keeps mutations (with
  the `op_id` minted when the user acted) in a persisted queue (`apps/ui/src/state/offline.ts`,
  new, IndexedDB/app storage), shows them as pending, and re-sends them in order after
  `Welcome` on reconnect; the daemon's op_id dedupe makes re-sends safe. Approvals answered
  offline go out as ordinary `request.answer`; `already_resolved` replies mark them stale.
  Only thread-actor mutations are persisted (`turn.send`, `turn.steer`, `turn.stop`,
  `request.answer`, `comment.add`): each names a thread (so the thread's queue strip shows and
  dismisses it) and each writes an `op_id` receipt. Not every mutation does (accounts dedupe
  only `account.add`/`remove`, MCP only add/remove/import), so the rest, and every channel-0
  (secret) call, keep only their in-session re-send and are never written to storage. The queue
  is wired for phone-layout and relay environments only.
- **Content isolation** (clients): `html_render`, MCP Apps `ui://` and any agent/guest HTML in
  sandboxed iframes on a separate origin without `allow-same-origin`, strict CSP, no Tauri IPC;
  markdown sanitizer allowlist; XSS corpus in CI (`apps/ui/e2e/xss/`). Desktop capabilities
  (`apps/desktop/src-tauri/capabilities/main.json`) expose only typed commands.
- **bench/device**: scripted runs on an iPhone and a low-end Android against written budgets
  (SPEC §0 phone column); harness here, device runs are user steps.

### 10.1 Clients-track additions (hooks other tracks rebase onto)

Added by the clients track beyond the list above; trust and wire keep these when they rebase.

- **`Environment` hooks** (`apps/ui/src/state/environment.ts`):
  - `EnvironmentInit.outbox?: Outbox` (`state/offline.ts`): `restore()` at construction,
    `added`/`sent`/`settled` per mutation by `op_id`. The `Outbox` filters what it keeps.
  - `onEnrolled(fn) -> unsubscribe`: the `enrolled` server message (channel 0). The `knock`
    arm right above it stays trust's (share feature); both are one `case` each.
  - `cancelQueued(op_id) -> bool`: drops a not-yet-sent queued mutation.
  - `Goaway{reason: reconnect}` reconnects (after `Enrolled`, and the relay's connection cut),
    like `restarting`/`shutting_down`.
- **`state/environments.ts`**: one `outbox:` line in `addDev` (phone layout only).
- **Guest key store** (web, IndexedDB; `features/join/keystore.ts`, shared with the relay
  track's `crates/tandem-client-wasm`): `enrollment:<daemon_id>` =
  `{relay, daemon_id, dk, enrollment: Enrollment}`; `enrollment-env:<env_id>` = `daemon_id`;
  keys the WASM module writes itself (its X25519 device key) use the `wasm:` prefix. The
  single-use pairing/invite secret is never stored. WASM API addition next to `fromLink`:
  `static fromEnrollment(daemonId: string, keyStore: KeyStore): Promise<RelaySession>` reads
  that record and handshakes with the device psk (HKDF(`device_secret`, label `device`), §3.4).
  The guest build calls `fromLink` only while joining and `fromEnrollment` afterwards.
- **Desktop shell**: `tandem-frame:` URI scheme (`apps/desktop/src-tauri/src/frame_host.rs`,
  serves the isolated frame host with its own CSP), registered with one
  `.register_uri_scheme_protocol` line plus `mod` lines in `lib.rs`; the window CSP's
  `frame-src` changes from `'none'` to `tandem-frame: http://tandem-frame.localhost`. The five
  `relay_env_*`/`enrollment_*` commands are listed in `build.rs` `COMMANDS` and
  `generate_handler!`. `security-framework` (macOS/iOS keychain with ThisDeviceOnly) is a
  desktop-crate dependency.
- **bench/ui**: the scenario code moved from `apps/ui/e2e-bench/ui.spec.ts` to
  `e2e-bench/shared.ts` (unchanged behaviour) so `bench/device` runs the same scenarios at a
  phone viewport; a track that edits bench/ui scenarios edits `shared.ts`.
- **Open: `push.resolve`** (proposed relay-track row, OwnDevice):
  `push.resolve{opaque: String} -> PushTarget{thread_id}`, answered from the daemon's
  opaque-to-thread map (§3.5). Until it exists the app opens the newest thread in the tap's
  state among the daemons that accepted this phone's token (all daemons if none has).

## 11. Ownership

| track | owns (create or edit) |
|---|---|
| **wire** | `crates/tandem-mux/**`; `crates/tandem-wire/src/{framed,zstd_ctx,transport,pacing}.rs`; `tandemd/src/link.rs`; `tandemd/src/conn.rs` (main loop, Welcome caps, channel open/route, outbox drain, `keep_out_of_compression` bypass; not the `reply_for` body); `tandem-client/src/{link,client}.rs` (channel routing, per-connection reply matching); `apps/ui/src/protocol/{mux,frame,devws,tauri,batch,scheduler,codec,secret-rpcs}.ts`; `crates/tandem-proto/src/channels.rs`; `bench/ssh/**`, wire-bytes cases in `bench/replay`. Also touched by the M5 wire build (recorded here, outside the original list): `tandemd/src/client.rs` (the in-tree test/CLI client: L3 class per send, `Hello` caps, wire stats), `apps/ui/src/protocol/decode.worker.ts` (one line: `send` goes through `DevWsLink.sendMsg`) |
| **relay** | `crates/tandem-relay/**` (new); `crates/tandem-client-wasm/**` (new); `tandemd/src/relay/**` (incl. `handle` for its RPCs; `keys.rs` is built, change only additively); `tandemd/src/rpc.rs` (`Route::Relay` arms only); `tandem-client/src/relay.rs`; `crates/tandem-proto/src/relay.rs`; `crates/tandem-wire/src/noise.rs` (message adapter, message-count close); `infra/relay/**` (new); `0008_push.sql`; settings `relay.*`, `push.*`; `serve.rs` one start call; MCP redirect (`mcp/oauth.rs`, `redirect_for` in `mcp/gateway.rs`); relay case of the approval-during-upload bench |
| **trust** | `tandemd/src/auth.rs` (`authorize` body, Noise arm); `tandemd/src/trust/**`; `tandemd/src/projection.rs` (incl. `keep_out_of_compression`); `conn::reply_for` body; `tandemd/src/actor.rs` (cap/taint/quota in `decide`); `actor/task.rs` (projection hook sites only); `hub.rs` (`ShellHub::publish` hook only); `tandemd/src/daemon.rs` (`dispatch` ACL incl. PTY/blob thread resolution, + routes for its RPCs in `rpc.rs`); `upload.rs` (thread check + quota only); `harness/{claude,codex,acp}/session.rs` (per-turn cap only); `mcp/policy.rs`, `mcp/gateway.rs::bind_turn`; `0007_trust.sql`; settings `share.*`, `quota.*`; `apps/ui/src/features/{share,devices,audit}` (share includes the "shared, N watching" banner from `Presence`, SPEC §10.4) |
| **sandbox** | `crates/tandem-shim/**` (incl. `sandbox.rs`, server exec path); `tandemd/src/sandbox/**`; one-line spawn registrations in `harness/{claude,codex,acp}/mod.rs`, `harness/orphan.rs`, `pty/acp.rs`, `mcp/upstream.rs`, `git` hooks; `Daemon::reattach_shims` re-registration; `doctor.rs` sandbox/secret checks; secret store backend (`accounts/secrets*`); settings `sandbox.*` |
| **clients** | `apps/mobile/**` (new); `apps/guest-web/**` (new); `apps/ui/src/shell/**` (phone layout); `apps/ui/src/lib/isolation/**` (new), markdown sanitizer; `apps/ui/src/features/{push,join}` (new); `apps/ui/src/state/offline.ts` (new); `apps/ui/src/protocol/client.ts` (relay `Link` adapter); `apps/ui/e2e/xss/**`; `apps/desktop/src-tauri/capabilities/**`, `apps/desktop/src-tauri/src/relay_env.rs` (new) + its command registration line; enrollment keychain storage (desktop, mobile, web); `bench/device/**` (new) |

## 12. Merge hotspots and rules

Merge order: **wire → sandbox → trust → relay → clients** (relay needs trust's
`TrustDirectory`; clients need relay's WASM API and trust's features). Trust does **not** need
relay: the daemon keys, `daemon_id`, `Daemon::identity()`, `mint_grant` and the `relay.url`
setting are all in base, so trust can wire `set_trust` and run a real-binary
`pairing.start`/`invite.create` test (links carry `relay.url`, `dk`, a signed grant) on its own;
the handshake half of that flow is tested by relay after it merges. Rebase on `m5-base`
regularly; each track's final state must pass every gate on its own.

| hotspot | who | rule |
|---|---|---|
| `tandem-proto` enums/structs, `samples/mod.rs`, goldens, `gen/proto.ts`, `rpc-kinds.ts` | all | append-only blocks per track; regenerate generated files after merge, never hand-merge |
| `tandemd/src/conn.rs` | wire, trust | wire owns the loop and routing and keeps the `reply_for(..)` call on every result; trust only edits `welcome()` (roles for non-owners, `Enrolled`, pending connections stay on ch 0), the `Pending` branch of `on_payload` and the body of `reply_for`. **Changed by wire (trust merges against it):** `on_payload(.., msg, arrived: ChannelClass)` gained `arrived` (the class of the channel the message came on; a secret call on channel 1 is refused), and `link::Inbound::Payload` is now a struct variant `{ channel, class, payload }` |
| `tandemd/src/client.rs`, `apps/ui/src/protocol/decode.worker.ts` | wire | edited by the wire build (see §11); other tracks rebase onto it |
| `tandemd/src/rpc.rs`, `daemon.rs::dispatch` | trust, relay | trust owns dispatch and its routes; relay only touches the `Route::Relay` arms in `rpc.rs` and the body of `relay::handle` (the dispatch call is built) |
| `pty/mod.rs`, `pty/manager.rs` | trust reads | `thread_of` is built; nobody else changes these in M5 except sandbox's one-line registration in `pty/acp.rs` |
| `tandemd/src/auth.rs` | trust, sandbox | trust owns it; sandbox changes only `sandbox/` (the Unix arm already calls `principal_for_unix_peer`) |
| `harness/*/session.rs` vs `harness/*/mod.rs` | trust, sandbox | trust: per-turn cap in `session.rs`; sandbox: spawn/launch in `mod.rs`/`orphan.rs`; neither edits the other file |
| `actor/task.rs`, `hub.rs` | trust (wire reads) | only the documented hook sites change; wire changes nothing here (routing is in `conn.rs`) |
| `mcp/gateway.rs` | trust, relay | trust: `bind_turn` and `Initiator`; relay: `redirect_for(peer)` in the sign-in start path only |
| `serve.rs`, `daemon.rs` | sandbox, trust, relay | one call each in the order of §9; trust owns `dispatch`, others add accessors only |
| `apps/desktop/src-tauri/src/lib.rs` (`generate_handler!` list) | clients | registration lines for the `relay_env` commands and the `tandem-frame:` scheme (§10.1) |
| `apps/ui/src/state/environment.ts` | clients, trust | clients' hooks in §10.1; trust's `knock` arm is its own `case` next to `enrolled` |
| `settings.rs` | relay, trust, sandbox | one appended key block per prefix (§0.4) |
| migrations | trust, relay, sandbox | numbers reserved in §0.3 |
| `apps/ui/src/features/index.ts`, `shell/App.tsx` | trust, clients | one registration line per feature; phone layout changes in `shell/` belong to clients, trust adds panels only through extension points |
| `crates/tandem-wire/src/noise.rs` | relay (wire reads) | base added psk/SAS/`PskRef`/`x25519_public`; relay owns further changes |
| `tandemd/src/trust/mod.rs` `TrustDirectory` | trust, relay | relay added one defaulted method, `device_expiry(device_id) -> Option<Option<u64>>` (`Some(None)` live without expiry, `Some(Some(ms))` live until, `None` unknown/revoked/expired). `relay.grant` uses it for `device_grant_exp` and refuses (`forbidden`) on `None`, so trust's directory must implement it before merge or enrolled devices get no grant refresh |
| `tandemd/tests/serve_drivers.rs` (base real-binary test) | all | relay made its two relay lines agnostic (call, ignore result); relay behaviour is asserted in `tests/relay_serve.rs`. Keep track-specific assertions in each track's own test file |
| `Cargo.toml` root | all | `m5-base` declared `hkdf` and `ed25519-dalek` (tandemd uses it for the keys); anything else goes in the crate's own manifest (M1 precedent) |

## 13. Open questions (for the user / SPEC owner)

1. Route grants (R5) are adopted as a relay-side filter; SPEC §10.1 does not name them. If they
   are not wanted, `ClientCtl::Open` would carry only the psk hint, and the relay could not
   drop junk before it reaches the daemon.
2. Pairing SAS: the owner **types** the device's 6-character code (`pairing.confirm{sas}`)
   instead of comparing two codes and tapping; stricter, slightly more friction.
3. Steady-state psk for enrolled devices is a per-device secret issued at enrollment
   (`psk_device`), so revoking a device also invalidates its psk; SPEC says only "psk from the
   pairing or invite secret".
4. Registration tokens: who mints them (an admin CLI on the relay host, or a Terraform output)
   and how a user's "account allowlist" is represented, since the relay has no database.
5. Push: should a device that is connected but backgrounded (iOS suspended socket) still get
   push? The default here is yes unless the device viewed the thread in the last 30 s.
6. Splice flow control (`WINDOW`, 128 KiB per conn) and the duplicate probe are this page's
   additions to R5; SPEC §10.1 says only "rendezvous" and "duplicate registration alerts".
7. The guest-web origin and relay hostnames (custom domains), the GCP project, the Apple
   Developer team and the Firebase project are user inputs (SPEC §15).

## 14. Integration (`m5-int`)

The five tracks merged in order (wire, relay, trust, sandbox, clients) with `--no-ff`. Conflicts
and how they were kept both ways:

- `trust/mod.rs`: relay's `TrustDirectory::device_expiry` and trust's directory methods both
  kept; `Trust` implements `device_expiry` (None for revoked/expired/Pending, else the
  enrollment's `expires_ms`), and `device_record` fills `push` from the push registry.
- `tests/serve_drivers.rs`: wire's channel-plan/zstd test and trust's links/audit test both kept.
- `apps/ui/src/state/environment.ts`: trust's knock listeners and clients' outbox/enrolled
  handling both kept.

Gaps closed at integration:

- **Wire across tracks**: direct replies go through `Link::send_class` with the channel plan;
  `trust::proof` first-message rules unchanged (the pending path stays on channel 0, asserted
  in `tests/m5_e2e.rs`). Order of transforms on a frame: projection (trust, per connection) →
  zstd (wire, per connection and direction) → Noise (relay). `tune_tcp` is now called on every
  relay socket (daemon link, native client, relay `tap_io`) and the dev WS listener/dialer.
- **Pacer**: `DrainPacer` rate samples span >= 10 ms, so PONG clumps from the relay's token
  bucket no longer inflate the budget; relay approval-during-upload p95 57 -> 37-52 ms over
  four n=15 runs against a 50.6-50.7 ms budget: met in 3 of 4, marginal. The bench now takes
  60 samples by default; see `docs/perf/relay-latency.md` for the n=60 result.
- **Browser core**: the wasm core has no zstd (zstd-sys needs clang for wasm32), so it filters
  its `Hello` caps to `channels.v1` (`CORE_CAPS`); `RelaySession.fromEnrollment(daemonId,
  keyStore)` reconnects from the stored `enrollment:<daemon_id>` record
  (`core::route_from_enrollment`). Native desktop/phone connect through `relay_env.rs`
  (`route_from_link`, enrolled route with the device psk, `relay::connect`).
- **UI zstd**: `apps/ui/src/protocol/zstd.ts` (`fzstd` 0.1.1 streaming `Decompress`), used by
  `mux.ts` for COMPRESSED frames (refused on channel 0 or when not negotiated); the dev WS link
  offers `zstd`. The fixture `apps/ui/src/protocol/fixtures/zstd-stream.json` is produced by
  the Rust writer (`crates/tandem-wire/tests/zstd_fixture.rs`, `TANDEM_BLESS=1`).
- **Push**: `push.register`/`push.unregister` store tokens in `0008_push.sql`
  (`tandem_store::push`); `relay::push` observes `ShellHub` thread status
  (`ShellHub::observe_status`) and on `WaitingForApproval`/`WaitingForInput` entry, busy ->
  `Idle` (Completed) and busy -> `Error`/`Interrupted` (Failed) sends `DaemonCtl::Push` with a
  random `opaque` and a per-thread opaque `collapse_id` to every registered device of the owner
  and of members/guests in the thread's ACL, skipping a device currently subscribed to the
  thread. `push.resolve{opaque}` (new RPC, OwnDevice) maps the id back for the device it was
  sent to (4,096 ids, 7 days). `push_result{unregistered}` forgets the token; `device.revoke`
  forgets it too. The relay refuses `Push` when it has no push provider configured.
- **OAuth through the relay**: `McpGateway::redirect_for(peer, Ready.oauth_redirect)` picks the
  relay redirect for Noise peers; the daemon answers `OauthCallback` with
  `OauthCallbackResult` from the gateway's `oauth_callback(query)`; the relay only forwards the
  opaque query (state + code, useless without the PKCE verifier).
- **Terraform** (`infra/relay/terraform`): targets an existing project
  given by the required `var.project_id` (no project, billing or folder resources);
  every resource is named `tandem-*`; the README documents one `tandem-relay token new` per
  coworker.

All-track test: `crates/tandemd/tests/m5_e2e.rs` (relay on loopback behind a capturing proxy,
real `tandemd serve` with drivers and landlock required, QR + SAS pairing, knock-admitted
viewer and driver, `channels.v1` + `zstd`, redaction, turn cap + taint, content-free APNs push
to a mock + `push.resolve`, forced cut with exactly-once `op_id`, no plaintext at the relay).

Left open:

1. Guest web (wasm) stays on `channels.v1` without zstd until zstd builds for wasm32 (clang in
   the toolchain, or a pure-Rust decoder in the core).
2. `browser_relay_session_in_chromium` needs the `wasm-bindgen` CLI (0.2.130) and was not run
   here; the core's `fromEnrollment` is unit-tested natively. (2026-12-05: the CLI is now part
   of the `apps/ui` Playwright web server via `scripts/build-wasm.mjs`, and `e2e/direct.spec.ts`
   runs the WASM transport end to end over a direct route in Chromium and WebKit; see §15.10.)
3. iOS: APNs entitlement, signing and device runs are Mac steps; push was proven only against
   a mock APNs. FCM is implemented on the relay but no Android client exists.
4. Push suppression is "subscribed to the thread now", not §13.5's "viewed in the last 30 s"
   (a backgrounded iOS socket that stays subscribed suppresses push until it drops).
5. Grant refresh (done after review): every device grant expires within 90 days
   (`DEVICE_GRANT_TTL_SECS`, earlier for a guest whose enrollment ends), and a device whose
   grant expired cannot reach the relay to ask for another, so it would have to pair again.
   Each enrolled relay connection now calls `relay.grant` once it is within 30 days of expiry
   (`apps/ui/src/features/join/relay.ts` `refreshGrant`) and stores the new grant: native
   shells through `enrollment_grant_expires`/`enrollment_set_grant` (`relay_env.rs`, keychain),
   browsers in the `enrollment:<daemon_id>` record `RelaySession.fromEnrollment` reads. Not
   run on a phone; the refresh is unit-tested and the RPC is exercised in `m5_e2e`.
6. Terraform was validated only (`terraform validate`); no plan/apply against the project.

## 15. Direct connections (SPEC §10.1a)

The relay is optional: the daemon can accept remote devices itself, over the LAN or Tailscale.
Built in `crates/tandemd/src/direct/` (listener, address detection, supervisor),
`crates/tandemd/src/noise_accept.rs` (the Noise responder shared with relay splices) and
`crates/tandem-client/src/routes.rs` (route racing).

### 15.1 Protocol

- **L0**: a WebSocket on the daemon, `GET /v1/connect?d=<daemon_id>`, subprotocol
  `tandem-relay.v1`: the relay's client protocol (§3.2) spoken to the daemon itself. The client
  sends one text `{"t":"open","grant"}`; the daemon verifies the grant against its own Ed25519
  key (`relay::verify_grant`: signature, `d` = this daemon, not expired), answers `opened` or
  `refused{reason}`, and then each binary message is one Noise message. TLS (`wss://`) on the
  same port when `network.direct.tls_cert`/`tls_key` are set (first byte sniffed); plain `ws://`
  otherwise. Noise is the security layer either way.
- **L1**: Noise_IKpsk2 exactly as §3.4, prologue `prologue(daemon_id, "direct")`
  (`tandem_proto::relay::DIRECT_BINDING`) on every direct route, so the prologue does not depend
  on the address used and one enrollment works on all of them. The relay prologue is unchanged.
  The grant names the psk record; an unknown, expired or spent record runs the handshake with a
  random decoy psk, so it fails exactly like a wrong secret. `Daemon::serve` runs
  `trust::proof::first_message`, so a wrong psk never consumes a pairing or an invite use.
- Mux: dead after 30 s of silence (relay: 25 s); no hourly self-reconnect on direct routes.
- `PeerInfo::Noise.route` = `"direct"` (audit rows).

### 15.2 Settings (daemon scope)

| Key | Default | Meaning |
|---|---|---|
| `network.direct.enabled` | `false` | Listen at all. |
| `network.direct.bind` | `"tailscale"` | Comma/space list of `tailscale` (the addresses `tailscale status --json` lists as `Self.TailscaleIPs`; without the CLI, 100.64.0.0/10 on a `tailscale*`/`utun*` interface or fd7a:115c:a1e0::/48; never a CGNAT address on another interface), `lan` (private IPv4 and IPv6 ULA addresses of real interfaces; link-local and container/VM bridges such as `docker*`, `br-*`, `cni*`, `flannel*`, `veth*`, `virbr*`, `vmnet*` excluded: `net::is_virtual_iface`) or IP addresses. `0.0.0.0`/`::` only when listed. Validated on `settings.set`. |
| `network.direct.port` | `"47821"` | `0` = ephemeral (tests). |
| `network.direct.tls_cert`, `tls_key` | unset | PEM paths, e.g. from `tailscale cert`. tandem never runs `tailscale cert`/`serve`/`funnel`. |

`tandemd serve --direct <ip:port>` overrides for development (`--dev-ws` implies
`127.0.0.1:0`, a loopback route). With no route at all (`direct` off and no `relay.url`),
`pairing.start`/`invite.create` answer `conflict` naming both settings; the UI offers "Turn on
direct connections" or a relay URL (`apps/ui/src/features/share/route-setup.tsx`).

### 15.3 Pre-auth limits (`direct::listener::Limits`)

Per-IP token bucket (burst 20, refill 1/s), 8 unauthenticated sockets per IP, 64 in total, a
10 s deadline from accept to the end of the handshake, WebSocket message and frame cap 80 KiB.
A wrong path or daemon id gets a bare `404` with no body. Excess connections are closed without
a response.

### 15.4 Routes

- `RouteHint{kind: direct|relay, via: loopback|lan|tailscale|magic_dns|manual|relay, url}`;
  default priority `RouteVia::rank` (loopback 0, LAN 1, Tailscale 2, MagicDNS 3, manual 4,
  relay 9).
- The supervisor ticks every 2 s: re-reads the settings, enumerates interface addresses
  (`getifaddrs`), rebinds when they change, and asks `tailscale status --json` (read-only, 3 s
  timeout, every 30 s or on change; `TANDEM_TAILSCALE_BIN` overrides the binary) for the
  MagicDNS name. Routes = one per bound address, MagicDNS when a Tailscale address is bound,
  plus the relay when `relay.url` is set.
- Advertised in links (`r`, fragment only), in `Welcome.routes` (empty from older daemons) and
  in `network.status`.
- Clients (`tandem_client::routes`): `connect_best` starts routes in order, 300 ms apart or as
  soon as the previous fails, each direct step bounded by 2.5 s; a lower route that answers
  waits 250 ms for higher ones in flight. Losing attempts are dropped before sending a transport
  message, so racing is safe with single-use secrets. `RouteBook` keeps the routes and the last
  good one (tried second); `Welcome.routes` replace the stored list. `RouteConnector` (and the
  native shells' `relay_env.rs`) probe higher routes every 30 s while on a lower one with
  `routes::answers` (the full `open` + Noise handshake to the pinned `dk`, dropped before any
  transport message; a TCP answer alone could be another host, such as the device's own Docker
  bridge at an advertised address) and close the stream (`a better route is available`) so the session reconnects with
  resume and `op_id` re-send.
- Native shells keep `routes` and `last_good` in the keychain record next to the enrollment
  (`enrollment_set_routes`); browsers keep `routes` in `enrollment:<daemon_id>`.
- Browsers (`tandem-client-wasm`): `browser_routes` keeps only what the page may open (from an
  `https:` page: `wss://` and loopback); routes are tried in order with a 4 s per-attempt bound on
  direct ones, and every reconnect starts from the top. The published guest page's CSP allows
  the relay origin only, so browser guests of a relay-less daemon use the native apps (SPEC
  §10.7).

### 15.5 Push without a relay

`push.register` succeeds and stores the token; `notify` skips sending when no relay link
exists. The desktop app (`setNotifier` in `features/desktop`) and browsers (Web
`Notification`) raise local notifications from thread status changes while running and
connected (`features/notifications`). **The phone gets none**: WKWebView has no `Notification`,
the mobile shell has no notification plugin, and iOS suspends the app in the background. When a relay is configured later, stored tokens start
receiving pushes with no client action.

### 15.6 Tests

- `crates/tandemd/tests/direct_serve.rs` (real `tandemd serve` with drivers):
  `direct_pairing_invites_fallback_and_route_updates_through_real_serve` (off by default, bind
  validation, pairing + SAS, wrong secret, spent pairing fails like a wrong secret, invite knock
  with a wrong secret leaves `uses` at 0, admitted driver runs a turn, viewer `Forbidden`,
  fallback from a dead route, `Welcome.routes` learned and used on 127.0.0.2, the browser core
  (`tandem-client-wasm`) over direct with its device psk plus `relay.grant` with no relay,
  disable) and
  `direct_pre_auth_limits` (404, per-IP cap, handshake deadline, message cap, rate limit and
  refill).
- Unit tests: `direct::{parse_bind, net::classify, net::parse_tailscale_status, listener}`,
  `tandem_client::routes` (racing, ordering, book), `tandem-client-wasm` core (`browser_routes`,
  direct binding), `relay_env.rs` (stored routes), `apps/ui` `join.test.ts` (route parsing,
  stored routes).
- `m5_e2e.rs` still passes over the relay. `tandem-dev-peer` now lives in `tandem-client` and
  dials links over the same route code.

### 15.7 Route model and device-local preferences

Routes are `direct` or `relay`; the relay is one route type in the ranked list and is deferred
(no relay route is advertised unless `relay.url` is set). Each client keeps
`tandem_proto::relay::RoutePrefs{extra, order}` next to its enrollment (native: keychain record
`prefs`; browser: `enrollment:<daemon_id>.prefs`). `RoutePrefs::apply(advertised)` = advertised
+ `extra` (relabelled `via: manual`, or `relay`), sorted by position in `order`, unnamed routes
after by rank; at most 16 extras; never sent to the daemon. `Welcome.routes` replace only the
advertised part. The TS mirror is `apps/ui/src/features/network/model.ts` `applyPrefs`.
`RouteBook::effective()` feeds racing; `above(route)` is what the 30 s probe tries.

Native shell commands (`relay_env.rs`, desktop and mobile):
`enrollment_routes(env_id) -> RouteInfo{advertised, prefs, effective, last_good}`,
`enrollment_set_route_prefs(env_id, prefs)` (each URL checked like advertised routes; an empty
effective list is refused), `route_probe(url) -> bool` (TCP connect, 2 s).
`EnrollmentStore.routeInfo`/`setRoutePrefs` wrap them (or the browser record) in `apps/ui`.

### 15.8 Network changes (`tandem_client::netwatch`)

Polls `getifaddrs` every 2 s (loopback, link-local and container/VM bridges ignored; an IPv6
global address counts by its /64, so privacy addresses rotating change nothing). A change that
holds for 1 s closes the session with `network changed` when an address went away, or when
only addresses appeared and a higher route now `answers`; otherwise the watch re-arms on the
new set. The reconnect races routes from the top
(resume + `op_id` dedup, so queued mutations stay exactly-once). Used by the native shells'
connection loop next to the better-route probe. Browsers rely on the WebSocket closing.

### 15.9 Daemon additions

- `network.status` adds `detected: [DetectedAddr{iface, ip, via, bound}]` (usable interface
  addresses, loopback only when bound, Tailscale's own IPs, and any bound address no interface
  names, e.g. 127.0.0.2) and `tailscale: {dns_name, ips}` from `tailscale status --json`
  (cached 30 s, refreshed by the RPC even while the listener is off).
- Unbinding an address (settings change, address gone) closes the sessions accepted on it
  (`Bound` holds a `watch::Sender` whose drop ends each connection task).
- `tandemd serve --direct-from-settings`: with `--dev-ws`, keep the direct listener under the
  settings instead of the loopback override (used by the UI e2e).

### 15.10 UI and e2e

- `apps/ui/src/features/network/`: Settings › Network access (toggle, Tailscale / LAN / other
  addresses, port, detected addresses, routes with reachability), `RouteList` (pairing QR,
  invite link, Join), `RoutesEditor` (Settings › Environments: route in use, reorder, Test,
  Add route, Default order). `state/active-route.ts` holds the route each environment is using
  (from the native `open` status event or `RelaySession.route()`), shown as "via …" in the phone
  thread list and Settings › Environments.
- The browser build (`pnpm build:web`; the Playwright web server runs the same script; the
  Tauri `pnpm build` leaves it out) ships the WASM transport: `scripts/build-wasm.mjs` checks that the
  `wasm-bindgen` CLI matches `Cargo.lock` (0.2.130; `TANDEM_WASM_BINDGEN` or `PATH`), builds
  `tandem-client-wasm` for `wasm32-unknown-unknown` and writes `public/wasm/` (gitignored).
  `TANDEM_E2E_SKIP_WASM=1` skips it and `e2e/direct.spec.ts`.
- Fixed in `tandem-client-wasm` `next_route`: a session that had opened and then dropped was
  counted as a failed attempt when there were two or more routes, discarding its pending batch
  (the `Enrolled` reply after SAS). `socket_opened` now distinguishes them.
- `apps/ui/e2e/direct.spec.ts` (Chromium and WebKit, iPhone viewport for the phone): real
  `tandemd serve --direct-from-settings` with the `ui-direct` fixture; the owner turns on
  network access on 127.0.0.1 + 127.0.0.2 from Settings, pairs by link with SAS, the phone
  streams a turn and approves a command, the owner turns route 1 off, the phone falls back to
  route 2 and a prompt sent across the switch lands exactly once (checked in `thread.history`),
  then the phone adds a dead route at the top and stays on route 2.
- `direct_serve.rs` additionally checks `detected`/`tailscale` (with a fake `tailscale`) and
  that a session on an unbound address is closed.
- iOS: native sockets, so no ATS exception; `NSLocalNetworkUsageDescription` for LAN routes; no
  Bonjour (`NSBonjourServices` absent). Mac steps in `docs/IOS-RELEASE.md` §4 and §6; user
  guide `docs/REMOTE.md`.
