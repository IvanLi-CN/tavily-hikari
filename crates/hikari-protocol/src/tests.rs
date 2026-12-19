use super::*;
use serde::Serialize;
use serde::de::DeserializeOwned;

const REGISTER: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/core-control-plane-split/contracts/fixtures/register.v1.json"
));
const HEARTBEAT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/core-control-plane-split/contracts/fixtures/heartbeat.v1.json"
));
const HEARTBEAT_RESPONSE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/core-control-plane-split/contracts/fixtures/heartbeat-response.v1.json"
));
const CONFIG_SNAPSHOT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/core-control-plane-split/contracts/fixtures/config-snapshot.v1.json"
));
const QUOTA_LEASE_REQUEST: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/core-control-plane-split/contracts/fixtures/quota-lease-request.v1.json"
));
const QUOTA_LEASE_RESPONSE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/core-control-plane-split/contracts/fixtures/quota-lease-response.v1.json"
));
const USAGE_BATCH: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/core-control-plane-split/contracts/fixtures/usage-batch.v1.json"
));
const ERROR: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/core-control-plane-split/contracts/fixtures/error.v1.json"
));

/// Parses a fixture, serializes it back, reparses the result, and asserts the
/// typed values are stable across the round trip.
fn roundtrip<T>(raw: &str) -> T
where
    T: DeserializeOwned + Serialize + PartialEq + std::fmt::Debug,
{
    let parsed: T = serde_json::from_str(raw).expect("fixture must deserialize");
    let encoded = serde_json::to_string(&parsed).expect("fixture must serialize");
    let reparsed: T = serde_json::from_str(&encoded).expect("round-trip must deserialize");
    assert_eq!(parsed, reparsed);
    parsed
}

#[test]
fn register_fixture_roundtrips() {
    let register = roundtrip::<RegisterRequest>(REGISTER);
    assert_eq!(register.protocol_version, PROTOCOL_VERSION);
    assert_eq!(register.version, "0.3.0");
    assert_eq!(register.build.commit, "abc123");
    assert_eq!(register.config_schema_min, 1);
    assert_eq!(register.config_schema_max, 1);
    assert!(register.features.iter().any(|f| f == "affinity"));
}

#[test]
fn heartbeat_fixture_roundtrips() {
    let heartbeat = roundtrip::<Heartbeat>(HEARTBEAT);
    assert_eq!(heartbeat.protocol_version, PROTOCOL_VERSION);
    assert_eq!(heartbeat.message_type, HeartbeatType::Heartbeat);
    assert_eq!(heartbeat.payload.desired_state, DesiredState::Active);
    assert_eq!(heartbeat.payload.state, "ready");
    assert_eq!(heartbeat.payload.config_revision, 42);
    assert_eq!(heartbeat.payload.spool.last_ack_seq, 998);
    assert_eq!(heartbeat.payload.leases.open, 4);
    assert!(heartbeat.payload.last_error.is_none());
}

#[test]
fn heartbeat_response_fixture_roundtrips() {
    let response = roundtrip::<HeartbeatResponse>(HEARTBEAT_RESPONSE);
    assert_eq!(response.desired_state, DesiredState::Active);
    assert_eq!(response.config_revision, 43);
    assert_eq!(response.affinity_epoch, 7);
    assert_eq!(response.retry_after_secs, 5);
    assert!(response.drain_deadline.is_none());
}

#[test]
fn config_snapshot_fixture_roundtrips() {
    let snapshot = roundtrip::<ConfigSnapshot>(CONFIG_SNAPSHOT);
    assert_eq!(snapshot.protocol_version, PROTOCOL_VERSION);
    assert_eq!(snapshot.revision, 42);
    assert_eq!(snapshot.affinity_epoch, 7);
    assert_eq!(snapshot.config_hash, "sha256:placeholder");
    assert!(snapshot.features.iter().any(|f| f == "mcp"));
    assert_eq!(snapshot.tokens.len(), 1);
    assert_eq!(snapshot.tokens[0].scope_mode, ScopeMode::Unlimited);
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].scope_mode, ScopeMode::Limited);
    assert_eq!(snapshot.keys.len(), 1);
    assert_eq!(snapshot.lease_policy.lease_ttl_secs, 600);
    assert!(snapshot.signature.is_none());
    assert!(snapshot.forward_proxy.is_none());
    assert_eq!(snapshot.settings["request_rate_limit"], 60);
}

