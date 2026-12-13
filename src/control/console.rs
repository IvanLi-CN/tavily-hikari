//! Admin console projection of the core fleet.
//!
//! The fleet registry and its placement operations live behind `/internal/v1/fleet/*`,
//! guarded by `HIKARI_FLEET_TOKEN`. The browser cannot and must not hold that token, so
//! this module is the only browser-facing surface over the fleet: it authenticates the
//! administrator session, projects the registry into shapes the console consumes, and
//! routes writes into the same [`Fleet`] operations the internal API uses.
//!
//! Nothing here re-implements orchestration. A stage cutover still runs through
//! [`super::deployment`]; a manual weight change still runs through `Fleet::set_weights`.

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, rejection::JsonRejection},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ControlError;
use super::ControlPlane;
use super::deployment::{CreateDeployment, DeploymentRow};
use super::fleet::{DrainRequest, InstanceRow, ReleaseRequest};

/// Body limits: a register or deploy request is a handful of scalars.
const CONSOLE_BODY_LIMIT: usize = 64 * 1024;

/// Rows returned by the traffic read; 15 minutes of 5 second buckets.
const DEFAULT_TRAFFIC_MINUTES: i64 = 15;
const TRAFFIC_INTERVAL_SECS: i64 = 5;

/// Rejects a request whose administrator predicate says no.
async fn guard_request<G, Fut>(
    guard: G,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response
where
    G: Fn(axum::http::HeaderMap) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let headers = request.headers().clone();
    if guard(headers).await {
        next.run(request).await
    } else {
        (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin_required" })),
        )
            .into_response()
    }
}

/// Builds the browser-facing fleet router.
///
/// `guard` decides whether the caller is an administrator. The control module has no
/// access to the host state, so the guard is supplied by the server rather than
/// re-implementing session validation here.
pub fn router<S, G, Fut>(plane: Arc<ControlPlane>, guard: G) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    G: Fn(axum::http::HeaderMap) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    Router::new()
        .route("/api/admin/core", get(get_core))
        .route("/api/admin/core/traffic", get(get_traffic))
        .route("/api/admin/core/versions", post(post_register_version))
        .route(
            "/api/admin/core/versions/:version/pull",
            post(post_pull_version),
        )
        .route("/api/admin/core/deploy", post(post_deploy))
        .route(
            "/api/admin/core/deployments/:deployment_id/shift",
            post(post_shift),
        )
        .route(
            "/api/admin/core/deployments/:deployment_id/rollback",
            post(post_rollback),
        )
        .route(
            "/api/admin/core/instances/:instance_id/drain",
            post(post_drain),
        )
        .route("/api/admin/core/instances/prune", post(post_prune))
        .layer(axum::extract::DefaultBodyLimit::max(CONSOLE_BODY_LIMIT))
        .layer(Extension(plane))
        .layer(middleware::from_fn(move |request, next| {
            guard_request(guard.clone(), request, next)
        }))
}

fn console_error(error: ControlError) -> Response {
    error.into_response()
}

fn unavailable_fleet() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": "core_fleet_unavailable",
            "message": "core fleet placement is not configured on this control plane",
        })),
    )
        .into_response()
}

