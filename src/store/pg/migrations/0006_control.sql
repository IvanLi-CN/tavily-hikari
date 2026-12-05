-- Control-plane internal protocol state.
--
-- Everything here belongs to the control role: configuration revision history, the
-- authoritative user/token quota lease ledger, and the idempotency records for usage
-- ingestion. Business tables in `core` and `observability` keep their existing semantics;
-- this migration only adds the `control` schema.
--
-- Epoch columns stay `bigint` seconds, matching the rest of the schema.

CREATE SCHEMA IF NOT EXISTS control;

-- Singleton control-plane runtime state: desired lifecycle state and the global affinity
-- epoch distributed in config snapshots and heartbeat responses.
CREATE TABLE control.core_control_state (
    singleton bigint PRIMARY KEY CHECK (singleton = 1),
    desired_state text NOT NULL DEFAULT 'active'
        CHECK (desired_state IN ('active', 'draining', 'retired')),
    affinity_epoch bigint NOT NULL DEFAULT 0,
    drain_deadline bigint,
    updated_at bigint NOT NULL
);

INSERT INTO control.core_control_state (singleton, desired_state, affinity_epoch, updated_at)
VALUES (1, 'active', 0, EXTRACT(EPOCH FROM now())::bigint)
ON CONFLICT (singleton) DO NOTHING;

-- Full configuration snapshots. The snapshot column is the exact object served to core;
-- revision and config_hash duplicate its identity fields so conditional reads stay cheap.
CREATE TABLE control.core_config_revisions (
    revision bigint PRIMARY KEY CHECK (revision > 0),
    config_hash text NOT NULL,
    affinity_epoch bigint NOT NULL DEFAULT 0,
    issued_at bigint NOT NULL,
    expires_at bigint NOT NULL,
    snapshot jsonb NOT NULL,
    created_at bigint NOT NULL DEFAULT (EXTRACT(EPOCH FROM now())::bigint),
    CHECK (expires_at > issued_at)
);

CREATE INDEX core_config_revisions_created_idx
    ON control.core_config_revisions (created_at DESC);

-- Authoritative lease ledger. One row per granted (scope, subject) lease.
-- `granted - consumed - released` is the outstanding reservation; availability checks
-- subtract that from the business-quota remaining for the same window.
CREATE TABLE control.core_quota_leases (
    lease_id text PRIMARY KEY,
    request_id text NOT NULL,
    instance_id text NOT NULL,
    scope text NOT NULL CHECK (scope IN ('user', 'token')),
    subject_id text NOT NULL,
    snapshot_revision bigint NOT NULL,
    window_start bigint NOT NULL,
    window_end bigint NOT NULL,
    granted_credits bigint NOT NULL DEFAULT 0,
    granted_raw_requests bigint NOT NULL DEFAULT 0,
    granted_business_calls bigint NOT NULL DEFAULT 0,
    consumed_credits bigint NOT NULL DEFAULT 0,
    consumed_raw_requests bigint NOT NULL DEFAULT 0,
    consumed_business_calls bigint NOT NULL DEFAULT 0,
    released_credits bigint NOT NULL DEFAULT 0,
    released_raw_requests bigint NOT NULL DEFAULT 0,
    released_business_calls bigint NOT NULL DEFAULT 0,
    expires_at bigint NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    settled_at bigint,
    last_settlement_event_id text,
    CHECK (window_end > window_start),
    UNIQUE (request_id, scope, subject_id)
);

CREATE INDEX core_quota_leases_request_idx
    ON control.core_quota_leases (request_id, instance_id);

CREATE INDEX core_quota_leases_open_idx
    ON control.core_quota_leases (scope, subject_id, window_start, expires_at)
    WHERE settled_at IS NULL;

-- Usage ingestion idempotency: a batch is recorded once; events are keyed by event_id so
-- duplicate delivery and out-of-order replay collapse without applying twice.
CREATE TABLE control.core_usage_batches (
    batch_id text PRIMARY KEY,
    message_id text NOT NULL,
    instance_id text NOT NULL,
    core_version text NOT NULL,
    sent_at text NOT NULL,
    event_count integer NOT NULL,
    received_at bigint NOT NULL
);

CREATE TABLE control.core_usage_events (
    event_id text PRIMARY KEY,
    batch_id text NOT NULL
        REFERENCES control.core_usage_batches (batch_id) ON DELETE CASCADE,
    kind text NOT NULL,
    instance_id text NOT NULL,
    payload jsonb NOT NULL,
    received_at bigint NOT NULL
);

CREATE INDEX core_usage_events_batch_idx
    ON control.core_usage_events (batch_id);

CREATE INDEX core_usage_events_kind_idx
    ON control.core_usage_events (kind, received_at);
