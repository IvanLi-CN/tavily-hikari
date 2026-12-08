-- Resolve the wake-time key cooldown by key first.
--
-- The continuation read pre-aggregates `api_key_transient_backoffs` against the usage rows of
-- the cooling keys. `upstream_reconciliation_usage` has no key-leading index (its primary key
-- starts with `token_id`), so the join either skip-scans that primary key or, once a few dozen
-- keys cool down together, degrades to a full scan of the usage table. The covering order keeps
-- the probe an index-only range per cooling key.
--
-- Idempotent so a database that already carries the index migrates cleanly.

CREATE INDEX IF NOT EXISTS idx_recon_usage_key_pair
    ON core.upstream_reconciliation_usage (key_id, token_id, period_code);
