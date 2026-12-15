//! Staged core traffic cutover.
//!
//! A deployment is the durable identity of one smooth rollout: it introduces a new core
//! version at weight zero, waits for the new instances to become ready, then raises their
//! weight stage by stage while the previous version is drained. Before this module the
//! control plane only placed instances and set raw Caddy weights, so an in-flight cutover
//! had no stage, no next stage and no attributable history: an operator could not tell
//! "warm-up stuck" from "we are between stages".
//!
//! This module owns *when* weights change. It never talks to Docker or Caddy itself: it
//! calls [`Fleet::deploy_for`] and [`Fleet::set_weights_locked`], which keep their
//! write-PostgreSQL-then-load-Caddy contract and roll back on Caddy failure.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::fleet::{self, DeployRequest, Fleet, InstanceRow, ReleaseRow, WeightsRequest};
use super::{ControlError, env_non_empty};

const DEPLOYMENT_ID_PREFIX: &str = "dep-";
const DEFAULT_STAGES: [i32; 4] = [0, 10, 50, 100];
const DEFAULT_MIN_DWELL_SECS: i64 = 60;
const DEFAULT_WARMUP_TIMEOUT_SECS: i64 = 1800;
const DEFAULT_DRAIN_TIMEOUT_SECS: i64 = 1800;
/// A stage that cannot be applied must fail rather than hold the open-deployment slot.
const DEFAULT_STAGE_TIMEOUT_SECS: i64 = 1800;
const MAX_STAGES: usize = 8;
/// Deployments kept for the console; older rows are dropped on new deployment creation.
const RETAINED_DEPLOYMENTS: i64 = 100;

/// Stage plan read once from the control environment.
///
/// Stages and dwell are configuration rather than constants: how gradual a cutover has to
/// be depends on the deployment, and a hard-coded ramp cannot be made safer where it
/// matters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeploymentPolicy {
    /// Strictly increasing weights, starting at 0 and ending at 100.
    stages: Vec<i32>,
    min_dwell_secs: i64,
    warmup_timeout_secs: i64,
    drain_timeout_secs: i64,
    stage_timeout_secs: i64,
}

impl Default for DeploymentPolicy {
    fn default() -> Self {
        Self {
            stages: DEFAULT_STAGES.to_vec(),
            min_dwell_secs: DEFAULT_MIN_DWELL_SECS,
            warmup_timeout_secs: DEFAULT_WARMUP_TIMEOUT_SECS,
            drain_timeout_secs: DEFAULT_DRAIN_TIMEOUT_SECS,
            stage_timeout_secs: DEFAULT_STAGE_TIMEOUT_SECS,
        }
    }
}

impl DeploymentPolicy {
    pub(crate) fn from_env() -> Result<Self, String> {
        let default = Self::default();
        let stages = match env_non_empty("HIKARI_DEPLOY_STAGES") {
            Some(raw) => parse_stages(&raw)?,
            None => default.stages.clone(),
        };
        Ok(Self {
            stages,
            min_dwell_secs: read_secs("HIKARI_DEPLOY_MIN_DWELL_SECS", default.min_dwell_secs)?,
            warmup_timeout_secs: read_secs(
                "HIKARI_DEPLOY_WARMUP_TIMEOUT_SECS",
                default.warmup_timeout_secs,
            )?,
            drain_timeout_secs: read_secs(
                "HIKARI_DEPLOY_DRAIN_TIMEOUT_SECS",
                default.drain_timeout_secs,
            )?,
            stage_timeout_secs: read_secs(
                "HIKARI_DEPLOY_STAGE_TIMEOUT_SECS",
                default.stage_timeout_secs,
            )?,
        })
    }

    pub(crate) fn stages(&self) -> &[i32] {
        &self.stages
    }

    pub(crate) fn min_dwell_secs(&self) -> i64 {
        self.min_dwell_secs
    }

    pub(crate) fn warmup_timeout_secs(&self) -> i64 {
        self.warmup_timeout_secs
    }

    pub(crate) fn drain_timeout_secs(&self) -> i64 {
        self.drain_timeout_secs
    }

    /// Weight the target version holds at `stage`.
    fn stage_weight(&self, stage: usize) -> i32 {
        self.stages
            .get(stage)
            .copied()
            .unwrap_or_else(|| *self.stages.last().unwrap_or(&100))
    }

    fn next_stage(&self, stage: usize) -> Option<usize> {
        (stage + 1 < self.stages.len()).then_some(stage + 1)
    }
}

fn read_secs(name: &str, default: i64) -> Result<i64, String> {
    match env_non_empty(name) {
        Some(raw) => raw
            .trim()
            .parse::<i64>()
            .map(|value| value.clamp(0, 86_400))
            .map_err(|error| format!("{name} is not a whole number of seconds: {error}")),
        None => Ok(default),
    }
}

fn parse_stages(raw: &str) -> Result<Vec<i32>, String> {
    let mut stages = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let weight = part
            .parse::<i32>()
            .map_err(|error| format!("HIKARI_DEPLOY_STAGES has a non-integer stage: {error}"))?;
        if !(0..=100).contains(&weight) {
            return Err(format!("stage weight {weight} is outside 0..=100"));
        }
        if stages.last().is_some_and(|previous| weight <= *previous) {
            return Err("HIKARI_DEPLOY_STAGES must increase strictly".to_string());
        }
        stages.push(weight);
    }
    if stages.len() < 2 {
        return Err("HIKARI_DEPLOY_STAGES needs at least two stages".to_string());
    }
    if stages.len() > MAX_STAGES {
        return Err(format!(
            "HIKARI_DEPLOY_STAGES allows at most {MAX_STAGES} stages"
        ));
    }
    if stages[0] != 0 || *stages.last().unwrap_or(&0) != 100 {
        return Err("HIKARI_DEPLOY_STAGES must start at 0 and end at 100".to_string());
    }
    Ok(stages)
}

