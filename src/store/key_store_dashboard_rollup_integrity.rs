use std::collections::BTreeMap;
use std::time::Instant as StdInstant;

const DASHBOARD_ROLLUP_INTEGRITY_WORK_SECS: i64 = SECS_PER_FIVE_MINUTES;
const DASHBOARD_ROLLUP_INTEGRITY_GC_BLOCKING_WORK_SECS: i64 = 2 * SECS_PER_HOUR;
const DASHBOARD_ROLLUP_INTEGRITY_SOURCE_PAGE_ROWS: i64 = 500;
const DASHBOARD_ROLLUP_INTEGRITY_READ_BUDGET: Duration = Duration::from_millis(150);
const DASHBOARD_ROLLUP_INTEGRITY_WRITE_TARGET: Duration = Duration::from_millis(100);
const DASHBOARD_ROLLUP_INTEGRITY_WRITE_WARN: Duration = Duration::from_millis(250);
const DASHBOARD_ROLLUP_INTEGRITY_HOT_WINDOW_SECS: i64 = SECS_PER_DAY;
const DASHBOARD_ROLLUP_INTEGRITY_STALLED_SECS: i64 = 2 * SECS_PER_HOUR;
const DASHBOARD_ROLLUP_INTEGRITY_BLOCKED_PROBE_SECS: i64 = SECS_PER_FIVE_MINUTES;
pub(crate) const DASHBOARD_ROLLUP_INTEGRITY_CONTINUED_HOT_PRIORITY: i64 = 5;
const DASHBOARD_ROLLUP_REBALANCE_RECOVERY_VERSION: i64 = 1;

fn dashboard_integrity_read_budget(deadline: Option<tokio::time::Instant>) -> Duration {
    deadline
        .map(|deadline| {
            DASHBOARD_ROLLUP_INTEGRITY_READ_BUDGET
                .min(deadline.saturating_duration_since(tokio::time::Instant::now()))
        })
        .unwrap_or(DASHBOARD_ROLLUP_INTEGRITY_READ_BUDGET)
}

fn dashboard_integrity_deferred(
    next_delay_secs: i64,
    reason: &'static str,
) -> DashboardRollupIntegritySlice {
    DashboardRollupIntegritySlice::Deferred {
        next_delay_secs,
        reason,
    }
}

