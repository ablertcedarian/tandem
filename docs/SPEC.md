# tandem — architecture spec (v0.4, 2026-12-05)

tandem is a control plane for coding agents: one fast UI (Mac desktop, phone, web guest) over a
daemon that drives the agents you are already signed in to. It borrows T3 Code's hard-won
decisions (MIT, reference clone at `~/ref/t3code`) and changes the parts that block our goals.
Research: `docs/research/01..06-*.md` (cited R1..R6). v0.1 review: `docs/research/spec-review-v0.1.md`
(54 findings; v0.2 addresses all of them — see the changelog at the end).

## 0. Goals and non-goals

Goals, all in scope (§14 is build order, not a cut):

1. **Performance first**, with budgets per segment (network RTT excluded, measured in §13):

   | Segment | Desktop | Phone |
   |---|---|---|
   | daemon: adapter event in → frame out (excl. one 16 ms coalesce tick) | p99 ≤ 5 ms | same |
   | client: frame received → painted | p95 ≤ 1 frame + 4 ms | p95 ≤ 2 frames |
   | end to end, harness token → pixels | ≤ RTT + 40 ms | ≤ RTT + 60 ms |
   | composer keystroke → paint | ≤ 16 ms | ≤ 33 ms |
   | thread switch (cached / uncached) | 100 / 300 ms | 200 / 600 ms |
   | cold attach over SSH with live ControlMaster | ≤ 1.5 s + 3 RTT | — |
   | `tandemd` RSS, idle, 20 loaded threads (process only, mmap/cache capped) | ≤ 60 MB | — |
   | UI heap, 10k-item thread | ≤ 150 MB | ≤ 100 MB |
   | SQLite bytes written per turn (WAL + checkpoint, checkpoint counted once) | ≤ 3 KB × KB streamed text + 12 KiB × durable events | — |
   | approval latency while a 50 MB upload runs | ≤ RTT + 50 ms | same |

2. **Many harnesses and models**: Claude Code, Codex, any ACP agent; in-thread model/effort/mode
   switching where supported, portable handoff where not.
3. **Multiple subscriptions per harness** (e.g. two Claude Code subscriptions) with one MCP
   sign-in per server per machine, shared by every account and harness on it. Moving a thread
   between accounts: portable handoff always works; native resume is used where verified (§6).
4. **MCP everywhere** through a daemon-owned gateway; the user's existing MCP config is imported.
5. **Native SSH**: the Mac app works against a devbox as if local, using the user's ssh config,
   agent, bastions and ControlMaster; no open ports.
6. **Multiplayer**: invite people to watch, comment, prompt or approve, with daemon-enforced roles,
   a permission cap on every turn, and redaction for non-owners (§10).
7. **Mobile remote control**: watch, prompt, approve, stop, review diffs, push notifications.

Non-goals: reselling tokens; automatic account rotation (provider terms, R6); our own agent loop;
Windows desktop.

Honest limits:
- MCP sign-ins and accounts are **per daemon** (Mac local daemon and devbox daemon each sign in);
  §11 provides an owner-approved "copy MCP servers and tokens to environment X" action and the UI
  shows status per environment.
- Letting other people prompt a consumer subscription can conflict with that provider's terms.
  The owner picks which account a shared session uses; the share dialog warns on consumer
  subscriptions and recommends API-key or team accounts; per-member quotas apply (§10.4).

## 1. System overview

```
 Mac: Tauri desktop ─┐ ssh stdio (user's ControlMaster)      devbox (Linux)
   Solid UI          ├════════════════════════════════════> tandemd attach --stdio
   tandem-client     │                                          │ unix socket (SO_PEERCRED + ancestry)
                     │                                          v
 Mac: local tandemd <┘ unix socket (LaunchAgent)            tandemd (systemd --user, flock)
                                                              ├─ ThreadActors + SQLite store
 Phone: Tauri iOS/Android ─┐                                  ├─ harness shims → claude/codex/acp
 Guest: browser (WASM core)┤ wss + Noise_IKpsk2 (E2E)         ├─ accounts + shadow homes
                           v                                  ├─ MCP gateway (OAuth once)
          tandem-relay (Cloud Run, 1 instance) <──wss──────── ├─ git: worktrees, checkpoints
          pipes ciphertext, content-free push                 ├─ PTYs, sandbox wrapper
                                                              └─ ACL: principals × roles × caps
```

One daemon per machine owns all state; clients are views; any number of clients attach to the
same thread and see the same stream. Auth belongs to the daemon, never transport or relay.

## 2. Repository layout

```
crates/
  tandem-proto/    L3 message catalog (every RPC, event, enum), ids, ActionCategory; wasm-safe
  tandem-mux/      L2 framing + channels + credit flow control; wasm-safe, no tokio in core
  tandem-wire/     L1: Noise_IKpsk2 (snow), streaming zstd contexts; transports (unix, ssh stdio, ws)
  jsonl-rpc/       child-process JSONL / JSON-RPC conn (Codex, ACP); process groups; stderr tail
  codex-proto/     types generated from `codex app-server generate-json-schema --experimental`
  tandem-store/    SQLite schema, writer thread, reader pool, migrations, blob store
  tandem-shim/     tiny per-harness supervisor binary (holds child pipes across daemon restarts)
  tandemd/         daemon: actors, hub, drivers, accounts, MCP gateway, git, pty, acl, sandbox
  tandem-relay/    relay binary (Cloud Run)
  tandem-client/   client core: connections, ssh supervisor, askpass, cache; Tauri + wasm builds
apps/
  ui/              SolidJS + Vite; features under ui/src/features/<name> behind shell extension points
  desktop/         Tauri 2 shell (macOS first); sidecars: askpass helper, darwin tandemd
  mobile/          Tauri 2 iOS/Android shell (+ native push plugins)
  guest-web/       ui + WASM tandem-client build for invite links (separate immutable origin)
infra/relay/       Terraform: Cloud Run relay, guest-web bucket + CDN, secrets
bench/             §13 harnesses;  fixtures/  recorded harness transcripts
```

