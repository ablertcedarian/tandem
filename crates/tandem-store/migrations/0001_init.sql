-- tandem store schema v1 (SPEC §4.2, R4 §8.3 + item_chunks).
-- Conventions: ids are 16-byte UUIDv7 blobs; enums are integers (codes in src/codes.rs, never
-- renumbered); times are Unix milliseconds; `meta` columns hold JSON for fields no query
-- filters on. Every table is STRICT.

CREATE TABLE projects (
  project_id  BLOB PRIMARY KEY,
  name        TEXT NOT NULL,
  path        TEXT NOT NULL,
  created_ms  INTEGER NOT NULL,
  deleted_ms  INTEGER,
  meta        BLOB NOT NULL
) STRICT;
CREATE UNIQUE INDEX projects_path ON projects(path) WHERE deleted_ms IS NULL;

-- One row per durable event. seq is per thread (dense, from 1); gseq orders everything for the
-- sidebar stream and audit.
CREATE TABLE events (
  gseq         INTEGER PRIMARY KEY,
  thread_id    BLOB    NOT NULL,
  seq          INTEGER NOT NULL,
  kind         INTEGER NOT NULL,
  item_id      BLOB,
  op_id        BLOB,
  principal_id BLOB,
  at_ms        INTEGER NOT NULL,
  payload      BLOB    NOT NULL,   -- codec tag + EventEnvelope body (tandem_proto::codec)
  UNIQUE (thread_id, seq)
) STRICT;
CREATE INDEX events_op ON events(op_id) WHERE op_id IS NOT NULL;

CREATE TABLE threads (
  thread_id        BLOB PRIMARY KEY,
  project_id       BLOB,             -- NULL for scratch threads
  title            TEXT NOT NULL,
  head_seq         INTEGER NOT NULL,
  status           INTEGER NOT NULL,
  harness          INTEGER NOT NULL,
  account_id       BLOB,
  parent_thread_id BLOB,
  tainted          INTEGER NOT NULL DEFAULT 0,
  created_ms       INTEGER NOT NULL,
  updated_ms       INTEGER NOT NULL,
  pinned_ms        INTEGER,
  archived_ms      INTEGER,
  deleted_ms       INTEGER,
  last_visited_ms  INTEGER,
  meta             BLOB NOT NULL     -- JSON: selection, worktree, native session ids per account
) STRICT;
CREATE INDEX threads_list ON threads(project_id, archived_ms, updated_ms DESC);
CREATE INDEX threads_pinned ON threads(pinned_ms) WHERE pinned_ms IS NOT NULL;

CREATE TABLE runs (
  run_id      BLOB PRIMARY KEY,
  thread_id   BLOB NOT NULL,
  ordinal     INTEGER NOT NULL,
  status      INTEGER NOT NULL,
  account_id  BLOB,
  initiator   BLOB,                  -- principal id
  started_ms  INTEGER NOT NULL,
  ended_ms    INTEGER,
  meta        BLOB NOT NULL,         -- JSON: outcome, usage, effective mode
  UNIQUE (thread_id, ordinal)
) STRICT;

-- Timeline rows. Written once at item.completed with the full text (large bodies go to blobs);
-- while an item streams, its text lives in memory and in item_chunks.
CREATE TABLE items (
  item_id     BLOB PRIMARY KEY,
  thread_id   BLOB NOT NULL,
  run_id      BLOB,
  ordinal     INTEGER NOT NULL,      -- dense per thread: paging and gap detection
  kind        INTEGER NOT NULL,
  status      INTEGER NOT NULL,
  author      BLOB,                  -- principal id
  text        TEXT,
  text_len    INTEGER NOT NULL DEFAULT 0,
  body_blob   BLOB,                  -- sha256 into blobs when the body is large
  last_seq    INTEGER NOT NULL,
  meta        BLOB NOT NULL,
  UNIQUE (thread_id, ordinal)
) STRICT;

