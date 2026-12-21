# Accounts (M2, part 1)

This file covers how tandem runs several subscriptions per harness (SPEC §6, R2). The code is in
`crates/tandemd/src/accounts/`. The end-to-end tests in `crates/tandemd/tests/accounts.rs` run
against fake `claude`/`codex` CLIs and a fake home in a temp dir.

## Model

- **Account 0** of each harness is the login that already exists. It has no stored row and a
  stable id per harness (`accounts::default_account_id`; `account.list` marks it `is_default`),
  and it spawns with **no** environment overrides. The all-zero id is accepted everywhere as an
  alias for account 0 of the thread's (or the request's) harness, because the M3 desktop sends
  it for "Default account" (`accounts::effective_account`; contract in M0-INTERFACES.md).
- **ACP agents** have only account 0 for now: adding another is refused (`Unimplemented`).
  The quirk table (`harness::acp::quirks`) names a config-dir variable only for
  claude-code-acp (`CLAUDE_CONFIG_DIR`) and codex-acp (`CODEX_HOME`); any other agent's
  second account would silently run on account 0's login, and ACP has no identity check
  (no `whoami`) to catch it. Lifting the refusal per agent needs that identity check.
- **Added accounts** are rows in the store (`ProjectionOp::UpsertAccount`, read back with
  `Store::accounts()`). The row holds the label, the kind (subscription, api_key or
  headless_token; gateway is M2 part 2), the auth state, the identity, and the shadow home.
- Every change is pushed as `ShellChange::AccountUpsert`/`AccountRemoved`. Usage meters are
  pushed as `ShellChange::Usage`, and sign-in progress as `ShellChange::SignIn`.

## Shadow homes (default-private)

An account's home is `<root>/<harness>/<account id>`. The root is `~/.local/state/tandem` (or
`$XDG_STATE_HOME/tandem`) on Linux and `~/Library/Application Support/tandem` on macOS. Override
it with `TANDEM_ACCOUNTS_ROOT`. The path is used literally, never canonicalized, because macOS
names the Keychain item after `sha256(path)[:8]`.

Everything in a shadow home is private except an allowlist that is linked into the shared home:

| harness | linked directories | linked files | env |
|---|---|---|---|
| Claude | projects, file-history, session-env, todos, tasks, plans, skills, agents, commands, plugins, … (`claude_home::SHARED_DIRS`) | settings.json, CLAUDE.md, keybindings.json | `CLAUDE_CONFIG_DIR` |
| Codex | sessions, archived_sessions, skills, plugins, worktrees, shell_snapshots, thread-writer-locks | none; `config.toml` is **generated** from `~/.codex/config.toml`, forcing `cli_auth_credentials_store = "file"` and `mcp_oauth_credentials_store = "file"` | `CODEX_HOME` (plus `CODEX_SQLITE_HOME` only when `CodexOptions::shared_sqlite` is set) |

Credentials (`.credentials.json`, `auth.json`, Keychain items) are never linked.

- **Materialize.** Homes are materialized before every spawn and repaired idempotently. If a
  real directory sits where a link belongs, its contents are merged into the shared copy;
  collisions go to `.tandem-conflicts/`. If a real file sits where a link belongs, the newer
  copy wins and the older one is backed up.
- **Watch.** A watcher (inotify, or FSEvents on macOS) re-runs the repair 200 ms after a
  managed entry is replaced, for example by a temp+rename write. A shared file that is itself a
  symlink (a dotfiles repo) is written through, so the user's link survives.
- **Codex config is one-way.** Whatever Codex writes into a shadow `config.toml` (project
  trust, dismissed notices) is dropped at the next regenerate; put settings in
  `~/.codex/config.toml`. Merging back would let one account rewrite every account's config.
- **One process per native session.** A single-writer lease keyed by `harness:native session
  id` keeps two accounts from writing the same transcript at once. A new open waits up to 30 s
  for a closing session to release it.

## Environment contract for drivers (M1)

`Accounts::session_env` runs inside `OpenSession`, before `Harness::open`. It fills in
`SessionSpec.account.env`. Values that point at secrets use file indirection, so keys never sit
in the spec or in logs:

- `TANDEM_SECRET_ENV_<NAME>=<file>`: set `<NAME>` to the file's contents. This carries
  `ANTHROPIC_API_KEY` for Claude API-key accounts.
- `TANDEM_SECRET_FD_<NAME>=<file>`: hand the file's contents to the child through a file
  descriptor. This carries `CLAUDE_CODE_OAUTH_TOKEN` for headless tokens. Passing an fd needs
  `unsafe` in Rust, so a driver may fall back to setting the variable.

**This is part of the `SessionSpec` contract (M0-INTERFACES.md "M2 contracts"):** drivers
must build the child environment with `accounts::env::resolve(base, &spec.account.env)`
(or `classify` for descriptor passing) followed by `accounts::env::apply(cmd, vars)`. Copying
`spec.account.env` verbatim leaves `ANTHROPIC_API_KEY`/`CLAUDE_CODE_OAUTH_TOKEN` unset and runs
the CLI on whatever ambient login exists. `apply` clears the inherited environment, and the
base env is an allowlist with `CLAUDE_CODE_*`, `ANTHROPIC_*`, `CODEX_HOME`, `OPENAI_API_KEY` and
similar variables stripped. Drivers turn harness output into `AdapterEvent::RateLimits` and
`AdapterEvent::Usage` with their own parsers, `harness::claude::usage` (the stream's
`rate_limit_event`, utilization 0–1, reset in epoch seconds) and `harness::codex::usage`
(`account/rateLimits` snapshots). `accounts::usage` holds older parsers for the same shapes
(plus `claude_get_usage`, utilization 0–100, ISO 8601 reset) that no driver calls; they are
kept only for their fixture tests and should be removed or adopted by the drivers.

