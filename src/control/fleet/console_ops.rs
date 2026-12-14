//! Console-facing fleet operations.
//!
//! These are the reads and targeted writes the admin console drives. They live beside
//! `Fleet` rather than inside it so the orchestration file stays inside its line budget;
//! as a child module they still reach the fleet's private state directly.

use super::*;

impl Fleet {
    /// Every registered release, newest first: the version inventory source.
    pub(crate) async fn list_releases(&self) -> Result<Vec<ReleaseRow>, ControlError> {
        sqlx::query_as::<_, ReleaseRow>(
            "SELECT version, image, image_digest, protocol_min, protocol_max, config_schema_min, \
             config_schema_max, features, build, registered_at \
             FROM control.core_releases ORDER BY registered_at DESC, version DESC",
        )
        .fetch_all(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_list_releases", error))
    }

    /// Pulls a registered release's image and pins the digest Docker resolved.
    ///
    /// A tag can be rebuilt upstream; the digest cannot. Recording it turns a registered
    /// version into an immutable identity the console can show and compare.
    pub(crate) async fn pull_release(&self, version: &str) -> Result<ReleaseRow, ControlError> {
        let release = self.load_release(version).await?;
        // A malformed reference is a payload error, not an outage: the daemon is never
        // asked. Registration only requires a non-empty digest tail, so this is reachable.
        if let Err(error) = crate::control::docker::validate_image_reference(&release.image) {
            return Err(ControlError::invalid_payload(error));
        }
        let digest = self
            .docker
            .pull_image(&release.image)
            .await
            .map_err(|error| {
                ControlError::unavailable(format!(
                    "image pull failed for {}: {error}",
                    release.image
                ))
            })?;
        sqlx::query("UPDATE control.core_releases SET image_digest = $2 WHERE version = $1")
            .bind(version)
            .bind(&digest)
            .execute(&self.pg)
            .await
            .map_err(|error| ControlError::database("fleet_pin_digest", error))?;
        info!(
            component = "control",
            event = "fleet_release_pulled",
            version,
            digest = %digest,
            "pulled and pinned a core release image"
        );
        self.load_release(version).await
    }

    /// Prunes an explicit instance set, refusing any instance without a drain proof.
    ///
    /// The console offers this per instance, so it must report per-instance outcomes
    /// instead of the all-or-nothing report of the untargeted prune.
    pub(crate) async fn prune_instances(
        &self,
        instance_ids: &[String],
    ) -> Result<PruneReport, ControlError> {
        if instance_ids.is_empty() {
            return Err(ControlError::invalid_payload(
                "instance_ids must not be empty",
            ));
        }
        let _gate = self.gate.lock().await;
        let mut report = PruneReport {
            pruned: Vec::new(),
            retained: Vec::new(),
        };
        for instance_id in instance_ids {
            let row = match self.load_instance(instance_id).await {
                Ok(row) => row,
                Err(error) if error.is_not_found() => {
                    // Already gone: report it as retained so the caller never claims a prune
                    // it did not observe.
                    report.retained.push(instance_id.clone());
                    continue;
                }
                // A storage failure is not a retention: the operator must see the outage
                // instead of a receipt saying the predicates were not met.
                Err(error) => return Err(error),
            };

            // The same grace period the sweep applies: a final heartbeat reporting a
            // non-zero spool may still be in flight right after `docker stop`, and deleting
            // the row first would destroy the evidence of those unacked events.
            let cutoff = now_ts() - self.config.prune_grace_secs;
            let candidate = row.state == "stopped"
                && row.weight == 0
                && row.inflight == 0
                && row.updated_at < cutoff;
            if !candidate {
                report.retained.push(instance_id.clone());
                continue;
            }
            // The same evidence the untargeted prune demands: a live empty spool or the
            // retired final heartbeat. A bare `spool_unacked == 0` is only the last
            // reported counter and would delete a directory that still holds events.
            let drain_proof = self.spool_drain_proof(&row).await;
            if drain_proof == SpoolDrainProof::Unknown {
                // Record why, so the instance row can explain a permanent block.
                sqlx::query(
                    "UPDATE control.core_instances SET cleanup_blocked_at = $2 WHERE instance_id = $1",
                )
                .bind(instance_id)
                .bind(now_ts())
                .execute(&self.pg)
                .await
                .map_err(|error| ControlError::database("fleet_prune_blocked", error))?;
                report.retained.push(instance_id.clone());
                continue;
            }
            if let Some(runtime_ref) = row.runtime_ref.as_deref() {
                // The registry can lag a restart, so confirm the container is not running
                // before removing it.
                match self.docker.inspect(runtime_ref).await {
                    Ok(Some(container)) if container.state == "running" => {
                        report.retained.push(instance_id.clone());
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        warn!(
                            component = "control",
                            event = "fleet_prune_inspect_failed",
                            instance_id = %instance_id,
                            err = %error,
                            "keeping a stopped instance because Docker could not be inspected"
                        );
                        report.retained.push(instance_id.clone());
                        continue;
                    }
                }
                if let Err(error) = self.docker.remove(runtime_ref).await {
                    warn!(
                        component = "control",
                        event = "fleet_prune_remove_failed",
                        instance_id = %instance_id,
                        err = %error,
                        "keeping an instance whose container could not be removed"
                    );
                    report.retained.push(instance_id.clone());
                    continue;
                }
            }
            sqlx::query("DELETE FROM control.core_instances WHERE instance_id = $1")
                .bind(instance_id)
                .execute(&self.pg)
                .await
                .map_err(|error| ControlError::database("fleet_prune_delete", error))?;
            self.remove_state_dir(instance_id).await;
            report.pruned.push(instance_id.clone());
        }
        Ok(report)
    }
}
