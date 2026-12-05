-- Control-owned affinity invalidation revision log.
--
-- The affinity binding rows themselves live in the existing `core` business tables; this
-- table only records the caller-supplied monotonic revision of an invalidation command so a
-- retry replays idempotently, a lower revision is rejected as stale, and a reused revision
-- with different bindings is rejected as a conflict.

CREATE TABLE control.core_affinity_invalidations (
    revision bigint PRIMARY KEY CHECK (revision > 0),
    bindings jsonb NOT NULL,
    bindings_sha256 text NOT NULL,
    invalidated integer NOT NULL CHECK (invalidated >= 0),
    applied_at bigint NOT NULL
);

CREATE INDEX core_affinity_invalidations_applied_idx
    ON control.core_affinity_invalidations (applied_at DESC);
