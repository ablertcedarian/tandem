-- Indexes for the store's hot reads that 0001 does not cover (each has an EXPLAIN QUERY PLAN
-- test in src/reader.rs).

-- Sidebar across all projects: newest first, archived threads split out.
CREATE INDEX threads_recent ON threads(archived_ms, updated_ms DESC);

-- Crash recovery: item.started events (kind 40) of a thread, to find items whose final row was
-- never written. Partial, so it costs one small entry per item rather than per event.
CREATE INDEX events_item_started ON events(thread_id, seq) WHERE kind = 40;
