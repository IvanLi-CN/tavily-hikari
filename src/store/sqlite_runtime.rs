use super::{
    KeyStore, ProxyError, SqliteTransaction, is_transient_write_error, sqlite_paths_match,
};
use sqlx::{Connection, Sqlite, SqliteConnection, SqlitePool};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, error, info, warn};

#[path = "sqlite_runtime_cooperative.rs"]
mod cooperative;
pub(crate) use cooperative::SqliteCooperativeQueryOutcome;

#[path = "sqlite_runtime_maintenance_metrics.rs"]
mod maintenance_metrics;
#[cfg(test)]
use maintenance_metrics::transaction_hold_p95_ms;
use maintenance_metrics::{
    SqliteMaintenanceInternalMetric, SqliteMaintenanceMetrics, SqliteMaintenancePermitEvidence,
    format_admin_alerts_warm_window, format_operation_window, format_sqlite_file_state,
    monotonic_delta,
};

#[cfg(test)]
#[path = "sqlite_runtime_metrics_tests.rs"]
mod metrics_tests;

#[cfg(test)]
#[path = "sqlite_runtime_tests.rs"]
mod tests;

const SQLITE_WORKLOAD_LOG_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_BUSY_TIMEOUT_MS: i64 = 5_000;
const ADMIN_PRIVACY_READ_RUN_BUDGET: Duration = Duration::from_secs(2);
const ADMIN_PRIVACY_READ_PROGRESS_HANDLER_OPS: i32 = 1_000;
const ADMIN_ALERTS_READ_RUN_BUDGET: Duration = Duration::from_millis(250);
const ADMIN_ALERTS_READ_PROGRESS_HANDLER_OPS: i32 = 1_000;
const RECONCILIATION_READ_RUN_BUDGET: Duration = Duration::from_millis(250);
const RECONCILIATION_READ_PROGRESS_HANDLER_OPS: i32 = 1_000;

const MAINTENANCE_BULK_MAX_FOREGROUND_RPS: i64 = 5;
const MAINTENANCE_BULK_CONTENTION_COOLDOWN: Duration = Duration::from_secs(5);
const MAINTENANCE_BULK_RESERVED_FOREGROUND_CONNECTIONS: u32 = 2;
const MAINTENANCE_BULK_HEAP_TRIM_INTERVAL: Duration = Duration::from_secs(5 * 60);
const MAINTENANCE_BULK_TURN_BYPASS_AGE: Duration = Duration::from_secs(5);
const MAINTENANCE_RUN_SLOTS: u32 = 1_024;
const FOREGROUND_ACTIVITY_BUCKETS: usize = 10;
const FOREGROUND_ACTIVITY_BUCKET_MS: u64 = 100;
const TRANSACTION_HOLD_BUCKET_UPPER_MS: [u64; 6] = [10, 25, 50, 100, 250, 251];

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct OwnedFinishPause {
    arrived: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
impl OwnedFinishPause {
    pub(crate) async fn wait_until_arrived(&self) {
        self.arrived.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

static OWNED_FINISHES: OnceLock<(Mutex<BTreeMap<SqliteOperation, usize>>, Notify)> =
    OnceLock::new();

fn owned_finishes() -> &'static (Mutex<BTreeMap<SqliteOperation, usize>>, Notify) {
    OWNED_FINISHES.get_or_init(|| (Mutex::new(BTreeMap::new()), Notify::new()))
}

fn register_owned_finish(operation: SqliteOperation) {
    let mut counts = owned_finishes()
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *counts.entry(operation).or_default() += 1;
}

fn complete_owned_finish(operation: SqliteOperation) {
    let mut counts = owned_finishes()
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let count = counts
        .get_mut(&operation)
        .expect("owned SQLite finish count");
    *count -= 1;
    if *count == 0 {
        counts.remove(&operation);
    }
    drop(counts);
    owned_finishes().1.notify_waiters();
}

pub(crate) async fn wait_for_owned_finishes(operations: &[SqliteOperation]) {
    loop {
        let notified = owned_finishes().1.notified();
        let pending = {
            let counts = owned_finishes()
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            operations
                .iter()
                .any(|operation| counts.get(operation).copied().unwrap_or_default() > 0)
        };
        if !pending {
            return;
        }
        notified.await;
    }
}

struct OwnedFinishCompletion {
    operation: SqliteOperation,
}

impl Drop for OwnedFinishCompletion {
    fn drop(&mut self) {
        complete_owned_finish(self.operation);
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum SqliteAdmissionDeferReason {
    BulkBusy,
    CoverageReadiness,
    ForegroundPressure,
    PoolPressure,
    RecentContention,
    QueryDeadline,
    SourceBaseline,
    Other,
}

impl SqliteAdmissionDeferReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::BulkBusy => "bulk_busy",
            Self::CoverageReadiness => "coverage_readiness",
            Self::ForegroundPressure => "foreground_pressure",
            Self::PoolPressure => "pool_pressure",
            Self::RecentContention => "recent_contention",
            Self::QueryDeadline => "query_deadline",
            Self::SourceBaseline => "source_baseline",
            Self::Other => "other",
        }
    }

    fn observability_as_str(self) -> &'static str {
        match self {
            Self::RecentContention => "writer_contention",
            Self::QueryDeadline => "native_query_deadline",
            reason => reason.as_str(),
        }
    }
}

// Keep a deferred ticket through the five-minute scheduler backoff so other
// coordinator activity cannot erase its aged turn before the worker retries.
const MAINTENANCE_BULK_PENDING_IDLE_TIMEOUT: Duration = Duration::from_secs(6 * 60);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum SqliteMaintenanceClass {
    AdminRead,
    AlertProjection,
    CapacityWarm,
    DashboardIntegrity,
    ObservabilityWrite,
    ReconciliationProjection,
    RequestLogsGc,
    RequestStatsFlush,
    ServerPressureRebuild,
}

impl SqliteMaintenanceClass {
    const ALL: [Self; 9] = [
        Self::AdminRead,
        Self::AlertProjection,
        Self::CapacityWarm,
        Self::DashboardIntegrity,
        Self::ObservabilityWrite,
        Self::ReconciliationProjection,
        Self::RequestLogsGc,
        Self::RequestStatsFlush,
        Self::ServerPressureRebuild,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::AdminRead => "admin_read",
            Self::AlertProjection => "alert_projection",
            Self::CapacityWarm => "capacity_warm",
            Self::DashboardIntegrity => "dashboard_integrity",
            Self::ObservabilityWrite => "observability_write",
            Self::ReconciliationProjection => "reconciliation_projection",
            Self::RequestLogsGc => "request_logs_gc",
            Self::RequestStatsFlush => "request_stats_flush",
            Self::ServerPressureRebuild => "server_pressure_rebuild",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingMaintenanceRequest {
    ticket: u64,
    first_requested_at: Instant,
    last_requested_at: Instant,
    preflight_holders: u32,
    ordinary_request: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct MaintenanceClassStats {
    admissions: u64,
    completed: u64,
    stale_requests: u64,
    max_wait_ms: u64,
}

#[derive(Debug, Default)]
struct SqliteMaintenanceCoordinatorState {
    active: Option<SqliteMaintenanceClass>,
    next_ticket: u64,
    pending: BTreeMap<SqliteMaintenanceClass, PendingMaintenanceRequest>,
    stats: BTreeMap<SqliteMaintenanceClass, MaintenanceClassStats>,
}

// The physical semaphore prevents overlapping bulk slices. This fixed-size
// coordinator adds admission fairness without creating an unbounded async
// waiter queue: each maintenance class owns at most one pending request, and
// an inactive request expires after its bounded retry window.
#[derive(Debug, Default)]
struct SqliteMaintenanceCoordinator {
    state: Mutex<SqliteMaintenanceCoordinatorState>,
}

#[derive(Debug)]
struct SqliteMaintenanceAdmissionLease {
    coordinator: Option<Arc<SqliteMaintenanceCoordinator>>,
    class: SqliteMaintenanceClass,
}

impl SqliteMaintenanceAdmissionLease {
    fn postgres_unrestricted() -> Self {
        Self {
            coordinator: None,
            class: SqliteMaintenanceClass::ObservabilityWrite,
        }
    }
}

#[derive(Debug)]
pub(crate) struct SqliteMaintenanceBulkPermit {
    _lease: SqliteMaintenanceAdmissionLease,
    _permit: Option<OwnedSemaphorePermit>,
    _evidence: SqliteMaintenancePermitEvidence,
}

impl SqliteMaintenanceBulkPermit {
    /// Permit for a process that runs without the SQLite runtime.
    ///
    /// PostgreSQL has no `BEGIN IMMEDIATE` writer lock and no single-connection pool, so the
    /// pressure heuristics this coordinator implements do not describe it. The maintenance
    /// slices must still run, so admission is granted unconditionally.
    pub(crate) fn postgres_unrestricted() -> Self {
        Self {
            _lease: SqliteMaintenanceAdmissionLease::postgres_unrestricted(),
            _permit: None,
            _evidence: SqliteMaintenancePermitEvidence::disabled(),
        }
    }

    pub(crate) fn retain_progress_continuation(&self) {
        self._lease.retain_progress_continuation();
    }
}

#[derive(Debug)]
pub(crate) struct SqliteMaintenancePreflightLease {
    coordinator: Arc<SqliteMaintenanceCoordinator>,
    class: SqliteMaintenanceClass,
    ticket: u64,
    cancel_on_drop: bool,
}

impl SqliteMaintenancePreflightLease {
    /// Keep the fair ticket for the actual bulk admission attempt. Before this
    /// point, dropping the guard cancels a preflight that never reached the
    /// operation's admission boundary.
    pub(crate) fn preserve_ticket(mut self) {
        self.cancel_on_drop = false;
        self.coordinator
            .promote_preflight_request(self.class, self.ticket);
    }
}

impl Drop for SqliteMaintenancePreflightLease {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.coordinator
                .release_preflight_request(self.class, self.ticket, true);
        }
    }
}

impl Drop for SqliteMaintenanceAdmissionLease {
    fn drop(&mut self) {
        let Some(coordinator) = self.coordinator.as_ref() else {
            return;
        };
        let mut state = coordinator
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        debug_assert_eq!(state.active, Some(self.class));
        if state.active == Some(self.class) {
            state.active = None;
            let stats = state.stats.entry(self.class).or_default();
            stats.completed = stats.completed.saturating_add(1);
        }
    }
}

impl SqliteMaintenanceAdmissionLease {
    fn retain_progress_continuation(&self) {
        if let Some(coordinator) = self.coordinator.as_ref() {
            coordinator.register_continuation(self.class);
        }
    }
}

impl SqliteMaintenanceCoordinator {
    fn retain_request_for_defer(reason: SqliteAdmissionDeferReason) -> bool {
        !matches!(reason, SqliteAdmissionDeferReason::BulkBusy)
    }

    fn cancel_request(&self, class: SqliteMaintenanceClass) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.pending.remove(&class);
    }

    fn release_preflight_request(
        &self,
        class: SqliteMaintenanceClass,
        ticket: u64,
        cancel_if_unused: bool,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cancel = state.pending.get_mut(&class).is_some_and(|pending| {
            if pending.ticket != ticket {
                return false;
            }
            pending.preflight_holders = pending.preflight_holders.saturating_sub(1);
            cancel_if_unused && pending.preflight_holders == 0 && !pending.ordinary_request
        });
        if cancel {
            state.pending.remove(&class);
        }
    }

    fn promote_preflight_request(&self, class: SqliteMaintenanceClass, ticket: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(pending) = state.pending.get_mut(&class)
            && pending.ticket == ticket
        {
            pending.preflight_holders = pending.preflight_holders.saturating_sub(1);
            pending.ordinary_request = true;
        }
    }

    fn register_request(&self, class: SqliteMaintenanceClass) -> u64 {
        self.register_request_with_kind(class, false)
    }

    fn register_preflight_request(&self, class: SqliteMaintenanceClass) -> u64 {
        self.register_request_with_kind(class, true)
    }

    fn register_request_with_kind(&self, class: SqliteMaintenanceClass, preflight: bool) -> u64 {
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_idle_requests(&mut state, now);
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.saturating_add(1);
        let pending = state
            .pending
            .entry(class)
            .or_insert(PendingMaintenanceRequest {
                ticket,
                first_requested_at: now,
                last_requested_at: now,
                preflight_holders: 0,
                ordinary_request: false,
            });
        pending.last_requested_at = now;
        if preflight {
            pending.preflight_holders = pending.preflight_holders.saturating_add(1);
        } else {
            pending.ordinary_request = true;
        }
        pending.ticket
    }

    fn register_continuation(&self, class: SqliteMaintenanceClass) {
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.active != Some(class) || state.pending.contains_key(&class) {
            return;
        }
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.saturating_add(1);
        state.pending.insert(
            class,
            PendingMaintenanceRequest {
                ticket,
                first_requested_at: now,
                last_requested_at: now,
                preflight_holders: 0,
                ordinary_request: true,
            },
        );
    }

    fn is_turn(&self, class: SqliteMaintenanceClass, allow_aged_turn: bool) -> bool {
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_idle_requests(&mut state, now);
        Self::eligible_pending(&state, class, now, allow_aged_turn)
    }

    fn turn_bypass_due(&self, class: SqliteMaintenanceClass) -> bool {
        let now = Instant::now();
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.pending.get(&class).is_some_and(|pending| {
            now.saturating_duration_since(pending.first_requested_at)
                >= MAINTENANCE_BULK_TURN_BYPASS_AGE
        })
    }

    fn try_start_shared(
        coordinator: &Arc<Self>,
        class: SqliteMaintenanceClass,
        allow_aged_turn: bool,
    ) -> Option<SqliteMaintenanceAdmissionLease> {
        let now = Instant::now();
        let mut state = coordinator
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_idle_requests(&mut state, now);
        if state.active.is_some() || !Self::eligible_pending(&state, class, now, allow_aged_turn) {
            return None;
        }
        let pending = state
            .pending
            .remove(&class)
            .expect("the selected maintenance class has a pending request");
        let wait_ms = now
            .saturating_duration_since(pending.first_requested_at)
            .as_millis()
            .min(u64::MAX as u128) as u64;
        state.active = Some(class);
        let stats = state.stats.entry(class).or_default();
        stats.admissions = stats.admissions.saturating_add(1);
        stats.max_wait_ms = stats.max_wait_ms.max(wait_ms);
        debug!(
            component = "db",
            event = "sqlite_maintenance_admitted",
            maintenance_class = class.as_str(),
            pending_age_ms = wait_ms,
            "SQLite maintenance slice admitted"
        );
        Some(SqliteMaintenanceAdmissionLease {
            coordinator: Some(coordinator.clone()),
            class,
        })
    }

    fn snapshot(&self) -> String {
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_idle_requests(&mut state, now);
        let active = state
            .active
            .map(SqliteMaintenanceClass::as_str)
            .unwrap_or("none");
        let classes = SqliteMaintenanceClass::ALL
            .into_iter()
            .map(|class| {
                let pending_age_ms = state.pending.get(&class).map(|pending| {
                    now.saturating_duration_since(pending.first_requested_at)
                        .as_millis()
                        .min(u64::MAX as u128) as u64
                });
                let stats = state.stats.get(&class).copied().unwrap_or_default();
                format!(
                    "{}:pending_age_ms={},admissions={},completed={},max_wait_ms={},stale={}",
                    class.as_str(),
                    pending_age_ms
                        .map(|age| age.to_string())
                        .unwrap_or_else(|| "none".to_string()),
                    stats.admissions,
                    stats.completed,
                    stats.max_wait_ms,
                    stats.stale_requests,
                )
            })
            .collect::<Vec<_>>()
            .join("|");
        format!("active={active},classes={classes}")
    }

    #[cfg(test)]
    fn pending_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending
            .len()
    }

    #[cfg(test)]
    fn active_class(&self) -> Option<SqliteMaintenanceClass> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
    }

    fn oldest_pending(state: &SqliteMaintenanceCoordinatorState) -> Option<SqliteMaintenanceClass> {
        state
            .pending
            .iter()
            .min_by_key(|(class, pending)| (pending.first_requested_at, pending.ticket, **class))
            .map(|(class, _)| *class)
    }

    fn eligible_pending(
        state: &SqliteMaintenanceCoordinatorState,
        class: SqliteMaintenanceClass,
        now: Instant,
        allow_aged_turn: bool,
    ) -> bool {
        let Some(oldest_class) = Self::oldest_pending(state) else {
            return false;
        };
        if oldest_class == class {
            return true;
        }
        if !allow_aged_turn {
            return false;
        }
        // The oldest class remains preferred, but its worker may be asleep
        // after registering the ticket. Let a caller take its own bounded-age
        // turn only when that oldest worker is no longer actively retrying.
        let oldest_is_idle = state.pending.get(&oldest_class).is_some_and(|pending| {
            now.saturating_duration_since(pending.last_requested_at)
                >= MAINTENANCE_BULK_TURN_BYPASS_AGE
        });
        if !oldest_is_idle {
            return false;
        }
        state.pending.get(&class).is_some_and(|pending| {
            now.saturating_duration_since(pending.first_requested_at)
                >= MAINTENANCE_BULK_TURN_BYPASS_AGE
        })
    }

    fn prune_idle_requests(state: &mut SqliteMaintenanceCoordinatorState, now: Instant) {
        // Expire abandoned tickets by retry activity, not by their original queue age.
        let stale = state
            .pending
            .iter()
            .filter_map(|(class, pending)| {
                (now.saturating_duration_since(pending.last_requested_at)
                    >= MAINTENANCE_BULK_PENDING_IDLE_TIMEOUT)
                    .then_some(*class)
            })
            .collect::<Vec<_>>();
        for class in stale {
            state.pending.remove(&class);
            let stats = state.stats.entry(class).or_default();
            stats.stale_requests = stats.stale_requests.saturating_add(1);
        }
    }
}

