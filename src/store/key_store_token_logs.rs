struct RequestLogBodyStorageDecision<'a> {
    request_body: Option<&'a [u8]>,
    response_body: Option<&'a [u8]>,
    request_body_bytes: i64,
    response_body_bytes: i64,
    request_body_sha256: String,
    response_body_sha256: String,
    body_retention_days: i64,
    body_retention_profile: &'static str,
    body_cleaned_reason: Option<&'static str>,
    body_cleaned_at: Option<i64>,
}

struct RequestLogBodyStorageInput<'a> {
    request_body: &'a [u8],
    response_body: &'a [u8],
    created_at: i64,
}

struct RequestLogBodyRetentionDecision {
    days: i64,
    profile: &'static str,
}

#[derive(Clone, Copy)]
struct ApiKeyUpsertInput<'a> {
    group: Option<&'a str>,
    registration_ip: Option<&'a str>,
    registration_region: Option<&'a str>,
    proxy_affinity: Option<&'a forward_proxy::ForwardProxyAffinityRecord>,
    hint_only_proxy_affinity: bool,
    deadline: std::time::Instant,
}

#[derive(Clone, Copy)]
struct RequestLogBodyRetentionDecisionMode {
    include_debug_shared: bool,
    include_heavy_usage: bool,
}

const REQUEST_LOG_BODY_RETENTION_PROFILE_GLOBAL: &str = "global";
const REQUEST_LOG_BODY_RETENTION_PROFILE_HEAVY_USAGE: &str = "heavy_usage";
const REQUEST_LOG_BODY_RETENTION_PROFILE_DEBUG_SHARED: &str = "debug_shared";

macro_rules! push_request_kind_filter_clause_body {
    ($builder:expr, $stored:expr, $legacy_pred:expr, $legacy:expr, $kinds:expr) => {{
        $builder.push("(");
        $builder.push($stored.to_string());
        $builder.push(" IN (");
        {
            let mut separated = $builder.separated(", ");
            for request_kind in $kinds {
                separated.push_bind(request_kind.clone());
            }
            separated.push_unseparated(")");
        }
        $builder.push(" OR (");
        $builder.push($legacy_pred.to_string());
        $builder.push(" AND ");
        $builder.push($legacy.to_string());
        $builder.push(" IN (");
        {
            let mut separated = $builder.separated(", ");
            for request_kind in $kinds {
                separated.push_bind(request_kind.clone());
            }
            separated.push_unseparated(")");
        }
        $builder.push("))");
    }};
}

macro_rules! push_class_filter_clause_body {
    ($builder:expr, $value:expr, $legacy_pred:expr, $stored:expr, $legacy:expr) => {{
        $builder.push("(");
        $builder.push("((NOT ");
        $builder.push($legacy_pred.to_string());
        $builder.push(") AND ");
        $builder.push($stored.to_string());
        $builder.push(" = ");
        $builder.push_bind($value);
        $builder.push(") OR (");
        $builder.push($legacy_pred.to_string());
        $builder.push(" AND ");
        $builder.push($legacy.to_string());
        $builder.push(" = ");
        $builder.push_bind($value);
        $builder.push("))");
    }};
}

macro_rules! push_desc_cursor_clause_body {
    ($builder:expr, $created_at_column:expr, $id_column:expr, $cursor:expr, $direction:expr, $has_where:expr) => {{
        let Some(cursor) = $cursor else {
            return $has_where;
        };
        let builder = $builder;
        builder.push(if $has_where { " AND (" } else { " WHERE (" });
        builder.push($created_at_column);
        builder.push(match $direction {
            RequestLogsCursorDirection::Older => " < ",
            RequestLogsCursorDirection::Newer => " > ",
        });
        builder.push_bind(cursor.created_at);
        builder.push(" OR (");
        builder.push($created_at_column);
        builder.push(" = ");
        builder.push_bind(cursor.created_at);
        builder.push(" AND ");
        builder.push($id_column);
        builder.push(match $direction {
            RequestLogsCursorDirection::Older => " < ",
            RequestLogsCursorDirection::Newer => " > ",
        });
        builder.push_bind(cursor.id);
        builder.push("))");
        true
    }};
}

