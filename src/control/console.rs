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

use std::future::Future;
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
use super::deployment::{
    CreateDeployment, DeploymentRow, WeightSnapshot, deployment_state_is_terminal,
};
use super::fleet::{DrainRequest, InstanceRow, ReleaseRequest, ReleaseRow};

/// Body limits: a register or deploy request is a handful of scalars.
const CONSOLE_BODY_LIMIT: usize = 64 * 1024;

/// Rows returned by the traffic read; 15 minutes of 5 second buckets.
const DEFAULT_TRAFFIC_MINUTES: i64 = 15;
const TRAFFIC_INTERVAL_SECS: i64 = 5;

/// Identity of the administrator behind a console request.
///
/// The guard both authorizes and names the caller, so a mutation is recorded against the
/// operator who made it instead of an anonymous administrator.
#[derive(Clone, Debug)]
pub struct ConsoleActor(pub String);

impl ConsoleActor {
    fn label(&self) -> &str {
        &self.0
    }
}

/// Rejects a request whose administrator predicate says no.
async fn guard_request<G, Fut>(
    guard: G,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response
where
    G: Fn(axum::http::HeaderMap) -> Fut,
    Fut: Future<Output = Option<ConsoleActor>>,
{
    let headers = request.headers().clone();
    match guard(headers).await {
        Some(actor) => {
            request.extensions_mut().insert(actor);
            next.run(request).await
        }
        None => (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin_required" })),
        )
            .into_response(),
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
    Fut: Future<Output = Option<ConsoleActor>> + Send + 'static,
{
    protected(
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
            .layer(Extension(plane)),
        guard,
    )
}

/// Wraps `routes` in the administrator gate.
///
/// A rejected caller never reaches a handler, and an accepted one carries its
/// [`ConsoleActor`] so the handler can name the operator in the audit record.
fn protected<S, G, Fut>(routes: Router<S>, guard: G) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    G: Fn(axum::http::HeaderMap) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Option<ConsoleActor>> + Send + 'static,
{
    routes.layer(middleware::from_fn(move |request, next| {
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
            "spool": [],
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
        "versions": versions.iter().map(version_view).collect::<Vec<_>>(),
        "instances": instances.iter().map(instance_view).collect::<Vec<_>>(),
        "deployments": deployments.iter().map(deployment_view).collect::<Vec<_>>(),
        "openDeployment": open.as_ref().map(deployment_view),
        "deploymentPolicy": {
            "stages": policy.stages(),
            "minDwellSecs": policy.min_dwell_secs(),
            "warmupTimeoutSecs": policy.warmup_timeout_secs(),
            "drainTimeoutSecs": policy.drain_timeout_secs(),
            "maxReplicas": fleet.max_replicas(),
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

/// One registered core version, in the same camelCase dialect as the rest of the console.
fn version_view(row: &ReleaseRow) -> Value {
    json!({
        "version": row.version,
        "image": row.image,
        "imageDigest": row.image_digest,
        "protocolMin": row.protocol_min,
        "protocolMax": row.protocol_max,
        "configSchemaMin": row.config_schema_min,
        "configSchemaMax": row.config_schema_max,
        "features": row.features,
        "build": row.build,
        "registeredAt": row.registered_at,
    })
}

fn deployment_view(row: &DeploymentRow) -> Value {
    json!({
        "id": row.deployment_id,
        "fromVersion": row.from_version,
        "toVersion": row.to_version,
        "state": row.state,
        "stage": row.stage,
        "targetWeights": row.target_weights,
        "nextWeights": row.next_weights,
        "weightHistory": recent_history(row),
        "stageNotBefore": row.stage_not_before,
        "error": row.error,
        "reason": row.reason,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

/// Default window for the configured-weight series.
const WEIGHT_WINDOW_SECS: i64 = 24 * 60 * 60;
/// Hard cap on how far an in-flight deployment may reach back.
const WEIGHT_WINDOW_CAP_SECS: i64 = 7 * 24 * 60 * 60;

/// Weight snapshots the console may draw.
///
/// The window is the last 24 hours. A deployment still in flight may reach back to its
/// own start so an in-progress cutover is never cut in half, capped at seven days so a
/// stuck deployment cannot make the series unbounded.
fn recent_history(row: &DeploymentRow) -> Vec<WeightSnapshot> {
    let now = chrono::Utc::now().timestamp();
    let mut start = now - WEIGHT_WINDOW_SECS;
    if !deployment_state_is_terminal(&row.state) {
        start = start.min(row.created_at.max(now - WEIGHT_WINDOW_CAP_SECS));
    }
    row.history()
        .into_iter()
        .filter(|snapshot| snapshot.at >= start)
        .collect()
}

/// Emits one audit record for a console mutation.
///
/// The audit sink is the structured log: action, subject and reason are separate fields
/// so an operator can query destructive actions by subject without parsing prose.
///
/// The entity field is `subject`, not `target`: the JSON log formatter writes its own
/// `target` (the module path) after the flattened event fields, so a field named `target`
/// would be shadowed and the audit record would lose the entity it exists to identify.
fn audit(actor: &str, action: &str, subject: &str, reason: Option<&str>) {
    tracing::info!(
        component = "core_console",
        event = "core_audit",
        actor,
        action,
        subject,
        reason = reason.unwrap_or("-"),
        "core console mutation"
    );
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
#[serde(rename_all = "camelCase")]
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
    Extension(actor): Extension<ConsoleActor>,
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
        // Omission must mean "this control's own protocol and schema", not `0..=0`: a zero
        // range never intersects the control plane, so a registration carrying only
        // `version` and `image` would be rejected as incompatible.
        protocol_min: body
            .protocol_min
            .unwrap_or(hikari_protocol::PROTOCOL_VERSION as i32),
        protocol_max: body
            .protocol_max
            .unwrap_or(hikari_protocol::PROTOCOL_VERSION as i32),
        config_schema_min: body
            .config_schema_min
            .unwrap_or_else(super::fleet::default_schema),
        config_schema_max: body
            .config_schema_max
            .unwrap_or_else(super::fleet::default_schema),
        features: body.features,
        build: None,
    };
    match fleet.register_release(release).await {
        Ok(row) => {
            audit(actor.label(), "register", &row.version, None);
            Json(json!({
                "version": row.version,
                "image": row.image,
                "imageDigest": row.image_digest,
            }))
            .into_response()
        }
        Err(error) => console_error(error),
    }
}

async fn post_pull_version(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Extension(actor): Extension<ConsoleActor>,
    Path(version): Path<String>,
) -> Response {
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    match fleet.pull_release(&version).await {
        Ok(row) => {
            audit(actor.label(), "pull", &row.version, None);
            Json(json!({
                "version": row.version,
                "image": row.image,
                "imageDigest": row.image_digest,
            }))
            .into_response()
        }
        Err(error) => console_error(error),
    }
}

async fn post_deploy(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Extension(actor): Extension<ConsoleActor>,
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
        Ok(row) => {
            // The deployment id is what an operator joins on; the version is shared by
            // every retry of the same cutover.
            audit(actor.label(), "deploy", &row.deployment_id, None);
            (StatusCode::ACCEPTED, Json(deployment_view(&row))).into_response()
        }
        Err(error) => console_error(error),
    }
}

async fn post_shift(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Extension(actor): Extension<ConsoleActor>,
    Path(deployment_id): Path<String>,
) -> Response {
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    match fleet.shift_deployment(&deployment_id).await {
        Ok(row) => {
            audit(actor.label(), "shift", &row.deployment_id, None);
            (StatusCode::ACCEPTED, Json(deployment_view(&row))).into_response()
        }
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
    Extension(actor): Extension<ConsoleActor>,
    Path(deployment_id): Path<String>,
    payload: Result<Json<RollbackBody>, JsonRejection>,
) -> Response {
    // `Option<Json<_>>` would turn an unparseable body into `None` and run the destructive
    // rollback anyway, dropping the operator's reason. Reject the request instead, exactly
    // as the drain handler does.
    let Json(body) = match payload {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    let reason = body.reason;
    match fleet
        .rollback_deployment(&deployment_id, reason.as_deref())
        .await
    {
        Ok(row) => {
            audit(
                actor.label(),
                "rollback",
                &row.deployment_id,
                reason.as_deref(),
            );
            (StatusCode::ACCEPTED, Json(deployment_view(&row))).into_response()
        }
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
    Extension(actor): Extension<ConsoleActor>,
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
        reason: body.reason.clone(),
        deadline: None,
        force: body.force,
    };
    match fleet.drain(request).await {
        Ok(outcome) => {
            audit(
                actor.label(),
                if body.force { "force_drain" } else { "drain" },
                &outcome.instance.instance_id,
                body.reason.as_deref(),
            );
            Json(json!({
                "status": "accepted",
                "instance": instance_view(&outcome.instance),
                "drainDelivered": outcome.drain_delivered,
            }))
            .into_response()
        }
        Err(error) => console_error(error),
    }
}

#[derive(Debug, Deserialize)]
struct PruneBody {
    instance_ids: Vec<String>,
}

async fn post_prune(
    Extension(plane): Extension<Arc<ControlPlane>>,
    Extension(actor): Extension<ConsoleActor>,
    payload: Result<Json<PruneBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Ok(fleet) = plane.fleet() else {
        return unavailable_fleet();
    };
    let target = body.instance_ids.join(",");
    match fleet.prune_instances(&body.instance_ids).await {
        Ok(report) => {
            audit(actor.label(), "prune", &target, None);
            Json(json!({
                "pruned": report.pruned,
                "retained": report.retained,
            }))
            .into_response()
        }
        Err(error) => console_error(error),
    }
}

#[cfg(test)]
mod guard_tests {
    use super::{ConsoleActor, protected};
    use axum::body::Body;
    use axum::http::{HeaderMap, Request, StatusCode};
    use axum::routing::get;
    use axum::{Extension, Json, Router};
    use serde_json::Value;
    use tower::ServiceExt;

    async fn probe(Extension(actor): Extension<ConsoleActor>) -> Json<Value> {
        Json(serde_json::json!({ "actor": actor.label() }))
    }

    fn app(allow: bool) -> Router {
        let routes = Router::new().route("/probe", get(probe));
        protected(routes, move |_headers: HeaderMap| async move {
            allow.then(|| ConsoleActor("ops@example".to_string()))
        })
    }

    async fn call(app: Router) -> (StatusCode, Value) {
        let request = Request::builder()
            .uri("/probe")
            .body(Body::empty())
            .expect("request");
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_rejected_caller_never_reaches_the_handler() {
        let (status, body) = call(app(false)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "admin_required");
    }

    #[tokio::test]
    async fn an_accepted_caller_carries_its_actor_to_the_handler() {
        let (status, body) = call(app(true)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["actor"], "ops@example");
    }
}
