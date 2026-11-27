// Runtime maintenance surface owned by `TavilyProxy`: request-stats flushing,
// SQLite maintenance admission, dashboard rollup integrity, and
// foreground-pressure observation. These methods used to sit beside the
// retired HA sync plane; only the multi-node coordination methods were
// deleted, so everything here is still reachable from single-node schedulers
// and handlers.
impl TavilyProxy {
    fn spawn_request_stats_coalescer(&self) {
        // The worker must not extend the lifetime of a short-lived proxy. In
        // particular, test proxies and restarted runtimes must release their
        // SQLite pool after their final external owner is gone.
        let store = Arc::downgrade(&self.key_store);
        let owner = Arc::downgrade(&self.background_task_owner);
        let coalescer = self.key_store.request_stats_coalescer.clone();
        tokio::spawn(async move {
            {
                let mut state = coalescer.state.lock().await;
                state.worker_stopped = false;
            }
            loop {
                if owner.upgrade().is_none() {
                    let mut state = coalescer.state.lock().await;
                    state.worker_stopped = true;
                    coalescer.flushed.notify_waiters();
                    break;
                }
                let Some(store) = store.upgrade() else {
                    let mut state = coalescer.state.lock().await;
                    state.worker_stopped = true;
                    coalescer.flushed.notify_waiters();
                    break;
                };
                let (should_flush_now, wait_duration) = {
                    let state = coalescer.state.lock().await;
                    let should_flush_now = (state.shutdown && state.dashboard_rollup_repairs.is_empty())
                        || state
                            .flush_deadline
                            .map(|deadline| Instant::now() >= deadline)
                            .unwrap_or(false);
                    let wait_duration = state
                        .flush_deadline
                        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                        .unwrap_or(RequestStatsCoalescer::FLUSH_INTERVAL);
                    (should_flush_now, wait_duration)
                };
                if !should_flush_now {
                    tokio::select! {
                        _ = coalescer.wake.notified() => {}
                        _ = tokio::time::sleep(wait_duration) => {}
                    }
                    drop(store);
                    continue;
                }

                let shutdown_after_flush = {
                    let state = coalescer.state.lock().await;
                    if state.pending_dashboard_rollups.is_empty()
                        && state.pending_api_key_usage.is_empty()
                        && state.pending_auth_token_activity.is_empty()
                        && state.pending_account_request_rollups.is_empty()
                        && state.pending_request_log_catalog.is_empty()
                        && !state.shutdown
                    {
                        drop(store);
                        continue;
                    }
                    state.shutdown && state.dashboard_rollup_repairs.is_empty()
                };

                let flush_started = Instant::now();
                match store.flush_request_stats_writes_in_background().await {
                    Ok(crate::store::RequestStatsBackgroundFlushOutcome::Flushed) => {
                        log_slow_db_operation(
                            "request stats persist",
                            flush_started.elapsed(),
                            Some("component=request-stats-coalescer"),
                        );
                    }
                    Ok(crate::store::RequestStatsBackgroundFlushOutcome::Deferred(reason)) => {
                        tracing::debug!(
                            component = "request_stats",
                            event = "persist_deferred",
                            defer_reason = reason.as_str(),
                            elapsed_ms = flush_started.elapsed().as_millis() as u64,
                            "request stats flush deferred before SQLite connection acquisition"
                        );
                        tokio::time::sleep(RequestStatsCoalescer::FLUSH_INTERVAL).await;
                    }
                    Err(err) => {
                        if !crate::store::is_transient_sqlite_write_error(&err) {
                            log_db_operation_error(
                                "request stats persist",
                                flush_started.elapsed(),
                                Some("component=request-stats-coalescer"),
                                &err,
                            );
                        }
                        tracing::debug!(
                            component = "request_stats",
                            event = "persist_retry",
                            elapsed_ms = flush_started.elapsed().as_millis() as u64,
                            err = %err,
                            "request stats persist deferred after structured database error"
                        );
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }

                {
                    let mut state = coalescer.state.lock().await;
                    if shutdown_after_flush
                        && state.pending_dashboard_rollups.is_empty()
                        && state.pending_api_key_usage.is_empty()
                        && state.pending_auth_token_activity.is_empty()
                        && state.pending_account_request_rollups.is_empty()
                        && state.pending_request_log_catalog.is_empty()
                        && state.dashboard_rollup_repairs.is_empty()
                    {
                        state.worker_stopped = true;
                        coalescer.flushed.notify_waiters();
                        break;
                    }
                }
                drop(store);
            }
        });
    }

    pub async fn nudge_request_stats_flush(&self) {
        self.key_store.request_stats_coalescer.nudge_flush().await;
    }

    pub async fn shutdown_request_stats_coalescer(
        &self,
        timeout: Duration,
    ) -> Result<(), ProxyError> {
        let coalescer = self.key_store.request_stats_coalescer.clone();
        coalescer.begin_shutdown().await;
        tokio::time::timeout(timeout, coalescer.wait_until_worker_stopped())
            .await
            .map_err(|_| {
                ProxyError::Other(format!(
                    "request stats coalescer did not drain within {}ms",
                    timeout.as_millis()
                ))
            })
    }

    pub async fn shutdown_sqlite_maintenance_bulk(&self, timeout: Duration) -> bool {
        // A PostgreSQL-only store has no SQLite maintenance runs to drain.
        let Ok(runtime) = self.key_store.sqlite_runtime() else {
            return true;
        };
        runtime.shutdown_maintenance_bulk(timeout).await
    }

    pub fn begin_sqlite_maintenance_run_shutdown(&self) {
        if let Ok(runtime) = self.key_store.sqlite_runtime() {
            runtime.begin_maintenance_run_shutdown();
        }
    }

    pub(crate) fn sqlite_maintenance_runs_shutting_down(&self) -> bool {
        self.key_store
            .sqlite_runtime()
            .map(|runtime| runtime.maintenance_runs_shutting_down())
            .unwrap_or(false)
    }

    pub fn preflight_reconciliation_projection_admission(&self) -> Result<(), &'static str> {
        self.key_store
            .preflight_upstream_reconciliation_projection()
            .map(|_| ())
            .map_err(|reason| reason.as_str())
    }

