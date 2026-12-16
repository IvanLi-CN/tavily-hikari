use super::upstream_reconciliation::{local_ts, reconciliation_test_db_path};
use super::*;

#[tokio::test]
#[ignore = "SQLite-specific: query plan assertion"]
async fn reconciliation_work_projection_uses_period_index() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-reconciliation-query-plan".to_string()],
        "http://127.0.0.1:9",
        &db_string,
    )
    .await
    .expect("create proxy");

    let plan_rows = sqlx::query_as::<_, (i64, i64, i64, String)>(
        r#"EXPLAIN QUERY PLAN
           SELECT token_id, period_code
           FROM upstream_reconciliation_work
           WHERE period_end >= $1 AND period_end < $2
           ORDER BY period_end, scheduling_key_id, token_id, period_code
           LIMIT 20"#,
    )
    .bind(0_i64)
    .bind(i64::MAX)
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("explain reconciliation projection query");
    let plan = plan_rows
        .into_iter()
        .map(|(_, _, _, detail)| detail)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plan.contains("idx_upstream_reconciliation_work_period"),
        "reconciliation projection must use its bounded period index: {plan}"
    );
    assert!(
        !plan.contains("SCAN upstream_reconciliation_usage"),
        "candidate selection must not aggregate the raw usage table: {plan}"
    );

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_continuation_waits_for_pending_research_poll() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-research-continuation"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let mut settings = proxy.get_system_settings().await.expect("load settings");
    settings.upstream_project_id_mode = UpstreamProjectIdMode::AccessToken;
    settings.api_rebalance_enabled = true;
    settings.api_rebalance_percent = 100;
    settings.rebalance_mcp_enabled = true;
    settings.rebalance_mcp_session_percent = 100;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("enable reconciliation shadow gate");
    let key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-research-continuation")
        .await
        .expect("create upstream key");
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_usage (
            token_id, key_id, period_code, project_id, billing_subject, period_start, period_end,
            request_count, first_used_at, last_used_at, updated_at, settlement_mode
        ) VALUES ($1, $2, '2026-07-15/S1', 'project-research-continuation', $3, $4, $5, 1, $6, $7, $8, 'shadow')
        "#,
    )
    .bind("research-continuation-token")
    .bind(&key_id)
    .bind("token:research-continuation-token")
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 1_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert pending reconciliation work");
    // PostgreSQL has no `rowid`; the retired engine's max row id was the count of appended
    // projection units, which is the same monotone tail here.
    let usage_tail: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM core.upstream_reconciliation_usage WHERE token_id = 'research-continuation-token'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read projected usage tail");
    // This case is about pending research only. An unread source row is deliberately immediate
    // durable projection work, even if an already-projected period has a later research poll.
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES ($1, $2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind("upstream_reconciliation_work_cursor_v1")
    .bind(usage_tail.to_string())
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("mark source projection caught up");
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_research (
            request_id, token_id, key_id, period_code, created_at, terminal_at, next_poll_at, updated_at
        ) VALUES ($1, $2, $3, '2026-07-15/S1', $4, NULL, $5, $6)
        "#,
    )
    .bind("research-continuation-request")
    .bind("research-continuation-token")
    .bind(&key_id)
    .bind(now - 900)
    .bind(now + 120)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert delayed pending research");

    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_research_drain_available_at()
            .await
            .expect("read delayed research continuation"),
        Some(now + 120)
    );
    proxy
        .ensure_upstream_reconciliation_research_drain_job()
        .await
        .expect("enqueue delayed research continuation");
    let scheduled: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), MAX(available_at) FROM scheduled_jobs WHERE job_type = 'upstream_reconciliation_research_drain' AND status = 'queued'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read delayed representative");
    assert_eq!(scheduled, (1, now + 120));

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_usage_publishes_hint_before_owner_enqueues_representative() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-maintenance-hint"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let mut settings = proxy.get_system_settings().await.expect("load settings");
    settings.upstream_project_id_mode = UpstreamProjectIdMode::AccessToken;
    settings.api_rebalance_enabled = true;
    settings.api_rebalance_percent = 100;
    settings.rebalance_mcp_enabled = true;
    settings.rebalance_mcp_session_percent = 100;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("enable reconciliation shadow gate");
    let before_usage_generation = proxy
        .key_store
        .reconciliation_maintenance_hint()
        .generation();
    let queued_before_owner: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scheduled_jobs WHERE job_type = 'upstream_reconciliation' AND status IN ('queued', 'running')",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count representatives before owner");
    assert_eq!(queued_before_owner, 0);

    let period = proxy
        .record_upstream_reconciliation_usage(
            "maintenance-hint-token",
            "maintenance-hint-key",
            "token:maintenance-hint-token",
            None,
        )
        .await
        .expect("record usage")
        .expect("usage should be shadow eligible");
    assert!(period.starts_at <= now && now < period.ends_at);
    assert!(
        proxy
            .key_store
            .reconciliation_maintenance_hint()
            .generation()
            > before_usage_generation,
        "the committed usage should publish a generation hint"
    );
    let queued_after_request: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scheduled_jobs WHERE job_type = 'upstream_reconciliation' AND status IN ('queued', 'running')",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count representatives after request");
    assert_eq!(
        queued_after_request, 0,
        "request usage must not enqueue a global continuation"
    );

    // A maintainer enqueue is allowed to defer under pool pressure and be retried by the
    // runtime; assert that the deferral is not permanent rather than that this single poll
    // observed idle capacity.
    let mut enqueued = None;
    for _ in 0..20 {
        match proxy
            .key_store
            .ensure_upstream_reconciliation_maintenance_jobs()
            .await
        {
            Ok(()) => {
                enqueued = Some(());
                break;
            }
            Err(ProxyError::Deferred { .. }) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => panic!("maintenance owner enqueue: {error:?}"),
        }
    }
    enqueued.expect("maintenance owner enqueue stays deferred under sustained pool pressure");
    let queued_by_owner: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scheduled_jobs WHERE job_type = 'upstream_reconciliation' AND status = 'queued'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count owner representative");
    assert_eq!(queued_by_owner, 1);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_disabled_gate_preserves_work_without_representative_churn() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-disabled-gate"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    sqlx::query(
        "INSERT INTO upstream_reconciliation_usage (token_id, key_id, period_code, project_id, \
         billing_subject, period_start, period_end, request_count, first_used_at, last_used_at, \
         updated_at, settlement_mode) VALUES ('disabled-gate-token', 'disabled-gate-key', \
         '2026-07-15/S1', 'disabled-gate-project', 'token:disabled-gate-token', $1, $2, 1, $3, $4, $5, \
         'shadow')",
    )
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed eligible Research usage");
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_research (
            request_id, token_id, key_id, period_code, created_at, terminal_at, next_poll_at, updated_at
        ) VALUES ('disabled-gate-research', 'disabled-gate-token', 'disabled-gate-key',
                  '2026-07-15/S1', $1, NULL, $2, $3)
        "#,
    )
    .bind(now - 60)
    .bind(now)
    .bind(now - 60)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert due research");
    proxy
        .key_store
        .set_meta_i64(
            META_KEY_UPSTREAM_RECONCILIATION_WORK_PROJECTION_COMPLETE_V1,
            0,
        )
        .await
        .expect("mark durable projection pending");

    let pending_research: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM upstream_reconciliation_research WHERE terminal_at IS NULL",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read raw pending Research diagnostics");
    assert_eq!(pending_research, 1);
    // The PostgreSQL port keeps a *delayed* continuation for a pending durable projection so a
    // disabled configuration cannot spin an immediate worker loop; what must stay idle is the
    // representative, asserted below.
    assert!(
        proxy
            .key_store
            .upstream_reconciliation_continuation_at()
            .await
            .expect("read raw main continuation")
            .is_some(),
        "a pending projection keeps a delayed continuation"
    );
    assert_eq!(
        proxy
            .upstream_reconciliation_representative_available_at()
            .await
            .expect("read runnable continuation while disabled"),
        None,
        "a disabled gate must not requeue a no-op worker"
    );
    proxy
        .ensure_upstream_reconciliation_representative_job()
        .await
        .expect("suppress disabled representative");
    proxy
        .ensure_upstream_reconciliation_research_drain_job()
        .await
        .expect("suppress disabled Research drain");
    let disabled_jobs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scheduled_jobs WHERE job_type IN ('upstream_reconciliation', 'upstream_reconciliation_research_drain') AND status IN ('queued', 'running')",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count disabled representatives");
    assert_eq!(disabled_jobs, 0);

    let mut settings = proxy
        .get_system_settings()
        .await
        .expect("load disabled settings");
    settings.upstream_project_id_mode = UpstreamProjectIdMode::AccessToken;
    settings.api_rebalance_enabled = true;
    settings.api_rebalance_percent = 100;
    settings.rebalance_mcp_enabled = true;
    settings.rebalance_mcp_session_percent = 100;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("enable reconciliation shadow gate");
    proxy
        .ensure_upstream_reconciliation_research_drain_job()
        .await
        .expect("enqueue enabled Research drain");
    let enabled_job: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), MIN(available_at) FROM scheduled_jobs WHERE job_type = 'upstream_reconciliation_research_drain' AND status = 'queued'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read resumed representative");
    assert_eq!(enabled_job, (1, now));

    let _ = std::fs::remove_file(db_path);
}

