//! Idempotent usage-batch ingestion.
//!
//! `POST /internal/v1/usage/batch` commits the batch and every event to
//! `control.core_usage_batches` / `control.core_usage_events` before answering `202`.
//! The unique `batch_id` / `event_id` keys absorb duplicate and out-of-order delivery, so a
//! retry can arrive with a subset of already-recorded events.
//!
//! Full materialization into `observability.request_logs` / token logs is owned by the
//! data-plane cutover. This module exposes [`UsageMaterializer`] as the seam for that
//! work; the default implementation is a documented no-op that reports `deferred`. Lease
//! settlements are applied immediately because they are part of the authoritative ledger.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;

use hikari_protocol::{PROTOCOL_VERSION, UsageBatch, UsageBatchType, UsageEvent};
use serde::Serialize;
use serde_json::json;
use sqlx::{Postgres, Transaction};
use tracing::warn;

use super::{ControlError, ControlPlane};

/// Maximum number of events accepted in one batch (contract: 1000).
pub(crate) const MAX_BATCH_EVENTS: usize = 1000;

/// Result of the optional materialization step after the durable commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MaterializeReport {
    pub materialized: usize,
    pub deferred: usize,
    pub state: &'static str,
}

/// Post-commit seam for projecting usage events into the read models.
pub(crate) trait UsageMaterializer: Send + Sync {
    fn materialize<'a>(
        &'a self,
        batch: &'a UsageBatch,
    ) -> Pin<Box<dyn Future<Output = Result<MaterializeReport, ControlError>> + Send + 'a>>;
}

/// Default materializer: records durability only.
pub(crate) struct DeferredMaterializer;

impl UsageMaterializer for DeferredMaterializer {
    fn materialize<'a>(
        &'a self,
        batch: &'a UsageBatch,
    ) -> Pin<Box<dyn Future<Output = Result<MaterializeReport, ControlError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(MaterializeReport {
                materialized: 0,
                deferred: batch.payload.events.len(),
                state: "deferred",
            })
        })
    }
}

/// Response body for an accepted batch.
#[derive(Debug, Serialize)]
pub(crate) struct IngestAck {
    pub protocol_version: u32,
    pub batch_id: String,
    pub batch_created: bool,
    pub accepted_events: usize,
    pub duplicate_events: usize,
    pub materialization: &'static str,
}

/// Records a batch and its events, then runs the optional materialization seam.
pub(crate) async fn accept(
    plane: &ControlPlane,
    batch: UsageBatch,
) -> Result<IngestAck, ControlError> {
    if batch.protocol_version != PROTOCOL_VERSION {
        return Err(ControlError::incompatible_version(batch.protocol_version));
    }
    if batch.message_type != UsageBatchType::UsageBatch {
        return Err(ControlError::invalid_payload(
            "envelope type must be usage_batch",
        ));
    }
    if batch.message_id.trim().is_empty() {
        return Err(ControlError::invalid_payload(
            "message_id must not be empty",
        ));
    }
    if batch.instance_id.trim().is_empty() {
        return Err(ControlError::invalid_payload(
            "instance_id must not be empty",
        ));
    }
    if batch.payload.batch_id.trim().is_empty() {
        return Err(ControlError::invalid_payload("batch_id must not be empty"));
    }
    if batch.payload.events.is_empty() {
        return Err(ControlError::invalid_payload(
            "batch must contain at least one event",
        ));
    }
    if batch.payload.events.len() > MAX_BATCH_EVENTS {
        return Err(ControlError::invalid_payload(format!(
            "batch exceeds {MAX_BATCH_EVENTS} events"
        )));
    }
    validate_events(&batch)?;

    let now = plane.now_ts();
    let pool = plane.pg()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| ControlError::database("begin usage transaction", error))?;

    let batch_created = sqlx::query(
        "INSERT INTO control.core_usage_batches \
         (batch_id, message_id, instance_id, core_version, sent_at, event_count, received_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (batch_id) DO NOTHING",
    )
    .bind(batch.payload.batch_id.trim())
    .bind(batch.message_id.trim())
    .bind(batch.instance_id.trim())
    .bind(&batch.payload.core_version)
    .bind(&batch.sent_at)
    .bind(batch.payload.events.len() as i32)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|error| ControlError::database("insert usage batch", error))?
    .rows_affected()
        > 0;

    let mut accepted_events = 0_usize;
    for event in &batch.payload.events {
        let payload = serde_json::to_value(event)
            .map_err(|error| ControlError::internal("encode usage event", error))?;
        let inserted = sqlx::query(
            "INSERT INTO control.core_usage_events \
             (event_id, batch_id, kind, instance_id, payload, received_at) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (event_id) DO NOTHING",
        )
        .bind(event_id(event))
        .bind(batch.payload.batch_id.trim())
        .bind(event_kind(event))
        .bind(batch.instance_id.trim())
        .bind(payload)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| ControlError::database("insert usage event", error))?
        .rows_affected()
            > 0;
        if !inserted {
            continue;
        }
        accepted_events += 1;

        if let UsageEvent::LeaseSettlement(settlement) = event {
            apply_settlement(&mut tx, settlement, now).await?;
        }
    }

    tx.commit()
        .await
        .map_err(|error| ControlError::database("commit usage batch", error))?;

    let duplicate_events = batch.payload.events.len() - accepted_events;
    let materialization = match plane.materializer().materialize(&batch).await {
        Ok(report) => report.state,
        Err(error) => {
            warn!(
                component = "control",
                event = "usage_materialization_failed",
                batch_id = %batch.payload.batch_id,
                err = %error.message(),
                "usage batch is durable but materialization failed"
            );
            "failed"
        }
    };

    Ok(IngestAck {
        protocol_version: PROTOCOL_VERSION,
        batch_id: batch.payload.batch_id.clone(),
        batch_created,
        accepted_events,
        duplicate_events,
        materialization,
    })
}

