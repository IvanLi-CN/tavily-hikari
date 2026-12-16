/// One warm slot covers one canonical logical stage with bounded micro-transactions.
/// The Groups state machine commits one checkpoint per slice, so the slot driver
/// keeps stepping it until the budget is spent or the build publishes.
const ADMIN_ALERTS_GROUPS_BUILD_SLOT_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(2);

/// One canonical Groups warm slot result.
pub struct AdminAlertsCanonicalGroupsSlot {
    pub groups: PaginatedAlertGroups,
    pub build_generation: i64,
    pub source_fence: (i64, i64),
    /// The slot served the published snapshot because the projection wrote no row
    /// after that snapshot was built, so the slot staged and wrote nothing.
    pub source_fence_current: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlertProjectionSchedulerStep {
    pub dashboard_dirty: bool,
    pub canonical_alerts_dirty: bool,
    pub idle: bool,
    refresh_dashboard_summary: bool,
}

fn classify_dashboard_alert_projection_scheduler_step(
    outcome: AlertProjectionSliceOutcome,
) -> AlertProjectionSchedulerStep {
    match outcome {
        AlertProjectionSliceOutcome::Advanced {
            dashboard_dirty,
            complete,
            ..
        } => AlertProjectionSchedulerStep {
            dashboard_dirty,
            canonical_alerts_dirty: true,
            idle: false,
            refresh_dashboard_summary: dashboard_dirty || complete,
        },
        AlertProjectionSliceOutcome::Idle => AlertProjectionSchedulerStep {
            dashboard_dirty: false,
            canonical_alerts_dirty: false,
            idle: true,
            refresh_dashboard_summary: true,
        },
        AlertProjectionSliceOutcome::Deferred { .. } => AlertProjectionSchedulerStep {
            dashboard_dirty: false,
            canonical_alerts_dirty: false,
            idle: false,
            refresh_dashboard_summary: false,
        },
    }
}

impl TavilyProxy {
    #[doc(hidden)]
    pub fn admin_privacy_status_refresh_defer_reason(&self) -> Option<&'static str> {
        self.key_store.get()?.admin_privacy_read_refresh_defer_reason()
    }

    pub fn admit_admin_privacy_status(&self) -> AdmissionOutcome {
        // Compatibility surface only: privacy status owns its bounded read
        // session and must never re-enter maintenance-bulk admission.
        AdmissionOutcome::Admitted(MaintenanceAdmission {
            _kind: MaintenanceAdmissionKind::DetachedRead,
        })
    }

