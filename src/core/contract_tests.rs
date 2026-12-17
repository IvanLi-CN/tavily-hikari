//! Failure and contract coverage for the core data plane.
//!
//! These tests pin the behavior described by `docs/specs/core-control-plane-split`:
//! expired snapshots stop new admissions while in-flight work finishes, a control outage
//! keeps a valid snapshot serving until the local journal runs out, the usage spool
//! replays after a crash without re-applying acknowledged events, and every lease scope
//! fails closed instead of borrowing capacity.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::response::IntoResponse;
use hikari_protocol::{
    ConfigAccount, ConfigSnapshot, ConfigToken, LeaseDecision, LeasePolicy, LeaseScope,
    LeaseSettlement, LeaseSubject, LeaseSubjects, PROTOCOL_VERSION, QuotaAmounts, QuotaLease,
    QuotaLeaseResponse, QuotaWindow, RequestEvent, ScopeMode, UsageBatch, UsageBatchPayload,
    UsageBatchType, UsageEvent,
};
use sha2::{Digest, Sha256};

use super::cache::{CONFIG_SCHEMA_VERSION, SnapshotSource, compute_config_hash, rfc3339};
use super::client::ControlClient;
use super::lease::{
    DEFAULT_LEASE_JOURNAL_BYTES, LeaseDenial, LeaseJournal, LeaseManager, subjects_for_token,
};
use super::runtime::{CoreRuntime, CoreRuntimeConfig};
use super::spool::{SpoolLimits, UsageSpool};

const INSTANCE: &str = "instance-1";
const TOKEN_SECRET: &str = "th-tok1-secret";

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

fn window(now: i64) -> QuotaWindow {
    QuotaWindow {
        month_start: now - 24 * 60 * 60,
        month_end: now + 24 * 60 * 60,
    }
}

fn policy() -> LeasePolicy {
    LeasePolicy {
        grant_block_credits: 100,
        grant_block_raw_requests: 50,
        grant_block_business_calls: 50,
        lease_ttl_secs: 600,
        control_timeout_ms: 150,
    }
}

