use super::*;
use crate::core::cache::compute_config_hash;
use hikari_protocol::QuotaLease;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

async fn mock_control(status: axum::http::StatusCode) -> String {
    use axum::response::IntoResponse;
    let app = axum::Router::new().route(
        "/internal/v1/config",
        axum::routing::get(move || async move { (status, "unavailable").into_response() }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock control");
    });
    format!("http://{address}")
}

fn snapshot(revision: u64, now: i64, desired_keys: bool) -> ConfigSnapshot {
    let full_token = "th-tok1-secret";
    ConfigSnapshot {
        protocol_version: PROTOCOL_VERSION,
        config_schema_version: CONFIG_SCHEMA_VERSION,
        revision,
        issued_at: rfc3339(now),
        refresh_after: rfc3339(now + 900),
        expires_at: rfc3339(now + 1800),
        signature: None,
        features: features(),
        lease_policy: default_lease_policy(),
        tokens: vec![ConfigToken {
            id: "tok1".to_string(),
            secret_sha256: format!("sha256:{:x}", Sha256::digest(full_token.as_bytes())),
            enabled: true,
            user_id: Some("usr1".to_string()),
            scope_mode: ScopeMode::Unlimited,
            limits: None,
        }],
        accounts: vec![ConfigAccount {
            id: "usr1".to_string(),
            enabled: true,
            scope_mode: ScopeMode::Limited,
            limits: None,
        }],
        keys: if desired_keys {
            vec![ConfigKey {
                id: "key1".to_string(),
                secret: "tvly-secret".to_string(),
                status: "active".to_string(),
                quota_limit: None,
                quota_remaining: Some(10),
                quota_synced_at: None,
                transient_backoff: None,
            }]
        } else {
            Vec::new()
        },
        settings: serde_json::json!({
            "request_rate_limit": 12,
            "trusted_proxy_cidrs": ["10.0.0.0/8"],
        }),
        routing: serde_json::json!({
            "rebalance_mcp_enabled": true,
            "mcp_session_affinity_key_count": 3
        }),
        upstream: serde_json::json!({}),
        forward_proxy: None,
        retention: serde_json::json!({}),
        affinity_epoch: 4,
        config_hash: String::new(),
    }
}

fn runtime(dir: &Path) -> Arc<CoreRuntime> {
    CoreRuntime::open(CoreRuntimeConfig::offline(dir.to_path_buf(), "instance-1")).expect("runtime")
}

#[test]
fn offline_runtime_is_not_ready_without_a_snapshot_then_becomes_ready() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    assert!(!runtime.is_ready());
    let now = now_ts();
    let mut snapshot = snapshot(1, now, true);
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");
    assert!(runtime.is_ready());
    assert_eq!(runtime.status().config_revision, 1);
    assert_eq!(
        runtime
            .snapshot()
            .expect("snapshot")
            .snapshot
            .affinity_epoch,
        4
    );
}

#[test]
fn snapshot_authenticates_token_and_selects_key() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let now = now_ts();
    let mut snapshot = snapshot(1, now, true);
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");

    let token = runtime
        .authenticate_token("th-tok1-secret", now)
        .expect("token");
    assert_eq!(token.token_id, "tok1");
    assert_eq!(token.user_id.as_deref(), Some("usr1"));
    assert!(runtime.authenticate_token("th-tok1-wrong", now).is_none());

    let settings = runtime.settings().expect("settings");
    assert_eq!(settings.request_rate_limit, 12);
    assert!(settings.rebalance_mcp_enabled);
    assert_eq!(settings.mcp_session_affinity_key_count, 3);

    let key = runtime.select_key(None, now).expect("key");
    assert_eq!(key.id, "key1");
    assert!(runtime.select_key(Some("key1"), now).is_none());
}

#[test]
fn rotation_and_pinned_lookup_reject_quarantined_and_depleted_keys() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let now = now_ts();
    let mut snapshot = snapshot(1, now, false);
    let key = |id: &str, status: &str| ConfigKey {
        id: id.to_string(),
        secret: format!("tvly-{id}"),
        status: status.to_string(),
        quota_limit: None,
        quota_remaining: Some(10),
        quota_synced_at: None,
        transient_backoff: None,
    };
    let mut backed_off = key("key-backoff", "active");
    backed_off.transient_backoff = Some(serde_json::json!([{
        "scope": "key",
        "cooldown_until": now + 600,
        "retry_after_secs": 600
    }]));
    snapshot.keys = vec![
        key("key-active", "active"),
        key("key-quarantined", KEY_HEALTH_QUARANTINED),
        key("key-depleted", KEY_HEALTH_LOW_QUOTA_DEPLETED),
        backed_off,
    ];
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");

    assert_eq!(
        runtime.select_key(None, now).expect("active key").id,
        "key-active"
    );
    assert!(runtime.key_by_id("key-quarantined", now).is_none());
    assert!(runtime.key_by_id("key-depleted", now).is_none());
    assert!(
        runtime.key_by_id("key-backoff", now).is_some(),
        "a pinned lookup bypasses rotation transient backoff"
    );
    assert!(
        runtime.select_key(None, now).map(|key| key.id) != Some("key-backoff".to_string()),
        "rotation still skips a backed-off key"
    );
}

