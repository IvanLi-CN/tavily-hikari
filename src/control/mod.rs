//! Control-plane internals.
//!
//! The control role owns three things beyond the public admin/user API:
//!
//! - configuration snapshot issuance (`GET`/`PUT /internal/v1/config`) built from the
//!   existing PostgreSQL business tables;
//! - the authoritative user/token quota lease ledger;
//! - idempotent ingestion of core usage batches.
//!
//! Shared wire types live in the `hikari-protocol` crate; this module only adds HTTP
//! plumbing, persistence, and accounting. Core-side clients, the spool, and the config
//! cache are intentionally out of scope.

mod affinity;
mod api;
mod auth;
mod caddy;
mod config;
pub mod console;
mod deployment;
mod docker;
mod error;
pub(crate) mod fleet;
mod ingest;
mod lease;
pub(crate) mod telemetry;
mod transport;

pub use api::router as internal_router;
pub(crate) use auth::is_authorized;
pub use console::router as console_router;
pub(crate) use error::ControlError;
pub(crate) use ingest::UsageMaterializer;

use std::sync::Arc;

use hikari_protocol::LeasePolicy;
use sqlx::PgPool;
use tracing::warn;

use crate::TavilyProxy;
use crate::store::KeyStore;

/// Environment variable carrying the bearer token accepted by the internal endpoints.
pub(crate) const CONTROL_TOKEN_ENV: &str = "CORE_CONTROL_TOKEN";
pub(crate) const FLEET_TOKEN_ENV: &str = "HIKARI_FLEET_TOKEN";

const DEFAULT_GRANT_BLOCK_CREDITS: i64 = 100;
const DEFAULT_GRANT_BLOCK_RAW_REQUESTS: i64 = 50;
const DEFAULT_GRANT_BLOCK_BUSINESS_CALLS: i64 = 50;
const DEFAULT_LEASE_TTL_SECS: u64 = 600;
const DEFAULT_CONTROL_TIMEOUT_MS: u64 = 150;
const DEFAULT_CONFIG_TTL_SECS: i64 = 1800;
const MIN_CONFIG_TTL_SECS: i64 = 60;
const MAX_CONFIG_TTL_SECS: i64 = 86_400;
const DEFAULT_UPSTREAM_HTTP_BASE: &str = "https://api.tavily.com";

/// Runtime state shared by every internal control endpoint.
///
/// Built once when the control router is mounted. Both PostgreSQL handles are optional so
/// the role can still start (and answer `401`/`503`) when it was launched without a
/// database, which keeps error semantics deterministic in tests and misconfiguration.
pub struct ControlPlane {
    pg: Option<PgPool>,
    store: Option<Arc<KeyStore>>,
    token: Option<String>,
    fleet_token: Option<String>,
    policy: LeasePolicy,
    config_ttl_secs: i64,
    upstream_mcp_url: String,
    upstream_http_base: String,
    materializer: Arc<dyn UsageMaterializer>,
    fleet: Option<Arc<fleet::Fleet>>,
}

impl ControlPlane {
    /// Captures the control plane configuration from the running process.
    ///
    /// `CORE_CONTROL_TOKEN` is read once and never logged; when it is absent every
    /// internal request is rejected with `401`.
    pub fn from_proxy(proxy: &TavilyProxy) -> Self {
        let store = proxy
            .key_store
            .get()
            .expect("control plane requires an attached key store")
            .clone();
        let pg = store.pg_pool.clone();
        let materializer: Arc<dyn UsageMaterializer> = Arc::new(
            ingest::PostgresMaterializer::with_proxy(store.clone(), proxy.clone()),
        );
        let fleet = match fleet::Fleet::from_env(pg.clone()) {
            Ok(fleet) => fleet,
            Err(error) => {
                warn!(
                    component = "control",
                    event = "fleet_placement_disabled",
                    err = %error,
                    "core fleet placement is disabled by configuration"
                );
                None
            }
        };
        Self {
            pg,
            store: Some(store),
            token: env_non_empty(CONTROL_TOKEN_ENV),
            fleet_token: env_non_empty(FLEET_TOKEN_ENV),
            policy: LeasePolicy {
                grant_block_credits: DEFAULT_GRANT_BLOCK_CREDITS,
                grant_block_raw_requests: DEFAULT_GRANT_BLOCK_RAW_REQUESTS,
                grant_block_business_calls: DEFAULT_GRANT_BLOCK_BUSINESS_CALLS,
                lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
                control_timeout_ms: DEFAULT_CONTROL_TIMEOUT_MS,
            },
            config_ttl_secs: env_i64_clamped(
                "CORE_CONFIG_TTL_SECS",
                DEFAULT_CONFIG_TTL_SECS,
                MIN_CONFIG_TTL_SECS,
                MAX_CONFIG_TTL_SECS,
            ),
            upstream_mcp_url: proxy.upstream.to_string(),
            upstream_http_base: env_non_empty("TAVILY_HTTP_BASE")
                .unwrap_or_else(|| DEFAULT_UPSTREAM_HTTP_BASE.to_string()),
            materializer,
            fleet,
        }
    }