#[derive(Debug)]
pub(crate) struct SqliteMaintenanceRunLease {
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum SqliteOperation {
    AdminMutation,
    AdminAlertsRead,
    AdminAlertsCacheWarm,
    DashboardQuotaRead,
    AdminPrivacyRead,
    AdminRead,
    AlertProjection,
    BillingLedgerAuditRead,
    DashboardIntegrityWrite,
    ForegroundJobTrigger,
    RequestLogsGc,
    RequestStatsFlush,
    ObservabilityDeferredWrite,
    ServerPressureRebuild,
    ReconciliationProjection,
    ScheduledJobControl,
    MaintenanceCapacityWarm,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ReconciliationReadKind {
    CandidateRecent,
    CandidateBacklog,
    CandidateHydrate,
    BillingHydrate,
    ResearchCandidates,
    HistoricalProjection,
}

impl ReconciliationReadKind {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 6] = [
        Self::CandidateRecent,
        Self::CandidateBacklog,
        Self::CandidateHydrate,
        Self::BillingHydrate,
        Self::ResearchCandidates,
        Self::HistoricalProjection,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::CandidateRecent => "candidate_recent",
            Self::CandidateBacklog => "candidate_backlog",
            Self::CandidateHydrate => "candidate_hydrate",
            Self::BillingHydrate => "billing_hydrate",
            Self::ResearchCandidates => "research_candidates",
            Self::HistoricalProjection => "historical_projection",
        }
    }
}

impl SqliteOperation {
    fn as_str(self) -> &'static str {
        match self {
            Self::AdminMutation => "admin_mutation",
            Self::AdminAlertsRead => "admin_alerts_read",
            Self::AdminAlertsCacheWarm => "admin_alerts_cache_warm",
            Self::DashboardQuotaRead => "dashboard_quota_read",
            Self::AdminPrivacyRead => "admin_privacy_read",
            Self::AdminRead => "admin_read",
            Self::AlertProjection => "alert_projection",
            Self::BillingLedgerAuditRead => "billing_ledger_audit_read",
            Self::DashboardIntegrityWrite => "dashboard_integrity_write",
            Self::ForegroundJobTrigger => "foreground_job_trigger",
            Self::RequestLogsGc => "request_logs_gc",
            Self::RequestStatsFlush => "request_stats_flush",
            Self::ObservabilityDeferredWrite => "observability_deferred_write",
            Self::ServerPressureRebuild => "server_pressure_rebuild",
            Self::ReconciliationProjection => "reconciliation_projection",
            Self::ScheduledJobControl => "scheduled_job_control",
            Self::MaintenanceCapacityWarm => "maintenance_capacity_warm",
        }
    }

    fn workload_class(self) -> &'static str {
        match self {
            Self::AdminMutation | Self::ForegroundJobTrigger => "foreground_work",
            Self::AdminAlertsRead
            | Self::AdminAlertsCacheWarm
            | Self::DashboardQuotaRead
            | Self::AdminPrivacyRead
            | Self::BillingLedgerAuditRead => "maintenance_read",
            Self::AdminRead
            | Self::AlertProjection
            | Self::DashboardIntegrityWrite
            | Self::RequestLogsGc
            | Self::RequestStatsFlush
            | Self::ObservabilityDeferredWrite
            | Self::ServerPressureRebuild
            | Self::ReconciliationProjection => "maintenance_bulk",
            Self::ScheduledJobControl => "maintenance_control",
            Self::MaintenanceCapacityWarm => "maintenance_bulk",
        }
    }

    fn acquire_budget(self) -> Duration {
        match self {
            Self::AdminMutation => Duration::from_millis(100),
            Self::AdminAlertsRead
            | Self::AdminAlertsCacheWarm
            | Self::DashboardQuotaRead
            | Self::AdminPrivacyRead
            | Self::AdminRead
            | Self::AlertProjection
            | Self::DashboardIntegrityWrite
            | Self::ScheduledJobControl => Duration::from_millis(100),
            Self::ForegroundJobTrigger => Duration::from_millis(250),
            Self::RequestLogsGc
            | Self::RequestStatsFlush
            | Self::ObservabilityDeferredWrite
            | Self::ServerPressureRebuild
            | Self::ReconciliationProjection => Duration::from_millis(100),
            Self::MaintenanceCapacityWarm => Duration::from_millis(100),
            _ => Duration::from_secs(5),
        }
    }

    fn begin_budget(self) -> Duration {
        match self {
            Self::AdminMutation => Duration::from_millis(100),
            Self::AdminAlertsRead
            | Self::AdminAlertsCacheWarm
            | Self::DashboardQuotaRead
            | Self::AdminPrivacyRead
            | Self::AdminRead
            | Self::AlertProjection
            | Self::DashboardIntegrityWrite
            | Self::RequestStatsFlush
            | Self::ScheduledJobControl => Duration::from_millis(100),
            Self::ForegroundJobTrigger => Duration::from_millis(100),
            Self::RequestLogsGc | Self::ServerPressureRebuild | Self::ReconciliationProjection => {
                Duration::from_millis(250)
            }
            Self::ObservabilityDeferredWrite => Duration::from_millis(100),
            Self::MaintenanceCapacityWarm => Duration::from_millis(100),
            _ => Duration::from_secs(5),
        }
    }

    fn busy_timeout_override_ms(self) -> Option<i64> {
        match self {
            // These bounded maintenance phases must yield before their
            // cooperative run budget expires. A connection-local timeout
            // returns writer contention as a typed defer without cancelling
            // a future that still owns the physical connection.
            Self::AdminAlertsRead
            | Self::AdminAlertsCacheWarm
            | Self::DashboardQuotaRead
            | Self::AdminPrivacyRead
            | Self::AdminRead
            | Self::AdminMutation
            | Self::AlertProjection
            | Self::DashboardIntegrityWrite
            | Self::ObservabilityDeferredWrite
            | Self::ReconciliationProjection => Some(100),
            _ => None,
        }
    }

    fn is_maintenance_bulk(self) -> bool {
        matches!(
            self,
            Self::AdminRead
                | Self::AlertProjection
                | Self::DashboardIntegrityWrite
                | Self::RequestLogsGc
                | Self::RequestStatsFlush
                | Self::ObservabilityDeferredWrite
                | Self::ServerPressureRebuild
                | Self::ReconciliationProjection
                | Self::MaintenanceCapacityWarm
        )
    }

    fn maintenance_class(self) -> Option<SqliteMaintenanceClass> {
        match self {
            Self::AdminRead => Some(SqliteMaintenanceClass::AdminRead),
            Self::AlertProjection => Some(SqliteMaintenanceClass::AlertProjection),
            Self::MaintenanceCapacityWarm => Some(SqliteMaintenanceClass::CapacityWarm),
            Self::DashboardIntegrityWrite => Some(SqliteMaintenanceClass::DashboardIntegrity),
            Self::ObservabilityDeferredWrite => Some(SqliteMaintenanceClass::ObservabilityWrite),
            Self::ReconciliationProjection => {
                Some(SqliteMaintenanceClass::ReconciliationProjection)
            }
            Self::RequestLogsGc => Some(SqliteMaintenanceClass::RequestLogsGc),
            Self::RequestStatsFlush => Some(SqliteMaintenanceClass::RequestStatsFlush),
            Self::ServerPressureRebuild => Some(SqliteMaintenanceClass::ServerPressureRebuild),
            _ => None,
        }
    }

    fn probes_recent_contention(self) -> bool {
        // The coalescer can atomically restore an uncommitted batch. Let it
        // make one bounded attempt on its nominal wake instead of extending a
        // prior writer conflict into a multi-second backlog. Projection uses
        // the same bounded probe; other bulk work keeps the full cooldown.
        matches!(
            self,
            Self::AdminRead
                | Self::ObservabilityDeferredWrite
                | Self::RequestStatsFlush
                | Self::ReconciliationProjection
        )
    }
}

impl fmt::Display for SqliteOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Default)]
struct OperationWindow {
    calls: u64,
    deferred: u64,
    errors: u64,
    retries: u64,
    discarded_connections: u64,
    pool_wait_ms: u64,
    begin_wait_ms: u64,
    hold_ms: u64,
    hold_histogram: [u64; TRANSACTION_HOLD_BUCKET_UPPER_MS.len()],
    rows_affected: u64,
    connection_cache_write_pages: u64,
    connection_cache_write_sampled: bool,
    connection_cache_write_sample_failed: bool,
    cooperative_read_elapsed_ms: u64,
    cooperative_read_deadlines: u64,
    deferred_by_reason: BTreeMap<SqliteAdmissionDeferReason, u64>,
}

#[derive(Clone, Debug, Default)]
struct ReconciliationReadWindow {
    calls: u64,
    elapsed_ms: u64,
    deadlines: u64,
    deferred: u64,
    discarded_connections: u64,
    connection_cache_write_pages: u64,
    connection_cache_write_sampled: bool,
    connection_cache_write_sample_failed: bool,
    key_observation_reuses: u64,
    key_observation_identity_misses: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct AdminAlertsWarmWindow {
    slices: u64,
    publishes: u64,
    generation_discards: u64,
    defers: u64,
    cold_misses: u64,
    canonical_events_indexed_reads: u64,
    canonical_catalog_payload_slices: u64,
    canonical_group_build_slices: u64,
    canonical_group_reduction_slices: u64,
    canonical_group_publishes: u64,
    canonical_group_defers: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SqliteOperationTelemetry {
    pub(crate) connection_cache_write_pages: u64,
    pub(crate) connection_cache_write_sampled: bool,
    pub(crate) connection_cache_write_sample_failed: bool,
    connection_cache_write_samples: u64,
    connection_cache_write_sample_failures: u64,
    pub(crate) cooperative_read_elapsed_ms: u64,
    pub(crate) cooperative_read_deadlines: u64,
}

impl SqliteOperationTelemetry {
    pub(crate) fn delta_since(self, earlier: Self) -> Self {
        Self {
            connection_cache_write_pages: self
                .connection_cache_write_pages
                .saturating_sub(earlier.connection_cache_write_pages),
            connection_cache_write_sampled: self.connection_cache_write_samples
                > earlier.connection_cache_write_samples,
            connection_cache_write_sample_failed: self.connection_cache_write_sample_failures
                > earlier.connection_cache_write_sample_failures,
            connection_cache_write_samples: self
                .connection_cache_write_samples
                .saturating_sub(earlier.connection_cache_write_samples),
            connection_cache_write_sample_failures: self
                .connection_cache_write_sample_failures
                .saturating_sub(earlier.connection_cache_write_sample_failures),
            cooperative_read_elapsed_ms: self
                .cooperative_read_elapsed_ms
                .saturating_sub(earlier.cooperative_read_elapsed_ms),
            cooperative_read_deadlines: self
                .cooperative_read_deadlines
                .saturating_sub(earlier.cooperative_read_deadlines),
        }
    }
}

#[derive(Debug)]
struct WorkloadWindow {
    started_at: Instant,
    operations: BTreeMap<SqliteOperation, OperationWindow>,
    reconciliation_reads: BTreeMap<ReconciliationReadKind, ReconciliationReadWindow>,
    admin_alerts_warm: AdminAlertsWarmWindow,
    last_process_write_bytes: Option<u64>,
    last_cgroup_write_bytes: Option<u64>,
    minimum_idle_connections: Option<u32>,
    maximum_in_use_connections: u32,
    maximum_acquire_waiters: u32,
}

#[derive(Clone, Debug, Default)]
struct SqliteFileStatePaths {
    core: Option<PathBuf>,
    observability: Option<PathBuf>,
}

impl Default for WorkloadWindow {
    fn default() -> Self {
        Self {
            started_at: Instant::now(),
            operations: BTreeMap::new(),
            reconciliation_reads: BTreeMap::new(),
            admin_alerts_warm: AdminAlertsWarmWindow::default(),
            last_process_write_bytes: None,
            last_cgroup_write_bytes: None,
            minimum_idle_connections: None,
            maximum_in_use_connections: 0,
            maximum_acquire_waiters: 0,
        }
    }
}

#[derive(Debug)]
struct SqliteRuntimeInner {
    admission_bypass: AtomicBool,
    pool: SqlitePool,
    maximum_connections: u32,
    maintenance_bulk: Arc<Semaphore>,
    maintenance_coordinator: Arc<SqliteMaintenanceCoordinator>,
    maintenance_metrics: Arc<SqliteMaintenanceMetrics>,
    maintenance_shutdown: AtomicBool,
    maintenance_runs: Arc<Semaphore>,
    maintenance_run_shutdown: AtomicBool,
    last_bulk_heap_trim_at: Mutex<Option<Instant>>,
    last_contention_at: Mutex<Option<Instant>>,
    contention_warning_active: AtomicBool,
    foreground_activity: ForegroundActivityMeter,
    admin_alerts_cache_warm_liveness: AtomicBool,
    admin_alerts_cache_warm_liveness_permit: AtomicBool,
    admin_alerts_cache_warm_liveness_stage_active: AtomicBool,
    acquire_waiters: AtomicU32,
    peak_acquire_waiters: AtomicU32,
    workload: Mutex<WorkloadWindow>,
    // Run summaries need monotonic operation counters. The 60-second workload
    // window intentionally resets after emission and cannot be used as a
    // before/after source for one reconciliation run.
    operation_telemetry: Mutex<BTreeMap<SqliteOperation, SqliteOperationTelemetry>>,
    file_state_paths: Mutex<SqliteFileStatePaths>,
    #[cfg(test)]
    fail_next_reconciliation_research_read: AtomicBool,
    #[cfg(test)]
    fail_next_owned_finish_restore: AtomicBool,
    #[cfg(test)]
    owned_finish_pause: Mutex<Option<OwnedFinishPause>>,
    #[cfg(any(test, debug_assertions))]
    force_next_cooperative_query_deadline: AtomicBool,
    #[cfg(any(test, debug_assertions))]
    force_cooperative_query_deadline_after_reads: AtomicU32,
}

#[derive(Debug)]
struct ForegroundActivityMeter {
    buckets: [AtomicU64; FOREGROUND_ACTIVITY_BUCKETS],
    started_slot: u64,
    last_high_pressure_slot: AtomicU64,
}

impl ForegroundActivityMeter {
    fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            started_slot: foreground_activity_slot(),
            last_high_pressure_slot: AtomicU64::new(0),
        }
    }

    fn record_at(&self, slot: u64) {
        const COUNT_BITS: u32 = 16;
        const COUNT_MASK: u64 = (1 << COUNT_BITS) - 1;
        let bucket = &self.buckets[(slot as usize) % FOREGROUND_ACTIVITY_BUCKETS];
        loop {
            let current = bucket.load(AtomicOrdering::Acquire);
            let epoch = current >> COUNT_BITS;
            let count = current & COUNT_MASK;
            let next_count = if epoch == slot {
                count.saturating_add(1).min(COUNT_MASK)
            } else {
                1
            };
            let next = (slot << COUNT_BITS) | next_count;
            if bucket
                .compare_exchange(
                    current,
                    next,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                )
                .is_ok()
            {
                break;
            }
        }
        if self.rps_at(slot) > MAINTENANCE_BULK_MAX_FOREGROUND_RPS {
            self.last_high_pressure_slot
                .fetch_max(slot, AtomicOrdering::AcqRel);
        }
    }

    fn rps_at(&self, current_slot: u64) -> i64 {
        let arrivals = self
            .buckets
            .iter()
            .filter_map(|bucket| {
                const COUNT_BITS: u32 = 16;
                const COUNT_MASK: u64 = (1 << COUNT_BITS) - 1;
                let value = bucket.load(AtomicOrdering::Acquire);
                let epoch = value >> COUNT_BITS;
                (current_slot >= epoch
                    && current_slot.saturating_sub(epoch) < FOREGROUND_ACTIVITY_BUCKETS as u64)
                    .then_some(value & COUNT_MASK)
            })
            .sum::<u64>();
        arrivals.min(i64::MAX as u64) as i64
    }

    fn low_pressure_since_floor_at(&self, current_slot: u64) -> i64 {
        let last_high = self.last_high_pressure_slot.load(AtomicOrdering::Acquire);
        self.started_slot
            .max(last_high)
            .min(current_slot)
            .saturating_mul(FOREGROUND_ACTIVITY_BUCKET_MS)
            .saturating_div(1_000)
            .min(i64::MAX as u64) as i64
    }
}

fn foreground_activity_slot() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .saturating_div(FOREGROUND_ACTIVITY_BUCKET_MS as u128) as u64
}

#[derive(Debug)]
pub struct SqliteForegroundSubscription;

impl Drop for SqliteForegroundSubscription {
    fn drop(&mut self) {}
}

struct PoolAcquireWaiter {
    inner: Arc<SqliteRuntimeInner>,
}

