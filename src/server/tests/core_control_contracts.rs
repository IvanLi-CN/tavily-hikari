//! Core/control role and internal-protocol contract tests.
//!
//! These tests need the PostgreSQL-backed control plane, so they follow the repository
//! convention of returning early when `TAVILY_TEST_PG_URL` is unset. CI always provides it.
//! They pin three contracts from `docs/specs/core-control-plane-split`:
//!
//! - usage ingestion absorbs duplicate batches and out-of-order settlements by
//!   `batch_id`/`event_id`, and a rejected batch persists nothing so the core can resend
//!   only the remaining events;
//! - the control role owns `/internal/v1/*` and the SPA/admin surface but never `/mcp` or
//!   `/api/tavily/*`;
//! - the core role owns the data plane but never admin, SPA, scheduler, or control
//!   internal routes.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use hikari_protocol::{
    LeaseScope, LeaseSettlement, PROTOCOL_VERSION, QuotaAmounts, QuotaLeaseRef, RequestEvent,
    UsageBatch, UsageBatchPayload, UsageBatchType, UsageEvent,
};
use serde_json::Value;
use tavily_hikari::{DEFAULT_UPSTREAM, TavilyProxy};
use tower::ServiceExt;

use super::*;

const CONTROL_TOKEN: &str = "r2-t8-core-control-token";

fn pg_configured() -> bool {
    std::env::var("TAVILY_TEST_PG_URL")
        .ok()
        .is_some_and(|url| !url.trim().is_empty())
}

async fn proxy_state(
    temp_dir: &tempfile::TempDir,
    db_name: &str,
    static_dir: Option<PathBuf>,
) -> Arc<AppState> {
    let db_path = temp_dir.path().join(db_name);
    let db_str = db_path.to_string_lossy().to_string();
    if std::env::var_os("CORE_CONTROL_TOKEN").is_none() {
        unsafe { std::env::set_var("CORE_CONTROL_TOKEN", CONTROL_TOKEN) };
    }
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");
    Arc::new(AppState {
        proxy,
        static_dir,
        forward_auth: ForwardAuthConfig::new(None, None, None, None),
        forward_auth_enabled: false,
        builtin_admin: BuiltinAdminAuth::new(false, None, None),
        admin_passkey: AdminPasskeyOptions::disabled(),
        linuxdo_oauth: LinuxDoOAuthOptions::disabled(),
        linuxdo_credit: LinuxDoCreditOptions::disabled(),
        node_id: "core-control-contract".to_string(),
        dev_open_admin: false,
        usage_base: "http://127.0.0.1:58088".to_string(),
        api_key_ip_geo_origin: "https://api.country.is".to_string(),
        dashboard_overview_cache: new_dashboard_overview_cache(),
        remote_attempt_admission: new_remote_attempt_admission(),
    })
}

fn static_dir(temp_dir: &tempfile::TempDir) -> PathBuf {
    let dir = temp_dir.path().join("dist");
    std::fs::create_dir_all(&dir).expect("static dir");
    for name in ["index.html", "admin.html", "console.html", "login.html"] {
        std::fs::write(dir.join(name), format!("<html>{name}</html>")).expect("static file");
    }
    dir
}

async fn status_without_auth(app: &Router, method: Method, path: &str) -> StatusCode {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("accept", "application/json")
        .body(Body::empty())
        .expect("test request");
    app.clone()
        .oneshot(request)
        .await
        .expect("router response")
        .status()
}

async fn status_for(app: &Router, method: Method, path: &str) -> StatusCode {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("accept", "application/json")
        .header("authorization", format!("Bearer {CONTROL_TOKEN}"))
        .body(Body::empty())
        .expect("test request");
    app.clone()
        .oneshot(request)
        .await
        .expect("router response")
        .status()
}

async fn post_json(app: &Router, path: &str, token: Option<&str>, body: &Value) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder
        .body(Body::from(serde_json::to_vec(body).expect("body")))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn request_event(id: &str) -> UsageEvent {
    UsageEvent::RequestEvent(RequestEvent {
        event_id: id.to_string(),
        request_id: Some("req-1".to_string()),
        occurred_at: None,
        token_id: None,
        account_id: None,
        quota_leases: Vec::<QuotaLeaseRef>::new(),
        method: Some("POST".to_string()),
        path: Some("/api/tavily/search".to_string()),
        endpoint: Some("search".to_string()),
        request_kind: Some("api:search".to_string()),
        upstream_operation: None,
        counts_business_quota: None,
        gateway_mode: None,
        experiment_variant: None,
        proxy_session_id: None,
        routing_subject_hash: None,
        outcome: "success".to_string(),
        http_status: Some(200),
        tavily_status: None,
        failure_kind: None,
        credits: Some(1),
        latency_ms: Some(10),
        ttfb_ms: None,
        request_bytes: None,
        response_bytes: None,
        fallback_reason: None,
        operational_class: None,
        remote_addr: None,
        client_ip: None,
        client_ip_source: None,
        client_ip_trusted: None,
        ip_headers: Vec::new(),
        forwarded_headers: Vec::new(),
        dropped_headers: Vec::new(),
        request_body_sha256: None,
        response_body_sha256: None,
        request_body_bytes: None,
        response_body_bytes: None,
        body_state: None,
        body_dropped_reason: None,
        attempts: Vec::new(),
    })
}

