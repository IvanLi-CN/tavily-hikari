use super::KeyStore;

/// Admission tags and permits for the maintenance slices.
///
/// The retired SQLite engine needed a single-writer coordinator: one write lock, a fairness
/// queue and workload counters. PostgreSQL has none of that, so the types below only keep the
/// vocabulary the call sites already speak; every admission is granted without a hold.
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

impl std::fmt::Display for SqliteAdmissionDeferReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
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
}

/// Guard for one maintenance slice.
///
/// PostgreSQL needs no coordination between concurrent maintenance writers, so the permit holds
/// nothing and dropping it releases nothing.
#[derive(Debug)]
pub(crate) struct SqliteMaintenanceBulkPermit;

impl SqliteMaintenanceBulkPermit {
    pub(crate) fn postgres_unrestricted() -> Self {
        Self
    }

    pub(crate) fn retain_progress_continuation(&self) {}
}

/// Waits for slices the retired engine owned. A PostgreSQL process owns none of them.
pub(crate) async fn wait_for_owned_finishes(_operations: &[SqliteOperation]) {}

/// Read session used by the admin alert reads.
///
/// The retired engine pinned a SQLite snapshot; PostgreSQL gets the same isolation from one
/// repeatable-read connection, so the session only owns that connection.
pub(crate) struct AdminAlertsReadSession {
    session: super::PgReadSession,
}

impl AdminAlertsReadSession {
    pub(crate) async fn begin(store: &super::KeyStore) -> Result<Self, crate::models::ProxyError> {
        Ok(Self {
            session: super::PgReadSession::begin(store.pg()?).await?,
        })
    }

    pub(crate) fn postgres_connection(&mut self) -> Option<&mut sqlx::PgConnection> {
        Some(self.session.connection())
    }

    pub(crate) async fn defer(
        &mut self,
        reason: impl Into<String>,
    ) -> Result<(), crate::models::ProxyError> {
        Err(crate::models::ProxyError::Deferred {
            operation: "admin_alerts_read",
            reason: reason.into(),
        })
    }

    /// The SQLite branch of the alert readers asks for this first; a PostgreSQL session has none.
    pub(crate) fn sqlite_connection(&mut self) -> Option<&mut sqlx::SqliteConnection> {
        None
    }

    /// Runs the statement the caller built on whichever connection it took.
    pub(crate) async fn query<T>(
        &mut self,
        result: Result<T, sqlx::Error>,
    ) -> Result<T, crate::models::ProxyError> {
        result.map_err(crate::models::ProxyError::Database)
    }

    pub(crate) async fn finish(self) -> Result<(), crate::models::ProxyError> {
        self.session.finish().await
    }
}

/// Marker for a dashboard SSE connection. PostgreSQL keeps no foreground subscription book.
#[derive(Debug)]
pub(crate) struct SqliteForegroundSubscription;

impl KeyStore {
    /// Admission for one admin-alerts cache-warm write. PostgreSQL has no single writer to
    /// serialize behind, so the write proceeds.
    pub(crate) fn ensure_admin_alerts_cache_warm_write_admitted(
        &self,
    ) -> Result<(), crate::models::ProxyError> {
        Ok(())
    }

    pub(crate) fn ensure_admin_alerts_cache_warm_reclaimer_write_admitted(
        &self,
    ) -> Result<(), crate::models::ProxyError> {
        Ok(())
    }

    pub(crate) async fn begin_admin_alerts_read_session_for_operation(
        &self,
        _operation: SqliteOperation,
    ) -> Result<AdminAlertsReadSession, crate::models::ProxyError> {
        AdminAlertsReadSession::begin(self).await
    }

    pub(crate) fn record_admin_alerts_warm_slice(&self) {}
    pub(crate) fn record_admin_alerts_warm_publish(&self) {}
    pub(crate) fn record_admin_alerts_warm_generation_discard(&self) {}
    pub(crate) fn record_admin_alerts_warm_defer(&self) {}
    pub(crate) fn record_admin_alerts_warm_cold_miss(&self) {}
    pub(crate) fn record_foreground_activity(&self) {}
    pub(crate) fn begin_admin_alerts_cache_warm_liveness_stage(&self) {}
    pub(crate) fn finish_admin_alerts_cache_warm_liveness_stage(&self) {}
    pub(crate) fn set_admin_alerts_cache_warm_liveness(&self, _live: bool) {}

