# M0 interfaces (frozen after stage 1)

M5 contracts (channel plan, relay, trust, sandbox, clients) are frozen in
[`M5-INTERFACES.md`](M5-INTERFACES.md); it supersedes the "Channel plan" and "Deferred, with
owners" items below where they overlap.

Stage 1 created the workspace and froze the interfaces below. Stage-2 agents build in parallel
against them. SPEC.md v0.2 stays the source of truth; this page says who owns which file and what
each crate exposes today.

## Rules for parallel agents

1. **Stay in your files.** Edit only the crate or module you own (table below). Root `Cargo.toml`
   already declares every external dependency in `[workspace.dependencies]`. Add `foo.workspace =
   true` (plus local `features = [...]`) in *your* crate's `Cargo.toml`, never in the root.
2. **Frozen means additive only.** You may add variants, fields with `#[serde(default)]`, methods
   and modules. Do not rename, remove or re-type anything in `tandem-proto`, the mux frame
   format, the store schema `0001_init.sql`, `AdapterEvent`/`SessionCommand`, `Harness`,
   `PtyService`, `authorize` or the settings keys. If you truly need a breaking change, make the
   smallest one and name it in your reply.
3. **Proto changes need three things in the same change.** Run `cargo run -p tandem-proto --bin
   gen-ts`, re-bless the goldens with `TANDEM_BLESS=1 cargo test -p tandem-proto`, and add a
   sample for every new variant in `crates/tandem-proto/tests/samples/mod.rs` (the coverage test
   fails without one). New RPCs must also get a branch in `Rpc::category()`, `thread_id()` and
   `type_name()`; the matches are exhaustive, so the compiler enforces this.
4. **Schema changes go in a new migration** (`migrations/0002_*.sql`, appended to
   `MIGRATIONS`). Never edit `0001_init.sql` after merge, and never renumber the integer codes in
   `tandem-store/src/codes.rs` or `Effect::kind_code`.
5. **Placeholders.** Bodies you own that still return `NotBuilt` / `Unimplemented` are yours to
   replace. Do not add new `todo!()`/`unimplemented!()`; the clippy config denies both.
6. **Quality bar.** `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`
   and `cargo test --workspace` must pass. No commits; the orchestrator commits.
7. **Environment.** `source ~/.cargo/env`; node/pnpm are in `~/.local/bin`. A C toolchain
   (`build-essential`) was installed in stage 1 because rusqlite (bundled) and zstd compile C.

## Crates

| Crate / module | Stage-1 state | Stage-2 owner |
|---|---|---|
| `tandem-proto` | complete catalog, TS gen, goldens | frozen; additive changes by whoever needs them (rule 3) |
| `tandem-mux::frame` | built and tested | frozen |
| `tandem-mux::mux` | signatures only | **mux** |
| `tandem-wire` | unix/stdio/memory transports, zstd, Noise built; dev WS stub | **transport** (dev WS) |
| `tandem-store` | schema, migrations, pragmas, blob prep built; writer/readers stub | **store** |
| `tandem-fixtures` | format + `Replayer` built | M1 drivers (record fixtures) |
| `tandemd::{actor,hub,outbox,rpc}` | types, constants, owner-only routing | **actor/hub** |
| `tandemd::{transport,cli,main}` | paths, flock, `attach --stdio` built; `run` stub | **transport** (daemon run loop, Hello/Welcome, `tandem` CLI) |
| `tandemd::harness` | trait, events, `FakeHarness` built | frozen trait; M1 adds drivers as submodules |
| `tandemd::{auth,settings,pty}` | built (owner-only `authorize`, settings registry, `NoPty`) | frozen; M4 implements `PtyService`, M5 extends `authorize` |
| `apps/ui` | only `src/gen/proto.ts` (generated) | **ui** (shell, golden TS decode check) |

## Public API

**tandem-proto** (wasm-safe; serde conventions in its README):
- Ids: `ThreadId ItemId RunId ProjectId AccountId RequestId OpId PrincipalId MemberId InviteId
  EnvironmentId PtyId ChannelId`. Each is UUIDv7 on the wire as a 26-char Crockford base32
  string, with `new()`, `from_parts(ms, rand)`, `to_bytes()`/`from_bytes()` (16 bytes at rest)
  and `unix_ms()`.
- `ClientMsg { hello | call{id, op_id?, rpc} }`.
- `ServerMsg { welcome | goaway | ok{id, result} | err{id, error} | snapshot | event(EventEnvelope)
  | delta{thread_id, item_id, offset, text} | resync{thread_id, from_seq} | shell{gseq, change}
  | presence | knock }`.
- `Rpc` has 71 calls. `category() -> ActionCategory`, `thread_id()`, `is_mutation()` and
  `type_name()` exist on every one. Results are `RpcOk` (31 variants) or `RpcError{code: ErrorCode,
  message, trace_id}`. `RpcError::unimplemented(&rpc)` is the M0 stub reply.
- `Event` (24 durable kinds, dotted tags) travels inside `EventEnvelope{thread_id, seq: Seq,
  at_ms, author?, op_id?, event}`.
- Enums: `RuntimeMode` (with `rank`, `is_above` and `capped`), `InteractionMode`, `RequestKind`,
  `ApprovalDecision`, `FullAccessOverride`, `PushPhase`, `Role`, `ItemKind`, `ItemStatus`,
  `ThreadStatus`, `HarnessKind`, `Effort`, `AccountKind`, `AuthState` and others.
- `Principal{id, kind, name}` and `Author{principal, kind: human|agent|guest|system, name?}`.
  `ActionCategory` has `owner_only()` and `allowed_for(role)`.
- `codec::{encode, decode}` adds the 1-byte codec tag (0 = JSON). `ts::export()` and the
  `gen-ts` bin produce the TS file.

**tandem-mux**:
- `Frame{ty, flags, channel, payload}` with `encode`/`decode`. Layout: `u32 len | u8 type | u8
  flags | varint channel | payload`, with `MAX_PAYLOAD` = 16 KiB.
- `Flags::{FIN, COMPRESSED}`. `Priority{Control, Events, Pty, Bulk}`.
- `OpenParams` (OPEN payload), `window_frame`/`window_increment`, `ping_frame`/`ping_nonce`.
- `Mux` is sans-IO and takes time as `now_ms`: `new(Side)`, `open`, `accept`, `send`,
  `consumed`, `close`, `goaway`, `handle_frame`, `poll_event -> MuxEvent`, `poll_transmit ->
  Frame`, `on_tick`.
- Constants: `INITIAL_WINDOW` (256 KiB) and the ping/dead timers.

**tandem-wire**:
- `trait Transport: AsyncRead + AsyncWrite + Send + Unpin { fn peer(&self) -> &PeerInfo }`.
- Transports: `UnixListener::bind/accept` and `UnixTransport::connect` (with peer creds),
  `transport::stdio()`, `transport::memory_pair()`, `Joined<R, W>`, and `DevWsListener`
  (stub).
- `ZstdEncoder::compress` / `ZstdDecoder::decompress(.., limit)` keep one streaming context per
  direction and flush per frame.
- Noise: `NoiseHandshake::{initiator, responder}` → `into_session()`, then
  `NoiseSession::{encrypt, decrypt}`. The pattern is `Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s`.