impl Drop for PoolAcquireWaiter {
    fn drop(&mut self) {
        self.inner
            .acquire_waiters
            .fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SqliteRuntime {
    inner: Arc<SqliteRuntimeInner>,
}

/// Test-only admission escape, read once per process. CI exports it for product-behaviour
/// shards; admission tests clear it on their own runtime so the real policy stays covered.
fn test_admission_bypass_from_env() -> bool {
    static BYPASS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *BYPASS.get_or_init(|| std::env::var_os("TAVILY_TEST_ADMISSION_BYPASS").is_some())
}

impl SqliteRuntime {
    #[cfg(debug_assertions)]
    pub(crate) fn discarded_connections_for_test(&self, operation: SqliteOperation) -> u64 {
        self.inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .operations
            .get(&operation)
            .map(|metrics| metrics.discarded_connections)
            .unwrap_or_default()
    }

    #[cfg(debug_assertions)]
    pub(crate) fn operation_errors_for_test(&self, operation: SqliteOperation) -> u64 {
        self.inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .operations
            .get(&operation)
            .map(|metrics| metrics.errors)
            .unwrap_or_default()
    }

    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self::with_max_connections(pool, crate::SQLITE_POOL_MAX_CONNECTIONS_DEFAULT)
    }

    pub(crate) fn with_max_connections(pool: SqlitePool, maximum_connections: u32) -> Self {
        Self {
            inner: Arc::new(SqliteRuntimeInner {
                admission_bypass: AtomicBool::new(test_admission_bypass_from_env()),
                pool,
                maximum_connections: maximum_connections.max(1),
                maintenance_bulk: Arc::new(Semaphore::new(1)),
                maintenance_coordinator: Arc::new(SqliteMaintenanceCoordinator::default()),
                maintenance_metrics: Arc::new(SqliteMaintenanceMetrics::default()),
                maintenance_shutdown: AtomicBool::new(false),
                maintenance_runs: Arc::new(Semaphore::new(MAINTENANCE_RUN_SLOTS as usize)),
                maintenance_run_shutdown: AtomicBool::new(false),
                last_bulk_heap_trim_at: Mutex::new(None),
                last_contention_at: Mutex::new(None),
                contention_warning_active: AtomicBool::new(false),
                foreground_activity: ForegroundActivityMeter::new(),
                admin_alerts_cache_warm_liveness: AtomicBool::new(false),
                admin_alerts_cache_warm_liveness_permit: AtomicBool::new(false),
                admin_alerts_cache_warm_liveness_stage_active: AtomicBool::new(false),
                acquire_waiters: AtomicU32::new(0),
                peak_acquire_waiters: AtomicU32::new(0),
                workload: Mutex::new(WorkloadWindow::default()),
                operation_telemetry: Mutex::new(BTreeMap::new()),
                file_state_paths: Mutex::new(SqliteFileStatePaths::default()),
                #[cfg(test)]
                fail_next_reconciliation_research_read: AtomicBool::new(false),
                #[cfg(test)]
                fail_next_owned_finish_restore: AtomicBool::new(false),
                #[cfg(test)]
                owned_finish_pause: Mutex::new(None),
                #[cfg(any(test, debug_assertions))]
                force_next_cooperative_query_deadline: AtomicBool::new(false),
                #[cfg(any(test, debug_assertions))]
                force_cooperative_query_deadline_after_reads: AtomicU32::new(0),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_next_reconciliation_research_read_for_test(&self) {
        self.inner
            .fail_next_reconciliation_research_read
            .store(true, AtomicOrdering::Release);
    }

    /// Admission tests assert the real defers, so they clear the CI-wide bypass on the runtime
    /// they build.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn disable_test_admission_bypass(&self) {
        self.inner
            .admission_bypass
            .store(false, AtomicOrdering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn install_owned_finish_pause_for_test(&self) -> OwnedFinishPause {
        let pause = OwnedFinishPause {
            arrived: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        let pause_slot = &self.inner.owned_finish_pause;
        *pause_slot.lock().expect("owned finish pause mutex") = Some(pause.clone());
        pause
    }

    #[cfg(test)]
    async fn wait_for_owned_finish_pause_for_test(&self) {
        let pause_slot = &self.inner.owned_finish_pause;
        let pause = pause_slot.lock().expect("owned finish pause mutex").take();
        if let Some(pause) = pause {
            pause.arrived.notify_one();
            pause.release.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_next_owned_finish_restore_for_test(&self) {
        self.inner
            .fail_next_owned_finish_restore
            .store(true, AtomicOrdering::Release);
    }

    #[cfg(test)]
    fn take_fail_next_owned_finish_restore_for_test(&self, operation: SqliteOperation) -> bool {
        operation == SqliteOperation::AdminMutation
            && self
                .inner
                .fail_next_owned_finish_restore
                .swap(false, AtomicOrdering::AcqRel)
    }

    #[cfg(any(test, debug_assertions))]
    pub(crate) fn force_next_cooperative_query_deadline_for_test(&self) {
        self.inner
            .force_next_cooperative_query_deadline
            .store(true, AtomicOrdering::Release);
    }

    #[cfg(test)]
    pub(crate) fn force_cooperative_query_deadline_after_reads_for_test(
        &self,
        reads_before_deadline: u32,
    ) {
        self.inner
            .force_cooperative_query_deadline_after_reads
            .store(
                reads_before_deadline.saturating_add(1),
                AtomicOrdering::Release,
            );
    }

    #[cfg(test)]
    pub(crate) fn take_reconciliation_research_read_failure_for_test(&self) -> bool {
        self.inner
            .fail_next_reconciliation_research_read
            .swap(false, AtomicOrdering::AcqRel)
    }

    pub(crate) fn record_foreground_activity(&self) {
        self.inner
            .foreground_activity
            .record_at(foreground_activity_slot());
    }

    pub(crate) fn configure_file_state_sampling(
        &self,
        core_database_path: &str,
        observability_database_path: Option<&str>,
    ) {
        let mut paths = self
            .inner
            .file_state_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        paths.core = Some(PathBuf::from(core_database_path));
        paths.observability = observability_database_path.map(PathBuf::from);
    }

    fn record_internal_metric(&self, metric: SqliteMaintenanceInternalMetric, elapsed: Duration) {
        self.inner.maintenance_metrics.record(metric, elapsed);
    }

    pub(crate) fn record_committed_maintenance_progress(
        &self,
        cursor_advanced: bool,
        range_rows: u64,
        completed: bool,
    ) {
        self.inner.maintenance_metrics.record_committed_progress(
            cursor_advanced,
            range_rows,
            completed,
        );
    }

    #[cfg(test)]
    pub(crate) fn set_maintenance_metrics_recording_enabled_for_test(&self, enabled: bool) {
        self.inner
            .maintenance_metrics
            .set_recording_enabled_for_test(enabled);
    }

    #[cfg(test)]
    pub(crate) fn maintenance_metrics_snapshot_for_test(
        &self,
    ) -> maintenance_metrics::SqliteMaintenanceMetricsSnapshot {
        self.inner.maintenance_metrics.snapshot()
    }

    pub(crate) fn foreground_activity_rps(&self) -> i64 {
        self.inner
            .foreground_activity
            .rps_at(foreground_activity_slot())
    }

    pub(crate) fn foreground_activity_low_pressure_since_floor(&self) -> i64 {
        self.inner
            .foreground_activity
            .low_pressure_since_floor_at(foreground_activity_slot())
    }

    #[cfg(test)]
    pub(crate) fn mark_recent_contention_for_test(&self) {
        *self
            .inner
            .last_contention_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn bulk_heap_trim_due(&self) -> bool {
        let now = Instant::now();
        let mut last_trim_at = self
            .inner
            .last_bulk_heap_trim_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if last_trim_at
            .is_some_and(|last| now.duration_since(last) < MAINTENANCE_BULK_HEAP_TRIM_INTERVAL)
        {
            return false;
        }
        *last_trim_at = Some(now);
        true
    }

    pub(crate) fn subscribe_dashboard_sse(&self) -> SqliteForegroundSubscription {
        // A dashboard SSE connection is a foreground arrival, but it is not a
        // sustained request rate. Counting its lifetime as RPS would freeze
        // recovery whenever dashboards stay open.
        self.record_foreground_activity();
        SqliteForegroundSubscription
    }

    pub(crate) fn try_admit_maintenance_bulk(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        self.try_admit_maintenance_bulk_with_policy(operation, false, false)
    }

    /// Admit only the dashboard-integrity and request-log-GC recovery lanes
    /// with a bounded foreground-pressure exception. The first attempt still
    /// records a normal maintenance ticket; the exception is available only
    /// after that ticket has aged through the coordinator turn window.
    pub(crate) fn try_admit_bounded_recovery_bulk(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        self.try_admit_bounded_recovery_bulk_with_policy(operation, false)
    }

    /// Admit a recovery slice while the caller owns the exclusive recovery
    /// lock. Only this path may probe through the foreground pool reserve after
    /// its coordinator ticket ages; online recovery keeps the reserve intact.
    pub(crate) fn try_admit_exclusive_recovery_bulk(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        self.try_admit_bounded_recovery_bulk_with_policy(operation, true)
    }

    fn try_admit_bounded_recovery_bulk_with_policy(
        &self,
        operation: SqliteOperation,
        allow_aged_pool_probe: bool,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        if !matches!(
            operation,
            SqliteOperation::DashboardIntegrityWrite | SqliteOperation::RequestLogsGc
        ) {
            return self.try_admit_maintenance_bulk(operation);
        }
        if self
            .inner
            .maintenance_shutdown
            .load(AtomicOrdering::Acquire)
        {
            self.record_deferred(operation, SqliteAdmissionDeferReason::BulkBusy);
            return Err(SqliteAdmissionDeferReason::BulkBusy);
        }
        let class = operation
            .maintenance_class()
            .expect("bounded recovery operations must have a coordinator class");
        // Both online and exclusive recovery retain coordinator fairness and a
        // bounded connection acquire. Only the exclusive opener may probe
        // through bootstrap-held idle accounting after its ticket ages.
        let aged_turn_bypass = self.inner.maintenance_coordinator.turn_bypass_due(class);
        let reason = self.maintenance_bulk_defer_reason_for_with_pool_policy(
            operation,
            aged_turn_bypass,
            true,
            false,
            aged_turn_bypass,
            allow_aged_pool_probe,
        );
        if let Some(reason) = reason
            && !matches!(reason, SqliteAdmissionDeferReason::BulkBusy)
        {
            self.inner.maintenance_coordinator.register_request(class);
            if !SqliteMaintenanceCoordinator::retain_request_for_defer(reason) {
                self.inner.maintenance_coordinator.cancel_request(class);
            }
            self.record_deferred(operation, reason);
            return Err(reason);
        }

        self.inner.maintenance_coordinator.register_request(class);
        let aged_turn_bypass = self.inner.maintenance_coordinator.turn_bypass_due(class);
        let reason = self.maintenance_bulk_defer_reason_for_with_pool_policy(
            operation,
            aged_turn_bypass,
            true,
            true,
            aged_turn_bypass,
            allow_aged_pool_probe,
        );
        if let Some(reason) = reason {
            if !matches!(reason, SqliteAdmissionDeferReason::BulkBusy) {
                if SqliteMaintenanceCoordinator::retain_request_for_defer(reason) {
                    self.inner.maintenance_coordinator.register_request(class);
                } else {
                    self.inner.maintenance_coordinator.cancel_request(class);
                }
            }
            self.record_deferred(operation, reason);
            return Err(reason);
        }
        let Ok(permit) = self.inner.maintenance_bulk.clone().try_acquire_owned() else {
            self.record_internal_metric(
                SqliteMaintenanceInternalMetric::PhysicalBulkBusy,
                Duration::ZERO,
            );
            self.record_deferred(operation, SqliteAdmissionDeferReason::BulkBusy);
            return Err(SqliteAdmissionDeferReason::BulkBusy);
        };
        let evidence = self.inner.maintenance_metrics.start_permit(class);
        let Some(lease) = SqliteMaintenanceCoordinator::try_start_shared(
            &self.inner.maintenance_coordinator,
            class,
            aged_turn_bypass,
        ) else {
            drop(permit);
            drop(evidence);
            self.record_internal_metric(
                SqliteMaintenanceInternalMetric::CoordinatorWait,
                Duration::ZERO,
            );
            self.record_deferred(operation, SqliteAdmissionDeferReason::BulkBusy);
            return Err(SqliteAdmissionDeferReason::BulkBusy);
        };
        Ok(SqliteMaintenanceBulkPermit {
            _permit: Some(permit),
            _lease: lease,
            _evidence: evidence,
        })
    }

    /// Research drain has an aged-turn exception for the foreground-RPS
    /// heuristic, but it still owns the single bulk slot for its bounded
    /// source read. The permit is intentionally scoped by the caller to the
    /// local read phase and must be dropped before any outbound HTTP request.
    pub(crate) fn try_admit_research_drain_bulk(
        &self,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        self.try_admit_maintenance_bulk_with_policy(
            SqliteOperation::ReconciliationProjection,
            true,
            true,
        )
    }

    /// Reject a reconciliation run before it reaches a control read that
    /// could wait on an exhausted pool. The actual preparation still obtains
    /// the one bulk permit at its own boundary, so this probe never reserves
    /// foreground capacity or creates a second admission owner.
    pub(crate) fn preflight_reconciliation_projection_admission(
        &self,
    ) -> Result<SqliteMaintenancePreflightLease, SqliteAdmissionDeferReason> {
        let operation = SqliteOperation::ReconciliationProjection;
        if self
            .inner
            .maintenance_shutdown
            .load(AtomicOrdering::Acquire)
        {
            self.record_deferred(operation, SqliteAdmissionDeferReason::BulkBusy);
            return Err(SqliteAdmissionDeferReason::BulkBusy);
        }
        let class = operation
            .maintenance_class()
            .expect("reconciliation projection is a maintenance bulk operation");
        let aged_turn_bypass = self.inner.maintenance_coordinator.turn_bypass_due(class);
        if let Some(reason) = self.maintenance_bulk_defer_reason_for_with_policy(
            operation,
            false,
            false,
            false,
            aged_turn_bypass,
        ) && !matches!(reason, SqliteAdmissionDeferReason::BulkBusy)
        {
            if SqliteMaintenanceCoordinator::retain_request_for_defer(reason) {
                self.inner.maintenance_coordinator.register_request(class);
            } else {
                self.inner.maintenance_coordinator.cancel_request(class);
            }
            self.record_deferred(operation, reason);
            return Err(reason);
        }
        let ticket = self
            .inner
            .maintenance_coordinator
            .register_preflight_request(class);
        let aged_turn_bypass = self.inner.maintenance_coordinator.turn_bypass_due(class);
        if let Some(reason) = self.maintenance_bulk_defer_reason_for_with_policy(
            operation,
            false,
            false,
            true,
            aged_turn_bypass,
        ) {
            if !matches!(reason, SqliteAdmissionDeferReason::BulkBusy) {
                if SqliteMaintenanceCoordinator::retain_request_for_defer(reason) {
                    self.inner.maintenance_coordinator.register_request(class);
                } else {
                    self.inner.maintenance_coordinator.cancel_request(class);
                }
            }
            let cancel_if_unused = !matches!(reason, SqliteAdmissionDeferReason::BulkBusy);
            self.inner
                .maintenance_coordinator
                .release_preflight_request(class, ticket, cancel_if_unused);
            self.record_deferred(operation, reason);
            return Err(reason);
        }
        Ok(SqliteMaintenancePreflightLease {
            coordinator: self.inner.maintenance_coordinator.clone(),
            class,
            ticket,
            cancel_on_drop: true,
        })
    }

    fn try_admit_maintenance_bulk_with_policy(
        &self,
        operation: SqliteOperation,
        bypass_foreground_pressure: bool,
        force_recent_contention_defer: bool,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        debug_assert!(operation.is_maintenance_bulk());
        if self
            .inner
            .maintenance_shutdown
            .load(AtomicOrdering::Acquire)
        {
            self.record_deferred(operation, SqliteAdmissionDeferReason::BulkBusy);
            return Err(SqliteAdmissionDeferReason::BulkBusy);
        }
        let class = operation
            .maintenance_class()
            .expect("maintenance bulk operations must have a coordinator class");
        let aged_turn_bypass = self.inner.maintenance_coordinator.turn_bypass_due(class);
        let reason = self.maintenance_bulk_defer_reason_for_with_policy(
            operation,
            bypass_foreground_pressure,
            force_recent_contention_defer,
            false,
            aged_turn_bypass,
        );
        if let Some(reason) = reason
            && !matches!(reason, SqliteAdmissionDeferReason::BulkBusy)
        {
            self.inner.maintenance_coordinator.register_request(class);
            if !SqliteMaintenanceCoordinator::retain_request_for_defer(reason) {
                self.inner.maintenance_coordinator.cancel_request(class);
            }
            self.record_deferred(operation, reason);
            return Err(reason);
        }
        self.inner.maintenance_coordinator.register_request(class);
        let aged_turn_bypass = self.inner.maintenance_coordinator.turn_bypass_due(class);
        let reason = self.maintenance_bulk_defer_reason_for_with_policy(
            operation,
            bypass_foreground_pressure,
            force_recent_contention_defer,
            true,
            aged_turn_bypass,
        );
        if let Some(reason) = reason {
            if !matches!(reason, SqliteAdmissionDeferReason::BulkBusy) {
                if SqliteMaintenanceCoordinator::retain_request_for_defer(reason) {
                    self.inner.maintenance_coordinator.register_request(class);
                } else {
                    self.inner.maintenance_coordinator.cancel_request(class);
                }
            }
            self.record_deferred(operation, reason);
            return Err(reason);
        }
        let Ok(permit) = self.inner.maintenance_bulk.clone().try_acquire_owned() else {
            self.record_internal_metric(
                SqliteMaintenanceInternalMetric::PhysicalBulkBusy,
                Duration::ZERO,
            );
            self.record_deferred(operation, SqliteAdmissionDeferReason::BulkBusy);
            return Err(SqliteAdmissionDeferReason::BulkBusy);
        };
        let evidence = self.inner.maintenance_metrics.start_permit(class);
        let Some(lease) = SqliteMaintenanceCoordinator::try_start_shared(
            &self.inner.maintenance_coordinator,
            class,
            aged_turn_bypass,
        ) else {
            drop(permit);
            drop(evidence);
            self.record_internal_metric(
                SqliteMaintenanceInternalMetric::CoordinatorWait,
                Duration::ZERO,
            );
            self.record_deferred(operation, SqliteAdmissionDeferReason::BulkBusy);
            return Err(SqliteAdmissionDeferReason::BulkBusy);
        };
        Ok(SqliteMaintenanceBulkPermit {
            _permit: Some(permit),
            _lease: lease,
            _evidence: evidence,
        })
    }

    pub(crate) async fn shutdown_maintenance_bulk(&self, timeout: Duration) -> bool {
        self.begin_maintenance_run_shutdown();
        self.inner
            .maintenance_shutdown
            .store(true, AtomicOrdering::Release);
        matches!(
            tokio::time::timeout(timeout, async {
                let bulk = self.inner.maintenance_bulk.clone().acquire_owned().await?;
                let runs = self
                    .inner
                    .maintenance_runs
                    .clone()
                    .acquire_many_owned(MAINTENANCE_RUN_SLOTS)
                    .await?;
                Ok::<_, tokio::sync::AcquireError>((bulk, runs))
            })
            .await,
            Ok(Ok(_))
        )
    }

    pub(crate) fn begin_maintenance_run_shutdown(&self) {
        self.inner
            .maintenance_run_shutdown
            .store(true, AtomicOrdering::Release);
    }

    pub(crate) fn maintenance_runs_shutting_down(&self) -> bool {
        self.inner
            .maintenance_run_shutdown
            .load(AtomicOrdering::Acquire)
    }

    pub(crate) fn try_start_maintenance_run(&self) -> Option<SqliteMaintenanceRunLease> {
        if self.maintenance_runs_shutting_down() {
            return None;
        }
        self.inner
            .maintenance_runs
            .clone()
            .try_acquire_owned()
            .ok()
            .map(|permit| SqliteMaintenanceRunLease { _permit: permit })
    }

    pub(crate) async fn prewarm_maintenance_bulk_capacity(&self) -> Result<(), ProxyError> {
        if self.inner.pool.num_idle() >= MAINTENANCE_BULK_RESERVED_FOREGROUND_CONNECTIONS as usize
            || self.inner.pool.size() >= self.inner.maximum_connections
            || self.inner.acquire_waiters.load(AtomicOrdering::Acquire) > 0
        {
            return Ok(());
        }

        let deadline = Instant::now() + Duration::from_millis(100);
        // Capacity growth is runtime-owned: callers never acquire the raw
        // pool. Each bounded acquire is accounted under its own operation so
        // pool pressure remains distinguishable from a projection failure.
        let mut held = Vec::new();
        while self.inner.pool.size() < self.inner.maximum_connections {
            if (self.foreground_activity_rps() > MAINTENANCE_BULK_MAX_FOREGROUND_RPS)
                || self.inner.acquire_waiters.load(AtomicOrdering::Acquire) > 0
            {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self
                .acquire_pool_connection_with_budget(
                    SqliteOperation::MaintenanceCapacityWarm,
                    remaining,
                )
                .await
            {
                Ok((conn, pool_wait)) => {
                    held.push((conn, pool_wait));
                    if self.inner.acquire_waiters.load(AtomicOrdering::Acquire) > 0 {
                        break;
                    }
                }
                Err(ProxyError::Database(sqlx::Error::PoolTimedOut)) => {
                    // A bounded pool wait is expected pressure. Leave the
                    // admission decision to the caller, which will return a
                    // typed pool-pressure defer without hiding the timeout.
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        for (conn, pool_wait) in held {
            drop(conn);
            self.record_success(
                SqliteOperation::MaintenanceCapacityWarm,
                pool_wait,
                Duration::ZERO,
                Duration::ZERO,
                0,
            );
        }
        while Instant::now() < deadline
            && self.inner.pool.num_idle()
                < MAINTENANCE_BULK_RESERVED_FOREGROUND_CONNECTIONS as usize
        {
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    pub(crate) async fn prewarm_reconciliation_projection_capacity(
        &self,
    ) -> Result<(), ProxyError> {
        self.prewarm_maintenance_bulk_capacity().await
    }

    pub(crate) fn maintenance_bulk_continue_reason(&self) -> Option<SqliteAdmissionDeferReason> {
        let foreground_rps = self.foreground_activity_rps();
        if foreground_rps > MAINTENANCE_BULK_MAX_FOREGROUND_RPS {
            Some(SqliteAdmissionDeferReason::ForegroundPressure)
        } else if self.recent_contention_active() {
            Some(SqliteAdmissionDeferReason::RecentContention)
        } else if !self.has_foreground_pool_capacity() {
            Some(SqliteAdmissionDeferReason::PoolPressure)
        } else {
            None
        }
    }

    pub(crate) fn dashboard_read_defer_reason(&self) -> Option<SqliteAdmissionDeferReason> {
        // Dashboard snapshot construction is a foreground read, not bulk
        // maintenance. It must contain itself under real pressure without
        // requiring two already-open idle connections: a lazy three-connection
        // pool is intentionally allowed to stay at one connection while idle.
        if self.foreground_activity_rps() > MAINTENANCE_BULK_MAX_FOREGROUND_RPS {
            Some(SqliteAdmissionDeferReason::ForegroundPressure)
        } else if self.recent_contention_active() {
            Some(SqliteAdmissionDeferReason::RecentContention)
        } else if self.inner.pool.num_idle() == 0
            || self.inner.acquire_waiters.load(AtomicOrdering::Acquire) > 0
        {
            Some(SqliteAdmissionDeferReason::PoolPressure)
        } else {
            None
        }
    }

    pub(crate) fn admin_privacy_read_defer_reason(&self) -> Option<SqliteAdmissionDeferReason> {
        if self.foreground_activity_rps() > MAINTENANCE_BULK_MAX_FOREGROUND_RPS {
            Some(SqliteAdmissionDeferReason::ForegroundPressure)
        } else if self.recent_contention_active() {
            Some(SqliteAdmissionDeferReason::RecentContention)
        } else if !self.has_foreground_pool_capacity()
            || self.inner.acquire_waiters.load(AtomicOrdering::Acquire) > 0
        {
            Some(SqliteAdmissionDeferReason::PoolPressure)
        } else {
            None
        }
    }

    pub(crate) fn admin_alerts_cache_warm_defer_reason(
        &self,
    ) -> Option<SqliteAdmissionDeferReason> {
        self.admin_alerts_cache_warm_defer_reason_with_liveness(true)
    }

    pub(crate) fn admin_alerts_cache_warm_defer_reason_without_liveness(
        &self,
    ) -> Option<SqliteAdmissionDeferReason> {
        self.admin_alerts_cache_warm_defer_reason_with_liveness(false)
    }

    fn admin_alerts_cache_warm_defer_reason_with_liveness(
        &self,
        allow_liveness: bool,
    ) -> Option<SqliteAdmissionDeferReason> {
        let liveness = allow_liveness
            && self
                .inner
                .admin_alerts_cache_warm_liveness
                .load(AtomicOrdering::Acquire)
            && (self.admin_alerts_cache_warm_liveness_permit_active()
                || self.admin_alerts_cache_warm_liveness_stage_active());
        if !liveness && self.foreground_activity_rps() > MAINTENANCE_BULK_MAX_FOREGROUND_RPS {
            Some(SqliteAdmissionDeferReason::ForegroundPressure)
        } else if self.recent_contention_active() {
            Some(SqliteAdmissionDeferReason::RecentContention)
        } else if self.admin_alerts_cache_warm_has_pool_pressure(liveness) {
            Some(SqliteAdmissionDeferReason::PoolPressure)
        } else {
            None
        }
    }

    pub(crate) fn admin_alerts_cache_warm_pressure_reason(&self) -> Option<&'static str> {
        let liveness = self
            .inner
            .admin_alerts_cache_warm_liveness
            .load(AtomicOrdering::Acquire)
            && (self.admin_alerts_cache_warm_liveness_permit_active()
                || self.admin_alerts_cache_warm_liveness_stage_active());
        if !liveness && self.foreground_activity_rps() > MAINTENANCE_BULK_MAX_FOREGROUND_RPS {
            Some(SqliteAdmissionDeferReason::ForegroundPressure.as_str())
        } else if self.recent_contention_active() {
            Some(SqliteAdmissionDeferReason::RecentContention.as_str())
        } else if self.admin_alerts_cache_warm_has_pool_pressure(liveness) {
            Some(SqliteAdmissionDeferReason::PoolPressure.as_str())
        } else {
            None
        }
    }

    fn admin_alerts_cache_warm_has_pool_pressure(&self, liveness: bool) -> bool {
        let has_open_connection = self.inner.pool.size() > 0;
        let pool_at_capacity = self.inner.pool.size() >= self.inner.maximum_connections;
        self.inner.acquire_waiters.load(AtomicOrdering::Acquire) > 0
            || ((!liveness || pool_at_capacity)
                && has_open_connection
                && self.inner.pool.num_idle() == 0)
    }

    pub(crate) fn set_admin_alerts_cache_warm_liveness(&self, enabled: bool) {
        self.inner
            .admin_alerts_cache_warm_liveness
            .store(enabled, AtomicOrdering::Release);
        self.inner
            .admin_alerts_cache_warm_liveness_permit
            .store(enabled, AtomicOrdering::Release);
        self.inner
            .admin_alerts_cache_warm_liveness_stage_active
            .store(false, AtomicOrdering::Release);
    }

    pub(crate) fn begin_admin_alerts_cache_warm_liveness_stage(&self) {
        if !self
            .inner
            .admin_alerts_cache_warm_liveness
            .load(AtomicOrdering::Acquire)
        {
            return;
        }
        if self
            .inner
            .admin_alerts_cache_warm_liveness_permit
            .compare_exchange(true, false, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_ok()
        {
            self.inner
                .admin_alerts_cache_warm_liveness_stage_active
                .store(true, AtomicOrdering::Release);
        }
    }

    pub(crate) fn finish_admin_alerts_cache_warm_liveness_stage(&self) {
        self.inner
            .admin_alerts_cache_warm_liveness_stage_active
            .store(false, AtomicOrdering::Release);
    }

    /// Test-only knob for asserting the spent-permit pressure path. Production
    /// warm attempts keep the reservation for their controller-owned attempt
    /// and clear it when that attempt yields or publishes.
    #[cfg(test)]
    pub(crate) fn consume_admin_alerts_cache_warm_liveness_permit(&self) {
        let _ = self
            .inner
            .admin_alerts_cache_warm_liveness_permit
            .compare_exchange(true, false, AtomicOrdering::AcqRel, AtomicOrdering::Acquire);
    }

    fn admin_alerts_cache_warm_liveness_permit_active(&self) -> bool {
        self.inner
            .admin_alerts_cache_warm_liveness_permit
            .load(AtomicOrdering::Acquire)
    }

    fn admin_alerts_cache_warm_liveness_stage_active(&self) -> bool {
        self.inner
            .admin_alerts_cache_warm_liveness_stage_active
            .load(AtomicOrdering::Acquire)
    }

    fn maintenance_bulk_defer_reason_for_with_policy(
        &self,
        operation: SqliteOperation,
        bypass_foreground_pressure: bool,
        force_recent_contention_defer: bool,
        check_coordinator: bool,
        allow_aged_coordinator_turn: bool,
    ) -> Option<SqliteAdmissionDeferReason> {
        self.maintenance_bulk_defer_reason_for_with_pool_policy(
            operation,
            bypass_foreground_pressure,
            force_recent_contention_defer,
            check_coordinator,
            allow_aged_coordinator_turn,
            allow_aged_coordinator_turn,
        )
    }

    fn maintenance_bulk_defer_reason_for_with_pool_policy(
        &self,
        operation: SqliteOperation,
        bypass_foreground_pressure: bool,
        force_recent_contention_defer: bool,
        check_coordinator: bool,
        allow_aged_coordinator_turn: bool,
        allow_aged_pool_probe: bool,
    ) -> Option<SqliteAdmissionDeferReason> {
        // Single choke point for the test-only escape: the preflight probe and the bulk acquire
        // both ask this function, so a defer here is exactly what callers observe.
        if self.inner.admission_bypass.load(AtomicOrdering::Relaxed) {
            return None;
        }
        let foreground_rps = self.foreground_activity_rps();
        if !bypass_foreground_pressure && foreground_rps > MAINTENANCE_BULK_MAX_FOREGROUND_RPS {
            Some(SqliteAdmissionDeferReason::ForegroundPressure)
        } else if self.recent_contention_active()
            && (force_recent_contention_defer || !operation.probes_recent_contention())
        {
            Some(SqliteAdmissionDeferReason::RecentContention)
        } else if !self.has_maintenance_pool_capacity(allow_aged_pool_probe) {
            Some(SqliteAdmissionDeferReason::PoolPressure)
        } else if self.inner.maintenance_bulk.available_permits() == 0 {
            self.record_internal_metric(
                SqliteMaintenanceInternalMetric::PhysicalBulkBusy,
                Duration::ZERO,
            );
            Some(SqliteAdmissionDeferReason::BulkBusy)
        } else if check_coordinator
            && operation.maintenance_class().is_some_and(|class| {
                let turn_available = self
                    .inner
                    .maintenance_coordinator
                    .is_turn(class, allow_aged_coordinator_turn);
                if !turn_available {
                    self.record_internal_metric(
                        SqliteMaintenanceInternalMetric::CoordinatorWait,
                        Duration::ZERO,
                    );
                }
                !turn_available
            })
        {
            Some(SqliteAdmissionDeferReason::BulkBusy)
        } else {
            None
        }
    }

    pub(crate) fn record_retry(&self, operation: SqliteOperation) {
        let mut window = self
            .inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metrics = window.operations.entry(operation).or_default();
        metrics.retries = metrics.retries.saturating_add(1);
    }

    fn has_foreground_pool_capacity(&self) -> bool {
        // Keep two foreground slots available. A lazy pool begins with one
        // open connection, so unopened capacity is usable for this admission
        // decision as long as it still covers both reserved foreground slots
        // and the single bulk permit. This does not acquire a connection: the
        // eventual operation remains bounded by its 100ms pool budget.
        let idle = self.inner.pool.num_idle().min(u32::MAX as usize) as u32;
        let unopened = self
            .inner
            .maximum_connections
            .saturating_sub(self.inner.pool.size());
        // Once a pool has reached its configured size, two returned slots are
        // sufficient: any already checked-out connection is part of the
        // foreground capacity currently in use. Before the pool grows, reserve
        // the two allocatable foreground slots plus the one pending bulk slot.
        idle >= MAINTENANCE_BULK_RESERVED_FOREGROUND_CONNECTIONS
            || idle.saturating_add(unopened)
                >= MAINTENANCE_BULK_RESERVED_FOREGROUND_CONNECTIONS.saturating_add(1)
    }

    fn has_maintenance_pool_capacity(&self, allow_aged_coordinator_turn: bool) -> bool {
        if allow_aged_coordinator_turn {
            self.allows_aged_maintenance_pool_probe()
        } else {
            self.has_foreground_pool_capacity()
        }
    }

    fn allows_aged_maintenance_pool_probe(&self) -> bool {
        // An aged turn may reach the operation's bounded pool acquire even
        // when all currently-open connections are checked out. The 100ms
        // acquire budget is the safety boundary; rejecting a full pool here
        // would let sustained foreground traffic starve the aged ticket.
        // Pools at or below the two-slot foreground reserve remain
        // foreground-only even after a ticket ages.
        if self.inner.maximum_connections <= MAINTENANCE_BULK_RESERVED_FOREGROUND_CONNECTIONS {
            return false;
        }
        true
    }

    fn recent_contention_active(&self) -> bool {
        self.inner
            .last_contention_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some_and(|at| at.elapsed() < MAINTENANCE_BULK_CONTENTION_COOLDOWN)
    }

    fn pool_acquire_waiter(&self) -> PoolAcquireWaiter {
        let current = self
            .inner
            .acquire_waiters
            .fetch_add(1, AtomicOrdering::AcqRel)
            .saturating_add(1);
        self.inner
            .peak_acquire_waiters
            .fetch_max(current, AtomicOrdering::AcqRel);
        PoolAcquireWaiter {
            inner: self.inner.clone(),
        }
    }

    async fn acquire_pool_connection(
        &self,
        operation: SqliteOperation,
    ) -> Result<(sqlx::pool::PoolConnection<Sqlite>, Duration), ProxyError> {
        self.acquire_pool_connection_with_budget(operation, operation.acquire_budget())
            .await
    }

    async fn acquire_pool_connection_with_budget(
        &self,
        operation: SqliteOperation,
        budget: Duration,
    ) -> Result<(sqlx::pool::PoolConnection<Sqlite>, Duration), ProxyError> {
        let acquire_started = Instant::now();
        let acquire_waiter = self.pool_acquire_waiter();
        match tokio::time::timeout(budget, self.inner.pool.acquire()).await {
            Ok(Ok(conn)) => {
                drop(acquire_waiter);
                let pool_wait = acquire_started.elapsed();
                self.record_internal_metric(
                    SqliteMaintenanceInternalMetric::PoolAcquire,
                    pool_wait,
                );
                Ok((conn, pool_wait))
            }
            Ok(Err(err)) => {
                let pool_wait = acquire_started.elapsed();
                self.record_internal_metric(
                    SqliteMaintenanceInternalMetric::PoolAcquire,
                    pool_wait,
                );
                let err = ProxyError::Database(err);
                self.record_error(operation, pool_wait, Duration::ZERO, &err);
                Err(err)
            }
            Err(_) => {
                // Keep the timeout typed so every caller can make the same
                // bounded-defer decision as a native sqlx pool timeout.
                // Wrapping it in `Other` turns expected contention into an
                // apparent scheduler failure and defeats foreground admission.
                let pool_wait = acquire_started.elapsed();
                self.record_internal_metric(
                    SqliteMaintenanceInternalMetric::PoolAcquire,
                    pool_wait,
                );
                let err = ProxyError::Database(sqlx::Error::PoolTimedOut);
                self.record_error(operation, pool_wait, Duration::ZERO, &err);
                Err(err)
            }
        }
    }

    pub(crate) async fn acquire_operation_connection(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteOperationConnection, ProxyError> {
        let (conn, pool_wait) = self.acquire_pool_connection(operation).await?;
        let (mut conn, restore_busy_timeout) =
            match configure_operation_connection(conn, operation).await {
                Ok(configured) => configured,
                Err(err) => {
                    let err = ProxyError::Database(err);
                    self.record_error(operation, pool_wait, Duration::ZERO, &err);
                    return Err(err);
                }
            };
        let cooperative_run_deadline = match operation {
            SqliteOperation::AdminAlertsRead
            | SqliteOperation::AdminAlertsCacheWarm
            | SqliteOperation::DashboardQuotaRead
            | SqliteOperation::AlertProjection => {
                let deadline = Instant::now() + ADMIN_ALERTS_READ_RUN_BUDGET;
                let mut handle = conn.lock_handle().await.map_err(ProxyError::Database)?;
                handle.set_progress_handler(ADMIN_ALERTS_READ_PROGRESS_HANDLER_OPS, move || {
                    Instant::now() < deadline
                });
                Some(deadline)
            }
            _ => None,
        };
        let cache_write_pages_start = connection_cache_write_pages(&mut conn).await;
        Ok(SqliteOperationConnection {
            conn: Some(conn),
            runtime: self.clone(),
            operation,
            pool_wait,
            started_at: Instant::now(),
            restore_busy_timeout,
            cache_write_pages_start,
            cooperative_run_deadline,
        })
    }

    pub(crate) async fn begin_read_snapshot(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteReadSnapshot, ProxyError> {
        let (conn, pool_wait) = self.acquire_pool_connection(operation).await?;
        let (conn, restore_busy_timeout) =
            match configure_operation_connection(conn, operation).await {
                Ok(configured) => configured,
                Err(err) => {
                    let err = ProxyError::Database(err);
                    self.record_error(operation, pool_wait, Duration::ZERO, &err);
                    return Err(err);
                }
            };
        let begin_started = Instant::now();
        let mut snapshot = SqliteReadSnapshot {
            conn: Some(conn),
            runtime: self.clone(),
            operation,
            pool_wait,
            begin_wait: Duration::ZERO,
            started_at: Instant::now(),
            restore_busy_timeout,
            cache_write_pages_start: None,
            cooperative_run_deadline: None,
            #[cfg(any(test, debug_assertions))]
            cooperative_run_budget_for_test: None,
            #[cfg(test)]
            cooperative_run_budget_checks_remaining_for_test: None,
        };
        let begin_result = if matches!(
            operation,
            SqliteOperation::AdminPrivacyRead
                | SqliteOperation::AdminAlertsRead
                | SqliteOperation::AdminAlertsCacheWarm
                | SqliteOperation::DashboardQuotaRead
                | SqliteOperation::AlertProjection
        ) {
            // These reads are detached from the caller's future budget. Their
            // connection-local busy timeout is the bounded defer mechanism;
            // cancelling this future would leave a physical connection in an
            // unknown transaction state and turn discard into normal flow.
            Ok(sqlx::query("BEGIN").execute(&mut *snapshot).await)
        } else {
            tokio::time::timeout(
                operation.begin_budget(),
                sqlx::query("BEGIN").execute(&mut *snapshot),
            )
            .await
        };
        match begin_result {
            Ok(Ok(_)) => {
                self.record_internal_metric(
                    SqliteMaintenanceInternalMetric::Begin,
                    begin_started.elapsed(),
                );
            }
            Ok(Err(err)) => {
                let conn = snapshot
                    .conn
                    .take()
                    .expect("SQLite read snapshot connection");
                if let Err(restore_err) =
                    restore_operation_connection(conn, snapshot.restore_busy_timeout).await
                {
                    let begin_wait = begin_started.elapsed();
                    self.record_internal_metric(SqliteMaintenanceInternalMetric::Begin, begin_wait);
                    let err = ProxyError::Database(restore_err);
                    self.record_error(operation, pool_wait, begin_wait, &err);
                    return Err(err);
                }
                let begin_wait = begin_started.elapsed();
                self.record_internal_metric(SqliteMaintenanceInternalMetric::Begin, begin_wait);
                let err = ProxyError::Database(err);
                self.record_error(operation, pool_wait, begin_wait, &err);
                return Err(err);
            }
            Err(_) => {
                let conn = snapshot
                    .conn
                    .take()
                    .expect("SQLite read snapshot connection");
                conn.detach().close().await.ok();
                let begin_wait = begin_started.elapsed();
                self.record_internal_metric(SqliteMaintenanceInternalMetric::Begin, begin_wait);
                let err = ProxyError::Database(sqlx::Error::PoolTimedOut);
                self.record_error(operation, pool_wait, begin_wait, &err);
                return Err(err);
            }
        }
        snapshot.begin_wait = begin_started.elapsed();
        snapshot.started_at = Instant::now();
        snapshot.cache_write_pages_start = connection_cache_write_pages(&mut snapshot).await;
        let read_budget = match operation {
            SqliteOperation::AdminPrivacyRead => Some((
                ADMIN_PRIVACY_READ_RUN_BUDGET,
                ADMIN_PRIVACY_READ_PROGRESS_HANDLER_OPS,
            )),
            SqliteOperation::AdminAlertsRead => Some((
                ADMIN_ALERTS_READ_RUN_BUDGET,
                ADMIN_ALERTS_READ_PROGRESS_HANDLER_OPS,
            )),
            SqliteOperation::AdminAlertsCacheWarm => Some((
                ADMIN_ALERTS_READ_RUN_BUDGET,
                ADMIN_ALERTS_READ_PROGRESS_HANDLER_OPS,
            )),
            SqliteOperation::DashboardQuotaRead => Some((
                ADMIN_ALERTS_READ_RUN_BUDGET,
                ADMIN_ALERTS_READ_PROGRESS_HANDLER_OPS,
            )),
            SqliteOperation::AlertProjection => Some((
                ADMIN_ALERTS_READ_RUN_BUDGET,
                ADMIN_ALERTS_READ_PROGRESS_HANDLER_OPS,
            )),
            _ => None,
        };
        if let Some((budget, cadence)) = read_budget
            && let Err(error) = snapshot
                .arm_cooperative_run_budget_with_cadence(budget, cadence)
                .await
        {
            let close = snapshot.close_after_query(Some(&error)).await;
            return match close {
                Ok(()) => Err(error),
                Err(close_error) => Err(close_error),
            };
        }
        Ok(snapshot)
    }

    pub(crate) async fn begin_reconciliation_read(
        &self,
        kind: ReconciliationReadKind,
    ) -> Result<ReconciliationReadSession, ProxyError> {
        let mut snapshot = self
            .begin_read_snapshot(SqliteOperation::ReconciliationProjection)
            .await?;
        if let Err(error) = snapshot
            .arm_cooperative_run_budget_with_cadence(
                RECONCILIATION_READ_RUN_BUDGET,
                RECONCILIATION_READ_PROGRESS_HANDLER_OPS,
            )
            .await
        {
            let close = snapshot.close_after_query(Some(&error)).await;
            return match close {
                Ok(()) => Err(error),
                Err(close_error) => Err(close_error),
            };
        }
        Ok(ReconciliationReadSession {
            snapshot: Some(snapshot),
            kind,
        })
    }

    pub(crate) async fn begin_immediate(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteImmediateTransaction, ProxyError> {
        let (conn, pool_wait) = self.acquire_pool_connection(operation).await?;
        let (mut conn, restore_busy_timeout) =
            match configure_operation_connection(conn, operation).await {
                Ok(configured) => configured,
                Err(err) => {
                    let err = ProxyError::Database(err);
                    self.record_error(operation, pool_wait, Duration::ZERO, &err);
                    return Err(err);
                }
            };
        let use_savepoint =
            match connection_uses_legacy_single_db_observability_compatibility(&mut conn).await {
                Ok(value) => value,
                Err(err) => {
                    drop(conn.detach());
                    let err = ProxyError::Database(err);
                    self.record_error(operation, pool_wait, Duration::ZERO, &err);
                    return Err(err);
                }
            };
        let begin_started = Instant::now();
        let mut transaction = match tokio::time::timeout(
            operation.begin_budget(),
            SqliteTransaction::begin(conn, use_savepoint),
        )
        .await
        {
            Ok(Ok(transaction)) => {
                self.record_internal_metric(
                    SqliteMaintenanceInternalMetric::Begin,
                    begin_started.elapsed(),
                );
                transaction
            }
            Ok(Err(err)) => {
                let begin_wait = begin_started.elapsed();
                self.record_internal_metric(SqliteMaintenanceInternalMetric::Begin, begin_wait);
                self.record_error(operation, pool_wait, begin_wait, &err);
                return Err(err);
            }
            Err(_) => {
                let begin_wait = begin_started.elapsed();
                self.record_internal_metric(SqliteMaintenanceInternalMetric::Begin, begin_wait);
                let err = ProxyError::Database(sqlx::Error::PoolTimedOut);
                self.record_error(operation, pool_wait, begin_wait, &err);
                return Err(err);
            }
        };
        let begin_wait = begin_started.elapsed();
        let start_total_changes = match sqlx::query_scalar::<_, i64>("SELECT total_changes()")
            .fetch_one(&mut *transaction)
            .await
        {
            Ok(total) => total.max(0) as u64,
            Err(err) => {
                let _ = transaction.rollback().await;
                let err = ProxyError::Database(err);
                self.record_error(operation, pool_wait, begin_wait, &err);
                return Err(err);
            }
        };
        let cache_write_pages_start = connection_cache_write_pages(&mut transaction).await;
        Ok(SqliteImmediateTransaction {
            transaction: Some(transaction),
            runtime: self.clone(),
            operation,
            pool_wait,
            begin_wait,
            started_at: Instant::now(),
            start_total_changes,
            restore_busy_timeout,
            cache_write_pages_start,
            cancel_safe_drop: false,
        })
    }

    /// Own short maintenance writes in a task whose transaction lifecycle is not
    /// cancelled with the awaiting caller. The task always resolves commit or
    /// rollback before returning the physical connection to the pool.
    pub(crate) async fn run_owned_immediate<T, F>(
        &self,
        operation: SqliteOperation,
        work: F,
    ) -> Result<T, ProxyError>
    where
        T: Send + 'static,
        F: for<'transaction> FnOnce(
                &'transaction mut SqliteImmediateTransaction,
            ) -> Pin<
                Box<dyn Future<Output = Result<T, ProxyError>> + Send + 'transaction>,
            > + Send
            + 'static,
    {
        let runtime = self.clone();
        tokio::spawn(async move {
            let mut transaction = runtime.begin_immediate(operation).await?;
            match work(&mut transaction).await {
                Ok(value) => {
                    transaction.finish(Ok(())).await?;
                    Ok(value)
                }
                Err(error) => {
                    transaction.finish(Err(error)).await?;
                    unreachable!("failed owned SQLite transaction cannot commit")
                }
            }
        })
        .await
        .map_err(|error| {
            ProxyError::Other(format!("owned SQLite transaction task failed: {error}"))
        })?
    }

    pub(crate) async fn begin_immediate_before(
        &self,
        operation: SqliteOperation,
        deadline: Instant,
    ) -> Result<SqliteImmediateTransaction, ProxyError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            self.record_deferred(operation, SqliteAdmissionDeferReason::RecentContention);
            return Err(ProxyError::Database(sqlx::Error::PoolTimedOut));
        }
        match tokio::time::timeout(remaining, self.begin_immediate(operation)).await {
            Ok(result) => result,
            Err(_) => {
                self.record_deferred(operation, SqliteAdmissionDeferReason::RecentContention);
                Err(ProxyError::Database(sqlx::Error::PoolTimedOut))
            }
        }
    }

    pub(crate) async fn begin_scheduled_job_control(
        &self,
    ) -> Result<SqliteImmediateTransaction, ProxyError> {
        // Control writes must yield before reconciliation loses its durable
        // finalization reserve; cancellation leaves the running claim fenced
        // for stale recovery instead of inventing a terminal result.
        self.begin_immediate_before(
            SqliteOperation::ScheduledJobControl,
            Instant::now() + Duration::from_millis(100),
        )
        .await
    }

    fn record_success(
        &self,
        operation: SqliteOperation,
        pool_wait: Duration,
        begin_wait: Duration,
        hold: Duration,
        rows_affected: u64,
    ) {
        self.record(
            operation,
            pool_wait,
            begin_wait,
            hold,
            rows_affected,
            false,
            false,
            None,
        );
    }

    fn record_connection_cache_write_pages(&self, operation: SqliteOperation, pages: Option<u64>) {
        let mut window = self
            .inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metrics = window.operations.entry(operation).or_default();
        match pages {
            Some(pages) => {
                metrics.connection_cache_write_pages =
                    metrics.connection_cache_write_pages.saturating_add(pages);
                metrics.connection_cache_write_sampled = true;
            }
            None => metrics.connection_cache_write_sample_failed = true,
        }
        drop(window);

        let mut telemetry = self
            .inner
            .operation_telemetry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metrics = telemetry.entry(operation).or_default();
        match pages {
            Some(pages) => {
                metrics.connection_cache_write_pages =
                    metrics.connection_cache_write_pages.saturating_add(pages);
                metrics.connection_cache_write_sampled = true;
                metrics.connection_cache_write_samples =
                    metrics.connection_cache_write_samples.saturating_add(1);
            }
            None => {
                metrics.connection_cache_write_sample_failed = true;
                metrics.connection_cache_write_sample_failures = metrics
                    .connection_cache_write_sample_failures
                    .saturating_add(1);
            }
        }
    }

    pub(crate) fn operation_telemetry(
        &self,
        operation: SqliteOperation,
    ) -> SqliteOperationTelemetry {
        let telemetry = self
            .inner
            .operation_telemetry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        telemetry.get(&operation).cloned().unwrap_or_default()
    }

    fn record_cooperative_read(
        &self,
        operation: SqliteOperation,
        elapsed: Duration,
        deadline_exceeded: bool,
    ) {
        let mut window = self
            .inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metrics = window.operations.entry(operation).or_default();
        metrics.cooperative_read_elapsed_ms = metrics
            .cooperative_read_elapsed_ms
            .saturating_add(elapsed.as_millis().min(u64::MAX as u128) as u64);
        metrics.cooperative_read_deadlines = metrics
            .cooperative_read_deadlines
            .saturating_add(u64::from(deadline_exceeded));
        drop(window);

        if deadline_exceeded {
            self.record_internal_metric(SqliteMaintenanceInternalMetric::NativeDeadline, elapsed);
        }

        let mut telemetry = self
            .inner
            .operation_telemetry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metrics = telemetry.entry(operation).or_default();
        metrics.cooperative_read_elapsed_ms = metrics
            .cooperative_read_elapsed_ms
            .saturating_add(elapsed.as_millis().min(u64::MAX as u128) as u64);
        metrics.cooperative_read_deadlines = metrics
            .cooperative_read_deadlines
            .saturating_add(u64::from(deadline_exceeded));
    }

    fn record_reconciliation_read(
        &self,
        kind: ReconciliationReadKind,
        elapsed: Duration,
        deadline_exceeded: bool,
        deferred: bool,
        discarded_connection: bool,
        cache_write_pages: Option<u64>,
    ) {
        let mut window = self
            .inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metrics = window.reconciliation_reads.entry(kind).or_default();
        metrics.calls = metrics.calls.saturating_add(1);
        metrics.elapsed_ms = metrics
            .elapsed_ms
            .saturating_add(elapsed.as_millis().min(u64::MAX as u128) as u64);
        metrics.deadlines = metrics
            .deadlines
            .saturating_add(u64::from(deadline_exceeded));
        metrics.deferred = metrics.deferred.saturating_add(u64::from(deferred));
        metrics.discarded_connections = metrics
            .discarded_connections
            .saturating_add(u64::from(discarded_connection));
        match cache_write_pages {
            Some(pages) => {
                metrics.connection_cache_write_pages =
                    metrics.connection_cache_write_pages.saturating_add(pages);
                metrics.connection_cache_write_sampled = true;
            }
            None => metrics.connection_cache_write_sample_failed = true,
        }
    }

    pub(crate) fn record_admin_alerts_warm_slice(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.slices = metrics.slices.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_warm_publish(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.publishes = metrics.publishes.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_warm_generation_discard(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.generation_discards = metrics.generation_discards.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_warm_defer(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.defers = metrics.defers.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_warm_cold_miss(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.cold_misses = metrics.cold_misses.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_canonical_events_indexed_read(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.canonical_events_indexed_reads =
                metrics.canonical_events_indexed_reads.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_canonical_catalog_payload_slice(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.canonical_catalog_payload_slices =
                metrics.canonical_catalog_payload_slices.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_canonical_group_build_slice(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.canonical_group_build_slices =
                metrics.canonical_group_build_slices.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_canonical_group_reduction_slice(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.canonical_group_reduction_slices =
                metrics.canonical_group_reduction_slices.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_canonical_group_publish(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.canonical_group_publishes = metrics.canonical_group_publishes.saturating_add(1);
        });
    }

    pub(crate) fn record_admin_alerts_canonical_group_defer(&self) {
        self.record_admin_alerts_warm_event(|metrics| {
            metrics.canonical_group_defers = metrics.canonical_group_defers.saturating_add(1);
        });
    }

    pub(crate) fn record_reconciliation_key_observation_identity(
        &self,
        reused: u64,
        identity_misses: u64,
    ) {
        let mut window = self
            .inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metrics = window
            .reconciliation_reads
            .entry(ReconciliationReadKind::CandidateHydrate)
            .or_default();
        metrics.key_observation_reuses = metrics.key_observation_reuses.saturating_add(reused);
        metrics.key_observation_identity_misses = metrics
            .key_observation_identity_misses
            .saturating_add(identity_misses);
    }

    fn record_admin_alerts_warm_event(&self, update: impl FnOnce(&mut AdminAlertsWarmWindow)) {
        let mut window = self
            .inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        update(&mut window.admin_alerts_warm);
    }

    pub(crate) fn record_deferred(
        &self,
        operation: SqliteOperation,
        reason: SqliteAdmissionDeferReason,
    ) {
        let zero = Duration::ZERO;
        self.record(operation, zero, zero, zero, 0, false, false, Some(reason));
    }

    fn record_deferred_error(&self, operation: SqliteOperation, error: &ProxyError) {
        use SqliteAdmissionDeferReason::*;
        let ProxyError::Deferred { reason, .. } = error else {
            self.record_error(operation, Duration::ZERO, Duration::ZERO, error);
            return;
        };
        let reason = match reason.as_str() {
            "foreground_pressure" => ForegroundPressure,
            "pool_pressure" => PoolPressure,
            "query_deadline" | "native_query_deadline" | "read_budget" => QueryDeadline,
            "recent_contention" | "sqlite_contention" | "writer_contention" | "sqlite_busy" => {
                RecentContention
            }
            _ if reason.contains("baseline") || reason.contains("source_") => SourceBaseline,
            _ if reason.contains("coverage")
                || reason.contains("projection")
                || reason.contains("catalog")
                || reason.contains("groups_")
                || reason.contains("readiness")
                || reason.contains("generation")
                || reason.contains("payload") =>
            {
                CoverageReadiness
            }
            _ => Other,
        };
        self.record_deferred(operation, reason);
    }

    fn record_error(
        &self,
        operation: SqliteOperation,
        pool_wait: Duration,
        begin_wait: Duration,
        err: &ProxyError,
    ) {
        let transient = is_transient_write_error(err);
        let pool_timeout = matches!(err, ProxyError::Database(sqlx::Error::PoolTimedOut));
        let acquire_timeout = pool_timeout && begin_wait.is_zero();
        let contention_entered = if transient {
            *self
                .inner
                .last_contention_at
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
            self.inner
                .contention_warning_active
                .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
                .is_ok()
        } else {
            false
        };
        let error_category = if transient { "sqlite_busy" } else { "database" };
        if !transient || contention_entered {
            let process_write_bytes = read_process_write_bytes();
            let cgroup_write_bytes = read_cgroup_write_bytes();
            if transient {
                warn!(
                    component = "db",
                    event = "sqlite_runtime_contention_entered",
                    operation = operation.as_str(),
                    workload_class = operation.workload_class(),
                    pool_wait_ms = pool_wait.as_millis() as u64,
                    begin_wait_ms = begin_wait.as_millis() as u64,
                    error_category,
                    pool_timeout,
                    process_write_bytes_aggregate = process_write_bytes.unwrap_or_default(),
                    cgroup_write_bytes_aggregate = cgroup_write_bytes.unwrap_or_default(),
                    "SQLite workload contention entered"
                );
            } else {
                error!(
                    component = "db",
                    event = "sqlite_runtime_error",
                    operation = operation.as_str(),
                    workload_class = operation.workload_class(),
                    pool_wait_ms = pool_wait.as_millis() as u64,
                    begin_wait_ms = begin_wait.as_millis() as u64,
                    error_category,
                    pool_timeout,
                    process_write_bytes_aggregate = process_write_bytes.unwrap_or_default(),
                    cgroup_write_bytes_aggregate = cgroup_write_bytes.unwrap_or_default(),
                    "sqlite runtime operation failed"
                );
            }
        } else {
            debug!(
                component = "db",
                event = "sqlite_runtime_contention",
                operation = operation.as_str(),
                workload_class = operation.workload_class(),
                pool_wait_ms = pool_wait.as_millis() as u64,
                begin_wait_ms = begin_wait.as_millis() as u64,
                error_category,
                pool_timeout,
                "SQLite workload contention remains active"
            );
        }
        let maintenance_transient_defer = transient
            && (operation.is_maintenance_bulk()
                || matches!(operation, SqliteOperation::ScheduledJobControl));
        let maintenance_defer_reason = maintenance_transient_defer.then_some(
            if acquire_timeout || matches!(operation, SqliteOperation::MaintenanceCapacityWarm) {
                SqliteAdmissionDeferReason::PoolPressure
            } else {
                SqliteAdmissionDeferReason::RecentContention
            },
        );
        self.record(
            operation,
            pool_wait,
            begin_wait,
            Duration::ZERO,
            0,
            !maintenance_transient_defer,
            false,
            maintenance_defer_reason,
        );
    }

    fn record_discard(
        &self,
        operation: SqliteOperation,
        pool_wait: Duration,
        begin_wait: Duration,
        hold: Duration,
    ) {
        warn!(
            component = "db",
            event = "sqlite_transaction_connection_discarded",
            operation = operation.as_str(),
            workload_class = operation.workload_class(),
            pool_wait_ms = pool_wait.as_millis() as u64,
            begin_wait_ms = begin_wait.as_millis() as u64,
            hold_ms = hold.as_millis() as u64,
            "discarded a physical SQLite connection with an unfinished transaction"
        );
        self.record(operation, pool_wait, begin_wait, hold, 0, true, true, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        operation: SqliteOperation,
        pool_wait: Duration,
        begin_wait: Duration,
        hold: Duration,
        rows_affected: u64,
        error: bool,
        discarded: bool,
        deferred: Option<SqliteAdmissionDeferReason>,
    ) {
        let now = Instant::now();
        self.emit_contention_recovery_if_ready(now);
        let outcome = if deferred.is_some() {
            "degraded"
        } else if error {
            "error"
        } else {
            "success"
        };
        let reason = deferred
            .map(SqliteAdmissionDeferReason::observability_as_str)
            .unwrap_or(if error { "database" } else { "none" });
        // Emit operational telemetry before taking the workload mutex. The recorder is
        // bounded and in-memory, but it must never extend the SQLite critical section.
        crate::observability::global_metrics().record_sqlite(
            operation.workload_class(),
            operation.as_str(),
            pool_wait,
            begin_wait,
            outcome,
            reason,
        );
        let mut window = self
            .inner
            .workload
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metrics = window.operations.entry(operation).or_default();
        metrics.calls = metrics.calls.saturating_add(1);
        metrics.deferred = metrics
            .deferred
            .saturating_add(u64::from(deferred.is_some()));
        if let Some(reason) = deferred {
            *metrics.deferred_by_reason.entry(reason).or_default() += 1;
        }
        metrics.errors = metrics.errors.saturating_add(u64::from(error));
        metrics.discarded_connections = metrics
            .discarded_connections
            .saturating_add(u64::from(discarded));
        metrics.pool_wait_ms = metrics
            .pool_wait_ms
            .saturating_add(pool_wait.as_millis() as u64);
        metrics.begin_wait_ms = metrics
            .begin_wait_ms
            .saturating_add(begin_wait.as_millis() as u64);
        metrics.hold_ms = metrics.hold_ms.saturating_add(hold.as_millis() as u64);
        if deferred.is_none() && !error {
            let hold_ms = hold.as_millis().min(u64::MAX as u128) as u64;
            let hold_bucket = TRANSACTION_HOLD_BUCKET_UPPER_MS
                .iter()
                .position(|upper| hold_ms <= *upper)
                .unwrap_or(TRANSACTION_HOLD_BUCKET_UPPER_MS.len() - 1);
            metrics.hold_histogram[hold_bucket] =
                metrics.hold_histogram[hold_bucket].saturating_add(1);
        }
        metrics.rows_affected = metrics.rows_affected.saturating_add(rows_affected);
        let idle_connections = self.inner.pool.num_idle().min(u32::MAX as usize) as u32;
        let in_use_connections = self.inner.pool.size().saturating_sub(idle_connections);
        window.minimum_idle_connections = Some(
            window
                .minimum_idle_connections
                .map_or(idle_connections, |minimum| minimum.min(idle_connections)),
        );
        window.maximum_in_use_connections =
            window.maximum_in_use_connections.max(in_use_connections);
        window.maximum_acquire_waiters = window.maximum_acquire_waiters.max(
            self.inner
                .peak_acquire_waiters
                .load(AtomicOrdering::Acquire),
        );
        if now.saturating_duration_since(window.started_at) < SQLITE_WORKLOAD_LOG_INTERVAL {
            return;
        }

        let process_write_bytes = read_process_write_bytes();
        let cgroup_write_bytes = read_cgroup_write_bytes();
        let process_write_bytes_delta =
            monotonic_delta(process_write_bytes, window.last_process_write_bytes);
        let cgroup_write_bytes_delta =
            monotonic_delta(cgroup_write_bytes, window.last_cgroup_write_bytes);
        let top_operations =
            format_operation_window(&window.operations, &window.reconciliation_reads);
        let admin_alerts_warm = format_admin_alerts_warm_window(window.admin_alerts_warm);
        let maintenance_admission = self.inner.maintenance_coordinator.snapshot();
        let maintenance_evidence = self.inner.maintenance_metrics.format();
        let sqlite_file_state = self.sqlite_file_state();
        info!(
            component = "db",
            event = "sqlite_workload_window",
            window_secs = now.saturating_duration_since(window.started_at).as_secs(),
            process_write_bytes_delta_aggregate = process_write_bytes_delta.unwrap_or_default(),
            cgroup_write_bytes_delta_aggregate = cgroup_write_bytes_delta.unwrap_or_default(),
            pool_size = self.inner.pool.size(),
            minimum_idle_connections = window.minimum_idle_connections.unwrap_or_default(),
            maximum_in_use_connections = window.maximum_in_use_connections,
            current_acquire_waiters = self.inner.acquire_waiters.load(AtomicOrdering::Acquire),
            peak_acquire_waiters = window.maximum_acquire_waiters,
            sqlite_file_state = %sqlite_file_state,
            top_operations,
            admin_alerts_warm,
            maintenance_admission,
            maintenance_evidence,
            "SQLite workload summary"
        );
        window.started_at = now;
        window.operations.clear();
        window.reconciliation_reads.clear();
        window.admin_alerts_warm = AdminAlertsWarmWindow::default();
        window.last_process_write_bytes = process_write_bytes;
        window.last_cgroup_write_bytes = cgroup_write_bytes;
        window.minimum_idle_connections = None;
        window.maximum_in_use_connections = 0;
        window.maximum_acquire_waiters = self.inner.acquire_waiters.load(AtomicOrdering::Acquire);
        self.inner.peak_acquire_waiters.store(
            self.inner.acquire_waiters.load(AtomicOrdering::Acquire),
            AtomicOrdering::Release,
        );
        self.inner.maintenance_metrics.rotate();
    }

    fn sqlite_file_state(&self) -> String {
        let paths = self
            .inner
            .file_state_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        format_sqlite_file_state(&paths)
    }

    fn emit_contention_recovery_if_ready(&self, now: Instant) {
        let recovered = {
            let contention = self
                .inner
                .last_contention_at
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            contention.is_some_and(|at| {
                now.saturating_duration_since(at) >= MAINTENANCE_BULK_CONTENTION_COOLDOWN
            })
        };
        if recovered
            && self
                .inner
                .contention_warning_active
                .compare_exchange(true, false, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
                .is_ok()
        {
            info!(
                component = "db",
                event = "sqlite_runtime_contention_recovered",
                process_write_bytes_aggregate = read_process_write_bytes().unwrap_or_default(),
                cgroup_write_bytes_aggregate = read_cgroup_write_bytes().unwrap_or_default(),
                "SQLite workload contention recovered"
            );
        }
    }
}

impl KeyStore {
    pub(crate) fn admin_privacy_read_refresh_defer_reason(&self) -> Option<&'static str> {
        let runtime = self.sqlite_runtime.as_ref()?;
        let reason = runtime.admin_privacy_read_defer_reason()?;
        runtime.record_deferred(SqliteOperation::AdminPrivacyRead, reason);
        Some(reason.as_str())
    }

    pub(crate) fn admin_alerts_cache_warm_defer_reason(&self) -> Option<&'static str> {
        let runtime = self.sqlite_runtime.as_ref()?;
        let reason = runtime.admin_alerts_cache_warm_defer_reason()?;
        runtime.record_deferred(SqliteOperation::AdminAlertsCacheWarm, reason);
        Some(reason.as_str())
    }

    pub(crate) fn ensure_admin_alerts_cache_warm_write_admitted(&self) -> Result<(), ProxyError> {
        self.ensure_admin_alerts_cache_warm_write_admitted_with_liveness(true)
    }

    pub(crate) fn ensure_admin_alerts_cache_warm_reclaimer_write_admitted(
        &self,
    ) -> Result<(), ProxyError> {
        self.ensure_admin_alerts_cache_warm_write_admitted_with_liveness(false)
    }

    fn ensure_admin_alerts_cache_warm_write_admitted_with_liveness(
        &self,
        allow_liveness: bool,
    ) -> Result<(), ProxyError> {
        let Some(runtime) = self.sqlite_runtime.as_ref() else {
            return Ok(());
        };
        let reason = if allow_liveness {
            runtime.admin_alerts_cache_warm_defer_reason()
        } else {
            runtime.admin_alerts_cache_warm_defer_reason_without_liveness()
        };
        if let Some(reason) = reason {
            runtime.record_deferred(SqliteOperation::AdminAlertsCacheWarm, reason);
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: reason.as_str().to_string(),
            });
        }
        if allow_liveness {
            runtime.begin_admin_alerts_cache_warm_liveness_stage();
        }
        Ok(())
    }

    pub(crate) fn admin_alerts_cache_warm_pressure_reason(&self) -> Option<&'static str> {
        self.sqlite_runtime
            .as_ref()?
            .admin_alerts_cache_warm_pressure_reason()
    }

    pub(crate) fn set_admin_alerts_cache_warm_liveness(&self, enabled: bool) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.set_admin_alerts_cache_warm_liveness(enabled);
        }
    }

    pub(crate) fn begin_admin_alerts_cache_warm_liveness_stage(&self) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.begin_admin_alerts_cache_warm_liveness_stage();
        }
    }

    pub(crate) fn finish_admin_alerts_cache_warm_liveness_stage(&self) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.finish_admin_alerts_cache_warm_liveness_stage();
        }
    }

    pub(crate) fn record_admin_alerts_warm_slice(&self) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.record_admin_alerts_warm_slice();
        }
    }

    pub(crate) fn record_admin_alerts_warm_publish(&self) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.record_admin_alerts_warm_publish();
        }
    }

    pub(crate) fn record_admin_alerts_warm_generation_discard(&self) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.record_admin_alerts_warm_generation_discard();
        }
    }

    pub(crate) fn record_admin_alerts_warm_defer(&self) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.record_admin_alerts_warm_defer();
        }
    }

    pub(crate) fn record_admin_alerts_warm_cold_miss(&self) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.record_admin_alerts_warm_cold_miss();
        }
    }

    pub(crate) async fn begin_admin_alerts_read_session_for_operation(
        &self,
        operation: SqliteOperation,
    ) -> Result<AdminAlertsReadSession, ProxyError> {
        if operation == SqliteOperation::AdminAlertsCacheWarm
            && let Some(reason) = self.admin_alerts_cache_warm_defer_reason()
        {
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: reason.to_string(),
            });
        }
        // A PostgreSQL deployment has no SQLite runtime; the equivalent single view comes from
        // one repeatable-read transaction instead.
        if let Some(pool) = self.pg_pool.as_ref() {
            let session = crate::store::PgReadSession::begin(pool).await?;
            if operation == SqliteOperation::AdminAlertsCacheWarm
                && let Some(runtime) = self.sqlite_runtime.as_ref()
            {
                runtime.begin_admin_alerts_cache_warm_liveness_stage();
            }
            return Ok(AdminAlertsReadSession {
                inner: AdminAlertsReadSessionInner::Postgres(Some(session)),
                operation,
            });
        }
        let snapshot = self
            .sqlite_runtime()?
            .begin_read_snapshot(operation)
            .await?;
        Ok(AdminAlertsReadSession {
            inner: AdminAlertsReadSessionInner::Sqlite(Some(snapshot)),
            operation,
        })
    }

    pub(crate) fn record_foreground_activity(&self) {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.record_foreground_activity();
        }
    }

    pub(crate) fn foreground_activity_rps(&self) -> i64 {
        self.sqlite_runtime
            .as_ref()
            .map(SqliteRuntime::foreground_activity_rps)
            .unwrap_or_default()
    }

    pub(crate) fn foreground_activity_low_pressure_since_floor(&self) -> i64 {
        self.sqlite_runtime
            .as_ref()
            .map(SqliteRuntime::foreground_activity_low_pressure_since_floor)
            .unwrap_or_default()
    }

    pub(crate) fn subscribe_dashboard_sse(&self) -> SqliteForegroundSubscription {
        // An absent runtime still yields the guard so the SSE stream stays `Send`.
        match self.sqlite_runtime.as_ref() {
            Some(runtime) => runtime.subscribe_dashboard_sse(),
            None => SqliteForegroundSubscription,
        }
    }
}

#[derive(Debug)]
pub(crate) struct SqliteReadSnapshot {
    conn: Option<sqlx::pool::PoolConnection<Sqlite>>,
    runtime: SqliteRuntime,
    operation: SqliteOperation,
    pool_wait: Duration,
    begin_wait: Duration,
    started_at: Instant,
    restore_busy_timeout: bool,
    cache_write_pages_start: Option<u64>,
    cooperative_run_deadline: Option<Instant>,
    #[cfg(any(test, debug_assertions))]
    cooperative_run_budget_for_test: Option<Duration>,
    #[cfg(test)]
    cooperative_run_budget_checks_remaining_for_test: Option<usize>,
}

#[derive(Debug)]
pub(crate) struct ReconciliationReadSession {
    snapshot: Option<SqliteReadSnapshot>,
    kind: ReconciliationReadKind,
}

pub(crate) struct AdminAlertsReadSession {
    inner: AdminAlertsReadSessionInner,
    operation: SqliteOperation,
}

#[allow(clippy::large_enum_variant)]
enum AdminAlertsReadSessionInner {
    /// One SQLite connection with the cooperative progress handler installed for the whole
    /// session: every statement shares a read view and one end-to-end budget.
    Sqlite(Option<SqliteReadSnapshot>),
    /// One repeatable-read PostgreSQL transaction, which gives the same single-view guarantee.
    Postgres(Option<crate::store::PgReadSession>),
}

#[derive(Debug)]
pub(crate) struct SqliteOperationConnection {
    conn: Option<sqlx::pool::PoolConnection<Sqlite>>,
    runtime: SqliteRuntime,
    operation: SqliteOperation,
    pool_wait: Duration,
    started_at: Instant,
    restore_busy_timeout: bool,
    cache_write_pages_start: Option<u64>,
    cooperative_run_deadline: Option<Instant>,
}

impl SqliteOperationConnection {
    #[cfg(test)]
    pub(crate) fn expire_cooperative_run_deadline_for_test(&mut self) {
        self.cooperative_run_deadline = Some(Instant::now());
    }

