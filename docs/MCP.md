# MCP gateway (M2)

How tandemd fronts MCP servers for every harness (SPEC §7, R2 Part D). Code:
`crates/tandemd/src/mcp/`; tests: `crates/tandemd/tests/mcp.rs`.

## Pieces

| Module | Role |
| --- | --- |
| `registry.rs` | Servers (`state/mcp/registry.json`), project trust list, tombstones for removed imports. Values may reference `${VAR}`, `${VAR:-default}` and `${secret:NAME}`; literal secrets are refused on `mcp.add`. |
| `import.rs` | Reads `~/.claude.json` (user + per-project local), project `.mcp.json` (needs trust), enabled Claude plugins, and Codex `config.toml`. Literal secrets move to the secret store under `mcp/<scope>/<name>/<env\|header>/<VAR>`. Re-runs when a source file's mtime changes once the user has imported. A source that fails to read or parse (a torn write) keeps its servers as they are; unchanged definitions are left alone (no reconnect), and a moved secret is rewritten only when its value changed. Project trust is bound to `<project>:<name>#<hash of the definition>`, so a changed definition asks again. |
| `upstream.rs` | One pooled client per server: stdio child (own process group; teardown sends TERM then KILL to the whole group) or streamable HTTP (JSON or SSE replies, `Mcp-Session-Id`, GET stream). `http://` only to loopback hosts. Server-to-client `ping` and `roots/list` are answered; other server requests get -32601. Only a request that provably never reached the server (closed connection, failed write, refused connect, 404 session expired, 401) is resent; a connection lost mid-call is a tool error, so a non-idempotent tool never runs twice. |
| `oauth.rs` | RFC 9728 / 8414 discovery, client by manual secrets, then CIMD, then DCR (cached); PKCE S256 (refused when not advertised); the metadata `issuer` must match (RFC 8414 §3.3) and the PRM `resource` must cover the server URL; every endpoint https (http only on loopback); `resource` (RFC 8707); refresh is single-flight and persisted before use; `invalid_grant` means signed out. |
| `secrets.rs` | `secret-tool` (Secret Service) when a session bus exists and a store/lookup/clear probe answers within 5 s, else `state/mcp/secrets.plaintext.json` (0600, labeled PLAINTEXT AT REST). |
| `gateway.rs`, `server.rs` | Loopback listener: `/mcp/<slug>` per server plus `tandem`, `/oauth/callback`. |
| `policy.rs`, `tools.rs` | Who may call what; tandem's own tools (`thread_read`, `request_secret`, `task_status`, `task_cancel`, and the read-only `git_diff`, `git_checkpoints`, `worktree_info`). `thread_read` is the same tool the portable handoff names (`harness::handoff::thread_read`): `thread_id` is optional and defaults to the caller's thread. |
| `transfer.rs` | Copying servers and their tokens to another daemon: the target mints a single-use X25519 key (`mcp.transfer_key`), the source seals the bundle to it with Noise N (`mcp.export`), the target opens and imports it (`mcp.import_bundle`): all or nothing, refusing names or secrets that already exist with other content unless `overwrite`. Project-scoped servers are not copied. |
| `bridge.rs` | `tandemd mcp-bridge --url <gateway url>` (hidden subcommand): one gateway server as a stdio MCP server, for agents without HTTP MCP. A transparent proxy: each JSON-RPC line from stdin is POSTed with the bearer, `Mcp-Session-Id` and `MCP-Protocol-Version`; every message the server returns (JSON body, batch, or each SSE event, server requests included) goes to stdout. Ids are never rewritten. The optional GET stream carries notifications sent outside a request; a DELETE ends the session at stdin EOF. A request the server never answers (unreachable, HTTP error, stream closed early) gets a -32603 error so the agent never waits. The bearer comes from `TANDEM_MCP_TOKEN` (`--token-env` names another variable), never from argv. `http://` is accepted only for loopback hosts. |
| `deliver.rs` | Claude `--mcp-config` (0600, `--strict-mcp-config` unless managed config exists) and Codex per-thread `mcp_servers.*` overrides. |

## Downstream contract

- A session gets a token file (0600) per open; tokens are stored by hash and bound to
  `{thread, initiator, cap}`. Each turn rebinds the initiator, so a member's turn cannot use the
  owner's unshared servers even though the harness keeps one token.
- **Deviation from SPEC §7** ("rotated when the initiator changes"): harnesses load the token
  once at spawn, so it is not rotated mid-session. Instead a binding is never upgraded: once a
  member's turn ran on a token, later owner turns on it stay non-owner with the lowest cap seen
  (§10.3 taint), so a background process a member's turn started cannot gain owner rights.
  Owner rights come back with the next session (new token, old one revoked). Real rotation
  (per-turn tokens re-delivered by the driver) needs M1 driver support.