fn validate_events(batch: &UsageBatch) -> Result<(), ControlError> {
    let mut seen = HashSet::with_capacity(batch.payload.events.len());
    for event in &batch.payload.events {
        let id = event_id(event);
        if id.trim().is_empty() {
            return Err(ControlError::invalid_payload(
                "every usage event requires a non-empty event_id",
            ));
        }
        if !seen.insert(id) {
            return Err(ControlError::invalid_payload(format!(
                "duplicate event_id {id} in one batch"
            )));
        }
        if let UsageEvent::LeaseSettlement(settlement) = event {
            if settlement.lease_id.trim().is_empty() || settlement.subject_id.trim().is_empty() {
                return Err(ControlError::invalid_payload(
                    "lease_settlement requires lease_id and subject_id",
                ));
            }
            for (metric, amount) in [
                ("consumed.credits", settlement.consumed.credits),
                ("consumed.raw_requests", settlement.consumed.raw_requests),
                (
                    "consumed.business_calls",
                    settlement.consumed.business_calls,
                ),
                ("released.credits", settlement.released.credits),
                ("released.raw_requests", settlement.released.raw_requests),
                (
                    "released.business_calls",
                    settlement.released.business_calls,
                ),
            ] {
                if amount < 0 {
                    return Err(ControlError::invalid_payload(format!(
                        "lease_settlement {metric} must not be negative"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn event_id(event: &UsageEvent) -> &str {
    match event {
        UsageEvent::RequestEvent(event) => &event.event_id,
        UsageEvent::LeaseSettlement(event) => &event.event_id,
        UsageEvent::KeyHealth(event) => &event.event_id,
        UsageEvent::AffinityObserve(event) => &event.event_id,
    }
}

fn event_kind(event: &UsageEvent) -> &'static str {
    match event {
        UsageEvent::RequestEvent(_) => "request_event",
        UsageEvent::LeaseSettlement(_) => "lease_settlement",
        UsageEvent::KeyHealth(_) => "key_health",
        UsageEvent::AffinityObserve(_) => "affinity_observe",
    }
}

async fn apply_settlement(
    tx: &mut Transaction<'_, Postgres>,
    settlement: &hikari_protocol::LeaseSettlement,
    now: i64,
) -> Result<(), ControlError> {
    sqlx::query(
        "UPDATE control.core_quota_leases SET \
            consumed_credits = consumed_credits + $2, \
            consumed_raw_requests = consumed_raw_requests + $3, \
            consumed_business_calls = consumed_business_calls + $4, \
            released_credits = released_credits + $5, \
            released_raw_requests = released_raw_requests + $6, \
            released_business_calls = released_business_calls + $7, \
            settled_at = COALESCE(settled_at, $8), \
            last_settlement_event_id = $9, \
            updated_at = $8 \
         WHERE lease_id = $1 AND scope = $10 AND subject_id = $11",
    )
    .bind(&settlement.lease_id)
    .bind(settlement.consumed.credits)
    .bind(settlement.consumed.raw_requests)
    .bind(settlement.consumed.business_calls)
    .bind(settlement.released.credits)
    .bind(settlement.released.raw_requests)
    .bind(settlement.released.business_calls)
    .bind(now)
    .bind(&settlement.event_id)
    .bind(scope_label(settlement.scope))
    .bind(&settlement.subject_id)
    .execute(&mut **tx)
    .await
    .map_err(|error| ControlError::database("apply lease settlement", error))?;
    Ok(())
}

fn scope_label(scope: hikari_protocol::LeaseScope) -> &'static str {
    match scope {
        hikari_protocol::LeaseScope::User => "user",
        hikari_protocol::LeaseScope::Token => "token",
    }
}

/// Documents the materialization seam for operators and follow-up work.
pub(crate) fn materialization_contract() -> serde_json::Value {
    json!({
        "durable_records": ["control.core_usage_batches", "control.core_usage_events"],
        "idempotency": ["batch_id", "event_id"],
        "materializer": "UsageMaterializer",
        "default_materializer": "deferred",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hikari_protocol::{
        BuildInfo, LeaseScope, QuotaAmounts, QuotaLeaseRef, RequestEvent, UsageBatchPayload,
        UsageEvent as Event,
    };

    fn envelope(events: Vec<Event>) -> UsageBatch {
        UsageBatch {
            protocol_version: PROTOCOL_VERSION,
            message_id: "msg-1".to_string(),
            sent_at: "2026-12-03T00:00:00Z".to_string(),
            message_type: UsageBatchType::UsageBatch,
            instance_id: "core-1".to_string(),
            payload: UsageBatchPayload {
                batch_id: "batch-1".to_string(),
                core_version: "0.3.0".to_string(),
                events,
            },
        }
    }

    fn request_event(id: &str) -> Event {
        Event::RequestEvent(RequestEvent {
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

    #[test]
    fn duplicate_event_ids_are_rejected_inside_one_batch() {
        let batch = envelope(vec![request_event("evt-1"), request_event("evt-1")]);
        let error = validate_events(&batch).expect_err("duplicate ids must fail");
        assert_eq!(error.code(), "invalid_payload");
    }

    #[test]
    fn empty_event_ids_are_rejected() {
        let batch = envelope(vec![request_event("  ")]);
        let error = validate_events(&batch).expect_err("blank ids must fail");
        assert_eq!(error.code(), "invalid_payload");
    }

    #[test]
    fn negative_settlement_amounts_are_rejected() {
        let batch = envelope(vec![Event::LeaseSettlement(
            hikari_protocol::LeaseSettlement {
                event_id: "evt-s".to_string(),
                lease_id: "lease-1".to_string(),
                scope: LeaseScope::User,
                subject_id: "u1".to_string(),
                consumed: QuotaAmounts {
                    credits: -1,
                    raw_requests: 0,
                    business_calls: 0,
                },
                released: QuotaAmounts::default(),
                reason: None,
            },
        )]);
        let error = validate_events(&batch).expect_err("negative consumed must fail");
        assert_eq!(error.code(), "invalid_payload");
    }

    #[test]
    fn unsettlement_events_pass_validation() {
        let batch = envelope(vec![request_event("evt-1")]);
        validate_events(&batch).expect("valid request event");
    }

    #[test]
    fn build_info_is_reachable_from_the_protocol_crate() {
        // Ensures the shared crate stays linked into the control side.
        let build = BuildInfo {
            commit: "abc".to_string(),
            built_at: "2026-12-03T00:00:00Z".to_string(),
        };
        assert_eq!(build.commit, "abc");
    }
}