    pub(crate) async fn complete_query<T>(
        mut self,
        query_result: Result<T, sqlx::Error>,
    ) -> Result<T, ProxyError> {
        let deadline_exceeded = self
            .cooperative_run_deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        if self.cooperative_run_deadline.is_some() {
            let mut handle = self
                .conn
                .as_mut()
                .expect("SQLite operation connection")
                .lock_handle()
                .await
                .map_err(ProxyError::Database)?;
            handle.remove_progress_handler();
        }
        let mut conn = self.conn.take().expect("SQLite operation connection");
        record_connection_cache_write_delta(
            &self.runtime,
            self.operation,
            self.cache_write_pages_start,
            &mut conn,
        )
        .await;
        let restore_result = restore_operation_connection(conn, self.restore_busy_timeout).await;
        if deadline_exceeded {
            self.runtime
                .record_cooperative_read(self.operation, self.started_at.elapsed(), true);
            self.runtime
                .record_deferred(self.operation, SqliteAdmissionDeferReason::QueryDeadline);
            return match restore_result {
                Ok(()) => Err(ProxyError::Deferred {
                    operation: self.operation.as_str(),
                    reason: "read_budget".to_string(),
                }),
                Err(restore_err) => Err(ProxyError::Database(restore_err)),
            };
        }
        match (query_result, restore_result) {
            (Ok(value), Ok(())) => {
                self.runtime.record_success(
                    self.operation,
                    self.pool_wait,
                    Duration::ZERO,
                    self.started_at.elapsed(),
                    0,
                );
                Ok(value)
            }
            (Err(query_err), _) => {
                let err = ProxyError::Database(query_err);
                self.runtime
                    .record_error(self.operation, self.pool_wait, Duration::ZERO, &err);
                Err(err)
            }
            (Ok(_), Err(restore_err)) => {
                let err = ProxyError::Database(restore_err);
                self.runtime
                    .record_error(self.operation, self.pool_wait, Duration::ZERO, &err);
                Err(err)
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn begin_immediate(
        &mut self,
    ) -> Result<SqliteOperationTransaction<'_>, ProxyError> {
        let begin_started = Instant::now();
        let mut conn = self.conn.take().expect("SQLite operation connection");
        let use_savepoint =
            match connection_uses_legacy_single_db_observability_compatibility(&mut conn).await {
                Ok(value) => value,
                Err(err) => {
                    drop(conn.detach());
                    let err = ProxyError::Database(err);
                    let begin_wait = begin_started.elapsed();
                    self.runtime
                        .record_internal_metric(SqliteMaintenanceInternalMetric::Begin, begin_wait);
                    self.runtime
                        .record_error(self.operation, self.pool_wait, begin_wait, &err);
                    return Err(err);
                }
            };
        match tokio::time::timeout(
            self.operation.begin_budget(),
            SqliteTransaction::begin(conn, use_savepoint),
        )
        .await
        {
            Ok(Ok(transaction)) => {
                self.runtime.record_internal_metric(
                    SqliteMaintenanceInternalMetric::Begin,
                    begin_started.elapsed(),
                );
                Ok(SqliteOperationTransaction {
                    transaction: Some(transaction),
                    connection: self,
                })
            }
            Ok(Err(err)) => {
                let begin_wait = begin_started.elapsed();
                self.runtime
                    .record_internal_metric(SqliteMaintenanceInternalMetric::Begin, begin_wait);
                self.runtime
                    .record_error(self.operation, self.pool_wait, begin_wait, &err);
                Err(err)
            }
            Err(_) => {
                let begin_wait = begin_started.elapsed();
                self.runtime
                    .record_internal_metric(SqliteMaintenanceInternalMetric::Begin, begin_wait);
                let err = ProxyError::Database(sqlx::Error::PoolTimedOut);
                self.runtime
                    .record_error(self.operation, self.pool_wait, begin_wait, &err);
                Err(err)
            }
        }
    }

    pub(crate) async fn close(mut self) -> Result<(), ProxyError> {
        let Some(mut conn) = self.conn.take() else {
            // `BEGIN IMMEDIATE` already detached a failed physical connection.
            // There is no pool state left to restore on this error path.
            return Ok(());
        };
        if self.cooperative_run_deadline.is_some() {
            let mut handle = conn.lock_handle().await.map_err(ProxyError::Database)?;
            handle.remove_progress_handler();
        }
        record_connection_cache_write_delta(
            &self.runtime,
            self.operation,
            self.cache_write_pages_start,
            &mut conn,
        )
        .await;
        if let Err(err) = restore_operation_connection(conn, self.restore_busy_timeout).await {
            let err = ProxyError::Database(err);
            self.runtime
                .record_error(self.operation, self.pool_wait, Duration::ZERO, &err);
            return Err(err);
        }
        self.runtime.record_success(
            self.operation,
            self.pool_wait,
            Duration::ZERO,
            self.started_at.elapsed(),
            0,
        );
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn close_and_discard(mut self) -> Result<(), ProxyError> {
        let Some(mut conn) = self.conn.take() else {
            return Ok(());
        };
        if self.cooperative_run_deadline.is_some() {
            let mut handle = conn.lock_handle().await.map_err(ProxyError::Database)?;
            handle.remove_progress_handler();
        }
        record_connection_cache_write_delta(
            &self.runtime,
            self.operation,
            self.cache_write_pages_start,
            &mut conn,
        )
        .await;
        match conn.detach().close().await {
            Ok(()) => {
                self.runtime.record_success(
                    self.operation,
                    self.pool_wait,
                    Duration::ZERO,
                    self.started_at.elapsed(),
                    0,
                );
                Ok(())
            }
            Err(err) => {
                let err = ProxyError::Database(err);
                self.runtime
                    .record_error(self.operation, self.pool_wait, Duration::ZERO, &err);
                Err(err)
            }
        }
    }
}

pub(crate) struct SqliteOperationTransaction<'connection> {
    transaction: Option<SqliteTransaction>,
    connection: &'connection mut SqliteOperationConnection,
}

impl SqliteOperationTransaction<'_> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn rollback(mut self) -> Result<(), ProxyError> {
        let transaction = self
            .transaction
            .take()
            .expect("SQLite operation transaction");
        self.connection.conn = Some(transaction.rollback_connection().await?);
        Ok(())
    }
}

impl Deref for SqliteOperationTransaction<'_> {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        self.transaction
            .as_ref()
            .expect("SQLite operation transaction")
            .deref()
    }
}