TS types are generated from `tandem-proto` with `specta`; a CI golden test encodes every message
in Rust and decodes it in TS against the generated types.

## 3. Wire protocol

Same stream on every transport.

- **L0** byte stream: ssh stdio, unix socket, relay WebSocket binary messages, the daemon's own
  direct WebSocket listener (§10.1a; the same client protocol as the relay), dev-only loopback
  WebSocket with a bearer token. A remote client reaches a daemon over a **route** (§10.1a):
  `direct` (an address of the daemon itself) or `relay` (deferred); the route only picks the L0
  stream, everything from L1 up is identical on all of them.
- **L1** session: none over ssh/unix (OS authenticated the uid). Over the relay or the direct
  listener, **Noise_IKpsk2** (X25519/ChaChaPoly/BLAKE2s, `snow`), prologue = `daemon_id ||
  relay_host` through the relay and `daemon_id || "direct"` on any direct route (so it does not
  depend on which address the client used), psk from the pairing or invite secret (§10.2).
  Noise messages ≤ 65,535 B.
- **Compression** (negotiated cap, on every transport incl. ssh): **streaming zstd, one context per
  connection per direction**, flushed per frame; separate contexts per recipient; frames on the
  `secret` class (auth, Hello/Welcome, invites, `request_secret`, sign-in codes, OAuth material)
  are never compressed. Applied after per-recipient redaction (§10.5), before encryption.
- **L2** mux frame: `u32 len | u8 type | u8 flags | varint channel | payload`, **payload ≤ 16 KiB**
  (fits Noise with headroom; bounds head-of-line delay); messages larger than that are fragmented
  with FIN. Types DATA, OPEN, OPEN_ACK, CLOSE, WINDOW, PING, PONG, GOAWAY. Per-channel credits
  (initial 256 KiB). Scheduler priority: control/secret > approvals+events > PTY > bulk. Bytes in
  flight below the mux are bounded (`TCP_NOTSENT_LOWAT` / small `SO_SNDBUF`; writes to the ssh
  stdio pipe paced by measured drain rate) so priorities hold. PING every 10 s idle; dead after
  30 s (25 s via relay).
- **L3** payload: **JSON** (serde_json / `JSON.parse`) behind a one-byte codec tag so a channel can
  switch to MessagePack later if phone decode time measurably dominates. Conventions frozen in M0:
  externally tagged enums `{"type": ..., ...}`, ids as 26-char Crockford base32 strings
  (UUIDv7 inside), `seq` as JSON numbers < 2^53, byte offsets as numbers.

Handshake on channel 0: `Hello {proto_min, proto_max, client_version, caps[], device, resume?}` →
`Welcome {proto, daemon_version, daemon_id, caps[], principal, roles}` or
`GOAWAY{upgrade_required, min_client}`. Features are capability-gated; version skew is normal.

Every mutation carries a client-generated `op_id`; the daemon dedups per principal for 24 h, so a
client re-sends un-acked ops after reconnect. Nothing is replayed without one.

## 4. Daemon core

### 4.1 Actors and storage
- **ThreadActor** (tokio task per loaded thread) serializes commands, adapter events and effect
  results. `decide(state, input) -> {events, effects, receipt}` is pure and unit-tested. Actor
  state = item **metadata**, open requests, in-progress item text and a byte-capped live ring
  (≤ 256 KB idle, ≤ 4 MB streaming). Finished bodies come from the ReaderPool/blob store. Unload
  after 10 min idle with no subscribers and no live harness.
- **SqliteWriter**: one OS thread, one write connection, group commit (≤ 64 batches or 2 ms) in
  one `BEGIN IMMEDIATE`; WAL, `synchronous=NORMAL`, explicit `mmap_size`/`cache_size`. Blob
  hashing/compression happens on a blocking pool *before* the batch reaches the writer. Passive
  WAL checkpoints run on a schedule from a separate connection. Commit p99 ≤ 3 ms (bench gate).
- **ReaderPool** threads serve snapshots, history pages, search. Never on tokio workers.

### 4.2 Event model and delta persistence
- **Durable events** get the per-thread `seq` and are **published only after commit**:
  `thread.created`, `run.started/completed`, `item.started/completed`, `request.opened/resolved`,
  `message.user{author}`, `checkpoint.captured`, `selection.changed`, `member.*`, …
- **Live deltas** `item.text_appended{item_id, offset, text}` carry **no seq**. They are published
  from memory at once (coalesced per 16 ms tick) and reconciled by `(item_id, offset)`: a client
  that sees `offset != local_len` asks `item.text(item_id, from)`. This is the one deliberate
  exception to commit-before-publish.
- **On disk while streaming**: chunks are appended as new rows `item_chunks(item_id, offset, text)`
  every ≥ 1 s with viewers (250 ms without — live state is in memory either way) or at a block
  boundary. The `items` row is written once at `item.completed` with the full text (large bodies
  to `blobs`), then the chunks are deleted. Bytes written ≈ item size × small constant.
- **Crash/restart**: an in-progress item restores from its chunks; reconnecting clients truncate
  any in-progress item to the daemon's persisted length; the client cache stores committed data
  only and marks streaming tails provisional. A crash-mid-stream replay test guards this.
- Schema (R4§8.3 + `item_chunks`): `events, threads, runs, items, item_chunks, blobs, receipts,
  outbox, members, invites, accounts, settings`; integer enums, 16-byte UUIDv7 blobs at rest,
  `STRICT`, `EXPLAIN QUERY PLAN` test per hot query. Migrations run in the daemon only.

### 4.3 Hub, subscriptions, backpressure
- Subscribe with `from_seq`; replay from the store if retained, else snapshot + live.
- The actor never blocks on a subscriber: it `try_send`s into a **per-subscriber outbox**
  (no `tokio::sync::broadcast`). On pressure the outbox merges consecutive `text_appended` for the
  same item and collapses status frames to the latest; past 2,000 frames or 8 MiB it drops the
  backlog and sends `RESYNC{from_seq}`. Metrics count merges and resyncs. A slow-subscriber bench
  asserts actor latency and other subscribers' latency are unchanged.
