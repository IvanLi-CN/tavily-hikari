-- Index support for bounded retention on `core.scheduled_jobs`.
--
-- The retention pass deletes terminal rows (`success`/`error`/`failed`/`abandoned`/`stale`)
-- whose `finished_at` is older than the retention threshold. Neither existing index lets that
-- predicate become an index range condition:
--
--   * `idx_scheduled_jobs_queue_available (status, available_at, ...)` has no `finished_at`.
--   * `idx_scheduled_jobs_recent (COALESCE(started_at, queued_at) DESC, id DESC)` orders by a
--     different expression entirely.
--
-- `(status, finished_at)` matches the batch predicate exactly (`status = $1 AND finished_at <
-- $2`), so the candidate subquery walks only the rows inside the retention cut-off and stops
-- after `LIMIT` rows, instead of scanning the queue.
--
-- Plain `CREATE INDEX` is intentional. `sqlx::migrate!` runs every migration inside one
-- transaction, and `CREATE INDEX CONCURRENTLY` cannot run in a transaction block, so a
-- concurrent build is not expressible here. At the observed size (about 3.2M rows, ~1.1 GB)
-- this is a one-time build under the startup migration gate; where that is unacceptable, build
-- the index first out of band with
--
--   CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_scheduled_jobs_retention
--       ON core.scheduled_jobs (status, finished_at);
--
-- and the `IF NOT EXISTS` below then becomes a no-op.

CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_retention
    ON core.scheduled_jobs (status, finished_at);
