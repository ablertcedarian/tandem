-- Thread rewind (M6): the harness turns each run ran, so `thread.rewind` can roll the
-- conversation back to before a run in threads without git checkpoints (which keep the same log
-- in their refs). JSON: harness, account, session, native turn ids, turns without an id. NULL
-- for runs from before this migration and runs cut off before they ended.
ALTER TABLE runs ADD COLUMN turn_log TEXT;

-- Items a rewind removed. Their `item.started` events stay in the log (clients replay it by
-- seq, so it keeps no holes); this keeps them from reading as in-progress items.
CREATE TABLE rewound_items (
  item_id   BLOB NOT NULL PRIMARY KEY,
  thread_id BLOB NOT NULL
) STRICT, WITHOUT ROWID;
