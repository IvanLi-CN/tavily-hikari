struct RequestLogCatalogRollupKeyParts<'a> {
    created_at: i64,
    request_kind_key: &'a str,
    request_kind_label: &'a str,
    result_bucket: &'a str,
    key_effect_code: &'a str,
    binding_effect_code: &'a str,
    selection_effect_code: &'a str,
    auth_token_id: Option<&'a str>,
    api_key_id: Option<&'a str>,
    operational_class: &'a str,
}

const DASHBOARD_QUOTA_RECOVERY_PAGE_SIZE: i64 = 32;
const DASHBOARD_QUOTA_RECOVERY_PRE_WINDOW_SECS: i64 = 24 * 60 * 60;
const DASHBOARD_QUOTA_SOURCE_PAGE_SIZE: i64 = 32;
const DASHBOARD_QUOTA_SOURCE_MAX_PAGES: usize = 4;
const DASHBOARD_QUOTA_RECOVERY_MAX_ATTEMPTS: usize = 3;

#[derive(Clone, Debug)]
struct DashboardQuotaRecoveryCursor {
    captured_at: i64,
    key_id: String,
    id: i64,
}

impl From<&DashboardQuotaSample> for DashboardQuotaRecoveryCursor {
    fn from(sample: &DashboardQuotaSample) -> Self {
        Self {
            captured_at: sample.captured_at,
            key_id: sample.key_id.clone(),
            id: sample.id,
        }
    }
}

