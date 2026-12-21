# 03 — Codex app-server and ACP protocols for Rust drivers

Status: research, 2026-12-03. Audience: whoever implements `tandemd`'s Codex driver and generic ACP driver in Rust.

Sources read:
- T3 Code at `/home/user/ref/t3code` (shallow clone, HEAD `7b7ca65f`). Paths below are relative to it unless absolute.
- The local Codex binary, `codex-cli 0.166.0` (`/home/user/.local/bin/codex`). The newest upstream release is `rust-v0.173.0` (2026-12-02). T3's code already branches on behaviour from 0.171.
- The authoritative schema, generated from the local binary:
  - `/tmp/claude-1001/tandem-codex-schema/stable`: `codex app-server generate-json-schema --out …`
  - `/tmp/claude-1001/tandem-codex-schema/experimental`: the same command with `--experimental`
- A live probe of `codex app-server` against an empty, isolated `CODEX_HOME`: script `/tmp/claude-1001/tandem-codex-probe/probe.py`.
- crates.io, docs.rs, and `openai/codex` on GitHub (through `gh api`).
- T3 issues, via `gh search issues --repo pingdotgg/t3code`.

---

## 0. TL;DR decisions

| Topic | Decision for tandem |
|---|---|
| Codex transport | Spawn `codex app-server` (stdio JSONL), one process per **account**, shared by all threads on that account. Keep `--listen unix://` and the `codex app-server daemon` / `proxy` mode in mind for later (see §1.2). |
| Codex Rust types | **Do not** depend on `codex-app-server-protocol`. The official crate is not on crates.io and pulls in `codex-rollout`, `codex-secrets`, `rmcp` and more. The crates.io crate with that name is a stale third-party fork (namastexlabs, 0.63.0). Instead, generate serde types from `generate-json-schema` output, pinned per Codex version, and keep unknown variants and fields as `serde_json::Value` passthrough. |
| ACP Rust | Use the official `agent-client-protocol` crate (5.6.1, Apache-2.0, runtime-agnostic: `futures`, no tokio dependency). Use the v1 connection by default, and `unstable_protocol_v2` only behind a flag. Or use only `agent-client-protocol-schema` (1.22.0) for types and write our own ~500-line JSON-RPC loop. That is what I recommend, for control over backpressure (§3.6). |
| Codex MCP injection | Per-thread `config` overrides on `thread/start` / `thread/resume` / `thread/fork`, written as dotted keys `mcp_servers.<name>` (T3 `CodexAdapterV2.ts:1758-1867`). This needs no edits to the user's `config.toml`. |
| Codex multi-account | One app-server process per account, each with its own `CODEX_HOME`. That home is a **shadow home**: every entry symlinks to the real `~/.codex` except `auth.json`, `auth.lock`, and `models_cache*.json` (T3 `apps/server/src/provider/Drivers/CodexHomeLayout.ts:18-48`). Sessions, sqlite, MCP OAuth locks and thread-writer-locks are shared, so **threads can move between Codex accounts**, and MCP OAuth is done once. |
| ACP multi-account | Depends on the agent. Run each instance with its own env/home override, and pass MCP servers per session in `session/new.mcpServers`. tandem then owns MCP credentials and injects headers, so the agent never runs its own OAuth (§4.3). |
| Approvals | Model them as pending server→client JSON-RPC requests held in the daemon. Any multiplayer client may answer; the first answer wins. Clear them on `serverRequest/resolved` (Codex) or on turn end / `session/cancel` (ACP). |

---

## 1. Codex app-server: transport and framing

### 1.1 Wire format (verified)
- **JSONL over stdio**: one JSON object per line, LF-terminated. T3's reader splits on LF and caps a line at 128 MiB (`packages/effect-codex-app-server/src/protocol.ts:21-22`, `MAX_INCOMING_MESSAGE_BYTES`).
- **JSON-RPC 2.0 shape without the `"jsonrpc":"2.0"` member.** T3 writes `{id, method, params}` / `{id, result}` / `{id, error}` (`protocol.ts:186-195` `toProtocolMessage`). The probe confirmed Codex answers the same way.
- Notifications carry an extra top-level `emittedAtMs` (seen in the probe, e.g. `{"method":"thread/started","params":{…},"emittedAtMs":…}`). Use it for latency metrics.
- Request IDs are numbers or strings (`RequestId.json`). T3 allocates them from a counter starting at 1 (`protocol.ts` `nextRequestId`).
- Standard error codes: `-32600` (invalid request; Codex also uses it for "Already initialized" and "invalid thread id"), `-32601`, `-32602`, `-32603`, plus `-32001` "overloaded" (`packages/effect-codex-app-server/src/errors.ts:303-356`).
- Classify messages by shape: `method`+`id` is a server request, `method` without `id` is a notification, `id` with `result|error` is a response (`protocol.ts:94-111`).
- stderr is diagnostic only. T3 keeps an 8 KiB tail and pulls out an "error line" for crash reports, including Rust-panic "note: run with RUST_BACKTRACE" handling (`packages/effect-codex-app-server/src/_internal/stdio.ts:57-110`). Do the same in Rust: a ring buffer, plus a regex for `^(?:[a-z]*error|fatal)…`.

### 1.2 Launch
`codex app-server` options (from `codex app-server --help` on 0.166):
- `-c key=value` (TOML-parsed config overrides), `--enable/--disable <feature>`, `--strict-config`.
- `--listen stdio:// | unix:// | unix://PATH | ws://IP:PORT | off`. WebSocket auth: `--ws-auth capability-token|signed-bearer-token`, `--ws-token-file`, `--ws-shared-secret-file`, `--ws-issuer/--ws-audience`.
- `codex app-server daemon {bootstrap,start,stop,restart,version,enable-remote-control,…}`, and `codex app-server proxy --sock <path>` ("Proxy stdio bytes to the running app-server control socket"). `~/.codex/app-server-daemon` and `~/.codex/app-server-control` already exist on this devbox. Codex also has its own "remote control" (`remoteControl/*` experimental methods and the `remoteControl/status/changed` notification, which the probe saw on startup). We should not rely on it; tandem's relay is ours.