/// One stage snapshot: the weight vector Caddy was told to apply, and when.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WeightSnapshot {
    pub at: i64,
    pub stage: usize,
    pub weights: BTreeMap<String, i32>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub(crate) struct DeploymentRow {
    pub deployment_id: String,
    pub from_version: Option<String>,
    pub to_version: String,
    pub state: String,
    pub target_weights: Value,
    pub next_weights: Option<Value>,
    pub weight_history: Value,
    pub stage: i32,
    pub stage_not_before: Option<i64>,
    pub error: Option<String>,
    pub reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub(crate) fn deployment_state_is_terminal(state: &str) -> bool {
    matches!(state, "completed" | "failed" | "rolled_back")
}

impl DeploymentRow {
    pub(crate) fn weights(&self) -> BTreeMap<String, i32> {
        serde_json::from_value(self.target_weights.clone()).unwrap_or_default()
    }

    pub(crate) fn history(&self) -> Vec<WeightSnapshot> {
        serde_json::from_value(self.weight_history.clone()).unwrap_or_default()
    }
}

const DEPLOYMENT_COLUMNS: &str = "deployment_id, from_version, to_version, state, \
     target_weights, next_weights, weight_history, stage, stage_not_before, \
     error, reason, created_at, updated_at";

/// Request body for creating a deployment.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateDeployment {
    pub to_version: String,
    #[serde(default = "default_replicas")]
    pub replicas: usize,
}

fn default_replicas() -> usize {
    1
}

/// Outcome of one engine tick, for logging and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tick {
    /// No deployment is in flight.
    Idle,
    Advanced {
        deployment_id: String,
        state: String,
    },
    /// Nothing to do yet: the dwell timer or the readiness gate has not opened.
    Waiting {
        deployment_id: String,
        state: String,
    },
    Failed {
        deployment_id: String,
        reason: String,
    },
}

/// Splits `total` across `count` replicas so the parts sum to `total`.
///
/// The remainder goes to the earliest replicas, which keeps the pool exactly at 100 for any
/// replica count while differing by at most one unit between replicas.
fn distribute(total: i32, count: usize) -> Vec<i32> {
    if count == 0 {
        return Vec::new();
    }
    let count_i32 = i32::try_from(count).unwrap_or(i32::MAX).max(1);
    let base = total.div_euclid(count_i32);
    let remainder = total.rem_euclid(count_i32);
    (0..count)
        .map(|index| {
            let position = i32::try_from(index).unwrap_or(i32::MAX);
            base + i32::from(position < remainder)
        })
        .collect()
}

/// Builds the weight vector that puts `serving_version` back in front of the pool.
///
/// Used by the failure cleanup and by rollback, both of which run after the engine has
/// already drained the source. Only `active` rows may appear — the weight API rejects any
/// request naming a draining or retired row — and only a running replica of the serving
/// version may carry a non-zero weight, because a non-zero weight on a stopped container
/// fails the whole request.
fn restore_weights(
    instances: &[InstanceRow],
    serving_version: Option<&str>,
) -> BTreeMap<String, i32> {
    let mut weights: BTreeMap<String, i32> = instances
        .iter()
        .filter(|instance| instance.desired_state == "active")
        .map(|instance| (instance.instance_id.clone(), 0))
        .collect();
    // The serving version's share is a percentage of the pool, so it is split across that
    // version's replicas: writing 100 per replica would multiply the pool by the count.
    let serving: Vec<&InstanceRow> = instances
        .iter()
        .filter(|instance| {
            instance.desired_state == "active"
                && instance.state == "running"
                && serving_version == Some(instance.version.as_str())
        })
        .collect();
    for (instance, share) in serving.iter().zip(distribute(100, serving.len())) {
        weights.insert(instance.instance_id.clone(), share);
    }
    weights
}

