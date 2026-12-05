//! Internal control-plane HTTP router.
//!
//! Mounted only for the `control` process role. Every route requires
//! `Authorization: Bearer <CORE_CONTROL_TOKEN>`; a missing configuration or credential is
//! a `401`. The router is generic over the host state because it never reads request
//! state: it receives [`ControlPlane`] through an extension layer.

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hikari_protocol::{
    AffinityInvalidate, AffinityObserveEvent, AffinityResolveRequest, AffinityResolveResponse,
    Heartbeat, HeartbeatResponse, HeartbeatType, PROTOCOL_VERSION, QuotaLeaseRequest,
    QuotaLeaseResponse, RegisterRequest, UsageBatch,
};
use serde::Serialize;

use super::{
    ControlError, ControlPlane, affinity, auth::is_authorized, config, fleet, ingest, lease,
};

/// Per-route body limits from the exchange contract.
const CONFIG_BODY_LIMIT_BYTES: usize = 8 * 1024 * 1024;
const USAGE_BODY_LIMIT_BYTES: usize = 4 * 1024 * 1024;
const LEASE_BODY_LIMIT_BYTES: usize = 8 * 1024;
const HEARTBEAT_BODY_LIMIT_BYTES: usize = 64 * 1024;
const AFFINITY_BODY_LIMIT_BYTES: usize = 64 * 1024;
const FLEET_BODY_LIMIT_BYTES: usize = 64 * 1024;
const RETRY_AFTER_SECS: u64 = 5;

/// Builds the `/internal/v1/*` router for the control role.
pub fn router<S>(plane: Arc<ControlPlane>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let config_router = Router::new()
        .route("/internal/v1/config", get(get_config).put(put_config))
        .layer(DefaultBodyLimit::max(CONFIG_BODY_LIMIT_BYTES));
    let usage_router = Router::new()
        .route("/internal/v1/usage/batch", post(post_usage_batch))
        .layer(DefaultBodyLimit::max(USAGE_BODY_LIMIT_BYTES));
    let lease_router = Router::new()
        .route("/internal/v1/quota/lease", post(post_quota_lease))
        .layer(DefaultBodyLimit::max(LEASE_BODY_LIMIT_BYTES));
    let affinity_router = Router::new()
        .route("/internal/v1/affinity/resolve", post(post_affinity_resolve))
        .route("/internal/v1/affinity/observe", post(post_affinity_observe))
        .route(
            "/internal/v1/affinity/invalidate",
            post(post_affinity_invalidate),
        )
        .layer(DefaultBodyLimit::max(AFFINITY_BODY_LIMIT_BYTES));
    let fleet_router = Router::new()
        .route("/internal/v1/fleet/instances", get(fleet_instances))
        .route("/internal/v1/fleet/releases", post(fleet_register_release))
        .route("/internal/v1/fleet/deploy", post(fleet_deploy))
        .route("/internal/v1/fleet/weights", post(fleet_weights))
        .route("/internal/v1/fleet/drain", post(fleet_drain))
        .route("/internal/v1/fleet/retire", post(fleet_retire))
        .route("/internal/v1/fleet/rollback", post(fleet_rollback))
        .route("/internal/v1/fleet/prune", post(fleet_prune))
        .route("/internal/v1/fleet/reconcile", post(fleet_reconcile))
        .layer(DefaultBodyLimit::max(FLEET_BODY_LIMIT_BYTES))
        .layer(middleware::from_fn(require_fleet_token));

    Router::new()
        .route("/internal/v1/register", post(register))
        .route("/internal/v1/heartbeat", post(heartbeat))
        .layer(DefaultBodyLimit::max(HEARTBEAT_BODY_LIMIT_BYTES))
        .merge(config_router)
        .merge(usage_router)
        .merge(lease_router)
        .merge(affinity_router)
        .merge(fleet_router)
        .layer(middleware::from_fn(require_control_token))
        .layer(Extension(plane))
}

async fn effective_instance_state(
    plane: &ControlPlane,
    instance_id: &str,
    fallback: hikari_protocol::DesiredState,
    fallback_deadline: Option<i64>,
) -> Result<(hikari_protocol::DesiredState, Option<i64>), ControlError> {
    let Ok(fleet) = plane.fleet() else {
        return Ok((fallback, fallback_deadline));
    };
    match fleet.instance_state(instance_id).await? {
        Some(state) => Ok(state),
        None => Ok((fallback, fallback_deadline)),
    }
}

