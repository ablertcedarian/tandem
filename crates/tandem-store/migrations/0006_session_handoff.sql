-- Session durability, continued (integration): what the next session of a thread must do that
-- used to live only in the actor's memory, so an idle unload or a daemon restart between a
-- revert or a switch and the next turn no longer loses it.

-- Claude rolls back by forking (`--resume S --resume-session-at <uuid> --fork-session`): after
-- `git.revert`, the selection's next session forks `native_session_id` after this assistant
-- message. NULL: resume as is. Cleared once the fork's first turn persists its new id.
ALTER TABLE native_sessions ADD COLUMN fork_at TEXT;

-- A harness or account switch: the next fresh session of the thread gets a portable handoff
-- (SPEC §6) from where the conversation last ran (a label such as "Codex (default account)").
-- One row per thread with a handoff pending; removed when a run takes it.
CREATE TABLE thread_handoffs (
  thread_id    BLOB    PRIMARY KEY,
  handoff_from TEXT    NOT NULL,
  updated_ms   INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
