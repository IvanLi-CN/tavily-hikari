use super::*;

const PUBLIC_METRICS_TEST_NOW: i64 = 1_700_000_000;

async fn public_metrics_proxy(db_str: &str, key: &str) -> TavilyProxy {
    let (backend_time, _) = BackendTime::manual_from_ts(PUBLIC_METRICS_TEST_NOW);
    TavilyProxy::with_options_and_time(
        vec![key.to_string()],
        DEFAULT_UPSTREAM,
        db_str,
        TavilyProxyOptions::from_database_path(db_str),
        backend_time,
    )
    .await
    .expect("proxy created")
}

async fn seed_public_metrics_request_log_floor(proxy: &TavilyProxy, month_start: i64) {
    sqlx::query(
        r#"
        INSERT INTO request_logs (
            api_key_id,
            auth_token_id,
            method,
            path,
            query,
            status_code,
            tavily_status_code,
            error_message,
            result_status,
            request_kind_key,
            request_kind_label,
            request_body,
            response_body,
            forwarded_headers,
            dropped_headers,
            visibility,
            created_at
        ) VALUES (
            NULL,
            NULL,
            'GET',
            '/api/tavily/search',
            NULL,
            500,
            500,
            'floor',
            'error',
            'api:search',
            'API | search',
            NULL,
            NULL,
            '[]',
            '[]',
            'visible',
            $1
        )
        "#,
    )
    .bind(month_start)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert public metrics request log floor");
}

