-- Pending-projection gauge from per-batch counters.
--
-- `hikari_core_usage_ingest_pending_events` counted unmaterialized events with a bounded
-- anti-join over the 24h inbox window. In steady state every event is materialized, so the
-- probe had to prove absence by resolving the whole window through the marker primary key:
-- ~182k candidates and ~1M shared buffers per sample at 15s cadence, ~400 ms each and a slow
-- statement warning on every refresh.
--
-- Materialization is a per-event marker insert, so the inbox row itself never records the
-- answer. Track it on the batch instead. The trigger keeps `materialized_count` exact for
-- every marker insert path, and the partial index holds only batches that still owe
-- projections, so the gauge becomes a sum over that normally empty set. A batch is the
-- ingest unit and every event's `received_at` equals its batch's `received_at`, so the 24h
-- window keeps its meaning.
--
-- The backfill reads the marker table once and touches the ~250k batch rows, not the inbox.

ALTER TABLE control.core_usage_batches
    ADD COLUMN materialized_count integer NOT NULL DEFAULT 0;

UPDATE control.core_usage_batches b
SET materialized_count = LEAST(backfill.materialized, b.event_count)
FROM (
    SELECT batch_id, count(*)::integer AS materialized
    FROM control.core_usage_materializations
    GROUP BY batch_id
) backfill
WHERE backfill.batch_id = b.batch_id;

-- `ON CONFLICT DO NOTHING` marker inserts do not fire the trigger, and the cap keeps a
-- duplicate marker from pushing the shortfall negative.
CREATE OR REPLACE FUNCTION control.bump_usage_batch_materialized() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE control.core_usage_batches
    SET materialized_count = LEAST(materialized_count + 1, event_count)
    WHERE batch_id = NEW.batch_id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER core_usage_materializations_bump_batch
    AFTER INSERT ON control.core_usage_materializations
    FOR EACH ROW
    EXECUTE FUNCTION control.bump_usage_batch_materialized();

CREATE INDEX IF NOT EXISTS core_usage_batches_pending_idx
    ON control.core_usage_batches (received_at)
    WHERE materialized_count < event_count;