/// Seeds the aggregated usage row whose insert trigger creates the matching work row.
async fn seed_wake_usage(
    pool: &sqlx::PgPool,
    token_id: &str,
    key_id: &str,
    period_code: &str,
    period_end: i64,
) {
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_usage (
            token_id, key_id, period_code, project_id, billing_subject, period_start,
            period_end, request_count, first_used_at, last_used_at, updated_at, settlement_mode
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9, $10, 'shadow')
        "#,
    )
    .bind(token_id)
    .bind(key_id)
    .bind(period_code)
    .bind(format!("project:{token_id}"))
    .bind(format!("token:{token_id}"))
    .bind(period_end - 3_000)
    .bind(period_end)
    .bind(period_end - 3_100)
    .bind(period_end - 1)
    .bind(period_end - 1)
    .execute(pool)
    .await
    .expect("seed wake usage");
}

/// Pins the work row the wake read projects: retry time and generation fence.
async fn seed_wake_work(
    pool: &sqlx::PgPool,
    token_id: &str,
    period_code: &str,
    period_end: i64,
    next_attempt_at: i64,
    work_generation: i64,
    completed_generation: i64,
) {
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_work (
            token_id, period_code, project_id, billing_subject, settlement_mode, period_start,
            period_end, scheduling_key_id, updated_at, work_generation, completed_generation,
            next_attempt_at
        ) VALUES ($1, $2, $3, $4, 'shadow', $5, $6, $7, $8, $9, $10, $11)
        ON CONFLICT (token_id, period_code) DO UPDATE SET
            period_end = EXCLUDED.period_end,
            next_attempt_at = EXCLUDED.next_attempt_at,
            work_generation = EXCLUDED.work_generation,
            completed_generation = EXCLUDED.completed_generation
        "#,
    )
    .bind(token_id)
    .bind(period_code)
    .bind(format!("project:{token_id}"))
    .bind(format!("token:{token_id}"))
    .bind(period_end - 3_000)
    .bind(period_end)
    .bind(format!("scheduling:{token_id}"))
    .bind(period_end - 1)
    .bind(work_generation)
    .bind(completed_generation)
    .bind(next_attempt_at)
    .execute(pool)
    .await
    .expect("seed wake work row");
}