    pub async fn run_dashboard_rollup_integrity_slice(
        &self,
    ) -> Result<DashboardRollupIntegrityRun, ProxyError> {
        // The integrity slice owns short SQLite writes. Keep the complete
        // slice in a runtime-owned task so a scheduler timeout or caller
        // cancellation cannot drop an in-flight write before its controlled
        // commit/rollback boundary.
        let key_store = Arc::clone(&self.key_store);
        let result = tokio::spawn(async move { key_store.run_dashboard_rollup_integrity_slice().await })
            .await
            .map_err(|error| {
                ProxyError::Other(format!(
                    "dashboard rollup integrity task failed before completion: {error}"
                ))
            })??;
        let (state, next_delay_secs) = match result {
            crate::store::DashboardRollupIntegritySlice::Verified { next_delay_secs } => {
                ("verified", next_delay_secs)
            }
            crate::store::DashboardRollupIntegritySlice::Deferred {
                next_delay_secs,
                ..
            } => {
                ("deferred", next_delay_secs)
            }
            crate::store::DashboardRollupIntegritySlice::Repaired { next_delay_secs } => {
                ("repaired", next_delay_secs)
            }
        };
        Ok(DashboardRollupIntegrityRun {
            state: state.to_string(),
            next_delay_secs,
        })
    }

    pub fn admit_dashboard_rollup_integrity(&self) -> SqliteAdmissionOutcome {
        match self.key_store.try_admit_dashboard_rollup_integrity() {
            Ok(permit) => SqliteAdmissionOutcome::Admitted(SqliteMaintenanceAdmission {
                _kind: SqliteMaintenanceAdmissionKind::Bulk { _permit: permit },
            }),
            Err(reason) => SqliteAdmissionOutcome::Deferred {
                reason: reason.as_str(),
            },
        }
    }

    pub fn admit_dashboard_rollup_integrity_recovery(&self) -> SqliteAdmissionOutcome {
        match self
            .key_store
            .try_admit_dashboard_rollup_integrity_recovery()
        {
            Ok(permit) => SqliteAdmissionOutcome::Admitted(SqliteMaintenanceAdmission {
                _kind: SqliteMaintenanceAdmissionKind::Bulk { _permit: permit },
            }),
            Err(reason) => SqliteAdmissionOutcome::Deferred {
                reason: reason.as_str(),
            },
        }
    }

