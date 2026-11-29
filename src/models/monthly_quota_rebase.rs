use super::*;

pub(crate) async fn rebase_current_month_business_quota_with_pool<F>(
    pool: &sqlx::PgPool,
    now: F,
    meta_key: &str,
    update_meta: bool,
) -> Result<MonthlyQuotaRebaseReport, ProxyError>
where
    F: FnOnce() -> chrono::DateTime<Utc>,
{
    let now = now();
    let windows = monthly_quota_rebase_windows(now);
    let mut tx = pool.begin().await.map_err(ProxyError::Database)?;
    // Serialise rebase windows across processes; the meta row fences the marker update.
    crate::store::pg::locks::acquire_xact_lock(
        &mut tx,
        crate::store::pg::locks::LockScope::QuotaRebase {
            month_start: windows.month_window_start,
        },
    )
    .await?;
    crate::store::pg::locks::lock_row_for_update(
        &mut tx,
        crate::store::pg::locks::RowLock::MetaEntry { key: meta_key },
    )
    .await?;
    let previous_rebase_month_start = get_meta_i64_executor(&mut *tx, meta_key).await?;

    let result = rebase_current_month_business_quota_locked(
        &mut tx,
        windows,
        meta_key,
        update_meta,
        previous_rebase_month_start,
    )
    .await;

    finish_monthly_quota_rebase_transaction(tx, result).await
}

pub(crate) async fn maybe_rebase_current_month_business_quota_with_pool<F>(
    pool: &sqlx::PgPool,
    now: F,
    meta_key: &str,
    update_meta: bool,
) -> Result<Option<MonthlyQuotaRebaseReport>, ProxyError>
where
    F: FnOnce() -> chrono::DateTime<Utc>,
{
    let now = now();
    let windows = monthly_quota_rebase_windows(now);
    let previous_rebase_month_start = get_meta_i64_executor(pool, meta_key).await?;
    if previous_rebase_month_start == Some(windows.month_window_start) {
        return Ok(None);
    }

    let mut tx = pool.begin().await.map_err(ProxyError::Database)?;
    crate::store::pg::locks::acquire_xact_lock(
        &mut tx,
        crate::store::pg::locks::LockScope::QuotaRebase {
            month_start: windows.month_window_start,
        },
    )
    .await?;
    crate::store::pg::locks::lock_row_for_update(
        &mut tx,
        crate::store::pg::locks::RowLock::MetaEntry { key: meta_key },
    )
    .await?;
    // Re-read under the lock: another process may have completed this window meanwhile.
    let previous_rebase_month_start = get_meta_i64_executor(&mut *tx, meta_key).await?;
    if previous_rebase_month_start == Some(windows.month_window_start) {
        tx.commit().await.map_err(ProxyError::Database)?;
        return Ok(None);
    }

    let result = rebase_current_month_business_quota_locked(
        &mut tx,
        windows,
        meta_key,
        update_meta,
        previous_rebase_month_start,
    )
    .await;

    finish_monthly_quota_rebase_transaction(tx, result)
        .await
        .map(Some)
}

async fn rebase_current_month_business_quota_locked(
    conn: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    windows: BillingLedgerWindows,
    meta_key: &str,
    update_meta: bool,
    previous_rebase_month_start: Option<i64>,
) -> Result<MonthlyQuotaRebaseReport, ProxyError> {
    ensure_charged_subjects_are_valid(
        &mut **conn,
        windows.month_window_start,
        windows.generated_at,
    )
    .await?;

    let (current_month_charged_rows, current_month_charged_credits) =
        fetch_current_month_charged_totals(
            &mut **conn,
            windows.month_window_start,
            windows.generated_at,
        )
        .await?;
    let rebased_subjects = fetch_charged_ledger_window(
        &mut **conn,
        windows.month_window_start,
        windows.generated_at,
    )
    .await?;

    let cleared_token_rows =
        sqlx::query("UPDATE core.auth_token_quota SET month_start = $1, month_count = 0")
            .bind(windows.month_window_start)
            .execute(&mut **conn)
            .await?
            .rows_affected() as i64;
    let cleared_account_rows =
        sqlx::query("UPDATE core.account_monthly_quota SET month_start = $1, month_count = 0")
            .bind(windows.month_window_start)
            .execute(&mut **conn)
            .await?
            .rows_affected() as i64;

    let mut rebased_token_subjects = 0_usize;
    let mut rebased_account_subjects = 0_usize;
    for (billing_subject, total_credits, _row_count) in rebased_subjects.iter() {
        match QuotaSubject::from_billing_subject(billing_subject)? {
            QuotaSubject::Token(token_id) => {
                sqlx::query(
                    r#"
                    INSERT INTO core.auth_token_quota (token_id, month_start, month_count)
                    VALUES ($1, $2, $3)
                    ON CONFLICT (token_id) DO UPDATE SET
                        month_start = excluded.month_start,
                        month_count = excluded.month_count
                    "#,
                )
                .bind(&token_id)
                .bind(windows.month_window_start)
                .bind(*total_credits)
                .execute(&mut **conn)
                .await?;
                rebased_token_subjects += 1;
            }
            QuotaSubject::Account(user_id) => {
                sqlx::query(
                    r#"
                    INSERT INTO core.account_monthly_quota (user_id, month_start, month_count)
                    VALUES ($1, $2, $3)
                    ON CONFLICT (user_id) DO UPDATE SET
                        month_start = excluded.month_start,
                        month_count = excluded.month_count
                    "#,
                )
                .bind(&user_id)
                .bind(windows.month_window_start)
                .bind(*total_credits)
                .execute(&mut **conn)
                .await?;
                rebased_account_subjects += 1;
            }
        }
    }
    let meta_updated =
        update_meta && previous_rebase_month_start != Some(windows.month_window_start);
    if update_meta {
        set_meta_i64_executor(&mut **conn, meta_key, windows.month_window_start).await?;
    }

    Ok(MonthlyQuotaRebaseReport {
        current_month_start: windows.month_window_start,
        previous_rebase_month_start,
        current_month_charged_rows,
        current_month_charged_credits,
        rebased_subject_count: rebased_subjects.len(),
        rebased_token_subjects,
        rebased_account_subjects,
        cleared_token_rows,
        cleared_account_rows,
        meta_updated,
    })
}