impl KeyStore {
    fn request_log_catalog_rollup_key_from_parts(
        parts: RequestLogCatalogRollupKeyParts<'_>,
    ) -> RequestLogCatalogRollupKey {
        RequestLogCatalogRollupKey {
            bucket_start: parts.created_at,
            request_kind_key: parts.request_kind_key.trim().to_string(),
            request_kind_label: parts.request_kind_label.trim().to_string(),
            result_bucket: parts.result_bucket.trim().to_string(),
            key_effect_code: parts.key_effect_code.trim().to_string(),
            binding_effect_code: parts.binding_effect_code.trim().to_string(),
            selection_effect_code: parts.selection_effect_code.trim().to_string(),
            auth_token_id: parts.auth_token_id.unwrap_or_default().trim().to_string(),
            api_key_id: parts.api_key_id.unwrap_or_default().trim().to_string(),
            operational_class: parts.operational_class.trim().to_string(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_log_catalog_rollup_key_for_request(
        created_at: i64,
        request_kind_key: &str,
        request_kind_label: &str,
        counts_business_quota: bool,
        result_status: &str,
        failure_kind: Option<&str>,
        key_effect_code: &str,
        binding_effect_code: &str,
        selection_effect_code: &str,
        auth_token_id: Option<&str>,
        api_key_id: Option<&str>,
    ) -> RequestLogCatalogRollupKey {
        let operational_class = operational_class_for_token_log(
            request_kind_key,
            result_status,
            failure_kind,
            counts_business_quota,
        );
        let result_bucket = match operational_class {
            OPERATIONAL_CLASS_NEUTRAL => OPERATIONAL_CLASS_NEUTRAL,
            OUTCOME_QUOTA_EXHAUSTED => OUTCOME_QUOTA_EXHAUSTED,
            OUTCOME_SUCCESS => OUTCOME_SUCCESS,
            _ => OUTCOME_ERROR,
        };
        Self::request_log_catalog_rollup_key_from_parts(RequestLogCatalogRollupKeyParts {
            created_at,
            request_kind_key,
            request_kind_label,
            result_bucket,
            key_effect_code,
            binding_effect_code,
            selection_effect_code,
            auth_token_id,
            api_key_id,
            operational_class,
        })
    }

    async fn upsert_request_log_catalog_rollup_delta(
        tx: &mut SqliteConnection,
        key: &RequestLogCatalogRollupKey,
        request_count_delta: i64,
        updated_at: i64,
    ) -> Result<(), ProxyError> {
        if request_count_delta == 0 {
            return Ok(());
        }

        sqlx::query(
            r#"
            INSERT INTO request_log_catalog_rollups (
                bucket_start,
                request_kind_key,
                request_kind_label,
                result_bucket,
                key_effect_code,
                binding_effect_code,
                selection_effect_code,
                auth_token_id,
                api_key_id,
                operational_class,
                request_count,
                updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(
                bucket_start,
                request_kind_key,
                request_kind_label,
                result_bucket,
                key_effect_code,
                binding_effect_code,
                selection_effect_code,
                auth_token_id,
                api_key_id,
                operational_class
            ) DO UPDATE SET
                request_count = request_log_catalog_rollups.request_count + excluded.request_count,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(key.bucket_start)
        .bind(&key.request_kind_key)
        .bind(&key.request_kind_label)
        .bind(&key.result_bucket)
        .bind(&key.key_effect_code)
        .bind(&key.binding_effect_code)
        .bind(&key.selection_effect_code)
        .bind(&key.auth_token_id)
        .bind(&key.api_key_id)
        .bind(&key.operational_class)
        .bind(request_count_delta)
        .bind(updated_at)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            DELETE FROM request_log_catalog_rollups
            WHERE bucket_start = ?
              AND request_kind_key = ?
              AND request_kind_label = ?
              AND result_bucket = ?
              AND key_effect_code = ?
              AND binding_effect_code = ?
              AND selection_effect_code = ?
              AND auth_token_id = ?
              AND api_key_id = ?
              AND operational_class = ?
              AND request_count <= 0
            "#,
        )
        .bind(key.bucket_start)
        .bind(&key.request_kind_key)
        .bind(&key.request_kind_label)
        .bind(&key.result_bucket)
        .bind(&key.key_effect_code)
        .bind(&key.binding_effect_code)
        .bind(&key.selection_effect_code)
        .bind(&key.auth_token_id)
        .bind(&key.api_key_id)
        .bind(&key.operational_class)
        .execute(tx)
        .await?;
        Ok(())
    }

    async fn upsert_api_key_usage_bucket_delta(
        tx: &mut SqliteConnection,
        key_id: &str,
        bucket_start: i64,
        delta: ApiKeyUsageBucketDelta,
        updated_at: i64,
    ) -> Result<(), ProxyError> {
        if delta.is_zero() {
            return Ok(());
        }

        sqlx::query(
            r#"
            INSERT INTO api_key_usage_buckets (
                api_key_id,
                bucket_start,
                bucket_secs,
                total_requests,
                success_count,
                error_count,
                quota_exhausted_count,
                valuable_success_count,
                valuable_failure_count,
                other_success_count,
                other_failure_count,
                unknown_count,
                updated_at
            ) VALUES (?, ?, 86400, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(api_key_id, bucket_start, bucket_secs)
            DO UPDATE SET
                total_requests = api_key_usage_buckets.total_requests + excluded.total_requests,
                success_count = api_key_usage_buckets.success_count + excluded.success_count,
                error_count = api_key_usage_buckets.error_count + excluded.error_count,
                quota_exhausted_count = api_key_usage_buckets.quota_exhausted_count + excluded.quota_exhausted_count,
                valuable_success_count = api_key_usage_buckets.valuable_success_count + excluded.valuable_success_count,
                valuable_failure_count = api_key_usage_buckets.valuable_failure_count + excluded.valuable_failure_count,
                other_success_count = api_key_usage_buckets.other_success_count + excluded.other_success_count,
                other_failure_count = api_key_usage_buckets.other_failure_count + excluded.other_failure_count,
                unknown_count = api_key_usage_buckets.unknown_count + excluded.unknown_count,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(key_id)
        .bind(bucket_start)
        .bind(delta.total_requests)
        .bind(delta.success_count)
        .bind(delta.error_count)
        .bind(delta.quota_exhausted_count)
        .bind(delta.valuable_success_count)
        .bind(delta.valuable_failure_count)
        .bind(delta.other_success_count)
        .bind(delta.other_failure_count)
        .bind(delta.unknown_count)
        .bind(updated_at)
        .execute(tx)
        .await?;
        Ok(())
    }

    async fn upsert_auth_token_activity_delta(
        tx: &mut SqliteConnection,
        token_id: &str,
        delta: AuthTokenActivityDelta,
    ) -> Result<(), ProxyError> {
        if delta.is_zero() {
            return Ok(());
        }

        sqlx::query(
            r#"
            UPDATE auth_tokens
            SET total_requests = total_requests + ?,
                last_used_at = CASE
                    WHEN ? IS NULL THEN last_used_at
                    WHEN last_used_at IS NULL OR last_used_at < ? THEN ?
                    ELSE last_used_at
                END
            WHERE id = ? AND deleted_at IS NULL
            "#,
        )
        .bind(delta.total_requests_delta)
        .bind(delta.last_used_at)
        .bind(delta.last_used_at)
        .bind(delta.last_used_at)
        .bind(token_id)
        .execute(tx)
        .await?;
        Ok(())
    }

    async fn log_effect_bucket_migration_needed_for_table(
        &self,
        table: &str,
        target_column: &str,
        legacy_effect_codes: &[&str],
    ) -> Result<bool, ProxyError> {
    self.log_effect_bucket_migration_needed_for_table_pg(table, target_column, legacy_effect_codes).await
    }

    async fn migrate_log_effect_buckets(&self) -> Result<(), ProxyError> {
    self.migrate_log_effect_buckets_pg().await
    }

    #[cfg(test)]
    pub(crate) async fn rerun_log_effect_bucket_migration_for_test(
        &self,
    ) -> Result<(), ProxyError> {
        self.migrate_log_effect_buckets().await
    }

    fn push_request_logs_scope<'a>(
        builder: &mut QueryBuilder<'a, Sqlite>,
        scoped_key_id: Option<&'a str>,
        since: Option<i64>,
        until: Option<i64>,
    ) -> bool {
        builder.push(" WHERE visibility = ");
        builder.push_bind(REQUEST_LOG_VISIBILITY_VISIBLE);
        let mut has_where = true;
        if let Some(key_id) = scoped_key_id {
            builder.push(" AND api_key_id = ");
            builder.push_bind(key_id);
            has_where = true;
        }
        if let Some(since) = since {
            builder.push(if has_where {
                " AND created_at >= "
            } else {
                " WHERE created_at >= "
            });
            builder.push_bind(since);
            has_where = true;
        }
        if let Some(until) = until {
            builder.push(if has_where {
                " AND created_at < "
            } else {
                " WHERE created_at < "
            });
            builder.push_bind(until);
            has_where = true;
        }
        has_where
    }

    fn push_request_logs_filters<'a, 'b>(
        builder: &mut QueryBuilder<'a, Sqlite>,
        filters: RequestLogFilterParams<'a, 'b>,
    ) {
        let RequestLogFilterParams {
            request_kinds,
            result_status,
            key_effect_code,
            binding_effect_code,
            selection_effect_code,
            request_user_id,
            auth_token_id,
            key_id,
            stored_request_kind_sql,
            legacy_request_kind_predicate_sql,
            legacy_request_kind_sql,
            mut has_where,
        } = filters;
        if let Some(result_status) = result_status {
            builder.push(if has_where {
                " AND result_status = "
            } else {
                " WHERE result_status = "
            });
            builder.push_bind(result_status.to_string());
            has_where = true;
        }
        if let Some(key_effect_code) = key_effect_code {
            builder.push(if has_where {
                " AND key_effect_code = "
            } else {
                " WHERE key_effect_code = "
            });
            builder.push_bind(key_effect_code.to_string());
            has_where = true;
        }
        if let Some(binding_effect_code) = binding_effect_code {
            builder.push(if has_where {
                " AND binding_effect_code = "
            } else {
                " WHERE binding_effect_code = "
            });
            builder.push_bind(binding_effect_code.to_string());
            has_where = true;
        }
        if let Some(selection_effect_code) = selection_effect_code {
            builder.push(if has_where {
                " AND selection_effect_code = "
            } else {
                " WHERE selection_effect_code = "
            });
            builder.push_bind(selection_effect_code.to_string());
            has_where = true;
        }
        if let Some(request_user_id) = request_user_id {
            builder.push(if has_where {
                " AND request_user_id = "
            } else {
                " WHERE request_user_id = "
            });
            builder.push_bind(request_user_id.to_string());
            has_where = true;
        }
        if let Some(auth_token_id) = auth_token_id {
            builder.push(if has_where {
                " AND auth_token_id = "
            } else {
                " WHERE auth_token_id = "
            });
            builder.push_bind(auth_token_id.to_string());
            has_where = true;
        }
        if let Some(key_id) = key_id {
            builder.push(if has_where {
                " AND api_key_id = "
            } else {
                " WHERE api_key_id = "
            });
            builder.push_bind(key_id.to_string());
            has_where = true;
        }
        if !request_kinds.is_empty() {
            builder.push(if has_where { " AND " } else { " WHERE " });
            Self::push_request_kind_filter_clause(
                builder,
                stored_request_kind_sql,
                legacy_request_kind_predicate_sql,
                legacy_request_kind_sql,
                request_kinds,
            );
        }
    }

    fn push_effective_request_kind_filter_clause<'a>(
        builder: &mut QueryBuilder<'a, Sqlite>,
        effective_request_kind_sql: &str,
        request_kinds: &[String],
    ) {
        builder.push("(");
        builder.push(effective_request_kind_sql.to_string());
        builder.push(" IN (");
        {
            let mut separated = builder.separated(", ");
            for request_kind in request_kinds {
                separated.push_bind(request_kind.clone());
            }
            separated.push_unseparated(")");
        }
        builder.push(")");
    }

    #[allow(clippy::too_many_arguments)]
    fn push_token_logs_catalog_filters<'a>(
        builder: &mut QueryBuilder<'a, Sqlite>,
        token_id: &'a str,
        since: i64,
        until: Option<i64>,
        filters: TokenLogsCatalogFilters<'a>,
        stored_request_kind_sql: &'a str,
        legacy_request_kind_predicate_sql: &'a str,
        legacy_request_kind_sql: &'a str,
        stored_operational_class_case_sql: &'a str,
        legacy_operational_class_case_sql: &'a str,
        stored_result_bucket_sql: &'a str,
        legacy_result_bucket_sql: &'a str,
    ) {
        let normalized_request_kinds = Self::normalize_request_kind_filters(filters.request_kinds);
        builder.push(" WHERE auth_token_logs.token_id = ");
        builder.push_bind(token_id);
        builder.push(" AND auth_token_logs.created_at >= ");
        builder.push_bind(since);
        if let Some(until) = until {
            builder.push(" AND auth_token_logs.created_at < ");
            builder.push_bind(until);
        }
        if let Some(key_effect_code) = filters.key_effect_code {
            builder.push(" AND auth_token_logs.key_effect_code = ");
            builder.push_bind(key_effect_code);
        }
        if let Some(binding_effect_code) = filters.binding_effect_code {
            builder.push(" AND auth_token_logs.binding_effect_code = ");
            builder.push_bind(binding_effect_code);
        }
        if let Some(selection_effect_code) = filters.selection_effect_code {
            builder.push(" AND auth_token_logs.selection_effect_code = ");
            builder.push_bind(selection_effect_code);
        }
        if let Some(key_id) = filters.key_id {
            builder.push(" AND auth_token_logs.api_key_id = ");
            builder.push_bind(key_id);
        }
        if !normalized_request_kinds.is_empty() {
            builder.push(" AND ");
            Self::push_request_kind_filter_clause(
                builder,
                stored_request_kind_sql,
                legacy_request_kind_predicate_sql,
                legacy_request_kind_sql,
                &normalized_request_kinds,
            );
        }
        if let Some(result_status) = filters.result_status {
            builder.push(" AND ");
            Self::push_result_bucket_filter_clause(
                builder,
                result_status,
                legacy_request_kind_predicate_sql,
                stored_result_bucket_sql,
                legacy_result_bucket_sql,
            );
        }
        if let Some(operational_class) = filters.operational_class {
            builder.push(" AND ");
            Self::push_operational_class_filter_clause(
                builder,
                operational_class,
                legacy_request_kind_predicate_sql,
                stored_operational_class_case_sql,
                legacy_operational_class_case_sql,
            );
        }
    }

    fn request_log_catalog_bucket_start_sql(created_at_sql: &str) -> String {
        created_at_sql.to_string()
    }

    fn clamp_request_logs_rollup_since_at(
        since: Option<i64>,
        retention_days: i64,
        now: chrono::DateTime<Local>,
    ) -> Option<i64> {
        let retention_since =
            configured_request_logs_retention_threshold_utc_ts_at(retention_days, now);
        Some(since.unwrap_or(retention_since).max(retention_since))
    }

    fn request_log_catalog_rollup_exprs(prefix: &str) -> Vec<String> {
        let col = |name: &str| -> String {
            if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}{name}")
            }
        };
        let stored_request_kind_sql = col("request_kind_key");
        let effective_request_kind_sql = stored_request_kind_sql.clone();
        let fallback_counts_business_quota_sql =
            request_log_counts_business_quota_sql(&effective_request_kind_sql, &col("request_body"), crate::analysis::SqlDialect::Sqlite);
        let counts_business_quota_sql = format!(
            "COALESCE({}, {fallback_counts_business_quota_sql})",
            col("counts_business_quota")
        );
        let operational_class_sql = request_log_operational_class_case_sql(
            &effective_request_kind_sql,
            &counts_business_quota_sql,
            &col("result_status"),
            &format!("COALESCE({}, '')", col("failure_kind")),
        );
        let result_bucket_sql = result_bucket_case_sql(&operational_class_sql, &col("result_status"));
        let request_kind_label_sql = format!(
            "COALESCE(NULLIF(TRIM({}), ''), {})",
            col("request_kind_label"),
            canonical_request_kind_label_sql(&effective_request_kind_sql)
        );

        vec![
            Self::request_log_catalog_bucket_start_sql(&col("created_at")),
            format!("COALESCE(NULLIF(TRIM({effective_request_kind_sql}), ''), 'unknown')"),
            format!("COALESCE(NULLIF(TRIM({request_kind_label_sql}), ''), 'Unknown')"),
            format!("COALESCE(NULLIF(TRIM({result_bucket_sql}), ''), 'unknown')"),
            format!(
                "COALESCE(NULLIF(TRIM({}), ''), '{}')",
                col("key_effect_code"),
                KEY_EFFECT_NONE
            ),
            format!(
                "COALESCE(NULLIF(TRIM({}), ''), '{}')",
                col("binding_effect_code"),
                KEY_EFFECT_NONE
            ),
            format!(
                "COALESCE(NULLIF(TRIM({}), ''), '{}')",
                col("selection_effect_code"),
                KEY_EFFECT_NONE
            ),
            format!("COALESCE(NULLIF(TRIM({}), ''), '')", col("auth_token_id")),
            format!("COALESCE(NULLIF(TRIM({}), ''), '')", col("api_key_id")),
            format!("COALESCE(NULLIF(TRIM({operational_class_sql}), ''), 'other')"),
        ]
    }

    fn request_log_catalog_rollup_columns() -> &'static str {
        "bucket_start, request_kind_key, request_kind_label, result_bucket, key_effect_code, binding_effect_code, selection_effect_code, auth_token_id, api_key_id, operational_class"
    }

