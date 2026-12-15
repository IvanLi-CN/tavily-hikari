//! Control-owned core fleet registry, placement, and weighted Caddy cutover.
//!
//! The control role is the source of truth for core releases and instances. Every mutating
//! operation writes PostgreSQL first, then atomically loads the rendered Caddy config; a
//! Caddy failure restores the previous weights/desired states before returning an error.
//! Docker and Caddy are only reachable from control.

use std::collections::{BTreeMap, HashSet};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use hikari_protocol::Heartbeat;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tracing::{info, warn};

use super::caddy::{CaddyClient, Upstream};
use super::docker::{CoreContainerSpec, DockerClient, image_repository, is_digest};
use super::transport::{Endpoint, request, request_with_headers};
use super::{ControlError, env_non_empty};

const DEFAULT_STATE_ROOT: &str = "/var/lib/hikari/core";
const DEFAULT_EDGE_NETWORK: &str = "hikari-edge";
const DEFAULT_CONTROL_NETWORK: &str = "hikari-core-control";
const DEFAULT_EDGE_SUBNET: &str = "172.31.240.0/24";
const DEFAULT_IP_START: &str = "172.31.240.10";
const DEFAULT_CONTROL_URL: &str = "http://control:8787";
const DEFAULT_CADDY_SOCKET: &str = "/run/caddy/admin.sock";
const DEFAULT_CADDY_BASE_CONFIG: &str = "/etc/caddy/bootstrap.json";
const DEFAULT_PLACEMENT_ID: &str = "docker-local";
const DEFAULT_PRUNE_GRACE_SECS: i64 = 3600;
const DEFAULT_MAX_REPLICAS: usize = 8;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_INSTANCE_ID_LEN: usize = 128;
/// A heartbeat older than this cannot keep a drained instance from being stopped.
const HEARTBEAT_STALE_SECS: i64 = 300;

mod console_ops;

/// Static placement settings read once from the control environment.

#[derive(Debug, Clone)]
pub(crate) struct FleetConfig {
    pub state_root: PathBuf,
    pub edge_network: String,
    pub control_network: String,
    pub edge_subnet: Ipv4Subnet,
    pub ip_start: Ipv4Addr,
    pub control_url: String,
    pub control_token: Option<String>,
    pub compose_project: Option<String>,
    pub host_id: String,
    pub placement_id: String,
    pub prune_grace_secs: i64,
    pub max_replicas: usize,
}

impl FleetConfig {
    pub(crate) fn from_env() -> Result<Self, String> {
        let edge_subnet = Ipv4Subnet::parse(
            &env_non_empty("HIKARI_CORE_EDGE_SUBNET")
                .unwrap_or_else(|| DEFAULT_EDGE_SUBNET.to_string()),
        )?;
        let ip_start = env_non_empty("HIKARI_CORE_IP_START")
            .unwrap_or_else(|| DEFAULT_IP_START.to_string())
            .parse::<Ipv4Addr>()
            .map_err(|error| format!("HIKARI_CORE_IP_START is not an IPv4 address: {error}"))?;
        if !edge_subnet.contains(ip_start) {
            return Err(format!(
                "HIKARI_CORE_IP_START {ip_start} is outside HIKARI_CORE_EDGE_SUBNET"
            ));
        }
        Ok(Self {
            state_root: PathBuf::from(
                env_non_empty("HIKARI_CORE_STATE_ROOT")
                    .unwrap_or_else(|| DEFAULT_STATE_ROOT.to_string()),
            ),
            edge_network: env_non_empty("HIKARI_CORE_EDGE_NETWORK")
                .unwrap_or_else(|| DEFAULT_EDGE_NETWORK.to_string()),
            control_network: env_non_empty("HIKARI_CORE_CONTROL_NETWORK")
                .unwrap_or_else(|| DEFAULT_CONTROL_NETWORK.to_string()),
            edge_subnet,
            ip_start,
            control_url: env_non_empty("HIKARI_CORE_CONTROL_URL")
                .unwrap_or_else(|| DEFAULT_CONTROL_URL.to_string()),
            control_token: env_non_empty("CORE_CONTROL_TOKEN"),
            compose_project: env_non_empty("HIKARI_CORE_COMPOSE_PROJECT"),
            host_id: env_non_empty("HIKARI_HOST_ID")
                .or_else(|| env_non_empty("HOSTNAME"))
                .unwrap_or_else(|| "local".to_string()),
            placement_id: env_non_empty("HIKARI_PLACEMENT_ID")
                .unwrap_or_else(|| DEFAULT_PLACEMENT_ID.to_string()),
            prune_grace_secs: env_non_empty("HIKARI_CORE_PRUNE_GRACE_SECS")
                .and_then(|raw| raw.parse::<i64>().ok())
                .unwrap_or(DEFAULT_PRUNE_GRACE_SECS)
                .max(0),
            max_replicas: env_non_empty("HIKARI_CORE_MAX_REPLICAS")
                .and_then(|raw| raw.parse::<usize>().ok())
                .unwrap_or(DEFAULT_MAX_REPLICAS)
                .clamp(1, 32),
        })
    }

    fn caddy_socket() -> PathBuf {
        PathBuf::from(
            env_non_empty("HIKARI_CADDY_ADMIN_SOCKET")
                .unwrap_or_else(|| DEFAULT_CADDY_SOCKET.to_string()),
        )
    }

    fn caddy_base_config() -> PathBuf {
        PathBuf::from(
            env_non_empty("HIKARI_CADDY_BASE_CONFIG")
                .unwrap_or_else(|| DEFAULT_CADDY_BASE_CONFIG.to_string()),
        )
    }
}

/// The fleet service shared by every `/internal/v1/fleet/*` route.
pub(crate) struct Fleet {
    pg: PgPool,
    docker: DockerClient,
    caddy: CaddyClient,
    config: FleetConfig,
    /// Stage plan for deployments; read once at construction.
    pub(crate) deployment_policy: super::deployment::DeploymentPolicy,
    gate: Mutex<()>,
    #[cfg(test)]
    skip_readiness_probe: bool,
}