- `${secret:KEY}` references are namespaced: a definition may use its own `mcp/<scope>/<name>/`
  keys; servers added by hand may also use owner-managed names (`github/token`); imported
  definitions may not, and `oauth*` stores are never referenceable.
- Host must be the loopback listener; any Origin must be loopback. Bad or missing tokens get 403,
  unknown sessions 404. The gateway never answers 401 and serves no protected-resource metadata,
  so harnesses never start their own OAuth.
- `initialize` is answered locally; `tools/list` always answers from the per-server cache
  (`state/mcp/tools/`) and refreshes in the background, sending
  `notifications/tools/list_changed` when the set changed. Only with nothing cached does it wait
  for the live list, at most 5 s. So a signed-out, hung or slow-starting server still lists its
  tools within harness startup timeouts. Calls then fail as tool errors ("Sign in via tandem
  ..."). After sign-in every open session gets `notifications/tools/list_changed` on its GET
  stream.
- Policy: non-owner turns see only servers shared with members (off by default); their
  non-read-only calls on shared servers open a permission request on the running turn (no running
  turn: declined). `request_secret` returns keys the owner stored without asking, on turns the
  owner started; it is refused on other people's turns and on threads they wrote in, and never
  returns sign-ins, server credentials or account keys.
- **Tool search** (`mcp/search.rs`): agents that load only so many tools (Gemini through
  Antigravity stops at 128; Gemini and other ACP harnesses count as limited) get only tandem's
  server when the visible servers' cached tool counts add up to more than 100 (a server with no
  cache counts as 40). tandem's server then also lists `search_tools {query, server?, limit?}`,
  which ranks every reachable server's tools and returns their schemas, and
  `call_tool {server, tool, arguments}`, which runs one through the normal `tools/call` path,
  with the same policy, approvals and sign-in errors. Claude and Codex always get every server
  directly.

## Sign-in

`mcp.sign_in_start` returns a URL whose redirect is `http://127.0.0.1:<port>/oauth/callback`.
If the browser runs on the daemon host the callback completes the flow; otherwise the user pastes
the final address into `mcp.sign_in_complete` (state is checked, codes work once). Over SSH the
desktop forwards the redirect port at the same number over the ControlMaster (`ssh -O forward`,
`forward_open` with `local: "same"`) while the sign-in panel is open, so the browser on the Mac
completes the flow; if that port is busy locally the panel says so and the paste fallback stays. The gateway prefers port 47823 (any free port when it is busy), so the redirect is `http://127.0.0.1:47823/oauth/callback` for apps that need it registered (Slack); `TANDEM_MCP_PORT` overrides it (`0`: any port). Set
`TANDEM_MCP_CIMD_URL` to use a hosted client metadata document.

## Open problems

- MCP delivery: `deliver.rs` is the one implementation for Claude and Codex. The Claude driver
  calls it for `--mcp-config` (`harness/claude/mod.rs`, `harness/claude/spawn.rs`) and the
  Codex driver for `codex_thread_config` (`harness/codex/spawn.rs`). ACP is the exception: the
  ACP driver builds `session/new.mcpServers` itself from the same gateway entries
  (`harness/acp/session.rs` `mcp_servers`).
  - An agent that advertises `mcpCapabilities.http` gets `{type: "http", url, headers}`.
  - An agent that doesn't gets a stdio server instead, because stdio is every ACP agent's
    baseline: `{command: <tandemd>, args: ["mcp-bridge", "--url", url], env: [TANDEM_MCP_TOKEN]}`.
    Antigravity's `agy acp` is one of these.
  - `serve` sets the bridge to the running `tandemd` (`SessionOptions.mcp_bridge`). Without one
    (tests, replay), those servers are skipped with a notice.
  - The sandbox re-exposes that one binary read-only (and so executable) beneath a denied
    `~/.tandem`, where ssh hosts keep `bin/<version>/tandemd`.
  - Checked live with agy 1.5.25: a Gemini thread called `worktree_info` and `git_checkpoints`
    on the tandem server through the bridge.
- Deferred to the M1 merge (spawn flags/settings): per-account `ENABLE_CLAUDEAI_MCP_SERVERS=false`,
  labelling claude.ai connectors, and the per-account gateway opt-out (SPEC §7).
- Source change detection uses mtimes; a resync whose content did not change is now a no-op,
  but still re-reads the files.
- `mcp.import` trust names match the server name in every project; scoping them to a project
  waits for M4's project roots (needs_trust lists names only).
- macOS Keychain backend is not written; macOS falls back to the plaintext file.
- Upstream connections are pooled per server, not per harness session; server-to-client sampling
  and elicitation are not offered upstream.
- Project roots come from M4 projects; until then project-scoped servers need an explicit root.
- Codex threads pick up tool changes only when the driver restarts the thread.
