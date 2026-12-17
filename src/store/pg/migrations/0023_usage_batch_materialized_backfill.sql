-- Backfill, trigger and probe index for the pending-projection gauge.
--
-- `materialized_count` counts the batch's own event markers, not marker rows. One request
-- event writes a marker per attempt (`<event_id>#<attempt>`) plus one for the event itself,
-- so a marker settles an event only when `core_usage_events` carries that `(event_id,
-- batch_id)` row. Counting the attempt markers would saturate a multi-attempt batch at
-- `event_count` while its events were still pending and hide a stuck projection backlog.
--
-- The marker table is locked before the backfill so no marker can commit between the
-- aggregate snapshot and the trigger's activation.

LOCK TABLE control.core_usage_materializations IN SHARE ROW EXCLUSIVE MODE;

UPDATE control.core_usage_batches b
SET materialized_count = backfill.materialized
FROM (
    SELECT m.batch_id, count(*)::integer AS materialized
    FROM control.core_usage_materializations m
    JOIN control.core_usage_events e
      ON e.event_id = m.event_id
     AND e.batch_id = m.batch_id
    GROUP BY m.batch_id
) backfill
WHERE backfill.batch_id = b.batch_id
  AND b.materialized_count <> backfill.materialized;

-- `ON CONFLICT DO NOTHING` inserts fire no trigger, attempt markers have no inbox row and
-- therefore no batch to bump, and the cap keeps a batch whose declared `event_count` is
-- lower than its actual event rows from pushing the shortfall negative.
CREATE OR REPLACE FUNCTION control.bump_usage_batch_materialized() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE control.core_usage_batches b
    SET materialized_count = LEAST(b.materialized_count + 1, b.event_count)
    WHERE b.batch_id = NEW.batch_id
      AND EXISTS (
          SELECT 1
          FROM control.core_usage_events e
          WHERE e.event_id = NEW.event_id
            AND e.batch_id = NEW.batch_id
      );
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