What T3 passes:
- `app-server -c thread_unload_delay_secs=0 <user launch args>` (`apps/server/src/provider/codexLaunchArgs.ts:19-27`). Unloading immediately makes `thread/unsubscribe` free a thread's MCP servers promptly. `--strict-config` rejects that key before 0.154.
- Env `CODEX_INTERNAL_ORIGINATOR_OVERRIDE=<client name>` set at spawn. Otherwise the pre-initialize model-catalog refresh overwrites the shared `models_cache` with plain-CLI models (`apps/server/src/provider/CodexProvider.ts:610-616`).
- `CODEX_HOME` with `~` expanded explicitly, because Codex rejects a literal `~` (`CodexProvider.ts:631-641`).
- Force-kill 2 s after SIGTERM (`CodexAdapterV2.ts:1893` `CODEX_APP_SERVER_FORCE_KILL_AFTER`). Codex's startup spawns git/ssh for plugin marketplaces and exits without waiting for them. T3 therefore waits up to 1 min for the process group to go idle before tearing down short-lived probes, so ssh is not left stuck in an agent request (`CodexProvider.ts:688-708`). In Rust: spawn in a new process group (`setsid`/`process_group(0)`) and kill the group.

### 1.3 Startup cost (measured)
Against an empty `CODEX_HOME`: `initialize` answered at once, but **`thread/start` took about 7 s** (compare `emittedAtMs` of the initialize-time notifications with `thread/started`). T3 uses a 30 s initialize timeout and a deadline on every request (`CodexAdapterV2.ts:353-354`, `withAppServerDeadline`). Plan for:
- **Pre-warming one app-server per account** at daemon start, and keeping it alive.
- Never putting `thread/start` on the keystroke path. Create the thread when the composer opens, or in parallel with the user typing.

---

## 2. Codex app-server protocol (v2 API)

Count of methods in the 0.166 stable schema: 106 client requests, 85 server notifications, 10 server requests, 1 client notification. `--experimental` adds about 70 requests (`thread/queue/*`, `thread/settings/update`, `process/*`, `thread/search`, `remoteControl/*`, `accountSession/*`, …) and one server request, `currentTime/read`. **Experimental methods and fields are delivered only if `initialize.capabilities.experimentalApi = true`.** T3 always sets it, and hand-adds `thread/settings/update` because upstream leaves it out of the published schema (`packages/effect-codex-app-server/scripts/generate.ts:69-90`).

Several fields T3 relies on exist only in the experimental schema on 0.166: `turn/start.additionalContext`, `collaborationMode`, `cyberAccessProgram`; `thread/fork.beforeTurnId`; `thread/start.dynamicTools`. Generate types from the **experimental** bundle and treat everything as optional.

### 2.1 Handshake
```jsonc
→ {"id":1,"method":"initialize","params":{
     "clientInfo":{"name":"tandem","title":"tandem","version":"0.1.0"},
     "capabilities":{
       "experimentalApi":true,
       "optOutNotificationMethods":["turn/diff/updated"],   // T3 opts out (CodexAdapterV2.ts:359-363)
       "extensions":{ "<mcp-app-ext-id>":{"mimeTypes":["…"]} } // MCP Apps extension; optional
     }}}
← {"id":1,"result":{"userAgent":"<originator>/0.166.0 …","codexHome":"/abs","platformFamily":"unix","platformOs":"linux"}}
→ {"method":"initialized"}
```
- Other capability flags: `requestAttestation`, `explicitGatewayOauth`, and legacy `mcpServerOpenaiFormElicitation` (`v1/InitializeParams.json`).
- A **second `initialize` on the same process fails** with `{"code":-32600,"message":"Already initialized"}` (verified). T3 serializes initialize behind a semaphore and treats that exact error as success, because interruption can leave Codex initialized before the local flag is set (`CodexAdapterV2.ts:2341-2370`).
- Parse the version out of `userAgent` (`/\/(\S+)/`) and gate behaviour on it. T3 checks `>=0.171`, where compaction began keeping `additionalContext` (`CodexAdapterV2.ts:2389-2393`). T3 also refuses known-broken runtime versions through a compatibility advisory (`brokenRuntimeError`).
- If initialize hangs, **retire the whole process**. Every thread on the shared app-server waits behind the permit (`CodexAdapterV2.ts:2371-2386`).

### 2.2 Threads
| Method | Key params (0.166) | Notes |
|---|---|---|
| `thread/start` | `cwd, model, modelProvider, approvalPolicy, approvalsReviewer, sandbox, config{…}, baseInstructions, developerInstructions, ephemeral, personality, serviceTier, threadSource` | The response includes `thread`, plus the resolved `model`, `reasoningEffort`, `sandbox`, `approvalPolicy`, `instructionSources`, and more. A `thread/started` notification follows. T3 sets `threadSource:"subagent"\|"user"` (`CodexAdapterV2.ts:8850-8866`). |
| `thread/resume` | `threadId` + the same overrides + `excludeTurns` | Always send **`excludeTurns:true`** unless you need history; payloads otherwise grow with thread length (T3 does this, `CodexAdapterV2.ts:8400-8411`). Error-message pitfalls: "session X is archived" → `thread/unarchive` then retry; "thread X is closing" → wait for `thread/closed` (≤10 s) then retry (`CodexAdapterV2.ts:8318-8344`). |
| `thread/unsubscribe` | `threadId` | Returns `status: notLoaded\|notSubscribed\|…`. The thread unloads (and its stdio MCP servers stop) after `thread/closed`. T3 tracks one deferred per closing thread so a resume can await it (`CodexAdapterV2.ts:8346-8366`). |
| `thread/read`, `thread/turns/list`, `thread/items/list` | paginated (`cursor`, `limit`, `sortDirection`, `itemsView:"summary"`) | Use these to rebuild history for a late-joining multiplayer client, instead of storing Codex internals ourselves. |
| `thread/fork` | `threadId`, `lastTurnId` (inclusive), `excludeTurns`, overrides; experimental `beforeTurnId`, `path`, `attachToSource` | "The referenced turn cannot be in progress" (schema description), but T3 advertises `canForkWhileSourceRunning` (`CodexAdapterV2.ts:369+`). Same archived→unarchive retry (`CodexAdapterV2.ts:10092-10125`). |
| `thread/revert` | `threadId, beforeTurnId` | "Replace a paginated thread's durable history with the prefix before one turn. **It does not revert local file changes.**" (schema). There is **no `thread/rollback`** in 0.166. See §2.8. |
| `thread/archive`, `thread/unarchive`, `thread/delete`, `thread/name/set`, `thread/compact/start`, `thread/inject_items`, `thread/goal/{set,get,clear}` | | `thread/inject_items` takes raw Responses-API items (`{type:"message",role:"developer",content:[{type:"input_text",…}]}`). T3 uses it to restore context after compaction (`CodexAdapterV2.ts:2295-2330`). |

