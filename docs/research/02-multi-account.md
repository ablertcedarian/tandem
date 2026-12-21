# 02 — Multiple subscriptions per harness without repeated logins

Status: research, 2026-12-03. Inputs: T3 Code at `/home/user/ref/t3code` (shallow clone, HEAD `7b7ca65f`),
the Claude Code 2.1.332 binary (`/home/user/.local/bin/claude` → `/home/user/.local/share/claude/versions/2.1.332`,
a Bun single-file executable whose bundled JS was searched as text), Codex 0.166.0
(`~/.codex/packages/standalone/releases/0.166.0-x86_64-unknown-linux-musl/bin/codex`), the layout of `~/.claude`
(names only), T3 GitHub issues, and sandboxed experiments under
`/tmp/claude-1001/.../scratchpad/exp` (throwaway config dirs with no credentials).

No credential values were read or copied. Where this doc lists the contents of a credential file it gives
**JSON key names only**.

Paths in the form `apps/...` / `packages/...` / `docs/...` are relative to `/home/user/ref/t3code`.
"CC" means the Claude Code CLI. "Binary" citations are to strings in the CC 2.1.332 bundle. Minified function
names (`wje`, `I6`, `Zc`, …) are given so the next person can find the code again. They change with each release.

---

## TL;DR

1. **Claude Code keeps everything account-scoped in two places**: the *secure storage*
   (`<dir>/.credentials.json` on Linux, a Keychain item on macOS) and the *global config*
   (`.claude.json`). Secure storage holds the claude.ai OAuth pair **and every MCP OAuth token** (`mcpOAuth`).
   `.claude.json` holds `oauthAccount` (the cached profile), usage/feature caches, user-scope `mcpServers` and
   the per-project map. Everything else in the config dir (transcripts, file-history, skills, plugins,
   settings, todos, plans) has no account in it.
2. **A Claude "shadow home" works.** Tested on 2.1.332: a `CLAUDE_CONFIG_DIR` whose `projects/`, `skills/` and
   `settings.json` are symlinks into a shared dir loads the shared skills and settings, and writes transcripts
   through the link. A **second** shadow home then `--resume`d that session by id (it got past the session
   lookup to the auth check; an unknown id fails with "No conversation found"). So a thread can move to another
   subscription and resume natively instead of getting T3's lossy "portable handoff".
