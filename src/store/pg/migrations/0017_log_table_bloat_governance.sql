-- Storage governance for the high-churn log and rollup tables.
--
-- Production evidence (`hikari`, PostgreSQL 18, 20 GB database):
--
-- | table                             | total   | heap    | index   | live      | dead    |
-- |-----------------------------------|---------|---------|---------|-----------|---------|
-- | core.forward_proxy_attempts       | 5277 MB | 1426 MB | 3851 MB | 3_564_012 | 0       |
-- | core.auth_token_logs              | 4120 MB |  682 MB | 3437 MB | 3_151_551 | 461_459 |
-- | core.account_usage_rollup_buckets | 3485 MB |  788 MB | 2696 MB | 8_303_331 | 506_028 |
-- | core.scheduled_jobs               | 1104 MB |  645 MB |  459 MB | 3_174_910 | 421_806 |
--
-- Two problems follow from that picture, and this migration fixes both without touching row
-- data or maintenance windows:
--
-- 1. Index maintenance far exceeds the reads. Most of the index bytes belong to keys that
--    duplicate another key exactly, or whose leading column only ever receives a constant
--    value, so the planner cannot use them for anything beyond a 100 %-selectivity lookup.
--    Every insert into these tables rewrites them, and every delete pass that produces the
--    dead tuples above removes their entries one at a time. The drops below remove that write
--    cost. Their space leaves `pg_relation_size` immediately (index files are unlinked at
--    commit); physical space only returns after a maintenance window.
--
-- 2. Default autovacuum triggers far too late. `autovacuum_vacuum_scale_factor = 0.2` means a
--    table must accumulate 20 % dead rows before the first vacuum, and Autoanalyze runs at the
--    same cadence. On these tables that is hundreds of thousands of dead tuples per pass.
--    `account_usage_rollup_buckets` never autovacuumed and `auth_token_logs` last did on
--    2026-12-07, while both carry hundreds of thousands of dead tuples. Moving the factors to
--    0.02 with a 5000-tuple threshold triggers at roughly a tenth of that, and ANALYZE follows
--    so the rollup and dashboard plans keep current statistics.
--
-- Idempotency: every DROP carries IF EXISTS and every SET (storage) rewrites the reloptions,
-- so the migration is safe to re-run and safe on a database where an operator pre-applied part
-- of it by hand. The drops take ACCESS EXCLUSIVE on the table for the catalog update only:
-- no table rewrite, no scan.
--
-- Reclaim ordering matters: dropping an index frees its pages inside the *relation*, but the
-- filesystem only gets the bytes back when the now-small relation is rewritten (or when a
-- later table rewrite reuses those pages). The `pg_repack`/`VACUUM FULL` choice for that step
-- stays an operator decision, documented in
-- `docs/solutions/operations/pg-table-bloat-governance.md`.

-- ---------------------------------------------------------------------------
-- 1. Exact duplicates subsumed by another index
-- ---------------------------------------------------------------------------

-- `account_usage_rollup_buckets` is keyed PRIMARY KEY (user_id, metric_kind, bucket_kind,
-- bucket_start). This index holds the identical key with a DESC sort flag on the last column,
-- so the planner has no predicate it can serve that the primary-key btree cannot, and every
-- rollup flush wrote it for nothing. 0013 already dropped the sibling
-- `idx_account_usage_rollup_metric_lookup` after creating the covering
-- `idx_account_usage_rollup_metric_cover`; this is the remaining duplicate.
DROP INDEX IF EXISTS core.idx_account_usage_rollup_lookup;

-- `auth_token_logs` keeps two effect-code indexes keyed on the single leading constant column,
-- `key_effect_code`, `binding_effect_code` and `selection_effect_code` hold only the canonical
-- effect codes (`none` included), so `code = 'none'` matches most of the table and any other
-- value is a 100 % selectivity estimate for the planner. Both keys are therefore unusable for
-- a selective probe: the token log list reaches those columns through `token_id` or `result`
-- leading keys, and the effect-bucket migration (0013-era rebuild) walks `created_at`.
-- Evidence required before dropping on a live database: `idx_scan = 0` in
-- `pg_stat_user_indexes` since the last stats reset, and no plan in
-- `pg_stat_statements` planned through either key.
-- NOT DROPPED, and must not be without a replacement: the `auth_token_logs` effect keys lead
-- with `token_id`, not with a constant column.
--   idx_token_logs_binding_effect_time   (token_id, binding_effect_code,   created_at DESC, id DESC)
--   idx_token_logs_selection_effect_time (token_id, selection_effect_code, created_at DESC, id DESC)
-- The surviving `idx_token_logs_token_time (token_id, created_at DESC, id DESC)` lacks the effect
-- column, so it cannot serve the token log list, its total count, or the `LIMIT 1` exists probe
-- once they add `binding_effect_code = $n` / `selection_effect_code = $n`
-- (`src/store/key_store_token_logs_pg.rs`). Dropping them forces a scan of every log of that
-- token in the retention window. Their extra write cost is the price of that filter, not waste.

