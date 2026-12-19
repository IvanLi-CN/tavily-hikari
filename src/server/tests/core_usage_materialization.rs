//! Usage-spool materialization contract tests.
//!
//! These tests need PostgreSQL and follow the repository convention of returning early
//! when `TAVILY_TEST_PG_URL` is unset. They pin the projection contract from
//! `docs/specs/core-control-plane-split/contracts/exchange-v1.md`: a `request_event`
//! becomes a token log plus one request log per attempt, key-health and affinity events
//! update the existing business tables, settlements hit the authoritative ledger, and a
//! replayed `event_id` never writes twice.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use hikari_protocol::{
    AffinityObserveEvent, KeyHealthEvent, LeaseScope, LeaseSettlement, PROTOCOL_VERSION,
    QuotaAmounts, RequestAttempt, RequestEvent, UsageBatch, UsageBatchPayload, UsageBatchType,
    UsageEvent,
};
use serde_json::Value;
use sqlx::PgPool;
use tavily_hikari::{DEFAULT_UPSTREAM, TavilyProxy};
use tower::ServiceExt;


const CONTROL_TOKEN: &str = "r2-t11f-materializer-token";

fn pg_configured() -> bool {
    std::env::var("TAVILY_TEST_PG_URL")
        .ok()
        .is_some_and(|url| !url.trim().is_empty())
}

async fn materializer_pool() -> PgPool {
    let url = std::env::var("TAVILY_TEST_PG_URL").expect("TAVILY_TEST_PG_URL");
    let url = tavily_hikari::with_test_search_path(
        &tavily_hikari::test_database_url_with_isolation(&url),
    );
    PgPool::connect(&url)
        .await
        .expect("connect materializer test pool")
}

async fn materializer_proxy() -> (TavilyProxy, tempfile::TempDir) {
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let db_path = temp_dir.path().join("materializer.db");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");
    (proxy, temp_dir)
}

fn token_env<T>(action: impl FnOnce() -> T) -> T {
    let previous = std::env::var_os("CORE_CONTROL_TOKEN");
    // Rust 2024 marks environment mutation unsafe; the test process is a dedicated shard.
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

async fn post_batch(app: &Router, batch: &Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/usage/batch")
        .header("content-type", "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {CONTROL_TOKEN}"))
        .body(Body::from(serde_json::to_vec(batch).expect("body")))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn control_request(
    app: &Router,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {CONTROL_TOKEN}"));
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(body).expect("control body"))
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn seed_account_user(pool: &PgPool, user_id: &str, now: i64, daily: i64, monthly: i64) {
    sqlx::query(
        "INSERT INTO core.users (id, active, created_at, updated_at) \
         VALUES ($1, 1, $2, $2)",
    )
    .bind(user_id)
    .bind(now)
    .execute(pool)
    .await
    .expect("seed user");
    sqlx::query(
        "INSERT INTO core.account_quota_limits \
         (user_id, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit, \
          inherits_defaults, created_at, updated_at) \
         VALUES ($1, 1000000, $2, $3, 0, $4, $4)",
    )
    .bind(user_id)
    .bind(daily)
    .bind(monthly)
    .bind(now)
    .execute(pool)
    .await
    .expect("seed account quota limits");
}

async fn seed_granted_lease(
    pool: &PgPool,
    lease_id: &str,
    user_id: &str,
    month_start: i64,
    now: i64,
    credits: i64,
) {
    sqlx::query(
        "INSERT INTO control.core_quota_leases \
         (lease_id, request_id, instance_id, scope, subject_id, snapshot_revision, \
          window_start, window_end, granted_credits, granted_raw_requests, \
          granted_business_calls, expires_at, created_at, updated_at) \
         VALUES ($1, $2, 'core-1', 'user', $3, 1, $4, $5, $6, 0, 0, $7, $8, $8)",
    )
    .bind(lease_id)
    .bind(format!("req-{lease_id}"))
    .bind(user_id)
    .bind(month_start)
    .bind(month_start + 32 * 24 * 60 * 60)
    .bind(credits)
    .bind(now + 600)
    .bind(now)
    .execute(pool)
    .await
    .expect("seed granted lease");
}

fn settlement_event(
    event_id: &str,
    lease_id: &str,
    user_id: &str,
    consumed_credits: i64,
    released_credits: i64,
) -> UsageEvent {
    UsageEvent::LeaseSettlement(LeaseSettlement {
        event_id: event_id.to_string(),
        lease_id: lease_id.to_string(),
        scope: LeaseScope::User,
        subject_id: user_id.to_string(),
        consumed: QuotaAmounts {
            credits: consumed_credits,
            raw_requests: 0,
            business_calls: 0,
        },
        released: QuotaAmounts {
            credits: released_credits,
            raw_requests: 0,
            business_calls: 0,
        },
        reason: Some("request_charge".to_string()),
    })
}

fn lease_request(
    request_id: &str,
    user_id: &str,
    snapshot_revision: u64,
    month_start: i64,
    credits: i64,
) -> Value {
    serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": request_id,
        "instance_id": "core-2",
        "snapshot_revision": snapshot_revision,
        "window": {
            "month_start": month_start,
            "month_end": month_start + 32 * 24 * 60 * 60,
        },
        "subjects": {
            "user": {
                "id": user_id,
                "mode": "limited",
                "requested": {
                    "credits": credits,
                    "raw_requests": 0,
                    "business_calls": 0,
                }
            }
        },
        "request_kind": "api:search",
        "reason": "preflight",
    })
}

