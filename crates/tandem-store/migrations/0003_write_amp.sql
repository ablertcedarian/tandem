-- Indexes that cost a page per commit and serve no query (docs/perf/store-write-amp.md).

-- No reader looks events up by op_id: re-sent ops are answered from `receipts`. Every
-- command's events carried it, so each command commit paid one page here.
DROP INDEX events_op;

-- `receipts_age` stays although only the hourly prune reads it: without it that prune scans
-- every receipt on the writer thread, inside a group commit (a scan that deletes nothing took
-- ~8 ms at 10k receipts and ~260 ms at 100k, vs ~1 ms with the index; tests/receipts_prune.rs),
-- against a commit p99 budget of 3 ms.