**One app-server serves many threads.** Per-thread values therefore go in the thread's `config`, not in the process env. For example, T3 sets `shell_environment_policy.set.<VAR>=<threadId>` and `mcp_servers.<name>.env.<VAR>` per thread (`CodexAdapterV2.ts:1786-1797`).

### 2.3 Turns
```jsonc
→ {"id":7,"method":"turn/start","params":{
    "threadId":"…","input":[{"type":"text","text":"…"},{"type":"localImage","path":"/abs.png"}],
    "cwd":"/repo","model":"gpt-…","effort":"high","summary":"auto",
    "approvalPolicy":"on-request","approvalsReviewer":"user",
    "sandboxPolicy":{"type":"workspaceWrite","writableRoots":["/extra"]},
    "collaborationMode":{"mode":"default","settings":{"model":"gpt-…","reasoning_effort":"high"}}, // experimental
    "additionalContext":{"<key>":{"kind":"application|untrusted","value":"…"}}           // experimental
}}
← {"id":7,"result":{"turn":{"id":"…","status":"inProgress","startedAt":…,"items":[]}}}
```
- `UserInput` variants: `text`, `image` (url), `localImage{path}`, `audio`, `localAudio`, `skill{name,path}`, `mention{name,path}`.
- `SandboxPolicy`: `dangerFullAccess`, `readOnly`, `workspaceWrite{writableRoots,networkAccess}`, plus others. `AskForApproval`: `"untrusted"|"on-request"|"never"` or `{granular:{mcp_elicitations,rules,sandbox_approval,request_permissions,skill_approval}}`.
- T3's mapping of runtime modes (`CodexAdapterV2.ts:868-913`) is a good default table:
  - supervised: `untrusted` + `readOnly`
  - auto-edits: `on-request` + `workspaceWrite`
  - auto: `on-request` + `approvalsReviewer:"auto_review"`
  - full: `granular{mcp_elicitations:true, everything else false}` + `dangerFullAccess`. **Not `never`**: `never` also silently rejects browser and app prompts before the client sees them.
- Always send `summary`: the user's `model_reasoning_summary` if set, otherwise `"auto"`. Catalogs may default to `"none"`, and Bedrock rejects `"detailed"` (`CodexAdapterV2.ts:1066-1068`).
- Always send `effort` explicitly. Otherwise Codex falls back to config.toml, which may name an effort the model rejects (`CodexAdapterV2.ts:927-944`). `thread/resume` discards the pinned effort (`CodexAdapterV2.ts:300-305`).
- Re-read `config/read {cwd, includeLayers:false}` before each turn. T3 uses it to pick up `model_reasoning_summary` and to notice removed stdio MCP servers. A removed server forces unsubscribe + resume, since only a fresh load drops its override (`CodexAdapterV2.ts:8378-8411`).
- **Race:** `turn/started` (and even `turn/completed`) can arrive *before* the `turn/start` response. T3 keeps a `pendingRootTurns` map and reconciles whichever arrives first (`CodexAdapterV2.ts:8424-8467`). Codex can also return a turn id that belongs to an earlier run. T3 rejects that case (`CodexAdapterV2.ts:8449-8461`).
- Terminal state: `turn/completed {threadId, turn:{id,status:"completed|interrupted|failed",error,durationMs,…}}`. Treat it as the sole end-of-turn signal. The `error` notification has `willRetry`; when `true`, Codex is retrying (429 or overload), so **do not** end the turn. T3 issues: 41249 (T3 interrupting during a native capacity reconnect), 46850 (429 backoff with no delay shown).

### 2.4 Items and deltas
Notification flow for each item: `item/started {item}` → zero or more deltas → `item/completed {item}` (the authoritative final item). Delta notifications carry `{threadId, turnId, itemId, delta}`:
- `item/agentMessage/delta`
- `item/reasoning/summaryTextDelta`, `item/reasoning/summaryPartAdded`, `item/reasoning/textDelta`
- `item/plan/delta`, `turn/plan/updated`
- `item/commandExecution/outputDelta`, `item/commandExecution/terminalInteraction`
- `item/fileChange/outputDelta`, `item/fileChange/patchUpdated`
- `item/mcpToolCall/progress`
- `turn/diff/updated` (opt out of it; compute diffs ourselves from git)

`ThreadItem.type` variants on 0.166: `userMessage, hookPrompt, agentMessage, functionCallOutput, plan, reasoning, commandExecution, fileChange, mcpToolCall, dynamicToolCall, collabAgentToolCall, subAgentActivity, webSearch, imageView, sleep, imageGeneration, enteredReviewMode, exitedReviewMode, contextCompaction`.

Pitfalls from T3:
- `agentMessage` has a `phase` (`commentary` vs `final_answer`) and `delivery:"async"`. Only `phase==null || "final_answer"` is the answer (`CodexAdapterV2.ts` around the `item/completed` handler, ~6204). On retries, the same final text can complete twice. T3 de-duplicates per turn.
- **Quadratic snapshotting.** T3 flushed the whole accumulated text every 50 ms (`CODEX_ASSISTANT_DELTA_FLUSH_INTERVAL_MS = 50`, `CodexAdapterV2.ts:331`). Issue #38244 measured 32 MB of intermediate text for a 64 KB answer. In tandem, **coalesce deltas and forward only the appended suffix (offset + bytes)**. Snapshot only for late joiners.
- Plan deltas flush at 400 ms (`CodexAdapterV2.ts:333`).
- Sub-agents: `collabAgentToolCall` / `subAgentActivity` items point to child threads (`receiverThreadIds`, `agentThreadId`). Child threads emit their own `turn/started` and `item/*` with a different `threadId` on the same connection. Route events by `threadId`, never by "current turn". T3 interrupts late child turns whose parent already ended (`CodexAdapterV2.ts:3622-3668`).
- Other per-thread notifications worth showing: `thread/tokenUsage/updated`, `thread/status/changed` (`notLoaded|idle|systemError|active{activeFlags}`), `model/rerouted`, `thread/compacted`, `mcpServer/startupStatus/updated`, `warning`, `configWarning`, `deprecationNotice`, `hook/started|completed`, `serverRequest/resolved`.
- Decode failures: T3 drops a notification that fails schema decode and warns once per (method, issue kinds) (`packages/effect-codex-app-server/src/client.ts:157-185`). In Rust, use `#[serde(other)]` and untagged fallbacks. **Never** fail the connection on an unknown variant: Codex ships weekly.