The actor then feeds every adapter event to `Accounts::observe`.

## Sign-in (run by the daemon, answered by any client)

`account.sign_in_start` spawns the CLI's own login inside the account's home and returns a
`SignInChallenge`. Every client sees it as a `ShellChange::SignIn` frame. Asking again returns
the pending flow, and any client may finish it with `account.sign_in_complete`.

| account | method | command | client does |
|---|---|---|---|
| Claude subscription | browser | `claude auth login` | opens `url`, pastes the code (`paste_back`) |
| Claude api_key | browser | `claude auth login --console` | same |
| Claude api_key / headless_token | api_key | none; stored as a 0600 file under `<root>/secrets` | pastes the key or token |
| Codex subscription | device_code (or browser) | `codex login --device-auth` | opens `url`, enters `user_code`, then calls complete |
| Codex api_key | api_key | `codex login --with-api-key` (key on stdin) | pastes the key |

After a login, the **identity check** runs `claude auth status --json`, or `account/read` over
`codex app-server`. A login whose identity already belongs to another account is refused: the
flow fails with Conflict and the account goes to `unknown`. Same-harness subscription accounts
whose identity is still unknown (account 0 before its first background refresh) are probed
first, unless they have a live session. API-key and headless-token accounts are not compared:
the CLIs report only the method for them ("API key", "api_key login"), the same for every key.
Errors that look like a sign-out mark the account `expired`. No status probe runs against an
account with a live session (single refresher); the session's own events keep its state.

From a terminal:

```
tandem account add claude "Work"             # prints the account id
tandem account login <id>                    # prints the URL; paste the code
tandem account add codex "Personal"
tandem account login <id> --method device-code
tandem account list | usage <id> | remove <id>
```

## Usage limits

A turn that ends with `TurnOutcome::UsageLimit` records the limit on the thread and the account.
`turn.usage_limit` acts on it:

- `resume_at_reset`: arms a timer for the reset time plus 30 s of slack. When it fires, it sends
  "Continue where you left off." on the same account. `cancel_resume` withdraws it.
- `continue_on_account { account_id }`: requires an account of the same harness that is signed
  in and not limited itself. The thread switches to that account (`selection.account`), and a
  **portable handoff** is sent as the next turn: the continue line goes through the same
  `harness::handoff::prepare` path as a harness switch, which composes the thread's history into
  the first turn of the fresh session and tells the model `thread_read` can fetch the rest. A
  failed native resume falls back to the same handoff once. Native cross-account resume is not used until
  `verify-cross-account.sh` shows it works.

## Verifying with a second subscription

The SPEC §15 items in this track need two real logins, so CI cannot run them. On the devbox, or
on the Mac for the Keychain check:

1. Run `tandem account add claude B`, then `tandem account login <id>`, and sign in to the
   **second** Claude subscription in the browser. Do the same for Codex with
   `--method device-code`.
2. Run `scripts/verify-cross-account.sh --claude <claude id> --codex <codex id>`. Add
   `PLUGIN=<name@marketplace>` to check a plugin install through the linked `plugins/` dir, and
   `MCP_SERVER=<name>` (an OAuth MCP server in `~/.codex/config.toml`) for the Codex MCP token
   store check.

The script reports the following. It sends one tiny prompt per turn and never prints emails,
tokens or keys:

- whether A and B are different logins (compared by hash);
- whether a Claude session resumes across accounts, and what the re-read costs (cache-creation
  vs cache-read tokens);
- whether Codex rejects A's reasoning items on B with `invalid_encrypted_content`;
- whether B keeps a 0600 `auth.json` (the file store);
- on macOS, whether the Keychain item `Claude Code-credentials-<sha8>` exists for B's path;
- `codex-sqlite`: whether six concurrent turns from A and B on one shared `CODEX_SQLITE_HOME`
  run without SQLite errors (turn on `CodexOptions::shared_sqlite` only after it passes);
- `codex-mcp-store`: whether `codex mcp login` through B stores its token in a 0600 file in B's
  home rather than the keyring;
- `claude-strict-plugins`: whether `--strict-mcp-config` drops plugin MCP servers (the gateway
  relies on it);
- `no-harness-oauth`: whether Claude starts its own OAuth against an endpoint answering 403
  (what the gateway sends for a bad token).

## Known limits

- Armed resumes and per-thread limits live in memory. A daemon restart drops them, though the
  meters come back with the next event.
- `ShellChange::SignIn` frames go to every shell subscriber. M5's projection must redact URLs
  and codes for anyone who is not the owner.
- Live results pending (scripted above, need two real logins): shared `CODEX_SQLITE_HOME`
  (off by default), `--strict-mcp-config` vs plugin servers, the Codex MCP token store, and
  harness OAuth on brokered servers.
- The usage-limit banner (accounts feature, `thread-footer` slot) appears for limits seen live;
  a client that connects after the run ended sees no banner until the next run (snapshots do
  not carry the last outcome).

## Deferred, with owners

- **Gateway accounts** (`AccountKind::Gateway`): `Unimplemented`; M2 part 2 / M6.
- **ACP accounts beyond account 0**: refused; needs M1's ACP quirk table for config dirs, then
  sign-in and an identity check per agent (M1 + M2 follow-up).
- **Per-member usage meters** (SPEC §6): M5, with members.
- **Per-account `ENABLE_CLAUDEAI_MCP_SERVERS=false`, claude.ai connector labelling and the
  per-account gateway opt-out** (SPEC §7): M2 follow-up once M1's Claude driver lands (they
  are spawn flags and settings); tracked in docs/MCP.md.
