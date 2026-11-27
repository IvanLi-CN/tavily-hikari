use crate::analysis::request_value_bucket_for_stored_request_log_sql;

const ACCOUNT_USAGE_ROLLUP_METRIC_REQUEST_COUNT: &str = "request_count";
const ACCOUNT_USAGE_ROLLUP_METRIC_PRIMARY_SUCCESS: &str = "primary_success";
const ACCOUNT_USAGE_ROLLUP_METRIC_SECONDARY_SUCCESS: &str = "secondary_success";
const ACCOUNT_USAGE_ROLLUP_METRIC_BUSINESS_CREDITS: &str = "business_credits";
const ACCOUNT_USAGE_ROLLUP_BUCKET_FIVE_MINUTE: &str = "five_minute";
const ACCOUNT_USAGE_ROLLUP_BUCKET_HOUR: &str = "hour";
const ACCOUNT_USAGE_ROLLUP_BUCKET_DAY: &str = "day";
const ACCOUNT_USAGE_ROLLUP_BUCKET_UTC_DAY: &str = "utc_day";
const ACCOUNT_USAGE_ROLLUP_BUCKET_MONTH: &str = "month";
const ACCOUNT_USAGE_ROLLUP_INSERT_CHUNK_SIZE: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountUsageRollupMetricKind {
    RequestCount,
    PrimarySuccess,
    SecondarySuccess,
    BusinessCredits,
}

impl AccountUsageRollupMetricKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::RequestCount => ACCOUNT_USAGE_ROLLUP_METRIC_REQUEST_COUNT,
            Self::PrimarySuccess => ACCOUNT_USAGE_ROLLUP_METRIC_PRIMARY_SUCCESS,
            Self::SecondarySuccess => ACCOUNT_USAGE_ROLLUP_METRIC_SECONDARY_SUCCESS,
            Self::BusinessCredits => ACCOUNT_USAGE_ROLLUP_METRIC_BUSINESS_CREDITS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountUsageRollupBucketKind {
    FiveMinute,
    Hour,
    Day,
    UtcDay,
    Month,
}

impl AccountUsageRollupBucketKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinute => ACCOUNT_USAGE_ROLLUP_BUCKET_FIVE_MINUTE,
            Self::Hour => ACCOUNT_USAGE_ROLLUP_BUCKET_HOUR,
            Self::Day => ACCOUNT_USAGE_ROLLUP_BUCKET_DAY,
            Self::UtcDay => ACCOUNT_USAGE_ROLLUP_BUCKET_UTC_DAY,
            Self::Month => ACCOUNT_USAGE_ROLLUP_BUCKET_MONTH,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AccountUsageRollupRecord {
    pub(crate) user_id: String,
    pub(crate) bucket_start: i64,
    pub(crate) value: i64,
}

type RequestRollupRow = (String, i64, i64, i64, i64, i64);

struct FoldedRequestRollupRecords {
    request_records: Vec<AccountUsageRollupRecord>,
    primary_success_records: Vec<AccountUsageRollupRecord>,
    secondary_success_records: Vec<AccountUsageRollupRecord>,
    request_day_records: Vec<AccountUsageRollupRecord>,
    primary_success_day_records: Vec<AccountUsageRollupRecord>,
    secondary_success_day_records: Vec<AccountUsageRollupRecord>,
}

fn sort_account_usage_rollup_records(records: &mut [AccountUsageRollupRecord]) {
    records.sort_by(|left, right| {
        left.user_id
            .cmp(&right.user_id)
            .then_with(|| left.bucket_start.cmp(&right.bucket_start))
    });
}

fn collect_account_usage_rollup_records(
    rollups: HashMap<(String, i64), i64>,
) -> Vec<AccountUsageRollupRecord> {
    let mut records = rollups
        .into_iter()
        .map(
            |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                user_id,
                bucket_start,
                value,
            },
        )
        .collect::<Vec<_>>();
    sort_account_usage_rollup_records(&mut records);
    records
}

fn fold_request_rollup_rows(
    request_rows: Vec<RequestRollupRow>,
    request_backfill_start: i64,
    request_day_backfill_start: i64,
) -> FoldedRequestRollupRecords {
    let mut request_rollups: HashMap<(String, i64), i64> = HashMap::new();
    let mut primary_success_rollups: HashMap<(String, i64), i64> = HashMap::new();
    let mut secondary_success_rollups: HashMap<(String, i64), i64> = HashMap::new();
    let mut request_day_rollups: HashMap<(String, i64), i64> = HashMap::new();
    let mut primary_success_day_rollups: HashMap<(String, i64), i64> = HashMap::new();
    let mut secondary_success_day_rollups: HashMap<(String, i64), i64> = HashMap::new();

    for (user_id, bucket_start, day_bucket_start, value, primary_success, secondary_success) in
        request_rows
    {
        if bucket_start >= request_backfill_start {
            *request_rollups
                .entry((user_id.clone(), bucket_start))
                .or_default() += value;
        }
        if day_bucket_start >= request_day_backfill_start {
            *request_day_rollups
                .entry((user_id.clone(), day_bucket_start))
                .or_default() += value;
            if primary_success > 0 {
                *primary_success_day_rollups
                    .entry((user_id.clone(), day_bucket_start))
                    .or_default() += primary_success;
            }
            if secondary_success > 0 {
                *secondary_success_day_rollups
                    .entry((user_id.clone(), day_bucket_start))
                    .or_default() += secondary_success;
            }
        }
        if primary_success > 0 && bucket_start >= request_backfill_start {
            *primary_success_rollups
                .entry((user_id.clone(), bucket_start))
                .or_default() += primary_success;
        }
        if secondary_success > 0 && bucket_start >= request_backfill_start {
            *secondary_success_rollups
                .entry((user_id, bucket_start))
                .or_default() += secondary_success;
        }
    }

    FoldedRequestRollupRecords {
        request_records: collect_account_usage_rollup_records(request_rollups),
        primary_success_records: collect_account_usage_rollup_records(primary_success_rollups),
        secondary_success_records: collect_account_usage_rollup_records(secondary_success_rollups),
        request_day_records: collect_account_usage_rollup_records(request_day_rollups),
        primary_success_day_records: collect_account_usage_rollup_records(
            primary_success_day_rollups,
        ),
        secondary_success_day_records: collect_account_usage_rollup_records(
            secondary_success_day_rollups,
        ),
    }
}