/// An excess charge that outgrows the local lease journal must still reach control:
/// the uncovered credits become a durable debt event, and a retry of the same
/// reservation neither consumes nor spools again.
#[test]
fn settle_quota_charge_spools_uncovered_excess_as_debt() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let now = now_ts();
    let mut snapshot = snapshot(1, now, true);
    snapshot.tokens = vec![ConfigToken {
        id: "tok-excess".to_string(),
        secret_sha256: format!("sha256:{:x}", Sha256::digest(b"th-tok-excess-secret")),
        enabled: true,
        user_id: None,
        scope_mode: ScopeMode::Limited,
        limits: None,
    }];
    snapshot.accounts = Vec::new();
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");

    // The lease journal lives in the same state directory; stop the runtime first so
    // the test can write the grant and reservation directly.
    let window = QuotaWindow {
        month_start: month_start_utc(now),
        month_end: month_end_utc(now),
    };
    let mut reservation = LeaseReservation::default();
    drop(runtime);
    let dir_leases = dir.path().join("leases");
    {
        let mut journal = super::super::lease::LeaseJournal::open(
            &dir_leases,
            super::super::lease::DEFAULT_LEASE_JOURNAL_BYTES,
            now,
        )
        .expect("journal");
        journal
            .grant(
                &QuotaLease {
                    scope: LeaseScope::Token,
                    subject_id: "tok-excess".to_string(),
                    lease_id: "lease-excess".to_string(),
                    granted: QuotaAmounts {
                        credits: 100,
                        raw_requests: 10,
                        business_calls: 10,
                    },
                    expires_at: now + 600,
                },
                window,
                now,
            )
            .expect("grant");
        journal
            .consume(
                "lease-excess",
                QuotaAmounts {
                    credits: 100,
                    raw_requests: 1,
                    business_calls: 1,
                },
                None,
                now,
            )
            .expect("reserve");
    }
    let runtime = CoreRuntime::open(CoreRuntimeConfig::offline(
        dir.path().to_path_buf(),
        "instance-1",
    ))
    .expect("reopen");
    reservation
        .consumptions
        .push(super::super::lease::LeaseConsumption {
            lease_id: "lease-excess".to_string(),
            scope: LeaseScope::Token,
            subject_id: "tok-excess".to_string(),
            consumed: QuotaAmounts {
                credits: 100,
                raw_requests: 1,
                business_calls: 1,
            },
        });

    let actual = QuotaAmounts {
        credits: 120,
        raw_requests: 1,
        business_calls: 1,
    };
    runtime
        .settle_quota_charge("tok-excess", actual, &reservation, now)
        .expect("first settlement");
    runtime
        .settle_quota_charge("tok-excess", actual, &reservation, now + 1)
        .expect("retried settlement");

    let events = runtime
        .spool()
        .replay()
        .expect("spool")
        .into_iter()
        .map(|record| record.event)
        .collect::<Vec<_>>();
    let debts = events
        .iter()
        .filter_map(|event| match event {
            UsageEvent::RequestEvent(request)
                if request.operational_class.as_deref()
                    == Some(OPERATIONAL_CLASS_QUOTA_EXCESS_DEBT) =>
            {
                Some(request)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(debts.len(), 1, "one debt event per reservation: {events:?}");
    assert_eq!(
        debts[0].credits,
        Some(20),
        "the uncovered excess is recorded"
    );
    assert_eq!(debts[0].token_id.as_deref(), Some("tok-excess"));
    assert_eq!(
        debts[0].request_id.as_deref(),
        Some(reservation.reservation_id.as_str())
    );
    assert_eq!(
        debts[0].event_id,
        format!("debt-{}-token-tok-excess", reservation.reservation_id)
    );
    let settlements = events
        .iter()
        .filter(|event| matches!(event, UsageEvent::LeaseSettlement(_)))
        .count();
    assert_eq!(settlements, 1, "the retried settle does not re-spool");
}

#[test]
fn draining_desired_state_fails_readiness_after_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let now = now_ts();
    let mut snapshot = snapshot(1, now, true);
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");
    assert!(runtime.is_ready());
    runtime.begin_drain().expect("drain");
    assert!(!runtime.is_ready());

    let reopened = CoreRuntime::open(CoreRuntimeConfig::offline(
        dir.path().to_path_buf(),
        "instance-1",
    ))
    .expect("reopen");
    assert_eq!(reopened.desired_state(), DesiredState::Draining);
    assert!(!reopened.is_ready());
}

#[test]
fn retired_drain_persists_deadline_and_never_becomes_ready_after_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let now = now_ts();
    let mut snapshot = snapshot(1, now, true);
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");
    assert!(runtime.is_ready());

    let duplicate = runtime
        .apply_drain(DesiredState::Retired, Some(now + 60), "req-retire")
        .expect("retire");
    assert!(!duplicate);
    assert!(!runtime.is_ready());
    assert_eq!(runtime.status().drain_deadline, Some(now + 60));

    // Replaying the same request id is idempotent and keeps the original deadline.
    assert!(
        runtime
            .apply_drain(DesiredState::Retired, None, "req-retire")
            .expect("repeat")
    );
    assert_eq!(runtime.status().drain_deadline, Some(now + 60));

    let reopened = CoreRuntime::open(CoreRuntimeConfig::offline(
        dir.path().to_path_buf(),
        "instance-1",
    ))
    .expect("reopen");
    assert_eq!(reopened.desired_state(), DesiredState::Retired);
    assert_eq!(reopened.status().drain_deadline, Some(now + 60));
    assert!(!reopened.is_ready());
    assert_eq!(reopened.state_name(now), "retired");
}