**tandem-store**:
- `Store::open(path, StoreOptions)` creates the database, applies the pragmas and migrates.
- `Store::commit(CommitBatch) -> oneshot::Receiver<Result<CommitOutcome>>`, where
  `CommitBatch{thread_id, events, projection_ops: Vec<ProjectionOp>, chunks, receipt, effects,
  blobs}`.
- Readers: `thread_list`, `snapshot`, `history`, `events_after`, `item_text`, `item_chunks`,
  `settings`, `blob_put`, `blob_get`.
- `prepare_blob` / `unpack_blob`. `codes::{Code, event_kind}`. `migrate::{MIGRATIONS, migrate}`.

**tandem-fixtures**:
- `Transcript{harness, protocol, version, scenario, metadata, entries}` with
  `Entry::{ExpectOutbound, EmitInbound{after_ms}, Exit}`. T3's `runtime_exit` is accepted as
  an alias.
- `Replayer::{next_step, outbound, finish}` matches exact JSON, with the `"$any"` wildcard.

**tandemd**:
- `harness`:
  - `trait Harness { harness(), capabilities(&AccountInfo) -> Caps, open(SessionSpec) ->
    BoxFuture<Result<SessionHandle>> }`.
  - `SessionHandle` has `send_turn`, `steer`, `interrupt`, `answer`, `set_model`, `set_mode`,
    `stop_task`, `close` and `next_event`. `SessionHandle::pair(caps)` gives drivers a
    `SessionEnd`.
  - Frozen types: `SessionSpec`, `TurnSpec`, `AdapterEvent`, `SessionCommand`, `TurnOutcome`,
    `Caps` (with `effective_mode`).
  - `fake::FakeHarness` plays scripted turns and honours interrupts.
- `auth`:
  - `authorize(&Principal, Option<&SessionAcl>, ActionCategory)`. The M0 policy is owner-only.
  - `principal_for_peer(&PeerInfo, owner_uid, &owner)` maps a transport peer to a principal.
- `rpc::handle` authorizes first and then routes. Every route currently answers `Unimplemented`.
- `actor`:
  - `decide(&ThreadState, &Input) -> Decision{events, effects, reply}`.
  - `ActorContext{store, harnesses, pty}`.
  - Timing and memory constants per SPEC §4.1.
- `hub::Outbox::try_push -> Pushed{Queued, Merged, Resync}` enforces the caps (2,000 frames /
  8 MiB). Merging is left to stage 2.
- `outbox::Effect` provides `process_bound()` and `kind_code()`.
- `pty::PtyService` covers `open`, `attach`, `write`, `resize` and `close`. `NoPty` is the
  stand-in until M4.
- `settings`:
  - The `SETTINGS` registry uses dotted keys.
  - `validate(key, value, project)` checks a value against the registry.
  - `resolve(daemon, project)` applies project > daemon > default.
- `transport`:
  - `TandemPaths` (`~/.tandem/{run,state,logs,bin}`) and `acquire_instance_lock` (flock).
  - `splice` and `attach_stdio`.
- `cli::Cli` provides `run [--dev-ws]`, `attach --stdio [--socket]` and `doctor`.

## Stage-5 additions (review fixes)

Additive, per rule 2; goldens, samples and `proto.ts` regenerated.

- **Proto**: `Rpc::TaskStop{thread_id, item_id}` (`task.stop`, Control) stops background work
  that outlived its turn; the daemon maps the item to `ItemMeta.task_id` (new, optional) and
  sends `SessionCommand::StopTask`. `Rpc::CommandList{thread_id}` (`command.list`, Read) answers
  `RpcOk::Commands{commands: Vec<CommandInfo>}` from the session's `SessionStarted`.
  `ShellChange` gains `AccountUpsert`, `AccountRemoved`, `Usage` and `McpUpsert`, so M2/M3 push
  auth, meter and MCP state on the sidebar stream instead of polling.
- **Harness**: `AdapterEvent::SessionStarted` gains `models` and `commands` (serde default).
  `Harness` gains default methods `auth_status(&AccountInfo) -> AuthStatus{state, identity}` and
  `models(&AccountInfo)`; M2 adds sign-in on top. `SessionHandle::try_next_event` lets the actor
  batch ready events into one commit.
- **PTY**: `PtyService::list(thread_id)` (for `pty.list`) and `wait(id)` (exit status of a PTY
  that ends on its own), both with defaults.
- **tandemd**: `TandemPaths::ensure_dirs` now returns the process uid and refuses or tightens
  pre-existing directories; `tandemd doctor` runs read-only checks (`doctor` module).
  `Link::defer_credit`/`Link::consumed` let the daemon withhold mux credit past
  `conn::MAX_IN_FLIGHT` (64) unanswered calls. `Daemon::prune_receipts` runs hourly
  (24 h dedup window).
- **Roles**: `Role::Driver` is now Read, Presence, Comment, Prompt, Control, AnswerInput and
  GitRead (SPEC §10.3). PTY viewing for non-owners is a per-session grant `authorize` adds in M5.

### M2 contracts (merge with M1 and M3)

- **Account 0.** Each harness's account 0 has its own stable id (`accounts::default_account_id`,
  marked `is_default` in `account.list`). The all-zero id is accepted as an alias for account 0
  of the selected harness wherever an account id is taken (`selection.account`, `session_env`,
  `model.list`; `accounts::effective_account`). `model.list` with the zero id resolves against
  M3's `ModelList.harness` once it lands (until then the first registered harness). Clients
  should prefer the `is_default` row's id; the alias keeps M3's hardcoded zero id working.
- **Account env.** `SessionSpec.account.env` carries secret *references*
  (`TANDEM_SECRET_ENV_<NAME>`, `TANDEM_SECRET_FD_<NAME>`), never values. Drivers must resolve
  them with `accounts::env::resolve` (or `classify` for descriptors) and spawn with
  `accounts::env::apply`; copying the env verbatim runs the CLI on the ambient login.
- **ACP accounts.** Only account 0 until M1's quirk table provides per-agent config dirs; adding
  another ACP account is refused (`Unimplemented`).
- **MCP delivery.** One implementation: drivers call `mcp::deliver` (Claude `--mcp-config`
  file, Codex per-thread `mcp_servers` overrides); M1's `spawn::write_mcp_config` is dropped at
  merge.
- **Generated files.** M2 and M4 both add `tests/golden/extra/shell_8.json`; whichever merges
  second renumbers its sample and regenerates (`cargo run -p tandem-proto --bin gen-ts`,
  `TANDEM_BLESS=1 cargo test -p tandem-proto`) instead of hand-resolving generated files.

### Channel plan (frozen now, built in M3)

M0 sends every L3 message on channel 0 uncompressed, because the UI's TypeScript mux and the
CLI speak nothing else yet. The layout M3 builds, negotiated by a `zstd` cap in
`Hello`/`Welcome`:

| channel | opened by | priority | compressed | carries |
|---|---|---|---|---|
| 0 | implicit | Control (secret) | never | Hello/Welcome, Goaway, auth and sign-in replies |
| 1 | daemon, right after Welcome | Control | yes | every other RPC reply, approvals and request events |
| 2 | daemon, right after Welcome | Events | yes | thread events, deltas, snapshots, shell stream |
| PTY / forward | daemon, per `pty.open`/`pty.attach`/forward | Pty / Bulk | PTY yes, bulk no | `OpenParams.label` = the proto `ChannelId` |

