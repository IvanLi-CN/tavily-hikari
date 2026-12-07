use super::*;
use crate::core::cache::{CONFIG_SCHEMA_VERSION, SnapshotSource, compute_config_hash, rfc3339};
use crate::core::{CoreRuntime, CoreRuntimeConfig};
use axum::http::{HeaderMap, HeaderValue};
use hikari_protocol::{ConfigAccount, ConfigSnapshot, ConfigToken, PROTOCOL_VERSION, ScopeMode};

const CORE_TOKEN_ID: &str = "tok1";
const CORE_TOKEN_SECRET: &str = "th-tok1-secret";

fn core_snapshot(now: i64) -> ConfigSnapshot {
    let mut snapshot = ConfigSnapshot {
        protocol_version: PROTOCOL_VERSION,
        config_schema_version: CONFIG_SCHEMA_VERSION,
        revision: 1,
        issued_at: rfc3339(now - 10),
        refresh_after: rfc3339(now + 300),
        expires_at: rfc3339(now + 1_800),
        signature: None,
        features: vec!["mcp".to_string(), "http_tavily".to_string()],
        lease_policy: hikari_protocol::LeasePolicy {
            grant_block_credits: 10,
            grant_block_raw_requests: 10,
            grant_block_business_calls: 10,
            lease_ttl_secs: 600,
            control_timeout_ms: 150,
        },
        tokens: vec![ConfigToken {
            id: CORE_TOKEN_ID.to_string(),
            secret_sha256: format!("sha256:{:x}", Sha256::digest(CORE_TOKEN_SECRET.as_bytes())),
            enabled: true,
            user_id: None,
            scope_mode: ScopeMode::Limited,
            limits: None,
        }],
        accounts: Vec::new(),
        keys: Vec::new(),
        settings: serde_json::json!({}),
        routing: serde_json::json!({}),
        upstream: serde_json::json!({}),
        forward_proxy: None,
        retention: serde_json::json!({}),
        affinity_epoch: 1,
        config_hash: String::new(),
    };
    snapshot.config_hash = compute_config_hash(&snapshot);
    snapshot
}

fn rehash(snapshot: &mut ConfigSnapshot) {
    snapshot.config_hash = compute_config_hash(snapshot);
}

fn bound_account(enabled: bool, business_calls_1h: i64) -> ConfigAccount {
    ConfigAccount {
        id: "usr1".to_string(),
        enabled,
        scope_mode: ScopeMode::Limited,
        limits: Some(serde_json::json!({"business_calls_1h": business_calls_1h})),
    }
}

async fn core_proxy(
    mut snapshot: ConfigSnapshot,
) -> (TavilyProxy, Arc<CoreRuntime>, tempfile::TempDir) {
    let now = chrono::Utc::now().timestamp();
    snapshot.issued_at = rfc3339(now - 10);
    snapshot.refresh_after = rfc3339(now + 300);
    snapshot.expires_at = rfc3339(now + 1_800);
    rehash(&mut snapshot);
    let dir = tempfile::tempdir().expect("create core state dir");
    let runtime = CoreRuntime::open(CoreRuntimeConfig::offline(
        dir.path().to_path_buf(),
        "core-data-plane-test",
    ))
    .expect("open offline core runtime");
    let raw = serde_json::to_vec(&snapshot).expect("snapshot json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply snapshot");
    let proxy = TavilyProxy::for_core(
        "https://api.tavily.com",
        TavilyProxyOptions::from_database_path("unused.db"),
        runtime.clone(),
    )
    .await
    .expect("assemble the core shell");
    (proxy, runtime, dir)
}

