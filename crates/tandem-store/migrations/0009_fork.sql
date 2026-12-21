-- Thread fork (M6): where each run ended in its harness conversation, so a fork cut after a run
-- can continue natively (Claude `--resume S --resume-session-at <uuid> --fork-session`).
-- `native_session`: the harness session the run's turns ran in; `native_turn`: the id of the
-- run's last turn there (Claude: the uuid of its last main-loop assistant message). NULL when
-- the harness names no turns, or for runs from before this migration.
ALTER TABLE runs ADD COLUMN native_session TEXT;
ALTER TABLE runs ADD COLUMN native_turn TEXT;