impl DerefMut for SqliteOperationTransaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.transaction
            .as_mut()
            .expect("SQLite operation transaction")
            .deref_mut()
    }
}

impl Drop for SqliteOperationTransaction<'_> {
    fn drop(&mut self) {
        if self.transaction.is_some() {
            self.connection.runtime.record_discard(
                self.connection.operation,
                self.connection.pool_wait,
                Duration::ZERO,
                self.connection.started_at.elapsed(),
            );
        }
    }
}

impl Deref for SqliteOperationConnection {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        self.conn
            .as_ref()
            .expect("SQLite operation connection")
            .as_ref()
    }
}

impl DerefMut for SqliteOperationConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn
            .as_mut()
            .expect("SQLite operation connection")
            .as_mut()
    }
}

impl Drop for SqliteOperationConnection {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
            self.runtime.record_discard(
                self.operation,
                self.pool_wait,
                Duration::ZERO,
                self.started_at.elapsed(),
            );
        }
    }
}

impl SqliteReadSnapshot {
    #[cfg(test)]
    pub(crate) async fn arm_cooperative_run_budget(
        &mut self,
        run_budget: Duration,
    ) -> Result<(), ProxyError> {
        self.arm_cooperative_run_budget_with_cadence(
            run_budget,
            ADMIN_PRIVACY_READ_PROGRESS_HANDLER_OPS,
        )
        .await
    }

