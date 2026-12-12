// Bounded retention for `core.scheduled_jobs`.
//
// The job log only ever grew: every enqueue inserts a row and nothing removed the finished
// ones. At roughly 1k rows/hour the table and its indexes carry the write amplification of a
// permanent history, and autovacuum has to reclaim an ever larger dead-tuple backlog.
//
// This pass deletes *terminal* rows only. `queued` and `running` rows are the live queue and
// are never candidates; neither is a `running` row that can still be reclaimed back to
// `queued` by `recover_stale_scheduled_jobs`, which is why the deletion requires
// `finished_at IS NOT NULL` as well as a status outside the active set.
//
// Each batch is one `DELETE ... WHERE id IN (SELECT ... LIMIT n)`, so it runs under a
// statement-level time bound and touches at most `batch_size` rows, on its own snapshot. The
// predicate matches `idx_scheduled_jobs_retention` (`status, finished_at`) exactly, so the
// candidate subquery is an index range read bounded by the retention threshold and never
// visits the retained queue. The callers bound the number of batches and the wall-clock time
// per run and re-enqueue a continuation while work remains.

/// Terminal statuses eligible for retention deletion. `queued`/`running` are the live queue and
/// the stale reaper's recovery candidates, never retention candidates.
pub(crate) const SCHEDULED_JOB_RETENTION_TERMINAL_STATUSES: [&str; 5] =
    ["success", "error", "failed", "abandoned", "stale"];
/// Batches to run per pass; the caller's deadline bounds the pass first.
const SCHEDULED_JOB_RETENTION_MAX_BATCHES: i64 = 10;
/// Wall-clock budget for one pass before the remainder is handed to a continuation job.
const SCHEDULED_JOB_RETENTION_MAX_RUNTIME_SECS: u64 = 30;
/// Rows per transaction. Keeps each group commit short on the primary.
const SCHEDULED_JOB_RETENTION_BATCH_SIZE: i64 = 500;

#[derive(Debug, Clone, Copy)]
pub struct ScheduledJobRetentionOptions {
    pub batch_size: i64,
    pub max_batches: i64,
    pub max_runtime_secs: u64,
}

impl Default for ScheduledJobRetentionOptions {
    fn default() -> Self {
        Self {
            batch_size: SCHEDULED_JOB_RETENTION_BATCH_SIZE,
            max_batches: SCHEDULED_JOB_RETENTION_MAX_BATCHES,
            max_runtime_secs: SCHEDULED_JOB_RETENTION_MAX_RUNTIME_SECS,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledJobRetentionReport {
    pub retention_days: i64,
    /// Seconds; rows with `finished_at < threshold` are eligible.
    pub threshold: i64,
    pub batch_size: i64,
    pub max_batches: i64,
    pub deleted_rows: i64,
    pub batches: i64,
    /// `false` when the deadline or batch budget ran out with candidates still eligible.
    pub completed: bool,
    pub elapsed_ms: u128,
}

const SCHEDULED_JOB_OLD_ROW_PROBE_SQL: &str = "SELECT 1::bigint FROM core.scheduled_jobs WHERE status = $1 AND finished_at < $2 ORDER BY finished_at ASC, id ASC LIMIT 1";

const SCHEDULED_JOB_DELETE_BATCH_SQL: &str = r#"
    DELETE FROM core.scheduled_jobs
    WHERE id IN (
        SELECT id
        FROM core.scheduled_jobs
        WHERE status = $1
          AND finished_at IS NOT NULL
          AND finished_at < $2
        ORDER BY finished_at ASC, id ASC
        LIMIT $3
    )
"#;

impl KeyStore {
    pub(crate) async fn effective_scheduled_job_retention_days(
        &self,
    ) -> Result<i64, ProxyError> {
        if let Some(value) = self
            .get_meta_i64(META_KEY_SCHEDULED_JOB_RETENTION_DAYS_V1)
            .await?
            .and_then(normalize_scheduled_job_retention_days)
        {
            return Ok(value);
        }
        effective_scheduled_job_retention_days()
    }

    /// Deletes terminal rows finished before `now - retention_days` in bounded batches.
    pub(crate) async fn delete_old_scheduled_jobs_bounded(
        &self,
        now: i64,
        options: ScheduledJobRetentionOptions,
    ) -> Result<ScheduledJobRetentionReport, ProxyError> {
        let retention_days = self.effective_scheduled_job_retention_days().await?;
        let threshold = now.saturating_sub(retention_days.saturating_mul(24 * 60 * 60));
        let batch_size = options.batch_size.max(1);
        let max_batches = options.max_batches.max(1);
        let deadline = self
            .backend_time
            .deadline_after(Duration::from_secs(options.max_runtime_secs));
        let started = self.backend_time.instant_now();
        let mut deleted_rows = 0_i64;
        let mut batches = 0_i64;
        let mut completed = false;
        while batches < max_batches {
            if self.backend_time.instant_now() >= deadline {
                break;
            }
            let deleted = self
                .delete_old_scheduled_jobs_batch(threshold, batch_size)
                .await?;
            batches += 1;
            deleted_rows += deleted;
            if deleted < batch_size {
                completed = true;
                break;
            }
        }
        if !completed && batches < max_batches {
            // The deadline ended the pass; a remaining candidate means work is left over.
            completed = !self.has_old_scheduled_jobs(threshold).await?;
        }
        Ok(ScheduledJobRetentionReport {
            retention_days,
            threshold,
            batch_size,
            max_batches,
            deleted_rows,
            batches,
            completed,
            elapsed_ms: self.backend_time.instant_now().duration_since(started).as_millis(),
        })
    }

    async fn delete_old_scheduled_jobs_batch(
        &self,
        threshold: i64,
        batch_size: i64,
    ) -> Result<i64, ProxyError> {
        let mut deleted = 0_i64;
        for status in SCHEDULED_JOB_RETENTION_TERMINAL_STATUSES {
            let result = sqlx::query(SCHEDULED_JOB_DELETE_BATCH_SQL)
                .bind(status)
                .bind(threshold)
                .bind(batch_size - deleted)
                .execute(self.pg()?)
                .await?;
            deleted += result.rows_affected() as i64;
            if deleted >= batch_size {
                break;
            }
        }
        Ok(deleted)
    }

    async fn has_old_scheduled_jobs(&self, threshold: i64) -> Result<bool, ProxyError> {
        let pool = self.pg()?;
        for status in SCHEDULED_JOB_RETENTION_TERMINAL_STATUSES {
            let found: Option<i64> = sqlx::query_scalar(SCHEDULED_JOB_OLD_ROW_PROBE_SQL)
                .bind(status)
                .bind(threshold)
                .fetch_optional(pool)
                .await?;
            if found.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