#[test]
fn quota_lease_request_fixture_roundtrips() {
    let request = roundtrip::<QuotaLeaseRequest>(QUOTA_LEASE_REQUEST);
    let user = request.subjects.user.as_ref().expect("user subject");
    assert_eq!(user.mode, ScopeMode::Limited);
    assert_eq!(
        user.requested,
        Some(QuotaAmounts {
            credits: 2,
            raw_requests: 1,
            business_calls: 1
        })
    );
    let token = request.subjects.token.as_ref().expect("token subject");
    assert_eq!(token.mode, ScopeMode::Unlimited);
    assert_eq!(request.snapshot_revision, 42);
    assert_eq!(request.window.month_start, 1769904000);
}

#[test]
fn quota_lease_request_with_unlimited_user_and_limited_token_roundtrips() {
    let raw = r#"{
        "protocol_version": 1,
        "request_id": "0193f0c2-7b1a-7c3e-9f00-000000000010",
        "instance_id": "0193f0c2-7b1a-7c3e-9f00-000000000002",
        "snapshot_revision": 42,
        "window": { "month_start": 1769904000, "month_end": 1772323200 },
        "subjects": {
            "user": { "id": "usr_placeholder", "mode": "unlimited" },
            "token": {
                "id": "abcd",
                "mode": "limited",
                "requested": { "credits": 2, "raw_requests": 1, "business_calls": 1 }
            }
        },
        "request_kind": "api:search",
        "reason": "preflight"
    }"#;
    let request = roundtrip::<QuotaLeaseRequest>(raw);
    let user = request.subjects.user.as_ref().expect("user subject");
    assert_eq!(user.mode, ScopeMode::Unlimited);
    assert!(user.requested.is_none());
    let token = request.subjects.token.as_ref().expect("token subject");
    assert_eq!(token.mode, ScopeMode::Limited);
    assert_eq!(token.requested.expect("token requested").credits, 2);
}

#[test]
fn quota_lease_response_fixture_roundtrips() {
    let response = roundtrip::<QuotaLeaseResponse>(QUOTA_LEASE_RESPONSE);
    assert_eq!(response.decision, LeaseDecision::Granted);
    assert_eq!(response.snapshot_revision, 42);
    assert!(response.denied_scope.is_none());
    assert_eq!(response.leases.len(), 1);
    let lease = &response.leases[0];
    assert_eq!(lease.scope, LeaseScope::User);
    assert_eq!(
        lease.granted,
        QuotaAmounts {
            credits: 100,
            raw_requests: 50,
            business_calls: 50
        }
    );
    assert_eq!(lease.expires_at, 1769904600);
}

#[test]
fn quota_lease_response_with_token_scope_roundtrips() {
    let raw = r#"{
        "protocol_version": 1,
        "request_id": "0193f0c2-7b1a-7c3e-9f00-000000000010",
        "decision": "granted",
        "leases": [
            {
                "scope": "token",
                "subject_id": "abcd",
                "lease_id": "0193f0c2-7b1a-7c3e-9f00-000000000012",
                "granted": { "credits": 10, "raw_requests": 5, "business_calls": 5 },
                "expires_at": 1769904600
            }
        ],
        "snapshot_revision": 42,
        "denied_scope": null,
        "reason": null,
        "retry_after_secs": 0
    }"#;
    let response = roundtrip::<QuotaLeaseResponse>(raw);
    assert_eq!(response.decision, LeaseDecision::Granted);
    assert_eq!(response.leases[0].scope, LeaseScope::Token);
    assert_eq!(response.leases[0].granted.credits, 10);
}