    pub(crate) async fn arm_cooperative_run_budget_with_cadence(
        &mut self,
        run_budget: Duration,
        progress_handler_ops: i32,
    ) -> Result<(), ProxyError> {
        #[cfg(any(test, debug_assertions))]
        let force_next_deadline = self
            .runtime
            .inner
            .force_next_cooperative_query_deadline
            .swap(false, AtomicOrdering::AcqRel);
        #[cfg(any(test, debug_assertions))]
        let force_deadline = force_next_deadline
            || matches!(
                self.runtime
                    .inner
                    .force_cooperative_query_deadline_after_reads
                    .fetch_update(
                        AtomicOrdering::AcqRel,
                        AtomicOrdering::Acquire,
                        |remaining| { (remaining > 0).then(|| remaining - 1) }
                    ),
                Ok(1)
            );
        #[cfg(not(any(test, debug_assertions)))]
        let force_deadline = false;
        let deadline = force_deadline
            .then(Instant::now)
            .unwrap_or_else(|| Instant::now() + run_budget);
        let progress_handler_ops = if force_deadline {
            1
        } else {
            progress_handler_ops
        };
        let mut handle = self.lock_handle().await.map_err(ProxyError::Database)?;
        handle.set_progress_handler(progress_handler_ops, move || Instant::now() < deadline);
        drop(handle);
        self.cooperative_run_deadline = Some(deadline);
        #[cfg(any(test, debug_assertions))]
        {
            self.cooperative_run_budget_for_test = Some(run_budget);
        }
        Ok(())
    }