3. **Cost of a cross-account resume:** CC refuses to reuse thinking blocks signed by another organization. It drops
   them, re-reads the session, and the prompt cache is cold (binary: "Claude's earlier thinking was written while
   you were signed in to another organization…"). Two personal subscriptions are two orgs. The resume works but
   the first turn after a switch is slow and expensive. The UI should say so.
4. **MCP sign-ins repeat today** because CC keys `mcpOAuth` inside each account's secure storage. Codex keeps
   them in the keyring or in `CODEX_HOME/.credentials.json`, and T3 lets every agent keep its own credential
   (`apps/server/src/mcpApps/McpSignIn.ts:19-22`). Fix: **a broker inside tandemd** handles MCP OAuth once per
   upstream server, keeps the tokens in tandemd's own secret store, and gives every harness/account a loopback
   streamable-HTTP endpoint (or a stdio shim for ACP) with a per-session bearer token. Result: one sign-in per
   server, for N accounts × M harnesses.
5. **claude.ai connectors do not transfer.** CC lists them from `api.anthropic.com/v1/mcp_servers` with the
   account's own OAuth token (it needs the `user:mcp_servers` scope), and calls them through
   `mcp-proxy.anthropic.com/v1/mcp/{server_id}`. They belong to that claude.ai account. Most directory
   connectors are public remote MCP servers, so the broker should point at the vendor URL directly. Do not reuse
   CC's OAuth token outside CC.

---

## Part A — What Claude Code stores, and where

### A.1 How the config dir resolves

| Thing | Unset `CLAUDE_CONFIG_DIR` | `CLAUDE_CONFIG_DIR=D` | Evidence |
|---|---|---|---|
| Config dir ("rt()") | `~/.claude` | `D`, made absolute with `path.resolve` (no realpath) | binary fn `RIn` (resolves CLAUDE_CONFIG_DIR with `vIn`=`resolve`); "the configuration home (CLAUDE_CONFIG_DIR) is not an absolute path"; "CLAUDE_CONFIG_DIR is set but empty" |
| Global config `.claude.json` | `~/.claude.json` (**outside** `~/.claude`) | `D/.claude.json` | binary: `ms(e){return{globalConfig:vt(e\|\|us(),".claude.json"),userSettings:vt(e\|\|vt(us(),".claude"),"settings.json")}}` and `k(n\|\|e.user.home,".claude.json")` |
| Secure-storage dir ("I6()") | config dir | config dir, **unless** `CLAUDE_SECURESTORAGE_CONFIG_DIR` is set | binary: `function I6(){let t=process.env.CLAUDE_SECURESTORAGE_CONFIG_DIR;if(t!==void 0)return(t\|\|M(R(),".claude")).normalize("NFC");return rt()}` |
| Linux credentials file | `~/.claude/.credentials.json` | `D/.credentials.json` | binary: `function f(){let e=I6(),r=".credentials.json";return{storageDir:e,storagePath:z(e,".credentials.json")}}`, chmod 600, "Warning: Storing credentials in plaintext." |
| macOS Keychain item | service `Claude Code-credentials`, account `$USER` | service `Claude Code-credentials-<sha256(D, NFC)[0:8]>` | see A.2 |

The per-dir state that CC itself classes as "machine/host" config is listed in one array in the binary:
`.claude.json, .claude.json.backup, .credentials.json, projects, sessions, todos, shell-snapshots, statsig,
file-history, history.jsonl, ide, logs, backups, .session_ingress_token, policy-limits.json, remote-settings.json,
hfi-auth.json, daemon, jobs, teams, usage-data, shares, state, uploads, feedback, plans, telemetry, debug, traces,
cache, mcp-discovery-cache, mcp-needs-auth-cache.json, gh-pr-status-cache.json, tasks, local, session-env,
bridge-spawn, active-time.json, server-sessions.json, image-cache, paste-cache, file-transfers, mcp-skill-archives,
stats-cache.json, server.lock, chrome, downloads, remote, remote-control, scratch, storage-v2, …`. A second set,
`settings.json, settings.local.json, claude.md` (+ `hooks/`), is the user-authored config (binary `z_`/`X_` near
`.host-config-snapshot-`). Use this list as the starting point for classification.

### A.2 macOS Keychain service naming (exact)

From the binary (fn `wje`, `Mre`):

```js
function wje(t=""){
  let e=process.env.CLAUDE_SECURESTORAGE_CONFIG_DIR,
      n = e!==void 0 ? !e : !process.env.CLAUDE_CONFIG_DIR,   // "use the legacy name?"
      o = e!==void 0 ? e.normalize("NFC") : rt(),             // dir that gets hashed
      r = n ? "" : `-${sha256(o).hex().substring(0,8)}`;
  return `Claude Code${OAUTH_FILE_SUFFIX}${t}${r}`;           // t = "-credentials"
}
// account: process.env.USER || os.userInfo().username, must match /^[a-zA-Z0-9._-]+$/ else "claude-code-user"
// read:  security find-generic-password -a <account> -w -s <service>
```

- `OAUTH_FILE_SUFFIX` is `""` in prod, and `-staging-oauth` / `-local-oauth` / `-custom-oauth` for other
  environments (binary `uX`, `RD()`). The prod item for a custom dir is therefore
  `Claude Code-credentials-<8 hex>`.
- The hash covers the **literal absolute path string** (NFC), not its realpath. Moving a shadow home, or
  reaching it through a different symlinked spelling, gives a different Keychain item, and the account looks
  signed out. T3 hit this in two ways:
  - The comment at `apps/server/src/provider/Drivers/ClaudeHome.ts:148-151`: "Only the key uses the real path:
    the spawn keeps the literal path, which names the Keychain login."
  - Issue **#29674**: setting the home explicitly to `~/.claude` (the default) still sets `CLAUDE_CONFIG_DIR`. That
    switches to the hashed item, which held an old API-key login: "Credit balance is too low".
- **Never change `HOME` to isolate accounts on macOS.** It hides the login Keychain
  (`ClaudeHome.ts:43-44`; `docs/user/providers-claude.md:14`).
- The Keychain cannot be read from an SSH session on macOS (T3 **#17936**), so a Mac daemon has to run in the GUI
  login session.
- When the blob gets too big for one Keychain item (many MCP tokens), CC spills it into AES-GCM-encrypted
  "overflow" slots (binary fn `pzo`: `` `${t}-overflow-${e}` ``, `keychainOverflow`). This is one more reason to
  keep MCP tokens out of CC's storage (Part D).
- There is an undocumented `CLAUDE_SECURESTORAGE_CONFIG_DIR` that moves **only** secure storage
  (credentials + `mcpOAuth`), keeping config elsewhere. CC passes it through to children (binary env allowlists).
  It is internal and could change. Tandem should not depend on it (see C.6 for why it doesn't help anyway).

### A.3 Secure storage contents (key names only)

From `/home/user/.claude/.credentials.json` (values not read):

```
claudeAiOauth: { accessToken, refreshToken, expiresAt, refreshTokenExpiresAt, scopes[],
                 subscriptionType, subscriptionTypeSource, rateLimitTier, accountUuid, organizationUuid }
mcpOAuth: { "<serverName>|<16 hex>": { serverName, serverUrl, accessToken, [refreshToken], [expiresAt],
                                       discoveryState{ authServerMetadataUrl, authorizationServerUrl,
                                                       resourceMetadataUrl, oauthMetadataFound,
                                                       tokenlessRejectedAt, [registrationNotOfferedAt] },
                                       [clientId], [redirectUri], [issuer] } }
```

The binary also names these sibling top-level sections of the same store: `designOauth`, `chatHistoryOauth`,
`cloudSessionsOauth`, `mcpOAuthClientConfig` (client id/secret per server), `pluginSecrets`, `mcpXaaIdp` /
`mcpXaaIdpConfig` (enterprise Cross-App-Access IdP token).

**MCP OAuth key format** (binary fn `Zc`):

```js
function Zc(name, cfg){
  const h = sha256(JSON.stringify({type: cfg.type, url: cfg.url, headers: cfg.headers || {}})).hex().substring(0,16);
  return `${name}|${h}`;
}
```

So within **one** secure storage, a token is shared by every config that has the same name + type + url +
headers. Plugin-provided servers get names like `plugin:sentry:sentry|<hash>` (seen on disk). There is **no
cross-account sharing**: the token lives in that account's `.credentials.json`/Keychain item. That is the root
cause of "sign in to Linear again for account B".

Writes to secure storage are serialized across processes with a lockfile in the storage dir. Binary:
`var D=".storage-write",jWr=".storage-write.lock"`, proper-lockfile with `stale:15000`, 10 retries, and the
message "[secureStorage] write lock compromised". The lock is per storage dir, so **per account**.

### A.4 `.claude.json` (global config) — account-scoped bits

Top-level keys on this box (values not read): `oauthAccount` (`accountUuid, emailAddress, organizationUuid,
organizationName, billingType, planDisplayName, seatTier, userRateLimitTier, organizationRateLimitTier,
subscriptionCreatedAt, profileFetchedAt, …`), `userID`, `machineID`, `cachedGrowthBookFeatures`,
`cachedFeatureFlags`, `modelAccessCache`, `orgModelDefaultCache`, `metricsStatusCacheByPrincipal`,
`passesEligibilityCache`, `claudeAiMcpEverConnected`, `cachedExtraUsageDisabledReason`, … plus `mcpServers`
(user scope) and `projects`. Each project entry has: `allowedTools, mcpServers (local scope),
enabledMcpjsonServers, disabledMcpjsonServers, hasTrustDialogAccepted, hasClaudeMdExternalIncludes*,
mcpContextUris`.

- Many of these caches are **account/org-scoped**. T3 **#39770**: a usage cache left from account A in B's
  config made B show A's weekly quota. **`.claude.json` must not be shared between accounts.**
- CC already handles concurrent writers to `.claude.json` from several processes of the *same* account:
  `saveConfigWithLock`, re-read-merge, stale-write detection, and "refusing to write to avoid wiping
  ~/.claude.json. See GH #3117" (`tengu_config_auth_loss_prevented`, `tengu_config_lock_contention`). Tandem
  should **not** edit it while CC is running.

### A.5 Account-free state (safe to share)

Observed in `/home/user/.claude` (names only):

| Entry | What it is | Keyed by |
|---|---|---|
| `projects/<cwd-slug>/<sessionId>.jsonl`, `projects/<slug>/<sessionId>/` (subagent/tool output), `projects/<slug>/memory/` | transcripts, auto-memory | cwd slug (non-alnum → `-`), session UUID |
| `file-history/<sessionId>/` | checkpoints for rewind | session UUID |
| `session-env/<sessionId>/` | per-session env from hooks | session UUID |
| `todos/`, `tasks/`, `plans/`, `agent-memory/` | session/agent artifacts | session/agent |
| `skills/`, `agents/`, `commands/`, `output-styles/`, `CLAUDE.md`, `settings.json`, `keybindings.json` | user-authored config | — |
| `plugins/` (`installed_plugins.json`, `known_marketplaces.json`, `marketplaces/`, `cache/`) | plugin installs | — |
| `shell-snapshots/`, `history.jsonl` | shell env snapshots, prompt history | per process / global |

**Must stay private** (account/org/process-bound): `.claude.json*`, `backups/`, `.credentials.json`,
`.storage-write*`, `.device-keys`, `policy-limits.json*` and `remote-settings.json*` (org-managed policy and
settings, each with `.signature.json`), `statsig/`, `cache/`, `mcp-needs-auth-cache.json`,
`mcp-discovery-cache`, `state/` (`mcp-discover-verdicts.json`), `sessions/` (live-process registry
`<pid>.json` + `<pid>.<hash>.key`), `remote/`, `bridge-spawn/`, `daemon/`, `jobs/`, `server.lock`, `telemetry/`,
`stats-cache.json`, `usage-data/`, `ide/`, `downloads/`.

### A.6 Other auth inputs to know about (and scrub)

- `CLAUDE_CODE_OAUTH_TOKEN` (from `claude setup-token`, about 1 year) **overrides the config dir's login without
  telling you**. T3 **#46070**: one exported token made every instance run on account A. CC builds an
  in-memory credential `{accessToken, refreshToken:null, expiresAt:null, scopes: CLAUDE_CODE_OAUTH_SCOPES ??
  ["user:inference"]}` (binary fn `Rp`/`WC`). Inference-only scope means no profile, no usage (T3 **#24114**)
  and no claude.ai connectors. Variants: `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR`,
  `CLAUDE_CODE_OAUTH_REFRESH_TOKEN`.
- `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `apiKeyHelper`, `ANTHROPIC_PROFILE` + `ANTHROPIC_CONFIG_DIR`
  (Console/`ant` profiles; binary: "ANTHROPIC_PROFILE is set, so Claude Code won't use a Claude account
  sign-in"), and workload-identity-federation variables.
- Host-session variables that make a spawned CC join the parent session (`CLAUDECODE`,
  `CLAUDE_CODE_SESSION_ID`, `CLAUDE_CODE_MESSAGING_SOCKET`, …): T3 deletes them
  (`ClaudeHome.ts:50-64,76`). This sandbox's own env has more of them (`CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH`,
  `CLAUDE_CODE_ORGANIZATION_UUID`, `CLAUDE_CODE_ACCOUNT_UUID`, `ANTHROPIC_BASE_URL`, …). **tandemd must start
  each harness from an allowlisted env, not from its inherited env.**
- `/etc/claude-code/managed-mcp.json` (macOS: `/Library/Application Support/ClaudeCode/managed-mcp.json`)
  excludes all other MCP config and forbids `--strict-mcp-config` (`ClaudeHome.ts:93-105`).

---

## Part B — How T3 does it (and what broke)

### B.1 Claude: one `CLAUDE_CONFIG_DIR` per instance, nothing shared

- `resolveClaudeHomePath` / `makeClaudeEnvironment` (`apps/server/src/provider/Drivers/ClaudeHome.ts:16-46`):
  an empty `homePath` means inherit. Otherwise it sets `CLAUDE_CONFIG_DIR` and never `HOME`.
- Continuation key = `claude:home:<realpath(home)>` (`ClaudeHome.ts:142-155`). Two instances can resume each
  other's threads only if they resolve to the *same* home, which means the same login.
  `decideProviderSessionTransition` (`apps/server/src/orchestration-v2/ProviderSessionTransitionPolicy.ts:43-51`)
  otherwise picks `create_with_handoff`: a budgeted text replay, default 16k tokens, with "Reasoning traces, raw
  tool-call state, and attachments are not copied" (`docs/user/portable-handoffs.md`).
- User docs say so: "Existing threads can only switch between Claude instances sharing the same config
  directory." (`docs/user/providers-claude.md:16`).
- The status/capability probe runs a full SDK session with `mcpServers:{}`, `strictMcpConfig`,
  `ENABLE_CLAUDEAI_MCP_SERVERS=false`, hooks off and `persistSession:false`
  (`apps/server/src/provider/ClaudeProvider.ts:260-296`).

### B.2 Codex: "shadow homes" (auth overlay)

`apps/server/src/provider/Drivers/CodexHomeLayout.ts`:

- Two modes: `direct`, or `authOverlay` (shared `homePath` + private `shadowHomePath`). The continuation key is
  the **shared** home (`:56-80`), so accounts that share a home can continue each other's threads.
- Private entries: `auth.json`, `auth.lock`, `models_cache.json`, `models_cache.<originator>.json` (`:32-40`).
  Shadow-local: `log, memories, tmp, .DS_Store` (`:42`).
- **Everything else in the shared home is symlinked by default**, plus a list of known dirs that are created
  ahead of time (`:18-30`, `:410-456`). Lock dirs that guard shared state (`mcp-oauth-locks`,
  `thread-writer-locks`) are swapped to shared links, except when a live thread lock exists (`:44-49,265-289`).
- Bundled marketplace override: `-c marketplaces.openai-bundled.source=<shadow>/.tmp/...` (`:85-96`).
- `auth.json` in the shadow must be a real file. A symlink there is an error (`:376-398`).
- Shadow accounts need file auth storage (`cli_auth_credentials_store`), because the keyring entry is per
  CODEX_HOME (`docs/user/providers-codex.md:37`).
- Codex MCP OAuth tokens (keyring service `Codex MCP Credentials`, file fallback `.credentials.json` — both
  strings are in the Codex 0.166 binary) are **not** private, so a shadow home ends up sharing MCP sign-ins with
  the main home. The keyring is per user and the file is symlinked. This is by accident, not by design.

Problems T3 hit with this design (all open unless noted):

| Issue | What happened | Lesson for tandem |
|---|---|---|
| #5817 | A new Codex release created `queue_1.sqlite` in both homes, materialization refused a regular file, and the provider was disabled | Default-private allowlist; never disable a provider over layout drift |
| #26811 | Codex rewrites `config.toml` / `cloud-config-bundle-cache.json` by temp+rename, which **replaces the symlink with a real file**; the next check disabled the provider | Symlink **directories**, not files; repair, don't fail |
| #24486 | Shared `state_5.sqlite` base via symlink, but SQLite derives `-wal`/`-shm` from the *link path*, so each shadow had its own WAL and the DB was corrupted | Never symlink SQLite files. Codex has `CODEX_SQLITE_HOME`/`sqlite_home` (in the 0.166 binary): point every account at one real dir |
| #8578 | `auth*.json` look-alikes in the shared home got linked into shadows | Classify credential-looking names as private |
| #14325 | Symlinks need Developer Mode on Windows | (Mac/Linux only for us; note for later) |
| #23720 (closed) | `codex login` as another account wasn't picked up by the shared long-lived app-server | One harness process per account; restart on credential change |

### B.3 Antigravity: private `GEMINI_HOME` per instance, links back to `~/.gemini`

`apps/server/src/provider/antigravityAuthSupport.ts`:

- Profile dir `stateDir/providers/antigravity/<sha256(instanceId)>` (`:184-196`).
- Forces file token storage and **fakes `SSH_CONNECTION`**, because the 1.5 CLI keeps every profile's Google
  sign-in in *one* OS keyring entry otherwise (`:226-235`). T3 **#41973**: CLI 1.5.16 broke this isolation.
  Harness keyring behavior changes between versions, so **after login, check that the reported identity is the
  expected account.**
- Links the user's skills dirs and `GEMINI.md`, `config/skills.json`, `config/mcp_config.json` from `~/.gemini`,
  and replaces 0-byte placeholder files the CLI creates (`:310-389`). On Windows it copies them, with a manifest
  so a file the profile edited is not overwritten (`:391-443`).
- T3 **#43886** (closed): reuse the existing login for the *default* instance, and isolate only extra accounts.
  Tandem should copy this UX.

### B.4 Credentials and auth service

- `ProviderCredentialStore.make(driver, bindingId)` → secret name
  `provider-auth-<sha256(len:driver ‖ driver ‖ bindingId)>` (`apps/server/src/provider/ProviderCredentialStore.ts:7-22`).
- `ServerSecretStore`: one `<name>.bin` per secret in a 0700 dir, written temp + `chmod 600` + rename
  (`apps/server/src/auth/ServerSecretStore.ts:174-235,273-278`).
- `ProviderAuthService` (`apps/server/src/provider/ProviderAuthService.ts`):
  - A credential change stops every live session of every instance that shares the same `credentialBinding`
    (`stopSessions`, ~`:96-190`).
  - It refuses a second concurrent credential change on a shared binding (`checkSharedBinding`, ~`:192-218`).
  - A process-wide semaphore serializes changes.
- Managed Codex sign-in (`CodexChatGptAuth.ts`, `CodexManagedTokenBroker.ts`, `CodexManagedRuntime.ts:26-27`):
  T3 holds the ChatGPT tokens. Codex fetches them through
  `model_providers.openai_token_sharing.auth={command=…}`, a command that talks to a private 0700 Unix socket
  (`CodexManagedTokenBroker.ts:1-90`). Token-expiry bugs followed: **#45656** (400 at each hourly expiry),
  **#33701**, **#43201** (closed). Codex app-server also has an "external auth" mode (`account/login/start` with
  `chatgptAuthTokens` + server request `account/chatgptAuthTokens/refresh`;
  `packages/effect-codex-app-server/src/_generated/schema.gen.ts:1476`, `meta.gen.ts:125`).
- Token refresh race (**#40466**): short-lived capability-probe sessions that were aborted mid-refresh. The
  rotated refresh token never reached `.credentials.json`, the next process refreshed with a dead token, and CC
  wiped the login (empty tokens, `expiresAt: 0`). It happened about every 8 h on idle profiles. **Never abort a
  CC process that might be refreshing; never run disposable probes near `expiresAt`.**

### B.5 MCP configuration and sign-in in T3

- MCP servers are defined once in T3 settings (`mcpServers` + `projectSettingsOverrides[*].mcpServers`).
  - Sensitive env/header/OAuth-client-secret values live in the secret store under
    `mcp-<env|project-b64>-<b64 server>-<env|header|oauth>-<b64 var>`, and go over the wire as
    `{value:"", valueRedacted:true}` (`apps/server/src/mcpServerSecrets.ts:1-35,170-185,293-309`).
- They are then written into **each harness's native config**:
  - Codex: `mcp_servers.<name>` = `{command,args,env}` or `{url, http_headers, oauth:{client_id, client_secret}}`
    (`apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts:1832-1862`).
  - T3's own tool server: `{url, http_headers:{Authorization}}` (`:1771-1825`).
  - Claude: SDK `mcpServers` (`ClaudeAdapterV2.ts` ~`:2796,2971`).
- **The OAuth token stays inside each agent**:
  - `McpSignIn` "Signs an agent's MCP server in through the session that reported it needs one. Agents keep the
    credential themselves" (`apps/server/src/mcpApps/McpSignIn.ts:19-22`).
  - Claude flow: control request `mcp_authenticate` → `authUrl`; the user pastes the final redirect URL →
    `mcp_oauth_callback_url` (`ClaudeAdapterV2.ts:2212-2238`).
  - Codex: `mcpServer/oauth/login` + notification `mcpServer/oauthLogin/completed`
    (`CodexAdapterV2.ts:9782,5714`).
  - claude.ai connectors (`scope === "claudeai"`) are deliberately left out of sign-in notices
    (`ClaudeAdapterV2.ts:9624`).
- Consequences:
  - Sign-in repeats per account × harness.
  - **#47413**: OAuth MCP servers are silently dropped for Cursor/OpenCode/ACP agents, because only the Claude
    and Codex adapters implement `mcpSignIn`.
  - **#42868**: sign-in fails once the agent session that asked for it has ended, because the flow is tied to a
    live session.
  - **#40785**: sign-in notices flood the thread.
- T3 also runs its **own** streamable-HTTP MCP server for T3 tools, with a per-session bearer token
  (`packages/provider-core/src/server/mcpSession.ts:49-56` `McpProviderSessionConfig.endpoint/authorizationHeader`;
  `apps/server/src/mcp/McpHttpServer.ts`). For ACP it has a stdio⇄HTTP bridge, because "ACP mandates stdio MCP
  support; HTTP/SSE support varies" (`apps/server/src/mcp/AcpMcpStdioBridge.ts:1-20`). **This is the transport
  half of the broker we want, already proven.** T3 just never put upstream OAuth behind it.

---

## Part C — Design: Claude shadow homes in tandemd

### C.1 Layout

```
~/.claude/                                 ← SHARED STORE (the user's real home; account 0 uses it directly)
~/.local/state/tandem/claude/<acct>/       ← shadow home for each extra account (CLAUDE_CONFIG_DIR)
    .claude.json            private (real file; CC creates it)
    .credentials.json       private (Linux) | Keychain "Claude Code-credentials-<sha8(path)>" (macOS)
    projects  -> ~/.claude/projects        shared dir link
    file-history -> ~/.claude/file-history
    session-env -> …, todos -> …, tasks -> …, plans -> …, agent-memory -> …
    skills -> …, agents -> …, commands -> …, output-styles -> …, plugins -> …
    settings.json -> ~/.claude/settings.json    shared FILE link (read path only; see C.4)
    CLAUDE.md -> ~/.claude/CLAUDE.md            shared FILE link
    (everything else: private, created by CC)
```

- **Account 0** is the user's existing login. Run it with `CLAUDE_CONFIG_DIR` **unset**, and never set to
  `~/.claude` (#29674). Its global config stays `~/.claude.json`, and a plain `claude` in the user's terminal
  sees the same transcripts.
- Extra accounts get a shadow home at a **stable absolute path**. Pass exactly that string to every spawn and
  every `claude auth login`. Never pass a symlinked spelling: on macOS the Keychain item name depends on it.
- `shadow-home` paths must stay short and NFC (they get hashed).

### C.2 Verified behavior (2.1.332, sandbox, no credentials)

Run from `exp/work`, `env -i PATH=… HOME=<tmp> CLAUDE_CONFIG_DIR=<shadow> claude -p --output-format stream-json --verbose`:

| Test | Result |
|---|---|
| `skills/` symlinked to shared dir containing `hello-shared/SKILL.md` | `init.skills` and `slash_commands` include `hello-shared` |
| `settings.json` symlinked, containing `"model":"sonnet"`, `permissions.deny:["WebSearch"]` | `init.model = claude-sonnet-5-5`, `WebSearch` missing from `init.tools` |
| `projects/` symlinked | transcript `…/projects/<slug>/<id>.jsonl` and `memory/` created in the **shared** dir; link intact |
| Second shadow home `--resume <id from first home>` | session found (failed later only with "Not logged in"); a random id gives "No conversation found with session ID" |
| `plugins/` symlinked, `claude plugin list` / `marketplace list` | works, link kept (install/update not yet tested; see C.4) |
| Links after runs | all remained symlinks; CC created private `.claude.json`, `backups/`, `sessions/`, `plugins/` (when not linked) |

Not tested (needs two real subscriptions): a full turn after a cross-account resume. The binary strongly
suggests it works with thinking stripped (A.4 / TL;DR 3).

### C.3 Materialization algorithm (Rust)

```rust
// Default-PRIVATE allowlist (the reverse of T3's Codex default-shared, which broke in #5817/#8578).
const SHARED_DIRS:  &[&str] = &["projects","file-history","session-env","todos","tasks","plans",
                                "agent-memory","skills","agents","commands","output-styles","plugins"];
const SHARED_FILES: &[&str] = &["settings.json","CLAUDE.md","keybindings.json"];

fn materialize(shared: &Path, shadow: &Path) -> Result<Report> {
    assert!(shadow.is_absolute() && shadow != shared && !shadow.starts_with(shared));
    mkdir_p(shadow, 0o700);
    for d in SHARED_DIRS { mkdir_p(shared.join(d), 0o700); ensure_link(shadow.join(d), shared.join(d))?; }
    for f in SHARED_FILES { if shared.join(f).exists() { ensure_link(shadow.join(f), shared.join(f))?; } }
    // Never touch: .claude.json, .credentials.json, policy-limits*, remote-settings*, sessions/, state/, cache/ …
    Ok(report)
}
// ensure_link: missing → symlink; correct link → noop; wrong link → replace;
// real DIR where a link belongs (CC created it before we linked) → if empty, rmdir+link; else MERGE: move
// entries into shared (rename(2), skip name collisions → keep both, log) then link. Never disable the account.
// real FILE where a file link belongs (CC/editor did temp+rename, cf. T3 #26811) → if identical, relink; else
// keep newer as shared copy, back up the other to <shadow>/.tandem-conflicts/, relink, raise a UI notice.
```

Run it before every spawn (cheap: about 15 `lstat`s), and from an inotify/FSEvents watch on the shadow root.

### C.4 Symlink pitfalls specific to CC (from the binary)

- **CC refuses to write settings through a symlink.**
  - The writer throws on a symlink. The fallback that would allow it (`nd()`) returns `false` in 2.1.332.
    Binary: `` async function To(e,n,o){try{await rF(e,n,o)}catch(g){if(!(g instanceof R_)||!await nd(e))throw g;
    … `Writing settings through symlinked path ${e}` …} `` plus the message "/settings.json is a symlink, update
    the target file instead."
  - Effect: in a shadow home, "always allow" rules or `/config` changes that target **user** settings fail. Most
    permission writes go to project `.claude/settings.local.json`, which is unaffected.
  - Tandem: own the write path. The UI edits `~/.claude/settings.json` directly. Optionally also pass
    tandem-managed policy via `--settings <file>` (the flag layer) instead of relying on links.
- Project-level **symlinked `settings.local.json` is skipped** when CC copies it into worktrees
  ("Skipping symlinked settings.local.json").
- `installed_plugins.json` / `plugin-directory-bindings.json` must be **plain files, not links**, and **hard links
  are refused too** ("in-place write refused: the target has other names (a hard link)"). Link the whole
  `plugins/` **directory**; never link files inside it. Plugin `installPath`s are absolute, so test
  install/update from a shadow home before shipping. If CC starts rejecting a linked `plugins/`, fall back to
  "plugins private per account, synced by tandem from the shared `known_marketplaces.json` +
  `installed_plugins.json`".
- Inside a plugin, symlinked `skills/<name>/SKILL.md` is not counted (binary message about plugin layout). Not
  an issue for directory-level links.
- CC records folder identity for skills/commands/agents roots, and warns if "a symbolic link or another directory
  now stands at it". Create links **before** the first spawn, and never swap a link target under a live process.

### C.5 Risks and how tandem handles them

1. **Token refresh races.**
   - Each account has its own secure storage, and CC's `.storage-write.lock` serializes refreshes between that
     account's processes. Sharing across accounts is impossible by construction.
   - Rules:
     - (a) Never copy or symlink `.credentials.json` / Keychain items between homes. A copy is a fork of a
       rotating refresh token, and one side dies.
     - (b) Stop CC gracefully: close stdin / send the SDK interrupt, wait about 10 s, then SIGTERM. SIGKILL only
       as a last resort. This avoids #40466.
     - (c) No disposable "probe" sessions. Get identity/usage from a long-lived session's `init` + `get_usage`
       control request, or from `claude auth status` run at most every few minutes, never killed early.
     - (d) tandemd **does not read** CC credential files. It treats "Not logged in" / 401 events as the signal
       and offers re-login.
2. **Concurrent writers to `.claude.json`.** It is private per account, and CC's own lock covers several
   processes of one account. Tandem never writes it. Onboarding and trust are handled with flags: `-p`/SDK mode
   skips the trust dialog. Per-project MCP comes from the broker via `--mcp-config` + `--strict-mcp-config`, so
   `.claude.json` `mcpServers` and `.mcp.json` are not used for tandem sessions.
3. **Concurrent writers to a shared transcript.**
   - CC's guard against two processes resuming one session uses its `sessions/` registry, which is private per
     home and so blind across accounts.
   - tandemd holds the **single-writer lease per session id**: one live process per CC session, across all
     accounts. Fork with `--fork-session` when two people want to branch.
4. **Org-bound thinking and cold cache.**
   - Cross-account resume works but is not free.
   - UI: "Switching to <acct> re-reads this thread (~N tokens, no cache)". Offer "compact first".
   - Same-org switches (two seats in one Team/Enterprise org) keep thinking.
5. **macOS Keychain.**
   - Stable literal paths (A.2).
   - Run the daemon in the GUI session (not via SSH).
   - Expect a one-time "claude wants to use your confidential information" prompt per item after CC
     self-updates (new binary path).
   - Use CC's own `claude auth login` with `CLAUDE_CONFIG_DIR=<shadow>` to create items. Never write Keychain
     items ourselves.
6. **Env overrides.** Spawn from an allowlist. Always strip `CLAUDE_CODE_OAUTH_TOKEN*`, `ANTHROPIC_API_KEY`,
   `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_PROFILE`, `ANTHROPIC_CONFIG_DIR`, `CLAUDE_SECURESTORAGE_CONFIG_DIR`, and all
   `CLAUDECODE`/`CLAUDE_CODE_*SESSION*`/`*MESSAGING*`/`*HOST_AUTH*` variables, unless the account is
   *configured* to use one (#46070).
7. **Org-managed policy.** `policy-limits.json` / `remote-settings.json` are per account (org). They can disable
   MCP servers, cap effort and so on, so the same thread can behave differently after a switch. Show the
   effective policy for each account.
8. **Version drift.** CC adds config entries in many releases. The default-private allowlist means a new entry
   costs nothing (it is just per-account). Keep a small "known entries" test that runs `claude -p` in a sandbox
   on each CC upgrade and diffs the top-level names created.

### C.6 Alternatives considered

- **Single config dir + per-account `CLAUDE_SECURESTORAGE_CONFIG_DIR`** (undocumented). It shares
  `.claude.json`, so `oauthAccount` and the usage caches ping-pong between accounts (#39770). MCP tokens stay
  per account anyway (they live in secure storage). Rejected.
- **Single config dir + per-account `CLAUDE_CODE_OAUTH_TOKEN` via `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR`.**
  No refresh races (no refresh token) and everything else is shared, including `mcpOAuth`. But the token is
  `user:inference` only: no usage/limits (#24114), no profile, no claude.ai connectors, and background sessions
  ignore it ("CLAUDE_CODE_OAUTH_TOKEN wouldn't reach a background session…"). Keep it as an opt-in
  "headless token" account type (tandemd stores the token in its secret store and passes it through an fd, never
  argv/env).
- **Materialize on switch** instead of linking `projects/`: before resuming under account B, copy
  `projects/<slug>/<id>.jsonl` (+ the `<id>/` dir and `file-history/<id>/`) from A's home. Simpler semantics,
  but it duplicates history and needs a copy-back. Fall back to it if CC ever refuses linked `projects/`. (The
  Agent SDK's `sessionStore` / "transcript_mirror" frames are the official version of this. The binary says the
  flag is "SDK-internal", so it is not a stable interface for a Rust host.)

### C.7 Codex, for completeness

Same model, with T3's bugs fixed:

- Shadow `CODEX_HOME` per account with a private `auth.json`/`auth.lock`/`models_cache*.json`
  (`cli_auth_credentials_store="file"` for shadows).
- Directory links for `sessions`, `archived_sessions`, `skills`, `plugins`, `worktrees`, `shell_snapshots`,
  `memories?`, and the lock dirs.
- **`CODEX_SQLITE_HOME` = one real shared dir** for every account (no per-file SQLite links; #24486).
- One `codex app-server` process per account (#23720).
- `config.toml`: either a file link plus repair-on-drift (#26811), or better, generated per account by tandemd
  from one source.
- MCP for Codex comes from the broker (below), so Codex's own MCP OAuth store doesn't matter.

---

## Part D — Design: tandemd MCP broker ("one sign-in per server")

### D.1 Shape

```
                 tandemd
 ┌──────────────────────────────────────────────────────────────┐
 │ McpRegistry  (servers defined once: url | stdio cmd, oauth)  │
 │ OAuthClient  (PRM/ASM discovery, CIMD|DCR, PKCE, RFC 8707)   │
 │ SecretStore  (tokens; 0600 files / Keychain on Mac)          │
 │ Refresher    (single-flight per (server, principal))         │
 │ Downstream   127.0.0.1:<port>/mcp/<server>  (streamable HTTP)│◄─ Claude acct A, acct B (--mcp-config)
 │              unix:$XDG_RUNTIME_DIR/tandem/mcp.sock           │◄─ `tandemd mcp-bridge` (stdio) ◄─ ACP agents
 │ Sessions     per-harness-session bearer tokens, policy, audit│◄─ Codex acct A, acct B (-c mcp_servers.*)
 └───────────────┬──────────────────────────────────────────────┘
                 ▼  Authorization: Bearer <upstream token>
          upstream MCP servers (Linear, Sentry, Notion, GitHub, internal…)
```

### D.2 Upstream OAuth (done once, in the daemon)

Implement the MCP authorization spec as a client:

1. A `401` carries `WWW-Authenticate: Bearer resource_metadata=…`. Fetch Protected Resource Metadata (RFC 9728),
   then AS metadata (RFC 8414 / OIDC discovery).
2. Client identity, in order of preference:
   - (a) **Client ID Metadata Document**: host `https://<relay>/oauth/tandem-client.json` and use its URL as
     `client_id`. CC does the same with `https://claude.ai/oauth/claude-code-client-metadata` (binary `Pqo`;
     `MCP_OAUTH_CLIENT_METADATA_URL` override).
   - (b) Dynamic Client Registration (RFC 7591), cached per AS.
   - (c) A user-supplied client id/secret (same fields as T3's `oauth.clientId/clientSecret`).
3. Authorization Code + PKCE S256, `resource=<canonical server URL>` (RFC 8707), `state` = random + flow id.
4. **Redirect handling for a remote daemon** (the devbox has no browser):
   - Primary: `redirect_uri = https://<relay>/oauth/cb`. The relay forwards `{state, code}` to the daemon
     **through the E2E channel** (it never sees tokens; the code alone is useless without the PKCE verifier,
     which stays in tandemd).
   - Fallback: loopback `http://127.0.0.1:<port>/oauth/cb` when the browser is on the daemon's machine (local
     Mac).
   - Last resort: T3-style "paste the final redirect URL" (`McpSignIn.complete(callbackUrl)`), which works from
     the phone too.
5. Store `{access, refresh, expires_at, scope, as_issuer, client_id, resource}` in tandemd's secret store, keyed
   by `(principal, server_id)`. Principal = the tandem user, not the harness account.
6. Refresh: single-flight per key. **Persist the new pair before releasing the lock** (write temp → fsync →
   rename), and treat a failed persist as fatal for that token. This is the #40466 lesson, applied to us. On
   `invalid_grant`, mark the server "needs sign-in" and send **one** notice to the UI (dedup per server, not per
   thread; #40785). Sign-in does not depend on any agent session being alive (#42868).
7. Step-up: on a `403` with `WWW-Authenticate: … error="insufficient_scope", scope=…`, hold the request and ask
   the user to re-consent with the union of scopes.

### D.3 Downstream endpoint (what harnesses see)

- **Transport:** MCP streamable HTTP on `127.0.0.1` only (Claude and Codex don't support Unix-socket MCP). One
  path per upstream server: `POST/GET/DELETE /mcp/<server_slug>`.
  - Validate `Host` (`127.0.0.1:<port>`|`localhost:<port>`) and reject browser `Origin`s (DNS-rebinding defense,
    which the MCP spec requires).
  - Require `Authorization: Bearer <session token>`.
- **Session token:** 256-bit random, minted per harness process, bound to
  `{thread_id, harness, account_id, allowed_servers, expires_at}`, revoked when the process exits. Constant-time
  compare. Never logged. (Same idea as T3's `McpProviderSessionConfig.authorizationHeader`.)
- **Proxy mode:** default **1:1 session passthrough**: each downstream `Mcp-Session-Id` (minted by the broker)
  maps to its own upstream session.
  - Forward all JSON-RPC verbatim: tools, resources (incl. `ui://` MCP Apps documents), prompts, completion,
    `notifications/*`, progress, cancellation, server→client requests (sampling, elicitation, roots).
  - Forward SSE with `Last-Event-ID` resumption.
  - Rewrite only `Authorization`, `Mcp-Session-Id` and `MCP-Protocol-Version` (negotiate down to the minimum of
    both sides).
  - Optional pooled mode for stateless servers.
- **Stdio upstreams:** the broker can also own stdio servers. It spawns one per downstream session, with secrets
  injected from the secret store (so harness configs never contain secrets), and exposes them the same way.
- **Policy:** per-server tool allow/deny, read-only mode, and "share with guests" (default **off**). An invited
  guest's agent must not silently use the host's Linear identity. Audit log `{ts, thread, actor, account,
  server, tool, outcome}`.

### D.4 Wiring into each harness (wire formats)

Claude Code (CLI or SDK). `--mcp-config` accepts a JSON string or file. Use `--strict-mcp-config` unless
`managed-mcp.json` exists (`ClaudeHome.ts:93-105`):

```json
{"mcpServers":{
  "linear": {"type":"http","url":"http://127.0.0.1:47123/mcp/linear",
             "headers":{"Authorization":"Bearer tdm_s_3q…"}},
  "sentry": {"type":"http","url":"http://127.0.0.1:47123/mcp/sentry",
             "headers":{"Authorization":"Bearer tdm_s_3q…"}}
}}
```

- Pass it as a file in a 0700 temp dir or through `/dev/fd/N`, not as argv (argv is visible in `ps`).
- With an `Authorization` header present, CC does not start its own OAuth for that server (binary: `lre(e)`
  checks for an `authorization` header). So nothing lands in that account's `mcpOAuth`.
- Keep server names identical across accounts, so `mcp__linear__*` permission rules in the shared
  `settings.json` apply everywhere.
- Set `ENABLE_CLAUDEAI_MCP_SERVERS=false` when the broker provides the same service, so tools aren't
  duplicated. Make it per account.
- Verify: whether `--strict-mcp-config` also suppresses **plugin-provided** MCP servers.

Codex (`app-server`, per thread `config` or `-c`; Codex splits override keys on dots — `CodexAdapterV2.ts:1749`):

```toml
mcp_servers.linear.url = "http://127.0.0.1:47123/mcp/linear"
mcp_servers.linear.bearer_token_env_var = "TANDEM_MCP_TOKEN"   # token in the app-server env, not in config
mcp_servers.linear.tool_timeout_sec = 3900
```

(`bearer_token_env_var`, `env_http_headers`, `mcp_oauth_callback_port`/`_url` are all in the Codex 0.166
binary.) One app-server per account means one env per account. Mint a per-process token and scope per thread
with `http_headers` when threads share a process.

ACP agents (`session/new` → `mcpServers`). Use `http` when the agent advertises `mcpCapabilities.http`,
otherwise use stdio:

```json
{"name":"linear","type":"http","url":"http://127.0.0.1:47123/mcp/linear",
 "headers":[{"name":"Authorization","value":"Bearer tdm_s_…"}]}
{"name":"linear","command":"/usr/local/bin/tandemd","args":["mcp-bridge","--server","linear"],
 "env":[{"name":"TANDEM_MCP_SOCK","value":"/run/user/1001/tandem/mcp.sock"},
        {"name":"TANDEM_MCP_TOKEN_FD","value":"3"}]}
```

`mcp-bridge` is a tiny stdio⇄unix-socket relay. It forwards raw JSON-RPC lines, like
`AcpMcpStdioBridge.ts`. This closes T3 #47413 for every non-Claude/Codex agent.

### D.5 Control-plane messages (tandemd ⇄ clients, over SSH or relay)

```jsonc
// server → client (broadcast to the owner's devices; deduped per server)
{"t":"mcp.auth.required","server":"linear","flowId":"f_9a…","authorizationUrl":"https://linear.app/oauth/authorize?…",
 "redirect":"relay"|"loopback"|"paste","reason":"missing"|"expired"|"insufficient_scope","scopes":["read","write"]}
// client → server (paste fallback only; relay/loopback complete without this)
{"t":"mcp.auth.complete","flowId":"f_9a…","callbackUrl":"https://relay…/oauth/cb?code=…&state=…"}
// server → client
{"t":"mcp.auth.state","server":"linear","status":"connected"|"needs_auth"|"error","account":"alice@…","expiresAt":…}
```

Account login (Claude/Codex subscriptions) uses the same pattern. tandemd runs `claude auth login` (with
`CLAUDE_CONFIG_DIR=<shadow>`) or `codex login --device-auth` in a PTY, extracts the URL / user code, and shows
it on any device, including the phone. For the paste-code flow, the code goes back to the PTY. Afterwards,
check the identity (`claude auth status --json` → expected email/org), as in the Antigravity lesson.

### D.6 What does NOT transfer

| Thing | Why | Workaround |
|---|---|---|
| **claude.ai connectors** (directory + custom connectors added on claude.ai) | CC lists them via `${BASE_API_URL}/v1/mcp_servers?limit=1000`. It needs `user:mcp_servers` in that account's claude.ai token (binary: "[claudeai-mcp] Missing user:mcp_servers scope"), and calls them through `MCP_PROXY_URL=https://mcp-proxy.anthropic.com` + `/v1/mcp/{server_id}`. Their OAuth grant sits in Anthropic's backend, per claude.ai account. T3 skips them (`ClaudeAdapterV2.ts:9624`). | Most are public remote MCP servers (Linear, Notion, Sentry, Figma, Atlassian, …): register the vendor's MCP URL in the broker and sign in once. Anthropic-built connectors with no public endpoint cannot be reached. **Do not** call mcp-proxy with CC's OAuth token from tandemd (that uses CC's OAuth client outside CC, which is not a supported interface). |
| ChatGPT apps/connectors in Codex | Same: bound to the ChatGPT account | Same: vendor MCP URL through the broker |
| Org-admin connectors / `managed-mcp.json` | Policy belongs to the org/machine | Respect them. Don't strict-override when managed MCP exists |
| Enterprise XAA (`mcpXaaIdp`) | IdP-issued token in CC's store | Out of scope v1. The broker could act as an XAA client later |
| Thinking blocks, prompt cache | Signed/cached per org | Accept; warn (C.5.4) |
| Usage limits, model access, org policy | Per account | Show per account. Auto-pick "account with most 5-h headroom" (T3 #27318) |

---

## Recommendation for tandem

1. **Account model.** An `Account {id, harness, kind: subscription|api_key|headless_token|gateway, home:
   Default|Shadow(path), credential_binding}`.
   - Account 0 per harness reuses the existing login. Never set `CLAUDE_CONFIG_DIR`/`CODEX_HOME` for it.
   - Extra accounts get shadow homes under `~/.local/state/tandem/<harness>/<id>` (Linux) or
     `~/Library/Application Support/tandem/<harness>/<id>` (macOS), with stable literal absolute paths.
2. **Claude shadow home.**
   - Default-private.
   - Shared by **directory** link: `projects, file-history, session-env, todos, tasks, plans, agent-memory,
     skills, agents, commands, output-styles, plugins`.
   - Shared by file link: `settings.json, CLAUDE.md, keybindings.json`.
   - Private: `.claude.json`, credentials/Keychain, policy, caches, `sessions/`.
   - Materialize before every spawn. Repair drift, never disable.
   - Continuation key = `claude:shared:<realpath(~/.claude)>`, so a thread can move to any Claude account and
     resume natively.
   - tandemd holds the single-writer lease per session id.
3. **Codex shadow home** (T3 pattern, fixed): private `auth.json`/`auth.lock`/`models_cache*`; directory links
   only; one shared `CODEX_SQLITE_HOME`; one app-server per account; generated `config.toml`.
4. **Spawn hygiene.**
   - Allowlisted env.
   - Strip every override listed in C.5.6.
   - Pass secrets through fds or 0600 temp files, never argv.
   - Stop gracefully; never SIGKILL during a turn.
   - No disposable probe sessions.
5. **MCP broker in tandemd from day one.**
   - Servers are defined once.
   - OAuth is done once per server (CIMD → DCR → manual client).
   - Redirect through the relay over E2E, with loopback and paste fallbacks.
   - Tokens in tandemd's secret store with persist-before-use refresh.
   - Exposed as loopback streamable HTTP (+ stdio bridge for ACP), with per-session bearer tokens, Host/Origin
     checks, per-server policy, and guests off by default.
   - Claude via `--mcp-config` + `--strict-mcp-config` (unless managed MCP exists). Codex via `mcp_servers.*` +
     `bearer_token_env_var`. ACP via `session/new`.
   - Result: N accounts × M harnesses → **one sign-in per upstream server**, done from any device.
6. **Connectors.** Show claude.ai connectors as "account-bound" in the UI. Offer "add <vendor> via tandem"
   using the vendor's public MCP URL. Per account, set `ENABLE_CLAUDEAI_MCP_SERVERS=false` when the broker
   covers the same services.
7. **Switch UX.** "Continue on account B" = native resume, plus a warning about re-reading the thread with a
   cold cache. Offer compact-then-switch. Show B's usage headroom and effective org policy.
8. **Tests to automate** (CI on each CC/Codex bump):
   - Sandbox `claude -p` with linked dirs: skills/settings visible, transcript written through the link, resume
     from a second home.
   - Diff the top-level entries CC creates.
   - Plugin install from a shadow home.
   - Codex shadow + shared `CODEX_SQLITE_HOME` under two concurrent app-servers.
   - Broker conformance against the MCP spec's auth test servers.
9. **Open verifications before relying on them:**
   - (a) A real cross-account turn (two subscriptions), measuring the cost of the re-read.
   - (b) Plugin install/update through a linked `plugins/`.
   - (c) Whether `--strict-mcp-config` drops plugin MCP servers.
   - (d) That CC never starts OAuth for header-authenticated HTTP servers that return 401 (the broker should
     return 401 only for a bad session token, and then the harness must not try OAuth discovery; serve no PRM
     on the downstream endpoint).
   - (e) macOS: the Keychain item name for a shadow path matches `Claude Code-credentials-<sha256(path)[:8]>`.