impl KeyStore {
    pub async fn fetch_token_logs(
        &self,
        token_id: &str,
        limit: usize,
        before_id: Option<i64>,
    ) -> Result<Vec<TokenLogRecord>, ProxyError> {
        self.fetch_token_logs_by_billing(token_id, limit, before_id, TokenLogBillingFilter::All)
            .await
    }

    pub async fn fetch_token_logs_by_billing(
        &self,
        token_id: &str,
        limit: usize,
        before_id: Option<i64>,
        billing_filter: TokenLogBillingFilter,
    ) -> Result<Vec<TokenLogRecord>, ProxyError> {
        self.fetch_token_logs_by_billing_pg(token_id, limit, before_id, billing_filter)
            .await
    }

    fn normalize_request_kind_filters(request_kinds: &[String]) -> Vec<String> {
        request_kinds
            .iter()
            .map(|value| canonical_request_kind_key_for_filter(value))
            .filter(|value| !value.trim().is_empty())
            .collect()
    }

    fn map_token_log_row<R>(row: R) -> Result<TokenLogRecord, sqlx::Error>
    where
        R: sqlx::Row,
        for<'r> &'r str: sqlx::ColumnIndex<R>,
        for<'r> i64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> String: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> Option<i64>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> Option<String>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    {
        let key_id: Option<String> = row.try_get("api_key_id")?;
        let method: String = row.try_get("method")?;
        let path: String = row.try_get("path")?;
        let query: Option<String> = row.try_get("query")?;
        let stored_request_kind_key: Option<String> = row.try_get("request_kind_key")?;
        let stored_request_kind_label: Option<String> = row.try_get("request_kind_label")?;
        let stored_request_kind_detail: Option<String> = row.try_get("request_kind_detail")?;
        let request_kind = finalize_token_request_kind(
            method.as_str(),
            path.as_str(),
            query.as_deref(),
            stored_request_kind_key.clone(),
            stored_request_kind_label.clone(),
            stored_request_kind_detail.clone(),
        );

