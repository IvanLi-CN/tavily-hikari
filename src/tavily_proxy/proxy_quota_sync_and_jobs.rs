static LAST_RECONCILIATION_SUMMARY_LOG_AT: AtomicI64 = AtomicI64::new(0);

include!("reconciliation_engine.rs");
include!("reconciliation_research_drain.rs");

fn should_emit_reconciliation_summary(now: i64) -> bool {
    should_emit_reconciliation_summary_at(&LAST_RECONCILIATION_SUMMARY_LOG_AT, now)
}

impl TavilyProxy {
    const RECONCILIATION_BACKOFF_SCOPE: &'static str = "period_reconciliation";

    /// Builds the reconciliation-usage event for the core usage spool.
    ///
    /// `endpoint` carries the billing subject because the event is not a request log.
    fn core_reconciliation_usage_event(
        token_id: &str,
        key_id: &str,
        billing_subject: &str,
        research_request_id: Option<&str>,
    ) -> hikari_protocol::RequestEvent {
        hikari_protocol::RequestEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            request_id: research_request_id.map(str::to_string),
            occurred_at: Some(
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            token_id: Some(token_id.to_string()),
            account_id: None,
            quota_leases: Vec::new(),
            method: None,
            path: None,
            endpoint: Some(billing_subject.to_string()),
            request_kind: None,
            upstream_operation: None,
            counts_business_quota: None,
            gateway_mode: None,
            experiment_variant: None,
            proxy_session_id: None,
            routing_subject_hash: None,
            outcome: OUTCOME_SUCCESS.to_string(),
            http_status: None,
            tavily_status: None,
            failure_kind: None,
            credits: None,
            latency_ms: None,
            ttfb_ms: None,
            request_bytes: None,
            response_bytes: None,
            fallback_reason: None,
            operational_class: Some(
                crate::core::OPERATIONAL_CLASS_RECONCILIATION_USAGE.to_string(),
            ),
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
            attempts: vec![hikari_protocol::RequestAttempt {
                attempt_index: 0,
                key_id: key_id.to_string(),
                status: None,
                tavily_status: None,
                outcome: OUTCOME_SUCCESS.to_string(),
                failure_kind: None,
                latency_ms: None,
            }],
        }
    }