#[test]
fn usage_batch_fixture_roundtrips() {
    let batch = roundtrip::<UsageBatch>(USAGE_BATCH);
    assert_eq!(batch.message_type, UsageBatchType::UsageBatch);
    assert_eq!(batch.payload.events.len(), 2);
    match &batch.payload.events[0] {
        UsageEvent::RequestEvent(event) => {
            assert_eq!(event.endpoint.as_deref(), Some("/api/tavily/search"));
            assert_eq!(event.credits, Some(2));
            assert_eq!(event.upstream_operation.as_deref(), Some("http_search"));
            assert_eq!(event.counts_business_quota, Some(true));
            assert_eq!(event.quota_leases.len(), 1);
        }
        other => panic!("expected request_event, got {other:?}"),
    }
    match &batch.payload.events[1] {
        UsageEvent::LeaseSettlement(settlement) => {
            assert_eq!(settlement.consumed.raw_requests, 1);
            assert_eq!(settlement.released.credits, 0);
        }
        other => panic!("expected lease_settlement, got {other:?}"),
    }
}

#[test]
fn request_event_omits_absent_observability_fields_from_wire() {
    let mut batch: UsageBatch = serde_json::from_str(USAGE_BATCH).expect("usage fixture");
    let UsageEvent::RequestEvent(event) = &mut batch.payload.events[0] else {
        panic!("expected request_event");
    };
    event.upstream_operation = None;
    event.counts_business_quota = None;
    let encoded = serde_json::to_string(&batch.payload.events[0]).expect("serialize event");
    assert!(!encoded.contains("\"upstream_operation\""));
    assert!(!encoded.contains("\"counts_business_quota\""));
}

#[test]
fn usage_batch_mixed_event_kinds_roundtrip() {
    let raw = r#"{
        "protocol_version": 1,
        "message_id": "0193f0c2-7b1a-7c3e-9f00-000000000006",
        "sent_at": "2026-12-03T00:00:00Z",
        "type": "usage_batch",
        "instance_id": "0193f0c2-7b1a-7c3e-9f00-000000000002",
        "payload": {
            "batch_id": "0193f0c2-7b1a-7c3e-9f00-000000000007",
            "core_version": "0.3.0",
            "events": [
                {
                    "event_id": "0193f0c2-7b1a-7c3e-9f00-000000000001",
                    "kind": "request_event",
                    "request_id": "0193f0c2-7b1a-7c3e-9f00-000000000005",
                    "endpoint": "/mcp",
                    "request_kind": "mcp:search",
                    "outcome": "success",
                    "http_status": 200
                },
                {
                    "event_id": "0193f0c2-7b1a-7c3e-9f00-000000000012",
                    "kind": "lease_settlement",
                    "lease_id": "0193f0c2-7b1a-7c3e-9f00-000000000011",
                    "scope": "user",
                    "subject_id": "usr_placeholder",
                    "consumed": { "credits": 2, "raw_requests": 1, "business_calls": 1 },
                    "released": { "credits": 0, "raw_requests": 0, "business_calls": 0 },
                    "reason": null
                },
                {
                    "event_id": "0193f0c2-7b1a-7c3e-9f00-000000000013",
                    "kind": "key_health",
                    "key_id": "key_placeholder",
                    "scope": "key",
                    "outcome": "cooldown",
                    "cooldown_until": 1769904600,
                    "retry_after_secs": 30,
                    "source_request_id": "0193f0c2-7b1a-7c3e-9f00-000000000005"
                },
                {
                    "event_id": "0193f0c2-7b1a-7c3e-9f00-000000000014",
                    "kind": "affinity_observe",
                    "binding_kind": "mcp_session",
                    "subject_hash": "sha256:placeholder",
                    "key_id": "key_placeholder",
                    "observed_at": "2026-12-03T00:00:00Z",
                    "source_request_id": "0193f0c2-7b1a-7c3e-9f00-000000000005"
                }
            ]
        }
    }"#;
    let batch = roundtrip::<UsageBatch>(raw);
    assert_eq!(batch.payload.events.len(), 4);
    assert!(matches!(
        batch.payload.events[0],
        UsageEvent::RequestEvent(_)
    ));
    assert!(matches!(
        batch.payload.events[1],
        UsageEvent::LeaseSettlement(_)
    ));
    assert!(matches!(batch.payload.events[2], UsageEvent::KeyHealth(_)));
    match &batch.payload.events[3] {
        UsageEvent::AffinityObserve(observe) => {
            assert_eq!(observe.binding_kind, "mcp_session");
            assert_eq!(observe.subject_hash, "sha256:placeholder");
        }
        other => panic!("expected affinity_observe, got {other:?}"),
    }
}

