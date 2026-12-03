-- Indexes the reconciler needs to stay bounded at production size.
--
-- `upstream_reconciliation_usage` outgrows `upstream_reconciliation_research` by roughly the
-- number of keys per token, so every eligibility probe has to be index-only; without the
-- covering index each candidate row pays a heap fetch for `period_end`.
--
-- The due scan orders pending pollable research by `(next_poll_at, key_id, request_id)` and
-- stops after one page. A partial index on exactly that order keeps the scan from sorting the
-- whole pending set on every poll.
--
-- Both statements are idempotent so a database that already carries the indexes (applied by
-- hand during the cutover) migrates cleanly.

CREATE INDEX IF NOT EXISTS idx_recon_usage_pair_period_end
    ON core.upstream_reconciliation_usage (token_id, period_code, period_end);

CREATE INDEX IF NOT EXISTS idx_recon_research_pollable_due
    ON core.upstream_reconciliation_research (next_poll_at, key_id, request_id)
    WHERE terminal_at IS NULL AND poll_resolution = 'pollable';