async fn require_fleet_token(
    Extension(plane): Extension<Arc<ControlPlane>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let mut headers = HeaderMap::new();
    if let Some(value) = request
        .headers()
        .get("x-hikari-fleet-token")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| header::HeaderValue::from_str(&format!("Bearer {value}")).ok())
    {
        headers.insert(header::AUTHORIZATION, value);
    }
    if !is_authorized(plane.fleet_token(), &headers) {
        return ControlError::unauthorized().into_response();
    }
    next.run(request).await
}

async fn require_control_token(
    Extension(plane): Extension<Arc<ControlPlane>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if !is_authorized(plane.token(), request.headers()) {
        return ControlError::unauthorized().into_response();
    }
    next.run(request).await
}

#[derive(Debug, Serialize)]
struct RegisterResponse {
    protocol_version: u32,
    instance_id: String,
    desired_state: hikari_protocol::DesiredState,
    config_revision: u64,
    affinity_epoch: u64,
    retry_after_secs: u64,
}

async fn register(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<RegisterRequest>, JsonRejection>,
) -> Result<Json<RegisterResponse>, ControlError> {
    let request = parse_json(payload)?;
    if request.protocol_version != PROTOCOL_VERSION {
        return Err(ControlError::incompatible_version(request.protocol_version));
    }
    if !(request.config_schema_min..=request.config_schema_max)
        .contains(&config::CONFIG_SCHEMA_VERSION)
    {
        return Err(ControlError::invalid_payload(format!(
            "core supports config schema {}..={}, control serves {}",
            request.config_schema_min,
            request.config_schema_max,
            config::CONFIG_SCHEMA_VERSION
        )));
    }
    if request.instance_id.trim().is_empty() {
        return Err(ControlError::invalid_payload(
            "instance_id must not be empty",
        ));
    }

    let status = config::status(&plane).await?;
    let (desired_state, _) = effective_instance_state(
        &plane,
        &request.instance_id,
        status.desired_state,
        status.drain_deadline,
    )
    .await?;
    Ok(Json(RegisterResponse {
        protocol_version: PROTOCOL_VERSION,
        instance_id: request.instance_id,
        desired_state,
        config_revision: status.config_revision,
        affinity_epoch: status.affinity_epoch,
        retry_after_secs: RETRY_AFTER_SECS,
    }))
}

async fn heartbeat(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<Heartbeat>, JsonRejection>,
) -> Result<Json<HeartbeatResponse>, ControlError> {
    let heartbeat = parse_json(payload)?;
    if heartbeat.protocol_version != PROTOCOL_VERSION {
        return Err(ControlError::incompatible_version(
            heartbeat.protocol_version,
        ));
    }
    if heartbeat.message_type != HeartbeatType::Heartbeat {
        return Err(ControlError::invalid_payload(
            "envelope type must be heartbeat",
        ));
    }
    if heartbeat.instance_id.trim().is_empty() {
        return Err(ControlError::invalid_payload(
            "instance_id must not be empty",
        ));
    }

    let status = config::status(&plane).await?;
    if let Ok(fleet) = plane.fleet()
        && let Err(error) = fleet.observe_heartbeat(&heartbeat).await
    {
        tracing::warn!(
            component = "control",
            event = "fleet_heartbeat_observe_failed",
            instance_id = %heartbeat.instance_id,
            err = ?error,
            "failed to record core heartbeat counters"
        );
    }
    Ok(Json(HeartbeatResponse {
        protocol_version: PROTOCOL_VERSION,
        desired_state: status.desired_state,
        drain_deadline: status.drain_deadline,
        config_revision: status.config_revision,
        affinity_epoch: status.affinity_epoch,
        retry_after_secs: RETRY_AFTER_SECS,
    }))
}

async fn get_config(
    Extension(plane): Extension<Arc<ControlPlane>>,
    headers: HeaderMap,
) -> Result<Response, ControlError> {
    let stored = config::current(&plane).await?;
    let etag = stored.etag();
    if if_none_match_matches(&headers, &etag) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response
            .headers_mut()
            .insert(header::ETAG, header_value(&etag));
        return Ok(response);
    }
    Ok(snapshot_response(&stored, &etag))
}

async fn put_config(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<hikari_protocol::ConfigSnapshot>, JsonRejection>,
) -> Result<Response, ControlError> {
    let snapshot = parse_json(payload)?;
    let stored = config::publish(&plane, snapshot).await?;
    let etag = stored.etag();
    Ok(snapshot_response(&stored, &etag))
}

async fn post_quota_lease(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<QuotaLeaseRequest>, JsonRejection>,
) -> Result<Json<QuotaLeaseResponse>, ControlError> {
    let request = parse_json(payload)?;
    Ok(Json(lease::grant(&plane, request).await?))
}

