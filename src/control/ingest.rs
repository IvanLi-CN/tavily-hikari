//! Idempotent usage-batch ingestion and projection.
//!
//! `POST /internal/v1/usage/batch` commits the batch and every event to
//! `control.core_usage_batches` / `control.core_usage_events` before answering `202`.
//! The unique `batch_id` / `event_id` keys absorb duplicate and out-of-order delivery, so a
//! retry can arrive with a subset of already-recorded events.
//!
//! After the durable commit [`PostgresMaterializer`] projects each event into the existing
//! business/observability tables: request and token logs, the quota lease ledger, key
//! health/backoff state, affinity bindings, reconciliation bookkeeping, and rebalance
//! audits. Every projection claims a `control.core_usage_materializations` row, so a
//! replay, an out-of-order delivery, or the bounded pending sweep applies it exactly once.
//! A projection that cannot run yet (for example a settlement whose lease has not arrived)
//! stays pending instead of being dropped.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use hikari_protocol::{PROTOCOL_VERSION, UsageBatch, UsageBatchType, UsageEvent};
use serde::Serialize;
use serde_json::json;
use tracing::warn;

use super::{ControlError, ControlPlane};
use crate::store::{KeyStore, MaterializeOutcome};

/// Maximum number of events accepted in one batch (contract: 1000).
pub(crate) const MAX_BATCH_EVENTS: usize = 1000;

/// Maximum number of previously pending events retried after one accepted batch.
const PENDING_RETRY_BATCH: usize = 16;

/// Pending events older than this are retained but no longer retried.
const PENDING_RETRY_WINDOW_SECS: i64 = 24 * 60 * 60;

/// Window of the sweep that runs after an accepted batch.
///
/// The clip is what keeps the sweep off the inbox history: an event the batch path could not
/// project is retried while it is still fresh, and anything older is left to the deep sweep.
/// The lag is fixed rather than a moving watermark because `received_at` is stamped before
/// the ingest transaction commits, so a row that commits late can carry a stamp below a
/// point another connection already observed.
const PENDING_SWEEP_CLIP_SECS: i64 = 5 * 60;

/// Minimum spacing between two clipped sweeps.
///
/// Every accepted batch asks for a sweep, but the request is served only when this backstop
/// elapsed. A sweep that filled its batch keeps the next request immediate, so an active
/// backlog drains back to back and only idle polling is throttled.
const PENDING_SWEEP_MIN_INTERVAL_SECS: i64 = 60;

/// Interval of the sweep that re-reads the whole retry window.
///
/// Only this one carries the events that outlived the clip, so it stays infrequent: the
/// window is the full retention span and reading it costs a scan of every retained event.
const PENDING_DEEP_SWEEP_INTERVAL_SECS: i64 = 10 * 60;

/// Result of the materialization step after the durable commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MaterializeReport {
    pub materialized: usize,
    pub deferred: usize,
    pub failed: usize,
    pub state: &'static str,
}

/// Post-commit seam for projecting usage events into the read models.
pub(crate) trait UsageMaterializer: Send + Sync {
    fn materialize<'a>(
        &'a self,
        batch: &'a UsageBatch,
    ) -> Pin<Box<dyn Future<Output = Result<MaterializeReport, ControlError>> + Send + 'a>>;
}

/// Default materializer for a control plane without storage: records durability only.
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
                failed: 0,
                state: "deferred",
            })
        })
    }
}

/// Bounded pending-projection sweep state.
#[derive(Default)]
struct PendingSweep {
    /// Wall clock of the last served sweep.
    last_at: Option<i64>,
    /// Wall clock of the last full-window sweep.
    last_deep_at: Option<i64>,
    /// Floor of the window the previous sweep was draining. Kept while that sweep filled its
    /// batch with progress, so the rest of a backlog drains in the window the unapplied events
    /// actually live in: the clip never reaches them, and a recomputed deep window slides its
    /// lower bound past the oldest of them on every pass.
    drain_floor: Option<i64>,
}