fn snapshot(
    now: i64,
    expires_at: i64,
    user_id: Option<&str>,
    token_mode: ScopeMode,
    account_mode: Option<ScopeMode>,
) -> ConfigSnapshot {
    let mut snapshot = ConfigSnapshot {
        protocol_version: PROTOCOL_VERSION,
        config_schema_version: CONFIG_SCHEMA_VERSION,
        revision: 1,
        issued_at: rfc3339(now - 10),
        refresh_after: rfc3339(now + 300),
        expires_at: rfc3339(expires_at),
        signature: None,
        features: ["mcp", "http_tavily", "stream_usage", "affinity"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        lease_policy: policy(),
        tokens: vec![ConfigToken {
            id: "tok1".to_string(),
            secret_sha256: format!("sha256:{:x}", Sha256::digest(TOKEN_SECRET.as_bytes())),
            enabled: true,
            user_id: user_id.map(str::to_string),
            scope_mode: token_mode,
            limits: None,
        }],
        accounts: account_mode
            .map(|mode| ConfigAccount {
                id: "usr1".to_string(),
                enabled: true,
                scope_mode: mode,
                limits: None,
            })
            .into_iter()
            .collect(),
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

fn runtime(dir: &Path) -> Arc<CoreRuntime> {
    CoreRuntime::open(CoreRuntimeConfig::offline(dir.to_path_buf(), INSTANCE)).expect("runtime")
}

fn apply(runtime: &CoreRuntime, snapshot: ConfigSnapshot) {
    let raw = serde_json::to_vec(&snapshot).expect("snapshot json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply snapshot");
}

fn request_event(id: &str) -> UsageEvent {
    UsageEvent::RequestEvent(RequestEvent {
        event_id: id.to_string(),
        request_id: None,
        occurred_at: None,
        token_id: None,
        account_id: None,
        quota_leases: Vec::new(),
        method: Some("POST".to_string()),
        path: Some("/api/tavily/search".to_string()),
        endpoint: None,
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
        latency_ms: None,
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

fn settlement(id: &str) -> UsageEvent {
    UsageEvent::LeaseSettlement(LeaseSettlement {
        event_id: id.to_string(),
        lease_id: "l-1".to_string(),
        scope: LeaseScope::User,
        subject_id: "usr1".to_string(),
        consumed: QuotaAmounts {
            credits: 1,
            raw_requests: 1,
            business_calls: 1,
        },
        released: QuotaAmounts::default(),
        reason: Some("success".to_string()),
    })
}

fn lease(id: &str, scope: LeaseScope, subject: &str, now: i64) -> QuotaLease {
    QuotaLease {
        scope,
        subject_id: subject.to_string(),
        lease_id: id.to_string(),
        granted: QuotaAmounts {
            credits: 100,
            raw_requests: 50,
            business_calls: 50,
        },
        expires_at: now + 600,
    }
}

fn lease_with(
    id: &str,
    scope: LeaseScope,
    subject: &str,
    now: i64,
    granted: QuotaAmounts,
) -> QuotaLease {
    QuotaLease {
        scope,
        subject_id: subject.to_string(),
        lease_id: id.to_string(),
        granted,
        expires_at: now + 600,
    }
}

fn amounts(credits: i64, raw_requests: i64, business_calls: i64) -> QuotaAmounts {
    QuotaAmounts {
        credits,
        raw_requests,
        business_calls,
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock control");
    });
    format!("http://{address}")
}

async fn unavailable_control() -> String {
    serve(
        Router::new()
            .route(
                "/internal/v1/config",
                axum::routing::get(|| async {
                    (axum::http::StatusCode::SERVICE_UNAVAILABLE, "unavailable").into_response()
                }),
            )
            .route(
                "/internal/v1/quota/lease",
                axum::routing::post(|| async {
                    (axum::http::StatusCode::SERVICE_UNAVAILABLE, "unavailable").into_response()
                }),
            ),
    )
    .await
}

/// First lease request answers `granted`; every later request reports control unavailable.
async fn grant_then_unavailable(leases: Vec<QuotaLease>) -> String {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = QuotaLeaseResponse {
        protocol_version: PROTOCOL_VERSION,
        request_id: "req-1".to_string(),
        decision: LeaseDecision::Granted,
        leases,
        snapshot_revision: 1,
        denied_scope: None,
        reason: None,
        retry_after_secs: 0,
    };
    serve(Router::new().route(
        "/internal/v1/quota/lease",
        axum::routing::post(move || {
            let calls = calls.clone();
            let response = response.clone();
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    (axum::http::StatusCode::OK, axum::Json(response)).into_response()
                } else {
                    (axum::http::StatusCode::SERVICE_UNAVAILABLE, "unavailable").into_response()
                }
            }
        }),
    ))
    .await
}

/// First lease request answers `granted`; later requests answer `429 quota_exhausted`.
async fn grant_then_denied(leases: Vec<QuotaLease>) -> String {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = QuotaLeaseResponse {
        protocol_version: PROTOCOL_VERSION,
        request_id: "req-1".to_string(),
        decision: LeaseDecision::Granted,
        leases,
        snapshot_revision: 1,
        denied_scope: None,
        reason: None,
        retry_after_secs: 0,
    };
    serve(Router::new().route(
        "/internal/v1/quota/lease",
        axum::routing::post(move || {
            let calls = calls.clone();
            let response = response.clone();
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    (axum::http::StatusCode::OK, axum::Json(response)).into_response()
                } else {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        axum::Json(serde_json::json!({
                            "protocol_version": PROTOCOL_VERSION,
                            "code": "quota_exhausted",
                            "message": "quota lease denied",
                            "retryable": true,
                            "details": {"denied_scope": "token"}
                        })),
                    )
                        .into_response()
                }
            }
        }),
    ))
    .await
}

fn manager(dir: &Path, base: String, now: i64) -> LeaseManager {
    let client = ControlClient::new(&base, Some("token".to_string()), INSTANCE).expect("client");
    LeaseManager::new(
        dir,
        Some(client),
        policy(),
        INSTANCE,
        DEFAULT_LEASE_JOURNAL_BYTES,
        now,
    )
    .expect("manager")
}

