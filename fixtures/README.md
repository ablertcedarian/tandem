# Replay fixtures (`tandem.adapter.v1`)

These synthetic transcripts drive `tandemd::harness::replay::ReplayHarness`, the fake harness
that CI, actor tests and `bench/replay` use instead of a real CLI (SPEC §5). They share their
envelope with the M1 driver fixtures (`tandem-fixtures::Transcript`, after T3 Code's
`packages/effect-codex-app-server/src/replay.ts`). The difference is in the frames:

- `emit_inbound.frame` is a serialized `AdapterEvent` (`{"type": "text_delta", "key": ..., "text": ...}`).
  `after_ms` is the delay since the previous entry, scaled by the replay `Speed`.
- `expect_outbound.frame` is the `SessionCommand` the actor must send at that point
  (`send_turn`, `answer`, `stop_task`, `close`, ...). It is compared as exact JSON. `"$any"`
  matches any value, such as the turn's `author`.
- `exit` ends the fake process. `success` maps to exit code 0, `error` to exit code 1 plus an
  `Error` event, and `cancelled` to signal 15.

| File | Scenario |
|---|---|
| `short-chat.json` | One prompt, one streamed sentence, then close. |
| `long-tools-approval.json` | Reasoning, two tool reads, a command that needs approval (`answer` expected), its output, an edit, then a ~1.2 KB markdown answer in ~220 deltas. |
| `ui/ui-tour.json` | UI e2e: reasoning, a read, a command with output, an edit, a subagent with nested items, usage, a markdown answer; then a second turn (attachments). |
| `ui/ui-approvals.json` | UI e2e: one request of every kind (command, file-change denied with feedback, file-read, permission, questions, MCP elicitation), each answer checked. |
| `ui/ui-queue.json` | UI e2e: a steer during a streaming turn, the queued prompt as the next turn, then `interrupt`. |
| `ui/ui-short.json` | UI e2e: one short answer about a second after the prompt. |
| `ui/ui-direct.json` | UI e2e over the direct listener (`e2e/direct.spec.ts`): a streamed answer, one command approval, then a second turn sent while a route dies (delivered once). |
| `background-task.json` | A background command keeps streaming after `turn_completed`. Its output routes to the task's item by key until the client sends `stop_task`. |

The fixtures are synthetic and their timings are picked by hand, not measured: first token
about 0.4 to 0.5 s after the turn starts, deltas 15 to 40 ms apart, and command output in bursts.
When M1 records real Claude, Codex and ACP sessions, those recordings go beside these files under
their own protocol names.

## Recorded Claude sessions (`claude/`, protocol `claude.stream-json`)

These are real `claude -p --input-format stream-json` sessions recorded on the cheapest model
by the ignored test `record_live_sessions` in `crates/tandemd/tests/claude_fixtures.rs`. To
re-record, run `TANDEM_RECORD_CLAUDE=1 cargo test -p tandemd --test claude_fixtures -- --ignored`;
`TANDEM_RECORD_ONLY=a,b` limits the run to the named scenarios. Each `.ndjson` holds the
transcript header followed by one entry per line:

- `expect_outbound` is a raw frame the driver wrote to stdin.
- `emit_inbound` is a raw frame the CLI printed.
- `metadata.script` holds the `SessionCommand`s and the event that triggered each one.

`replay_recorded_sessions` replays each file offline through a fresh driver. Every frame the
driver writes must equal the recording exactly, and the adapter events must equal
`<name>.events.json` (re-bless with `TANDEM_BLESS=1`). The recorder applies these changes:

- **Fixed ids.** Request ids and uuids get the `00000000` prefix.
- **Scrubbing.** Identity fields (email, org, account ids), credential expiry times, pids, and
  the cwd/home paths are replaced. Long catalog lists are truncated.

| File | Scenario |
|---|---|
| `ok-turn` | "Reply with the word ok." |
| `tool-approval` | `ls > listing.txt` asks for approval and is accepted. |
| `tool-denied` | `touch` is declined with feedback, and the model reports that it failed. |
| `interrupt` | Interrupted after the third text delta (`cancel_queued`), then a recovery turn. |
| `ask-user-question` | AskUserQuestion, answered "Tea". |
| `model-and-mode` | `set_model` sonnet + effort low, then `set_permission_mode` acceptEdits, with no turns. |