fn dashboard_integrity_budget_reason(deadline: Option<tokio::time::Instant>) -> &'static str {
    if deadline
        .map(|deadline| tokio::time::Instant::now() >= deadline)
        .unwrap_or(false)
    {
        "recovery_budget"
    } else {
        "read_budget"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DashboardRollupIntegritySlice {
    Verified { next_delay_secs: i64 },
    Deferred {
        next_delay_secs: i64,
        reason: &'static str,
    },
    Repaired { next_delay_secs: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DashboardRollupIntegrityWorkKind {
    InitialHot,
    HotReaudit,
    History,
    SealedDayReaudit { day_start: i64, gc_blocking: bool },
}

impl DashboardRollupIntegrityWorkKind {
    fn priority(self) -> i64 {
        match self {
            Self::InitialHot => 4,
            Self::SealedDayReaudit {
                gc_blocking: true, ..
            } => 3,
            Self::HotReaudit
            | Self::SealedDayReaudit {
                gc_blocking: false, ..
            } => 2,
            Self::History => 1,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DashboardRollupRequestLogGcGuard {
    pub(crate) day_start: i64,
    pub(crate) day_end: i64,
    pub(crate) source_fence: i64,
    pub(crate) source_version: i64,
    pub(crate) durable_source_version: i64,
}

pub(crate) enum DashboardRollupRequestLogGcDecision {
    Allowed {
        cutoff: i64,
        guard: Option<DashboardRollupRequestLogGcGuard>,
    },
    Blocked {
        day_start: i64,
        reason: &'static str,
    },
}

#[derive(Debug)]
pub(crate) struct DashboardRollupIntegrityWorkItem {
    range_start: i64,
    range_end: i64,
    source_fence_id: i64,
    source_version: i64,
    durable_source_version: i64,
    cursor_created_at: Option<i64>,
    cursor_id: Option<i64>,
    counts: BTreeMap<i64, DashboardRequestRollupCounts>,
}

#[derive(Default)]
struct DashboardRollupIntegrityStateRow {
    last_verified_at: Option<i64>,
    stalled_since: Option<i64>,
    next_attempt_at: Option<i64>,
    hot_cursor: Option<i64>,
    hot_fence: Option<i64>,
    history_cursor: Option<i64>,
}

impl DashboardRollupIntegrityWorkItem {
    fn empty(
        range_start: i64,
        range_end: i64,
        source_fence_id: i64,
        durable_source_version: i64,
        source_version: i64,
    ) -> Self {
        Self {
            range_start,
            range_end,
            source_fence_id,
            source_version,
            durable_source_version,
            cursor_created_at: None,
            cursor_id: None,
            counts: BTreeMap::new(),
        }
    }
}

impl KeyStore {
    pub(crate) fn dashboard_overview_refresh_defer_reason(&self) -> Option<SqliteAdmissionDeferReason> {
        self.sqlite_runtime.as_ref()?.dashboard_read_defer_reason()
    }

    pub(crate) fn try_admit_dashboard_rollup_integrity(
        &self,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        self.sqlite_runtime_or_defer()?
            .try_admit_maintenance_bulk(SqliteOperation::DashboardIntegrityWrite)
    }

    pub(crate) fn try_admit_dashboard_rollup_integrity_recovery(
        &self,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        self.sqlite_runtime_or_defer()?
            .try_admit_bounded_recovery_bulk(SqliteOperation::DashboardIntegrityWrite)
    }

    pub(crate) fn try_admit_dashboard_rollup_integrity_exclusive_recovery(
        &self,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        self.sqlite_runtime_or_defer()?
            .try_admit_exclusive_recovery_bulk(SqliteOperation::DashboardIntegrityWrite)
    }

    pub(crate) async fn reset_dashboard_rollup_integrity_pending_work_on_startup(
        &self,
    ) -> Result<(), ProxyError> {
    self.reset_dashboard_rollup_integrity_pending_work_on_startup_pg().await
    }

    pub(crate) async fn dashboard_rollup_integrity_status(
        &self,
    ) -> Result<DashboardRollupIntegrityStatus, ProxyError> {
    self.dashboard_rollup_integrity_status_pg().await
    }

    pub(crate) async fn prepare_request_statistics_recovery_target(
        &self,
        day_start: i64,
    ) -> Result<i64, ProxyError> {
    self.prepare_request_statistics_recovery_target_pg(day_start).await
    }

    async fn dashboard_rollup_integrity_durable_source_version(
        &self,
        range_start: i64,
        range_end: i64,
    ) -> Result<i64, ProxyError> {
    self.dashboard_rollup_integrity_durable_source_version_pg(range_start, range_end).await
    }

    async fn dashboard_rollup_integrity_source_versions(
        &self,
        range_start: i64,
        range_end: i64,
    ) -> Result<(i64, i64), ProxyError> {
    self.dashboard_rollup_integrity_source_versions_pg(range_start, range_end).await
    }

    pub(crate) async fn run_request_statistics_recovery_integrity_slice(
        &self,
        day_start: i64,
        source_fence_id: i64,
        deadline: tokio::time::Instant,
    ) -> Result<DashboardRollupIntegritySlice, ProxyError> {
    self.run_request_statistics_recovery_integrity_slice_pg(day_start, source_fence_id, deadline).await
    }

    async fn request_statistics_recovery_source_fence(
        &self,
        day_start: i64,
        fallback: i64,
    ) -> Result<i64, ProxyError> {
    self.request_statistics_recovery_source_fence_pg(day_start, fallback).await
    }

    pub(crate) async fn request_statistics_recovery_target_checkpoint(
        &self,
        day_start: i64,
    ) -> Result<i64, ProxyError> {
    self.request_statistics_recovery_target_checkpoint_pg(day_start).await
    }

    pub(crate) async fn request_statistics_recovery_target_complete(
        &self,
        day_start: i64,
    ) -> Result<bool, ProxyError> {
    self.request_statistics_recovery_target_complete_pg(day_start).await
    }

    pub(crate) async fn request_statistics_recovery_target_expired_rows(
        &self,
        day_start: i64,
        threshold: i64,
    ) -> Result<i64, ProxyError> {
    self.request_statistics_recovery_target_expired_rows_pg(day_start, threshold).await
    }

    async fn load_request_statistics_recovery_work_item(
        &self,
        day_start: i64,
        now: i64,
    ) -> Result<Option<DashboardRollupIntegrityWorkItem>, ProxyError> {
    self.load_request_statistics_recovery_work_item_pg(day_start, now).await
    }

    async fn create_request_statistics_recovery_work_item(
        &self,
        day_start: i64,
        source_fence_id: i64,
        now: i64,
    ) -> Result<Option<DashboardRollupIntegrityWorkItem>, ProxyError> {
    self.create_request_statistics_recovery_work_item_pg(day_start, source_fence_id, now).await
    }

    async fn dashboard_rollup_integrity_hot_work_due(&self, now: i64) -> Result<bool, ProxyError> {
    self.dashboard_rollup_integrity_hot_work_due_pg(now).await
    }

    async fn dashboard_rollup_integrity_gc_work_due(&self) -> Result<bool, ProxyError> {
    self.dashboard_rollup_integrity_gc_work_due_pg().await
    }

    async fn ensure_dashboard_rollup_integrity_state(&self, now: i64) -> Result<(), ProxyError> {
    self.ensure_dashboard_rollup_integrity_state_pg(now).await
    }

    async fn ensure_dashboard_rollup_rebalance_recovery(&self, now: i64) -> Result<(), ProxyError> {
    self.ensure_dashboard_rollup_rebalance_recovery_pg(now).await
    }

    async fn create_next_dashboard_rollup_rebalance_recovery_work_item(
        &self,
        now: i64,
    ) -> Result<Option<DashboardRollupIntegrityWorkItem>, ProxyError> {
    self.create_next_dashboard_rollup_rebalance_recovery_work_item_pg(now).await
    }

    async fn create_next_dashboard_rollup_integrity_work_item(
        &self,
        now: i64,
        claimed_probe_day_start: Option<i64>,
    ) -> Result<Option<DashboardRollupIntegrityWorkItem>, ProxyError> {
    self.create_next_dashboard_rollup_integrity_work_item_pg(now, claimed_probe_day_start).await
    }

}

include!("key_store_dashboard_rollup_integrity_sqlite_pg.rs");

include!("key_store_dashboard_rollup_integrity_blocked.rs");