#[test]
fn heartbeat_active_does_not_resurrect_a_drained_instance() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let now = now_ts();
    let mut snapshot = snapshot(1, now, true);
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");
    runtime
        .apply_drain(DesiredState::Retired, Some(now + 60), "req-retire")
        .expect("retire");

    // The global control state is still `active`; the heartbeat response must not
    // overwrite the per-instance retired state or its drain deadline.
    assert!(!runtime.apply_heartbeat_fields(DesiredState::Active, None, 0, 0));
    assert_eq!(runtime.desired_state(), DesiredState::Retired);
    assert_eq!(runtime.status().drain_deadline, Some(now + 60));
    assert!(!runtime.is_ready());
}

#[test]
fn usage_events_are_spooled_and_offsets_survive_reopen() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    runtime.record_usage(UsageEvent::RequestEvent(hikari_protocol::RequestEvent {
        event_id: "e-1".to_string(),
        request_id: None,
        occurred_at: None,
        token_id: None,
        account_id: None,
        quota_leases: Vec::new(),
        method: None,
        path: None,
        endpoint: None,
        request_kind: None,
        upstream_operation: None,
        counts_business_quota: None,
        gateway_mode: None,
        experiment_variant: None,
        proxy_session_id: None,
        routing_subject_hash: None,
        outcome: "success".to_string(),
        http_status: None,
        tavily_status: None,
        failure_kind: None,
        credits: None,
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
    }));
    assert_eq!(runtime.status().spool.unacked_events, 1);
    let reopened = CoreRuntime::open(CoreRuntimeConfig::offline(
        dir.path().to_path_buf(),
        "instance-1",
    ))
    .expect("reopen");
    let batch = reopened.spool().next_batch(10, 1_000_000).expect("batch");
    assert_eq!(batch.len(), 1);
    reopened.spool().ack(1).expect("ack");
    assert_eq!(reopened.status().spool.unacked_events, 0);
}