async fn post_usage_batch(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<UsageBatch>, JsonRejection>,
) -> Result<(StatusCode, Json<ingest::IngestAck>), ControlError> {
    let batch = parse_json(payload)?;
    let ack = ingest::accept(&plane, batch).await?;
    Ok((StatusCode::ACCEPTED, Json(ack)))
}

async fn post_affinity_resolve(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<AffinityResolveRequest>, JsonRejection>,
) -> Result<Json<AffinityResolveResponse>, ControlError> {
    let request = parse_json(payload)?;
    Ok(Json(affinity::resolve(&plane, request).await?))
}

async fn post_affinity_observe(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<AffinityObserveEvent>, JsonRejection>,
) -> Result<(StatusCode, Json<affinity::ObserveAck>), ControlError> {
    let event = parse_json(payload)?;
    let ack = affinity::observe(&plane, event).await?;
    Ok((StatusCode::ACCEPTED, Json(ack)))
}

async fn post_affinity_invalidate(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<AffinityInvalidate>, JsonRejection>,
) -> Result<Json<affinity::InvalidateAck>, ControlError> {
    let request = parse_json(payload)?;
    Ok(Json(affinity::invalidate(&plane, request).await?))
}

fn parse_json<T>(payload: Result<Json<T>, JsonRejection>) -> Result<T, ControlError> {
    payload
        .map(|Json(value)| value)
        .map_err(|rejection| ControlError::invalid_payload(rejection.body_text()))
}

#[derive(Debug, Serialize)]
struct InstancesResponse {
    instances: Vec<fleet::InstanceRow>,
}

#[derive(Debug, Serialize)]
struct ReleaseResponse {
    release: fleet::ReleaseRow,
}

async fn fleet_instances(
    Extension(plane): Extension<Arc<ControlPlane>>,
) -> Result<Json<InstancesResponse>, ControlError> {
    let instances = plane.fleet()?.list_instances().await?;
    Ok(Json(InstancesResponse { instances }))
}

async fn fleet_register_release(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<fleet::ReleaseRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ReleaseResponse>), ControlError> {
    let release = plane
        .fleet()?
        .register_release(parse_json(payload)?)
        .await?;
    Ok((StatusCode::CREATED, Json(ReleaseResponse { release })))
}

async fn fleet_deploy(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<fleet::DeployRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<InstancesResponse>), ControlError> {
    let instances = plane.fleet()?.deploy(parse_json(payload)?).await?;
    Ok((StatusCode::CREATED, Json(InstancesResponse { instances })))
}

async fn fleet_weights(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<fleet::WeightsRequest>, JsonRejection>,
) -> Result<Json<InstancesResponse>, ControlError> {
    let instances = plane.fleet()?.set_weights(parse_json(payload)?).await?;
    Ok(Json(InstancesResponse { instances }))
}

async fn fleet_drain(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<fleet::DrainRequest>, JsonRejection>,
) -> Result<Json<fleet::DrainOutcome>, ControlError> {
    let outcome = plane.fleet()?.drain(parse_json(payload)?).await?;
    Ok(Json(outcome))
}

async fn fleet_retire(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<fleet::RetireRequest>, JsonRejection>,
) -> Result<Json<fleet::InstanceRow>, ControlError> {
    let instance = plane.fleet()?.retire(parse_json(payload)?).await?;
    Ok(Json(instance))
}

async fn fleet_rollback(
    Extension(plane): Extension<Arc<ControlPlane>>,
    payload: Result<Json<fleet::RollbackRequest>, JsonRejection>,
) -> Result<Json<InstancesResponse>, ControlError> {
    let instances = plane.fleet()?.rollback(parse_json(payload)?).await?;
    Ok(Json(InstancesResponse { instances }))
}

async fn fleet_prune(
    Extension(plane): Extension<Arc<ControlPlane>>,
) -> Result<Json<fleet::PruneReport>, ControlError> {
    Ok(Json(plane.fleet()?.prune().await?))
}

async fn fleet_reconcile(
    Extension(plane): Extension<Arc<ControlPlane>>,
) -> Result<Json<fleet::ReconcileReport>, ControlError> {
    Ok(Json(plane.fleet()?.reconcile().await?))
}

fn snapshot_response(stored: &config::StoredConfig, etag: &str) -> Response {
    let mut response = Json(stored.snapshot.clone()).into_response();
    let headers = response.headers_mut();
    headers.insert(header::ETAG, header_value(etag));
    headers.insert(
        "x-hikari-config-revision",
        header_value(&stored.revision.to_string()),
    );
    headers.insert(
        "x-hikari-protocol-version",
        header_value(&PROTOCOL_VERSION.to_string()),
    );
    response
}