async fn assert_account_usage(pool: &PgPool, user_id: &str, expected: i64) {
    let day: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::bigint FROM core.account_usage_buckets \
         WHERE user_id = $1 AND granularity = 'day'",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("day usage");
    let month: i64 = sqlx::query_scalar(
        "SELECT COALESCE(month_count, 0)::bigint FROM core.account_monthly_quota \
         WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("month usage");
    assert_eq!(day, expected, "day usage for {user_id}");
    assert_eq!(month, expected, "month usage for {user_id}");
}

fn local_month_start_utc_ts(now: chrono::DateTime<chrono::Local>) -> i64 {
    use chrono::{Datelike, TimeZone};
    let first = chrono::NaiveDate::from_ymd_opt(now.year(), now.month(), 1)
        .expect("valid month")
        .and_hms_opt(0, 0, 0)
        .expect("valid midnight");
    match chrono::Local.from_local_datetime(&first) {
        chrono::LocalResult::Single(value) => value.with_timezone(&chrono::Utc).timestamp(),
        chrono::LocalResult::Ambiguous(value, _) => value.with_timezone(&chrono::Utc).timestamp(),
        chrono::LocalResult::None => now.timestamp(),
    }
}

fn envelope(batch_id: &str, events: Vec<UsageEvent>) -> Value {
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

fn attempt(key_id: &str) -> RequestAttempt {
    RequestAttempt {
        attempt_index: 0,
        key_id: key_id.to_string(),
        status: Some(200),
        tavily_status: None,
        outcome: "success".to_string(),
        failure_kind: None,
        latency_ms: Some(12),
    }
}

fn request_event(id: &str, token_id: Option<&str>, attempts: Vec<RequestAttempt>) -> RequestEvent {
    RequestEvent {
        event_id: id.to_string(),
        request_id: None,
        occurred_at: Some("2026-12-04T00:00:00Z".to_string()),
        token_id: token_id.map(str::to_string),
        account_id: None,
        quota_leases: Vec::new(),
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
        latency_ms: Some(12),
        ttfb_ms: None,
        request_bytes: Some(10),
        response_bytes: Some(20),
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
        attempts,
    }
}

fn token_event(id: &str, token_id: &str) -> RequestEvent {
    RequestEvent {
        attempts: Vec::new(),
        request_kind: Some("mcp:tools-list".to_string()),
        path: Some("/mcp".to_string()),
        ..request_event(id, Some(token_id), Vec::new())
    }
}

async fn seed_token(pool: &PgPool, token_id: &str) {
    sqlx::query(
        "INSERT INTO core.auth_tokens (id, secret, enabled, created_at) \
         VALUES ($1, $2, 1, $3) ON CONFLICT (id) DO NOTHING",
    )
    .bind(token_id)
    .bind(format!("secret-{token_id}"))
    .bind(1_800_000_000_i64)
    .execute(pool)
    .await
    .expect("seed token");
}

async fn seed_key(pool: &PgPool, key_id: &str) {
    sqlx::query(
        "INSERT INTO core.api_keys (id, api_key, status, created_at, last_used_at) \
         VALUES ($1, $2, 'active', $3, $3) ON CONFLICT (id) DO NOTHING",
    )
    .bind(key_id)
    .bind(format!("sk-{key_id}"))
    .bind(1_800_000_000_i64)
    .execute(pool)
    .await
    .expect("seed key");
}

async fn count(pool: &PgPool, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .expect("count rows")
}

#[tokio::test]
async fn request_events_materialize_token_and_request_logs_idempotently() {
    if !pg_configured() {
        return;
    }
    let (proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let token_id = format!("tok-mat-{}", uuid::Uuid::new_v4().simple());
    seed_token(&pool, &token_id).await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);

    let events = vec![
        UsageEvent::RequestEvent(request_event(
            &format!("evt-attempt-{}", uuid::Uuid::new_v4().simple()),
            Some(&token_id),
            vec![attempt("key-mat-attempt")],
        )),
        UsageEvent::RequestEvent(token_event(
            &format!("evt-token-{}", uuid::Uuid::new_v4().simple()),
            &token_id,
        )),
    ];
    let batch_id = format!("batch-mat-{}", uuid::Uuid::new_v4().simple());
    let batch = envelope(&batch_id, events.clone());

    let (status, body) = post_batch(&app, &batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["accepted_events"], 2, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");
    let created_event_count: i32 =
        sqlx::query_scalar("SELECT event_count FROM control.core_usage_batches WHERE batch_id = $1")
            .bind(&batch_id)
            .fetch_one(&pool)
            .await
            .expect("created batch row");
    assert_eq!(
        created_event_count, 2,
        "the batch owes one projection per accepted event"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM observability.request_logs WHERE auth_token_id = $1",
            &token_id,
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM core.auth_token_logs WHERE token_id = $1",
            &token_id,
        )
        .await,
        1
    );

    let (status, body) = post_batch(&app, &batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["accepted_events"], 0, "{body}");
    assert_eq!(body["duplicate_events"], 2, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");
    let redelivered_event_count: i32 =
        sqlx::query_scalar("SELECT event_count FROM control.core_usage_batches WHERE batch_id = $1")
            .bind(&batch_id)
            .fetch_one(&pool)
            .await
            .expect("redelivered batch row");
    assert_eq!(
        redelivered_event_count, 2,
        "a redelivery must not rewrite the accepted count"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM observability.request_logs WHERE auth_token_id = $1",
            &token_id,
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM core.auth_token_logs WHERE token_id = $1",
            &token_id,
        )
        .await,
        1
    );

    // A retry sends a fresh batch id with the same events. None of them insert under it, so
    // the batch must declare zero accepted events: the pending gauge sums
    // `event_count - materialized_count`, and a payload count left on this empty batch would
    // read as permanently unmaterialized work until it left the 24h window.
    let retry_id = format!("batch-retry-{}", uuid::Uuid::new_v4().simple());
    let (status, body) = post_batch(&app, &envelope(&retry_id, events)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["accepted_events"], 0, "{body}");
    assert_eq!(body["duplicate_events"], 2, "{body}");
    let retry_event_count: i32 =
        sqlx::query_scalar("SELECT event_count FROM control.core_usage_batches WHERE batch_id = $1")
            .bind(&retry_id)
            .fetch_one(&pool)
            .await
            .expect("retry batch row");
    assert_eq!(
        retry_event_count, 0,
        "a batch that accepted no events owes no projections"
    );
}

#[tokio::test]
async fn request_and_rebalance_events_feed_observability_derived_tables() {
    if !pg_configured() {
        return;
    }
    let (proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let now = chrono::Utc::now().timestamp();
    let bucket_start = now - now.rem_euclid(300);
    let first_ts = bucket_start + 30;
    let audit_ts = bucket_start + 90;
    let event_time = |ts: i64| {
        chrono::DateTime::from_timestamp(ts, 0)
            .expect("timestamp")
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    let user_id = format!("usr-obs-{}", uuid::Uuid::new_v4().simple());
    let token_id = format!("tok-obs-{}", uuid::Uuid::new_v4().simple());
    let key_id = format!("key-obs-{}", uuid::Uuid::new_v4().simple());
    seed_account_user(&pool, &user_id, now - 3600, 1000, 1000).await;
    seed_token(&pool, &token_id).await;
    seed_key(&pool, &key_id).await;
    sqlx::query(
        "INSERT INTO core.user_token_bindings (user_id, token_id, created_at, updated_at) \
         VALUES ($1, $2, $3, $3)",
    )
    .bind(&user_id)
    .bind(&token_id)
    .bind(now - 3600)
    .execute(&pool)
    .await
    .expect("bind token to user");
    sqlx::query("UPDATE core.api_keys SET last_used_at = 1 WHERE id = $1")
        .bind(&key_id)
        .execute(&pool)
        .await
        .expect("age key last_used_at");
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);

    let mut request = request_event(
        &format!("evt-obs-{}", uuid::Uuid::new_v4().simple()),
        Some(&token_id),
        vec![attempt(&key_id)],
    );
    request.occurred_at = Some(event_time(first_ts));
    request.credits = Some(2);
    request.upstream_operation = Some("http_search".to_string());
    request.counts_business_quota = Some(true);
    let (status, body) = post_batch(
        &app,
        &envelope(
            &format!("batch-obs-{}", uuid::Uuid::new_v4().simple()),
            vec![UsageEvent::RequestEvent(request)],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");

    let row = sqlx::query_as::<_, (Option<String>, Option<i64>, i64, Option<String>, i64)>(
        "SELECT upstream_operation, business_credits, counts_business_quota, \
                request_user_id, created_at \
         FROM observability.request_logs WHERE auth_token_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(&token_id)
    .fetch_one(&pool)
    .await
    .expect("materialized request log");
    assert_eq!(row.0.as_deref(), Some("http_search"));
    assert_eq!(row.1, Some(2));
    assert_eq!(row.2, 1);
    assert_eq!(row.3.as_deref(), Some(user_id.as_str()));
    assert_eq!(row.4, first_ts);
    let last_used_at: Option<i64> =
        sqlx::query_scalar("SELECT last_used_at FROM core.api_keys WHERE id = $1")
            .bind(&key_id)
            .fetch_one(&pool)
            .await
            .expect("key last_used_at");
    assert_eq!(last_used_at, Some(first_ts));

    proxy
        .flush_request_stats_writes_for_test()
        .await
        .expect("flush request rollups");
    let rollup_credits: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(local_estimated_credits), 0)::bigint \
         FROM observability.dashboard_request_rollup_buckets WHERE bucket_secs = 86400",
    )
    .fetch_one(&pool)
    .await
    .expect("dashboard credit rollup");
    assert_eq!(rollup_credits, 2);

    // The account rollup behind the admin `积分` ranking and the dashboard credit charts
    // must receive the same charge from the materializer, once, in every bucket kind.
    let account_rollup: Vec<(String, i64)> = sqlx::query_as(
        "SELECT bucket_kind, SUM(value)::bigint \
         FROM core.account_usage_rollup_buckets \
         WHERE user_id = $1 AND metric_kind = 'business_credits' \
         GROUP BY bucket_kind ORDER BY bucket_kind",
    )
    .bind(&user_id)
    .fetch_all(&pool)
    .await
    .expect("account credit rollup");
    assert_eq!(
        account_rollup,
        vec![
            ("day".to_string(), 2),
            ("five_minute".to_string(), 2),
            ("hour".to_string(), 2),
            ("month".to_string(), 2),
            ("utc_day".to_string(), 2),
        ],
        "a projected charge must land in every account credit bucket exactly once"
    );

    let mut audit = request_event(
        &format!("evt-obs-audit-{}", uuid::Uuid::new_v4().simple()),
        Some(&token_id),
        Vec::new(),
    );
    audit.occurred_at = Some(event_time(audit_ts));
    audit.operational_class = Some("rebalance_audit".to_string());
    audit.path = Some("/mcp".to_string());
    audit.request_kind = Some("mcp:ping".to_string());
    audit.outcome = "success".to_string();
    let (status, body) = post_batch(
        &app,
        &envelope(
            &format!("batch-obs-audit-{}", uuid::Uuid::new_v4().simple()),
            vec![UsageEvent::RequestEvent(audit)],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let (success, failure): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(success_count), 0)::bigint, \
                    COALESCE(SUM(failure_count), 0)::bigint \
             FROM observability.server_pressure_buckets \
             WHERE bucket_kind = 'five_minute' AND bucket_start = $1",
        )
        .bind(bucket_start)
        .fetch_one(&pool)
        .await
        .expect("pressure bucket");
        if success >= 2 && failure == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pressure bridge did not materialize both events: success={success} failure={failure}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn core_spool_events_materialize_through_the_control_router() {
    if !pg_configured() {
        return;
    }
    let (control_proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let token_id = format!("tok-core-{}", uuid::Uuid::new_v4().simple());
    seed_token(&pool, &token_id).await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&control_proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);

    // A core-role shell without a store: both terminal calls must spool.
    let core_dir = tempfile::tempdir().expect("core state dir");
    let runtime = tavily_hikari::core::CoreRuntime::open(
        tavily_hikari::core::CoreRuntimeConfig::offline(
            core_dir.path().to_path_buf(),
            "core-materializer-test",
        ),
    )
    .expect("open offline core runtime");
    let core_proxy = TavilyProxy::for_core(
        DEFAULT_UPSTREAM,
        tavily_hikari::TavilyProxyOptions::from_database_path("unused.db"),
        runtime.clone(),
    )
    .await
    .expect("assemble the core shell");
    core_proxy
        .record_token_attempt(
            &token_id,
            &Method::POST,
            "/api/tavily/search",
            None,
            Some(200),
            None,
            true,
            "success",
            None,
        )
        .await
        .expect("core token attempt");
    core_proxy
        .record_local_request_log_without_key(
            Some(&token_id),
            &Method::POST,
            "/mcp",
            None,
            StatusCode::OK,
            None,
            b"{}",
            b"{}",
            "success",
            None,
            &[],
            &[],
            None,
        )
        .await
        .expect("core local request log");

    let records = runtime.spool().next_batch(10, 1_000_000).expect("batch");
    assert_eq!(records.len(), 2, "one attempt event and one token event");
    let events = records.into_iter().map(|record| record.event).collect();
    let (status, body) = post_batch(
        &app,
        &envelope(
            &format!("batch-core-{}", uuid::Uuid::new_v4().simple()),
            events,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM observability.request_logs WHERE auth_token_id = $1",
            &token_id,
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM core.auth_token_logs WHERE token_id = $1",
            &token_id,
        )
        .await,
        1
    );
}

#[tokio::test]
async fn lease_settlement_applies_once_and_stays_pending_without_a_lease() {
    if !pg_configured() {
        return;
    }
    let (proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);
    let lease_id = format!("lease-mat-{}", uuid::Uuid::new_v4().simple());
    let subject_id = format!("usr-mat-{}", uuid::Uuid::new_v4().simple());
    let now = 1_800_000_000_i64;
    seed_account_user(&pool, &subject_id, now, 100, 100).await;
    sqlx::query(
        "INSERT INTO control.core_quota_leases \
         (lease_id, request_id, instance_id, scope, subject_id, snapshot_revision, \
          window_start, window_end, granted_credits, granted_raw_requests, \
          granted_business_calls, expires_at, created_at, updated_at) \
         VALUES ($1, $2, 'core-1', 'user', $3, 1, $4, $5, 5, 5, 5, $6, $7, $7)",
    )
    .bind(&lease_id)
    .bind(format!("req-{lease_id}"))
    .bind(&subject_id)
    .bind(now - 60)
    .bind(now + 3600)
    .bind(now + 3600)
    .bind(now)
    .execute(&pool)
    .await
    .expect("seed lease");

    let settlement = |event_id: &str, lease: &str| {
        UsageEvent::LeaseSettlement(LeaseSettlement {
            event_id: event_id.to_string(),
            lease_id: lease.to_string(),
            scope: LeaseScope::User,
            subject_id: subject_id.clone(),
            consumed: QuotaAmounts {
                credits: 2,
                raw_requests: 1,
                business_calls: 1,
            },
            released: QuotaAmounts {
                credits: 1,
                raw_requests: 0,
                business_calls: 0,
            },
            reason: Some("success".to_string()),
        })
    };
    let event_id = format!("evt-settle-{}", uuid::Uuid::new_v4().simple());
    let batch = envelope(
        &format!("batch-settle-{}", uuid::Uuid::new_v4().simple()),
        vec![settlement(&event_id, &lease_id)],
    );
    let (status, body) = post_batch(&app, &batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");
    let ledger = sqlx::query_as::<_, (i64, i64)>(
        "SELECT consumed_credits, released_credits FROM control.core_quota_leases \
         WHERE lease_id = $1",
    )
    .bind(&lease_id)
    .fetch_one(&pool)
    .await
    .expect("ledger row");
    assert_eq!(ledger, (2, 1));

    let usage: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::bigint FROM core.account_usage_buckets \
         WHERE user_id = $1 AND granularity = 'day'",
    )
    .bind(&subject_id)
    .fetch_one(&pool)
    .await
    .expect("day usage");
    assert_eq!(usage, 2, "the settlement credits reach quota usage once");

    let (status, body) = post_batch(&app, &batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let ledger = sqlx::query_as::<_, (i64, i64)>(
        "SELECT consumed_credits, released_credits FROM control.core_quota_leases \
         WHERE lease_id = $1",
    )
    .bind(&lease_id)
    .fetch_one(&pool)
    .await
    .expect("ledger row");
    assert_eq!(ledger, (2, 1));
    let replayed_usage: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::bigint FROM core.account_usage_buckets \
         WHERE user_id = $1 AND granularity = 'day'",
    )
    .bind(&subject_id)
    .fetch_one(&pool)
    .await
    .expect("replayed day usage");
    assert_eq!(replayed_usage, 2, "a replayed settlement must not double-charge");

    // A settlement for an unknown lease stays pending instead of being dropped.
    let missing = envelope(
        &format!("batch-missing-{}", uuid::Uuid::new_v4().simple()),
        vec![settlement(
            &format!("evt-missing-{}", uuid::Uuid::new_v4().simple()),
            "lease-not-yet-known",
        )],
    );
    let (status, body) = post_batch(&app, &missing).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["materialization"], "partial", "{body}");
}

#[tokio::test]
async fn lease_settlement_credits_and_released_capacity_reach_availability() {
    if !pg_configured() {
        return;
    }
    let (proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);
    let now = chrono::Utc::now().timestamp();
    let month_start = local_month_start_utc_ts(chrono::Local::now());
    let (status, snapshot) = control_request(&app, Method::GET, "/internal/v1/config", None).await;
    assert_eq!(status, StatusCode::OK, "{snapshot}");
    let revision = snapshot["revision"].as_u64().expect("snapshot revision");

    // 100 granted, 50 reserved, 10 actual: the unused 40 leaves this core's local
    // capacity and is grantable exactly once to another core.
    let partial_user = format!("usr-part-{}", uuid::Uuid::new_v4().simple());
    seed_account_user(&pool, &partial_user, now, 100, 100).await;
    let partial_lease = format!("lease-part-{}", uuid::Uuid::new_v4().simple());
    seed_granted_lease(&pool, &partial_lease, &partial_user, month_start, now, 100).await;
    let partial_batch = envelope(
        &format!("batch-part-{}", uuid::Uuid::new_v4().simple()),
        vec![settlement_event(
            &format!("evt-part-{}", uuid::Uuid::new_v4().simple()),
            &partial_lease,
            &partial_user,
            10,
            40,
        )],
    );
    let (status, body) = post_batch(&app, &partial_batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");
    assert_account_usage(&pool, &partial_user, 10).await;

    let (status, body) = control_request(
        &app,
        Method::POST,
        "/internal/v1/quota/lease",
        Some(&lease_request(
            &format!("req-part-denied-{}", uuid::Uuid::new_v4().simple()),
            &partial_user,
            revision,
            month_start,
            41,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["code"], "quota_exhausted", "{body}");
    let (status, body) = control_request(
        &app,
        Method::POST,
        "/internal/v1/quota/lease",
        Some(&lease_request(
            &format!("req-part-granted-{}", uuid::Uuid::new_v4().simple()),
            &partial_user,
            revision,
            month_start,
            40,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["decision"], "granted", "{body}");

    // 100 granted, 40 consumed, 60 released: availability is the unconsumed 60.
    let full_user = format!("usr-full-{}", uuid::Uuid::new_v4().simple());
    seed_account_user(&pool, &full_user, now, 100, 100).await;
    let full_lease = format!("lease-full-{}", uuid::Uuid::new_v4().simple());
    seed_granted_lease(&pool, &full_lease, &full_user, month_start, now, 100).await;
    let full_batch = envelope(
        &format!("batch-full-{}", uuid::Uuid::new_v4().simple()),
        vec![settlement_event(
            &format!("evt-full-{}", uuid::Uuid::new_v4().simple()),
            &full_lease,
            &full_user,
            40,
            60,
        )],
    );
    let (status, body) = post_batch(&app, &full_batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");
    assert_account_usage(&pool, &full_user, 40).await;

    let (status, body) = control_request(
        &app,
        Method::POST,
        "/internal/v1/quota/lease",
        Some(&lease_request(
            &format!("req-full-denied-{}", uuid::Uuid::new_v4().simple()),
            &full_user,
            revision,
            month_start,
            61,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    let (status, body) = control_request(
        &app,
        Method::POST,
        "/internal/v1/quota/lease",
        Some(&lease_request(
            &format!("req-full-granted-{}", uuid::Uuid::new_v4().simple()),
            &full_user,
            revision,
            month_start,
            60,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["decision"], "granted", "{body}");

    // Replaying the settlement must not apply its credits twice.
    let (status, body) = post_batch(&app, &full_batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_account_usage(&pool, &full_user, 40).await;
}

#[tokio::test]
async fn key_health_events_update_status_backoff_and_quarantine() {
    if !pg_configured() {
        return;
    }
    let (proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let key_id = format!("key-health-{}", uuid::Uuid::new_v4().simple());
    seed_key(&pool, &key_id).await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);
    let now = 1_800_000_000_i64;

    let health = |id: &str, outcome: &str, scope: Option<&str>| {
        UsageEvent::KeyHealth(KeyHealthEvent {
            event_id: id.to_string(),
            key_id: key_id.clone(),
            scope: scope.map(str::to_string),
            outcome: outcome.to_string(),
            cooldown_until: Some(now + 60),
            retry_after_secs: Some(60),
            source_request_id: None,
        })
    };

    let exhausted = envelope(
        &format!("batch-health-{}", uuid::Uuid::new_v4().simple()),
        vec![health(
            &format!("evt-exhausted-{}", uuid::Uuid::new_v4().simple()),
            "marked_exhausted",
            Some("quota"),
        )],
    );
    let (status, body) = post_batch(&app, &exhausted).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let status_value: String = sqlx::query_scalar("SELECT status FROM core.api_keys WHERE id = $1")
        .bind(&key_id)
        .fetch_one(&pool)
        .await
        .expect("key status");
    assert_eq!(status_value, "exhausted");

    let restored = envelope(
        &format!("batch-restore-{}", uuid::Uuid::new_v4().simple()),
        vec![health(
            &format!("evt-restore-{}", uuid::Uuid::new_v4().simple()),
            "restored_active",
            None,
        )],
    );
    let (status, body) = post_batch(&app, &restored).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let status_value: String = sqlx::query_scalar("SELECT status FROM core.api_keys WHERE id = $1")
        .bind(&key_id)
        .fetch_one(&pool)
        .await
        .expect("key status");
    assert_eq!(status_value, "active");

    let backoff = envelope(
        &format!("batch-backoff-{}", uuid::Uuid::new_v4().simple()),
        vec![health(
            &format!("evt-backoff-{}", uuid::Uuid::new_v4().simple()),
            "transient_backoff_set",
            Some("http_global"),
        )],
    );
    let (status, body) = post_batch(&app, &backoff).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM core.api_key_transient_backoffs WHERE key_id = $1",
            &key_id,
        )
        .await,
        1
    );

    let clear = envelope(
        &format!("batch-clear-{}", uuid::Uuid::new_v4().simple()),
        vec![health(
            &format!("evt-clear-{}", uuid::Uuid::new_v4().simple()),
            "transient_backoff_cleared",
            Some("http_global"),
        )],
    );
    let (status, body) = post_batch(&app, &clear).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM core.api_key_transient_backoffs WHERE key_id = $1",
            &key_id,
        )
        .await,
        0
    );

    let quarantine = envelope(
        &format!("batch-quarantine-{}", uuid::Uuid::new_v4().simple()),
        vec![health(
            &format!("evt-quarantine-{}", uuid::Uuid::new_v4().simple()),
            "quarantined",
            Some("invalid_api_key"),
        )],
    );
    let (status, body) = post_batch(&app, &quarantine).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM core.api_key_quarantines WHERE key_id = $1 AND cleared_at IS NULL",
            &key_id,
        )
        .await,
        1
    );

    // Replaying the quarantine batch leaves the single quarantine row intact.
    let (status, body) = post_batch(&app, &quarantine).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM core.api_key_quarantines WHERE key_id = $1 AND cleared_at IS NULL",
            &key_id,
        )
        .await,
        1
    );
}

#[tokio::test]
async fn affinity_observe_and_rebalance_audit_events_materialize() {
    if !pg_configured() {
        return;
    }
    let (proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let key_id = format!("key-aff-{}", uuid::Uuid::new_v4().simple());
    seed_key(&pool, &key_id).await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);
    let subject = format!("sess-{}", uuid::Uuid::new_v4().simple());

    let observe = envelope(
        &format!("batch-aff-{}", uuid::Uuid::new_v4().simple()),
        vec![UsageEvent::AffinityObserve(AffinityObserveEvent {
            event_id: format!("evt-aff-{}", uuid::Uuid::new_v4().simple()),
            binding_kind: "mcp_session".to_string(),
            subject_hash: subject.clone(),
            key_id: key_id.clone(),
            observed_at: "2026-12-04T00:00:00Z".to_string(),
            owner_token_id: None,
            owner_account_id: None,
            source_request_id: None,
        })],
    );
    let (status, body) = post_batch(&app, &observe).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["materialization"], "applied", "{body}");
    let bound: String = sqlx::query_scalar(
        "SELECT upstream_key_id FROM core.mcp_sessions WHERE proxy_session_id = $1",
    )
    .bind(&subject)
    .fetch_one(&pool)
    .await
    .expect("mcp session row");
    assert_eq!(bound, key_id);

    let audit_id = format!("evt-audit-{}", uuid::Uuid::new_v4().simple());
    let mut audit = request_event(&audit_id, None, Vec::new());
    let audit_session = format!("sess-audit-{}", uuid::Uuid::new_v4().simple());
    audit.operational_class = Some("rebalance_audit".to_string());
    audit.path = Some("/mcp".to_string());
    audit.request_kind = Some("mcp:ping".to_string());
    audit.proxy_session_id = Some(audit_session.clone());
    audit.outcome = "success".to_string();
    let audit_batch = envelope(
        &format!("batch-audit-{}", uuid::Uuid::new_v4().simple()),
        vec![UsageEvent::RequestEvent(audit)],
    );
    let (status, body) = post_batch(&app, &audit_batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(
        count(
            &pool,
            "SELECT COUNT(*) FROM observability.request_logs WHERE path = $1",
            "/mcp",
        )
        .await
            >= 1
    );
    let audit_kind: String = sqlx::query_scalar(
        "SELECT request_kind_key FROM observability.request_logs \
         WHERE proxy_session_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(&audit_session)
    .fetch_one(&pool)
    .await
    .expect("rebalance audit request log");
    assert_eq!(
        audit_kind, "mcp:ping",
        "the carried request kind must survive materialization"
    );
    let before = count(
        &pool,
        "SELECT COUNT(*) FROM observability.request_logs WHERE path = $1",
        "/mcp",
    )
    .await;
    let (status, body) = post_batch(&app, &audit_batch).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let after = count(
        &pool,
        "SELECT COUNT(*) FROM observability.request_logs WHERE path = $1",
        "/mcp",
    )
    .await;
    assert_eq!(before, after);
}

#[tokio::test]
async fn config_snapshot_projects_key_quarantine_and_depletion() {
    if !pg_configured() {
        return;
    }
    let (proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);
    let now = chrono::Utc::now().timestamp();
    let month_start = local_month_start_utc_ts(chrono::Local::now());
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let active = format!("key-active-{suffix}");
    let quarantined = format!("key-quarantined-{suffix}");
    let depleted = format!("key-depleted-{suffix}");
    for key_id in [&active, &quarantined, &depleted] {
        sqlx::query(
            "INSERT INTO core.api_keys (id, api_key, status, created_at, last_used_at) \
             VALUES ($1, $2, 'active', $3, $3)",
        )
        .bind(key_id)
        .bind(format!("secret-{key_id}"))
        .bind(now)
        .execute(&pool)
        .await
        .expect("seed api key");
    }
    sqlx::query(
        "INSERT INTO core.api_key_quarantines \
         (id, key_id, source, reason_code, reason_summary, reason_detail, created_at, cleared_at) \
         VALUES ($1, $2, 'core', 'upstream_failure', 'quarantined', 'test', $3, NULL)",
    )
    .bind(format!("quarantine-{suffix}"))
    .bind(&quarantined)
    .bind(now)
    .execute(&pool)
    .await
    .expect("seed quarantine");
    sqlx::query(
        "INSERT INTO core.api_key_quarantines \
         (id, key_id, source, reason_code, reason_summary, reason_detail, created_at, cleared_at) \
         VALUES ($1, $2, 'core', 'upstream_failure', 'cleared', 'test', $3, $3)",
    )
    .bind(format!("quarantine-cleared-{suffix}"))
    .bind(&active)
    .bind(now - 1)
    .execute(&pool)
    .await
    .expect("seed cleared quarantine");
    sqlx::query(
        "INSERT INTO core.api_key_low_quota_depletions \
         (key_id, month_start, threshold, quota_remaining, created_at) \
         VALUES ($1, $2, 10, 0, $3)",
    )
    .bind(&depleted)
    .bind(month_start)
    .bind(now)
    .execute(&pool)
    .await
    .expect("seed depletion");
    sqlx::query(
        "INSERT INTO core.api_key_low_quota_depletions \
         (key_id, month_start, threshold, quota_remaining, created_at) \
         VALUES ($1, $2, 10, 0, $3)",
    )
    .bind(&active)
    .bind(month_start - 32 * 24 * 60 * 60)
    .bind(now)
    .execute(&pool)
    .await
    .expect("seed stale depletion");

    let (status, snapshot) = control_request(&app, Method::GET, "/internal/v1/config", None).await;
    assert_eq!(status, StatusCode::OK, "{snapshot}");
    let keys = snapshot["keys"].as_array().expect("snapshot keys");
    let status_of = |key_id: &str| {
        keys.iter()
            .find(|key| key["id"] == key_id)
            .and_then(|key| key["status"].as_str())
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(status_of(&active), "active");
    assert_eq!(status_of(&quarantined), "quarantined");
    assert_eq!(status_of(&depleted), "low_quota_depleted");
}

#[tokio::test]
async fn control_rebalance_audit_alone_flushes_its_pressure_bucket() {
    if !pg_configured() {
        return;
    }
    let (proxy, _temp_dir) = materializer_proxy().await;
    let pool = materializer_pool().await;
    let plane = Arc::new(token_env(|| {
        tavily_hikari::control::ControlPlane::from_proxy(&proxy)
    }));
    let app = tavily_hikari::control::internal_router(plane);
    let now = chrono::Utc::now().timestamp();
    let bucket_start = now - now.rem_euclid(300);
    let audit = RequestEvent {
        occurred_at: Some(
            chrono::DateTime::from_timestamp(now, 0)
                .expect("timestamp")
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        ),
        path: Some("/mcp".to_string()),
        endpoint: Some("/mcp".to_string()),
        request_kind: Some("mcp:ping".to_string()),
        upstream_operation: Some("mcp".to_string()),
        counts_business_quota: Some(true),
        operational_class: Some("rebalance_audit".to_string()),
        credits: None,
        ..request_event(
            &format!("evt-audit-only-{}", uuid::Uuid::new_v4().simple()),
            None,
            Vec::new(),
        )
    };
    let (status, body) = post_batch(
        &app,
        &envelope(
            &format!("batch-audit-only-{}", uuid::Uuid::new_v4().simple()),
            vec![UsageEvent::RequestEvent(audit)],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let success: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(success_count), 0)::bigint \
             FROM observability.server_pressure_buckets \
             WHERE bucket_kind = 'five_minute' AND bucket_start IN ($1, $2)",
        )
        .bind(bucket_start)
        .bind(bucket_start + 300)
        .fetch_one(&pool)
        .await
        .expect("pressure bucket");
        if success == 1 {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "an audit-only batch must schedule its own pressure flush"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}
