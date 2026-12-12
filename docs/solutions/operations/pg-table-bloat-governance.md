---
title: PostgreSQL high-churn table bloat governance
module: tavily-hikari
problem_type: production_storage_bloat
component: postgresql-log-tables
tags:
  - postgresql
  - production
  - storage
  - autovacuum
status: active
related_files:
  - src/store/pg/migrations/0016_log_table_bloat_governance.sql
  - src/tests/storage_governance.rs
---

# PostgreSQL high-churn table bloat governance

## What the repository now owns

`0016_log_table_bloat_governance.sql` is the only automated part of this work. It runs during the
normal startup gate and does two things:

- drops keys that duplicate another key or whose leading column only ever holds a canonical
  constant, on `core.auth_token_logs`, `observability.request_logs`,
  `core.forward_proxy_attempts` and `core.account_usage_rollup_buckets`;
- pins table-level autovacuum reloptions on those tables plus `core.scheduled_jobs`:
  `vacuum = 5000 + 2 %`, `insert = 20000 + 5 %`, `analyze = 5000 + 2 %`.

Nothing else about those tables changes. The drops take `ACCESS EXCLUSIVE` only for the catalog
update; they neither rewrite nor scan a table. Dropping an index unlinks its relation file at
commit, so the index bytes `pg_relation_size` reported for it are returned to the filesystem then;
no rewrite is required to release them. The rewrite step below is only about bloat inside the
surviving relations.

## Current production shape (read-only observation, 2026-12)

| table                               | total   | heap    | index   | live      | dead    |
| ----------------------------------- | ------- | ------- | ------- | --------- | ------- |
| `core.forward_proxy_attempts`       | 5277 MB | 1426 MB | 3851 MB | 3_564_012 | 0       |
| `core.auth_token_logs`              | 4120 MB | 682 MB  | 3437 MB | 3_151_551 | 461_459 |
| `core.account_usage_rollup_buckets` | 3485 MB | 788 MB  | 2696 MB | 8_303_331 | 506_028 |
| `core.scheduled_jobs`               | 1104 MB | 645 MB  | 459 MB  | 3_174_910 | 421_806 |

Host disk is at 90 % with roughly 31 GB free. `account_usage_rollup_buckets` has never
autovacuumed; `auth_token_logs` last did on 2026-12-07.

## Evidence gate before the migration is applied to production

Every drop in the migration is justified structurally (exact duplicate key, or a leading column
that only holds canonical constants). On production, confirm each one before the startup gate runs
it:

```sql
SELECT schemaname, relname, indexrelname, idx_scan, idx_tup_read,
       pg_size_pretty(pg_relation_size(indexrelid)) AS index_size
  FROM pg_stat_user_indexes
 WHERE indexrelname IN (
   'idx_account_usage_rollup_lookup',
   'idx_forward_proxy_attempts_proxy_time'
 );
```

- `idx_scan = 0` since `pg_stat_database.stats_reset` is a clean green light.
- Non-zero `idx_scan` on `idx_forward_proxy_attempts_proxy_time` means a plan did use it. Before
  proceeding, check `pg_stat_statements` for the query behind that plan and confirm the surviving
  `idx_forward_proxy_attempts_time_proxy (occurred_at, proxy_key)` serves it. If not, remove that
  DROP from a follow-up migration instead of accepting the regression.
- `idx_account_usage_rollup_lookup` is an exact duplicate of the primary key
  `(user_id, metric_kind, bucket_kind, bucket_start)`; `idx_scan` there is irrelevant.
- The effect-code keys on both log tables are **not** dropped. They lead with a real column
  (`token_id` on `core.auth_token_logs`, the effect code itself on `observability.request_logs`)
  next to the `created_at DESC, id DESC` ordering the admin log pages already filter and sort by,
  and no surviving key carries both the effect column and that ordering.

If a machine restarted recently, `idx_scan` counters start at the restart. Read
`pg_stat_database.stats_reset` first and treat a young counter as no evidence either way.

## Maintenance-window checklist (operator, one-off)

None of this runs automatically. Each step is separable and reversible except where stated.

1. Record the baseline: `pg_stat_user_tables.last_autovacuum`, `n_dead_tup`, and
   `pg_size_pretty(pg_total_relation_size(...))` for all four tables.