/// `GET /api/admin/core`: the single snapshot the console polls.
async fn get_core(Extension(plane): Extension<Arc<ControlPlane>>) -> Response {
    let Ok(fleet) = plane.fleet() else {
        return Json(json!({
            "fleetAvailable": false,
            "versions": [],
            "instances": [],
            "deployments": [],
            "openDeployment": null,
            "deploymentPolicy": null,
            "servingVersion": null,
        }))
        .into_response();
    };
    let instances = match fleet.list_instances().await {
        Ok(rows) => rows,
        Err(error) => return console_error(error),
    };
    let versions = match fleet.list_releases().await {
        Ok(rows) => rows,
        Err(error) => return console_error(error),
    };
    let deployments = match fleet.list_deployments().await {
        Ok(rows) => rows,
        Err(error) => return console_error(error),
    };
    let open = deployments
        .iter()
        .find(|row| !super::deployment::deployment_state_is_terminal(&row.state))
        .cloned();
    let policy = &fleet.deployment_policy;
    Json(json!({
        "fleetAvailable": true,
        "versions": versions,
        "instances": instances.iter().map(instance_view).collect::<Vec<_>>(),
        "deployments": deployments.iter().map(deployment_view).collect::<Vec<_>>(),
        "openDeployment": open.as_ref().map(deployment_view),
        "deploymentPolicy": {
            "stages": policy.stages(),
            "minDwellSecs": policy.min_dwell_secs(),
            "warmupTimeoutSecs": policy.warmup_timeout_secs(),
            "drainTimeoutSecs": policy.drain_timeout_secs(),
        },
        "servingVersion": serving_version(&instances),
        "spool": instances.iter().map(spool_view).collect::<Vec<_>>(),
    }))
    .into_response()
}

fn serving_version(instances: &[InstanceRow]) -> Option<&str> {
    instances
        .iter()
        .filter(|row| row.weight > 0 && row.desired_state == "active")
        .max_by_key(|row| row.weight)
        .map(|row| row.version.as_str())
}

/// One instance, flattened for the version inventory's expanded rows.
fn instance_view(row: &InstanceRow) -> Value {
    json!({
        "id": row.instance_id,
        "version": row.version,
        "containerName": row.runtime_ref.as_deref().unwrap_or(&row.instance_id),
        "weight": row.weight,
        "state": row.state,
        "desiredState": row.desired_state,
        "inflight": row.inflight,
        "configRevision": row.config_revision,
        "configSource": row.data_endpoint,
        "deploymentId": row.deployment_id,
        "lastHeartbeatAt": row.last_heartbeat,
        "drainingStartedAt": row.draining_started_at,
        "spoolZeroAt": row.spool_zero_at,
        "cleanupBlockedAt": row.cleanup_blocked_at,
        "lifecycleError": row.lifecycle_error,
        "spoolUnacked": row.spool_unacked,
        "spool": spool_view(row),
    })
}

fn spool_view(row: &InstanceRow) -> Value {
    json!({
        "instanceId": row.instance_id,
        "attached": row.spool_attached,
        "bytes": row.spool_bytes,
        "unackedEvents": row.spool_unacked,
        "droppedTotal": row.spool_dropped_total,
        "oldestUnackedAt": row.spool_oldest_unacked_at,
    })
}

