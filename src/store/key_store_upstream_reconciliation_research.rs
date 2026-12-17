use crate::ResearchDrainDeferReason;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpstreamReconciliationResearchCursor {
    pub(crate) next_poll_at: i64,
    pub(crate) key_id: String,
    pub(crate) request_id: String,
}

#[derive(Debug)]
pub(crate) struct UpstreamReconciliationResearchCandidatePage {
    pub(crate) candidates: Vec<crate::models::UpstreamReconciliationResearchCandidate>,
    pub(crate) cooled_due_count: i64,
    pub(crate) earliest_cooldown_until: Option<i64>,
    pub(crate) start_cursor: UpstreamReconciliationResearchCursor,
    pub(crate) candidate_cursors:
        std::collections::HashMap<String, UpstreamReconciliationResearchCursor>,
    pub(crate) next_cursor: Option<UpstreamReconciliationResearchCursor>,
    pub(crate) wrapped: bool,
}

impl UpstreamReconciliationResearchCandidatePage {
    pub(crate) fn empty() -> Self {
        Self {
            candidates: Vec::new(),
            cooled_due_count: 0,
            earliest_cooldown_until: None,
            start_cursor: UpstreamReconciliationResearchCursor {
                next_poll_at: -1,
                key_id: String::new(),
                request_id: String::new(),
            },
            candidate_cursors: std::collections::HashMap::new(),
            next_cursor: None,
            wrapped: false,
        }
    }
}

pub(crate) enum UpstreamReconciliationResearchDrainPoll<'a> {
    Terminal,
    Unavailable {
        error_kind: &'a str,
    },
    Pending {
        next_poll_at: i64,
        outcome: &'a str,
        error_kind: Option<&'a str>,
    },
}

pub(crate) struct UpstreamReconciliationResearchDrainCommit<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) expected_cursor: &'a UpstreamReconciliationResearchCursor,
    pub(crate) accepted_cursor: &'a UpstreamReconciliationResearchCursor,
    pub(crate) wrapped: bool,
    pub(crate) poll: UpstreamReconciliationResearchDrainPoll<'a>,
    pub(crate) key_backoff: Option<ApiKeyTransientBackoffArm<'a>>,
    pub(crate) clear_key_backoff_scope: Option<&'a str>,
    pub(crate) job_id: i64,
    pub(crate) claim_generation: i64,
}

/// The drain publishes observations only after its durable state and scheduler handoff commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResearchDrainCommitReceipt {
    Accepted { next_at: i64 },
    Deferred { retry_at: i64 },
    StaleClaim,
}

impl KeyStore {
    pub(crate) async fn mark_upstream_reconciliation_research_unavailable(
        &self,
        request_id: &str,
        error_kind: &str,
    ) -> Result<(), ProxyError> {
        let now = self.backend_time.now_ts();
        let mut tx = self.begin_pg_write().await?;
        sqlx::query(
            r#"
            UPDATE core.upstream_reconciliation_research
            SET last_polled_at = $1, next_poll_at = 0,
                poll_attempt_count = poll_attempt_count + 1,
                poll_resolution = 'unavailable', last_poll_outcome = 'unavailable',
                last_poll_error_kind = $2, updated_at = $3
            WHERE request_id = $4 AND terminal_at IS NULL
            "#,
        )
        .bind(now)
        .bind(error_kind)
        .bind(now)
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await.map_err(ProxyError::Database)?;
        Ok(())
    }

    pub(crate) async fn next_upstream_reconciliation_research_candidates(
        &self,
        limit: i64,
    ) -> Result<UpstreamReconciliationResearchCandidatePage, ProxyError> {
        self.next_upstream_reconciliation_research_candidates_pg(limit)
            .await
    }

    /// Close pollable Research rows whose settlement window has already elapsed.
    ///
    /// Settlement stops waiting for Research at `period_end + 24h`, so a row past that
    /// boundary can no longer change any outcome. Expiring it keeps the due index limited to
    /// the current window without spending an upstream request per historical row.
    /// `terminal_at` stays unset, matching `unavailable`: the row remains visible to the
    /// additive diagnostics but never re-enters the pollable page.
    pub(crate) async fn expire_upstream_reconciliation_research_past_window(
        &self,
        limit: i64,
    ) -> Result<u64, ProxyError> {
        let now = self.backend_time.now_ts();
        let mut tx = self.begin_pg_write().await?;
        let expired = sqlx::query(
            r#"
            WITH expired AS (
                SELECT r.request_id
                  FROM core.upstream_reconciliation_research r
                 WHERE r.terminal_at IS NULL
                   AND r.poll_resolution = 'pollable'
                   AND EXISTS (
                       SELECT 1
                         FROM core.upstream_reconciliation_usage u
                        WHERE u.token_id = r.token_id
                          AND u.period_code = r.period_code
                          AND u.period_end + 86400 <= $1
                   )
                 ORDER BY r.next_poll_at, r.key_id, r.request_id
                 LIMIT $2
            )
            UPDATE core.upstream_reconciliation_research r
               SET poll_resolution = 'expired',
                   last_poll_outcome = 'expired',
                   last_poll_error_kind = NULL,
                   next_poll_at = 0,
                   updated_at = $1
              FROM expired e
             WHERE r.request_id = e.request_id
               AND r.terminal_at IS NULL
               AND r.poll_resolution = 'pollable'
            "#,
        )
        .bind(now)
        .bind(limit)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await.map_err(ProxyError::Database)?;
        Ok(expired)
    }