    #[doc(hidden)]
    pub fn admin_alert_read_defer_reason(&self) -> Option<&'static str> {
        None
    }

    #[doc(hidden)]
    pub fn admin_alerts_cache_warm_defer_reason(&self) -> Option<&'static str> {
        self.key_store.get()?.admin_alerts_cache_warm_defer_reason()
    }

    #[doc(hidden)]
    pub fn admin_alerts_cache_warm_pressure_reason(&self) -> Option<&'static str> {
        self.key_store
            .get()?
            .admin_alerts_cache_warm_pressure_reason()
    }

    #[doc(hidden)]
    pub fn set_admin_alerts_cache_warm_liveness(&self, enabled: bool) {
        if let Some(store) = self.key_store.get() {
            store.set_admin_alerts_cache_warm_liveness(enabled);
        }
    }

    #[doc(hidden)]
    pub fn begin_admin_alerts_cache_warm_liveness_stage(&self) {
        if let Some(store) = self.key_store.get() {
            store.begin_admin_alerts_cache_warm_liveness_stage();
        }
    }

    #[doc(hidden)]
    pub fn finish_admin_alerts_cache_warm_liveness_stage(&self) {
        if let Some(store) = self.key_store.get() {
            store.finish_admin_alerts_cache_warm_liveness_stage();
        }
    }

    #[doc(hidden)]
    pub async fn admin_alerts_canonical_warm_projection_fence(
        &self,
    ) -> Result<(i64, i64), ProxyError> {
        self.store()?
            .admin_alerts_canonical_warm_projection_fence()
            .await
    }

    #[doc(hidden)]
    pub async fn reclaim_admin_alert_canonical_groups_generations(
        &self,
    ) -> Result<bool, ProxyError> {
        self.store()?
            .reclaim_admin_alert_canonical_groups_generations()
            .await
    }

    #[doc(hidden)]
    pub async fn prewarm_admin_alerts_cache_capacity(&self) -> Result<(), ProxyError> {
        // Capacity prewarm only exists for the SQLite connection pool; a
        // PostgreSQL deployment has nothing to warm.
        Ok(())
    }

    #[doc(hidden)]
    pub fn record_admin_alerts_warm_slice(&self) {
        if let Some(store) = self.key_store.get() {
            store.record_admin_alerts_warm_slice();
        }
    }

    #[doc(hidden)]
    pub fn record_admin_alerts_warm_publish(&self) {
        if let Some(store) = self.key_store.get() {
            store.record_admin_alerts_warm_publish();
        }
    }

    #[doc(hidden)]
    pub fn record_admin_alerts_warm_generation_discard(&self) {
        if let Some(store) = self.key_store.get() {
            store.record_admin_alerts_warm_generation_discard();
        }
    }

    #[doc(hidden)]
    pub fn record_admin_alerts_warm_defer(&self) {
        if let Some(store) = self.key_store.get() {
            store.record_admin_alerts_warm_defer();
        }
    }

    #[doc(hidden)]
    pub fn record_admin_alerts_warm_cold_miss(&self) {
        if let Some(store) = self.key_store.get() {
            store.record_admin_alerts_warm_cold_miss();
        }
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn force_next_admin_alert_read_deadline_for_test(&self) {
        // PostgreSQL reads are bounded by their own statement timeouts.
    }

    async fn advance_dashboard_alert_projection_slice_outcome(
        &self,
    ) -> Result<AlertProjectionSliceOutcome, ProxyError> {
        self.store()?.advance_alert_projection_slice().await
    }

    pub async fn advance_dashboard_alert_projection_scheduler_step(
        &self,
    ) -> Result<(bool, bool), ProxyError> {
        let step = self
            .advance_dashboard_alert_projection_scheduler_step_with_alerts()
            .await?;
        Ok((step.dashboard_dirty, step.idle))
    }

    pub async fn advance_dashboard_alert_projection_scheduler_step_with_alerts(
        &self,
    ) -> Result<AlertProjectionSchedulerStep, ProxyError> {
        let step = classify_dashboard_alert_projection_scheduler_step(
            self.advance_dashboard_alert_projection_slice_outcome().await?,
        );
        if step.refresh_dashboard_summary {
            self.store()?
                .refresh_dashboard_alert_projection_summary()
                .await?;
        }
        Ok(step)
    }

    pub async fn refresh_dashboard_alert_projection_observation(&self) -> Result<bool, ProxyError> {
        self.store()?.refresh_alert_projection_observation().await
    }

    pub async fn advance_dashboard_alert_projection_slice(&self) -> Result<bool, ProxyError> {
        let outcome = self.advance_dashboard_alert_projection_slice_outcome().await?;
        let (dashboard_dirty, complete) = match outcome {
            AlertProjectionSliceOutcome::Advanced {
                dashboard_dirty: true,
                complete,
                ..
            } => (true, complete),
            AlertProjectionSliceOutcome::Advanced { complete, .. } => (false, complete),
            AlertProjectionSliceOutcome::Idle => (false, true),
            AlertProjectionSliceOutcome::Deferred { .. } => (false, false),
        };
        if dashboard_dirty || complete {
            self.store()?
                .refresh_dashboard_alert_projection_summary()
                .await?;
        }
        Ok(dashboard_dirty)
    }

    #[allow(dead_code)]
    pub(crate) async fn dashboard_alert_projection_status(
        &self,
    ) -> Result<AlertProjectionStatus, ProxyError> {
        self.store()?.alert_projection_status().await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn alert_events_page(
        &self,
        alert_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        user_id: Option<&str>,
        token_id: Option<&str>,
        key_id: Option<&str>,
        request_kinds: &[String],
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertEvents, ProxyError> {
        self.store()?
            .fetch_alert_events_page(
                alert_type,
                since,
                until,
                user_id,
                token_id,
                key_id,
                request_kinds,
                page,
                per_page,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn admin_alert_events_page(
        &self,
        alert_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        user_id: Option<&str>,
        token_id: Option<&str>,
        key_id: Option<&str>,
        request_kinds: &[String],
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertEvents, ProxyError> {
        self.store()?
            .fetch_admin_alert_events_page(
            alert_type,
            since,
            until,
            user_id,
            token_id,
            key_id,
            request_kinds,
            page,
            per_page,
        )
        .await
    }

    #[doc(hidden)]
    pub async fn admin_alert_events_page_for_cache_warm(
        &self,
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertEvents, ProxyError> {
        self.store()?
            .fetch_admin_alert_events_page(
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                page,
                per_page,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn alert_groups_page(
        &self,
        alert_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        user_id: Option<&str>,
        token_id: Option<&str>,
        key_id: Option<&str>,
        request_kinds: &[String],
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertGroups, ProxyError> {
        self.store()?
            .fetch_alert_groups_page(
                alert_type,
                since,
                until,
                user_id,
                token_id,
                key_id,
                request_kinds,
                page,
                per_page,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn admin_alert_groups_page(
        &self,
        alert_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        user_id: Option<&str>,
        token_id: Option<&str>,
        key_id: Option<&str>,
        request_kinds: &[String],
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertGroups, ProxyError> {
        self.store()?
            .fetch_admin_alert_groups_page(
            alert_type,
            since,
            until,
            user_id,
            token_id,
            key_id,
            request_kinds,
            page,
            per_page,
        )
        .await
    }

    #[doc(hidden)]
    pub async fn admin_alert_events_page_for_canonical_snapshot(
        &self,
        build_generation: i64,
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertEvents, ProxyError> {
        self.store()?
            .fetch_admin_alert_events_page_for_canonical_snapshot(build_generation, page, per_page)
            .await
    }

    #[doc(hidden)]
    pub async fn admin_alert_groups_page_for_cache_warm(
        &self,
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertGroups, ProxyError> {
        self.store()?
            .fetch_admin_alert_groups_page_for_operation(
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                page,
                per_page,
                crate::store::DbOperation::AdminAlertsCacheWarm,
            )
        .await
    }

    #[doc(hidden)]
    pub async fn admin_default_projected_alert_events_page_for_canonical_warm(
        &self,
    ) -> Result<PaginatedAlertEvents, ProxyError> {
        self.store()?.fetch_default_projected_alert_events_page().await
    }

    #[doc(hidden)]
    pub async fn admin_alert_canonical_groups_page_for_warm_with_resume(
        &self,
        resume_active: bool,
    ) -> Result<AdminAlertsCanonicalGroupsSlot, ProxyError> {
        self.advance_admin_alert_canonical_groups_build_for_slot_with_resume(
            ADMIN_ALERTS_GROUPS_BUILD_SLOT_BUDGET,
            resume_active,
        )
        .await
    }

    /// Drives the canonical Groups build for one warm slot.
    ///
    /// Each store call persists one bounded checkpoint and returns a typed defer
    /// while the build is staged. Re-driving it here keeps one logical stage inside
    /// one slot instead of spending a liveness wait per micro-transaction.
    #[doc(hidden)]
    pub async fn advance_admin_alert_canonical_groups_build_for_slot(
        &self,
        budget: std::time::Duration,
    ) -> Result<AdminAlertsCanonicalGroupsSlot, ProxyError> {
        self.advance_admin_alert_canonical_groups_build_for_slot_with_resume(budget, false)
            .await
    }

    #[doc(hidden)]
    pub async fn advance_admin_alert_canonical_groups_build_for_slot_with_resume(
        &self,
        budget: std::time::Duration,
        mut resume_active: bool,
    ) -> Result<AdminAlertsCanonicalGroupsSlot, ProxyError> {
        let deadline = std::time::Instant::now() + budget;
        loop {
            let result = self
                .store()?
                .admin_alert_canonical_groups_page_for_warm_with_resume(resume_active)
                .await;
            let in_progress = matches!(
                &result,
                Err(ProxyError::Deferred { reason, .. }) if reason == "groups_build_in_progress"
            );
            if in_progress {
                // The store just staged or advanced a build; later iterations in
                // this slot must deliver its model even if the fence moved.
                resume_active = true;
            }
            if !in_progress || std::time::Instant::now() >= deadline {
                return result.map(|(groups, snapshot, source_fence_current)| {
                    AdminAlertsCanonicalGroupsSlot {
                        groups,
                        build_generation: snapshot.build_generation,
                        source_fence: snapshot.source_fence,
                        source_fence_current,
                    }
                });
            }
        }
    }

    pub async fn alert_catalog(&self) -> Result<AlertCatalog, ProxyError> {
        self.store()?.fetch_alert_catalog().await
    }

    pub async fn admin_alert_catalog(&self) -> Result<AlertCatalog, ProxyError> {
        self.store()?.fetch_admin_alert_catalog().await
    }

    #[doc(hidden)]
    pub async fn admin_alert_catalog_for_cache_warm(
        &self,
    ) -> Result<AlertCatalog, ProxyError> {
        self.store()?
            .fetch_admin_alert_catalog_for_operation(
                crate::store::DbOperation::AdminAlertsCacheWarm,
            )
        .await
    }

    #[doc(hidden)]
    pub async fn admin_alert_catalog_for_canonical_snapshot(
        &self,
        build_generation: i64,
    ) -> Result<AlertCatalog, ProxyError> {
        self.store()?
            .fetch_admin_alert_catalog_for_canonical_snapshot(build_generation)
            .await
    }

    pub async fn recent_alerts_summary(
        &self,
        window_hours: i64,
    ) -> Result<RecentAlertsSummary, ProxyError> {
        self.store()?
            .fetch_projected_recent_alerts_summary(window_hours)
            .await
    }
}

#[cfg(test)]
mod scheduler_step_tests {
    use super::classify_dashboard_alert_projection_scheduler_step;
    use crate::store::AlertProjectionSliceOutcome;

    #[test]
    fn history_only_projection_advance_marks_canonical_alerts_dirty() {
        let step = classify_dashboard_alert_projection_scheduler_step(
            AlertProjectionSliceOutcome::Advanced {
                rows: 1,
                complete: false,
                dashboard_dirty: false,
            },
        );

        assert!(step.canonical_alerts_dirty);
        assert!(!step.dashboard_dirty);
        assert!(!step.refresh_dashboard_summary);
    }
}