impl PendingSweep {
    /// Serves one sweep request and returns the `received_at` floor to scan from.
    fn begin(&mut self, now: i64) -> Option<i64> {
        let deep = self
            .last_deep_at
            .is_none_or(|last| now - last >= PENDING_DEEP_SWEEP_INTERVAL_SECS);
        let due = self.drain_floor.is_some()
            || self
                .last_at
                .is_none_or(|last| now - last >= PENDING_SWEEP_MIN_INTERVAL_SECS);
        if !deep && !due {
            return None;
        }
        self.last_at = Some(now);
        if deep {
            self.last_deep_at = Some(now);
            self.drain_floor = None;
            return Some(now - PENDING_RETRY_WINDOW_SECS);
        }
        self.drain_floor
            .take()
            .or(Some(now - PENDING_SWEEP_CLIP_SECS))
    }

    /// Feeds one sweep result back: a full batch with progress keeps the next request
    /// immediate.
    ///
    /// A full batch only stays immediate while the sweep makes progress. A batch of rows
    /// that all defer again would otherwise be re-read on every accepted batch without
    /// ever leaving the head of the window, so it falls back to the backstop interval.
    fn finish(&mut self, fetched: usize, applied: usize, floor: i64) {
        self.drain_floor = (fetched >= PENDING_RETRY_BATCH && applied > 0).then_some(floor);
    }
}

/// Projects usage events into the PostgreSQL business tables.
pub(crate) struct PostgresMaterializer {
    store: Arc<KeyStore>,
    proxy: Option<crate::TavilyProxy>,
    pending_sweep: Mutex<PendingSweep>,
}

impl PostgresMaterializer {
    pub(crate) fn new(store: Arc<KeyStore>) -> Self {
        Self {
            store,
            proxy: None,
            pending_sweep: Mutex::new(PendingSweep::default()),
        }
    }

    pub(crate) fn with_proxy(store: Arc<KeyStore>, proxy: crate::TavilyProxy) -> Self {
        Self {
            store,
            proxy: Some(proxy),
            pending_sweep: Mutex::new(PendingSweep::default()),
        }
    }

    async fn materialize_event(
        &self,
        batch_id: &str,
        event: &UsageEvent,
    ) -> Result<MaterializeOutcome, ControlError> {
        let event_id = event_id(event);
        match event {
            UsageEvent::RequestEvent(request) => match request.operational_class.as_deref() {
                Some(crate::core::OPERATIONAL_CLASS_RECONCILIATION_USAGE) => {
                    self.reconciliation_usage(batch_id, request).await
                }
                Some(crate::core::OPERATIONAL_CLASS_RECONCILIATION_RESEARCH_TERMINAL) => {
                    self.reconciliation_research_terminal(batch_id, request)
                        .await
                }
                Some(crate::core::OPERATIONAL_CLASS_REBALANCE_AUDIT) => {
                    self.rebalance_audit(batch_id, request).await
                }
                Some(crate::core::OPERATIONAL_CLASS_QUOTA_EXCESS_DEBT) => {
                    self.quota_excess_debt(batch_id, request).await
                }
                _ if request.attempts.is_empty() => self
                    .store
                    .materialize_token_log(event_id, batch_id, request)
                    .await
                    .map_err(|error| store_error("materialize token log", error)),
                _ => self.request_logs(batch_id, request).await,
            },
            UsageEvent::LeaseSettlement(settlement) => self
                .store
                .materialize_lease_settlement(
                    event_id,
                    batch_id,
                    settlement,
                    self.store.backend_time.now_ts(),
                )
                .await
                .map_err(|error| store_error("materialize lease settlement", error)),
            UsageEvent::KeyHealth(health) => self
                .store
                .materialize_key_health(event_id, batch_id, health)
                .await
                .map_err(|error| store_error("materialize key health", error)),
            UsageEvent::AffinityObserve(observe) => {
                let applied =
                    super::affinity::materialize_observe(&self.store, observe, batch_id).await?;
                Ok(if applied {
                    MaterializeOutcome::Applied
                } else {
                    MaterializeOutcome::AlreadyApplied
                })
            }
        }
    }

