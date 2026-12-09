-- Indexes for the startup probes and the dashboard aggregates that still scan heaps.
--
-- `core.auth_token_logs` has no `created_at`-leading index at all. The rollup rebuild probe
-- (`SELECT MIN(created_at) FROM core.auth_token_logs WHERE created_at >= $1`) therefore walks
-- the whole retained log table: 3.1M rows, 3.8 s at production size. With this index the
-- min/max planner rule reads the first entry at or after the bound and stops.
--
-- `core.account_usage_rollup_buckets` aggregates are filtered by
-- `(metric_kind, bucket_kind, bucket_start)` and then read only `user_id` and `value`. The
-- existing metric index carries `user_id` but not `value`, so every matched row pays a heap
-- fetch: the 90-day active-user count and the ranking totals are the two slowest dashboard
-- aggregates (8.2M rows, 1.3 s / 2.0 s). `INCLUDE (value)` makes both index-only.
--
-- The covering index also subsumes `idx_account_usage_rollup_metric_lookup`: same key columns in
-- the same order, plus the included column. Dropping it keeps the rollup flush upsert at three
-- index writes per row instead of four and returns its ~1 GB of bloat.
--
-- The two `observability.request_logs` indexes are baseline indexes that a database migrated
-- from SQLite never received. Their absence is why the correlated day-seal probe walks
-- `request_logs_pkey` backwards from the newest row: it discards 47_811 rows per five-minute
-- window, 8.5 s per sealed day. Both statements keep the baseline definitions so a drifted
-- database converges on the same shape a fresh one gets, and a healthy database skips them.
--
-- sqlx applies migrations inside a transaction, so these builds are non-concurrent. On a
-- populated database, pre-build each index with CREATE INDEX CONCURRENTLY outside the migrator;
-- the IF NOT EXISTS clauses then skip the blocking build during startup. The drop is idempotent
-- for the same reason.

CREATE INDEX IF NOT EXISTS idx_token_logs_created_at
    ON core.auth_token_logs (created_at);

CREATE INDEX IF NOT EXISTS idx_account_usage_rollup_metric_cover
    ON core.account_usage_rollup_buckets (metric_kind, bucket_kind, bucket_start DESC, user_id)
    INCLUDE (value);

DROP INDEX IF EXISTS core.idx_account_usage_rollup_metric_lookup;

CREATE INDEX IF NOT EXISTS idx_request_logs_time
    ON observability.request_logs (created_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_request_logs_visibility_time
    ON observability.request_logs (visibility, created_at DESC, id DESC);
