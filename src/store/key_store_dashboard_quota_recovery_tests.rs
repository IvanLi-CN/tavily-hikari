use tempfile::{TempDir, tempdir};

const DASHBOARD_QUOTA_RECOVERY_TEST_KEY_ID: &str = "dashboard-quota-recovery-key";
const DASHBOARD_QUOTA_RECOVERY_TEST_PRE_WINDOW_SECS: i64 = 24 * 60 * 60;

async fn dashboard_quota_recovery_store() -> (TempDir, std::sync::Arc<KeyStore>, SummaryWindowBounds)
{
    dashboard_quota_recovery_store_with_time(BackendTime::system()).await
}

async fn dashboard_quota_recovery_store_with_time(
    backend_time: BackendTime,
) -> (TempDir, std::sync::Arc<KeyStore>, SummaryWindowBounds) {
    let temp_dir = tempdir().expect("create temp directory");
    let db_path = temp_dir.path().join("dashboard-quota-recovery.db");
    let store = std::sync::Arc::new(
        KeyStore::new_with_time(&db_path.to_string_lossy(), backend_time)
            .await
            .expect("create key store"),
    );
    sqlx::query(
        r#"
        INSERT INTO api_keys (id, api_key, status, created_at, status_changed_at)
        VALUES ($1, $2, 'active', 0, 0)
        "#,
    )
    .bind(DASHBOARD_QUOTA_RECOVERY_TEST_KEY_ID)
    .bind("tvly-dashboard-quota-recovery-key")
    .execute(store.pg().expect("pg pool"))
    .await
    .expect("insert quota recovery key");

    let bounds = SummaryWindowBounds {
        today_start: 800,
        today_end: 1_000,
        today_period_end: 1_000,
        yesterday_start: 500,
        yesterday_end: 800,
        month_start: 0,
        month_quota_charge_start: 0,
        month_period_end: 1_000,
        previous_month_start: -1_000,
        previous_month_end: 0,
    };
    (temp_dir, store, bounds)
}

async fn insert_dashboard_quota_recovery_sample(
    store: &KeyStore,
    captured_at: i64,
    quota_remaining: i64,
) {
    insert_dashboard_quota_recovery_sample_for_key(
        store,
        DASHBOARD_QUOTA_RECOVERY_TEST_KEY_ID,
        captured_at,
        quota_remaining,
    )
    .await;
}

async fn insert_dashboard_quota_recovery_sample_for_key(
    store: &KeyStore,
    key_id: &str,
    captured_at: i64,
    quota_remaining: i64,
) {
    sqlx::query(
        r#"
        INSERT INTO api_key_quota_sync_samples (
            key_id, quota_limit, quota_remaining, captured_at, source
        ) VALUES ($1, 1000, $2, $3, 'test')
        "#,
    )
    .bind(key_id)
    .bind(quota_remaining)
    .bind(captured_at)
    .execute(store.pg().expect("pg pool"))
    .await
    .expect("insert quota sample");
}

async fn insert_dashboard_quota_recovery_key(store: &KeyStore, key_id: &str) {
    sqlx::query(
        r#"
        INSERT INTO api_keys (id, api_key, status, created_at, status_changed_at)
        VALUES ($1, $2, 'active', 0, 0)
        "#,
    )
    .bind(key_id)
    .bind(format!("tvly-{key_id}"))
    .execute(store.pg().expect("pg pool"))
    .await
    .expect("insert quota recovery key");
}

async fn insert_dashboard_quota_recovery_bulk_samples(
    store: &KeyStore,
    captured_at: i64,
    count: i64,
    starting_remaining: i64,
) {
    sqlx::query(
        r#"
        INSERT INTO api_key_quota_sync_samples (
            key_id, quota_limit, quota_remaining, captured_at, source
        )
        SELECT $1, 1000, $2 - g, $3, 'test'
        FROM generate_series(1, $4) AS g
        "#,
    )
    .bind(DASHBOARD_QUOTA_RECOVERY_TEST_KEY_ID)
    .bind(starting_remaining)
    .bind(captured_at)
    .bind(count)
    .execute(store.pg().expect("pg pool"))
    .await
    .expect("insert bulk quota samples");
}