    /// Writes one request-log row per attempt, then claims the event marker.
    async fn request_logs(
        &self,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
    ) -> Result<MaterializeOutcome, ControlError> {
        for (index, attempt) in event.attempts.iter().enumerate() {
            let attempt_event_id = format!("{}#{index}", event.event_id);
            let billing_credits = (index + 1 == event.attempts.len())
                .then_some(event.credits)
                .flatten()
                .filter(|credits| *credits > 0);
            let (_outcome, request_log_id) = self
                .store
                .materialize_request_log(
                    &attempt_event_id,
                    batch_id,
                    event,
                    Some(attempt),
                    billing_credits,
                )
                .await
                .map_err(|error| store_error("materialize request log", error))?;
            if let (Some(proxy), Some(request_log_id)) = (&self.proxy, request_log_id)
                && let Err(error) = proxy
                    .record_control_materialized_request_log_pressure_event(request_log_id)
                    .await
            {
                warn!(
                    component = "control",
                    event = "usage_pressure_bridge_failed",
                    request_log_id,
                    err = %error,
                    "request log materialized but its pressure event was not recorded"
                );
            }
        }
        let inserted = self
            .store
            .record_usage_materialization(
                &event.event_id,
                "request_event",
                batch_id,
                json!({
                    "projection": "request_log",
                    "attempts": event.attempts.len(),
                }),
            )
            .await
            .map_err(|error| store_error("record request log materialization", error))?;
        Ok(if inserted {
            MaterializeOutcome::Applied
        } else {
            MaterializeOutcome::AlreadyApplied
        })
    }

    async fn reconciliation_usage(
        &self,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
    ) -> Result<MaterializeOutcome, ControlError> {
        if self
            .store
            .usage_materialization_done(&event.event_id)
            .await
            .map_err(|error| store_error("read usage materialization", error))?
        {
            return Ok(MaterializeOutcome::AlreadyApplied);
        }
        let Some(token_id) = event.token_id.as_deref().filter(|value| !value.is_empty()) else {
            return self
                .record_skipped(batch_id, event, "reconciliation_usage", "missing_token_id")
                .await;
        };
        let Some(key_id) = event
            .attempts
            .first()
            .map(|attempt| attempt.key_id.as_str())
            .filter(|value| !value.is_empty())
        else {
            return self
                .record_skipped(batch_id, event, "reconciliation_usage", "missing_key_id")
                .await;
        };
        // `endpoint` carries the billing subject for this operational class.
        let billing_subject = event.endpoint.as_deref().unwrap_or_default();
        if billing_subject.trim().is_empty() {
            return self
                .record_skipped(
                    batch_id,
                    event,
                    "reconciliation_usage",
                    "missing_billing_subject",
                )
                .await;
        }
        self.store
            .record_upstream_reconciliation_usage(
                token_id,
                key_id,
                billing_subject,
                event.request_id.as_deref(),
            )
            .await
            .map_err(|error| store_error("materialize reconciliation usage", error))?;
        self.record_projection(batch_id, event, "reconciliation_usage")
            .await
    }

    async fn reconciliation_research_terminal(
        &self,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
    ) -> Result<MaterializeOutcome, ControlError> {
        if self
            .store
            .usage_materialization_done(&event.event_id)
            .await
            .map_err(|error| store_error("read usage materialization", error))?
        {
            return Ok(MaterializeOutcome::AlreadyApplied);
        }
        let Some(request_id) = event
            .request_id
            .as_deref()
            .filter(|value| !value.is_empty())
        else {
            return self
                .record_skipped(
                    batch_id,
                    event,
                    "reconciliation_research_terminal",
                    "missing_request_id",
                )
                .await;
        };
        self.store
            .mark_upstream_reconciliation_research_terminal(request_id)
            .await
            .map_err(|error| store_error("materialize research terminal", error))?;
        self.record_projection(batch_id, event, "reconciliation_research_terminal")
            .await
    }