    pub(crate) async fn commit_upstream_reconciliation_research_drain(
        &self,
        commit: UpstreamReconciliationResearchDrainCommit<'_>,
    ) -> Result<ResearchDrainCommitReceipt, ProxyError> {
        let now = self.backend_time.now_ts();
        let mut transaction = self.begin_pg_write().await?;
        let claimed_job = Some((commit.job_id, commit.claim_generation));
        if !Self::reconciliation_claim_is_current_locked_pg(&mut transaction, claimed_job).await? {
            transaction.rollback().await?;
            return Ok(ResearchDrainCommitReceipt::StaleClaim);
        }
        let cursor_matches: i64 = sqlx::query_scalar(
            "SELECT CASE WHEN EXISTS(SELECT 1 FROM core.upstream_reconciliation_research_scan_state \
             WHERE id = 'local' AND cursor_next_poll_at = $1 AND cursor_key_id = $2 \
             AND cursor_request_id = $3) THEN 1 ELSE 0 END::bigint",
        )
        .bind(commit.expected_cursor.next_poll_at)
        .bind(&commit.expected_cursor.key_id)
        .bind(&commit.expected_cursor.request_id)
        .fetch_one(&mut *transaction)
        .await?;
        if cursor_matches == 0 {
            Self::finish_research_drain_claim_locked(
                &mut transaction,
                commit.job_id,
                commit.claim_generation,
                ResearchDrainDeferReason::ControlDefer.scheduled_job_message(),
                now.saturating_add(30),
                now,
            )
            .await?;
            transaction.commit().await?;
            return Ok(ResearchDrainCommitReceipt::Deferred {
                retry_at: now.saturating_add(30),
            });
        }

        let changed = match commit.poll {
            UpstreamReconciliationResearchDrainPoll::Terminal => {
                let changed = sqlx::query(
                    "UPDATE core.upstream_reconciliation_research SET terminal_at = $1, \
                     last_polled_at = $2, next_poll_at = 0, \
                     poll_attempt_count = poll_attempt_count + 1, \
                     poll_resolution = 'pollable', last_poll_outcome = 'terminal', last_poll_error_kind = NULL, updated_at = $3 \
                     WHERE request_id = $4 AND terminal_at IS NULL",
                )
                .bind(now)
                .bind(now)
                .bind(now)
                .bind(commit.request_id)
                .execute(&mut *transaction)
                .await?
                .rows_affected();
                if changed > 0 {
                    sqlx::query(
                        "INSERT INTO core.meta (key, value) VALUES ($1, $2) \
                         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    )
                    .bind(META_KEY_UPSTREAM_RECONCILIATION_LAST_RESEARCH_TERMINAL_AT_V1)
                    .bind(now.to_string())
                    .execute(&mut *transaction)
                    .await?;
                }
                changed
            }
            UpstreamReconciliationResearchDrainPoll::Pending {
                next_poll_at,
                outcome,
                error_kind,
            } => {
                sqlx::query(
                    "UPDATE core.upstream_reconciliation_research SET last_polled_at = $1, \
                     next_poll_at = $2, poll_attempt_count = poll_attempt_count + 1, \
                     poll_resolution = 'pollable', last_poll_outcome = $3, last_poll_error_kind = $4, updated_at = $5 \
                     WHERE request_id = $6 AND terminal_at IS NULL",
                )
                .bind(now)
                .bind(next_poll_at)
                .bind(outcome)
                .bind(error_kind)
                .bind(now)
                .bind(commit.request_id)
                .execute(&mut *transaction)
                .await?
                .rows_affected()
            }
            UpstreamReconciliationResearchDrainPoll::Unavailable { error_kind } => {
                sqlx::query(
                    "UPDATE core.upstream_reconciliation_research SET last_polled_at = $1, \
                     next_poll_at = 0, poll_attempt_count = poll_attempt_count + 1, \
                     poll_resolution = 'unavailable', last_poll_outcome = 'unavailable', \
                     last_poll_error_kind = $2, updated_at = $3 \
                     WHERE request_id = $4 AND terminal_at IS NULL",
                )
                .bind(now)
                .bind(error_kind)
                .bind(now)
                .bind(commit.request_id)
                .execute(&mut *transaction)
                .await?
                .rows_affected()
            }
        };
        if changed == 0 {
            // The selected row resolved between the read session and this claim-fenced
            // transaction. Do not advance the cursor; let the next drain retry selection.
            Self::finish_research_drain_claim_locked(
                &mut transaction,
                commit.job_id,
                commit.claim_generation,
                ResearchDrainDeferReason::ControlDefer.scheduled_job_message(),
                now.saturating_add(30),
                now,
            )
            .await?;
            transaction.commit().await?;
            return Ok(ResearchDrainCommitReceipt::Deferred {
                retry_at: now.saturating_add(30),
            });
        }

        if let Some(arm) = commit.key_backoff {
            sqlx::query(
                "INSERT INTO core.api_key_transient_backoffs (key_id, scope, cooldown_until, \
                 retry_after_secs, reason_code, source_request_log_id, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT(key_id, scope) DO UPDATE SET \
                 cooldown_until = GREATEST(core.api_key_transient_backoffs.cooldown_until, excluded.cooldown_until), \
                 retry_after_secs = CASE WHEN excluded.cooldown_until >= core.api_key_transient_backoffs.cooldown_until \
                 THEN excluded.retry_after_secs ELSE core.api_key_transient_backoffs.retry_after_secs END, \
                 reason_code = CASE WHEN excluded.cooldown_until >= core.api_key_transient_backoffs.cooldown_until \
                 THEN COALESCE(excluded.reason_code, core.api_key_transient_backoffs.reason_code) \
                 ELSE core.api_key_transient_backoffs.reason_code END, updated_at = GREATEST(core.api_key_transient_backoffs.updated_at, excluded.updated_at)",
            )
            .bind(arm.key_id)
            .bind(arm.scope)
            .bind(arm.cooldown_until)
            .bind(arm.retry_after_secs)
            .bind(arm.reason_code)
            .bind(arm.source_request_log_id)
            .bind(arm.now)
            .bind(arm.now)
            .execute(&mut *transaction)
            .await?;
        }
        if let Some(scope) = commit.clear_key_backoff_scope {
            sqlx::query(
                "DELETE FROM core.api_key_transient_backoffs WHERE key_id = (SELECT key_id FROM core.upstream_reconciliation_research WHERE request_id = $1) AND scope = $2",
            )
            .bind(commit.request_id)
            .bind(scope)
            .execute(&mut *transaction)
            .await?;
        }

        let wrapped = commit.wrapped
            || commit.expected_cursor.next_poll_at == -1
            || (
                commit.accepted_cursor.next_poll_at,
                commit.accepted_cursor.key_id.as_str(),
                commit.accepted_cursor.request_id.as_str(),
            ) < (
                commit.expected_cursor.next_poll_at,
                commit.expected_cursor.key_id.as_str(),
                commit.expected_cursor.request_id.as_str(),
            );
        sqlx::query(
            "UPDATE core.upstream_reconciliation_research_scan_state SET cursor_next_poll_at = $1, \
             cursor_key_id = $2, cursor_request_id = $3, \
             updated_at = CASE WHEN $4 THEN $5 ELSE updated_at END WHERE id = 'local'",
        )
        .bind(commit.accepted_cursor.next_poll_at)
        .bind(&commit.accepted_cursor.key_id)
        .bind(&commit.accepted_cursor.request_id)
        .bind(wrapped)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO core.meta (key, value) VALUES ($1, $2) \
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        )
        .bind(META_KEY_UPSTREAM_RECONCILIATION_LAST_RESEARCH_SWEEP_AT_V1)
        .bind(now.to_string())
        .execute(&mut *transaction)
        .await?;
        self.record_reconciliation_research_progress_window_locked_pg(&mut transaction, now)
            .await?;
        let next_at = now.saturating_add(5);
        Self::finish_research_drain_claim_locked(
            &mut transaction,
            commit.job_id,
            commit.claim_generation,
            "poll_persisted",
            next_at,
            now,
        )
        .await?;
        transaction.commit().await?;
        Ok(ResearchDrainCommitReceipt::Accepted { next_at })
    }

