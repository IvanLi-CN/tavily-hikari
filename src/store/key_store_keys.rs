enum SpecificKeySelection {
    Lease(ApiKeyLease),
    Unavailable,
    CooledDown,
}

impl KeyStore {
    fn admin_active_user_day_bucket_start(&self) -> i64 {
        let current_local_day_start = local_day_bucket_start_utc_ts(self.backend_time.now_ts());
        shift_local_day_start_utc_ts(
            current_local_day_start,
            -(ADMIN_ACTIVE_USERS_WINDOW_DAYS as i32 - 1),
        )
    }

    fn admin_user_activity_since(&self, scope: AdminUserActivityScope) -> Option<i64> {
        match scope {
            AdminUserActivityScope::All => None,
            AdminUserActivityScope::Active90d => Some(self.admin_active_user_day_bucket_start()),
        }
    }

    fn map_admin_user_identity_row(
        (user_id, display_name, username, active, last_login_at, token_count): (
            String,
            Option<String>,
            Option<String>,
            i64,
            Option<i64>,
            i64,
        ),
    ) -> AdminUserIdentity {
        AdminUserIdentity {
            user_id,
            display_name,
            username,
            active: active == 1,
            last_login_at,
            token_count,
        }
    }

    pub(crate) async fn count_total_users(&self) -> Result<i64, ProxyError> {
        self.count_total_users_pg().await
    }

    pub(crate) async fn count_active_users_since_bucket(
        &self,
        since_bucket_start: i64,
    ) -> Result<i64, ProxyError> {
        self.count_active_users_since_bucket_pg(since_bucket_start)
            .await
    }

    pub(crate) async fn get_admin_user_list_stats(&self) -> Result<AdminUserListStats, ProxyError> {
        let total_users = self.count_total_users().await?;
        let active_users_90d = self
            .count_active_users_since_bucket(self.admin_active_user_day_bucket_start())
            .await?;
        Ok(AdminUserListStats {
            active_users_90d,
            total_users,
            window_days: ADMIN_ACTIVE_USERS_WINDOW_DAYS,
        })
    }