    async fn rebalance_audit(
        &self,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
    ) -> Result<MaterializeOutcome, ControlError> {
        if self
            .store
            .usage_materialization_done(&event.event_id)
            .await
            .map_err(|error| store_error("read usage materialization", error))?
        {
            return Ok(MaterializeOutcome::AlreadyApplied);
        }
        let method = event
            .method
            .as_deref()
            .and_then(|method| Method::from_bytes(method.as_bytes()).ok())
            .unwrap_or(Method::POST);
        let status = event
            .http_status
            .and_then(|status| StatusCode::from_u16(status).ok())
            .unwrap_or(StatusCode::OK);
        let receipts = self
            .store
            .log_rebalance_audit_entries(vec![crate::RebalanceAuditEntry {
                auth_token_id: event.token_id.clone(),
                method,
                path: event.path.clone().unwrap_or_default(),
                request_body: Vec::new(),
                request_kind: event.request_kind.clone(),
                response_status: status,
                tavily_status_code: event.tavily_status.map(i64::from),
                response_body: Vec::new(),
                result_status: event.outcome.clone(),
                failure_kind: event.failure_kind.clone(),
                proxy_session_id: event.proxy_session_id.clone(),
                routing_subject_hash: event.routing_subject_hash.clone(),
                fallback_reason: event.fallback_reason.clone(),
            }])
            .await
            .map_err(|error| store_error("materialize rebalance audit", error))?;
        if let Some(proxy) = &self.proxy {
            for (request_log_id, created_at) in receipts {
                if let Err(error) = proxy
                    .record_control_materialized_rebalance_audit_pressure_event(
                        request_log_id,
                        created_at,
                        &event.outcome,
                    )
                    .await
                {
                    warn!(
                        component = "control",
                        event = "rebalance_audit_pressure_bridge_failed",
                        err = %error,
                        "rebalance audit materialized but its pressure event was not recorded"
                    );
                }
            }
        }
        self.record_projection(batch_id, event, "rebalance_audit")
            .await
    }

    /// Charges credits a core could not meter locally.
    ///
    /// The core spools an excess `RequestEvent` when its lease journal cannot cover the
    /// actual charge. Control is the ledger of record, so it adds those credits to the
    /// same quota counters a lease settlement feeds, keyed by the event id so a replay of
    /// the spool batch charges once. There is no request log and no lease row to update.
    async fn quota_excess_debt(
        &self,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
    ) -> Result<MaterializeOutcome, ControlError> {
        let credits = event.credits.unwrap_or_default();
        if credits <= 0 {
            return self
                .record_skipped(batch_id, event, "quota_excess_debt", "missing_credits")
                .await;
        }
        let scope = if let Some(token_id) = event
            .token_id
            .as_deref()
            .filter(|token_id| !token_id.trim().is_empty())
        {
            Some((hikari_protocol::LeaseScope::Token, token_id))
        } else {
            event
                .account_id
                .as_deref()
                .filter(|account_id| !account_id.trim().is_empty())
                .map(|account_id| (hikari_protocol::LeaseScope::User, account_id))
        };
        let Some((scope, subject_id)) = scope else {
            return self
                .record_skipped(batch_id, event, "quota_excess_debt", "missing_subject")
                .await;
        };
        self.store
            .materialize_quota_excess_debt(
                &event.event_id,
                batch_id,
                scope,
                subject_id,
                credits,
                self.store.backend_time.now_ts(),
            )
            .await
            .map_err(|error| store_error("materialize quota excess debt", error))
    }

    async fn record_projection(
        &self,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
        projection: &str,
    ) -> Result<MaterializeOutcome, ControlError> {
        let inserted = self
            .store
            .record_usage_materialization(
                &event.event_id,
                "request_event",
                batch_id,
                json!({ "projection": projection }),
            )
            .await
            .map_err(|error| store_error("record usage materialization", error))?;
        Ok(if inserted {
            MaterializeOutcome::Applied
        } else {
            MaterializeOutcome::AlreadyApplied
        })
    }

    async fn record_skipped(
        &self,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
        projection: &str,
        reason: &'static str,
    ) -> Result<MaterializeOutcome, ControlError> {
        let inserted = self
            .store
            .record_usage_materialization(
                &event.event_id,
                "request_event",
                batch_id,
                json!({ "projection": projection, "skipped": reason }),
            )
            .await
            .map_err(|error| store_error("record skipped materialization", error))?;
        Ok(if inserted {
            MaterializeOutcome::Applied
        } else {
            MaterializeOutcome::AlreadyApplied
        })
    }