fn usage_batch(batch_id: &str, events: Vec<UsageEvent>) -> UsageBatch {
    let now = now_ts();
    UsageBatch {
        protocol_version: PROTOCOL_VERSION,
        message_id: format!("msg-{batch_id}"),
        sent_at: rfc3339(now),
        message_type: UsageBatchType::UsageBatch,
        instance_id: INSTANCE.to_string(),
        payload: UsageBatchPayload {
            batch_id: batch_id.to_string(),
            core_version: "test".to_string(),
            events,
        },
    }
}

fn batch_from(batch_id: &str, records: Vec<super::spool::SpoolRecord>) -> UsageBatch {
    usage_batch(
        batch_id,
        records.into_iter().map(|record| record.event).collect(),
    )
}

fn default_limits() -> SpoolLimits {
    SpoolLimits {
        segment_bytes: 64 * 1024,
        max_bytes: 8 * 1024 * 1024,
        max_age_secs: 24 * 60 * 60,
    }
}

#[test]
fn expired_snapshot_stops_admission_while_inflight_requests_complete() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let now = now_ts();
    apply(
        &runtime,
        snapshot(
            now,
            now + 60,
            Some("usr1"),
            ScopeMode::Unlimited,
            Some(ScopeMode::Limited),
        ),
    );
    assert!(runtime.is_ready_at(now));
    assert!(runtime.authenticate_token(TOKEN_SECRET, now).is_some());

    let expired_at = now + 61;
    assert!(!runtime.is_ready_at(expired_at));
    assert!(runtime.snapshot_at(expired_at).is_none());
    assert!(
        runtime
            .authenticate_token(TOKEN_SECRET, expired_at)
            .is_none()
    );
    assert_eq!(runtime.state_name(expired_at), "starting");

    let (first, second) = (runtime.track_inflight(), runtime.track_inflight());
    assert_eq!(runtime.inflight(), 2);
    // The request that started before expiry still records its terminal event.
    runtime.record_usage(request_event("inflight-1"));
    assert_eq!(runtime.spool().status().unacked_events, 1);
    drop(first);
    drop(second);
    assert_eq!(runtime.inflight(), 0);
}

#[tokio::test]
async fn control_outage_keeps_snapshot_ready_and_limited_leases_fail_closed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = unavailable_control().await;
    let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), INSTANCE);
    config.control_url = Some(base);
    let runtime = CoreRuntime::open(config).expect("runtime");
    let now = now_ts();
    apply(
        &runtime,
        snapshot(
            now,
            now + 1_800,
            Some("usr1"),
            ScopeMode::Unlimited,
            Some(ScopeMode::Limited),
        ),
    );
    assert!(runtime.is_ready());
    let token = runtime
        .authenticate_token(TOKEN_SECRET, now)
        .expect("authenticated token");

    let denied = runtime
        .reserve_lease(&token, amounts(1, 1, 1), window(now), "api:search")
        .await
        .expect_err("no local lease and control is down");
    assert!(
        matches!(denied, LeaseDenial::Unavailable(_)),
        "limited scope must fail closed, got {denied:?}"
    );

    runtime.record_usage(request_event("outage-1"));
    runtime.record_usage(settlement("outage-2"));
    let status = runtime.status();
    assert!(status.ready);
    assert_eq!(status.spool.unacked_events, 2);
    assert_eq!(status.config_revision, 1);
}

#[tokio::test]
async fn lease_exhaustion_after_control_outage_fails_closed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = now_ts();
    let base = grant_then_unavailable(vec![lease("l-1", LeaseScope::User, "usr1", now)]).await;
    let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), INSTANCE);
    config.control_url = Some(base);
    let runtime = CoreRuntime::open(config).expect("runtime");
    apply(
        &runtime,
        snapshot(
            now,
            now + 1_800,
            Some("usr1"),
            ScopeMode::Unlimited,
            Some(ScopeMode::Limited),
        ),
    );
    let token = runtime
        .authenticate_token(TOKEN_SECRET, now)
        .expect("authenticated token");

    let granted = runtime
        .reserve_lease(&token, amounts(100, 50, 50), window(now), "api:search")
        .await
        .expect("first grant");
    assert_eq!(granted.consumptions.len(), 1);
    assert_eq!(granted.consumptions[0].scope, LeaseScope::User);

    let denied = runtime
        .reserve_lease(&token, amounts(1, 1, 1), window(now), "api:search")
        .await
        .expect_err("granted block is exhausted and control is down");
    assert!(
        matches!(denied, LeaseDenial::Unavailable(_)),
        "exhausted lease must fail closed, got {denied:?}"
    );
}

