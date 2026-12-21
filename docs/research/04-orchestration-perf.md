# 04 - Orchestration, persistence, client sync and performance (T3 Code study)

Scope: how T3 Code (`/home/user/ref/t3code`, MIT, single-commit shallow clone at `7b7ca65f`)
models commands and events, what it persists in SQLite, how clients subscribe, resume and
share a thread, how it applies backpressure, how the web client renders a streaming transcript
without dropping frames, and what perf tooling and CI gates they run. The last section is a
concrete design for `tandemd` (Rust) and the Solid client.

All paths are relative to `/home/user/ref/t3code` unless absolute. Issue numbers refer to
`github.com/pingdotgg/t3code` (read with `gh issue view`). The git history in the clone is one
commit, so history evidence comes from issues and from code comments.

---

## 0. TL;DR

- **Shape.** Commands go in. A per-thread lock serializes them, and a pure "decide" step turns
  each one into events. One SQLite transaction then commits the events, the projection rows, a
  command receipt and any outbox side-effect intents. Live subscribers hear about it only after
  the commit, in commit order. A worker runs the side effects and feeds their results back as
  commands. (`docs/internals/01_architecture.md`, `apps/server/src/orchestration-v2/EventSink.ts`)
- **Projections, not the log, are the source of truth.** The event log keeps only a 1-day
  window. It serves reconnect replay and command-id retries, not rebuilds
  (`apps/server/src/orchestration-v2/ProjectionMaintenance.ts:68`).