    /// PostgreSQL pool backing config revisions, leases, and usage records.
    pub(crate) fn pg(&self) -> Result<&PgPool, ControlError> {
        self.pg.as_ref().ok_or_else(|| {
            ControlError::unavailable("postgresql is not configured for the control plane")
        })
    }

    /// Storage access for the reads that still use ported business helpers.
    pub(crate) fn store(&self) -> Result<&Arc<KeyStore>, ControlError> {
        self.store.as_ref().ok_or_else(|| {
            ControlError::unavailable("postgresql is not configured for the control plane")
        })
    }

    pub fn control_token_configured(&self) -> bool {
        self.token.is_some()
    }

    pub fn postgresql_attached(&self) -> bool {
        self.pg.is_some()
    }

    pub(crate) fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub(crate) fn fleet_token(&self) -> Option<&str> {
        self.fleet_token.as_deref()
    }

    pub(crate) fn policy(&self) -> &LeasePolicy {
        &self.policy
    }

    pub(crate) fn config_ttl_secs(&self) -> i64 {
        self.config_ttl_secs
    }

    pub(crate) fn upstream_mcp_url(&self) -> &str {
        &self.upstream_mcp_url
    }

    pub(crate) fn upstream_http_base(&self) -> &str {
        &self.upstream_http_base
    }

    pub(crate) fn materializer(&self) -> &dyn UsageMaterializer {
        self.materializer.as_ref()
    }

    /// Fleet placement and the Caddy edge are optional: the control plane still serves
    /// its other internal routes when `HIKARI_DOCKER_HOST` is not configured.
    pub(crate) fn fleet(&self) -> Result<&Arc<fleet::Fleet>, ControlError> {
        self.fleet.as_ref().ok_or_else(|| {
            ControlError::unavailable(
                "core fleet placement is not configured (set HIKARI_DOCKER_HOST)",
            )
        })
    }

    /// Startup reconciliation for the fleet; `None` when placement is not configured.
    async fn startup_fleet(&self) -> Result<Option<fleet::StartupReport>, ControlError> {
        let Some(fleet) = self.fleet.as_ref() else {
            return Ok(None);
        };
        fleet.startup().await.map(Some)
    }

    /// Reconciles the fleet in the background so Docker or Caddy failures never block
    /// the control listener. Called once from the control startup path.
    ///
    /// Also starts the core fleet metrics refresher, which publishes the registry view
    /// even when core placement is not configured on this host.
    pub fn spawn_fleet_startup(self: &Arc<Self>) {
        const ATTEMPTS: usize = 5;
        const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
        telemetry::spawn_refresher(self);
        let plane = self.clone();
        tokio::spawn(async move {
            // Docker and Caddy may still be booting when control starts; retry the
            // idempotent reconciliation a few times before leaving it to the operator.
            for attempt in 1..=ATTEMPTS {
                match plane.startup_fleet().await {
                    Ok(Some(report)) => {
                        tracing::info!(
                            component = "startup",
                            event = "fleet_startup_reconciled",
                            version = %report.version,
                            release_registered = report.release_registered,
                            deployed = report.deployed.len(),
                            updated = report.reconcile.updated.len(),
                            missing = report.reconcile.missing.len(),
                            unknown = report.reconcile.unknown.len(),
                            "reconciled the core fleet"
                        );
                        Self::spawn_fleet_tick(&plane);
                        return;
                    }
                    Ok(None) => {
                        tracing::info!(
                            component = "startup",
                            event = "fleet_disabled",
                            "core fleet placement is not configured"
                        );
                        return;
                    }
                    Err(error) if attempt < ATTEMPTS => tracing::warn!(
                        component = "startup",
                        event = "fleet_startup_retry",
                        attempt,
                        err = ?error,
                        "core fleet startup reconciliation failed; retrying"
                    ),
                    Err(error) => tracing::warn!(
                        component = "startup",
                        event = "fleet_startup_failed",
                        err = ?error,
                        "core fleet startup reconciliation failed; the control plane keeps serving"
                    ),
                }
                tokio::time::sleep(RETRY_DELAY).await;
            }
            // Every attempt failed, but the tick must still run: it owns both the placement
            // sweep and the deployment clock, so leaving it unspawned would freeze any
            // deployment created after a transient Docker/Caddy outage until a restart.
            if plane.fleet().is_ok() {
                tracing::info!(
                    component = "startup",
                    event = "fleet_tick_started_unreconciled",
                    "starting the periodic core fleet tick without a successful boot reconciliation"
                );
                Self::spawn_fleet_tick(&plane);
            }
        });
    }

