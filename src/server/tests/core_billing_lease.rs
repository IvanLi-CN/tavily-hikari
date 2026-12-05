use super::upstream_support_and_manual_jobs::*;
use super::*;
use hikari_protocol::{
    ConfigAccount, ConfigKey, ConfigSnapshot, ConfigToken, LeaseDecision, LeaseScope,
    LeaseSubjects, PROTOCOL_VERSION, QuotaAmounts, QuotaLease, QuotaLeaseRequest, QuotaLeaseResponse,
    ScopeMode,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tavily_hikari::core::cache::{
    CONFIG_SCHEMA_VERSION, SnapshotSource, compute_config_hash, rfc3339,
};
use tavily_hikari::core::{CoreRuntime, CoreRuntimeConfig};

const CORE_BILLING_TOKEN_ID: &str = "tok1";
const CORE_BILLING_TOKEN_SECRET: &str = "th-tok1-secret";
const CORE_BILLING_KEY: &str = "tvly-core-billing-key";

fn month_start(now: i64) -> i64 {
    use chrono::{Datelike, TimeZone, Utc};
    let now = Utc.timestamp_opt(now, 0).single().expect("timestamp");
    Utc.with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .expect("month start")
        .timestamp()
}

fn policy(block: i64) -> hikari_protocol::LeasePolicy {
    hikari_protocol::LeasePolicy {
        grant_block_credits: block,
        grant_block_raw_requests: block,
        grant_block_business_calls: block,
        lease_ttl_secs: 600,
        control_timeout_ms: 200,
    }
}

fn core_snapshot(
    now: i64,
    block: i64,
    token: ConfigToken,
    accounts: Vec<ConfigAccount>,
) -> ConfigSnapshot {
    let mut snapshot = ConfigSnapshot {
        protocol_version: PROTOCOL_VERSION,
        config_schema_version: CONFIG_SCHEMA_VERSION,
        revision: 1,
        issued_at: rfc3339(now - 10),
        refresh_after: rfc3339(now + 300),
        expires_at: rfc3339(now + 1_800),
        signature: None,
        features: ["mcp", "http_tavily", "stream_usage", "affinity"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        lease_policy: policy(block),
        tokens: vec![token],
        accounts,
        keys: vec![ConfigKey {
            id: "key1".to_string(),
            secret: CORE_BILLING_KEY.to_string(),
            status: "active".to_string(),
            quota_limit: None,
            quota_remaining: Some(1_000),
            quota_synced_at: None,
            transient_backoff: None,
        }],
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

fn unbound_limited_token() -> ConfigToken {
    ConfigToken {
        id: CORE_BILLING_TOKEN_ID.to_string(),
        secret_sha256: format!(
            "sha256:{:x}",
            Sha256::digest(CORE_BILLING_TOKEN_SECRET.as_bytes())
        ),
        enabled: true,
        user_id: None,
        scope_mode: ScopeMode::Limited,
        limits: None,
    }
}

fn bound_limited_token() -> ConfigToken {
    ConfigToken {
        id: CORE_BILLING_TOKEN_ID.to_string(),
        secret_sha256: format!(
            "sha256:{:x}",
            Sha256::digest(CORE_BILLING_TOKEN_SECRET.as_bytes())
        ),
        enabled: true,
        user_id: Some("usr1".to_string()),
        scope_mode: ScopeMode::Unlimited,
        limits: None,
    }
}

fn limited_account() -> ConfigAccount {
    ConfigAccount {
        id: "usr1".to_string(),
        enabled: true,
        scope_mode: ScopeMode::Limited,
        limits: None,
    }
}

#[derive(Clone, Copy)]
enum GrantMode {
    /// Grant one block, then answer `429 quota_exhausted`.
    Once,
    /// Grant a fresh block on every request.
    Every,
}

struct MockLeaseControl {
    base: String,
    calls: Arc<AtomicUsize>,
    request_ids: Arc<Mutex<Vec<String>>>,
}

async fn spawn_lease_control(mode: GrantMode, block: i64) -> MockLeaseControl {
    let calls = Arc::new(AtomicUsize::new(0));
    let request_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let app = Router::new().route(
        "/internal/v1/quota/lease",
        post({
            let calls = calls.clone();
            let request_ids = request_ids.clone();
            move |Json(request): Json<QuotaLeaseRequest>| {
                let calls = calls.clone();
                let request_ids = request_ids.clone();
                async move {
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    request_ids
                        .lock()
                        .expect("request id lock")
                        .push(request.request_id.clone());
                    let granted = match mode {
                        GrantMode::Once => call == 0,
                        GrantMode::Every => true,
                    };
                    if !granted {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(serde_json::json!({
                                "protocol_version": PROTOCOL_VERSION,
                                "code": "quota_exhausted",
                                "message": "quota lease denied",
                                "retryable": true,
                            })),
                        )
                            .into_response();
                    }
                    let now = chrono::Utc::now().timestamp();
                    let amounts = QuotaAmounts {
                        credits: block,
                        raw_requests: block,
                        business_calls: block,
                    };
                    let leases = granted_leases(&request.subjects, amounts, now, call);
                    (
                        StatusCode::OK,
                        Json(QuotaLeaseResponse {
                            protocol_version: PROTOCOL_VERSION,
                            request_id: request.request_id,
                            decision: LeaseDecision::Granted,
                            leases,
                            snapshot_revision: request.snapshot_revision,
                            denied_scope: None,
                            reason: None,
                            retry_after_secs: 0,
                        }),
                    )
                        .into_response()
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .expect("mock lease control");
    });
    MockLeaseControl {
        base: format!("http://{address}"),
        calls,
        request_ids,
    }
}

fn granted_leases(
    subjects: &LeaseSubjects,
    amounts: QuotaAmounts,
    now: i64,
    call: usize,
) -> Vec<QuotaLease> {
    let mut leases = Vec::new();
    for (scope, subject) in [
        (LeaseScope::User, subjects.user.as_ref()),
        (LeaseScope::Token, subjects.token.as_ref()),
    ] {
        let Some(subject) = subject else {
            continue;
        };
        if subject.mode != ScopeMode::Limited {
            continue;
        }
        let Some(subject_id) = subject.id.as_deref() else {
            continue;
        };
        leases.push(QuotaLease {
            scope,
            subject_id: subject_id.to_string(),
            lease_id: format!(
                "lease-{}-{}-{now}-{call}",
                scope_label(scope),
                subject_id
            ),
            granted: amounts,
            expires_at: now + 600,
        });
    }
    leases
}

fn scope_label(scope: LeaseScope) -> &'static str {
    match scope {
        LeaseScope::User => "user",
        LeaseScope::Token => "token",
    }
}

async fn core_proxy_with_control(
    snapshot: ConfigSnapshot,
    control_base: &str,
) -> (TavilyProxy, Arc<CoreRuntime>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("core state dir");
    let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), "core-billing-lease");
    config.control_url = Some(control_base.to_string());
    config.control_token = Some("control-token".to_string());
    let runtime = CoreRuntime::open(config).expect("open core runtime");
    let raw = serde_json::to_vec(&snapshot).expect("snapshot json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply snapshot");
    let proxy = TavilyProxy::for_core(
        control_base,
        tavily_hikari::TavilyProxyOptions::from_database_path("unused.db"),
        runtime.clone(),
    )
    .await
    .expect("assemble core shell");
    (proxy, runtime, dir)
}

async fn spawn_core_search(
    proxy: TavilyProxy,
    upstream: &str,
) -> std::net::SocketAddr {
    let metrics = Arc::new(
        tavily_hikari::observability::Metrics::new(None).expect("test metrics"),
    );
    spawn_proxy_server_with_metrics(proxy, upstream.to_string(), metrics).await
}

async fn search(client: &Client, addr: std::net::SocketAddr, depth: &str) -> reqwest::Response {
    client
        .post(format!("http://{addr}/api/tavily/search"))
        .header("Authorization", format!("Bearer {CORE_BILLING_TOKEN_SECRET}"))
        .json(&serde_json::json!({ "query": "core-lease", "search_depth": depth }))
        .send()
        .await
        .expect("search request")
}

fn settlement_events(runtime: &CoreRuntime) -> Vec<hikari_protocol::LeaseSettlement> {
    runtime
        .spool()
        .next_batch(64, 1_000_000)
        .expect("spool batch")
        .into_iter()
        .filter_map(|record| match record.event {
            hikari_protocol::UsageEvent::LeaseSettlement(settlement) => Some(settlement),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn core_search_decrements_the_local_token_lease_and_spools_settlement() {
    let now = chrono::Utc::now().timestamp();
    let control = spawn_lease_control(GrantMode::Once, 10).await;
    let (upstream_addr, hits) =
        spawn_http_search_mock_with_usage(CORE_BILLING_KEY.to_string()).await;
    let upstream = format!("http://{upstream_addr}");
    let (proxy, runtime, _dir) = core_proxy_with_control(
        core_snapshot(now, 10, unbound_limited_token(), Vec::new()),
        &control.base,
    )
    .await;
    let addr = spawn_core_search(proxy, &upstream).await;

    let response = search(&Client::new(), addr, "basic").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1, "one upstream hit");

    let available = runtime.leases().available(
        LeaseScope::Token,
        CORE_BILLING_TOKEN_ID,
        month_start(now),
        chrono::Utc::now().timestamp(),
    );
    assert_eq!(available.credits, 9, "the block must shrink by the charged credit");
    assert_eq!(available.raw_requests, 9);
    assert_eq!(available.business_calls, 9);
    assert!(
        runtime
            .pending_billing_ids_for_subject(&format!("token:{CORE_BILLING_TOKEN_ID}"))
            .is_empty(),
        "a settled request must not leave pending billing behind"
    );

    let settlements = settlement_events(&runtime);
    assert!(
        settlements.iter().any(|settlement| {
            settlement.reason.as_deref() == Some("request_charge")
                && settlement.consumed.credits == 1
                && settlement.consumed.raw_requests == 1
                && settlement.consumed.business_calls == 1
        }),
        "the terminal charge must spool a lease settlement: {settlements:?}"
    );
    assert!(
        settlements.len() == 1,
        "one terminal settlement per request: {settlements:?}"
    );
}

#[tokio::test]
async fn core_bound_token_decrements_the_account_lease() {
    let now = chrono::Utc::now().timestamp();
    let control = spawn_lease_control(GrantMode::Once, 10).await;
    let (upstream_addr, hits) =
        spawn_http_search_mock_with_usage(CORE_BILLING_KEY.to_string()).await;
    let upstream = format!("http://{upstream_addr}");
    let (proxy, runtime, _dir) = core_proxy_with_control(
        core_snapshot(now, 10, bound_limited_token(), vec![limited_account()]),
        &control.base,
    )
    .await;
    let addr = spawn_core_search(proxy, &upstream).await;

    let response = search(&Client::new(), addr, "basic").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let account = runtime.leases().available(
        LeaseScope::User,
        "usr1",
        month_start(now),
        chrono::Utc::now().timestamp(),
    );
    assert_eq!(account.credits, 9, "a bound token charges its account lease");
    let token = runtime.leases().available(
        LeaseScope::Token,
        CORE_BILLING_TOKEN_ID,
        month_start(now),
        chrono::Utc::now().timestamp(),
    );
    assert_eq!(token.credits, 0, "the bound token has no token-scope lease");
}

#[tokio::test]
async fn core_concurrent_requests_do_not_oversubscribe_the_lease() {
    let now = chrono::Utc::now().timestamp();
    let control = spawn_lease_control(GrantMode::Once, 3).await;
    let (upstream_addr, hits) =
        spawn_http_search_mock_with_usage(CORE_BILLING_KEY.to_string()).await;
    let upstream = format!("http://{upstream_addr}");
    let (proxy, runtime, _dir) = core_proxy_with_control(
        core_snapshot(now, 3, unbound_limited_token(), Vec::new()),
        &control.base,
    )
    .await;
    let addr = spawn_core_search(proxy, &upstream).await;

    let client = Client::new();
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            search(&client, addr, "basic").await.status().as_u16()
        }));
    }
    let mut ok = 0;
    let mut denied = 0;
    for task in tasks {
        match task.await.expect("search task") {
            200 => ok += 1,
            429 => denied += 1,
            other => panic!("unexpected status {other}"),
        }
    }
    assert_eq!(ok, 3, "exactly the granted block is admitted");
    assert_eq!(denied, 3, "the rest fail closed");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    let available = runtime.leases().available(
        LeaseScope::Token,
        CORE_BILLING_TOKEN_ID,
        month_start(now),
        chrono::Utc::now().timestamp(),
    );
    assert_eq!(available.credits, 0);
}

#[tokio::test]
async fn core_requests_a_new_block_when_the_remainder_cannot_cover_the_request() {
    let now = chrono::Utc::now().timestamp();
    let control = spawn_lease_control(GrantMode::Every, 5).await;
    let (upstream_addr, hits) =
        spawn_http_search_mock_with_usage(CORE_BILLING_KEY.to_string()).await;
    let upstream = format!("http://{upstream_addr}");
    let (proxy, runtime, _dir) = core_proxy_with_control(
        core_snapshot(now, 5, unbound_limited_token(), Vec::new()),
        &control.base,
    )
    .await;
    let addr = spawn_core_search(proxy, &upstream).await;

    let client = Client::new();
    // Two advanced searches drain the first block down to one credit.
    for _ in 0..2 {
        let response = search(&client, addr, "advanced").await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }
    let available = runtime.leases().available(
        LeaseScope::Token,
        CORE_BILLING_TOKEN_ID,
        month_start(now),
        chrono::Utc::now().timestamp(),
    );
    assert_eq!(available.credits, 1, "the block is nearly drained");

    // The third request reserves two credits; one credit remains, so the hold asks
    // control for a fresh block instead of failing on the partial lease.
    let response = search(&client, addr, "advanced").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    assert_eq!(
        control.calls.load(Ordering::SeqCst),
        2,
        "one initial grant plus one top-up"
    );
    let request_ids = control.request_ids.lock().expect("request id lock");
    assert_eq!(request_ids.len(), 2);
    assert_ne!(
        request_ids[0], request_ids[1],
        "each logical reservation owns its own request id"
    );
    drop(request_ids);
    let available = runtime.leases().available(
        LeaseScope::Token,
        CORE_BILLING_TOKEN_ID,
        month_start(now),
        chrono::Utc::now().timestamp(),
    );
    assert_eq!(available.credits, 4, "the new block covers the larger request");
}