-- Append-only text of in-progress items, flushed every >= 1 s with viewers (250 ms without) or
-- at a block boundary; deleted once the items row is written.
CREATE TABLE item_chunks (
  item_id     BLOB    NOT NULL,
  byte_offset INTEGER NOT NULL,
  text        TEXT    NOT NULL,
  PRIMARY KEY (item_id, byte_offset)
) STRICT, WITHOUT ROWID;

-- Content-addressed bodies: sha256 of the raw bytes -> zstd-compressed bytes.
CREATE TABLE blobs (
  hash     BLOB PRIMARY KEY,
  zstd     BLOB    NOT NULL,
  raw_len  INTEGER NOT NULL
) STRICT;

-- Idempotency: one row per (principal, op_id), kept 24 h, answers re-sent ops.
CREATE TABLE receipts (
  principal_id BLOB    NOT NULL,
  op_id        BLOB    NOT NULL,
  thread_id    BLOB,
  result_seq   INTEGER,
  status       INTEGER NOT NULL,
  response     BLOB,                 -- encoded RpcOk / RpcError to replay verbatim
  at_ms        INTEGER NOT NULL,
  PRIMARY KEY (principal_id, op_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX receipts_age ON receipts(at_ms);

-- Side effects decided by an actor, executed after commit. Process-bound effects are retired on
-- restart, never replayed.
CREATE TABLE outbox (
  effect_id      BLOB PRIMARY KEY,
  thread_id      BLOB    NOT NULL,
  kind           INTEGER NOT NULL,
  process_bound  INTEGER NOT NULL,
  status         INTEGER NOT NULL,
  attempts       INTEGER NOT NULL DEFAULT 0,
  available_ms   INTEGER NOT NULL,
  lease_until_ms INTEGER,
  payload        BLOB    NOT NULL
) STRICT;
CREATE INDEX outbox_ready ON outbox(status, available_ms);

CREATE TABLE principals (
  principal_id BLOB PRIMARY KEY,
  kind         INTEGER NOT NULL,
  name         TEXT    NOT NULL,
  noise_static BLOB,                 -- enrolled device / member key
  enrolled_ms  INTEGER NOT NULL,
  revoked_ms   INTEGER
) STRICT;
CREATE UNIQUE INDEX principals_key ON principals(noise_static) WHERE noise_static IS NOT NULL;

CREATE TABLE members (
  member_id    BLOB PRIMARY KEY,
  thread_id    BLOB    NOT NULL,
  principal_id BLOB    NOT NULL,
  role         INTEGER NOT NULL,
  joined_ms    INTEGER NOT NULL,
  removed_ms   INTEGER,
  UNIQUE (thread_id, principal_id)
) STRICT;
CREATE INDEX members_principal ON members(principal_id);

CREATE TABLE invites (
  invite_id   BLOB PRIMARY KEY,
  created_by  BLOB    NOT NULL,
  threads     BLOB    NOT NULL,      -- JSON array of thread ids
  role        INTEGER NOT NULL,
  max_uses    INTEGER NOT NULL,
  uses        INTEGER NOT NULL DEFAULT 0,
  knock       INTEGER NOT NULL,
  expires_ms  INTEGER NOT NULL,
  revoked_ms  INTEGER,
  secret_hash BLOB    NOT NULL       -- the secret itself is never stored
) STRICT;

CREATE TABLE accounts (
  account_id  BLOB PRIMARY KEY,
  harness     INTEGER NOT NULL,
  agent       TEXT,                  -- ACP agent id
  label       TEXT    NOT NULL,
  kind        INTEGER NOT NULL,
  is_default  INTEGER NOT NULL DEFAULT 0,
  home        TEXT,                  -- shadow home path; NULL = the harness default
  identity    TEXT,
  created_ms  INTEGER NOT NULL,
  meta        BLOB    NOT NULL
) STRICT;

-- Daemon and project settings; scope 0 = daemon (scope_id empty), 1 = project.
CREATE TABLE settings (
  scope       INTEGER NOT NULL,
  scope_id    BLOB    NOT NULL,
  key         TEXT    NOT NULL,
  value       TEXT    NOT NULL,      -- JSON
  updated_ms  INTEGER NOT NULL,
  PRIMARY KEY (scope, scope_id, key)
) STRICT, WITHOUT ROWID;