async fn upsert_account_usage_rollup_executor<'e, E>(
    executor: E,
    user_id: &str,
    metric_kind: AccountUsageRollupMetricKind,
    bucket_kind: AccountUsageRollupBucketKind,
    bucket_start: i64,
    delta: i64,
    updated_at: i64,
) -> Result<(), ProxyError>
where
    E: Executor<'e, Database = Sqlite>,
{
    if delta <= 0 {
        return Ok(());
    }

    sqlx::query(
        r#"
        INSERT INTO account_usage_rollup_buckets (
            user_id,
            metric_kind,
            bucket_kind,
            bucket_start,
            value,
            updated_at
        )
        VALUES (?, ?, ?, ?, ?, ?)
        ON CONFLICT(user_id, metric_kind, bucket_kind, bucket_start)
        DO UPDATE SET
            value = account_usage_rollup_buckets.value + excluded.value,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(user_id)
    .bind(metric_kind.as_str())
    .bind(bucket_kind.as_str())
    .bind(bucket_start)
    .bind(delta)
    .bind(updated_at)
    .execute(executor)
    .await?;

    Ok(())
}

async fn upsert_account_usage_rollup_executor_pg<'e, E>(
    executor: E,
    user_id: &str,
    metric_kind: AccountUsageRollupMetricKind,
    bucket_kind: AccountUsageRollupBucketKind,
    bucket_start: i64,
    delta: i64,
    updated_at: i64,
) -> Result<(), ProxyError>
where
    E: Executor<'e, Database = sqlx::Postgres>,
{
    if delta <= 0 {
        return Ok(());
    }

    sqlx::query(
        r#"
        INSERT INTO core.account_usage_rollup_buckets (
            user_id,
            metric_kind,
            bucket_kind,
            bucket_start,
            value,
            updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
        DO UPDATE SET
            value = account_usage_rollup_buckets.value + excluded.value,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(user_id)
    .bind(metric_kind.as_str())
    .bind(bucket_kind.as_str())
    .bind(bucket_start)
    .bind(delta)
    .bind(updated_at)
    .execute(executor)
    .await?;

    Ok(())
}

async fn replace_account_usage_rollup_records(
    tx: &mut Transaction<'_, Sqlite>,
    metric_kind: AccountUsageRollupMetricKind,
    bucket_kind: AccountUsageRollupBucketKind,
    records: &[AccountUsageRollupRecord],
    updated_at: i64,
) -> Result<(), ProxyError> {
    if records.is_empty() {
        return Ok(());
    }

    for chunk in records.chunks(ACCOUNT_USAGE_ROLLUP_INSERT_CHUNK_SIZE) {
        let mut query = QueryBuilder::<Sqlite>::new(
            "INSERT INTO account_usage_rollup_buckets (user_id, metric_kind, bucket_kind, bucket_start, value, updated_at) ",
        );
        query.push_values(chunk, |mut row, record| {
            row.push_bind(&record.user_id)
                .push_bind(metric_kind.as_str())
                .push_bind(bucket_kind.as_str())
                .push_bind(record.bucket_start)
                .push_bind(record.value)
                .push_bind(updated_at);
        });
        query.push(
            " ON CONFLICT(user_id, metric_kind, bucket_kind, bucket_start) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        );
        query.build().execute(&mut **tx).await?;
    }

    Ok(())
}

async fn replace_account_usage_rollup_records_pg(
    tx: &mut Transaction<'_, sqlx::Postgres>,
    metric_kind: AccountUsageRollupMetricKind,
    bucket_kind: AccountUsageRollupBucketKind,
    records: &[AccountUsageRollupRecord],
    updated_at: i64,
) -> Result<(), ProxyError> {
    if records.is_empty() {
        return Ok(());
    }

    for chunk in records.chunks(ACCOUNT_USAGE_ROLLUP_INSERT_CHUNK_SIZE) {
        let mut query = QueryBuilder::<sqlx::Postgres>::new(
            "INSERT INTO core.account_usage_rollup_buckets (user_id, metric_kind, bucket_kind, bucket_start, value, updated_at) ",
        );
        query.push_values(chunk, |mut row, record| {
            row.push_bind(&record.user_id)
                .push_bind(metric_kind.as_str())
                .push_bind(bucket_kind.as_str())
                .push_bind(record.bucket_start)
                .push_bind(record.value)
                .push_bind(updated_at);
        });
        query.push(
            " ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        );
        query.build().execute(&mut **tx).await?;
    }

    Ok(())
}

impl KeyStore {
    async fn request_day_rebuild_source_start(
        &self,
        request_day_backfill_start: i64,
    ) -> Result<Option<i64>, ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .request_day_rebuild_source_start_pg(request_day_backfill_start)
                .await;
        }
        let oldest_request_created_at = sqlx::query_scalar::<_, Option<i64>>(
            r#"
            SELECT MIN(created_at)
            FROM auth_token_logs
            WHERE created_at >= ?
            "#,
        )
        .bind(request_day_backfill_start)
        .fetch_one(self.sqlite_pool()?)
        .await?;

        Ok(oldest_request_created_at
            .map(local_day_bucket_start_utc_ts)
            .map(|value| value.max(request_day_backfill_start)))
    }

    async fn request_day_rebuild_source_start_pg(
        &self,
        request_day_backfill_start: i64,
    ) -> Result<Option<i64>, ProxyError> {
        let oldest_request_created_at = sqlx::query_scalar::<_, Option<i64>>(
            r#"
            SELECT MIN(created_at)
            FROM core.auth_token_logs
            WHERE created_at >= $1
            "#,
        )
        .bind(request_day_backfill_start)
        .fetch_one(self.pg()?)
        .await?;

        Ok(oldest_request_created_at
            .map(local_day_bucket_start_utc_ts)
            .map(|value| value.max(request_day_backfill_start)))
    }

    pub(crate) async fn account_usage_rollup_request_day_rebuild_needed(
        &self,
    ) -> Result<bool, ProxyError> {
        let now_ts = self.backend_time.now_ts();
        let request_day_backfill_start = local_day_bucket_start_utc_ts(
            now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_BACKFILL_SECS),
        );
        let request_day_source_start = self
            .request_day_rebuild_source_start(request_day_backfill_start)
            .await?;
        let existing_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_COVERAGE_START)
            .await?;
        Ok(match (existing_coverage, request_day_source_start) {
            (None, _) => true,
            (Some(existing_coverage), Some(request_day_source_start)) => {
                existing_coverage > request_day_source_start
            }
            (Some(_), None) => false,
        })
    }

    fn request_local_day_bucket_start_sql(created_at_sql: &str) -> String {
        format!(
            "CAST(strftime('%s', date({created_at_sql}, 'unixepoch', 'localtime'), 'utc') AS INTEGER)"
        )
    }

    pub(crate) async fn record_account_business_credit_rollups(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        user_id: &str,
        created_at: i64,
        credits: i64,
    ) -> Result<(), ProxyError> {
        if credits <= 0 {
            return Ok(());
        }

        let five_minute_bucket = created_at - created_at.rem_euclid(SECS_PER_FIVE_MINUTES);
        let hour_bucket = created_at - created_at.rem_euclid(SECS_PER_HOUR);
        let day_bucket = local_day_bucket_start_utc_ts(created_at);
        let utc_day_bucket = utc_day_bucket_start_utc_ts(created_at);
        let month_bucket = Utc
            .timestamp_opt(created_at, 0)
            .single()
            .map(start_of_month)
            .unwrap_or_else(|| start_of_month(self.backend_time.now_utc()))
            .timestamp();

        for (bucket_kind, bucket_start) in [
            (AccountUsageRollupBucketKind::FiveMinute, five_minute_bucket),
            (AccountUsageRollupBucketKind::Hour, hour_bucket),
            (AccountUsageRollupBucketKind::Day, day_bucket),
            (AccountUsageRollupBucketKind::UtcDay, utc_day_bucket),
            (AccountUsageRollupBucketKind::Month, month_bucket),
        ] {
            upsert_account_usage_rollup_executor(
                &mut **tx,
                user_id,
                AccountUsageRollupMetricKind::BusinessCredits,
                bucket_kind,
                bucket_start,
                credits,
                created_at,
            )
            .await?;
        }

        Ok(())
    }

    pub(crate) async fn fetch_account_usage_rollup_values(
        &self,
        user_id: &str,
        metric_kind: AccountUsageRollupMetricKind,
        bucket_kind: AccountUsageRollupBucketKind,
        bucket_start_at_least: i64,
        bucket_start_before: i64,
    ) -> Result<HashMap<i64, i64>, ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .fetch_account_usage_rollup_values_pg(
                    user_id,
                    metric_kind,
                    bucket_kind,
                    bucket_start_at_least,
                    bucket_start_before,
                )
                .await;
        }
        let rows = sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT bucket_start, value
            FROM account_usage_rollup_buckets
            WHERE user_id = ?
              AND metric_kind = ?
              AND bucket_kind = ?
              AND bucket_start >= ?
              AND bucket_start < ?
            ORDER BY bucket_start ASC
            "#,
        )
        .bind(user_id)
        .bind(metric_kind.as_str())
        .bind(bucket_kind.as_str())
        .bind(bucket_start_at_least)
        .bind(bucket_start_before)
        .fetch_all(self.sqlite_pool()?)
        .await?;

        Ok(rows.into_iter().collect())
    }

    pub(crate) async fn fetch_account_usage_rollup_values_pg(
        &self,
        user_id: &str,
        metric_kind: AccountUsageRollupMetricKind,
        bucket_kind: AccountUsageRollupBucketKind,
        bucket_start_at_least: i64,
        bucket_start_before: i64,
    ) -> Result<HashMap<i64, i64>, ProxyError> {
        let rows = sqlx::query_as::<_, (i64, i64)>(
            r#"
            SELECT bucket_start, value
            FROM core.account_usage_rollup_buckets
            WHERE user_id = $1
              AND metric_kind = $2
              AND bucket_kind = $3
              AND bucket_start >= $4
              AND bucket_start < $5
            ORDER BY bucket_start ASC
            "#,
        )
        .bind(user_id)
        .bind(metric_kind.as_str())
        .bind(bucket_kind.as_str())
        .bind(bucket_start_at_least)
        .bind(bucket_start_before)
        .fetch_all(self.pg()?)
        .await?;

        Ok(rows.into_iter().collect())
    }

    pub(crate) async fn delete_old_account_usage_rollup_buckets(
        &self,
        metric_kind: AccountUsageRollupMetricKind,
        bucket_kind: AccountUsageRollupBucketKind,
        threshold: i64,
    ) -> Result<(), ProxyError> {
        if self.pg_pool.is_some() {
            return self
                .delete_old_account_usage_rollup_buckets_pg(metric_kind, bucket_kind, threshold)
                .await;
        }
        sqlx::query(
            r#"
            DELETE FROM account_usage_rollup_buckets
            WHERE metric_kind = ?
              AND bucket_kind = ?
              AND bucket_start < ?
            "#,
        )
        .bind(metric_kind.as_str())
        .bind(bucket_kind.as_str())
        .bind(threshold)
        .execute(self.sqlite_pool()?)
        .await?;
        Ok(())
    }

    pub(crate) async fn delete_old_account_usage_rollup_buckets_pg(
        &self,
        metric_kind: AccountUsageRollupMetricKind,
        bucket_kind: AccountUsageRollupBucketKind,
        threshold: i64,
    ) -> Result<(), ProxyError> {
        sqlx::query(
            r#"
            DELETE FROM core.account_usage_rollup_buckets
            WHERE metric_kind = $1
              AND bucket_kind = $2
              AND bucket_start < $3
            "#,
        )
        .bind(metric_kind.as_str())
        .bind(bucket_kind.as_str())
        .bind(threshold)
        .execute(self.pg()?)
        .await?;
        Ok(())
    }

    pub(crate) async fn rebuild_account_usage_rollup_buckets_v1(&self) -> Result<(), ProxyError> {
        if self.pg_pool.is_some() {
            return self.rebuild_account_usage_rollup_buckets_v1_pg().await;
        }
        let now = self.backend_time.now_utc();
        let now_ts = now.timestamp();
        let request_backfill_start =
            now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_REQUEST_BACKFILL_SECS);
        let request_day_backfill_start = local_day_bucket_start_utc_ts(
            now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_BACKFILL_SECS),
        );
        let request_day_source_start = self
            .request_day_rebuild_source_start(request_day_backfill_start)
            .await?;
        let request_day_query_start =
            request_day_source_start.unwrap_or(request_day_backfill_start);
        let business_backfill_start =
            now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_BUSINESS_BACKFILL_SECS);
        let monthly_coverage_start = shift_month_start_utc_ts(
            start_of_month(now).timestamp(),
            -(ACCOUNT_USAGE_ROLLUP_MONTH_CHART_MONTHS - 1),
        );

        let existing_request_day_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_COVERAGE_START)
            .await?;
        let existing_quota1h_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA1H_COVERAGE_START)
            .await?;
        let existing_quota24h_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA24H_COVERAGE_START)
            .await?;
        let existing_quota_month_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA_MONTH_COVERAGE_START)
            .await?;

        let request_body_expr = if self.table_exists("request_logs").await?
            && self
                .table_column_exists("request_logs", "request_body")
                .await?
        {
            "rl.request_body"
        } else {
            "NULL"
        };
        let request_value_bucket_sql = request_value_bucket_for_stored_request_log_sql(
            "l.request_kind_key",
            request_body_expr,
            "l.counts_business_quota",
            crate::analysis::SqlDialect::Sqlite,
        );
        let request_day_bucket_sql = Self::request_local_day_bucket_start_sql("l.created_at");
        let request_rows = sqlx::query_as::<_, (String, i64, i64, i64, i64, i64)>(&format!(
            r#"
            SELECT
                COALESCE(
                    l.request_user_id,
                    CASE
                        WHEN l.billing_subject LIKE 'account:%' THEN SUBSTR(l.billing_subject, 9)
                        ELSE NULL
                    END,
                    b.user_id
                ) AS user_id,
                (l.created_at / ?) * ? AS bucket_start,
                {request_day_bucket_sql} AS day_bucket_start,
                COUNT(*) AS total,
                SUM(
                    CASE
                        WHEN l.result_status = 'success' AND ({request_value_bucket_sql}) = 'valuable'
                        THEN 1
                        ELSE 0
                    END
                ) AS primary_success
                ,
                SUM(
                    CASE
                        WHEN l.result_status = 'success' AND ({request_value_bucket_sql}) = 'other'
                        THEN 1
                        ELSE 0
                    END
                ) AS secondary_success
            FROM auth_token_logs l
            LEFT JOIN user_token_bindings b ON b.token_id = l.token_id
            LEFT JOIN request_logs rl ON rl.id = l.request_log_id
            WHERE l.created_at >= ?
              AND COALESCE(
                    l.request_user_id,
                    CASE
                        WHEN l.billing_subject LIKE 'account:%' THEN SUBSTR(l.billing_subject, 9)
                        ELSE NULL
                    END,
                    b.user_id
                ) IS NOT NULL
            GROUP BY user_id, bucket_start, day_bucket_start
            ORDER BY user_id ASC, bucket_start ASC, day_bucket_start ASC
            "#,
        ))
        .bind(SECS_PER_FIVE_MINUTES)
        .bind(SECS_PER_FIVE_MINUTES)
        .bind(request_day_query_start)
        .fetch_all(self.sqlite_pool()?)
        .await?;
        let FoldedRequestRollupRecords {
            request_records,
            primary_success_records,
            secondary_success_records,
            request_day_records,
            primary_success_day_records,
            secondary_success_day_records,
        } = fold_request_rollup_rows(
            request_rows,
            request_backfill_start,
            request_day_query_start,
        );

        let business_rows = sqlx::query_as::<_, (String, i64, i64)>(
            r#"
            WITH charged_rows AS (
                SELECT
                    bl.auth_token_log_id AS source_log_id,
                    bl.billing_subject,
                    bl.created_at,
                    COALESCE(bl.business_credits, 0) AS business_credits
                FROM billing_ledger bl
                WHERE bl.billing_state = ?
                  AND COALESCE(bl.business_credits, 0) > 0
                  AND bl.billing_subject LIKE 'account:%'
                  AND bl.created_at >= ?
                UNION ALL
                SELECT
                    atl.id AS source_log_id,
                    atl.billing_subject,
                    atl.created_at,
                    COALESCE(atl.business_credits, 0) AS business_credits
                FROM auth_token_logs atl
                LEFT JOIN billing_ledger bl ON bl.auth_token_log_id = atl.id
                WHERE bl.auth_token_log_id IS NULL
                  AND atl.billing_state = ?
                  AND COALESCE(atl.business_credits, 0) > 0
                  AND atl.billing_subject LIKE 'account:%'
                  AND atl.created_at >= ?
            )
            SELECT billing_subject, created_at, business_credits
            FROM charged_rows
            ORDER BY created_at ASC, source_log_id ASC
            "#,
        )
        .bind(BILLING_STATE_CHARGED)
        .bind(monthly_coverage_start.min(business_backfill_start))
        .bind(BILLING_STATE_CHARGED)
        .bind(monthly_coverage_start.min(business_backfill_start))
        .fetch_all(self.sqlite_pool()?)
        .await?;

        let mut five_minute_rollups: HashMap<(String, i64), i64> = HashMap::new();
        let mut hourly_rollups: HashMap<(String, i64), i64> = HashMap::new();
        let mut daily_rollups: HashMap<(String, i64), i64> = HashMap::new();
        let mut utc_daily_rollups: HashMap<(String, i64), i64> = HashMap::new();
        let mut monthly_rollups: HashMap<(String, i64), i64> = HashMap::new();

        for (billing_subject, created_at, credits) in business_rows {
            let Some(user_id) = billing_subject.strip_prefix("account:") else {
                continue;
            };
            if credits <= 0 {
                continue;
            }
            let user_id = user_id.to_string();
            if created_at >= business_backfill_start {
                let five_minute_bucket = created_at - created_at.rem_euclid(SECS_PER_FIVE_MINUTES);
                *five_minute_rollups
                    .entry((user_id.clone(), five_minute_bucket))
                    .or_default() += credits;

                let hour_bucket = created_at - created_at.rem_euclid(SECS_PER_HOUR);
                *hourly_rollups
                    .entry((user_id.clone(), hour_bucket))
                    .or_default() += credits;

                let day_bucket = local_day_bucket_start_utc_ts(created_at);
                *daily_rollups
                    .entry((user_id.clone(), day_bucket))
                    .or_default() += credits;

                let utc_day_bucket = utc_day_bucket_start_utc_ts(created_at);
                *utc_daily_rollups
                    .entry((user_id.clone(), utc_day_bucket))
                    .or_default() += credits;
            }

            if created_at >= monthly_coverage_start {
                let month_bucket = Utc
                    .timestamp_opt(created_at, 0)
                    .single()
                    .map(start_of_month)
                    .unwrap_or_else(|| start_of_month(self.backend_time.now_utc()))
                    .timestamp();
                *monthly_rollups.entry((user_id, month_bucket)).or_default() += credits;
            }
        }

        let mut five_minute_records: Vec<AccountUsageRollupRecord> = five_minute_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        five_minute_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut hourly_records: Vec<AccountUsageRollupRecord> = hourly_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        hourly_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut daily_records: Vec<AccountUsageRollupRecord> = daily_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        daily_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut utc_daily_records: Vec<AccountUsageRollupRecord> = utc_daily_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        utc_daily_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut monthly_records: Vec<AccountUsageRollupRecord> = monthly_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        monthly_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut tx = self.sqlite_pool()?.begin().await?;

        sqlx::query(
            r#"
            DELETE FROM account_usage_rollup_buckets
            WHERE metric_kind = ?
              AND bucket_kind = ?
              AND bucket_start >= ?
            "#,
        )
        .bind(AccountUsageRollupMetricKind::RequestCount.as_str())
        .bind(AccountUsageRollupBucketKind::FiveMinute.as_str())
        .bind(request_backfill_start)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            DELETE FROM account_usage_rollup_buckets
            WHERE metric_kind = ?
              AND bucket_kind = ?
              AND bucket_start >= ?
            "#,
        )
        .bind(AccountUsageRollupMetricKind::PrimarySuccess.as_str())
        .bind(AccountUsageRollupBucketKind::FiveMinute.as_str())
        .bind(request_backfill_start)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            DELETE FROM account_usage_rollup_buckets
            WHERE metric_kind = ?
              AND bucket_kind = ?
              AND bucket_start >= ?
            "#,
        )
        .bind(AccountUsageRollupMetricKind::SecondarySuccess.as_str())
        .bind(AccountUsageRollupBucketKind::FiveMinute.as_str())
        .bind(request_backfill_start)
        .execute(&mut *tx)
        .await?;
        if let Some(request_day_delete_start) = request_day_source_start {
            for metric_kind in [
                AccountUsageRollupMetricKind::RequestCount,
                AccountUsageRollupMetricKind::PrimarySuccess,
                AccountUsageRollupMetricKind::SecondarySuccess,
            ] {
                sqlx::query(
                    r#"
                    DELETE FROM account_usage_rollup_buckets
                    WHERE metric_kind = ?
                      AND bucket_kind = ?
                      AND bucket_start >= ?
                    "#,
                )
                .bind(metric_kind.as_str())
                .bind(AccountUsageRollupBucketKind::Day.as_str())
                .bind(request_day_delete_start)
                .execute(&mut *tx)
                .await?;
            }
        }

        for bucket_kind in [
            AccountUsageRollupBucketKind::FiveMinute,
            AccountUsageRollupBucketKind::Hour,
            AccountUsageRollupBucketKind::Day,
            AccountUsageRollupBucketKind::UtcDay,
        ] {
            sqlx::query(
                r#"
                DELETE FROM account_usage_rollup_buckets
                WHERE metric_kind = ?
                  AND bucket_kind = ?
                  AND bucket_start >= ?
                "#,
            )
            .bind(AccountUsageRollupMetricKind::BusinessCredits.as_str())
            .bind(bucket_kind.as_str())
            .bind(business_backfill_start)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            r#"
            DELETE FROM account_usage_rollup_buckets
            WHERE metric_kind = ?
              AND bucket_kind = ?
              AND bucket_start >= ?
            "#,
        )
        .bind(AccountUsageRollupMetricKind::BusinessCredits.as_str())
        .bind(AccountUsageRollupBucketKind::Month.as_str())
        .bind(monthly_coverage_start)
        .execute(&mut *tx)
        .await?;

        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::RequestCount,
            AccountUsageRollupBucketKind::FiveMinute,
            &request_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::PrimarySuccess,
            AccountUsageRollupBucketKind::FiveMinute,
            &primary_success_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::SecondarySuccess,
            AccountUsageRollupBucketKind::FiveMinute,
            &secondary_success_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::RequestCount,
            AccountUsageRollupBucketKind::Day,
            &request_day_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::PrimarySuccess,
            AccountUsageRollupBucketKind::Day,
            &primary_success_day_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::SecondarySuccess,
            AccountUsageRollupBucketKind::Day,
            &secondary_success_day_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::FiveMinute,
            &five_minute_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::Hour,
            &hourly_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::Day,
            &daily_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::UtcDay,
            &utc_daily_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::Month,
            &monthly_records,
            now_ts,
        )
        .await?;

        let rate5m_coverage = request_backfill_start;
        let request_day_coverage = match (existing_request_day_coverage, request_day_source_start) {
            (Some(existing_request_day_coverage), Some(request_day_source_start)) => {
                existing_request_day_coverage.min(request_day_source_start)
            }
            (Some(existing_request_day_coverage), None) => existing_request_day_coverage,
            (None, Some(request_day_source_start)) => request_day_source_start,
            (None, None) => request_day_backfill_start,
        };
        let quota1h_coverage = existing_quota1h_coverage
            .map(|value| value.min(business_backfill_start))
            .unwrap_or(business_backfill_start);
        let quota24h_coverage = existing_quota24h_coverage
            .map(|value| value.min(business_backfill_start))
            .unwrap_or(business_backfill_start);
        let quota_month_coverage = existing_quota_month_coverage
            .map(|value| value.min(monthly_coverage_start))
            .unwrap_or(monthly_coverage_start);

        set_meta_i64_executor(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_RATE5M_COVERAGE_START,
            rate5m_coverage,
        )
        .await?;
        set_meta_i64_executor(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_COVERAGE_START,
            request_day_coverage,
        )
        .await?;
        set_meta_i64_executor(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA1H_COVERAGE_START,
            quota1h_coverage,
        )
        .await?;
        set_meta_i64_executor(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA24H_COVERAGE_START,
            quota24h_coverage,
        )
        .await?;
        set_meta_i64_executor(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA_MONTH_COVERAGE_START,
            quota_month_coverage,
        )
        .await?;
        set_meta_i64_executor(&mut *tx, META_KEY_ACCOUNT_USAGE_ROLLUP_V1_DONE, now_ts).await?;

        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn rebuild_account_usage_rollup_buckets_v1_pg(
        &self,
    ) -> Result<(), ProxyError> {
        let now = self.backend_time.now_utc();
        let now_ts = now.timestamp();
        let request_backfill_start =
            now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_REQUEST_BACKFILL_SECS);
        let request_day_backfill_start = local_day_bucket_start_utc_ts(
            now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_BACKFILL_SECS),
        );
        let request_day_source_start = self
            .request_day_rebuild_source_start(request_day_backfill_start)
            .await?;
        let request_day_query_start =
            request_day_source_start.unwrap_or(request_day_backfill_start);
        let business_backfill_start =
            now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_BUSINESS_BACKFILL_SECS);
        let monthly_coverage_start = shift_month_start_utc_ts(
            start_of_month(now).timestamp(),
            -(ACCOUNT_USAGE_ROLLUP_MONTH_CHART_MONTHS - 1),
        );

        let existing_request_day_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_COVERAGE_START)
            .await?;
        let existing_quota1h_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA1H_COVERAGE_START)
            .await?;
        let existing_quota24h_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA24H_COVERAGE_START)
            .await?;
        let existing_quota_month_coverage = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA_MONTH_COVERAGE_START)
            .await?;

        let request_body_expr = if self.table_exists("request_logs").await?
            && self
                .table_column_exists("request_logs", "request_body")
                .await?
        {
            "rl.request_body"
        } else {
            "NULL"
        };
        let request_value_bucket_sql = request_value_bucket_for_stored_request_log_sql(
            "l.request_kind_key",
            request_body_expr,
            "l.counts_business_quota",
            crate::analysis::SqlDialect::Postgres,
        );
        let request_day_bucket_sql = Self::request_local_day_bucket_start_sql_pg("l.created_at");
        let request_rows = sqlx::query_as::<_, (String, i64, i64, i64, i64, i64)>(&format!(
            r#"
            SELECT
                COALESCE(
                    l.request_user_id,
                    CASE
                        WHEN l.billing_subject LIKE 'account:%' THEN SUBSTR(l.billing_subject, 9)
                        ELSE NULL
                    END,
                    b.user_id
                ) AS user_id,
                (l.created_at / $1::bigint) * $2::bigint AS bucket_start,
                {request_day_bucket_sql} AS day_bucket_start,
                COUNT(*) AS total,
                SUM(
                    CASE
                        WHEN l.result_status = 'success' AND ({request_value_bucket_sql}) = 'valuable'
                        THEN 1
                        ELSE 0
                    END
                ) AS primary_success
                ,
                SUM(
                    CASE
                        WHEN l.result_status = 'success' AND ({request_value_bucket_sql}) = 'other'
                        THEN 1
                        ELSE 0
                    END
                ) AS secondary_success
            FROM core.auth_token_logs l
            LEFT JOIN core.user_token_bindings b ON b.token_id = l.token_id
            LEFT JOIN observability.request_logs rl ON rl.id = l.request_log_id
            WHERE l.created_at >= $3
              AND COALESCE(
                    l.request_user_id,
                    CASE
                        WHEN l.billing_subject LIKE 'account:%' THEN SUBSTR(l.billing_subject, 9)
                        ELSE NULL
                    END,
                    b.user_id
                ) IS NOT NULL
            GROUP BY user_id, bucket_start, day_bucket_start
            ORDER BY user_id ASC, bucket_start ASC, day_bucket_start ASC
            "#,
        ))
        .bind(SECS_PER_FIVE_MINUTES)
        .bind(SECS_PER_FIVE_MINUTES)
        .bind(request_day_query_start)
        .fetch_all(self.pg()?)
        .await?;
        let FoldedRequestRollupRecords {
            request_records,
            primary_success_records,
            secondary_success_records,
            request_day_records,
            primary_success_day_records,
            secondary_success_day_records,
        } = fold_request_rollup_rows(
            request_rows,
            request_backfill_start,
            request_day_query_start,
        );

        let business_rows = sqlx::query_as::<_, (String, i64, i64)>(
            r#"
            WITH charged_rows AS (
                SELECT
                    bl.auth_token_log_id AS source_log_id,
                    bl.billing_subject,
                    bl.created_at,
                    COALESCE(bl.business_credits, 0) AS business_credits
                FROM core.billing_ledger bl
                WHERE bl.billing_state = $1
                  AND COALESCE(bl.business_credits, 0) > 0
                  AND bl.billing_subject LIKE 'account:%'
                  AND bl.created_at >= $2
                UNION ALL
                SELECT
                    atl.id AS source_log_id,
                    atl.billing_subject,
                    atl.created_at,
                    COALESCE(atl.business_credits, 0) AS business_credits
                FROM core.auth_token_logs atl
                LEFT JOIN core.billing_ledger bl ON bl.auth_token_log_id = atl.id
                WHERE bl.auth_token_log_id IS NULL
                  AND atl.billing_state = $3
                  AND COALESCE(atl.business_credits, 0) > 0
                  AND atl.billing_subject LIKE 'account:%'
                  AND atl.created_at >= $4
            )
            SELECT billing_subject, created_at, business_credits
            FROM charged_rows
            ORDER BY created_at ASC, source_log_id ASC
            "#,
        )
        .bind(BILLING_STATE_CHARGED)
        .bind(monthly_coverage_start.min(business_backfill_start))
        .bind(BILLING_STATE_CHARGED)
        .bind(monthly_coverage_start.min(business_backfill_start))
        .fetch_all(self.pg()?)
        .await?;

        let mut five_minute_rollups: HashMap<(String, i64), i64> = HashMap::new();
        let mut hourly_rollups: HashMap<(String, i64), i64> = HashMap::new();
        let mut daily_rollups: HashMap<(String, i64), i64> = HashMap::new();
        let mut utc_daily_rollups: HashMap<(String, i64), i64> = HashMap::new();
        let mut monthly_rollups: HashMap<(String, i64), i64> = HashMap::new();

        for (billing_subject, created_at, credits) in business_rows {
            let Some(user_id) = billing_subject.strip_prefix("account:") else {
                continue;
            };
            if credits <= 0 {
                continue;
            }
            let user_id = user_id.to_string();
            if created_at >= business_backfill_start {
                let five_minute_bucket = created_at - created_at.rem_euclid(SECS_PER_FIVE_MINUTES);
                *five_minute_rollups
                    .entry((user_id.clone(), five_minute_bucket))
                    .or_default() += credits;

                let hour_bucket = created_at - created_at.rem_euclid(SECS_PER_HOUR);
                *hourly_rollups
                    .entry((user_id.clone(), hour_bucket))
                    .or_default() += credits;

                let day_bucket = local_day_bucket_start_utc_ts(created_at);
                *daily_rollups
                    .entry((user_id.clone(), day_bucket))
                    .or_default() += credits;

                let utc_day_bucket = utc_day_bucket_start_utc_ts(created_at);
                *utc_daily_rollups
                    .entry((user_id.clone(), utc_day_bucket))
                    .or_default() += credits;
            }

            if created_at >= monthly_coverage_start {
                let month_bucket = Utc
                    .timestamp_opt(created_at, 0)
                    .single()
                    .map(start_of_month)
                    .unwrap_or_else(|| start_of_month(self.backend_time.now_utc()))
                    .timestamp();
                *monthly_rollups.entry((user_id, month_bucket)).or_default() += credits;
            }
        }

        let mut five_minute_records: Vec<AccountUsageRollupRecord> = five_minute_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        five_minute_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut hourly_records: Vec<AccountUsageRollupRecord> = hourly_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        hourly_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut daily_records: Vec<AccountUsageRollupRecord> = daily_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        daily_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut utc_daily_records: Vec<AccountUsageRollupRecord> = utc_daily_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        utc_daily_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut monthly_records: Vec<AccountUsageRollupRecord> = monthly_rollups
            .into_iter()
            .map(
                |((user_id, bucket_start), value)| AccountUsageRollupRecord {
                    user_id,
                    bucket_start,
                    value,
                },
            )
            .collect();
        monthly_records.sort_by(|left, right| {
            left.user_id
                .cmp(&right.user_id)
                .then_with(|| left.bucket_start.cmp(&right.bucket_start))
        });

        let mut tx = self.pg()?.begin().await?;

        sqlx::query(
            r#"
            DELETE FROM core.account_usage_rollup_buckets
            WHERE metric_kind = $1
              AND bucket_kind = $2
              AND bucket_start >= $3
            "#,
        )
        .bind(AccountUsageRollupMetricKind::RequestCount.as_str())
        .bind(AccountUsageRollupBucketKind::FiveMinute.as_str())
        .bind(request_backfill_start)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            DELETE FROM core.account_usage_rollup_buckets
            WHERE metric_kind = $1
              AND bucket_kind = $2
              AND bucket_start >= $3
            "#,
        )
        .bind(AccountUsageRollupMetricKind::PrimarySuccess.as_str())
        .bind(AccountUsageRollupBucketKind::FiveMinute.as_str())
        .bind(request_backfill_start)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            DELETE FROM core.account_usage_rollup_buckets
            WHERE metric_kind = $1
              AND bucket_kind = $2
              AND bucket_start >= $3
            "#,
        )
        .bind(AccountUsageRollupMetricKind::SecondarySuccess.as_str())
        .bind(AccountUsageRollupBucketKind::FiveMinute.as_str())
        .bind(request_backfill_start)
        .execute(&mut *tx)
        .await?;
        if let Some(request_day_delete_start) = request_day_source_start {
            for metric_kind in [
                AccountUsageRollupMetricKind::RequestCount,
                AccountUsageRollupMetricKind::PrimarySuccess,
                AccountUsageRollupMetricKind::SecondarySuccess,
            ] {
                sqlx::query(
                    r#"
                    DELETE FROM core.account_usage_rollup_buckets
                    WHERE metric_kind = $1
                      AND bucket_kind = $2
                      AND bucket_start >= $3
                    "#,
                )
                .bind(metric_kind.as_str())
                .bind(AccountUsageRollupBucketKind::Day.as_str())
                .bind(request_day_delete_start)
                .execute(&mut *tx)
                .await?;
            }
        }

        for bucket_kind in [
            AccountUsageRollupBucketKind::FiveMinute,
            AccountUsageRollupBucketKind::Hour,
            AccountUsageRollupBucketKind::Day,
            AccountUsageRollupBucketKind::UtcDay,
        ] {
            sqlx::query(
                r#"
                DELETE FROM core.account_usage_rollup_buckets
                WHERE metric_kind = $1
                  AND bucket_kind = $2
                  AND bucket_start >= $3
                "#,
            )
            .bind(AccountUsageRollupMetricKind::BusinessCredits.as_str())
            .bind(bucket_kind.as_str())
            .bind(business_backfill_start)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            r#"
            DELETE FROM core.account_usage_rollup_buckets
            WHERE metric_kind = $1
              AND bucket_kind = $2
              AND bucket_start >= $3
            "#,
        )
        .bind(AccountUsageRollupMetricKind::BusinessCredits.as_str())
        .bind(AccountUsageRollupBucketKind::Month.as_str())
        .bind(monthly_coverage_start)
        .execute(&mut *tx)
        .await?;

        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::RequestCount,
            AccountUsageRollupBucketKind::FiveMinute,
            &request_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::PrimarySuccess,
            AccountUsageRollupBucketKind::FiveMinute,
            &primary_success_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::SecondarySuccess,
            AccountUsageRollupBucketKind::FiveMinute,
            &secondary_success_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::RequestCount,
            AccountUsageRollupBucketKind::Day,
            &request_day_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::PrimarySuccess,
            AccountUsageRollupBucketKind::Day,
            &primary_success_day_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::SecondarySuccess,
            AccountUsageRollupBucketKind::Day,
            &secondary_success_day_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::FiveMinute,
            &five_minute_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::Hour,
            &hourly_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::Day,
            &daily_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::UtcDay,
            &utc_daily_records,
            now_ts,
        )
        .await?;
        replace_account_usage_rollup_records_pg(
            &mut tx,
            AccountUsageRollupMetricKind::BusinessCredits,
            AccountUsageRollupBucketKind::Month,
            &monthly_records,
            now_ts,
        )
        .await?;

        let rate5m_coverage = request_backfill_start;
        let request_day_coverage = match (existing_request_day_coverage, request_day_source_start) {
            (Some(existing_request_day_coverage), Some(request_day_source_start)) => {
                existing_request_day_coverage.min(request_day_source_start)
            }
            (Some(existing_request_day_coverage), None) => existing_request_day_coverage,
            (None, Some(request_day_source_start)) => request_day_source_start,
            (None, None) => request_day_backfill_start,
        };
        let quota1h_coverage = existing_quota1h_coverage
            .map(|value| value.min(business_backfill_start))
            .unwrap_or(business_backfill_start);
        let quota24h_coverage = existing_quota24h_coverage
            .map(|value| value.min(business_backfill_start))
            .unwrap_or(business_backfill_start);
        let quota_month_coverage = existing_quota_month_coverage
            .map(|value| value.min(monthly_coverage_start))
            .unwrap_or(monthly_coverage_start);

        set_meta_i64_executor_pg(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_RATE5M_COVERAGE_START,
            rate5m_coverage,
        )
        .await?;
        set_meta_i64_executor_pg(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_COVERAGE_START,
            request_day_coverage,
        )
        .await?;
        set_meta_i64_executor_pg(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA1H_COVERAGE_START,
            quota1h_coverage,
        )
        .await?;
        set_meta_i64_executor_pg(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA24H_COVERAGE_START,
            quota24h_coverage,
        )
        .await?;
        set_meta_i64_executor_pg(
            &mut *tx,
            META_KEY_ACCOUNT_USAGE_ROLLUP_QUOTA_MONTH_COVERAGE_START,
            quota_month_coverage,
        )
        .await?;
        set_meta_i64_executor_pg(&mut *tx, META_KEY_ACCOUNT_USAGE_ROLLUP_V1_DONE, now_ts).await?;

        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn record_account_business_credit_rollups_pg(
        &self,
        tx: &mut Transaction<'_, sqlx::Postgres>,
        user_id: &str,
        created_at: i64,
        credits: i64,
    ) -> Result<(), ProxyError> {
        if credits <= 0 {
            return Ok(());
        }

        let five_minute_bucket = created_at - created_at.rem_euclid(SECS_PER_FIVE_MINUTES);
        let hour_bucket = created_at - created_at.rem_euclid(SECS_PER_HOUR);
        let day_bucket = local_day_bucket_start_utc_ts(created_at);
        let utc_day_bucket = utc_day_bucket_start_utc_ts(created_at);
        let month_bucket = Utc
            .timestamp_opt(created_at, 0)
            .single()
            .map(start_of_month)
            .unwrap_or_else(|| start_of_month(self.backend_time.now_utc()))
            .timestamp();

        for (bucket_kind, bucket_start) in [
            (AccountUsageRollupBucketKind::FiveMinute, five_minute_bucket),
            (AccountUsageRollupBucketKind::Hour, hour_bucket),
            (AccountUsageRollupBucketKind::Day, day_bucket),
            (AccountUsageRollupBucketKind::UtcDay, utc_day_bucket),
            (AccountUsageRollupBucketKind::Month, month_bucket),
        ] {
            upsert_account_usage_rollup_executor_pg(
                &mut **tx,
                user_id,
                AccountUsageRollupMetricKind::BusinessCredits,
                bucket_kind,
                bucket_start,
                credits,
                created_at,
            )
            .await?;
        }

        Ok(())
    }

    /// Local-day bucket start in epoch seconds, computed by PostgreSQL from the session
    /// `TimeZone`, which the deployment pins to the backend's local zone.
    fn request_local_day_bucket_start_sql_pg(created_at_sql: &str) -> String {
        format!(
            "CAST(EXTRACT(EPOCH FROM (date_trunc('day', to_timestamp({created_at_sql}) \
             AT TIME ZONE current_setting('TimeZone')) \
             AT TIME ZONE current_setting('TimeZone'))) AS bigint)"
        )
    }
}

/// PostgreSQL twin of `set_meta_i64_executor`; the SQLite version stays in `models.rs` for
/// the still-SQLite serving path. Both write the same row shape.
async fn set_meta_i64_executor_pg<'e, E>(
    executor: E,
    key: &str,
    value: i64,
) -> Result<(), ProxyError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(
        r#"
        INSERT INTO core.meta (key, value)
        VALUES ($1, $2)
        ON CONFLICT (key) DO UPDATE SET value = excluded.value
        "#,
    )
    .bind(key)
    .bind(value.to_string())
    .execute(executor)
    .await?;
    Ok(())
}