async fn seed_wake_settlement(
    pool: &sqlx::PgPool,
    token_id: &str,
    period_code: &str,
    period_end: i64,
    status: &str,
    next_attempt_at: Option<i64>,
) {
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_settlements (
            settlement_key, token_id, period_code, project_id, billing_subject, period_start,
            period_end, status, next_attempt_at, attempt_count, created_at, updated_at
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 0, $10, $10)
        ON CONFLICT (settlement_key) DO UPDATE SET
            status = EXCLUDED.status,
            next_attempt_at = EXCLUDED.next_attempt_at
        "#,
    )
    .bind(format!("v1:{token_id}:{period_code}"))
    .bind(token_id)
    .bind(period_code)
    .bind(format!("project:{token_id}"))
    .bind(format!("token:{token_id}"))
    .bind(period_end - 3_000)
    .bind(period_end)
    .bind(status)
    .bind(next_attempt_at)
    .bind(period_end - 1)
    .execute(pool)
    .await
    .expect("seed wake settlement");
}

async fn seed_wake_backoff(pool: &sqlx::PgPool, key_id: &str, cooldown_until: i64, now: i64) {
    sqlx::query(
        r#"
        INSERT INTO api_key_transient_backoffs (
            key_id, scope, cooldown_until, retry_after_secs, reason_code,
            source_request_log_id, created_at, updated_at
        ) VALUES ($1, 'period_reconciliation', $2, 300, 'upstream429', NULL, $3, $3)
        "#,
    )
    .bind(key_id)
    .bind(cooldown_until)
    .bind(now)
    .execute(pool)
    .await
    .expect("seed wake backoff");
}