## Recorded Codex sessions (`codex/`, protocol `codex.app-server`)

These are real `codex app-server` 0.173.0 sessions (`gpt-5.6-luna`, effort low,
`approval-required`) recorded through tandemd's Codex driver by the ignored test
`record_live_sessions` in `crates/tandemd/tests/codex_fixtures.rs`. To re-record, run
`TANDEM_RECORD_CODEX=1 cargo test -p tandemd --test codex_fixtures -- --ignored`. The test uses
the dev install at `~/.local/share/tandem-dev/codex/codex` and the dev `CODEX_HOME` at
`~/.local/share/tandem-dev/codex/home` (override them with `TANDEM_CODEX_BIN` and
`TANDEM_CODEX_HOME`). It never touches `~/.codex`, though the dev home links to its `auth.json`.

Each file has one app-server process: `initialize`, model and rate-limit discovery,
`skills/list`, `thread/start`, the turns, and `thread/unsubscribe`. The `initialize` client
version is `"$any"`. Identity fields, the installation id and paths are scrubbed, and long
catalogs are truncated. Codex's own ids (thread, turn and item uuids) are kept as recorded.
The goldens merge adjacent text deltas for the same item, because how a backlog coalesces
depends on timing.

| File | Scenario |
|---|---|
| `ok-turn` | "Reply with the word ok." |
| `command-approval` | `touch` asks for approval (`item/commandExecution/requestApproval`) and is accepted. |
| `command-declined` | `touch` is declined with feedback. The feedback follows as a `turn/steer` once the item settles. |
| `interrupt` | `turn/interrupt` at the first text delta, then a recovery turn. |
| `steer` | A long count steered mid-turn with `expectedTurnId`. |
| `rollback` | APPLE, then PEAR, then `Rollback{before_turn_id: "$turn:2"}` (`thread/revert{beforeTurnId}` by the PEAR turn's real id; `$turn:N` is replaced with the Nth reported turn id), then a turn that answers "APPLE" only. |
| `rollback-check` | Not a session: `Harness::check_rollback` right after `rollback` (`thread/read`, `thread/turns/list` with `itemsView: notLoaded`). `metadata.checks` holds a plan dropping the newest turn (accepted) and one naming the reverted PEAR turn (refused); `rollback_check_replays_against_the_recorded_turn_list` replays both offline. |

## Recorded ACP sessions (`acp/`, protocol `acp.jsonrpc`)

These are real sessions with the ACP TypeScript SDK's example agents, which need no account
and no network. `agent.ts` speaks v1. `dual-version-agent.ts` speaks v2 when offered, and the
driver detects v2 from the shape of the `initialize` answer. The ignored test
`record_live_sessions` in `crates/tandemd/tests/acp_fixtures.rs` records them through the
driver. To re-record:

```sh
git clone https://github.com/agentclientprotocol/typescript-sdk && cd typescript-sdk
npm ci --ignore-scripts && npx tsc --project tsconfig.json --outDir out --noEmit false
TANDEM_RECORD_ACP=1 TANDEM_ACP_EXAMPLES=$PWD/out/examples \
  cargo test -p tandemd --test acp_fixtures -- --ignored
```

The `initialize` client version and the `session/new` cwd are `"$any"`, because a replay runs
in a fresh temporary worktree.

| File | Scenario |
|---|---|
| `v1-permission` | Text, a read tool call, then an edit that asks `session/request_permission` and is accepted. Ends with `end_turn`. |
| `v1-cancel` | The same turn, interrupted while the permission is pending. The permission is answered `cancelled`, the card is withdrawn, and the agent stops with `cancelled`. |
| `v2-permission` | A v2 turn: the prompt is acknowledged with a `messageId`, a v2 permission (`subject.toolCall`) is accepted, a whole `agent_message` arrives, and `state_update idle` ends the turn. |