- **Events are whole-entity upserts.** `message.updated`, `turn-item.updated` and `node.updated`
  each carry the entity's full state (`packages/contracts/src/orchestrationV2.ts:2301-2458`).
  This made coalescing easy, but storage grew with the square of message length: databases
  reached 14-58 GB (#21154, #21736, #30065). **This is the main thing not to copy.**
- **Sync is snapshot + sequence-cursor replay + live tail**, over Effect RPC with JSON frames on
  a WebSocket (permessage-deflate on). If the client is too far behind (more than 128 events,
  more than 1 MiB, or a cursor below the pruned point), it gets a bounded snapshot instead of a
  replay (`apps/server/src/orchestration-v2/ThreadStream.ts`, `apps/server/src/ws.ts:953-1188`).
- **Throughput control happens in layers.** The server coalesces whole-entity updates in a 50 ms
  window, and "paragraph" streaming releases text only at Markdown boundaries, at most every
  400 ms. Each subscriber's live buffer is capped at 1,000 items / 8 MB; overflow ends the stream
  with "resume from last sequence". RPC chunks need acks, with a window of 8. Raw command output
  bypasses the event store entirely and goes through a separate hub at 100 ms frames.
- **Web rendering.** LegendList virtualizes the timeline. Markdown is parsed by a WASM parser
  (`@pierre/words`) into a cached hast. Static parts render as innerHTML "islands", and React is
  used only for interactive nodes. While a message streams, it is split into blocks and only the
  last block re-renders.
- **Perf culture.** Three benchmark harnesses (server, web, mobile), all A/B-alternating with
  noise floors. A CI wire-byte budget test posts a comment on every PR. An event-loop stall
  monitor writes to an ndjson log. Render-count gates catch regressions that timing noise hides
  (`docs/internals/16_performance-regressions.md`).

---

## 1. Map of the code that matters

| Concern | Files |
| --- | --- |
| Command decide (pure, no I/O) | `apps/server/src/orchestration-v2/Orchestrator.ts` (18,627 lines) |
| Per-thread command serialization | `apps/server/src/orchestration-v2/ThreadCommandExecutor.ts`, `packages/shared/src/KeyedLock.ts` |
| Atomic commit + publish | `apps/server/src/orchestration-v2/EventSink.ts` |
| Event store (SQLite) | `apps/server/src/persistence/OrchestrationEventStore.ts`, `apps/server/src/orchestration-v2/EventStore.ts` |
| Projections | `apps/server/src/orchestration-v2/ProjectionStore.ts` (10,494 lines) |
| Command receipts (idempotency) | `apps/server/src/orchestration-v2/CommandReceiptStore.ts` |
| Outbox + side-effect worker | `apps/server/src/orchestration-v2/EffectOutbox.ts`, `EffectWorker.ts` |
| Provider event ingestion and batching | `apps/server/src/orchestration-v2/ProviderEventIngestor.ts`, `ProviderCommitBatch.ts`, `assistantStreaming.ts` |
| Provider process lifecycle | `apps/server/src/orchestration-v2/ProviderSessionManager.ts` |
| Checkpoints | `apps/server/src/orchestration-v2/CheckpointService.ts`, `apps/server/src/checkpointing/*` |
| Thread subscription / resume | `apps/server/src/ws.ts:953-1188`, `apps/server/src/orchestration-v2/ThreadStream.ts` |
| Live coalescing and buffer budget | `apps/server/src/orchestration-v2/ThreadLiveEventCoalescer.ts`, `LiveStreamBudget.ts` |
| Wire slimming | `apps/server/src/orchestration-v2/WireProjection.ts`, `threadHistoryPaging.ts`, `packages/contracts/src/orchestrationV2IdTable.ts` |
| Command output side channel | `apps/server/src/orchestration-v2/CommandOutputHub.ts` |
| RPC ack window / terminal output | `apps/server/src/terminal/OutputProtocol.ts` |
| Viewer refcount | `apps/server/src/orchestration-v2/ThreadViewers.ts` |
| SQLite setup and workers | `apps/server/src/persistence/Sqlite.ts`, `packages/shared/src/nodeSqliteClient.ts` |
| Schema | `apps/server/src/persistence/Migrations/055_OrchestrationV2.ts` + `Migrations/OrchestrationV2/*` (126 migrations total) |
| Client connection owner | `packages/client-runtime/src/connection/supervisor.ts`, `registry.ts` |
| Client thread state | `packages/client-runtime/src/state/threads.ts`, `orchestrationV2Projection.ts`, `threadHistoryMerge.ts` |
| Web transcript | `apps/web/src/components/chat/MessagesTimeline.tsx`, `apps/web/src/components/ChatMarkdown.tsx`, `chat/markdownRenderer.ts`, `chat/markdownStreamBlocks.ts`, `chat/markdownIslands.ts`, `apps/web/src/markdown/wordsHast.ts` |
| Perf tooling | `scripts/metrics/{core,server,web,mobile}`, `apps/server/integration/transferBudgetV2.integration.test.ts`, `TransferBudgetReport.integration.ts`, `.github/workflows/thread-transfer-report.yml`, `apps/server/src/observability/EventLoopMonitor.ts` |

---

## 2. Command / event model

### 2.1 Vocabulary (`docs/internals/00_glossary.md`)

- **Thread**: the durable conversation. It survives provider process exits.
- **Run**: one user-to-agent turn. It has a per-thread `ordinal`
  (`orchestration_v2_projection_runs` has a unique `(thread_id, ordinal)` index).
- **Run attempt**: a retry or restart of a run (`orchestration_v2_projection_run_attempts`,
  unique `(run_id, attempt_ordinal)`).
- **Node**: an execution tree node inside a run (assistant message, tool call, subagent).
  Nodes have `parent_node_id` and `root_node_id`.
- **Provider session / provider thread / provider turn**: the native agent runtime's own
  identifiers, kept in separate projections. This lets one app thread switch providers or hand
  off context (`context_handoffs`, `context_transfers`).
- **Turn item**: a timeline row (assistant_message, reasoning, command_execution, file_change,
  web_search, dynamic_tool, user_input_request, error, compaction, ...). It has a dense
  per-thread `ordinal` held in `orchestration_v2_turn_item_positions (thread_id, turn_item_id,
  ordinal)` with `UNIQUE(thread_id, ordinal)`. The ordinal is used for paging and gap math
  (`Migrations/OrchestrationV2/Foundation.ts:123`).
- **Runtime request**: an approval or user-input question from the agent, with a status.
- **Checkpoint scope / checkpoint**: workspace snapshots stored as hidden git refs under
  `refs/t3/orchestration-v2/checkpoints` (`CheckpointService.ts:37`).

### 2.2 Commands

- The command union is `OrchestrationV2Command` (`packages/contracts/src/orchestrationV2.ts:3437+`),
  for example `thread.create`, `message.dispatch`, `run.interrupt`, `queued-run.reorder`,
  `runtime-request.respond`, `checkpoint.rollback`, `thread.fork` and `provider.switch`.
- Every command carries a client-supplied `commandId`. `CommandReceiptStore.insertIfAbsent` runs
  inside the commit transaction. A retried command finds the existing receipt and returns the
  original result (`EventSink.ts:801-830`). Receipts are kept for as long as events are (1 day).
- Serialization: `ThreadCommandExecutor` is a `KeyedLock<ThreadId>`, plus a global deletion
  semaphore taken before any thread lock (`ThreadCommandExecutor.ts`). Subagent commands also
  take the parent's lock (`Orchestrator.ts:17680`).
- An acknowledgement means "intent committed", not "provider did it"
  (`docs/internals/01_architecture.md`). Clients must never auto-replay mutations after a
  reconnect (`docs/internals/09_connection-runtime.md`).

### 2.3 Events

`OrchestrationV2DomainEvent` (`packages/contracts/src/orchestrationV2.ts:2301`). Common base:
`{ id, threadId, runId?, nodeId?, driver?, providerInstanceId?, rawEventId?, occurredAt }`.
Types: `thread.created|archived|...|deleted`, `run.created|updated`,
`run-attempt.created|updated`, `node.updated`, `subagent.updated`,
`provider-session.detached`, `provider-thread.updated`, `provider-turn.updated`,
`runtime-request.updated`, `message.updated`, `turn-item.updated`, `plan.updated`,
`checkpoint-scope.created`, `checkpoint.captured`, `checkpoint.rollback-requested`,
`context-handoff.updated`, `context-transfer.created|updated`.

The key property is that nearly every `*.updated` event carries the **entire entity**. The client
reducer is just an upsert by id
(`packages/client-runtime/src/state/orchestrationV2Projection.ts:304-364`: `upsertEntity(base.runs, run)`).
This makes the reducer trivial and makes coalescing safe: the newest snapshot of an entity
replaces earlier ones. The cost is storage and bandwidth, covered in section 3.4.

### 2.4 Commit pipeline (`EventSink.ts`)

1. Under the thread lock, the orchestrator decides `events[]` and `effects[]`.
2. `commitThenPublishNow` (`EventSink.ts:332-358`) runs one SQLite transaction. Since #14365 it
   uses `BEGIN IMMEDIATE` through `withWriteTransaction`. The transaction does:
   - insert the receipt if absent (idempotency),
   - normalize events: assign turn-item positions, guard stale cancellations
     (`EventSink.ts:363-433`),
   - append the events (global `sequence INTEGER PRIMARY KEY AUTOINCREMENT`),
   - apply each event to the projection tables (`projectionStore.apply`),
   - record `last_sequence` in `orchestration_v2_projection_metadata`,
   - enqueue the outbox effects,
   - upsert the final receipt.
3. After the commit, still holding a **global publish semaphore**, it publishes to an in-process
   `PubSub` (`EventSink.ts:330-331`: "Serialize commit and publish; reordered publication makes
   clients drop earlier sequences"). Publication is uninterruptible once the transaction has
   committed.
4. `effectOutbox.notifyAvailable` wakes the worker.

Provider streams use a **batched** variant. `ProviderCommitBatch.ts` groups up to 64 events or
1 MiB into one shared transaction, with one savepoint per snapshot. It holds the transaction at
most 100 ms while other writers wait. It drops a superseded snapshot of the same entity if no new
entity appeared in between (`coalesce()`, lines 110-140). It ranks streams in tiers: **threads a
client is viewing** first, then main threads, then subagents, with 30 s starvation protection
(`ProviderCommitBatch.ts:259-276`, which uses `ThreadViewers.isViewed`).

### 2.5 Outbox effects (`EffectOutbox.ts`)

Effect kinds include `provider-turn.start`, `provider-turn.interrupt`, `provider-turn.steer`,
`provider-turn.restart`, `runtime-request.respond`, `provider-session.detach`,
`checkpoint.capture`, `provider-thread.rollback`, `thread-title.generate`, cleanups and
`delegated-tasks.stop`. Rows carry `status`, `attempt_count`, `available_at`, `lease_owner` and
`lease_expires_at` (`Migrations/OrchestrationV2/EffectCancellation.ts`). Effects come in two
classes:

- `REPLAY_SAFE_EFFECT_TYPES_AFTER_PROCESS_LOSS`: rerun them after a crash.
- `PROCESS_BOUND_EFFECT_TYPES` (start, interrupt, steer, respond): retire them on recovery and
  never replay them, because the provider process they targeted is gone
  (`EffectOutbox.ts:150-175`; `01_architecture.md`: "Effects tied to a lost provider process are
  retired on recovery rather than replayed").

Effects run per thread on an "effect lane", so the turn-end checkpoint capture orders ahead of
later steers, rollbacks and restores (`01_architecture.md`, "Turn completion and checkpoints").
A hung effect blocks its lane, so stops have hard timeouts (`EffectWorker.ts:771-773`, 30 s).

### 2.6 Run / turn lifecycle

- A run is `completed` when the provider turn ends. The checkpoint is captured afterwards as an
  outbox effect. Until that capture commits, readers show it as pending, and command decisions
  still treat the run as `waiting`. The UI must never show provider work as active because of
  late finalization (`01_architecture.md`).
- Steers join a running turn, and other messages queue (`queued-run.*` commands).
- `ProviderSessionManager.ts:94-118` sets these lifecycle constants:

  | Constant | Value |
  | --- | --- |
  | Idle session release | 2 min |
  | Idle release for adapters without native resume | 30 min |
  | Maximum idle pin | 4 h |
  | Interrupt timeout | 15 s |
  | Retry-stall timeout | 15 min |

  Releasing idle provider processes is what keeps memory bounded with many threads. #21354 shows
  what happens otherwise: Codex child threads that were never unsubscribed kept their MCP
  servers alive for the whole app-server lifetime.
- Session state in memory: `busyTurns`, `idleFiber`, `idleGeneration` and `openGeneration`
  counters guard against stale timers (`ProviderSessionManager.ts:349-371`).

---

## 3. Persistence (SQLite)

### 3.1 Connection setup (`apps/server/src/persistence/Sqlite.ts:66-100`)

```
PRAGMA busy_timeout = 5000;          -- CLI and server share the file (#5099)
PRAGMA foreign_keys = ON;
PRAGMA auto_vacuum = INCREMENTAL;    -- only on a fresh DB
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;         -- an app crash loses nothing; power loss may roll back the tail
PRAGMA checkpoint_fullfsync = ON;    -- macOS
PRAGMA temp_store = MEMORY;
PRAGMA journal_size_limit = 134217728;
-- then: DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;  (planner uses indexes, not stale stats)
```

Threading (`Sqlite.ts:107-118`, `packages/shared/src/nodeSqliteClient.ts:354-726`): a dedicated
**writer worker** thread (added after #30065, where 7-40 s event-loop stalls came from
synchronous writes), a **pool of reader workers** (WAL readers run concurrently), and a separate
connection that runs WAL checkpoints so writes do not wait on its fsync. In-process writes
serialize on a `Semaphore(1)` that queues without a timeout (comment in #46557).

### 3.2 Schema (v2 baseline: `Migrations/055_OrchestrationV2.ts` + `Migrations/OrchestrationV2/*`)

Application event log (the v2 rows were folded into the original table by
`Migrations/OrchestrationV2/ApplicationEventSource.ts`):

```sql
CREATE TABLE orchestration_events (
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,   -- one global sequence for all streams
  event_id TEXT NOT NULL UNIQUE,
  aggregate_kind TEXT NOT NULL,                 -- 'project' | 'thread'
  stream_id TEXT NOT NULL,
  stream_version INTEGER NOT NULL,              -- per-stream version (project events)
  event_type TEXT NOT NULL,
  occurred_at TEXT NOT NULL,
  command_id TEXT, causation_event_id TEXT, correlation_id TEXT,
  actor_kind TEXT NOT NULL,                     -- client | server | provider
  payload_json TEXT NOT NULL,
  metadata_json TEXT NOT NULL,
  application_event_version INTEGER NOT NULL DEFAULT 1
);
-- + idx (aggregate_kind, stream_id, stream_version) UNIQUE, (application_event_version, sequence),
--   agent stream/sequence index, command_id index
```

(`Migrations/001_OrchestrationEvents.ts`, `ApplicationEventSource.ts:36-44`,
`ApplicationEventSequenceIndexes.ts:14`.)

Projections: one table per entity, with **hot columns broken out for indexes and the full entity
in `payload_json`** (`055_OrchestrationV2.ts:53-305`): `..._projection_threads`, `_runs`,
`_run_attempts`, `_nodes`, `_provider_sessions`, `_provider_threads`, `_provider_turns`,
`_runtime_requests`, `_messages`, `_plans`, `_turn_items`, `_checkpoint_scopes`, `_checkpoints`,
`_context_handoffs`, `_context_transfers`, `_subagents`. Supporting tables:
`orchestration_v2_command_receipts`, `orchestration_v2_effect_outbox(_next)`,
`orchestration_v2_turn_item_positions`, and
`orchestration_v2_projection_metadata(projection_name, schema_version, last_sequence)`. The
metadata table also stores the `event-log-pruned-through` marker
(`OrchestrationEventStore.ts:38`).

Later migrations are mostly **indexes added after production scans** ("ShellIndexes",
"TurnStartReadIndexes", "ActiveTurnItemIndexes", 060 "ThreadSnapshotWindowIndexes", ...),
**count columns kept by triggers** (085 `TurnItemCounts`, 102 `ThreadItemCounts`) and an FTS
search index (069 `ThreadMessageSearch`). The perf doc requires that "Event-store sequence
cursors and startup recovery candidate selection must seek indexes rather than scan retained
history" (`16_performance-regressions.md`, "Persistence and background work invariants"). Some
queries force an index with `INDEXED BY`, because the planner otherwise scanned every v2 event
(`OrchestrationEventStore.ts:466-492`).

### 3.3 Retention and pruning

- `RETAINED_EVENT_HISTORY = Duration.days(1)` (`ProjectionMaintenance.ts:68`). Older events that
  the projections already cover are deleted in batches of 50, because a 500-row batch held the
  writer for about 400 ms (`ProjectionMaintenance.ts:70-76`).
- Before deleting, pruning publishes its boundary (`prunedThroughSequence`). A resume request
  below the boundary gets a snapshot (`ws.ts:1101-1106`, `1147-1164`).
- Deleted threads become tombstones. Content tables are purged and metadata tables kept
  (`DELETED_THREAD_CONTENT_TABLES`, `ProjectionMaintenance.ts:82-96`).
- Consequence (`01_architecture.md`): "projections cannot be rebuilt from scratch from the log.
  Retained events must remain decodable across upgrades". A projection bug therefore needs a
  data-repair migration: 046, 066, 077 and 096 are all `Repair*` migrations.

### 3.4 Pitfalls T3 hit in persistence (with evidence)

| Problem | Evidence | Lesson |
| --- | --- | --- |
| Whole-entity snapshot per stream chunk makes the log grow with the square of message length | #21154: 17 GiB DB, 2.55 M event rows, 1.2-1.8 GB/day, `node.updated` = 1.21 M rows / 1.94 GB in two days; #21736: 58 GiB DB; #30065: 14.4 GB, which compacted to 5.2 GB | Persist **appends/deltas** or persist on block boundaries. Never persist a full copy per token. |
| Large prompts repeated in every subagent/turn-item update | `promptSequence` back-reference hack (`OrchestrationEventStore.ts:308-319`), prune must scan references (`ProjectionMaintenance.ts:118-140`) | Store a large immutable blob once and reference it by id or hash. |
| Synchronous SQLite writes on the main event loop | #30065: `sql.transaction` up to 126 s, `EventSink.write` 138 s, clients disconnected | The writer gets its own OS thread. The network path must never wait on a disk sync. |
| Deferred `BEGIN` upgraded to a write mid-transaction makes `SQLITE_BUSY_SNAPSHOT` skip `busy_timeout` | #14365 (runs marked failed while the provider kept working) | Always `BEGIN IMMEDIATE` for write transactions. |
| `busy_timeout` never set | #5099 | Set it, and still treat BUSY as a retryable, user-invisible condition. |
| Startup migration exits on lock, crash-loops | #21736 | Wait and retry with a visible "DB in use by pid N"; refuse older CLIs on newer schemas. |
| Another tool opens the DB and holds a write lock | #46557 (a Windows scheduled task) | Ship a CLI that goes through the daemon, and use an owner lock file (`serverOwnership.ts`). |
| Stale planner stats cause scans | `Sqlite.ts:91-98` deletes `sqlite_stat1` | Index-first; verify plans with `EXPLAIN QUERY PLAN` tests. |
| Startup recovery holds a write transaction for minutes | #23372 | Recovery runs in bounded batches and never in one long write transaction. |

---

## 4. Client sync protocol

### 4.1 Transport

- Effect RPC over WebSocket. Frames are JSON objects
  `{"_tag":"Request"|"Chunk"|"Ack"|"Exit"|"Pong",...}` (`apps/server/src/ws.ts:4086`
  `RpcSerialization.layerJson`; client `packages/client-runtime/src/rpc/session.ts:307`).
- `perMessageDeflate: true` **with context takeover**, so small frames compress well against the
  shared window (`apps/server/src/server.ts:416-420`).
- Heartbeat: the server sends `{"_tag":"Pong"}` every 20 s, because proxies close sockets after
  60 s idle (`apps/server/src/socketHeartbeat.ts:5-10`).
- **Stream ack window** (`apps/server/src/terminal/OutputProtocol.ts`): for `subscribeThread`,
  `subscribeShell` and server-config, the server acks on the client's behalf until 8 chunks are
  outstanding. The comment explains why: "One ACK round trip per chunk stalls sync on
  high-latency links". Terminal streams also cap bytes at 64 KiB in flight.
- One connection owner per environment (`packages/client-runtime/src/connection/supervisor.ts`).
  It uses jittered, capped exponential backoff that resets only after a stable connection.
  Foreground or network-change signals *probe* the existing session before replacing it,
  because OS offline reports are often wrong (`09_connection-runtime.md`).
- Transport health and data freshness are tracked separately. Shell and thread subscriptions
  each have their own sync state, so a failed subscription is never shown as "reconnecting".

### 4.2 Thread subscription (`ws.ts:953-1188`)

Request:

```ts
subscribeThread({
  threadId,
  afterSequence?,            // resume cursor (last applied sequence)
  requestCompletionMarker?,  // ask for {kind:"synchronized"} after catch-up
  acceptBoundedSnapshot?,    // windowed snapshot with history cursor
  acceptDeferredWork?,       // finished turns' work rows deferred
  acceptCompactTurnItems?,   // omit duplicate local-visible items
  acceptDedupedBodies?,      // shared bodies sent once
  acceptCompactIds?,         // id table: ids replaced by indexes into `ids`
})
```

Stream items (`OrchestrationV2ThreadStreamItem`):

```ts
{ kind: "snapshot", snapshotSequence, projection, historyCursor?, hasMoreHistory?,
  latestLocalTurnOrdinal?, turnItemsOmitLocalVisible?, idTable? }
{ kind: "event", sequence, event }           // event already slimmed for the wire
{ kind: "unknown-event", sequence, eventType } // version skew: client skips but advances cursor
{ kind: "synchronized" }
```

Resume algorithm, as written:

1. If `afterSequence` is set: `highWater = latestAgentSequence(threadId)`.
2. If `afterSequence > highWater`, or (`afterSequence < highWater` and
   `afterSequence < prunedThrough`): send a snapshot.
3. If replay stats show `eventCount > 128` or `rawPayloadBytes > 1 MiB`: send a snapshot.
4. If the replay contains a `thread.created` and the thread exists: send a snapshot.
   (The thread was recreated, for example by an import.)
5. Read the replay. Recheck `prunedThrough`, because pruning may have run during the read.
6. Coalesce whole-entity updates and cut at the last `thread.deleted`.
7. `decideThreadResume` rechecks count and encoded bytes, then sends `replay ++ [synchronized] ++
   live(from highWater)`.

Otherwise the server sends `snapshot ++ [synchronized] ++ live(from snapshotSequence)`. Constants
are in `ThreadStream.ts:18-24`. An idle thread whose cursor equals its high-water mark replays
nothing. The budget test checks that an idle resume costs at most 200 bytes and one message
(`TransferBudgetReport.integration.ts:144-150`).

Snapshot windows (`threadHistoryPaging.ts:16-45`): stop at 1 MiB encoded, or at 10 user turns or
500 rows of a user-turn window, otherwise at 75 rows. Older history pages by an opaque cursor of
at most 4 KB. **Jump far back**: a client that can draw gaps sends `detach`. It gets only the page
around the target, and the skipped rows are recorded as a gap. `THREAD_HISTORY_DETACH_MIN_ROWS =
1000`, lead rows 350, trailing rows 30 (`threadHistoryPaging.ts:514-520`,
`packages/client-runtime/src/state/threadHistoryMerge.ts`).

Wire slimming (`WireProjection.ts:25-31`): checkpoint file lists are capped at 200 entries,
detail strings at 32 KiB, dynamic tool values at 16 KiB, on-demand fetches at 256 KiB. Raw tool
bodies are never on snapshots; diffs and exports fetch them on demand
(`16_performance-regressions.md`). The ID table opt-in replaces `id`/`*Id`/`*Ids` values with
indexes into an `ids` table. Without it, a 95 KB history page is 130 KB
(`orchestrationV2IdTable.ts`, `TransferBudgetReport.integration.ts:115`).

### 4.3 Live path and backpressure, end to end

```
provider stdout --> adapter --> [assistantStreaming filter: paragraph mode, <=1 per 400 ms,
                                 idle flush 800 ms]                        (assistantStreaming.ts)
                 --> ProviderCommitBatch (<=64 ev / 1 MiB / 100 ms hold, entity coalesce,
                                          viewed-thread priority)          (ProviderCommitBatch.ts)
                 --> SQLite txn --> global publish lane --> PubSub
                 --> per subscriber: ThreadLiveEventCoalescer (50 ms window, <=512 pending,
                                     coalesces only streaming text / running tool items)
                 --> LiveStreamBudget (<=1000 items or 8 MiB retained; overflow fails the
                                       stream: "Resume from the last received sequence")
                 --> RPC Chunk, ack window 8 --> WebSocket (deflate)
command output  --> CommandOutputHub (bypasses events; 100 ms frames; >16 KiB pending
                                      => send whole tail; 500 ms after a replace)
```

- `ResponseStreamingMode = "turn" | "paragraph"` with default `"paragraph"`
  (`packages/contracts/src/settings.ts:1186, 1451`). **T3 has no token-level streaming
  mode.** Text is released at Markdown boundaries so the client never renders a half-built
  table or fence (`assistantStreaming.ts:166-173`, `216-280`).
- Coalescing keeps each surviving update at its original sequence. A resume cursor therefore
  never skips an unrelated earlier update (`ThreadLiveEventCoalescer.ts:49-76`).
- "Never route output deltas through `turn_item.updated`—a busy command would flood the event
  store and stall every thread" (`16_performance-regressions.md`). Clients subscribe to command
  output only while that row is expanded.
- Background awareness and settlement work coalesces per thread and ignores high-frequency
  deltas (`16_performance-regressions.md`).

### 4.4 Client-side state (`packages/client-runtime/src/state/threads.ts`)

- Mounted consumers share **one live stream per thread**. A short-lived cache keeps the
  projection and its cursor for fast back navigation (`09_connection-runtime.md`).
- The cursor and the data are committed together, and only after an update completes. A
  cancelled scope must never cache a cursor whose event has not reached the data yet
  (`threads.ts:334-342`).
- Items are deduped by `sequence` (`threads.ts:559-584`: `if (item.sequence <= sequence)
  continue`). The server subscribes before reading persisted events, so overlap is expected.
- A batch that changes nothing keeps the same state object, so readers do not re-render
  (`threads.ts:672`).
- Items held until `synchronized` are applied together, so a replay-only resume renders once
  (`threads.ts:731-733`).
- Persistent cache: IndexedDB on web (`apps/web/src/connection/storage.ts`) and SQLite on mobile
  (`apps/mobile/src/persistence/mobile-database.ts`). The cache is written **only once a run
  settles**, to keep encoding off the streaming path (`threads.ts:505-507`). A warm cache seeds
  `afterSequence`, so reopening a thread costs a replay rather than a full download
  (`threads.ts:304-305`).
- A cold open tries the socket snapshot once. Later cold attempts use HTTP, which can tell a
  missing thread apart from a failure (`threads.ts:1086-1088`).
- A stream defect (an event the client cannot decode) parks the subscription. The retry loads a
  full snapshot instead of replaying the same poison event (`threads.ts:1096-1099`).

### 4.5 Many clients on one thread

- Each client has its own subscription and its own coalescer and budget. All of them read the
  same committed PubSub. Because publication is serialized after commit, every client sees the
  same order.
- `ThreadViewers` (`ThreadViewers.ts`) refcounts subscribers per thread
  (`ws.ts:2444-2447`: `threadViewers.view(threadId)` inside the subscription scope). The count is
  used to prioritize viewed threads in provider commit batching. It also carries a per-viewer
  preview theme.
- Guests (multiplayer) get the same `OrchestrationV2ThreadStreamItem`s wrapped in
  `GuestStreamEvent {view|thread|ended}`, starting with a snapshot on **every** reconnect
  (`packages/contracts/src/guestStream.ts`). Guests have no cursor resume.
- Shell (sidebar list) subscription: snapshots are partial (active navigation rows only). Resumes
  send deltas, and a resume at the head answers `{"resumable":true}` in 100 bytes or less
  (`TransferBudgetReport.integration.ts:157-162`). A missing shell row **never** proves deletion
  (`09_connection-runtime.md`).

---

## 5. Rendering without dropped frames (web)

- **Virtualization**: `@legendapp/list` (`apps/web/src/components/chat/MessagesTimeline.tsx:1442-1490`),
  with `estimatedItemSize={90}`, `maintainScrollAtEnd` (smooth only while working and not under
  reduced motion), `maintainVisibleContentPosition` turned off during restores and find, and
  `[overflow-anchor:none]`. Item types are bucketed by `log2(text.length/1000)`. Very long
  messages get their own type, because one size estimate per type caused nested-update loops
  (`MessagesTimeline.tsx:1648-1657`).
- Recycling pitfalls: recycled containers move a native text selection onto other rows, so
  selected rows are pinned with `alwaysRender` (`MessagesTimeline.tsx:1598-1630`). Rows need
  per-row context providers, otherwise thread context leaks across recycled rows
  (`MessagesTimeline.tsx:1310`).
- **Markdown cost**:
  - The parser is `@pierre/words`, a WASM module (`apps/web/src/markdown/wordsHast.ts`,
    `wordsWasm.d.ts`). It produces HTML, which is converted to hast.
  - Parse results go in an LRU of at most 500k source characters (about 10 MB, about 20 B of
    element per source character). One message cannot take more than a quarter of it
    (`chat/markdownRenderer.ts:18-43`). The comment says: "Parsing is most of the cost of
    rendering markdown."
  - Islands (`chat/markdownIslands.ts`): static subtrees become `innerHTML` strings, cached in a
    WeakMap per hast node. React components are used only for interactive elements such as
    code blocks, links, file chips and mermaid.
  - Streaming: `splitMarkdownBlocks` (`chat/markdownStreamBlocks.ts`) cuts the text at blank
    lines that close every open block. Blocks render keyed by index, so **only the last block
    re-renders** (`ChatMarkdown.tsx:2219-2260`). The cut is skipped when document-wide syntax is
    present: footnotes, reference definitions, raw HTML, display math, or duplicate heading
    slugs.
- React Compiler is mandatory. Every file must compile, enforced by a lint and a test
  (`apps/web/src/reactCompilerCoverage.test.ts`). Manual `useMemo` and `useCallback` are banned.
  Large long-lived components use `useStableCallback`, because V8 closure scopes kept old
  renders' data alive (`docs/internals/10_web-ui.md`, "Handlers in large components"). A Solid
  client avoids most of this class of problem because components run once.
- Mobile: also LegendList, plus `react-native-enriched-markdown`. Continuous Reanimated
  `withRepeat` animations starve React commits and freeze the screen, so looping animations use
  the RN `Animated` native driver (`16_performance-regressions.md`, "Mobile looping animations").

---

## 6. Perf measurement tooling (`docs/internals/16_performance-regressions.md`)

| Tool | What it does |
| --- | --- |
| `vp run report:server` (`scripts/metrics/server/server-metrics.ts`) | Server CPU, wakeups, RSS, heap and first-request latency against a fake Anthropic API plus the real `claude` CLI. `scaling` separates per-thread cost from fixed cost; `--soak <min>` fits heap slope; the `working` scenario runs many worktree threads editing at once with one client subscribed; `--stress` runs 20 reconnecting clients; the default reconnect is 3 devices x 10 threads. |
| `vp run report:client` (`scripts/metrics/web/*`) | Production build, a server seeded with **replayed threads (no paid model)**, a fake GitHub, headless Chromium driven like a person. Measures sidebar switch latency (first visit vs revisit), Event Timing paints, heap/DOM after GC, renderer CPU while a replayed turn streams. `--renders` counts React commits and renders per step with causes and **gates on counts**; `--trace` captures a CPU profile mapped through sourcemaps; `--soak` fits heap, DOM and listener growth with V8 tiers off. |
| `vp run mobile:metrics` | iOS simulator / Android emulator through real taps, JS and UI frame drops, Hermes heap soak. |
| `scripts/metrics/core` | Alternating A/B runner (A B, then B A), machine-load watcher, bootstrap comparison, A/A **noise floors** per metric (`noise ... --out floors.json`). "Isolated runs on a loaded machine say nothing." |
| CI wire budgets | `apps/server/integration/transferBudgetV2.integration.test.ts` fails CI on byte, row or message budgets. `thread-transfer-report.yml` posts a PR comment comparing against the main baseline. Budgets are about 7-30% above observed values, for example: measured turn 25 KB decoded / 8 messages, cold open of a long finished turn 420 KB / 151 rows, short-turn resume 13 KB, idle resume 200 B. Opt-in objects are typed `Required` against contracts, so a new client opt-in must be tested. |
| `scripts/profile-startup.mjs` | Cold start profile. |
| `EventLoopMonitor.ts` | Samples event-loop delay every 30 s, logs stalls of 2 s or more to `event-loop-stalls.ndjson` (256 KB cap), tells clients about stalls of 5 s or more (shown for 5 min). Used heavily in issues (#41997, #30065). |
| `ThreadTransportPerformance.test.ts` | Unit-level payload budget, for example live events omit command output. |

---

## 7. Other pitfalls worth remembering

- **Complexity concentration.** `Orchestrator.ts` is 18.6k lines and `ProjectionStore.ts` 10.5k.
  Command decisions, locks, delegation and recovery all live in one module. Many fixes are
  "recheck inside the transaction" guards (`EventSink.ts:360-433`), which suggests the decide
  step does not see a consistent state. Give each thread an owner that holds its state.
- **Ordering bug class.** Publishing out of commit order makes clients drop events, because they
  dedupe by sequence. T3 fixed this with a global publish lane.
- **Late finalization showing as "working".** Turn end and checkpoint are separate milestones.
  The UI uses server-owned settlement state, never local clocks.
- **Absence is not deletion.** Partial snapshots plus a delete-on-missing rule destroyed data, so
  deletion must be confirmed explicitly.
- **Version skew.** Old clients meet new event types (`unknown-event` passthrough). Downgrades
  leave unknown rows, which replay skips and resumes past (`ws.ts:1010-1011`).
- **Memory blowups** while the machine sleeps or runs many subagents (#2767 63 GB, #18485/#21354
  11.5 GB). Common causes: unbounded per-thread buffers, provider children never released, MCP
  servers kept alive.
- **Blocking pipes.** The server's stdout to the desktop parent blocked under IO pressure
  (#47002). Never write logs synchronously to a pipe that someone else drains. Use asynchronous,
  serialized log writes with rotation (`16_performance-regressions.md`).

---

## 8. Recommendation for tandem

Principles carried over from T3: commit before publish, publish in commit order, idempotent
commands with receipts, side effects through an outbox, process-bound effects never replayed,
snapshot + cursor + live sync, bounded replay with snapshot fallback, command output on a side
channel, wire budgets in CI, A/B perf harnesses with noise floors.

Changes from T3: store **deltas instead of whole-entity snapshots**, give each thread a single
owner (actor), keep the event log of durable facts permanently (it stays small once deltas are
handled), use a **binary envelope compressed before encryption**, and make token streaming a
first-class mode that the client can afford.

### 8.1 tandemd process architecture (Rust, tokio)

```
                    +--------------------------- tandemd ------------------------------+
 adapters           |  ThreadActor (1 tokio task per *loaded* thread)                  |
 (claude/codex/acp) |    owns: in-memory projection, seq counter, live ring buffer,    |
  --> AdapterEvent ->|          subscriber set, pending commands                       |
                    |    decide(cmd|adapter_ev) -> Vec<Event> (pure fn, unit-tested)   |
 clients            |    -> WriterHandle.commit(batch) --await--> publish(seq order)   |
  --> Command ------>|                                                                 |
                    |  SqliteWriter (1 OS thread, rusqlite, group commit)              |
                    |  ReaderPool (N OS threads, WAL readers) for snapshots/history    |
                    |  EffectWorker (outbox lanes per thread)                          |
                    |  Hub: per-connection Session -> per-subscription Outbox queues   |
                    +------------------------------------------------------------------+
```

- **ThreadActor** serializes everything for one thread: commands, adapter events and effect
  results. It replaces T3's KeyedLock plus recheck-in-transaction guards. Its `decide` is a
  pure function `fn decide(state: &ThreadState, input: Input) -> Decision { events, effects,
  receipt }`. Unload the actor after N minutes idle with no subscribers; the projection rows
  are enough to rehydrate. Cross-thread operations (fork, delete cascade, subagent parent) go
  through a small coordinator that messages actors in a fixed order (parent before child), the
  same as T3's lock ordering (`Orchestrator.ts:17680`).
- **SqliteWriter**: a dedicated thread owns the only write connection. Actors send
  `CommitBatch { thread_id, events, projection_ops, receipt, effects, reply: oneshot }`. The
  writer drains its channel and **group-commits** whatever is queued, up to 64 batches or
  1-2 ms, in one `BEGIN IMMEDIATE` transaction, then replies. This is T3's ProviderCommitBatch
  with less machinery. Pragmas as in T3 (§3.1), plus `mmap_size` and `cache_size` tuned.
  `synchronous=NORMAL` is the right trade-off. The network path never blocks on fsync.
- Publication happens in the actor after the writer replies. Since one actor owns a thread's
  sequence numbers, per-thread order is automatic. No global publish lane is needed.
- **ReaderPool** serves snapshots, history pages and search from WAL readers. It never runs on
  the tokio runtime threads (`spawn_blocking`, or dedicated threads with crossbeam channels).
- **Provider process lifecycle**: copy T3's idle release (2 min with native resume, longer
  without, hard pin cap). Make every child process and MCP server belong to a session scope
  that is torn down for certain (#21354). Process-bound effects are retired on daemon restart.

### 8.2 Event model

Two kinds of output, chosen deliberately:

1. **Durable events** (in the log, kept permanently): `thread.created`, `run.started`,
   `run.completed`, `item.started {item_id, kind, meta}`, `item.completed {item_id,
   final_digest}`, `request.opened/resolved`, `checkpoint.captured`, `message.user`, and so on.
   These are small and immutable.
2. **Append deltas** for streaming content: `item.text_appended {item_id, offset, text}` and
   `item.args_appended` for tool-call JSON. `offset` (in bytes) makes a delta idempotent and
   lets a gap be detected with no extra metadata.

Storage policy for deltas:

- In memory, the actor appends to the item's rope or `String`. Live subscribers get each delta
  (coalesced, §8.4).
- On disk, the item's projection row is updated at most every 250 ms or at a Markdown block
  boundary, whichever is first. The update is `UPDATE items SET text = text || ?, len = ?`
  (append, not rewrite). Write a single `item.text_appended` event per flush, holding the
  concatenated text since the last flush, so replay stays valid. Total bytes written per item
  are then about 1x its size, not size squared (compare #21154).
- When an item completes, write `item.completed`. The deltas for that item may then be
  compacted out of the log, since the projection has the full text.
- Large immutable blobs (prompts, tool results, images) go in a content-addressed `blobs` table
  (`sha256 -> zstd bytes`). Events reference them by hash. This replaces T3's `promptSequence`
  hack.

Because the log holds only facts and appends, it can be kept indefinitely, which allows
rebuilding a projection (T3 cannot do this) and makes "replay this thread" a perf fixture.
Size-cap pruning can come later.

### 8.3 SQLite schema (starting point)

```sql
-- one row per durable event or flushed delta; seq is per thread, gseq global
CREATE TABLE events (
  gseq        INTEGER PRIMARY KEY,           -- global order (shell / lists / audit)
  thread_id   BLOB    NOT NULL,              -- 16-byte UUIDv7
  seq         INTEGER NOT NULL,              -- per-thread, dense, starts at 1
  kind        INTEGER NOT NULL,              -- enum code, not TEXT
  item_id     BLOB,
  command_id  BLOB,
  at_ms       INTEGER NOT NULL,
  payload     BLOB    NOT NULL,              -- versioned binary (postcard/msgpack) or JSON
  UNIQUE (thread_id, seq)
) STRICT;
CREATE INDEX events_cmd ON events(command_id) WHERE command_id IS NOT NULL;

CREATE TABLE threads (
  thread_id BLOB PRIMARY KEY, project_id BLOB NOT NULL, title TEXT NOT NULL,
  head_seq INTEGER NOT NULL, status INTEGER NOT NULL, account_id BLOB,   -- multi-subscription
  provider TEXT, created_ms INTEGER, updated_ms INTEGER, archived_ms INTEGER, deleted_ms INTEGER,
  meta BLOB NOT NULL
) STRICT;
CREATE INDEX threads_list ON threads(project_id, archived_ms, updated_ms DESC);

CREATE TABLE runs (run_id BLOB PRIMARY KEY, thread_id BLOB NOT NULL, ordinal INTEGER NOT NULL,
  status INTEGER NOT NULL, started_ms INTEGER, ended_ms INTEGER, meta BLOB NOT NULL,
  UNIQUE(thread_id, ordinal)) STRICT;

CREATE TABLE items (                         -- timeline rows
  item_id BLOB PRIMARY KEY, thread_id BLOB NOT NULL, run_id BLOB,
  ordinal INTEGER NOT NULL,                  -- dense per thread: paging + gaps
  kind INTEGER NOT NULL, status INTEGER NOT NULL,
  text TEXT, text_len INTEGER NOT NULL DEFAULT 0,
  body_blob BLOB,                            -- sha256 into blobs for large tool output
  last_seq INTEGER NOT NULL,                 -- seq that last touched it
  meta BLOB NOT NULL,
  UNIQUE(thread_id, ordinal)) STRICT;

CREATE TABLE blobs (hash BLOB PRIMARY KEY, zstd BLOB NOT NULL, raw_len INTEGER NOT NULL) STRICT;
CREATE TABLE receipts (command_id BLOB PRIMARY KEY, thread_id BLOB NOT NULL,
  result_seq INTEGER NOT NULL, status INTEGER NOT NULL, error TEXT, at_ms INTEGER NOT NULL) STRICT;
CREATE TABLE outbox (effect_id BLOB PRIMARY KEY, thread_id BLOB NOT NULL, kind INTEGER NOT NULL,
  process_bound INTEGER NOT NULL, status INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
  available_ms INTEGER NOT NULL, lease_until_ms INTEGER, payload BLOB NOT NULL) STRICT;
CREATE INDEX outbox_ready ON outbox(status, available_ms);
```

Rules: integer enums and 16-byte ids, not TEXT (T3 uses TEXT ISO timestamps and TEXT ids
everywhere). Every hot query gets an `EXPLAIN QUERY PLAN` test that asserts `SEARCH ... USING
INDEX`. Migrations run inside the daemon only, behind an owner lock. The CLI talks to the daemon
and never opens the file.

### 8.4 Sync protocol

One logical connection per client. The carrier is SSH stdio, WebSocket or a relay stream. It
carries multiplexed **channels**.

Frame envelope (binary):

```
u8  frame_type   // HELLO, REQ, RES, SUB_ITEM, CREDIT, CANCEL, PING, PONG
u32 channel_id   // varint
u32 seq_or_req   // varint, meaning depends on type
bytes payload    // codec per channel (see below)
```

Handshake: `HELLO {proto_version, client_id, device, caps: [compact_ids, deltas_v1, ...],
resume: [{thread_id, after_seq}]}`, answered by `HELLO_ACK {server_version, caps}`. Capabilities
are negotiated once per connection, not per request as with T3's `accept*` flags.

Thread subscription: `SUB thread {thread_id, after_seq?, window: {max_rows, max_bytes}}`. The
server replies with one of:

- `SNAPSHOT {seq, window_items, history_cursor, has_more}`. In-progress items include their text
  so far.
- `REPLAY [events]`, when `after_seq >= retained_floor`, the count is 256 or less and the size is
  1 MiB or less. Delta events are merged per item on the server first.

Then `SYNCED {seq}`, then `LIVE` items `{seq, event}`. The client applies an item only if
`seq == last_seq + 1`. A gap triggers a resubscribe with `after_seq = last_seq`. If the server
dropped frames (see below), it sends `RESYNC {reason}` and closes the channel. T3 does the same
with "Resume from the last received sequence"; tandem makes it explicit.

**Streaming deltas on the wire**: `item.text_appended {item_id, offset, text}`. A client that
missed bytes sees `offset != local_len` and requests `GET item_text {item_id, from: local_len}`.
The whole stream never has to be resynced for one item.

**Codec decision**: send JSON payloads inside the binary envelope for v1, behind a codec byte.
Reasons:

- `JSON.parse` is native and fast on every client: WebView, Hermes and V8.
- Debuggability is worth a lot early on.
- T3's numbers show that compression plus slimming (ID tables, deduped bodies, omitted tool
  bodies) matter far more than the codec.

Leave room for `msgpack` (`rmp-serde` / `msgpackr`) per channel if the budget harness shows
decode time on phones dominating. Text deltas are already almost raw bytes.

**Compression and E2EE**:

- T3 depends on permessage-deflate with context takeover. Through an end-to-end-encrypted relay,
  compression has to happen inside the encrypted layer (compress, then encrypt), per direction,
  with a **streaming** compressor whose context persists across frames: `zstd` streaming with
  `flush` per frame, or deflate.
- Per-frame compression without a shared context loses most of the gain on small delta frames.
- Mind compression oracles (CRIME-style). Do not mix attacker-controlled and secret data in one
  compression context. Guests should get their own context, and auth tokens never go in
  compressed frames.

**Flow control (credits)**: each subscription channel has a credit window, for example 16 frames
or 256 KiB, and the client sends `CREDIT {channel, n}`. This is T3's ack window, kept for every
stream and not only terminals. When credits run out the server does not block the actor.
Instead the subscription's outbox **coalesces**:

- consecutive `text_appended` frames for the same item merge into one, with the offset kept,
- whole-entity status updates for the same item collapse to the latest,
- durable events are kept.

If the outbox still passes its cap (for example 2,000 frames or 8 MiB, like T3's
LiveStreamBudget), the server sends `RESYNC` and drops the subscription. The thread actor writes
to subscribers with `try_send` only. A slow phone can never slow the agent or other viewers.

Use per-subscriber bounded queues with merge-on-full. Do not use `tokio::sync::broadcast`: its
`Lagged` error loses information silently, and it cannot merge frames.

**Rate shaping at the source**: the actor batches deltas per item into frames every 16-33 ms
(one or two display frames) while a viewer is attached, and every 250 ms when there are no
viewers. Expose T3's "paragraph" mode as a user option, but make token-level streaming the
default for viewed threads. The client is built to handle it (§8.6).

**Command output and terminals**: a separate channel type with byte credits (T3:
`CommandOutputHub`, 100 ms frames, tail replace above 16 KiB). Raw output never enters the event
log. Only the final tail (capped) and a blob reference are stored on `item.completed`.

**Multiple clients and multiplayer**:

- Every client is a subscriber to the actor, with its own outbox and credits.
- Viewer refcount drives batching cadence and process priority, as with T3's ThreadViewers.
- Commands from any participant go through the same actor queue, so everyone sees one order.
- A command carries a `participant_id`, and events record `actor`, so the UI can show who
  steered.
- Guests use the same protocol with a capability-scoped token. Give them cursor resume as well;
  T3 sends guests a full snapshot on every reconnect.
- Presence and typing indicators are ephemeral frames on a per-thread presence channel and are
  never persisted.

**Commands**: `REQ {req_id, command_id (UUIDv7, client-generated), thread_id, body}`. The reply
`RES {req_id, receipt: {status, result_seq}}` is sent after the commit. A retry with the same
`command_id` returns the stored receipt. Clients never auto-retry after a reconnect without the
same `command_id`. Show optimistic user messages keyed by `command_id` until the matching event
arrives (T3: `apps/web/src/components/chat/optimisticUserMessages.ts`).

**Shell / thread list**: a separate subscription over `gseq`, using the same
snapshot/replay/live pattern. Snapshots are partial (active and recent rows). "Not in snapshot"
never means deleted.

### 8.5 Session-level resilience

- Heartbeat every 15-20 s in both directions. Liveness is "any frame received". On foreground
  or network change, probe with PING before reconnecting (T3 `supervisor.ts`).
- Keep one connection owner per daemon in the client, with jittered capped backoff that resets
  only after a stable connection.
- On reconnect, send all `resume` cursors in HELLO, so the server can start replays in parallel
  without extra round trips.

### 8.6 Solid client design

- **State**: one `createStore` per thread holding `{ head_seq, items: Record<id, Item>, order:
  id[], runs, requests }`. Apply incoming frames inside `batch()`, once per `requestAnimationFrame`.
  Frames received between animation frames are queued and applied together, so at most one
  reactive flush happens per display frame.
- Streaming text: each item's text is its own signal (`createSignal<string>` inside the item, or
  a store path). An append updates one text node's signal and nothing else. Solid's fine-grained
  updates mean no reconciliation of the list.
- Cursor and data are committed together. Persist to IndexedDB (web) or SQLite (Tauri, through a
  Rust command) **only when the run settles**, or every 30 s at most. Never encode on the
  streaming path.
- **Virtualization**: use `virtua` (it has Solid bindings and handles reverse/chat lists and
  dynamic sizes) or `@tanstack/solid-virtual`. Rules taken from T3's LegendList experience:
  - stick to the bottom only while the user is at the bottom,
  - turn off anchoring during programmatic jumps,
  - size estimates per item kind and length bucket,
  - keep rows with an active text selection mounted,
  - `overflow-anchor: none`.
- **Markdown**:
  - Parse in a **Web Worker** with a WASM build of `pulldown-cmark` or `comrak` (Rust, so it
    can be shared with the daemon for search snippets and exports). The worker produces an HTML
    string, sanitized in the worker with an allowlist.
  - The main thread sets `innerHTML` for static blocks and hydrates only the interactive islands
    (code-block copy, file links, mermaid) via small Solid components mounted into placeholders.
    This is T3's islands design without the React tree.
  - During streaming, split into blocks at closing blank lines (port
    `apps/web/src/components/chat/markdownStreamBlocks.ts`). Finished blocks are immutable and
    cached by a hash of their source text; only the tail block is re-parsed. Throttle tail
    re-parse to one per animation frame, and skip it if the worker is still busy (latest wins).
  - Syntax highlighting is lazy in the worker, only for visible blocks after the fence closes.
    Until then show plain monospace.
  - Keep an LRU parse cache of about 500k characters, as in T3.
- Command output rows subscribe to their output channel only while expanded.
- Mobile (Tauri iOS/Android) uses the same code. Target the low-end phone budget, decode off the
  main thread where possible, and avoid continuous CSS/JS animations next to a streaming list.

### 8.7 Performance budgets (set on day one, gate in CI)

Daemon (Linux devbox, release build):

| Metric | Budget |
| --- | --- |
| Adapter event in, frame out to a local subscriber, p99 | 5 ms or less, excluding the batching window |
| Commit latency (group commit), p99 | 3 ms or less; never more than 50 ms |
| Tokio worker poll stall | none over 10 ms (`tokio-metrics` / tracing); the T3 equivalent logs stalls of 2 s or more |
| Idle daemon RSS | 40 MB or less |
| Per loaded idle thread | 256 KB or less |
| Per streaming thread | 4 MB or less, excluding provider processes |
| DB bytes written per KB of streamed assistant text | 3 KB or less (amortized); regression test (T3's #21154 class) |
| Cold open of a 10k-item thread (snapshot window) | 30 ms or less server time; 100 KB compressed or less on the wire |
| Idle resume | 256 B or less, one frame |
| Short-turn resume | 16 KB or less decoded |

Client (desktop WebView; mid-range phone in parentheses):

| Metric | Budget |
| --- | --- |
| Keystroke to paint in the composer, p95 | 16 ms or less (33 ms) |
| Warm thread switch, p95 | 100 ms or less (200 ms) |
| Cold thread switch, p95 | 300 ms or less (600 ms) |
| Long tasks while streaming at 100 tokens/s | no long task over 50 ms; at most 1 dropped frame per second at 60 Hz |
| JS heap after 10k-item thread loaded and scrolled end to end, after GC | 150 MB or less (100 MB) |
| Heap growth per soak iteration after warm-up | about 0 (fit slope; fail above 0.5%) |

### 8.8 Measurement tooling to build in week one

1. **Scripted fake provider**, like T3's `evalbot` and its "replayed threads, no paid model".
   It replays recorded Claude, Codex and ACP transcripts at real or accelerated speed through the
   real adapter interface. Every benchmark and budget test runs on it.
2. **Wire budget integration test** (Rust): drives scenarios (cold open, long turn, idle resume,
   short-turn resume, many clients, shell resume). It counts frames, compressed bytes and decoded
   bytes, and asserts budgets kept about 10% above observed values. A CI job posts a
   PR-vs-main comparison comment (T3 `thread-transfer-report.yml`).
3. **Daemon bench** (`criterion` for the reducer, decide, codec and SQLite commit; plus a
   process-level harness):
   - scaling (N threads x M subscribers),
   - soak with an RSS slope fit,
   - the reconnect storm "3 devices x 10 threads",
   - `--stress` with 20 clients,
   - a DB growth check per streamed MB.
4. **Client harness** (Playwright against the production build, plus Tauri on device):
   - sidebar switch first visit vs revisit,
   - Event Timing paint latency,
   - long tasks and dropped frames via `PerformanceObserver` and rAF deltas,
   - heap after GC,
   - **reactive update counts** per step: Solid dev-mode `DEV.hooks` or a store-write counter,
     since counts are stable and catch what timing noise hides (T3 `--renders`).
5. **A/B runner with alternating order and A/A noise floors**, shared by every harness (T3
   `scripts/metrics/core`). Never compare runs from different machines or loads.
6. **Always-on observability**:
   - `tracing` spans with a rotating ndjson trace file, written asynchronously and never with
     blocking writes to a pipe (#47002),
   - a runtime stall watchdog that writes `stalls.ndjson` and tells clients, so "too busy" and
     "disconnected" can be told apart,
   - per-subscription queue depth and coalesce/resync counters exported as metrics.
7. **`EXPLAIN QUERY PLAN` tests** for every hot query, and a startup-recovery test on a 5 GB
   synthetic DB that asserts seeks rather than scans.

### 8.9 Concrete decisions list

- Per-thread actor plus a single SQLite writer thread with group commit; WAL;
  `synchronous=NORMAL`; `BEGIN IMMEDIATE`.
- Durable events and append deltas with byte offsets. No whole-entity snapshots per token.
  Content-addressed blobs.
- The log is kept permanently and projections can be rebuilt. Projections are still updated in
  the same transaction as the events.
- Per-thread dense `seq` for resume, plus a global `gseq` for the list.
- Command ids generated by the client (UUIDv7), receipts, ack after commit.
- Outbox with process-bound vs replay-safe effects; process-bound effects retired on restart.
- Binary envelope, JSON payload v1, negotiated capabilities, streaming compression inside the
  E2EE layer, credit-based flow control for every channel, merge-on-full outboxes, explicit
  `RESYNC`.
- Bounded snapshot windows (rows and bytes), cursor-paged history, gap-aware jumps.
- Command and terminal output on byte-credited side channels, never in the event log.
- Solid: one store per thread, rAF-batched apply, a signal per streaming text, virtua, WASM
  markdown in a worker, block-split streaming, static HTML islands.
- Budgets in §8.7 and tools in §8.8 exist before feature work.
