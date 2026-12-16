-- Index for the pending-projection anti-join over the usage inbox.
--
-- `pending_usage_events` looks for events that carry no
-- `control.core_usage_materializations` marker, oldest first and bounded by a small limit.
-- The only existing indexes on the inbox lead with `batch_id` and `kind`, so the probe had
-- no usable access path: PostgreSQL read the whole retry window from the heap and hash
-- anti-joined the marker table, 1_430 executions per hour at 463 ms, almost all of them
-- returning no rows.
--
-- `(received_at, event_id)` gives the range predicate a leading column and carries the
-- ORDER BY tiebreaker. For a narrow range the plan becomes a bitmap index scan of the range
-- followed by one marker primary-key probe per candidate, so an empty result costs the
-- window's index entries instead of a scan of every retained event; the caller keeps the
-- range narrow because a wide one still plans as the hash anti-join.
--
-- sqlx applies migrations inside a transaction, so this build is not concurrent. The inbox
-- retains every accepted batch, so on a populated database pre-build the index with
-- CREATE INDEX CONCURRENTLY outside the migrator; IF NOT EXISTS then skips the blocking
-- build during startup.

CREATE INDEX IF NOT EXISTS core_usage_events_received_idx
    ON control.core_usage_events (received_at, event_id);