async fn seed_dashboard_quota_recovery_samples(store: &KeyStore, sample_count: i64) {
    insert_dashboard_quota_recovery_sample(store, 100, 1_000).await;
    for offset in 0..sample_count {
        insert_dashboard_quota_recovery_sample(store, 500 + offset, 999 - offset).await;
    }
}

#[tokio::test]
#[ignore = "drives the SQLite cooperative read-deadline hook, which no longer exists after the PostgreSQL cutover"]
async fn dashboard_quota_recovery_resumes_a_private_draft_after_native_deadline() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    seed_dashboard_quota_recovery_samples(&store, 65).await;
    store.sqlite_runtime().expect("sqlite runtime").force_cooperative_query_deadline_after_reads_for_test(2);

    let select_trace = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recovered = with_dashboard_quota_recovery_select_trace(
        std::sync::Arc::clone(&select_trace),
        store.fetch_dashboard_quota_charge_read_model(bounds, 0),
    )
    .await;
    let recovered = recovered.expect("the same builder resumes after a native deadline");
    assert_eq!(recovered.watermark.source_id, 66);
    assert_eq!(
        recovered.snapshot.month.upstream_actual_credits,
        65,
        "recovered quota snapshot: {:?}",
        recovered.snapshot,
    );
    let select_trace = select_trace.lock().expect("quota recovery select trace");
    assert!(!select_trace.is_empty(), "recovery must execute at least one round");
    assert!(
        select_trace.iter().all(|count| *count <= 8),
        "every recovery round must start at most eight SELECTs: {select_trace:?}",
    );
}

#[tokio::test]
async fn dashboard_quota_recovery_resumes_after_one_backend_second() {
    let (backend_time, _manual_time) = BackendTime::manual_from_ts(1_700_000_000);
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store_with_time(backend_time).await;
    insert_dashboard_quota_recovery_bulk_samples(&store, 500, 1_025, 2_000).await;
    let select_trace = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recovery_store = std::sync::Arc::clone(&store);
    let recovery_trace = std::sync::Arc::clone(&select_trace);
    let started_at = tokio::time::Instant::now();
    let recovery = tokio::spawn(async move {
        with_dashboard_quota_recovery_select_trace(
            recovery_trace,
            recovery_store.fetch_dashboard_quota_charge_read_model(bounds, 0),
        )
        .await
    });

    let recovered = tokio::time::timeout(Duration::from_secs(5), recovery)
        .await
        .expect("the same builder resumes after one backend second")
        .expect("join quota recovery")
        .expect("recover quota model after one backend second");
    assert!(
        started_at.elapsed() >= Duration::from_millis(900),
        "recovery must yield for the one-second resume delay",
    );
    assert_eq!(recovered.snapshot.month.upstream_actual_credits, 1_024);
    let select_trace = select_trace.lock().expect("quota recovery select trace");
    assert!(select_trace.len() >= 2, "recovery must use more than one round");
    assert!(select_trace.iter().all(|count| *count <= 8));
}

#[tokio::test]
async fn dashboard_quota_recovery_window_guard_uses_backend_clock() {
    let (backend_time, manual_time) = BackendTime::manual_from_ts(1_700_000_000);
    let (_temp_dir, store, _bounds) = dashboard_quota_recovery_store_with_time(backend_time).await;
    let now = store.backend_time.local_now();
    let today_start = start_of_local_day_utc_ts(now);
    let today_end = now.timestamp().saturating_add(1);
    let yesterday_start = previous_local_day_start_utc_ts(now);
    let month_start = start_of_local_month_utc_ts(now);
    let bounds = SummaryWindowBounds {
        today_start,
        today_end,
        today_period_end: next_local_day_start_utc_ts(today_start),
        yesterday_start,
        yesterday_end: yesterday_start.saturating_add(today_end.saturating_sub(today_start)),
        month_start,
        month_quota_charge_start: month_start,
        month_period_end: shift_local_month_start_utc_ts(month_start, 1),
        previous_month_start: previous_local_month_start_utc_ts(now),
        previous_month_end: month_start,
    };

    assert!(store.dashboard_quota_recovery_bounds_are_current(bounds));
    manual_time.set_now_ts(today_start.saturating_add(86_400).saturating_add(1));
    assert!(!store.dashboard_quota_recovery_bounds_are_current(bounds));
}

