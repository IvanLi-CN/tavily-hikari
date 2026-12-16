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

CREATE INDEX IF NOT EXISTS idx_backoffs_cooling_cover
    ON core.api_key_transient_backoffs (scope, cooldown_until, key_id);

-- Retained success window (`fetch_visible_request_log_success_count_tx_pg`) is a `created_at`
-- range plus a `visibility` equality over `observability.request_logs`, reduced to
-- `SUM(CASE WHEN result_status = ...)`. `idx_request_logs_visibility_time` already carries the
-- key columns that predicate needs, but it stops before `result_status`, so the aggregate
-- visited the heap once per visible log in the window.
--
-- `result_status` becomes an INCLUDE payload on that index rather than a second index. A
-- `(visibility, created_at)` sibling would have duplicated its key columns on the highest
-- insert-rate table. The `id DESC` key tail stays, so every plan that chose this index before
-- still chooses it, including the newest-first per-visibility pages.
--
-- `CREATE INDEX` cannot run concurrently inside the migrator's transaction, so this rebuild is
-- blocking; on the current retained window it is a few seconds. To skip it on a much larger
-- table, build the widened shape with `CREATE INDEX CONCURRENTLY` first: the guard below only
-- drops a definition that still lacks the payload, and the `IF NOT EXISTS` then skips the
-- blocking build.
--
-- The partial body-GC index from 0010 is untouched: it is ordered by `(created_at, id)` and
-- restricted to rows that still carry a body, which this aggregate can never use.

DO $$
DECLARE
    definition text;
BEGIN
    SELECT pg_get_indexdef(indexrelid) INTO definition
      FROM pg_index
     WHERE indexrelid = to_regclass('observability.idx_request_logs_visibility_time');
    IF definition IS NOT NULL AND lower(definition) NOT LIKE '%include (result_status)%' THEN
        DROP INDEX observability.idx_request_logs_visibility_time;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS idx_request_logs_visibility_time
    ON observability.request_logs (visibility, created_at DESC, id DESC)
    INCLUDE (result_status);