    fn push_request_log_catalog_rollup_filters<'a>(
        builder: &mut QueryBuilder<'a, Sqlite>,
        scoped_key_id: Option<&'a str>,
        since: Option<i64>,
        filters: RequestLogsCatalogFilters<'a>,
    ) {
        let normalized_request_kinds = Self::normalize_request_kind_filters(filters.request_kinds);
        builder.push(" WHERE 1 = 1");
        if let Some(since) = since {
            builder.push(" AND bucket_start >= ");
            builder.push_bind(since);
        }
        if let Some(scoped_key_id) = scoped_key_id {
            builder.push(" AND api_key_id = ");
            builder.push_bind(scoped_key_id);
        }
        if let Some(result_status) = filters.result_status {
            builder.push(" AND result_bucket = ");
            builder.push_bind(result_status);
        }
        if let Some(key_effect_code) = filters.key_effect_code {
            builder.push(" AND key_effect_code = ");
            builder.push_bind(key_effect_code);
        }
        if let Some(binding_effect_code) = filters.binding_effect_code {
            builder.push(" AND binding_effect_code = ");
            builder.push_bind(binding_effect_code);
        }
        if let Some(selection_effect_code) = filters.selection_effect_code {
            builder.push(" AND selection_effect_code = ");
            builder.push_bind(selection_effect_code);
        }
        if let Some(auth_token_id) = filters.auth_token_id {
            builder.push(" AND auth_token_id = ");
            builder.push_bind(auth_token_id);
        }
        if let Some(key_id) = filters.key_id {
            builder.push(" AND api_key_id = ");
            builder.push_bind(key_id);
        }
        if let Some(operational_class) = filters.operational_class {
            builder.push(" AND operational_class = ");
            builder.push_bind(operational_class);
        }
        if !normalized_request_kinds.is_empty() {
            builder.push(" AND request_kind_key IN (");
            let mut separated = builder.separated(", ");
            for request_kind in normalized_request_kinds {
                separated.push_bind(request_kind);
            }
            builder.push(")");
        }
    }

    async fn fetch_request_logs_rollup_total(
        &self,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        filters: RequestLogsCatalogFilters<'_>,
    ) -> Result<i64, ProxyError> {
    self.fetch_request_logs_rollup_total_pg(scoped_key_id, since, filters).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn request_logs_exist_for_filters(
        &self,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        request_kinds: &[String],
        result_status: Option<&str>,
        key_effect_code: Option<&str>,
        binding_effect_code: Option<&str>,
        selection_effect_code: Option<&str>,
        auth_token_id: Option<&str>,
        key_id: Option<&str>,
        operational_class: Option<&str>,
    ) -> Result<bool, ProxyError> {
    self.request_logs_exist_for_filters_pg(scoped_key_id, since, request_kinds, result_status, key_effect_code, binding_effect_code, selection_effect_code, auth_token_id, key_id, operational_class).await
    }

    async fn fetch_request_log_request_kind_options(
        &self,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        filters: RequestLogsCatalogFilters<'_>,
    ) -> Result<Vec<TokenRequestKindOption>, ProxyError> {
    self.fetch_request_log_request_kind_options_pg(scoped_key_id, since, filters).await
    }

    async fn fetch_request_log_facet_options(
        &self,
        column_expr: &str,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        require_non_empty: bool,
        filters: RequestLogsCatalogFilters<'_>,
    ) -> Result<Vec<LogFacetOption>, ProxyError> {
    self.fetch_request_log_facet_options_pg(column_expr, scoped_key_id, since, require_non_empty, filters).await
    }

    async fn fetch_request_log_result_facet_options(
        &self,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        filters: RequestLogsCatalogFilters<'_>,
    ) -> Result<Vec<LogFacetOption>, ProxyError> {
    self.fetch_request_log_result_facet_options_pg(scoped_key_id, since, filters).await
    }

    async fn load_request_logs_catalog(
        &self,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        retention_days: i64,
        include_token_facets: bool,
        include_key_facets: bool,
        filters: RequestLogsCatalogFilters<'_>,
    ) -> Result<RequestLogsCatalog, ProxyError> {
        let since =
            Self::clamp_request_logs_rollup_since_at(since, retention_days, self.backend_time.local_now());
        let cache_key = Self::request_logs_catalog_filters_are_empty(filters).then(|| {
            Self::request_logs_catalog_cache_key(
                scoped_key_id,
                since,
                include_token_facets,
                include_key_facets,
            )
        });
        if let Some(cache_key) = cache_key.as_deref()
            && let Some(cached) = self.cached_request_logs_catalog(cache_key).await
        {
            return Ok(cached);
        }
        let request_kind_options = self
            .fetch_request_log_request_kind_options(scoped_key_id, since, filters)
            .await?;
        let results = self
            .fetch_request_log_result_facet_options(scoped_key_id, since, filters)
            .await?;
        let key_effects = self
            .fetch_request_log_facet_options(
                "key_effect_code",
                scoped_key_id,
                since,
                false,
                filters,
            )
            .await?;
        let binding_effects = self
            .fetch_request_log_facet_options(
                "binding_effect_code",
                scoped_key_id,
                since,
                false,
                filters,
            )
            .await?;
        let selection_effects = self
            .fetch_request_log_facet_options(
                "selection_effect_code",
                scoped_key_id,
                since,
                false,
                filters,
            )
            .await?;
        let tokens = if include_token_facets {
            self.fetch_request_log_facet_options(
                "auth_token_id",
                scoped_key_id,
                since,
                true,
                filters,
            )
            .await?
        } else {
            Vec::new()
        };
        let keys = if include_key_facets {
            self.fetch_request_log_facet_options("api_key_id", scoped_key_id, since, true, filters)
                .await?
        } else {
            Vec::new()
        };

        Ok(RequestLogsCatalog {
            retention_days,
            request_kind_options,
            facets: RequestLogPageFacets {
                results,
                key_effects,
                binding_effects,
                selection_effects,
                tokens,
                keys,
            },
        })
    }

    pub(crate) async fn fetch_request_logs_catalog(
        &self,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        retention_days: i64,
        include_token_facets: bool,
        include_key_facets: bool,
        filters: RequestLogsCatalogFilters<'_>,
    ) -> Result<RequestLogsCatalog, ProxyError> {
        let started = Instant::now();
        let since = Self::clamp_request_logs_rollup_since_at(
            since,
            retention_days,
            self.backend_time.local_now(),
        );
        let cache_key = Self::request_logs_catalog_filters_are_empty(filters).then(|| {
            Self::request_logs_catalog_cache_key(
                scoped_key_id,
                since,
                include_token_facets,
                include_key_facets,
            )
        });
        if let Some(cache_key) = cache_key.as_deref()
            && let Some(cached) = self.cached_request_logs_catalog(cache_key).await
        {
            emit_low_memory_protection_decision(
                "admin_read",
                PerfLogScope {
                    route: Some("/api/logs/catalog"),
                    scope: Some(if scoped_key_id.is_some() { "key" } else { "global" }),
                    row_count: Some(cached.request_kind_options.len()),
                    degraded: Some("cache_hit"),
                    ..Default::default()
                },
            );
            emit_perf_log(
                DbLogStatus::Info,
                "admin_read",
                "request_logs_catalog_completed",
                started.elapsed(),
                PerfLogScope {
                    route: Some("/api/logs/catalog"),
                    scope: Some(if scoped_key_id.is_some() { "key" } else { "global" }),
                    row_count: Some(cached.request_kind_options.len()),
                    degraded: Some("cache_hit"),
                    ..Default::default()
                },
            );
            return Ok(cached);
        }

        let mut catalog = self
            .load_request_logs_catalog(
                scoped_key_id,
                since,
                retention_days,
                include_token_facets,
                include_key_facets,
                filters,
            )
            .await?;

        if catalog.request_kind_options.is_empty()
            && catalog.facets.results.is_empty()
            && self
                .request_logs_exist_for_filters(
                    scoped_key_id,
                    since,
                    filters.request_kinds,
                    filters.result_status,
                    filters.key_effect_code,
                    filters.binding_effect_code,
                    filters.selection_effect_code,
                    filters.auth_token_id,
                    filters.key_id,
                    filters.operational_class,
                )
                .await?
        {
            self.rebuild_request_log_catalog_rollups().await?;
            catalog = self
                .load_request_logs_catalog(
                    scoped_key_id,
                    since,
                    retention_days,
                    include_token_facets,
                    include_key_facets,
                    filters,
                )
                .await?;
        }
        if let Some(cache_key) = cache_key {
            self.cache_request_logs_catalog(cache_key, &catalog).await;
        }
        emit_low_memory_protection_decision(
            "admin_read",
            PerfLogScope {
                route: Some("/api/logs/catalog"),
                scope: Some(if scoped_key_id.is_some() { "key" } else { "global" }),
                degraded: Some("full"),
                ..Default::default()
            },
        );
        emit_perf_log(
            DbLogStatus::Info,
            "admin_read",
            "request_logs_catalog_completed",
            started.elapsed(),
            PerfLogScope {
                route: Some("/api/logs/catalog"),
                scope: Some(if scoped_key_id.is_some() { "key" } else { "global" }),
                row_count: Some(catalog.request_kind_options.len()),
                degraded: Some("full"),
                ..Default::default()
            },
        );
        Ok(catalog)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fetch_request_logs_cursor_page(
        &self,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        request_kinds: &[String],
        result_status: Option<&str>,
        key_effect_code: Option<&str>,
        binding_effect_code: Option<&str>,
        selection_effect_code: Option<&str>,
        request_user_id: Option<&str>,
        auth_token_id: Option<&str>,
        key_id: Option<&str>,
        operational_class: Option<&str>,
        cursor: Option<&RequestLogsCursor>,
        direction: RequestLogsCursorDirection,
        page_size: i64,
    ) -> Result<RequestLogsCursorPage, ProxyError> {
    self.fetch_request_logs_cursor_page_pg(scoped_key_id, since, until, request_kinds, result_status, key_effect_code, binding_effect_code, selection_effect_code, request_user_id, auth_token_id, key_id, operational_class, cursor, direction, page_size).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fetch_request_logs_page(
        &self,
        scoped_key_id: Option<&str>,
        since: Option<i64>,
        request_kinds: &[String],
        result_status: Option<&str>,
        key_effect_code: Option<&str>,
        binding_effect_code: Option<&str>,
        selection_effect_code: Option<&str>,
        request_user_id: Option<&str>,
        auth_token_id: Option<&str>,
        key_id: Option<&str>,
        operational_class: Option<&str>,
        page: i64,
        per_page: i64,
        include_token_facets: bool,
        include_key_facets: bool,
        include_bodies: bool,
    ) -> Result<RequestLogsPage, ProxyError> {
    self.fetch_request_logs_page_pg(scoped_key_id, since, request_kinds, result_status, key_effect_code, binding_effect_code, selection_effect_code, request_user_id, auth_token_id, key_id, operational_class, page, per_page, include_token_facets, include_key_facets, include_bodies).await
    }

    pub(crate) async fn ensure_request_log_catalog_rollup_schema(
        &self,
    ) -> Result<(), ProxyError> {
    self.ensure_request_log_catalog_rollup_schema_pg().await
    }

    pub(crate) async fn rebuild_request_log_catalog_rollups(&self) -> Result<(), ProxyError> {
    self.rebuild_request_log_catalog_rollups_pg().await
    }

    pub(crate) async fn fetch_api_key_secret(
        &self,
        key_id: &str,
    ) -> Result<Option<String>, ProxyError> {
    self.fetch_api_key_secret_pg(key_id).await
    }

    pub(crate) async fn fetch_api_key_id_by_secret(
        &self,
        secret: &str,
    ) -> Result<Option<String>, ProxyError> {
    self.fetch_api_key_id_by_secret_pg(secret).await
    }

    pub(crate) async fn fetch_key_state_snapshot(
        &self,
        key_id: &str,
    ) -> Result<KeyStateSnapshot, ProxyError> {
    self.fetch_key_state_snapshot_pg(key_id).await
    }

    pub(crate) async fn insert_api_key_maintenance_record(
        &self,
        record: ApiKeyMaintenanceRecord,
    ) -> Result<(), ProxyError> {
    self.insert_api_key_maintenance_record_pg(record).await
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn update_quota_for_key(
        &self,
        key_id: &str,
        limit: i64,
        remaining: i64,
        synced_at: i64,
    ) -> Result<(), ProxyError> {
    self.update_quota_for_key_pg(key_id, limit, remaining, synced_at).await
    }

    pub(crate) async fn record_quota_sync_sample(
        &self,
        key_id: &str,
        limit: i64,
        remaining: i64,
        synced_at: i64,
        source: &str,
    ) -> Result<(), ProxyError> {
    self.record_quota_sync_sample_pg(key_id, limit, remaining, synced_at, source).await
    }

    pub(crate) async fn fetch_dashboard_quota_sample_watermark(
        &self,
        today_end: i64,
    ) -> Result<DashboardQuotaSampleWatermark, ProxyError> {
        let source_id = self.fetch_dashboard_quota_source_id(today_end).await?;
        let source_captured_at = self
            .fetch_dashboard_quota_source_captured_at(today_end)
            .await?;
        Ok(DashboardQuotaSampleWatermark {
            source_id,
            source_captured_at,
            // This is the append-only source revision used by hydration. It
            // deliberately keeps the existing private token shape without a
            // table-wide aggregate read on a Dashboard freshness probe.
            source_count: source_id,
        })
    }

    fn dashboard_quota_read_budget_deferred(&self) -> ProxyError {
        if let Some(runtime) = self.sqlite_runtime.as_ref() {
            runtime.record_deferred(
                SqliteOperation::DashboardQuotaRead,
                SqliteAdmissionDeferReason::QueryDeadline,
            );
        }
        ProxyError::Deferred {
            operation: "dashboard_quota_read",
            reason: "read_budget".to_string(),
        }
    }

    async fn fetch_dashboard_quota_source_id(&self, today_end: i64) -> Result<i64, ProxyError> {
    self.fetch_dashboard_quota_source_id_pg(today_end).await
    }

    async fn fetch_dashboard_quota_source_captured_at(
        &self,
        today_end: i64,
    ) -> Result<i64, ProxyError> {
    self.fetch_dashboard_quota_source_captured_at_pg(today_end).await
    }

    pub(crate) async fn fetch_dashboard_quota_incremental_samples(
        &self,
        after: DashboardQuotaSampleWatermark,
        today_end: i64,
        limit: i64,
    ) -> Result<(DashboardQuotaSampleWatermark, Vec<DashboardQuotaSample>), ProxyError> {
    self.fetch_dashboard_quota_incremental_samples_pg(after, today_end, limit).await
    }

    async fn fetch_visible_request_log_floor_since(
        &self,
        since: i64,
    ) -> Result<Option<i64>, ProxyError> {
    self.fetch_visible_request_log_floor_since_pg(since).await
    }

    #[cfg(test)]
    #[allow(dead_code)]
    async fn fetch_visible_request_log_window_metrics(
        &self,
        start: i64,
        end: i64,
    ) -> Result<SummaryWindowMetrics, ProxyError> {
    self.fetch_visible_request_log_window_metrics_pg(start, end).await
    }

    #[cfg(test)]
    #[allow(dead_code)]
    async fn fetch_api_key_usage_bucket_window_metrics(
        &self,
        bucket_start_at_least: i64,
        bucket_start_before: Option<i64>,
    ) -> Result<SummaryWindowMetrics, ProxyError> {
    self.fetch_api_key_usage_bucket_window_metrics_pg(bucket_start_at_least, bucket_start_before).await
    }

    async fn fetch_dashboard_rollup_success_count_tx(
        tx: &mut Transaction<'_, Sqlite>,
        bucket_secs: i64,
        bucket_start_at_least: i64,
        bucket_start_before: i64,
    ) -> Result<i64, ProxyError> {
        if bucket_start_at_least >= bucket_start_before {
            return Ok(0);
        }

        sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COALESCE(SUM(success_count), 0)
            FROM dashboard_request_rollup_buckets
            WHERE bucket_secs = ?
              AND bucket_start >= ?
              AND bucket_start < ?
            "#,
        )
        .bind(bucket_secs)
        .bind(bucket_start_at_least)
        .bind(bucket_start_before)
        .fetch_one(&mut **tx)
        .await
        .map_err(ProxyError::Database)
    }

    async fn fetch_dashboard_rollup_success_count_for_range_tx(
        tx: &mut Transaction<'_, Sqlite>,
        start: i64,
        end: i64,
    ) -> Result<i64, ProxyError> {
        if start >= end {
            return Ok(0);
        }

        let start_day = local_day_bucket_start_utc_ts(start);
        let first_full_day_start = if start_day == start {
            start
        } else {
            next_local_day_start_utc_ts(start_day)
        };
        let end_day = local_day_bucket_start_utc_ts(end);
        let full_day_end = if end_day == end { end } else { end_day };

        let mut cursor = start;
        let mut success_count = 0;

        let leading_minute_end = end.min(first_full_day_start);
        if cursor < leading_minute_end {
            success_count += Self::fetch_dashboard_rollup_success_count_tx(
                tx,
                SECS_PER_MINUTE,
                cursor,
                leading_minute_end,
            )
            .await?;
            cursor = leading_minute_end;
        }

        if cursor < full_day_end {
            success_count += Self::fetch_dashboard_rollup_success_count_tx(
                tx,
                SECS_PER_DAY,
                cursor,
                full_day_end,
            )
            .await?;
            cursor = full_day_end;
        }

        if cursor < end {
            success_count += Self::fetch_dashboard_rollup_success_count_tx(
                tx,
                SECS_PER_MINUTE,
                cursor,
                end,
            )
            .await?;
        }

        Ok(success_count)
    }

    async fn fetch_visible_request_log_success_count_tx(
        tx: &mut Transaction<'_, Sqlite>,
        start: i64,
        end: i64,
    ) -> Result<i64, ProxyError> {
        if start >= end {
            return Ok(0);
        }

        sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COALESCE(SUM(CASE WHEN result_status = ? THEN 1 ELSE 0 END), 0)
            FROM observability.request_logs
            WHERE visibility = ?
              AND created_at >= ?
              AND created_at < ?
            "#,
        )
        .bind(OUTCOME_SUCCESS)
        .bind(REQUEST_LOG_VISIBILITY_VISIBLE)
        .bind(start)
        .bind(end)
        .fetch_one(&mut **tx)
        .await
        .map_err(ProxyError::Database)
    }

    pub(crate) async fn fetch_success_breakdown_from_dashboard_rollups(
        &self,
        month_start: i64,
        day_start: i64,
        day_end: i64,
    ) -> Result<SuccessBreakdown, ProxyError> {
    self.fetch_success_breakdown_from_dashboard_rollups_pg(month_start, day_start, day_end).await
    }

    async fn fetch_dashboard_rollup_month_metrics_tx(
        tx: &mut Transaction<'_, Sqlite>,
        month_start: i64,
        today_start: i64,
        today_end: i64,
    ) -> Result<SummaryWindowMetrics, ProxyError> {
        let mut month_metrics = SummaryWindowMetrics::default();
        let month_partial_bucket_start = local_day_bucket_start_utc_ts(month_start);
        let month_full_day_start = if month_partial_bucket_start == month_start {
            month_start
        } else {
            next_local_day_start_utc_ts(month_partial_bucket_start)
        };
        if month_start < month_full_day_start.min(today_start) {
            add_summary_window_metrics(
                &mut month_metrics,
                &Self::fetch_dashboard_rollup_window_metrics_tx(
                    tx,
                    SECS_PER_MINUTE,
                    month_start,
                    Some(month_full_day_start.min(today_start)),
                )
                .await?,
            );
        }
        if month_full_day_start < today_start {
            add_summary_window_metrics(
                &mut month_metrics,
                &Self::fetch_dashboard_rollup_window_metrics_tx(
                    tx,
                    SECS_PER_DAY,
                    month_full_day_start,
                    Some(today_start),
                )
                .await?,
            );
        }
        add_summary_window_metrics(
            &mut month_metrics,
            &Self::fetch_dashboard_rollup_window_metrics_tx(
                tx,
                SECS_PER_MINUTE,
                today_start,
                Some(today_end),
            )
            .await?,
        );

        Ok(month_metrics)
    }

}