impl std::fmt::Debug for Fleet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Fleet")
            .field("placement_id", &self.config.placement_id)
            .field("host_id", &self.config.host_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub(crate) struct ReleaseRow {
    pub version: String,
    pub image: String,
    /// `sha256:` digest the image was pulled at; `None` until a pull pins it.
    pub image_digest: Option<String>,
    pub protocol_min: i32,
    pub protocol_max: i32,
    pub config_schema_min: i32,
    pub config_schema_max: i32,
    pub features: Value,
    pub build: Value,
    pub registered_at: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub(crate) struct InstanceRow {
    pub instance_id: String,
    pub version: String,
    pub image: String,
    pub placement_id: String,
    pub host_id: String,
    pub runtime_ref: Option<String>,
    pub data_endpoint: Option<String>,
    pub desired_state: String,
    pub weight: i32,
    pub state: String,
    pub config_revision: i64,
    pub inflight: i64,
    pub spool_unacked: i64,
    pub last_heartbeat: Option<i64>,
    pub drain_deadline: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Deployment that placed this instance; `None` for startup reconcile instances.
    pub deployment_id: Option<String>,
    /// When the instance entered `draining`. A spool zero observed before this point is
    /// a leftover from active serving and cannot stand as a drain proof.
    pub draining_started_at: Option<i64>,
    /// First instant after `draining_started_at` at which the spool reported zero
    /// unacknowledged events. This, and only this, is the prune proof.
    pub spool_zero_at: Option<i64>,
    /// Why prune refused to remove this instance's state directory.
    pub cleanup_blocked_at: Option<i64>,
    pub spool_dropped_total: i64,
    pub spool_bytes: i64,
    pub spool_oldest_unacked_at: Option<i64>,
    pub spool_attached: Option<bool>,
    /// A forced drain may stop the container without waiting for in-flight work.
    pub drain_forced: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ReleaseRequest {
    pub version: String,
    pub image: String,
    /// Digest supplied by the operator; a pull replaces it with the registry's answer.
    #[serde(default)]
    pub image_digest: Option<String>,
    #[serde(default = "default_protocol")]
    pub protocol_min: i32,
    #[serde(default = "default_protocol")]
    pub protocol_max: i32,
    #[serde(default = "default_schema")]
    pub config_schema_min: i32,
    #[serde(default = "default_schema")]
    pub config_schema_max: i32,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub build: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DeployRequest {
    pub version: String,
    pub image: String,
    pub replicas: usize,
    #[serde(default)]
    pub weight: i32,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WeightsRequest {
    pub weights: BTreeMap<String, i32>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DrainRequest {
    pub instance_id: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub deadline: Option<String>,
    /// Force drain: stop waiting for in-flight work and take the instance down now.
    ///
    /// A forced drain can cut live streams, so it requires a reason and is confirmed
    /// separately in the console. It never skips the spool proof: an instance whose spool
    /// still holds events is drained but not prunable.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RollbackRequest {
    pub version: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RetireRequest {
    pub instance_id: String,
    #[serde(default = "default_retire_grace_secs")]
    pub grace_secs: u64,
}

fn default_retire_grace_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DrainOutcome {
    pub instance: InstanceRow,
    pub drain_delivered: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PruneReport {
    pub pruned: Vec<String>,
    pub retained: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReconcileReport {
    pub updated: Vec<String>,
    pub missing: Vec<String>,
    pub unknown: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StartupReport {
    pub version: String,
    pub release_registered: bool,
    pub deployed: Vec<String>,
    pub reconcile: ReconcileReport,
}

fn default_protocol() -> i32 {
    hikari_protocol::PROTOCOL_VERSION as i32
}

pub(crate) fn default_schema() -> i32 {
    1
}

/// Evidence that a pruned instance's spool holds no unacknowledged usage events.
///
/// Deleting the per-instance state directory destroys any spooled event that was never
/// ingested, so prune only removes it with one of these proofs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpoolDrainProof {
    /// The core answered the status fast path with an attached, empty spool.
    StatusFastPath,
    /// The instance was retired on purpose after a heartbeat reported no in-flight work
    /// and an empty spool.
    FinalHeartbeatAck,
    /// No proof available: the spool may still hold events control never saw.
    Unknown,
}

/// Answer of one core status fast-path probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpoolProbe {
    /// The core answered with an attached, empty spool.
    Drained,
    /// The core answered and still reports this many unacknowledged events.
    Residual(u64),
    /// The core did not answer, or answered without a usable spool summary.
    Unavailable,
}

impl Fleet {
    /// Builds the fleet service when `HIKARI_DOCKER_HOST` is configured.
    pub(crate) fn from_env(pg: Option<PgPool>) -> Result<Option<Arc<Self>>, String> {
        let Some(docker_host) = env_non_empty("HIKARI_DOCKER_HOST") else {
            return Ok(None);
        };
        let pg = pg.ok_or_else(|| {
            "HIKARI_DOCKER_HOST is set but the control plane has no PostgreSQL pool".to_string()
        })?;
        let config = FleetConfig::from_env()?;
        let docker = DockerClient::from_host_with_edge(&docker_host, &config.edge_network)?;
        let caddy = CaddyClient::new(
            FleetConfig::caddy_socket(),
            FleetConfig::caddy_base_config(),
        );
        let deployment_policy = super::deployment::DeploymentPolicy::from_env()?;
        Ok(Some(Arc::new(Self {
            pg,
            docker,
            caddy,
            config,
            deployment_policy,
            gate: Mutex::new(()),
            #[cfg(test)]
            skip_readiness_probe: false,
        })))
    }

    #[cfg(test)]
    pub(crate) fn for_tests(
        pg: PgPool,
        config: FleetConfig,
        docker: DockerClient,
        caddy: CaddyClient,
    ) -> Self {
        Self {
            pg,
            docker,
            caddy,
            config,
            deployment_policy: super::deployment::DeploymentPolicy::default(),
            gate: Mutex::new(()),
            skip_readiness_probe: true,
        }
    }

    /// Registry pool for the deployment engine's own statements.
    pub(crate) fn pg(&self) -> &PgPool {
        &self.pg
    }

    pub(crate) async fn list_instances(&self) -> Result<Vec<InstanceRow>, ControlError> {
        sqlx::query_as::<_, InstanceRow>(
            "SELECT instance_id, version, image, placement_id, host_id, runtime_ref, \
             data_endpoint, desired_state, weight, state, config_revision, inflight, \
             spool_unacked, last_heartbeat, drain_deadline, created_at, updated_at, \
             deployment_id, draining_started_at, spool_zero_at, cleanup_blocked_at, \
             spool_dropped_total, spool_bytes, spool_oldest_unacked_at, \
             spool_attached, drain_forced \
             FROM control.core_instances ORDER BY version, instance_id",
        )
        .fetch_all(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_list_instances", error))
    }

    pub(crate) async fn register_release(
        &self,
        request: ReleaseRequest,
    ) -> Result<ReleaseRow, ControlError> {
        let _gate = self.gate.lock().await;
        self.ensure_release(
            &request.version,
            &request.image,
            request.image_digest.as_deref(),
            request.protocol_min,
            request.protocol_max,
            request.config_schema_min,
            request.config_schema_max,
            &request.features,
            request.build.unwrap_or_else(|| json!({})),
        )
        .await
    }

    /// Registered release by version; shared with the deployment engine.
    pub(crate) async fn release(&self, version: &str) -> Result<ReleaseRow, ControlError> {
        self.load_release(version).await
    }

    async fn load_release(&self, version: &str) -> Result<ReleaseRow, ControlError> {
        sqlx::query_as::<_, ReleaseRow>(
            "SELECT version, image, image_digest, protocol_min, protocol_max, config_schema_min, \
             config_schema_max, features, build, registered_at \
             FROM control.core_releases WHERE version = $1",
        )
        .bind(version)
        .fetch_optional(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_load_release", error))?
        .ok_or_else(|| {
            ControlError::invalid_payload(format!(
                "core version {version} is not registered; call /internal/v1/fleet/releases first"
            ))
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_release(
        &self,
        version: &str,
        image: &str,
        image_digest: Option<&str>,
        protocol_min: i32,
        protocol_max: i32,
        config_schema_min: i32,
        config_schema_max: i32,
        features: &[String],
        build: Value,
    ) -> Result<ReleaseRow, ControlError> {
        validate_release(version, image)?;
        validate_image_digest(image_digest)?;
        ensure_range_intersects_control(
            protocol_min,
            protocol_max,
            config_schema_min,
            config_schema_max,
        )?;
        let now = now_ts();
        sqlx::query(
            "INSERT INTO control.core_releases \
             (version, image, image_digest, protocol_min, protocol_max, config_schema_min, \
              config_schema_max, features, build, registered_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (version) DO NOTHING",
        )
        .bind(version)
        .bind(image)
        // Bind the trimmed value the validator approved: storing the raw input would let
        // surrounding whitespace reach the column's `^sha256:...$` constraint and turn an
        // operator typo into a 503 instead of a rejected payload.
        .bind(
            image_digest
                .map(str::trim)
                .filter(|digest| !digest.is_empty()),
        )
        .bind(protocol_min)
        .bind(protocol_max)
        .bind(config_schema_min)
        .bind(config_schema_max)
        .bind(Value::Array(
            features.iter().map(|feature| json!(feature)).collect(),
        ))
        .bind(build)
        .bind(now)
        .execute(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_register_release", error))?;

        let row = sqlx::query_as::<_, ReleaseRow>(
            "SELECT version, image, image_digest, protocol_min, protocol_max, config_schema_min, \
             config_schema_max, features, build, registered_at \
             FROM control.core_releases WHERE version = $1",
        )
        .bind(version)
        .fetch_one(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_load_release", error))?;
        if row.image != image {
            return Err(ControlError::conflict(format!(
                "core version {version} is already registered with image {}",
                row.image
            )));
        }
        Ok(row)
    }

    pub(crate) async fn deploy(
        &self,
        request: DeployRequest,
    ) -> Result<Vec<InstanceRow>, ControlError> {
        let _gate = self.gate.lock().await;
        self.deploy_inner(request, None).await
    }

    /// Places instances on behalf of a deployment. The deployment id is recorded on each
    /// instance so the console can attribute weights and drain state to one cutover.
    pub(crate) async fn deploy_for(
        &self,
        request: DeployRequest,
        deployment_id: &str,
    ) -> Result<Vec<InstanceRow>, ControlError> {
        let _gate = self.gate.lock().await;
        self.deploy_inner(request, Some(deployment_id)).await
    }

    async fn deploy_inner(
        &self,
        request: DeployRequest,
        deployment_id: Option<&str>,
    ) -> Result<Vec<InstanceRow>, ControlError> {
        validate_release(&request.version, &request.image)?;
        if request.weight != 0 {
            return Err(ControlError::invalid_payload(
                "new core instances must join at weight 0; use /fleet/weights after readiness",
            ));
        }
        if request.replicas == 0 || request.replicas > self.config.max_replicas {
            return Err(ControlError::invalid_payload(format!(
                "replicas must be between 1 and {}",
                self.config.max_replicas
            )));
        }
        validate_weight(request.weight)?;
        let release = self.load_release(&request.version).await?;
        // The stored range was validated when it was registered; a control upgrade can
        // still make it incompatible, and a release that no core can speak must not be
        // placed.
        ensure_release_compatible(&release)?;
        if release.image != request.image {
            return Err(ControlError::conflict(format!(
                "core version {} is registered with image {}, not {}",
                request.version, release.image, request.image
            )));
        }

        let mut used = self.used_edge_addresses().await?;
        let mut created: Vec<(InstanceRow, String)> = Vec::new();
        for _ in 0..request.replicas {
            let instance_id = format!("{}-{}", request.version, nanoid::nanoid!(8));
            let ipv4 = self
                .config
                .edge_subnet
                .allocate(self.config.ip_start, &used)?;
            let spec = CoreContainerSpec {
                instance_id: instance_id.clone(),
                version: request.version.clone(),
                image: placed_image(&release, &request.image),
                state_dir: self.config.state_root.join(&instance_id),
                edge_network: self.config.edge_network.clone(),
                control_network: self.config.control_network.clone(),
                edge_ipv4: ipv4.to_string(),
                control_url: self.config.control_url.clone(),
                control_token: self.config.control_token.clone(),
                compose_project: self.config.compose_project.clone(),
            };
            let runtime_ref = match self.docker.create_core(&spec).await {
                Ok(runtime_ref) => runtime_ref,
                Err(error) => {
                    for (_, runtime_ref) in &created {
                        let _ = self.docker.remove(runtime_ref).await;
                    }
                    return Err(ControlError::unavailable(format!(
                        "docker placement failed: {error}"
                    )));
                }
            };
            let now = now_ts();
            created.push((
                InstanceRow {
                    instance_id,
                    version: request.version.clone(),
                    image: request.image.clone(),
                    placement_id: self.config.placement_id.clone(),
                    host_id: self.config.host_id.clone(),
                    runtime_ref: Some(runtime_ref.clone()),
                    data_endpoint: Some(spec.data_endpoint()),
                    desired_state: "active".to_string(),
                    weight: request.weight,
                    state: "running".to_string(),
                    config_revision: 0,
                    inflight: 0,
                    spool_unacked: 0,
                    last_heartbeat: None,
                    drain_deadline: None,
                    created_at: now,
                    updated_at: now,
                    deployment_id: deployment_id.map(str::to_owned),
                    draining_started_at: None,
                    spool_zero_at: None,
                    cleanup_blocked_at: None,
                    spool_dropped_total: 0,
                    spool_bytes: 0,
                    spool_oldest_unacked_at: None,
                    spool_attached: None,
                    drain_forced: false,
                },
                runtime_ref,
            ));
            used.insert(ipv4);
        }

        let rows: Vec<InstanceRow> = created.iter().map(|(row, _)| row.clone()).collect();
        if let Err(error) = self.insert_instances(&rows).await {
            for (_, runtime_ref) in &created {
                let _ = self.docker.remove(runtime_ref).await;
            }
            return Err(error);
        }
        let ids: Vec<String> = rows.into_iter().map(|row| row.instance_id).collect();
        if let Err(error) = self.apply_caddy().await {
            for (_, runtime_ref) in &created {
                let _ = self.docker.remove(runtime_ref).await;
            }
            self.delete_instances(&ids).await?;
            let _ = self.apply_caddy().await;
            return Err(error);
        }
        let mut deployed = Vec::new();
        for id in &ids {
            deployed.push(self.load_instance(id).await?);
        }
        info!(
            component = "control",
            event = "fleet_deployed",
            version = %request.version,
            replicas = deployed.len(),
            weight = request.weight,
            "placed core instances"
        );
        Ok(deployed)
    }

    pub(crate) async fn set_weights(
        &self,
        request: WeightsRequest,
    ) -> Result<Vec<InstanceRow>, ControlError> {
        let _gate = self.gate.lock().await;
        // The deployment engine owns the weight vector while a rollout is open. Accepting a
        // manual write here would change the pool the engine recorded, and the next stage
        // would either overwrite it or fail against a stale `target_weights`.
        if self.open_deployment().await?.is_some() {
            return Err(ControlError::conflict(
                "a deployment owns the weight vector; finish or roll it back first",
            ));
        }
        self.set_weights_locked(request).await
    }

    /// Takes the fleet gate for a whole deployment transition.
    ///
    /// Manual weight writes and deployment transitions must not interleave: a manual change
    /// landing between the deployment's database write and its Caddy load leaves the applied
    /// pool disagreeing with `target_weights`, and the next reconcile silently reverts the
    /// loser. Callers already holding this gate must use `set_weights_locked`.
    pub(crate) async fn lock_weight_gate(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.gate.lock().await
    }

    /// Applies weights from a caller that already holds the fleet gate. The deployment
    /// engine takes the gate around a whole stage transition so a concurrent manual
    /// weight change cannot land between the database write and the Caddy load.
    pub(crate) async fn set_weights_locked(
        &self,
        request: WeightsRequest,
    ) -> Result<Vec<InstanceRow>, ControlError> {
        if request.weights.is_empty() {
            return Err(ControlError::invalid_payload("weights must not be empty"));
        }
        for (instance_id, weight) in &request.weights {
            if instance_id.trim().is_empty() {
                return Err(ControlError::invalid_payload(
                    "instance_id must not be empty",
                ));
            }
            validate_weight(*weight)?;
        }
        let previous = self.load_weights(request.weights.keys()).await?;
        let ids: Vec<String> = request.weights.keys().cloned().collect();
        let inactive: Vec<String> = sqlx::query_scalar(
            "SELECT instance_id FROM control.core_instances \
             WHERE instance_id = ANY($1) AND desired_state <> 'active' ORDER BY instance_id",
        )
        .bind(&ids)
        .fetch_all(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_weight_states", error))?;
        if !inactive.is_empty() {
            return Err(ControlError::conflict(format!(
                "cannot weight draining or retired instances: {}",
                inactive.join(", ")
            )));
        }
        for (instance_id, weight) in &request.weights {
            if *weight > 0 {
                let instance = self.load_instance(instance_id).await?;
                if instance.state != "running" || !self.instance_ready(&instance).await {
                    return Err(ControlError::conflict(format!(
                        "instance {instance_id} is not running and ready; refusing a non-zero weight"
                    )));
                }
                // Promoting an instance whose release no longer intersects control's
                // protocol or config schema would route traffic to a core that cannot
                // serve it, so re-check the stored range at promotion time.
                let release = self.load_release(&instance.version).await?;
                ensure_release_compatible(&release)?;
            }
        }
        self.update_weights(&request.weights).await?;
        if let Err(error) = self.apply_caddy().await {
            self.update_weights(&previous).await?;
            let _ = self.apply_caddy().await;
            return Err(error);
        }
        let mut updated = Vec::new();
        for instance_id in request.weights.keys() {
            updated.push(self.load_instance(instance_id).await?);
        }
        Ok(updated)
    }

    pub(crate) async fn drain(&self, request: DrainRequest) -> Result<DrainOutcome, ControlError> {
        let _gate = self.gate.lock().await;
        if request.force && request.reason.as_deref().unwrap_or("").trim().is_empty() {
            return Err(ControlError::invalid_payload(
                "a forced drain must record a reason",
            ));
        }
        // A forced drain takes the instance out of rotation now: weight 0, a 503 on the
        // data route, and a zero-length grace period. An ordinary drain keeps the
        // deadline it was given and waits for in-flight work.
        let deadline = match request.deadline.as_deref() {
            Some(raw) => Some(parse_deadline(raw)?),
            None if request.force => Some(now_ts()),
            None => None,
        };
        let previous = self.load_instance(&request.instance_id).await?;
        let now = now_ts();
        // `draining_started_at` opens the window in which a zero spool observation
        // becomes a proof. Restarting a drain on an already-draining instance keeps the
        // original instant: the proof must cover the whole drain, not just the retry.
        sqlx::query(
            "UPDATE control.core_instances SET weight = 0, desired_state = 'draining', \
             drain_deadline = $2, updated_at = $3, \
             draining_started_at = COALESCE(draining_started_at, $3), \
             drain_forced = $4 \
             WHERE instance_id = $1",
        )
        .bind(&request.instance_id)
        .bind(deadline)
        .bind(now)
        .bind(request.force)
        .execute(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_drain", error))?;
        if let Err(error) = self.apply_caddy().await {
            self.restore_instance_state(&previous).await?;
            let _ = self.apply_caddy().await;
            return Err(error);
        }

        let drain_delivered = self
            .deliver_drain_with(
                &previous,
                request.reason.as_deref(),
                request.deadline.as_deref(),
                request.force,
            )
            .await;
        let instance = self.load_instance(&request.instance_id).await?;
        info!(
            component = "control",
            event = "fleet_drain",
            instance_id = %request.instance_id,
            drain_delivered,
            "drained core instance"
        );
        Ok(DrainOutcome {
            instance,
            drain_delivered,
        })
    }

    pub(crate) async fn retire(&self, request: RetireRequest) -> Result<InstanceRow, ControlError> {
        let _gate = self.gate.lock().await;
        let row = self.load_instance(&request.instance_id).await?;
        if row.state == "stopped" {
            sqlx::query(
                "UPDATE control.core_instances SET desired_state = 'retired', weight = 0, \
                 updated_at = $2 WHERE instance_id = $1",
            )
            .bind(&row.instance_id)
            .bind(now_ts())
            .execute(&self.pg)
            .await
            .map_err(|error| ControlError::database("fleet_retire_stopped", error))?;
            return self.load_instance(&request.instance_id).await;
        }

        sqlx::query(
            "UPDATE control.core_instances SET weight = 0, desired_state = 'draining', \
             updated_at = $2, \
             draining_started_at = COALESCE(draining_started_at, $2) \
             WHERE instance_id = $1",
        )
        .bind(&row.instance_id)
        .bind(now_ts())
        .execute(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_retire_drain", error))?;
        if let Err(error) = self.apply_caddy().await {
            self.restore_instance_state(&row).await?;
            let _ = self.apply_caddy().await;
            return Err(error);
        }
        if !self.deliver_drain(&row, Some("retire"), None).await {
            return Err(ControlError::conflict(
                "core did not accept the drain fast path; weight is zero and the instance is retained",
            ));
        }

        let grace_secs = request.grace_secs.clamp(0, 300);
        for _ in 0..120 {
            let current = self.load_instance(&request.instance_id).await?;
            // A zero is only evidence of a drained spool when the core reported it inside
            // the drain window. The counters a serving core sent before `retire` zeroed its
            // weight say nothing about what it still held when the drain began, and stopping
            // on those would hand prune a proof the registry never received.
            let observed_after_drain = current
                .last_heartbeat
                .is_some_and(|ts| zero_observed_after_drain(&current, ts));
            if current.inflight == 0 && current.spool_unacked == 0 && observed_after_drain {
                if let Some(runtime_ref) = current.runtime_ref.as_deref()
                    && let Err(error) = self.docker.stop(runtime_ref, grace_secs).await
                {
                    return Err(ControlError::unavailable(format!(
                        "docker stop failed: {error}"
                    )));
                }
                sqlx::query(
                    // The loop above just observed an empty spool inside the drain window,
                    // which is exactly the proof prune needs. Retiring the row without
                    // recording it would leave the state directory unprunable forever:
                    // heartbeats can only stamp `spool_zero_at` while `desired_state` is
                    // still `draining`.
                    // The proof also clears a recorded prune refusal: that marker only
                    // explained a block which no longer exists.
                    "UPDATE control.core_instances SET state = 'stopped', \
                     desired_state = 'retired', weight = 0, updated_at = $2, \
                     spool_zero_at = COALESCE(spool_zero_at, $2), \
                     cleanup_blocked_at = NULL \
                     WHERE instance_id = $1",
                )
                .bind(&current.instance_id)
                .bind(now_ts())
                .execute(&self.pg)
                .await
                .map_err(|error| ControlError::database("fleet_retire_stop", error))?;
                return self.load_instance(&request.instance_id).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(ControlError::conflict(
            "instance still has in-flight requests, unacked spool events, or no heartbeat since the drain began",
        ))
    }

    pub(crate) async fn rollback(
        &self,
        request: RollbackRequest,
    ) -> Result<Vec<InstanceRow>, ControlError> {
        let _gate = self.gate.lock().await;
        // A deployment owns the weight vector while it is open, so a manual rollback now
        // would be silently reverted by the next stage. Make the operator finish the
        // rollout through the deployment's own rollback instead.
        if let Some(open) = self.open_deployment().await? {
            return Err(ControlError::conflict(format!(
                "deployment {} is still {}; roll it back through the console",
                open.deployment_id, open.state
            )));
        }
        let target: Vec<String> = sqlx::query_scalar(
            "SELECT instance_id FROM control.core_instances \
             WHERE version = $1 AND desired_state = 'active' ORDER BY instance_id",
        )
        .bind(&request.version)
        .fetch_all(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_rollback_targets", error))?;
        if target.is_empty() {
            return Err(ControlError::conflict(format!(
                "no active instances run version {}",
                request.version
            )));
        }
        for instance_id in &target {
            let instance = self.load_instance(instance_id).await?;
            if instance.state != "running" || !self.instance_ready(&instance).await {
                return Err(ControlError::conflict(format!(
                    "rollback target {instance_id} is not running and ready"
                )));
            }
            ensure_release_compatible(&self.load_release(&instance.version).await?)?;
        }
        let ids = self.all_instance_ids().await?;
        let previous = self.load_weights(ids.iter()).await?;
        let mut weights = previous
            .keys()
            .map(|instance_id| (instance_id.clone(), 0))
            .collect::<BTreeMap<_, _>>();
        for instance_id in target {
            weights.insert(instance_id, 100);
        }
        self.update_weights(&weights).await?;
        if let Err(error) = self.apply_caddy().await {
            self.update_weights(&previous).await?;
            let _ = self.apply_caddy().await;
            return Err(error);
        }
        let instances = self.list_instances().await?;
        info!(
            component = "control",
            event = "fleet_rollback",
            version = %request.version,
            "rolled back the data pool to a previous core version"
        );
        Ok(instances)
    }

    pub(crate) async fn prune(&self) -> Result<PruneReport, ControlError> {
        let _gate = self.gate.lock().await;
        self.prune_inner().await
    }

    async fn prune_inner(&self) -> Result<PruneReport, ControlError> {
        let cutoff = now_ts() - self.config.prune_grace_secs;
        let candidates = sqlx::query_as::<_, InstanceRow>(
            "SELECT instance_id, version, image, placement_id, host_id, runtime_ref, \
             data_endpoint, desired_state, weight, state, config_revision, inflight, \
             spool_unacked, last_heartbeat, drain_deadline, created_at, updated_at, \
             deployment_id, draining_started_at, spool_zero_at, cleanup_blocked_at, \
             spool_dropped_total, spool_bytes, spool_oldest_unacked_at, \
             spool_attached, drain_forced \
             FROM control.core_instances \
             WHERE state = 'stopped' AND weight = 0 AND inflight = 0 AND spool_unacked = 0 \
               AND updated_at < $1 ORDER BY updated_at",
        )
        .bind(cutoff)
        .fetch_all(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_prune_candidates", error))?;
        let mut pruned = Vec::new();
        let mut retained = Vec::new();
        for row in candidates {
            // The drain/status fast path is only answerable while the core still runs, so
            // ask it before the container is removed.
            let drain_proof = self.spool_drain_proof(&row).await;
            if drain_proof == SpoolDrainProof::Unknown {
                // Keep the row: the state directory is only addressable through it, so
                // deleting the row and keeping the directory would orphan evidence nothing
                // can ever find, retry, or explain again. The recorded block is what tells
                // the operator why this instance is still here.
                warn!(
                    component = "control",
                    event = "fleet_prune_unproven",
                    instance_id = %row.instance_id,
                    "kept a stopped instance because the spool drain is unproven"
                );
                sqlx::query(
                    "UPDATE control.core_instances SET cleanup_blocked_at = $2 \
                     WHERE instance_id = $1",
                )
                .bind(&row.instance_id)
                .bind(now_ts())
                .execute(&self.pg)
                .await
                .map_err(|error| ControlError::database("fleet_prune_blocked", error))?;
                retained.push(row.instance_id);
                continue;
            }
            if let Some(runtime_ref) = row.runtime_ref.as_deref() {
                match self.docker.inspect(runtime_ref).await {
                    Ok(Some(container)) if container.state == "running" => {
                        retained.push(row.instance_id);
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        warn!(
                            component = "control",
                            event = "fleet_prune_inspect_failed",
                            instance_id = %row.instance_id,
                            err = %error,
                            "keeping a stopped instance because Docker could not be inspected"
                        );
                        retained.push(row.instance_id);
                        continue;
                    }
                }
                if let Err(error) = self.docker.remove(runtime_ref).await {
                    warn!(
                        component = "control",
                        event = "fleet_prune_remove_failed",
                        instance_id = %row.instance_id,
                        err = %error,
                        "keeping a stopped instance because its container could not be removed"
                    );
                    retained.push(row.instance_id);
                    continue;
                }
            }
            sqlx::query("DELETE FROM control.core_instances WHERE instance_id = $1")
                .bind(&row.instance_id)
                .execute(&self.pg)
                .await
                .map_err(|error| ControlError::database("fleet_prune_delete", error))?;
            self.remove_state_dir(&row.instance_id).await;
            pruned.push(row.instance_id);
        }
        if !pruned.is_empty() {
            info!(
                component = "control",
                event = "fleet_pruned",
                count = pruned.len(),
                "pruned stopped core instances"
            );
        }
        Ok(PruneReport { pruned, retained })
    }

    pub(crate) async fn reconcile(&self) -> Result<ReconcileReport, ControlError> {
        let _gate = self.gate.lock().await;
        self.reconcile_inner().await
    }

    async fn reconcile_inner(&self) -> Result<ReconcileReport, ControlError> {
        let containers =
            self.docker.list_core_containers().await.map_err(|error| {
                ControlError::unavailable(format!("docker list failed: {error}"))
            })?;
        let mut by_instance = BTreeMap::new();
        let mut unknown = Vec::new();
        for container in containers {
            match container.instance_id.clone() {
                Some(instance_id) => {
                    by_instance.insert(instance_id, container);
                }
                None => unknown.push(container.id),
            }
        }
        let rows = self.list_instances().await?;
        let mut updated = Vec::new();
        let mut missing = Vec::new();
        let mut known = HashSet::new();
        let now = now_ts();
        for row in rows {
            if let Some(container) = by_instance.get(&row.instance_id) {
                known.insert(row.instance_id.clone());
                let endpoint = container.data_endpoint().or(row.data_endpoint.clone());
                // Stop a draining/retired instance only after its deadline and with no
                // in-flight request reported by the last heartbeat.
                let drained = row.desired_state != "active"
                    // A forced drain was an explicit operator decision to interrupt
                    // in-flight work, so it must not wait for the counter to reach zero.
                    && (row.drain_forced
                        || row.inflight == 0
                        || row
                            .last_heartbeat
                            .is_none_or(|ts| now.saturating_sub(ts) > HEARTBEAT_STALE_SECS))
                    && row.drain_deadline.is_none_or(|deadline| deadline <= now);
                let mut state = container.state.clone();
                // A container that is stopped here will never report again, so this is the
                // last chance to record a spool zero inside the drain window. The counter is
                // only an observation if the core reported it recently: a stale heartbeat
                // says nothing about what the spool held at stop time, and prune must never
                // be handed a proof the registry did not receive.
                // A zero the core reported before the drain opened belongs to the serving
                // phase and cannot stand in for the drain, so the observation also has to
                // postdate `draining_started_at`.
                let mut stop_records_zero = false;
                if drained && state == "running" {
                    match self.docker.stop(&container.id, 30).await {
                        Ok(()) => {
                            state = "stopped".to_string();
                            stop_records_zero = row.spool_unacked == 0
                                && row.last_heartbeat.is_some_and(|ts| {
                                    now.saturating_sub(ts) <= HEARTBEAT_STALE_SECS
                                        && zero_observed_after_drain(&row, ts)
                                });
                        }
                        Err(error) => warn!(
                            component = "control",
                            event = "fleet_drain_stop_failed",
                            instance_id = %row.instance_id,
                            err = %error,
                            "could not stop a drained core container"
                        ),
                    }
                }
                // A stopped container can never have a request in flight, but the counter
                // is only written by heartbeats and a stopped core sends none. Clearing it
                // at the stop is what lets the instance ever become prunable again, so the
                // reset itself has to count as a change.
                let reset_inflight = state == "stopped" && row.inflight != 0;
                let changed = row.runtime_ref.as_deref() != Some(container.id.as_str())
                    || row.data_endpoint != endpoint
                    || row.state != state
                    || reset_inflight;
                if changed {
                    sqlx::query(
                        "UPDATE control.core_instances SET runtime_ref = $2, data_endpoint = $3, \
                         state = $4, updated_at = $5, \
                         inflight = CASE WHEN $4 = 'stopped' THEN 0 ELSE inflight END, \
                         spool_zero_at = CASE WHEN $6 THEN COALESCE(spool_zero_at, $5) \
                                              ELSE spool_zero_at END, \
                         cleanup_blocked_at = CASE WHEN $6 THEN NULL \
                                              ELSE cleanup_blocked_at END \
                         WHERE instance_id = $1",
                    )
                    .bind(&row.instance_id)
                    .bind(&container.id)
                    .bind(&endpoint)
                    .bind(&state)
                    .bind(now)
                    .bind(stop_records_zero)
                    .execute(&self.pg)
                    .await
                    .map_err(|error| ControlError::database("fleet_reconcile_update", error))?;
                    updated.push(row.instance_id.clone());
                }
            } else if row.state != "stopped" {
                sqlx::query(
                    "UPDATE control.core_instances SET state = 'stopped', inflight = 0, \
                     updated_at = $2 \
                     WHERE instance_id = $1",
                )
                .bind(&row.instance_id)
                .bind(now)
                .execute(&self.pg)
                .await
                .map_err(|error| ControlError::database("fleet_reconcile_missing", error))?;
                missing.push(row.instance_id.clone());
            }
        }
        for container in by_instance.values() {
            if container
                .instance_id
                .as_ref()
                .is_some_and(|instance_id| !known.contains(instance_id))
            {
                unknown.push(container.id.clone());
            }
        }
        self.apply_caddy().await?;
        if !unknown.is_empty() {
            warn!(
                component = "control",
                event = "fleet_unknown_containers",
                count = unknown.len(),
                "left unknown core containers untouched"
            );
        }
        Ok(ReconcileReport {
            updated,
            missing,
            unknown,
        })
    }

    /// Release image that newly placed core instances run.
    ///
    /// Cores run the same artifact as control, so the reference is the image id of the
    /// container this process runs in. There is deliberately no environment override: a
    /// separately pinned core image lets one deployment serve a version that is not the
    /// version it runs, and the fleet would then register a release whose bytes nobody can
    /// reproduce. The id also keeps placement independent of the registry: it resolves from
    /// the local store, which the socket proxy allows, while image pulls do not.
    async fn release_image(&self) -> Result<String, ControlError> {
        self.docker
            .self_image_id()
            .await
            .map_err(ControlError::unavailable)
    }

    /// Registers the control release, reconciles, deploys the matching core when needed,
    /// and applies the rendered Caddy config. Failures never stop the control plane.
    pub(crate) async fn startup(&self) -> Result<StartupReport, ControlError> {
        let version = env!("APP_EFFECTIVE_VERSION").to_string();
        // An unresolvable image disables placement only: the API, the console, and the Caddy
        // route do not depend on this host owning a core pool.
        let core_image = match self.release_image().await {
            Ok(image) => Some(image),
            Err(error) => {
                warn!(
                    component = "fleet",
                    event = "fleet_core_image_unresolved",
                    err = ?error,
                    "core placement skipped until a core image resolves"
                );
                None
            }
        };
        // Registration and reconciliation share one gate hold: a reconcile that ran beside
        // a registration would render the route from a release set that never existed.
        let (release_registered, reconcile) = {
            let _gate = self.gate.lock().await;
            let mut release_registered = false;
            if let Some(image) = core_image.as_deref() {
                // The id is a content hash, so it belongs in the digest column too: the
                // console then shows which bytes this version runs instead of claiming the
                // digest was never recorded.
                let registered = self
                    .ensure_release(
                        &version,
                        image,
                        Some(image),
                        default_protocol(),
                        default_protocol(),
                        default_schema(),
                        default_schema(),
                        &[],
                        json!({}),
                    )
                    .await;
                match registered {
                    Ok(_) => release_registered = true,
                    // A row left behind by an earlier placement attempt can name different
                    // bytes for the version this process runs. That is history worth keeping,
                    // and it must not stop the control plane from booting or placing a later
                    // version.
                    Err(error) => warn!(
                        component = "fleet",
                        event = "fleet_release_row_conflict",
                        version = %version,
                        image = %image,
                        err = ?error,
                        "kept the registered release row for this version"
                    ),
                }
            }
            (release_registered, self.reconcile_inner().await?)
        };
        // Placement runs outside that hold: it takes the gate itself, and a startup path
        // holding it would deadlock on the very first placement.
        let mut deployed = Vec::new();
        if let Some(image) = core_image.as_deref() {
            let running: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM control.core_instances \
                 WHERE version = $1 AND state = 'running' AND desired_state = 'active'",
            )
            .bind(&version)
            .fetch_one(&self.pg)
            .await
            .map_err(|error| ControlError::database("fleet_startup_running", error))?;
            if running == 0 {
                let active_instances: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM control.core_instances \
                     WHERE state = 'running' AND desired_state = 'active'",
                )
                .fetch_one(&self.pg)
                .await
                .map_err(|error| ControlError::database("fleet_startup_active", error))?;
                if active_instances == 0 {
                    // First boot has no old pool to protect: place the core and, once its
                    // snapshot is ready, give it the whole pool immediately.
                    let rows = self
                        .deploy(DeployRequest {
                            version: version.clone(),
                            image: image.to_string(),
                            replicas: 1,
                            weight: 0,
                        })
                        .await?;
                    deployed = rows.into_iter().map(|row| row.instance_id).collect();
                    if let Some(instance_id) = deployed.first() {
                        for _ in 0..60 {
                            let row = self.load_instance(instance_id).await?;
                            if self.instance_ready(&row).await {
                                let mut weights = BTreeMap::new();
                                weights.insert(instance_id.clone(), 100);
                                // Take the gate for the promotion alone: the write, the Caddy
                                // load, and the rollback on failure belong to one transition.
                                let _gate = self.lock_weight_gate().await;
                                self.set_weights_locked(WeightsRequest { weights }).await?;
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    }
                } else {
                    // A newer control still has the previous version serving. Opening a
                    // deployment is what makes this an observable staged cutover: the tick
                    // advances the same stages the console renders, instead of a bare
                    // placement that only the internal weights API could promote.
                    match self
                        .create_deployment(super::deployment::CreateDeployment {
                            to_version: version.clone(),
                            replicas: 1,
                        })
                        .await
                    {
                        Ok(row) => info!(
                            component = "deployment",
                            event = "deployment_opened_at_startup",
                            deployment_id = %row.deployment_id,
                            to_version = %row.to_version,
                            "opened a cutover for the core version this control now runs"
                        ),
                        // An open deployment, a placement failure, or a registry problem must
                        // never stop the control plane: the console shows the record.
                        Err(error) => warn!(
                            component = "deployment",
                            event = "deployment_startup_failed",
                            err = ?error,
                            "could not open a cutover for the new core version"
                        ),
                    }
                }
            }
        }
        self.apply_caddy().await?;
        info!(
            component = "control",
            event = "fleet_startup_reconciled",
            version = %version,
            release_registered,
            deployed = deployed.len(),
            "reconciled the core fleet at startup"
        );
        Ok(StartupReport {
            version,
            release_registered,
            deployed,
            reconcile,
        })
    }

    /// Per-instance lifecycle state for the baseline register/heartbeat channel.
    pub(crate) async fn instance_state(
        &self,
        instance_id: &str,
    ) -> Result<Option<(hikari_protocol::DesiredState, Option<i64>)>, ControlError> {
        let row: Option<(String, Option<i64>)> = sqlx::query_as(
            "SELECT desired_state, drain_deadline FROM control.core_instances \
             WHERE instance_id = $1",
        )
        .bind(instance_id)
        .fetch_optional(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_instance_state", error))?;
        let Some((desired, deadline)) = row else {
            return Ok(None);
        };
        let desired = match desired.as_str() {
            "active" => hikari_protocol::DesiredState::Active,
            "draining" => hikari_protocol::DesiredState::Draining,
            "retired" => hikari_protocol::DesiredState::Retired,
            _ => return Ok(None),
        };
        Ok(Some((desired, deadline)))
    }

    /// Records the latest heartbeat counters for the fleet registry view.
    ///
    /// Also records the spool drain proof. `spool_zero_at` is stamped the first time a
    /// heartbeat reports zero unacknowledged events while (and after) `draining_started_at`
    /// is set. Stamp it once: a later heartbeat that reports a non-zero spool must not
    /// erase the proof, and an instance that was never drained never earns one, so a
    /// long-lived zero level during active serving cannot stand in for it.
    pub(crate) async fn observe_heartbeat(
        &self,
        heartbeat: &Heartbeat,
    ) -> Result<(), ControlError> {
        let now = now_ts();
        let spool = &heartbeat.payload.spool;
        // The proof must be timestamped by the core's observation, not by receipt: a
        // heartbeat sent before the drain but delivered after it would otherwise record a
        // serving-phase zero as a post-drain proof.
        let observed_at = chrono::DateTime::parse_from_rfc3339(heartbeat.sent_at.trim())
            .map(|at| at.timestamp())
            .unwrap_or(now);
        let oldest_unacked_at = spool
            .oldest_unacked_at
            .as_deref()
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .map(|at| at.timestamp())
            .or((spool.unacked_events > 0).then_some(now));
        sqlx::query(
            "UPDATE control.core_instances SET config_revision = $2, inflight = $3, \
             spool_unacked = $4, last_heartbeat = $5, updated_at = $5, \
             state = CASE WHEN state = 'starting' THEN 'running' ELSE state END, \
             spool_dropped_total = $6, spool_bytes = $7, spool_attached = $8, \
             spool_oldest_unacked_at = CASE WHEN $4 > 0 THEN $9 ELSE NULL END, \
             spool_zero_at = CASE \
                 WHEN $4 = 0 AND $8 AND desired_state = 'draining' \
                  AND draining_started_at IS NOT NULL AND spool_zero_at IS NULL \
                  AND $10 >= draining_started_at \
                 THEN $10 ELSE spool_zero_at END \
             WHERE instance_id = $1",
        )
        .bind(&heartbeat.instance_id)
        .bind(heartbeat.payload.config_revision as i64)
        .bind(heartbeat.payload.inflight as i64)
        .bind(spool.unacked_events as i64)
        .bind(now)
        .bind(spool.dropped_total as i64)
        .bind(spool.bytes as i64)
        .bind(spool.attached)
        .bind(oldest_unacked_at)
        .bind(observed_at)
        .execute(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_heartbeat", error))?;
        Ok(())
    }

    /// Readiness probe shared with the deployment engine: a new instance may only take
    /// weight once control can reach it and it reports ready.
    pub(crate) async fn instance_ready(&self, instance: &InstanceRow) -> bool {
        #[cfg(test)]
        if self.skip_readiness_probe {
            return instance.state == "running" && instance.data_endpoint.is_some();
        }
        let Some(dial) = instance.data_endpoint.as_deref() else {
            return false;
        };
        matches!(
            request(
                &Endpoint::Tcp(dial.to_string()),
                "GET",
                "/readyz",
                None,
                Duration::from_secs(2),
            )
            .await,
            Ok(response) if response.status == 200
        )
    }

    async fn active_upstreams(&self) -> Result<Vec<Upstream>, ControlError> {
        let rows: Vec<(String, i32)> = sqlx::query_as(
            "SELECT data_endpoint, weight FROM control.core_instances \
             WHERE weight > 0 AND desired_state = 'active' AND state = 'running' \
               AND data_endpoint IS NOT NULL \
               AND (last_heartbeat IS NULL OR last_heartbeat >= $1) ORDER BY instance_id",
        )
        .bind(now_ts() - HEARTBEAT_STALE_SECS)
        .fetch_all(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_active_upstreams", error))?;
        Ok(rows
            .into_iter()
            .map(|(dial, weight)| Upstream {
                dial,
                weight: weight.clamp(0, 100) as u32,
            })
            .collect())
    }

    async fn apply_caddy(&self) -> Result<(), ControlError> {
        let upstreams = self.active_upstreams().await?;
        self.caddy.apply(&upstreams).await.map_err(|error| {
            warn!(
                component = "control",
                event = "fleet_caddy_load_failed",
                err = %error,
                "caddy rejected the rendered core data route"
            );
            ControlError::unavailable(format!("caddy load failed: {error}"))
        })
    }

    async fn insert_instances(&self, rows: &[InstanceRow]) -> Result<(), ControlError> {
        let mut transaction = self
            .pg
            .begin()
            .await
            .map_err(|error| ControlError::database("fleet_deploy_tx", error))?;
        for row in rows {
            sqlx::query(
                "INSERT INTO control.core_instances \
                 (instance_id, version, image, placement_id, host_id, runtime_ref, \
                  data_endpoint, desired_state, weight, state, config_revision, inflight, \
                  spool_unacked, last_heartbeat, drain_deadline, created_at, updated_at, \
                  deployment_id, spool_dropped_total, spool_bytes, spool_attached) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                         $16, $17, $18, $19, $20, $21)",
            )
            .bind(&row.instance_id)
            .bind(&row.version)
            .bind(&row.image)
            .bind(&row.placement_id)
            .bind(&row.host_id)
            .bind(&row.runtime_ref)
            .bind(&row.data_endpoint)
            .bind(&row.desired_state)
            .bind(row.weight)
            .bind(&row.state)
            .bind(row.config_revision)
            .bind(row.inflight)
            .bind(row.spool_unacked)
            .bind(row.last_heartbeat)
            .bind(row.drain_deadline)
            .bind(row.created_at)
            .bind(row.updated_at)
            .bind(&row.deployment_id)
            .bind(row.spool_dropped_total)
            .bind(row.spool_bytes)
            .bind(row.spool_attached)
            .execute(&mut *transaction)
            .await
            .map_err(|error| ControlError::database("fleet_insert_instance", error))?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| ControlError::database("fleet_deploy_commit", error))
    }

    async fn load_instance(&self, instance_id: &str) -> Result<InstanceRow, ControlError> {
        sqlx::query_as::<_, InstanceRow>(
            "SELECT instance_id, version, image, placement_id, host_id, runtime_ref, \
             data_endpoint, desired_state, weight, state, config_revision, inflight, \
             spool_unacked, last_heartbeat, drain_deadline, created_at, updated_at, \
             deployment_id, draining_started_at, spool_zero_at, cleanup_blocked_at, \
             spool_dropped_total, spool_bytes, spool_oldest_unacked_at, \
             spool_attached, drain_forced \
             FROM control.core_instances WHERE instance_id = $1",
        )
        .bind(instance_id)
        .fetch_optional(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_load_instance", error))?
        .ok_or_else(|| ControlError::not_found(format!("unknown core instance {instance_id}")))
    }

    async fn all_instance_ids(&self) -> Result<Vec<String>, ControlError> {
        sqlx::query_scalar("SELECT instance_id FROM control.core_instances ORDER BY instance_id")
            .fetch_all(&self.pg)
            .await
            .map_err(|error| ControlError::database("fleet_instance_ids", error))
    }

    async fn load_weights<'a>(
        &self,
        ids: impl Iterator<Item = &'a String>,
    ) -> Result<BTreeMap<String, i32>, ControlError> {
        let ids: Vec<String> = ids.cloned().collect();
        let rows: Vec<(String, i32)> = sqlx::query_as(
            "SELECT instance_id, weight FROM control.core_instances \
             WHERE instance_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_load_weights", error))?;
        if rows.len() != ids.len() {
            let known: HashSet<&str> = rows.iter().map(|(id, _)| id.as_str()).collect();
            let missing: Vec<&str> = ids
                .iter()
                .map(String::as_str)
                .filter(|id| !known.contains(id))
                .collect();
            return Err(ControlError::not_found(format!(
                "unknown core instances: {}",
                missing.join(", ")
            )));
        }
        Ok(rows.into_iter().collect())
    }

    async fn update_weights(&self, weights: &BTreeMap<String, i32>) -> Result<(), ControlError> {
        let now = now_ts();
        let mut transaction = self
            .pg
            .begin()
            .await
            .map_err(|error| ControlError::database("fleet_weights_tx", error))?;
        for (instance_id, weight) in weights {
            sqlx::query(
                "UPDATE control.core_instances SET weight = $2, updated_at = $3 \
                 WHERE instance_id = $1",
            )
            .bind(instance_id)
            .bind(weight)
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(|error| ControlError::database("fleet_update_weight", error))?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| ControlError::database("fleet_weights_commit", error))
    }

    async fn restore_instance_state(&self, row: &InstanceRow) -> Result<(), ControlError> {
        sqlx::query(
            "UPDATE control.core_instances SET weight = $2, desired_state = $3, \
             drain_deadline = $4, updated_at = $5, \
             draining_started_at = $6, spool_zero_at = $7, drain_forced = $8 \
             WHERE instance_id = $1",
        )
        .bind(&row.instance_id)
        .bind(row.weight)
        .bind(&row.desired_state)
        .bind(row.drain_deadline)
        .bind(now_ts())
        // A failed drain must not leave the proof columns behind: the instance is active
        // again, and a zero observed during serving must not later satisfy the proof.
        .bind(row.draining_started_at)
        .bind(row.spool_zero_at)
        // A forced drain must not leave its flag behind: the next ordinary drain on this
        // instance would otherwise hard-stop it and cut live requests.
        .bind(row.drain_forced)
        .execute(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_restore_instance", error))?;
        Ok(())
    }

    async fn delete_instances(&self, ids: &[String]) -> Result<(), ControlError> {
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query("DELETE FROM control.core_instances WHERE instance_id = ANY($1)")
            .bind(ids)
            .execute(&self.pg)
            .await
            .map_err(|error| ControlError::database("fleet_delete_instances", error))?;
        Ok(())
    }

    async fn used_edge_addresses(&self) -> Result<HashSet<Ipv4Addr>, ControlError> {
        let endpoints: Vec<String> = sqlx::query_scalar(
            "SELECT data_endpoint FROM control.core_instances \
             WHERE data_endpoint IS NOT NULL",
        )
        .fetch_all(&self.pg)
        .await
        .map_err(|error| ControlError::database("fleet_used_addresses", error))?;
        let mut used: HashSet<Ipv4Addr> = endpoints
            .iter()
            .filter_map(|endpoint| endpoint.rsplit_once(':').map(|(ip, _)| ip))
            .filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
            .collect();
        // A container left from a previous registry (wiped DB, manual stop) still owns
        // its static address, and a blind reallocation makes Docker reject the create
        // with "address already in use". Keep the live edge addresses out of the pool.
        match self.docker.list_core_containers().await {
            Ok(containers) => {
                for container in containers {
                    if let Some(ip) = container
                        .data_endpoint()
                        .and_then(|endpoint| {
                            endpoint.rsplit_once(':').map(|(ip, _)| ip.to_string())
                        })
                        .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
                    {
                        used.insert(ip);
                    }
                }
            }
            Err(error) => warn!(
                component = "control",
                event = "fleet_edge_address_list_failed",
                err = %error,
                "could not list live core containers while allocating an edge address"
            ),
        }
        Ok(used)
    }

    async fn deliver_drain(
        &self,
        row: &InstanceRow,
        reason: Option<&str>,
        deadline: Option<&str>,
    ) -> bool {
        self.deliver_drain_with(row, reason, deadline, false).await
    }

    /// Sends the drain fast path. A forced drain also carries `state: retired` so core
    /// stops accepting at all, rather than only finishing in-flight work.
    async fn deliver_drain_with(
        &self,
        row: &InstanceRow,
        reason: Option<&str>,
        deadline: Option<&str>,
        force: bool,
    ) -> bool {
        let Some(endpoint) = row.data_endpoint.as_deref() else {
            return false;
        };
        let Some(token) = self.config.control_token.as_deref() else {
            return false;
        };
        let body = json!({
            "request_id": format!("drain-{}", nanoid::nanoid!(12)),
            "reason": reason,
            "deadline": deadline,
            "state": if force { "retired" } else { "draining" },
        })
        .to_string();
        let result = request_with_headers(
            &Endpoint::Tcp(endpoint.to_string()),
            "POST",
            "/internal/v1/drain",
            Some(body.as_bytes()),
            DRAIN_TIMEOUT,
            Some(token),
        )
        .await;
        match result {
            Ok(response) if response.status == 200 => true,
            Ok(response) => {
                warn!(
                    component = "control",
                    event = "fleet_drain_push_rejected",
                    instance_id = %row.instance_id,
                    status = response.status,
                    "core rejected the drain fast path; the weight is already zero"
                );
                false
            }
            Err(error) => {
                warn!(
                    component = "control",
                    event = "fleet_drain_push_failed",
                    instance_id = %row.instance_id,
                    err = %error,
                    "core drain fast path failed; the weight is already zero"
                );
                false
            }
        }
    }

    /// Placement budget used as the label-cardinality bound for the per-instance series.
    pub(crate) fn max_replicas(&self) -> usize {
        self.config.max_replicas
    }

    /// Evidence that pruning may delete this instance's state directory.
    ///
    /// The row's heartbeat counters are the last values control observed, not proof that
    /// the spool is empty, so the drain/status fast path is asked first and a deliberately
    /// retired instance is accepted only with its final drained heartbeat.
    async fn spool_drain_proof(&self, row: &InstanceRow) -> SpoolDrainProof {
        // A live empty spool says nothing about provenance: the same instance could have
        // been empty all along. Require the recorded post-drain zero as well.
        let proven = drain_proof_satisfied(row);
        match self.probe_spool(row).await {
            SpoolProbe::Drained if proven => SpoolDrainProof::StatusFastPath,
            SpoolProbe::Drained => {
                warn!(
                    component = "control",
                    event = "fleet_prune_spool_proof_missing",
                    instance_id = %row.instance_id,
                    "spool is empty but the drain window never observed a zero"
                );
                SpoolDrainProof::Unknown
            }
            SpoolProbe::Residual(unacked) => {
                warn!(
                    component = "control",
                    event = "fleet_prune_spool_not_drained",
                    instance_id = %row.instance_id,
                    unacked_events = unacked,
                    "core still reports unacknowledged spool events"
                );
                SpoolDrainProof::Unknown
            }
            SpoolProbe::Unavailable if final_heartbeat_ack_proves_drained(row) => {
                SpoolDrainProof::FinalHeartbeatAck
            }
            SpoolProbe::Unavailable => SpoolDrainProof::Unknown,
        }
    }

    /// Asks the core status fast path for the current spool state.
    ///
    /// The fast path is optional (REQ-CCP-015), so a stopped or unreachable core is
    /// reported as [`SpoolProbe::Unavailable`] rather than an error.
    async fn probe_spool(&self, row: &InstanceRow) -> SpoolProbe {
        let Some(endpoint) = row.data_endpoint.as_deref() else {
            return SpoolProbe::Unavailable;
        };
        let Some(token) = self.config.control_token.as_deref() else {
            return SpoolProbe::Unavailable;
        };
        let Ok(response) = request_with_headers(
            &Endpoint::Tcp(endpoint.to_string()),
            "GET",
            "/internal/v1/status",
            None,
            DRAIN_TIMEOUT,
            Some(token),
        )
        .await
        else {
            return SpoolProbe::Unavailable;
        };
        if response.status != 200 {
            return SpoolProbe::Unavailable;
        }
        let Ok(status) = serde_json::from_slice::<Value>(&response.body) else {
            return SpoolProbe::Unavailable;
        };
        let Some(spool) = status.get("spool") else {
            return SpoolProbe::Unavailable;
        };
        let (Some(attached), Some(unacked)) = (
            spool.get("attached").and_then(Value::as_bool),
            spool.get("unacked_events").and_then(Value::as_u64),
        ) else {
            return SpoolProbe::Unavailable;
        };
        if attached && unacked == 0 {
            SpoolProbe::Drained
        } else {
            SpoolProbe::Residual(unacked)
        }
    }

    /// Removes the per-instance state directory off the async worker.
    async fn remove_state_dir(&self, instance_id: &str) {
        if !state_dir_name_is_safe(instance_id) {
            warn!(
                component = "control",
                event = "fleet_prune_state_dir_skipped",
                instance_id,
                "refusing to remove an unexpected state directory name"
            );
            return;
        }
        let root = self.config.state_root.clone();
        let path = root.join(instance_id);
        if path.parent() != Some(root.as_path()) {
            return;
        }
        let path_str = path.display().to_string();
        let name = instance_id.to_string();
        let removed = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await;
        match removed {
            Ok(Ok(())) => {}
            Ok(Err(io_error)) if io_error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(Err(io_error)) => warn!(
                component = "control",
                event = "fleet_prune_state_dir_failed",
                instance_id = %name,
                path = %path_str,
                err = %io_error,
                "failed to remove a pruned instance state directory"
            ),
            Err(join_error) => warn!(
                component = "control",
                event = "fleet_prune_state_dir_failed",
                instance_id = %name,
                path = %path_str,
                err = %join_error,
                "state directory removal task did not finish"
            ),
        }
    }
}

/// A small IPv4 CIDR used for static core edge addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ipv4Subnet {
    network: u32,
    prefix: u8,
}

impl Ipv4Subnet {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let (address, prefix) = raw
            .split_once('/')
            .ok_or_else(|| format!("subnet '{raw}' must be CIDR notation"))?;
        let address: Ipv4Addr = address
            .trim()
            .parse()
            .map_err(|error| format!("subnet address '{address}' is invalid: {error}"))?;
        let prefix: u8 = prefix
            .trim()
            .parse()
            .map_err(|error| format!("subnet prefix '{prefix}' is invalid: {error}"))?;
        if prefix > 32 {
            return Err(format!("subnet prefix /{prefix} is out of range"));
        }
        let mask = mask(prefix);
        Ok(Self {
            network: u32::from(address) & mask,
            prefix,
        })
    }

    pub(crate) fn contains(&self, address: Ipv4Addr) -> bool {
        u32::from(address) & mask(self.prefix) == self.network
    }

    fn broadcast(&self) -> u32 {
        self.network | !mask(self.prefix)
    }

    /// First free host address at or after `start`, skipping the network/broadcast
    /// addresses and every address already in `used`.
    pub(crate) fn allocate(
        &self,
        start: Ipv4Addr,
        used: &HashSet<Ipv4Addr>,
    ) -> Result<Ipv4Addr, ControlError> {
        let first = self.network.saturating_add(1);
        let last = self.broadcast().saturating_sub(1);
        if first > last {
            return Err(ControlError::unavailable(
                "HIKARI_CORE_EDGE_SUBNET has no usable host addresses",
            ));
        }
        let mut candidate = if self.contains(start) {
            u32::from(start).clamp(first, last)
        } else {
            first
        };
        for _ in 0..=65_535_u32 {
            let address = Ipv4Addr::from(candidate);
            if !used.contains(&address) {
                return Ok(address);
            }
            candidate = if candidate >= last {
                first
            } else {
                candidate + 1
            };
        }
        Err(ControlError::unavailable(
            "no free address remains in HIKARI_CORE_EDGE_SUBNET",
        ))
    }
}

fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

/// Rejects a digest the release table cannot store.
///
/// The column carries a `^sha256:[0-9a-f]{64}$` constraint, so an operator typo would
/// otherwise surface as a database failure and a 503 instead of a rejected payload.
fn validate_image_digest(digest: Option<&str>) -> Result<(), ControlError> {
    let Some(digest) = digest.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    let shape_ok = digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    });
    if shape_ok {
        Ok(())
    } else {
        Err(ControlError::invalid_payload(
            "image digest must be sha256: followed by 64 lowercase hex characters",
        ))
    }
}

/// Reference handed to Docker for one placement.
///
/// A release registered from an image id already names its exact bytes, so it is used as it
/// stands. An operator-registered release names a tag; when a pull recorded its digest,
/// placement composes `<repository>@<digest>` so every replica of one rollout lands on
/// identical bytes.
fn placed_image(release: &ReleaseRow, image: &str) -> String {
    let Some(digest) = release.image_digest.as_deref() else {
        return image.to_string();
    };
    if is_digest(image) || image.contains('@') {
        return image.to_string();
    }
    match image_repository(image) {
        Ok(repository) => format!("{repository}@{digest}"),
        Err(_) => image.to_string(),
    }
}

fn validate_release(version: &str, image: &str) -> Result<(), ControlError> {
    let version = version.trim();
    if version.is_empty() {
        return Err(ControlError::invalid_payload("version must not be empty"));
    }
    if version.eq_ignore_ascii_case("latest") {
        return Err(ControlError::invalid_payload(
            "version 'latest' is not a pinnable core release",
        ));
    }
    if version.len() > MAX_INSTANCE_ID_LEN
        || !version.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '+')
        })
    {
        return Err(ControlError::invalid_payload(
            "version must be a tag-safe release identifier",
        ));
    }
    let image = image.trim();
    if image.is_empty() {
        return Err(ControlError::invalid_payload("image must not be empty"));
    }
    if image.ends_with(":latest") || image.ends_with(":LATEST") {
        return Err(ControlError::invalid_payload(
            "image must be pinned to the release tag or a digest, not :latest",
        ));
    }
    let pinned = is_digest(image)
        || image
            .rsplit_once('@')
            .is_some_and(|(_, digest)| !digest.trim().is_empty())
        || image
            .rsplit_once(':')
            .is_some_and(|(_, tag)| tag == version || tag.strip_prefix('v') == Some(version));
    if !pinned {
        return Err(ControlError::invalid_payload(format!(
            "image must carry tag {version} or a digest"
        )));
    }
    Ok(())
}

/// Validates a release's advertised ranges and requires each to intersect the protocol
/// version and configuration schema control speaks right now (REQ-CCP-011).
fn ensure_range_intersects_control(
    protocol_min: i32,
    protocol_max: i32,
    config_schema_min: i32,
    config_schema_max: i32,
) -> Result<(), ControlError> {
    if protocol_min < 1 || protocol_max < protocol_min {
        return Err(ControlError::invalid_payload(
            "protocol range must satisfy 1 <= protocol_min <= protocol_max",
        ));
    }
    if config_schema_min < 1 || config_schema_max < config_schema_min {
        return Err(ControlError::invalid_payload(
            "config schema range must satisfy 1 <= min <= max",
        ));
    }
    ensure_release_compatible_values(
        protocol_min,
        protocol_max,
        config_schema_min,
        config_schema_max,
    )
}

/// Re-checks a stored release against control's current versions, so a registration made
/// before a control upgrade cannot be deployed or promoted afterwards.
fn ensure_release_compatible(release: &ReleaseRow) -> Result<(), ControlError> {
    ensure_release_compatible_values(
        release.protocol_min,
        release.protocol_max,
        release.config_schema_min,
        release.config_schema_max,
    )
}

fn ensure_release_compatible_values(
    protocol_min: i32,
    protocol_max: i32,
    config_schema_min: i32,
    config_schema_max: i32,
) -> Result<(), ControlError> {
    let protocol = hikari_protocol::PROTOCOL_VERSION as i32;
    if !(protocol_min..=protocol_max).contains(&protocol) {
        return Err(ControlError::incompatible_release(
            protocol_min as u32,
            protocol_max as u32,
        ));
    }
    let schema = super::config::CONFIG_SCHEMA_VERSION as i32;
    if !(config_schema_min..=config_schema_max).contains(&schema) {
        return Err(ControlError::invalid_payload(format!(
            "release config schema {config_schema_min}..={config_schema_max} does not \
             intersect control schema {schema}"
        )));
    }
    Ok(())
}

/// Whether the row records the final heartbeat acknowledgement of a drained spool.
///
/// `retire` stops an instance only after heartbeats report no in-flight request and no
/// unacknowledged event, so a retired row with a recorded heartbeat and an empty spool is
/// control's own acknowledgement that the spool drained before the instance stopped.
fn final_heartbeat_ack_proves_drained(row: &InstanceRow) -> bool {
    // Instances drained from the console stay `draining` — only the internal retire path sets
    // `retired` — and a stopped instance has no reachable data endpoint, so requiring
    // `retired` would make console prune impossible for exactly the rows it drained.
    // `drain_proof_satisfied` alone decides whether a zero counts: it already demands a zero
    // recorded inside the window for rows that have one, and keeps the counter evidence for
    // rows that predate it. Re-requiring the window here made every pre-migration row
    // unprunable. A serving row is never an acknowledgement, whatever columns it carries.
    let deliberate = matches!(row.desired_state.as_str(), "retired" | "draining");
    deliberate && row.last_heartbeat.is_some() && drain_proof_satisfied(row)
}

/// Whether a heartbeat arrived inside this instance's drain window.
///
/// A heartbeat only observes the drain when it arrived inside the window: the counters a
/// serving core sent before the drain say nothing about what it still held at stop time.
fn zero_observed_after_drain(row: &InstanceRow, heartbeat: i64) -> bool {
    row.draining_started_at
        .is_some_and(|started| heartbeat >= started)
}

/// Whether the registry recorded a spool zero *after* this instance entered draining.
///
/// The proof is a recorded observation, not a level: an instance that served traffic at
/// weight zero forever would look drained at any single instant, and a zero written
/// before `draining_started_at` belongs to the serving phase, not to the drain.
pub(crate) fn post_drain_zero_proven(row: &InstanceRow) -> bool {
    match (row.draining_started_at, row.spool_zero_at) {
        (Some(started), Some(zero)) => zero >= started,
        _ => false,
    }
}

/// Whether this row may be treated as having an empty spool.
///
/// Once an instance has entered the drain window, only a zero recorded inside that window
/// counts: a zero from the serving phase says nothing about the drain. Rows that predate
/// the window carry no timestamps, so their last observed counters are the only evidence
/// available and must keep working — otherwise pruning would dead-end forever.
pub(crate) fn drain_proof_satisfied(row: &InstanceRow) -> bool {
    if row.draining_started_at.is_some() {
        post_drain_zero_proven(row) && row.spool_unacked == 0
    } else {
        row.spool_unacked == 0
    }
}

/// Whether an instance id may be joined onto the configured state root for removal.
fn state_dir_name_is_safe(instance_id: &str) -> bool {
    !instance_id.is_empty()
        && instance_id.len() <= MAX_INSTANCE_ID_LEN
        && instance_id.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '+')
        })
}

fn validate_weight(weight: i32) -> Result<(), ControlError> {
    if (0..=100).contains(&weight) {
        Ok(())
    } else {
        Err(ControlError::invalid_payload(format!(
            "weight {weight} is outside 0..=100"
        )))
    }
}

fn parse_deadline(raw: &str) -> Result<i64, ControlError> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .map(|deadline| deadline.timestamp())
        .map_err(|error| ControlError::invalid_payload(format!("invalid drain deadline: {error}")))
}

fn now_ts() -> i64 {
    Utc::now().timestamp()
}

#[cfg(test)]
mod tests;