fn settlement(id: &str, lease_id: &str, released_credits: i64) -> UsageEvent {
    UsageEvent::LeaseSettlement(LeaseSettlement {
        event_id: id.to_string(),
        lease_id: lease_id.to_string(),
        scope: LeaseScope::User,
        subject_id: "usr-1".to_string(),
        consumed: QuotaAmounts {
            credits: 1,
            raw_requests: 1,
            business_calls: 1,
        },
        released: QuotaAmounts {
            credits: released_credits,
            raw_requests: 0,
            business_calls: 0,
        },
        reason: Some("success".to_string()),
    })
}

fn batch(batch_id: &str, events: Vec<UsageEvent>) -> Value {
    serde_json::to_value(UsageBatch {
        protocol_version: PROTOCOL_VERSION,
        message_id: format!("msg-{batch_id}"),
        sent_at: "2026-12-04T00:00:00Z".to_string(),
        message_type: UsageBatchType::UsageBatch,
        instance_id: "core-1".to_string(),
        payload: UsageBatchPayload {
            batch_id: batch_id.to_string(),
            core_version: "0.3.0".to_string(),
            events,
        },
    })
    .expect("batch json")
}

fn token_env<T>(action: impl FnOnce() -> T) -> T {
    let previous = std::env::var_os("CORE_CONTROL_TOKEN");
    // Rust 2024 marks environment mutation unsafe; the test process is a dedicated shard
    // and the override is restored immediately after the plane captures it.
    unsafe {
        std::env::set_var("CORE_CONTROL_TOKEN", CONTROL_TOKEN);
    }
    let result = action();
    match previous {
        Some(value) => unsafe {
            std::env::set_var("CORE_CONTROL_TOKEN", value);
        },
        None => unsafe {
            std::env::remove_var("CORE_CONTROL_TOKEN");
        },
    }
    result
}