### 2.5 Approvals and other server→client requests
Server requests on 0.166:

| Method | Response |
|---|---|
| `item/commandExecution/requestApproval` | `{decision}`. `decision` is one of `"accept" \| "acceptForSession" \| {"acceptWithExecpolicyAmendment":{execpolicy_amendment:[…]}} \| {"applyNetworkPolicyAmendment":{network_policy_amendment}} \| "decline" \| "cancel"`. `decline` lets the turn continue; `cancel` also interrupts it. |
| `item/fileChange/requestApproval` | `{decision: "accept"\|"acceptForSession"\|"decline"\|"cancel"}` |
| `item/permissions/requestApproval` | `{permissions, scope:"turn"\|"session"}`. Deny means `{permissions:{}, scope:"turn"}` (`CodexAdapterV2.ts:777-790`). Read both legacy `fileSystem.read/write` and the newer `fileSystem.entries` (`CodexAdapterV2.ts:762-776`). |
| `item/tool/requestUserInput` | `{answers:{<questionId>:{answers:[string]}}}`; has `isBlocking`, `autoResolutionMs` |
| `mcpServer/elicitation/request` | `{action:"accept"\|"decline"\|"cancel", content?, _meta?:{persist:"session"\|"always"}}` |
| `item/tool/call` | dynamic tools we register on `thread/start.dynamicTools` (experimental) |
| `account/chatgptAuthTokens/refresh` | `{accessToken, chatgptAccountId, chatgptPlanType?}`. Only used in external-token auth mode (§2.10). |
| `attestation/generate`, legacy `applyPatchApproval` / `execCommandApproval` | answer method-not-found or reject |

