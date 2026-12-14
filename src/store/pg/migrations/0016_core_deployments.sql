-- Core deployment orchestration: one durable record per staged traffic cutover.
--
-- Before this table the control plane only placed instances and set raw Caddy weights,
-- so an in-flight cutover had no identity: operators could not ask which stage a rollout
-- had reached, what the next stage weight was, or why it stalled. A deployment now owns
-- the stage machine, the target/next weight vectors, and the weight history that the
-- console renders as its deployment timeline.
--
-- `control.core_instances` gains the columns the console needs to explain a drain:
-- digest identity on the release, the deployment an instance was placed for, and the
-- drain timeline columns that turn "spool reported zero once" into a real proof.

ALTER TABLE control.core_releases
    ADD COLUMN image_digest text;

-- A release pinned to a digest cannot be re-tagged under the same identity.
ALTER TABLE control.core_releases
    ADD CONSTRAINT core_releases_digest_shape
    CHECK (image_digest IS NULL OR image_digest ~ '^sha256:[0-9a-f]{64}$');

CREATE TABLE control.core_deployments (
    deployment_id text PRIMARY KEY,
    from_version text REFERENCES control.core_releases (version),
    to_version text NOT NULL REFERENCES control.core_releases (version),
    state text NOT NULL
        CHECK (state IN (
            'pending', 'warming', 'ready', 'shifting', 'draining_old',
            'completed', 'failed', 'rolling_back', 'rolled_back'
        )),
    -- Instance-id to weight, exactly what Caddy should apply at the current stage.
    target_weights jsonb NOT NULL DEFAULT '{}'::jsonb,
    -- Instance-id to weight for the stage after the current one; null when terminal.
    next_weights jsonb,
    -- Append-only stage snapshots: [{"at": <epoch>, "weights": {...}, "stage": <int>}].
    weight_history jsonb NOT NULL DEFAULT '[]'::jsonb,
    stage integer NOT NULL DEFAULT 0 CHECK (stage >= 0),
    -- Earliest instant the next stage may start, enforcing the minimum dwell time.
    stage_not_before bigint,
    error text,
    reason text,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);

-- At most one cutover may be in flight: two concurrent deployments would interleave
-- weight vectors and make the applied weights unattributable.
CREATE UNIQUE INDEX core_deployments_single_open_idx
    ON control.core_deployments ((true))
    WHERE state NOT IN ('completed', 'failed', 'rolled_back');

CREATE INDEX core_deployments_created_idx
    ON control.core_deployments (created_at DESC);

ALTER TABLE control.core_instances
    ADD COLUMN deployment_id text REFERENCES control.core_deployments (deployment_id) ON DELETE SET NULL,
    -- Set when the instance entered `draining`; the proof below is only valid after it.
    ADD COLUMN draining_started_at bigint,
    -- First instant after `draining_started_at` at which the spool reported zero unacked
    -- events. A single epoch instant, stamped once and never cleared: a later non-zero
    -- report must not erase the proof the prune depends on.
    ADD COLUMN spool_zero_at bigint,
    -- Why prune refused to remove this instance at all. The row is kept, not just the
    -- directory: the directory is only addressable through the row, so deleting the row
    -- would orphan evidence nothing can retry or explain.
    ADD COLUMN cleanup_blocked_at bigint,
    ADD COLUMN spool_dropped_total bigint NOT NULL DEFAULT 0,
    ADD COLUMN spool_bytes bigint NOT NULL DEFAULT 0,
    ADD COLUMN spool_oldest_unacked_at bigint,
    ADD COLUMN spool_attached boolean,
    -- A forced drain ignores in-flight work when deciding the container may stop.
    ADD COLUMN drain_forced boolean NOT NULL DEFAULT false;

CREATE INDEX core_instances_deployment_idx
    ON control.core_instances (deployment_id)
    WHERE deployment_id IS NOT NULL;