**PTY channels (built in M4).** One channel per viewer, opened by the daemon at `Priority::Pty`
with the label `PtyInfo.channel_id.to_string()`. Messages are raw `tandem_proto::pty_wire`, never
L3: daemon → client `Output` / `Snapshot` / `Resize` / `Exit` (then the daemon closes it);
client → daemon `Output` = keystrokes. Credit is the flow control in both directions, so neither
side returns it on arrival: the client returns it after rendering (a client that stops rendering
gets skipped ahead with a `Snapshot`), and the daemon returns it once the PTY's input queue took
the bytes (a paste into a busy program backs up into the client's window, nothing is dropped).
Clients must route channels by their label/priority: a PTY channel goes to a raw-bytes handler,
not the L3 decoder (M3's `tandem-client` must do this before it carries PTYs). The daemon side
of `link.rs` uses M3's shape: `Inbound::{Opened{channel,label}, ChannelData{channel,payload},
ChannelClosed{channel}}` plus `Link::consumed_on`; the owner accepts or closes each opened
channel by kind (M3: uploads; client: daemon PTY views) and dispatches `ChannelData` by the
channel it belongs to.

Until then a cold open is bounded by `SnapshotWindow` (512 KiB) and only delays replies on a
local socket by its copy time.

## M4 additions (git, checkpoints, terminals)

Additive. Not frozen: the actor's `Effect`s (`CaptureCheckpoint{turn}`, `CancelTurn`).

- **Harness**: `SessionCommand::Rollback{turns}` (sent by `git.revert` only when
  `Caps::rollback`). Every driver must add an arm, since all three M1 drivers match the enum
  exhaustively: Codex `thread/rollback{numTurns}`, Claude rewinds to the matching user message; a
  driver without `caps.rollback` never receives it, so a no-op arm suffices there. Owner: M1, at merge. Until a driver sets `caps.rollback`,
  `git.revert` on it only reverts to the newest checkpoint (files only), as SPEC §8 requires.
  `turns` counts only runs whose turn reached the harness (`TurnStarted`); a run that ended
  before (open failed, stopped while held) still gets its checkpoint, marked `Tandem-Turn: no`.
- **PTY**: the ACP `terminal/*` surface is `pty::acp::AcpTerminals` over any `PtyService`.
  M1's ACP driver has its own handler and a `PipePty` stand-in; at merge the driver calls
  `AcpTerminals::handle` with the daemon's `PtyService` and the stand-in is deleted (owner: M1
  + M4 merge). `pty.open`/`input`/`resize`/`close` are mutations deduplicated by op_id in memory
  (24 h, 4096 entries; terminals do not outlive the daemon): a re-sent `pty.open` attaches the
  caller to the PTY the first one spawned.
- **Turn stop**: `turn.stop` on a run whose `SendTurn` the actor still holds (session opening,
  worktree setup script, start snapshot) ends it `interrupted` locally and kills the setup
  script; once dispatched and before `TurnStarted` it still answers Conflict.

### Deferred, with owners

- **SPEC §10 multiplayer RPCs** (pairing and SAS, device list/revoke, push tokens, per-member
  caps and quotas, `mcp.set_sharing`, per-session PTY viewing): M5 adds them with their
  semantics. Today the turn cap is one `RuntimeMode`; §10.3's per-axis caps (exec, network,
  writes outside the worktree) arrive with them.
- **Settings schema to clients** (§11.3): M3 adds a `settings.schema` RPC that serves
  `settings::SETTINGS` (with number and list kinds) and merges repo `tandem.json` as untrusted.
- **Harness process trees** (§1, §10.6): `principal_for_peer` trusts any process with the
  owner's uid, so an agent can reach `daemon.sock` as the owner until the M5 sandbox. M1 drivers
  must spawn harnesses in their own process group; M5 adds a spawn registry that
  `principal_for_peer` consults (via the peer pid).
- **Chunk cadence** (§4.2 vs §0): chunks are written once 32 KiB is pending (after the 1 s /
  250 ms floor) or after 30 s, not every 1 s / 250 ms. A crash therefore loses up to 30 s or
  32 KiB of streamed text beyond the shim's replay buffer. The SPEC cadence costs 23-27 KB
  written per KB streamed (`tests/stream_bytes.rs`); the 3 KB/KB budget only holds for long
  streams, while short tool-heavy runs are dominated by per-commit pages (`bench/README.md`).
  The SPEC owner needs to pick the durability window or restate the budget per long stream.
- **Ports opened by the agent** (§8): detection covers PTY process trees and processes whose
  environment carries `TANDEM_PTY_ID`/`TANDEM_THREAD_ID`. Harness processes do not get
  `TANDEM_THREAD_ID` yet (no env in `SessionSpec`), so a dev server started by the agent's own
  shell tool is missed, and the scan idles while no PTY is alive. Owner: M1 exports
  `TANDEM_THREAD_ID` when spawning a harness; M4 then keeps scanning while sessions are live.
- **Port forwards** (§14 M4): `forward.list` and `ShellChange::Forwards` exist; `forward.open`/
  `forward.close` stay `Unimplemented` until a client can listen locally. Owner: M3 (client
  listener), on a Bulk channel per forward.
- **Benchmarks for M4 hot paths** (§13): the start snapshot sits on every project turn's path
  (about 0.6-1.0 s on a 34k-file repository, measured by hand); PTY flood throughput and RSS
  per PTY are unmeasured. Owner: M4 follow-up, a project-thread `bench/replay` variant and PTY
  cases in a daemon bench.

## M1 additions (harness drivers)

Additive, per rule 2. Other tracks merging later should know about these:

- **Root `Cargo.toml`** (one named change to rule 1): `[workspace.dependencies]` gains the M1
  crates `jsonl-rpc`, `codex-proto`, `tandem-shim` and the external `libc = "0.2.191"`
  (already in `Cargo.lock` via tokio). No other external crate was added. The ACP driver
  declares its few wire types locally (`harness::acp::types`) instead of depending on
  `agent-client-protocol-schema`, because that crate turns on serde_json's `preserve_order`
  for the whole workspace and silently changes JSON map ordering in every crate (goldens,
  generators, the store). Nothing in the workspace enables `preserve_order` now; keep it that
  way, or make order-sensitive output sort keys explicitly.
- **`Harness`**: new default method `open_ephemeral(spec)` (defaults to `open`). Claude maps it
  to `--no-session-persistence`, Codex to `thread/start {ephemeral: true}`. Thread titles use
  it, so they leave nothing in the user's own harness history.
- **`jsonl-rpc`** (M1-owned, listed for reuse): `RequestHandler::parks(method)` (default
  `false`) moves requests that wait on a person to `RpcOptions::max_parked_requests` (4096)
  instead of the 32-request flood cap; `RpcOptions::first_request_id`; `RpcConn::stdout_offset`;
  `Line::Oversize` now carries a bounded `head`, and oversize server requests are answered
  `-32600`.
- **`tandemd serve`**: registers the real Claude, Codex and configured ACP drivers next to any
  replay fixtures (`ServeOptions.drivers`, `--no-drivers` / `TANDEM_NO_DRIVERS` to opt out),
  under `tandem-shim` when the binary sits next to `tandemd`, and pre-warms the default Codex
  account's app-server at startup. A Codex app-server that outlived a restart is re-attached on
  the pre-warm (the shim refuses a second start on a live socket).

### Handoffs from M1

- **actor/store: persist shim sessions and re-attach at startup** (SPEC §4.4 Startup). The
  drivers expose what to persist and how to resume: `ClaudeHarness::shim_session(thread)` →
  `ShimSession{socket, offset, session_id}` and `ClaudeHarness::reattach(spec, socket,
  session_id, Some(offset), ..)`; `AcpHarness::shim_session(thread)` → `AcpShimSession`
  (`socket`, `snapshot()` = session id, `initialize` result, offset) and
  `AcpHarness::reattach(spec, socket, persisted)`; `CodexHarness::reattach(account, socket)`
  (also automatic on pre-warm). What is missing is a store table for these records (a
  `0002_*` migration), writing them when a session starts and as offsets advance, and a
  startup pass that re-attaches each live shim and marks runs whose shim is gone
  `interrupted`. `ShimLaunch::start` now fails with `AddrInUse` on a live socket, so a caller
  that skips this pass gets an error instead of a second CLI on the same session.
- **M3 settings: ACP agent list.** `DriverOptions::acp_agents` is empty until settings provide
  the configured agents.
- **M4: daemon `PtyService` for ACP terminals.** `serve` gives ACP sessions `PipePty` until the
  daemon's PTY service exists.

## M3 part 1: daemon support for the desktop UI

Additive changes to frozen interfaces (each with `#[serde(default)]` where it is a field):

- **`tandem-proto`**: `Rpc::ModelList.harness: Option<HarnessRef>` (which harness to ask when
  the account is a shared account 0); `ThreadSnapshot.usage: Option<TokenUsage>`;
  `CommandInfo.skill: bool`; RPCs `settings.schema` (`Rpc::SettingsSchema` ->
  `RpcOk::SettingsSchema{settings: Vec<SettingInfo>}`) and `diagnostics` (`Rpc::Diagnostics` ->
  `RpcOk::Diagnostics{report: DiagnosticsReport}`), both `SettingsRead`; new types
  `SettingInfo`, `SettingKind`, `DiagnosticsReport`, `DiagnosticCheck`, `UploadRequest`.
- **Upload channel contract**: a client-opened channel whose OPEN label is a JSON
  `UploadRequest`, then exactly `size` DATA bytes; the daemon answers one `ServerMsg` (`Ok{id: 0,
  Blob}` or `Err`) on it and closes (`crates/tandemd/src/upload.rs`). Bytes are hashed while
  they arrive and checked before the blob commit; buffered bytes are capped per connection
  (128 MiB) and per daemon (512 MiB).
- **`tandemd` config**: `ActorConfig.attachments_dir` (materialized attachment files),
  `ActorState.last_usage`; `actor::{MAX_ATTACHMENTS, is_sha256_hex, attachment_file_name}`;
  `Daemon::set_home`. `tandemd serve` now exits 0 (not 1) when another daemon holds the
  instance lock, so the macOS LaunchAgent's `KeepAlive{SuccessfulExit=false}` does not loop.
- **Goldens**: the new samples are appended at the end of `rpcs()`/`oks()` so no existing
  golden id moved. m2 and m4 also add samples: **the merge owner must re-bless the goldens
  (`TANDEM_BLESS=1 cargo test -p tandem-proto`) after merging m2/m3/m4.**
- **Merge note for m2-accounts-mcp**: m2's `Rpc::ModelList { account_id } =>` match needs `..`
  (or the `harness` field is dropped there; m2 resolves the harness from the account). The UI no
  longer hardcodes account 0: it takes each harness's default from `account.list`
  (`is_default`) and falls back to the all-zero id only when the daemon has no `account.list`.

## M3 part 2: desktop shell and `tandem-client`

No frozen interface changed in part 2 (the part 1 additions are listed above).
`tandem-client` APIs below are new and owned by this track: `AskpassServer::start` yields
`AskpassEvent` (prompt or withdrawal), `register` takes a `HostIdentity` (alias plus resolved
user, hostname, port), and the webview's prompt channel carries `PromptEvent`.

- **`crates/tandem-client`** (new, owner: desktop): `ssh` (`ssh -G`, `Master` ControlMaster
  supervisor, forwards), `askpass` (server + `tandem-askpass` helper bin), `bootstrap` (probe
  script, signed upload, `attach_command`), `sign` (minisign verify/sign, pinned key; `tandem-sign`
  bin), `link` (client L2 driver, one batch per 16 ms frame, `pack_batch`), `client` (typed
  `Client`, reconnecting `Session` with resume cursors and op_id re-send), `env`
  (`SshEnvironment` end to end). Its own deps (`minisign`, `minisign-verify`, `subtle`) are
  declared in its manifest, not the root.
- **`apps/desktop/src-tauri`** is a separate cargo workspace (WebKitGTK stays out of the main
  one) building into the shared `target/`.
- **apps/ui**: `protocol/tauri.ts` + `protocol/batch.ts` (desktop transport), worker messages
  `packed` and `link_status`, `DecodeBridge.ingestPacked/status/rtt`, `features/ssh` (askpass
  dialogs, Add machine, This Mac), `@tauri-apps/api` dependency.

### M3 narrowed scope (deferred, with owners)

- **Channel plan and zstd** (above, SPEC §3/§12): not built. Every L3 message still goes on
  channel 0 uncompressed over every transport, ssh included; `Welcome.caps` is empty. Building
  it needs channels 1/2 in `tandemd::link`, `tandem-client::link` and the TS mux plus an
  ordering rule between replies (ch 1) and events (ch 2), so it touches all three tracks' merge
  surface; owner: transport, right after the m2/m3/m4 merge. Until then the cold-open
  "≤ 100 KB compressed" check cannot hold over ssh.
- **`bench/ui`** (SPEC §13): written by the fix-perf track (`bench/ui/README.md`,
  `apps/ui/e2e-bench/ui.spec.ts`); several budgets are measured and missed (see "Left open"
  under Integration).
- **Port forwards**: `ssh -O forward -L 127.0.0.1:<port>` on the master (loopback TCP, ssh
  environments only) instead of daemon `forward.open` on Bulk mux channels; owner: M4
  (forwards) with desktop. Wired end to end by the desktop fixes below (port chip, OAuth
  redirect); the mux variant is still open.
- **Release-bucket daemon download** (SPEC §9): not built; the app uploads its bundled binary.
- **Logs and cache** (SPEC §11.4, §12): daemon logs are an in-memory ring, not rotating ndjson
  under `~/.tandem/logs`; the UI caches the thread list and recently opened transcripts
  (`state/transcript-cache.ts`, IndexedDB; removed with the machine, on revocation, and with the thread),
  so they render before the daemon answers and while it is unreachable. Palette message search is a
  debounced `LIKE` scan; an FTS5 migration is planned. Owner: desktop.
- **R6 P0 gaps**: context chips (`@thread`, files) are not built (attachments only); the
  account picker is not exercised end to end because account rows arrive with m2 (its e2e step
  belongs with m2's `account.list`).

## Integration (perf-store + m1 + m4 + m3 + m2)

Merged in that order on `integration`, then the four review-fix tracks (`docs/reviews/
integration-review.md`) in the order fix-sessions, fix-rollback-handoff, fix-perf, fix-desktop.
Migrations: `0001_init`, `0002_store_indexes`, `0003_write_amp` (perf-store; m2's accounts
tables are in `0001`), `0004_session_durability` (fix-sessions), `0005_perf_integration`
(fix-perf, written as `0004` and renumbered at the merge), `0006_session_handoff` (the merge,
below). The next migration is `0007`.

### Handoffs closed at integration

- **One `PtyManager` in `serve`** (M1/M4/M2). m2's `open_daemon_with` built the daemon with
  `NoPty`, which silently disabled M4's terminals in the real binary. `serve` now creates one
  `PtyManager` and shares it with the daemon (`open_daemon_on`,
  `Daemon::with_terminals_and_accounts`) and the drivers.
- **ACP terminals** (M1 + M4). The ACP session drives `terminal/*` through
  `pty::acp::AcpTerminals` on that manager, confined to the thread root and tagged with the
  thread id. `PipePty` and M1's `Terminals` are deleted; `acp/terminal.rs` keeps only
  `CreateSpec`.
- **Secret references** (M2 → M1). `accounts::env::resolve_refs[_os]` turns
  `TANDEM_SECRET_ENV_*`/`TANDEM_SECRET_FD_*` into values in the child env only, right before
  spawn: Claude, the Codex app-server, and the ACP agent (not ACP terminals). FD references take
  the value fallback, because jsonl-rpc and tandem-shim cannot pass descriptors. (Superseded
  for Claude's headless token by the session-durability work below: it now travels on a
  descriptor.)
- **MCP delivery** (M2 → M1). `mcp::deliver` is the only writer: Claude's
  `write_mcp_config`/`managed_mcp_paths` are gone, and the Codex thread config extends
  `deliver::codex_thread_config` plus the account's native servers.
- **`TANDEM_THREAD_ID`** (M4 → M1). Claude's plan env and Codex's
  `shell_environment_policy.set` export it (they were `TANDEM_THREAD`).
  `PtyService::watch_ports()` returns a guard that the actor holds while a session is open, so
  the port scan keeps running for agent-started servers when no PTY is alive.
- **Codex rollback** (M4 → M1). `codex_caps().rollback = true`. Superseded by the turn-id
  design under "Integration fixes" below (the first version counted tandem runs).
- **Codex skills** (M3 → M1). The composer sends `$name`. `input_for` now attaches a skill input
  for `$name` as well as for a leading `/name`. The Codex commands it reports carry
  `skill: true`.
- **Orphaned shims after a restart** (M1, partly closed). Before each Claude or ACP shim launch,
  `harness::orphan::free_shim_socket` handles a live shim on the thread's socket:
  - one this daemon did not launch is shut down, and the new CLI resumes from the harness's own
    history (`spec.resume`);
  - one this daemon launched (a session that is closing) gets up to 15 s to go away, instead of
    the launch failing with `AddrInUse`.
- **PTY channels over the desktop transport** (M4 × M3). In `tandem-client::link`, a channel the
  daemon opens at priority `Pty` or lower carries raw bytes and never joins a frame batch:
  - the link reports it as `LinkEvent::ChannelOpened/ChannelData/ChannelClosed`;
  - credit goes back only through `LinkHandle::channel_ack`;
  - `channel_send` and `channel_close` carry input and detach.

  The shell forwards these events on `env_connect`'s `on_chan` as
  `u8 kind | u32 LE label len | label | data`, and adds the commands `env_chan_send`,
  `env_chan_ack` and `env_chan_close`. In the UI, `DecodeBridge.bindChannel`/`channelEvent`
  serve both the dev link and the desktop link, and `connectDesktop` implements
  `Link.channel`.
- **Account picker e2e** (M3 ↔ M2). `apps/ui/e2e/accounts.spec.ts` adds a Claude account
  through `account.add`. The test picks that account in the thread's picker and checks
  `selection.account_id`.
- **M3 `ModelList` placeholder**. `model.list` goes through M2's account resolver.
  `harness: None` with the zero id resolves to the default account.

### Session durability (fix-sessions track)

Migration **`0004_session_durability.sql`** (kept its number at the merge):
`native_sessions(thread_id, harness, agent, account_id, native_session_id, updated_ms)` and
`shim_sessions(thread_id, harness, agent, account_id, socket, shim_pid, child_pid,
native_session_id, stdout_offset, replay, driver, updated_ms)`, with the projection ops
`SetNativeSession`, `UpsertShim`, `ShimProgress` and `RemoveShim`, and the readers
`Store::native_sessions/shims/shim`.

- **Account resolvers (A1/B1).** `harness::AccountResolver` is now
  `Fn(&AccountInfo) -> BoxFuture<Result<AccountEnv>>`, shared by Claude and Codex and filled late
  through `accounts::AccountsSlot`, because drivers are built before the daemon. It calls
  `AccountService::env_for`, which materializes the shadow home. `auth_status`, `models`, the
  pre-warm and `open` all go through it. Codex servers are keyed by `ServerKey{account, home,
  env}`, and the shim socket is `codex-<acct>-<digest>.sock`. `serve` pre-warms every Codex
  account, then `CodexHarness::retire_stale_shims` retires codex sockets that no account's
  resolved login matches. It keeps every socket of an account whose login did not resolve, and
  it runs under the servers lock, so a server started by a concurrent RPC is never retired.
  The version cache is invalidated when the binary's mtime changes.
- **Orphaned Codex turns (A6).** When `server_for` re-attaches an app-server that outlived the
  daemon, it calls `thread/loaded/list`, then `thread/turns/list`, and sends `turn/interrupt`
  for every `inProgress` turn before any session can use the server. This was checked against
  codex 0.173 with a hanging mock model provider. No session follows those turns, and the actor
  settles their runs as interrupted.
- **Native session ids (B2).** The actor keeps one id per (harness, account). An id is
  persisted only once a turn has started. It is forgotten only on the new
  `AdapterEvent::ResumeNotFound { native_session_id }`. Claude reports it for
  `startup_failure_reason: resume_target_not_found`, or for "No conversation found with session
  ID" in `result.errors` or stderr. Codex reports it for a `thread/resume` error with "no rollout
  found" or "thread not found". A resume that exits before the session starts for any other
  reason keeps the id. After `MAX_FAILED_RESUMES` (3) such exits in a row, counted in memory,
  the id is given up. It is restored in `Actor::load`, so a thread resumes its
  conversation after an idle unload or a restart; Claude does this with `--resume`.
  `session_started` is reset when the open is issued, not when the open effect completes,
  because Claude reports its start first.
- **Headless tokens on descriptors (A5).** `jsonl_rpc::ChildSpec.fd_files` and
  `attach_fd_files` fill a pipe before spawn and dup it into the child. The pipe is inherited
  through `tandem-shim` and `systemd-run`. Claude gets `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR`
  for a headless token, and `CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR` for an API key
  (`accounts::env::fd_variable`; Claude 2.1.332 reads both through the same descriptor reader).
  The secret is in no session environment.
- **`systemd_scope` (B12).** `DriverOptions.systemd_scope: Option<bool>`. `None` detects a
  running systemd user manager. `DriverOptions` also gains `claude_bin`/`codex_bin`, which
  default to the accounts config.
- **Shim re-attach (A6, A7, SPEC §4.4).**
  - New `Harness` methods: `shim_info(thread)` and `reattach(spec, ShimResume)`. Claude and ACP
    implement them.
  - The actor tracks each shim session in `shim_sessions`. The stdout offset advances only at
    quiet commits, meaning no live item and an empty driver queue. Between quiet commits,
    `actor::shim::Ledger` records what was committed past the offset.
  - At startup, `Daemon::reattach_shims` retires sockets that nothing records and wakes the
    recorded threads. Each one re-attaches from its offset through a `ReplayFilter`, which drops
    committed output and skips text already in `item_chunks`. A shim that cannot be
    re-attached is retired, and the run is settled. That includes a re-attach that fails after
    the shim answered, for example when `session_env` fails or the attach handshake changed.
  - Counted ledger changes (turn completions and notices while an item streams) are persisted
    even when nothing else in the ledger changed.
  - `SessionHandle.replay_gap` is set by the Claude and ACP re-attach when the shim's buffer
    overflowed and the replay starts past the persisted offset. The actor then keeps only the
    key-based replay filters and does not cut the new text by the persisted length. One case
    remains approximate: committed output that lies past the shim's new start may be shown
    twice. The driver already reports the lost bytes as a notice.
  - The drivers prune their `shims` maps when a session ends. On daemon exit
    (`DAEMON_EXITING`), shim-held CLIs are left running.
  - Shim bookkeeping that no event carries is committed on the next loop turn. Without that, a
    stale row made the next load re-attach to an exited CLI.
- **Hidden `serve` flags for tests:** `--shim`, `--unload-after-secs`, `--no-systemd-scope`.
- **Tests.**
  - `tests/serve_drivers.rs` runs the real binary with the drivers on fake CLIs
    (`tests/fixtures/serve/`, python3). It covers: resume after an idle unload; a headless-token
    account after `model.list`; a SIGKILL mid-turn and a SIGTERM restart, both re-attaching
    with no relaunch; a PTY alongside the MCP gateway; and a Codex session on the login whose
    models were listed, which then resumes its thread. It also covers: a crash at startup that
    keeps the conversation while "No conversation found" forgets it; an API-key account whose
    key arrives on a descriptor; pre-warming an account that was never listed; and a Codex
    turn running across a SIGKILL that the next daemon interrupts. The ignored
    `real_codex_orphaned_turn_is_interrupted_after_a_restart` runs that against a real
    `codex app-server` (`TANDEM_REAL_CODEX=<binary>`) with a model provider that never answers.
    It passes with codex 0.173 and times out with the interrupt disabled.
  - `tests/reattach.rs` covers a re-attach that fails after the shim answered: the shim is
    retired and its row is removed.
  - `tests/sessions.rs` covers the replay harness honouring and asserting `spec.account` and
    `spec.resume`.
  - `orphan.rs` no longer passes vacuously. It and the e2e tests always run
    `cargo build -p tandem-shim`, which is a no-op when the binary is current, so a stale shim
    is never what they test.

### Integration fixes (`fix-rollback-handoff`)

Fixes for review findings A2, A3, A4, B3, B4, B6 and B12 (`docs/reviews/integration-review.md`).
No migration of its own; the pending fork point and handoff it kept in memory are stored by
`0006` since the merge (see "Merge of the four fix tracks").

- **Rollback by turn id** (A2, A3). Each checkpoint commit carries a `TurnLog` as trailers
  (`Tandem-Harness`, `Tandem-Account`, `Tandem-Session`, one `Tandem-Native-Turn` per turn,
  `Tandem-Untracked-Turns`, `Tandem-Mixed`), recorded from `TurnStarted { native_turn_id }`.
  `actor::revert_plan` builds a `RollbackPlan { session, turns, drop_turns, keep: KeptTurn }`
  from the logs and refuses (Unsupported, files untouched) when a dropped turn ran on another
  harness, account or (for in-session harnesses) session, when a log is mixed, or when the
  harness cannot roll back. The task then calls the new `Harness::check_rollback(account, plan)`
  before taking the lane; a refusal is a Conflict and no file changes.
  `SessionCommand::Rollback` gained `before_turn_id`.
- **Codex** (A2). A failed `turn/start` no longer emits `TurnStarted`; ids come from
  `turn/started`/`turn/completed`, so re-queued steers count as the turns they become.
  `check_rollback` reads `thread/read` (refuses `legacy` history) and pages
  `thread/turns/list {sortDirection: desc, itemsView: notLoaded}` and requires the newest turns
  to be exactly `drop_turns` with `keep` before them. The driver reverts with
  `thread/revert {beforeTurnId}`, resuming an unloaded thread first. Recorded against codex 0.173:
  `fixtures/codex/rollback{,.events,-check}.ndjson`.
- **Claude** (A3). `Caps::rollback_by_fork`: Claude has no live rewind, but
  `--resume S --resume-session-at <assistant uuid> --fork-session --session-id NEW` continues S
  cut after that message (verified live on claude 2.1 haiku). The driver sends
  `AdapterEvent::TurnIdentified { native_turn_id }` (the turn's last main-loop assistant `uuid`)
  before `TurnCompleted`. On revert the actor closes the session and the next one opens with
  `SessionSpec::fork_at`; with nothing kept it starts fresh. Every fresh Claude session (no
  resume) now takes a newly minted `--session-id`, never the thread-derived one: shadow homes
  share `projects/`, so a second fresh session on a thread (revert to the start, account or
  harness switch, B4 handoff, daemon restart) was refused with `Session ID … is already in use`
  (claude 2.1.332). The actor learns the id from `SessionStarted` as before.
  `ClaudeHarness::check_rollback`
  finds the kept uuid as a main-loop assistant entry in
  `<config dir>/projects/*/<session>.jsonl`.
- **Caps follow the selection** (A3). After `SelectHarness`/`SelectAccount` the task refreshes
  `state.caps` (`task::selected_caps`); a switch drops `native_session_id` when the harness
  changes or native cross-account resume is unverified, so one harness's id never reaches
  another. `Accounts::thread_env` (named `env_for` on the branch; renamed at the merge because
  fix-sessions' resolver took that name) gives an account's env without a lease.
- **PTY env** (A4). `pty::manager::terminal_env`: every PTY is `env_clear`ed and gets the
  harness allowlist plus display/editor variables; caller variables named `TANDEM_SECRET_*` are
  dropped, and the ACP driver no longer passes them to terminals.
- **Portable handoff** (B4). `ThreadState::handoff_from` is set by a switch;
  `ActiveRun::handoff` holds the transition for the first turn of the fresh session, and the
  task composes `harness::handoff::prepare` (before the run's ordinal) into the turn text. A
  turn failing with `handoff::resume_failed` in a resumed session (or a session open failing
  that way) is retried once in a fresh session with a handoff. `ContinueOnAccount` sends
  `accounts::handoff::CONTINUE` through the same path; M2's renderer is removed.
- **Titles** (B3). `Effect::GenerateTitle` as the first turn reaches the harness (not when its run ends) while
  the title is `DEFAULT_TITLE`; `ActorConfig::titles_cwd` (`serve` sets `state/titles` when
  drivers are on; `None` disables); the result returns as `Input::TitleGenerated` and is
  applied only if the title is still the default.
- **MCP tools** (B6, B12). `TandemBackend::thread_read(own, any_thread, args)` runs
  `handoff::thread_read::call` (thread_id defaults to the session's thread);
  `TandemBackend::git_read` serves the new `git_diff`, `git_checkpoints` and `worktree_info`
  tools.
- **Claude "always allow"** (B12). Default home: `userSettings` stays (Claude writes it).
  Shadow home: tandem writes the rules to the target of the `settings.json` link
  (`claude::session::apply_user_rules`), and the CLI applies them for the session. Writers are
  serialised in-process, use unique temporary names, run on the blocking pool, and rename onto
  the end of the symlink chain (a dotfile-managed link stays a link). Another process editing
  the file at the same instant can still race (Claude takes no lock either).
- **MCP copy to another environment** (B12). Proto: `mcp.transfer_key`, `mcp.export
  {public_key, names}`, `mcp.import_bundle {bundle, overwrite}`; results `McpTransferKey { public_key }` and
  `McpBundle { bundle, servers, skipped }`. `mcp::transfer` seals with Noise N to the
  target's single-use key (10 minutes). The import validates every server first and writes
  nothing on a failure; a server name or secret already present with other content fails it
  with `conflict` (naming them) unless `overwrite` (default false); the key stays pending
  after a refusal. Each server is added before its secrets are written. A definition writes
  only its own `mcp/global/<name>/` keys and OAuth token, plus shared keys its transport
  actually references (`${secret:KEY}`).
- **Minor**. `acp_caps().steer = true` (the driver's cancel + re-prompt).
  `Harness::commands(account, cwd)` answers `command.list` before a session (Codex
  `skills/list` on the account's app-server, Claude's cached catalog). The lookup runs off the
  thread actor (`ActorMsg::HarnessCommands`); `command.list` calls wait for it while the rest
  of the thread is served, and its result (even empty) is kept for that harness and account
  until a session reports its own commands.

### Perf pass (fix-perf), merged after the integration review

Numbers and procedures: `docs/perf/integration-perf.md`.

- **Migration `0005_perf_integration.sql`** (renumbered from `0004` at merge; fix-sessions kept `0004`):
  `threads_list` is `(project_id, (archived_ms IS NOT NULL), updated_ms DESC)` and
  `threads_recent` is `((archived_ms IS NOT NULL), updated_ms DESC)`; nothing may follow
  `updated_ms` in either, because the lists break ties by ascending rowid. `blobs` gains
  `in_file`: blobs of `FILE_BLOB_MIN` (1 MiB) or more are zstd files in `<db>.blobs/`
  (`tandem_store::{blob_dir, blob_file}`), written and fsynced before their row commits;
  stale temp files are removed at open.
- **Port detection.** `ports::Listener` gains `uid`; `ScanCost` gains `orphan_sweep`.
  `PtyService::watch_ports(thread, pid)` takes the session's process so its tree is scanned;
  `SessionHandle::pid()` carries it (`with_pid` in the Claude, Codex and ACP `mod.rs`, and
  `AppServer::pid`). Linux reads listeners from `NETLINK_SOCK_DIAG` (`pty/sockdiag.rs`, the
  one `unsafe` module in tandemd besides `ports_macos.rs`); tandemd now depends on `libc`.
- **Bench plumbing in driver files.** `claude::fixture::drive_timed` and `DriveTiming`
  (`started`, `settled`) and a `timing` field on the three drivers' `ReplayOutcome`: small,
  additive, but they touch `harness/{claude,codex,acp}/fixture.rs`, so merge this track after
  the driver tracks or expect trivial conflicts there. `serve --bench-harness` registers the
  ACP agent `bench` (`harness/bench.rs`) for bench/ui.

### Desktop fixes (B5, B7-B11)

New interface, all additive (no migration):

- **Proto.** `Rpc::SettingsTrustRepo { project_id, sha256: Option<String> }`
  (`settings.trust_repo`, category `SettingsWrite`; `sha256: None` withdraws trust).
  `SettingsDoc` gains `sources: BTreeMap<key, SettingSource>` (`default`/`daemon`/`repo`/
  `project`; omitted when empty) and `repo: Option<RepoSettings>` (`path`, `sha256`, `values`,
  `trusted`, `errors`). Resolution is project > repo (only while trusted) > daemon > default.
- **Repo `tandem.json`** (SPEC §5). Read from the project root; only project-scoped keys apply,
  others are listed in `errors`. Trust is the file's sha256, kept in the hidden project key
  `_repo.trusted_sha256`, so any edit to the file needs trusting again. Worktree threads and a
  new thread's default selection (`defaults.*` when `thread.create` sends no selection) use the
  same trusted layer (`ActorContext::effective_settings`). Keys starting with `_` are hidden
  from `settings.get`. The file is read before it is trusted, so it is read safely: no symlink
  (`O_NOFOLLOW`), regular files only (`O_NONBLOCK`, so a FIFO cannot block), at most 64 KiB
  (`settings::REPO_FILE_MAX_BYTES`). Anything else comes back with `sha256: ""`, no values,
  `trusted: false` and the reason in `errors`; the UI offers no Trust button for it.
- **`runs.auto_resume`** (SPEC §4.4, default off). After start-up settles orphaned runs as
  interrupted, `Daemon::auto_resume_interrupted` sends `handoff::CONTINUE` to each thread the
  daemon interrupted (not the user). At most 3 in a row per thread (hidden daemon key
  `_runs.auto_resume.<thread>`); a run that ends any other way resets the count.
- **`power.keep_awake`** (SPEC §11.2, default on). `ShellHub::busy()` counts running/waiting
  threads; `tandemd::power::KeepAwake` holds `systemd-inhibit --what=sleep:idle` on Linux while
  it is non-zero and gives up (no respawn loop) if the inhibitor refuses. On macOS the daemon
  holds `/usr/bin/caffeinate -i -w <daemon pid>` the same way, so turns keep the Mac awake with
  the app closed, started from the phone, or on a remote Mac over ssh. While the app is open it
  also holds its own IOPM assertion (`power_keep_awake`) for the local daemon; it reads the
  setting when that daemon goes from idle to busy and follows `Environment.daemonSettings`
  (updated by every daemon-scope `settings.*` reply), so turning the setting off in Settings
  releases it at once.
- **Tauri commands.** `forward_open(alias, remote_port, local: "same"|"prefer") -> u16`,
  `forward_close(alias, remote_port)`, `open_external(url)` (http/https only),
  `power_keep_awake(on) -> bool`, `set_badge(count)`. Plugins: notification, opener (Rust
  only). Forwards of an alias close when its last connection does. `forward_open(.., "same")`
  never answers with a fallback port: a held `prefer` forward on another port is moved to the
  same number when that port is free here, else the call fails "in use" and the dev forward
  stays. In the UI, `PortAccess.reach` always asks the shell (its registry is idempotent and
  re-opens a forward whose listener died) and `PortAccess.reset()` runs whenever the
  environment's link closes or it disconnects.

Mac-verify steps are in DESKTOP-RELEASE.md §7 (items 6-10): notifications and dock badge,
`pmset -g assertions`, the port chip and MCP OAuth over ssh, and the updater against a real
feed. Not testable here because the IOPM FFI, notification centre, dock and signed updater
need macOS; the IOPM code was type-checked for `aarch64-apple-darwin` in a scratch crate.

### Merge of the four fix tracks

- **Claude session ids.** A fresh session (no stored id) takes a newly minted `--session-id`
  (fix-rollback-handoff); a stored id resumes with `--resume` (fix-sessions); a revert forks
  with `--resume S --resume-session-at <uuid> --fork-session --session-id NEW`, and NEW is
  stored by fix-sessions' rule (an id is stored once a turn ran in it), which also drops the
  fork point.
- **Migration `0006_session_handoff`.** `native_sessions.fork_at` and `thread_handoffs
  (thread_id, handoff_from, updated_ms)`; `ProjectionOp::SetNativeSession` gains `fork_at`,
  new `ProjectionOp::SetHandoff`, `Store::handoff`. A fork revert stores (kept session, fork
  point) at once and a revert that keeps no turn forgets the stored session, so an unload or a
  restart before the next turn still forks (or starts fresh), never resumes the reverted
  turns. A switch stores its pending handoff and the run that takes it clears it.
- **Switching back.** A switch to another harness (or account, while
  `native_cross_account_resume` is false everywhere) starts fresh with a handoff (B4), even
  when the target selection has a stored session, because that session lacks the turns that
  ran elsewhere. A switch back to where the turns last ran, before any turn elsewhere, resumes
  that selection's stored session and drops the handoff.
- **Turnless sessions.** A session that ends before any turn ran in it falls back to what is
  stored (previous conversation, pending fork point, or a fresh start) instead of resuming its
  unstored id, which the harness has no transcript for.
- **Lost conversations.** `ResumeNotFound` (or `MAX_FAILED_RESUMES` exits) leaves a handoff for
  the next session; `retry_by_handoff` forgets the unresumable id durably.
- **Claude turn ids.** For `rollback_by_fork` harnesses the actor ignores `TurnStarted`'s id
  (Claude's prompt uuid) and records `TurnIdentified`'s (the assistant uuid). Before, every
  real Claude revert failed its own check.
- **Names.** `Accounts::env_for(&AccountInfo)` is fix-sessions' resolver;
  fix-rollback-handoff's `env_for(Option<AccountId>, &HarnessRef)` is `Accounts::thread_env`.
- **Tests.** `tests/serve_drivers.rs::claude_fork_rollback_and_its_resume_survive_restarts`
  (real `tandemd serve`, fake claude with a transcript and `--fork-session`): revert, restart,
  fork launch; restart, resume of the fork's id.

### Left open, with reasons

After the four fix tracks; each item says which track or review entry it came from.

Sessions and harnesses:

- **MCP gateway across a restart** (fix-sessions). The gateway's port and session tokens are
  not persisted, so a re-attached CLI keeps an `--mcp-config` that no longer works and its
  tandem tools fail until the session reopens. Fix: persist the tokens and rebind the port.
- **Codex in-flight turns are interrupted, not adopted, after a restart** (fix-sessions). The
  app-server is re-attached with stale output skipped (it carries old JSON-RPC ids) and the
  turn is interrupted; adopting it needs re-subscribing the thread and mapping its in-flight
  items, which has no design yet.
- **ACP re-attach** (fix-sessions). The persisted offset is the connection reader's position
  and can run ahead of what was decided; re-attaching cancels a running turn (driver
  behaviour).
- **A resume the harness reports gone fails that turn** (merge). `ResumeNotFound` forgets the
  id and the *next* turn gets a handoff, but the turn in flight is not retried in a fresh
  session: `retry_by_handoff` only fires for a resumed session's failed turn or a failed
  open, and by then the id is already gone. Retrying from `ResumeNotFound` needs the old
  session's later events to be dropped safely.
- **Auto-resume and re-attach** (merge, fix-desktop with fix-sessions). `auto_resume` checks a
  thread's status right after startup; a shim re-attach that fails after that check settles
  the run as interrupted and it is not auto-resumed.
- **ACP rollback** (M4). ACP has no rollback method: `acp_caps().rollback = false`, and
  `git.revert` with turns to drop is refused before any file changes (SPEC §8).
- **ACP agent list from settings** (M1 → M3). `DriverOptions::acp_agents` stays empty; no
  settings key describes agents (command, args, env), and adding one is a schema feature.
- **Status checks get secrets by value** (fix-sessions). `claude auth status` and `codex login
  status` use the value fallback because their spawner passes no descriptors (short-lived, run
  no tools).
- **Nightly drift job** (review B12, not taken by any track). Not scheduled.

MCP and accounts:

- **Worktree write tools** (fix-rollback-handoff). Only read tools ship: `git.worktree_create`
  works only before a thread's first turn and `git.revert` only between turns, so an agent
  calling them inside its own turn would always be refused.
- **Copy-to-environment UI** (fix-rollback-handoff). `mcp.transfer_key`/`mcp.export`/
  `mcp.import_bundle` are built and tested daemon to daemon; no desktop button calls them.
  Project-scoped servers do not travel (project ids are per daemon) and are reported skipped.
- **Per-account MCP flags** (M2). No per-account MCP setting; Claude's strict MCP stays global.
- **Review minors not taken by any track**: OAuth client order differs from SPEC; diff
  comments are in memory only; ACP builds `session/new.mcpServers` itself, outside `deliver`
  (documented in MCP.md).

Transport and desktop:

- **`forward.open`/`forward.close`** (M3/M4). Still `Unimplemented`: the desktop forwards with
  `ssh -O forward` (wired to the port chip and OAuth redirect by fix-desktop); a daemon-side
  forward needs a client listener on a Bulk channel, which waits for the channel plan.
- **Channel plan and zstd, release-bucket daemon download, logs/cache (and FTS5), context
  chips** (M3 narrowed scope above). Transport and desktop work, not merge glue.
- **Notification click opens the thread** (fix-desktop): `tauri-plugin-notification` reports no
  click on macOS desktop, so a click only focuses the app.
- **Same-port OAuth forward end to end** (fix-desktop): on one machine the remote port is
  already taken locally, so the final browser redirect is not exercised (the registry cases
  run against the loopback sshd in `ssh_e2e`, plus UI unit tests).
- **Updater feed** (fix-desktop): `tauri.conf.json` points at a placeholder endpoint; the real
  URL and pubkey are a release step (DESKTOP-RELEASE.md §3).
- **The desktop shell's `on_chan` copies each PTY payload once** (fix-perf). Not built: the
  copy-free alternatives cost more than a memcpy of at most one 16 KiB frame
  (`docs/perf/integration-perf.md` §9).

Performance (numbers in `docs/perf/integration-perf.md`):

- **UI budgets missed** (fix-perf, bench/ui): Chromium cached thread switch p95, token → pixels,
  frame → paint, keystroke → paint p95; the fully paged-in 10k heap is not reached in the
  spec's window. They need UI render-path profiling.
- **SQLite write budget**: 3 KB per KB streamed is missed for short turns by construction; a
  restated SPEC §0 row is proposed (integration-perf.md §7), not yet adopted.

Untested here (need a Mac or other hardware):

- launchd and `systemd_scope` on macOS (always off) (fix-sessions); macOS port detection is
  compile-checked only (`crates/tandemd/tests/macos_ports_check.sh`; a full `cargo check
  --target aarch64-apple-darwin` needs a macOS C toolchain) (fix-perf); notifications, dock
  badge, IOPM assertion and the signed updater (DESKTOP-RELEASE.md §7 items 6-10)
  (fix-desktop); phone budgets (`bench/device`, M5).
- Review "Tests" leftovers: the pty tests skip without python3 (serve_drivers fails instead);
  the Codex fixtures the review found hand-edited are unchanged, only `fixtures/codex/rollback*`
  were recorded since.