fn deployment_view(row: &DeploymentRow) -> Value {
    json!({
        "id": row.deployment_id,
        "fromVersion": row.from_version,
        "toVersion": row.to_version,
        "state": row.state,
        "stage": row.stage,
        "autoAdvance": row.auto_advance,
        "targetWeights": row.target_weights,
        "nextWeights": row.next_weights,
        "weightHistory": row.history(),
        "stageNotBefore": row.stage_not_before,
        "error": row.error,
        "reason": row.reason,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

#[derive(Debug, Deserialize)]
struct TrafficQuery {
    minutes: Option<i64>,
}

/// `GET /api/admin/core/traffic`: completed requests per core version.
///
/// Buckets by completion time so a long request still counts against the version that
/// answered it, which is what makes the tail of a cutover visible.
async fn get_traffic(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Query(query): Query<TrafficQuery>,
) -> Response {
    let Ok(store) = plane.store() else {
        return console_error(ControlError::unavailable("store is not attached"));
    };
    let minutes = query
        .minutes
        .unwrap_or(DEFAULT_TRAFFIC_MINUTES)
        .clamp(1, 60);
    match store
        .core_version_traffic(minutes, TRAFFIC_INTERVAL_SECS)
        .await
    {
        Ok(points) => Json(json!({
            "minutes": minutes,
            "intervalSeconds": TRAFFIC_INTERVAL_SECS,
            "points": points,
        }))
        .into_response(),
        Err(error) => console_error(ControlError::internal("read core version traffic", error)),
    }
}

#[derive(Debug, Deserialize)]
struct RegisterVersionBody {
    version: String,
    image: String,
    #[serde(default)]
    image_digest: Option<String>,
    #[serde(default)]
    protocol_min: Option<i32>,
    #[serde(default)]
    protocol_max: Option<i32>,
    #[serde(default)]
    config_schema_min: Option<i32>,
    #[serde(default)]
    config_schema_max: Option<i32>,
    #[serde(default)]
    features: Vec<String>,
}

async fn post_register_version(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<RegisterVersionBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    let release = ReleaseRequest {
        version: body.version,
        image: body.image,
        image_digest: body.image_digest,
        protocol_min: body.protocol_min.unwrap_or_default(),
        protocol_max: body.protocol_max.unwrap_or_default(),
        config_schema_min: body.config_schema_min.unwrap_or_default(),
        config_schema_max: body.config_schema_max.unwrap_or_default(),
        features: body.features,
        build: None,
    };
    match fleet.register_release(release).await {
        Ok(row) => Json(json!({
            "version": row.version,
            "image": row.image,
            "imageDigest": row.image_digest,
        }))
        .into_response(),
        Err(error) => console_error(error),
    }
}

async fn post_pull_version(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Path(version): Path<String>,
) -> Response {
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    match fleet.pull_release(&version).await {
        Ok(row) => Json(json!({
            "version": row.version,
            "image": row.image,
            "imageDigest": row.image_digest,
        }))
        .into_response(),
        Err(error) => console_error(error),
    }
}

async fn post_deploy(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<CreateDeployment>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    match fleet.create_deployment(body).await {
        Ok(row) => (StatusCode::ACCEPTED, Json(deployment_view(&row))).into_response(),
        Err(error) => console_error(error),
    }
}

async fn post_shift(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Path(deployment_id): Path<String>,
) -> Response {
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    match fleet.shift_deployment(&deployment_id).await {
        Ok(row) => (StatusCode::ACCEPTED, Json(deployment_view(&row))).into_response(),
        Err(error) => console_error(error),
    }
}

#[derive(Debug, Deserialize, Default)]
struct RollbackBody {
    #[serde(default)]
    reason: Option<String>,
}

async fn post_rollback(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Path(deployment_id): Path<String>,
    payload: Option<Json<RollbackBody>>,
) -> Response {
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    let reason = payload.and_then(|Json(body)| body.reason);
    match fleet
        .rollback_deployment(&deployment_id, reason.as_deref())
        .await
    {
        Ok(row) => (StatusCode::ACCEPTED, Json(deployment_view(&row))).into_response(),
        Err(error) => console_error(error),
    }
}

/// The console names the instance in the path, so the body only carries the options.
///
/// Parsed strictly: `Option<Json<_>>` would swallow a rejection and silently fall back to
/// a plain drain, turning a confirmed force drain into a different action.
#[derive(Deserialize, Default)]
struct DrainBody {
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    force: bool,
}

async fn post_drain(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Path(instance_id): Path<String>,
    payload: Result<Json<DrainBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    let request = DrainRequest {
        instance_id,
        reason: body.reason,
        deadline: None,
        force: body.force,
    };
    match fleet.drain(request).await {
        Ok(outcome) => Json(json!({
            "status": "accepted",
            "instance": instance_view(&outcome.instance),
            "drainDelivered": outcome.drain_delivered,
        }))
        .into_response(),
        Err(error) => console_error(error),
    }
}

#[derive(Debug, Deserialize)]
struct PruneBody {
    instance_ids: Vec<String>,
}

async fn post_prune(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<PruneBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    match fleet.prune_instances(&body.instance_ids).await {
        Ok(report) => Json(json!({
            "pruned": report.pruned,
            "retained": report.retained,
            "stateDirsRetained": report.state_dirs_retained,
        }))
        .into_response(),
        Err(error) => console_error(error),
    }
}
