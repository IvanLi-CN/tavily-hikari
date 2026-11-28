impl KeyStore {
    async fn process_dashboard_rollup_integrity_work_item(
        &self,
        item: DashboardRollupIntegrityWorkItem,
        now: i64,
        deadline: Option<tokio::time::Instant>,
        recovery_target: bool,
        claimed_probe_day_start: Option<i64>,
    ) -> Result<DashboardRollupIntegritySlice, ProxyError> {
    self.process_dashboard_rollup_integrity_work_item_pg(item, now, deadline, recovery_target, claimed_probe_day_start).await
    }

    async fn begin_dashboard_integrity_read(
        &self,
        read_budget: Duration,
    ) -> Result<SqliteReadSnapshot, ProxyError> {
        let mut snapshot = self.sqlite_runtime()?.begin_read_snapshot(SqliteOperation::DashboardIntegrityWrite)
            .await?;
        if let Err(error) = snapshot
            .arm_cooperative_run_budget_with_cadence(read_budget, 1_000)
            .await
        {
            let close = snapshot.close_after_query(Some(&error)).await;
            return Err(close.err().unwrap_or(error));
        }
        Ok(snapshot)
    }

    fn dashboard_integrity_read_deferred() -> ProxyError {
        ProxyError::Deferred {
            operation: "dashboard_integrity",
            reason: "read_budget".to_string(),
        }
    }

    async fn process_dashboard_rollup_integrity_work_item_inner(
        &self,
        mut item: DashboardRollupIntegrityWorkItem,
        now: i64,
        deadline: Option<tokio::time::Instant>,
        recovery_target: bool,
        claimed_probe_day_start: Option<i64>,
    ) -> Result<DashboardRollupIntegritySlice, ProxyError> {
    self.process_dashboard_rollup_integrity_work_item_inner_pg(item, now, deadline, recovery_target, claimed_probe_day_start).await
    }

    async fn dashboard_rollup_integrity_source_changed_since_fence(
        &self,
        item: &DashboardRollupIntegrityWorkItem,
    ) -> Result<bool, ProxyError> {
    self.dashboard_rollup_integrity_source_changed_since_fence_pg(item).await
    }

    async fn restart_dashboard_rollup_integrity_work_item(
        &self,
        item: &DashboardRollupIntegrityWorkItem,
        now: i64,
        recovery_target: bool,
    ) -> Result<(), ProxyError> {
    self.restart_dashboard_rollup_integrity_work_item_pg(item, now, recovery_target).await
    }

    async fn dashboard_rollup_integrity_work_delay(
        &self,
        range_start: i64,
    ) -> Result<i64, ProxyError> {
    self.dashboard_rollup_integrity_work_delay_pg(range_start).await
    }

    async fn persist_dashboard_rollup_integrity_work_item(
        &self,
        item: &DashboardRollupIntegrityWorkItem,
        now: i64,
    ) -> Result<(), ProxyError> {
    self.persist_dashboard_rollup_integrity_work_item_pg(item, now).await
    }

    async fn load_dashboard_rollup_counts(
        &self,
        range_start: i64,
        range_end: i64,
    ) -> Result<BTreeMap<i64, DashboardRequestRollupCounts>, ProxyError> {
    self.load_dashboard_rollup_counts_pg(range_start, range_end).await
    }

    async fn load_dashboard_rollup_gc_deleted_source_counts(
        &self,
        range_start: i64,
        range_end: i64,
        read_budget: Duration,
    ) -> Result<BTreeMap<i64, DashboardRequestRollupCounts>, ProxyError> {
    self.load_dashboard_rollup_gc_deleted_source_counts_pg(range_start, range_end, read_budget).await
    }

    async fn dashboard_rollup_gc_deleted_source_baseline_missing(
        &self,
        day_start: i64,
        day_end: i64,
        read_budget: Duration,
    ) -> Result<bool, ProxyError> {
    self.dashboard_rollup_gc_deleted_source_baseline_missing_pg(day_start, day_end, read_budget).await
    }

    fn dashboard_rollup_counts_from_row(
        row: &sqlx::sqlite::SqliteRow,
    ) -> Result<DashboardRequestRollupCounts, sqlx::Error> {
        Ok(DashboardRequestRollupCounts {
            total_requests: row.try_get("total_requests")?,
            success_count: row.try_get("success_count")?,
            error_count: row.try_get("error_count")?,
            quota_exhausted_count: row.try_get("quota_exhausted_count")?,
            valuable_success_count: row.try_get("valuable_success_count")?,
            valuable_failure_count: row.try_get("valuable_failure_count")?,
            valuable_failure_429_count: row.try_get("valuable_failure_429_count")?,
            other_success_count: row.try_get("other_success_count")?,
            other_failure_count: row.try_get("other_failure_count")?,
            unknown_count: row.try_get("unknown_count")?,
            mcp_non_billable: row.try_get("mcp_non_billable")?,
            mcp_billable: row.try_get("mcp_billable")?,
            api_non_billable: row.try_get("api_non_billable")?,
            api_billable: row.try_get("api_billable")?,
            local_estimated_credits: row.try_get("local_estimated_credits")?,
        })
    }

    async fn record_dashboard_rollup_integrity_gap(
        &self,
        item: &DashboardRollupIntegrityWorkItem,
        now: i64,
    ) -> Result<(), ProxyError> {
    self.record_dashboard_rollup_integrity_gap_pg(item, now).await
    }

    async fn clear_dashboard_rollup_integrity_gap(&self, range_start: i64) -> Result<(), ProxyError> {
    self.clear_dashboard_rollup_integrity_gap_pg(range_start).await
    }

    async fn replace_dashboard_rollup_minutes(
        &self,
        item: &DashboardRollupIntegrityWorkItem,
        now: i64,
    ) -> Result<bool, ProxyError> {
    self.replace_dashboard_rollup_minutes_pg(item, now).await
    }

    async fn insert_dashboard_rollup_bucket_exact(
        conn: &mut sqlx::SqliteConnection,
        bucket_start: i64,
        bucket_secs: i64,
        counts: DashboardRequestRollupCounts,
        updated_at: i64,
    ) -> Result<(), ProxyError> {
        if counts == DashboardRequestRollupCounts::default() {
            return Ok(());
        }
        sqlx::query(
            r#"
            INSERT INTO dashboard_request_rollup_buckets (
                bucket_start, bucket_secs, total_requests, success_count, error_count,
                quota_exhausted_count, valuable_success_count, valuable_failure_count,
                valuable_failure_429_count, other_success_count, other_failure_count,
                unknown_count, mcp_non_billable, mcp_billable, api_non_billable, api_billable,
                local_estimated_credits, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(bucket_start)
        .bind(bucket_secs)
        .bind(counts.total_requests)
        .bind(counts.success_count)
        .bind(counts.error_count)
        .bind(counts.quota_exhausted_count)
        .bind(counts.valuable_success_count)
        .bind(counts.valuable_failure_count)
        .bind(counts.valuable_failure_429_count)
        .bind(counts.other_success_count)
        .bind(counts.other_failure_count)
        .bind(counts.unknown_count)
        .bind(counts.mcp_non_billable)
        .bind(counts.mcp_billable)
        .bind(counts.api_non_billable)
        .bind(counts.api_billable)
        .bind(counts.local_estimated_credits)
        .bind(updated_at)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn begin_dashboard_rollup_integrity_short_write(
        &self,
    ) -> Result<SqliteImmediateTransaction, ProxyError> {
        let mut transaction = self.sqlite_runtime()?.begin_immediate(SqliteOperation::DashboardIntegrityWrite)
            .await?;
        transaction.make_cancel_safe_on_drop();
        Ok(transaction)
    }

    async fn finish_dashboard_rollup_integrity_short_write(
        &self,
        conn: &mut SqliteImmediateTransaction,
        write_result: Result<(), ProxyError>,
    ) -> Result<(), ProxyError> {
        conn.finish_in_place(write_result).await
    }

    async fn finish_dashboard_rollup_integrity_work_item(
        &self,
        item: &DashboardRollupIntegrityWorkItem,
        now: i64,
    ) -> Result<(), ProxyError> {
    self.finish_dashboard_rollup_integrity_work_item_pg(item, now).await
    }

    async fn maybe_seal_dashboard_rollup_day(
        &self,
        day_start: i64,
        now: i64,
    ) -> Result<(), ProxyError> {
    self.maybe_seal_dashboard_rollup_day_pg(day_start, now).await
    }

    async fn refresh_dashboard_rollup_daily_seal_after_repair(
        &self,
        day_start: i64,
        now: i64,
    ) -> Result<(), ProxyError> {
    self.refresh_dashboard_rollup_daily_seal_after_repair_pg(day_start, now).await
    }

    async fn enqueue_dashboard_rollup_integrity_day_reaudit(
        &self,
        day_start: i64,
        now: i64,
        gc_blocking: bool,
    ) -> Result<(), ProxyError> {
    self.enqueue_dashboard_rollup_integrity_day_reaudit_pg(day_start, now, gc_blocking).await
    }

    async fn enqueue_dashboard_rollup_integrity_day_reaudit_with_source_fence(
        &self,
        day_start: i64,
        now: i64,
        gc_blocking: bool,
        source_fence: Option<i64>,
    ) -> Result<(), ProxyError> {
    self.enqueue_dashboard_rollup_integrity_day_reaudit_with_source_fence_pg(day_start, now, gc_blocking, source_fence).await
    }

    async fn complete_dashboard_rollup_integrity_day_reaudit_if_ready(
        &self,
        day_start: i64,
        now: i64,
    ) -> Result<bool, ProxyError> {
    self.complete_dashboard_rollup_integrity_day_reaudit_if_ready_pg(day_start, now).await
    }

    async fn seal_dashboard_rollup_day(&self, day_start: i64, now: i64) -> Result<(), ProxyError> {
    self.seal_dashboard_rollup_day_pg(day_start, now).await
    }

    async fn verify_next_dashboard_rollup_daily_seal(&self, now: i64) -> Result<(), ProxyError> {
    self.verify_next_dashboard_rollup_daily_seal_pg(now).await
    }

    async fn dashboard_rollup_integrity_seal_verification_due(
        &self,
        now: i64,
    ) -> Result<bool, ProxyError> {
    self.dashboard_rollup_integrity_seal_verification_due_pg(now).await
    }

    async fn mark_dashboard_rollup_integrity_seal_attempt(
        &self,
        now: i64,
    ) -> Result<(), ProxyError> {
    self.mark_dashboard_rollup_integrity_seal_attempt_pg(now).await
    }

    async fn load_dashboard_rollup_bucket(
        &self,
        bucket_start: i64,
        bucket_secs: i64,
    ) -> Result<DashboardRequestRollupCounts, ProxyError> {
    self.load_dashboard_rollup_bucket_pg(bucket_start, bucket_secs).await
    }

    async fn mark_dashboard_rollup_integrity_success(
        &self,
        now: i64,
        next_delay_secs: i64,
    ) -> Result<(), ProxyError> {
    self.mark_dashboard_rollup_integrity_success_pg(now, next_delay_secs).await
    }

    pub(crate) async fn mark_dashboard_rollup_integrity_failure(
        &self,
        err: &ProxyError,
        next_attempt_at: i64,
    ) -> Result<(), ProxyError> {
    self.mark_dashboard_rollup_integrity_failure_pg(err, next_attempt_at).await
    }

    async fn dashboard_rollup_integrity_request_log_gc_decision_for_day_inner(
        &self,
        threshold: i64,
        target_day: Option<(i64, i64)>,
        outer_deadline: Option<tokio::time::Instant>,
    ) -> Result<DashboardRollupRequestLogGcDecision, ProxyError> {
    self.dashboard_rollup_integrity_request_log_gc_decision_for_day_inner_pg(threshold, target_day, outer_deadline).await
    }
}