#[tokio::test]
async fn dashboard_quota_source_probe_defers_after_future_page_budget() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    insert_dashboard_quota_recovery_sample(&store, 500, 999).await;
    for offset in 0..(DASHBOARD_QUOTA_SOURCE_PAGE_SIZE * DASHBOARD_QUOTA_SOURCE_MAX_PAGES as i64) {
        insert_dashboard_quota_recovery_sample(&store, 1_000 + offset, 998 - offset).await;
    }

    let result = tokio::time::timeout(
        Duration::from_secs(2),
        store.fetch_dashboard_quota_sample_watermark(bounds.today_end),
    )
    .await
    .expect("source probe must have a whole-operation page budget");

    assert!(
        matches!(
            result,
            Err(ProxyError::Deferred { operation, ref reason })
                if operation == "dashboard_quota_read" && reason == "read_budget"
        ),
        "future samples spanning multiple keyset pages must defer instead of extending the probe: {result:?}"
    );
}

#[tokio::test]
async fn dashboard_quota_recovery_paginates_and_excludes_samples_after_today_end() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    insert_dashboard_quota_recovery_bulk_samples(&store, 500, 1_025, 2_000).await;
    for offset in 0..33 {
        insert_dashboard_quota_recovery_sample(&store, 1_000 + offset, 934 - offset).await;
    }

    let model = store
        .fetch_dashboard_quota_charge_read_model(bounds, 3)
        .await
        .expect("recover every bounded quota page");

    assert_eq!(model.watermark.source_id, 1_025);
    assert_eq!(model.watermark.source_captured_at, 500);
    assert_eq!(model.watermark.source_count, 1_025);
    assert_eq!(model.snapshot.month.upstream_actual_credits, 1_024);
    assert_eq!(model.snapshot.month.latest_sync_at, Some(500));
    assert_eq!(model.snapshot.month.sampled_key_count, 1);
    assert_eq!(model.snapshot.month.stale_key_count, 3);
}

#[tokio::test]
async fn dashboard_quota_recovery_uses_history_only_for_missing_pre_window_baselines() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    let key_b = "dashboard-quota-recovery-key-b";
    let key_c = "dashboard-quota-recovery-key-c";
    insert_dashboard_quota_recovery_key(&store, key_b).await;
    insert_dashboard_quota_recovery_key(&store, key_c).await;

    // The regular pre-window probe can satisfy the primary key directly.
    insert_dashboard_quota_recovery_sample(&store, 499, 1_000).await;
    insert_dashboard_quota_recovery_sample(&store, 500, 990).await;

    // Key B's predecessor is outside the former 24h pre-window probe, so recovery must use
    // the indexed historical fallback before deciding whether it is empty.
    let historical_at = bounds
        .yesterday_start
        .min(bounds.month_quota_charge_start)
        .saturating_sub(DASHBOARD_QUOTA_RECOVERY_TEST_PRE_WINDOW_SECS)
        .saturating_sub(1);
    insert_dashboard_quota_recovery_sample_for_key(&store, key_b, historical_at, 2_000).await;
    insert_dashboard_quota_recovery_sample_for_key(&store, key_b, 500, 1_950).await;

    // Key C has no predecessor even after the historical fallback, so it is
    // explicitly retained as an empty baseline and contributes no charge.
    insert_dashboard_quota_recovery_sample_for_key(&store, key_c, 500, 300).await;

    let model = store
        .fetch_dashboard_quota_charge_read_model(bounds, 0)
        .await
        .expect("recover bounded and historical baselines");

    assert_eq!(
        model.snapshot.month.upstream_actual_credits,
        60,
        "Key B must include its historical predecessor while Key C remains empty",
    );
    assert_eq!(model.snapshot.month.sampled_key_count, 3);
}