    pub(crate) fn foreground_activity_rps(&self) -> i64 {
        0
    }

    pub(crate) fn foreground_activity_low_pressure_since_floor(&self) -> i64 {
        0
    }

    pub(crate) fn admin_alerts_cache_warm_defer_reason(&self) -> Option<&'static str> {
        None
    }

    pub(crate) fn admin_alerts_cache_warm_pressure_reason(&self) -> Option<&'static str> {
        None
    }

    pub(crate) fn admin_privacy_read_refresh_defer_reason(&self) -> Option<&'static str> {
        None
    }

    pub(crate) fn subscribe_dashboard_sse(&self) -> SqliteForegroundSubscription {
        SqliteForegroundSubscription
    }
}

impl Drop for SqliteForegroundSubscription {
    fn drop(&mut self) {}
}

/// Test double for the retired runtime.
///
/// The `#[ignore]` SQLite cases still name the old accessor so their bodies keep compiling;
/// every method is a no-op and none of them can drive production behaviour.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct SqliteRuntimeTestDouble;

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SqliteOperationTelemetryTestDouble {
    pub(crate) cooperative_read_deadlines: u64,
    pub(crate) cooperative_read_elapsed_ms: u64,
}

#[cfg(test)]
impl SqliteOperationTelemetryTestDouble {
    pub(crate) fn delta_since(self, _earlier: Self) -> Self {
        self
    }
}

#[cfg(test)]
impl SqliteRuntimeTestDouble {
    pub(crate) fn disable_test_admission_bypass(&self) {}
    pub(crate) fn force_cooperative_query_deadline_after_reads_for_test(&self, _reads: u64) {}
    pub(crate) fn mark_recent_contention_for_test(&self) {}
    pub(crate) fn force_next_cooperative_query_deadline_for_test(&self) {}
    pub(crate) fn install_owned_finish_pause_for_test(&self) -> OwnedFinishPauseTestDouble {
        OwnedFinishPauseTestDouble
    }
    pub(crate) fn fail_next_owned_finish_restore_for_test(&self) {}
    pub(crate) fn deferred_count_for_test(
        &self,
        _operation: SqliteOperation,
        _reason: SqliteAdmissionDeferReason,
    ) -> u64 {
        0
    }
    pub(crate) fn discarded_connections_for_test(&self, _operation: SqliteOperation) -> u64 {
        0
    }
    pub(crate) fn operation_telemetry(
        &self,
        _operation: SqliteOperation,
    ) -> SqliteOperationTelemetryTestDouble {
        SqliteOperationTelemetryTestDouble::default()
    }
    pub(crate) async fn shutdown_maintenance_bulk(&self, _timeout: std::time::Duration) -> bool {
        true
    }
    pub(crate) async fn begin_immediate(
        &self,
        store: &KeyStore,
        _operation: SqliteOperation,
    ) -> Result<super::ImmediateSqliteTransaction, crate::models::ProxyError> {
        super::begin_immediate_sqlite_connection(store.sqlite_pool()?).await
    }
}

#[cfg(test)]
impl KeyStore {
    /// Retired-runtime accessor kept for the ignored SQLite cases.
    pub(crate) fn sqlite_runtime(
        &self,
    ) -> Result<SqliteRuntimeTestDouble, crate::models::ProxyError> {
        Ok(SqliteRuntimeTestDouble)
    }
}

/// Handle for the retired runtime's owned-finish pause. Nothing can be in flight.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct OwnedFinishPauseTestDouble;

#[cfg(test)]
impl OwnedFinishPauseTestDouble {
    pub(crate) async fn wait_until_arrived(&self) {}
    pub(crate) fn release(self) {}
}
