-- Store the projected alert payload once, as `jsonb`, instead of as text every read reparses.
--
-- Production evidence (`tavily`, PostgreSQL 18, release 0.93.4, window 2026-11-13 .. 2026-12-15):
-- the control process logs `slow statement` for the Alerts grouping read at p50 3.9 s, p90 47.5 s,
-- max 55.7 s, 28 statements in 25 minutes, against a 198_717-row / 238 MB projection. The window
-- index `idx_dashboard_alert_projection_events_time` exists and had been scanned 313_372 times, so
-- the row lookup is not what costs.
--
-- The plan says so directly. The scan node carries nearly all of the execution time, and what it
-- does per row is parse: every `(payload_json::jsonb ->> 'member')` extraction runs the
-- text-to-jsonb cast again, so a grouping read that touches seven members parses the same ~1.2 KB
-- document seven times per row. The member lookups above the projection and every window function
-- that follows are cheap by comparison.
--
-- Storing the parsed document removes the parse from the read path. Measured with
-- `EXPLAIN (ANALYZE, BUFFERS)` on one fixture, same rows and same statements, before and after
-- changing only the column type (198_717 rows over 32 days, 1_149 B payloads, 291 MB):
--
-- | statement                                    | text    | jsonb  |
-- |----------------------------------------------|---------|--------|
-- | Groups count, full retention window          | 26.2 s  | 2.0 s  |
-- | Groups page, full retention window           | 17.0 s  | 1.9 s  |
-- | Groups count, 7 d window                     |  5.6 s  | 0.37 s |
-- | Groups count, 24 h window                    |  0.89 s | 0.06 s |
--
-- The write path keeps its shape: it still serializes the projection payload to JSON text and binds
-- it, and PostgreSQL parses it once at insert instead of once per reader. The canonical snapshot
-- tables keep their own `payload_json TEXT` columns, so the copy out of this table casts to text.
-- `s2pg` (the SQLite-to-PostgreSQL migration tool) reads `jsonb` as TEXT affinity for the same
-- reason and compares such a column as a JSON document, because `jsonb::text` re-renders what it
-- stores.
--
-- Cost of the change: one heap rewrite inside the migrator's transaction, holding ACCESS EXCLUSIVE
-- on this table from the ALTER until COMMIT. Measured on PostgreSQL 18 at the production row count,
-- in an explicit transaction the way the migrator runs it:
--
-- | fixture                                      | ACCESS EXCLUSIVE held |
-- |----------------------------------------------|-----------------------|
-- | 198_717 rows, 248 MB total, 919 B payloads   | 2.6 s / 2.7 s (2 runs)|
-- | 198_717 rows, 343 MB total, 1_459 B payloads | 4.6 s                 |
--
-- A concurrent Alerts read waits for the whole window: a
-- `SELECT count(*) ... WHERE occurred_at >= $1` started 100 ms into the rewrite on the 248 MB
-- fixture returned after 2.6 s with `wait_event_type = Lock`, `wait_event = relation`, and
-- `pg_locks` showed the ALTER granted `AccessExclusiveLock` while the read's `AccessShareLock` was
-- ungranted. Both fixtures were page-cached — the VM refused `drop_caches`, so a cold first read of
-- the 216 MB heap is not measured; a sequential read of that size is on the order of a second more.
--
-- No `lock_timeout` is set on purpose. A timeout cannot shorten the rewrite, it can only abort the
-- migration, and an aborted migration fails startup — the outcome it would be meant to prevent.
-- Migrations run before the process serves traffic, so the only sessions that can queue behind this
-- lock are the previous release's during a rolling restart, for roughly three seconds.
--
-- The guard makes the whole block a no-op on a database where an operator pre-applied it, and the
-- empty-string arm keeps a row that is not valid JSON from aborting startup.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
          FROM pg_attribute a
          JOIN pg_class c ON c.oid = a.attrelid
          JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'observability'
           AND c.relname = 'dashboard_alert_projection_events'
           AND a.attname = 'payload_json'
           AND NOT a.attisdropped
           AND a.atttypid <> 'jsonb'::regtype
    ) THEN
        ALTER TABLE observability.dashboard_alert_projection_events
            ALTER COLUMN payload_json TYPE jsonb
            USING CASE
                      WHEN pg_catalog.btrim(payload_json) = '' THEN '{}'::jsonb
                      ELSE payload_json::jsonb
                  END;
    END IF;
END
$$;