    #[cfg(test)]
    fn cooperative_run_budget_for_test(&self) -> Option<Duration> {
        self.cooperative_run_budget_for_test
    }

    pub(crate) fn ensure_cooperative_run_budget(&mut self) -> Result<(), ProxyError> {
        #[cfg(test)]
        if let Some(checks_remaining) = self
            .cooperative_run_budget_checks_remaining_for_test
            .as_mut()
        {
            if *checks_remaining == 0 {
                return Err(ProxyError::Database(sqlx::Error::PoolTimedOut));
            }
            *checks_remaining = checks_remaining.saturating_sub(1);
        }
        if self
            .cooperative_run_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(ProxyError::Database(sqlx::Error::PoolTimedOut));
        }
        Ok(())
    }

    async fn clear_cooperative_run_budget(&mut self) -> Result<(), ProxyError> {
        let mut handle = self.lock_handle().await.map_err(ProxyError::Database)?;
        handle.remove_progress_handler();
        drop(handle);
        self.cooperative_run_deadline = None;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) async fn complete_query<T>(
        mut self,
        query_result: Result<T, sqlx::Error>,
    ) -> Result<T, ProxyError> {
        let rollback_result = sqlx::query("ROLLBACK").execute(&mut *self).await;
        match (query_result, rollback_result) {
            (Ok(value), Ok(_)) => {
                let mut conn = self.conn.take().expect("SQLite read snapshot connection");
                record_connection_cache_write_delta(
                    &self.runtime,
                    self.operation,
                    self.cache_write_pages_start,
                    &mut conn,
                )
                .await;
                if let Err(restore_err) =
                    restore_operation_connection(conn, self.restore_busy_timeout).await
                {
                    let err = ProxyError::Database(restore_err);
                    self.runtime.record_error(
                        self.operation,
                        self.pool_wait,
                        self.begin_wait,
                        &err,
                    );
                    return Err(err);
                }
                self.runtime.record_success(
                    self.operation,
                    self.pool_wait,
                    self.begin_wait,
                    self.started_at.elapsed(),
                    0,
                );
                Ok(value)
            }
            (Err(query_err), _) => {
                let conn = self.conn.take().expect("SQLite read snapshot connection");
                conn.detach().close().await.ok();
                let err = ProxyError::Database(query_err);
                self.runtime
                    .record_error(self.operation, self.pool_wait, self.begin_wait, &err);
                Err(err)
            }
            (Ok(_), Err(rollback_err)) => {
                let conn = self.conn.take().expect("SQLite read snapshot connection");
                conn.detach().close().await.ok();
                let err = ProxyError::Database(rollback_err);
                self.runtime
                    .record_error(self.operation, self.pool_wait, self.begin_wait, &err);
                Err(err)
            }
        }
    }

    pub(crate) async fn close_after_query(
        mut self,
        query_error: Option<&ProxyError>,
    ) -> Result<(), ProxyError> {
        if let Err(error) = self.clear_cooperative_run_budget().await {
            let conn = self.conn.take().expect("SQLite read snapshot connection");
            conn.detach().close().await.ok();
            self.runtime
                .record_error(self.operation, self.pool_wait, self.begin_wait, &error);
            return Err(error);
        }
        let result = sqlx::query("ROLLBACK").execute(&mut *self).await;
        match result {
            Ok(_) => {
                let mut conn = self.conn.take().expect("SQLite read snapshot connection");
                record_connection_cache_write_delta(
                    &self.runtime,
                    self.operation,
                    self.cache_write_pages_start,
                    &mut conn,
                )
                .await;
                if let Err(restore_err) =
                    restore_operation_connection(conn, self.restore_busy_timeout).await
                {
                    let err = ProxyError::Database(restore_err);
                    self.runtime.record_error(
                        self.operation,
                        self.pool_wait,
                        self.begin_wait,
                        &err,
                    );
                    return Err(err);
                }
                if let Some(error) = query_error {
                    if error.is_deferred() {
                        self.runtime.record_deferred_error(self.operation, error);
                    } else {
                        self.runtime.record_error(
                            self.operation,
                            self.pool_wait,
                            self.begin_wait,
                            error,
                        );
                    }
                } else {
                    self.runtime.record_success(
                        self.operation,
                        self.pool_wait,
                        self.begin_wait,
                        self.started_at.elapsed(),
                        0,
                    );
                }
                Ok(())
            }
            Err(err) => {
                let conn = self.conn.take().expect("SQLite read snapshot connection");
                conn.detach().close().await.ok();
                let err = ProxyError::Database(err);
                self.runtime
                    .record_error(self.operation, self.pool_wait, self.begin_wait, &err);
                Err(err)
            }
        }
    }

    pub(crate) async fn close(self) -> Result<(), ProxyError> {
        self.close_after_query(None).await
    }
}

impl ReconciliationReadSession {
    /// Execute an intermediate statement without closing the read snapshot.
    ///
    /// Reconciliation source identity and partial observations must be read
    /// from one SQLite snapshot. On an error or an expired cooperative budget
    /// this method consumes the snapshot through the normal completion path so
    /// the connection is restored safely instead of being detached by Drop.
    pub(crate) async fn query<T>(
        &mut self,
        query_result: Result<T, sqlx::Error>,
    ) -> Result<T, ProxyError> {
        let deadline_expired = self
            .snapshot
            .as_ref()
            .expect("SQLite reconciliation read snapshot")
            .cooperative_run_deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        match query_result {
            Ok(value) if !deadline_expired => Ok(value),
            result => {
                let outcome = self
                    .snapshot
                    .take()
                    .expect("SQLite reconciliation read snapshot")
                    .complete_reconciliation_read(self.kind, result)
                    .await?;
                match outcome {
                    SqliteCooperativeQueryOutcome::Completed(value) => Ok(value),
                    SqliteCooperativeQueryOutcome::DeadlineExceeded => Err(ProxyError::Deferred {
                        operation: "reconciliation_projection",
                        reason: "projection_read_budget".to_string(),
                    }),
                }
            }
        }
    }

    pub(crate) async fn complete_query<T>(
        mut self,
        query_result: Result<T, sqlx::Error>,
    ) -> Result<SqliteCooperativeQueryOutcome<T>, ProxyError> {
        self.snapshot
            .take()
            .expect("SQLite reconciliation read snapshot")
            .complete_reconciliation_read(self.kind, query_result)
            .await
    }

    pub(crate) async fn complete_query_or_defer<T>(
        self,
        query_result: Result<T, sqlx::Error>,
    ) -> Result<T, ProxyError> {
        match self.complete_query(query_result).await? {
            SqliteCooperativeQueryOutcome::Completed(value) => Ok(value),
            SqliteCooperativeQueryOutcome::DeadlineExceeded => Err(ProxyError::Deferred {
                operation: "reconciliation_projection",
                reason: "projection_read_budget".to_string(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_deadline_after_query_for_test(&mut self) {
        self.snapshot
            .as_mut()
            .expect("SQLite reconciliation read snapshot")
            .cooperative_run_deadline = Some(Instant::now());
    }
}

impl AdminAlertsReadSession {
    /// Runs one statement inside the session's single read view.
    pub(crate) async fn query<T>(
        &mut self,
        query_result: Result<T, sqlx::Error>,
    ) -> Result<T, ProxyError> {
        if let AdminAlertsReadSessionInner::Sqlite(snapshot) = &self.inner {
            let deadline_exceeded = snapshot
                .as_ref()
                .expect("SQLite admin Alerts read snapshot")
                .cooperative_run_deadline
                .is_some_and(|deadline| Instant::now() >= deadline);
            return match query_result {
                Ok(value) => {
                    if deadline_exceeded {
                        self.defer_read_budget().await
                    } else {
                        Ok(value)
                    }
                }
                Err(_) if deadline_exceeded => self.defer_read_budget().await,
                Err(error) => {
                    let error = ProxyError::Database(error);
                    match self
                        .take_sqlite_snapshot()
                        .await
                        .close_after_query(Some(&error))
                        .await
                    {
                        Ok(()) => Err(error),
                        Err(close_error) => Err(close_error),
                    }
                }
            };
        }
        match query_result {
            Ok(value) => Ok(value),
            Err(error) => {
                let error = ProxyError::Database(error);
                self.finish().await?;
                Err(error)
            }
        }
    }

    async fn defer_read_budget<T>(&mut self) -> Result<T, ProxyError> {
        self.defer("read_budget").await
    }

    /// End an intentionally incomplete Admin Alerts read without returning a snapshot whose
    /// state has not been restored. Coverage failures use the same close path as a deadline.
    pub(crate) async fn defer<T>(&mut self, reason: impl Into<String>) -> Result<T, ProxyError> {
        let error = ProxyError::Deferred {
            operation: self.operation.as_str(),
            reason: reason.into(),
        };
        match self.finish().await {
            Ok(()) => Err(error),
            Err(close_error) => Err(close_error),
        }
    }

    pub(crate) async fn finish(&mut self) -> Result<(), ProxyError> {
        match &mut self.inner {
            AdminAlertsReadSessionInner::Sqlite(snapshot) => {
                let Some(snapshot) = snapshot.take() else {
                    // `query` already closed it on a deadline or SQLite error, so callers can
                    // finish unconditionally while keeping the original result.
                    return Ok(());
                };
                snapshot.close().await
            }
            AdminAlertsReadSessionInner::Postgres(session) => {
                let Some(session) = session.take() else {
                    return Ok(());
                };
                session.finish().await
            }
        }
    }

    async fn take_sqlite_snapshot(&mut self) -> SqliteReadSnapshot {
        match &mut self.inner {
            AdminAlertsReadSessionInner::Sqlite(snapshot) => {
                snapshot.take().expect("SQLite admin Alerts read snapshot")
            }
            AdminAlertsReadSessionInner::Postgres(_) => {
                unreachable!("SQLite snapshot requested from a PostgreSQL session")
            }
        }
    }

    /// Connection handle for the surrounding storage code, which must pick its own SQL dialect.
    pub(crate) fn postgres_connection(&mut self) -> Option<&mut sqlx::PgConnection> {
        match &mut self.inner {
            AdminAlertsReadSessionInner::Postgres(session) => Some(
                session
                    .as_mut()
                    .expect("postgres admin Alerts read session")
                    .connection(),
            ),
            AdminAlertsReadSessionInner::Sqlite(_) => None,
        }
    }

    /// SQLite connection handle, mirroring [`Self::postgres_connection`].
    pub(crate) fn sqlite_connection(&mut self) -> Option<&mut SqliteConnection> {
        match &mut self.inner {
            AdminAlertsReadSessionInner::Sqlite(snapshot) => Some(
                snapshot
                    .as_mut()
                    .expect("SQLite admin Alerts read snapshot"),
            ),
            AdminAlertsReadSessionInner::Postgres(_) => None,
        }
    }
}

impl Deref for ReconciliationReadSession {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        self.snapshot
            .as_ref()
            .expect("SQLite reconciliation read snapshot")
            .deref()
    }
}

impl DerefMut for ReconciliationReadSession {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.snapshot
            .as_mut()
            .expect("SQLite reconciliation read snapshot")
            .deref_mut()
    }
}

impl Drop for ReconciliationReadSession {
    fn drop(&mut self) {
        if let Some(snapshot) = self.snapshot.as_ref()
            && snapshot.conn.is_some()
        {
            snapshot.runtime.record_reconciliation_read(
                self.kind,
                snapshot.started_at.elapsed(),
                false,
                false,
                true,
                None,
            );
        }
    }
}

impl Deref for SqliteReadSnapshot {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        self.conn
            .as_ref()
            .expect("SQLite read snapshot connection")
            .as_ref()
    }
}

impl DerefMut for SqliteReadSnapshot {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn
            .as_mut()
            .expect("SQLite read snapshot connection")
            .as_mut()
    }
}

impl Drop for SqliteReadSnapshot {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
            self.runtime.record_discard(
                self.operation,
                self.pool_wait,
                self.begin_wait,
                self.started_at.elapsed(),
            );
        }
    }
}

