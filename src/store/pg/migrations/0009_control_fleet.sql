-- Control-plane fleet registry: core releases and the instances control placed for them.
--
-- The control role owns this registry. It is the durable source of truth for which core
-- version an instance runs, where it lives (`placement_id`/`host_id`/`runtime_ref`), the
-- stable edge address (`data_endpoint`), the drain lifecycle, and the load-balancing
-- weight Caddy should apply. Core never reads these tables.
--
-- Epoch columns stay `bigint` seconds, matching the rest of the schema.

CREATE SCHEMA IF NOT EXISTS control;

-- Immutable core release metadata. `version` is the exact release version (never `latest`);
-- the image must carry the same tag or digest.
CREATE TABLE control.core_releases (
    version text PRIMARY KEY CHECK (version <> '' AND version <> 'latest'),
    image text NOT NULL CHECK (image <> ''),
    protocol_min integer NOT NULL DEFAULT 1,
    protocol_max integer NOT NULL DEFAULT 1,
    config_schema_min integer NOT NULL DEFAULT 1,
    config_schema_max integer NOT NULL DEFAULT 1,
    features jsonb NOT NULL DEFAULT '[]'::jsonb,
    build jsonb NOT NULL DEFAULT '{}'::jsonb,
    registered_at bigint NOT NULL,
    CHECK (protocol_max >= protocol_min),
    CHECK (config_schema_max >= config_schema_min)
);

-- One row per placed core instance. `runtime_ref` is opaque to the protocol: it is the
-- provider-local handle (a Docker container id for the single-host placement).
CREATE TABLE control.core_instances (
    instance_id text PRIMARY KEY,
    version text NOT NULL REFERENCES control.core_releases (version),
    image text NOT NULL,
    placement_id text NOT NULL,
    host_id text NOT NULL,
    runtime_ref text,
    data_endpoint text,
    desired_state text NOT NULL DEFAULT 'active'
        CHECK (desired_state IN ('active', 'draining', 'retired')),
    weight integer NOT NULL DEFAULT 0 CHECK (weight BETWEEN 0 AND 100),
    state text NOT NULL DEFAULT 'starting',
    config_revision bigint NOT NULL DEFAULT 0,
    inflight bigint NOT NULL DEFAULT 0,
    spool_unacked bigint NOT NULL DEFAULT 0,
    last_heartbeat bigint,
    drain_deadline bigint,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);

CREATE INDEX core_instances_version_idx
    ON control.core_instances (version);

CREATE INDEX core_instances_state_idx
    ON control.core_instances (state, desired_state);

CREATE INDEX core_instances_weight_idx
    ON control.core_instances (weight)
    WHERE weight > 0;
