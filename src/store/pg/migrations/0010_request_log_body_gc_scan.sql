-- Bounded body-GC scan for `observability.request_logs`.
--
-- The request-log body GC walks the retained window in cursor pages and keeps only rows that
-- still carry a request or response body. `idx_request_logs_time` can order that walk, but the
-- page read still has to fetch every body-less row inside the page and sort the survivors, so
-- each pass pays for the whole window instead of the page it is about to process.
--
-- This partial index stores exactly the rows the walk can return, in the `(created_at, id)`
-- order the cursor uses. The scan is then bounded by the cursor range, needs no sort, and never
-- visits a row whose bodies were already cleared.
--
-- Idempotent so a database that already carries the index (applied by hand during a cutover)
-- migrates cleanly.
--
-- NOTE: sqlx applies migrations inside a transaction, so this build is non-concurrent. On a
-- populated database, pre-build the index with CREATE INDEX CONCURRENTLY outside the migrator;
-- the IF NOT EXISTS below then skips the blocking build during startup.

CREATE INDEX IF NOT EXISTS idx_request_logs_body_gc_scan
    ON observability.request_logs (created_at, id)
    WHERE request_body IS NOT NULL OR response_body IS NOT NULL;