#[derive(Debug)]
pub(crate) struct SqliteImmediateTransaction {
    transaction: Option<SqliteTransaction>,
    runtime: SqliteRuntime,
    operation: SqliteOperation,
    pool_wait: Duration,
    begin_wait: Duration,
    started_at: Instant,
    start_total_changes: u64,
    restore_busy_timeout: bool,
    cache_write_pages_start: Option<u64>,
    cancel_safe_drop: bool,
}

async fn connection_cache_write_pages(connection: &mut SqliteConnection) -> Option<u64> {
    let mut handle = connection.lock_handle().await.ok()?;
    let mut current = 0_i32;
    let mut highwater = 0_i32;
    let result = unsafe {
        libsqlite3_sys::sqlite3_db_status(
            handle.as_raw_handle().as_ptr(),
            libsqlite3_sys::SQLITE_DBSTATUS_CACHE_WRITE,
            &mut current,
            &mut highwater,
            0,
        )
    };
    (result == libsqlite3_sys::SQLITE_OK && current >= 0).then_some(current as u64)
}

fn connection_cache_write_delta(start: Option<u64>, end: Option<u64>) -> Option<u64> {
    start.zip(end).map(|(start, end)| end.saturating_sub(start))
}

async fn record_connection_cache_write_delta(
    runtime: &SqliteRuntime,
    operation: SqliteOperation,
    start: Option<u64>,
    conn: &mut sqlx::pool::PoolConnection<Sqlite>,
) -> Option<u64> {
    let end = connection_cache_write_pages(conn).await;
    let delta = connection_cache_write_delta(start, end);
    runtime.record_connection_cache_write_pages(operation, delta);
    delta
}

struct BusyTimeoutResetGuard {
    conn: Option<sqlx::pool::PoolConnection<Sqlite>>,
}

async fn configure_operation_connection(
    conn: sqlx::pool::PoolConnection<Sqlite>,
    operation: SqliteOperation,
) -> Result<(sqlx::pool::PoolConnection<Sqlite>, bool), sqlx::Error> {
    let Some(busy_timeout_ms) = operation.busy_timeout_override_ms() else {
        return Ok((conn, false));
    };
    (BusyTimeoutResetGuard { conn: Some(conn) })
        .configure(busy_timeout_ms)
        .await
        .map(|conn| (conn, true))
}

async fn connection_uses_legacy_single_db_observability_compatibility(
    conn: &mut SqliteConnection,
) -> Result<bool, sqlx::Error> {
    let attached: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, file FROM pragma_database_list WHERE name IN ('main', 'observability')",
    )
    .fetch_all(&mut *conn)
    .await?;
    let main_path = attached
        .iter()
        .find(|(name, _)| name == "main")
        .map(|(_, path)| path.as_str());
    let observability_path = attached
        .iter()
        .find(|(name, _)| name == "observability")
        .map(|(_, path)| path.as_str());
    Ok(match (main_path, observability_path) {
        (Some(main_path), Some(observability_path))
            if !main_path.is_empty() && !observability_path.is_empty() =>
        {
            sqlite_paths_match(main_path, observability_path)
        }
        _ => false,
    })
}

fn sqlite_query_interrupted(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(error) = error else {
        return false;
    };
    if error.code().as_deref() == Some("9") || error.message().contains("interrupted") {
        return true;
    }
    #[cfg(test)]
    {
        // SQLx can surface a test-forced interrupt during SQLite column metadata
        // setup as this wrapper error rather than SQLite's native code 9. The
        // caller still requires the connection-local deadline to have expired.
        error
            .message()
            .contains("expected 0 columns for '' but got")
    }
    #[cfg(not(test))]
    false
}

async fn restore_operation_connection(
    conn: sqlx::pool::PoolConnection<Sqlite>,
    restore_busy_timeout: bool,
) -> Result<(), sqlx::Error> {
    if restore_busy_timeout {
        (BusyTimeoutResetGuard { conn: Some(conn) }).restore().await
    } else {
        drop(conn);
        Ok(())
    }
}

impl BusyTimeoutResetGuard {
    async fn configure(
        mut self,
        busy_timeout_ms: i64,
    ) -> Result<sqlx::pool::PoolConnection<Sqlite>, sqlx::Error> {
        sqlx::query(&format!("PRAGMA busy_timeout = {busy_timeout_ms}"))
            .execute(
                self.conn
                    .as_mut()
                    .expect("SQLite busy-timeout configuration connection")
                    .as_mut(),
            )
            .await?;
        Ok(self
            .conn
            .take()
            .expect("SQLite busy-timeout configuration connection"))
    }

    async fn restore(mut self) -> Result<(), sqlx::Error> {
        sqlx::query(&format!("PRAGMA busy_timeout = {DEFAULT_BUSY_TIMEOUT_MS}"))
            .execute(
                self.conn
                    .as_mut()
                    .expect("SQLite busy-timeout reset connection")
                    .as_mut(),
            )
            .await?;
        drop(
            self.conn
                .take()
                .expect("SQLite busy-timeout reset connection"),
        );
        Ok(())
    }
}

impl Drop for BusyTimeoutResetGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
        }
    }
}

impl SqliteImmediateTransaction {
    pub(crate) fn make_cancel_safe_on_drop(&mut self) {
        self.cancel_safe_drop = true;
    }

    pub(crate) async fn rollback(mut self) -> Result<(), ProxyError> {
        let transaction = self
            .transaction
            .take()
            .expect("SQLite immediate transaction");
        let runtime = self.runtime.clone();
        let operation = self.operation;
        let pool_wait = self.pool_wait;
        let begin_wait = self.begin_wait;
        let started_at = self.started_at;
        let restore_busy_timeout = self.restore_busy_timeout;
        let cache_write_pages_start = self.cache_write_pages_start;
        register_owned_finish(operation);
        tokio::spawn(async move {
            let _completion = OwnedFinishCompletion { operation };
            complete_immediate_transaction_rollback(
                transaction,
                runtime,
                operation,
                pool_wait,
                begin_wait,
                started_at,
                restore_busy_timeout,
                cache_write_pages_start,
                None,
            )
            .await
        })
        .await
        .map_err(|error| ProxyError::Other(format!("owned SQLite rollback task failed: {error}")))?
    }

    pub(crate) async fn finish(
        &mut self,
        write_result: Result<(), ProxyError>,
    ) -> Result<(), ProxyError> {
        let rows_affected = if write_result.is_ok() {
            let total_changes = sqlx::query_scalar::<_, i64>("SELECT total_changes()")
                .fetch_one(&mut **self)
                .await
                .unwrap_or_default()
                .max(0) as u64;
            total_changes.saturating_sub(self.start_total_changes)
        } else {
            0
        };
        let transaction = self
            .transaction
            .take()
            .expect("SQLite immediate transaction");
        let runtime = self.runtime.clone();
        let operation = self.operation;
        let pool_wait = self.pool_wait;
        let begin_wait = self.begin_wait;
        let started_at = self.started_at;
        let restore_busy_timeout = self.restore_busy_timeout;
        let cache_write_pages_start = self.cache_write_pages_start;
        register_owned_finish(operation);
        tokio::spawn(async move {
            let _completion = OwnedFinishCompletion { operation };
            match write_result {
                Ok(()) => {
                    complete_immediate_transaction_commit(
                        transaction,
                        runtime,
                        operation,
                        pool_wait,
                        begin_wait,
                        started_at,
                        restore_busy_timeout,
                        cache_write_pages_start,
                        rows_affected,
                    )
                    .await
                }
                Err(error) => {
                    complete_immediate_transaction_rollback(
                        transaction,
                        runtime,
                        operation,
                        pool_wait,
                        begin_wait,
                        started_at,
                        restore_busy_timeout,
                        cache_write_pages_start,
                        Some(error),
                    )
                    .await
                }
            }
        })
        .await
        .map_err(|error| ProxyError::Other(format!("owned SQLite finish task failed: {error}")))?
    }

    /// Finish through an owned task tracked by the recovery deadline boundary.
    /// Timeout handlers wait for this task before releasing recovery ownership.
    pub(crate) async fn finish_in_place(
        &mut self,
        write_result: Result<(), ProxyError>,
    ) -> Result<(), ProxyError> {
        let mut transaction = self
            .transaction
            .take()
            .expect("SQLite immediate transaction");
        let rows_affected = if write_result.is_ok() {
            let total_changes = sqlx::query_scalar::<_, i64>("SELECT total_changes()")
                .fetch_one(&mut *transaction)
                .await
                .unwrap_or_default()
                .max(0) as u64;
            total_changes.saturating_sub(self.start_total_changes)
        } else {
            0
        };
        let runtime = self.runtime.clone();
        let operation = self.operation;
        let pool_wait = self.pool_wait;
        let begin_wait = self.begin_wait;
        let started_at = self.started_at;
        let restore_busy_timeout = self.restore_busy_timeout;
        let cache_write_pages_start = self.cache_write_pages_start;
        register_owned_finish(operation);
        tokio::spawn(async move {
            let _completion = OwnedFinishCompletion { operation };
            match write_result {
                Ok(()) => {
                    complete_immediate_transaction_commit(
                        transaction,
                        runtime,
                        operation,
                        pool_wait,
                        begin_wait,
                        started_at,
                        restore_busy_timeout,
                        cache_write_pages_start,
                        rows_affected,
                    )
                    .await
                }
                Err(error) => {
                    complete_immediate_transaction_rollback(
                        transaction,
                        runtime,
                        operation,
                        pool_wait,
                        begin_wait,
                        started_at,
                        restore_busy_timeout,
                        cache_write_pages_start,
                        Some(error),
                    )
                    .await
                }
            }
        })
        .await
        .map_err(|error| ProxyError::Other(format!("owned SQLite finish task failed: {error}")))?
    }
}

#[allow(clippy::too_many_arguments)]
async fn complete_immediate_transaction_commit(
    transaction: SqliteTransaction,
    runtime: SqliteRuntime,
    operation: SqliteOperation,
    pool_wait: Duration,
    begin_wait: Duration,
    started_at: Instant,
    restore_busy_timeout: bool,
    cache_write_pages_start: Option<u64>,
    rows_affected: u64,
) -> Result<(), ProxyError> {
    #[cfg(test)]
    runtime.wait_for_owned_finish_pause_for_test().await;
    let mut conn = match transaction.commit_connection().await {
        Ok(conn) => conn,
        Err(error) => {
            runtime.record_error(operation, pool_wait, begin_wait, &error);
            return Err(error);
        }
    };
    record_connection_cache_write_delta(&runtime, operation, cache_write_pages_start, &mut conn)
        .await;
    #[cfg(test)]
    let restore_result = if runtime.take_fail_next_owned_finish_restore_for_test(operation) {
        let _ = conn.detach().close().await;
        Err(sqlx::Error::PoolTimedOut)
    } else {
        restore_operation_connection(conn, restore_busy_timeout).await
    };
    #[cfg(not(test))]
    let restore_result = restore_operation_connection(conn, restore_busy_timeout).await;
    if let Err(error) = restore_result {
        let error = ProxyError::Database(error);
        runtime.record_error(operation, pool_wait, begin_wait, &error);
        // COMMIT already succeeded; cleanup failure must not make callers retry
        // a non-idempotent write whose durable result is already visible.
        return Ok(());
    }
    runtime.record_success(
        operation,
        pool_wait,
        begin_wait,
        started_at.elapsed(),
        rows_affected,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn complete_immediate_transaction_rollback(
    transaction: SqliteTransaction,
    runtime: SqliteRuntime,
    operation: SqliteOperation,
    pool_wait: Duration,
    begin_wait: Duration,
    started_at: Instant,
    restore_busy_timeout: bool,
    cache_write_pages_start: Option<u64>,
    original_error: Option<ProxyError>,
) -> Result<(), ProxyError> {
    match transaction.rollback_connection().await {
        Ok(mut conn) => {
            record_connection_cache_write_delta(
                &runtime,
                operation,
                cache_write_pages_start,
                &mut conn,
            )
            .await;
            if let Err(error) = restore_operation_connection(conn, restore_busy_timeout).await {
                let error = ProxyError::Database(error);
                runtime.record_error(operation, pool_wait, begin_wait, &error);
                return Err(error);
            }
            if let Some(error) = original_error {
                runtime.record_error(operation, pool_wait, begin_wait, &error);
                Err(error)
            } else {
                runtime.record_success(operation, pool_wait, begin_wait, started_at.elapsed(), 0);
                Ok(())
            }
        }
        Err(error) => {
            runtime.record_error(operation, pool_wait, begin_wait, &error);
            if let Some(original_error) = original_error {
                runtime.record_error(operation, pool_wait, begin_wait, &original_error);
                Err(original_error)
            } else {
                Err(error)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn rollback_abandoned_immediate_transaction(
    transaction: SqliteTransaction,
    runtime: SqliteRuntime,
    operation: SqliteOperation,
    pool_wait: Duration,
    begin_wait: Duration,
    started_at: Instant,
    restore_busy_timeout: bool,
    cache_write_pages_start: Option<u64>,
) {
    match transaction.rollback_connection().await {
        Ok(mut conn) => {
            record_connection_cache_write_delta(
                &runtime,
                operation,
                cache_write_pages_start,
                &mut conn,
            )
            .await;
            match restore_operation_connection(conn, restore_busy_timeout).await {
                Ok(()) => {
                    runtime.record_success(
                        operation,
                        pool_wait,
                        begin_wait,
                        started_at.elapsed(),
                        0,
                    );
                    tracing::debug!(
                        component = "sqlite_runtime",
                        event = "owned_transaction_rollback",
                        operation = operation.as_str(),
                        "rolled back an abandoned short SQLite transaction"
                    );
                }
                Err(error) => runtime.record_error(
                    operation,
                    pool_wait,
                    begin_wait,
                    &ProxyError::Database(error),
                ),
            }
        }
        Err(error) => runtime.record_error(operation, pool_wait, begin_wait, &error),
    }
}

impl Deref for SqliteImmediateTransaction {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        self.transaction
            .as_ref()
            .expect("SQLite immediate transaction")
            .deref()
    }
}

impl DerefMut for SqliteImmediateTransaction {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.transaction
            .as_mut()
            .expect("SQLite immediate transaction")
            .deref_mut()
    }
}

impl Drop for SqliteImmediateTransaction {
    fn drop(&mut self) {
        let Some(transaction) = self.transaction.take() else {
            return;
        };
        let runtime = self.runtime.clone();
        let operation = self.operation;
        let pool_wait = self.pool_wait;
        let begin_wait = self.begin_wait;
        let started_at = self.started_at;
        let restore_busy_timeout = self.restore_busy_timeout;
        let cache_write_pages_start = self.cache_write_pages_start;
        if self.cancel_safe_drop {
            self.runtime.record_discard(
                self.operation,
                self.pool_wait,
                self.begin_wait,
                self.started_at.elapsed(),
            );
            drop(transaction);
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(rollback_abandoned_immediate_transaction(
                transaction,
                runtime,
                operation,
                pool_wait,
                begin_wait,
                started_at,
                restore_busy_timeout,
                cache_write_pages_start,
            ));
        } else {
            // Without a Tokio runtime there is no safe completion boundary.
            // Keep physical discard for process teardown rather than returning
            // a connection whose transactional state cannot be verified.
            runtime.record_discard(operation, pool_wait, begin_wait, started_at.elapsed());
            drop(transaction);
        }
    }
}

fn read_process_write_bytes() -> Option<u64> {
    parse_process_write_bytes(&std::fs::read_to_string("/proc/self/io").ok()?)
}

fn parse_process_write_bytes(content: &str) -> Option<u64> {
    content
        .lines()
        .find_map(|line| line.strip_prefix("write_bytes:")?.trim().parse().ok())
}

fn read_cgroup_write_bytes() -> Option<u64> {
    let content = std::fs::read_to_string("/sys/fs/cgroup/io.stat").ok()?;
    parse_cgroup_write_bytes(&content)
}

fn parse_cgroup_write_bytes(content: &str) -> Option<u64> {
    let mut total = 0_u64;
    let mut found = false;
    for field in content.split_whitespace() {
        if let Some(value) = field.strip_prefix("wbytes=") {
            total = total.saturating_add(value.parse::<u64>().ok()?);
            found = true;
        }
    }
    found.then_some(total)
}