#[tokio::test]
async fn dashboard_quota_recovery_uses_the_latest_duplicate_pre_window_baseline() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    for offset in 0..40_i64 {
        insert_dashboard_quota_recovery_sample(
            &store,
            -100,
            2_000 - offset,
        )
        .await;
    }
    insert_dashboard_quota_recovery_sample(&store, 500, 1_000).await;

    let select_trace = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let model = with_dashboard_quota_recovery_select_trace(
        std::sync::Arc::clone(&select_trace),
        store.fetch_dashboard_quota_charge_read_model(bounds, 0),
    )
    .await
    .expect("recover a baseline page across bounded rounds");

    assert_eq!(model.snapshot.month.upstream_actual_credits, 961);
    let select_trace = select_trace.lock().expect("quota recovery select trace");
    assert!(select_trace.iter().all(|count| *count <= 8));
}

#[tokio::test]
async fn dashboard_quota_recovery_defers_when_source_changes_on_every_staged_page() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    seed_dashboard_quota_recovery_samples(&store, 1).await;
    let mut next_pause = Some(store.install_dashboard_overview_read_pause().await);
    let recovery_store = std::sync::Arc::clone(&store);
    let recovery = tokio::spawn(async move {
        recovery_store
            .fetch_dashboard_quota_charge_read_model(bounds, 0)
            .await
    });

    for attempt in 0..DASHBOARD_QUOTA_RECOVERY_MAX_ATTEMPTS {
        let pause = next_pause
            .take()
            .expect("each restart stages a page before its source check");
        tokio::time::timeout(Duration::from_secs(2), pause.wait_until_arrived())
            .await
            .expect("recovery staged a page");
        insert_dashboard_quota_recovery_sample(&store, 600 + attempt as i64, 998 - attempt as i64)
            .await;
        pause.release();
        if attempt + 1 < DASHBOARD_QUOTA_RECOVERY_MAX_ATTEMPTS {
            next_pause = Some(store.install_dashboard_overview_read_pause().await);
        }
    }

    let result = tokio::time::timeout(Duration::from_secs(2), recovery)
        .await
        .expect("recovery must stop after a bounded number of source changes")
        .expect("join quota recovery");
    assert!(
        matches!(
            result,
            Err(ProxyError::Deferred { operation, ref reason })
                if operation == "dashboard_quota_read" && reason == "read_budget"
        ),
        "recovery must defer rather than restart forever when every staged page changes source: {result:?}"
    );
}

#[tokio::test]
async fn dashboard_quota_recovery_restarts_after_an_out_of_order_backfill() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    seed_dashboard_quota_recovery_samples(&store, 65).await;
    let pause = store.install_dashboard_overview_read_pause().await;
    let recovery_store = std::sync::Arc::clone(&store);
    let mut recovery = tokio::spawn(async move {
        recovery_store
            .fetch_dashboard_quota_charge_read_model(bounds, 0)
            .await
    });

    tokio::time::timeout(Duration::from_secs(2), pause.wait_until_arrived())
        .await
        .expect("recovery staged its first page");
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut recovery)
            .await
            .is_err(),
        "a staged model must not finish before its source revision is rechecked"
    );
    insert_dashboard_quota_recovery_sample(&store, 520, 978).await;
    pause.release();

    let model = tokio::time::timeout(Duration::from_secs(2), recovery)
        .await
        .expect("recovery restarts after the source changes")
        .expect("join quota recovery")
        .expect("rebuild from the new source watermark");
    let watermark = store
        .fetch_dashboard_quota_sample_watermark(bounds.today_end)
        .await
        .expect("read final source watermark");
    assert_eq!(model.watermark, watermark);
    assert_eq!(model.snapshot.month.upstream_actual_credits, 65);
}

