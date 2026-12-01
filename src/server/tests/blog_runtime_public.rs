use super::*;
use axum::http::Request;
use std::sync::atomic::{AtomicUsize, Ordering};
use tavily_hikari::{PublicBlogRuntimeDay, PublicBlogRuntimeHour};
use tower::ServiceExt;

fn blog_runtime_state(proxy: TavilyProxy) -> Arc<AppState> {
    Arc::new(AppState {
        proxy,
        static_dir: None,
        forward_auth: ForwardAuthConfig::new(None, None, None, None),
        forward_auth_enabled: false,
        builtin_admin: BuiltinAdminAuth::new(false, None, None),
        admin_passkey: AdminPasskeyOptions::disabled(),
        linuxdo_oauth: LinuxDoOAuthOptions::disabled(),
        linuxdo_credit: LinuxDoCreditOptions::disabled(),
        node_id: "single".to_string(),
        dev_open_admin: false,
        usage_base: "http://127.0.0.1:58088".to_string(),
        api_key_ip_geo_origin: "http://127.0.0.1:1".to_string(),
        dashboard_overview_cache: new_dashboard_overview_cache(),
        remote_attempt_admission: new_remote_attempt_admission(),
    })
}

fn blog_runtime_app(state: Arc<AppState>) -> Router {
    let cors = public_blog_runtime_cors_layer(
        parse_public_blog_runtime_cors_origins(None).expect("default CORS origins"),
    );
    Router::new()
        .route(
            "/api/public/metrics/v1/tavily-hikari",
            public_blog_runtime_method_router(cors),
        )
        .with_state(state)
}


#[test]
fn public_blog_runtime_projects_fixed_rollups_into_contract_metrics() {
    let now = Utc
        .with_ymd_and_hms(2026, 4, 7, 12, 0, 0)
        .single()
        .expect("fixed evaluation time")
        .timestamp();
    let window = public_blog_runtime_window(now).expect("valid metric window");
    let mut historical_quota_limits = (0..12)
        .map(|index| Some(100 + index))
        .collect::<Vec<_>>();
    historical_quota_limits[5] = None;
    let data = PublicBlogRuntimeData {
        hours: vec![
            PublicBlogRuntimeHour {
                local_hour_start: window.today_start + 18 * 3600,
                requests: 7,
                credits: 13,
            },
            PublicBlogRuntimeHour {
                local_hour_start: window.today_start + 19 * 3600,
                requests: 2,
                credits: 7,
            },
        ],
        days: vec![
            PublicBlogRuntimeDay {
                date: "2026-01-07".to_string(),
                local_day_start: window.history_start,
                requests: 14,
                credits: 20,
            },
            PublicBlogRuntimeDay {
                date: "2026-04-06".to_string(),
                local_day_start: window.today_start - 86_400,
                requests: 10,
                credits: 50,
            },
            PublicBlogRuntimeDay {
                date: "2026-04-07".to_string(),
                local_day_start: window.today_start,
                requests: 9,
                credits: 20,
            },
        ],
        total_quota_limit: Some(900),
        historical_quota_limits,
    };

    let body = public_blog_runtime_body(data, &window).expect("contract payload");
    let json: Value = serde_json::from_slice(&body).expect("valid JSON response");
    assert_eq!(json["todayRequests"]["value"], 9);
    assert_eq!(json["todayCredits"]["value"], 20);
    assert_eq!(json["monthCredits"]["value"], 70);
    assert_eq!(json["totalCredits"]["value"], 900);
    assert_eq!(json["todayRequests"]["trend"]["points"][18]["value"], 7);
    assert_eq!(json["todayRequests"]["trend"]["points"][19]["value"], 9);
    assert_eq!(json["todayRequests"]["trend"]["points"][20]["value"], 9);
    assert_eq!(json["todayCredits"]["trend"]["points"][19]["value"], 20);
    assert_eq!(json["todayCredits"]["trend"]["points"][18]["value"], 13);
    assert_eq!(json["todayCredits"]["trend"]["points"][20]["value"], 20);
    assert_eq!(json["todayCredits"]["trend"]["points"][21]["value"], Value::Null);
    assert_eq!(json["todayRequests"]["trend"]["points"][20]["value"], json["todayRequests"]["value"]);
    assert_eq!(json["todayCredits"]["trend"]["points"][20]["value"], json["todayCredits"]["value"]);
    assert_eq!(
        json["monthCredits"]["trend"]["points"][9]["value"],
        50
    );
    assert_eq!(
        json["monthCredits"]["trend"]["points"][10]["value"],
        63
    );
    assert_eq!(json["monthCredits"]["trend"]["points"][11]["value"], 70);
    assert_eq!(json["totalCredits"]["trend"]["points"][0]["value"], 100);
    assert_eq!(json["totalCredits"]["trend"]["points"][5]["value"], Value::Null);
    assert_eq!(json["totalCredits"]["trend"]["points"][11]["value"], 900);
    assert_eq!(json["requestActivity90d"].as_array().unwrap().len(), 90);
    assert_eq!(json["requestActivity90d"][0]["date"], "2026-01-07");
    assert_eq!(json["requestActivity90d"][0]["value"], 14);
    assert_eq!(json["requestActivity90d"][89]["date"], "2026-04-06");
    assert_eq!(json["requestActivity90d"][89]["value"], 10);
    assert_eq!(
        json["todayRequests"]["trend"]["points"][0]["timestamp"],
        "2026-04-07T00:00:00+08:00"
    );
}

