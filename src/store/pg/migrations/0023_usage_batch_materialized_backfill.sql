-- Backfill, trigger and probe index for the pending-projection gauge.
--
-- `materialized_count` counts the batch's own event markers, not marker rows. One request
-- event writes a marker per attempt (`<event_id>#<attempt>`) plus one for the event itself,
-- and a retried batch claims its markers under a fresh batch id while the event still belongs
-- to the original batch. A marker therefore settles the event its `event_id` names in
-- `core_usage_events`, and it bumps the batch that owns that row, not the batch the marker
-- claims. Counting attempt markers would saturate a multi-attempt batch at `event_count`
-- while its events were still pending and hide a stuck projection backlog.
--
-- The backfill also reconciles `event_count` to the events each batch actually owns: older
-- batches recorded the payload length, so a retried batch whose events already lived under
-- another batch declared events it never owned and would owe phantom projections for its
-- whole gauge window.
--
-- The marker table is locked before the backfill so no marker can commit between the
-- aggregate snapshot and the trigger's activation. The lock, the backfill and the partial
-- index build share one transaction and hold writers off `core_usage_materializations` and
-- `core_usage_batches` for its length (seconds at current production size). sqlx applies
-- migrations during control startup, before the router accepts ingest, so no writer competes
-- there. There is no shipped online path: pre-building `core_usage_batches_pending_idx` needs
-- `materialized_count`, which the previous migration adds in the same startup run.

LOCK TABLE control.core_usage_materializations IN SHARE ROW EXCLUSIVE MODE;

UPDATE control.core_usage_batches b
SET event_count = backfill.events,
    materialized_count = backfill.materialized
FROM (
    SELECT b2.batch_id,
           count(e.event_id)::integer AS events,
           count(m.event_id)::integer AS materialized
    FROM control.core_usage_batches b2
    LEFT JOIN control.core_usage_events e ON e.batch_id = b2.batch_id
    LEFT JOIN control.core_usage_materializations m ON m.event_id = e.event_id
    GROUP BY b2.batch_id
) backfill
WHERE backfill.batch_id = b.batch_id
  AND (
      b.event_count <> backfill.events
      OR b.materialized_count <> backfill.materialized
  );

-- `ON CONFLICT DO NOTHING` inserts fire no trigger, attempt markers have no inbox row and
-- therefore no batch to bump, and the cap keeps a batch whose declared `event_count` is
-- lower than its actual event rows from pushing the shortfall negative.
CREATE OR REPLACE FUNCTION control.bump_usage_batch_materialized() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE control.core_usage_batches b
    SET materialized_count = LEAST(b.materialized_count + 1, b.event_count)
    FROM control.core_usage_events e
    WHERE e.event_id = NEW.event_id
      AND b.batch_id = e.batch_id;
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
