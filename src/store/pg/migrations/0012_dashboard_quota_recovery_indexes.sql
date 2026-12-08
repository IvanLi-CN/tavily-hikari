-- Make the Dashboard quota-charge cold rebuild index-only and fully ordered.
--
-- Recovery pages the quota window by `(captured_at DESC, key_id ASC, id ASC)` and reads
-- `quota_remaining`. The baseline `(captured_at DESC, key_id)` index only presorted two of the
-- three sort keys and forced a heap fetch per row, so every cold rebuild paid an incremental
-- sort and random reads. Widening the key to include `id` and covering `quota_remaining` turns
-- each page into a forward index-only scan.
--
-- The predecessor probe reads the newest sample below the window for a Key ordered by
-- `(captured_at DESC, id DESC)`. The old `(key_id, captured_at DESC)` index had to sort the tie
-- rows and fetch `id`/`quota_remaining` from the heap; the covering key lets one lateral probe
-- serve a whole page of Keys without leaving the index.
--
-- Both indexes are replaced in place, so no duplicate index maintenance remains. `IF EXISTS` and
-- `IF NOT EXISTS` keep the migration safe for databases where the cutover applied the covering
-- definitions by hand.
--
-- This migration is not additive: the DROP runs before IF NOT EXISTS can observe an existing
-- index, so a database that pre-applied the covering definitions still pays both rebuilds.

DROP INDEX IF EXISTS core.idx_api_key_quota_sync_samples_captured;
CREATE INDEX IF NOT EXISTS idx_api_key_quota_sync_samples_captured
    ON core.api_key_quota_sync_samples (captured_at DESC, key_id ASC, id ASC)
    INCLUDE (quota_remaining);

DROP INDEX IF EXISTS core.idx_api_key_quota_sync_samples_key_captured;
CREATE INDEX IF NOT EXISTS idx_api_key_quota_sync_samples_key_captured
    ON core.api_key_quota_sync_samples (key_id, captured_at DESC, id DESC)
    INCLUDE (quota_remaining);