#[tokio::test]
async fn core_spools_terminal_attempts_and_key_health() {
    use crate::models::{ApiKeyLease, AttemptAnalysis, KeyEffect, KeyHealthAction};
    use axum::http::{Method, StatusCode};

    let now = chrono::Utc::now().timestamp();
    let (proxy, runtime, _dir) = core_proxy(core_snapshot(now)).await;

    proxy
        .record_token_attempt(
            CORE_TOKEN_ID,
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
        .expect("record token attempt");
    proxy
        .record_local_request_log_without_key(
            None,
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
        .expect("record local request log");
    let lease = ApiKeyLease {
        id: "key1".to_string(),
        secret: "sk-secret".to_string(),
    };
    let analysis = AttemptAnalysis {
        status: crate::OUTCOME_ERROR,
        tavily_status_code: Some(432),
        key_health_action: KeyHealthAction::MarkExhausted,
        failure_kind: None,
        key_effect: KeyEffect::none(),
        api_key_id: Some("key1".to_string()),
    };
    proxy
        .reconcile_key_health(&lease, "/api/tavily/search", &analysis, None)
        .await
        .expect("reconcile key health");

    let records = runtime.spool().replay().expect("replay spool");
    assert_eq!(records.len(), 3, "token, attempt, and key health events");
    let token_event = records
        .iter()
        .find_map(|record| match &record.event {
            hikari_protocol::UsageEvent::RequestEvent(event) if event.attempts.is_empty() => {
                Some(event)
            }
            _ => None,
        })
        .expect("token event");
    assert_eq!(token_event.token_id.as_deref(), Some(CORE_TOKEN_ID));
    assert_eq!(token_event.request_kind.as_deref(), Some("api:search"));
    let attempt_event = records
        .iter()
        .find_map(|record| match &record.event {
            hikari_protocol::UsageEvent::RequestEvent(event) if !event.attempts.is_empty() => {
                Some(event)
            }
            _ => None,
        })
        .expect("attempt event");
    assert_eq!(attempt_event.attempts.len(), 1);
    assert!(attempt_event.attempts[0].key_id.is_empty());
    let health = records
        .iter()
        .find_map(|record| match &record.event {
            hikari_protocol::UsageEvent::KeyHealth(event) => Some(event),
            _ => None,
        })
        .expect("key health event");
    assert_eq!(health.key_id, "key1");
    assert_eq!(health.outcome, crate::core::KEY_HEALTH_MARKED_EXHAUSTED);
    assert_eq!(health.scope.as_deref(), Some("quota"));
}

#[tokio::test]
async fn core_auth_follows_the_snapshot_account_state() {
    let now = chrono::Utc::now().timestamp();

    let mut enabled = core_snapshot(now);
    enabled.tokens[0].user_id = Some("usr1".to_string());
    enabled.accounts = vec![bound_account(true, 10)];
    let (proxy, _, _dir) = core_proxy(enabled).await;
    assert!(
        proxy
            .validate_access_token(CORE_TOKEN_SECRET)
            .await
            .expect("core auth"),
        "an enabled bound account authenticates its token"
    );

    let mut disabled = core_snapshot(now);
    disabled.tokens[0].user_id = Some("usr1".to_string());
    disabled.accounts = vec![bound_account(false, 10)];
    let (proxy, _, _dir) = core_proxy(disabled).await;
    assert!(
        !proxy
            .validate_access_token(CORE_TOKEN_SECRET)
            .await
            .expect("core auth"),
        "a disabled bound account rejects its token"
    );

    let mut missing = core_snapshot(now);
    missing.tokens[0].user_id = Some("usr1".to_string());
    let (proxy, _, _dir) = core_proxy(missing).await;
    assert!(
        !proxy
            .validate_access_token(CORE_TOKEN_SECRET)
            .await
            .expect("core auth"),
        "a bound token whose account is missing fails closed"
    );

    let (proxy, _, _dir) = core_proxy(core_snapshot(now)).await;
    assert!(
        proxy
            .validate_access_token(CORE_TOKEN_SECRET)
            .await
            .expect("core auth"),
        "an unbound token needs no account"
    );
    assert!(
        !proxy
            .validate_access_token("th-tok1-wrong-secret")
            .await
            .expect("core auth"),
        "a wrong secret never authenticates"
    );
}

#[tokio::test]
async fn core_hourly_requests_use_the_snapshot_limit_and_local_window() {
    let now = chrono::Utc::now().timestamp();
    let mut snapshot = core_snapshot(now);
    snapshot.tokens[0].limits = Some(serde_json::json!({"raw_requests_hour": 1}));
    let (proxy, _, _dir) = core_proxy(snapshot).await;

    let first = proxy
        .check_token_hourly_requests(CORE_TOKEN_ID)
        .await
        .expect("first request");
    assert!(first.allowed, "the first request fits the snapshot limit");
    assert_eq!(first.hourly_limit, 1, "the snapshot limit wins over env");

    let second = proxy
        .check_token_hourly_requests(CORE_TOKEN_ID)
        .await
        .expect("second request");
    assert!(
        !second.allowed,
        "the rolling local window rejects the second"
    );
}

#[tokio::test]
async fn core_business_calls_use_the_snapshot_limit_and_local_window() {
    let now = chrono::Utc::now().timestamp();
    let mut snapshot = core_snapshot(now);
    snapshot.tokens[0].user_id = Some("usr1".to_string());
    snapshot.tokens[0].scope_mode = ScopeMode::Unlimited;
    snapshot.accounts = vec![bound_account(true, 1)];
    let (proxy, _, _dir) = core_proxy(snapshot).await;

    let peek = proxy
        .peek_token_business_calls_1h_limit(CORE_TOKEN_ID)
        .await
        .expect("peek business calls")
        .expect("a bound token has an account limit");
    assert_eq!(peek.summary.limit, 1);

    let first = proxy
        .reserve_token_business_calls_1h_limit(CORE_TOKEN_ID)
        .await
        .expect("first reservation");
    let BusinessCalls1hReservationOutcome::Reserved(first) = first else {
        panic!("the first business call fits the limit");
    };
    let second = proxy
        .reserve_token_business_calls_1h_limit(CORE_TOKEN_ID)
        .await
        .expect("second reservation");
    assert!(
        matches!(second, BusinessCalls1hReservationOutcome::Denied(_)),
        "the live reservation counts against the 1h window"
    );

    proxy
        .release_business_calls_1h_reservation(Some(first))
        .await;
    let third = proxy
        .reserve_token_business_calls_1h_limit(CORE_TOKEN_ID)
        .await
        .expect("third reservation");
    let BusinessCalls1hReservationOutcome::Reserved(third) = third else {
        panic!("releasing the reservation frees the window");
    };
    proxy
        .finalize_business_calls_1h_reservation_from_status(Some(third), "success", None)
        .await;

    let peek = proxy
        .peek_token_business_calls_1h_limit(CORE_TOKEN_ID)
        .await
        .expect("peek after finalize")
        .expect("a bound token has an account limit");
    assert_eq!(peek.summary.total_count, 1);
}

#[tokio::test]
async fn core_quota_preflight_dispatches_billing_subject_prefixes() {
    let now = chrono::Utc::now().timestamp();
    let mut snapshot = core_snapshot(now);
    snapshot.tokens[0].user_id = Some("usr1".to_string());
    snapshot.tokens[0].scope_mode = ScopeMode::Unlimited;
    snapshot.accounts = vec![bound_account(true, 10)];
    let (proxy, _, _dir) = core_proxy(snapshot).await;

    for subject in ["account:usr1", "token:tok1"] {
        let verdict = proxy
            .peek_token_quota_for_subject(subject)
            .await
            .unwrap_or_else(|error| panic!("{subject} must dispatch in core: {error}"));
        assert!(
            !verdict.allowed,
            "the offline journal has no credits for {subject}"
        );
    }
    let error = proxy
        .peek_token_quota_for_subject("usr1")
        .await
        .expect_err("a billing subject needs its prefix");
    assert!(
        matches!(error, ProxyError::QuotaDataMissing { .. }),
        "an unprefixed subject is rejected, got {error:?}"
    );
}

#[tokio::test]
async fn core_project_id_header_derives_from_the_snapshot() {
    let now = chrono::Utc::now().timestamp();
    let mut fixed = core_snapshot(now);
    fixed.settings = serde_json::json!({
        "upstream_project_id_mode": "fixed",
        "upstream_project_id_fixed_value": "proj-fixed",
    });
    let (proxy, _, _dir) = core_proxy(fixed).await;
    let mut sanitized = crate::SanitizedHeaders {
        headers: HeaderMap::new(),
        forwarded: Vec::new(),
        dropped: Vec::new(),
    };
    let project_id = proxy
        .apply_upstream_project_id_header(&mut sanitized, &HeaderMap::new(), Some(CORE_TOKEN_ID))
        .await
        .expect("fixed project id");
    assert_eq!(project_id.as_deref(), Some("proj-fixed"));
    assert_eq!(
        sanitized
            .headers
            .get("x-project-id")
            .and_then(|value| value.to_str().ok()),
        Some("proj-fixed")
    );

    let mut derived = core_snapshot(now);
    derived.settings = serde_json::json!({"upstream_project_id_mode": "accessToken"});
    let (mut proxy, runtime, _dir) = core_proxy(derived).await;
    let (clock, _manual) = BackendTime::manual_from_ts(now);
    proxy.backend_time = clock;
    let period = crate::upstream_privacy::business_period_for_timestamp(now);
    let expected = runtime
        .derive_upstream_project_id(CORE_TOKEN_ID, &period.code)
        .expect("snapshot derivation");
    let mut sanitized = crate::SanitizedHeaders {
        headers: HeaderMap::new(),
        forwarded: Vec::new(),
        dropped: Vec::new(),
    };
    let project_id = proxy
        .apply_upstream_project_id_header(&mut sanitized, &HeaderMap::new(), Some(CORE_TOKEN_ID))
        .await
        .expect("derived project id");
    assert_eq!(project_id.as_deref(), Some(expected.as_str()));
    assert!(!expected.is_empty(), "the derived id is a non-empty HMAC");

    let mut passthrough = core_snapshot(now);
    passthrough.settings = serde_json::json!({"upstream_project_id_mode": "passthrough"});
    let (proxy, _, _dir) = core_proxy(passthrough).await;
    let mut original = HeaderMap::new();
    original.insert("x-project-id", HeaderValue::from_static("caller-project"));
    let mut sanitized = crate::SanitizedHeaders {
        headers: HeaderMap::new(),
        forwarded: Vec::new(),
        dropped: Vec::new(),
    };
    let project_id = proxy
        .apply_upstream_project_id_header(&mut sanitized, &original, Some(CORE_TOKEN_ID))
        .await
        .expect("passthrough project id");
    assert_eq!(project_id.as_deref(), Some("caller-project"));
}

#[tokio::test]
async fn core_mcp_sessions_live_in_the_local_cache() {
    let now = chrono::Utc::now().timestamp();
    let (proxy, core, _dir) = core_proxy(core_snapshot(now)).await;
    let session_id = "session-1";
    proxy
        .create_or_replace_mcp_session_record(
            session_id,
            Some("upstream-1"),
            Some("key-1"),
            Some(CORE_TOKEN_ID),
            None,
            Some("2025-06-18"),
            None,
            MCP_GATEWAY_MODE_UPSTREAM,
            MCP_EXPERIMENT_VARIANT_CONTROL,
            None,
            None,
            None,
        )
        .await
        .expect("session record");

    let session = proxy
        .get_active_mcp_session(session_id, Some(CORE_TOKEN_ID))
        .await
        .expect("lookup")
        .expect("session");
    assert_eq!(session.upstream_key_id.as_deref(), Some("key-1"));
    assert_eq!(
        proxy
            .latest_active_mcp_session_for_token(CORE_TOKEN_ID)
            .await
            .expect("latest")
            .expect("session")
            .proxy_session_id,
        session_id
    );
    assert!(
        proxy
            .token_has_active_non_rebalance_mcp_session(CORE_TOKEN_ID)
            .await
            .expect("non rebalance")
    );
    assert!(
        proxy
            .token_has_active_mcp_session(CORE_TOKEN_ID)
            .await
            .expect("has active")
    );
    assert_eq!(
        proxy
            .active_upstream_mcp_session_count()
            .await
            .expect("count"),
        1
    );

    proxy
        .touch_mcp_session(session_id, Some("2025-06-18"), Some("event-2"))
        .await
        .expect("touch");
    proxy
        .mark_mcp_session_rate_limited(session_id, now + 30, Some("rate_limited"))
        .await
        .expect("mark");
    let limited = proxy
        .get_active_mcp_session(session_id, None)
        .await
        .expect("lookup")
        .expect("session");
    assert_eq!(limited.rate_limited_until, Some(now + 30));
    assert_eq!(limited.last_event_id.as_deref(), Some("event-2"));
    proxy
        .clear_mcp_session_rate_limit(session_id)
        .await
        .expect("clear");

    proxy
        .revoke_mcp_session(session_id, "pinned_key_unavailable")
        .await
        .expect("revoke");
    assert!(
        proxy
            .get_active_mcp_session(session_id, Some(CORE_TOKEN_ID))
            .await
            .expect("lookup")
            .is_none()
    );
    assert!(
        !proxy
            .token_has_active_mcp_session(CORE_TOKEN_ID)
            .await
            .expect("has active")
    );
    assert!(
        core.knows_mcp_session(session_id, now),
        "the tombstone blocks a later resolve from resurrecting the session"
    );
}

#[tokio::test]
async fn core_research_affinity_round_trips_without_a_store() {
    let now = chrono::Utc::now().timestamp();
    let (proxy, core, _dir) = core_proxy(core_snapshot(now)).await;
    proxy
        .record_research_request_affinity("research-1", "key-1", CORE_TOKEN_ID)
        .await
        .expect("record");

    let (key_id, token_id, expires_at) = proxy
        .get_research_request_affinity("research-1")
        .await
        .expect("get")
        .expect("affinity");
    assert_eq!(key_id, "key-1");
    assert_eq!(token_id, CORE_TOKEN_ID);
    assert!(expires_at > now);
    assert!(
        proxy
            .is_research_request_owned_by("research-1", Some(CORE_TOKEN_ID))
            .await
            .expect("owner")
    );
    assert!(
        !proxy
            .is_research_request_owned_by("research-1", Some("other-token"))
            .await
            .expect("owner")
    );

    core.clear_affinity_cache();
    assert!(
        proxy
            .get_research_request_affinity("research-1")
            .await
            .expect("get")
            .is_none(),
        "an epoch clear drops the local research binding"
    );
}

#[tokio::test]
async fn core_session_lookup_recovers_a_rebalance_binding_from_control() {
    use axum::extract::State;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    #[derive(Clone)]
    struct Mock(Arc<AtomicUsize>);

    async fn resolve(State(mock): State<Mock>) -> axum::Json<serde_json::Value> {
        mock.0.fetch_add(1, AtomicOrdering::SeqCst);
        axum::Json(serde_json::json!({
            "protocol_version": PROTOCOL_VERSION,
            "request_id": "r-1",
            "found": true,
            "key_id": "key-9",
            "binding_revision": 5,
            "expires_at": chrono::Utc::now().timestamp() + 600
        }))
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route(
            "/internal/v1/affinity/resolve",
            axum::routing::post(resolve),
        )
        .with_state(Mock(calls.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock control");
    });

    let now = chrono::Utc::now().timestamp();
    let mut snapshot = core_snapshot(now);
    snapshot.issued_at = rfc3339(now - 10);
    snapshot.refresh_after = rfc3339(now + 300);
    snapshot.expires_at = rfc3339(now + 1_800);
    rehash(&mut snapshot);
    let dir = tempfile::tempdir().expect("create core state dir");
    let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), "core-recovery-test");
    config.control_url = Some(format!("http://{address}"));
    config.control_token = Some("secret".to_string());
    let runtime = CoreRuntime::open(config).expect("open core runtime");
    let raw = serde_json::to_vec(&snapshot).expect("snapshot json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply snapshot");
    let proxy = TavilyProxy::for_core(
        "https://api.tavily.com",
        TavilyProxyOptions::from_database_path("unused.db"),
        runtime,
    )
    .await
    .expect("assemble the core shell");

    let recovered = proxy
        .get_active_mcp_session("session-x", Some(CORE_TOKEN_ID))
        .await
        .expect("lookup")
        .expect("recovered session");
    assert_eq!(recovered.gateway_mode, MCP_GATEWAY_MODE_REBALANCE);
    assert_eq!(recovered.upstream_key_id.as_deref(), Some("key-9"));
    assert_eq!(recovered.auth_token_id.as_deref(), Some(CORE_TOKEN_ID));
    assert_eq!(recovered.upstream_session_id, None);

    let cached = proxy
        .get_active_mcp_session("session-x", Some(CORE_TOKEN_ID))
        .await
        .expect("lookup")
        .expect("cached session");
    assert_eq!(cached.proxy_session_id, "session-x");
    assert_eq!(
        calls.load(AtomicOrdering::SeqCst),
        1,
        "the recovered record is cached locally"
    );
}