    /// Retries a bounded slice of events that were durable but not projected yet.
    async fn sweep_pending(&self, report: &mut MaterializeReport) {
        let now = self.store.backend_time.now_ts();
        let scan_from = {
            let mut sweep = self
                .pending_sweep
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            sweep.begin(now)
        };
        let Some(scan_from) = scan_from else {
            return;
        };
        let rows = match self
            .store
            .pending_usage_events(PENDING_RETRY_BATCH, scan_from)
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                warn!(
                    component = "control",
                    event = "usage_pending_sweep_failed",
                    err = %error,
                    "could not read pending usage events"
                );
                return;
            }
        };
        let fetched = rows.len();
        let mut applied = 0_usize;
        for (event_id, batch_id, kind, payload) in rows {
            let event = match serde_json::from_value::<UsageEvent>(payload) {
                Ok(event) => event,
                Err(error) => {
                    warn!(
                        component = "control",
                        event = "usage_pending_payload_invalid",
                        event_id = %event_id,
                        kind = %kind,
                        err = %error,
                        "pending usage event payload could not be decoded"
                    );
                    continue;
                }
            };
            match self.materialize_event(&batch_id, &event).await {
                Ok(MaterializeOutcome::Applied) => {
                    report.materialized += 1;
                    applied += 1;
                }
                Ok(MaterializeOutcome::AlreadyApplied) => {}
                Ok(MaterializeOutcome::Pending(_)) => report.deferred += 1,
                Err(error) => {
                    report.failed += 1;
                    warn!(
                        component = "control",
                        event = "usage_pending_materialization_failed",
                        event_id = %event_id,
                        kind = %kind,
                        err = %error.message(),
                        "pending usage event will be retried"
                    );
                }
            }
        }
        let mut sweep = self
            .pending_sweep
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        sweep.finish(fetched, applied, scan_from);
    }
}

impl UsageMaterializer for PostgresMaterializer {
    fn materialize<'a>(
        &'a self,
        batch: &'a UsageBatch,
    ) -> Pin<Box<dyn Future<Output = Result<MaterializeReport, ControlError>> + Send + 'a>> {
        Box::pin(async move {
            let mut report = MaterializeReport {
                materialized: 0,
                deferred: 0,
                failed: 0,
                state: "deferred",
            };
            for event in &batch.payload.events {
                match self.materialize_event(&batch.payload.batch_id, event).await {
                    Ok(MaterializeOutcome::Applied) => report.materialized += 1,
                    Ok(MaterializeOutcome::AlreadyApplied) => {}
                    Ok(MaterializeOutcome::Pending(reason)) => {
                        report.deferred += 1;
                        warn!(
                            component = "control",
                            event = "usage_materialization_pending",
                            event_id = %event_id(event),
                            reason,
                            "usage event stays pending for the retry sweep"
                        );
                    }
                    Err(error) => {
                        report.failed += 1;
                        warn!(
                            component = "control",
                            event = "usage_materialization_failed",
                            event_id = %event_id(event),
                            err = %error.message(),
                            "usage event stays pending for the retry sweep"
                        );
                    }
                }
            }
            self.sweep_pending(&mut report).await;
            report.state = if report.failed > 0 {
                "failed"
            } else if report.deferred > 0 {
                "partial"
            } else {
                "applied"
            };
            Ok(report)
        })
    }
}

fn store_error(context: &'static str, error: crate::ProxyError) -> ControlError {
    ControlError::internal(context, error)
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

/// Records a batch and its events, then runs the materialization step.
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
    .bind(0_i32)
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
        if inserted {
            accepted_events += 1;
        }
    }

    // The batch row exists before its events so their foreign key holds, then `event_count`
    // records what this batch actually inserted. A retried batch carries a fresh id while its
    // events already live under the earlier batch and conflict here; keeping the payload count
    // would leave the empty batch owing projections until it leaves the gauge window.
    if batch_created {
        sqlx::query("UPDATE control.core_usage_batches SET event_count = $1 WHERE batch_id = $2")
            .bind(accepted_events as i32)
            .bind(batch.payload.batch_id.trim())
            .execute(&mut *tx)
            .await
            .map_err(|error| ControlError::database("count accepted usage events", error))?;
    }

    tx.commit()
        .await
        .map_err(|error| ControlError::database("commit usage batch", error))?;

    let duplicate_events = batch.payload.events.len() - accepted_events;
    if batch_created {
        record_core_version_request_metrics(&batch);
    }
    let materialization = match plane.materializer().materialize(&batch).await {
        Ok(report) => report,
        Err(error) => {
            warn!(
                component = "control",
                event = "usage_materialization_failed",
                batch_id = %batch.payload.batch_id,
                err = %error.message(),
                "usage batch is durable but materialization failed"
            );
            MaterializeReport {
                materialized: 0,
                deferred: 0,
                failed: batch.payload.events.len(),
                state: "failed",
            }
        }
    };

    // A key that became unselectable changes what every instance may serve, so the snapshot
    // is reissued now instead of staying valid until its `refresh_after`.
    if batch_created
        && materialization.materialized > 0
        && batch_changes_key_selectability(&batch)
        && let Err(error) = super::config::bump(plane).await
    {
        warn!(
            component = "control",
            event = "config_reissue_failed",
            batch_id = %batch.payload.batch_id,
            err = %error.message(),
            "key health changed but the config snapshot was not reissued"
        );
    }

    Ok(IngestAck {
        protocol_version: PROTOCOL_VERSION,
        batch_id: batch.payload.batch_id.clone(),
        batch_created,
        accepted_events,
        duplicate_events,
        materialization: materialization.state,
    })
}