#[tokio::test]
async fn usage_batch_resend_after_crash_is_absorbed_by_event_ids() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = now_ts();
    let seen = Arc::new(Mutex::new(HashSet::<String>::new()));
    let handler_seen = seen.clone();
    let base = serve(Router::new().route(
        "/internal/v1/usage/batch",
        axum::routing::post(move |axum::Json(batch): axum::Json<UsageBatch>| {
            let seen = handler_seen.clone();
            async move {
                let mut seen = seen.lock().expect("dedupe lock");
                let mut accepted = 0_usize;
                for event in &batch.payload.events {
                    if seen.insert(super::spool::event_id(event).to_string()) {
                        accepted += 1;
                    }
                }
                let duplicates = batch.payload.events.len() - accepted;
                (
                    axum::http::StatusCode::ACCEPTED,
                    axum::Json(serde_json::json!({
                        "protocol_version": PROTOCOL_VERSION,
                        "batch_id": batch.payload.batch_id,
                        "batch_created": accepted > 0,
                        "accepted_events": accepted,
                        "duplicate_events": duplicates
                    })),
                )
            }
        }),
    ))
    .await;
    let client = ControlClient::new(&base, None, INSTANCE).expect("client");

    let spool = UsageSpool::open(dir.path(), default_limits()).expect("spool");
    spool.append(request_event("evt-1"), now).expect("append");
    spool.append(settlement("evt-2"), now).expect("append");
    let first_batch = batch_from("batch-1", spool.next_batch(10, 1_000_000).expect("batch"));
    let first = client
        .usage_batch(&first_batch)
        .await
        .expect("first upload");
    assert_eq!(first.accepted_events, 2);
    assert_eq!(first.duplicate_events, 0);

    // Simulate a crash after control committed but before the local ack.
    drop(spool);
    let reopened = UsageSpool::open(dir.path(), default_limits()).expect("reopen");
    let replay = reopened.next_batch(10, 1_000_000).expect("replay");
    assert_eq!(replay.len(), 2, "unacknowledged events must replay");
    let replayed = client
        .usage_batch(&batch_from("batch-2", replay.clone()))
        .await
        .expect("resend after crash");
    assert_eq!(replayed.accepted_events, 0);
    assert_eq!(replayed.duplicate_events, 2);

    let through = replay.last().expect("record").seq;
    reopened.ack(through).expect("ack");
    drop(reopened);
    let reopened = UsageSpool::open(dir.path(), default_limits()).expect("reopen after ack");
    assert!(
        reopened
            .next_batch(10, 1_000_000)
            .expect("batch after ack")
            .is_empty()
    );
}

#[test]
fn capacity_eviction_count_survives_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = now_ts();
    let limits = SpoolLimits {
        segment_bytes: 220,
        max_bytes: 260,
        max_age_secs: 3_600,
    };
    let spool = UsageSpool::open(dir.path(), limits).expect("spool");
    for index in 0..10 {
        spool
            .append(request_event(&format!("evt-{index}")), now)
            .expect("append");
    }
    let dropped = spool.status().dropped_total;
    assert!(dropped > 0, "capacity pressure must count evictions");
    // `ack.json` is the durable checkpoint; the counter is persisted with it.
    spool.ack(0).expect("ack checkpoint");
    drop(spool);

    let reopened = UsageSpool::open(dir.path(), limits).expect("reopen");
    assert_eq!(reopened.status().dropped_total, dropped);
}

