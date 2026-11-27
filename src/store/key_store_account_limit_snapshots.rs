#[derive(Debug, Clone, Copy)]
pub(crate) enum AccountQuotaLimitSnapshotField {
    Hourly,
    Daily,
    Monthly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestRateLimitSnapshotRecord {
    pub(crate) changed_at: i64,
    pub(crate) limit_value: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountQuotaLimitSnapshotRecord {
    pub(crate) changed_at: i64,
    pub(crate) business_calls_1h_limit: i64,
    pub(crate) daily_credits_limit: i64,
    pub(crate) monthly_credits_limit: i64,
}

impl AccountQuotaLimitSnapshotRecord {
    fn same_limits_as(&self, limits: &AccountQuotaLimits) -> bool {
        self.business_calls_1h_limit == limits.business_calls_1h_limit
            && self.daily_credits_limit == limits.daily_credits_limit
            && self.monthly_credits_limit == limits.monthly_credits_limit
    }

    pub(crate) fn select(&self, field: AccountQuotaLimitSnapshotField) -> i64 {
        match field {
            AccountQuotaLimitSnapshotField::Hourly => self.business_calls_1h_limit,
            AccountQuotaLimitSnapshotField::Daily => self.daily_credits_limit,
            AccountQuotaLimitSnapshotField::Monthly => self.monthly_credits_limit,
        }
    }
}

impl KeyStore {
    pub(crate) async fn fetch_user_created_at(
        &self,
        user_id: &str,
    ) -> Result<Option<i64>, ProxyError> {
        if self.pg_pool.is_some() {
            return self.fetch_user_created_at_pg(user_id).await;
        }
        sqlx::query_scalar::<_, i64>("SELECT created_at FROM users WHERE id = ? LIMIT 1")
            .bind(user_id)
            .fetch_optional(self.sqlite_pool()?)
            .await
            .map_err(ProxyError::Database)
    }

    pub(crate) async fn fetch_user_created_at_pg(
        &self,
        user_id: &str,
    ) -> Result<Option<i64>, ProxyError> {
        sqlx::query_scalar::<_, i64>("SELECT created_at FROM core.users WHERE id = $1 LIMIT 1")
            .bind(user_id)
            .fetch_optional(self.pg()?)
            .await
            .map_err(ProxyError::Database)
    }

    async fn fetch_latest_request_rate_limit_snapshot(
        &self,
    ) -> Result<Option<RequestRateLimitSnapshotRecord>, ProxyError> {
        if self.pg_pool.is_some() {
            return self.fetch_latest_request_rate_limit_snapshot_pg().await;
        }
        sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT changed_at, limit_value
            FROM request_rate_limit_snapshots
            ORDER BY changed_at DESC, id DESC
            LIMIT 1
            "#,
        )
        .fetch_optional(self.sqlite_pool()?)
        .await
        .map(|row| {
            row.map(|(changed_at, limit_value)| RequestRateLimitSnapshotRecord {
                changed_at,
                limit_value,
            })
        })
        .map_err(ProxyError::Database)
    }

    async fn fetch_latest_request_rate_limit_snapshot_pg(
        &self,
    ) -> Result<Option<RequestRateLimitSnapshotRecord>, ProxyError> {
        sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT changed_at, limit_value
            FROM core.request_rate_limit_snapshots
            ORDER BY changed_at DESC, id DESC
            LIMIT 1
            "#,
        )
        .fetch_optional(self.pg()?)
        .await
        .map(|row| {
            row.map(|(changed_at, limit_value)| RequestRateLimitSnapshotRecord {
                changed_at,
                limit_value,
            })
        })
        .map_err(ProxyError::Database)
    }