- Each subscriber's stream passes through its principal's **projection** (§10.5) before
  compression.

### 4.4 Processes, restart and upgrade
- **Harness shims**: every harness runs under `tandem-shim`, which holds the child's stdio and
  exposes it on a per-session unix socket with a small replay buffer. The daemon talks to the
  shim; on daemon restart or upgrade it re-attaches, so **running agents survive daemon
  restarts** with their prompt cache warm. Shims die with their child; orphaned shims with no
  daemon for 30 min shut the child down gracefully.
- Process groups for every child (harness, MCP server, PTY); session scopes torn down with
  certainty; spawning happens from one dedicated long-lived spawner thread so `PR_SET_PDEATHSIG`
  semantics are predictable. On Linux with systemd, shims run in their own `systemd-run --user
  --scope` so a daemon crash does not take them down.
- **Startup**: re-attach live shims; runs whose shim is gone are marked `interrupted`, open
  requests settled, queued prompts kept; the UI offers resume (auto-resume opt-in, crash-loop cap 3).
- **Upgrades**: versions install side by side under `~/.tandem/bin/<version>/`; never downgrade
  (older clients get GOAWAY or capability gating); daemon restarts only when idle or after the
  owner confirms.
- **Single instance**: `flock(~/.tandem/run/daemon.lock)`; systemd user unit on Linux (bootstrap
  asks once for linger), LaunchAgent on macOS (§11.2).
- Outbox for side effects; process-bound effects are retired after restart, never replayed.

## 5. Harness drivers

```rust
trait Harness {
  fn capabilities(&self, acct: &Account) -> Caps;  // fork, rollback, steer, plan_mode, images,
                                                    // mcp_http, native_cross_account_resume, ...
  async fn open(&self, spec: SessionSpec) -> Result<SessionHandle>;
}
// SessionSpec { account home+env, cwd, model, effort, mode, mcp endpoints, sandbox profile }
// SessionHandle: send_turn{cap}, steer, interrupt, answer, set_model, set_mode, stop_task, close
// -> stream of AdapterEvent (frozen in M0, mapped to items/requests by the actor)
```

Orchestration reads capabilities, never harness names. A small, audited **quirk table** per agent
(config-dir env var, keyring workaround, known deviations) is allowed; everything else is
capability-driven.

- **Claude** (R1): spawn `claude` with `--output-format stream-json --input-format stream-json
  --verbose --include-partial-messages --permission-prompt-tool stdio`, tandem-minted
  `--session-id`/`--resume`; MCP config via a 0600 file (or initialize-delivered where the version
  floor allows), never inline JSON on argv; `--strict-mcp-config` unless managed MCP is present
  (then tandem tools are marked unavailable for that account). Env: allowlist from R2 C.5.6, strip
  host-session vars, `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY/AUTH_TOKEN/PROFILE`,
  `CLAUDE_SECURESTORAGE_CONFIG_DIR`; set `CLAUDE_CODE_ENTRYPOINT=sdk-ts` (A/B before changing),
  `CLAUDE_CODE_SDK_READS_SESSION_STATE=1`, `CLAUDE_CODE_STARTUP_FAILURE_RESULTS=1`. Initialize with
  `perTaskStopAffordance:true`. Full control protocol (can_use_tool, interrupt with
  `cancel_queued`, steer `priority:"next"`, set_model, set_permission_mode before each turn for
  the turn cap, stop_task, get_usage). `PermissionUpdate`s with destination `userSettings` are
  rewritten to tandem-applied settings (shadow homes cannot write through links). Raw JSON is kept
  beside typed views. Auth state from `claude auth status --json`; models/commands from the first
  real session's initialize, cached per (binary version, account); no disposable probes near token
  expiry, and close only via stdin EOF.
- **Codex** (R3): one long-lived, pre-warmed `codex app-server` per account (restarted when idle if
  the binary changed). Types generated from each supported version's schema; minimum 0.171; R3§5
  pitfalls encoded as tests. MCP via per-thread config over JSON-RPC or `bearer_token_env_var`,
  never `-c` secrets on argv. Device-code login works from any device.
- **ACP** (R3): `agent-client-protocol-schema` types; v1 default, v2 shape-sniffed; tandem
  implements client `fs/*` (canonicalized, confined to the worktree, cap-checked) and `terminal/*`
  on its own PTYs (shared in multiplayer). Steer = cancel + re-prompt.
- **Turn semantics**: daemon-owned queue vs steer; Stop gated on turn-started; work outliving a turn
  routed by task id; every terminal path settles tools and requests; quota errors → `usage_limit
  {reset_at}`; `error{willRetry}` not terminal.
- **Portable handoff** (16k-token budget + `thread_read` tool) when switching harness, or account
  where native resume is unverified or fails.
- **Version policy**: run the user's installed CLI (no pinning), decode additively (unknown fields
  kept), feature-detect from `system/init.capabilities` / Codex `userAgent`, fall back to the
  nearest lower generated Codex schema rather than refuse. A **nightly CI job** against the latest
  Claude/Codex releases re-records fixtures, diffs `generate-json-schema` output and the shadow-home
  entry list, and opens an issue on drift.
- **Replay fixtures** (`expect_outbound / emit_inbound / exit`, R3§6.8) + a fake harness drive CI
  without accounts or network.

## 6. Accounts and multiple subscriptions (R2)

`Account { id, harness, label, kind: subscription|api_key|headless_token|gateway, home: Default|Shadow(path) }`.
Account 0 per harness uses the existing login with no env overrides. After every login tandem
checks identity (`claude auth status --json`, Codex `account/read`, ACP agent identity) so a shared
keyring can't silently point two accounts at one login.