#[tokio::test]
async fn dashboard_quota_recovery_cancellation_leaves_no_partial_stage_to_reuse() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    seed_dashboard_quota_recovery_samples(&store, 65).await;
    let pause = store.install_dashboard_overview_read_pause().await;
    let recovery_store = std::sync::Arc::clone(&store);
    let recovery = tokio::spawn(async move {
        recovery_store
            .fetch_dashboard_quota_charge_read_model(bounds, 0)
            .await
    });

    tokio::time::timeout(Duration::from_secs(2), pause.wait_until_arrived())
        .await
        .expect("recovery staged its first page before cancellation");
    recovery.abort();
    assert!(recovery.await.is_err(), "recovery task was cancelled");
    pause.release();

    let restarted = store
        .fetch_dashboard_quota_charge_read_model(bounds, 0)
        .await
        .expect("a new recovery starts from an empty stage after cancellation");
    assert_eq!(restarted.watermark.source_id, 66);
    assert_eq!(restarted.snapshot.month.upstream_actual_credits, 65);
}

#[tokio::test]
#[ignore = "SQLite-specific: asserts SQLite EXPLAIN QUERY PLAN output, which PostgreSQL does not produce"]
async fn dashboard_quota_recovery_queries_use_existing_indexes() {
    let (_temp_dir, store, _bounds) = dashboard_quota_recovery_store().await;
    seed_dashboard_quota_recovery_samples(&store, 1).await;

    let window_plan = explain_dashboard_quota_recovery_window_query(&store).await;
    assert_dashboard_quota_recovery_index_plan(
        &window_plan,
        "idx_api_key_quota_sync_samples_captured",
        "window keyset",
    );

    let window_cursor_plan = explain_dashboard_quota_recovery_window_cursor_query(&store).await;
    assert_dashboard_quota_recovery_index_plan(
        &window_cursor_plan,
        "idx_api_key_quota_sync_samples_captured",
        "window keyset cursor",
    );

    let baseline_timestamp_plan =
        explain_dashboard_quota_recovery_baseline_timestamp_query(&store).await;
    assert_dashboard_quota_recovery_index_plan(
        &baseline_timestamp_plan,
        "idx_api_key_quota_sync_samples_key_captured",
        "baseline timestamp",
    );

    let baseline_page_plan = explain_dashboard_quota_recovery_baseline_page_query(&store).await;
    assert_dashboard_quota_recovery_index_plan(
        &baseline_page_plan,
        "idx_api_key_quota_sync_samples_key_captured",
        "baseline page",
    );

    let source_id_plan = explain_dashboard_quota_recovery_source_id_query(&store).await;
    assert!(
        source_id_plan.contains("INTEGER PRIMARY KEY"),
        "source revision keyset missed rowid access: {source_id_plan}"
    );
    assert!(
        !source_id_plan.contains("SCAN api_key_quota_sync_samples"),
        "source revision keyset scanned quota samples: {source_id_plan}"
    );

    let source_timestamp_plan =
        explain_dashboard_quota_recovery_source_timestamp_query(&store).await;
    assert_dashboard_quota_recovery_index_plan(
        &source_timestamp_plan,
        "idx_api_key_quota_sync_samples_captured",
        "source timestamp",
    );
}

async fn explain_dashboard_quota_recovery_window_query(store: &KeyStore) -> String {
    sqlx::query(
        r#"
        EXPLAIN QUERY PLAN
        SELECT id, key_id, quota_remaining, captured_at
        FROM api_key_quota_sync_samples INDEXED BY idx_api_key_quota_sync_samples_captured
        WHERE captured_at >= $1 AND captured_at < $2 AND id <= $3
        ORDER BY captured_at DESC, key_id ASC, id ASC
        LIMIT $4
        "#,
    )
    .bind(500_i64)
    .bind(1_000_i64)
    .bind(2_i64)
    .bind(32_i64)
    .fetch_all(store.pg().expect("pg pool"))
    .await
    .expect("explain quota recovery window query")
    .iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect::<Vec<_>>()
    .join("\n")
}