2. Confirm the evidence gate above. Then let the migration run (start the server with migrations
   enabled, or apply it by hand) and re-read `pg_relation_size` for each dropped index name
   (`to_regclass` returns NULL once dropped).
3. `VACUUM (ANALYZE)` on `core.account_usage_rollup_buckets` and `core.auth_token_logs` first.
   These are plain online vacuum passes: they reuse the pages the dead rows live in, do not
   shrink the heap, and need no rewrite space. Expect the dead-tuple count to drop toward zero
   and an in-place reclaim of the ordinary dead-row churn; they are the lowest-risk way to stop
   the growth before anything larger is attempted. The new autovacuum settings make subsequent
   passes self-sustaining.
4. Hand the relation-level rewrite decision to a maintenance window. Two shapes, both offline
   from the application's perspective:
   - `pg_repack` for `core.forward_proxy_attempts`, `core.auth_token_logs` and
     `observability.request_logs`: online table copy with the log trigger installed, holds an
     `ACCESS EXCLUSIVE` lock only for the final swap. It needs roughly one table's worth of extra
     space (heap plus indexes) at peak, so run one table at a time.
   - `VACUUM FULL` only for a table with no concurrent writers, and only after `pg_repack` has
     freed the first table's space.

   Order: `forward_proxy_attempts` (largest, append-only, no dead rows — the reclaim is entirely
   from the index drops and the heap's fillfactor), then `auth_token_logs`, then
   `account_usage_rollup_buckets`.
5. After each rewrite, `VACUUM (ANALYZE)` again and re-check `pg_stat_progress_cluster` /
   `pg_stat_progress_vacuum` until idle before starting the next table.

## Expected reclaim and risk

Index drops (step 2): the returned relation bytes are the dropped index sizes, which the evidence
query reports per index. On this database most of the 3851 MB / 3437 MB / 2696 MB index totals sit
in the tables' existing composite keys, so treat the drops as a write-amplification win, not a
guaranteed multi-gigabyte reclaim. Cluster-wide `pg_relation_size` shrinks at commit; the
filesystem only sees it after step 4.

Rewrites (step 4): a rewrite returns `current total - compacted total`, which nothing can predict
before the rewrite runs; the tables' current totals (5.3 GB / 4.1 GB / 3.5 GB) are an upper bound,
not an estimate. What each table actually has to give back differs:

- `auth_token_logs` and `account_usage_rollup_buckets` carry hundreds of thousands of dead tuples,
  so their heap rewrite is the bulk of the gain.
- `forward_proxy_attempts` reports `dead = 0` and sets no `fillfactor`, so its heap rewrite returns
  close to nothing; the measurable gain there is rebuilding its surviving bloated indexes. With 31 GB free and a peak requirement of about one table's size per rewrite, one
  table at a time is safe; running two concurrently is not.

Risks:

- `pg_repack` swap briefly blocks writes; a burst of requests during the swap waits on the lock.
  Keep `lock_timeout` set and retry rather than holding it.
- Step 3's `VACUUM` can be pre-empted by autovacuum on the same table; it queues behind it.
  Check `pg_stat_activity.wait_event_type = 'Vacuum'` first.
- A rewrite on `auth_token_logs` or `request_logs` competes with the retention GC and the rollup
  flush for I/O; schedule it off the GC cadence.

## Rollback

- Index drops: re-create with the definitions still in `0001_baseline.sql`
  (`CREATE INDEX ...`, non-concurrent unless done by hand). Re-creating a dropped index on a
  table this size takes minutes and an `ACCESS EXCLUSIVE` lock during its final phase; do it
  concurrently from a maintenance window if the plan regression is real.
- Reloptions: `ALTER TABLE ... RESET (autovacuum_vacuum_scale_factor, ...)` restores the server
  defaults without touching data.
- A finished rewrite is not reversible: the only rollback is restore from backup.

## Why SQLite needs no equivalent

The migration away from SQLite is complete in this repository: `Cargo.toml` carries no `sqlite`
feature, `docs/specs/sqlite-to-postgresql/SPEC.md` forbids a SQLite branch or fallback, and the
retired compaction job is documented as replaced by autovacuum. There is no SQLite schema left
in `src/store` for these tables, so there is nothing to mirror. The only SQLite surface that still
exists is the migration tool (`crates/s2pg`), which reads a source file once and never maintains
indexes.
