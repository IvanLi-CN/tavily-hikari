-- Cover the two aggregates the hot read paths re-run on every tick.
--
-- Research drain wake (`upstream_reconciliation_research_drain_available_at`) groups
-- `core.api_key_transient_backoffs` by `key_id` over the two reconciliation scopes and a
-- `cooldown_until` floor. The base `(scope, cooldown_until)` index stops before `key_id`, so the
-- aggregate paid a heap fetch per backoff row to read the grouping key and the maximum.
-- Appending `key_id` moves the whole aggregate into the index. The two-column index stays: the
-- legacy schema bootstrap in `ensure_api_key_transient_backoffs_schema_pg` recreates it
-- unconditionally, so dropping it here would only bring it back on the next start.
--
-- `idx_backoffs_key_id` from 0005 carries the same three columns but leads with `key_id`, which
-- the aggregate does not filter on; the scope-leading order is what makes the scope list and
-- the `cooldown_until` floor an index condition instead of a filter over every backoff row.
--
-- Retained success window (`fetch_visible_request_log_success_count_tx_pg`) is a `created_at`
-- range plus a `visibility` equality over `observability.request_logs`, reduced to
-- `SUM(CASE WHEN result_status = ...)`. `idx_request_logs_time` and
-- `idx_request_logs_visibility_time` both stop before those two payload columns, so the
-- aggregate visited the heap for every log in the window. Including them makes the whole window
-- read index-only.
--
-- `visibility` leads rather than `created_at`. Both are index conditions, but a bare
-- `(created_at)` index is also a valid access path for the created_at-ordered GC existence
-- probes (`ORDER BY created_at DESC, id DESC`), and PostgreSQL then prefers it and pays an
-- incremental sort on `id` where `idx_request_logs_time` already delivers that order. Leading
-- with the equality keeps this index out of competition with the ordered walk.
--
-- A separate index rather than extra `INCLUDE` columns on `idx_request_logs_visibility_time`:
-- widening that one means dropping and rebuilding a live index non-concurrently on the highest
-- insert-rate table. A new index leaves the existing shapes untouched and can be pre-built with
-- `CREATE INDEX CONCURRENTLY`.
--
-- The partial body-GC index from 0010 is untouched: it is ordered by `(created_at, id)` and
-- restricted to rows that still carry a body, which this aggregate can never use.
--
-- Idempotent so a database that already carries either shape migrates cleanly. sqlx applies
-- migrations inside a transaction, so both builds are non-concurrent: pre-build them with
-- CREATE INDEX CONCURRENTLY outside the migrator on a populated database and the IF NOT EXISTS
-- below skips the blocking build during startup.

CREATE INDEX IF NOT EXISTS idx_backoffs_cooling_cover
    ON core.api_key_transient_backoffs (scope, cooldown_until, key_id);

CREATE INDEX IF NOT EXISTS idx_request_logs_success_cover
    ON observability.request_logs (visibility, created_at)
    INCLUDE (result_status);