async fn explain_dashboard_quota_recovery_window_cursor_query(store: &KeyStore) -> String {
    sqlx::query(
        r#"
        EXPLAIN QUERY PLAN
        SELECT id, key_id, quota_remaining, captured_at
        FROM api_key_quota_sync_samples INDEXED BY idx_api_key_quota_sync_samples_captured
        WHERE captured_at >= $1
          AND captured_at < $2
          AND id <= $3
          AND (
            captured_at < $4
            OR (
                captured_at = $5
                AND (key_id > $6 OR (key_id = $7 AND id > $8))
            )
          )
        ORDER BY captured_at DESC, key_id ASC, id ASC
        LIMIT $9
        "#,
    )
    .bind(500_i64)
    .bind(1_000_i64)
    .bind(2_i64)
    .bind(550_i64)
    .bind(550_i64)
    .bind(DASHBOARD_QUOTA_RECOVERY_TEST_KEY_ID)
    .bind(DASHBOARD_QUOTA_RECOVERY_TEST_KEY_ID)
    .bind(1_i64)
    .bind(32_i64)
    .fetch_all(store.pg().expect("pg pool"))
    .await
    .expect("explain quota recovery window cursor query")
    .iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect::<Vec<_>>()
    .join("\n")
}

async fn explain_dashboard_quota_recovery_baseline_timestamp_query(store: &KeyStore) -> String {
    sqlx::query(
        r#"
        EXPLAIN QUERY PLAN
        SELECT captured_at
        FROM api_key_quota_sync_samples INDEXED BY idx_api_key_quota_sync_samples_key_captured
        WHERE key_id = $1 AND captured_at < $2 AND id <= $3
        ORDER BY captured_at DESC
        LIMIT $4
        "#,
    )
    .bind(DASHBOARD_QUOTA_RECOVERY_TEST_KEY_ID)
    .bind(500_i64)
    .bind(2_i64)
    .bind(1_i64)
    .fetch_all(store.pg().expect("pg pool"))
    .await
    .expect("explain quota recovery baseline timestamp query")
    .iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect::<Vec<_>>()
    .join("\n")
}

async fn explain_dashboard_quota_recovery_baseline_page_query(store: &KeyStore) -> String {
    sqlx::query(
        r#"
        EXPLAIN QUERY PLAN
        SELECT id, key_id, quota_remaining, captured_at
        FROM api_key_quota_sync_samples INDEXED BY idx_api_key_quota_sync_samples_key_captured
        WHERE key_id = $1 AND captured_at = $2 AND id > $3 AND id <= $4
        ORDER BY id ASC
        LIMIT $5
        "#,
    )
    .bind(DASHBOARD_QUOTA_RECOVERY_TEST_KEY_ID)
    .bind(100_i64)
    .bind(0_i64)
    .bind(1_i64)
    .bind(32_i64)
    .fetch_all(store.pg().expect("pg pool"))
    .await
    .expect("explain quota recovery baseline page query")
    .iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect::<Vec<_>>()
    .join("\n")
}

async fn explain_dashboard_quota_recovery_source_id_query(store: &KeyStore) -> String {
    sqlx::query(
        r#"
        EXPLAIN QUERY PLAN
        SELECT id, captured_at
        FROM api_key_quota_sync_samples
        WHERE id > 0
        ORDER BY id DESC
        LIMIT $1
        "#,
    )
    .bind(32_i64)
    .fetch_all(store.pg().expect("pg pool"))
    .await
    .expect("explain quota recovery source id query")
    .iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect::<Vec<_>>()
    .join("\n")
}

async fn explain_dashboard_quota_recovery_source_timestamp_query(store: &KeyStore) -> String {
    sqlx::query(
        r#"
        EXPLAIN QUERY PLAN
        SELECT captured_at
        FROM api_key_quota_sync_samples INDEXED BY idx_api_key_quota_sync_samples_captured
        WHERE captured_at < $1
        ORDER BY captured_at DESC, key_id ASC, id ASC
        LIMIT $2
        "#,
    )
    .bind(1_000_i64)
    .bind(1_i64)
    .fetch_all(store.pg().expect("pg pool"))
    .await
    .expect("explain quota recovery source timestamp query")
    .iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect::<Vec<_>>()
    .join("\n")
}