    /// Starts the periodic fleet reconcile and the cutover clock.
    ///
    /// One tick advances at most one deployment stage, and the stage dwell timer keeps the
    /// ramp gradual, so the 60-second period is the cutover resolution.
    fn spawn_fleet_tick(plane: &Arc<Self>) {
        let tick_plane = plane.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let Ok(fleet) = tick_plane.fleet() else {
                    continue;
                };
                if let Err(error) = fleet.reconcile().await {
                    tracing::warn!(
                        component = "fleet",
                        event = "fleet_reconcile_failed",
                        err = ?error,
                        "periodic core fleet reconciliation failed"
                    );
                }
                match fleet.advance_deployment().await {
                    Ok(crate::control::deployment::Tick::Idle) => {}
                    Ok(crate::control::deployment::Tick::Advanced {
                        deployment_id,
                        state,
                    }) => tracing::info!(
                        component = "deployment",
                        event = "deployment_advanced",
                        deployment_id,
                        state,
                        "advanced a core deployment"
                    ),
                    Ok(crate::control::deployment::Tick::Waiting {
                        deployment_id,
                        state,
                    }) => tracing::debug!(
                        component = "deployment",
                        event = "deployment_waiting",
                        deployment_id,
                        state,
                        "core deployment is waiting for its dwell timer or readiness"
                    ),
                    Ok(crate::control::deployment::Tick::Failed {
                        deployment_id,
                        reason,
                    }) => tracing::warn!(
                        component = "deployment",
                        event = "deployment_tick_failed",
                        deployment_id,
                        reason,
                        "a core deployment failed during its tick"
                    ),
                    Err(error) => tracing::warn!(
                        component = "deployment",
                        event = "deployment_tick_error",
                        err = ?error,
                        "core deployment tick errored"
                    ),
                }
            }
        });
    }

    /// Current backend wall clock, shared with the ported storage helpers when present.
    pub(crate) fn now_ts(&self) -> i64 {
        self.store
            .as_ref()
            .map(|store| store.backend_time.now_ts())
            .unwrap_or_else(|| chrono::Utc::now().timestamp())
    }

    #[cfg(test)]
    pub(crate) fn for_tests(token: Option<&str>) -> Self {
        Self {
            pg: None,
            store: None,
            token: token.map(str::to_owned),
            fleet_token: token.map(str::to_owned),
            policy: LeasePolicy {
                grant_block_credits: DEFAULT_GRANT_BLOCK_CREDITS,
                grant_block_raw_requests: DEFAULT_GRANT_BLOCK_RAW_REQUESTS,
                grant_block_business_calls: DEFAULT_GRANT_BLOCK_BUSINESS_CALLS,
                lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
                control_timeout_ms: DEFAULT_CONTROL_TIMEOUT_MS,
            },
            config_ttl_secs: DEFAULT_CONFIG_TTL_SECS,
            upstream_mcp_url: crate::DEFAULT_UPSTREAM.to_string(),
            upstream_http_base: DEFAULT_UPSTREAM_HTTP_BASE.to_string(),
            materializer: Arc::new(ingest::DeferredMaterializer),
            fleet: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_tests_with_pg(token: Option<&str>, pg: PgPool) -> Self {
        let mut plane = Self::for_tests(token);
        plane.pg = Some(pg);
        plane
    }

    #[cfg(test)]
    pub(crate) fn for_tests_with_fleet(token: Option<&str>, fleet: Arc<fleet::Fleet>) -> Self {
        let mut plane = Self::for_tests(token);
        plane.fleet = Some(fleet);
        plane
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_i64_clamped(key: &str, default: i64, min: i64, max: i64) -> i64 {
    std::env::var(key)
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .map(|value| value.clamp(min, max))
        .unwrap_or(default)
}