async fn seed_wake_research(
    pool: &sqlx::PgPool,
    request_id: &str,
    token_id: &str,
    key_id: &str,
    period_code: &str,
    created_at: i64,
    terminal_at: Option<i64>,
) {
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_research (
            request_id, token_id, key_id, period_code, created_at, terminal_at, next_poll_at, updated_at
        ) VALUES ($1, $2, $3, $4, $5, $6, 0, $5)
        "#,
    )
    .bind(request_id)
    .bind(token_id)
    .bind(key_id)
    .bind(period_code)
    .bind(created_at)
    .bind(terminal_at)
    .execute(pool)
    .await
    .expect("seed wake research");
}

/// Pins the wake time the continuation read model reports for a mixed backlog.
///
/// The pre-aggregated key cooldown must beat the settlement retry and the work retry for the
/// earliest row, every exclusion must hold (completed generation, pending Research), and the
/// status-gated settlement retry must decide once that row settles.
#[tokio::test]
async fn reconciliation_wake_time_aggregates_key_cooldowns_once() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec![
            "tvly-wake-decider-slow",
            "tvly-wake-decider-fast",
            "tvly-wake-sibling",
            "tvly-wake-plain",
        ],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let pool = proxy.key_store.pg().expect("pg pool");
    let key_slow = proxy
        .add_or_undelete_key("tvly-wake-decider-slow")
        .await
        .expect("create slow cooldown key");
    let key_fast = proxy
        .add_or_undelete_key("tvly-wake-decider-fast")
        .await
        .expect("create fast cooldown key");
    let key_sibling = proxy
        .add_or_undelete_key("tvly-wake-sibling")
        .await
        .expect("create sibling cooldown key");
    let key_plain = proxy
        .add_or_undelete_key("tvly-wake-plain")
        .await
        .expect("create uncooldowned key");

    // The legacy source projection is complete; only the durable work rows decide the wake.
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 1, next_retry_at = 0 WHERE id = 'local'",
    )
    .execute(pool)
    .await
    .expect("complete the legacy source projection");

    let period = "2026-07-15/S1";
    // Earliest row: the matching key cooldown (now + 400) beats the settlement retry
    // (now + 200) and the work retry (now + 100); the slower sibling key must not mask it.
    seed_wake_usage(pool, "wake-decider", &key_slow, period, now - 4_000).await;
    seed_wake_usage(pool, "wake-decider", &key_fast, period, now - 4_000).await;
    seed_wake_work(pool, "wake-decider", period, now - 4_000, now + 100, 1, 0).await;
    seed_wake_settlement(
        pool,
        "wake-decider",
        period,
        now - 4_000,
        "pending",
        Some(now + 200),
    )
    .await;
    seed_wake_backoff(pool, &key_slow, now + 900, now).await;
    seed_wake_backoff(pool, &key_fast, now + 400, now).await;

    // A second token keeps its own cooldown: now + 700, later than the decider.
    seed_wake_usage(pool, "wake-sibling", &key_sibling, period, now - 4_000).await;
    seed_wake_work(pool, "wake-sibling", period, now - 4_000, now + 500, 1, 0).await;
    seed_wake_backoff(pool, &key_sibling, now + 700, now).await;

    // Rate-limited and waiting settlements retry; the settled row must ignore its stale retry.
    seed_wake_usage(pool, "wake-rate-limited", &key_plain, period, now - 4_000).await;
    seed_wake_work(pool, "wake-rate-limited", period, now - 4_000, 0, 1, 0).await;
    seed_wake_settlement(
        pool,
        "wake-rate-limited",
        period,
        now - 4_000,
        "rate_limited",
        Some(now + 450),
    )
    .await;
    seed_wake_usage(pool, "wake-waiting", &key_plain, period, now - 4_000).await;
    seed_wake_work(pool, "wake-waiting", period, now - 4_000, 0, 1, 0).await;
    seed_wake_settlement(
        pool,
        "wake-waiting",
        period,
        now - 4_000,
        "waiting",
        Some(now + 500),
    )
    .await;
    seed_wake_usage(pool, "wake-settled", &key_plain, period, now - 4_000).await;
    seed_wake_work(pool, "wake-settled", period, now - 4_000, now + 600, 1, 0).await;
    seed_wake_settlement(
        pool,
        "wake-settled",
        period,
        now - 4_000,
        "settled",
        Some(now + 30),
    )
    .await;

    // Pending Research keeps a recent period out of the wake; terminal Research does not.
    seed_wake_usage(pool, "wake-research-pending", &key_plain, period, now - 350).await;
    seed_wake_work(
        pool,
        "wake-research-pending",
        period,
        now - 350,
        now + 150,
        1,
        0,
    )
    .await;
    seed_wake_research(
        pool,
        "wake-research-pending-request",
        "wake-research-pending",
        &key_plain,
        period,
        now - 60,
        None,
    )
    .await;
    seed_wake_usage(
        pool,
        "wake-research-terminal",
        &key_plain,
        period,
        now - 100,
    )
    .await;
    seed_wake_work(
        pool,
        "wake-research-terminal",
        period,
        now - 100,
        now + 700,
        1,
        0,
    )
    .await;
    seed_wake_research(
        pool,
        "wake-research-terminal-request",
        "wake-research-terminal",
        &key_plain,
        period,
        now - 60,
        Some(now - 30),
    )
    .await;

    // A recent period without pending Research is included through `period_end + 600`.
    seed_wake_usage(pool, "wake-period-end", &key_plain, period, now - 50).await;
    seed_wake_work(pool, "wake-period-end", period, now - 50, 0, 1, 0).await;

    // A completed generation must not wake the worker even with the earliest retry.
    seed_wake_usage(pool, "wake-completed", &key_plain, period, now - 4_000).await;
    seed_wake_work(pool, "wake-completed", period, now - 4_000, now + 20, 3, 3).await;

    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_continuation_at()
            .await
            .expect("read aggregated wake time"),
        Some(now + 400),
        "the earliest matching key cooldown must decide the wake"
    );

    // Once the decider settles, the rate-limited settlement retry decides.
    sqlx::query(
        "UPDATE upstream_reconciliation_work SET completed_generation = work_generation WHERE token_id = 'wake-decider'",
    )
    .execute(pool)
    .await
    .expect("settle the decider work row");
    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_continuation_at()
            .await
            .expect("read wake time after the decider settles"),
        Some(now + 450),
        "the status-gated settlement retry must decide the next wake"
    );

    // A cooldown belongs to the work identity whose usage names the key. The same token's later
    // period has no usage row for the cooling key, so it keeps its own retry instead of inheriting
    // the key-wide cooldown.
    seed_wake_work(
        pool,
        "wake-decider",
        "2026-07-15/S2",
        now - 4_000,
        now + 50,
        1,
        0,
    )
    .await;
    sqlx::query(
        "UPDATE upstream_reconciliation_work SET completed_generation = work_generation \
         WHERE NOT (token_id = 'wake-decider' AND period_code = '2026-07-15/S2')",
    )
    .execute(pool)
    .await
    .expect("complete every work row except the period-mismatch case");
    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_continuation_at()
            .await
            .expect("read wake time for the period-mismatch case"),
        Some(now + 50),
        "a key cooldown must not leak into a period whose usage does not include the key"
    );

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