#[test]
fn error_fixture_roundtrips() {
    let error = roundtrip::<ErrorEnvelope>(ERROR);
    assert_eq!(error.code, "stale_revision");
    assert!(!error.retryable);
    assert_eq!(error.details["applied_revision"], 43);
    assert_eq!(error.details["received_revision"], 42);
}

#[test]
fn affinity_contract_types_roundtrip() {
    let resolve_raw = r#"{
        "protocol_version": 1,
        "request_id": "0193f0c2-7b1a-7c3e-9f00-000000000020",
        "instance_id": "0193f0c2-7b1a-7c3e-9f00-000000000002",
        "snapshot_revision": 42,
        "token_id": "abcd",
        "account_id": "usr_placeholder",
        "binding": { "kind": "mcp_session", "subject_hash": "sha256:placeholder" }
    }"#;
    let resolve = roundtrip::<AffinityResolveRequest>(resolve_raw);
    assert_eq!(resolve.binding.kind, AffinityKind::McpSession);

    let response_raw = r#"{
        "protocol_version": 1,
        "request_id": "0193f0c2-7b1a-7c3e-9f00-000000000020",
        "found": true,
        "key_id": "key_placeholder",
        "binding_revision": 77,
        "expires_at": 1769904600,
        "reason": null
    }"#;
    let response = roundtrip::<AffinityResolveResponse>(response_raw);
    assert!(response.found);
    assert_eq!(response.binding_revision, Some(77));

    let invalidate_raw = r#"{
        "protocol_version": 1,
        "revision": 77,
        "bindings": [
            { "kind": "mcp_session", "subject_hash": "sha256:one" },
            { "kind": "api_route", "subject_hash": "sha256:two" }
        ]
    }"#;
    let invalidate = roundtrip::<AffinityInvalidate>(invalidate_raw);
    assert_eq!(invalidate.bindings.len(), 2);
    assert_eq!(invalidate.bindings[1].kind, AffinityKind::ApiRoute);
}

#[test]
fn affinity_observe_accepts_both_binding_kind_spellings() {
    let contract = r#"{
        "event_id": "0193f0c2-7b1a-7c3e-9f00-000000000014",
        "kind": "mcp_session",
        "subject_hash": "sha256:placeholder",
        "key_id": "key_placeholder",
        "observed_at": "2026-12-03T00:00:00Z",
        "source_request_id": null
    }"#;
    let event: AffinityObserveEvent = serde_json::from_str(contract).expect("kind alias");
    assert_eq!(event.binding_kind, "mcp_session");

    let wire = r#"{
        "event_id": "0193f0c2-7b1a-7c3e-9f00-000000000014",
        "binding_kind": "mcp_session",
        "subject_hash": "sha256:placeholder",
        "key_id": "key_placeholder",
        "observed_at": "2026-12-03T00:00:00Z"
    }"#;
    let event: AffinityObserveEvent = serde_json::from_str(wire).expect("binding_kind");
    let encoded = serde_json::to_value(&event).expect("encode");
    assert_eq!(encoded["binding_kind"], "mcp_session");
    assert!(
        encoded.get("kind").is_none(),
        "serialization keeps the unambiguous field name"
    );
}