async fn finish_monthly_quota_rebase_transaction(
    tx: sqlx::Transaction<'_, sqlx::Postgres>,
    result: Result<MonthlyQuotaRebaseReport, ProxyError>,
) -> Result<MonthlyQuotaRebaseReport, ProxyError> {
    let report = match result {
        Ok(report) => report,
        Err(err) => {
            let _ = tx.rollback().await;
            return Err(err);
        }
    };
    tx.commit().await.map_err(ProxyError::Database)?;
    Ok(report)
}

fn monthly_quota_rebase_windows(now: chrono::DateTime<Utc>) -> BillingLedgerWindows {
    let locked_now = BackendTime::system().now_utc();
    BillingLedgerWindows::from_now(if locked_now > now { locked_now } else { now })
}

// The same five statements live in `models.rs` against the retired SQLite executor. They are
// duplicated here as PostgreSQL twins rather than retyped there, because the ledger audit in
// `models.rs` still serves the SQLite path that this module no longer uses.
async fn get_meta_i64_executor<'e, E>(executor: E, key: &str) -> Result<Option<i64>, ProxyError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let value =
        sqlx::query_scalar::<_, String>("SELECT value FROM core.meta WHERE key = $1 LIMIT 1")
            .bind(key)
            .fetch_optional(executor)
            .await?;
    Ok(value.and_then(|raw| raw.parse::<i64>().ok()))
}

async fn set_meta_i64_executor<'e, E>(executor: E, key: &str, value: i64) -> Result<(), ProxyError>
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

async fn ensure_charged_subjects_are_valid<'e, E>(
    executor: E,
    window_start: i64,
    generated_at: i64,
) -> Result<(), ProxyError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let invalid_count: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(*)
        FROM core.billing_ledger
        WHERE billing_state = $1
          AND COALESCE(business_credits, 0) > 0
          AND created_at >= $2
          AND created_at <= $3
          AND (
            billing_subject IS NULL
            OR (
                billing_subject NOT LIKE 'token:%'
                AND billing_subject NOT LIKE 'account:%'
            )
          )
        "#,
    )
    .bind(BILLING_STATE_CHARGED)
    .bind(window_start)
    .bind(generated_at)
    .fetch_one(executor)
    .await?;

    if invalid_count > 0 {
        return Err(ProxyError::QuotaDataMissing {
            reason: format!(
                "found {invalid_count} charged auth_token_logs rows with invalid billing_subject between {window_start} and {generated_at}"
            ),
        });
    }

    Ok(())
}

async fn fetch_current_month_charged_totals<'e, E>(
    executor: E,
    current_month_start: i64,
    generated_at: i64,
) -> Result<(i64, i64), ProxyError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let row = sqlx::query_as::<_, (i64, i64)>(
        r#"
        SELECT
            COUNT(*) AS charged_rows,
            COALESCE(SUM(business_credits), 0)::BIGINT::bigint AS charged_credits
        FROM core.billing_ledger
        WHERE billing_state = $1
          AND COALESCE(business_credits, 0) > 0
          AND created_at >= $2
          AND created_at <= $3
        "#,
    )
    .bind(BILLING_STATE_CHARGED)
    .bind(current_month_start)
    .bind(generated_at)
    .fetch_one(executor)
    .await?;
    Ok(row)
}

async fn fetch_charged_ledger_window<'e, E>(
    executor: E,
    window_start: i64,
    generated_at: i64,
) -> Result<Vec<(String, i64, i64)>, ProxyError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_as::<_, (String, i64, i64)>(
        r#"
        SELECT
            billing_subject,
            COALESCE(SUM(business_credits), 0)::BIGINT::bigint AS total_credits,
            COUNT(*) AS charged_rows
        FROM core.billing_ledger
        WHERE billing_state = $1
          AND COALESCE(business_credits, 0) > 0
          AND created_at >= $2
          AND created_at <= $3
        GROUP BY billing_subject
        ORDER BY billing_subject ASC
        "#,
    )
    .bind(BILLING_STATE_CHARGED)
    .bind(window_start)
    .bind(generated_at)
    .fetch_all(executor)
    .await
    .map_err(ProxyError::Database)
}