    /// Builds the research-terminal event for the core usage spool.
    fn core_reconciliation_research_terminal_event(
        request_id: &str,
    ) -> hikari_protocol::RequestEvent {
        hikari_protocol::RequestEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            request_id: Some(request_id.to_string()),
            occurred_at: Some(
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            token_id: None,
            account_id: None,
            quota_leases: Vec::new(),
            method: None,
            path: None,
            endpoint: None,
            request_kind: None,
            upstream_operation: None,
            counts_business_quota: None,
            gateway_mode: None,
            experiment_variant: None,
            proxy_session_id: None,
            routing_subject_hash: None,
            outcome: "terminal".to_string(),
            http_status: None,
            tavily_status: None,
            failure_kind: None,
            credits: None,
            latency_ms: None,
            ttfb_ms: None,
            request_bytes: None,
            response_bytes: None,
            fallback_reason: None,
            operational_class: Some(
                crate::core::OPERATIONAL_CLASS_RECONCILIATION_RESEARCH_TERMINAL.to_string(),
            ),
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

    // Candidate hydration is deliberately bounded so the first main settlement
    // request cannot be displaced by the terminal-research sweep. When due
    // Research exists, its two-second request window is reserved before main
    // remote work starts.
    const RECONCILIATION_MAIN_PREP_BUDGET_SECS: u64 = 2;
    const RECONCILIATION_TOTAL_BUDGET_SECS: u64 = 20;
    const RECONCILIATION_FINALIZATION_HEADROOM_SECS: u64 = 2;
    const RECONCILIATION_POST_PROCESS_HEADROOM_SECS: u64 = 2;
    const RECONCILIATION_RETRY_BOOKKEEPING_HEADROOM_SECS: u64 = 2;
    const RECONCILIATION_OUTER_TIMEOUT_MARGIN_SECS: u64 = 1;
    // Research records are observability follow-up, not settlement work. Keep
    // them bounded even when the main durable projection is empty so a slow
    // remote terminal probe cannot occupy the maintenance worker's full run.
    const RECONCILIATION_RESEARCH_SWEEP_BUDGET_SECS: u64 = 2;
    // Keep a fixed local-persistence window after the final outbound Research
    // request. The request phase must not consume the time needed to write a
    // terminal/pending/retry outcome before the scan cursor advances.
    const RECONCILIATION_RESEARCH_PERSISTENCE_HEADROOM: std::time::Duration =
        std::time::Duration::from_millis(500);
    const RESEARCH_SWEEP_LIMIT: usize = 20;
    const RESEARCH_SWEEP_PER_KEY_LIMIT: usize = 4;

    #[cfg(test)]
    pub(crate) fn fail_next_reconciliation_research_read_for_test(&self) {
        // PostgreSQL reads do not go through the retired runtime failpoint.
    }

    pub async fn upstream_reconciliation_shadow_compare_active_with_settings(
        &self,
        settings: &SystemSettings,
    ) -> Result<bool, ProxyError> {
        self.store()?
            .upstream_reconciliation_shadow_compare_active_with_settings(settings)
            .await
    }

    pub async fn upstream_privacy_status(&self) -> Result<UpstreamPrivacyStatus, ProxyError> {
        let status = self.store()?.upstream_privacy_status_pg().await?;
        Ok(Self::with_research_drain_runtime_diagnostics(status))
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn install_admin_privacy_read_pause_for_test(
        &self,
    ) -> crate::store::RequestStatsPostFlushPause {
        match self.key_store.get() {
            Some(store) => store.install_admin_privacy_read_pause().await,
            None => detached_request_stats_pause(),
        }
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn admin_privacy_read_discards_for_test(&self) -> u64 {
        // The retired runtime counted discarded connections; PostgreSQL pools do not expose it.
        0
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn admin_privacy_read_errors_for_test(&self) -> u64 {
        // The retired runtime counted operation errors; PostgreSQL reads surface them directly.
        0
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn verify_admin_privacy_read_connection_clean_for_test(&self) -> Result<(), ProxyError> {
        // A clean connection check has no PostgreSQL analogue beyond a successful round trip.
        self.store()?.pg().map(|pool| {
            let _ = pool;
        })
    }

    pub async fn record_upstream_reconciliation_usage(
        &self,
        token_id: &str,
        key_id: &str,
        billing_subject: &str,
        research_request_id: Option<&str>,
    ) -> Result<Option<BusinessPeriod>, ProxyError> {
        if let Some(core) = self.core_runtime() {
            core.record_usage(hikari_protocol::UsageEvent::RequestEvent(
                Self::core_reconciliation_usage_event(
                    token_id,
                    key_id,
                    billing_subject,
                    research_request_id,
                ),
            ));
            return Ok(None);
        }
        let result = self
            .store()?
            .record_upstream_reconciliation_usage(
                token_id,
                key_id,
                billing_subject,
                research_request_id,
            )
            .await?;
        if result.is_some() {
            self.mark_upstream_reconciliation_maintenance_dirty();
        }
        Ok(result)
    }

    pub async fn mark_upstream_reconciliation_research_terminal(
        &self,
        request_id: &str,
    ) -> Result<bool, ProxyError> {
        if let Some(core) = self.core_runtime() {
            core.record_usage(hikari_protocol::UsageEvent::RequestEvent(
                Self::core_reconciliation_research_terminal_event(request_id),
            ));
            return Ok(false);
        }
        let changed = self
            .store()?
            .mark_upstream_reconciliation_research_terminal(request_id)
            .await?;
        if changed {
            self.mark_upstream_reconciliation_maintenance_dirty();
        }
        Ok(changed)
    }

    pub async fn shadow_daily_reconciled_usage_for_accounts(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, i64>, ProxyError> {
        let now = self.backend_time.now_utc().with_timezone(&Local);
        let window = server_local_day_window_utc(now);
        self.store()?
            .shadow_daily_reconciled_usage_for_accounts(user_ids, window.start, window.end)
            .await
    }

    pub async fn shadow_daily_projection_for_accounts(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, AccountShadowDailyProjection>, ProxyError> {
        let now = self.backend_time.now_utc().with_timezone(&Local);
        let window = server_local_day_window_utc(now);
        self.store()?
            .shadow_daily_projection_for_accounts(user_ids, window.start, window.end)
            .await
    }

    pub async fn mark_upstream_reconciliation_enqueue_error_at(
        &self,
        timestamp: i64,
    ) -> Result<(), ProxyError> {
        self.store()?
            .mark_upstream_reconciliation_enqueue_error_at(timestamp)
            .await
    }

    async fn reconciliation_cooldown_until(
        &self,
        key_id: &str,
        now: i64,
    ) -> Result<Option<i64>, ProxyError> {
        Ok(self
            .store()?
            .list_active_api_key_transient_backoffs(
                &[key_id.to_string()],
                Self::RECONCILIATION_BACKOFF_SCOPE,
                now,
            )
            .await?
            .get(key_id)
            .map(|state| state.cooldown_until))
    }

    async fn run_research_terminal_sweep(
        &self,
        usage_base: &str,
        started_at: &std::time::Instant,
        request_deadline: std::time::Instant,
        candidates: Vec<crate::models::UpstreamReconciliationResearchCandidate>,
        claimed_job: Option<(i64, i64)>,
        remote_attempt: ReconciliationRemoteAttemptContext<'_>,
    ) -> Result<ResearchSweepOutcome, ProxyError> {
        let now = self.backend_time.now_ts();
        let request_deadline = request_deadline
            .checked_sub(Self::RECONCILIATION_RESEARCH_PERSISTENCE_HEADROOM)
            .unwrap_or_else(std::time::Instant::now);
        let remaining = request_deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(ResearchSweepOutcome {
                budget_exhausted: true,
                ..ResearchSweepOutcome::default()
            });
        }
        let candidate_count = candidates.len() as i64;
        tracing::debug!(
            component = "reconciliation",
            event = "research_sweep_started",
            elapsed_ms = started_at.elapsed().as_millis() as u64,
            job_type = "upstream_reconciliation",
            candidate_count,
        );
        let mut selected_per_key = HashMap::<String, usize>::new();
        let mut cooling_keys = HashSet::<String>::new();
        let mut polled = 0_i64;
        let mut terminal = 0_i64;
        let mut pending = 0_i64;
        let mut retries = 0_i64;
        let mut skipped_cooldown = 0_i64;
        let mut earliest_cooldown_until = None::<i64>;
        let mut remote_attempt_budget_deferred = false;
        let mut budget_exhausted = false;
        for candidate in candidates {
            if polled as usize >= Self::RESEARCH_SWEEP_LIMIT {
                break;
            }
            let cooldown_remaining = request_deadline.saturating_duration_since(std::time::Instant::now());
            if cooldown_remaining.is_zero() {
                budget_exhausted = true;
                break;
            }
            let cooldown_active = tokio::time::timeout(
                cooldown_remaining,
                self.reconciliation_cooldown_until(&candidate.key_id, self.backend_time.now_ts()),
            )
            .await;
            let cooldown_until = match cooldown_active {
                Ok(result) => result?,
                Err(_) => {
                    budget_exhausted = true;
                    break;
                }
            };
            if cooling_keys.contains(&candidate.key_id) || cooldown_until.is_some() {
                skipped_cooldown += 1;
                if let Some(until) = cooldown_until {
                    earliest_cooldown_until = Some(
                        earliest_cooldown_until
                            .map_or(until, |current| current.min(until)),
                    );
                }
                continue;
            }
            let selected = selected_per_key.entry(candidate.key_id.clone()).or_default();
            if *selected >= Self::RESEARCH_SWEEP_PER_KEY_LIMIT {
                continue;
            }
            *selected += 1;
            polled += 1;
            let remaining = request_deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                budget_exhausted = true;
                break;
            }
            let research_result = self
                .fetch_upstream_research_poll(
                    &candidate.key_id,
                    usage_base,
                    &candidate.request_id,
                    remote_attempt.with_attempt_deadline(request_deadline),
                )
                .await;
            if let Some((job_id, claim_generation)) = claimed_job
                && !self
                    .store()?
                    .scheduled_job_claim_is_current(job_id, claim_generation)
                    .await?
            {
                return Err(ProxyError::StaleClaim {
                    job_id,
                    claim_generation,
                });
            }
            match research_result {
                Err((err, _, _)) if ReconciliationEngine::remote_attempt_is_deferred(&err) => {
                    // Admission failure means no Research request was made. Preserve
                    // the cursor and retry with the existing durable continuation.
                    polled = polled.saturating_sub(1);
                    if ReconciliationEngine::remote_attempt_is_stale(&err)
                        && let Some((job_id, claim_generation)) = claimed_job
                    {
                        return Err(ProxyError::StaleClaim {
                            job_id,
                            claim_generation,
                        });
                    }
                    remote_attempt_budget_deferred = true;
                    budget_exhausted = true;
                    break;
                }
                Err((err, _, _)) if ReconciliationEngine::is_remote_request_timeout(&err) =>
                {
                    let next_poll_at = now.saturating_add(match candidate.poll_attempt_count {
                        0..=1 => 60,
                        2..=3 => 120,
                        4..=5 => 300,
                        6..=7 => 600,
                        _ => 1800,
                    });
                    match claimed_job {
                        Some((job_id, claim_generation)) => {
                            self.store()?
                                .record_upstream_reconciliation_research_poll_claimed(
                                    &candidate.request_id,
                                    next_poll_at,
                                    "retry",
                                    Some("timeout"),
                                    job_id,
                                    claim_generation,
                                )
                                .await?
                        }
                        None => {
                            self.store()?
                                .record_upstream_reconciliation_research_poll(
                                    &candidate.request_id,
                                    next_poll_at,
                                    "retry",
                                    Some("timeout"),
                                )
                                .await?
                        }
                    }
                    retries += 1;
                    budget_exhausted = true;
                    break;
                }
                Ok(ResearchPollOutcome::Terminal) => {
                    let remaining = request_deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        budget_exhausted = true;
                        break;
                    }
                    if claimed_job.is_none() {
                        self.store()?
                            .clear_api_key_transient_backoff_scope(
                                &candidate.key_id,
                                Self::RESEARCH_CREDENTIALS_BACKOFF_SCOPE,
                                now,
                            )
                            .await?;
                    }
                    match claimed_job {
                        Some((job_id, claim_generation)) => {
                            self.store()?
                                .mark_upstream_reconciliation_research_terminal_claimed(
                                    &candidate.request_id,
                                    job_id,
                                    claim_generation,
                                )
                                .await?;
                        }
                        None => {
                            self.store()?
                                .mark_upstream_reconciliation_research_terminal(
                                    &candidate.request_id,
                                )
                                .await?;
                        }
                    }
                    terminal += 1;
                    tracing::debug!(
                        component = "reconciliation",
                        event = "research_terminal_observed",
                        elapsed_ms = started_at.elapsed().as_millis() as u64,
                        job_type = "upstream_reconciliation",
                        period_code = %candidate.period_code,
                    );
                }
                Ok(ResearchPollOutcome::Pending) => {
                    let remaining = request_deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        budget_exhausted = true;
                        break;
                    }
                    if claimed_job.is_none() {
                        self.store()?
                            .clear_api_key_transient_backoff_scope(
                                &candidate.key_id,
                                Self::RESEARCH_CREDENTIALS_BACKOFF_SCOPE,
                                now,
                            )
                            .await?;
                    }
                    match claimed_job {
                        Some((job_id, claim_generation)) => {
                            self.store()?
                                .record_upstream_reconciliation_research_poll_claimed(
                                    &candidate.request_id,
                                    now.saturating_add(120),
                                    "pending",
                                    None,
                                    job_id,
                                    claim_generation,
                                )
                                .await?
                        }
                        None => {
                            self.store()?
                                .record_upstream_reconciliation_research_poll(
                                    &candidate.request_id,
                                    now.saturating_add(120),
                                    "pending",
                                    None,
                                )
                                .await?
                        }
                    }
                    pending += 1;
                }
                Ok(ResearchPollOutcome::Unavailable) => {
                    if claimed_job.is_some() {
                        return Err(ProxyError::Other(
                            "durable Research drain must handle unavailable polls".to_string(),
                        ));
                    }
                    self.store()?
                        .mark_upstream_reconciliation_research_unavailable(
                            &candidate.request_id,
                            "not_found",
                        )
                        .await?;
                }
                Ok(outcome @ (ResearchPollOutcome::Credentials | ResearchPollOutcome::MissingLocalSecret)) => {
                    if claimed_job.is_some() {
                        return Err(ProxyError::Other(
                            "durable Research drain must handle credential polls".to_string(),
                        ));
                    }
                    self.record_one_shot_research_credentials(
                        &candidate,
                        outcome,
                        now,
                        &mut cooling_keys,
                        &mut earliest_cooldown_until,
                    )
                    .await?;
                    retries += 1;
                }
                Err((err, retry_after, _)) => {
                    let reason = if matches!(
                        &err,
                        ProxyError::UsageHttp { status, .. }
                            if *status == reqwest::StatusCode::TOO_MANY_REQUESTS
                    ) {
                        RECONCILIATION_RETRY_REASON_UPSTREAM_429
                    } else {
                        RECONCILIATION_RETRY_REASON_OTHER
                    };
                    let next_poll_at = if reason == RECONCILIATION_RETRY_REASON_UPSTREAM_429 {
                        let remaining = request_deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            budget_exhausted = true;
                            break;
                        }
                        let until = self
                            .arm_reconciliation_backoff(
                                &candidate.key_id,
                                retry_after,
                                reason,
                                claimed_job,
                            )
                            .await?;
                        cooling_keys.insert(candidate.key_id.clone());
                        earliest_cooldown_until = Some(
                            earliest_cooldown_until
                                .map_or(until, |current| current.min(until)),
                        );
                        tracing::debug!(
                            component = "reconciliation",
                            event = "research_key_cooldown_applied",
                            elapsed_ms = started_at.elapsed().as_millis() as u64,
                            job_type = "upstream_reconciliation",
                            key_id = %candidate.key_id,
                            reason_kind = reason,
                            cooldown_until = until,
                        );
                        until
                    } else {
                        now.saturating_add(match candidate.poll_attempt_count {
                            0..=1 => 60,
                            2..=3 => 120,
                            4..=5 => 300,
                            6..=7 => 600,
                            _ => 1800,
                        })
                    };
                    let remaining = request_deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        budget_exhausted = true;
                        break;
                    }
                    let outcome = if reason == RECONCILIATION_RETRY_REASON_UPSTREAM_429 {
                        "rate_limited"
                    } else {
                        "retry"
                    };
                    match claimed_job {
                        Some((job_id, claim_generation)) => {
                            self.store()?
                                .record_upstream_reconciliation_research_poll_claimed(
                                    &candidate.request_id,
                                    next_poll_at,
                                    outcome,
                                    Some(reason),
                                    job_id,
                                    claim_generation,
                                )
                                .await?
                        }
                        None => {
                            self.store()?
                                .record_upstream_reconciliation_research_poll(
                                    &candidate.request_id,
                                    next_poll_at,
                                    outcome,
                                    Some(reason),
                                )
                                .await?
                        }
                    }
                    retries += 1;
                }
            }
        }
        budget_exhausted |= request_deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero();
        tracing::debug!(
            component = "reconciliation",
            event = "research_sweep_completed",
            elapsed_ms = started_at.elapsed().as_millis() as u64,
            job_type = "upstream_reconciliation",
            candidate_count,
            polled_count = polled,
            terminal_count = terminal,
            pending_count = pending,
            retry_count = retries,
            skipped_cooldown_count = skipped_cooldown,
            budget_exhausted,
        );
        Ok(ResearchSweepOutcome {
            polled,
            terminal,
            pending,
            retries,
            skipped_cooldown,
            earliest_cooldown_until,
            remote_attempt_budget_deferred,
            budget_exhausted,
            cursor_ready: !budget_exhausted,
        })
    }

    pub async fn run_upstream_reconciliation_once(
        &self,
        usage_base: &str,
    ) -> Result<i64, ProxyError> {
        self.run_upstream_reconciliation_once_with_research_channel(
            usage_base,
            ReconciliationResearchChannel::NotQueued,
        )
        .await
    }

    /// The scheduler's channel view is the only thing a one-shot run cannot
    /// observe on its own. Every other caller keeps the shipped default.
    #[doc(hidden)]
    pub async fn run_upstream_reconciliation_once_with_research_channel(
        &self,
        usage_base: &str,
        research_channel: ReconciliationResearchChannel,
    ) -> Result<i64, ProxyError> {
        let deadline = std::time::Instant::now() + ReconciliationEngine::ONE_SHOT_ADMISSION_WAIT;
        loop {
            match self
                .run_upstream_reconciliation_once_inner(
                    usage_base,
                    None,
                    ReconciliationRunSchedule {
                        remote_attempt_admission: None,
                        reconciliation_turn: None,
                        research_channel,
                        manual_remote_attempt: false,
                    },
                )
                .await?
            {
                ClaimedReconciliationRunOutcome::Completed {
                    settled,
                    no_adjustment,
                    observed,
                } => return Ok(settled + no_adjustment + observed),
                ClaimedReconciliationRunOutcome::Deferred { reason, .. } => {
                    if reason == RECONCILIATION_RETRY_REASON_KEY_COOLDOWN {
                        return Ok(0);
                    }
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(ProxyError::Other(format!(
                            "upstream reconciliation local preparation remained deferred for {}ms: {reason}",
                            ReconciliationEngine::ONE_SHOT_ADMISSION_WAIT.as_millis(),
                        )));
                    }
                    tokio::time::sleep(remaining.min(std::time::Duration::from_millis(25))).await;
                }
                ClaimedReconciliationRunOutcome::StaleClaim => return Ok(0),
            }
        }
    }

    pub(crate) async fn advance_claimed_reconciliation_projection_safe(
        &self,
        job_id: i64,
        claim_generation: i64,
    ) -> Result<ReconciliationProjectionSliceOutcome, ProxyError> {
        let store = Arc::clone(self.store()?);
        tokio::spawn(async move {
            store
                .advance_upstream_reconciliation_work_projection_claimed(
                    job_id,
                    claim_generation,
                )
                .await
        })
        .await
        .map_err(|err| ProxyError::Other(format!("reconciliation projection task failed: {err}")))?
    }

    #[doc(hidden)]
    pub async fn run_upstream_reconciliation_once_claimed(
        &self,
        usage_base: &str,
        job_id: i64,
        claim_generation: i64,
    ) -> Result<i64, ProxyError> {
        self.run_upstream_reconciliation_once_claimed_outcome(usage_base, job_id, claim_generation)
            .await
            .map(|outcome| match outcome {
                ClaimedReconciliationRunOutcome::Completed {
                    settled,
                    no_adjustment,
                    observed,
                } => settled + no_adjustment + observed,
                ClaimedReconciliationRunOutcome::Deferred { .. } => 0,
                ClaimedReconciliationRunOutcome::StaleClaim => 0,
            })
    }

    #[doc(hidden)]
    pub async fn run_upstream_reconciliation_once_claimed_outcome(
        &self,
        usage_base: &str,
        job_id: i64,
        claim_generation: i64,
    ) -> Result<ClaimedReconciliationRunOutcome, ProxyError> {
        self.run_upstream_reconciliation_once_claimed_outcome_with_remote_attempt_admission(
            usage_base,
            job_id,
            claim_generation,
            None,
        )
        .await
    }

    #[doc(hidden)]
    pub async fn run_upstream_reconciliation_once_claimed_outcome_with_remote_attempt_admission(
        &self,
        usage_base: &str,
        job_id: i64,
        claim_generation: i64,
        remote_attempt_admission: Option<Arc<RemoteAttemptAdmissionController>>,
    ) -> Result<ClaimedReconciliationRunOutcome, ProxyError> {
        ReconciliationEngine::run_claimed(
            self,
            usage_base,
            job_id,
            claim_generation,
            remote_attempt_admission,
            None,
            ReconciliationRunSchedule {
                remote_attempt_admission: None,
                reconciliation_turn: None,
                research_channel: ReconciliationResearchChannel::NotQueued,
                manual_remote_attempt: false,
            },
        )
        .await
    }

    async fn run_upstream_reconciliation_once_inner(
        &self,
        usage_base: &str,
        claimed_job: Option<(i64, i64)>,
        schedule: ReconciliationRunSchedule<'_>,
    ) -> Result<ClaimedReconciliationRunOutcome, ProxyError> {
        let ReconciliationRunSchedule {
            remote_attempt_admission,
            reconciliation_turn,
            research_channel,
            manual_remote_attempt,
        } = schedule;
        let started_at = std::time::Instant::now();
        // Bind the scheduler's channel view once. A queued Research drain that the
        // bypass serves keeps the second request for Research; with no Research
        // waiting, that request belongs to a second Main candidate so a slow key
        // cannot spend the whole window.
        let main_followup =
            main_followup_allowed(reconciliation_turn.is_some(), research_channel);
        // SQLite operation telemetry has no PostgreSQL counterpart; the metric
        // stays absent and the reported delta collapses to zero.
        let remote_attempt_metrics_started = remote_attempt_admission
            .as_ref()
            .map(|controller| controller.metrics());
        let remote_attempt_context = ReconciliationRemoteAttemptContext {
            remote_attempt_admission,
            reconciliation_turn,
            manual_remote_attempt,
            try_remote_attempt: false,
            allow_main_followup: main_followup,
            attempt_deadline: None,
            request_timeout_ceiling: None,
        };
        // A PostgreSQL deployment has no single-writer pool to admit against, so the SQLite
        // bulk permit that used to gate candidate preparation here has no analogue.
        let run_admission_state = match self
            .store()?
            .upstream_reconciliation_run_admission_state(claimed_job)
            .await
        {
            Ok(state) => state,
            Err(err) if is_transient_write_error(&err) => {
                return Ok(ReconciliationEngine::deferred(self, "pool_pressure"));
            }
            Err(err) => return Err(err),
        };
        if claimed_job.is_some() && !run_admission_state.claim_current {
            tracing::debug!(
                component = "reconciliation",
                event = "stale_claim_rejected",
                job_id = claimed_job.map(|(job_id, _)| job_id),
                claim_generation = claimed_job.map(|(_, claim_generation)| claim_generation),
            );
            return Ok(ClaimedReconciliationRunOutcome::StaleClaim);
        }
        if !run_admission_state.shadow_ready
            || run_admission_state.mode == ReconciliationMode::ActivePaused
        {
            tracing::debug!(
                component = "reconciliation",
                event = "run_started",
                elapsed_ms = 0_u64,
                job_type = "upstream_reconciliation",
                candidate_count = 0_i64,
            );
            self.store()?
                .mark_upstream_reconciliation_run_completed_at(self.backend_time.now_ts())
                .await?;
            self.store()?
                .record_upstream_reconciliation_engine_observation(
                    ReconciliationRunObservationWrite {
                        claimed_job,
                        mode: run_admission_state.mode.as_str(),
                        hydrate_ms: 0,
                        first_remote_ms: None,
                        remote_ms: 0,
                        finalization_ms: 0,
                        research_ms: 0,
                        settled: 0,
                        no_adjustment: 0,
                        observed: 0,
                        upstream_429: 0,
                        transport_failure: 0,
                        semantic_failure: 0,
                        local_pressure: 0,
                        partial_key_observations: 0,
                        multi_key_pending: 0,
                        remote_attempt_budget_defers: 0,
                        resumed_runs: 0,
                        terminal_runs: 0,
                        last_transport_kind: None,
                        last_retryable_outcome: None,
                        continuation_reason: None,
                        next_retry_at: None,
                    },
                )
                .await?;
            tracing::debug!(
                component = "reconciliation",
                event = "run_completed",
                elapsed_ms = started_at.elapsed().as_millis() as u64,
                job_type = "upstream_reconciliation",
                candidate_count = 0_i64,
                settled_count = 0_i64,
            );
            return Ok(ClaimedReconciliationRunOutcome::Completed {
                settled: 0,
                no_adjustment: 0,
                observed: 0,
            });
        }
        let now = self.backend_time.now_ts();
        let local_backoff_level = run_admission_state.local_backoff_level;
        let local_backoff_until = run_admission_state.local_backoff_until;
        if local_backoff_until > now {
            self.store()?
                .mark_upstream_reconciliation_run_completed_at(now)
                .await?;
            tracing::debug!(
                component = "reconciliation",
                event = "local_backoff_active",
                job_type = "upstream_reconciliation",
                backoff_level = local_backoff_level,
                backoff_until = local_backoff_until,
            );
            return Ok(ClaimedReconciliationRunOutcome::Completed {
                settled: 0,
                no_adjustment: 0,
                observed: 0,
            });
        }
        let preparation_deadline = started_at
            + std::time::Duration::from_secs(Self::RECONCILIATION_MAIN_PREP_BUDGET_SECS);
        // Cooperative deadlines leave time for durable markers and backoff
        // state writes without cancelling an open SQLite transaction.
        let remote_request_deadline = started_at
            + std::time::Duration::from_secs(
                Self::RECONCILIATION_TOTAL_BUDGET_SECS
                    .saturating_sub(Self::RECONCILIATION_FINALIZATION_HEADROOM_SECS)
                    .saturating_sub(Self::RECONCILIATION_POST_PROCESS_HEADROOM_SECS)
                    .saturating_sub(Self::RECONCILIATION_RETRY_BOOKKEEPING_HEADROOM_SECS),
            );
        let finalization_deadline = started_at
            + std::time::Duration::from_secs(
                Self::RECONCILIATION_TOTAL_BUDGET_SECS
                    .saturating_sub(Self::RECONCILIATION_POST_PROCESS_HEADROOM_SECS),
            );
        let post_process_deadline = started_at
            + std::time::Duration::from_secs(
                Self::RECONCILIATION_TOTAL_BUDGET_SECS
                    .saturating_sub(Self::RECONCILIATION_OUTER_TIMEOUT_MARGIN_SECS),
            );
        let (mut preparation_budget_exhausted, mut projection_accepted_progress) = (false, false);
        macro_rules! deferred { ($reason:expr) => { return Ok(ReconciliationEngine::deferred_with_projection_progress(self, $reason, projection_accepted_progress)); }; ($reason:expr, $retry_at:expr) => { return Ok(ReconciliationEngine::deferred_at_with_projection_progress(self, $reason, $retry_at, projection_accepted_progress)); }; (value $reason:expr) => { ReconciliationEngine::deferred_with_projection_progress(self, $reason, projection_accepted_progress) }; }
        let mut candidate_batch;
        if preparation_deadline <= std::time::Instant::now() {
            return Ok(ReconciliationEngine::deferred(self, "local_pressure"));
        } else {
            candidate_batch = match self
                .store()?
                .next_upstream_reconciliation_candidates(20)
                .await
            {
                Ok(batch) => batch,
                Err(err) if ReconciliationEngine::projection_read_budget_is_deferred(&err) => {
                    return Ok(ReconciliationEngine::deferred(
                        self,
                        "projection_read_budget",
                    ));
                }
                Err(err) if is_transient_write_error(&err) => {
                    return Ok(ReconciliationEngine::deferred(self, "local_pressure"));
                }
                Err(err) => return Err(err),
            };
        }
        if std::time::Instant::now() >= preparation_deadline {
            return Ok(ReconciliationEngine::deferred(self, "local_pressure"));
        }
        if !preparation_budget_exhausted {
            // The projection is a compatibility bootstrap for usage written
            // before the durable work triggers existed. Advance one bounded
            // slice before candidate work starts so an existing candidate
            // backlog cannot starve historical projection.
            if preparation_deadline <= std::time::Instant::now() {
                preparation_budget_exhausted = true;
            } else {
                let projection = match claimed_job {
                    Some((job_id, claim_generation)) => self
                        .advance_claimed_reconciliation_projection_safe(job_id, claim_generation)
                        .await,
                    None => {
                        self.store()?
                            .advance_upstream_reconciliation_work_projection()
                            .await
                    }
                };
                match projection {
                    Ok(ReconciliationProjectionSliceOutcome::Advanced { scanned_rows, completed }) => {
                        projection_accepted_progress |= completed || scanned_rows > 0;
                        if candidate_batch.candidates.is_empty()
                            && scanned_rows > 0
                            && std::time::Instant::now() < preparation_deadline
                        {
                            candidate_batch = match self
                                .store()?
                                .next_upstream_reconciliation_candidates(20)
                                .await
                            {
                                Ok(batch) => batch,
                                Err(err)
                                    if ReconciliationEngine::projection_read_budget_is_deferred(
                                        &err,
                                    ) =>
                                {
                                    deferred!("projection_read_budget");
                                }
                                Err(err) if is_transient_write_error(&err) => {
                                    deferred!("local_pressure");
                                }
                                Err(err) => return Err(err),
                            };
                            if std::time::Instant::now() >= preparation_deadline {
                                deferred!("local_pressure");
                            }
                        }
                    }
                    Ok(ReconciliationProjectionSliceOutcome::Deferred {
                        reason: "projection_read_budget",
                    }) => {
                        deferred!("projection_read_budget");
                    }
                    Ok(ReconciliationProjectionSliceOutcome::Deferred { .. }) => {
                        preparation_budget_exhausted |=
                            ReconciliationEngine::projection_defer_exhausts_preparation(
                                candidate_batch.candidates.len(),
                            );
                    }
                    Ok(ReconciliationProjectionSliceOutcome::StaleClaim) => {
                        return Ok(ClaimedReconciliationRunOutcome::StaleClaim);
                    }
                    Err(err) if crate::store::is_transient_write_error(&err) => {
                        preparation_budget_exhausted |=
                            ReconciliationEngine::projection_defer_exhausts_preparation(
                                candidate_batch.candidates.len(),
                            );
                    }
                    Err(err) => return Err(err),
                }
                if std::time::Instant::now() >= preparation_deadline {
                    deferred!("local_pressure");
                }
            }
        }
        let candidate_hydration_deadline = preparation_deadline;
        let recent_candidate_count = candidate_batch.recent_candidate_count;
        let backlog_candidate_count = candidate_batch.backlog_candidate_count;
        let recent_lane_budget = candidate_batch.recent_lane_budget;
        let backlog_lane_budget = candidate_batch.backlog_lane_budget;
        let work_generation_by_candidate = candidate_batch.work_generation_by_candidate;
        let candidates = candidate_batch.candidates;
        let candidate_count = candidates.len() as i64;
        let run_mode = run_admission_state.mode.as_str();
        let candidate_keys = candidates
            .iter()
            .map(|candidate| (candidate.token_id.clone(), candidate.period_code.clone()))
            .collect::<Vec<_>>();
        let key_ids_by_candidate = if preparation_budget_exhausted {
            std::collections::HashMap::new()
        } else {
            let remaining = candidate_hydration_deadline
                .saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
            deferred!("local_pressure");
            } else {
                match self
                    .store()?
                    .reconciliation_key_ids_batch(&candidate_keys)
                    .await
                {
                    Ok(result) => result,
                    Err(err) if ReconciliationEngine::projection_read_budget_is_deferred(&err) => {
                        deferred!("projection_read_budget");
                    }
                    Err(err) if is_transient_write_error(&err) => {
                        deferred!("local_pressure");
                    }
                    Err(err) => return Err(err),
                }
            }
        };
        if std::time::Instant::now() >= candidate_hydration_deadline {
            deferred!("local_pressure");
        }
        let all_key_ids = key_ids_by_candidate
            .values()
            .flat_map(|key_ids| key_ids.iter().cloned())
            .collect::<std::collections::HashSet<_>>();
        let active_key_cooldowns = if preparation_budget_exhausted {
            std::collections::HashMap::new()
        } else {
            let remaining = candidate_hydration_deadline
                .saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                deferred!("local_pressure");
            } else {
                match self
                    .store()?
                    .list_active_api_key_transient_backoffs(
                        &all_key_ids.into_iter().collect::<Vec<_>>(),
                        Self::RECONCILIATION_BACKOFF_SCOPE,
                        self.backend_time.now_ts(),
                    )
                    .await
                {
                    Ok(result) => result,
                    Err(err) if is_transient_write_error(&err) => {
                        deferred!("local_pressure");
                    }
                    Err(err) => return Err(err),
                }
            }
        };
        if std::time::Instant::now() >= candidate_hydration_deadline {
            deferred!("local_pressure");
        }
        let mut earliest_key_cooldown_until = active_key_cooldowns
            .values()
            .map(|state| state.cooldown_until)
            .min();
        if !preparation_budget_exhausted && !candidates.is_empty() {
            let remaining = candidate_hydration_deadline
                .saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                deferred!("local_pressure");
            }
            match self
                .store()?
                .reconciliation_local_billed_credits_batch(&candidates)
                .await
            {
                Ok(_) => {}
                Err(err) if ReconciliationEngine::projection_read_budget_is_deferred(&err) => {
                        deferred!("projection_read_budget");
                }
                Err(err) if is_transient_write_error(&err) => {
                    deferred!("local_pressure");
                }
                Err(err) => return Err(err),
            }
            if std::time::Instant::now() >= candidate_hydration_deadline {
                deferred!("local_pressure");
            }
        }
        if std::time::Instant::now() >= candidate_hydration_deadline {
            deferred!("local_pressure");
        }
        // This indexed eligibility probe is deliberately smaller than the
        // prioritized Research sweep. A deadline here must not turn due
        // Research into a precondition for main settlement: reserve
        // conservatively and select the full sweep only after main durable
        // finalization.
        //
        // The reserve only buys a second outbound request for Research when the
        // scheduler reports that the next automatic slot can serve Research.
        // When that slot belongs to Main, spending one request on a single
        // candidate and keeping the other for a sweep that will never run
        // starves both lanes inside the same budget.
        let mut research_reservation_read_budget_deferred = false;
        let research_reservation_required = claimed_job.is_none()
            && research_channel.bypass_reserves_research_followup()
            && match self
                .store()?
                .has_due_upstream_reconciliation_research()
                .await
            {
                Ok(due) => due,
                Err(err) if ReconciliationEngine::projection_read_budget_is_deferred(&err) => {
                    research_reservation_read_budget_deferred = true;
                    tracing::debug!(
                        component = "reconciliation",
                        event = "research_reservation_unknown",
                        "Research eligibility could not be read before main settlement; retaining the bounded reserve"
                    );
                    true
                }
                Err(err) if is_transient_write_error(&err) => {
                    tracing::debug!(
                        component = "reconciliation",
                        event = "research_reservation_unknown",
                        "Research eligibility could not be read before main settlement; retaining the bounded reserve"
                    );
                    true
                }
                Err(err) => return Err(err),
            };
        if std::time::Instant::now() >= candidate_hydration_deadline {
            let defer_reason = if research_reservation_read_budget_deferred {
                "projection_read_budget"
            } else {
                "local_pressure"
            };
            deferred!(defer_reason);
        }
        let ReconciliationRemoteBudget {
            main_remote_deadline,
            main_finalization_deadline,
        } = ReconciliationRemoteBudget::with_due_research_reserve(
            research_reservation_required,
            remote_request_deadline,
            finalization_deadline,
            std::time::Duration::from_secs(Self::RECONCILIATION_RESEARCH_SWEEP_BUDGET_SECS),
            std::time::Duration::from_secs(Self::RECONCILIATION_FINALIZATION_HEADROOM_SECS),
        );
        tracing::debug!(
            component = "reconciliation",
            event = "run_started",
            elapsed_ms = 0_u64,
            job_type = "upstream_reconciliation",
            candidate_count,
            recent_lane_budget,
            backlog_lane_budget,
            candidate_recent_count = recent_candidate_count,
            candidate_backlog_count = backlog_candidate_count,
            research_channel = ?research_channel,
            research_polled_count = 0_i64,
            research_terminal_count = 0_i64,
            research_pending_count = 0_i64,
            research_retry_count = 0_i64,
            research_skipped_cooldown_count = 0_i64,
            research_reservation_required,
        );
        let hydrate_ms = started_at.elapsed().as_millis().min(i64::MAX as u128) as i64;
        let result = async {
            let mut settled = 0_i64;
            let mut completed = 0_i64;
            let mut no_adjustment = 0_i64;
            let mut observed_terminal = 0_i64;
            let mut transport_failure_windows = 0_i64;
            let mut last_transport_kind = None::<&'static str>;
            let mut semantic_failure_windows = 0_i64;
            let mut settled_recent = 0_i64;
            let mut settled_backlog = 0_i64;
            let mut upstream_429_retry_windows = 0_i64;
            let mut local_usage_rate_limit_windows = 0_i64;
            let mut other_retry_windows = 0_i64;
            let mut key_backoff_window_count = 0_i64;
            let mut skipped_by_key_backoff = 0_i64;
            let mut key_cooldown_deferred = false;
            let mut attempted_candidate_count = 0_i64;
            let mut remote_request_count = 0_i64;
            let mut main_remote_budget_deferred = false;
            let mut budget_exhausted = preparation_budget_exhausted;
            let mut cooling_keys = HashSet::<String>::new();
            // Keep cooldowns at key granularity while this run progresses. A
            // candidate can have several upstream keys; a cooling key must not
            // prevent healthy siblings from being observed.
            let mut key_cooldown_untils = active_key_cooldowns
                .iter()
                .map(|(key_id, state)| (key_id.clone(), state.cooldown_until))
                .collect::<std::collections::HashMap<_, _>>();
            let mut remote_request_started = false;
            let mut first_remote_ms = None;
            let remote_phase_started = std::time::Instant::now();
            let mut remote_attempt_limit_reached = false;
            let mut partial_key_observations = 0_i64;
            let mut multi_key_pending = 0_i64;
            let mut resumed_run = false;
            let mut generation_changed = false;
            let mut observed_candidates = Vec::<(
                UpstreamReconciliationCandidate,
                i64,
                bool,
                i64,
            )>::new();
            'candidates: for (index, candidate) in candidates.iter().cloned().enumerate() {
                if budget_exhausted {
                    break;
                }
                if std::time::Instant::now() >= main_remote_deadline {
                    budget_exhausted = true;
                    break;
                }
                let in_recent_lane = index < recent_candidate_count as usize;
                let work_generation = work_generation_by_candidate
                    .get(&(candidate.token_id.clone(), candidate.period_code.clone()))
                    .copied()
                    .ok_or_else(|| {
                        ProxyError::Other(
                            "missing reconciliation work generation for candidate".to_string(),
                        )
                    })?;
                let key_ids = key_ids_by_candidate
                    .get(&(candidate.token_id.clone(), candidate.period_code.clone()))
                    .cloned()
                    .unwrap_or_default();
                let observed_key_usage = self
                    .store()?
                    .reconciliation_key_observations(&candidate, work_generation, &key_ids)
                    .await?;
                if !remote_request_started
                    && std::time::Instant::now() >= preparation_deadline
                {
                    budget_exhausted = true;
                    break 'candidates;
                }
                resumed_run |= !observed_key_usage.is_empty();
                let mut upstream_usage = observed_key_usage
                    .values()
                    .copied()
                    .fold(0_i64, |total, usage| total.saturating_add(usage));
                let mut retry_at = None;
                let mut retry_reason = None;
                let mut retry_key_id = None;
                let mut retry_outcome = None;
                let mut candidate_attempted = false;
                let key_count = key_ids.len();
                let mut successful_key_count = observed_key_usage.len();
                if key_count == 0 {
                    other_retry_windows += 1;
                    self.store()?
                        .mark_reconciliation_retry(
                            &candidate,
                            "waiting",
                            self.backend_time.now_ts().saturating_add(900),
                            Some(RECONCILIATION_RETRY_REASON_MISSING_ELIGIBLE_UPSTREAM_KEY),
                            RECONCILIATION_OUTCOME_MISSING_ELIGIBLE_UPSTREAM_KEY,
                            Some(ReconciliationWorkFence {
                                work_generation,
                                claimed_job,
                            }),
                        )
                        .await?;
                    continue;
                }
                let mut candidate_key_cooldown_until: Option<i64> = None;
                let mut missing_key_ids = Vec::new();
                for key_id in key_ids {
                    if observed_key_usage.contains_key(&key_id) {
                        continue;
                    }
                    if let Some(cooldown_until) = key_cooldown_untils.get(&key_id).copied() {
                        cooling_keys.insert(key_id);
                        candidate_key_cooldown_until = Some(
                            candidate_key_cooldown_until
                                .map_or(cooldown_until, |current| current.min(cooldown_until)),
                        );
                    } else {
                        missing_key_ids.push(key_id);
                    }
                }
                if let Some(cooldown_until) = candidate_key_cooldown_until {
                    skipped_by_key_backoff += 1;
                    earliest_key_cooldown_until = Some(
                        earliest_key_cooldown_until
                            .map_or(cooldown_until, |current| current.min(cooldown_until)),
                    );
                }
                for key_id in missing_key_ids {
                    if remote_request_count >= ReconciliationEngine::MAX_REMOTE_ATTEMPTS {
                        remote_attempt_limit_reached = true;
                        break;
                    }
                    // The two-second limit applies only to local candidate
                    // preparation. Once a remote request has started, allow
                    // the bounded request timeout to finish and use the
                    // separate total-budget deadline for subsequent requests.
                    let reservation_deadline = if candidate_attempted || remote_request_started {
                        main_remote_deadline
                    } else {
                        preparation_deadline
                    };
                    let remote_remaining = main_remote_deadline
                        .saturating_duration_since(std::time::Instant::now());
                    // The first request may only use the part of the window the
                    // second one cannot use: it reserves the shipped per-request
                    // timeout for the follow-up so one slow candidate cannot
                    // hold the admission slot for the whole budget. The last
                    // request may use everything that remains.
                    let Some(request_timeout) =
                        ReconciliationEngine::remote_attempt_timeout(remote_remaining)
                    else {
                        main_remote_budget_deferred = true;
                        budget_exhausted = true;
                        break;
                    };
                    if remote_remaining < request_timeout {
                        main_remote_budget_deferred = true;
                        budget_exhausted = true;
                        break;
                    }
                    let reservation_budget = reservation_deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .min(remote_remaining.saturating_sub(request_timeout));
                    if reservation_budget.is_zero() {
                        main_remote_budget_deferred = true;
                        budget_exhausted = true;
                        break;
                    }
                    let reservation_id = match self
                        .store()?
                        .reserve_upstream_usage_attempt(&key_id)
                        .await?
                    {
                        Ok(reservation_id) => reservation_id,
                        Err(next_attempt_at) => {
                            retry_at = Some(next_attempt_at);
                            retry_reason =
                                Some(RECONCILIATION_RETRY_REASON_LOCAL_USAGE_RATE_LIMIT.to_string());
                            retry_key_id = Some(key_id.clone());
                            retry_outcome = Some(ReconciliationOutcome::LocalPressure);
                            break;
                        }
                    };
                    let mut reservation = UpstreamUsageAttemptReservation::new(
                        Arc::clone(self.store()?),
                        reservation_id,
                    );
                    if !remote_request_started
                        && std::time::Instant::now() >= preparation_deadline
                    {
                        reservation.release().await?;
                        budget_exhausted = true;
                        break 'candidates;
                    }
                    if !candidate_attempted {
                        attempted_candidate_count += 1;
                        candidate_attempted = true;
                    }
                    // The follow-up keeps this run's slot for a second
                    // candidate. Research gets that slot back while the
                    // scheduler still owns a reachable Research reservation,
                    // so the bypass or the next automatic turn can serve it.
                    let allow_main_followup = remote_request_count > 0 && main_followup;
                    remote_request_started = true;
                    if remote_request_count == 0 {
                        first_remote_ms = Some(
                            started_at.elapsed().as_millis().min(i64::MAX as u128) as i64,
                        );
                    }
                    remote_request_count += 1;
                    let usage_result = self
                        .fetch_upstream_project_usage(
                            &key_id,
                            usage_base,
                            &candidate.project_id,
                            &mut reservation,
                            remote_attempt_context
                                .with_attempt_deadline(main_remote_deadline)
                                .with_main_followup(allow_main_followup)
                                .with_request_timeout(request_timeout),
                        )
                        .await;
                    let request_started = usage_result
                        .as_ref()
                        .map(|_| true)
                        .unwrap_or_else(|(_, _, started)| *started);
                    if !request_started {
                        // Rate-attempt rows reserve capacity only for an actual
                        // outbound request. Secret/endpoint/proxy setup and
                        // pre-request deadline failures must release them too.
                        reservation.release().await?;
                        remote_request_count = remote_request_count.saturating_sub(1);
                        if remote_request_count == 0 {
                            remote_request_started = false;
                            first_remote_ms = None;
                        }
                    } else {
                        reservation.disarm();
                    }
                    match usage_result {
                        Err((err, _, _)) if ReconciliationEngine::remote_attempt_is_deferred(&err) =>
                        {
                            // Admission failure means no outbound request was made. Keep
                            // metrics and retry semantics distinct from transport/semantic
                            // failures, and let the durable representative retry later.
                            if ReconciliationEngine::remote_attempt_is_stale(&err) {
                                if let Some((job_id, claim_generation)) = claimed_job {
                                    return Err(ProxyError::StaleClaim {
                                        job_id,
                                        claim_generation,
                                    });
                                }
                                budget_exhausted = true;
                                break;
                            }
                            remote_attempt_limit_reached = true;
                            main_remote_budget_deferred = true;
                            budget_exhausted = true;
                            break;
                        }
                        Err((err, retry_after, _))
                            if ReconciliationEngine::is_remote_request_timeout(&err) =>
                        {
                            // A request cut short by its own window is a
                            // transport failure for this candidate only. A
                            // timeout before the request left this process
                            // stays an admission defer. Later candidates keep
                            // the rest of the remote budget either way.
                            if request_started {
                                transport_failure_windows += 1;
                            } else {
                                remote_attempt_limit_reached = true;
                                main_remote_budget_deferred = true;
                            }
                            last_transport_kind = Some(TransportFailureKind::Timeout.as_str());
                            retry_reason = Some("transport_failure".to_string());
                            retry_key_id = Some(key_id.clone());
                            retry_outcome = Some(ReconciliationOutcome::TransportFailure);
                            retry_at = if remote_attempt_limit_reached {
                                None
                            } else {
                                retry_after
                            };
                            break;
                        }
                        Ok(usage) => {
                            upstream_usage = upstream_usage.saturating_add(usage);
                            successful_key_count += 1;
                            let persisted = self
                                .store()?
                                .persist_reconciliation_key_observations(
                                    &candidate,
                                    work_generation,
                                    &[ReconciliationKeyObservation {
                                        key_id: key_id.clone(),
                                        upstream_usage: usage,
                                    }],
                                    Some(ReconciliationWorkFence {
                                        work_generation,
                                        claimed_job,
                                    }),
                                )
                                .await?;
                            match persisted {
                                ReconciliationKeyObservationPersistOutcome::Persisted => {}
                                ReconciliationKeyObservationPersistOutcome::StaleClaim => {
                                    if let Some((job_id, claim_generation)) = claimed_job {
                                        return Err(ProxyError::StaleClaim {
                                            job_id,
                                            claim_generation,
                                        });
                                    }
                                    budget_exhausted = true;
                                    break;
                                }
                                ReconciliationKeyObservationPersistOutcome::StaleGeneration => {
                                    generation_changed = true;
                                    budget_exhausted = true;
                                    break 'candidates;
                                }
                            }
                            if key_count > 1 {
                                partial_key_observations =
                                    partial_key_observations.saturating_add(1);
                            }
                        }
                        Err((err, upstream_retry_at, _)) => {
                            let outcome = if matches!(
                                &err,
                                ProxyError::UsageHttp { status, .. }
                                    if *status == reqwest::StatusCode::TOO_MANY_REQUESTS
                            ) {
                                ReconciliationOutcome::Upstream429
                            } else if ReconciliationEngine::is_transport_failure(&err) {
                                transport_failure_windows += 1;
                                ReconciliationOutcome::TransportFailure
                            } else if !matches!(&err, ProxyError::UsageHttp { status, .. } if *status == reqwest::StatusCode::TOO_MANY_REQUESTS) {
                                semantic_failure_windows += 1;
                                ReconciliationOutcome::SemanticFailure
                            } else {
                                ReconciliationOutcome::SemanticFailure
                            };
                            retry_at = upstream_retry_at;
                            if outcome == ReconciliationOutcome::Upstream429 && key_count > 1 {
                                // A 429 belongs to the key that returned it. Persist its
                                // cooldown, then let healthy siblings use the remaining
                                // request budget in this same candidate.
                                ensure_reconciliation_post_process_reserve(
                                    main_finalization_deadline,
                                )?;
                                let cooldown_until = self
                                    .arm_reconciliation_backoff(
                                        &key_id,
                                        retry_at,
                                        RECONCILIATION_RETRY_REASON_UPSTREAM_429,
                                        claimed_job,
                                    )
                                    .await?;
                                candidate_key_cooldown_until = Some(
                                    candidate_key_cooldown_until
                                        .map_or(cooldown_until, |current| current.min(cooldown_until)),
                                );
                                earliest_key_cooldown_until = Some(
                                    earliest_key_cooldown_until
                                        .map_or(cooldown_until, |current| current.min(cooldown_until)),
                                );
                                upstream_429_retry_windows += 1;
                                key_backoff_window_count += 1;
                                cooling_keys.insert(key_id.clone());
                                key_cooldown_untils.insert(key_id.clone(), cooldown_until);
                                tracing::debug!(
                                    component = "reconciliation",
                                    event = "key_backoff_applied",
                                    elapsed_ms = started_at.elapsed().as_millis() as u64,
                                    job_type = "upstream_reconciliation",
                                    key_id = %key_id,
                                    period_code = %candidate.period_code,
                                    reason_kind = RECONCILIATION_RETRY_REASON_UPSTREAM_429,
                                    cooldown_until,
                                    affected_window_count = 1_i64,
                                );
                                continue;
                            }
                            if outcome == ReconciliationOutcome::TransportFailure {
                                last_transport_kind = Some(
                                    TransportFailureKind::from_proxy_error(&err).as_str(),
                                );
                                retry_reason = Some("transport_failure".to_string());
                            } else if outcome == ReconciliationOutcome::Upstream429 {
                                retry_reason =
                                    Some(RECONCILIATION_RETRY_REASON_UPSTREAM_429.to_string());
                            } else {
                                retry_reason = Some("semantic_failure".to_string());
                            }
                            retry_key_id = Some(key_id.clone());
                            retry_outcome = Some(outcome);
                            break;
                        }
                    }
                }
                if retry_reason.is_some()
                    && let Some(retry_key_id) = retry_key_id
                {
                        if key_count > 1 && successful_key_count < key_count {
                            multi_key_pending = multi_key_pending.saturating_add(1);
                        }
                        if let Some((job_id, claim_generation)) = claimed_job
                            && !self
                                .store()?
                                .scheduled_job_claim_is_current(job_id, claim_generation)
                                .await?
                        {
                            return Err(ProxyError::StaleClaim {
                                job_id,
                                claim_generation,
                            });
                        }
                        let retry_outcome = retry_outcome.unwrap_or(ReconciliationOutcome::SemanticFailure);
                        let reason_kind = match retry_outcome {
                            ReconciliationOutcome::Upstream429 => {
                                RECONCILIATION_RETRY_REASON_UPSTREAM_429
                            }
                            ReconciliationOutcome::LocalPressure => {
                                RECONCILIATION_RETRY_REASON_LOCAL_USAGE_RATE_LIMIT
                            }
                            _ => RECONCILIATION_RETRY_REASON_OTHER,
                        };
                        ensure_reconciliation_post_process_reserve(main_finalization_deadline)?;
                        let cooldown_until = if reason_kind
                            == RECONCILIATION_RETRY_REASON_UPSTREAM_429
                        {
                            self.arm_reconciliation_backoff(
                                &retry_key_id,
                                retry_at,
                                reason_kind,
                                claimed_job,
                            )
                            .await?
                        } else {
                            retry_at.unwrap_or_else(|| self.backend_time.now_ts().saturating_add(300))
                        };
                        if reason_kind == RECONCILIATION_RETRY_REASON_UPSTREAM_429 {
                            earliest_key_cooldown_until = Some(
                                earliest_key_cooldown_until
                                    .map_or(cooldown_until, |current| current.min(cooldown_until)),
                            );
                        }
                        self.store()?
                            .mark_reconciliation_retry(
                                &candidate,
                                if reason_kind == RECONCILIATION_RETRY_REASON_UPSTREAM_429 {
                                    RECONCILIATION_STATUS_RATE_LIMITED
                                } else {
                                    "waiting"
                                },
                                cooldown_until,
                                Some(reason_kind),
                                retry_outcome.as_str(),
                                Some(ReconciliationWorkFence {
                                    work_generation,
                                    claimed_job,
                                }),
                            )
                            .await?;
                        let affected_window_count = 1_i64;
                        match reason_kind {
                            RECONCILIATION_RETRY_REASON_UPSTREAM_429 => {
                                upstream_429_retry_windows += affected_window_count;
                            }
                            RECONCILIATION_RETRY_REASON_LOCAL_USAGE_RATE_LIMIT => {
                                local_usage_rate_limit_windows += affected_window_count;
                            }
                            _ => {
                                other_retry_windows += affected_window_count;
                            }
                        }
                        if reason_kind == RECONCILIATION_RETRY_REASON_UPSTREAM_429 {
                            key_backoff_window_count += affected_window_count;
                            cooling_keys.insert(retry_key_id.clone());
                            key_cooldown_untils.insert(retry_key_id.clone(), cooldown_until);
                        }
                        tracing::debug!(
                            component = "reconciliation",
                            event = "key_backoff_applied",
                            elapsed_ms = started_at.elapsed().as_millis() as u64,
                            job_type = "upstream_reconciliation",
                            key_id = %retry_key_id,
                            period_code = %candidate.period_code,
                            reason_kind,
                            cooldown_until,
                            affected_window_count,
                        );
                    continue;
                }
                if successful_key_count != key_count
                    && !remote_attempt_limit_reached
                    && !budget_exhausted
                    && retry_reason.is_none()
                    && let Some(cooldown_until) = candidate_key_cooldown_until
                {
                    key_cooldown_deferred = true;
                    if key_count > 1 {
                        multi_key_pending = multi_key_pending.saturating_add(1);
                    }
                    self.store()?
                        .mark_reconciliation_retry(
                            &candidate,
                            "waiting",
                            cooldown_until,
                            Some(RECONCILIATION_RETRY_REASON_KEY_COOLDOWN),
                            RECONCILIATION_OUTCOME_KEY_COOLDOWN,
                            Some(ReconciliationWorkFence {
                                work_generation,
                                claimed_job,
                            }),
                        )
                        .await?;
                    continue;
                }
                if key_count > 1 && successful_key_count != key_count && remote_attempt_limit_reached {
                    multi_key_pending = multi_key_pending.saturating_add(1);
                    remote_attempt_limit_reached = true;
                    budget_exhausted = true;
                    other_retry_windows += 1;
                    self.store()?
                        .mark_reconciliation_retry(
                            &candidate,
                            "waiting",
                            self.backend_time.now_ts().saturating_add(
                                ReconciliationEngine::DEFER_RETRY_DELAY_SECS,
                            ),
                            Some(RECONCILIATION_RETRY_REASON_REMOTE_ATTEMPT_BUDGET),
                            RECONCILIATION_OUTCOME_REMOTE_ATTEMPT_BUDGET,
                            Some(ReconciliationWorkFence {
                                work_generation,
                                claimed_job,
                            }),
                        )
                        .await?;
                    break 'candidates;
                }
                if successful_key_count != key_count {
                    if key_count > 1 {
                        multi_key_pending = multi_key_pending.saturating_add(1);
                    }
                    // A candidate with no observations (or with only a partial
                    // observation set) must never enter finalization. The remote
                    // cap and the cooperative deadline can both leave a later
                    // single-key candidate here after the loop has stopped.
                    budget_exhausted = true;
                    break 'candidates;
                }
                observed_candidates.push((candidate, upstream_usage, in_recent_lane, work_generation));
            }
            // Billing can become charged while the remote request is in flight. The
            // source-phase batch above proves that BillingHydrate fits its native
            // deadline before any HTTP starts. Re-read each observed candidate here
            // through the bounded finalization connection so settlement uses the
            // post-observation ledger state without a post-request source deadline.
            if !observed_candidates.is_empty() {
                // A later remote request may exhaust the main budget after an earlier
                // request has already succeeded. Do not let that later timeout discard
                // observations that still fit the bounded finalization window.
                let finalization = ReconciliationEngine::finalize_observed_candidates(
                    self,
                    observed_candidates,
                    main_finalization_deadline,
                    claimed_job,
                )
                .await?;
                settled += finalization.settled;
                completed += finalization.completed;
                no_adjustment += finalization.no_adjustment;
                observed_terminal += finalization.observed;
                settled_recent += finalization.settled_recent;
                settled_backlog += finalization.settled_backlog;
                budget_exhausted |= finalization.budget_exhausted;
            }
            Ok::<ReconciliationRunResult, ProxyError>(ReconciliationRunResult {
                settled,
                completed,
                no_adjustment,
                observed: observed_terminal,
                transport_failure_windows,
                last_transport_kind,
                semantic_failure_windows,
                settled_recent,
                settled_backlog,
                upstream_429_retry_windows,
                local_usage_rate_limit_windows,
                other_retry_windows,
                key_backoff_window_count,
                skipped_by_key_backoff,
                earliest_key_cooldown_until,
                key_cooldown_deferred,
                attempted_candidate_count,
                main_remote_request_count: remote_request_count,
                main_remote_budget_deferred,
                budget_exhausted,
                remote_attempt_limit_reached,
                hydrate_ms,
                first_remote_ms,
                remote_ms: remote_phase_started
                    .elapsed()
                    .as_millis()
                    .min(i64::MAX as u128) as i64,
                partial_key_observations,
                multi_key_pending,
                resumed_runs: i64::from(resumed_run),
                generation_changed,
            })
        }
        .await;
        if matches!(result.as_ref(), Err(ProxyError::StaleClaim { .. })) {
            return Ok(ClaimedReconciliationRunOutcome::StaleClaim);
        }
        if claimed_job.is_some() && result.as_ref().is_ok_and(|value| value.generation_changed) {
            tracing::debug!(
                component = "reconciliation",
                event = "generation_changed_during_observation",
                "reconciliation claim remains current but its work generation changed; deferring for a fenced continuation"
            );
            deferred!(RECONCILIATION_RETRY_REASON_GENERATION_CHANGED);
        }
        if let Some((job_id, claim_generation)) = claimed_job
            && !self
                .store()?
                .scheduled_job_claim_is_current(job_id, claim_generation)
                .await?
        {
            tracing::debug!(
                component = "reconciliation",
                event = "stale_claim_rejected",
                job_id,
                claim_generation,
            );
            return Ok(ClaimedReconciliationRunOutcome::StaleClaim);
        }
        let main_budget_exhausted = result
            .as_ref()
            .map(|value| value.budget_exhausted)
            .unwrap_or(true);
        if !self.persist_main_reconciliation_marker().await? {
            deferred!("local_pressure");
        }
        let research_started_at = std::time::Instant::now();
        let mut research_defer_reason: Option<&'static str> = None;
        let remote_attempt_budget_deferred = claimed_job.is_some()
            && result
                .as_ref()
                .is_ok_and(|value| {
                    value.remote_attempt_limit_reached || value.main_remote_budget_deferred
                });
        let main_remote_budget_deferred = result
            .as_ref()
            .is_ok_and(|value| value.main_remote_budget_deferred);
        let main_key_cooldown_deferred = result
            .as_ref()
            .is_ok_and(|value| value.key_cooldown_deferred);
        if remote_attempt_budget_deferred {
            // Main work has durable partial observations but still needs one or
            // more keys. Do not let Research consume the remaining dispatch
            // turn before the candidate can resume on its own continuation.
            research_defer_reason = Some(RECONCILIATION_RETRY_REASON_REMOTE_ATTEMPT_BUDGET);
        }
        let research_page = if result.is_ok()
            && projection_accepted_progress
            && research_reservation_required
            && !self.sqlite_maintenance_runs_shutting_down()
            && !(remote_attempt_budget_deferred || main_remote_budget_deferred)
        {
            match self
                .store()?
                .next_upstream_reconciliation_research_candidates(80)
                .await
            {
                Ok(page) => page,
                Err(err) if ReconciliationEngine::projection_read_budget_is_deferred(&err) => {
                    research_defer_reason = Some("research_read_budget");
                    crate::store::UpstreamReconciliationResearchCandidatePage::empty()
                }
                Err(err) if is_transient_write_error(&err) => {
                    research_defer_reason = Some("research_local_pressure");
                    tracing::debug!(
                        component = "reconciliation",
                        event = "research_sweep_deferred",
                        reason = "local_pressure",
                        err = %err,
                    );
                    crate::store::UpstreamReconciliationResearchCandidatePage::empty()
                }
                Err(err) => return Err(err),
            }
        } else {
            crate::store::UpstreamReconciliationResearchCandidatePage::empty()
        };
        let research_candidates = research_page.candidates.clone();
        let research = if result.is_ok() && !research_candidates.is_empty() {
            let research_deadline = remote_request_deadline.min(
                std::time::Instant::now()
                    + std::time::Duration::from_secs(Self::RECONCILIATION_RESEARCH_SWEEP_BUDGET_SECS),
            );
            match self
                .run_research_terminal_sweep(
                    usage_base,
                    &started_at,
                    research_deadline,
                    research_candidates,
                    claimed_job,
                    remote_attempt_context,
                )
                .await
            {
                Ok(research) => research,
                Err(ProxyError::StaleClaim {
                    job_id,
                    claim_generation,
                }) => {
                    tracing::debug!(
                        component = "reconciliation",
                        event = "stale_claim_rejected",
                        job_id,
                        claim_generation,
                    );
                    return Ok(ClaimedReconciliationRunOutcome::StaleClaim);
                }
                Err(err) if ReconciliationEngine::projection_read_budget_is_deferred(&err) => {
                    research_defer_reason = Some("research_read_budget");
                    ResearchSweepOutcome {
                        budget_exhausted: true,
                        ..ResearchSweepOutcome::default()
                    }
                }
                Err(err) if is_transient_write_error(&err) => {
                    research_defer_reason = Some("research_local_pressure");
                    tracing::debug!(
                        component = "reconciliation",
                        event = "research_sweep_deferred",
                        reason = "local_pressure",
                        err = %err,
                    );
                    ResearchSweepOutcome {
                        budget_exhausted: true,
                        ..ResearchSweepOutcome::default()
                    }
                }
                Err(err) => return Err(err),
            }
        } else {
            ResearchSweepOutcome {
                budget_exhausted: main_budget_exhausted,
                cursor_ready: true,
                ..ResearchSweepOutcome::default()
            }
        };
        if research.remote_attempt_budget_deferred && research_defer_reason.is_none() {
            research_defer_reason = Some(RECONCILIATION_RETRY_REASON_REMOTE_ATTEMPT_BUDGET);
        }
        let key_cooldown_retry_at = result
            .as_ref()
            .ok()
            .and_then(|value| value.earliest_key_cooldown_until)
            .into_iter()
            .chain(research.earliest_cooldown_until)
            .filter(|until| *until > self.backend_time.now_ts())
            .min();
        let no_remote_attempts = result
            .as_ref()
            .is_ok_and(|value| value.main_remote_request_count == 0)
            && research.polled == 0;
        let no_retry_or_terminal = result.as_ref().is_ok_and(|value| {
            value.upstream_429_retry_windows == 0
                && value.local_usage_rate_limit_windows == 0
                && value.other_retry_windows == 0
                && value.transport_failure_windows == 0
                && value.semantic_failure_windows == 0
                && !value.remote_attempt_limit_reached
        }) && research.retries == 0
            && research.terminal == 0
            && research.pending == 0;
        let key_cooldown_only = no_remote_attempts
            && no_retry_or_terminal
            && (result
                .as_ref()
                .is_ok_and(|value| value.skipped_by_key_backoff > 0)
                || research.skipped_cooldown > 0);
        if research_defer_reason.is_none()
            && key_cooldown_only
            && key_cooldown_retry_at.is_some()
        {
            research_defer_reason = Some(RECONCILIATION_RETRY_REASON_KEY_COOLDOWN);
        }
        let research_made_progress = research.polled > 0;
        if research_defer_reason.is_none()
            && main_key_cooldown_deferred
            && !research_made_progress
            && key_cooldown_retry_at.is_some()
        {
            research_defer_reason = Some(RECONCILIATION_RETRY_REASON_KEY_COOLDOWN);
        }
        // The unclaimed compatibility entry point returns the terminal work
        // observed during this invocation. It must not discard that count just
        // because another candidate remains deferred on a key cooldown; the
        // durable scheduler path still returns the typed defer below.
        let terminal_work_completed = result.as_ref().is_ok_and(|value| {
            value.settled.saturating_add(value.no_adjustment).saturating_add(value.observed) > 0
        }) || research.terminal > 0;
        if claimed_job.is_none()
            && terminal_work_completed
            && research_defer_reason == Some(RECONCILIATION_RETRY_REASON_KEY_COOLDOWN)
        {
            research_defer_reason = None;
        }
        if research_defer_reason.is_none() && !research.cursor_ready {
            research_defer_reason = Some("research_budget");
        }
        if research_defer_reason.is_none()
            && research_reservation_required
            && !self.sqlite_maintenance_runs_shutting_down()
            && self.finish_research_cursor(&research_page, claimed_job, &mut research_defer_reason).await?
        {
            return Ok(ClaimedReconciliationRunOutcome::StaleClaim);
        }
        let research_ms = research_started_at
            .elapsed()
            .as_millis()
            .min(i64::MAX as u128) as i64;
        // Do the only cooperative deadline check before any post-processing
        // write. Once durable work begins, do not turn a partially applied
        // sequence into a second local-pressure transition.
        ensure_reconciliation_post_process_reserve(post_process_deadline)?;
        match result {
            Ok(ReconciliationRunResult {
                settled,
                completed,
                no_adjustment,
                observed,
                transport_failure_windows,
                last_transport_kind,
                semantic_failure_windows,
                settled_recent,
                settled_backlog,
                upstream_429_retry_windows,
                local_usage_rate_limit_windows,
                other_retry_windows,
                key_backoff_window_count,
                skipped_by_key_backoff,
                earliest_key_cooldown_until: _,
                key_cooldown_deferred: _,
                attempted_candidate_count,
                main_remote_request_count,
                main_remote_budget_deferred: _,
                mut budget_exhausted,
                remote_attempt_limit_reached,
                hydrate_ms,
                first_remote_ms,
                remote_ms,
                partial_key_observations,
                multi_key_pending,
                resumed_runs,
                generation_changed: _,
            }) => {
                let remote_attempt_metrics = remote_attempt_admission
                    .as_ref()
                    .map(|controller| controller.metrics());
                let remote_wait_ms = remote_attempt_metrics
                    .zip(remote_attempt_metrics_started)
                    .map(|(current, started)| {
                        current.total_wait_ms.saturating_sub(started.total_wait_ms)
                    })
                    .unwrap_or_default();
                let remote_hold_ms = remote_attempt_metrics
                    .zip(remote_attempt_metrics_started)
                    .map(|(current, started)| {
                        current.total_hold_ms.saturating_sub(started.total_hold_ms)
                    })
                    .unwrap_or_default();
                // The cap stops partial settlement, but it is not a time or local
                // preparation budget exhaustion in the persisted observation.
                // The research sweep has its own small post-settlement budget;
                // exhausting it must not pretend that primary work was starved.
                budget_exhausted &= !remote_attempt_limit_reached;
                tracing::debug!(
                    component = "reconciliation",
                    event = "run_completed",
                    elapsed_ms = started_at.elapsed().as_millis() as u64,
                    job_type = "upstream_reconciliation",
                    candidate_count,
                    attempted_candidate_count,
                    main_remote_request_count,
                    settled_count = settled,
                    recent_lane_budget,
                    backlog_lane_budget,
                    candidate_recent_count = recent_candidate_count,
                    candidate_backlog_count = backlog_candidate_count,
                    settled_recent_count = settled_recent,
                    settled_backlog_count = settled_backlog,
                    rate_limited_429_count = upstream_429_retry_windows,
                    rate_limited_local_usage_count = local_usage_rate_limit_windows,
                    rate_limited_other_count = other_retry_windows,
                    key_backoff_window_count,
                    skipped_by_key_backoff,
                    research_polled_count = research.polled,
                    research_terminal_count = research.terminal,
                    research_pending_count = research.pending,
                    research_retry_count = research.retries,
                    research_skipped_cooldown_count = research.skipped_cooldown,
                    research_budget_exhausted = research.budget_exhausted,
                    research_reservation_required,
                    research_reserved_ms = if research_reservation_required {
                        Self::RECONCILIATION_RESEARCH_SWEEP_BUDGET_SECS * 1_000
                    } else {
                        0
                    },
                    budget_exhausted,
                    remote_wait_ms,
                    remote_hold_ms,
                );
                let (
                    _previous_duration_ms,
                    _previous_attempted,
                    _previous_settled,
                    _previous_no_adjustment,
                    _previous_upstream_429,
                    previous_budget_exhausted,
                ) = await_reconciliation_post_process(
                    post_process_deadline,
                    self.store()?.upstream_reconciliation_last_run_stats(),
                )
                .await?;
                let observation_result = await_reconciliation_post_process(
                    post_process_deadline,
                    self.store()?.record_upstream_reconciliation_run_stats(
                        started_at.elapsed().as_millis().min(i64::MAX as u128) as i64,
                        attempted_candidate_count,
                        settled,
                        no_adjustment,
                        upstream_429_retry_windows,
                        budget_exhausted,
                    ),
                )
                .await;
                match observation_result {
                    Ok(()) => {}
                    Err(ProxyError::StaleClaim { .. }) => {
                        return Ok(ClaimedReconciliationRunOutcome::StaleClaim);
                    }
                    Err(err) => return Err(err),
                }
                if budget_exhausted && !previous_budget_exhausted {
                    tracing::warn!(
                        component = "reconciliation",
                        event = "budget_exhausted",
                        job_type = "upstream_reconciliation",
                        elapsed_ms = started_at.elapsed().as_millis() as u64,
                        candidate_count,
                        attempted_candidate_count,
                    );
                } else if !budget_exhausted && previous_budget_exhausted {
                    tracing::warn!(
                        component = "reconciliation",
                        event = "budget_recovered",
                        job_type = "upstream_reconciliation",
                        elapsed_ms = started_at.elapsed().as_millis() as u64,
                    );
                }
                let upstream_429_observed = upstream_429_retry_windows > 0;
                let local_pressure = local_usage_rate_limit_windows > 0
                    || research_defer_reason == Some("research_local_pressure")
                    || (!main_remote_budget_deferred
                        && (candidate_count > 0 || preparation_budget_exhausted)
                        && attempted_candidate_count == 0
                        && budget_exhausted);
                let reconciliation_outcome = ReconciliationEngine::outcome(
                    settled,
                    no_adjustment,
                    observed,
                    upstream_429_observed,
                    local_pressure,
                    transport_failure_windows > 0,
                    semantic_failure_windows > 0,
                );
                let (_, previous_local_backoff_level, _) = await_reconciliation_post_process(
                    post_process_deadline,
                    self.store()?.upstream_reconciliation_local_backoff_state(),
                )
                .await?;
                let (local_pressure_streak, local_backoff_level, local_backoff_until) =
                    if local_pressure {
                        let now = self.backend_time.now_ts();
                        match claimed_job {
                            Some((job_id, claim_generation)) => {
                                await_reconciliation_post_process(
                                    post_process_deadline,
                                    self.store()?
                                        .update_upstream_reconciliation_local_backoff_claimed(
                                            true,
                                            now,
                                            job_id,
                                            claim_generation,
                                        ),
                                )
                                .await?
                            }
                            None => {
                                await_reconciliation_post_process(
                                    post_process_deadline,
                                    self.store()?
                                        .update_upstream_reconciliation_local_backoff(true, now),
                                )
                                .await?
                            }
                        }
                    } else if projection_accepted_progress
                        || reconciliation_outcome.is_some_and(ReconciliationEngine::clears_local_pressure)
                    {
                        let now = self.backend_time.now_ts();
                        match claimed_job {
                            Some((job_id, claim_generation)) => {
                                await_reconciliation_post_process(
                                    post_process_deadline,
                                    self.store()?
                                        .update_upstream_reconciliation_local_backoff_claimed(
                                            false,
                                            now,
                                            job_id,
                                            claim_generation,
                                        ),
                                )
                                .await?
                            }
                            None => {
                                await_reconciliation_post_process(
                                    post_process_deadline,
                                    self.store()?.update_upstream_reconciliation_local_backoff(
                                        false, now,
                                    ),
                                )
                                .await?
                            }
                        }
                    } else {
                        self.store()?.upstream_reconciliation_local_backoff_state().await?
                    };
                if local_backoff_level > previous_local_backoff_level {
                    tracing::warn!(
                        component = "reconciliation",
                        event = "local_backoff_applied",
                        job_type = "upstream_reconciliation",
                        pressure_streak = local_pressure_streak,
                        backoff_level = local_backoff_level,
                        backoff_until = local_backoff_until,
                        candidate_count,
                        budget_exhausted,
                    );
                } else if previous_local_backoff_level > 0 && local_backoff_level == 0 {
                    tracing::warn!(
                        component = "reconciliation",
                        event = "local_backoff_recovered",
                        job_type = "upstream_reconciliation",
                    );
                }
                let finalization_ms = started_at
                    .elapsed()
                    .as_millis()
                    .min(i64::MAX as u128) as i64
                    - hydrate_ms
                    - remote_ms
                    - research_ms;
                let next_retry_at = [local_backoff_until, key_cooldown_retry_at.unwrap_or_default()]
                    .into_iter()
                    .filter(|value| *value > self.backend_time.now_ts())
                    .chain(remote_attempt_budget_deferred.then(|| {
                        self.backend_time
                            .now_ts()
                            .saturating_add(ReconciliationEngine::DEFER_RETRY_DELAY_SECS)
                    }))
                    .max();
                await_reconciliation_post_process(
                    post_process_deadline,
                    self.store()?.record_upstream_reconciliation_engine_observation(
                        ReconciliationRunObservationWrite {
                            claimed_job,
                            mode: run_mode,
                            hydrate_ms,
                            first_remote_ms,
                            remote_ms,
                            finalization_ms: finalization_ms.max(0),
                            research_ms,
                            settled,
                            no_adjustment,
                            observed,
                            upstream_429: upstream_429_retry_windows,
                            transport_failure: transport_failure_windows,
                            semantic_failure: semantic_failure_windows,
                            local_pressure: i64::from(local_pressure),
                            partial_key_observations,
                            multi_key_pending,
                            remote_attempt_budget_defers: i64::from(remote_attempt_budget_deferred),
                            resumed_runs,
                            terminal_runs: settled
                                .saturating_add(no_adjustment)
                                .saturating_add(observed),
                            last_transport_kind,
                            last_retryable_outcome: reconciliation_outcome
                                .filter(|outcome| {
                                    matches!(
                                        outcome,
                                        ReconciliationOutcome::Upstream429
                                            | ReconciliationOutcome::TransportFailure
                                            | ReconciliationOutcome::SemanticFailure
                                            | ReconciliationOutcome::LocalPressure
                                    )
                                })
                                .map(ReconciliationOutcome::as_str)
                                .or_else(|| {
                                    remote_attempt_budget_deferred
                                        .then_some(RECONCILIATION_OUTCOME_REMOTE_ATTEMPT_BUDGET)
                                }),
                            continuation_reason: research_defer_reason
                                .or_else(|| reconciliation_outcome.map(|value| value.as_str())),
                            next_retry_at,
                        },
                    ),
                )
                .await?;
                if should_emit_reconciliation_summary(self.backend_time.now_ts()) {
                    tracing::info!(
                        component = "reconciliation",
                        event = "run_summary",
                        job_type = "upstream_reconciliation",
                        elapsed_ms = started_at.elapsed().as_millis() as u64,
                        candidate_count,
                        attempted_candidate_count,
                        main_remote_request_count,
                        settled_count = settled,
                        completed_count = completed,
                        no_adjustment_count = no_adjustment,
                        observed_count = observed,
                        partial_key_observations,
                        multi_key_pending,
                        remote_attempt_budget_defers = i64::from(remote_attempt_budget_deferred),
                        resumed_runs,
                        rate_limited_429_count = upstream_429_retry_windows,
                        transport_failure_count = transport_failure_windows,
                        semantic_failure_count = semantic_failure_windows,
                        local_pressure_count = i64::from(local_pressure),
                        hydrate_ms,
                        first_remote_ms,
                        remote_ms,
                        finalization_ms = finalization_ms.max(0),
                        research_ms,
                        research_reservation_required,
                        research_reserved_ms = if research_reservation_required {
                            Self::RECONCILIATION_RESEARCH_SWEEP_BUDGET_SECS * 1_000
                        } else {
                            0
                        },
                        reconciliation_source_read_ms = 0,
                        reconciliation_source_read_deadline_count = 0,
                        reconciliation_operation_connection_cache_write_pages = "unknown",
                        remote_wait_ms,
                        remote_hold_ms,
                        remote_active_attempts = remote_attempt_metrics
                            .map(|metrics| metrics.active_attempts)
                            .unwrap_or_default(),
                        continuation_reason = research_defer_reason
                            .or_else(|| reconciliation_outcome.map(|value| value.as_str())),
                        next_retry_at,
                        budget_exhausted,
                    );
                }
                if let Some(reason) = research_defer_reason {
                    tracing::debug!(
                        component = "reconciliation",
                        event = "research_sweep_deferred",
                        reason,
                    );
                    let retry_at = (reason == RECONCILIATION_RETRY_REASON_KEY_COOLDOWN)
                        .then_some(key_cooldown_retry_at)
                        .flatten()
                        .unwrap_or_else(|| {
                            self.backend_time
                                .now_ts()
                                .saturating_add(ReconciliationEngine::DEFER_RETRY_DELAY_SECS)
                        });
                    deferred!(reason, retry_at);
                }
                Ok(ClaimedReconciliationRunOutcome::Completed {
                    settled,
                    no_adjustment,
                    observed,
                })
            }
            Err(err) if ReconciliationEngine::projection_read_budget_is_deferred(&err) => {
                tracing::debug!(
                    component = "reconciliation",
                    event = "preparation_deferred",
                    reason = "projection_read_budget",
                    "reconciliation source read reached its SQLite budget before a durable boundary"
                );
                Ok(deferred!(value "projection_read_budget"))
            }
            Err(err) if is_transient_write_error(&err) => {
                tracing::debug!(
                    component = "reconciliation",
                    event = "settlement_deferred",
                    reason = "local_pressure",
                    err = %err,
                );
                Ok(deferred!(value "local_pressure"))
            }
            Err(err) => {
                tracing::warn!(
                    component = "reconciliation",
                    event = "run_completed",
                    elapsed_ms = started_at.elapsed().as_millis() as u64,
                    job_type = "upstream_reconciliation",
                    candidate_count,
                    settled_count = 0_i64,
                    recent_lane_budget,
                    backlog_lane_budget,
                    candidate_recent_count = recent_candidate_count,
                    candidate_backlog_count = backlog_candidate_count,
                    settled_recent_count = 0_i64,
                    settled_backlog_count = 0_i64,
                    rate_limited_429_count = 0_i64,
                    rate_limited_local_usage_count = 0_i64,
                    rate_limited_other_count = 0_i64,
                    key_backoff_window_count = 0_i64,
                    skipped_by_key_backoff = 0_i64,
                    research_polled_count = research.polled,
                    research_terminal_count = research.terminal,
                    research_pending_count = research.pending,
                    research_retry_count = research.retries,
                    research_skipped_cooldown_count = research.skipped_cooldown,
                    err = %err,
                );
                Err(err)
            }
        }
    }

    /// List keys whose quota hasn't been synced within `older_than_secs` seconds (or never).
    pub async fn list_keys_pending_quota_sync(
        &self,
        older_than_secs: i64,
    ) -> Result<Vec<String>, ProxyError> {
        self.store()?
            .list_keys_pending_quota_sync(older_than_secs)
            .await
    }

    pub async fn list_keys_pending_hot_quota_sync(
        &self,
        active_within_secs: i64,
        stale_after_secs: i64,
    ) -> Result<Vec<String>, ProxyError> {
        self.store()?
            .list_keys_pending_hot_quota_sync(active_within_secs, stale_after_secs)
            .await
    }

    pub async fn count_runnable_quota_sync_jobs(&self) -> Result<i64, ProxyError> {
        self.store()?.count_runnable_quota_sync_jobs().await
    }

    pub async fn record_quota_sync_usage_error(
        &self,
        key_id: &str,
        err: &ProxyError,
    ) -> Result<(), ProxyError> {
        self.maybe_quarantine_usage_error(key_id, "/api/tavily/usage", err)
            .await
    }

    pub async fn record_quota_sync_result(
        &self,
        key_id: &str,
        limit: i64,
        remaining: i64,
        source: &str,
    ) -> Result<(), ProxyError> {
        let now = self.backend_time.now_ts();
        self.store()?
            .record_quota_sync_sample(key_id, limit, remaining, now, source)
            .await?;
        self.clear_transient_backoffs_after_success(key_id, source, None)
            .await?;
        Ok(())
    }

    /// Probe usage/quota for an API key secret via Tavily Usage API base (e.g., https://api.tavily.com).
    /// This performs *no* database mutation and is safe to use for admin validation flows.
    pub async fn probe_api_key_quota(
        &self,
        api_key: &str,
        usage_base: &str,
    ) -> Result<(i64, i64), ProxyError> {
        self.fetch_usage_quota_for_secret(
            api_key,
            usage_base,
            Some(Duration::from_secs(USAGE_PROBE_TIMEOUT_SECS)),
            None,
            None,
            "quota_probe",
        )
        .await
    }

    pub async fn probe_api_key_quota_with_registration(
        &self,
        api_key: &str,
        usage_base: &str,
        registration_ip: Option<&str>,
        registration_region: Option<&str>,
        geo_origin: &str,
    ) -> Result<(i64, i64, Option<ForwardProxyAssignmentPreview>), ProxyError> {
        let (proxy_affinity, assigned_proxy) =
            if registration_ip.is_some() || registration_region.is_some() {
                let (record, preview) = self
                    .select_proxy_affinity_preview_for_registration_with_hint(
                        &format!("validate:{api_key}"),
                        geo_origin,
                        registration_ip,
                        registration_region,
                        None,
                    )
                    .await?;
                (Some(record), preview)
            } else {
                (None, None)
            };
        let (limit, remaining) = self
            .fetch_usage_quota_for_secret(
                api_key,
                usage_base,
                Some(Duration::from_secs(USAGE_PROBE_TIMEOUT_SECS)),
                None,
                proxy_affinity.as_ref().map(|record| (api_key, record)),
                "quota_probe",
            )
            .await?;
        Ok((limit, remaining, assigned_proxy))
    }

    /// Admin: mark a key as quota-exhausted by its secret string.
    pub async fn mark_key_quota_exhausted_by_secret(
        &self,
        api_key: &str,
    ) -> Result<bool, ProxyError> {
        self.mark_key_quota_exhausted_by_secret_with_actor(api_key, MaintenanceActor::default())
            .await
    }

    pub async fn mark_key_quota_exhausted_by_secret_with_actor(
        &self,
        api_key: &str,
        actor: MaintenanceActor,
    ) -> Result<bool, ProxyError> {
        let Some(key_id) = self.store()?.fetch_api_key_id_by_secret(api_key).await? else {
            return Ok(false);
        };
        let before = self.store()?.fetch_key_state_snapshot(&key_id).await?;
        let changed = self.store()?.mark_quota_exhausted(api_key).await?;
        if changed {
            let created_at = self.backend_time.now_ts();
            let after = self.store()?.fetch_key_state_snapshot(&key_id).await?;
            self.store()?
                .insert_api_key_maintenance_record(ApiKeyMaintenanceRecord {
                    id: nanoid!(12),
                    key_id: key_id.clone(),
                    source: MAINTENANCE_SOURCE_ADMIN.to_string(),
                    operation_code: MAINTENANCE_OP_MANUAL_MARK_EXHAUSTED.to_string(),
                    operation_summary: "管理员手动标记 exhausted".to_string(),
                    reason_code: Some("manual_mark_exhausted".to_string()),
                    reason_summary: Some("确认该 Key 额度耗尽".to_string()),
                    reason_detail: None,
                    request_log_id: None,
                    auth_token_log_id: None,
                    auth_token_id: actor.auth_token_id.clone(),
                    actor_user_id: actor.actor_user_id.clone(),
                    actor_display_name: actor.actor_display_name.clone(),
                    status_before: before.status,
                    status_after: after.status,
                    quarantine_before: before.quarantined,
                    quarantine_after: after.quarantined,
                    created_at,
                })
                .await?;
            self.store()?
                .record_manual_key_breakage_fanout(
                    &key_id,
                    STATUS_EXHAUSTED,
                    Some("manual_mark_exhausted"),
                    Some("确认该 Key 额度耗尽"),
                    &actor,
                    created_at,
                )
                .await?;
        }
        Ok(changed)
    }

    pub(crate) async fn fetch_usage_quota_for_secret(
        &self,
        secret: &str,
        usage_base: &str,
        timeout: Option<Duration>,
        api_key_id: Option<&str>,
        proxy_affinity: Option<(&str, &forward_proxy::ForwardProxyAffinityRecord)>,
        request_kind: &str,
    ) -> Result<(i64, i64), ProxyError> {
        self.fetch_usage_quota_for_secret_with_plan(
            secret,
            usage_base,
            timeout,
            api_key_id,
            proxy_affinity,
            request_kind,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_usage_quota_for_secret_with_plan(
        &self,
        secret: &str,
        usage_base: &str,
        timeout: Option<Duration>,
        api_key_id: Option<&str>,
        proxy_affinity: Option<(&str, &forward_proxy::ForwardProxyAffinityRecord)>,
        request_kind: &str,
        remote_attempt: Option<crate::RemoteAttemptLease>,
        prepared_plan: Option<Vec<forward_proxy::SelectedForwardProxy>>,
    ) -> Result<(i64, i64), ProxyError> {
        let base = Url::parse(usage_base).map_err(|e| ProxyError::InvalidEndpoint {
            endpoint: usage_base.to_string(),
            source: e,
        })?;
        let url = build_path_prefixed_url(&base, "/usage");

        let secret_header = secret.to_string();
        let request_url = url.clone();
        let (resp, _relay_lease) = match (api_key_id, proxy_affinity, remote_attempt) {
            (Some(api_key_id), _, Some(remote_attempt)) => {
                let plan = prepared_plan.unwrap_or_default();
                self.send_with_forward_proxy_plan(
                    api_key_id,
                    Some(api_key_id),
                    request_kind,
                    plan,
                    |client| {
                        remote_attempt.mark_request_started();
                        let mut req = client
                            .get(request_url.clone())
                            .header("Authorization", format!("Bearer {}", secret_header));
                        if let Some(timeout) = timeout {
                            req = req.timeout(timeout);
                        }
                        req
                    },
                )
                .await
                .map(|(response, relay_lease)| (response, Some(relay_lease)))?
            }
            (Some(api_key_id), _, None) => self
                .send_with_forward_proxy(api_key_id, request_kind, |client| {
                    let mut req = client
                        .get(request_url.clone())
                        .header("Authorization", format!("Bearer {}", secret_header));
                    if let Some(timeout) = timeout {
                        req = req.timeout(timeout);
                    }
                    req
                })
                .await
                .map(|(response, relay_lease)| (response, Some(relay_lease)))?,
            (None, Some((subject, proxy_affinity)), _) => self
                .send_with_forward_proxy_affinity(subject, request_kind, proxy_affinity, |client| {
                    let mut req = client
                        .get(request_url.clone())
                        .header("Authorization", format!("Bearer {}", secret_header));
                    if let Some(timeout) = timeout {
                        req = req.timeout(timeout);
                    }
                    req
                })
                .await
                .map(|(response, relay_lease)| (response, Some(relay_lease)))?,
            (None, None, _) => {
                let mut req = self
                    .client
                    .get(request_url.clone())
                    .header("Authorization", format!("Bearer {}", secret_header));
                if let Some(timeout) = timeout {
                    req = req.timeout(timeout);
                }
                let attempt_started = std::time::Instant::now();
                match req.send().await {
                    Ok(response) => {
                        crate::observability::global_metrics().record_upstream(
                            crate::observability::upstream_class_for_operation(request_kind),
                            request_kind,
                            Ok(response.status()),
                            attempt_started.elapsed(),
                        );
                        (response, None)
                    }
                    Err(err) => {
                        crate::observability::global_metrics().record_upstream_failure(
                            crate::observability::upstream_class_for_operation(request_kind),
                            request_kind,
                            err.is_timeout(),
                            attempt_started.elapsed(),
                        );
                        return Err(ProxyError::Http(err));
                    }
                }
            }
        };
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(ProxyError::Http)?;
        if !status.is_success() {
            let body = String::from_utf8_lossy(&bytes).into_owned();
            return Err(ProxyError::UsageHttp { status, body });
        }
        let json: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ProxyError::Other(format!("invalid usage json: {}", e)))?;
        let key_limit = json
            .get("key")
            .and_then(|k| k.get("limit"))
            .and_then(|v| v.as_i64());
        let key_usage = json
            .get("key")
            .and_then(|k| k.get("usage"))
            .and_then(|v| v.as_i64());
        let acc_limit = json
            .get("account")
            .and_then(|a| a.get("plan_limit"))
            .and_then(|v| v.as_i64());
        let acc_usage = json
            .get("account")
            .and_then(|a| a.get("plan_usage"))
            .and_then(|v| v.as_i64());
        let limit = key_limit.or(acc_limit).unwrap_or(0);
        let used = key_usage.or(acc_usage).unwrap_or(0);
        if limit <= 0 && used <= 0 {
            return Err(ProxyError::QuotaDataMissing {
                reason: "missing key/account usage fields".to_owned(),
            });
        }
        let remaining = (limit - used).max(0);
        Ok((limit, remaining))
    }

    /// Aggregate per-token usage logs into token_usage_stats for UI metrics.
    /// Used by background schedulers to keep usage charts up to date.
    pub async fn rollup_token_usage_stats(&self) -> Result<(i64, Option<i64>), ProxyError> {
        let mut retry_idx = 0usize;
        loop {
            match self.store()?.rollup_token_usage_stats().await {
                Ok(result) => return Ok(result),
                Err(err)
                    if is_transient_write_error(&err)
                        && retry_idx < TOKEN_USAGE_ROLLUP_TRANSIENT_RETRY_BACKOFF_MS.len() =>
                {
                    let backoff_ms = TOKEN_USAGE_ROLLUP_TRANSIENT_RETRY_BACKOFF_MS[retry_idx];
                    retry_idx += 1;
                    tracing::debug!(
                        component = "usage_rollup",
                        event = "sqlite_retry",
                        operation = "token_usage_rollup",
                        attempt = retry_idx,
                        backoff_ms,
                        err = %err,
                    );
                    self.backend_time
                        .sleep(Duration::from_millis(backoff_ms))
                        .await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub async fn rebuild_token_usage_stats_for_tokens(
        &self,
        token_ids: &[String],
    ) -> Result<i64, ProxyError> {
        let mut retry_idx = 0usize;
        loop {
            match self
                .store()?
                .rebuild_token_usage_stats_for_tokens(token_ids)
                .await
            {
                Ok(result) => return Ok(result),
                Err(err)
                    if is_transient_write_error(&err)
                        && retry_idx < TOKEN_USAGE_ROLLUP_TRANSIENT_RETRY_BACKOFF_MS.len() =>
                {
                    let backoff_ms = TOKEN_USAGE_ROLLUP_TRANSIENT_RETRY_BACKOFF_MS[retry_idx];
                    retry_idx += 1;
                    tracing::debug!(
                        component = "usage_rollup",
                        event = "sqlite_retry",
                        operation = "token_usage_rebuild",
                        attempt = retry_idx,
                        backoff_ms,
                        err = %err,
                    );
                    self.backend_time
                        .sleep(Duration::from_millis(backoff_ms))
                        .await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Time-based garbage collection for per-token access logs.
    /// This uses a fixed retention window and never looks at token status,
    /// to avoid impacting auditability.
    pub async fn gc_auth_token_logs(&self) -> Result<i64, ProxyError> {
        let current_local_day_start = local_day_bucket_start_utc_ts(self.backend_time.now_ts());
        let retention_days = self
            .store()?
            .effective_auth_token_log_retention_days()
            .await?;
        let threshold = shift_local_day_start_utc_ts(
            current_local_day_start,
            -((retention_days - 1) as i32),
        );
        let deleted = self.store()?.delete_old_auth_token_logs(threshold).await?;
        Ok(deleted)
    }

    /// Time-based garbage collection for request_logs (online recent logs only).
    /// Retention is defined by local-day boundaries and enforced via Admin settings.
    pub async fn gc_request_logs(&self) -> Result<i64, ProxyError> {
        let report = self
            .gc_request_logs_with_options(RequestLogsGcOptions {
                batch_size: 5_000,
                max_batches: i64::MAX,
                max_runtime_secs: 24 * 60 * 60,
                inter_batch_sleep_ms: 0,
            })
            .await?;
        if !report.completed {
            return Err(ProxyError::Other(format!(
                "request_logs_gc incomplete after legacy full pass: cleaned_bodies={} deleted_rows={} rollup_deleted={} batches={} retention_days={}",
                report.cleaned_request_log_bodies,
                report.deleted_request_logs,
                report.deleted_rollups,
                report.batches,
                report.retention_days
            )));
        }
        Ok(report.deleted_request_logs)
    }

    pub async fn gc_request_logs_with_options(
        &self,
        options: RequestLogsGcOptions,
    ) -> Result<RequestLogsGcReport, ProxyError> {
        let settings = self.store()?.get_system_settings().await?;
        let retention_days = settings.request_log_retention.max_log_retention_days;
        let threshold = configured_request_logs_retention_threshold_utc_ts_at(
            retention_days,
            self.backend_time.local_now(),
        );
        self.store()?
            .delete_old_request_logs_bounded(
                threshold,
                options,
                retention_days,
                &settings.request_log_retention,
            )
            .await
    }

    pub async fn gc_mcp_sessions(&self) -> Result<i64, ProxyError> {
        let now = self.backend_time.now_ts();
        self.store()?
            .delete_stale_mcp_sessions(now, now - MCP_SESSION_RETENTION_SECS)
            .await
    }

    pub async fn gc_mcp_session_init_backoffs(&self) -> Result<i64, ProxyError> {
        self.store()?
            .delete_expired_api_key_transient_backoffs(self.backend_time.now_ts())
            .await
    }

    pub async fn gc_scheduled_jobs_with_options(&self, options: ScheduledJobRetentionOptions)
        -> Result<ScheduledJobRetentionReport, ProxyError> {
        self.store()?.delete_old_scheduled_jobs_bounded(self.backend_time.now_ts(), options).await
    }

    pub async fn linuxdo_user_tag_binding_refresh_wait_secs(&self, max_age_secs: i64) -> i64 {
        let Some(store) = self.key_store.get() else {
            return max_age_secs.max(0);
        };
        match store
            .linuxdo_user_tag_binding_refresh_wait_secs(max_age_secs)
            .await
        {
            Ok(wait_secs) => wait_secs,
            Err(err) => {
                tracing::debug!(
                    component = "linuxdo_user_tags",
                    event = "refresh_schedule_read_failed",
                    err = %err,
                );
                max_age_secs.max(0)
            }
        }
    }

    pub async fn linuxdo_user_tag_binding_refresh_due(&self, max_age_secs: i64) -> bool {
        let Some(store) = self.key_store.get() else {
            return false;
        };
        match store
            .linuxdo_user_tag_binding_refresh_due(max_age_secs)
            .await
        {
            Ok(due) => due,
            Err(err) => {
                tracing::debug!(
                    component = "linuxdo_user_tags",
                    event = "refresh_due_check_failed",
                    err = %err,
                );
                false
            }
        }
    }

    pub async fn refresh_linuxdo_user_tag_bindings(&self) -> Result<i64, ProxyError> {
        self.store()?.refresh_linuxdo_user_tag_bindings().await
    }

    /// Job logging helpers
    pub async fn scheduled_job_start(
        &self,
        job_type: &str,
        key_id: Option<&str>,
        attempt: i64,
    ) -> Result<i64, ProxyError> {
        self.store()?
            .scheduled_job_start(job_type, key_id, attempt)
            .await
    }

    pub async fn scheduled_job_start_with_source(
        &self,
        job_type: &str,
        trigger_source: &str,
        key_id: Option<&str>,
        attempt: i64,
    ) -> Result<i64, ProxyError> {
        self.store()?
            .scheduled_job_start_with_source(job_type, trigger_source, key_id, attempt)
            .await
    }

    pub async fn scheduled_job_claim(
        &self,
        job_type: &str,
        trigger_source: &str,
        key_id: Option<&str>,
        attempt: i64,
    ) -> Result<Option<i64>, ProxyError> {
        self.store()?
            .scheduled_job_claim(job_type, trigger_source, key_id, attempt)
            .await
    }

    pub async fn scheduled_job_enqueue(
        &self,
        job_type: &str,
        trigger_source: &str,
        key_id: Option<&str>,
        attempt: i64,
    ) -> Result<ScheduledJobEnqueueResult, ProxyError> {
        self.store()?
            .scheduled_job_enqueue(job_type, trigger_source, key_id, attempt)
            .await
    }

    pub async fn scheduled_job_enqueue_foreground(
        &self,
        job_type: &str,
        trigger_source: &str,
        key_id: Option<&str>,
        attempt: i64,
    ) -> Result<ScheduledJobEnqueueResult, ProxyError> {
        self.store()?
            .scheduled_job_enqueue_foreground(job_type, trigger_source, key_id, attempt)
            .await
    }

    pub async fn scheduled_job_enqueue_at(
        &self,
        job_type: &str,
        trigger_source: &str,
        key_id: Option<&str>,
        attempt: i64,
        available_at: i64,
    ) -> Result<ScheduledJobEnqueueResult, ProxyError> {
        self.store()?
            .scheduled_job_enqueue_at(job_type, trigger_source, key_id, attempt, available_at)
            .await
    }

    pub async fn ensure_upstream_reconciliation_research_drain_job(&self) -> Result<(), ProxyError> {
        self.store()?.ensure_upstream_reconciliation_research_drain_job().await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn scheduled_job_finish_and_enqueue_auto_at(
        &self,
        job_id: i64,
        claim_generation: i64,
        job_type: &str,
        key_id: Option<&str>,
        attempt: i64,
        message: Option<&str>,
        available_at: i64,
    ) -> Result<ScheduledJobEnqueueResult, ProxyError> {
        self.store()?
            .scheduled_job_finish_and_enqueue_auto_at(
                job_id,
                claim_generation,
                job_type,
                key_id,
                attempt,
                message,
                available_at,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn scheduled_job_finish_and_enqueue_auto_at_with_status(
        &self,
        job_id: i64,
        claim_generation: i64,
        status: &str,
        job_type: &str,
        key_id: Option<&str>,
        attempt: i64,
        message: Option<&str>,
        available_at: i64,
    ) -> Result<ScheduledJobEnqueueResult, ProxyError> {
        self.store()?
            .scheduled_job_finish_and_enqueue_auto_at_with_status(
                job_id,
                claim_generation,
                status,
                job_type,
                key_id,
                attempt,
                message,
                available_at,
            )
            .await
    }

    pub async fn finalize_deferred_upstream_reconciliation_claim(
        &self,
        job_id: i64,
        claim_generation: i64,
        reason: &'static str,
        retry_at: i64,
    ) -> Result<ScheduledJobEnqueueResult, ProxyError> {
        self.finalize_deferred_upstream_reconciliation_claim_with_progress(
            job_id,
            claim_generation,
            reason,
            retry_at,
            false,
        )
        .await
    }

    #[doc(hidden)]
    pub async fn finalize_deferred_upstream_reconciliation_claim_with_progress(
        &self,
        job_id: i64,
        claim_generation: i64,
        reason: &'static str,
        retry_at: i64,
        projection_accepted_progress: bool,
    ) -> Result<ScheduledJobEnqueueResult, ProxyError> {
        self.store()?
            .finalize_deferred_upstream_reconciliation_claim_with_progress(
                job_id,
                claim_generation,
                reason,
                retry_at,
                projection_accepted_progress,
            )
            .await
    }

    #[doc(hidden)]
    pub async fn clear_upstream_reconciliation_local_backoff_claimed(
        &self,
        job_id: i64,
        claim_generation: i64,
    ) -> Result<(), ProxyError> {
        self.store()?
            .update_upstream_reconciliation_local_backoff_claimed(
                false,
                self.backend_time.now_ts(),
                job_id,
                claim_generation,
            )
            .await
            .map(|_| ())
    }

    pub async fn scheduled_job_finish_claimed(
        &self,
        job_id: i64,
        claim_generation: i64,
        status: &str,
        message: Option<&str>,
    ) -> Result<(), ProxyError> {
        self.store()?
            .scheduled_job_finish_claimed(job_id, claim_generation, status, message)
            .await
    }

    pub async fn ensure_auth_token_logs_alert_time_index(&self) -> Result<(), ProxyError> {
        self.store()?
            .ensure_auth_token_logs_alert_time_index()
            .await
    }

    pub async fn upstream_reconciliation_backoff_until(&self) -> Result<i64, ProxyError> {
        let (_, _, local_backoff_until) = self
            .store()?
            .upstream_reconciliation_local_backoff_state()
            .await?;
        Ok(local_backoff_until)
    }

    pub async fn upstream_reconciliation_continuation_at(
        &self,
    ) -> Result<Option<i64>, ProxyError> {
        self.store()?.upstream_reconciliation_continuation_at().await
    }

    pub async fn upstream_reconciliation_representative_available_at(
        &self,
    ) -> Result<Option<i64>, ProxyError> {
        self.store()?
            .upstream_reconciliation_representative_available_at()
            .await
    }

    pub async fn ensure_upstream_reconciliation_representative_job(&self) -> Result<(), ProxyError> {
        self.store()?.ensure_upstream_reconciliation_representative_job().await
    }

    pub async fn record_upstream_reconciliation_budget_exhausted(
        &self,
        duration_ms: i64,
    ) -> Result<(), ProxyError> {
        self.store()?
            .record_upstream_reconciliation_run_stats(duration_ms, 0, 0, 0, 0, true)
            .await
    }

    pub async fn fetch_queued_scheduled_jobs(
        &self,
        limit: usize,
    ) -> Result<Vec<QueuedScheduledJob>, ProxyError> {
        self.store()?.fetch_queued_scheduled_jobs(limit).await
    }

    pub async fn fetch_aged_queued_scheduled_job_by_type(
        &self,
        job_type: &str,
        minimum_eligible_wait_secs: i64,
    ) -> Result<Option<QueuedScheduledJob>, ProxyError> {
        self.store()?
            .fetch_aged_queued_scheduled_job_by_type(job_type, minimum_eligible_wait_secs)
            .await
    }

    pub async fn fetch_next_queued_scheduled_job_excluding_types(
        &self,
        excluded_job_types: &[&str],
    ) -> Result<Option<QueuedScheduledJob>, ProxyError> {
        self.store()?
            .fetch_next_queued_scheduled_job_excluding_types(excluded_job_types)
            .await
    }

    pub async fn next_queued_scheduled_job_available_at(&self) -> Result<Option<i64>, ProxyError> {
        self.store()?.next_queued_scheduled_job_available_at().await
    }

    pub async fn scheduled_job_mark_running(
        &self,
        job_id: i64,
    ) -> Result<Option<JobLog>, ProxyError> {
        self.store()?.scheduled_job_mark_running(job_id).await
    }

    pub async fn scheduled_job_by_id(&self, job_id: i64) -> Result<Option<JobLog>, ProxyError> {
        self.store()?.scheduled_job_by_id(job_id).await
    }

    pub async fn abandon_running_scheduled_jobs(&self) -> Result<u64, ProxyError> {
        self.store()?.abandon_running_scheduled_jobs().await
    }

    pub async fn abandon_active_scheduled_jobs(&self) -> Result<u64, ProxyError> {
        self.store()?.abandon_active_scheduled_jobs().await
    }

    pub async fn recover_stale_scheduled_jobs(&self) -> Result<u64, ProxyError> {
        self.store()?.recover_stale_scheduled_jobs().await
    }

    pub fn sqlite_database_path(&self) -> &str {
        self.key_store
            .get()
            .map(|store| store.database_path.as_str())
            .unwrap_or("")
    }

    pub fn sqlite_observability_database_path(&self) -> Option<&str> {
        self.key_store
            .get()?
            .observability_database_path
            .as_deref()
    }

    pub async fn scheduled_job_finish(
        &self,
        job_id: i64,
        status: &str,
        message: Option<&str>,
    ) -> Result<(), ProxyError> {
        self.store()?
            .scheduled_job_finish(job_id, status, message)
            .await
    }

    pub async fn scheduled_job_update_message(
        &self,
        job_id: i64,
        message: Option<&str>,
    ) -> Result<(), ProxyError> {
        self.store()?
            .scheduled_job_update_message(job_id, message)
            .await
    }

    pub async fn list_recent_jobs(&self, limit: usize) -> Result<Vec<JobLog>, ProxyError> {
        self.store()?.list_recent_jobs(limit).await
    }

    pub async fn list_recent_job_signatures(
        &self,
        limit: usize,
    ) -> Result<Vec<(i64, String, Option<i64>)>, ProxyError> {
        self.store()?.list_recent_job_signatures(limit).await
    }

    pub async fn list_recent_jobs_paginated(
        &self,
        group: &str,
        page: usize,
        per_page: usize,
    ) -> Result<(Vec<JobLog>, i64, JobGroupCounts), ProxyError> {
        self.store()?
            .list_recent_jobs_paginated(group, page, per_page)
            .await
    }
}
