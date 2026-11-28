#[cfg(test)]
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct QuotaSubjectDbLease {
    pub(crate) subject: String,
    pub(crate) owner: String,
    pub(crate) ttl: Duration,
}

impl KeyStore {
    const USER_DEBUG_INFO_SHARED_CACHE_TTL: Duration = Duration::from_secs(5);

    pub(crate) async fn user_debug_info_shared(&self, user_id: &str) -> Result<bool, ProxyError> {
        self.user_debug_info_shared_pg(user_id).await
    }

    pub(crate) async fn set_user_debug_info_shared(
        &self,
        user_id: &str,
        shared: bool,
    ) -> Result<bool, ProxyError> {
        self.set_user_debug_info_shared_pg(user_id, shared).await
    }

    pub(crate) async fn user_debug_info_shared_bulk(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, bool>, ProxyError> {
        self.user_debug_info_shared_bulk_pg(user_ids).await
    }

    async fn resolve_request_rollup_user_id(
        &self,
        token_id: &str,
        billing_subject: Option<&str>,
    ) -> Result<Option<String>, ProxyError> {
        if let Some(user_id) = billing_subject.and_then(|subject| subject.strip_prefix("account:"))
        {
            return Ok(Some(user_id.to_string()));
        }

        self.find_user_id_by_token_fresh(token_id).await
    }

    async fn upsert_oauth_account_with_options(
        &self,
        profile: &OAuthAccountProfile,
        touch_last_login_at: bool,
        refresh_token_update: Option<(&str, &str)>,
    ) -> Result<UserIdentity, ProxyError> {
        self.upsert_oauth_account_with_options_pg(
            profile,
            touch_last_login_at,
            refresh_token_update,
        )
        .await
    }

    pub(crate) async fn upsert_oauth_account(
        &self,
        profile: &OAuthAccountProfile,
    ) -> Result<UserIdentity, ProxyError> {
        self.upsert_oauth_account_with_options(profile, true, None)
            .await
    }

    pub(crate) async fn refresh_oauth_account_profile(
        &self,
        profile: &OAuthAccountProfile,
    ) -> Result<UserIdentity, ProxyError> {
        self.upsert_oauth_account_with_options(profile, false, None)
            .await
    }

    pub(crate) async fn refresh_oauth_account_profile_with_refresh_token(
        &self,
        profile: &OAuthAccountProfile,
        refresh_token_ciphertext: &str,
        refresh_token_nonce: &str,
    ) -> Result<UserIdentity, ProxyError> {
        self.upsert_oauth_account_with_options(
            profile,
            false,
            Some((refresh_token_ciphertext, refresh_token_nonce)),
        )
        .await
    }

    pub(crate) async fn oauth_account_exists(
        &self,
        provider: &str,
        provider_user_id: &str,
    ) -> Result<bool, ProxyError> {
        self.oauth_account_exists_pg(provider, provider_user_id)
            .await
    }

    pub(crate) async fn set_oauth_account_refresh_token(
        &self,
        provider: &str,
        provider_user_id: &str,
        refresh_token_ciphertext: &str,
        refresh_token_nonce: &str,
    ) -> Result<(), ProxyError> {
        self.set_oauth_account_refresh_token_pg(
            provider,
            provider_user_id,
            refresh_token_ciphertext,
            refresh_token_nonce,
        )
        .await
    }

    pub(crate) async fn set_user_active_status(
        &self,
        user_id: &str,
        active: bool,
    ) -> Result<(), ProxyError> {
        self.set_user_active_status_pg(user_id, active).await
    }

    pub(crate) async fn list_oauth_accounts_with_refresh_token(
        &self,
        provider: &str,
    ) -> Result<Vec<OAuthAccountRefreshTokenRecord>, ProxyError> {
        self.list_oauth_accounts_with_refresh_token_pg(provider)
            .await
    }

    pub(crate) async fn record_oauth_account_profile_sync_success(
        &self,
        provider: &str,
        provider_user_id: &str,
        attempted_at: i64,
    ) -> Result<(), ProxyError> {
        self.record_oauth_account_profile_sync_success_pg(provider, provider_user_id, attempted_at)
            .await
    }

    pub(crate) async fn record_oauth_account_profile_sync_failure(
        &self,
        provider: &str,
        provider_user_id: &str,
        attempted_at: i64,
        error: &str,
    ) -> Result<(), ProxyError> {
        self.record_oauth_account_profile_sync_failure_pg(
            provider,
            provider_user_id,
            attempted_at,
            error,
        )
        .await
    }

    pub(crate) async fn ensure_user_token_binding(
        &self,
        user_id: &str,
        note: Option<&str>,
    ) -> Result<AuthTokenSecret, ProxyError> {
        self.ensure_user_token_binding_with_preferred(user_id, note, None)
            .await
    }

    pub(crate) async fn create_user_bound_access_token(
        &self,
        user_id: &str,
        note: Option<&str>,
    ) -> Result<AuthTokenSecret, ProxyError> {
        self.create_user_bound_access_token_pg(user_id, note).await
    }

    pub(crate) async fn delete_user_bound_access_token(
        &self,
        user_id: &str,
        token_id: &str,
    ) -> Result<(), ProxyError> {
        self.delete_user_bound_access_token_pg(user_id, token_id)
            .await
    }

    pub(crate) async fn fetch_active_token_secret_by_id(
        &self,
        token_id: &str,
    ) -> Result<Option<AuthTokenSecret>, ProxyError> {
        self.fetch_active_token_secret_by_id_pg(token_id).await
    }

    pub(crate) async fn ensure_user_token_binding_with_preferred(
        &self,
        user_id: &str,
        note: Option<&str>,
        preferred_token_id: Option<&str>,
    ) -> Result<AuthTokenSecret, ProxyError> {
        self.ensure_user_token_binding_with_preferred_pg(user_id, note, preferred_token_id)
            .await
    }

    pub(crate) async fn fetch_user_token_any_status(
        &self,
        user_id: &str,
    ) -> Result<Option<AuthTokenSecret>, ProxyError> {
        self.fetch_user_token_any_status_pg(user_id).await
    }

    pub(crate) async fn get_user_token(
        &self,
        user_id: &str,
    ) -> Result<UserTokenLookup, ProxyError> {
        self.get_user_token_pg(user_id).await
    }

    pub(crate) async fn create_user_session(
        &self,
        user: &UserIdentity,
        session_max_age_secs: i64,
    ) -> Result<UserSession, ProxyError> {
        self.create_user_session_pg(user, session_max_age_secs)
            .await
    }

    pub(crate) async fn get_user_session(
        &self,
        token: &str,
    ) -> Result<Option<UserSession>, ProxyError> {
        self.get_user_session_pg(token).await
    }

    pub(crate) async fn revoke_user_session(&self, token: &str) -> Result<(), ProxyError> {
        self.revoke_user_session_pg(token).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn insert_token_log(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        request_kind: &TokenRequestKind,
        failure_kind: Option<&str>,
        key_effect_code: &str,
        key_effect_summary: Option<&str>,
        binding_effect_code: &str,
        binding_effect_summary: Option<&str>,
        selection_effect_code: &str,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<UserBusinessCallEventWriteDecision, ProxyError> {
        self.insert_token_log_pg(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            request_kind,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            binding_effect_code,
            binding_effect_summary,
            selection_effect_code,
            selection_effect_summary,
            request_log_id,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn insert_token_log_pending_billing(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        billing_subject: &str,
        request_kind: &TokenRequestKind,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: &str,
        key_effect_summary: Option<&str>,
        binding_effect_code: &str,
        binding_effect_summary: Option<&str>,
        selection_effect_code: &str,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<(i64, UserBusinessCallEventWriteDecision), ProxyError> {
        let created_at = self.backend_time.now_ts();
        let request_kind = self
            .resolve_token_log_request_kind(request_log_id, request_kind)
            .await?;
        let counts_business_quota = if request_kind.key == "mcp:session-delete-unsupported" {
            0_i64
        } else if counts_business_quota {
            1_i64
        } else {
            0_i64
        };
        let business_credits = if request_kind.key == "mcp:session-delete-unsupported" {
            None
        } else {
            Some(business_credits)
        };
        let failure_kind = failure_kind
            .map(str::to_string)
            .or_else(|| classify_failure_kind(path, http_status, mcp_status, error_message, &[]));
        let key_effect_summary = key_effect_summary.map(str::to_string);
        let binding_effect_summary = binding_effect_summary.map(str::to_string);
        let selection_effect_summary = selection_effect_summary.map(str::to_string);
        let diagnostic_metadata = self
            .resolve_request_log_diagnostic_metadata(request_log_id)
            .await?;
        let request_user_id = diagnostic_metadata.request_user_id.clone().or(self
            .resolve_request_rollup_user_id(token_id, Some(billing_subject))
            .await?);
        let request_log_created_at = diagnostic_metadata.created_at;
        let upstream_operation_for_business = diagnostic_metadata.upstream_operation.clone();
        let operation_started = Instant::now();
        let billing_subject_kind = classify_billing_subject_kind(billing_subject);
        let log_id = match self
            .insert_token_log_pending_billing_once(
                token_id,
                method,
                path,
                query,
                http_status,
                mcp_status,
                counts_business_quota,
                result_status,
                error_message,
                business_credits,
                billing_subject,
                &request_kind,
                api_key_id,
                failure_kind.as_deref(),
                key_effect_code,
                key_effect_summary.as_deref(),
                binding_effect_code,
                binding_effect_summary.as_deref(),
                selection_effect_code,
                selection_effect_summary.as_deref(),
                request_log_id,
                created_at,
                request_user_id.as_deref(),
                &diagnostic_metadata,
            )
            .await
        {
            Ok(log_id) => {
                log_slow_db_operation(
                    "insert_token_log_pending_billing",
                    operation_started.elapsed(),
                    Some(
                        format!(
                            "request_path={path}, request_kind={}, billing_subject_kind={billing_subject_kind}",
                            request_kind.key
                        )
                        .as_str(),
                    ),
                );
                log_id
            }
            Err(err) => {
                log_db_operation_error(
                    "insert_token_log_pending_billing",
                    operation_started.elapsed(),
                    Some(
                        format!(
                            "request_path={path}, request_kind={}, billing_subject_kind={billing_subject_kind}",
                            request_kind.key
                        )
                        .as_str(),
                    ),
                    &err,
                );
                return Err(err);
            }
        };
        self.request_stats_coalescer
            .enqueue_auth_token_activity(token_id, request_user_id.as_deref(), created_at)
            .await;
        Ok((
            log_id,
            build_user_business_call_event_write(
                request_user_id,
                request_log_id,
                counts_business_quota,
                upstream_operation_for_business,
                result_status,
                request_log_created_at.unwrap_or(created_at),
            ),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_token_log_pending_billing_once(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: i64,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: Option<i64>,
        billing_subject: &str,
        request_kind: &TokenRequestKind,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: &str,
        key_effect_summary: Option<&str>,
        binding_effect_code: &str,
        binding_effect_summary: Option<&str>,
        selection_effect_code: &str,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
        created_at: i64,
        request_user_id: Option<&str>,
        diagnostic_metadata: &RequestLogDiagnosticMetadata,
    ) -> Result<i64, ProxyError> {
        self.insert_token_log_pending_billing_once_pg(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            billing_subject,
            request_kind,
            api_key_id,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            binding_effect_code,
            binding_effect_summary,
            selection_effect_code,
            selection_effect_summary,
            request_log_id,
            created_at,
            request_user_id,
            diagnostic_metadata,
        )
        .await
    }

    async fn resolve_request_log_diagnostic_metadata(
        &self,
        request_log_id: Option<i64>,
    ) -> Result<RequestLogDiagnosticMetadata, ProxyError> {
        self.resolve_request_log_diagnostic_metadata_pg(request_log_id)
            .await
    }

    async fn resolve_token_log_request_kind(
        &self,
        request_log_id: Option<i64>,
        fallback: &TokenRequestKind,
    ) -> Result<TokenRequestKind, ProxyError> {
        self.resolve_token_log_request_kind_pg(request_log_id, fallback)
            .await
    }

    pub(crate) async fn list_pending_billing_log_ids(
        &self,
        billing_subject: &str,
    ) -> Result<Vec<i64>, ProxyError> {
        self.list_pending_billing_log_ids_pg(billing_subject).await
    }

    pub(crate) async fn list_pending_billing_subjects_for_token(
        &self,
        token_id: &str,
    ) -> Result<Vec<String>, ProxyError> {
        self.list_pending_billing_subjects_for_token_pg(token_id)
            .await
    }

    pub(crate) async fn apply_pending_billing_log(
        &self,
        log_id: i64,
    ) -> Result<PendingBillingSettleOutcome, ProxyError> {
        let operation_started = Instant::now();
        let context = format!("log_id={log_id}");
        match self.apply_pending_billing_log_once(log_id).await {
            Ok(outcome) => {
                log_slow_db_operation(
                    "apply_pending_billing_log",
                    operation_started.elapsed(),
                    Some(context.as_str()),
                );
                Ok(outcome)
            }
            Err(err) => {
                log_db_operation_error(
                    "apply_pending_billing_log",
                    operation_started.elapsed(),
                    Some(context.as_str()),
                    &err,
                );
                Err(err)
            }
        }
    }

    async fn apply_pending_billing_log_once(
        &self,
        log_id: i64,
    ) -> Result<PendingBillingSettleOutcome, ProxyError> {
        self.apply_pending_billing_log_once_pg(log_id).await
    }

    pub(crate) async fn annotate_pending_billing_log(
        &self,
        log_id: i64,
        message: &str,
    ) -> Result<(), ProxyError> {
        self.annotate_pending_billing_log_pg(log_id, message).await
    }

    #[cfg(test)]
    pub(crate) async fn acquire_quota_subject_lock(
        &self,
        subject: &str,
        ttl: Duration,
        wait_timeout: Duration,
    ) -> Result<QuotaSubjectDbLease, ProxyError> {
        self.acquire_quota_subject_lock_pg(subject, ttl, wait_timeout)
            .await
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) async fn refresh_quota_subject_lock(
        &self,
        lease: &QuotaSubjectDbLease,
    ) -> Result<(), ProxyError> {
        self.refresh_quota_subject_lock_pg(lease).await
    }

    #[cfg(test)]
    pub(crate) async fn release_quota_subject_lock(
        &self,
        lease: &QuotaSubjectDbLease,
    ) -> Result<(), ProxyError> {
        self.release_quota_subject_lock_pg(lease).await
    }
}

fn build_user_business_call_event_write(
    request_user_id: Option<String>,
    request_log_id: Option<i64>,
    counts_business_quota: i64,
    upstream_operation: Option<String>,
    result_status: &str,
    created_at: i64,
) -> UserBusinessCallEventWriteDecision {
    let Some(user_id) = request_user_id else {
        return UserBusinessCallEventWriteDecision::Skipped {
            request_log_id,
            reason: UserBusinessCallEventSkipReason::MissingUserId,
        };
    };
    if counts_business_quota != 1 {
        return UserBusinessCallEventWriteDecision::Skipped {
            request_log_id,
            reason: UserBusinessCallEventSkipReason::NotBusinessQuota,
        };
    }
    if result_status == OUTCOME_QUOTA_EXHAUSTED {
        return UserBusinessCallEventWriteDecision::Skipped {
            request_log_id,
            reason: UserBusinessCallEventSkipReason::QuotaExhausted,
        };
    }
    // Keep live eligibility identical to durable backfill and server-pressure
    // reconstruction; metadata-free token logs stay excluded.
    if upstream_operation.is_none() {
        return UserBusinessCallEventWriteDecision::Skipped {
            request_log_id,
            reason: UserBusinessCallEventSkipReason::MissingUpstreamOperation,
        };
    }
    UserBusinessCallEventWriteDecision::Applied(UserBusinessCallEventWrite {
        user_id,
        request_log_id,
        created_at,
        result_status: result_status.to_string(),
    })
}

#[cfg(test)]
mod user_business_call_event_write_tests {
    use super::*;

    fn decision(
        request_user_id: Option<&str>,
        counts_business_quota: i64,
        upstream_operation: Option<&str>,
        result_status: &str,
    ) -> UserBusinessCallEventWriteDecision {
        build_user_business_call_event_write(
            request_user_id.map(str::to_string),
            Some(42),
            counts_business_quota,
            upstream_operation.map(str::to_string),
            result_status,
            1_700_200_000,
        )
    }

    #[test]
    fn skip_reasons_are_stable_and_precedence_ordered() {
        assert_eq!(
            decision(None, 1, Some("http_search"), OUTCOME_SUCCESS),
            UserBusinessCallEventWriteDecision::Skipped {
                request_log_id: Some(42),
                reason: UserBusinessCallEventSkipReason::MissingUserId,
            }
        );
        assert_eq!(
            decision(Some("user"), 0, Some("http_search"), OUTCOME_SUCCESS),
            UserBusinessCallEventWriteDecision::Skipped {
                request_log_id: Some(42),
                reason: UserBusinessCallEventSkipReason::NotBusinessQuota,
            }
        );
        assert_eq!(
            decision(
                Some("user"),
                1,
                Some("http_search"),
                OUTCOME_QUOTA_EXHAUSTED,
            ),
            UserBusinessCallEventWriteDecision::Skipped {
                request_log_id: Some(42),
                reason: UserBusinessCallEventSkipReason::QuotaExhausted,
            }
        );
        assert_eq!(
            decision(Some("user"), 1, None, OUTCOME_SUCCESS),
            UserBusinessCallEventWriteDecision::Skipped {
                request_log_id: Some(42),
                reason: UserBusinessCallEventSkipReason::MissingUpstreamOperation,
            }
        );
    }
}