#[tokio::test]
async fn public_success_breakdown_skips_flush_when_no_pending_request_stats() {
    let db_path = temp_db_path("public-success-breakdown-no-pending-flush");
    let db_str = db_path.to_string_lossy().to_string();

    let proxy = public_metrics_proxy(&db_str, "tvly-public-success-no-pending").await;

    proxy
        .key_store
        .set_meta_i64(
            META_KEY_REQUEST_STATS_LAST_FLUSHED_AT_V1,
            proxy.backend_time().now_ts(),
        )
        .await
        .expect("set request stats flush watermark");

    let now = proxy.backend_time().now_ts();
    let window = TimeRangeUtc {
        start: now.saturating_sub(300),
        end: now.saturating_add(60),
    };
    let public = proxy
        .success_breakdown(Some(window))
        .await
        .expect("public success breakdown");

    assert_eq!(public.monthly_success, 0);
    assert_eq!(public.daily_success, 0);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn public_success_breakdown_serves_durable_data_before_background_flush() {
    let db_path = temp_db_path("public-success-breakdown-pending-flush");
    let db_str = db_path.to_string_lossy().to_string();

    let proxy = public_metrics_proxy(&db_str, "tvly-public-success-pending").await;

    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;
    let now = proxy.backend_time().now_ts();
    let month_start = start_of_month(proxy.backend_time().now_utc()).timestamp();
    seed_public_metrics_request_log_floor(&proxy, month_start).await;
    let window = TimeRangeUtc {
        start: now.saturating_sub(300),
        end: now.saturating_add(60),
    };

    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(
            Some(&key_id),
            now.saturating_sub(10),
            OUTCOME_SUCCESS,
        )
        .await;
    let public = proxy
        .success_breakdown(Some(window))
        .await
        .expect("public success breakdown");

    assert_eq!(public.monthly_success, 0);
    assert_eq!(public.daily_success, 0);

    proxy
        .key_store
        .flush_request_stats_writes()
        .await
        .expect("background-equivalent test flush");
    let converged = proxy
        .success_breakdown(Some(window))
        .await
        .expect("durable success breakdown after flush");
    assert_eq!(converged.monthly_success, 1);
    assert_eq!(converged.daily_success, 1);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn public_request_stats_flush_uses_injected_time_for_persisted_rollups() {
    let db_path = temp_db_path("request-stats-flush-injected-time");
    let db_str = db_path.to_string_lossy().to_string();
    let (backend_time, manual_clock) = BackendTime::manual_from_ts(PUBLIC_METRICS_TEST_NOW);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-request-stats-injected-time".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
        TavilyProxyOptions::from_database_path(&db_str),
        backend_time,
    )
    .await
    .expect("proxy created");
    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;

    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(
            Some(&key_id),
            PUBLIC_METRICS_TEST_NOW - 10,
            OUTCOME_SUCCESS,
        )
        .await;
    let flushed_at = PUBLIC_METRICS_TEST_NOW + 123;
    manual_clock.set_now_ts(flushed_at);
    proxy
        .key_store
        .flush_request_stats_writes()
        .await
        .expect("flush request stats");

    let persisted_updated_at: i64 =
        sqlx::query_scalar("SELECT MAX(updated_at) FROM dashboard_request_rollup_buckets")
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("read persisted rollup timestamp");
    assert_eq!(persisted_updated_at, flushed_at);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn public_success_breakdown_serves_durable_data_until_mixed_pending_rollups_flush() {
    let db_path = temp_db_path("public-success-breakdown-mixed-pending-window");
    let db_str = db_path.to_string_lossy().to_string();

    let proxy = public_metrics_proxy(&db_str, "tvly-public-success-mixed-pending").await;

    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;
    let now = proxy.backend_time().now_ts();
    let month_start = start_of_month(proxy.backend_time().now_utc()).timestamp();
    seed_public_metrics_request_log_floor(&proxy, month_start).await;
    let day_start = now.saturating_sub(300);
    let window = TimeRangeUtc {
        start: day_start,
        end: now.saturating_add(60),
    };

    proxy
        .key_store
        .set_meta_i64(
            META_KEY_REQUEST_STATS_LAST_FLUSHED_AT_V1,
            day_start.saturating_sub(5),
        )
        .await
        .expect("set request stats flush watermark");

    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(
            Some(&key_id),
            day_start.saturating_sub(120),
            OUTCOME_SUCCESS,
        )
        .await;
    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(
            Some(&key_id),
            now.saturating_sub(10),
            OUTCOME_SUCCESS,
        )
        .await;

    let public = proxy
        .success_breakdown(Some(window))
        .await
        .expect("public success breakdown");

    assert_eq!(public.monthly_success, 0);
    assert_eq!(public.daily_success, 0);

    proxy
        .key_store
        .flush_request_stats_writes()
        .await
        .expect("background-equivalent test flush");
    let converged = proxy
        .success_breakdown(Some(window))
        .await
        .expect("durable success breakdown after flush");
    assert_eq!(converged.monthly_success, 2);
    assert_eq!(converged.daily_success, 1);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn public_success_breakdown_defers_month_only_pending_rollup_to_background_flush() {
    let db_path = temp_db_path("public-success-breakdown-month-only-pending");
    let db_str = db_path.to_string_lossy().to_string();

    let proxy = public_metrics_proxy(&db_str, "tvly-public-success-month-only-pending").await;

    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;
    let now = proxy.backend_time().now_utc();
    let month_start = start_of_month(now).timestamp();
    seed_public_metrics_request_log_floor(&proxy, month_start).await;
    let day_window = server_local_day_window_utc(now.with_timezone(&Local));
    let pending_created_at = day_window.start.saturating_sub(120);
    assert!(pending_created_at >= month_start);

    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(Some(&key_id), pending_created_at, OUTCOME_SUCCESS)
        .await;

    let public = proxy
        .success_breakdown(Some(day_window))
        .await
        .expect("public success breakdown");

    assert_eq!(public.monthly_success, 0);
    assert_eq!(public.daily_success, 0);

    proxy
        .key_store
        .flush_request_stats_writes()
        .await
        .expect("background-equivalent test flush");
    let converged = proxy
        .success_breakdown(Some(day_window))
        .await
        .expect("durable success breakdown after flush");
    assert_eq!(converged.monthly_success, 1);
    assert_eq!(converged.daily_success, 0);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn public_success_breakdown_flushes_pending_rollup_enqueued_during_flush() {
    let db_path = temp_db_path("public-success-breakdown-concurrent-pending-flush");
    let db_str = db_path.to_string_lossy().to_string();

    let proxy = public_metrics_proxy(&db_str, "tvly-public-success-concurrent-pending").await;

    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;
    let now = proxy.backend_time().now_ts();
    let month_start = start_of_month(proxy.backend_time().now_utc()).timestamp();
    seed_public_metrics_request_log_floor(&proxy, month_start).await;
    let first_created_at = now.saturating_sub(60);
    let second_created_at = now.saturating_sub(10);
    let window = TimeRangeUtc {
        start: now.saturating_sub(300),
        end: now.saturating_add(60),
    };

    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(Some(&key_id), first_created_at, OUTCOME_SUCCESS)
        .await;

    let store = proxy.key_store.clone();
    let pause = store
        .request_stats_coalescer
        .install_post_flush_pause()
        .await;
    let flush_handle = tokio::spawn(async move { store.flush_request_stats_writes().await });

    tokio::time::timeout(Duration::from_secs(2), pause.arrived.notified())
        .await
        .expect("flush reached post-flush pause");

    assert_eq!(
        proxy
            .key_store
            .request_stats_coalescer
            .pending_oldest_created_at()
            .await,
        None
    );

    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(Some(&key_id), second_created_at, OUTCOME_SUCCESS)
        .await;

    assert_eq!(
        proxy
            .key_store
            .request_stats_coalescer
            .pending_oldest_created_at()
            .await,
        Some(second_created_at)
    );
    assert_eq!(
        proxy
            .key_store
            .request_stats_coalescer
            .pending_newest_created_at()
            .await,
        Some(second_created_at)
    );

    pause
        .released
        .store(true, std::sync::atomic::Ordering::SeqCst);
    pause.release.notify_waiters();

    flush_handle
        .await
        .expect("flush join")
        .expect("flush request stats");

    let public = proxy
        .success_breakdown(Some(window))
        .await
        .expect("public success breakdown");

    assert_eq!(public.monthly_success, 2);
    assert_eq!(public.daily_success, 2);
    assert_eq!(
        proxy
            .key_store
            .request_stats_coalescer
            .pending_oldest_created_at()
            .await,
        None
    );

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn admin_summary_never_flushes_pending_request_stats_from_the_read_path() {
    let db_path = temp_db_path("admin-summary-durable-read-only");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = public_metrics_proxy(&db_str, "tvly-admin-summary-read-only").await;
    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;
    let pause = proxy
        .key_store
        .request_stats_coalescer
        .install_post_flush_pause()
        .await;
    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(
            Some(&key_id),
            proxy.backend_time().now_ts().saturating_sub(1),
            OUTCOME_SUCCESS,
        )
        .await;

    let summary = tokio::time::timeout(Duration::from_millis(250), proxy.summary())
        .await
        .expect("durable summary read budget")
        .expect("durable summary");
    assert_eq!(summary.total_requests, 0);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), pause.arrived.notified())
            .await
            .is_err(),
        "the read path must not start a request-stats flush"
    );

    // Register before waking the worker so this synchronization cannot depend
    // on Notify timing while the CI host is busy.
    let pause_arrived = pause.arrived.clone().notified_owned();
    proxy.nudge_request_stats_flush().await;
    tokio::time::timeout(Duration::from_secs(5), pause_arrived)
        .await
        .expect("background flush starts within its nominal cadence");
    pause
        .released
        .store(true, std::sync::atomic::Ordering::SeqCst);
    pause.release.notify_waiters();
    // Polling summary here turns the assertion itself into foreground SQLite
    // pressure and can keep the maintenance writer deferred. The worker's
    // own completion condition is the synchronization boundary instead.
    tokio::time::timeout(
        Duration::from_secs(5),
        proxy.wait_until_request_stats_flush_finishes_for_test(),
    )
    .await
    .expect("background flush finishes after the pause is released");
    assert_eq!(
        proxy
            .summary_without_flush()
            .await
            .expect("durable summary after background flush")
            .total_requests,
        1,
        "background flush persists the pending delta"
    );

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_summary_does_not_start_a_slow_background_flush() {
    let db_path = temp_db_path("admin-summary-slow-successful-flush-fallback");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = public_metrics_proxy(&db_str, "tvly-admin-summary-slow-flush").await;

    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;
    let created_at = proxy.backend_time().now_ts().saturating_sub(1);
    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(Some(&key_id), created_at, OUTCOME_SUCCESS)
        .await;

    let pause = proxy
        .key_store
        .request_stats_coalescer
        .install_post_flush_pause()
        .await;
    let summary = tokio::time::timeout(Duration::from_millis(250), proxy.summary())
        .await
        .expect("summary should return durable data promptly")
        .expect("summary read should succeed");
    assert_eq!(summary.total_requests, 0);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), pause.arrived.notified())
            .await
            .is_err(),
        "summary reads must not start the background flush"
    );

    let flush_arrived = pause.arrived.clone().notified_owned();
    proxy.nudge_request_stats_flush().await;
    // This bounds worker startup only. Completion is synchronized below with
    // the coalescer's owned lifecycle state rather than this arrival deadline.
    tokio::time::timeout(Duration::from_secs(5), flush_arrived)
        .await
        .expect("explicit background flush reached post-flush pause");
    assert!(
        proxy
            .key_store
            .request_stats_coalescer
            .state
            .lock()
            .await
            .flushing,
        "post-flush pause must retain flush ownership until the worker is released"
    );
    let summary_while_flush_paused = proxy
        .summary()
        .await
        .expect("summary during background flush");
    assert_eq!(
        summary_while_flush_paused.total_requests, 1,
        "summary reads must observe the durable data committed by the explicit flush"
    );
    assert!(
        proxy
            .key_store
            .request_stats_coalescer
            .state
            .lock()
            .await
            .flushing,
        "summary reads must not complete or replace the paused background flush"
    );

    pause.release();
    tokio::time::timeout(
        Duration::from_secs(2),
        proxy.wait_until_request_stats_flush_finishes_for_test(),
    )
    .await
    .expect("explicit background flush leaves its owned lifecycle state");

    let summary_after = proxy
        .summary_without_flush()
        .await
        .expect("summary after background flush");
    assert_eq!(summary_after.total_requests, 1);
    assert_eq!(summary_after.success_count, 1);

    proxy
        .shutdown_request_stats_coalescer(Duration::from_secs(2))
        .await
        .expect("stop request-stats worker before test cleanup");
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn expired_flush_budget_keeps_pending_deltas_for_the_admitted_worker() {
    let db_path = temp_db_path("admin-read-budget-expiry-drain-detach");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = public_metrics_proxy(&db_str, "tvly-admin-read-budget-expiry").await;

    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;
    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(
            Some(&key_id),
            proxy.backend_time().now_ts().saturating_sub(1),
            OUTCOME_SUCCESS,
        )
        .await;

    let err = proxy
        .key_store
        .flush_request_stats_writes_with_wait_policy_for_test(
            Duration::from_millis(250),
            Some(tokio::time::Instant::now()),
        )
        .await
        .expect_err("expired admin read budget should return a wait-budget error");
    assert!(
        matches!(err, ProxyError::Other(ref message) if message == "request stats flush wait budget exhausted"),
        "unexpected error after budget expiry: {err}"
    );

    let state = proxy.key_store.request_stats_coalescer.state.lock().await;
    assert!(
        !state.flushing,
        "rejected flush must not leave the coalescer stuck in flushing=true"
    );
    assert!(
        RequestStatsCoalescer::pending_key_count(&state) > 0,
        "expired flush budgets must keep every derived delta for the next admitted worker"
    );

    drop(state);
    proxy
        .key_store
        .flush_request_stats_writes()
        .await
        .expect("admitted flush persists the retained delta");
    let summary_after = proxy
        .summary_without_flush()
        .await
        .expect("summary after admitted flush");
    assert_eq!(summary_after.total_requests, 1);
    assert_eq!(summary_after.success_count, 1);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn request_stats_chunked_flush_preserves_exact_deltas() {
    let db_path = temp_db_path("request-stats-chunked-flush-exact-deltas");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = public_metrics_proxy(&db_str, "tvly-request-stats-chunked-flush").await;
    let created_at = proxy.backend_time().now_ts().saturating_sub(1);

    for index in 0..501 {
        let bucket_created_at = created_at + (i64::from(index) * SECS_PER_FIVE_MINUTES);
        proxy
            .key_store
            .enqueue_request_stats_rollup_for_test(None, bucket_created_at, OUTCOME_SUCCESS)
            .await;
    }

    proxy
        .key_store
        .flush_request_stats_writes()
        .await
        .expect("chunked request stats flush");

    let durable_total: i64 = sqlx::query_scalar(
        r#"
        SELECT COALESCE(SUM(total_requests), 0)::BIGINT
        FROM dashboard_request_rollup_buckets
        WHERE bucket_secs = $1
        "#,
    )
    .bind(SECS_PER_MINUTE)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read chunked durable rollups");
    assert_eq!(
        durable_total, 501,
        "every logical delta persists exactly once"
    );

    let state = proxy.key_store.request_stats_coalescer.state.lock().await;
    assert_eq!(
        RequestStatsCoalescer::pending_key_count(&state),
        0,
        "committed chunks must not be replayed from the coalescer"
    );
    drop(state);

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn request_stats_background_slice_bounds_work_and_requeues_the_tail() {
    const BACKGROUND_SLICE_MAX_KEYS: i64 = 250;
    let db_path = temp_db_path("request-stats-background-slice-tail");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = public_metrics_proxy(&db_str, "tvly-request-stats-background-slice").await;
    let created_at = proxy.backend_time().now_ts().saturating_sub(1);

    for index in 0..501 {
        let bucket_created_at = created_at + (i64::from(index) * SECS_PER_FIVE_MINUTES);
        proxy
            .key_store
            .enqueue_request_stats_rollup_for_test(None, bucket_created_at, OUTCOME_SUCCESS)
            .await;
    }
    let pending_before_slice = {
        let pending = proxy.key_store.request_stats_coalescer.state.lock().await;
        RequestStatsCoalescer::pending_key_count(&pending)
    };

    proxy
        .key_store
        .flush_request_stats_background_slice_for_test()
        .await
        .expect("bounded background admission flushes a finite transaction group");

    let durable_total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(total_requests), 0)::BIGINT FROM dashboard_request_rollup_buckets WHERE bucket_secs = $1",
    )
    .bind(SECS_PER_MINUTE)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read committed background slice");
    assert!(
        (1..=BACKGROUND_SLICE_MAX_KEYS).contains(&durable_total),
        "the background slice commits no more than its bounded logical-key budget",
    );

    let pending = proxy.key_store.request_stats_coalescer.state.lock().await;
    assert!(
        (1..pending_before_slice).contains(&RequestStatsCoalescer::pending_key_count(&pending)),
        "the uncommitted tail remains durable in the coalescer for the next tick",
    );
    drop(pending);

    proxy
        .key_store
        .flush_request_stats_writes()
        .await
        .expect("the explicit drain persists the returned tail");
    let final_total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(total_requests), 0)::BIGINT FROM dashboard_request_rollup_buckets WHERE bucket_secs = $1",
    )
    .bind(SECS_PER_MINUTE)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read fully drained rollups");
    assert_eq!(final_total, 501, "each logical delta persists exactly once");

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admitted_flush_drains_followup_batches_before_reporting_fresh() {
    let db_path = temp_db_path("admin-read-followup-batch-fresh");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = public_metrics_proxy(&db_str, "tvly-admin-read-followup-batch").await;

    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list key metrics")
        .into_iter()
        .next()
        .expect("seeded key")
        .id;
    let now = proxy.backend_time().now_ts();
    let first_created_at = now.saturating_sub(60);
    let second_created_at = now.saturating_sub(10);
    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(Some(&key_id), first_created_at, OUTCOME_SUCCESS)
        .await;

    let pause = proxy
        .key_store
        .request_stats_coalescer
        .install_post_flush_pause()
        .await;
    let flush_arrived = pause.arrived.clone().notified_owned();
    let store = proxy.key_store.clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let flush_handle = tokio::spawn(async move {
        store
            .flush_request_stats_writes_with_wait_policy_for_test(
                Duration::from_secs(5),
                Some(deadline),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), flush_arrived)
        .await
        .expect("first drained batch reached post-flush pause");

    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(Some(&key_id), second_created_at, OUTCOME_SUCCESS)
        .await;

    pause
        .released
        .store(true, std::sync::atomic::Ordering::SeqCst);
    pause.release.notify_waiters();

    tokio::time::timeout(Duration::from_secs(2), flush_handle)
        .await
        .expect("admitted flush should finish within the bounded worker window")
        .expect("admitted flush join")
        .expect("admitted flush should drain the follow-up batch too");

    let summary_after = proxy
        .summary_without_flush()
        .await
        .expect("summary after draining follow-up batch");
    assert_eq!(summary_after.total_requests, 2);
    assert_eq!(summary_after.success_count, 2);
    assert_eq!(
        proxy
            .key_store
            .request_stats_coalescer
            .pending_oldest_created_at()
            .await,
        None
    );
    assert_eq!(
        proxy
            .key_store
            .request_stats_coalescer
            .pending_newest_created_at()
            .await,
        None
    );

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

async fn seed_visible_request_log(
    proxy: &TavilyProxy,
    created_at: i64,
    result_status: &str,
    visibility: &str,
) {
    sqlx::query(
        r#"
        INSERT INTO request_logs (method, path, result_status, visibility, created_at)
        VALUES ('GET', '/api/tavily/search', $1, $2, $3)
        "#,
    )
    .bind(result_status)
    .bind(visibility)
    .bind(created_at)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert retained request log");
}

/// The retained-window success count feeds every partially covered dashboard window, so its
/// result must not depend on how the aggregate is spelled. The empty, all-success and mixed
/// windows are pinned against the same visibility and created_at bounds the covering index is
/// built for.
#[tokio::test]
async fn visible_request_log_success_count_matches_the_window_predicate() {
    let db_path = temp_db_path("visible-request-log-success-window");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = public_metrics_proxy(&db_str, "tvly-visible-success-window").await;
    let now = proxy.backend_time().now_ts();
    let start = now.saturating_sub(300);
    let end = now.saturating_add(60);

    let empty_window = proxy
        .key_store
        .fetch_visible_request_log_success_count_for_test(start, end)
        .await
        .expect("count an empty window");
    assert_eq!(
        empty_window, 0,
        "an empty window returns the COALESCE default instead of a null sum"
    );

    seed_visible_request_log(
        &proxy,
        start,
        OUTCOME_SUCCESS,
        REQUEST_LOG_VISIBILITY_VISIBLE,
    )
    .await;
    seed_visible_request_log(
        &proxy,
        now.saturating_sub(120),
        OUTCOME_SUCCESS,
        REQUEST_LOG_VISIBILITY_VISIBLE,
    )
    .await;
    let all_success = proxy
        .key_store
        .fetch_visible_request_log_success_count_for_test(start, end)
        .await
        .expect("count an all-success window");
    assert_eq!(
        all_success, 2,
        "the window start is inclusive and every counted log succeeded"
    );

    seed_visible_request_log(
        &proxy,
        now.saturating_sub(60),
        OUTCOME_ERROR,
        REQUEST_LOG_VISIBILITY_VISIBLE,
    )
    .await;
    seed_visible_request_log(
        &proxy,
        now.saturating_sub(30),
        OUTCOME_SUCCESS,
        REQUEST_LOG_VISIBILITY_SUPPRESSED_RETRY_SHADOW,
    )
    .await;
    seed_visible_request_log(&proxy, end, OUTCOME_SUCCESS, REQUEST_LOG_VISIBILITY_VISIBLE).await;
    let mixed = proxy
        .key_store
        .fetch_visible_request_log_success_count_for_test(start, end)
        .await
        .expect("count a mixed window");
    assert_eq!(
        mixed, 2,
        "the window end is exclusive and only visible successes count"
    );

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}
