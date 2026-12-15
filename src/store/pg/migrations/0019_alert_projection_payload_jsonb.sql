-- Store the projected alert payload once, as `jsonb`, instead of as text every read reparses.
--
-- Production evidence (`tavily`, PostgreSQL 18, release 0.93.4, window 2026-11-13 .. 2026-12-15):
-- the control process logs `slow statement` for the Alerts grouping read at p50 3.9 s, p90 47.5 s,
-- max 55.7 s, 28 statements in 25 minutes, against a 198_717-row / 238 MB projection. The window
-- index `idx_dashboard_alert_projection_events_time` exists and had been scanned 313_372 times, so
-- the row lookup is not what costs.
--
-- The plan says so directly. The scan node carries nearly all of the execution time, and what it
-- does per row is parse: every `(payload_json::jsonb ->> 'member')` extraction runs the text-to-jsonb
-- cast again, so a grouping read that touches seven members parses the same ~1.2 KB document seven
-- times per row. The member lookups above the projection and every window function that follows are
-- cheap by comparison.
--
-- Storing the parsed document removes the parse from the read path. Measured with
-- `EXPLAIN (ANALYZE, BUFFERS)` on one fixture, same rows and same statements, before and after
-- changing only the column type (198_717 rows over 32 days, ~1.4 KB payloads):
--
-- | statement                                    | text    | jsonb  |
-- |----------------------------------------------|---------|--------|
-- | Groups count, full retention window          | 17.6 s  | 2.1 s  |
-- | Groups page, full retention window           | 17.4 s  | 2.2 s  |
-- | Groups count, 7 d window                     |  8.8 s  | 0.6 s  |
-- | Groups count, 24 h window                    |  1.7 s  | 0.09 s |
--
-- The write path keeps its shape: it still serializes the projection payload to JSON text and binds
-- it, and PostgreSQL parses it once at insert instead of once per reader. The canonical snapshot
-- tables keep their own `payload_json TEXT` columns, so the copy out of this table casts to text.
--
-- Cost of the change: one heap rewrite (238 MB at the observed size) inside the migrator's
-- transaction. The guard makes it a no-op on a database where an operator pre-applied it, and the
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