    fn admin_user_sort_direction_sql(direction: AdminListSortDirection) -> &'static str {
        match direction {
            AdminListSortDirection::Asc => "ASC",
            AdminListSortDirection::Desc => "DESC",
        }
    }

    fn admin_user_timestamp_null_order_sql(direction: AdminListSortDirection) -> &'static str {
        match direction {
            AdminListSortDirection::Asc => "DESC",
            AdminListSortDirection::Desc => "ASC",
        }
    }

    pub async fn fetch_key_summary_since(
        &self,
        key_id: &str,
        since: i64,
    ) -> Result<ProxySummary, ProxyError> {
        self.fetch_key_summary_since_pg(key_id, since).await
    }

    pub async fn fetch_key_logs(
        &self,
        key_id: &str,
        limit: usize,
        since: Option<i64>,
    ) -> Result<Vec<RequestLogRecord>, ProxyError> {
        self.fetch_key_logs_pg(key_id, limit, since).await
    }

    pub(crate) async fn sync_keys(&self, keys: &[String]) -> Result<(), ProxyError> {
        self.sync_keys_pg(keys).await
    }

    pub(crate) async fn acquire_key(&self) -> Result<ApiKeyLease, ProxyError> {
        self.acquire_key_pg().await
    }

    pub(crate) async fn acquire_key_avoiding_transient_backoff(
        &self,
        scope: &str,
    ) -> Result<ApiKeyLease, ProxyError> {
        self.acquire_key_avoiding_transient_backoff_excluding(scope, None)
            .await
    }

    pub(crate) async fn acquire_key_avoiding_transient_backoff_excluding(
        &self,
        scope: &str,
        excluded_key_id: Option<&str>,
    ) -> Result<ApiKeyLease, ProxyError> {
        self.acquire_key_avoiding_transient_backoff_excluding_pg(scope, excluded_key_id)
            .await
    }

    pub(crate) async fn list_mcp_session_candidate_key_ids(
        &self,
    ) -> Result<Vec<String>, ProxyError> {
        self.list_mcp_session_candidate_key_ids_pg().await
    }

    pub(crate) async fn try_acquire_specific_key(
        &self,
        key_id: &str,
    ) -> Result<Option<ApiKeyLease>, ProxyError> {
        self.reset_monthly().await?;
        match self
            .try_acquire_specific_key_with_status(key_id, STATUS_ACTIVE, false, None)
            .await?
        {
            SpecificKeySelection::Lease(lease) => return Ok(Some(lease)),
            SpecificKeySelection::Unavailable | SpecificKeySelection::CooledDown => {}
        }

        match self
            .try_acquire_specific_key_with_status(key_id, STATUS_EXHAUSTED, true, None)
            .await?
        {
            SpecificKeySelection::Lease(lease) => Ok(Some(lease)),
            SpecificKeySelection::Unavailable | SpecificKeySelection::CooledDown => Ok(None),
        }
    }

    pub(crate) async fn try_acquire_affinity_specific_key(
        &self,
        key_id: &str,
    ) -> Result<Option<ApiKeyLease>, ProxyError> {
        self.try_acquire_affinity_specific_key_with_transient_backoff(key_id, None)
            .await
    }

    pub(crate) async fn try_acquire_affinity_specific_key_avoiding_transient_backoff(
        &self,
        key_id: &str,
        scope: &str,
    ) -> Result<Option<ApiKeyLease>, ProxyError> {
        self.try_acquire_affinity_specific_key_with_transient_backoff(key_id, Some(scope))
            .await
    }

    async fn try_acquire_affinity_specific_key_with_transient_backoff(
        &self,
        key_id: &str,
        transient_backoff_scope: Option<&str>,
    ) -> Result<Option<ApiKeyLease>, ProxyError> {
        self.reset_monthly().await?;

        match self
            .try_acquire_specific_key_with_status(
                key_id,
                STATUS_ACTIVE,
                false,
                transient_backoff_scope,
            )
            .await?
        {
            SpecificKeySelection::Lease(lease) => return Ok(Some(lease)),
            SpecificKeySelection::CooledDown => return Ok(None),
            SpecificKeySelection::Unavailable => {}
        }

        if self.has_available_active_key_excluding(None).await? {
            return Ok(None);
        }

        match self
            .try_acquire_specific_key_with_status(
                key_id,
                STATUS_EXHAUSTED,
                false,
                transient_backoff_scope,
            )
            .await?
        {
            SpecificKeySelection::Lease(lease) => return Ok(Some(lease)),
            SpecificKeySelection::CooledDown => return Ok(None),
            SpecificKeySelection::Unavailable => {}
        }

        if self
            .has_available_regular_exhausted_key_excluding(Some(key_id))
            .await?
        {
            return Ok(None);
        }

        match self
            .try_acquire_specific_key_with_status(
                key_id,
                STATUS_EXHAUSTED,
                true,
                transient_backoff_scope,
            )
            .await?
        {
            SpecificKeySelection::Lease(lease) => Ok(Some(lease)),
            SpecificKeySelection::Unavailable | SpecificKeySelection::CooledDown => Ok(None),
        }
    }

    async fn try_acquire_specific_key_with_status(
        &self,
        key_id: &str,
        status: &str,
        allow_low_quota_depleted: bool,
        transient_backoff_scope: Option<&str>,
    ) -> Result<SpecificKeySelection, ProxyError> {
        self.try_acquire_specific_key_with_status_pg(
            key_id,
            status,
            allow_low_quota_depleted,
            transient_backoff_scope,
        )
        .await
    }

    pub(crate) async fn has_available_active_key_excluding(
        &self,
        excluded_key_id: Option<&str>,
    ) -> Result<bool, ProxyError> {
        self.has_available_active_key_excluding_pg(excluded_key_id)
            .await
    }

    pub(crate) async fn has_available_regular_exhausted_key_excluding(
        &self,
        excluded_key_id: Option<&str>,
    ) -> Result<bool, ProxyError> {
        self.has_available_regular_exhausted_key_excluding_pg(excluded_key_id)
            .await
    }

    pub(crate) async fn is_low_quota_depleted_this_month(
        &self,
        key_id: &str,
    ) -> Result<bool, ProxyError> {
        self.is_low_quota_depleted_this_month_pg(key_id).await
    }

    pub(crate) async fn record_low_quota_depletion_if_needed(
        &self,
        key_id: &str,
        threshold: i64,
    ) -> Result<bool, ProxyError> {
        self.record_low_quota_depletion_if_needed_pg(key_id, threshold)
            .await
    }

    pub(crate) async fn acquire_active_key_excluding(
        &self,
        excluded_key_id: Option<&str>,
    ) -> Result<ApiKeyLease, ProxyError> {
        self.acquire_active_key_excluding_pg(excluded_key_id).await
    }

    pub(crate) async fn save_research_request_affinity(
        &self,
        request_id: &str,
        key_id: &str,
        token_id: &str,
        expires_at: i64,
    ) -> Result<(), ProxyError> {
        self.save_research_request_affinity_pg(request_id, key_id, token_id, expires_at)
            .await
    }

    async fn ensure_api_key_maintenance_records_schema(&self) -> Result<(), ProxyError> {
        self.ensure_api_key_maintenance_records_schema_pg().await
    }

    async fn ensure_api_key_transient_backoffs_schema(&self) -> Result<(), ProxyError> {
        self.ensure_api_key_transient_backoffs_schema_pg().await
    }

    pub(crate) async fn get_research_request_affinity(
        &self,
        request_id: &str,
        now: i64,
    ) -> Result<Option<(String, String, i64)>, ProxyError> {
        self.get_research_request_affinity_pg(request_id, now).await
    }

    // ----- Access token helpers -----

    pub(crate) fn compose_full_token(id: &str, secret: &str) -> String {
        format!("th-{}-{}", id, secret)
    }

    pub(crate) async fn validate_access_token(&self, token: &str) -> Result<bool, ProxyError> {
        self.validate_access_token_pg(token).await
    }

    pub(crate) async fn create_access_token(
        &self,
        note: Option<&str>,
    ) -> Result<AuthTokenSecret, ProxyError> {
        self.create_access_token_pg(note).await
    }

    /// Batch-create access tokens with required group name. Optional note applied to each row.
    pub(crate) async fn create_access_tokens_batch(
        &self,
        group: &str,
        count: usize,
        note: Option<&str>,
    ) -> Result<Vec<AuthTokenSecret>, ProxyError> {
        self.create_access_tokens_batch_pg(group, count, note).await
    }

    // Generate random string of given length from provided alphabet
    // Alphabet is a byte slice of ASCII alphanumerics
    // Using ThreadRng for simplicity

    pub(crate) async fn list_access_tokens(&self) -> Result<Vec<AuthToken>, ProxyError> {
        self.list_access_tokens_pg().await
    }

    pub(crate) async fn list_disabled_access_tokens(
        &self,
        limit: usize,
    ) -> Result<Vec<AuthToken>, ProxyError> {
        self.list_disabled_access_tokens_pg(limit).await
    }

    pub(crate) async fn list_disabled_access_token_ids(
        &self,
        limit: usize,
    ) -> Result<Vec<String>, ProxyError> {
        self.list_disabled_access_token_ids_pg(limit).await
    }

    pub(crate) async fn delete_access_token(&self, id: &str) -> Result<(), ProxyError> {
        self.delete_access_token_pg(id).await
    }

    pub(crate) async fn set_access_token_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<(), ProxyError> {
        self.set_access_token_enabled_pg(id, enabled).await
    }

    pub(crate) async fn update_access_token_note(
        &self,
        id: &str,
        note: &str,
    ) -> Result<(), ProxyError> {
        self.update_access_token_note_pg(id, note).await
    }

    pub(crate) async fn get_access_token_secret(
        &self,
        id: &str,
    ) -> Result<Option<AuthTokenSecret>, ProxyError> {
        self.get_access_token_secret_pg(id).await
    }

    /// Update the secret for an existing token id and return the new full token string.
    pub(crate) async fn rotate_access_token_secret(
        &self,
        id: &str,
    ) -> Result<AuthTokenSecret, ProxyError> {
        self.rotate_access_token_secret_pg(id).await
    }

    pub(crate) async fn list_user_tokens(
        &self,
        user_id: &str,
    ) -> Result<Vec<AuthToken>, ProxyError> {
        self.list_user_tokens_pg(user_id).await
    }

    pub(crate) async fn is_user_token_bound(
        &self,
        user_id: &str,
        token_id: &str,
    ) -> Result<bool, ProxyError> {
        self.is_user_token_bound_pg(user_id, token_id).await
    }

    pub(crate) async fn list_user_bindings_for_tokens(
        &self,
        token_ids: &[String],
    ) -> Result<HashMap<String, String>, ProxyError> {
        self.list_user_bindings_for_tokens_pg(token_ids).await
    }

    pub(crate) async fn get_user_token_secret(
        &self,
        user_id: &str,
        token_id: &str,
    ) -> Result<Option<AuthTokenSecret>, ProxyError> {
        self.get_user_token_secret_pg(user_id, token_id).await
    }

    #[allow(dead_code)]
    pub(crate) async fn find_user_id_by_token(
        &self,
        token_id: &str,
    ) -> Result<Option<String>, ProxyError> {
        eprintln!("SPROBE k_user_by_token");
        let now = self.backend_time.now_ts();
        if let Some(cached) = {
            let cache = self.token_binding_cache.read().await;
            cache.get(token_id).cloned()
        } && cached.expires_at > now
        {
            return Ok(cached.user_id);
        }

        self.find_user_id_by_token_fresh(token_id).await
    }

    pub(crate) async fn find_user_id_by_token_fresh(
        &self,
        token_id: &str,
    ) -> Result<Option<String>, ProxyError> {
        self.find_user_id_by_token_fresh_pg(token_id).await
    }

    pub(crate) async fn cache_token_binding(&self, token_id: &str, user_id: Option<&str>) {
        let mut cache = self.token_binding_cache.write().await;
        let now = self.backend_time.now_ts();
        cache.insert(
            token_id.to_string(),
            TokenBindingCacheEntry {
                user_id: user_id.map(str::to_string),
                expires_at: now + TOKEN_BINDING_CACHE_TTL_SECS as i64,
            },
        );

        if cache.len() <= TOKEN_BINDING_CACHE_MAX_ENTRIES {
            return;
        }
        cache.retain(|_, entry| entry.expires_at > now);
        if cache.len() <= TOKEN_BINDING_CACHE_MAX_ENTRIES {
            return;
        }
        let overflow = cache.len() - TOKEN_BINDING_CACHE_MAX_ENTRIES;
        let keys: Vec<String> = cache.keys().take(overflow).cloned().collect();
        for key in keys {
            cache.remove(&key);
        }
    }

    pub(crate) async fn cached_account_quota_resolution(
        &self,
        user_id: &str,
    ) -> Option<AccountQuotaResolution> {
        if self
            .account_quota_resolution_transitions
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
        {
            return None;
        }
        let now = self.backend_time.now_ts();
        let global_generation = self
            .account_quota_resolution_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let user_generations = self.account_quota_resolution_user_generations.read().await;
        let user_generation = user_generations.get(user_id).copied().unwrap_or(0);
        if let Some(cached) = {
            let cache = self.account_quota_resolution_cache.read().await;
            cache.get(user_id).cloned()
        } && cached.expires_at > now
            && cached.global_generation == global_generation
            && cached.user_generation == user_generation
        {
            return Some(cached.resolution);
        }
        None
    }

    pub(crate) async fn cache_account_quota_resolution(
        &self,
        user_id: &str,
        resolution: &AccountQuotaResolution,
        generation: (u64, u64),
    ) {
        let user_generations = self.account_quota_resolution_user_generations.read().await;
        let mut cache = self.account_quota_resolution_cache.write().await;
        if self
            .account_quota_resolution_transitions
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
            || self
                .account_quota_resolution_generation
                .load(std::sync::atomic::Ordering::Acquire)
                != generation.0
            || user_generations.get(user_id).copied().unwrap_or(0) != generation.1
        {
            return;
        }
        let now = self.backend_time.now_ts();
        cache.insert(
            user_id.to_string(),
            AccountQuotaResolutionCacheEntry {
                resolution: resolution.clone(),
                expires_at: now + ACCOUNT_QUOTA_RESOLUTION_CACHE_TTL_SECS as i64,
                global_generation: generation.0,
                user_generation: generation.1,
            },
        );

        if cache.len() <= ACCOUNT_QUOTA_RESOLUTION_CACHE_MAX_ENTRIES {
            return;
        }
        cache.retain(|_, entry| entry.expires_at > now);
        if cache.len() <= ACCOUNT_QUOTA_RESOLUTION_CACHE_MAX_ENTRIES {
            return;
        }
        let overflow = cache.len() - ACCOUNT_QUOTA_RESOLUTION_CACHE_MAX_ENTRIES;
        let keys: Vec<String> = cache.keys().take(overflow).cloned().collect();
        for key in keys {
            cache.remove(&key);
        }
    }

    pub(crate) async fn quota_cache_generation(&self, user_id: &str) -> (u64, u64) {
        let global = self
            .account_quota_resolution_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let user = self
            .account_quota_resolution_user_generations
            .read()
            .await
            .get(user_id)
            .copied()
            .unwrap_or(0);
        (global, user)
    }

    pub(crate) async fn invalidate_account_quota_resolution(&self, user_id: &str) {
        let mut generations = self.account_quota_resolution_user_generations.write().await;
        let generation = generations.entry(user_id.to_string()).or_default();
        *generation = generation.saturating_add(1);
        let reset_all = generations.len() > ACCOUNT_QUOTA_RESOLUTION_CACHE_MAX_ENTRIES;
        if reset_all {
            self.account_quota_resolution_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            generations.clear();
        }
        let mut cache = self.account_quota_resolution_cache.write().await;
        if reset_all {
            cache.clear();
        } else {
            cache.remove(user_id);
        }
    }

    pub(crate) async fn invalidate_account_quota_resolutions<I, S>(&self, user_ids: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let user_ids = user_ids
            .into_iter()
            .map(|user_id| user_id.as_ref().to_string())
            .collect::<Vec<_>>();
        let mut generations = self.account_quota_resolution_user_generations.write().await;
        for user_id in &user_ids {
            let generation = generations.entry(user_id.clone()).or_default();
            *generation = generation.saturating_add(1);
        }
        let reset_all = generations.len() > ACCOUNT_QUOTA_RESOLUTION_CACHE_MAX_ENTRIES;
        if reset_all {
            self.account_quota_resolution_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            generations.clear();
        }
        let mut cache = self.account_quota_resolution_cache.write().await;
        if reset_all {
            cache.clear();
        } else {
            for user_id in user_ids {
                cache.remove(&user_id);
            }
        }
    }

    pub(crate) async fn invalidate_all_account_quota_resolutions(&self) {
        self.account_quota_resolution_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.account_quota_resolution_user_generations
            .write()
            .await
            .clear();
        self.account_quota_resolution_cache.write().await.clear();
    }

    async fn cached_request_logs_catalog(&self, cache_key: &str) -> Option<RequestLogsCatalog> {
        let now = self.backend_time.now_ts();
        if let Some(cached) = {
            let cache = self.request_logs_catalog_cache.read().await;
            cache.get(cache_key).cloned()
        } && cached.expires_at > now
        {
            return Some(cached.value);
        }
        None
    }

    async fn cache_request_logs_catalog(&self, cache_key: String, value: &RequestLogsCatalog) {
        let mut cache = self.request_logs_catalog_cache.write().await;
        let now = self.backend_time.now_ts();
        cache.insert(
            cache_key,
            RequestLogsCatalogCacheEntry {
                value: value.clone(),
                expires_at: now + ADMIN_REQUEST_LOGS_CATALOG_CACHE_TTL_SECS,
            },
        );
        cache.retain(|_, entry| entry.expires_at > now);
    }

    pub(crate) async fn invalidate_request_logs_catalog_cache(&self) {
        self.request_logs_catalog_cache.write().await.clear();
    }

    pub(crate) async fn list_user_ids_for_tag(
        &self,
        tag_id: &str,
    ) -> Result<Vec<String>, ProxyError> {
        self.list_user_ids_for_tag_pg(tag_id).await
    }

    pub(crate) async fn list_admin_users_paged(
        &self,
        page: i64,
        per_page: i64,
        query: Option<&str>,
        tag_id: Option<&str>,
        activity_scope: AdminUserActivityScope,
    ) -> Result<(Vec<AdminUserIdentity>, i64), ProxyError> {
        self.list_admin_users_paged_pg(page, per_page, query, tag_id, activity_scope)
            .await
    }

    pub(crate) async fn list_admin_users_filtered(
        &self,
        query: Option<&str>,
        tag_id: Option<&str>,
        activity_scope: AdminUserActivityScope,
    ) -> Result<Vec<AdminUserIdentity>, ProxyError> {
        self.list_admin_users_filtered_pg(query, tag_id, activity_scope)
            .await
    }

    pub(crate) async fn get_admin_user_identity(
        &self,
        user_id: &str,
    ) -> Result<Option<AdminUserIdentity>, ProxyError> {
        self.get_admin_user_identity_pg(user_id).await
    }

    pub(crate) async fn get_admin_user_identities(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, AdminUserIdentity>, ProxyError> {
        self.get_admin_user_identities_pg(user_ids).await
    }

    pub(crate) async fn get_user_primary_api_key_affinity(
        &self,
        user_id: &str,
    ) -> Result<Option<String>, ProxyError> {
        self.get_user_primary_api_key_affinity_pg(user_id).await
    }

    pub(crate) async fn get_token_primary_api_key_affinity(
        &self,
        token_id: &str,
    ) -> Result<Option<TokenPrimaryApiKeyAffinity>, ProxyError> {
        self.get_token_primary_api_key_affinity_pg(token_id).await
    }

    pub(crate) async fn find_recent_primary_candidate_for_user(
        &self,
        user_id: &str,
    ) -> Result<Option<String>, ProxyError> {
        self.find_recent_primary_candidate_for_user_pg(user_id)
            .await
    }

    pub(crate) async fn sync_user_primary_api_key_affinity(
        &self,
        user_id: &str,
        api_key_id: &str,
    ) -> Result<(), ProxyError> {
        self.sync_user_primary_api_key_affinity_pg(user_id, api_key_id)
            .await
    }

    pub(crate) async fn set_token_primary_api_key_affinity(
        &self,
        token_id: &str,
        user_id: Option<&str>,
        api_key_id: &str,
    ) -> Result<(), ProxyError> {
        self.set_token_primary_api_key_affinity_pg(token_id, user_id, api_key_id)
            .await
    }

    #[allow(dead_code)]
    pub(crate) async fn get_http_project_api_key_affinity(
        &self,
        owner_subject: &str,
        project_id_hash: &str,
    ) -> Result<Option<HttpProjectAffinityBinding>, ProxyError> {
        self.get_http_project_api_key_affinity_pg(owner_subject, project_id_hash)
            .await
    }

    pub(crate) async fn set_http_project_api_key_affinity(
        &self,
        owner_subject: &str,
        project_id_hash: &str,
        api_key_id: &str,
    ) -> Result<(), ProxyError> {
        self.set_http_project_api_key_affinity_pg(owner_subject, project_id_hash, api_key_id)
            .await
    }

    pub(crate) async fn get_api_route_api_key_affinity(
        &self,
        owner_subject: &str,
        route_key_hash: &str,
    ) -> Result<Option<ApiRouteAffinityBinding>, ProxyError> {
        eprintln!("SPROBE k_affinity");
        self.get_api_route_api_key_affinity_pg(owner_subject, route_key_hash)
            .await
    }

    pub(crate) async fn set_api_route_api_key_affinity(
        &self,
        owner_subject: &str,
        route_key_hash: &str,
        api_key_id: &str,
    ) -> Result<(), ProxyError> {
        self.set_http_project_api_key_affinity(owner_subject, route_key_hash, api_key_id)
            .await
    }

    pub(crate) async fn create_or_replace_mcp_session(
        &self,
        binding: &McpSessionBinding,
    ) -> Result<(), ProxyError> {
        self.create_or_replace_mcp_session_pg(binding).await
    }

    pub(crate) async fn get_active_mcp_session(
        &self,
        proxy_session_id: &str,
        now: i64,
    ) -> Result<Option<McpSessionBinding>, ProxyError> {
        self.get_active_mcp_session_pg(proxy_session_id, now).await
    }

    pub(crate) async fn get_latest_active_mcp_session_for_token(
        &self,
        token_id: &str,
        now: i64,
    ) -> Result<Option<McpSessionBinding>, ProxyError> {
        self.get_latest_active_mcp_session_for_token_pg(token_id, now)
            .await
    }

    pub(crate) async fn has_active_non_rebalance_mcp_session_for_token(
        &self,
        token_id: &str,
        now: i64,
    ) -> Result<bool, ProxyError> {
        self.has_active_non_rebalance_mcp_session_for_token_pg(token_id, now)
            .await
    }

    pub(crate) async fn touch_mcp_session(
        &self,
        proxy_session_id: &str,
        protocol_version: Option<&str>,
        last_event_id: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> Result<(), ProxyError> {
        self.touch_mcp_session_pg(
            proxy_session_id,
            protocol_version,
            last_event_id,
            now,
            expires_at,
        )
        .await
    }

    pub(crate) async fn mark_mcp_session_rate_limited(
        &self,
        proxy_session_id: &str,
        rate_limited_until: i64,
        reason: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> Result<(), ProxyError> {
        self.mark_mcp_session_rate_limited_pg(
            proxy_session_id,
            rate_limited_until,
            reason,
            now,
            expires_at,
        )
        .await
    }

    pub(crate) async fn clear_mcp_session_rate_limit(
        &self,
        proxy_session_id: &str,
        now: i64,
        expires_at: i64,
    ) -> Result<(), ProxyError> {
        self.clear_mcp_session_rate_limit_pg(proxy_session_id, now, expires_at)
            .await
    }

    pub(crate) async fn update_mcp_session_upstream_identity(
        &self,
        proxy_session_id: &str,
        upstream_session_id: &str,
        protocol_version: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> Result<(), ProxyError> {
        self.update_mcp_session_upstream_identity_pg(
            proxy_session_id,
            upstream_session_id,
            protocol_version,
            now,
            expires_at,
        )
        .await
    }

    pub(crate) async fn update_mcp_session_rebalance_metadata(
        &self,
        proxy_session_id: &str,
        routing_subject_hash: Option<&str>,
        fallback_reason: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> Result<(), ProxyError> {
        self.update_mcp_session_rebalance_metadata_pg(
            proxy_session_id,
            routing_subject_hash,
            fallback_reason,
            now,
            expires_at,
        )
        .await
    }

    pub(crate) async fn revoke_mcp_session(
        &self,
        proxy_session_id: &str,
        reason: &str,
    ) -> Result<(), ProxyError> {
        self.revoke_mcp_session_pg(proxy_session_id, reason).await
    }

    pub(crate) async fn revoke_mcp_sessions_for_user_key(
        &self,
        user_id: &str,
        upstream_key_id: &str,
        reason: &str,
    ) -> Result<(), ProxyError> {
        self.revoke_mcp_sessions_for_user_key_pg(user_id, upstream_key_id, reason)
            .await
    }

    pub(crate) async fn revoke_mcp_sessions_for_token_key(
        &self,
        token_id: &str,
        upstream_key_id: &str,
        reason: &str,
    ) -> Result<(), ProxyError> {
        self.revoke_mcp_sessions_for_token_key_pg(token_id, upstream_key_id, reason)
            .await
    }
}