-- `forward_proxy_attempts` is append-only and its two indexes differ only in key order:
--   idx_forward_proxy_attempts_proxy_time (proxy_key, occurred_at)
--   idx_forward_proxy_attempts_time_proxy (occurred_at, proxy_key)
-- Every reader (`src/forward_proxy/storage.rs`) filters `occurred_at >= $1 [AND < $2]` and then
-- groups by `proxy_key`, and the liveness check probes one `proxy_key` over a time window. Both
-- shapes are served by the range-first key alone; the leading `proxy_key` in the first one is
-- the near-unique equality case, so the planner reads `occurred_at` first either way. Keep
-- `time_proxy` and the primary key.
DROP INDEX IF EXISTS core.idx_forward_proxy_attempts_proxy_time;

-- NOT DROPPED: the `request_logs` effect keys are the only indexes that support the admin
-- request-log page filters. PostgreSQL keeps MCV statistics for these text columns, so a rare
-- effect code is an equality with a good selectivity estimate, and the dropped key would be a
-- contiguous newest-first range for exactly that code.
--   idx_request_logs_binding_effect_time   (binding_effect_code,   created_at DESC, id DESC)
--   idx_request_logs_selection_effect_time (selection_effect_code, created_at DESC, id DESC)
-- Both `src/store/key_store_request_logs_and_dashboard_pg.rs` pages (cursor and offset) and the
-- `LIMIT 1` exists probe filter on the effect column and order by `created_at DESC, id DESC`.
-- Without them the planner walks the whole retention window newest-first and heap-fetches every
-- non-matching row until it collects `LIMIT` matches.
--
-- `idx_request_logs_key_time (api_key_id, created_at DESC)` stays, `idx_request_logs_time` stays
-- next to `idx_request_logs_visibility_time` for the unconditional newest-first walks, and
-- `idx_request_logs_auth_token_time` stays for the per-token admin filter.

-- ---------------------------------------------------------------------------
-- 2. Autovacuum cost model for the high-churn tables
-- ---------------------------------------------------------------------------

-- `smallint` bounds: the *_threshold and *_multiplier options are smallint integers, the scale
-- factors are real. Values here stay well inside both ranges.
--   vacuum:    5000 tuples + 2 %  (default 50 + 20 %)
--   insert:   20000 tuples + 5 %  (default 1000 + 20 %, no-op for a zero-delete table)
--   analyze:   5000 tuples + 2 %  (default 50 + 10 %)
ALTER TABLE core.auth_token_logs SET (
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 5000,
    autovacuum_vacuum_insert_scale_factor = 0.05,
    autovacuum_vacuum_insert_threshold = 20000,
    autovacuum_analyze_scale_factor = 0.02,
    autovacuum_analyze_threshold = 5000
);
ALTER TABLE observability.request_logs SET (
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 5000,
    autovacuum_vacuum_insert_scale_factor = 0.05,
    autovacuum_vacuum_insert_threshold = 20000,
    autovacuum_analyze_scale_factor = 0.02,
    autovacuum_analyze_threshold = 5000
);
ALTER TABLE core.forward_proxy_attempts SET (
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 5000,
    autovacuum_vacuum_insert_scale_factor = 0.05,
    autovacuum_vacuum_insert_threshold = 20000,
    autovacuum_analyze_scale_factor = 0.02,
    autovacuum_analyze_threshold = 5000
);
ALTER TABLE core.account_usage_rollup_buckets SET (
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 5000,
    autovacuum_vacuum_insert_scale_factor = 0.05,
    autovacuum_vacuum_insert_threshold = 20000,
    autovacuum_analyze_scale_factor = 0.02,
    autovacuum_analyze_threshold = 5000
);
ALTER TABLE core.scheduled_jobs SET (
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 5000,
    autovacuum_vacuum_insert_scale_factor = 0.05,
    autovacuum_vacuum_insert_threshold = 20000,
    autovacuum_analyze_scale_factor = 0.02,
    autovacuum_analyze_threshold = 5000
);