- **Claude shadow homes**: `~/.local/state/tandem/claude/<id>` (macOS:
  `~/Library/Application Support/tandem/claude/<id>`), stable literal paths (macOS Keychain item
  name hashes the literal path). **Default-private**; shared by directory link: `projects,
  file-history, session-env, todos, tasks, plans, agent-memory, skills, agents, commands,
  output-styles, plugins`; by file link: `settings.json, CLAUDE.md, keybindings.json`; private:
  `.claude.json`, credentials, policy, caches, `sessions/`. Materialized before every spawn and
  watched (inotify/FSEvents) for temp+rename replacements; drift is repaired, never ignored.
  tandemd holds a single-writer lease per Claude session id.
- **Codex shadow homes** (R2, fixing T3's default-shared layout): default-private allowlist of
  directory links only (`sessions, archived_sessions, skills, plugins, worktrees, shell_snapshots`,
  lock dirs); `config.toml` generated per account from one source;
  `cli_auth_credentials_store="file"`, `mcp_oauth_credentials_store="file"`; shared
  `CODEX_SQLITE_HOME` only after a two-process concurrency test passes (else per-account).
- **Native cross-account resume is an unproven capability** per harness
  (`native_cross_account_resume`, off until §15 verifies it). Claude: run a real two-subscription
  turn before relying on it; the UI warns about the cold-cache re-read and offers compact-then-
  switch. Codex: detect `invalid_encrypted_content` and fall back to portable handoff
  automatically. Portable handoff is the always-available path.
- **ACP agents**: per-account env from the quirk table (not the registry, which lacks config-dir
  vars); `HOME` isolation only where it doesn't break keychains.
- **Sign-in from any device**: the daemon runs `claude auth login` / Codex device code with the
  account's env and shows URL + code on whichever client asked.
- **Single refresher**: no probes against an account with a live session; graceful shutdown only.
  tandem never calls provider token endpoints itself (R1 "Option C" is dropped).
  `headless_token` accounts (`claude setup-token`) are opt-in, passed by file descriptor.
- **Usage meters** per account (`rate_limit_event`, `get_usage`, Codex snapshots) and per member;
  on `usage_limit`: "Resume at reset" / "Continue on account B". Always user-initiated.

## 7. MCP gateway

- **Registry**: servers defined once per daemon (global + per project). An **importer** reads the
  user's existing config — project `.mcp.json` (with a trust prompt), Claude user/local
  `mcpServers`, plugin MCP definitions, Codex `config.toml` `mcp_servers` — and keeps it in sync.
  Secrets as `${VAR}` or secret-store references, never plaintext.
- **Upstream**: tandemd is the MCP client to every server (stdio children or streamable HTTP) and
  does OAuth once per server with **PKCE S256**, client via CIMD → DCR → manual id. Redirect paths,
  in order of availability: (M2) paste-back URL, and a loopback redirect whose port is forwarded to
  the Mac over the SSH connection; (M5) relay `https://<relay>/oauth/cb` that forwards the opaque
  query string to the daemon over E2E (the relay sees the code; PKCE makes it useless alone;
  `state` binds daemon_id + nonce; never logged).
- **Downstream**: one loopback streamable-HTTP endpoint **per upstream server** (`/mcp/<slug>`,
  original server name so `mcp__linear__*` rules keep working, verbatim JSON-RPC passthrough) plus
  one `tandem` entry for tandem's own tools. Each harness session gets a bearer token bound to
  `{thread, turn initiator cap}`, rotated when the initiator changes; Host/Origin checks. Delivered
  via 0600 file / fd / initialize, never argv. For Codex, native servers the gateway replaces get
  `mcp_servers.<name>.enabled=false`. Names normalized to `[a-z0-9_-]`.
- **Never trigger harness OAuth**: the gateway always completes `initialize`/`tools/list` (cached
  last-known tools if the upstream is down or signed out), returns upstream auth failures as tool
  errors saying "sign in via tandem" (never HTTP 401 to the harness), serves no protected-resource
  metadata, emits `tools/list_changed` after sign-in, and reloads Codex threads when a server's
  tool set changes. Verified per harness in §15.
- **Policy enforced in the gateway**, not by the harness: per-server sharing with non-owner turns
  (default **off**), the initiator cap, and approval for dangerous tandem tools (`request_secret`,
  `delegate_task`, worktree writes) routed through tandem's approval broker — because any process
  the harness spawns could call the endpoint directly.
- tandem tools: `thread_read`, `html_render`, `delegate_task`, `task_status`, `task_cancel`,
  `request_secret`, worktree/diff tools.
- `delegate_task {prompt, harness: claude|codex|gemini|<acp id>, model?, effort?, account?,
  workspace: shared|worktree, wait?, timeout_seconds?}`: owner turns only, approved per call
  (except in the owner's full-access turns, which already run any command unasked).
  Starts a child thread (`parent_thread_id`) on that harness and returns `task_id` (the child
  thread id); `task_status {task_id, wait?}` returns its status and, when done, the child's
  last assistant message; `task_cancel {task_id}` stops its turn. `shared` (default) runs in
  the parent's checkout at Supervised mode, so edits need the user's approval in the child;
  `worktree` branches a new worktree from the parent's branch at min(parent mode, turn cap).
  The parent transcript gets a `subagent` item (`tool_name: delegate_task`) that completes with
  the answer. Nesting stops at depth 2.
- claude.ai connectors are account-bound; the UI labels them and offers "add via tandem" with the
  vendor's public MCP URL; `ENABLE_CLAUDEAI_MCP_SERVERS=false` per account when the gateway
  covers the same service. Accounts can opt out of the gateway to keep native Claude MCP.

## 8. Git, checkpoints, terminals

- Worktree per thread (opt-in per project), branch prefix, setup-script hook, shared-checkout guard.
- Checkpoints per turn: scratch index + `refs/tandem/checkpoints/<thread>/<n>`; never touch the
  user's index/HEAD; turn diff lists only touched files; time-boxed capture with a "too large"
  state. `git` CLI; `gix` only where profiling says so. Diff hunks computed in the daemon.
- Diff pane (turn / uncommitted / branch); line comments become composer chips. Rollback rejected
  before touching files when the harness can't roll back its conversation.
- Rewind (`thread.rewind`, "Revert to here" on a prompt): the thread goes back to just before a
  prompt that started a turn, and the prompt returns to the composer. The harness conversation
  drops that turn and every later one (same plan and check as a revert; refused when the harness
  can't roll back or a turn is running), and `thread.rewound` takes those items off the timeline
  (the next item reuses the ordinal). In a git thread it goes through the checkpoint before the
  turn, restoring files only when asked; elsewhere each run's stored turn log (`runs.turn_log`)
  says what to drop.
- PTYs in the daemon (`portable-pty`), VT state daemon-side (`alacritty_terminal` parser): reattach
  sends a screen snapshot; byte-windowed flow control on its own channel; phones may receive screen
  diffs instead of raw bytes. Desktop renders with xterm.js (WebGL).

## 9. Native SSH

- System OpenSSH subprocess (full ssh config, agents, FIDO, certs, bastions, SSO wrappers).
- Connect: `ssh -G <alias>`; reuse the user's ControlMaster if `ssh -O check` passes, else our own
  (`ControlPersist=600`, `ServerAliveInterval=10`); never override the user's `ConnectTimeout` or
  `ControlPath`; overall 60 s deadline with a cancel button.
- **Askpass**: helper sidecar talks to the app over a per-launch socket in a 0700 dir with a
  constant-time token check. Prompts are shown verbatim as text labeled with the host alias (remote
  text is untrusted). Host-key confirmations are detected and routed to a fingerprint-compare
  dialog, never auto-accepted. "Remember in Keychain" is per host+user, passwords only.
- **Bootstrap**: POSIX script over stdin reports os/arch/libc/versions/running as one JSON line.
  The app **uploads** the matching static musl `tandemd` (bundled, signed) over the ControlMaster;
  download from the release bucket is the fallback. Either way the bootstrap verifies a
  **minisign signature** (key pinned in the app) and validates the version string before
  executing. Then `tandemd attach --stdio` splices to the daemon socket.
- Port forwards for detected dev-server ports on their own mux channels.
- Sleep / network change: PING detects death within 30 s; one retry owner; resubscribe from `seq`;
  re-send un-acked ops by `op_id`.

## 10. Relay, phone, multiplayer, sandbox

### 10.1 Relay
Rust/axum on Cloud Run with **min = max = 1 instance**, concurrency 1000, request timeout 3600 s,
CPU always allocated (sockets must be spliced on one instance; Cloud Run cuts WebSockets at 60 min,
so daemons and clients reconnect hourly by design, tested in CI). A GCE/consistent-hash design is
the path past one instance. Daemons register with an Ed25519 identity **plus a registration token**
issued by the owner's account allowlist; a second simultaneous registration of a `daemon_id` is
refused and the owner alerted. Push is rate-limited per daemon and device token. The relay pipes
Noise ciphertext only.

### 10.1a Direct connections
The relay is optional. A daemon can also listen itself (`network.direct.enabled`, **off by
default**) on its Tailscale addresses (default), its LAN addresses, or explicit IP addresses
(port `network.direct.port`, default 47821); it never binds `0.0.0.0`/`::` unless the owner names it.
Addresses are judged with their interface: "Tailscale" is only an address `tailscale status`
lists as this node's (without the CLI, a 100.64.0.0/10 address on `tailscale*`/`utun*`, or one in
fd7a:115c:a1e0::/48), never a carrier-grade-NAT address that merely shares the range; "LAN" is
a private address of a real interface, never a container or VM bridge (Docker, k3s/CNI, libvirt,
Podman, VMware, VirtualBox). The listener speaks the relay's client
protocol (`GET /v1/connect?d=`, subprotocol `tandem-relay.v1`, `open` with a route grant the
daemon checks against its own key, then one Noise message per binary message), so pairing, SAS,
invites, knocks and enrolled devices work unchanged. Before authentication it gives away
nothing: wrong path or daemon id → bare 404; unknown or spent psk records run the handshake with
a decoy psk (indistinguishable from a wrong secret), and a wrong psk never consumes a pairing or
invite. Per-source connect rate and socket caps (an IPv6 source by its /64; every loopback or
own-address source shares one allowance, so local processes cannot multiply theirs), a total cap
where a newcomer evicts the oldest socket of the busiest source, a 3 s deadline to the `open`, a
10 s deadline to the first authenticated byte (a socket keeps its pre-auth slot until it proves
the psk, so a grant without the secret buys nothing extra) and an 80 KiB message cap bound
unauthenticated cost. On a plain `ws://` route the `open` (daemon id and grant: kind, device or
record id, expiry) crosses in cleartext; it lets an observer start handshakes, never finish one. TLS is optional (`network.direct.tls_cert`/`tls_key`,
e.g. from `tailscale cert`; tandem never runs `tailscale cert`/`serve` itself); Noise is the
security layer either way.

Links and `Welcome` carry a **route list** (`RouteHint{kind: direct|relay, via, url}`, default
order loopback, LAN, Tailscale IP, MagicDNS, manual, relay); the daemon re-detects its addresses
every few seconds and advertises the current list. Routes are hints: every one ends in a
handshake with the pinned `dk`, so a stale or forged route costs time, never trust. Enrollment is
per daemon, not per route. Native clients race routes in priority order (short per-route
timeouts, staggered starts, a higher-priority route that answers within a short grace wins),
remember the last good route, store each `Welcome`'s routes, and while on a lower route probe the
higher ones every 30 s and reconnect (resume + `op_id`) when one is back. Without a relay,
direct links work wherever a route reaches the daemon (same LAN, same tailnet).

**Route model.** A route is `(kind, via, url)`. `kind = direct` is a WebSocket to the daemon's
own listener; `via` says how that address was found and sets the default rank (loopback 0, LAN 1,
Tailscale IP 2, MagicDNS 3, manual 4, relay 9). `kind = relay` is the same client protocol
through a relay host (`via = relay`); it is one more entry in the same list, not a separate
mode, and is **deferred**: v0.4 ships direct routes only, and nothing in the route model changes
when relay routes are added. Three sources feed a client's list:

1. *Advertised* routes: the link's list at pairing, then each `Welcome`'s list, which replaces it.
2. *Device-local preferences* (`RoutePrefs{extra, order}`): routes the user added on this device
   ("Add route": a manual `ws(s)://host:port`, or a relay URL) and an explicit order. They are
   stored with the enrollment, never sent to the daemon, and survive `Welcome` updates. The
   effective list is advertised + extra, sorted by position in `order`, the rest by rank.
3. *Last good*: the route that last completed a handshake is tried second when it is not first.

**Network changes.** Native clients watch the device's usable interface addresses (poll every
2 s, 1 s settle; loopback and link-local ignored). When the set changes (Wi-Fi off, VPN up,
another network) the session closes and reconnects from the top of the list, so a phone moves
from LAN to Tailscale and back without waiting for the 30 s dead-peer timeout. The offline
queue and `op_id` dedup keep every mutation exactly-once across the switch.

**Daemon side.** Turning an address off closes the sessions accepted on it (the route is gone;
clients reconnect on another). `network.status` reports the listener (`enabled`, `listening`,
`routes`, `clients`, `last_error`) and, for Settings, what there is to choose from: `detected`
interface addresses with their `via` and whether each is bound, and `tailscale{dns_name, ips}`
read from `tailscale status --json` (read-only, cached 30 s; works while the listener is off).
The owner's Settings › **Network access** turns the listener on, picks Tailscale / LAN / other
addresses and the port, and shows each route and whether it answers from that window. Pairing
QRs, invite links and `Welcome` all carry the current routes; the pairing page warns when every
route is loopback. User guide and threat model: `docs/REMOTE.md`.

### 10.2 Pairing and invites
- Pairing (phone, other own devices): QR/URL carries daemon pubkey + single-use secret (fragment
  only, 10 min expiry). Noise_IKpsk2 with psk = HKDF(secret). A new **owner device needs SAS
  confirmation** (short code on both screens) from an already-trusted client.
- Invites: expiring, revocable, use-counted; **default viewer, 1 use, 24 h, knock on**. The role
  comes from the daemon's invite record, never the link (narrowing only). Joining as driver or
  approver always requires the owner to approve the knock. Members can enroll a device for
  persistent access; guests are session-scoped. Desktop and phone clients can join another
  person's daemon by invite too.

### 10.3 Roles and the turn cap
- Roles per session: `owner`, `driver` (prompt, steer, stop, answer questions), `approver`
  (answer permission prompts), `commenter`, `viewer`. Permission mode, account, harness, model
  selection and MCP sharing are **owner-only**.
- **Turn cap**: effective mode = `min(session mode, initiator's cap)`. Non-owner caps default to
  "ask" for exec, network and writes outside the worktree. Enforced natively per turn
  (Claude `set_permission_mode` before the turn; Codex per-turn `approvalPolicy/sandboxPolicy`;
  ACP `session/set_mode` plus tandem's own cap checks on `fs/*`/`terminal/*`) and in the MCP
  gateway. A non-owner steer into a running owner turn is allowed only when the session is already
  at or below the steerer's cap; otherwise it queues as a new capped turn.
- **Taint**: after any non-owner input, the thread keeps the cap until the owner clears it
  (guest text can prompt-inject later owner turns otherwise).
- Every RPC names its `ActionCategory`; one `authorize(principal, session, category)` choke point
  in the daemon (exists from M0); clients check only for UX. First valid answer to a request
  wins; later answers get `already_resolved`. Audit log of member actions.

### 10.4 Collaboration
`author{principal, kind: human|agent|guest|system}` on every message; presence (viewing, typing,
focused item); concurrent prompts queue in arrival order; per-member turn/token quotas and usage
attribution; "shared, N watching" banner; guest names one line, no bidi controls.

### 10.5 Projection and confinement for non-owners
Per-principal projection in the hub before compression/encryption: redact secret-shaped values,
env dumps, account ids, MCP configs and absolute paths outside the worktree (best effort, stated
as such). File, diff and history reads are confined to the session worktree and to sessions the
principal belongs to; `thread_read` is scoped the same way. No PTY input for non-owners by
default; PTY viewing is an owner opt-in per session.

### 10.6 Agent sandbox (protects the daemon from its own agents)
Agent processes run as the owner's uid, so tandem wraps every harness (via `tandem-shim`) in an
OS sandbox that denies reading `~/.tandem`, shadow-home credential files and the daemon socket:
bubblewrap/landlock on Linux, `sandbox-exec` profile on macOS, layered under the harness's own
sandbox where present. The daemon socket additionally checks peer process ancestry and downgrades
connections from harness process trees to no privileges. On Linux, secrets use the Secret Service
when a session bus exists; otherwise a 0600 file, honestly labeled as plaintext-at-rest.

### 10.7 Clients
- **Guest web** is served from a separate immutable origin (versioned bucket + CDN, strict CSP, no
  third-party scripts, published content hashes), not by the relay process. The trust boundary is
  stated: browser guests trust whoever serves the code; members wanting the full guarantee use a
  native client. **Browser guests and direct routes**: an `https:` page may open only `wss://`
  (mixed-content rules) and its CSP lists the origins it may reach, so the published guest page
  uses the relay. A browser can take a direct route only when that route is `wss://` with a
  certificate the browser trusts (the owner configured `network.direct.tls_*`) and the page's
  CSP allows it, or when it is loopback; the WASM session filters routes accordingly
  (`browser_routes`). An `http:` page (the UI opened from the daemon's own machine or a dev
  server) may also open `ws://` routes. The `apps/ui` browser build (`pnpm build:web`, and the
  Playwright web server) ships the same WASM transport (`public/wasm/`, built by
  `scripts/build-wasm.mjs`), so a browser can pair and join over direct routes too; the Tauri
  builds (`pnpm build`) leave it out, since the shells connect natively. A daemon with no relay therefore has no browser guests: invite links still
  work in the desktop and phone apps (`tandem://join#…`, or the same `https://…/j#…` link
  pasted into them).
- **Content isolation**: `html_render`, MCP Apps `ui://` and any agent/guest HTML render in
  sandboxed iframes on a separate origin with no Tauri IPC (no `allow-same-origin`, strict CSP);
  markdown sanitized with a vetted allowlist; the main window's Tauri capabilities expose only
  typed RPCs. A guest-content XSS corpus runs in CI.
- **Phone app**: list, transcript, approve/answer, prompt with attachments, stop, model/mode, turn
  diff, offline queue, join-by-invite. **Push**: content-free first (`phase` + opaque id; the app
  fetches details over E2E), needing native plugins for APNs/FCM registration; encrypted-payload
  push with an iOS Notification Service Extension + App Group keychain is a later step.
  `collapse_id` opaque. Heavy views virtualized; measured on real devices before any native code.
  **Without a relay** there is no remote push (APNs/FCM go through the relay): `push.register`
  still succeeds and the token is kept for when a relay is configured, and the daemon skips
  sending. The **phone gets no notifications** then: the iPhone app has no local notifier (the
  webview has no `Notification` API and iOS suspends the app in the background). The desktop app
  and browsers notify locally while they are running and connected.

## 11. Product shell

### 11.1 First run and environments
Welcome flow: detect agents per environment (installed? version floor? signed in?), "Add machine"
(pick ssh alias → bootstrap → linger prompt → host-key trust), pair phone. Sidebar groups threads
by environment with per-environment connection state (connected / reconnecting / offline) and
renders cached threads while offline. "Copy MCP servers and tokens to environment X" (owner-
approved, over E2E).

### 11.2 Mac local daemon
Darwin `tandemd` is bundled in the .app and installed as a LaunchAgent (`SMAppService`) on the
first local project; same flock/versioning rules; power assertion while runs are active (toggle);
per-daemon relay-link toggle so the phone can reach local projects; "remote only" mode with no
local daemon.

### 11.3 Settings
Device settings (client) vs daemon settings (per environment) vs project settings (repo
`tandem.json` + per-project overrides); resolution order project > daemon > defaults. Schema and
RPCs in M0; pages per feature.

### 11.4 Diagnostics
Rotating ndjson logs under `~/.tandem/logs`, viewable live in the app; a trace id in every error
shown to users; `tandemd doctor` (harness versions, sandbox, linger, sockets, relay link).

### 11.5 Distribution and updates
Mac: Developer ID signing + notarization, hardened runtime; askpass helper, darwin `tandemd` and
Linux musl `tandemd` builds as signed sidecars/resources; `tauri-plugin-updater` with a signed
feed. One "update" action updates the app, then offers daemon upgrades per environment (idle-
restart policy, §4.4). iOS via TestFlight; Android via signed APK/internal track.

## 12. UI architecture
- Shell (M0): routing, per-environment stores, panel/settings extension points, component kit.
  Features live in `ui/src/features/{threads,transcript,composer,approvals,accounts,mcp,diff,
  terminal,share,settings,onboarding}`.
- **Rust ↔ webview** (desktop, phone): `tandem-client` terminates transport, Noise and zstd, and
  forwards whole L3 payload batches as raw bytes over a Tauri `ipc::Channel`, one message per rAF
  tick per connection, into a Worker that decodes and applies them. The guest WASM build has the
  same boundary. IPC cost per batch is benchmarked on iOS and Android early in M3.
- Fine-grained Solid signals per item; virtualized transcript; markdown parsed and sanitized in a
  Worker (WASM `pulldown-cmark`), throttled latest-wins, static HTML islands inserted; syntax
  highlighting in a Worker; rAF-coalesced DOM updates; local cache (IndexedDB / SQLite in Tauri).

## 13. Performance engineering
Every §0 budget maps to a named bench and a CI gate (A/A noise floor measured before any gate):
- `bench/replay` — recorded transcripts at wire speed through daemon + headless client: daemon
  in→out latency, wire bytes (incl. ≤ 100 KB compressed cold open), SQLite bytes written via
  `/proc/self/io`, commit p99, slow-subscriber and crash-mid-stream scenarios.
- `bench/daemon` — N threads × M subscribers, RSS slope fit, 3 devices × 10 threads reconnect storm.
- `bench/ssh` — loopback sshd + ControlMaster: cold attach, RTT-normalized ack, approval latency
  during a 50 MB upload.
- `bench/ui` — Playwright with **Chromium and WebKit**: 10k-item thread at 100 tok/s, client
  frame→paint via daemon timestamps, long tasks, dropped frames, heap.
- `bench/device` — scheduled runs on an iPhone and a low-end Android with written budgets.
- Daemon metrics (Prometheus text) + `tracing`; `tandemd debug top`.

## 14. Build order (sequencing; everything in §0 ships)

| M | Contents | Depends on |
|---|---|---|
| **M0 Foundations** | workspace; `tandem-proto` with the **full L3 catalog** (threads, items, requests, accounts, MCP, git, PTY, forwards, settings, members — stub handlers return `Unimplemented`), R6§3.13 enums, ActionCategory, Principal, `authorize()` choke point (owner-only for now), `author` on events; `tandem-mux`; `tandem-store`; ThreadActor + hub + outboxes; `Harness` trait, SessionSpec, AdapterEvent, `PtyService` trait, settings schema; fixture format + fake harness; `tandemd attach`, dev WS transport, `tandem` CLI; specta TS gen + golden round-trip; UI shell; bench/replay skeleton on fake harness | — |
| **M1 Harnesses** | `jsonl-rpc`, `tandem-shim`, Claude, Codex, ACP drivers; skills/`/`-command discovery; thread titles; portable handoff; replay fixtures; nightly drift job | M0; ACP terminals use `PtyService` (stub until M4) |
| **M2 Accounts + MCP** | shadow homes, identity checks, sign-in flows, usage meters; MCP gateway, importer, OAuth (paste-back + SSH-forwarded loopback), tandem tools; UI: accounts, mcp | M0; hooks M1 SessionSpec |
| **M3 Desktop** | transcript, composer, approvals, selection, palette, pin/archive, notifications, context %, subagent display; Tauri desktop, SSH supervisor, askpass, bootstrap, onboarding, settings, diagnostics, Mac LaunchAgent, signing/updater | M0 |
| **M4 Git + terminal** | worktrees, checkpoints, diff pane + comments, PTYs + xterm, port forwards; UI: diff, terminal | M0; checkpoints on actor turn events |
| **M5 Remote** | L2 channel plan + zstd (deferred from M0–M3), relay, Noise_IKpsk2, pairing + SAS, invites + knock, roles/turn cap/taint/projection, sandbox, phone app, content-free push, guest web, relay OAuth redirect | M0, M3 UI |
| **M6 P1** | commit/push/PR, fork/rewind, cross-harness `delegate_task`, `html_render`, usage page, project config/actions, session import, encrypted push | M1–M5 |

M1–M4 run in parallel in separate worktrees once M0 is merged. Each milestone ends with
independent review agents (correctness, security, performance) and its benches.

P0 checklist (R6§6.1) → milestone: daemon threads/palette/pin/archive (M0/M3), harness sessions
(M1), accounts (M2), MCP gateway (M2), transcript (M3), approvals (M3), composer incl. skills/
commands (M1+M3), worktrees (M4), checkpoints + diff (M4), terminal (M4), notifications (M3/M5),
phone (M5), multiplayer (M5), titles (M1), usage-limit actions (M2).

## 15. Constraints and open verifications

Environment: Mac/iOS builds need the user's Mac with Xcode; the devbox builds daemon, relay, WASM
client and UI (tested in Chromium + WebKit via Playwright over the dev transport) and type-checks
the Tauri shells. Needed from the user: a **GCP project** for the relay and guest-web hosting, an
**Apple Developer Program** membership (device install, push, notarization), a **Firebase project**
for Android push. Live harness smoke tests use the devbox's existing logins with tiny prompts; CI
uses fixtures only.

Verify before the dependent code ships: real cross-account Claude turn (cost of re-read);
Codex `invalid_encrypted_content` behaviour across accounts; plugin installs through linked
`plugins/`; whether `--strict-mcp-config` drops plugin MCP servers; no harness OAuth on brokered
servers (Claude, Codex, one ACP agent); macOS Keychain name for shadow paths; Codex keyring vs
file MCP token store; two app-servers on one `CODEX_SQLITE_HOME`; upgrade devbox Codex 0.166 →
≥ 0.171; Tauri IPC batch cost on iOS/Android; Tauri 2 remote-push plugin status.

## Changelog v0.1 → v0.2
Delta persistence moved to append-only chunks + single final write; live deltas seq-less with
offset reconciliation; per-subscriber outboxes with merge/RESYNC; segment budgets with a bench per
budget (WebKit, device, ssh); L3 JSON with frozen conventions; streaming zstd per connection with
secret-class exclusion; 16 KiB frames and bounded in-flight bytes; actor memory model; shims so
agents survive daemon restarts; upgrade/restart policy; Claude env/flags completed; version policy
+ nightly drift job; quirk table + identity checks; Codex default-private shadow homes; native
cross-account resume demoted to a verified capability; Option C dropped; MCP importer, per-upstream
endpoints, never-401, gateway-enforced policy, PKCE, SSH-forwarded OAuth redirect in M2; turn cap,
taint, owner-only selection, projection/confinement, agent sandbox, IKpsk2 + SAS, invite defaults
+ knock, relay registration + single instance, guest-web origin, content isolation, content-free
push first; product shell (onboarding, environments, Mac LaunchAgent, settings, diagnostics,
distribution); M0 expanded to freeze the full catalog, auth choke point and UI shell; P0 checklist
mapped to milestones.

### v0.3 (2026-12-04)

- §0: the SQLite budget is restated from "≤ 3 KB per KB streamed" to a per-turn allowance of
  3 KB per KB of streamed text plus 12 KiB per durable event. Every durable commit writes at least
  3 pages whatever the schema, so short turns can never meet a flat per-KB figure. Data and method:
  `docs/perf/store-write-amp.md` and `docs/perf/integration-perf.md` §7 (64 KiB synthetic stream:
  227.7 KiB written against a 264 KiB allowance).
- The WAL checkpoint interval stays at 30 s. With `synchronous=NORMAL` that interval is also how
  much committed, already published history a power cut can erase; a 120 s interval would save
  under 4% of the bytes written.
- M1–M4 integration: what was built against what is still open is tracked in the "Integration"
  section of `docs/M0-INTERFACES.md`. All L3 traffic still runs on channel 0 without compression;
  the channel plan with zstd moves to M5, together with the relay.

### v0.4 (2026-12-05)

- §3, §10.1a, §10.7: **direct connections**. The daemon can listen itself (off by
  default; Tailscale, LAN or explicit binds; never `0.0.0.0` unless chosen) with the relay's
  client protocol and Noise_IKpsk2 under prologue binding `"direct"`; links and `Welcome` carry a
  route list; clients race routes, remember the last good one and switch back when a better one
  returns. The relay becomes optional; browser guests and push without a relay are stated above.
  Details: `docs/M5-INTERFACES.md` §15.
- §3, §10.1a: the **route model**. Routes are `direct` (the daemon's own addresses) or `relay`;
  the relay is one route type in the same ranked list and is deferred (v0.4 ships direct routes
  only). Clients keep device-local route preferences (added routes, explicit order) that survive
  `Welcome` updates and are never sent to the daemon; native clients watch network changes and
  re-race routes, keeping the offline queue exactly-once. The daemon closes sessions on an
  address the owner turns off and reports detected addresses and Tailscale status in
  `network.status`. Settings › Network access, routes in the pairing QR and invite views, the
  route in use per environment, and "Add route" are in `apps/ui`.
- §10.7: the `apps/ui` browser build (`pnpm build:web`) ships the WASM transport, so browsers can
  pair and join over direct routes (`ws://` from an `http:` page, `wss://` or loopback
  otherwise). Without a relay the phone gets no notifications.
- New user guide `docs/REMOTE.md` (Tailscale, network access, pairing a phone, security notes).