fn header_value(raw: &str) -> HeaderValue {
    HeaderValue::from_str(raw).unwrap_or_else(|_| HeaderValue::from_static("\"\""))
}

fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(value) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    value.split(',').map(str::trim).any(|candidate| {
        let candidate = candidate.strip_prefix("W/").unwrap_or(candidate);
        candidate == "*" || candidate == etag
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    fn plane(token: Option<&str>) -> Arc<ControlPlane> {
        Arc::new(ControlPlane::for_tests(token))
    }

    async fn status_for(
        app: &Router,
        method: Method,
        path: &str,
        auth: Option<&str>,
    ) -> StatusCode {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = auth {
            builder = builder
                .header("authorization", format!("Bearer {token}"))
                .header("x-hikari-fleet-token", token);
        }
        let request = builder.body(Body::empty()).expect("test request");
        app.clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status()
    }

    #[tokio::test]
    async fn missing_token_is_rejected_on_every_internal_route() {
        let app: Router = router(plane(Some("s3cret")));
        for (method, path) in [
            (Method::POST, "/internal/v1/register"),
            (Method::POST, "/internal/v1/heartbeat"),
            (Method::GET, "/internal/v1/config"),
            (Method::PUT, "/internal/v1/config"),
            (Method::POST, "/internal/v1/quota/lease"),
            (Method::POST, "/internal/v1/usage/batch"),
            (Method::POST, "/internal/v1/affinity/resolve"),
            (Method::POST, "/internal/v1/affinity/observe"),
            (Method::POST, "/internal/v1/affinity/invalidate"),
            (Method::GET, "/internal/v1/fleet/instances"),
            (Method::POST, "/internal/v1/fleet/releases"),
            (Method::POST, "/internal/v1/fleet/deploy"),
            (Method::POST, "/internal/v1/fleet/weights"),
            (Method::POST, "/internal/v1/fleet/drain"),
            (Method::POST, "/internal/v1/fleet/rollback"),
            (Method::POST, "/internal/v1/fleet/prune"),
            (Method::POST, "/internal/v1/fleet/reconcile"),
        ] {
            assert_eq!(
                status_for(&app, method.clone(), path, None).await,
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn wrong_token_is_rejected() {
        let app: Router = router(plane(Some("s3cret")));
        assert_eq!(
            status_for(&app, Method::GET, "/internal/v1/config", Some("nope")).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn unconfigured_token_rejects_even_a_matching_header() {
        let app: Router = router(plane(None));
        assert_eq!(
            status_for(&app, Method::GET, "/internal/v1/config", Some("")).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn authorized_request_without_storage_reports_unavailable() {
        let app: Router = router(plane(Some("s3cret")));
        assert_eq!(
            status_for(&app, Method::GET, "/internal/v1/config", Some("s3cret")).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn fleet_routes_report_unavailable_without_placement() {
        let app: Router = router(plane(Some("s3cret")));
        for (method, path) in [
            (Method::GET, "/internal/v1/fleet/instances"),
            (Method::POST, "/internal/v1/fleet/reconcile"),
            (Method::POST, "/internal/v1/fleet/prune"),
        ] {
            assert_eq!(
                status_for(&app, method.clone(), path, Some("s3cret")).await,
                StatusCode::SERVICE_UNAVAILABLE,
                "{method} {path}"
            );
        }
    }

    async fn post_json(app: &Router, path: &str, body: &str) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("authorization", "Bearer s3cret")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("test request");
        let response = app.clone().oneshot(request).await.expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("response body");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn affinity_observe_rejects_unknown_binding_kind() {
        let app: Router = router(plane(Some("s3cret")));
        let (status, body) = post_json(
            &app,
            "/internal/v1/affinity/observe",
            r#"{
                "event_id": "evt-1",
                "binding_kind": "forward_proxy",
                "subject_hash": "sha256:abc",
                "key_id": "key-1",
                "observed_at": "2026-12-04T00:00:00Z"
            }"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_payload");
    }

    #[tokio::test]
    async fn affinity_invalidate_rejects_zero_revision_before_storage() {
        let app: Router = router(plane(Some("s3cret")));
        let (status, body) = post_json(
            &app,
            "/internal/v1/affinity/invalidate",
            r#"{ "protocol_version": 1, "revision": 0, "bindings": [] }"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_payload");
    }
}
