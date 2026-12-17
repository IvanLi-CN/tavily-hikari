-- Pending-projection gauge column on the ingest batch.
--
-- `hikari_core_usage_ingest_pending_events` counted unmaterialized events with a bounded
-- anti-join over the 24h inbox window. In steady state every event is materialized, so the
-- probe had to prove absence by resolving the whole window through the marker primary key:
-- ~182k candidates and ~1M shared buffers per sample at 15s cadence, ~400 ms each and a slow
-- statement warning on every refresh.
--
-- Track the answer on the batch instead. Only this metadata-only `ADD COLUMN` runs here: the
-- backfill, the marker trigger and the probe index live in the next migration so the
-- ACCESS EXCLUSIVE lock on `control.core_usage_batches` covers this statement alone, not the
-- aggregate over the marker table or an index build.

ALTER TABLE control.core_usage_batches
    ADD COLUMN materialized_count integer NOT NULL DEFAULT 0;