/// The drain wake is one predicate over four tables: an elapsed usage period, a pending
/// research row, and the optional key cooldown. Each branch is pinned here so a rewritten
/// predicate cannot change which value the scheduler sees.
#[tokio::test]
async fn reconciliation_research_drain_wake_matches_the_cooling_predicate() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-research-cooling"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let mut settings = proxy.get_system_settings().await.expect("load settings");
    settings.upstream_project_id_mode = UpstreamProjectIdMode::AccessToken;
    settings.api_rebalance_enabled = true;
    settings.api_rebalance_percent = 100;
    settings.rebalance_mcp_enabled = true;
    settings.rebalance_mcp_session_percent = 100;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("enable reconciliation shadow gate");
    let key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-research-cooling-key")
        .await
        .expect("create upstream key");
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_usage (
            token_id, key_id, period_code, project_id, billing_subject, period_start, period_end,
            request_count, first_used_at, last_used_at, updated_at, settlement_mode
        ) VALUES ($1, $2, '2026-07-15/S1', 'project-research-cooling', $3, $4, $5, 1, $6, $7, $8, 'shadow')
        "#,
    )
    .bind("research-cooling-token")
    .bind(&key_id)
    .bind("token:research-cooling-token")
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 1_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert elapsed usage");
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_research (
            request_id, token_id, key_id, period_code, created_at, terminal_at, next_poll_at, updated_at
        ) VALUES ($1, $2, $3, '2026-07-15/S1', $4, NULL, $5, $6)
        "#,
    )
    .bind("research-cooling-request")
    .bind("research-cooling-token")
    .bind(&key_id)
    .bind(now - 900)
    .bind(now + 120)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert pending research");

    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_research_drain_available_at()
            .await
            .expect("read wake without a cooldown"),
        Some(now + 120),
        "a pending pair with no backoff wakes at its next poll"
    );

    sqlx::query(
        r#"
        INSERT INTO api_key_transient_backoffs (
            key_id, scope, cooldown_until, retry_after_secs, created_at, updated_at
        ) VALUES ($1, 'period_reconciliation', $2, 600, $3, $3)
        "#,
    )
    .bind(&key_id)
    .bind(now + 600)
    .bind(now - 60)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert key cooldown");
    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_research_drain_available_at()
            .await
            .expect("read wake under a cooldown"),
        Some(now + 600),
        "a cooling key pushes the wake to the end of its cooldown"
    );

    sqlx::query("UPDATE api_key_transient_backoffs SET cooldown_until = $1 WHERE key_id = $2")
        .bind(now + 120)
        .bind(&key_id)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("align the cooldown with the poll schedule");
    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_research_drain_available_at()
            .await
            .expect("read wake at the cooldown boundary"),
        Some(now + 120),
        "a cooldown equal to the poll schedule must not move the wake"
    );

    sqlx::query("UPDATE api_key_transient_backoffs SET cooldown_until = $1 WHERE key_id = $2")
        .bind(now)
        .bind(&key_id)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("expire the cooldown at the current instant");
    sqlx::query(
        "UPDATE upstream_reconciliation_research SET next_poll_at = 0 WHERE request_id = $1",
    )
    .bind("research-cooling-request")
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("clear the poll schedule");
    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_research_drain_available_at()
            .await
            .expect("read wake without a pending poll schedule"),
        Some(now),
        "a cooldown that is not strictly in the future contributes the default floor"
    );

    // Eligibility keeps an inclusive upper bound on the current instant.
    sqlx::query(
        "UPDATE upstream_reconciliation_usage SET period_end = $1 \
         WHERE token_id = 'research-cooling-token'",
    )
    .bind(now)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("close the period at the current instant");
    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_research_drain_available_at()
            .await
            .expect("read wake for a period that ends now"),
        Some(now),
        "a period ending now is already eligible"
    );

    sqlx::query(
        "UPDATE upstream_reconciliation_usage SET period_end = $1 \
         WHERE token_id = 'research-cooling-token'",
    )
    .bind(now + 60)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("push the period past the current instant");
    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_research_drain_available_at()
            .await
            .expect("read wake for an open period"),
        None,
        "a period that has not elapsed leaves no runnable research candidate"
    );

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}