Pitfalls:
- **`serverRequest/resolved {threadId, requestId}`**: Codex settles pending requests itself when the turn ends or the request is withdrawn. Free the handler and mark the UI card cancelled (`protocol.ts:395-401`; T3 bug #35804 left withdrawn elicitations "pending"). For multiplayer, broadcast this to every viewer.
- T3 caps concurrent in-flight server requests at 32 and answers `-32001 overloaded` beyond that (`protocol.ts:330-346`). It always answers, even on handler crash (`-32603`), because "Codex waits for an answer regardless" (`protocol.ts:150-176`).
- **Never block the notification reader on a request you send.** T3 forks `turn/interrupt` and similar calls off the reader "so it can read their responses" (`CodexAdapterV2.ts:3641`). In Rust, the reader task must only route messages. Handlers run on separate tasks.
- Approval ids: use `approvalId ?? itemId` (`CodexAdapterV2.ts` in the commandExecution handler).
- Even in "full access", Codex still asks for commands it deems dangerous and for managed-network host approvals. T3 auto-accepts the first kind but still asks for network allowlist prompts (`CodexAdapterV2.ts`, `item/commandExecution/requestApproval` handler).
- Session-scoped "always allow" lives in the client. T3 keeps a `sessionApprovals` map per native thread and resets it when the runtime mode changes (`CodexAdapterV2.ts:2549-2590`). Issue #47332: allowances do not extend to sub-agent threads.
- MCP elicitations (`apps/server/src/provider/CodexMcpElicitation.ts`):
  - `mode:"url"` cannot be answered remotely. Answer `cancel`, never `decline`, because Codex's browser plugin stores a decline as a thread-wide site denial (lines 186-191).
  - Persistence options are discovered heuristically from `_meta.persist`, `_meta.allowPersistentApproval`, and form fields whose names or titles contain session/always/persist (lines 60-170).
  - If the form has required fields we can't fill, answer `cancel`.

### 2.6 Steering
```jsonc
→ {"method":"turn/steer","params":{"threadId":"…","expectedTurnId":"<active turn id>","input":[…]}}
← {"result":{"turnId":"…"}}
```
- `expectedTurnId` is required. A mismatch errors, so look up the live native turn id at send time (`CodexAdapterV2.ts:9087-9127`).
- `turn/steer` takes **no `additionalContext`**. T3 sends new context as quoted user text, `<external_key>…</external_key>` (`CodexAdapterV2.ts:9111-9130`).
- Steering works during compaction (T3 capability `activeSteeringDuringCompaction`). A steer racing a capacity retry must wait for the retry's new turn (`CodexAdapterV2.ts:9100-9106`).
- The experimental `thread/queue/*` API (add/list/reorder/start/delete) provides server-side queued messages. For multiplayer, keep the queue in tandemd, which is simpler and version-proof.

### 2.7 Interrupt
`turn/interrupt {threadId, turnId}` returns `{}`. Completion arrives as `turn/completed` with `status:"interrupted"`. Put a 10 s timeout on the call (`CodexAdapterV2.ts:7931-7942`), and **if `turn/completed` never arrives, kill the app-server**. T3 retires the session in that case.

### 2.8 Fork and rollback
- Fork: `thread/fork {threadId, lastTurnId?, excludeTurns:true, …overrides}` returns a new `thread.id`. T3 re-sends MCP config on fork, because the fork is a fresh load (`CodexAdapterV2.ts:10092-10115`).
- Rollback: there is no rollback primitive. Implement it as **`thread/turns/list` (desc, `itemsView:"summary"`) to find the oldest turn to drop, then `thread/revert {beforeTurnId}`**. T3 has three variants (`apps/server/src/provider/CodexThreadRevert.ts`):
  - by count
  - "after kept turn X": idempotent, so it is safe to retry
  - "from the oldest known turn"

  Each guards against a repeated pagination cursor. If nothing needs reverting, it calls `thread/read`.
- Workspace files are untouched by revert. Pair it with tandem's own git checkpoint per turn (worktree commit or stash ref).
- After a revert, drop cached token usage (`turnTokenUsageByThread.delete`, `CodexAdapterV2.ts:10059`).

### 2.9 Usage limits and token usage
- `account/rateLimits/read` returns `{rateLimits, rateLimitsByLimitId, rateLimitResetCredits, …}`. `RateLimitSnapshot` has `primary` and `secondary` (each a `RateLimitWindow` with `{usedPercent, windowDurationMins, resetsAt}`), plus `limitId`, `limitName`, `planType`, `credits`, `rateLimitReachedType`, `spendControlReached`.
- `account/rateLimits/updated` is **partial**: omitted fields keep earlier values. Model-specific snapshots (with `limitId`) must not overwrite the main allowance (`apps/server/src/provider/codexUsageLimits.ts:59-75,141-187`). Without `windowDurationMins`, paid plans use 5 h/weekly windows and Free/Go use monthly.
- T3 treats usage as an enrichment: probe failures degrade to "no usage" (`CodexProvider.ts:710-725`).
- `thread/tokenUsage/updated {threadId, turnId, tokenUsage:{total,last,modelContextWindow}}`. `last` is the newest model response and `total` is thread-wide. Codex counts cache reads and writes inside `inputTokens` (`CodexTurnTokenUsage.ts:69,156`). Context-window fill is `last.totalTokens / modelContextWindow` (`CodexAdapterV2.ts:316-329`).
- A 429 on the final retry should be classed as `usage_limit` (`CodexAdapterV2.ts:7915-7921`). `turn/completed.error` may carry `codexErrorInfo` (e.g. `serverOverloaded`). T3 auto-continues overloaded turns with empty input instead of resending the message (`CodexAdapterV2.ts:7944+`).

### 2.10 Auth modes
`account/login/start` variants (`v2/LoginAccountParams.json`):
- `{type:"apiKey", apiKey}`
- `{type:"chatgpt", …}`: returns a browser URL; the loopback callback runs on the **app-server host**
- `{type:"chatgptDeviceCode"}`: **use this for the headless devbox and for phones**
- `{type:"chatgptAuthTokens", accessToken, chatgptAccountId, chatgptPlanType}`: "[UNSTABLE] FOR OPENAI INTERNAL USE ONLY". Paired with the server request `account/chatgptAuthTokens/refresh`.
- Bedrock variants (experimental)

Completion arrives as `account/login/completed`. `account/updated` reports changes. `account/read` returns `{account: apiKey | chatgpt{email,planType,workspaceName} | amazonBedrock | gcp, …}`. Never log `email`.

**Auth is per app-server process (per `CODEX_HOME`), not per thread.** That is why multi-account means one process per account.

T3's three Codex setups:
1. **Direct**: the user's `~/.codex`.
2. **Shadow home** (`authOverlay`) for extra instances (`Drivers/CodexHomeLayout.ts`):
   - Shared directories are symlinked: `sessions, archived_sessions, sqlite, shell_snapshots, worktrees, skills, plugins, cache, logs, mcp-oauth-locks, thread-writer-locks`, plus every other top-level entry of the shared home.
   - Private: `auth.json`, `auth.lock`, `models_cache.json`, `models_cache.<originator>.json`.
   - Local: `log, memories, tmp, .DS_Store`.
   - Leftover shared runtime locks that are not symlinks are replaced with links. A leftover thread lock directory is kept, because it may still guard a live writer (lines 275-300).
   - Bundled plugins load only from `$CODEX_HOME/.tmp/bundled-marketplaces/openai-bundled`, so shadow homes add `-c marketplaces.openai-bundled.source=…` (lines 81-99).
   - Because sessions are shared, `continuationKey = codex:home:<sharedHome>`. Threads resume under any account sharing that home.
3. **Managed ChatGPT "token sharing"** (`apps/server/src/provider/CodexManagedRuntime.ts:24-38`):
   - Runs Codex with a custom provider: `model_provider="openai_token_sharing"` and `model_providers.openai_token_sharing={base_url="https://api.openai.com/v1", wire_api="responses", requires_openai_auth=false, auth={command=<self>, args=[…], timeout_ms=80000, refresh_interval_ms=0}}`, plus `features.multi_agent=false` and `agents.enabled=false`.
   - Codex runs the command to get a bearer token. The command connects to a 0700 Unix socket owned by T3, which hands out the current access token: one-line JSON frames, request ≤1 KiB, response ≤64 KiB, 5 s idle (`CodexManagedTokenBroker.ts`, `CodexManagedTokenProtocol.ts`).
   - Token rotation is serialized across server processes with a file lock (`CodexChatGptSessionLock.ts`, proper-lockfile, stale 120 s).
   - The OAuth client is OpenAI's `dynamic_agent_client` with scope `chatgpt.tokens.use.direct` and resource `https://api.openai.com/v1` (`CodexChatGptAuth.ts:37-39,592-607`). **This looks like a T3/OpenAI arrangement, and tandem cannot assume access to it.**
   - Pitfalls: service tiers are rejected (`CodexAdapterV2.ts:1013-1017`), and native sub-agents are disabled.
   - Issue #45656: tokens handed out with less than 5 min left expire mid-turn. The API answers **400**, not 401, so Codex does not re-ask. If tandem ever uses the `auth.command` mechanism (for example with API keys from a vault), hand out tokens with at least 10 min of validity.
   - The general-purpose part is the **`model_providers.<id>.auth.command`** mechanism. It is a clean way for tandemd to inject per-account credentials without writing `auth.json`.

### 2.11 MCP configuration injection (Codex)
In `thread/start|resume|fork`, `config` is a flat object of **dotted config keys → JSON values**. It is applied as Codex's session-flags layer on top of `config.toml` (`CodexAdapterV2.ts:1758-1830`). T3 sends:
```jsonc
"config": {
  "tools.update_plan.enabled": true,
  "mcp_optional_startup_grace_ms": 10000,            // default 1 s starves cold npx/uvx servers
  "features.concurrent_reasoning_summaries": true,
  "model_reasoning_effort": "high",
  "shell_environment_policy.set.TANDEM_THREAD": "<id>",
  "mcp_servers.<user-stdio>.env.TANDEM_THREAD": "<id>",
  "mcp_servers.tandem": {"url":"http://127.0.0.1:…/mcp","http_headers":{"Authorization":"Bearer …"},
                          "tool_timeout_sec":3900, "disabled_tools":["…"]},
  "mcp_servers.tandem-direct": {"url":"…","enabled_tools":["wait","delegate"],"omit_tools_from":["code_mode","deferred"]},
  "mcp_servers.<user-http>": {"url":"…","http_headers":{…},"oauth":{"client_id":"…"}},
  "mcp_servers.<user-stdio>": {"command":"…","args":[…],"env":{…}},
  "skills": {"config":[{"name":"x","enabled":false}]}
}
```
- Use **one key per server** (`mcp_servers.<name>`), never a whole `mcp_servers` table. Servers from launch args and config.toml then survive (comment at line ~1805).
- Codex splits override keys on every dot, so a server name containing `.` cannot be addressed (lines 1744-1756).
- Stdio servers are started **per thread**. Unsubscribe the thread to stop them.
- MCP OAuth (`mcpServer/oauth/login {name, threadId}` → `{authorizationUrl}`): the redirect goes to a Codex loopback listener **on the devbox**. T3 handles a remote browser by keeping `redirect_uri` and `state` and asking the user to paste the final URL, which the server then delivers to the loopback itself. Success arrives as `mcpServer/oauthLogin/completed {name, success}` (`CodexAdapterV2.ts:9753-9830,5714-5721`). Check `mcpServerStatus/list {serverName, threadId, detail:"toolsAndAuthOnly"}` first, because another client may already have signed in.
- A needed sign-in is detectable from `mcpServer/startupStatus/updated {status:"failed", failureReason:"reauthenticationRequired"}` or an error text containing "mcp login" (`CodexAdapterV2.ts:1121-1127`). Verified in the probe: the notification shape is `{threadId, name, status:"starting"|"ready"|"failed", error, failureReason}`.

---

## 3. ACP (Agent Client Protocol)

### 3.1 Versions
- Wire format: **JSON-RPC 2.0 with `"jsonrpc":"2.0"`**, newline-delimited over the agent's stdio (`packages/effect-acp/src/protocol.ts:294,1081`).
- T3 pins **v1 schema `schema-v1.21.0`** and **v2 `schema-v2.0.0-alpha.3`** (unstable), both downloaded from `github.com/agentclientprotocol/agent-client-protocol/releases` (`packages/effect-acp/scripts/generate.ts:16-17,95`).
- T3 sends `protocolVersion: 2` and accepts either generation back. **Do not trust `protocolVersion` in the response.** Detect v2 by the presence of `info` in the initialize response, because Antigravity reports `2` with a v1 response shape (`packages/effect-acp/src/client.ts:1104-1125`, `isV2InitializeResponse`).
- Method differences:
  - v1-only methods: `authenticate`, `logout`, `session/load`, `session/set_model`, `session/set_mode`, and client-side `fs/read_text_file`, `fs/write_text_file`, `terminal/{create,output,release,wait_for_exit,kill}`, `session/elicitation` (`packages/effect-acp/src/rpc.ts:10-29`).
  - v2 renames: `auth/login`, `auth/logout`, `session/resume` (replaces load, with `replayFrom`). v2 adds `providers/*`, `session/close`, `session/delete`, `session/fork`, `mcp/connect|message|disconnect` (MCP-over-ACP), and `elicitation/create|complete` (`packages/effect-acp/src/_generated/meta.gen.ts`).
  - Models and modes in v2 go through `session/set_config_option`. v1 agents still use the removed unstable `session/set_model` (`compat.ts:438`).
- T3 requests ids starting at `2**30` (`protocol.ts:306`).
- Session notices postdate both pinned schemas and arrive as unknown updates (`client.ts:35`). v1 and v2 also differ on a null tool name: v1 means "unchanged", v2 means "clear" (`client.ts:533`).

### 3.2 Lifecycle (v1, what most agents speak)
```jsonc
→ initialize {protocolVersion:1, clientCapabilities:{fs:{readTextFile:true,writeTextFile:true}, terminal:true,
              session:{notices:{},compaction:{}}, auth:{terminal:true}, elicitation:{…}}, clientInfo:{name,version}}
← {protocolVersion, agentCapabilities:{loadSession, promptCapabilities:{image,audio,embeddedContext},
     mcpCapabilities:{http,sse,acp?}, sessionCapabilities:{list,fork,resume,delete,additionalDirectories}}, authMethods:[…]}
→ session/new {cwd, mcpServers:[…], additionalDirectories?}  ← {sessionId, modes?, models?, configOptions?}
→ session/prompt {sessionId, prompt:[ContentBlock]}        ← {stopReason:"end_turn|max_tokens|max_turn_requests|refusal|cancelled", usage?}
← session/update {sessionId, update:{sessionUpdate: …}}    (notifications, streamed while the prompt is pending)
← session/request_permission {sessionId, toolCall, options:[{optionId,name,kind:"allow_once|allow_always|reject_once|reject_always"}]}
→   {outcome:{outcome:"selected",optionId}} | {outcome:{outcome:"cancelled"}}
→ session/cancel {sessionId}   (notification)
```
`sessionUpdate` kinds in v1.21: `user_message_chunk, agent_message_chunk, agent_thought_chunk, tool_call, tool_call_update, plan, plan_update, plan_removed, available_commands_update, current_mode_update, config_option_update, session_info_update, usage_update, compaction_update, compaction_summary_chunk` (`schema-v1.gen.ts`).

T3's client capabilities (`packages/provider-acp/src/server/AcpSessionRuntime.ts:1895-1908,2330-2345`): fs and terminal per agent "flavor", with `session.notices` and `session.compaction` always on. Initialize is single-flight: concurrent callers share one in-flight initialize (lines 2347-2380).

### 3.3 MCP over ACP
- `session/new.mcpServers` entries are either `{name, command, args, env:[{name,value}]}` (stdio) or `{type:"http", name, url, headers:[{name,value}]}` (`schema-v1.gen.ts:3244,4388`).
- **Stdio is the only transport every agent must accept.** If the agent did not advertise `mcpCapabilities.http`, drop http entries: one http entry makes such an agent reject the whole session (`AcpSessionRuntime.ts:2382-2398`).
- Order of preference: `mcpCapabilities.acp` (MCP-over-ACP, where the client hosts the MCP server over the ACP channel; T3 `packages/provider-acp/src/server/mcpOverAcpBridge.ts`, ≤16 connections, 8 MiB messages, 5 s disconnect timeout), then http, then stdio.
- T3 issues #46653 and #47413: OAuth-gated http MCP servers were silently dropped for ACP agents, because MCP sign-in was implemented only for Claude and Codex. **For tandem: run MCP OAuth in the daemon once, then pass `Authorization` headers (http) or a tandem stdio shim (for agents without http support) to every harness.** This is the single mechanism that gives "MCP across all harnesses without repeated logins".

### 3.4 Permissions, cancel and steering pitfalls
- Choosing an option: for "accept for session", use `allow_always`, falling back to `allow_once`, because answering `cancelled` would stop a turn the user approved. Otherwise use `allow_once` or `reject_once` (`packages/provider-acp/src/server/adapter.ts:1829-1839`). Kiro's `allow_always` saves a *workspace* rule, so don't offer "this session" there (lines 8959-8966).
- **On cancel, answer every pending `session/request_permission` with `{outcome:"cancelled"}`.** T3 bug #43336: a failed permission handler after an interrupt left the thread silent.
- Agents may call `session/request_permission` **during `session/set_model`** or `session/load`, outside any turn. Bug #26852: T3 failed it with "No active ACP turn". Route permission requests by `sessionId`, not by active turn.
- An agent drops a `session/cancel` that reaches it before the prompt it targets. T3 waits until the prompt is queued (bounded), and writes the cancel before any replacement prompt. If the agent doesn't finish cancelling in time, kill the process (`AcpSessionRuntime.ts:2622-2680`).
- **ACP has no steering.** T3 offered Steer for ACP and it always failed (#34267). Implement steer as cancel + re-prompt, or queue the message.
- ACP agents cannot rewind conversation. T3's checkpoint rollback starts a fresh session seeded with the kept history (`docs/user/providers-acp.md`, Checkpoints section).
- #36163: runs "completed" in milliseconds with zero items while the agent kept executing queued turns. **Correlate `session/update` to the prompt by `sessionId` plus prompt lifetime, and never assume one prompt equals one response.**
- #38940: quota errors were classed as `provider_error`. Map agent error text and `stopReason` to a usage-limit class.

### 3.5 Registry
- The official registry is `https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json` (`packages/provider-acp-registry/src/server/AcpRegistrySupport.ts:53`).
- Each entry has `distribution.binary[<platform>]{archive url, cmd, sha256?}`, `npx{package@exact}` or `uvx{package@exact}`. T3 requires exact versions (lines 95-110,141-160) and installs to `<home>/tools/<agent>/<version>/`, verifying SHA-256 when one is provided.
- Auth methods: `browser` (open URL on the user's device), `terminal` (run in a PTY on the server), or env-var API keys (`packages/provider-acp-registry/src/server/auth.ts:160-340`). T3 sends `clientCapabilities.auth.terminal` only when it has a PTY (line 117).

### 3.6 Rust crate options
- **`agent-client-protocol` 5.6.1** (github.com/agentclientprotocol/rust-sdk, Apache-2.0, MSRV 1.88). Dependencies: `futures`, `serde_json`, `tracing`, `uuid`, `futures-concurrency`. Optional features: `process` (async-process), `stdio`, and `unstable_*` (`unstable_protocol_v2`, `unstable_session_fork`, `unstable_mcp_over_acp`, `unstable_end_turn_token_usage`, `unstable_session_set_title`, …).
- API (docs.rs): `Client.v1()` / `Client.v2()` connection builders. In v1, `ActiveSession` reads updates from its own stream. In v2, updates arrive through typed handlers on the connection. It also includes proxy roles and MCP-over-ACP routing.
- **`agent-client-protocol-schema` 1.22.0**: types only, with the same feature flags.
- Recommendation: use `-schema` for types, plus our own tokio JSON-RPC loop shared with the Codex driver (same framing, different envelope). This gives us one bounded-channel and backpressure design, the v1/v2 shape sniffing above, and tolerant decoding (`#[serde(other)]`) for agents that drift. The full SDK remains a valid shortcut for a first prototype.

---

## 4. Shared Rust driver architecture (recommendation)

### 4.1 Process and connection layer (one implementation for both protocols)
```
AgentProcess (tokio::process, own process group, stderr ring buffer 8 KiB)
  └─ JsonlConn
       reader task: read_until(b'\n') with a max line length (Codex 128 MiB; ACP 16 MiB) → route only
       writer task: mpsc<Bytes> (bounded) → stdin; EPIPE ⇒ report process exit, not "write failed"
       pending: DashMap<RequestId, oneshot::Sender<Result<Value, RpcError>>>
       server-requests: spawn handler per request (cap 32 in flight, else -32001); ALWAYS respond
       notifications: per-thread bounded mpsc → ThreadActor (never block the reader on a full queue:
                      coalesce deltas instead of dropping them)
```
- When the process exits, fail all pending requests with `ProcessExited{code, stderr_excerpt}`. T3 waits up to 250 ms for the exit status after stdout EOF (`protocol.ts` `EXIT_STATUS_GRACE`).
- Decode in two stages: `RawMessage { id, method, params: Box<RawValue>, result, error }`, then a typed decode per method. Unknown methods go to a log and are dropped (notifications) or answered -32601 (requests).

### 4.2 Codex specifics
- `CodexAccount` actor: owns one app-server (`CODEX_HOME = shadow home for that account`). It runs initialize, version detection, and capability gating, plus the threads map and pre-warm.
- `CodexThread` actor: keyed by native thread id. It holds the `turn/start` ⇄ `turn/started` reconciliation, steering by `expectedTurnId`, approvals waiting on multiplayer answers, and the delta coalescer.
- Version policy: pin a minimum Codex version (≥0.171 to match T3's newest assumptions). Run `generate-json-schema --experimental` in CI against each supported version and diff it. Schema drift is the most common breakage.
- Types: run `typify` (or `schemafy`) on `codex_app_server_protocol.v2.schemas.json` from the experimental bundle. Commit the generated code under `crates/codex-proto/src/gen/v0_17x.rs`. Make all optional fields `Option<T>` and add `#[serde(flatten)] extra: Map<String, Value>` on the structs we persist.

### 4.3 Multi-account and MCP plan
- **Codex**: one shadow `CODEX_HOME` per account, built the T3 way. MCP OAuth state is shared through the symlinked home, so threads and history are shared and resumable across accounts. tandem-hosted MCP servers go in per-thread `config` with tandem-issued bearer headers. Codex then never runs OAuth for servers that tandem proxies.
  - Caveat to verify: Codex stores MCP OAuth tokens in the OS keyring by default, falling back to a file under `CODEX_HOME`. On a headless devbox it is usually the file, which is shared through the symlink. Set `mcp_oauth_credentials_store="file"` explicitly in the shadow home's launch args for determinism.
- **ACP agents**: launch each instance with its own home/env (`HOME`, or the agent's config-dir variable). Inject MCP as http (with headers) or stdio-shim entries in `session/new`, so the agent's own config dir holds no MCP credentials.
- **tandem MCP gateway**: one daemon-hosted streamable-HTTP MCP endpoint per thread. It aggregates the user's MCP servers, holds the OAuth tokens once, and enforces per-thread tool policy. This one component satisfies "MCP across all harnesses" and "no repeated logins" for Claude (doc 02), Codex and ACP alike.

### 4.4 Multiplayer hooks
- All three state machines (turn, items, pending requests) live in tandemd. Clients get an event log with monotonically increasing seq numbers. Late joiners get a snapshot built from tandem's own event store; `thread/read` / `thread/turns/list` are the fallback for history created outside tandem.
- Approvals: the first valid answer wins. Later answers get "already resolved". Broadcast `serverRequest/resolved` and ACP cancel-outcomes.

---

## 5. Pitfall checklist (from T3 code comments and issues)
1. Second `initialize` fails with `-32600 "Already initialized"`: treat it as success after an interrupted init (`CodexAdapterV2.ts:2356-2363`).
2. `turn/started` / `turn/completed` before the `turn/start` response (`CodexAdapterV2.ts:8424-8467`).
3. `error{willRetry:true}` is not terminal. Don't interrupt during native capacity retries (#41249).
4. Resume of an archived thread: unarchive and retry. Resume of a closing thread: await `thread/closed` (`CodexAdapterV2.ts:8318-8344`).
5. Never `approvalPolicy:"never"` for full access; use granular (`CodexAdapterV2.ts:897-912`).
6. Send `summary` and `effort` explicitly on every `turn/start` (`CodexAdapterV2.ts:927-944,1066-1068`).
7. `excludeTurns:true` on resume and fork.
8. `optOutNotificationMethods:["turn/diff/updated"]`.
9. Forward deltas as appends. Never re-snapshot the growing text (#38244).
10. Answer every server request, even on handler failure. Release handlers on `serverRequest/resolved` (#35804).
11. Don't await responses on the reader task (`CodexAdapterV2.ts:3641`).
12. MCP server names cannot contain `.` in Codex overrides. Set `mcp_optional_startup_grace_ms` ≥10 s for cold npx/uvx servers.
13. URL-mode elicitations: answer `cancel`, not `decline` (`CodexMcpElicitation.ts:186-191`).
14. Kill the process group. Codex leaves git/ssh children running (`CodexProvider.ts:688-708`).
15. A Codex probe can deadlock when `state_5.sqlite` backfill is stuck (#44629). Put timeouts on all discovery calls and degrade gracefully.
16. Managed token helpers must hand out long-lived tokens, because expiry yields 400 rather than 401 (#45656).
17. ACP: answer pending permissions `cancelled` on cancel (#43336). Accept permission requests outside turns (#26852). Don't offer steer (#34267). Filter http MCP servers unless advertised (`AcpSessionRuntime.ts:2392-2398`). Detect v2 by response shape, not `protocolVersion` (`effect-acp/src/client.ts:1113-1117`).

---

## 6. Recommendation for tandem
1. **Build a single generic `jsonl-rpc` crate** (tokio, bounded channels, process-group lifecycle, stderr tail). Use it for both Codex (no `jsonrpc` member) and ACP (`jsonrpc:"2.0"`).
2. **Codex driver = app-server, never `codex exec`.** Run one long-lived app-server per account and pre-warm it (thread start costs seconds). Use the `initialize` capabilities above. Gate on the parsed version, with a minimum of 0.171, and upgrade the devbox from 0.166.
3. **Generate Codex types from the binary's own `generate-json-schema --experimental`** for each supported version. Do not depend on `openai/codex` crates: they are unpublished, heavyweight, and tied to codex-core (`codex-app-server-client` even embeds `codex-core`). Keep tolerant decoding everywhere.
4. **Multi-account Codex via shadow `CODEX_HOME`s** (symlink everything but `auth.json`, `auth.lock` and `models_cache*`). Log in with `account/login/start {type:"chatgptDeviceCode"}` so it works from a phone or a remote Mac. Threads stay portable across accounts. Treat `chatgptAuthTokens` mode and T3's token-sharing provider as unavailable or unstable. Keep `model_providers.<id>.auth.command` in reserve for API-key accounts from a secrets store.
5. **MCP: one tandem MCP gateway, injected per thread.** Codex gets dotted `config` overrides `mcp_servers.<name>={url,http_headers,…}`. ACP gets `session/new.mcpServers` (http if advertised, otherwise a stdio shim). Do MCP OAuth once in tandemd, using paste-back-URL or device flow for remote browsers.
6. **ACP driver** on `agent-client-protocol-schema` 1.22 types: v1 by default, v2 opt-in, shape-sniffed. Implement the client-side `fs/*` and `terminal/*` methods against tandem's own terminals, which suits multiplayer: everyone sees the same PTY. Steer is cancel + re-prompt. Rollback is a new session seeded with history plus a git checkpoint.
7. **Daemon-owned approvals and queues.** Keep pending requests and queued messages in tandemd, not Codex's experimental `thread/queue/*`. That way every client (desktop, phone, guest web) sees and resolves the same state, and resolution is idempotent.
8. **Conformance tests via replay.** T3 records transcripts as `expect_outbound` / `emit_inbound` / `runtime_exit` entries (`packages/effect-codex-app-server/src/replay.ts:16-45`). Copy that format so driver tests can run without network or accounts. Use the generated schema bundle under `/tmp/claude-1001/tandem-codex-schema` as the seed fixture set.
