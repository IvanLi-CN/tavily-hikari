impl TavilyProxy {
    pub async fn lock_mcp_session_init(
        &self,
        auth_token_id: Option<&str>,
        user_id: Option<&str>,
    ) -> Result<Option<McpSessionInitGuard>, ProxyError> {
        let Some(token_id) = auth_token_id else {
            return Ok(None);
        };

        let subject = Self::mcp_session_init_lock_subject(user_id, token_id);
        let lock = {
            let mut locks = self.mcp_session_init_locks.lock().await;
            if locks.len() > 1024 {
                locks.retain(|_, lock| lock.strong_count() > 0);
            }

            if let Some(existing) = locks.get(&subject).and_then(|lock| lock.upgrade()) {
                existing
            } else {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(subject.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let local_guard = lock.lock_owned().await;
        Ok(Some(McpSessionInitGuard {
            _local: local_guard,
            _subject_lock: self.quota_subject_lock(subject)?,
        }))
    }

    pub async fn lock_mcp_session_request(
        &self,
        proxy_session_id: &str,
    ) -> Result<McpSessionRequestGuard, ProxyError> {
        let subject = Self::mcp_session_request_lock_subject(proxy_session_id);
        let lock = {
            let mut locks = self.mcp_session_request_locks.lock().await;
            if locks.len() > 4096 {
                locks.retain(|_, lock| lock.strong_count() > 0);
            }

            if let Some(existing) = locks.get(&subject).and_then(|lock| lock.upgrade()) {
                existing
            } else {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(subject.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let local_guard = lock.lock_owned().await;
        Ok(McpSessionRequestGuard {
            _local: local_guard,
            _subject_lock: self.quota_subject_lock(subject)?,
        })
    }

    /// Cross-process subject lease for the storeful roles; the dedicated core role has
    /// no store and returns `None` so the local mutex is the only serialization.
    fn quota_subject_lock(
        &self,
        subject: String,
    ) -> Result<Option<QuotaSubjectLockGuard>, ProxyError> {
        if self.core_runtime().is_some() {
            return Ok(None);
        }
        Ok(Some(QuotaSubjectLockGuard::new(
            self.store()?.clone(),
            subject,
        )))
    }

    /// Serialize quota/billing work per effective quota subject across both the local process
    /// and any other instances sharing the same SQLite database.
    pub async fn lock_token_billing(
        &self,
        token_id: &str,
    ) -> Result<TokenBillingGuard, ProxyError> {
        let current_subject = self.billing_subject_for_token(token_id).await?;
        if self.core_runtime().is_some() {
            // The core role derives the subject from the snapshot and serializes only in
            // this process: there is no store to list prior pending subjects or to take a
            // cross-instance subject lease.
            let core = self
                .core_runtime()
                .expect("core runtime checked above");
            let guard = self.lock_billing_subject(&current_subject).await?;
            self.reconcile_pending_billing_for_subject(guard.billing_subject())
                .await?;
            // A token rebound to a new subject leaves its earlier pending record under
            // the old subject; replay it by token too so a rebinding cannot strand a
            // charge.
            let token_pending = core.pending_billing_ids_for_token(token_id);
            if !token_pending.is_empty() {
                self.settle_core_pending_billing(token_pending).await?;
            }
            return Ok(guard);
        }
        let mut subjects = self
            .store()?
            .list_pending_billing_subjects_for_token(token_id)
            .await?;
        subjects.push(current_subject.clone());
        subjects.sort();
        subjects.dedup();

        let mut current_guard: Option<TokenBillingGuard> = None;
        let mut extra_guards: Vec<TokenBillingGuard> = Vec::new();
        for subject in subjects {
            let guard = self.lock_billing_subject(&subject).await?;
            self.reconcile_pending_billing_for_subject(guard.billing_subject())
                .await?;
            if subject == current_subject {
                current_guard = Some(guard);
            } else {
                extra_guards.push(guard);
            }
        }
        drop(extra_guards);

        current_guard.ok_or_else(|| {
            ProxyError::Other(format!(
                "failed to acquire billing guard for current subject {current_subject}",
            ))
        })
    }

    async fn rebind_user_primary_affinity(
        &self,
        user_id: &str,
        old_key_id: Option<&str>,
    ) -> Result<ApiKeyLease, ProxyError> {
        if self.core_runtime().is_some() {
            return self.core_key_lease(old_key_id);
        }
        let lease = match self
            .store()?
            .acquire_key_avoiding_transient_backoff_excluding(
                HTTP_GLOBAL_BACKOFF_SCOPE,
                old_key_id,
            )
            .await
        {
            Ok(lease) => lease,
            Err(ProxyError::NoAvailableKeys) => self.store()?.acquire_key().await?,
            Err(err) => return Err(err),
        };
        self.store()?
            .sync_user_primary_api_key_affinity(user_id, &lease.id)
            .await?;
        if let Some(old_key_id) = old_key_id
            && old_key_id != lease.id
        {
            self.store()?
                .revoke_mcp_sessions_for_user_key(user_id, old_key_id, "primary_api_key_rebound")
                .await?;
        }
        Ok(lease)
    }

    async fn rebind_token_primary_affinity(
        &self,
        token_id: &str,
        old_key_id: Option<&str>,
    ) -> Result<ApiKeyLease, ProxyError> {
        if self.core_runtime().is_some() {
            return self.core_key_lease(old_key_id);
        }
        let lease = match self
            .store()?
            .acquire_key_avoiding_transient_backoff_excluding(
                HTTP_GLOBAL_BACKOFF_SCOPE,
                old_key_id,
            )
            .await
        {
            Ok(lease) => lease,
            Err(ProxyError::NoAvailableKeys) => self.store()?.acquire_key().await?,
            Err(err) => return Err(err),
        };
        self.store()?
            .set_token_primary_api_key_affinity(token_id, None, &lease.id)
            .await?;
        if let Some(old_key_id) = old_key_id
            && old_key_id != lease.id
        {
            self.store()?
                .revoke_mcp_sessions_for_token_key(token_id, old_key_id, "primary_api_key_rebound")
                .await?;
        }
        Ok(lease)
    }

    async fn rank_mcp_session_affinity_candidate_keys(
        &self,
        token_id: &str,
        user_id: Option<&str>,
        desired_count: i64,
    ) -> Result<Vec<String>, ProxyError> {
        let mut candidates = self.store()?.list_mcp_session_candidate_key_ids().await?;
        if candidates.is_empty() {
            return Err(ProxyError::NoAvailableKeys);
        }

        let subject = Self::mcp_session_affinity_subject(user_id, token_id);
        candidates.sort_by(|left, right| {
            Self::mcp_session_affinity_score(&subject, right)
                .cmp(&Self::mcp_session_affinity_score(&subject, left))
                .then_with(|| left.cmp(right))
        });
        candidates.truncate(desired_count.clamp(1, candidates.len() as i64).max(1) as usize);
        Ok(candidates)
    }

    async fn build_mcp_session_init_candidates(
        &self,
        token_id: &str,
        user_id: Option<&str>,
        ranked: &[String],
        now: i64,
    ) -> Result<Vec<McpSessionInitCandidate>, ProxyError> {
        let cooldowns = self
            .store()?
            .list_active_api_key_transient_backoffs(ranked, MCP_SESSION_INIT_BACKOFF_SCOPE, now)
            .await?;
        let recent_rate_limited_counts = self
            .store()?
            .list_recent_rate_limited_request_counts_for_keys(
                ranked,
                now - MCP_SESSION_INIT_RECENT_PRESSURE_WINDOW_SECS,
            )
            .await?;
        let recent_counts = self
            .store()?
            .list_recent_billable_request_counts_for_keys(
                ranked,
                now - MCP_SESSION_INIT_RECENT_PRESSURE_WINDOW_SECS,
            )
            .await?;
        let active_counts = if let Some(user_id) = user_id {
            self.store()?
                .list_active_mcp_session_counts_for_user(user_id, ranked, now)
                .await?
        } else {
            self.store()?
                .list_active_mcp_session_counts_for_token(token_id, ranked, now)
                .await?
        };
        let last_used_at = self.store()?.list_api_key_last_used_at(ranked).await?;

        let mut candidates = ranked
            .iter()
            .enumerate()
            .map(|(stable_rank_index, key_id)| McpSessionInitCandidate {
                key_id: key_id.clone(),
                stable_rank_index,
                cooldown_until: cooldowns.get(key_id).map(|state| state.cooldown_until),
                recent_rate_limited_count: recent_rate_limited_counts
                    .get(key_id)
                    .copied()
                    .unwrap_or(0),
                recent_billable_request_count: recent_counts.get(key_id).copied().unwrap_or(0),
                active_session_count: active_counts.get(key_id).copied().unwrap_or(0),
                last_used_at: last_used_at.get(key_id).copied().unwrap_or(0),
            })
            .collect::<Vec<_>>();
        Self::order_mcp_session_init_candidates(&mut candidates);
        Ok(candidates)
    }

    /// Spools a transient-backoff transition for control when the core owns key health.
    fn report_core_key_backoff(
        &self,
        core: &crate::core::CoreRuntime,
        key_id: &str,
        scope: &str,
        headers: &HeaderMap,
        analysis: &AttemptAnalysis,
    ) -> bool {
        let Some(reason_code) = Self::transient_backoff_reason_code(analysis) else {
            return false;
        };
        let now = self.backend_time.now_ts();
        let retry_after_secs =
            Self::transient_backoff_retry_after_secs(headers, now, reason_code);
        core.report_key_health(
            key_id,
            crate::core::KEY_HEALTH_BACKOFF_SET,
            Some(scope),
            Some(now + retry_after_secs),
            u64::try_from(retry_after_secs).ok(),
            None,
        );
        true
    }

    fn transient_backoff_reason_code(analysis: &AttemptAnalysis) -> Option<&'static str> {
        match analysis.failure_kind.as_deref() {
            Some(FAILURE_KIND_UPSTREAM_RATE_LIMITED_429) => {
                Some(FAILURE_KIND_UPSTREAM_RATE_LIMITED_429)
            }
            Some(FAILURE_KIND_UPSTREAM_UNKNOWN_403) => Some(FAILURE_KIND_UPSTREAM_UNKNOWN_403),
            _ => None,
        }
    }

    fn transient_backoff_retry_after_secs(
        headers: &HeaderMap,
        now: i64,
        reason_code: &str,
    ) -> i64 {
        if reason_code == FAILURE_KIND_UPSTREAM_UNKNOWN_403 {
            return Self::parse_retry_after_secs(headers, now)
                .unwrap_or(UNKNOWN_403_TRANSIENT_BACKOFF_DEFAULT_SECS)
                .clamp(
                    MCP_SESSION_INIT_BACKOFF_MIN_SECS,
                    MCP_SESSION_INIT_BACKOFF_MAX_SECS,
                );
        }
        Self::mcp_session_init_retry_after_secs(headers, now)
    }

    async fn maybe_arm_mcp_session_init_backoff(
        &self,
        key_id: &str,
        headers: &HeaderMap,
        analysis: &AttemptAnalysis,
    ) -> Result<bool, ProxyError> {
        if let Some(core) = self.core_runtime() {
            return Ok(self.report_core_key_backoff(
                &core,
                key_id,
                MCP_SESSION_INIT_BACKOFF_SCOPE,
                headers,
                analysis,
            ));
        }
        let Some(reason_code) = Self::transient_backoff_reason_code(analysis) else {
            return Ok(false);
        };

        let now = self.backend_time.now_ts();
        let retry_after_secs =
            Self::transient_backoff_retry_after_secs(headers, now, reason_code);
        let cooldown_until = now + retry_after_secs;

        Ok(self
            .store()?
            .arm_api_key_transient_backoff(ApiKeyTransientBackoffArm {
                key_id,
                scope: MCP_SESSION_INIT_BACKOFF_SCOPE,
                cooldown_until,
                retry_after_secs,
                reason_code: Some(reason_code),
                source_request_log_id: None,
                now,
            })
            .await?
            .is_some())
    }

    pub(crate) async fn acquire_key_for_mcp_session_init(
        &self,
        auth_token_id: Option<&str>,
    ) -> Result<McpSessionInitSelection, ProxyError> {
        if self.core_runtime().is_some() {
            return Ok(McpSessionInitSelection {
                lease: self.core_key_lease(None)?,
                key_effect: KeyEffect::none(),
            });
        }
        let Some(token_id) = auth_token_id else {
            return Ok(McpSessionInitSelection {
                lease: self.store()?.acquire_key().await?,
                key_effect: KeyEffect::none(),
            });
        };

        let user_id = self.store()?.find_user_id_by_token(token_id).await?;
        let settings = self.store()?.get_system_settings().await?;
        let ranked = self
            .rank_mcp_session_affinity_candidate_keys(
                token_id,
                user_id.as_deref(),
                settings.mcp_session_affinity_key_count,
            )
            .await?;
        let now = self.backend_time.now_ts();
        let ordered = self
            .build_mcp_session_init_candidates(token_id, user_id.as_deref(), &ranked, now)
            .await?;
        let preferred_key_id = ordered.first().map(|candidate| candidate.key_id.clone());
        let preferred_effect = Self::mcp_session_init_selection_effect(&ordered);

        for candidate in ordered {
            let key_id = candidate.key_id.clone();
            if let Some(lease) = self
                .store()?
                .try_acquire_affinity_specific_key(&key_id)
                .await?
            {
                let key_effect = if preferred_key_id.as_deref() == Some(key_id.as_str()) {
                    preferred_effect.clone()
                } else {
                    KeyEffect::none()
                };
                return Ok(McpSessionInitSelection { lease, key_effect });
            }
        }

        Err(ProxyError::NoAvailableKeys)
    }

    #[allow(dead_code)]
    async fn resolve_http_project_affinity_context(
        &self,
        auth_token_id: Option<&str>,
        project_id: Option<&str>,
    ) -> Result<Option<HttpProjectAffinityContext>, ProxyError> {
        let Some(project_id) = project_id.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let Some(token_id) = auth_token_id else {
            return Ok(None);
        };

        let user_id = self.store()?.find_user_id_by_token(token_id).await?;
        let owner_subject = match user_id.as_deref() {
            Some(user_id) => format!("user:{user_id}"),
            None => format!("token:{token_id}"),
        };
        let project_id_hash = Self::sha256_hex(project_id);
        Ok(Some(HttpProjectAffinityContext {
            affinity_subject: Self::http_project_affinity_subject(&owner_subject, &project_id_hash),
            owner_subject,
            project_id_hash,
        }))
    }

    async fn resolve_api_route_affinity_context(
        &self,
        auth_token_id: Option<&str>,
        route_key: Option<&str>,
    ) -> Result<Option<ApiRouteAffinityContext>, ProxyError> {
        let Some(route_key) = route_key.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let Some(token_id) = auth_token_id else {
            return Ok(None);
        };

        let user_id = self.store()?.find_user_id_by_token(token_id).await?;
        let owner_subject = match user_id.as_deref() {
            Some(user_id) => format!("user:{user_id}"),
            None => format!("token:{token_id}"),
        };
        let route_key_hash = Self::sha256_hex(route_key);
        Ok(Some(ApiRouteAffinityContext {
            affinity_subject: Self::api_route_affinity_subject(&owner_subject, &route_key_hash),
            owner_subject,
            route_key_hash,
        }))
    }

    #[allow(dead_code)]
    async fn rank_http_project_affinity_candidate_keys(
        &self,
        affinity_subject: &str,
        desired_count: i64,
    ) -> Result<Vec<String>, ProxyError> {
        let mut candidates = self.store()?.list_mcp_session_candidate_key_ids().await?;
        if candidates.is_empty() {
            return Err(ProxyError::NoAvailableKeys);
        }

        candidates.sort_by(|left, right| {
            Self::affinity_subject_score(affinity_subject, right)
                .cmp(&Self::affinity_subject_score(affinity_subject, left))
                .then_with(|| left.cmp(right))
        });
        candidates.truncate(desired_count.clamp(1, candidates.len() as i64).max(1) as usize);
        Ok(candidates)
    }

    async fn rank_api_route_affinity_candidate_keys(
        &self,
        affinity_subject: &str,
        desired_count: Option<i64>,
    ) -> Result<Vec<String>, ProxyError> {
        let mut candidates = self.store()?.list_mcp_session_candidate_key_ids().await?;
        if candidates.is_empty() {
            return Err(ProxyError::NoAvailableKeys);
        }

        candidates.sort_by(|left, right| {
            Self::affinity_subject_score(affinity_subject, right)
                .cmp(&Self::affinity_subject_score(affinity_subject, left))
                .then_with(|| left.cmp(right))
        });
        if let Some(desired_count) = desired_count {
            candidates.truncate(desired_count.clamp(1, candidates.len() as i64).max(1) as usize);
        }
        Ok(candidates)
    }

    #[allow(dead_code)]
    async fn build_http_project_affinity_candidates(
        &self,
        ranked: &[String],
        now: i64,
    ) -> Result<Vec<HttpProjectAffinityCandidate>, ProxyError> {
        let project_cooldowns = self
            .store()?
            .list_active_api_key_transient_backoffs(
                ranked,
                HTTP_PROJECT_AFFINITY_BACKOFF_SCOPE,
                now,
            )
            .await?;
        let global_cooldowns = self
            .store()?
            .list_active_api_key_transient_backoffs(ranked, HTTP_GLOBAL_BACKOFF_SCOPE, now)
            .await?;
        let recent_rate_limited_counts = self
            .store()?
            .list_recent_rate_limited_request_counts_for_keys(
                ranked,
                now - HTTP_PROJECT_AFFINITY_RECENT_PRESSURE_WINDOW_SECS,
            )
            .await?;
        let recent_billable_counts = self
            .store()?
            .list_recent_billable_request_counts_for_keys(
                ranked,
                now - HTTP_PROJECT_AFFINITY_RECENT_PRESSURE_WINDOW_SECS,
            )
            .await?;
        let last_used_at = self.store()?.list_api_key_last_used_at(ranked).await?;

        let mut candidates = ranked
            .iter()
            .enumerate()
            .map(|(stable_rank_index, key_id)| HttpProjectAffinityCandidate {
                key_id: key_id.clone(),
                stable_rank_index,
                cooldown_until: project_cooldowns
                    .get(key_id)
                    .map(|state| state.cooldown_until)
                    .into_iter()
                    .chain(global_cooldowns.get(key_id).map(|state| state.cooldown_until))
                    .max(),
                recent_rate_limited_count: recent_rate_limited_counts
                    .get(key_id)
                    .copied()
                    .unwrap_or(0),
                recent_billable_request_count: recent_billable_counts
                    .get(key_id)
                    .copied()
                    .unwrap_or(0),
                last_used_at: last_used_at.get(key_id).copied().unwrap_or(0),
            })
            .collect::<Vec<_>>();
        Self::order_http_project_affinity_candidates(&mut candidates);
        Ok(candidates)
    }

    async fn build_api_rebalance_candidates(
        &self,
        ranked: &[String],
        now: i64,
    ) -> Result<Vec<HttpProjectAffinityCandidate>, ProxyError> {
        let cooldowns = self
            .store()?
            .list_active_api_key_transient_backoffs(ranked, API_REBALANCE_HTTP_BACKOFF_SCOPE, now)
            .await?;
        let recent_rate_limited_counts = self
            .store()?
            .list_recent_rate_limited_request_counts_for_keys(
                ranked,
                now - HTTP_PROJECT_AFFINITY_RECENT_PRESSURE_WINDOW_SECS,
            )
            .await?;
        let recent_billable_counts = self
            .store()?
            .list_recent_billable_request_counts_for_keys(
                ranked,
                now - HTTP_PROJECT_AFFINITY_RECENT_PRESSURE_WINDOW_SECS,
            )
            .await?;
        let last_used_at = self.store()?.list_api_key_last_used_at(ranked).await?;

        let mut candidates = ranked
            .iter()
            .enumerate()
            .map(|(stable_rank_index, key_id)| HttpProjectAffinityCandidate {
                key_id: key_id.clone(),
                stable_rank_index,
                cooldown_until: cooldowns.get(key_id).map(|state| state.cooldown_until),
                recent_rate_limited_count: recent_rate_limited_counts
                    .get(key_id)
                    .copied()
                    .unwrap_or(0),
                recent_billable_request_count: recent_billable_counts
                    .get(key_id)
                    .copied()
                    .unwrap_or(0),
                last_used_at: last_used_at.get(key_id).copied().unwrap_or(0),
            })
            .collect::<Vec<_>>();
        Self::order_http_project_affinity_candidates(&mut candidates);
        Ok(candidates)
    }

    #[allow(dead_code)]
    async fn maybe_arm_http_project_affinity_backoff(
        &self,
        key_id: &str,
        headers: &HeaderMap,
        analysis: &AttemptAnalysis,
        project_affinity: bool,
    ) -> Result<bool, ProxyError> {
        if let Some(core) = self.core_runtime() {
            if !project_affinity {
                return Ok(false);
            }
            return Ok(self.report_core_key_backoff(
                &core,
                key_id,
                HTTP_PROJECT_AFFINITY_BACKOFF_SCOPE,
                headers,
                analysis,
            ));
        }
        let Some(reason_code) = Self::transient_backoff_reason_code(analysis) else {
            return Ok(false);
        };
        if !project_affinity {
            return Ok(false);
        }

        let now = self.backend_time.now_ts();
        let retry_after_secs =
            Self::transient_backoff_retry_after_secs(headers, now, reason_code);
        let cooldown_until = now + retry_after_secs;

        Ok(self
            .store()?
            .arm_api_key_transient_backoff(ApiKeyTransientBackoffArm {
                key_id,
                scope: HTTP_PROJECT_AFFINITY_BACKOFF_SCOPE,
                cooldown_until,
                retry_after_secs,
                reason_code: Some(reason_code),
                source_request_log_id: None,
                now,
            })
            .await?
            .is_some())
    }

    async fn maybe_arm_http_global_backoff(
        &self,
        key_id: &str,
        headers: &HeaderMap,
        analysis: &AttemptAnalysis,
    ) -> Result<bool, ProxyError> {
        if let Some(core) = self.core_runtime() {
            return Ok(self.report_core_key_backoff(
                &core,
                key_id,
                HTTP_GLOBAL_BACKOFF_SCOPE,
                headers,
                analysis,
            ));
        }
        let Some(reason_code) = Self::transient_backoff_reason_code(analysis) else {
            return Ok(false);
        };

        let now = self.backend_time.now_ts();
        let retry_after_secs =
            Self::transient_backoff_retry_after_secs(headers, now, reason_code);
        let cooldown_until = now + retry_after_secs;

        Ok(self
            .store()?
            .arm_api_key_transient_backoff(ApiKeyTransientBackoffArm {
                key_id,
                scope: HTTP_GLOBAL_BACKOFF_SCOPE,
                cooldown_until,
                retry_after_secs,
                reason_code: Some(reason_code),
                source_request_log_id: None,
                now,
            })
            .await?
            .is_some())
    }

    async fn maybe_arm_api_rebalance_backoff(
        &self,
        key_id: &str,
        headers: &HeaderMap,
        analysis: &AttemptAnalysis,
    ) -> Result<bool, ProxyError> {
        if let Some(core) = self.core_runtime() {
            return Ok(self.report_core_key_backoff(
                &core,
                key_id,
                API_REBALANCE_HTTP_BACKOFF_SCOPE,
                headers,
                analysis,
            ));
        }
        let Some(reason_code) = Self::transient_backoff_reason_code(analysis) else {
            return Ok(false);
        };

        let now = self.backend_time.now_ts();
        let retry_after_secs =
            Self::transient_backoff_retry_after_secs(headers, now, reason_code);
        let cooldown_until = now + retry_after_secs;

        Ok(self
            .store()?
            .arm_api_key_transient_backoff(ApiKeyTransientBackoffArm {
                key_id,
                scope: API_REBALANCE_HTTP_BACKOFF_SCOPE,
                cooldown_until,
                retry_after_secs,
                reason_code: Some(reason_code),
                source_request_log_id: None,
                now,
            })
            .await?
            .is_some())
    }

    #[allow(dead_code)]
    pub(crate) async fn acquire_key_for_http_project(
        &self,
        auth_token_id: Option<&str>,
        project_id: Option<&str>,
    ) -> Result<Option<HttpProjectAffinitySelection>, ProxyError> {
        if self.core_runtime().is_some() {
            let lease = self.core_key_lease(None)?;
            return Ok(Some(HttpProjectAffinitySelection {
                lease,
                binding_effect: KeyEffect::none(),
                selection_effect: KeyEffect::none(),
            }));
        }
        let Some(context) = self
            .resolve_http_project_affinity_context(auth_token_id, project_id)
            .await?
        else {
            return Ok(None);
        };

        let existing_binding = self
            .store()?
            .get_http_project_api_key_affinity(&context.owner_subject, &context.project_id_hash)
            .await?;
        let existing_key_id = existing_binding
            .as_ref()
            .map(|binding| binding.api_key_id.clone());
        let now = self.backend_time.now_ts();

        if let Some(existing_key_id) = existing_key_id.as_deref() {
            let project_backoff = self
                .store()?
                .list_active_api_key_transient_backoffs(
                    &[existing_key_id.to_string()],
                    HTTP_PROJECT_AFFINITY_BACKOFF_SCOPE,
                    now,
                )
                .await?;
            let global_backoff = self
                .store()?
                .list_active_api_key_transient_backoffs(
                    &[existing_key_id.to_string()],
                    HTTP_GLOBAL_BACKOFF_SCOPE,
                    now,
                )
                .await?;
            let is_cooled = project_backoff.contains_key(existing_key_id)
                || global_backoff.contains_key(existing_key_id);
            if !is_cooled
                && let Some(lease) = self
                    .store()?
                    .try_acquire_affinity_specific_key(existing_key_id)
                    .await?
            {
                return Ok(Some(HttpProjectAffinitySelection {
                    lease,
                    binding_effect: Self::http_project_affinity_reused_effect(),
                    selection_effect: KeyEffect::none(),
                }));
            }
        }

        let desired_count = self
            .store()?
            .get_system_settings()
            .await?
            .mcp_session_affinity_key_count;
        let ranked = self
            .rank_http_project_affinity_candidate_keys(&context.affinity_subject, desired_count)
            .await?;
        let ordered = self
            .build_http_project_affinity_candidates(&ranked, now)
            .await?;
        let selection_effect = Self::http_project_affinity_selection_effect(&ordered);
        let existing_key_cooled = existing_key_id.as_ref().is_some_and(|key_id| {
            ordered
                .iter()
                .find(|candidate| candidate.key_id == *key_id)
                .and_then(|candidate| candidate.cooldown_until)
                .is_some()
        });

        for candidate in ordered {
            let key_id = candidate.key_id.clone();
            if let Some(lease) = self
                .store()?
                .try_acquire_affinity_specific_key(&key_id)
                .await?
            {
                self.store()?
                    .set_http_project_api_key_affinity(
                        &context.owner_subject,
                        &context.project_id_hash,
                        &lease.id,
                    )
                    .await?;

                let (binding_effect, selection_effect) = match existing_key_id.as_deref() {
                    None => (
                        Self::http_project_affinity_bound_effect(),
                        selection_effect.clone(),
                    ),
                    Some(existing_key_id) if existing_key_id == lease.id => (
                        Self::http_project_affinity_reused_effect(),
                        if existing_key_cooled {
                            selection_effect.clone()
                        } else {
                            KeyEffect::none()
                        },
                    ),
                    Some(_) if existing_key_cooled => (
                        Self::http_project_affinity_rebound_effect(),
                        if selection_effect.code != KEY_EFFECT_NONE {
                            selection_effect.clone()
                        } else {
                            KeyEffect::new(
                                KEY_EFFECT_HTTP_PROJECT_AFFINITY_COOLDOWN_AVOIDED,
                                "HTTP project affinity skipped a cooled bound key",
                            )
                        },
                    ),
                    Some(_) => (
                        Self::http_project_affinity_rebound_effect(),
                        selection_effect.clone(),
                    ),
                };

                return Ok(Some(HttpProjectAffinitySelection {
                    lease,
                    binding_effect,
                    selection_effect,
                }));
            }
        }

        Err(ProxyError::NoAvailableKeys)
    }

    pub(crate) async fn acquire_key_for_api_route(
        &self,
        auth_token_id: Option<&str>,
        route_key: Option<&str>,
    ) -> Result<ApiRouteAffinitySelection, ProxyError> {
        if self.core_runtime().is_some() {
            let lease = self.core_key_lease(None)?;
            return Ok(ApiRouteAffinitySelection {
                lease,
                binding_effect: KeyEffect::none(),
                selection_effect: KeyEffect::none(),
            });
        }
        let context = self
            .resolve_api_route_affinity_context(auth_token_id, route_key)
            .await?;
        let now = self.backend_time.now_ts();

        if let Some(context) = context.as_ref() {
            let existing_binding = self
                .store()?
                .get_api_route_api_key_affinity(&context.owner_subject, &context.route_key_hash)
                .await?;
            let existing_key_id = existing_binding
                .as_ref()
                .map(|binding| binding.api_key_id.clone());

            if let Some(existing_key_id) = existing_key_id.as_deref() {
                let backoff = self
                    .store()?
                    .list_active_api_key_transient_backoffs(
                        &[existing_key_id.to_string()],
                        API_REBALANCE_HTTP_BACKOFF_SCOPE,
                        now,
                    )
                    .await?;
                if !backoff.contains_key(existing_key_id)
                    && let Some(lease) = self
                        .store()?
                        .try_acquire_affinity_specific_key(existing_key_id)
                        .await?
                {
                    return Ok(ApiRouteAffinitySelection {
                        lease,
                        binding_effect: Self::api_route_affinity_reused_effect(),
                        selection_effect: KeyEffect::none(),
                    });
                }
            }

            let desired_count = self
                .store()?
                .get_system_settings()
                .await?
                .mcp_session_affinity_key_count;
            let ranked = self
                .rank_api_route_affinity_candidate_keys(
                    &context.affinity_subject,
                    Some(desired_count),
                )
                .await?;
            let ordered = self.build_api_rebalance_candidates(&ranked, now).await?;
            let selection_effect = Self::api_rebalance_selection_effect(&ordered);
            let existing_key_cooled = existing_key_id.as_ref().is_some_and(|key_id| {
                ordered
                    .iter()
                    .find(|candidate| candidate.key_id == *key_id)
                    .and_then(|candidate| candidate.cooldown_until)
                    .is_some()
            });

            for candidate in ordered {
                let key_id = candidate.key_id.clone();
                if let Some(lease) = self
                    .store()?
                    .try_acquire_affinity_specific_key(&key_id)
                    .await?
                {
                    self.store()?
                        .set_api_route_api_key_affinity(
                            &context.owner_subject,
                            &context.route_key_hash,
                            &lease.id,
                        )
                        .await?;

                    let (binding_effect, selection_effect) = match existing_key_id.as_deref() {
                        None => (
                            Self::api_route_affinity_bound_effect(),
                            selection_effect.clone(),
                        ),
                        Some(existing_key_id) if existing_key_id == lease.id => (
                            Self::api_route_affinity_reused_effect(),
                            if existing_key_cooled {
                                selection_effect.clone()
                            } else {
                                KeyEffect::none()
                            },
                        ),
                        Some(_) if existing_key_cooled => (
                            Self::api_route_affinity_rebound_effect(),
                            if selection_effect.code != KEY_EFFECT_NONE {
                                selection_effect.clone()
                            } else {
                                KeyEffect::new(
                                    KEY_EFFECT_API_REBALANCE_COOLDOWN_AVOIDED,
                                    "API rebalance skipped a cooled bound key",
                                )
                            },
                        ),
                        Some(_) => (
                            Self::api_route_affinity_rebound_effect(),
                            selection_effect.clone(),
                        ),
                    };

                    return Ok(ApiRouteAffinitySelection {
                        lease,
                        binding_effect,
                        selection_effect,
                    });
                }
            }

            return Err(ProxyError::NoAvailableKeys);
        }

        let affinity_subject = match auth_token_id {
            Some(token_id) => {
                let user_id = self.store()?.find_user_id_by_token(token_id).await?;
                match user_id {
                    Some(user_id) => format!("user:{user_id}:api"),
                    None => format!("token:{token_id}:api"),
                }
            }
            None => "anonymous:api".to_string(),
        };
        let ranked = self
            .rank_api_route_affinity_candidate_keys(&affinity_subject, None)
            .await?;
        let ordered = self.build_api_rebalance_candidates(&ranked, now).await?;
        let selection_effect = Self::api_rebalance_selection_effect(&ordered);
        let preferred_key_id = ordered.first().map(|candidate| candidate.key_id.clone());

        for candidate in ordered {
            let key_id = candidate.key_id.clone();
            if let Some(lease) = self
                .store()?
                .try_acquire_affinity_specific_key(&key_id)
                .await?
            {
                let selection_effect = if preferred_key_id.as_deref() == Some(key_id.as_str()) {
                    selection_effect.clone()
                } else {
                    KeyEffect::none()
                };
                return Ok(ApiRouteAffinitySelection {
                    lease,
                    binding_effect: KeyEffect::none(),
                    selection_effect,
                });
            }
        }

        Err(ProxyError::NoAvailableKeys)
    }

    pub(crate) async fn acquire_key_for_rebalance_mcp_http_call(
        &self,
    ) -> Result<ApiKeyLease, ProxyError> {
        if self.core_runtime().is_some() {
            return self.core_key_lease(None);
        }
        let ranked = self.store()?.list_mcp_session_candidate_key_ids().await?;
        if ranked.is_empty() {
            return Err(ProxyError::NoAvailableKeys);
        }

        let now = self.backend_time.now_ts();
        let ordered = self
            .build_rebalance_mcp_http_candidates(&ranked, now)
            .await?;
        for candidate in ordered {
            if let Some(lease) = self
                .store()?
                .try_acquire_affinity_specific_key(&candidate.key_id)
                .await?
            {
                return Ok(lease);
            }
        }

        Err(ProxyError::NoAvailableKeys)
    }

    async fn build_rebalance_mcp_http_candidates(
        &self,
        ranked: &[String],
        now: i64,
    ) -> Result<Vec<HttpProjectAffinityCandidate>, ProxyError> {
        let cooldowns = self
            .store()?
            .list_active_api_key_transient_backoffs(ranked, REBALANCE_MCP_HTTP_BACKOFF_SCOPE, now)
            .await?;
        let recent_rate_limited_counts = self
            .store()?
            .list_recent_rate_limited_request_counts_for_keys(
                ranked,
                now - HTTP_PROJECT_AFFINITY_RECENT_PRESSURE_WINDOW_SECS,
            )
            .await?;
        let recent_billable_counts = self
            .store()?
            .list_recent_billable_request_counts_for_keys(
                ranked,
                now - HTTP_PROJECT_AFFINITY_RECENT_PRESSURE_WINDOW_SECS,
            )
            .await?;
        let last_used_at = self.store()?.list_api_key_last_used_at(ranked).await?;

        let mut candidates = ranked
            .iter()
            .enumerate()
            .map(|(stable_rank_index, key_id)| HttpProjectAffinityCandidate {
                key_id: key_id.clone(),
                stable_rank_index,
                cooldown_until: cooldowns.get(key_id).map(|state| state.cooldown_until),
                recent_rate_limited_count: recent_rate_limited_counts
                    .get(key_id)
                    .copied()
                    .unwrap_or(0),
                recent_billable_request_count: recent_billable_counts
                    .get(key_id)
                    .copied()
                    .unwrap_or(0),
                last_used_at: last_used_at.get(key_id).copied().unwrap_or(0),
            })
            .collect::<Vec<_>>();
        Self::order_http_project_affinity_candidates(&mut candidates);
        Ok(candidates)
    }

    async fn maybe_arm_rebalance_mcp_http_backoff(
        &self,
        key_id: &str,
        headers: &HeaderMap,
        analysis: &AttemptAnalysis,
    ) -> Result<bool, ProxyError> {
        if let Some(core) = self.core_runtime() {
            return Ok(self.report_core_key_backoff(
                &core,
                key_id,
                REBALANCE_MCP_HTTP_BACKOFF_SCOPE,
                headers,
                analysis,
            ));
        }
        let Some(reason_code) = Self::transient_backoff_reason_code(analysis) else {
            return Ok(false);
        };

        let now = self.backend_time.now_ts();
        let retry_after_secs =
            Self::transient_backoff_retry_after_secs(headers, now, reason_code);
        let cooldown_until = now + retry_after_secs;

        Ok(self
            .store()?
            .arm_api_key_transient_backoff(ApiKeyTransientBackoffArm {
                key_id,
                scope: REBALANCE_MCP_HTTP_BACKOFF_SCOPE,
                cooldown_until,
                retry_after_secs,
                reason_code: Some(reason_code),
                source_request_log_id: None,
                now,
            })
            .await?
            .is_some())
    }

    pub(crate) async fn acquire_key_for(
        &self,
        auth_token_id: Option<&str>,
    ) -> Result<ApiKeyLease, ProxyError> {
        if self.core_runtime().is_some() {
            return self.core_key_lease(None);
        }
        let Some(token_id) = auth_token_id else {
            // No token id (e.g. certain internal or dev flows) → plain global scheduling.
            return self
                .store()?
                .acquire_key_avoiding_transient_backoff(HTTP_GLOBAL_BACKOFF_SCOPE)
                .await;
        };

        if let Some(user_id) = self.store()?.find_user_id_by_token(token_id).await? {
            let user_primary = self
                .store()?
                .get_user_primary_api_key_affinity(&user_id)
                .await?;
            let token_primary = self
                .store()?
                .get_token_primary_api_key_affinity(token_id)
                .await?;
            let legacy_primary = if user_primary.is_none() && token_primary.is_none() {
                self.store()?
                    .find_recent_primary_candidate_for_user(&user_id)
                    .await?
            } else {
                None
            };

            let mut candidates = Vec::new();
            if let Some(user_primary) = user_primary.as_ref() {
                candidates.push((user_primary.clone(), false));
            }
            if let Some(token_primary) = token_primary.as_ref()
                && token_primary.user_id.as_deref() == Some(user_id.as_str())
                && !candidates
                    .iter()
                    .any(|(candidate, _)| candidate == &token_primary.api_key_id)
            {
                candidates.push((token_primary.api_key_id.clone(), false));
            }
            if let Some(legacy_primary) = legacy_primary.as_ref()
                && !candidates
                    .iter()
                    .any(|(candidate, _)| candidate == legacy_primary)
            {
                candidates.push((legacy_primary.clone(), true));
            }

            for (key_id, sync_on_acquire) in candidates {
                if let Some(lease) = self
                    .store()?
                    .try_acquire_affinity_specific_key_avoiding_transient_backoff(
                        &key_id,
                        HTTP_GLOBAL_BACKOFF_SCOPE,
                    )
                    .await?
                {
                    if sync_on_acquire {
                        self.store()?
                            .sync_user_primary_api_key_affinity(&user_id, &lease.id)
                            .await?;
                    }
                    return Ok(lease);
                }
            }

            if user_primary.is_some() || token_primary.is_some() {
                return self
                    .rebind_user_primary_affinity(&user_id, user_primary.as_deref())
                    .await;
            }

            let lease = self
                .store()?
                .acquire_key_avoiding_transient_backoff(HTTP_GLOBAL_BACKOFF_SCOPE)
                .await?;
            self.store()?
                .sync_user_primary_api_key_affinity(&user_id, &lease.id)
                .await?;
            return Ok(lease);
        }

        if let Some(token_primary) = self
            .store()?
            .get_token_primary_api_key_affinity(token_id)
            .await?
        {
            if let Some(lease) = self
                .store()?
                .try_acquire_affinity_specific_key_avoiding_transient_backoff(
                    &token_primary.api_key_id,
                    HTTP_GLOBAL_BACKOFF_SCOPE,
                )
                .await?
            {
                return Ok(lease);
            }

            return self
                .rebind_token_primary_affinity(token_id, Some(&token_primary.api_key_id))
                .await;
        }

        let lease = self
            .store()?
            .acquire_key_avoiding_transient_backoff(HTTP_GLOBAL_BACKOFF_SCOPE)
            .await?;
        self.store()?
            .set_token_primary_api_key_affinity(token_id, None, &lease.id)
            .await?;
        Ok(lease)
    }

    pub(crate) async fn acquire_key_for_research_request(
        &self,
        auth_token_id: Option<&str>,
        research_request_id: Option<&str>,
    ) -> Result<ApiKeyLease, ProxyError> {
        if self.core_runtime().is_some() {
            return self.core_key_lease(None);
        }
        let now = self.backend_time.now_ts();

        if let Some(request_id) = research_request_id {
            let mut candidate_key_id = {
                let mut state = self.research_request_affinity.lock().await;
                state.get_candidate(request_id, now)
            };

            if candidate_key_id.is_none()
                && let Some((key_id, owner_token_id, _expires_at)) = self
                    .store()?
                    .get_research_request_affinity(request_id, now)
                    .await?
            {
                self.populate_research_request_affinity_caches(
                    request_id,
                    &key_id,
                    &owner_token_id,
                    now,
                )
                .await;
                candidate_key_id = Some(key_id);
            }

            if let Some(key_id) = candidate_key_id {
                if let Some(lease) = self
                    .store()?
                    .try_acquire_affinity_specific_key(&key_id)
                    .await?
                {
                    return Ok(lease);
                }
                return Err(ProxyError::NoAvailableKeys);
            }
        }

        self.acquire_key_for(auth_token_id).await
    }

    pub(crate) async fn populate_research_request_affinity_caches(
        &self,
        request_id: &str,
        key_id: &str,
        token_id: &str,
        now: i64,
    ) {
        {
            let mut state = self.research_request_affinity.lock().await;
            state.record_mapping(request_id, key_id, now);
        }
        let mut owner_state = self.research_request_owner_affinity.lock().await;
        owner_state.record_mapping(request_id, token_id, now);
    }

    pub(crate) async fn record_research_request_affinity(
        &self,
        request_id: &str,
        key_id: &str,
        token_id: &str,
    ) -> Result<(), ProxyError> {
        let now = self.backend_time.now_ts();
        self.populate_research_request_affinity_caches(request_id, key_id, token_id, now)
            .await;
        if let Some(core) = self.core_runtime() {
            core.record_research_affinity(
                request_id,
                key_id,
                token_id,
                now + RESEARCH_REQUEST_AFFINITY_TTL_SECS,
                now,
            );
            core.observe_affinity(
                hikari_protocol::AffinityKind::ResearchRequest,
                request_id,
                key_id,
                Some(request_id),
                Some(token_id),
                None,
            );
            return Ok(());
        }
        self.store()?
            .save_research_request_affinity(
                request_id,
                key_id,
                token_id,
                now + RESEARCH_REQUEST_AFFINITY_TTL_SECS,
            )
            .await
    }

    pub async fn upsert_research_request_affinity(
        &self,
        request_id: &str,
        key_id: &str,
        token_id: &str,
        expires_at: i64,
    ) -> Result<(), ProxyError> {
        let now = self.backend_time.now_ts();
        self.populate_research_request_affinity_caches(request_id, key_id, token_id, now)
            .await;
        if let Some(core) = self.core_runtime() {
            core.record_research_affinity(request_id, key_id, token_id, expires_at, now);
            return Ok(());
        }
        self.store()?
            .save_research_request_affinity(request_id, key_id, token_id, expires_at)
            .await
    }

    pub async fn get_research_request_affinity(
        &self,
        request_id: &str,
    ) -> Result<Option<(String, String, i64)>, ProxyError> {
        if let Some(core) = self.core_runtime() {
            // The record is written by this instance on the terminal research response;
            // after a restart it is gone and the request is re-created by the client.
            return Ok(core.research_affinity(request_id, self.backend_time.now_ts()));
        }
        self.store()?
            .get_research_request_affinity(request_id, self.backend_time.now_ts())
            .await
    }

    pub async fn is_research_request_owned_by(
        &self,
        request_id: &str,
        token_id: Option<&str>,
    ) -> Result<bool, ProxyError> {
        let Some(token_id) = token_id else {
            return Ok(false);
        };

        let now = self.backend_time.now_ts();
        if let Some(owner) = {
            let mut state = self.research_request_owner_affinity.lock().await;
            state.get_candidate(request_id, now)
        } {
            return Ok(owner == token_id);
        }

        if let Some(core) = self.core_runtime() {
            if let Some((key_id, owner_token_id, _expires_at)) =
                core.research_affinity(request_id, now)
            {
                self.populate_research_request_affinity_caches(
                    request_id,
                    &key_id,
                    &owner_token_id,
                    now,
                )
                .await;
                return Ok(owner_token_id == token_id);
            }
            // The record is instance-local. Ask control whether the request still has a
            // binding so the key affinity is warm, but ownership cannot be proven from a
            // resolve answer alone, so the request is not attributed to this token.
            core.resolve_affinity(
                hikari_protocol::AffinityKind::ResearchRequest,
                request_id,
                Some(token_id),
                None,
            )
            .await;
            return Ok(false);
        }

        match self
            .store()?
            .get_research_request_affinity(request_id, now)
            .await
        {
            Ok(Some((key_id, owner_token_id, _expires_at))) => {
                self.populate_research_request_affinity_caches(
                    request_id,
                    &key_id,
                    &owner_token_id,
                    now,
                )
                .await;
                Ok(owner_token_id == token_id)
            }
            Ok(None) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn reconcile_key_health(
        &self,
        lease: &ApiKeyLease,
        source: &str,
        analysis: &AttemptAnalysis,
        auth_token_id: Option<&str>,
    ) -> Result<KeyEffect, ProxyError> {
        if let Some(core) = self.core_runtime() {
            // Key health changes are control-plane facts. The core spools a `KeyHealth`
            // event and keeps its local snapshot until control publishes the next one.
            let now = self.backend_time.now_ts();
            return match &analysis.key_health_action {
                KeyHealthAction::None => {
                    if analysis.status == OUTCOME_SUCCESS
                        && core.key_status(&lease.id, now).as_deref() == Some("exhausted")
                    {
                        core.report_key_health(
                            &lease.id,
                            crate::core::KEY_HEALTH_RESTORED_ACTIVE,
                            None,
                            None,
                            None,
                            Some(source),
                        );
                        return Ok(KeyEffect::new(
                            KEY_EFFECT_RESTORED_ACTIVE,
                            "The system automatically restored this exhausted key to active",
                        ));
                    }
                    Ok(KeyEffect::none())
                }
                KeyHealthAction::MarkExhausted => {
                    core.report_key_health(
                        &lease.id,
                        crate::core::KEY_HEALTH_MARKED_EXHAUSTED,
                        Some("quota"),
                        None,
                        None,
                        Some(source),
                    );
                    Ok(KeyEffect::new(
                        KEY_EFFECT_MARKED_EXHAUSTED,
                        "The system automatically marked this key as exhausted",
                    ))
                }
                KeyHealthAction::Quarantine(decision) => {
                    core.report_key_health(
                        &lease.id,
                        crate::core::KEY_HEALTH_QUARANTINED,
                        Some(&decision.reason_code),
                        None,
                        None,
                        Some(source),
                    );
                    Ok(KeyEffect::new(
                        KEY_EFFECT_QUARANTINED,
                        "The system automatically quarantined this key",
                    ))
                }
            };
        }
        match &analysis.key_health_action {
            KeyHealthAction::None => {
                if analysis.status != OUTCOME_SUCCESS {
                    return Ok(KeyEffect::none());
                }
                if self
                    .store()?
                    .is_low_quota_depleted_this_month(&lease.id)
                    .await?
                {
                    return Ok(KeyEffect::none());
                }
                let before = self.store()?.fetch_key_state_snapshot(&lease.id).await?;
                let changed = self.store()?.restore_active_status(&lease.secret).await?;
                if !changed {
                    return Ok(KeyEffect::none());
                }
                let after = self.store()?.fetch_key_state_snapshot(&lease.id).await?;
                self.store()?
                    .insert_api_key_maintenance_record(ApiKeyMaintenanceRecord {
                        id: nanoid!(12),
                        key_id: lease.id.clone(),
                        source: MAINTENANCE_SOURCE_SYSTEM.to_string(),
                        operation_code: MAINTENANCE_OP_AUTO_RESTORE_ACTIVE.to_string(),
                        operation_summary: "自动恢复为 active".to_string(),
                        reason_code: None,
                        reason_summary: Some("成功请求触发从 exhausted 恢复".to_string()),
                        reason_detail: Some(format!("source={source}")),
                        request_log_id: None,
                        auth_token_log_id: None,
                        auth_token_id: auth_token_id.map(str::to_string),
                        actor_user_id: None,
                        actor_display_name: None,
                        status_before: before.status,
                        status_after: after.status,
                        quarantine_before: before.quarantined,
                        quarantine_after: after.quarantined,
                        created_at: self.backend_time.now_ts(),
                    })
                    .await?;
                Ok(KeyEffect::new(
                    KEY_EFFECT_RESTORED_ACTIVE,
                    "The system automatically restored this exhausted key to active",
                ))
            }
            KeyHealthAction::MarkExhausted => {
                let before = self.store()?.fetch_key_state_snapshot(&lease.id).await?;
                let changed = self.store()?.mark_quota_exhausted(&lease.secret).await?;
                if analysis.tavily_status_code == Some(432) {
                    let _ = self
                        .store()?
                        .record_low_quota_depletion_if_needed(
                            &lease.id,
                            self.low_quota_depletion_threshold,
                        )
                        .await?;
                }
                if !changed {
                    return Ok(KeyEffect::none());
                }
                let after = self.store()?.fetch_key_state_snapshot(&lease.id).await?;
                self.store()?
                    .insert_api_key_maintenance_record(ApiKeyMaintenanceRecord {
                        id: nanoid!(12),
                        key_id: lease.id.clone(),
                        source: MAINTENANCE_SOURCE_SYSTEM.to_string(),
                        operation_code: MAINTENANCE_OP_AUTO_MARK_EXHAUSTED.to_string(),
                        operation_summary: "自动标记为 exhausted".to_string(),
                        reason_code: Some("quota_exhausted".to_string()),
                        reason_summary: Some("上游额度耗尽".to_string()),
                        reason_detail: Some(format!("source={source}")),
                        request_log_id: None,
                        auth_token_log_id: None,
                        auth_token_id: auth_token_id.map(str::to_string),
                        actor_user_id: None,
                        actor_display_name: None,
                        status_before: before.status,
                        status_after: after.status,
                        quarantine_before: before.quarantined,
                        quarantine_after: after.quarantined,
                        created_at: self.backend_time.now_ts(),
                    })
                    .await?;
                Ok(KeyEffect::new(
                    KEY_EFFECT_MARKED_EXHAUSTED,
                    "The system automatically marked this key as exhausted",
                ))
            }
            KeyHealthAction::Quarantine(decision) => {
                let before = self.store()?.fetch_key_state_snapshot(&lease.id).await?;
                let inserted = self
                    .store()?
                    .quarantine_key_by_id(
                        &lease.id,
                        source,
                        &decision.reason_code,
                        &decision.reason_summary,
                        &decision.reason_detail,
                    )
                    .await?;
                if !inserted {
                    return Ok(KeyEffect::none());
                }
                let after = self.store()?.fetch_key_state_snapshot(&lease.id).await?;
                self.store()?
                    .insert_api_key_maintenance_record(ApiKeyMaintenanceRecord {
                        id: nanoid!(12),
                        key_id: lease.id.clone(),
                        source: MAINTENANCE_SOURCE_SYSTEM.to_string(),
                        operation_code: MAINTENANCE_OP_AUTO_QUARANTINE.to_string(),
                        operation_summary: "自动隔离 Key".to_string(),
                        reason_code: Some(decision.reason_code.clone()),
                        reason_summary: Some(decision.reason_summary.clone()),
                        reason_detail: Some(decision.reason_detail.clone()),
                        request_log_id: None,
                        auth_token_log_id: None,
                        auth_token_id: auth_token_id.map(str::to_string),
                        actor_user_id: None,
                        actor_display_name: None,
                        status_before: before.status,
                        status_after: after.status,
                        quarantine_before: before.quarantined,
                        quarantine_after: after.quarantined,
                        created_at: self.backend_time.now_ts(),
                    })
                    .await?;
                Ok(KeyEffect::new(
                    KEY_EFFECT_QUARANTINED,
                    "The system automatically quarantined this key",
                ))
            }
        }
    }

    pub(crate) async fn clear_transient_backoffs_after_success(
        &self,
        key_id: &str,
        source: &str,
        auth_token_id: Option<&str>,
    ) -> Result<KeyEffect, ProxyError> {
        if let Some(core) = self.core_runtime() {
            let now = self.backend_time.now_ts();
            if !core.key_transient_backoff_active(key_id, now) {
                return Ok(KeyEffect::none());
            }
            core.report_core_key_clear(key_id, None);
            return Ok(Self::transient_backoff_cleared_effect());
        }
        let now = self.backend_time.now_ts();
        let before = self.store()?.fetch_key_state_snapshot(key_id).await?;
        let cleared = self
            .store()?
            .clear_api_key_transient_backoffs(
                key_id,
                &[
                    MCP_SESSION_INIT_BACKOFF_SCOPE,
                    HTTP_PROJECT_AFFINITY_BACKOFF_SCOPE,
                    HTTP_GLOBAL_BACKOFF_SCOPE,
                    API_REBALANCE_HTTP_BACKOFF_SCOPE,
                    REBALANCE_MCP_HTTP_BACKOFF_SCOPE,
                ],
                FAILURE_KIND_UPSTREAM_UNKNOWN_403,
                now,
            )
            .await?;
        if cleared <= 0 {
            return Ok(KeyEffect::none());
        }
        let after = self.store()?.fetch_key_state_snapshot(key_id).await?;
        self.store()?
            .insert_api_key_maintenance_record(ApiKeyMaintenanceRecord {
                id: nanoid!(12),
                key_id: key_id.to_string(),
                source: MAINTENANCE_SOURCE_SYSTEM.to_string(),
                operation_code: MAINTENANCE_OP_AUTO_CLEAR_TRANSIENT_BACKOFF.to_string(),
                operation_summary: "自动解除临时降级".to_string(),
                reason_code: Some("transient_success_recovery".to_string()),
                reason_summary: Some("后续成功请求或额度同步确认 Key 可用".to_string()),
                reason_detail: Some(format!("source={source}; cleared_backoffs={cleared}")),
                request_log_id: None,
                auth_token_log_id: None,
                auth_token_id: auth_token_id.map(str::to_string),
                actor_user_id: None,
                actor_display_name: None,
                status_before: before.status,
                status_after: after.status,
                quarantine_before: before.quarantined,
                quarantine_after: after.quarantined,
                created_at: now,
            })
            .await?;
        Ok(Self::transient_backoff_cleared_effect())
    }

    pub(crate) async fn link_transient_backoff_clear_request_log(
        &self,
        key_effect: &KeyEffect,
        key_id: &str,
        request_log_id: i64,
    ) -> Result<(), ProxyError> {
        if self.core_runtime().is_some() {
            return Ok(());
        }
        if key_effect.code != KEY_EFFECT_TRANSIENT_BACKOFF_CLEARED {
            return Ok(());
        }
        self.store()?
            .link_latest_transient_backoff_clear_record(
                key_id,
                request_log_id,
                self.backend_time.now_ts(),
            )
            .await
    }

    pub(crate) async fn maybe_quarantine_usage_error(
        &self,
        key_id: &str,
        source: &str,
        err: &ProxyError,
    ) -> Result<(), ProxyError> {
        if let Some(core) = self.core_runtime() {
            if let ProxyError::UsageHttp { status, body } = err
                && let Some(decision) = classify_quarantine_reason(
                    Some(status.as_u16() as i64),
                    body.as_bytes(),
                )
            {
                core.report_key_health(
                    key_id,
                    crate::core::KEY_HEALTH_QUARANTINED,
                    Some(&decision.reason_code),
                    None,
                    None,
                    Some(source),
                );
            }
            return Ok(());
        }
        let ProxyError::UsageHttp { status, body } = err else {
            return Ok(());
        };
        let Some(decision) =
            classify_quarantine_reason(Some(status.as_u16() as i64), body.as_bytes())
        else {
            return Ok(());
        };
        let before = self.store()?.fetch_key_state_snapshot(key_id).await?;
        let inserted = self
            .store()?
            .quarantine_key_by_id(
                key_id,
                source,
                &decision.reason_code,
                &decision.reason_summary,
                &decision.reason_detail,
            )
            .await?;
        if inserted {
            let after = self.store()?.fetch_key_state_snapshot(key_id).await?;
            self.store()?
                .insert_api_key_maintenance_record(ApiKeyMaintenanceRecord {
                    id: nanoid!(12),
                    key_id: key_id.to_string(),
                    source: MAINTENANCE_SOURCE_SYSTEM.to_string(),
                    operation_code: MAINTENANCE_OP_AUTO_QUARANTINE.to_string(),
                    operation_summary: "自动隔离 Key".to_string(),
                    reason_code: Some(decision.reason_code),
                    reason_summary: Some(decision.reason_summary),
                    reason_detail: Some(decision.reason_detail),
                    request_log_id: None,
                    auth_token_log_id: None,
                    auth_token_id: None,
                    actor_user_id: None,
                    actor_display_name: None,
                    status_before: before.status,
                    status_after: after.status,
                    quarantine_before: before.quarantined,
                    quarantine_after: after.quarantined,
                    created_at: self.backend_time.now_ts(),
                })
                .await?;
        }
        Ok(())
    }
}