fn assert_dashboard_quota_recovery_index_plan(plan: &str, index: &str, label: &str) {
    assert!(plan.contains(index), "{label} missed {index}: {plan}");
    assert!(
        !plan.contains("SCAN api_key_quota_sync_samples"),
        "{label} scanned quota samples: {plan}"
    );
    assert!(
        !plan.contains("USE TEMP B-TREE"),
        "{label} sorted outside its keyset index: {plan}"
    );
}

#[tokio::test]
async fn dashboard_quota_recovery_window_totals_and_watermark_are_preserved() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    let key_b = "dashboard-quota-recovery-key-b";
    let key_c = "dashboard-quota-recovery-key-c";
    let key_d = "dashboard-quota-recovery-key-d";
    let key_e = "dashboard-quota-recovery-key-e";
    for key in [key_b, key_c, key_d, key_e] {
        insert_dashboard_quota_recovery_key(&store, key).await;
    }

    // Key A: bounded predecessor plus samples in yesterday and today.
    insert_dashboard_quota_recovery_sample(&store, -100, 1_000).await;
    insert_dashboard_quota_recovery_sample(&store, 500, 990).await;
    insert_dashboard_quota_recovery_sample(&store, 700, 980).await;
    insert_dashboard_quota_recovery_sample(&store, 800, 970).await;
    insert_dashboard_quota_recovery_sample(&store, 900, 960).await;

    // Key B: a predecessor outside the former 24h pre-window probe must still be used.
    let historical_at = bounds
        .yesterday_start
        .min(bounds.month_quota_charge_start)
        .saturating_sub(DASHBOARD_QUOTA_RECOVERY_TEST_PRE_WINDOW_SECS)
        .saturating_sub(1);
    insert_dashboard_quota_recovery_sample_for_key(&store, key_b, historical_at, 2_000).await;
    insert_dashboard_quota_recovery_sample_for_key(&store, key_b, 600, 1_990).await;
    insert_dashboard_quota_recovery_sample_for_key(&store, key_b, 800, 1_980).await;

    // Key C: no predecessor; it contributes no charge but still counts as sampled.
    insert_dashboard_quota_recovery_sample_for_key(&store, key_c, 850, 500).await;

    // Key D: the sample at `today_end` is outside every window.
    insert_dashboard_quota_recovery_sample_for_key(&store, key_d, 950, 100).await;
    insert_dashboard_quota_recovery_sample_for_key(&store, key_d, 1_000, 50).await;

    // Key E: duplicate timestamps fold into one chronological group.
    insert_dashboard_quota_recovery_sample_for_key(&store, key_e, -100, 1_000).await;
    insert_dashboard_quota_recovery_sample_for_key(&store, key_e, 900, 990).await;
    insert_dashboard_quota_recovery_sample_for_key(&store, key_e, 900, 985).await;

    let model = store
        .fetch_dashboard_quota_charge_read_model(bounds, 3)
        .await
        .expect("recover the windowed quota model");

    assert!(model.has_same_windows(bounds));
    assert_eq!(model.snapshot.month.upstream_actual_credits, 75);
    assert_eq!(model.snapshot.today.upstream_actual_credits, 45);
    assert_eq!(model.snapshot.yesterday.upstream_actual_credits, 30);
    assert_eq!(model.snapshot.month.sampled_key_count, 5);
    assert_eq!(model.snapshot.today.sampled_key_count, 5);
    assert_eq!(model.snapshot.yesterday.sampled_key_count, 2);
    assert_eq!(model.snapshot.month.latest_sync_at, Some(950));
    assert_eq!(model.snapshot.today.latest_sync_at, Some(950));
    assert_eq!(model.snapshot.yesterday.latest_sync_at, Some(700));
    assert_eq!(model.snapshot.month.stale_key_count, 3);
    assert_eq!(model.watermark.source_captured_at, 950);
    assert_eq!(
        model.watermark,
        store
            .fetch_dashboard_quota_sample_watermark(bounds.today_end)
            .await
            .expect("read the source watermark"),
    );
}

