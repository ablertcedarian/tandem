-- Session durability (SPEC §4.4, §5): what a thread needs to find its harness session again
-- after an idle unload or a daemon restart.

-- The harness's own session id per thread and per harness/account: Claude's `--resume` id,
-- the Codex thread id, the ACP session id. Kept per selection so a thread that switches
-- harness or account and back resumes the right conversation. Written only once a turn ran
-- in the session (a session with no turn has nothing to resume).
CREATE TABLE native_sessions (
  thread_id         BLOB    NOT NULL,
  harness           INTEGER NOT NULL,
  agent             TEXT    NOT NULL DEFAULT '',   -- ACP agent id; '' for Claude/Codex
  account_id        BLOB    NOT NULL,
  native_session_id TEXT    NOT NULL,
  updated_ms        INTEGER NOT NULL,
  PRIMARY KEY (thread_id, harness, agent, account_id)
) STRICT, WITHOUT ROWID;

-- Live harness processes held by `tandem-shim` (SPEC §4.4 Startup): one row per thread whose
-- session runs under a shim. The daemon re-attaches these at startup and replays the shim's
-- output from `stdout_offset`; `replay` (JSON) is what the actor needs to drop output it
-- already committed (native keys of items and requests started after the offset).
CREATE TABLE shim_sessions (
  thread_id         BLOB    PRIMARY KEY,
  harness           INTEGER NOT NULL,
  agent             TEXT    NOT NULL DEFAULT '',
  account_id        BLOB    NOT NULL,
  socket            TEXT    NOT NULL,
  shim_pid          INTEGER NOT NULL,
  child_pid         INTEGER NOT NULL,
  native_session_id TEXT,
  stdout_offset     INTEGER NOT NULL,
  replay            BLOB    NOT NULL,
  driver            BLOB    NOT NULL,              -- driver-specific re-attach state (JSON)
  updated_ms        INTEGER NOT NULL
) STRICT;
