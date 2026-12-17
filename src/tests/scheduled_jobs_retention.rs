use super::*;

/// Each test gets its own job types so rows written by other tests using the shared test
/// database never enter these assertions (retention is keyed by status and time only).
fn retention_job_id(job_type: &str, suffix: &str) -> String {
    format!("{job_type}_{}_{suffix}", std::process::id())
}

async fn insert_terminal_job(
    pool: &sqlx::PgPool,
    job_type: &str,
    status: &str,
    finished_at: Option<i64>,
) {
    sqlx::query(
        r#"INSERT INTO core.scheduled_jobs
           (job_type, trigger_source, status, attempt, queued_at, available_at, started_at, finished_at)
           VALUES ($1, 'scheduler', $2, 1, $3, $3, $3, $4)"#,
    )
    .bind(job_type)
    .bind(status)
    .bind(finished_at.unwrap_or_else(proxy_now))
    .bind(finished_at)
    .execute(pool)
    .await
    .expect("insert scheduled job");
}

fn proxy_now() -> i64 {
    Utc::now().timestamp()
}

async fn retention_proxy(prefix: &str) -> Option<TavilyProxy> {
    open_migrated_pg_test_proxy(prefix).await
}

fn options(batch_size: i64, max_batches: i64) -> ScheduledJobRetentionOptions {
    ScheduledJobRetentionOptions {
        batch_size,
        max_batches,
        max_runtime_secs: 60,
    }
}

async fn count_jobs_of_type(pool: &sqlx::PgPool, job_type: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM core.scheduled_jobs WHERE job_type = $1")
        .bind(job_type)
        .fetch_one(pool)
        .await
        .expect("count retention fixture rows")
}

#[tokio::test]
async fn scheduled_job_retention_deletes_only_old_terminal_rows() {
    let Some(proxy) = retention_proxy("scheduled-job-retention-terminal").await else {
        return;
    };
    let pool = test_pg_pool(&proxy.key_store).clone();
    let day = 24 * 60 * 60;
    let now = proxy_now();

    // `idx_scheduled_jobs_active_identity` allows one live (`queued`/`running`) row per job
    // type, so every surviving live state needs its own type.
    let old_terminal = retention_job_id("retention_old_terminal", "a");
    for status in ["success", "error", "failed", "abandoned", "stale"] {
        insert_terminal_job(&pool, &old_terminal, status, Some(now - 60 * day)).await;
    }
    // Finished inside the retention window: kept.
    let recent_terminal = retention_job_id("retention_recent_terminal", "b");
    insert_terminal_job(&pool, &recent_terminal, "success", Some(now - day)).await;
    // Never finished: kept even though a stale writer left a terminal status behind.
    let unfinished = retention_job_id("retention_unfinished", "c");
    insert_terminal_job(&pool, &unfinished, "error", None).await;
    // Live queue states: kept regardless of the age carried in `finished_at`.
    let queued = retention_job_id("retention_queued", "d");
    insert_terminal_job(&pool, &queued, "queued", Some(now - 400 * day)).await;
    let running = retention_job_id("retention_running", "e");
    insert_terminal_job(&pool, &running, "running", Some(now - 400 * day)).await;

    let report = proxy
        .gc_scheduled_jobs_with_options(options(100, 10))
        .await
        .expect("retention pass");
    assert!(report.completed, "report={report:?}");
    assert!(report.deleted_rows >= 5, "report={report:?}");

    let remaining: Vec<String> = sqlx::query_scalar(
        "SELECT job_type FROM core.scheduled_jobs
         WHERE job_type = ANY($1::text[])
         ORDER BY job_type",
    )
    .bind(vec![
        old_terminal.clone(),
        recent_terminal.clone(),
        unfinished.clone(),
        queued.clone(),
        running.clone(),
    ])
    .fetch_all(&pool)
    .await
    .expect("read surviving rows");
    assert_eq!(
        remaining,
        vec![queued, recent_terminal, running, unfinished],
        "only the in-window terminal row, the unfinished row and the live states survive"
    );
}

#[tokio::test]
async fn scheduled_job_retention_threshold_follows_retention_days() {
    let Some(proxy) = retention_proxy("scheduled-job-retention-threshold").await else {
        return;
    };
    let pool = test_pg_pool(&proxy.key_store).clone();
    let day = 24 * 60 * 60;
    let now = proxy_now();
    let job_type = retention_job_id("retention_threshold", "b");
    insert_terminal_job(&pool, &job_type, "success", Some(now - 40 * day)).await;
    insert_terminal_job(&pool, &job_type, "success", Some(now - 10 * day)).await;

    let before = proxy_now();
    let report = proxy
        .gc_scheduled_jobs_with_options(options(100, 10))
        .await
        .expect("retention pass");
    let after = proxy_now();
    let default_days = SCHEDULED_JOB_RETENTION_DAYS_DEFAULT;
    assert_eq!(report.retention_days, default_days);
    // The pass reads its own clock, so a second may tick between the fixture timestamp and the
    // call. Compare against the same window the pass could have observed.
    assert!(
        (before - default_days * day..=after - default_days * day).contains(&report.threshold),
        "threshold {} must stay inside [{}, {}]",
        report.threshold,
        before - default_days * day,
        after - default_days * day
    );

    let remaining = count_jobs_of_type(&pool, &job_type).await;
    if default_days >= 40 {
        assert_eq!(remaining, 2, "both fixtures are inside the window");
    } else {
        assert_eq!(remaining, 1, "the 40-day row falls outside the window");
    }
}

#[tokio::test]
async fn scheduled_job_retention_respects_batch_upper_bound() {
    let Some(proxy) = retention_proxy("scheduled-job-retention-batches").await else {
        return;
    };
    let pool = test_pg_pool(&proxy.key_store).clone();
    let day = 24 * 60 * 60;
    let now = proxy_now();
    let job_type = retention_job_id("retention_batches", "c");
    for offset in 0..12 {
        insert_terminal_job(&pool, &job_type, "success", Some(now - (90 + offset) * day)).await;
    }

    let report = proxy
        .gc_scheduled_jobs_with_options(options(5, 2))
        .await
        .expect("bounded retention pass");
    assert!(
        report.deleted_rows <= 10,
        "two batches of five may delete at most ten rows, report={report:?}"
    );
    assert_eq!(report.batches, 2, "report={report:?}");
    assert!(!report.completed, "work remains, report={report:?}");

    let drained = proxy
        .gc_scheduled_jobs_with_options(options(5, 10))
        .await
        .expect("continuation retention pass");
    assert!(drained.completed, "report={drained:?}");
    assert_eq!(count_jobs_of_type(&pool, &job_type).await, 0);
}

#[test]
fn scheduled_job_retention_days_clamp_to_a_supported_range() {
    assert!(normalize_scheduled_job_retention_days(SCHEDULED_JOB_RETENTION_DAYS_MIN).is_some());
    assert!(normalize_scheduled_job_retention_days(SCHEDULED_JOB_RETENTION_DAYS_MAX).is_some());
    assert!(normalize_scheduled_job_retention_days(SCHEDULED_JOB_RETENTION_DAYS_MIN - 1).is_none());
    assert!(normalize_scheduled_job_retention_days(SCHEDULED_JOB_RETENTION_DAYS_MAX + 1).is_none());
}