#[test]
fn public_blog_runtime_rejects_overflowing_hourly_totals() {
    let now = Utc
        .with_ymd_and_hms(2026, 4, 7, 12, 0, 0)
        .single()
        .expect("fixed evaluation time")
        .timestamp();
    let window = public_blog_runtime_window(now).expect("valid metric window");
    let data = PublicBlogRuntimeData {
        hours: vec![
            PublicBlogRuntimeHour {
                local_hour_start: window.today_start,
                requests: i64::MAX,
                credits: i64::MAX,
            },
            PublicBlogRuntimeHour {
                local_hour_start: window.today_start + 3600,
                requests: 1,
                credits: 1,
            },
        ],
        days: vec![],
        total_quota_limit: Some(0),
        historical_quota_limits: vec![Some(0); 12],
    };

    assert!(public_blog_runtime_body(data, &window).is_err());
}

#[test]
fn public_blog_runtime_rejects_overflowing_completed_month_totals() {
    let now = Utc
        .with_ymd_and_hms(2026, 4, 7, 12, 0, 0)
        .single()
        .expect("fixed evaluation time")
        .timestamp();
    let window = public_blog_runtime_window(now).expect("valid metric window");
    let large_day_credits = i64::MAX / 2 + 1;
    let data = PublicBlogRuntimeData {
        hours: vec![],
        days: vec![
            PublicBlogRuntimeDay {
                date: "2026-04-01".to_string(),
                local_day_start: window.month_start,
                requests: 0,
                credits: large_day_credits,
            },
            PublicBlogRuntimeDay {
                date: "2026-04-02".to_string(),
                local_day_start: window.month_start + 86_400,
                requests: 0,
                credits: large_day_credits,
            },
        ],
        total_quota_limit: Some(0),
        historical_quota_limits: vec![Some(0); 12],
    };

    assert!(public_blog_runtime_body(data, &window).is_err());
}

#[test]
fn public_blog_runtime_uses_shanghai_day_at_utc_boundary() {
    let now = Utc
        .with_ymd_and_hms(2026, 4, 6, 16, 30, 0)
        .single()
        .expect("fixed UTC boundary time")
        .timestamp();
    let window = public_blog_runtime_window(now).expect("valid Shanghai window");
    let data = PublicBlogRuntimeData {
        hours: vec![PublicBlogRuntimeHour {
            local_hour_start: window.today_start,
            requests: 4,
            credits: 6,
        }],
        days: vec![
            PublicBlogRuntimeDay {
                date: "2026-01-07".to_string(),
                local_day_start: window.history_start,
                requests: 3,
                credits: 0,
            },
            PublicBlogRuntimeDay {
                date: "2026-04-06".to_string(),
                local_day_start: window.today_start - 86_400,
                requests: 10,
                credits: 0,
            },
            PublicBlogRuntimeDay {
                date: "2026-04-07".to_string(),
                local_day_start: window.today_start,
                requests: 99,
                credits: 0,
            },
        ],
        total_quota_limit: Some(0),
        historical_quota_limits: vec![Some(0); 12],
    };

    let body = public_blog_runtime_body(data, &window).expect("contract payload");
    let json: Value = serde_json::from_slice(&body).expect("valid JSON response");
    assert_eq!(
        json["todayRequests"]["trend"]["points"][0]["timestamp"],
        "2026-04-07T00:00:00+08:00"
    );
    assert_eq!(json["todayRequests"]["value"], 4);
    assert_eq!(json["requestActivity90d"].as_array().unwrap().len(), 90);
    assert_eq!(json["requestActivity90d"][0]["date"], "2026-01-07");
    assert_eq!(json["requestActivity90d"][89]["date"], "2026-04-06");
    assert_eq!(json["requestActivity90d"][89]["value"], 10);
}