/// A batch control rejects permanently must not wedge the ones behind it: the rejected
/// range is recorded with its ids, the cursor advances, and the next batch still uploads.
#[tokio::test]
async fn a_poison_batch_is_dropped_and_the_good_one_behind_it_uploads() {
    let dir = tempfile::tempdir().expect("temp dir");
    let poison_calls = Arc::new(AtomicUsize::new(0));
    let good_batches = Arc::new(AtomicUsize::new(0));
    let app = {
        let poison_calls = poison_calls.clone();
        let good_batches = good_batches.clone();
        axum::Router::new().route(
            "/internal/v1/usage/batch",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let poison_calls = poison_calls.clone();
                let good_batches = good_batches.clone();
                async move { panic_free_batch(&body, &poison_calls, &good_batches) }
            }),
        )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock control");
    });

    let runtime = CoreRuntime::open({
        let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), "instance-1");
        config.control_url = Some(format!("http://{address}"));
        config.control_token = Some("secret".to_string());
        config
    })
    .expect("runtime");

    // Two events spooled together, uploaded as two separate batches so the poison one can
    // be rejected on its own without blocking the other.
    runtime.record_usage(probe_request_event("poison"));
    runtime.record_usage(probe_request_event("good"));
    let spool = runtime.spool();
    let poison = spool.next_batch(1, 1_000_000).expect("poison batch");
    let good = spool
        .next_batch(10, 1_000_000)
        .expect("good batch")
        .into_iter()
        .filter(|record| record.event_id != "poison")
        .collect::<Vec<_>>();
    assert_eq!(poison.len(), 1);
    assert_eq!(good.len(), 1);

    runtime
        .upload_spool_for_test(&poison)
        .await
        .expect("poison attempt");
    let dropped = runtime.spool().dropped_batches();
    assert_eq!(dropped.len(), 1, "the rejection is reported");
    assert_eq!(dropped[0].event_ids, vec!["poison".to_string()]);
    assert_eq!(dropped[0].reason, "invalid_payload");
    assert_eq!(poison_calls.load(AtomicOrdering::SeqCst), 1);

    runtime
        .upload_spool_for_test(&good)
        .await
        .expect("good attempt");
    assert_eq!(
        good_batches.load(AtomicOrdering::SeqCst),
        1,
        "the batch after the poison one is uploaded"
    );
    assert_eq!(runtime.status().spool.unacked_events, 0);
    assert_eq!(runtime.spool().dropped_batches().len(), 1);
}

fn probe_request_event(id: &str) -> UsageEvent {
    let mut event = hikari_protocol::RequestEvent {
        event_id: "e-1".to_string(),
        request_id: None,
        occurred_at: None,
        token_id: None,
        account_id: None,
        quota_leases: Vec::new(),
        method: None,
        path: None,
        endpoint: None,
        request_kind: None,
        upstream_operation: None,
        counts_business_quota: None,
        gateway_mode: None,
        experiment_variant: None,
        proxy_session_id: None,
        routing_subject_hash: None,
        outcome: "success".to_string(),
        http_status: None,
        tavily_status: None,
        failure_kind: None,
        credits: None,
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
    };
    event.event_id = id.to_string();
    UsageEvent::RequestEvent(event)
}

fn panic_free_batch(
    body: &serde_json::Value,
    poison_calls: &Arc<AtomicUsize>,
    good_batches: &Arc<AtomicUsize>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let poison = body["payload"]["events"].as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| event["event_id"] == serde_json::json!("poison"))
    });
    if poison {
        poison_calls.fetch_add(1, AtomicOrdering::SeqCst);
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "protocol_version": PROTOCOL_VERSION,
                "code": "invalid_payload",
                "message": "poison batch",
                "details": serde_json::Value::Null,
                "retryable": false
            })),
        )
            .into_response();
    }
    good_batches.fetch_add(1, AtomicOrdering::SeqCst);
    axum::Json(serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "batch_id": body["payload"]["batch_id"],
        "batch_created": true,
        "accepted_events": 1,
        "duplicate_events": 0
    }))
    .into_response()
}

#[test]
fn expired_snapshot_no_longer_authenticates_or_readies() {
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = runtime(dir.path());
    let now = now_ts();
    let mut snapshot = snapshot(1, now, true);
    snapshot.expires_at = rfc3339(now + 1);
    snapshot.refresh_after = rfc3339(now);
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");
    assert!(runtime.authenticate_token("th-tok1-secret", now).is_some());
    assert!(
        runtime
            .authenticate_token("th-tok1-secret", now + 60)
            .is_none()
    );
    assert!(!runtime.is_ready_at(now + 60));
}

#[tokio::test]
async fn control_outage_keeps_a_valid_cached_snapshot_ready() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = mock_control(axum::http::StatusCode::SERVICE_UNAVAILABLE).await;
    let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), "instance-1");
    config.control_url = Some(base);
    let runtime = CoreRuntime::open(config).expect("runtime");
    let now = now_ts();
    let mut snapshot = snapshot(1, now, true);
    snapshot.config_hash = compute_config_hash(&snapshot);
    let raw = serde_json::to_vec(&snapshot).expect("json");
    runtime
        .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
        .expect("apply");

    let error = runtime.pull_config().await.expect_err("control is down");
    assert!(error.is_unavailable());
    assert!(runtime.is_ready());
    assert!(runtime.authenticate_token("th-tok1-secret", now).is_some());
}