    pub(crate) async fn fetch_request_rate_limit_snapshots_for_window(
        &self,
        window_start: i64,
        changed_before: i64,
    ) -> Result<Vec<RequestRateLimitSnapshotRecord>, ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .fetch_request_rate_limit_snapshots_for_window_pg(window_start, changed_before)
                .await;
        }
        let mut snapshots = Vec::new();

        if let Some((changed_at, limit_value)) = sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT changed_at, limit_value
            FROM request_rate_limit_snapshots
            WHERE changed_at < ?
            ORDER BY changed_at DESC, id DESC
            LIMIT 1
            "#,
        )
        .bind(window_start)
        .fetch_optional(self.sqlite_pool()?)
        .await?
        {
            snapshots.push(RequestRateLimitSnapshotRecord {
                changed_at,
                limit_value,
            });
        }

        let window_rows = sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT changed_at, limit_value
            FROM request_rate_limit_snapshots
            WHERE changed_at >= ?
              AND changed_at < ?
            ORDER BY changed_at ASC, id ASC
            "#,
        )
        .bind(window_start)
        .bind(changed_before)
        .fetch_all(self.sqlite_pool()?)
        .await?;

        snapshots.extend(window_rows.into_iter().map(|(changed_at, limit_value)| {
            RequestRateLimitSnapshotRecord {
                changed_at,
                limit_value,
            }
        }));

        Ok(snapshots)
    }

    pub(crate) async fn fetch_request_rate_limit_snapshots_for_window_pg(
        &self,
        window_start: i64,
        changed_before: i64,
    ) -> Result<Vec<RequestRateLimitSnapshotRecord>, ProxyError> {
        let mut snapshots = Vec::new();

        if let Some((changed_at, limit_value)) = sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT changed_at, limit_value
            FROM core.request_rate_limit_snapshots
            WHERE changed_at < $1
            ORDER BY changed_at DESC, id DESC
            LIMIT 1
            "#,
        )
        .bind(window_start)
        .fetch_optional(self.pg()?)
        .await?
        {
            snapshots.push(RequestRateLimitSnapshotRecord {
                changed_at,
                limit_value,
            });
        }

        let window_rows = sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT changed_at, limit_value
            FROM core.request_rate_limit_snapshots
            WHERE changed_at >= $1
              AND changed_at < $2
            ORDER BY changed_at ASC, id ASC
            "#,
        )
        .bind(window_start)
        .bind(changed_before)
        .fetch_all(self.pg()?)
        .await?;

        snapshots.extend(window_rows.into_iter().map(|(changed_at, limit_value)| {
            RequestRateLimitSnapshotRecord {
                changed_at,
                limit_value,
            }
        }));

        Ok(snapshots)
    }

    pub(crate) async fn record_request_rate_limit_snapshot_at(
        &self,
        limit_value: i64,
        changed_at: i64,
    ) -> Result<(), ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .record_request_rate_limit_snapshot_at_pg(limit_value, changed_at)
                .await;
        }
        let limit_value = limit_value.max(0);
        if let Some(latest) = self.fetch_latest_request_rate_limit_snapshot().await?
            && latest.limit_value == limit_value
        {
            return Ok(());
        }

        sqlx::query(
            r#"
            INSERT INTO request_rate_limit_snapshots (changed_at, limit_value)
            VALUES (?, ?)
            "#,
        )
        .bind(changed_at)
        .bind(limit_value)
        .execute(self.sqlite_pool()?)
        .await?;
        Ok(())
    }

    pub(crate) async fn record_request_rate_limit_snapshot_at_pg(
        &self,
        limit_value: i64,
        changed_at: i64,
    ) -> Result<(), ProxyError> {
        let limit_value = limit_value.max(0);
        if let Some(latest) = self.fetch_latest_request_rate_limit_snapshot().await?
            && latest.limit_value == limit_value
        {
            return Ok(());
        }

        sqlx::query(
            r#"
            INSERT INTO core.request_rate_limit_snapshots (changed_at, limit_value)
            VALUES ($1, $2)
            "#,
        )
        .bind(changed_at)
        .bind(limit_value)
        .execute(self.pg()?)
        .await?;
        Ok(())
    }

    async fn fetch_latest_account_quota_limit_snapshot(
        &self,
        user_id: &str,
    ) -> Result<Option<AccountQuotaLimitSnapshotRecord>, ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .fetch_latest_account_quota_limit_snapshot_pg(user_id)
                .await;
        }
        sqlx::query_as::<_, (i64, i64, i64, i64)>(
            r#"
            SELECT changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit
            FROM account_quota_limit_snapshots
            WHERE user_id = ?
            ORDER BY changed_at DESC, id DESC
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .fetch_optional(self.sqlite_pool()?)
        .await
        .map(|row| {
            row.map(
                |(
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                )| AccountQuotaLimitSnapshotRecord {
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                },
            )
        })
        .map_err(ProxyError::Database)
    }

    async fn fetch_latest_account_quota_limit_snapshot_pg(
        &self,
        user_id: &str,
    ) -> Result<Option<AccountQuotaLimitSnapshotRecord>, ProxyError> {
        sqlx::query_as::<_, (i64, i64, i64, i64)>(
            r#"
            SELECT changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit
            FROM core.account_quota_limit_snapshots
            WHERE user_id = $1
            ORDER BY changed_at DESC, id DESC
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .fetch_optional(self.pg()?)
        .await
        .map(|row| {
            row.map(
                |(
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                )| AccountQuotaLimitSnapshotRecord {
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                },
            )
        })
        .map_err(ProxyError::Database)
    }

    async fn fetch_account_quota_limit_snapshot_at_or_before(
        &self,
        user_id: &str,
        changed_at: i64,
    ) -> Result<Option<AccountQuotaLimitSnapshotRecord>, ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .fetch_account_quota_limit_snapshot_at_or_before_pg(user_id, changed_at)
                .await;
        }
        sqlx::query_as::<_, (i64, i64, i64, i64)>(
            r#"
            SELECT changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit
            FROM account_quota_limit_snapshots
            WHERE user_id = ?
              AND changed_at <= ?
            ORDER BY changed_at DESC, id DESC
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .bind(changed_at)
        .fetch_optional(self.sqlite_pool()?)
        .await
        .map(|row| {
            row.map(
                |(
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                )| AccountQuotaLimitSnapshotRecord {
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                },
            )
        })
        .map_err(ProxyError::Database)
    }

    async fn fetch_account_quota_limit_snapshot_at_or_before_pg(
        &self,
        user_id: &str,
        changed_at: i64,
    ) -> Result<Option<AccountQuotaLimitSnapshotRecord>, ProxyError> {
        sqlx::query_as::<_, (i64, i64, i64, i64)>(
            r#"
            SELECT changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit
            FROM core.account_quota_limit_snapshots
            WHERE user_id = $1
              AND changed_at <= $2
            ORDER BY changed_at DESC, id DESC
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .bind(changed_at)
        .fetch_optional(self.pg()?)
        .await
        .map(|row| {
            row.map(
                |(
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                )| AccountQuotaLimitSnapshotRecord {
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                },
            )
        })
        .map_err(ProxyError::Database)
    }

    pub(crate) async fn fetch_account_quota_limit_snapshots_for_window(
        &self,
        user_id: &str,
        window_start: i64,
        changed_before: i64,
    ) -> Result<Vec<AccountQuotaLimitSnapshotRecord>, ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .fetch_account_quota_limit_snapshots_for_window_pg(
                    user_id,
                    window_start,
                    changed_before,
                )
                .await;
        }
        let mut snapshots = Vec::new();

        if let Some((
            changed_at,
            business_calls_1h_limit,
            daily_credits_limit,
            monthly_credits_limit,
        )) = sqlx::query_as::<_, (i64, i64, i64, i64)>(
                r#"
                SELECT changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit
                FROM account_quota_limit_snapshots
                WHERE user_id = ?
                  AND changed_at < ?
                ORDER BY changed_at DESC, id DESC
                LIMIT 1
                "#,
            )
            .bind(user_id)
            .bind(window_start)
            .fetch_optional(self.sqlite_pool()?)
            .await?
        {
            snapshots.push(AccountQuotaLimitSnapshotRecord {
                changed_at,
                business_calls_1h_limit,
                daily_credits_limit,
                monthly_credits_limit,
            });
        }

        let window_rows = sqlx::query_as::<_, (i64, i64, i64, i64)>(
            r#"
            SELECT changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit
            FROM account_quota_limit_snapshots
            WHERE user_id = ?
              AND changed_at >= ?
              AND changed_at < ?
            ORDER BY changed_at ASC, id ASC
            "#,
        )
        .bind(user_id)
        .bind(window_start)
        .bind(changed_before)
        .fetch_all(self.sqlite_pool()?)
        .await?;

        snapshots.extend(window_rows.into_iter().map(
            |(changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit)| {
                AccountQuotaLimitSnapshotRecord {
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                }
            },
        ));

        Ok(snapshots)
    }

    pub(crate) async fn fetch_account_quota_limit_snapshots_for_window_pg(
        &self,
        user_id: &str,
        window_start: i64,
        changed_before: i64,
    ) -> Result<Vec<AccountQuotaLimitSnapshotRecord>, ProxyError> {
        let mut snapshots = Vec::new();

        if let Some((
            changed_at,
            business_calls_1h_limit,
            daily_credits_limit,
            monthly_credits_limit,
        )) = sqlx::query_as::<_, (i64, i64, i64, i64)>(
                r#"
                SELECT changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit
                FROM core.account_quota_limit_snapshots
                WHERE user_id = $1
                  AND changed_at < $2
                ORDER BY changed_at DESC, id DESC
                LIMIT 1
                "#,
            )
            .bind(user_id)
            .bind(window_start)
            .fetch_optional(self.pg()?)
            .await?
        {
            snapshots.push(AccountQuotaLimitSnapshotRecord {
                changed_at,
                business_calls_1h_limit,
                daily_credits_limit,
                monthly_credits_limit,
            });
        }

        let window_rows = sqlx::query_as::<_, (i64, i64, i64, i64)>(
            r#"
            SELECT changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit
            FROM core.account_quota_limit_snapshots
            WHERE user_id = $1
              AND changed_at >= $2
              AND changed_at < $3
            ORDER BY changed_at ASC, id ASC
            "#,
        )
        .bind(user_id)
        .bind(window_start)
        .bind(changed_before)
        .fetch_all(self.pg()?)
        .await?;

        snapshots.extend(window_rows.into_iter().map(
            |(changed_at, business_calls_1h_limit, daily_credits_limit, monthly_credits_limit)| {
                AccountQuotaLimitSnapshotRecord {
                    changed_at,
                    business_calls_1h_limit,
                    daily_credits_limit,
                    monthly_credits_limit,
                }
            },
        ));

        Ok(snapshots)
    }

    async fn insert_account_quota_limit_snapshot(
        &self,
        user_id: &str,
        changed_at: i64,
        limits: &AccountQuotaLimits,
    ) -> Result<(), ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .insert_account_quota_limit_snapshot_pg(user_id, changed_at, limits)
                .await;
        }
        let limits = limits.clamped_non_negative();
        if let Some(previous) = self
            .fetch_account_quota_limit_snapshot_at_or_before(user_id, changed_at)
            .await?
            && previous.same_limits_as(&limits)
        {
            return Ok(());
        }

        sqlx::query(
            r#"
            INSERT INTO account_quota_limit_snapshots (
                user_id,
                changed_at,
                business_calls_1h_limit,
                daily_credits_limit,
                monthly_credits_limit
            )
            VALUES (?, ?, ?, ?, ?)
            "#,
        )
        .bind(user_id)
        .bind(changed_at)
        .bind(limits.business_calls_1h_limit)
        .bind(limits.daily_credits_limit)
        .bind(limits.monthly_credits_limit)
        .execute(self.sqlite_pool()?)
        .await?;
        Ok(())
    }

    async fn insert_account_quota_limit_snapshot_pg(
        &self,
        user_id: &str,
        changed_at: i64,
        limits: &AccountQuotaLimits,
    ) -> Result<(), ProxyError> {
        let limits = limits.clamped_non_negative();
        if let Some(previous) = self
            .fetch_account_quota_limit_snapshot_at_or_before(user_id, changed_at)
            .await?
            && previous.same_limits_as(&limits)
        {
            return Ok(());
        }

        sqlx::query(
            r#"
            INSERT INTO core.account_quota_limit_snapshots (
                user_id,
                changed_at,
                business_calls_1h_limit,
                daily_credits_limit,
                monthly_credits_limit
            )
            VALUES ($1, $2, $3, $4, $5)
            "#,
        )
        .bind(user_id)
        .bind(changed_at)
        .bind(limits.business_calls_1h_limit)
        .bind(limits.daily_credits_limit)
        .bind(limits.monthly_credits_limit)
        .execute(self.pg()?)
        .await?;
        Ok(())
    }

    pub(crate) async fn record_effective_account_quota_snapshot_at(
        &self,
        user_id: &str,
        changed_at: i64,
    ) -> Result<(), ProxyError> {
        self.invalidate_account_quota_resolution(user_id).await;
        let resolution = self.resolve_account_quota_resolution(user_id).await?;
        self.insert_account_quota_limit_snapshot(user_id, changed_at, &resolution.effective)
            .await?;
        self.invalidate_account_quota_resolution(user_id).await;
        Ok(())
    }

    pub(crate) async fn record_effective_account_quota_snapshot_for_month_at(
        &self,
        user_id: &str,
        month_start: i64,
        changed_at: i64,
    ) -> Result<(), ProxyError> {
        self.invalidate_account_quota_resolution(user_id).await;
        let resolution = self
            .resolve_account_quota_resolution_for_month(user_id, month_start)
            .await?;
        self.insert_account_quota_limit_snapshot(user_id, changed_at, &resolution.effective)
            .await?;
        self.invalidate_account_quota_resolution(user_id).await;
        Ok(())
    }

    pub(crate) async fn record_effective_account_quota_snapshots_for_month_window_at(
        &self,
        user_id: &str,
        month_start: i64,
        changed_before: i64,
    ) -> Result<(), ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .record_effective_account_quota_snapshots_for_month_window_at_pg(
                    user_id,
                    month_start,
                    changed_before,
                )
                .await;
        }
        if month_start <= 0 {
            return Ok(());
        }

        let month_end = shift_local_month_start_utc_ts(month_start, 1);
        let window_end = changed_before.min(month_end).max(month_start);
        self.record_effective_account_quota_snapshot_for_month_at(
            user_id,
            month_start,
            month_start,
        )
        .await?;

        let changed_ats = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT DISTINCT changed_at
            FROM account_quota_limit_snapshots
            WHERE user_id = ?
              AND changed_at >= ?
              AND changed_at < ?
            ORDER BY changed_at ASC
            "#,
        )
        .bind(user_id)
        .bind(month_start)
        .bind(window_end)
        .fetch_all(self.sqlite_pool()?)
        .await?;

        for changed_at in changed_ats {
            if changed_at == month_start {
                continue;
            }
            self.record_effective_account_quota_snapshot_for_month_at(
                user_id,
                month_start,
                changed_at,
            )
            .await?;
        }

        Ok(())
    }

    pub(crate) async fn record_effective_account_quota_snapshots_for_month_window_at_pg(
        &self,
        user_id: &str,
        month_start: i64,
        changed_before: i64,
    ) -> Result<(), ProxyError> {
        if month_start <= 0 {
            return Ok(());
        }

        let month_end = shift_local_month_start_utc_ts(month_start, 1);
        let window_end = changed_before.min(month_end).max(month_start);
        self.record_effective_account_quota_snapshot_for_month_at(
            user_id,
            month_start,
            month_start,
        )
        .await?;

        let changed_ats = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT DISTINCT changed_at
            FROM core.account_quota_limit_snapshots
            WHERE user_id = $1
              AND changed_at >= $2
              AND changed_at < $3
            ORDER BY changed_at ASC
            "#,
        )
        .bind(user_id)
        .bind(month_start)
        .bind(window_end)
        .fetch_all(self.pg()?)
        .await?;

        for changed_at in changed_ats {
            if changed_at == month_start {
                continue;
            }
            self.record_effective_account_quota_snapshot_for_month_at(
                user_id,
                month_start,
                changed_at,
            )
            .await?;
        }

        Ok(())
    }

    pub(crate) async fn record_effective_account_quota_snapshots_for_users_at(
        &self,
        user_ids: &[String],
        changed_at: i64,
    ) -> Result<(), ProxyError> {
        if user_ids.is_empty() {
            return Ok(());
        }

        let mut deduped = user_ids.to_vec();
        deduped.sort_unstable();
        deduped.dedup();

        for user_id in deduped {
            self.record_effective_account_quota_snapshot_at(&user_id, changed_at)
                .await?;
        }

        Ok(())
    }

    async fn current_account_quota_snapshot_seed(
        &self,
        user_id: &str,
    ) -> Result<Option<(i64, AccountQuotaLimits)>, ProxyError> {
        if self.pg_pool.is_some() {
            return self.current_account_quota_snapshot_seed_pg(user_id).await;
        }
        let Some(user_created_at) = self.fetch_user_created_at(user_id).await? else {
            return Ok(None);
        };

        let mut known_since = None;
        let base_limits = if let Some((
            business_calls_1h_limit,
            daily_credits_limit,
            monthly_credits_limit,
            inherits_defaults,
            created_at,
            updated_at,
        )) = sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64)>(
            r#"
            SELECT
                business_calls_1h_limit,
                daily_credits_limit,
                monthly_credits_limit,
                COALESCE(inherits_defaults, 1),
                created_at,
                updated_at
            FROM account_quota_limits
            WHERE user_id = ?
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .fetch_optional(self.sqlite_pool()?)
        .await?
        {
            known_since = Some(created_at.max(updated_at));
            account_quota_limits_from_row(
                business_calls_1h_limit,
                daily_credits_limit,
                monthly_credits_limit,
                inherits_defaults,
            )
        } else {
            default_account_quota_limits_for_created_at(
                user_created_at,
                self.account_quota_zero_base_cutover_at().await?,
            )
        };

        for (binding_created_at, binding_updated_at, tag_updated_at) in
            sqlx::query_as::<_, (i64, i64, i64)>(
                r#"
                SELECT b.created_at, b.updated_at, t.updated_at
                FROM user_tag_bindings b
                JOIN user_tags t ON t.id = b.tag_id
                WHERE b.user_id = ?
                "#,
            )
            .bind(user_id)
            .fetch_all(self.sqlite_pool()?)
            .await?
        {
            let evidence_at = binding_created_at
                .max(binding_updated_at)
                .max(tag_updated_at);
            known_since = Some(match known_since {
                Some(previous) => previous.max(evidence_at),
                None => evidence_at,
            });
        }

        let current_month_start = start_of_local_month_utc_ts(self.backend_time.local_now());
        let effective = build_account_quota_resolution_with_recharge(
            base_limits,
            self.list_user_tag_bindings_for_user(user_id).await?,
            self.sum_account_entitlement_deltas_for_scope(user_id, ACCOUNT_ENTITLEMENT_SCOPE_BASE)
                .await?,
            self.sum_account_entitlement_deltas_for_month(user_id, current_month_start)
                .await?,
            self.sum_account_entitlement_deltas_for_scope(
                user_id,
                ACCOUNT_ENTITLEMENT_SCOPE_PERMANENT,
            )
            .await?,
        )
        .effective;
        Ok(Some((known_since.unwrap_or(user_created_at), effective)))
    }

    async fn current_account_quota_snapshot_seed_pg(
        &self,
        user_id: &str,
    ) -> Result<Option<(i64, AccountQuotaLimits)>, ProxyError> {
        let Some(user_created_at) = self.fetch_user_created_at(user_id).await? else {
            return Ok(None);
        };

        let mut known_since = None;
        let base_limits = if let Some((
            business_calls_1h_limit,
            daily_credits_limit,
            monthly_credits_limit,
            inherits_defaults,
            created_at,
            updated_at,
        )) = sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64)>(
            r#"
            SELECT
                business_calls_1h_limit,
                daily_credits_limit,
                monthly_credits_limit,
                COALESCE(inherits_defaults, 1),
                created_at,
                updated_at
            FROM core.account_quota_limits
            WHERE user_id = $1
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .fetch_optional(self.pg()?)
        .await?
        {
            known_since = Some(created_at.max(updated_at));
            account_quota_limits_from_row(
                business_calls_1h_limit,
                daily_credits_limit,
                monthly_credits_limit,
                inherits_defaults,
            )
        } else {
            default_account_quota_limits_for_created_at(
                user_created_at,
                self.account_quota_zero_base_cutover_at().await?,
            )
        };

        for (binding_created_at, binding_updated_at, tag_updated_at) in
            sqlx::query_as::<_, (i64, i64, i64)>(
                r#"
                SELECT b.created_at, b.updated_at, t.updated_at
                FROM core.user_tag_bindings b
                JOIN core.user_tags t ON t.id = b.tag_id
                WHERE b.user_id = $1
                "#,
            )
            .bind(user_id)
            .fetch_all(self.pg()?)
            .await?
        {
            let evidence_at = binding_created_at
                .max(binding_updated_at)
                .max(tag_updated_at);
            known_since = Some(match known_since {
                Some(previous) => previous.max(evidence_at),
                None => evidence_at,
            });
        }

        let current_month_start = start_of_local_month_utc_ts(self.backend_time.local_now());
        let effective = build_account_quota_resolution_with_recharge(
            base_limits,
            self.list_user_tag_bindings_for_user(user_id).await?,
            self.sum_account_entitlement_deltas_for_scope(user_id, ACCOUNT_ENTITLEMENT_SCOPE_BASE)
                .await?,
            self.sum_account_entitlement_deltas_for_month(user_id, current_month_start)
                .await?,
            self.sum_account_entitlement_deltas_for_scope(
                user_id,
                ACCOUNT_ENTITLEMENT_SCOPE_PERMANENT,
            )
            .await?,
        )
        .effective;
        Ok(Some((known_since.unwrap_or(user_created_at), effective)))
    }

    pub(crate) async fn backfill_account_limit_snapshot_history_v1(
        &self,
    ) -> Result<(), ProxyError> {
        if self.pg_pool.is_some() {
            return self.backfill_account_limit_snapshot_history_v1_pg().await;
        }
        if self
            .get_meta_i64(META_KEY_ACCOUNT_LIMIT_SNAPSHOT_BACKFILL_V1)
            .await?
            .is_some()
        {
            return Ok(());
        }

        let now = self.backend_time.now_ts();
        if self
            .fetch_latest_request_rate_limit_snapshot()
            .await?
            .is_none()
        {
            let configured_limit = self.get_meta_i64(META_KEY_REQUEST_RATE_LIMIT_V1).await?;
            let coverage_start = self
                .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_RATE5M_COVERAGE_START)
                .await?;
            let default_limit = request_rate_limit();
            let changed_at = coverage_start.unwrap_or(now);
            self.record_request_rate_limit_snapshot_at(
                configured_limit.unwrap_or(default_limit),
                changed_at,
            )
            .await?;
        }

        let user_ids = sqlx::query_scalar::<_, String>("SELECT id FROM users ORDER BY id ASC")
            .fetch_all(self.sqlite_pool()?)
            .await?;
        for user_id in user_ids {
            if self
                .fetch_latest_account_quota_limit_snapshot(&user_id)
                .await?
                .is_some()
            {
                continue;
            }
            if let Some((known_since, effective)) =
                self.current_account_quota_snapshot_seed(&user_id).await?
            {
                self.insert_account_quota_limit_snapshot(&user_id, known_since, &effective)
                    .await?;
            }
        }

        self.set_meta_i64(META_KEY_ACCOUNT_LIMIT_SNAPSHOT_BACKFILL_V1, now)
            .await?;
        Ok(())
    }

    pub(crate) async fn backfill_account_limit_snapshot_history_v1_pg(
        &self,
    ) -> Result<(), ProxyError> {
        if self
            .get_meta_i64(META_KEY_ACCOUNT_LIMIT_SNAPSHOT_BACKFILL_V1)
            .await?
            .is_some()
        {
            return Ok(());
        }

        let now = self.backend_time.now_ts();
        if self
            .fetch_latest_request_rate_limit_snapshot()
            .await?
            .is_none()
        {
            let configured_limit = self.get_meta_i64(META_KEY_REQUEST_RATE_LIMIT_V1).await?;
            let coverage_start = self
                .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_RATE5M_COVERAGE_START)
                .await?;
            let default_limit = request_rate_limit();
            let changed_at = coverage_start.unwrap_or(now);
            self.record_request_rate_limit_snapshot_at(
                configured_limit.unwrap_or(default_limit),
                changed_at,
            )
            .await?;
        }

        let user_ids = sqlx::query_scalar::<_, String>("SELECT id FROM core.users ORDER BY id ASC")
            .fetch_all(self.pg()?)
            .await?;
        for user_id in user_ids {
            if self
                .fetch_latest_account_quota_limit_snapshot(&user_id)
                .await?
                .is_some()
            {
                continue;
            }
            if let Some((known_since, effective)) =
                self.current_account_quota_snapshot_seed(&user_id).await?
            {
                self.insert_account_quota_limit_snapshot(&user_id, known_since, &effective)
                    .await?;
            }
        }

        self.set_meta_i64(META_KEY_ACCOUNT_LIMIT_SNAPSHOT_BACKFILL_V1, now)
            .await?;
        Ok(())
    }
}