#[tokio::test]
async fn public_blog_runtime_allows_only_get_preflight_headers() {
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let db_str = temp_dir
        .path()
        .join("blog-runtime-preflight.db")
        .to_string_lossy()
        .to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-blog-runtime-preflight".to_string()],
        "http://127.0.0.1:1",
        &db_str,
    )
    .await
    .expect("proxy created with local-only upstream");
    let app = blog_runtime_app(blog_runtime_state(proxy));
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/public/metrics/v1/tavily-hikari")
                .header("origin", "https://ivanli.cc")
                .header("access-control-request-method", "GET")
                .header("access-control-request-headers", "if-none-match")
                .body(Body::empty())
                .expect("CORS preflight"),
        )
        .await
        .expect("preflight response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("https://ivanli.cc")
    );
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-methods")
            .and_then(|value| value.to_str().ok()),
        Some("GET")
    );
}

#[tokio::test]
async fn public_blog_runtime_cold_requests_share_one_refresh() {
    let cache = new_dashboard_overview_cache();
    let refresh_count = Arc::new(AtomicUsize::new(0));
    let make_loader = |refresh_count: Arc<AtomicUsize>| move || async move {
        refresh_count.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(Bytes::from_static(b"{}"))
    };
    let (first, second) = tokio::join!(
        public_blog_runtime_snapshot_with(
            cache.clone(),
            make_loader(refresh_count.clone()),
            Duration::from_secs(1),
            Duration::from_secs(1),
        ),
        public_blog_runtime_snapshot_with(
            cache,
            make_loader(refresh_count.clone()),
            Duration::from_secs(1),
            Duration::from_secs(1),
        ),
    );
    let first = first.expect("first snapshot");
    let second = second.expect("second snapshot");
    assert_eq!(refresh_count.load(Ordering::SeqCst), 1);
    assert_eq!(first.etag, second.etag);
}

#[tokio::test]
async fn public_blog_runtime_serves_last_good_and_bounds_cold_refresh() {
    let cache = new_dashboard_overview_cache();
    {
        let mut state = cache.lock().await;
        state.public_blog_runtime.snapshot = Some(CachedPublicBlogRuntimeSnapshot {
            body: Bytes::from_static(b"{\"lastGood\":true}"),
            etag: "\"last-good\"".to_string(),
            refreshed_at: tokio::time::Instant::now() - BLOG_RUNTIME_SNAPSHOT_TTL,
        });
    }
    let stale = public_blog_runtime_snapshot_with(
        cache.clone(),
        || async { Err(()) },
        Duration::from_millis(20),
        Duration::from_secs(1),
    )
    .await
    .expect("last-good snapshot");
    assert_eq!(stale.etag, "\"last-good\"");
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if !cache.lock().await.public_blog_runtime.refreshing {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("failed refresh completes");
    assert_eq!(
        cache
            .lock()
            .await
            .public_blog_runtime
            .snapshot
            .as_ref()
            .unwrap()
            .etag,
        "\"last-good\""
    );

    let cold_cache = new_dashboard_overview_cache();
    let cold_result = public_blog_runtime_snapshot_with(
        cold_cache.clone(),
        || async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(Bytes::from_static(b"{}"))
        },
        Duration::from_millis(10),
        Duration::from_secs(1),
    )
    .await;
    assert!(matches!(cold_result, Err(StatusCode::SERVICE_UNAVAILABLE)));
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if !cold_cache.lock().await.public_blog_runtime.refreshing {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("timed out refresh completes");
    assert!(cold_cache.lock().await.public_blog_runtime.snapshot.is_none());
}

#[tokio::test]
async fn public_blog_runtime_rate_limit_allows_six_hundred_requests_per_window() {
    let cache = new_dashboard_overview_cache();
    for _ in 0..BLOG_RUNTIME_RATE_LIMIT {
        assert_eq!(take_public_blog_runtime_rate_limit(cache.clone()).await, None);
    }
    assert!(take_public_blog_runtime_rate_limit(cache).await.is_some());
}

#[test]
fn public_blog_runtime_cors_origins_are_explicit_and_validated() {
    let defaults = parse_public_blog_runtime_cors_origins(None).expect("defaults");
    assert_eq!(defaults.len(), 2);
    assert_eq!(
        parse_public_blog_runtime_cors_origins(Some("https://ivanli.cc, http://127.0.0.1:12620"))
            .expect("explicit list")
            .len(),
        2
    );
    assert!(parse_public_blog_runtime_cors_origins(Some("*")).is_err());
    assert!(parse_public_blog_runtime_cors_origins(Some("https://ivanli.cc/path")).is_err());
    assert!(parse_public_blog_runtime_cors_origins(Some("https://ivanli.cc,")).is_err());
}