#[tokio::test]
async fn token_scope_only_lease_drains_and_then_fails_closed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = now_ts();
    let base = grant_then_denied(vec![lease_with(
        "l-token",
        LeaseScope::Token,
        "tok-1",
        now,
        amounts(1, 1, 1),
    )])
    .await;
    let manager = manager(dir.path(), base, now);
    let subjects = subjects_for_token(
        "tok-1",
        None,
        ScopeMode::Limited,
        ScopeMode::Absent,
        amounts(1, 1, 1),
    );

    let reservation = manager
        .reserve(&subjects, 1, window(now), now, "api:search")
        .await
        .expect("token block covers the request");
    assert_eq!(reservation.consumptions.len(), 1);
    assert_eq!(reservation.consumptions[0].scope, LeaseScope::Token);
    assert_eq!(
        manager
            .available(LeaseScope::Token, "tok-1", window(now).month_start, now)
            .credits,
        0
    );

    let denied = manager
        .reserve(&subjects, 1, window(now), now, "api:search")
        .await
        .expect_err("token block has no remaining credits");
    assert!(
        matches!(denied, LeaseDenial::QuotaExhausted { .. }),
        "denied scope must surface quota exhaustion, got {denied:?}"
    );
    assert_eq!(manager.denied_total(), 1);
}

#[tokio::test]
async fn any_limited_scope_without_capacity_denies_the_whole_bundle() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = now_ts();
    // Control grants the user block but omits the token lease entirely.
    let base = grant_then_unavailable(vec![lease("l-user", LeaseScope::User, "usr1", now)]).await;
    let manager = manager(dir.path(), base, now);
    let subjects = LeaseSubjects {
        user: Some(LeaseSubject {
            id: Some("usr1".to_string()),
            mode: ScopeMode::Limited,
            requested: Some(amounts(1, 1, 1)),
        }),
        token: Some(LeaseSubject {
            id: Some("tok-1".to_string()),
            mode: ScopeMode::Limited,
            requested: Some(amounts(1, 1, 1)),
        }),
    };

    let denied = manager
        .reserve(&subjects, 1, window(now), now, "api:search")
        .await
        .expect_err("the token scope is not covered");
    assert!(
        matches!(denied, LeaseDenial::NoLocalLease { .. }),
        "a missing scope must deny the bundle, got {denied:?}"
    );
    assert_eq!(manager.denied_total(), 1);
    // Nothing in the granted user block was consumed by the rejected bundle.
    assert_eq!(
        manager
            .available(LeaseScope::User, "usr1", window(now).month_start, now)
            .credits,
        100
    );
    assert_eq!(
        manager
            .available(LeaseScope::Token, "tok-1", window(now).month_start, now)
            .credits,
        0
    );
}

#[tokio::test]
async fn user_limited_token_unlimited_requests_only_the_user_scope() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = now_ts();
    let base = grant_then_unavailable(vec![lease("l-user", LeaseScope::User, "usr1", now)]).await;
    let manager = manager(dir.path(), base, now);
    let subjects = subjects_for_token(
        "tok-1",
        Some("usr1"),
        ScopeMode::Unlimited,
        ScopeMode::Limited,
        amounts(1, 1, 1),
    );
    let reservation = manager
        .reserve(&subjects, 1, window(now), now, "api:search")
        .await
        .expect("user block covers the request");
    assert_eq!(reservation.consumptions.len(), 1);
    assert_eq!(reservation.consumptions[0].scope, LeaseScope::User);
    assert_eq!(
        manager
            .available(LeaseScope::Token, "tok-1", window(now).month_start, now)
            .credits,
        0
    );
}

#[tokio::test]
async fn unbound_unlimited_token_needs_no_lease() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = now_ts();
    let manager = LeaseManager::new(
        dir.path(),
        None,
        policy(),
        INSTANCE,
        DEFAULT_LEASE_JOURNAL_BYTES,
        now,
    )
    .expect("manager");
    let subjects = subjects_for_token(
        "tok-1",
        None,
        ScopeMode::Unlimited,
        ScopeMode::Absent,
        amounts(1, 1, 1),
    );
    let reservation = manager
        .reserve(&subjects, 1, window(now), now, "api:search")
        .await
        .expect("unlimited token scope needs no lease");
    assert!(reservation.consumptions.is_empty());
}

