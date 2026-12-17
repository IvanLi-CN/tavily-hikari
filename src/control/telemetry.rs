//! Control-plane core fleet metrics (REQ-CCP-012).
//!
//! The control role is the only external scrape target, so the fleet registry, the
//! current configuration revision, and the usage-ingest backlog are published into the
//! shared observability registry from one periodic refresher. The exported series names
//! and their alert recipes are documented in [`crate::observability`].

use std::sync::Arc;
use std::time::Duration;

use tracing::warn;

use super::fleet::InstanceRow;
use super::{ControlError, ControlPlane, config};
use crate::observability::{CoreFleetSample, CoreInstanceSample, global_metrics};

/// Refresh cadence. Spool growth, ingest stall, and heartbeat loss alerts are expressed in
/// minutes, so refreshing faster than the alert window is enough without extra query load.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Look-back for the pending-projection gauge, matching the ingest retry window.
const PENDING_WINDOW_SECS: i64 = 24 * 60 * 60;

/// Upper bound on the pending-projection count; a large backlog stays a bounded number.
const PENDING_SAMPLE_LIMIT: i64 = 1000;

/// Starts the periodic core fleet metrics refresher.
///
/// The refresher only logs: a database hiccup must never fail the control listener, and
/// the last published sample stays scrapeable until the next successful refresh.
pub(crate) fn spawn_refresher(plane: &Arc<ControlPlane>) {
    if !global_metrics().recording_enabled() {
        return;
    }
    let plane = plane.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(REFRESH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(error) = publish(&plane).await {
                warn!(
                    component = "control",
                    event = "core_fleet_metrics_failed",
                    err = ?error,
                    "core fleet metric refresh failed"
                );
            }
        }
    });
}

/// Publishes one snapshot of the control-plane fleet series.
pub(crate) async fn publish(plane: &ControlPlane) -> Result<(), ControlError> {
    global_metrics().publish_core_fleet(&sample(plane).await?);
    Ok(())
}

async fn sample(plane: &ControlPlane) -> Result<CoreFleetSample, ControlError> {
    let (rows, max_instances) = match plane.fleet() {
        Ok(fleet) => (fleet.list_instances().await?, fleet.max_replicas()),
        Err(_) => (Vec::new(), 1),
    };
    let (control_config_revision, ingest) = match plane.pg.as_ref() {
        Some(pool) => (
            Some(config::current_revision(pool).await? as i64),
            ingest_sample(pool, plane.now_ts()).await?,
        ),
        None => (None, (None, 0)),
    };
    Ok(CoreFleetSample {
        instances: rows.iter().map(instance_sample).collect(),
        max_instances,
        control_config_revision,
        usage_ingest_lag_seconds: ingest.0,
        usage_ingest_pending_events: ingest.1,
    })
}

fn instance_sample(row: &InstanceRow) -> CoreInstanceSample {
    CoreInstanceSample {
        instance_id: row.instance_id.clone(),
        version: row.version.clone(),
        state: row.state.clone(),
        weight: i64::from(row.weight),
        inflight: row.inflight,
        spool_unacked: row.spool_unacked,
        config_revision: row.config_revision,
        last_heartbeat: row.last_heartbeat,
    }
}

/// Seconds since the last accepted usage batch and the bounded pending-projection count.
///
/// The lag is `None` until a batch has ever arrived; from then on it grows while the
/// ingest path is stalled, which is the alertable signal.
///
/// The pending count comes from the per-batch shortfall, not from the inbox: an inbox anti-join
/// had to prove absence by resolving the whole window through the marker primary key on every
/// refresh, ~400 ms per sample on a production-sized window. Every marker insert bumps
/// `core_usage_batches.materialized_count` through its trigger, so when nothing is stuck no
/// batch satisfies `materialized_count < event_count` and the partial index on that predicate
/// answers the window instantly. The trigger resolves each marker's `event_id` against
/// `core_usage_events` and bumps the batch that owns that event, whatever batch id the marker
/// claims; a request event's per-attempt markers (`<event_id>#<attempt>`) have no inbox row and
/// stay out, so multi-attempt batches cannot saturate early. `materialized_count` saturates at
/// `event_count`.
pub(crate) async fn ingest_sample(
    pool: &sqlx::PgPool,
    now: i64,
) -> Result<(Option<i64>, i64), ControlError> {
    let last_received: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(received_at), 0)::bigint FROM control.core_usage_batches",
    )
    .fetch_one(pool)
    .await
    .map_err(|error| ControlError::database("core_usage_ingest_lag", error))?;
    let lag = (last_received > 0).then(|| now.saturating_sub(last_received).max(0));
    let pending: i64 = sqlx::query_scalar(
        "SELECT LEAST(COALESCE(SUM(event_count - materialized_count), 0), $2)::bigint \
         FROM control.core_usage_batches \
         WHERE received_at >= $1 AND materialized_count < event_count",
    )
    .bind(now.saturating_sub(PENDING_WINDOW_SECS))
    .bind(PENDING_SAMPLE_LIMIT)
    .fetch_one(pool)
    .await
    .map_err(|error| ControlError::database("core_usage_ingest_pending", error))?;
    Ok((lag, pending))
}