    pub fn dashboard_overview_refresh_defer_reason(&self) -> Option<&'static str> {
        self.key_store
            .dashboard_overview_refresh_defer_reason()
            .map(SqliteAdmissionDeferReason::as_str)
    }

    pub async fn dashboard_rollup_integrity_status(
        &self,
    ) -> Result<DashboardRollupIntegrityStatus, ProxyError> {
        self.key_store.dashboard_rollup_integrity_status().await
    }

    pub async fn mark_dashboard_rollup_integrity_failure(
        &self,
        err: &ProxyError,
        next_attempt_at: i64,
    ) -> Result<(), ProxyError> {
        self.key_store
            .mark_dashboard_rollup_integrity_failure(err, next_attempt_at)
            .await
    }

    pub fn admit_request_logs_gc(&self) -> SqliteAdmissionOutcome {
        match self.key_store.try_admit_request_logs_gc() {
            Ok(permit) => SqliteAdmissionOutcome::Admitted(SqliteMaintenanceAdmission {
                _kind: SqliteMaintenanceAdmissionKind::Bulk { _permit: permit },
            }),
            Err(reason) => SqliteAdmissionOutcome::Deferred {
                reason: reason.as_str(),
            },
        }
    }

    pub fn admit_request_logs_gc_recovery(&self) -> SqliteAdmissionOutcome {
        match self.key_store.try_admit_request_logs_gc_recovery() {
            Ok(permit) => SqliteAdmissionOutcome::Admitted(SqliteMaintenanceAdmission {
                _kind: SqliteMaintenanceAdmissionKind::Bulk { _permit: permit },
            }),
            Err(reason) => SqliteAdmissionOutcome::Deferred {
                reason: reason.as_str(),
            },
        }
    }

    pub fn request_logs_gc_continue_defer_reason(&self) -> Option<&'static str> {
        self.key_store
            .request_logs_gc_continue_defer_reason()
            .map(|reason| reason.as_str())
    }

    pub fn admit_server_pressure_rebuild(&self) -> SqliteAdmissionOutcome {
        match self.key_store.try_admit_server_pressure_rebuild() {
            Ok(permit) => SqliteAdmissionOutcome::Admitted(SqliteMaintenanceAdmission {
                _kind: SqliteMaintenanceAdmissionKind::Bulk { _permit: permit },
            }),
            Err(reason) => SqliteAdmissionOutcome::Deferred {
                reason: reason.as_str(),
            },
        }
    }

    pub fn admit_upstream_reconciliation_projection(&self) -> SqliteAdmissionOutcome {
        match self.key_store.try_admit_upstream_reconciliation_projection() {
            Ok(permit) => SqliteAdmissionOutcome::Admitted(SqliteMaintenanceAdmission {
                _kind: SqliteMaintenanceAdmissionKind::Bulk { _permit: permit },
            }),
            Err(reason) => SqliteAdmissionOutcome::Deferred {
                reason: reason.as_str(),
            },
        }
    }

    pub async fn prewarm_upstream_reconciliation_projection_capacity(
        &self,
    ) -> Result<(), ProxyError> {
        self.key_store
            .prewarm_upstream_reconciliation_projection_capacity()
            .await
    }

    pub fn record_foreground_activity(&self) {
        self.key_store.record_foreground_activity();
    }

    pub fn foreground_activity_rps(&self) -> i64 {
        self.key_store.foreground_activity_rps()
    }

    pub fn foreground_activity_low_pressure_since_floor(&self) -> i64 {
        self.key_store.foreground_activity_low_pressure_since_floor()
    }

    pub fn subscribe_dashboard_sse(&self) -> impl Drop {
        self.key_store.subscribe_dashboard_sse()
    }

    pub fn dashboard_read_generation(&self) -> Option<u64> {
        self.key_store
            .request_stats_coalescer
            .try_request_stats_version()
    }

    /// Rebuild every owner-facing read rollup from its source tables.
    pub async fn rebuild_admin_read_rollups(&self) -> Result<(), ProxyError> {
        self.key_store
            .rebuild_request_log_catalog_rollups()
            .await?;
        self.key_store.rebuild_api_key_usage_buckets().await?;
        self.key_store
            .rebuild_dashboard_request_rollup_buckets()
            .await?;
        self.key_store
            .rebuild_account_usage_rollup_buckets_v1()
            .await?;
        Ok(())
    }
}