        Ok(TokenLogRecord {
            id: row.try_get("id")?,
            key_id,
            method,
            path,
            query,
            http_status: row.try_get("http_status")?,
            mcp_status: row.try_get("mcp_status")?,
            business_credits: row.try_get("business_credits")?,
            request_kind_key: request_kind.key,
            request_kind_label: request_kind.label,
            request_kind_detail: request_kind.detail,
            counts_business_quota: row.try_get::<i64, _>("counts_business_quota")? != 0,
            result_status: row.try_get("result_status")?,
            error_message: row.try_get("error_message")?,
            failure_kind: row.try_get("failure_kind")?,
            key_effect_code: row.try_get("key_effect_code")?,
            key_effect_summary: row.try_get("key_effect_summary")?,
            binding_effect_code: row.try_get("binding_effect_code")?,
            binding_effect_summary: row.try_get("binding_effect_summary")?,
            selection_effect_code: row.try_get("selection_effect_code")?,
            selection_effect_summary: row.try_get("selection_effect_summary")?,
            gateway_mode: row.try_get("gateway_mode")?,
            experiment_variant: row.try_get("experiment_variant")?,
            proxy_session_id: row.try_get("proxy_session_id")?,
            routing_subject_hash: row.try_get("routing_subject_hash")?,
            upstream_operation: row.try_get("upstream_operation")?,
            fallback_reason: row.try_get("fallback_reason")?,
            created_at: row.try_get("created_at")?,
        })
    }

    pub async fn fetch_token_summary_since(
        &self,
        token_id: &str,
        since: i64,
        until: Option<i64>,
    ) -> Result<TokenSummary, ProxyError> {
        self.fetch_token_summary_since_pg(token_id, since, until)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_token_logs_catalog(
        &self,
        token_id: &str,
        since: i64,
        until: Option<i64>,
        filters: TokenLogsCatalogFilters<'_>,
    ) -> Result<RequestLogsCatalog, ProxyError> {
        let started = Instant::now();
        let cache_key = Self::token_logs_catalog_filters_are_empty(filters)
            .then(|| Self::token_logs_catalog_cache_key(token_id, since, until));
        if let Some(cache_key) = cache_key.as_deref()
            && let Some(cached) = self.cached_request_logs_catalog(cache_key).await
        {
            emit_low_memory_protection_decision(
                "admin_read",
                PerfLogScope {
                    route: Some("/api/tokens/:id/logs/catalog"),
                    scope: Some("token"),
                    row_count: Some(cached.request_kind_options.len()),
                    degraded: Some("cache_hit"),
                    ..Default::default()
                },
            );
            emit_perf_log(
                DbLogStatus::Info,
                "admin_read",
                "token_logs_catalog_completed",
                started.elapsed(),
                PerfLogScope {
                    route: Some("/api/tokens/:id/logs/catalog"),
                    scope: Some("token"),
                    row_count: Some(cached.request_kind_options.len()),
                    degraded: Some("cache_hit"),
                    ..Default::default()
                },
            );
            return Ok(cached);
        }

        let _permit = self
            .admin_heavy_read_semaphore
            .acquire()
            .await
            .expect("admin heavy read semaphore is never closed");
        if let Some(cache_key) = cache_key.as_deref()
            && let Some(cached) = self.cached_request_logs_catalog(cache_key).await
        {
            emit_low_memory_protection_decision(
                "admin_read",
                PerfLogScope {
                    route: Some("/api/tokens/:id/logs/catalog"),
                    scope: Some("token"),
                    row_count: Some(cached.request_kind_options.len()),
                    degraded: Some("cache_hit"),
                    ..Default::default()
                },
            );
            emit_perf_log(
                DbLogStatus::Info,
                "admin_read",
                "token_logs_catalog_completed",
                started.elapsed(),
                PerfLogScope {
                    route: Some("/api/tokens/:id/logs/catalog"),
                    scope: Some("token"),
                    row_count: Some(cached.request_kind_options.len()),
                    degraded: Some("cache_hit"),
                    ..Default::default()
                },
            );
            return Ok(cached);
        }

        let request_kind_options = self
            .fetch_token_log_request_kind_options(token_id, since, until, filters)
            .await?;
        let results = self
            .fetch_token_log_result_facet_options(token_id, since, until, filters)
            .await?;
        let key_effects = self
            .fetch_token_log_facet_options(
                token_id,
                since,
                until,
                "key_effect_code",
                false,
                filters,
            )
            .await?;
        let binding_effects = self
            .fetch_token_log_facet_options(
                token_id,
                since,
                until,
                "binding_effect_code",
                false,
                filters,
            )
            .await?;
        let selection_effects = self
            .fetch_token_log_facet_options(
                token_id,
                since,
                until,
                "selection_effect_code",
                false,
                filters,
            )
            .await?;
        let keys = self
            .fetch_token_log_facet_options(token_id, since, until, "api_key_id", true, filters)
            .await?;
        let catalog = RequestLogsCatalog {
            retention_days: self.effective_auth_token_log_retention_days().await?,
            request_kind_options,
            facets: RequestLogPageFacets {
                results,
                key_effects,
                binding_effects,
                selection_effects,
                tokens: Vec::new(),
                keys,
            },
        };
        if let Some(cache_key) = cache_key {
            self.cache_request_logs_catalog(cache_key, &catalog).await;
        }
        emit_low_memory_protection_decision(
            "admin_read",
            PerfLogScope {
                route: Some("/api/tokens/:id/logs/catalog"),
                scope: Some("token"),
                degraded: Some("full"),
                ..Default::default()
            },
        );
        emit_perf_log(
            DbLogStatus::Info,
            "admin_read",
            "token_logs_catalog_completed",
            started.elapsed(),
            PerfLogScope {
                route: Some("/api/tokens/:id/logs/catalog"),
                scope: Some("token"),
                row_count: Some(catalog.request_kind_options.len()),
                degraded: Some("full"),
                ..Default::default()
            },
        );
        Ok(catalog)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_token_logs_cursor_page(
        &self,
        token_id: &str,
        page_size: i64,
        since: i64,
        until: Option<i64>,
        request_kinds: &[String],
        result_status: Option<&str>,
        key_effect_code: Option<&str>,
        binding_effect_code: Option<&str>,
        selection_effect_code: Option<&str>,
        key_id: Option<&str>,
        operational_class: Option<&str>,
        cursor: Option<&RequestLogsCursor>,
        direction: RequestLogsCursorDirection,
    ) -> Result<TokenLogsCursorPage, ProxyError> {
        self.fetch_token_logs_cursor_page_pg(
            token_id,
            page_size,
            since,
            until,
            request_kinds,
            result_status,
            key_effect_code,
            binding_effect_code,
            selection_effect_code,
            key_id,
            operational_class,
            cursor,
            direction,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_token_logs_page(
        &self,
        token_id: &str,
        page: usize,
        per_page: usize,
        since: i64,
        until: Option<i64>,
        request_kinds: &[String],
        result_status: Option<&str>,
        key_effect_code: Option<&str>,
        binding_effect_code: Option<&str>,
        selection_effect_code: Option<&str>,
        key_id: Option<&str>,
        operational_class: Option<&str>,
    ) -> Result<TokenLogsPage, ProxyError> {
        self.fetch_token_logs_page_pg(
            token_id,
            page,
            per_page,
            since,
            until,
            request_kinds,
            result_status,
            key_effect_code,
            binding_effect_code,
            selection_effect_code,
            key_id,
            operational_class,
        )
        .await
    }

    async fn fetch_token_log_facet_options(
        &self,
        token_id: &str,
        since: i64,
        until: Option<i64>,
        column_expr: &str,
        require_non_empty: bool,
        filters: TokenLogsCatalogFilters<'_>,
    ) -> Result<Vec<LogFacetOption>, ProxyError> {
        self.fetch_token_log_facet_options_pg(
            token_id,
            since,
            until,
            column_expr,
            require_non_empty,
            filters,
        )
        .await
    }

    async fn fetch_token_log_result_facet_options(
        &self,
        token_id: &str,
        since: i64,
        until: Option<i64>,
        filters: TokenLogsCatalogFilters<'_>,
    ) -> Result<Vec<LogFacetOption>, ProxyError> {
        self.fetch_token_log_result_facet_options_pg(token_id, since, until, filters)
            .await
    }

    pub async fn fetch_token_log_request_kind_options(
        &self,
        token_id: &str,
        since: i64,
        until: Option<i64>,
        filters: TokenLogsCatalogFilters<'_>,
    ) -> Result<Vec<TokenRequestKindOption>, ProxyError> {
        self.fetch_token_log_request_kind_options_pg(token_id, since, until, filters)
            .await
    }

    pub async fn fetch_token_hourly_breakdown(
        &self,
        token_id: &str,
        hours: i64,
    ) -> Result<Vec<TokenHourlyBucket>, ProxyError> {
        self.fetch_token_hourly_breakdown_pg(token_id, hours).await
    }

    pub async fn fetch_token_usage_series(
        &self,
        token_id: &str,
        since: i64,
        until: i64,
        bucket_secs: i64,
    ) -> Result<Vec<TokenUsageBucket>, ProxyError> {
        self.fetch_token_usage_series_pg(token_id, since, until, bucket_secs)
            .await
    }

    pub(crate) async fn reset_monthly(&self) -> Result<(), ProxyError> {
        self.reset_monthly_pg().await
    }

    pub(crate) async fn mark_quota_exhausted(&self, key: &str) -> Result<bool, ProxyError> {
        self.mark_quota_exhausted_pg(key).await
    }

    pub(crate) async fn restore_active_status(&self, key: &str) -> Result<bool, ProxyError> {
        self.restore_active_status_pg(key).await
    }

    pub(crate) async fn quarantine_key_by_id(
        &self,
        key_id: &str,
        source: &str,
        reason_code: &str,
        reason_summary: &str,
        reason_detail: &str,
    ) -> Result<bool, ProxyError> {
        self.quarantine_key_by_id_pg(key_id, source, reason_code, reason_summary, reason_detail)
            .await
    }

    pub(crate) async fn clear_key_quarantine_by_id(
        &self,
        key_id: &str,
    ) -> Result<bool, ProxyError> {
        self.clear_key_quarantine_by_id_pg(key_id).await
    }

    // Admin ops: add/undelete key by secret
    pub(crate) async fn add_or_undelete_key(&self, api_key: &str) -> Result<String, ProxyError> {
        self.add_or_undelete_key_in_group(api_key, None).await
    }

    pub(crate) async fn fetch_active_existing_api_keys(
        &self,
        api_keys: &[String],
    ) -> Result<HashSet<String>, ProxyError> {
        self.fetch_active_existing_api_keys_pg(api_keys).await
    }

    // Admin ops: add/undelete key by secret and optionally assign a group.
    pub(crate) async fn add_or_undelete_key_in_group(
        &self,
        api_key: &str,
        group: Option<&str>,
    ) -> Result<String, ProxyError> {
        let (id, _) = self
            .add_or_undelete_key_with_status_in_group_and_registration(
                api_key, group, None, None, None, false,
            )
            .await?;
        Ok(id)
    }

    // Admin ops: add/undelete key by secret with status
    pub(crate) async fn add_or_undelete_key_with_status(
        &self,
        api_key: &str,
    ) -> Result<(String, ApiKeyUpsertStatus), ProxyError> {
        self.add_or_undelete_key_with_status_in_group_and_registration(
            api_key, None, None, None, None, false,
        )
        .await
    }

    // Admin ops: add/undelete key by secret with status and optional group assignment.
    //
    // Behavior:
    // - created / undeleted: set group_name when group is provided and non-empty
    // - existed: set group_name only if the stored group is empty (do not override)
    pub(crate) async fn add_or_undelete_key_with_status_in_group(
        &self,
        api_key: &str,
        group: Option<&str>,
    ) -> Result<(String, ApiKeyUpsertStatus), ProxyError> {
        self.add_or_undelete_key_with_status_in_group_and_registration(
            api_key, group, None, None, None, false,
        )
        .await
    }

    pub(crate) async fn add_or_undelete_key_with_status_in_group_and_registration(
        &self,
        api_key: &str,
        group: Option<&str>,
        registration_ip: Option<&str>,
        registration_region: Option<&str>,
        proxy_affinity: Option<&forward_proxy::ForwardProxyAffinityRecord>,
        hint_only_proxy_affinity: bool,
    ) -> Result<(String, ApiKeyUpsertStatus), ProxyError> {
        let normalized_group = group
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_string);
        let normalized_registration_ip = registration_ip
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let normalized_registration_region = registration_region
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let input = ApiKeyUpsertInput {
            group: normalized_group.as_deref(),
            registration_ip: normalized_registration_ip.as_deref(),
            registration_region: normalized_registration_region.as_deref(),
            proxy_affinity,
            hint_only_proxy_affinity,
            deadline: std::time::Instant::now() + API_KEY_UPSERT_RETRY_BUDGET,
        };
        self.add_or_undelete_key_with_status_in_group_once(api_key, input)
            .await
    }

    async fn add_or_undelete_key_with_status_in_group_once(
        &self,
        api_key: &str,
        input: ApiKeyUpsertInput<'_>,
    ) -> Result<(String, ApiKeyUpsertStatus), ProxyError> {
        self.add_or_undelete_key_with_status_in_group_once_pg(api_key, input)
            .await
    }

    // Admin ops: soft-delete by ID (mark deleted_at)
    pub(crate) async fn soft_delete_key_by_id(&self, key_id: &str) -> Result<(), ProxyError> {
        self.soft_delete_key_by_id_pg(key_id).await
    }

    pub(crate) async fn disable_key_by_id(&self, key_id: &str) -> Result<(), ProxyError> {
        self.disable_key_by_id_pg(key_id).await
    }

    pub(crate) async fn enable_key_by_id(&self, key_id: &str) -> Result<(), ProxyError> {
        self.enable_key_by_id_pg(key_id).await
    }

    pub(crate) async fn touch_key(&self, key: &str, timestamp: i64) -> Result<(), ProxyError> {
        self.touch_key_pg(key, timestamp).await
    }

    pub(crate) async fn fetch_api_key_group_facets(
        &self,
        statuses: &[String],
        registration_ip: Option<&str>,
        regions: &[String],
    ) -> Result<Vec<ApiKeyFacetCount>, ProxyError> {
        self.fetch_api_key_group_facets_pg(statuses, registration_ip, regions)
            .await
    }

    pub(crate) async fn fetch_api_key_status_facets(
        &self,
        groups: &[String],
        registration_ip: Option<&str>,
        regions: &[String],
    ) -> Result<Vec<ApiKeyFacetCount>, ProxyError> {
        self.fetch_api_key_status_facets_pg(groups, registration_ip, regions)
            .await
    }

    pub(crate) async fn fetch_api_key_region_facets(
        &self,
        groups: &[String],
        statuses: &[String],
        registration_ip: Option<&str>,
    ) -> Result<Vec<ApiKeyFacetCount>, ProxyError> {
        self.fetch_api_key_region_facets_pg(groups, statuses, registration_ip)
            .await
    }

    pub(crate) async fn fetch_api_key_metrics(
        &self,
        include_quarantine_detail: bool,
    ) -> Result<Vec<ApiKeyMetrics>, ProxyError> {
        self.fetch_api_key_metrics_pg(include_quarantine_detail)
            .await
    }

    pub(crate) async fn fetch_dashboard_exhausted_api_key_metrics(
        &self,
        limit: usize,
    ) -> Result<Vec<ApiKeyMetrics>, ProxyError> {
        self.fetch_dashboard_exhausted_api_key_metrics_pg(limit)
            .await
    }

    pub(crate) async fn fetch_dashboard_exhausted_api_key_ids(
        &self,
        limit: usize,
    ) -> Result<Vec<String>, ProxyError> {
        self.fetch_dashboard_exhausted_api_key_ids_pg(limit).await
    }

    pub(crate) async fn fetch_api_key_metrics_page(
        &self,
        page: i64,
        per_page: i64,
        groups: &[String],
        statuses: &[String],
        registration_ip: Option<&str>,
        regions: &[String],
    ) -> Result<PaginatedApiKeyMetrics, ProxyError> {
        self.fetch_api_key_metrics_page_pg(
            page,
            per_page,
            groups,
            statuses,
            registration_ip,
            regions,
        )
        .await
    }

    pub(crate) async fn fetch_api_key_metric_by_id(
        &self,
        key_id: &str,
    ) -> Result<Option<ApiKeyMetrics>, ProxyError> {
        self.fetch_api_key_metric_by_id_pg(key_id).await
    }

    pub(crate) async fn fetch_recent_logs(
        &self,
        limit: usize,
        since: Option<i64>,
    ) -> Result<Vec<RequestLogRecord>, ProxyError> {
        self.fetch_recent_logs_pg(limit, since).await
    }

    pub(crate) async fn fetch_latest_visible_request_log_id(
        &self,
        since: Option<i64>,
    ) -> Result<Option<i64>, ProxyError> {
        self.fetch_latest_visible_request_log_id_pg(since).await
    }

    pub(crate) async fn fetch_recent_visible_request_log_signature(
        &self,
        limit: usize,
        since: i64,
    ) -> Result<Vec<(i64, i64)>, ProxyError> {
        self.fetch_recent_visible_request_log_signature_pg(limit, since)
            .await
    }

    pub(crate) async fn fetch_recent_client_ip_counts_by_user(
        &self,
        user_ids: &[String],
        since: i64,
    ) -> Result<HashMap<String, i64>, ProxyError> {
        self.fetch_recent_client_ip_counts_by_user_pg(user_ids, since)
            .await
    }

    pub(crate) async fn fetch_recent_client_ip_addresses_for_user(
        &self,
        user_id: &str,
        since: i64,
        limit: usize,
    ) -> Result<Vec<String>, ProxyError> {
        self.fetch_recent_client_ip_addresses_for_user_pg(user_id, since, limit)
            .await
    }

    pub(crate) async fn fetch_recent_client_ip_timeline_for_user(
        &self,
        user_id: &str,
        since: i64,
        limit: usize,
    ) -> Result<Vec<AdminUserIpTimelineEntry>, ProxyError> {
        self.fetch_recent_client_ip_timeline_for_user_pg(user_id, since, limit)
            .await
    }

    pub(crate) async fn fetch_recent_client_ip_requests(
        &self,
        limit: usize,
    ) -> Result<Vec<ObservedClientIpRequest>, ProxyError> {
        self.fetch_recent_client_ip_requests_pg(limit).await
    }

    pub(crate) async fn fetch_recent_logs_page(
        &self,
        result_status: Option<&str>,
        operational_class: Option<&str>,
        page: i64,
        per_page: i64,
    ) -> Result<(Vec<RequestLogRecord>, i64), ProxyError> {
        let request_kinds: Vec<String> = Vec::new();
        let result = self
            .fetch_request_logs_page(
                None,
                None,
                &request_kinds,
                result_status,
                None,
                None,
                None,
                None,
                None,
                None,
                operational_class,
                page,
                per_page,
                true,
                true,
                false,
            )
            .await?;
        Ok((result.items, result.total))
    }

    fn map_request_log_row<R>(row: R) -> Result<RequestLogRecord, sqlx::Error>
    where
        R: sqlx::Row,
        for<'r> &'r str: sqlx::ColumnIndex<R>,
        for<'r> i64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> String: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> Option<i64>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> Option<String>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> Option<Vec<u8>>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    {
        let forwarded = parse_header_list(row.try_get::<Option<String>, _>("forwarded_headers")?);
        let dropped = parse_header_list(row.try_get::<Option<String>, _>("dropped_headers")?);
        let ip_headers =
            parse_client_ip_header_values(row.try_get::<Option<String>, _>("ip_headers")?);
        let request_body: Option<Vec<u8>> = row.try_get("request_body")?;
        let response_body: Option<Vec<u8>> = row.try_get("response_body")?;
        let method: String = row.try_get("method")?;
        let path: String = row.try_get("path")?;
        let query: Option<String> = row.try_get("query")?;
        let stored_request_kind_key: Option<String> = row.try_get("request_kind_key")?;
        let stored_request_kind_label: Option<String> = row.try_get("request_kind_label")?;
        let stored_request_kind_detail: Option<String> = row.try_get("request_kind_detail")?;
        let request_kind = canonicalize_request_log_request_kind(
            path.as_str(),
            request_body.as_deref(),
            stored_request_kind_key.clone(),
            stored_request_kind_label.clone(),
            stored_request_kind_detail.clone(),
        );
        let result_status: String = row.try_get("result_status")?;
        let failure_kind: Option<String> = row.try_get("failure_kind")?;
        let counts_business_quota = match row.try_get::<Option<i64>, _>("counts_business_quota") {
            Ok(Some(value)) => value != 0,
            _ => request_log_counts_business_quota(&request_kind.key, request_body.as_deref()),
        };
        let request_kind_protocol_group =
            match row.try_get::<Option<String>, _>("request_kind_protocol_group") {
                Ok(Some(value)) => value,
                _ => token_request_kind_protocol_group(&request_kind.key).to_string(),
            };
        let request_kind_billing_group =
            match row.try_get::<Option<String>, _>("request_kind_billing_group") {
                Ok(Some(value)) => value,
                _ => token_request_kind_billing_group_for_token_log(
                    &request_kind.key,
                    counts_business_quota,
                )
                .to_string(),
            };
        let operational_class = match row.try_get::<Option<String>, _>("operational_class") {
            Ok(Some(value)) => value,
            _ => operational_class_for_token_log(
                &request_kind.key,
                result_status.as_str(),
                failure_kind.as_deref(),
                counts_business_quota,
            )
            .to_string(),
        };

        Ok(RequestLogRecord {
            id: row.try_get("id")?,
            key_id: row.try_get("api_key_id")?,
            auth_token_id: row.try_get("auth_token_id")?,
            method,
            path,
            query,
            status_code: row.try_get("status_code")?,
            tavily_status_code: row.try_get("tavily_status_code")?,
            error_message: row.try_get("error_message")?,
            business_credits: row.try_get("business_credits")?,
            request_kind_key: request_kind.key,
            request_kind_label: request_kind.label,
            request_kind_detail: request_kind.detail,
            request_kind_protocol_group,
            request_kind_billing_group,
            result_status,
            failure_kind,
            key_effect_code: row.try_get("key_effect_code")?,
            key_effect_summary: row.try_get("key_effect_summary")?,
            binding_effect_code: row.try_get("binding_effect_code")?,
            binding_effect_summary: row.try_get("binding_effect_summary")?,
            selection_effect_code: row.try_get("selection_effect_code")?,
            selection_effect_summary: row.try_get("selection_effect_summary")?,
            gateway_mode: row.try_get("gateway_mode")?,
            experiment_variant: row.try_get("experiment_variant")?,
            proxy_session_id: row.try_get("proxy_session_id")?,
            routing_subject_hash: row.try_get("routing_subject_hash")?,
            upstream_operation: row.try_get("upstream_operation")?,
            fallback_reason: row.try_get("fallback_reason")?,
            operational_class,
            request_body: request_body.unwrap_or_default(),
            response_body: response_body.unwrap_or_default(),
            request_body_bytes: row.try_get("request_body_bytes")?,
            response_body_bytes: row.try_get("response_body_bytes")?,
            request_body_sha256: row.try_get("request_body_sha256")?,
            response_body_sha256: row.try_get("response_body_sha256")?,
            body_cleaned_reason: row.try_get("body_cleaned_reason")?,
            body_cleaned_at: row.try_get("body_cleaned_at")?,
            created_at: row.try_get("created_at")?,
            forwarded_headers: forwarded,
            dropped_headers: dropped,
            remote_addr: row.try_get("remote_addr")?,
            client_ip: row.try_get("client_ip")?,
            client_ip_source: row.try_get("client_ip_source")?,
            client_ip_trusted: row.try_get::<i64, _>("client_ip_trusted")? != 0,
            ip_headers,
        })
    }

    fn map_request_log_bodies_row<R>(row: R) -> Result<RequestLogBodiesRecord, sqlx::Error>
    where
        R: sqlx::Row,
        for<'r> &'r str: sqlx::ColumnIndex<R>,
        for<'r> i64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> Option<Vec<u8>>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
        for<'r> Option<String>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    {
        Ok(RequestLogBodiesRecord {
            request_body: row.try_get("request_body")?,
            response_body: row.try_get("response_body")?,
            request_body_bytes: row.try_get("request_body_bytes")?,
            response_body_bytes: row.try_get("response_body_bytes")?,
            request_body_sha256: row.try_get("request_body_sha256")?,
            response_body_sha256: row.try_get("response_body_sha256")?,
            body_cleaned_reason: row.try_get("body_cleaned_reason")?,
            body_cleaned_at: row.try_get("body_cleaned_at")?,
        })
    }

    pub(crate) async fn fetch_request_log_bodies(
        &self,
        log_id: i64,
    ) -> Result<Option<RequestLogBodiesRecord>, ProxyError> {
        self.fetch_request_log_bodies_pg(log_id).await
    }

    pub(crate) async fn fetch_key_request_log_bodies(
        &self,
        key_id: &str,
        log_id: i64,
    ) -> Result<Option<RequestLogBodiesRecord>, ProxyError> {
        self.fetch_key_request_log_bodies_pg(key_id, log_id).await
    }

    pub(crate) async fn fetch_token_log_bodies(
        &self,
        token_id: &str,
        log_id: i64,
    ) -> Result<Option<RequestLogBodiesRecord>, ProxyError> {
        self.fetch_token_log_bodies_pg(token_id, log_id).await
    }

    fn request_logs_cursor(created_at: i64, id: i64) -> RequestLogsCursor {
        RequestLogsCursor { created_at, id }
    }

    fn request_logs_cursor_for_record(record: &RequestLogRecord) -> RequestLogsCursor {
        Self::request_logs_cursor(record.created_at, record.id)
    }

    fn request_logs_cursor_for_token_record(record: &TokenLogRecord) -> RequestLogsCursor {
        Self::request_logs_cursor(record.created_at, record.id)
    }

    fn request_logs_catalog_cache_key(
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        include_token_facets: bool,
        include_key_facets: bool,
    ) -> String {
        let scope = scoped_key_id
            .map(|key_id| format!("key:{key_id}"))
            .unwrap_or_else(|| "global".to_string());
        format!(
            "request_logs:{scope}:since={}:tokens={include_token_facets}:keys={include_key_facets}",
            since.unwrap_or_default()
        )
    }

    fn token_logs_catalog_cache_key(token_id: &str, since: i64, until: Option<i64>) -> String {
        format!(
            "token_logs:{token_id}:since={since}:until={}",
            until.unwrap_or_default()
        )
    }

    fn request_logs_catalog_filters_are_empty(filters: RequestLogsCatalogFilters<'_>) -> bool {
        filters.request_kinds.is_empty()
            && filters.result_status.is_none()
            && filters.key_effect_code.is_none()
            && filters.binding_effect_code.is_none()
            && filters.selection_effect_code.is_none()
            && filters.auth_token_id.is_none()
            && filters.key_id.is_none()
            && filters.operational_class.is_none()
    }

    fn token_logs_catalog_filters_are_empty(filters: TokenLogsCatalogFilters<'_>) -> bool {
        filters.request_kinds.is_empty()
            && filters.result_status.is_none()
            && filters.key_effect_code.is_none()
            && filters.binding_effect_code.is_none()
            && filters.selection_effect_code.is_none()
            && filters.key_id.is_none()
            && filters.operational_class.is_none()
    }
}