/// Counts a newly accepted batch's terminal requests by core version, status class, and
/// outcome (REQ-CCP-012).
///
/// Only a newly inserted batch is counted, so a duplicate delivery cannot inflate the
/// per-version request, error, or latency series.
fn record_core_version_request_metrics(batch: &UsageBatch) {
    let metrics = crate::observability::global_metrics();
    if !metrics.recording_enabled() {
        return;
    }
    for event in &batch.payload.events {
        let UsageEvent::RequestEvent(request) = event else {
            continue;
        };
        let (status_class, outcome) =
            crate::observability::core_request_class(request.http_status, &request.outcome);
        metrics.record_core_request(
            &batch.payload.core_version,
            status_class,
            outcome,
            request.latency_ms.map(Duration::from_millis),
        );
    }
}

/// Whether the batch reports a key state change that alters key selectability.
///
/// These are the outcomes `core` projects into `api_keys`, `api_key_quarantines`, or the
/// snapshot's key status, so a snapshot built before them no longer reflects control.
fn batch_changes_key_selectability(batch: &UsageBatch) -> bool {
    batch.payload.events.iter().any(|event| {
        let UsageEvent::KeyHealth(health) = event else {
            return false;
        };
        matches!(
            health.outcome.as_str(),
            crate::core::KEY_HEALTH_MARKED_EXHAUSTED
                | crate::core::KEY_HEALTH_RESTORED_ACTIVE
                | crate::core::KEY_HEALTH_QUARANTINED
        )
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

/// Documents the materialization contract for operators and follow-up work.
pub(crate) fn materialization_contract() -> serde_json::Value {
    json!({
        "durable_records": ["control.core_usage_batches", "control.core_usage_events"],
        "idempotency": ["batch_id", "event_id", "control.core_usage_materializations"],
        "materializer": "UsageMaterializer",
        "default_materializer": "postgres",
        "pending_retry_secs": PENDING_RETRY_WINDOW_SECS,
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
        Event::RequestEvent(request_event_body(id))
    }

    fn request_event_body(id: &str) -> RequestEvent {
        RequestEvent {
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
        }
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

    // PostgreSQL coverage. Skipped (with a printed note) when TAVILY_TEST_PG_URL is unset.
    // The materializer is built directly: these tests pin the projections, not the router.

    async fn pg_materializer() -> Option<(crate::store::KeyStore, sqlx::PgPool)> {
        let url = crate::tests::support::pg_test_database_url()?;
        crate::tests::support::apply_pg_test_migrations(&url).await;
        let pool = sqlx::PgPool::connect(&url).await.expect("connect postgres");
        let store =
            crate::store::KeyStore::new_postgres_with_time(&url, crate::BackendTime::system())
                .await
                .expect("open store");
        Some((store, pool))
    }

    async fn seed_user(pool: &sqlx::PgPool, user_id: &str, now: i64) {
        sqlx::query(
            "INSERT INTO core.users (id, active, created_at, updated_at) \
             VALUES ($1, 1, $2, $2)",
        )
        .bind(user_id)
        .bind(now)
        .execute(pool)
        .await
        .expect("seed user");
    }

    async fn seed_lease(pool: &sqlx::PgPool, lease_id: &str, user_id: &str, now: i64) {
        sqlx::query(
            "INSERT INTO control.core_quota_leases \
             (lease_id, request_id, instance_id, scope, subject_id, snapshot_revision, \
              window_start, window_end, granted_credits, granted_raw_requests, \
              granted_business_calls, expires_at, created_at, updated_at) \
             VALUES ($1, $2, 'core-1', 'user', $3, 1, $4, $5, 100, 0, 0, $6, $7, $7)",
        )
        .bind(lease_id)
        .bind(format!("req-{lease_id}"))
        .bind(user_id)
        .bind(now - 60)
        .bind(now + 32 * 24 * 60 * 60)
        .bind(now + 3_600)
        .bind(now)
        .execute(pool)
        .await
        .expect("seed lease");
    }

    async fn day_usage(pool: &sqlx::PgPool, user_id: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COALESCE(SUM(count), 0)::bigint FROM core.account_usage_buckets \
             WHERE user_id = $1 AND granularity = 'day'",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("day usage")
    }

    /// A terminal charge retried after a later failure reuses the settlement id derived
    /// from the reservation. Control must apply the ledger and usage exactly once even
    /// when the retry arrives in a separate batch.
    #[tokio::test]
    async fn duplicate_settlement_event_ids_apply_once() {
        let Some((store, pool)) = pg_materializer().await else {
            return;
        };
        let user_id = format!("usr-dup-{}", uuid::Uuid::new_v4().simple());
        let lease_id = format!("lease-dup-{}", uuid::Uuid::new_v4().simple());
        let now = 1_800_000_000_i64;
        seed_user(&pool, &user_id, now).await;
        seed_lease(&pool, &lease_id, &user_id, now).await;

        let event_id = format!("settle-res-{}-{lease_id}", uuid::Uuid::new_v4().simple());
        let settlement = UsageEvent::LeaseSettlement(hikari_protocol::LeaseSettlement {
            event_id: event_id.clone(),
            lease_id: lease_id.clone(),
            scope: LeaseScope::User,
            subject_id: user_id.clone(),
            consumed: QuotaAmounts {
                credits: 10,
                raw_requests: 0,
                business_calls: 0,
            },
            released: QuotaAmounts {
                credits: 90,
                raw_requests: 0,
                business_calls: 0,
            },
            reason: Some("request_charge".to_string()),
        });
        let materializer = PostgresMaterializer::new(std::sync::Arc::new(store));
        for batch_id in ["batch-dup-1", "batch-dup-2"] {
            let report = materializer
                .materialize(&envelope(vec![settlement.clone()]))
                .await
                .expect("materialize");
            assert_eq!(report.state, "applied", "{batch_id}");
        }
        let ledger = sqlx::query_as::<_, (i64, i64)>(
            "SELECT consumed_credits, released_credits FROM control.core_quota_leases \
             WHERE lease_id = $1",
        )
        .bind(&lease_id)
        .fetch_one(&pool)
        .await
        .expect("ledger row");
        assert_eq!(ledger, (10, 90), "the retried settlement applies once");
        assert_eq!(day_usage(&pool, &user_id).await, 10);
    }

    /// Credits a core could not meter locally arrive as an excess debt event. Control must
    /// charge them to the same quota counters and apply a replay once.
    #[tokio::test]
    async fn quota_excess_debt_charges_usage_once() {
        let Some((store, pool)) = pg_materializer().await else {
            return;
        };
        let user_id = format!("usr-debt-{}", uuid::Uuid::new_v4().simple());
        let now = 1_800_000_000_i64;
        seed_user(&pool, &user_id, now).await;

        let event_id = format!("debt-res-{}-user-{user_id}", uuid::Uuid::new_v4().simple());
        let debt = UsageEvent::RequestEvent(hikari_protocol::RequestEvent {
            event_id: event_id.clone(),
            request_id: Some("res-debt".to_string()),
            token_id: None,
            account_id: Some(user_id.clone()),
            credits: Some(20),
            operational_class: Some(crate::core::OPERATIONAL_CLASS_QUOTA_EXCESS_DEBT.to_string()),
            ..request_event_body(&event_id)
        });
        let materializer = PostgresMaterializer::new(std::sync::Arc::new(store));
        for _ in 0..2 {
            let report = materializer
                .materialize(&envelope(vec![debt.clone()]))
                .await
                .expect("materialize");
            assert_eq!(report.state, "applied");
        }
        assert_eq!(
            day_usage(&pool, &user_id).await,
            20,
            "the debt is charged exactly once"
        );
        let account_rollup: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(value), 0)::bigint \
             FROM core.account_usage_rollup_buckets \
             WHERE user_id = $1 AND metric_kind = 'business_credits' \
               AND bucket_kind = 'utc_day'",
        )
        .bind(&user_id)
        .fetch_one(&pool)
        .await
        .expect("account credit rollup");
        assert_eq!(
            account_rollup, 20,
            "the debt reaches the credit rollup once"
        );
        let logs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observability.request_logs WHERE request_user_id = $1",
        )
        .bind(&user_id)
        .fetch_one(&pool)
        .await
        .expect("request logs");
        assert_eq!(logs, 0, "debt is not a request log");
    }

    #[test]
    fn pending_sweep_throttles_idle_requests_and_drains_a_backlog() {
        let mut sweep = PendingSweep::default();
        let start = 1_800_000_000_i64;
        assert_eq!(
            sweep.begin(start),
            Some(start - PENDING_RETRY_WINDOW_SECS),
            "the first request after startup covers the whole retry window"
        );
        sweep.finish(0, 0, start - PENDING_RETRY_WINDOW_SECS);
        assert_eq!(
            sweep.begin(start + PENDING_SWEEP_MIN_INTERVAL_SECS - 1),
            None,
            "an empty sweep holds the next request back to the backstop"
        );
        assert_eq!(
            sweep.begin(start + PENDING_SWEEP_MIN_INTERVAL_SECS),
            Some(start + PENDING_SWEEP_MIN_INTERVAL_SECS - PENDING_SWEEP_CLIP_SECS),
            "the served request clips the scan to the fresh window"
        );
        sweep.finish(
            PENDING_RETRY_BATCH,
            1,
            start + PENDING_SWEEP_MIN_INTERVAL_SECS - PENDING_SWEEP_CLIP_SECS,
        );
        assert!(
            sweep
                .begin(start + PENDING_SWEEP_MIN_INTERVAL_SECS + 1)
                .is_some(),
            "a full batch drains back to back"
        );
    }

    #[test]
    fn pending_sweep_backs_off_when_a_full_batch_makes_no_progress() {
        let mut sweep = PendingSweep::default();
        let start = 1_800_000_000_i64;
        assert!(sweep.begin(start).is_some());
        sweep.finish(PENDING_RETRY_BATCH, 0, start - PENDING_RETRY_WINDOW_SECS);
        assert_eq!(
            sweep.begin(start + 1),
            None,
            "rows that defer again must not be re-read on every accepted batch"
        );
    }

    #[test]
    fn pending_deep_sweep_rereads_the_whole_retry_window() {
        let mut sweep = PendingSweep::default();
        let start = 1_800_000_000_i64;
        assert_eq!(sweep.begin(start), Some(start - PENDING_RETRY_WINDOW_SECS));
        sweep.finish(0, 0, start - PENDING_RETRY_WINDOW_SECS);
        let deep_at = start + PENDING_DEEP_SWEEP_INTERVAL_SECS;
        assert_eq!(
            sweep.begin(deep_at),
            Some(deep_at - PENDING_RETRY_WINDOW_SECS),
            "the deep sweep re-reads the whole retry window"
        );
    }

    #[test]
    fn pending_sweep_drains_a_backlog_inside_the_window_it_was_found_in() {
        let mut sweep = PendingSweep::default();
        let start = 1_800_000_000_i64;
        let floor = start - PENDING_RETRY_WINDOW_SECS;
        assert_eq!(sweep.begin(start), Some(floor));
        // A deferred event whose lease never arrived can sit far outside the clip. The deep
        // sweep finds it; a full batch of progress must keep draining that same window, because
        // the clip does not reach it and a recomputed deep window drops its oldest rows.
        sweep.finish(PENDING_RETRY_BATCH, PENDING_RETRY_BATCH, floor);
        let next = sweep.begin(start + 1);
        assert_eq!(
            next,
            Some(floor),
            "a deep batch in progress keeps the window the backlog lives in"
        );
        sweep.finish(0, 0, floor);
        assert_eq!(
            sweep.begin(start + 2),
            None,
            "a drained backlog returns to the backstop interval"
        );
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
