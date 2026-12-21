-- Integration perf pass (docs/perf/integration-perf.md).

-- Thread lists that include archived threads, and title search, read threads newest first
-- across both the live and the archived group. Keyed on archived_ms itself, the archived
-- group was ordered by archive time, so those queries scanned every thread and sorted (with a
-- max(seq) seek per row: 12.5 ms at 5k threads). Keyed on (archived_ms IS NOT NULL), each
-- group stays in updated_ms order and the readers merge the two: same entries and the same
-- pages written per commit as before.
DROP INDEX threads_list;
CREATE INDEX threads_list ON threads(project_id, (archived_ms IS NOT NULL), updated_ms DESC);
-- Nothing rides after updated_ms: the implicit rowid must stay the next key, because the
-- lists break updated_ms ties by ascending rowid and an index column in between (deleted_ms,
-- title) brings back a sort step. Title search reads the table row per thread it walks; it is
-- a palette query bounded by its LIMIT (docs/perf/integration-perf.md has the cost).
DROP INDEX threads_recent;
CREATE INDEX threads_recent ON threads((archived_ms IS NOT NULL), updated_ms DESC);

-- Large uploads are stored as files next to the database (written and fsynced off the writer
-- thread); the row only records that. A 50 MB blob in a row held the single writer for its
-- whole commit, delaying every other commit (approvals included) behind it.
ALTER TABLE blobs ADD COLUMN in_file INTEGER NOT NULL DEFAULT 0;