#[test]
fn expired_lease_returns_no_capacity_and_emits_no_settlement() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = 1_800_000_000_i64;
    let window = window(now);
    let mut journal =
        LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("open");
    journal
        .grant(&lease("l-1", LeaseScope::User, "usr1", now), window, now)
        .expect("grant");
    journal
        .consume("l-1", amounts(10, 5, 5), None, now)
        .expect("consume");
    let outstanding = journal.available(LeaseScope::User, "usr1", window.month_start, now);
    assert_eq!(outstanding.credits, 90);

    let expired = journal.expire(now + 601).expect("expire");
    assert_eq!(expired, vec!["l-1".to_string()]);
    assert_eq!(
        journal
            .available(LeaseScope::User, "usr1", window.month_start, now + 601)
            .credits,
        0
    );
    drop(journal);

    let mut reopened =
        LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now + 700).expect("reopen");
    assert_eq!(
        reopened
            .available(LeaseScope::User, "usr1", window.month_start, now + 700)
            .credits,
        0
    );
    let closed = reopened
        .leases()
        .find(|lease| lease.lease_id == "l-1")
        .expect("lease still recorded for audit");
    assert_eq!(closed.released.credits, 90);
    assert_eq!(closed.outstanding().credits, 0);
    // Replayed expiry is terminal: it is not reopened or refunded again.
    assert!(
        reopened
            .expire(now + 700)
            .expect("replayed expire")
            .is_empty()
    );
}

#[test]
fn authenticate_token_rejects_a_bound_token_whose_account_is_disabled() {
    let now = now_ts();
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let mut snap = snapshot(
        now,
        now + 1_800,
        Some("usr1"),
        ScopeMode::Unlimited,
        Some(ScopeMode::Limited),
    );
    snap.accounts[0].enabled = false;
    snap.config_hash = compute_config_hash(&snap);
    apply(&runtime, snap);

    assert!(
        runtime.authenticate_token(TOKEN_SECRET, now).is_none(),
        "a disabled account must reject its bound tokens"
    );
}

#[test]
fn authenticate_token_rejects_a_bound_token_whose_account_is_missing() {
    let now = now_ts();
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    apply(
        &runtime,
        snapshot(now, now + 1_800, Some("usr1"), ScopeMode::Unlimited, None),
    );

    assert!(
        runtime.authenticate_token(TOKEN_SECRET, now).is_none(),
        "a bound token without its account fails closed as a disabled account"
    );
}

#[test]
fn authenticate_token_accepts_an_unbound_token_without_an_account() {
    let now = now_ts();
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    apply(
        &runtime,
        snapshot(now, now + 1_800, None, ScopeMode::Limited, None),
    );

    assert!(
        runtime.authenticate_token(TOKEN_SECRET, now).is_some(),
        "an unbound token needs no account"
    );
}

#[test]
fn snapshot_limits_are_read_for_the_token_and_account() {
    let now = now_ts();
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let mut snap = snapshot(
        now,
        now + 1_800,
        Some("usr1"),
        ScopeMode::Unlimited,
        Some(ScopeMode::Limited),
    );
    snap.tokens[0].limits = Some(serde_json::json!({
        "raw_requests_hour": 5,
        "business_calls_1h": 9,
    }));
    snap.accounts[0].limits = Some(serde_json::json!({"business_calls_1h": 11}));
    snap.config_hash = compute_config_hash(&snap);
    apply(&runtime, snap);

    assert_eq!(runtime.token_hourly_request_limit("tok1"), Some(5));
    assert_eq!(runtime.token_business_calls_1h_limit("tok1"), Some(9));
    assert_eq!(runtime.account_business_calls_1h_limit("usr1"), Some(11));
    assert_eq!(runtime.token_hourly_request_limit("missing"), None);
}

#[tokio::test]
async fn local_quota_verdict_maps_the_business_calls_dimension() {
    let dir = tempfile::tempdir().expect("temp dir");
    let now = now_ts();
    let granted = lease_with("l-token", LeaseScope::Token, "tok1", now, amounts(0, 0, 7));
    let base = grant_then_unavailable(vec![granted]).await;
    let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), INSTANCE);
    config.control_url = Some(base);
    let runtime = CoreRuntime::open(config).expect("runtime");
    apply(
        &runtime,
        snapshot(now, now + 1_800, None, ScopeMode::Limited, None),
    );
    runtime
        .ensure_quota_block("tok1", "preflight")
        .await
        .expect("control grants the token block");

    let verdict = runtime
        .quota_verdict_for_token("tok1", now)
        .expect("token is in the snapshot");
    assert_eq!(
        verdict.hourly_limit, 7,
        "the hourly window carries the business-call lease, not raw requests"
    );
}