#[tokio::test]
async fn dashboard_quota_recovery_cold_path_uses_bounded_selects() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    insert_dashboard_quota_recovery_bulk_samples(&store, 500, 1_025, 2_000).await;
    let select_trace = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let model = with_dashboard_quota_recovery_select_trace(
        std::sync::Arc::clone(&select_trace),
        store.fetch_dashboard_quota_charge_read_model(bounds, 0),
    )
    .await
    .expect("recover a multi-page window with batched baselines");

    assert_eq!(model.snapshot.month.upstream_actual_credits, 1_024);
    assert_eq!(model.snapshot.month.sampled_key_count, 1);
    assert_eq!(model.watermark.source_id, 1_025);
    assert_eq!(model.watermark.source_captured_at, 500);
    let select_trace = select_trace.lock().expect("quota recovery select trace");
    assert!(
        select_trace.iter().all(|count| *count <= 8),
        "every recovery round must start at most eight SELECTs: {select_trace:?}",
    );
    assert!(
        select_trace.iter().sum::<usize>() <= 16,
        "cold recovery must batch pages and baselines instead of probing each Key: {select_trace:?}",
    );
    assert!(
        select_trace.len() <= 4,
        "cold recovery must not spend a round per page: {select_trace:?}",
    );
}

async fn seed_dashboard_quota_recovery_production_shape(store: &KeyStore) -> i64 {
    const KEY_COUNT: i64 = 491;
    const SAMPLE_COUNT: i64 = 25;
    sqlx::query(
        r#"
        INSERT INTO api_keys (id, api_key, status, created_at, status_changed_at)
        SELECT 'bench-key-' || g, 'tvly-bench-key-' || g, 'active', 0, 0
        FROM generate_series(1, $1) AS g
        "#,
    )
    .bind(KEY_COUNT)
    .execute(store.pg().expect("pg pool"))
    .await
    .expect("seed bench keys");
    sqlx::query(
        r#"
        INSERT INTO api_key_quota_sync_samples (
            key_id, quota_limit, quota_remaining, captured_at, source
        )
        SELECT 'bench-key-' || k, 1000, 1000, -100, 'test'
        FROM generate_series(1, $1) AS k
        "#,
    )
    .bind(KEY_COUNT)
    .execute(store.pg().expect("pg pool"))
    .await
    .expect("seed bench baselines");
    sqlx::query(
        r#"
        INSERT INTO api_key_quota_sync_samples (
            key_id, quota_limit, quota_remaining, captured_at, source
        )
        SELECT 'bench-key-' || k, 1000, 1000 - s, 500 + (s * 19) + (k % 19), 'test'
        FROM generate_series(1, $1) AS k, generate_series(1, $2) AS s
        "#,
    )
    .bind(KEY_COUNT)
    .bind(SAMPLE_COUNT)
    .execute(store.pg().expect("pg pool"))
    .await
    .expect("seed bench samples");
    KEY_COUNT * (SAMPLE_COUNT + 1)
}

#[tokio::test]
#[ignore = "manual cold-path measurement"]
async fn measure_dashboard_quota_recovery_cold_path() {
    let (_temp_dir, store, bounds) = dashboard_quota_recovery_store().await;
    let seeded = seed_dashboard_quota_recovery_production_shape(&store).await;
    let select_trace = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let started_at = tokio::time::Instant::now();
    let model = with_dashboard_quota_recovery_select_trace(
        std::sync::Arc::clone(&select_trace),
        store.fetch_dashboard_quota_charge_read_model(bounds, 0),
    )
    .await
    .expect("recover the production-shaped quota window");
    let elapsed = started_at.elapsed();
    let select_trace = select_trace.lock().expect("quota recovery select trace");
    assert_eq!(model.snapshot.month.sampled_key_count, 491);
    assert_eq!(model.snapshot.month.upstream_actual_credits, 491 * 25);
    assert_eq!(model.watermark.source_id, seeded);
    std::eprintln!(
        "cold_path seeded={seeded} rounds={} selects={} elapsed={:?} month_credits={} sampled_keys={} watermark={:?}",
        select_trace.len(),
        select_trace.iter().sum::<usize>(),
        elapsed,
        model.snapshot.month.upstream_actual_credits,
        model.snapshot.month.sampled_key_count,
        model.watermark,
    );
}