    async fn finish_research_drain_claim_locked(
        transaction: &mut sqlx::PgConnection,
        job_id: i64,
        claim_generation: i64,
        message: &str,
        available_at: i64,
        now: i64,
    ) -> Result<(), ProxyError> {
        let updated = sqlx::query(
            r#"UPDATE core.scheduled_jobs
                   SET status = 'success', message = $1, finished_at = $2
                 WHERE id = $3 AND status = 'running' AND claim_generation = $4"#,
        )
        .bind(message)
        .bind(now)
        .bind(job_id)
        .bind(claim_generation)
        .execute(&mut *transaction)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(ProxyError::StaleClaim {
                job_id,
                claim_generation,
            });
        }

        if let Some((continuation_id, status, _)) = Self::scheduled_job_lookup_active_locked_pg(
            transaction,
            "upstream_reconciliation_research_drain",
            None,
        )
        .await?
        {
            if status == "queued" {
                sqlx::query(
                    "UPDATE core.scheduled_jobs SET available_at = LEAST(available_at, $1) WHERE id = $2",
                )
                .bind(available_at)
                .bind(continuation_id)
                .execute(&mut *transaction)
                .await?;
            }
            return Ok(());
        }

        sqlx::query(
            r#"INSERT INTO core.scheduled_jobs (
                    job_type, trigger_source, key_id, status, attempt, queued_at,
                    available_at, started_at, finished_at
                ) VALUES ('upstream_reconciliation_research_drain', 'auto', NULL, 'queued', 1, $1, $2, NULL, NULL)"#,
        )
        .bind(now)
        .bind(available_at)
        .execute(&mut *transaction)
        .await?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn accept_upstream_reconciliation_research_cursor(
        &self,
        cursor: Option<&UpstreamReconciliationResearchCursor>,
        _wrapped: bool,
        claimed_job: Option<(i64, i64)>,
    ) -> Result<(), ProxyError> {
        self.accept_upstream_reconciliation_research_page(cursor, _wrapped, claimed_job, false)
            .await
    }

    pub(crate) async fn accept_upstream_reconciliation_research_page(
        &self,
        cursor: Option<&UpstreamReconciliationResearchCursor>,
        _wrapped: bool,
        claimed_job: Option<(i64, i64)>,
        mark_sweep_completed: bool,
    ) -> Result<(), ProxyError> {
        let mut transaction = self.begin_pg_write().await?;
        if !Self::reconciliation_claim_is_current_locked_pg(&mut transaction, claimed_job).await? {
            let (job_id, claim_generation) = claimed_job.expect("claimed job was checked");
            transaction.rollback().await?;
            return Err(ProxyError::StaleClaim {
                job_id,
                claim_generation,
            });
        }
        let (next_poll_at, key_id, request_id) = cursor
            .map(|value| {
                (
                    value.next_poll_at,
                    value.key_id.as_str(),
                    value.request_id.as_str(),
                )
            })
            .unwrap_or((-1, "", ""));
        sqlx::query(
            "UPDATE core.upstream_reconciliation_research_scan_state
                SET cursor_next_poll_at = $1, cursor_key_id = $2, cursor_request_id = $3, updated_at = $4
              WHERE id = 'local'",
        )
        .bind(next_poll_at)
        .bind(key_id)
        .bind(request_id)
        .bind(self.backend_time.now_ts())
        .execute(&mut *transaction)
        .await?;
        if mark_sweep_completed {
            sqlx::query(
                "INSERT INTO core.meta (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )
            .bind(META_KEY_UPSTREAM_RECONCILIATION_LAST_RESEARCH_SWEEP_AT_V1)
            .bind(self.backend_time.now_ts().to_string())
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    pub(crate) async fn has_due_upstream_reconciliation_research(
        &self,
    ) -> Result<bool, ProxyError> {
        let now = self.backend_time.now_ts();
        let mut session = self.begin_pg_read_session().await?;
        let due: i64 = sqlx::query_scalar(
            r#"
            SELECT CASE WHEN EXISTS(
                SELECT 1
                 FROM core.upstream_reconciliation_research r
                 WHERE r.terminal_at IS NULL
                   AND r.poll_resolution = 'pollable'
                   AND r.next_poll_at <= $1
                   AND EXISTS (
                       SELECT 1
                         FROM core.upstream_reconciliation_usage u
                        WHERE u.token_id = r.token_id
                          AND u.period_code = r.period_code
                          AND u.period_end <= $2
                   )
                 ORDER BY r.next_poll_at, r.key_id, r.request_id
                 LIMIT 1
            ) THEN 1 ELSE 0 END::bigint
            "#,
        )
        .bind(now)
        .bind(now)
        .fetch_one(&mut *session.connection())
        .await?;
        session.finish().await?;
        Ok(due != 0)
    }
}
