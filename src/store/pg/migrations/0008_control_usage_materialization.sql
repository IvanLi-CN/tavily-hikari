-- Idempotent materialization of ingested core usage events.
--
-- `control.core_usage_events` is the durable inbox. Every projection into the existing
-- business/observability tables records its `event_id` here in the same transaction as the
-- projected rows, so a retried batch, an out-of-order replay, or the pending sweep applies
-- each event exactly once. The marker intentionally has no foreign key: deleting an old
-- batch must not make its already-projected rows eligible for a second projection.

CREATE TABLE control.core_usage_materializations (
    event_id text PRIMARY KEY,
    kind text NOT NULL,
    batch_id text NOT NULL,
    materialized_at bigint NOT NULL,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb
);

CREATE INDEX core_usage_materializations_kind_idx
    ON control.core_usage_materializations (kind, materialized_at);

-- Pre-materializer settlements were already applied transactionally by ingestion. Mark them
-- so the pending sweep cannot add their amounts to the authoritative ledger a second time.
-- Request/key-health/affinity events accepted before this migration were never projected,
-- so they intentionally stay pending and are materialized by the sweep.
INSERT INTO control.core_usage_materializations (event_id, kind, batch_id, materialized_at, detail)
SELECT event_id, kind, batch_id, received_at, '{"backfill":"pre_materializer_settlement"}'::jsonb
FROM control.core_usage_events
WHERE kind = 'lease_settlement'
ON CONFLICT (event_id) DO NOTHING;