#[tokio::test]
async fn usage_ingest_is_idempotent_for_duplicate_batches_and_out_of_order_settlements() {
    if !pg_configured() {
        return;
    }
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let state = proxy_state(&temp_dir, "ingest.db", None).await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&state.proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);

    // A settlement may arrive before its request event and before the lease is known;
    // ingestion does not require ordering or an existing ledger row.
    let (status, body) = post_json(
        &app,
        "/internal/v1/usage/batch",
        Some(CONTROL_TOKEN),
        &batch(
            "batch-settle-first",
            vec![settlement("evt-settle-first", "lease-not-yet-known", 0)],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    let original = batch(
        "batch-1",
        vec![
            request_event("evt-r1"),
            settlement("evt-s1", "lease-not-yet-known", 4),
        ],
    );
    let (status, body) = post_json(
        &app,
        "/internal/v1/usage/batch",
        Some(CONTROL_TOKEN),
        &original,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["accepted_events"], 2, "{body}");

    // The same batch delivered again is absorbed by `batch_id` and `event_id`.
    let (status, body) = post_json(
        &app,
        "/internal/v1/usage/batch",
        Some(CONTROL_TOKEN),
        &original,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["accepted_events"], 0, "{body}");
    assert_eq!(body["duplicate_events"], 2, "{body}");
    assert_eq!(body["batch_created"], false, "{body}");

    // A permanently invalid event rejects the whole batch, and the rejected event ids stay
    // unconsumed so the core can isolate the bad record and resend the rest.
    let (status, body) = post_json(
        &app,
        "/internal/v1/usage/batch",
        Some(CONTROL_TOKEN),
        &batch(
            "batch-duplicate-ids",
            vec![request_event("evt-duplicate"), request_event("evt-duplicate")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "invalid_payload", "{body}");

    let (status, body) = post_json(
        &app,
        "/internal/v1/usage/batch",
        Some(CONTROL_TOKEN),
        &batch("batch-isolated", vec![request_event("evt-duplicate")]),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["accepted_events"], 1, "{body}");

    // One negative settlement amount rejects the batch without persisting its valid sibling.
    let (status, body) = post_json(
        &app,
        "/internal/v1/usage/batch",
        Some(CONTROL_TOKEN),
        &batch(
            "batch-negative",
            vec![request_event("evt-valid"), settlement("evt-negative", "l-2", -1)],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "invalid_payload", "{body}");

    let (status, body) = post_json(
        &app,
        "/internal/v1/usage/batch",
        Some(CONTROL_TOKEN),
        &batch("batch-valid-only", vec![request_event("evt-valid")]),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["accepted_events"], 1, "{body}");
}

#[tokio::test]
async fn role_surfaces_keep_data_and_control_routes_separated() {
    if !pg_configured() {
        return;
    }
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let static_path = static_dir(&temp_dir);
    let control_state = proxy_state(&temp_dir, "role-control.db", Some(static_path)).await;
    let control = build_app_router(
        control_state,
        Role::Control,
        public_blog_runtime_cors_layer(Vec::new()),
        None,
    );

    // Control never serves the data plane.
    for path in ["/mcp", "/mcp/messages"] {
        assert_eq!(
            status_for(&control, Method::POST, path).await,
            StatusCode::NOT_FOUND,
            "{path} belongs to the core"
        );
    }
    for path in [
        "/api/tavily/search",
        "/api/tavily/extract",
        "/api/tavily/crawl",
        "/api/tavily/map",
        "/api/tavily/research",
    ] {
        assert_eq!(
            status_for(&control, Method::POST, path).await,
            StatusCode::NOT_FOUND,
            "{path} belongs to the core"
        );
    }
    // Control owns the SPA/admin surface and mounts the internal protocol endpoints
    // behind the bearer gate (no header => 401 rather than 404).
    assert_eq!(
        status_for(&control, Method::GET, "/api/jobs").await,
        StatusCode::FORBIDDEN
    );
    // The fleet console is the only browser-facing mutation surface over the registry, so
    // its administrator gate must answer before any handler runs: the internal fleet token
    // this helper sends is not a session and must never unlock a write.
    for (method, path) in [
        (Method::GET, "/api/admin/core"),
        (Method::GET, "/api/admin/core/traffic"),
        (Method::POST, "/api/admin/core/deploy"),
        (Method::POST, "/api/admin/core/instances/prune"),
    ] {
        assert_eq!(
            status_for(&control, method, path).await,
            StatusCode::FORBIDDEN,
            "{path} must require an administrator session"
        );
    }
    assert_eq!(
        status_for(&control, Method::GET, "/").await,
        StatusCode::OK
    );
    for path in ["/internal/v1/register", "/internal/v1/usage/batch"] {
        assert_eq!(
            status_without_auth(&control, Method::POST, path).await,
            StatusCode::UNAUTHORIZED,
            "{path} must be mounted on the control role behind auth"
        );
    }

    let core_state = proxy_state(&temp_dir, "role-core.db", None).await;
    let core = build_app_router(
        core_state,
        Role::Core,
        public_blog_runtime_cors_layer(Vec::new()),
        None,
    );

    // Core never serves admin, SPA, scheduler, or control-internal routes.
    for path in [
        "/api/keys",
        "/api/settings",
        "/api/version",
        "/api/jobs",
        "/api/jobs/trigger",
        "/api/events",
        "/api/user/dashboard",
        "/version.json",
        "/manifest.webmanifest",
        "/",
        "/admin",
        "/console",
    ] {
        assert_eq!(
            status_for(&core, Method::GET, path).await,
            StatusCode::NOT_FOUND,
            "{path} belongs to the control plane"
        );
    }
    for path in [
        "/internal/v1/config",
        "/internal/v1/register",
        "/internal/v1/heartbeat",
        "/internal/v1/quota/lease",
        "/internal/v1/usage/batch",
    ] {
        assert_eq!(
            status_for(&core, Method::POST, path).await,
            StatusCode::NOT_FOUND,
            "{path} must not be exposed by the core role"
        );
    }
    assert_eq!(
        status_for(&core, Method::GET, "/internal/v1/config").await,
        StatusCode::NOT_FOUND
    );
    // The core-owned runtime endpoints are mounted but need an attached runtime.
    assert_eq!(
        status_for(&core, Method::GET, "/internal/v1/meta").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    for path in ["/mcp", "/api/tavily/search"] {
        let (status, _) = post_json(&core, path, None, &serde_json::json!({})).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{path} stays owned by the core data plane"
        );
    }
}