impl Fleet {
    pub(crate) async fn create_deployment(
        &self,
        request: CreateDeployment,
    ) -> Result<DeploymentRow, ControlError> {
        let to_release: ReleaseRow = self.release(&request.to_version).await?;
        if let Some(open) = self.open_deployment().await? {
            return Err(ControlError::conflict(format!(
                "deployment {} is still {}; finish or roll it back first",
                open.deployment_id, open.state
            )));
        }
        let active_instances = self.list_instances().await?;
        if active_instances
            .iter()
            .any(|row| row.version == request.to_version && row.desired_state == "active")
        {
            return Err(ControlError::conflict(format!(
                "core version {} already has active instances; a deployment introduces a new version",
                request.to_version
            )));
        }
        let from_version = serving_version(&active_instances);
        // Every stage rebuilds the pool from the target and the recorded source alone, so a
        // third version still holding weight would sit outside the vector: Caddy would serve
        // it beside a cutover whose own report sums to 100. Require a converged pool first.
        if let Some(other) = active_instances
            .iter()
            .find(|row| row.weight > 0 && from_version.as_deref() != Some(row.version.as_str()))
        {
            return Err(ControlError::conflict(format!(
                "core version {} still holds {} of the pool; converge the weights before deploying",
                other.version, other.weight
            )));
        }
        let now = now_ts();
        let deployment_id = format!("{DEPLOYMENT_ID_PREFIX}{}", nanoid::nanoid!(10));
        // Persist the record before any container exists: a placement failure must land on
        // a visible `failed` deployment rather than leave orphan containers behind an
        // empty page.
        sqlx::query(
            "INSERT INTO control.core_deployments \
             (deployment_id, from_version, to_version, state, target_weights, next_weights, \
              weight_history, stage, stage_not_before, created_at, updated_at) \
             VALUES ($1, $2, $3, 'pending', '{}'::jsonb, NULL, '[]'::jsonb, 0, NULL, $4, $4)",
        )
        .bind(&deployment_id)
        .bind(&from_version)
        .bind(&request.to_version)
        .bind(now)
        .execute(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_create", error))?;
        self.retain_recent_deployments().await?;

        let placed = self
            .deploy_for(
                DeployRequest {
                    version: to_release.version.clone(),
                    image: to_release.image.clone(),
                    replicas: request.replicas,
                    weight: 0,
                },
                &deployment_id,
            )
            .await;
        match placed {
            Ok(_) => {
                // Enter `warming`: the instances exist at weight 0 and the next tick
                // decides whether they became ready inside the warm-up window.
                // `pending` is the only state this write may leave: a rollback that
                // landed while placement ran must not be resurrected into a cutover the
                // operator already cancelled.
                let entered = sqlx::query(
                    "UPDATE control.core_deployments SET state = 'warming', updated_at = $2 \
                     WHERE deployment_id = $1 AND state = 'pending'",
                )
                .bind(&deployment_id)
                .bind(now_ts())
                .execute(self.pg())
                .await
                .map_err(|error| ControlError::database("deployment_warming", error))?;
                if entered.rows_affected() == 0 {
                    // Hand the placed replicas back to the previous version before
                    // reporting the race, so they cannot linger as an active target.
                    // The restore writes weights, so it must not interleave with a tick or a
                    // manual drain that already holds the gate.
                    let _gate = self.lock_weight_gate().await;
                    self.fail_deployment(
                        &deployment_id,
                        "deployment left pending while its instances were placed",
                    )
                    .await?;
                    return Err(ControlError::conflict(format!(
                        "deployment {deployment_id} left pending while its instances were placed"
                    )));
                }
                self.load_deployment(&deployment_id).await
            }
            Err(error) => {
                // The restore writes weights, so it must not interleave with a tick or a
                // manual drain that already holds the gate.
                let _gate = self.lock_weight_gate().await;
                self.fail_deployment(
                    &deployment_id,
                    &format!("placement failed: {}", error.message()),
                )
                .await?;
                Err(error)
            }
        }
    }

    pub(crate) async fn load_deployment(
        &self,
        deployment_id: &str,
    ) -> Result<DeploymentRow, ControlError> {
        sqlx::query_as::<_, DeploymentRow>(&format!(
            "SELECT {DEPLOYMENT_COLUMNS} FROM control.core_deployments WHERE deployment_id = $1"
        ))
        .bind(deployment_id)
        .fetch_optional(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_load", error))?
        .ok_or_else(|| ControlError::not_found(format!("unknown deployment {deployment_id}")))
    }

    pub(crate) async fn list_deployments(&self) -> Result<Vec<DeploymentRow>, ControlError> {
        sqlx::query_as::<_, DeploymentRow>(&format!(
            "SELECT {DEPLOYMENT_COLUMNS} FROM control.core_deployments \
             ORDER BY created_at DESC, deployment_id DESC LIMIT {RETAINED_DEPLOYMENTS}"
        ))
        .fetch_all(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_list", error))
    }

    pub(crate) async fn open_deployment(&self) -> Result<Option<DeploymentRow>, ControlError> {
        sqlx::query_as::<_, DeploymentRow>(&format!(
            "SELECT {DEPLOYMENT_COLUMNS} FROM control.core_deployments \
             WHERE state NOT IN ('completed', 'failed', 'rolled_back') \
             ORDER BY created_at DESC LIMIT 1"
        ))
        .fetch_optional(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_open", error))
    }

    async fn retain_recent_deployments(&self) -> Result<(), ControlError> {
        sqlx::query(
            "DELETE FROM control.core_deployments WHERE deployment_id IN ( \
                 SELECT deployment_id FROM control.core_deployments \
                 WHERE state IN ('completed', 'failed', 'rolled_back') \
                 ORDER BY created_at DESC OFFSET $1)",
        )
        .bind(RETAINED_DEPLOYMENTS)
        .execute(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_retention", error))?;
        Ok(())
    }

    async fn fail_deployment(&self, deployment_id: &str, reason: &str) -> Result<(), ControlError> {
        // Restore the weights before the record turns terminal: nothing retries a terminal
        // deployment, so failing first would leave the new version serving a partial weight
        // for good. A restore that cannot complete is logged instead of propagated: a record
        // left non-terminal blocks every later cutover, while a failed restore stays
        // repairable through the manual weight route precisely because nothing is open.
        if let Err(error) = self.quiesce_failed_deployment(deployment_id).await {
            tracing::warn!(
                component = "deployment",
                event = "deployment_quiesce_failed",
                deployment_id,
                err = error.message(),
                "could not restore weights while failing the deployment"
            );
        }
        // A rollback or a concurrent failure may already have taken the record terminal.
        // The predicate keeps a stale caller from rewriting a decision that was made.
        sqlx::query(
            "UPDATE control.core_deployments SET state = 'failed', error = $2, \
             next_weights = NULL, updated_at = $3 \
             WHERE deployment_id = $1 AND state NOT IN ('completed', 'failed', 'rolled_back')",
        )
        .bind(deployment_id)
        .bind(reason)
        .bind(now_ts())
        .execute(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_fail", error))?;
        tracing::warn!(
            component = "deployment",
            event = "deployment_failed",
            deployment_id,
            reason,
            "core deployment failed"
        );
        Ok(())
    }

    /// Returns traffic to the pre-deployment version after a failure.
    ///
    /// Instances placed by the failed deployment drop to zero, so a broken build cannot
    /// keep serving; the source version owns the pool. Only a deployment with no previous
    /// version can skip the restore: the final stage zeroes the source, so "nothing this
    /// deployment placed is serving" does not mean there is nothing to undo.
    async fn quiesce_failed_deployment(&self, deployment_id: &str) -> Result<(), ControlError> {
        let row = self.load_deployment(deployment_id).await?;
        let instances = self.list_instances().await?;
        let placed: Vec<&InstanceRow> = instances
            .iter()
            .filter(|instance| instance.deployment_id.as_deref() == Some(deployment_id))
            .collect();
        let source = row.from_version.clone();
        // Only a deployment with no previous version can skip the restore. The final
        // stage zeroes the source rows, so "nothing this deployment placed is serving"
        // does not mean "nothing to undo": the source still has to be put back.
        if source.is_none() && placed.iter().all(|instance| instance.weight == 0) {
            return Ok(());
        }
        // The final stage drains the source, so a restore built only from `active` rows
        // would put every replica at zero and load an empty pool. Reactivate the version
        // that should serve before reading the rows back.
        let mut serving_version = source.clone();
        if let Some(version) = source.as_deref()
            && self.reactivate_version(version).await? == 0
        {
            // The version that should own the pool has no replica left to serve. Loading
            // its all-zero route would take the site down while the deployment's own
            // replicas are still running, so the share goes to the version it placed.
            serving_version = Some(row.to_version.clone());
        }
        let instances = self.list_instances().await?;
        let weights = restore_weights(&instances, serving_version.as_deref());
        self.set_weights_locked(WeightsRequest { weights })
            .await
            .map(|_| ())
    }

    /// Puts a version's still-running replicas back into rotation.
    ///
    /// Returns how many replicas can take traffic. The drain timeline is cleared with the
    /// routing intent: a proof earned in the previous drain says nothing about the next
    /// one, and keeping it would let the following cutover report a still-full spool as
    /// drained.
    async fn reactivate_version(&self, version: &str) -> Result<usize, ControlError> {
        let instances = self.list_instances().await?;
        let now = now_ts();
        let mut serving = 0;
        for instance in instances.iter().filter(|row| row.version == version) {
            if instance.state != "running" {
                continue;
            }
            serving += 1;
            if instance.desired_state == "active" {
                continue;
            }
            sqlx::query(
                "UPDATE control.core_instances SET desired_state = 'active', \
                 drain_deadline = NULL, drain_forced = false, \
                 draining_started_at = NULL, spool_zero_at = NULL, updated_at = $2 \
                 WHERE instance_id = $1",
            )
            .bind(&instance.instance_id)
            .bind(now)
            .execute(self.pg())
            .await
            .map_err(|error| ControlError::database("deployment_reactivate", error))?;
        }
        Ok(serving)
    }

    /// Advances the open deployment by at most one stage.
    ///
    /// Called from the periodic reconcile loop. Every decision re-reads the instance rows,
    /// so a stale stage cannot outlive a restart.
    pub(crate) async fn advance_deployment(&self) -> Result<Tick, ControlError> {
        // Hold the gate across the decision, the database write and the Caddy load so a
        // concurrent manual weight change cannot land in between.
        let _gate = self.lock_weight_gate().await;
        let Some(row) = self.open_deployment().await? else {
            return Ok(Tick::Idle);
        };
        let instances = self.list_instances().await?;
        let target: Vec<&InstanceRow> = instances
            .iter()
            .filter(|instance| {
                instance.deployment_id.as_deref() == Some(row.deployment_id.as_str())
            })
            .collect();
        let source: Vec<&InstanceRow> = row
            .from_version
            .as_deref()
            .map(|version| {
                instances
                    .iter()
                    .filter(|instance| instance.version == version)
                    .collect()
            })
            .unwrap_or_default();
        let now = now_ts();
        let policy = self.deployment_policy.clone();

        match row.state.as_str() {
            "pending" | "warming" => {
                if now - row.created_at > policy.warmup_timeout_secs {
                    return self
                        .fail_tick(
                            &row.deployment_id,
                            "warm-up timeout: new instances never became ready",
                        )
                        .await;
                }
                // `pending` means placement has not finished writing the instance rows
                // yet. An empty target there is expected, not a placement failure.
                if row.state == "pending" {
                    return Ok(Tick::Waiting {
                        deployment_id: row.deployment_id,
                        state: "pending".to_string(),
                    });
                }
                if target.is_empty() {
                    return self
                        .fail_tick(
                            &row.deployment_id,
                            "no instances were placed for the target version",
                        )
                        .await;
                }
                // Only replicas that are still meant to serve are waited for: an operator may
                // drain one during warm-up, and `advance_stage` already names every other
                // active row at zero. Waiting on the drained one would hold the whole cutover
                // until the warm-up timeout and then fail it.
                let warming: Vec<&InstanceRow> = target
                    .iter()
                    .copied()
                    .filter(|instance| instance.desired_state == "active")
                    .collect();
                if warming.is_empty() {
                    return self
                        .fail_tick(
                            &row.deployment_id,
                            "every replica of the target version was drained before the cutover started",
                        )
                        .await;
                }
                for instance in warming {
                    if instance.state != "running" || !self.instance_ready(instance).await {
                        return Ok(Tick::Waiting {
                            deployment_id: row.deployment_id,
                            state: "warming".to_string(),
                        });
                    }
                }
                self.transition(&row.deployment_id, "ready", None).await?;
                Ok(Tick::Advanced {
                    deployment_id: row.deployment_id,
                    state: "ready".to_string(),
                })
            }
            "ready" | "shifting" => {
                // A stage that cannot be applied (no replica able to take traffic, a
                // weight request the API refuses) must not leave the record open for
                // ever: nothing else moves `ready` or `shifting` out of the way, and an
                // open deployment blocks every later cutover.
                if row
                    .stage_not_before
                    .is_some_and(|not_before| now < not_before)
                {
                    return Ok(Tick::Waiting {
                        deployment_id: row.deployment_id,
                        state: row.state,
                    });
                }
                // Checked after the dwell gate: a stage waiting out a dwell longer than
                // the timeout is waiting by design, not stuck.
                if now - row.updated_at > policy.stage_timeout_secs {
                    return self
                        .fail_tick(
                            &row.deployment_id,
                            "stage timeout: the next weight stage could not be applied",
                        )
                        .await;
                }
                self.advance_stage(&row, &target, &source).await
            }
            "draining_old" => {
                if now - row.updated_at > policy.drain_timeout_secs {
                    return self
                        .fail_tick(
                            &row.deployment_id,
                            "drain timeout: the previous version did not drain",
                        )
                        .await;
                }
                // The target must still be carrying the pool. Draining the last target
                // replica after 100 % would otherwise let the cutover complete with no
                // version serving at all.
                // A dead target keeps its stored weight, so the state must be checked too.
                if !target
                    .iter()
                    .any(|instance| instance.weight > 0 && instance.state == "running")
                {
                    return self
                        .fail_tick(
                            &row.deployment_id,
                            "the target version stopped carrying traffic before the cutover finished",
                        )
                        .await;
                }
                // A source replica that crashed is stored with Docker's raw state (`exited`),
                // and it can never earn the spool proof afterwards: accept any row that is no
                // longer running instead of waiting out the drain timeout.
                let drained = source.iter().all(|instance| {
                    instance.weight == 0
                        && (instance.state != "running" || fleet::drain_proof_satisfied(instance))
                });
                if !drained {
                    return Ok(Tick::Waiting {
                        deployment_id: row.deployment_id,
                        state: row.state,
                    });
                }
                self.transition(&row.deployment_id, "completed", None)
                    .await?;
                Ok(Tick::Advanced {
                    deployment_id: row.deployment_id,
                    state: "completed".to_string(),
                })
            }
            // A crash between recording the rollback intent and loading Caddy leaves the
            // record non-terminal, which blocks every later deployment. Replaying the
            // restore is idempotent, so the tick can finish it.
            "rolling_back" => {
                // A rollback is a single weight write: it either lands at once or the fleet
                // is refusing it. Without a deadline the record would stay non-terminal and
                // block every later cutover, and nothing else moves this state.
                if now - row.updated_at > policy.stage_timeout_secs {
                    return self
                        .fail_tick(
                            &row.deployment_id,
                            "rollback timeout: the previous version could not be restored",
                        )
                        .await;
                }
                self.finish_rollback(&row, row.reason.as_deref()).await?;
                Ok(Tick::Advanced {
                    deployment_id: row.deployment_id,
                    state: "rolled_back".to_string(),
                })
            }
            other => Ok(Tick::Waiting {
                deployment_id: row.deployment_id,
                state: other.to_string(),
            }),
        }
    }

    async fn fail_tick(&self, deployment_id: &str, reason: &str) -> Result<Tick, ControlError> {
        self.fail_deployment(deployment_id, reason).await?;
        Ok(Tick::Failed {
            deployment_id: deployment_id.to_string(),
            reason: reason.to_string(),
        })
    }

    /// Applies the next stage's weights. Holding the fleet gate for the whole transition
    /// keeps a concurrent manual weight change out from between the database write and
    /// the Caddy load.
    async fn advance_stage(
        &self,
        row: &DeploymentRow,
        target: &[&InstanceRow],
        source: &[&InstanceRow],
    ) -> Result<Tick, ControlError> {
        let policy = self.deployment_policy.clone();
        let current = row.stage.max(0) as usize;
        // Only active rows may appear in a weight request, and a replica that was drained
        // mid-rollout must not keep a stale share.
        let active_target: Vec<&InstanceRow> = target
            .iter()
            .copied()
            .filter(|instance| instance.desired_state == "active")
            .collect();
        let active_source: Vec<&InstanceRow> = source
            .iter()
            .copied()
            .filter(|instance| instance.desired_state == "active")
            .collect();
        // A non-zero weight on a stopped container fails the whole request, so only a
        // running replica may carry one. Every other active row is named at zero instead
        // of being dropped from the request, which would leave its old weight in place.
        let running_target: Vec<&InstanceRow> = active_target
            .iter()
            .copied()
            .filter(|instance| instance.state == "running")
            .collect();
        let running_source: Vec<&InstanceRow> = active_source
            .iter()
            .copied()
            .filter(|instance| instance.state == "running")
            .collect();

        let Some(mut next) = policy.next_stage(current) else {
            let state = if source.is_empty() {
                "completed"
            } else {
                // Nothing else opens a drain window for the old version, and without one
                // the post-drain proof never exists: `draining_old` would wait out its
                // timeout and fail every deployment at the final stage.
                let now = now_ts();
                for instance in &active_source {
                    sqlx::query(
                        "UPDATE control.core_instances SET weight = 0, \
                         desired_state = 'draining', updated_at = $2, \
                         draining_started_at = COALESCE(draining_started_at, $2) \
                         WHERE instance_id = $1",
                    )
                    .bind(&instance.instance_id)
                    .bind(now)
                    .execute(self.pg())
                    .await
                    .map_err(|error| ControlError::database("deployment_drain_source", error))?;
                }
                "draining_old"
            };
            self.transition(&row.deployment_id, state, None).await?;
            return Ok(Tick::Advanced {
                deployment_id: row.deployment_id.clone(),
                state: state.to_string(),
            });
        };
        // Nothing is serving yet: a partial stage would leave the pool short of 100, and the
        // guard below would fail the deployment. A source-less cutover is a single step.
        if row.from_version.is_none() {
            while let Some(later) = policy.next_stage(next) {
                next = later;
            }
        }
        let target_weight = policy.stage_weight(next);
        // A version with no running replica cannot take traffic: applying the stage would
        // move the target's share onto nothing and leave the pool short of 100.
        if target_weight > 0 && running_target.is_empty() {
            return self
                .fail_tick(
                    &row.deployment_id,
                    "the target version has no replica able to take traffic",
                )
                .await;
        }
        if target_weight < 100 && running_source.is_empty() {
            return self
                .fail_tick(
                    &row.deployment_id,
                    "the previous version has no replica able to keep the rest of the pool",
                )
                .await;
        }
        let mut weights = row.weights();
        // Only active rows may appear in a weight request, and a replica that was drained
        // mid-rollout must not keep a stale share. Rebuild from the rows this stage owns.
        let allowed: std::collections::BTreeSet<&str> = target
            .iter()
            .chain(source.iter())
            .filter(|instance| instance.desired_state == "active")
            .map(|instance| instance.instance_id.as_str())
            .collect();
        weights.retain(|instance_id, _| allowed.contains(instance_id.as_str()));
        // Name every active row this stage owns, at zero. A stopped row then carries an
        // explicit zero instead of keeping the weight it had before it died.
        for instance in active_target.iter().chain(active_source.iter()) {
            weights.insert(instance.instance_id.clone(), 0);
        }
        // `stage_weight` is the share the target *version* holds, so it must be spread over
        // that version's replicas: writing the whole share per replica would multiply the
        // pool by the replica count and hand the target more traffic than the stage says.
        for (instance, share) in running_target
            .iter()
            .zip(distribute(target_weight, running_target.len()))
        {
            weights.insert(instance.instance_id.clone(), share);
        }
        // Keep the previous version at `100 - target`, so the pool always sums to 100 and
        // Caddy never sees a partial cutover.
        for (instance, share) in running_source
            .iter()
            .zip(distribute(100 - target_weight, running_source.len()))
        {
            // Overwrite, never `or_insert`: the source key is already present from the
            // previous stage, and keeping it would freeze the old version at its first
            // stage weight so the pool no longer sums to 100.
            weights.insert(instance.instance_id.clone(), share);
        }
        self.set_weights_locked(WeightsRequest {
            weights: weights.clone(),
        })
        .await?;

        let mut history = row.history();
        history.push(WeightSnapshot {
            at: now_ts(),
            stage: next,
            weights: weights.clone(),
        });
        let next_weights = policy.next_stage(next).map(|stage| {
            let mut ahead = weights.clone();
            let ahead_target = policy.stage_weight(stage);
            for (instance, share) in running_target
                .iter()
                .zip(distribute(ahead_target, running_target.len()))
            {
                ahead.insert(instance.instance_id.clone(), share);
            }
            // The preview must describe the next pool, so the source moves with the target.
            for (instance, share) in running_source
                .iter()
                .zip(distribute(100 - ahead_target, running_source.len()))
            {
                ahead.insert(instance.instance_id.clone(), share);
            }
            serde_json::to_value(ahead).unwrap_or(Value::Null)
        });
        let now = now_ts();
        sqlx::query(
            "UPDATE control.core_deployments SET state = 'shifting', stage = $2, \
             target_weights = $3, next_weights = $4, weight_history = $5, \
             stage_not_before = $6, updated_at = $7 WHERE deployment_id = $1",
        )
        .bind(&row.deployment_id)
        .bind(next as i32)
        .bind(json!(weights))
        .bind(next_weights)
        .bind(json!(history))
        .bind(now + policy.min_dwell_secs)
        .bind(now)
        .execute(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_shift", error))?;
        Ok(Tick::Advanced {
            deployment_id: row.deployment_id.clone(),
            state: "shifting".to_string(),
        })
    }

    /// Operator-driven stage advance: an operator watching a canary must be able to move
    /// it without waiting out the dwell timer.
    pub(crate) async fn shift_deployment(
        &self,
        deployment_id: &str,
    ) -> Result<DeploymentRow, ControlError> {
        // Shifting rewrites weights, so it shares the transition gate with the tick.
        let _gate = self.lock_weight_gate().await;
        let row = self.load_deployment(deployment_id).await?;
        if !matches!(row.state.as_str(), "ready" | "shifting") {
            return Err(ControlError::conflict(format!(
                "deployment {deployment_id} is {}; weights shift only from ready or shifting",
                row.state
            )));
        }
        let instances = self.list_instances().await?;
        let target: Vec<&InstanceRow> = instances
            .iter()
            .filter(|instance| {
                instance.deployment_id.as_deref() == Some(row.deployment_id.as_str())
            })
            .collect();
        if target.is_empty() {
            return Err(ControlError::conflict(
                "the target version has no instances to shift",
            ));
        }
        let source: Vec<&InstanceRow> = row
            .from_version
            .as_deref()
            .map(|version| {
                instances
                    .iter()
                    .filter(|instance| instance.version == version)
                    .collect()
            })
            .unwrap_or_default();
        // The operator has explicitly decided to move now, so clear the dwell gate.
        sqlx::query(
            "UPDATE control.core_deployments SET stage_not_before = NULL WHERE deployment_id = $1",
        )
        .bind(deployment_id)
        .execute(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_shift_gate", error))?;
        self.advance_stage(&row, &target, &source).await?;
        self.load_deployment(deployment_id).await
    }

    /// Rolls a deployment back to its source version.
    pub(crate) async fn rollback_deployment(
        &self,
        deployment_id: &str,
        reason: Option<&str>,
    ) -> Result<DeploymentRow, ControlError> {
        // Rollback rewrites weights, so it shares the transition gate with the tick.
        let _gate = self.lock_weight_gate().await;
        let row = self.load_deployment(deployment_id).await?;
        if deployment_state_is_terminal(&row.state) {
            return Err(ControlError::conflict(format!(
                "deployment {deployment_id} is already {}",
                row.state
            )));
        }
        sqlx::query(
            "UPDATE control.core_deployments SET state = 'rolling_back', reason = $2, \
             updated_at = $3 WHERE deployment_id = $1",
        )
        .bind(deployment_id)
        .bind(reason)
        .bind(now_ts())
        .execute(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_rolling_back", error))?;
        self.finish_rollback(&row, reason).await
    }

    /// Applies the restore vector and closes a rollback that is already `rolling_back`.
    ///
    /// Takes no gate: the operator path and the reconcile tick both already hold it. Sharing
    /// the body means a crash between recording the intent and loading Caddy is repaired by
    /// the next tick instead of leaving a record that blocks every later deployment.
    async fn finish_rollback(
        &self,
        row: &DeploymentRow,
        reason: Option<&str>,
    ) -> Result<DeploymentRow, ControlError> {
        let deployment_id = row.deployment_id.as_str();
        let Some(from_version) = row.from_version.as_deref() else {
            // A first deployment has no previous version to restore: the only safe
            // rollback is to take the new version out of rotation entirely.
            if let Err(error) = self.drain_target_instances(row).await {
                // Leaving the record `rolling_back` because the drain failed would block
                // every later deployment, so it takes the failure exit like any other stage.
                self.fail_deployment(
                    deployment_id,
                    &format!("rollback could not drain the target: {}", error.message()),
                )
                .await?;
                return Err(error);
            }
            sqlx::query(
                "UPDATE control.core_deployments SET state = 'rolled_back', \
                 next_weights = NULL, reason = COALESCE($2, reason), updated_at = $3 \
                 WHERE deployment_id = $1",
            )
            .bind(deployment_id)
            .bind(reason)
            .bind(now_ts())
            .execute(self.pg())
            .await
            .map_err(|error| ControlError::database("deployment_rolled_back", error))?;
            return self.load_deployment(deployment_id).await;
        };
        // Rollback almost always runs while the source is draining, so the source has to be
        // put back into rotation before the restore vector is built.
        if self.reactivate_version(from_version).await? == 0 {
            // Rolling back to a version with no running replica cannot do what the operator
            // asked, and the all-zero vector it would produce takes the whole pool down.
            self.fail_deployment(
                deployment_id,
                "the previous version has no replica able to take traffic",
            )
            .await?;
            return Err(ControlError::conflict(
                "the previous version has no replica able to take traffic",
            ));
        }
        let instances = self.list_instances().await?;
        let weights = restore_weights(&instances, Some(from_version));
        if let Err(error) = self
            .set_weights_locked(WeightsRequest {
                weights: weights.clone(),
            })
            .await
        {
            // A Caddy failure mid-rollback must not leave the record claiming progress.
            self.fail_deployment(
                deployment_id,
                &format!("rollback could not apply weights: {}", error.message()),
            )
            .await?;
            return Err(error);
        }
        sqlx::query(
            "UPDATE control.core_deployments SET state = 'rolled_back', next_weights = NULL, \
             updated_at = $2 WHERE deployment_id = $1",
        )
        .bind(deployment_id)
        .bind(now_ts())
        .execute(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_rolled_back", error))?;
        tracing::info!(
            component = "deployment",
            event = "deployment_rolled_back",
            deployment_id,
            from_version = %from_version,
            "rolled a core deployment back to the previous version"
        );
        self.load_deployment(deployment_id).await
    }

    /// Takes every target instance to weight 0 and requests a drain, for a rollback that
    /// has no previous version to restore.
    async fn drain_target_instances(&self, row: &DeploymentRow) -> Result<(), ControlError> {
        let instances = self.list_instances().await?;
        let weights: BTreeMap<String, i32> = instances
            .iter()
            .filter(|instance| instance.deployment_id.as_deref() == Some(&row.deployment_id))
            .filter(|instance| instance.desired_state == "active")
            .map(|instance| (instance.instance_id.clone(), 0))
            .collect();
        if weights.is_empty() {
            return Ok(());
        }
        self.set_weights_locked(WeightsRequest { weights }).await?;
        Ok(())
    }

    async fn transition(
        &self,
        deployment_id: &str,
        state: &str,
        error: Option<&str>,
    ) -> Result<(), ControlError> {
        sqlx::query(
            "UPDATE control.core_deployments SET state = $2, error = COALESCE($3, error), \
             updated_at = $4 WHERE deployment_id = $1",
        )
        .bind(deployment_id)
        .bind(state)
        .bind(error)
        .bind(now_ts())
        .execute(self.pg())
        .await
        .map_err(|error| ControlError::database("deployment_transition", error))?;
        Ok(())
    }
}

/// Version currently holding the most traffic, if any: the rollback target of a new
/// deployment.
fn serving_version(instances: &[InstanceRow]) -> Option<String> {
    let mut per_version: BTreeMap<&str, i32> = BTreeMap::new();
    for instance in instances {
        if instance.weight > 0 && instance.desired_state == "active" {
            *per_version.entry(instance.version.as_str()).or_default() += instance.weight;
        }
    }
    per_version
        .into_iter()
        .max_by_key(|(_, weight)| *weight)
        .map(|(version, _)| version.to_string())
}

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Parses a stage list; exposed for the environment contract test.
#[cfg(test)]
fn parse_stages_for_tests(raw: &str) -> Result<Vec<i32>, String> {
    parse_stages(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stage weight is a version share, so the replicas of one version must split it
    /// rather than each taking the whole thing.
    #[test]
    fn a_version_share_is_split_across_its_replicas() {
        assert_eq!(distribute(100, 1), vec![100]);
        assert_eq!(distribute(10, 2), vec![5, 5]);
        assert_eq!(distribute(10, 3), vec![4, 3, 3]);
        assert_eq!(distribute(0, 4), vec![0, 0, 0, 0]);
        assert!(distribute(50, 0).is_empty());
        for count in 1..=8 {
            let parts = distribute(50, count);
            assert_eq!(parts.len(), count);
            assert_eq!(parts.iter().sum::<i32>(), 50, "count {count}");
        }
    }

    fn instance_row(id: &str, version: &str, state: &str, desired_state: &str) -> InstanceRow {
        InstanceRow {
            instance_id: id.to_string(),
            version: version.to_string(),
            image: format!("hikari:{version}"),
            placement_id: "placement".to_string(),
            host_id: "host".to_string(),
            runtime_ref: None,
            data_endpoint: None,
            desired_state: desired_state.to_string(),
            weight: 0,
            state: state.to_string(),
            config_revision: 0,
            inflight: 0,
            spool_unacked: 0,
            last_heartbeat: None,
            drain_deadline: None,
            created_at: 0,
            updated_at: 0,
            deployment_id: None,
            draining_started_at: None,
            spool_zero_at: None,
            cleanup_blocked_at: None,
            spool_dropped_total: 0,
            spool_bytes: 0,
            spool_oldest_unacked_at: None,
            spool_attached: None,
            drain_forced: false,
        }
    }

    /// The engine drains the source at the final stage, so a restore built from `active`
    /// rows alone would load an empty pool. Reactivation happens before this vector is
    /// built; the vector's own job is to give the serving version the pool and everyone
    /// else zero.
    #[test]
    fn a_restore_hands_the_whole_pool_back_to_the_serving_version() {
        let rows = vec![
            instance_row("old-a", "1.3.2", "running", "active"),
            instance_row("new-a", "1.4.0", "running", "active"),
        ];
        let weights = restore_weights(&rows, Some("1.3.2"));
        assert_eq!(weights.get("old-a"), Some(&100));
        assert_eq!(weights.get("new-a"), Some(&0));
        assert_eq!(weights.values().sum::<i32>(), 100);
    }

    /// The weight API rejects a request that names a draining or retired row, and a
    /// non-zero weight on a stopped container. Either mistake fails the whole restore, so
    /// a crashed source must not be named at all rather than named at zero.
    #[test]
    fn a_restore_never_names_a_row_the_weight_api_would_reject() {
        let rows = vec![
            instance_row("old-a", "1.3.2", "stopped", "active"),
            instance_row("old-b", "1.3.2", "running", "draining"),
            instance_row("new-a", "1.4.0", "running", "active"),
        ];
        let weights = restore_weights(&rows, Some("1.3.2"));
        // `old-a` is active but not running, so it is named at zero rather than 100.
        assert_eq!(weights.get("old-a"), Some(&0));
        // `old-b` is draining, so it must not appear at all.
        assert!(!weights.contains_key("old-b"));
        assert_eq!(weights.get("new-a"), Some(&0));
        // No positive weight remains: the caller sees an empty pool rather than a rejected
        // request, which is the honest outcome when the source cannot serve.
        assert_eq!(weights.values().copied().max(), Some(0));
    }

    #[test]
    fn default_policy_matches_the_documented_ramp() {
        let policy = DeploymentPolicy::default();
        assert_eq!(policy.stages(), &[0, 10, 50, 100]);
        assert_eq!(policy.min_dwell_secs(), 60);
        assert_eq!(policy.stage_weight(0), 0);
        assert_eq!(policy.stage_weight(3), 100);
        assert_eq!(policy.next_stage(0), Some(1));
        assert_eq!(policy.next_stage(3), None);
    }

    #[test]
    fn stage_lists_must_start_at_zero_end_at_hundred_and_increase() {
        assert_eq!(
            parse_stages_for_tests("0,10,50,100").unwrap(),
            vec![0, 10, 50, 100]
        );
        assert_eq!(
            parse_stages_for_tests(" 0 , 25 , 100 ").unwrap(),
            vec![0, 25, 100]
        );
        assert!(parse_stages_for_tests("10,50,100").is_err());
        assert!(parse_stages_for_tests("0,50,90").is_err());
        assert!(parse_stages_for_tests("0,50,50,100").is_err());
        assert!(parse_stages_for_tests("0,100").is_ok());
        assert!(parse_stages_for_tests("100").is_err());
        assert!(parse_stages_for_tests("0,10").is_err());
    }

    #[test]
    fn serving_version_picks_the_version_with_the_most_weight() {
        let row = |version: &str, weight: i32, desired: &str| InstanceRow {
            instance_id: format!("{version}-a"),
            version: version.to_string(),
            image: "img".to_string(),
            placement_id: "p".to_string(),
            host_id: "h".to_string(),
            runtime_ref: None,
            data_endpoint: None,
            desired_state: desired.to_string(),
            weight,
            state: "running".to_string(),
            config_revision: 0,
            inflight: 0,
            spool_unacked: 0,
            last_heartbeat: None,
            drain_deadline: None,
            created_at: 0,
            updated_at: 0,
            deployment_id: None,
            draining_started_at: None,
            spool_zero_at: None,
            cleanup_blocked_at: None,
            spool_dropped_total: 0,
            spool_bytes: 0,
            spool_oldest_unacked_at: None,
            spool_attached: None,
            drain_forced: false,
        };
        assert_eq!(serving_version(&[]), None);
        assert_eq!(
            serving_version(&[row("1.0.0", 0, "active")]),
            None,
            "a zero-weight pool is not serving"
        );
        assert_eq!(
            serving_version(&[row("1.0.0", 40, "active"), row("0.9.0", 60, "active")]),
            Some("0.9.0".to_string())
        );
        assert_eq!(
            serving_version(&[row("1.0.0", 100, "draining")]),
            None,
            "draining instances are not the rollback target"
        );
    }
}
