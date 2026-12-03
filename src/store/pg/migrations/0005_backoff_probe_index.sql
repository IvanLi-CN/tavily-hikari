-- Index the cooldown probe the research poll runs for every candidate row.
--
-- `api_key_transient_backoffs` normally holds a handful of rows, so the planner nested it
-- against every pending research row and filtered on `key_id`, evaluating the condition
-- millions of times per poll. The probe now resolves by key first.
--
-- Idempotent: the cutover applied this index by hand before the migration shipped.

CREATE INDEX IF NOT EXISTS idx_backoffs_key_id
    ON core.api_key_transient_backoffs (key_id, scope, cooldown_until);
