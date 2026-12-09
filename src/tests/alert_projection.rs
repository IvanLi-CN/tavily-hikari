use super::*;

async fn insert_projected_rate_limit_alert(proxy: &TavilyProxy, token_id: &str, created_at: i64) {
    sqlx::query(
        r#"INSERT INTO users (id, display_name, username, created_at, updated_at)
           VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind("projection-user")
    .bind("Projection User")
    .bind("projection-user")
    .bind(created_at)
    .bind(created_at)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert projection user");
    sqlx::query("INSERT INTO auth_tokens (id, secret, created_at) VALUES ($1, $2, $3)")
        .bind(token_id)
        .bind(format!("secret-{token_id}"))
        .bind(created_at)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("insert projection token");
    sqlx::query(
        "INSERT INTO user_token_bindings (user_id, token_id, created_at, updated_at) VALUES ($1, $2, $3, $4)",
    )
    .bind("projection-user")
    .bind(token_id)
    .bind(created_at)
    .bind(created_at)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("bind projection token");
    sqlx::query(
        r#"INSERT INTO auth_token_logs (
             token_id, method, path, request_kind_key, request_kind_label,
             request_kind_detail, result_status, error_message, key_effect_code,
             binding_effect_code, selection_effect_code, counts_business_quota, created_at
           ) VALUES ($1, 'POST', '/mcp', 'mcp_call', 'MCP call', 'MCP call',
                     'quota_exhausted', 'user request rate limit exceeded on rolling 5m window (limit 25, used 25)',
                     'none', 'none', 'none', 0, $2)"#,
    )
    .bind(token_id)
    .bind(created_at)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert projection alert");
}

async fn advance_alert_projection_until(proxy: &TavilyProxy, projected_events: i64) {
    let mut outcomes = Vec::new();
    for _ in 0..48 {
        let dashboard_dirty = proxy
            .advance_dashboard_alert_projection_slice()
            .await
            .expect("advance alert projection slice");
        outcomes.push(format!("dashboard_dirty={dashboard_dirty}"));
        if !dashboard_dirty {
            // Production retries a deferred slice on a later scheduler wake.
            // Keep this helper from spinning against a lazy pool in tests.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let status = proxy
            .dashboard_alert_projection_status()
            .await
            .expect("read projection coverage");
        let event_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observability.dashboard_alert_projection_events",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("count projected alert events");
        if event_count == projected_events && status.coverage == "ok" {
            return;
        }
    }
    let status = proxy
        .dashboard_alert_projection_status()
        .await
        .expect("read final projection coverage");
    let event_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM observability.dashboard_alert_projection_events")
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("count final projected alert events");
    panic!(
        "alert projection did not converge: expected {projected_events} events, got {event_count} ({}) after {outcomes:?}",
        status.coverage,
    );
}

async fn warm_projected_alert_groups_for_token_until_published(
    proxy: &TavilyProxy,
    token_id: &str,
) -> PaginatedAlertGroups {
    for _ in 0..160 {
        match proxy
            .key_store
            .fetch_admin_alert_groups_page_for_operation(
                None,
                None,
                None,
                None,
                Some(token_id),
                None,
                &[],
                1,
                20,
                DbOperation::AdminAlertsCacheWarm,
            )
            .await
        {
            Ok(groups) => return groups,
            Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                ..
            }) => {
                tokio::task::yield_now().await;
            }
            Err(error) => panic!("canonical Groups build failed: {error}"),
        }
    }
    panic!("canonical Groups build did not publish within its bounded slices");
}

async fn warm_canonical_alert_groups_until_published(proxy: &TavilyProxy) -> PaginatedAlertGroups {
    for _ in 0..160 {
        match proxy
            .key_store
            .fetch_admin_alert_groups_page_for_operation(
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                1,
                20,
                DbOperation::AdminAlertsCacheWarm,
            )
            .await
        {
            Ok(groups) => return groups,
            // The controller owns the multi-slice build; a caller retries every
            // `admin_alerts_cache_warm` defer (`in progress`, a replaced staged
            // generation, or a moved source fence) until it publishes.
            Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                ..
            }) => {
                tokio::task::yield_now().await;
            }
            Err(error) => panic!("canonical Groups build failed: {error}"),
        }
    }
    panic!("canonical Groups build did not publish within its bounded slices");
}

#[tokio::test]
async fn admin_alerts_canonical_groups_payload_read_handles_exact_chunk_boundaries() {
    let db_path = temp_db_path("alert-canonical-groups-payload-boundaries");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_556_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-payload-boundaries".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let source_fence = proxy
        .key_store
        .admin_alerts_canonical_warm_projection_fence()
        .await
        .expect("read source fence");
    let snapshot = AdminAlertsCanonicalSnapshot {
        build_generation: 7,
        projection_revision: 1,
        source_fence,
    };
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_groups_state \
            SET active_generation = $1, active_projection_revision = $2, \
                source_recent_generation = $3, source_history_generation = $4, \
                build_generation = 0, build_phase = 'idle' \
          WHERE singleton = 1",
    )
    .bind(snapshot.build_generation)
    .bind(snapshot.projection_revision)
    .bind(snapshot.source_fence.0)
    .bind(snapshot.source_fence.1)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed active canonical groups owner");

    for (position, chunk_count) in [(1_i64, 16_i64), (2_i64, 32_i64)] {
        let payload = (0..chunk_count)
            .map(|chunk| format!("{chunk:02}"))
            .collect::<String>();
        for chunk_position in 0..chunk_count {
            sqlx::query(
                "INSERT INTO observability.admin_alert_canonical_group_payload_chunks \
                       (build_generation, position, chunk_position, payload_chunk) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(snapshot.build_generation)
            .bind(position)
            .bind(chunk_position)
            .bind(format!("{chunk_position:02}"))
            .execute(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("seed canonical group payload chunk");
        }

        let mut deferred = 0;
        let actual = loop {
            match proxy
                .key_store
                .read_admin_alert_canonical_group_payload_chunks(snapshot, position, None)
                .await
            {
                Ok(payload) => break payload,
                Err(ProxyError::Deferred { ref reason, .. })
                    if reason == "groups_build_in_progress" =>
                {
                    deferred += 1;
                    assert!(deferred <= 12, "payload read did not converge");
                    continue;
                }
                Err(error) => panic!("payload read failed: {error}"),
            }
        };
        assert_eq!(actual, payload);
        proxy
            .key_store
            .clear_admin_alert_canonical_group_payload_read(snapshot, position)
            .await
            .expect("clear completed payload read");
    }

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_bounds_display_diagnostics_without_mutating_raw_log() {
    let db_path = temp_db_path("alert-projection-display-diagnostic-boundary");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_556_050;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-display-diagnostic-boundary".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "projection-display-boundary-token", now).await;
    let raw_error = "x".repeat(4 * 1024);
    sqlx::query("UPDATE auth_token_logs SET error_message = $1")
        .bind(&raw_error)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed an oversized raw diagnostic");

    advance_alert_projection_until(&proxy, 1).await;
    let projected_payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM observability.dashboard_alert_projection_events LIMIT 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the normalized display projection");
    let projected_value = serde_json::from_str::<serde_json::Value>(&projected_payload)
        .expect("parse projection payload");
    let projected_error = projected_value
        .get("error_message")
        .and_then(serde_json::Value::as_str)
        .expect("projection retains a display diagnostic");
    assert!(projected_error.chars().count() <= 1025);
    let persisted_raw_error: String =
        sqlx::query_scalar("SELECT error_message FROM auth_token_logs LIMIT 1")
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("read the authoritative raw diagnostic");
    assert_eq!(persisted_raw_error, raw_error);

    // Simulate a legacy projection row written before the display boundary
    // existed. Rebuilding canonical Groups must compact the derived copy
    // without mutating the authoritative raw diagnostic.
    let mut legacy_payload = serde_json::from_str::<serde_json::Value>(&projected_payload)
        .expect("parse the normalized projection payload");
    legacy_payload["error_message"] = serde_json::Value::String("legacy".repeat(32 * 1024));
    let legacy_payload = serde_json::to_string(&legacy_payload).expect("serialize legacy payload");
    sqlx::query("UPDATE observability.dashboard_alert_projection_events SET payload_json = $1")
        .bind(&legacy_payload)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a legacy oversized projection payload");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_revision_state SET revision = revision + 1 WHERE singleton = 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the projection revision for the legacy row");
    let groups = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(groups.total, 1);
    let sidecar_payload_bytes: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(LENGTH(payload_json))::BIGINT, 0) \
           FROM observability.admin_alert_canonical_group_events",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("measure compact canonical sidecar payload");
    assert!(
        sidecar_payload_bytes <= 64 * 1024,
        "canonical sidecar must never repeat an oversized legacy payload: {sidecar_payload_bytes}"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_reclaims_rows_outside_its_32_day_retention_window() {
    let db_path = temp_db_path("alert-projection-retention-window");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_556_100;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-retention-window".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    sqlx::query(
        r#"INSERT INTO observability.dashboard_alert_projection_events
               (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at)
           VALUES ('auth_token_log', 'expired-alert', $1, 'atl:expired', '{}', $2)"#,
    )
    .bind(now - 33 * 24 * 60 * 60)
    .bind(now)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed an expired projected alert");

    let warm_events = proxy
        .key_store
        .fetch_admin_alert_events_page(None, None, None, None, None, None, &[], 1, 20)
        .await
        .expect("read the retention-bounded canonical events page");
    assert!(warm_events.items.is_empty());
    assert_eq!(warm_events.total, 0);

    let outcome = advance_alert_projection_slice_until_admitted(&proxy).await;
    assert!(matches!(
        outcome,
        AlertProjectionSliceOutcome::Advanced { .. }
    ));
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM observability.dashboard_alert_projection_events")
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("count retained projection rows");
    assert_eq!(remaining, 0);

    let catalog = proxy
        .key_store
        .fetch_admin_alert_catalog_for_operation(DbOperation::AdminAlertsCacheWarm)
        .await
        .expect("read the retention-bounded alert catalog");
    assert_eq!(catalog.retention_days, 32);

    insert_projected_rate_limit_alert(&proxy, "projection-retention-current-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    let current_payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM observability.dashboard_alert_projection_events LIMIT 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read a current projection payload for canonical Events");
    for (source_id, occurred_at) in [
        ("canonical-expired", now - 33 * 24 * 60 * 60),
        ("canonical-current", now),
    ] {
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_group_events
                   (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                    partition_key, payload_json)
               VALUES (77, 'auth_token_log', $1, $2, $3, 'retention', $4)
            "#,
        )
        .bind(source_id)
        .bind(occurred_at)
        .bind(format!("atl:{source_id}"))
        .bind(&current_payload)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed canonical Events retention rows");
    }
    let canonical_events = proxy
        .key_store
        .fetch_admin_alert_events_page_for_canonical_snapshot(77, 1, 20)
        .await
        .expect("read canonical Events within retention window");
    assert_eq!(canonical_events.total, 1);

    insert_projected_rate_limit_alert(
        &proxy,
        "projection-retention-expired-source-token",
        now - 33 * 24 * 60 * 60,
    )
    .await;
    let raw_fallback = proxy
        .key_store
        .fetch_alert_events_page(
            None,
            None,
            None,
            None,
            Some("projection-retention-expired-source-token"),
            None,
            &[],
            1,
            20,
        )
        .await
        .expect("read the retention-bounded fallback");
    assert!(raw_fallback.items.is_empty());

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

async fn advance_alert_projection_slice_until_admitted(
    proxy: &TavilyProxy,
) -> AlertProjectionSliceOutcome {
    for _ in 0..48 {
        let outcome = proxy
            .key_store
            .advance_alert_projection_slice()
            .await
            .expect("advance alert projection slice");
        if !matches!(outcome, AlertProjectionSliceOutcome::Deferred { .. }) {
            return outcome;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("alert projection remained admission-deferred");
}

async fn refresh_alert_projection_observation_until_admitted(proxy: &TavilyProxy) {
    for _ in 0..48 {
        if proxy
            .refresh_dashboard_alert_projection_observation()
            .await
            .expect("refresh idle projection observation")
        {
            return;
        }
        // The maintenance admission policy can defer immediately after the
        // foreground state reads in this test.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("idle projection observation remained admission-deferred");
}

async fn advance_alert_projection_until_full_coverage(proxy: &TavilyProxy) {
    let mut outcomes = Vec::new();
    for _ in 0..48 {
        let outcome = advance_alert_projection_slice_until_admitted(proxy).await;
        outcomes.push(format!("{outcome:?}"));
        let status = proxy
            .dashboard_alert_projection_status()
            .await
            .expect("read projection coverage");
        if status.coverage == "ok" {
            return;
        }
    }
    let status = proxy
        .dashboard_alert_projection_status()
        .await
        .expect("read final projection coverage");
    panic!(
        "alert projection history did not converge: {} after {outcomes:?}",
        status.coverage
    );
}

async fn refresh_projected_recent_alerts_until_fresh(proxy: &TavilyProxy) -> RecentAlertsSummary {
    let mut last_summary = None;
    for _ in 0..48 {
        proxy
            .key_store
            .refresh_dashboard_alert_projection_summary()
            .await
            .expect("refresh materialized recent-alert summary");
        let summary = proxy
            .recent_alerts_summary(24)
            .await
            .expect("read materialized recent-alert summary");
        if !summary.stale {
            return summary;
        }
        last_summary = Some(summary);
        // Bulk admission may legitimately defer one materialization attempt.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!(
        "materialized recent-alert summary remained stale after bounded retries: {last_summary:?}"
    );
}

#[tokio::test]
async fn alert_projection_cursor_replays_tail_without_duplicates() {
    let db_path = temp_db_path("alert-projection-tail");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_500_000;
    let (backend_time, clock) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-tail".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "projection-token-a", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    clock.set_now_ts(now + 60);
    proxy
        .refresh_dashboard_alert_projection_observation()
        .await
        .expect("refresh initial projection observation before materializing the summary");
    let initial = refresh_projected_recent_alerts_until_fresh(&proxy).await;
    assert_eq!(initial.total_events, 1);
    assert_eq!(initial.coverage, "ok");

    drop(proxy);
    let (resumed_time, resumed_clock) = BackendTime::manual_from_ts(now + 61);
    let resumed = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-tail".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        resumed_time,
    )
    .await
    .expect("reopen proxy with projected alert cursor");
    insert_projected_rate_limit_alert(&resumed, "projection-token-b", now + 61).await;
    advance_alert_projection_until(&resumed, 2).await;
    resumed_clock.set_now_ts(now + 121);
    resumed
        .refresh_dashboard_alert_projection_observation()
        .await
        .expect("refresh projection observation before materializing the summary");
    let replayed = refresh_projected_recent_alerts_until_fresh(&resumed).await;
    assert_eq!(replayed.total_events, 2);
    assert!(
        !replayed.stale,
        "replayed summary must be fresh: {replayed:?}"
    );

    drop(resumed);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_materializes_empty_dashboard_summary_without_read_side_aggregation() {
    let db_path = temp_db_path("alert-projection-materialized-empty-summary");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_500_025;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-materialized-empty-summary".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    advance_alert_projection_until_full_coverage(&proxy).await;
    let materialized = refresh_projected_recent_alerts_until_fresh(&proxy).await;
    assert_eq!(materialized.total_events, 0);
    let cached_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.dashboard_alert_projection_recent_summaries WHERE window_hours = 24",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read empty materialized summary row");
    assert_eq!(cached_rows, 1);

    // A missing raw source must not cause Dashboard reads to rebuild the CTE.
    // `CASCADE` drops the maintenance-record foreign key the raw table still owns;
    // the derivation under test must not touch either relation.
    sqlx::query("DROP TABLE auth_token_logs CASCADE")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("remove unused raw alert source");
    let summary = proxy
        .dashboard_recent_alerts_summary(24)
        .await
        .expect("read empty materialized dashboard summary");
    assert_eq!(summary.total_events, 0);
    assert_eq!(summary.coverage, "ok");

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_summary_refresh_is_rate_limited_across_generation_changes() {
    let db_path = temp_db_path("alert-projection-summary-generation-throttle");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_500_040;
    let (backend_time, clock) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-summary-generation-throttle".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "projection-throttle-first", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    let first_computed_at: i64 = sqlx::query_scalar(
        "SELECT computed_at FROM observability.dashboard_alert_projection_recent_summaries WHERE window_hours = 24",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read initial summary timestamp");

    insert_projected_rate_limit_alert(&proxy, "projection-throttle-second", now + 1).await;
    advance_alert_projection_until(&proxy, 2).await;
    assert!(
        !proxy
            .key_store
            .refresh_dashboard_alert_projection_summary()
            .await
            .expect("do not refresh again inside the fixed window")
    );
    let computed_at: i64 = sqlx::query_scalar(
        "SELECT computed_at FROM observability.dashboard_alert_projection_recent_summaries WHERE window_hours = 24",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read throttled summary timestamp");
    assert_eq!(computed_at, first_computed_at);
    let stale = proxy
        .recent_alerts_summary(24)
        .await
        .expect("read stale materialized summary");
    assert!(stale.stale);
    assert_eq!(stale.coverage, "stale");
    assert_eq!(stale.error.as_deref(), Some("summary_refresh_pending"));

    clock.set_now_ts(now + 60);
    let refreshed = refresh_projected_recent_alerts_until_fresh(&proxy).await;
    assert_eq!(refreshed.total_events, 2);
    assert!(!refreshed.stale);

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_materializes_dashboard_summary_before_dashboard_reads() {
    let db_path = temp_db_path("alert-projection-materialized-summary");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_500_050;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-materialized-summary".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "projection-summary-token", now).await;
    for _ in 0..6 {
        let outcome = proxy
            .key_store
            .advance_alert_projection_slice()
            .await
            .expect("advance exact-boundary projection slice");
        if matches!(outcome, AlertProjectionSliceOutcome::Deferred { .. }) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    let materialized = refresh_projected_recent_alerts_until_fresh(&proxy).await;
    assert_eq!(materialized.total_events, 1);
    let cached_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.dashboard_alert_projection_recent_summaries WHERE window_hours = 24",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read materialized summary row");
    assert_eq!(cached_rows, 1);

    // Dashboard reads must not rebuild the alert CTE. The source table is not
    // needed once the tail is idle and the summary has been materialized.
    sqlx::query("DROP TABLE auth_token_logs CASCADE")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("remove raw alert source after projection is idle");
    let summary = proxy
        .dashboard_recent_alerts_summary(24)
        .await
        .expect("read materialized dashboard summary");
    assert_eq!(summary.total_events, 1);
    assert_eq!(summary.coverage, "ok");

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_serves_admin_events_and_groups_after_full_coverage() {
    let db_path = temp_db_path("alert-projection-admin-read-model");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_550_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-admin-read-model".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "projection-admin-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let status = proxy
        .dashboard_alert_projection_status()
        .await
        .expect("read complete projection status");
    assert_eq!(status.coverage, "ok");

    // A complete projection is the administrator read source. Removing the
    // original alert source makes this regression fail if events or groups
    // accidentally rebuild their CTE from auth_token_logs.
    sqlx::query("DROP TABLE auth_token_logs CASCADE")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("remove raw alert source after projection completed");

    let events = proxy
        .alert_events_page(None, None, None, None, None, None, &[], 1, 20)
        .await
        .expect("read projected administrator events");
    assert_eq!(events.total, 1);
    assert_eq!(events.items.len(), 1);
    assert_eq!(events.items[0].source.kind, ALERT_SOURCE_AUTH_TOKEN_LOG);

    let catalog = proxy
        .alert_catalog()
        .await
        .expect("read projected administrator alert catalog");
    assert_eq!(catalog.types.iter().map(|item| item.count).sum::<i64>(), 1);
    assert_eq!(catalog.tokens.len(), 1);

    let groups = proxy
        .alert_groups_page(None, None, None, None, None, None, &[], 1, 20)
        .await
        .expect("read projected administrator groups");
    assert_eq!(groups.total, 1);
    assert_eq!(groups.items.len(), 1);
    assert_eq!(
        groups.items[0].latest_event.source.kind,
        ALERT_SOURCE_AUTH_TOKEN_LOG
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_model_is_generation_fenced() {
    let db_path = temp_db_path("alert-canonical-groups-generation-fence");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-generation-fence".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;

    let expected = proxy
        .key_store
        .fetch_admin_alert_groups_page_for_operation(
            None,
            None,
            None,
            None,
            None,
            None,
            &[],
            1,
            20,
            DbOperation::AdminAlertsRead,
        )
        .await
        .expect("read existing default Groups semantics");
    let groups = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(groups.total, 1);
    assert_eq!(groups.items.len(), 1);
    assert_eq!(
        groups.items[0].children[0].child_events.len(),
        1,
        "ordinary child history remains inline; only oversized history uses the detail loader"
    );
    assert_eq!(
        groups, expected,
        "the canonical model preserves Groups semantics"
    );
    let state: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT active_generation, active_row_count, source_recent_generation, source_history_generation \
         FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read canonical groups state");
    assert!(state.0 > 0, "the complete Groups model must be published");
    assert_eq!(state.1, groups.total);
    assert_eq!(
        (state.2, state.3),
        proxy
            .admin_alerts_canonical_warm_projection_fence()
            .await
            .expect("read source fence"),
        "a published Groups generation must record the exact projection fence"
    );

    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state \
         SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance source generation");
    let rebuilt = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(rebuilt.total, 1);
    let rebuilt_state: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT active_generation, active_row_count, source_recent_generation, source_history_generation \
         FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read rebuilt canonical groups state");
    assert_ne!(rebuilt_state.0, state.0);
    assert_eq!(rebuilt_state.1, rebuilt.total);
    assert_eq!(
        (rebuilt_state.2, rebuilt_state.3),
        proxy
            .admin_alerts_canonical_warm_projection_fence()
            .await
            .expect("read rebuilt source fence")
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_projected_groups_preserve_event_id_tie_breaking() {
    let db_path = temp_db_path("alert-canonical-groups-event-id-tie-break");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_050;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-event-id-tie-break".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-tie-break-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let payload_json: String = sqlx::query_scalar(
        "SELECT payload_json FROM observability.dashboard_alert_projection_events LIMIT 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read a valid projected event payload");

    // Scope the cleanup to this case's own token: the projection tables are shared with every
    // other test in this binary, and a global delete erased their fixtures.
    sqlx::query(
        "DELETE FROM observability.dashboard_alert_projection_events          WHERE (payload_json::jsonb) ->> 'token_id' = $1",
    )
    .bind("canonical-groups-tie-break-token")
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("clear the template projection event");
    for (source_id, row_sort_id) in [
        ("2", "auth_token_log:00000000000000000002"),
        ("10", "auth_token_log:00000000000000000010"),
    ] {
        sqlx::query(
            r#"INSERT INTO observability.dashboard_alert_projection_events
                   (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at)
               VALUES ('auth_token_log', $1, $2, $3, $4, $5)"#,
        )
        .bind(source_id)
        .bind(now)
        .bind(row_sort_id)
        .bind(&payload_json)
        .bind(now)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed same-time projected events");
    }
    let groups = warm_projected_alert_groups_for_token_until_published(
        &proxy,
        "canonical-groups-tie-break-token",
    )
    .await;
    assert_eq!(groups.total, 1);
    let group = groups.items.first().expect("read the canonical group");
    assert_eq!(
        group.latest_event.id, "auth_token_log:2",
        "same-time events use the legacy AlertEventRecord.id tie-breaker"
    );
    let canonical = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(canonical.total, 1);
    assert_eq!(
        canonical
            .items
            .first()
            .expect("read the canonical group")
            .latest_event
            .id,
        "auth_token_log:2",
        "the canonical builder must use the same legacy id tie-breaker"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_keeps_a_staged_build_when_the_source_fence_moves() {
    let db_path = temp_db_path("alert-canonical-groups-inflight-source-fence");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_100;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-inflight-source-fence".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-inflight-fence", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let _active = warm_canonical_alert_groups_until_published(&proxy).await;
    let active_generation: i64 = sqlx::query_scalar(
        "SELECT active_generation FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read active generation");

    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("start a replacement build");
    let first = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the replacement starts with a bounded copy slice");
    assert!(matches!(
        first,
        ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"
    ));
    let staged: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT build_generation, build_projection_revision, build_source_recent_generation, \
                build_source_history_generation \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the staged build fence");
    assert!(
        staged.0 > active_generation,
        "a replacement build is staged"
    );

    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("move the source fence while the build is staged");
    let advanced = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the staged build keeps making bounded slices");
    assert!(
        matches!(
            advanced,
            ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"
        ),
        "a moved source fence must defer the cache publish, not replace the build: {advanced:?}"
    );
    let after: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT build_generation, build_projection_revision, build_source_recent_generation, \
                build_source_history_generation \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the staged build fence after the move");
    assert_eq!(
        after, staged,
        "the staged build must keep the fence captured when it started"
    );

    // Drive slices until the staged generation itself becomes active. The helper above keeps
    // looping until a build matches the live fence, which starts a replacement after this one
    // publishes; the durable state is the only place that still names the staged generation.
    let mut published = None;
    for _ in 0..160 {
        match proxy
            .key_store
            .admin_alert_canonical_groups_page_for_warm()
            .await
        {
            Ok(_) | Err(ProxyError::Deferred { .. }) => {}
            Err(error) => panic!("canonical Groups build failed: {error}"),
        }
        let state: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT build_generation, active_generation, source_recent_generation, \
                    source_history_generation \
               FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read the published build state");
        if state.1 == staged.0 {
            published = Some(state);
            break;
        }
        tokio::task::yield_now().await;
    }
    let published = published.expect("the staged build must publish");
    assert_eq!(
        (published.2, published.3),
        (staged.2, staged.3),
        "the published snapshot records the fence it was built from"
    );
    let rebuilt = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(rebuilt.total, 1);

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

/// The canonical Events snapshot page stays on the published build generation, so a projection
/// slice that lands after the build started cannot mix a newer Events page with the older
/// Catalog and Groups snapshot.
#[tokio::test]
async fn canonical_snapshot_events_stay_on_the_published_build_generation() {
    let db_path = temp_db_path("alert-canonical-events-generation-pin");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_200;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-events-generation-pin".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-events-pin-old", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    let published = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(published.total, 1);
    let build_generation: i64 = sqlx::query_scalar(
        "SELECT active_generation FROM observability.admin_alert_canonical_groups_state \
          WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the published canonical generation");
    let pinned_before = proxy
        .key_store
        .fetch_admin_alert_events_page_for_canonical_snapshot(build_generation, 1, 20)
        .await
        .expect("read the canonical Events page");
    assert_eq!(pinned_before.total, 1);

    insert_projected_rate_limit_alert(&proxy, "canonical-events-pin-new", now + 1).await;
    advance_alert_projection_until(&proxy, 2).await;

    let staged = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await;
    assert!(
        matches!(staged, Err(ProxyError::Deferred { ref reason, .. }) if reason == "groups_build_in_progress")
            || staged.is_ok(),
        "a replacement build must start: {staged:?}"
    );
    let staged_generation: i64 = sqlx::query_scalar(
        "SELECT build_generation FROM observability.admin_alert_canonical_groups_state \
          WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the staged build generation");
    assert!(
        staged_generation > 0,
        "a replacement build must be in progress"
    );

    let live = proxy
        .key_store
        .fetch_default_projected_alert_events_page()
        .await
        .expect("read the live projection page");
    assert_eq!(
        live.total, 2,
        "the live projection advanced past the published build"
    );
    let pinned_after = proxy
        .key_store
        .fetch_admin_alert_events_page_for_canonical_snapshot(build_generation, 1, 20)
        .await
        .expect("read the pinned canonical Events page");
    assert_eq!(
        pinned_after.total, 1,
        "the warm Events value must stay on the published canonical build"
    );
    assert_eq!(
        pinned_after
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>(),
        pinned_before
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>()
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_resets_legacy_rowid_cursor_before_resume() {
    let db_path = temp_db_path("alert-canonical-groups-legacy-cursor");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_300;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-legacy-cursor".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "legacy-cursor-source", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let _active = warm_canonical_alert_groups_until_published(&proxy).await;

    let (revision, recent_generation, history_generation): (i64, i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT revision FROM observability.dashboard_alert_projection_revision_state WHERE singleton = 1),
            (SELECT COALESCE(SUM(generation), 0)::BIGINT FROM observability.dashboard_alert_projection_state),
            (SELECT COALESCE(SUM(generation), 0)::BIGINT FROM observability.dashboard_alert_projection_history_state)",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read source fence");
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_groups_state
            SET build_generation = 99,
                build_projection_revision = $1,
                build_source_recent_generation = $2,
                build_source_history_generation = $3,
                build_cursor_occurred_at = -9223372036854775808,
                build_cursor_row_sort_id = '',
                build_phase = 'copying'
          WHERE singleton = 1",
    )
    .bind(revision)
    .bind(recent_generation)
    .bind(history_generation)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed legacy in-flight cursor");

    let reset = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("legacy rowid cursor must be discarded before resume");
    assert!(matches!(
        reset,
        ProxyError::Deferred { ref reason, .. } if reason == "groups_legacy_cursor_reset"
    ));
    let build_generation: i64 = sqlx::query_scalar(
        "SELECT build_generation FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read discarded legacy build");
    assert_eq!(build_generation, 0);

    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state
            SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("make the resumed build necessary");

    let mut resumed_cursor = (i64::MIN, String::new());
    for _ in 0..4 {
        let _ = proxy
            .key_store
            .admin_alert_canonical_groups_page_for_warm()
            .await;
        resumed_cursor = sqlx::query_as(
            "SELECT build_cursor_occurred_at, build_cursor_row_sort_id
               FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read resumed time cursor");
        if resumed_cursor != (i64::MIN, String::new()) {
            break;
        }
    }
    assert_ne!(
        resumed_cursor,
        (i64::MIN, String::new()),
        "a resumed build must start from the stable time-keyset sentinel"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_model_serves_active_while_reclaiming_retired_generations() {
    let db_path = temp_db_path("alert-canonical-groups-generation-reclaim");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-generation-reclaim".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-reclaim-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let active = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(active.total, 1);
    let (active_generation, active_row_count): (i64, i64) = sqlx::query_as(
        "SELECT active_generation, active_row_count FROM observability.admin_alert_canonical_groups_state \
         WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read active generation");

    // Model rows written before a source-fence rejection are indistinguishable from these
    // retired rows. A live active generation must remain readable while the separate
    // background reclaimer drains those rows in bounded batches.
    for position in 1..=51_i64 {
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_groups (
                   build_generation, position, last_seen, total_count,
                   alert_type, group_id, payload_json
               ) VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
        )
        .bind(active_generation)
        .bind(active_row_count + position)
        .bind(now)
        .bind(1_i64)
        .bind("retired")
        .bind(format!("retired-{position}"))
        .bind("{}")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a retired staged generation");
    }

    let served = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(served, active);
    let has_more = proxy
        .key_store
        .reclaim_admin_alert_canonical_groups_generations()
        .await
        .expect("reclaim the retired generation tail");
    assert!(!has_more, "one bounded batch drains the retired tail");
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_groups \
         WHERE build_generation = $1 AND position > $2",
    )
    .bind(active_generation)
    .bind(active_row_count)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count remaining retired rows");
    assert_eq!(remaining, 0);

    let reclaimed = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(reclaimed, active);
    let retired_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_groups \
         WHERE build_generation = $1 AND position > $2",
    )
    .bind(active_generation)
    .bind(active_row_count)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("confirm retired generations are gone");
    assert_eq!(retired_rows, 0);

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_reclaimer_preserves_inflight_build_generation() {
    let db_path = temp_db_path("alert-canonical-groups-inflight-reclaim");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_500;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-inflight-reclaim".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-inflight-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let active = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(active.total, 1);
    let active_generation: i64 = sqlx::query_scalar(
        "SELECT active_generation FROM observability.admin_alert_canonical_groups_state \
         WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read published Groups generation");

    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state \
         SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the source fence for a replacement build");

    let mut staged_rows = 0;
    for _ in 0..8 {
        let result = proxy
            .key_store
            .fetch_admin_alert_groups_page_for_operation(
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                1,
                20,
                DbOperation::AdminAlertsCacheWarm,
            )
            .await;
        assert!(
            matches!(
                result,
                Err(ProxyError::Deferred { reason, .. }) if reason == "groups_build_in_progress"
            ),
            "each incomplete slice must keep the replacement build staged"
        );
        let current_build_generation: i64 = sqlx::query_scalar(
            "SELECT build_generation FROM observability.admin_alert_canonical_groups_state \
             WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read in-flight Groups generation after a bounded build slice");
        staged_rows = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observability.admin_alert_canonical_groups \
             WHERE build_generation = $1",
        )
        .bind(current_build_generation)
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("count staged Groups rows after a bounded build slice");
        if staged_rows > 0 {
            break;
        }
    }
    let build_generation: i64 = sqlx::query_scalar(
        "SELECT build_generation FROM observability.admin_alert_canonical_groups_state \
         WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read in-flight Groups generation");
    assert!(build_generation > active_generation);
    assert!(
        staged_rows > 0,
        "the replacement must have staged a group row"
    );

    proxy
        .key_store
        .reclaim_admin_alert_canonical_groups_generations()
        .await
        .expect("reclaim retired Groups generations while a build is in flight");
    let retained_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_groups \
         WHERE build_generation = $1",
    )
    .bind(build_generation)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count retained in-flight Groups rows");
    assert_eq!(retained_rows, staged_rows);

    let rebuilt = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(rebuilt, active, "reclaim cannot publish a partial build");

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_aggregate_partition_uses_bounded_reads_without_state_growth()
{
    let db_path = temp_db_path("alert-canonical-groups-partition-slices");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_750;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-partition-slices".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-partition-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let payload_json: String = sqlx::query_scalar(
        "SELECT payload_json FROM observability.dashboard_alert_projection_events LIMIT 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read a valid projected event payload");
    let source_fence = proxy
        .admin_alerts_canonical_warm_projection_fence()
        .await
        .expect("read source fence");
    sqlx::query(
        r#"UPDATE observability.admin_alert_canonical_groups_state
              SET active_generation = 1, active_row_count = 0,
                  build_generation = 2, build_projection_revision = 1,
                  build_source_recent_generation = $1, build_source_history_generation = $2,
                  build_phase = 'aggregating', build_partition_key = 'partition',
                  build_partition_after_key = '',
                  build_partition_cursor_occurred_at = -9223372036854775808,
                  build_partition_cursor_row_sort_id = '',
                  build_partition_events_json = '[]', build_next_position = 1
            WHERE singleton = 1"#,
    )
    .bind(source_fence.0)
    .bind(source_fence.1)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed a resumable aggregate build");
    for index in 0..501_i64 {
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_group_events
                   (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                    partition_key, payload_json)
               VALUES (2, 'auth_token_log', $1, $2, $3, 'partition', $4)"#,
        )
        .bind(format!("partition-source-{index}"))
        .bind(now + index)
        .bind(format!("partition:{index:020}"))
        .bind(&payload_json)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed an aggregate partition event");
    }

    let first = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the completed partition still needs a separate publish slice");
    assert!(
        matches!(
            first,
            ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"
        ),
        "unexpected first aggregate result: {first:?}"
    );
    let (first_cursor, first_complete, first_fragment_position): (i64, i64, i64) = sqlx::query_as(
        "SELECT build_partition_cursor_occurred_at, build_partition_source_complete, \
                build_partition_fragment_next_position \
         FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the first durable aggregate checkpoint");
    assert_eq!((first_cursor, first_complete), (now + 24, 0));
    let first_fragment_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_group_fragments \
         WHERE build_generation = 2 AND partition_key = 'partition'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count persisted aggregate fragments");
    assert!(first_fragment_count >= 1);
    assert_eq!(
        first_fragment_position,
        first_fragment_count + 1,
        "the first accepted slice advances past every independently staged fragment"
    );

    let second = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the next source slice must remain independently resumable");
    assert!(matches!(
        second,
        ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"
    ));
    let (second_cursor, second_complete, second_fragment_position): (i64, i64, i64) =
        sqlx::query_as(
            "SELECT build_partition_cursor_occurred_at, build_partition_source_complete, \
                    build_partition_fragment_next_position \
             FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read the second durable aggregate checkpoint");
    assert_eq!((second_cursor, second_complete), (now + 49, 0));
    assert!(
        second_fragment_position > first_fragment_position,
        "the next call resumes after the accepted first slice instead of rescanning it"
    );

    for _ in 0..32 {
        let _ = proxy
            .key_store
            .admin_alert_canonical_groups_page_for_warm()
            .await;
        let complete: i64 = sqlx::query_scalar(
            "SELECT build_partition_source_complete FROM observability.admin_alert_canonical_groups_state \
             WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read the source-complete aggregate checkpoint");
        if complete != 0 {
            break;
        }
    }
    let source_complete: (i64, String) = sqlx::query_as(
        "SELECT build_partition_source_complete, build_partition_events_json \
         FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the source-complete aggregate checkpoint");
    assert_eq!(source_complete, (1, "[]".to_string()));
    for _ in 0..160 {
        let _ = proxy
            .key_store
            .admin_alert_canonical_groups_page_for_warm()
            .await;
        let partition_key: String = sqlx::query_scalar(
            "SELECT build_partition_key FROM observability.admin_alert_canonical_groups_state \
             WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read streamed reduction partition state");
        if partition_key.is_empty() {
            break;
        }
    }
    let finalized_partition_state: (String, String, i64) = sqlx::query_as(
        "SELECT build_partition_key, build_partition_events_json, build_next_position \
         FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the finalized partition state");
    assert_eq!(
        finalized_partition_state,
        ("".to_string(), "[]".to_string(), 2)
    );
    let (
        fragment_count,
        max_fragment_bytes,
        reduction_event_count,
        payload_chunk_count,
        max_payload_chunk_bytes,
    ): (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT \
                (SELECT COUNT(*) FROM observability.admin_alert_canonical_group_fragments \
                  WHERE build_generation = 2 AND partition_key = 'partition'), \
                (SELECT COALESCE(MAX(LENGTH(events_json))::BIGINT, 0) \
                   FROM observability.admin_alert_canonical_group_fragments \
                  WHERE build_generation = 2 AND partition_key = 'partition'), \
                (SELECT COUNT(*) FROM observability.admin_alert_canonical_group_reduction_events \
                  WHERE build_generation = 2 AND partition_key = 'partition'), \
                (SELECT COUNT(*) FROM observability.admin_alert_canonical_group_payload_chunks \
                  WHERE build_generation = 2),
                (SELECT COALESCE(MAX(LENGTH(payload_chunk))::BIGINT, 0) \
                   FROM observability.admin_alert_canonical_group_payload_chunks \
                  WHERE build_generation = 2)",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read bounded staged input and output records");
    assert!(fragment_count >= 3);
    assert!(max_fragment_bytes <= 64 * 1024);
    assert_eq!(reduction_event_count, 501);
    assert!(payload_chunk_count > 0);
    assert!(max_payload_chunk_bytes <= 64 * 1024);

    let groups = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(
        groups.total, 1,
        "the complete partition preserves Groups semantics"
    );
    let group = groups
        .items
        .first()
        .expect("the completed semantic partition has one mother group");
    assert_eq!(group.event_count, 501);
    assert_eq!(group.child_count, 1);
    let child = group
        .children
        .first()
        .expect("the complete partition keeps the child summary");
    assert_eq!(child.count, 501);
    assert!(!child.latest_event.id.is_empty());
    assert_eq!(
        child.child_events.len(),
        0,
        "oversized inline history degrades to the existing paginated request-record path"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_warm_slot_publishes_multiple_compat_partitions() {
    let db_path = temp_db_path("alert-canonical-groups-slot-batches-partitions");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_765;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-slot-batches".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-slot-seed", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let payload_json: String = sqlx::query_scalar(
        "SELECT payload_json FROM observability.dashboard_alert_projection_events LIMIT 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read a valid projected event payload");
    let source_fence = proxy
        .admin_alerts_canonical_warm_projection_fence()
        .await
        .expect("read source fence");
    sqlx::query(
        r#"UPDATE observability.admin_alert_canonical_groups_state
              SET active_generation = 0, active_row_count = 0,
                  build_generation = 2, build_projection_revision = 1,
                  build_source_recent_generation = $1, build_source_history_generation = $2,
                  build_phase = 'aggregating', build_partition_key = '',
                  build_partition_after_key = '',
                  build_partition_cursor_occurred_at = -9223372036854775808,
                  build_partition_cursor_row_sort_id = '',
                  build_partition_events_json = '[]',
                  build_partition_source_complete = 0,
                  build_partition_fragment_next_position = 1,
                  build_partition_finalize_fragment_position = 1,
                  build_next_position = 1
            WHERE singleton = 1"#,
    )
    .bind(source_fence.0)
    .bind(source_fence.1)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed a resumable compat aggregation");

    for (index, token_id) in ["slot-token-a", "slot-token-b"].into_iter().enumerate() {
        let occurred_at = now + index as i64;
        let mut payload: serde_json::Value =
            serde_json::from_str(&payload_json).expect("parse projected event payload");
        payload["alert_type"] = serde_json::json!("upstream_error");
        payload["token_id"] = serde_json::json!(token_id);
        payload["key_id"] = serde_json::Value::Null;
        payload["user_id"] = serde_json::Value::Null;
        payload["source_id"] = serde_json::json!(format!("slot-source-{index}"));
        payload["row_sort_id"] = serde_json::json!(format!("atl:slot-{index}"));
        payload["occurred_at"] = serde_json::json!(occurred_at);
        payload["error_message"] = serde_json::json!("HTTP 500");
        let payload_json = serde_json::to_string(&payload).expect("serialize compat payload");
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_group_events
                   (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                    partition_key, payload_json)
               VALUES (2, 'auth_token_log', $1, $2, $3, $4, $5)"#,
        )
        .bind(format!("slot-source-{index}"))
        .bind(occurred_at)
        .bind(format!("auth_token_log:slot-source-{index}"))
        .bind(format!("upstream_error:token:{token_id}:mcp_call"))
        .bind(payload_json)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a compat partition event");
    }

    let (groups, build_generation, _, _) = proxy
        .advance_admin_alert_canonical_groups_build_for_slot(std::time::Duration::from_secs(30))
        .await
        .expect("one warm slot publishes both seeded compat partitions");
    assert_eq!(groups.total, 2);
    assert_eq!(build_generation, 2);
    let state: (i64, i64, i64) = sqlx::query_as(
        "SELECT active_generation, build_generation, active_row_count \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the published canonical state");
    assert_eq!(state, (2, 0, 2));

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_compat_partition_publishes_non_semantic_groups() {
    let db_path = temp_db_path("alert-canonical-groups-compat-partition");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_760;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-compat-partition".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-compat-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let payload_json: String = sqlx::query_scalar(
        "SELECT payload_json FROM observability.dashboard_alert_projection_events LIMIT 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read a valid projected event payload");
    let mut payload: serde_json::Value =
        serde_json::from_str(&payload_json).expect("parse projected event payload");
    payload["alert_type"] = serde_json::json!("upstream_error");
    let payload_json = serde_json::to_string(&payload).expect("serialize projected event payload");
    let source_fence = proxy
        .admin_alerts_canonical_warm_projection_fence()
        .await
        .expect("read source fence");
    sqlx::query(
        r#"UPDATE observability.admin_alert_canonical_groups_state
              SET active_generation = 1, active_row_count = 0,
                  build_generation = 2, build_projection_revision = 1,
                  build_source_recent_generation = $1, build_source_history_generation = $2,
                  build_phase = 'aggregating', build_partition_key = 'partition',
                  build_partition_after_key = '',
                  build_partition_cursor_occurred_at = -9223372036854775808,
                  build_partition_cursor_row_sort_id = '',
                  build_partition_events_json = '[]', build_next_position = 1
            WHERE singleton = 1"#,
    )
    .bind(source_fence.0)
    .bind(source_fence.1)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed a resumable compat build");
    for index in 0..501_i64 {
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_group_events
                   (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                    partition_key, payload_json)
               VALUES (2, 'auth_token_log', $1, $2, $3, 'partition', $4)"#,
        )
        .bind(format!("compat-source-{index}"))
        .bind(now + index)
        .bind(format!("compat:{index:020}"))
        .bind(&payload_json)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a compat partition event");
    }

    let first = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the completed partition still needs a separate publish slice");
    assert!(
        matches!(
            first,
            ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"
        ),
        "unexpected first compat aggregate result: {first:?}"
    );
    let first_cursor: i64 = sqlx::query_scalar(
        "SELECT build_partition_cursor_occurred_at \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the first compat aggregate checkpoint");
    assert_eq!(first_cursor, now + 24);

    let second = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the next compat source slice must remain independently resumable");
    assert!(matches!(
        second,
        ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"
    ));
    let second_cursor: i64 = sqlx::query_scalar(
        "SELECT build_partition_cursor_occurred_at \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the second compat aggregate checkpoint");
    assert_eq!(second_cursor, now + 49);

    for _ in 0..32 {
        let _ = proxy
            .key_store
            .admin_alert_canonical_groups_page_for_warm()
            .await;
        let complete: i64 = sqlx::query_scalar(
            "SELECT build_partition_source_complete \
               FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read the compat source-complete checkpoint");
        if complete != 0 {
            break;
        }
    }
    let source_complete: (i64, String) = sqlx::query_as(
        "SELECT build_partition_source_complete, build_partition_events_json \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the compat source-complete checkpoint");
    assert_eq!(source_complete, (1, "[]".to_string()));

    for _ in 0..160 {
        let _ = proxy
            .key_store
            .admin_alert_canonical_groups_page_for_warm()
            .await;
        let partition_key: String = sqlx::query_scalar(
            "SELECT build_partition_key \
               FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read the compat finalized partition state");
        if partition_key.is_empty() {
            break;
        }
    }
    let finalized: (String, String, i64) = sqlx::query_as(
        "SELECT build_partition_key, build_partition_events_json, build_next_position \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the compat finalized partition state");
    assert_eq!(finalized, ("".to_string(), "[]".to_string(), 2));

    let groups = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(groups.total, 1, "the compat partition publishes one group");
    let group = groups
        .items
        .first()
        .expect("the completed compat partition has one group");
    assert_eq!(group.event_count, 501);
    assert_eq!(group.first_seen, now);
    assert!(!group.latest_event.id.is_empty());
    let active: (i64, i64) = sqlx::query_as(
        "SELECT active_generation, active_row_count \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the published compat generation");
    assert_eq!(active, (2, 1));

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
#[ignore = "SQLite-specific: query plan assertion"]
async fn admin_alerts_canonical_groups_copy_uses_fixed_source_membership() {
    let db_path = temp_db_path("alert-canonical-groups-fixed-membership");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_900;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-fixed-membership".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-membership-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let payload_json: String = sqlx::query_scalar(
        "SELECT payload_json FROM observability.dashboard_alert_projection_events LIMIT 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read a valid projected event payload");
    for index in 0..300_i64 {
        sqlx::query(
            r#"INSERT INTO observability.dashboard_alert_projection_events
                   (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at,
                    projection_revision)
               VALUES ('auth_token_log', $1, $2, $3, $4, $5, 1)"#,
        )
        .bind(format!("membership-before-{index}"))
        .bind(now + index)
        .bind(format!("membership-before:{index:020}"))
        .bind(&payload_json)
        .bind(now)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a source member before snapshot capture");
    }

    let first = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the first source page must leave a multi-page build in progress");
    assert!(matches!(
        first,
        ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"
    ));
    let source_rowid_upper_bound: i64 = sqlx::query_scalar(
        "SELECT build_source_rowid_upper_bound \
         FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read captured source membership bound");
    for index in 0..1_000_i64 {
        sqlx::query(
            r#"INSERT INTO observability.dashboard_alert_projection_events
                   (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at,
                    projection_revision)
               VALUES ('auth_token_log', $1, $2, $3, $4, $5, 2)"#,
        )
        .bind(format!("membership-after-{index}"))
        .bind(now + 10_000 + index)
        .bind(format!("membership-after:{index:020}"))
        .bind(&payload_json)
        .bind(now)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a post-snapshot source row");
    }
    let latest_rowid: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(rowid), 0) FROM observability.dashboard_alert_projection_events",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read post-snapshot source tail");
    assert!(latest_rowid > source_rowid_upper_bound);
    let copy_plan = sqlx::query_as::<_, (i64, i64, i64, String)>(
        r#"EXPLAIN QUERY PLAN
           SELECT current.rowid
             FROM observability.dashboard_alert_projection_events AS current
            WHERE current.rowid > 0 AND current.rowid <= $1
            ORDER BY current.rowid ASC LIMIT 250"#,
    )
    .bind(source_rowid_upper_bound)
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("explain fixed-membership source copy")
    .into_iter()
    .map(|(_, _, _, detail)| detail)
    .collect::<Vec<_>>()
    .join("\n");
    assert!(
        copy_plan.contains("USING INTEGER PRIMARY KEY"),
        "fixed-membership copy must seek its bounded rowid range: {copy_plan}"
    );
    assert!(
        !copy_plan.contains("USE TEMP B-TREE"),
        "fixed-membership copy must not sort a post-snapshot tail: {copy_plan}"
    );

    let groups = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(groups.total, 1);
    let active_generation: i64 = sqlx::query_scalar(
        "SELECT active_generation FROM observability.admin_alert_canonical_groups_state \
         WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read published Groups generation");
    let staged_event_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_group_events \
         WHERE build_generation = $1",
    )
    .bind(active_generation)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count immutable snapshot members");
    assert_eq!(
        staged_event_count, 301,
        "rows inserted after the captured membership bound cannot extend the build"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_model_uses_fenced_generations_without_waiting_for_reclaim() {
    let db_path = temp_db_path("alert-canonical-groups-replacement-backlog");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_556_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-replacement-backlog".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-replacement-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let active = warm_canonical_alert_groups_until_published(&proxy).await;
    let active_generation: i64 = sqlx::query_scalar(
        "SELECT active_generation FROM observability.admin_alert_canonical_groups_state \
         WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read active generation");

    let staging_generation = if active_generation == 1 { 2 } else { 1 };
    // This is intentionally larger than one minute of the 25-row/5s background cleanup
    // cadence. A snapshot build must publish without waiting for retired rows: its unique
    // build generation prevents an old cleanup slice from overwriting staged output.
    for position in 1..=326_i64 {
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_groups (
                   build_generation, position, last_seen, total_count,
                   alert_type, group_id, payload_json
               ) VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
        )
        .bind(staging_generation)
        .bind(position)
        .bind(now)
        .bind(1_i64)
        .bind("retired")
        .bind(format!("retired-{position}"))
        .bind("{}")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a retired staged generation");
    }
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state \
         SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the source fence");

    for source_change in 0..3 {
        let rebuilt = warm_canonical_alert_groups_until_published(&proxy).await;
        assert_eq!(rebuilt, active);
        let (active_slot, active_row_count, retained_rows): (i64, i64, i64) = sqlx::query_as(
            "SELECT \
                 (SELECT active_generation \
                    FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1), \
                 (SELECT active_row_count \
                    FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1), \
                 (SELECT COUNT(*) FROM observability.admin_alert_canonical_groups)",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("inspect the fenced canonical model");
        assert!(
            matches!(active_slot, 1 | 2),
            "each replacement must reuse one of the two bounded model slots"
        );
        assert_eq!(active_row_count, rebuilt.total);
        assert!(
            retained_rows <= rebuilt.total.saturating_mul(2),
            "reused slots must not retain a full backlog of retired snapshots"
        );
        if source_change < 2 {
            sqlx::query(
                "UPDATE observability.dashboard_alert_projection_history_state \
                 SET generation = generation + 1",
            )
            .execute(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("advance source fence for the next replacement");
        }
    }

    let has_tail = proxy
        .key_store
        .reclaim_admin_alert_canonical_groups_generations()
        .await
        .expect("reclaim retired fenced generations");
    assert!(
        !has_tail,
        "one bounded reclaimer slice drains the retired fenced generation"
    );
    let retired_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_groups \
         WHERE build_generation <> (SELECT active_generation \
                                      FROM observability.admin_alert_canonical_groups_state \
                                     WHERE singleton = 1)",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count retired canonical group rows after reclamation");
    assert_eq!(
        retired_rows, 0,
        "reclamation must remove every retired generation"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_keeps_dashboard_tail_complete_while_history_catches_up() {
    let db_path = temp_db_path("alert-projection-independent-history");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_560_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-independent-history".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    let history_at = now - 60 * 24 * 60 * 60;
    for index in 0..26 {
        insert_projected_rate_limit_alert(
            &proxy,
            &format!("projection-history-{index}"),
            history_at,
        )
        .await;
    }
    insert_projected_rate_limit_alert(&proxy, "projection-recent", now).await;

    for _ in 0..12 {
        proxy
            .key_store
            .advance_alert_projection_slice()
            .await
            .expect("advance independent projection lane");
        let status = proxy
            .dashboard_alert_projection_status()
            .await
            .expect("read projection status");
        if status.recent_coverage == "ok" && status.coverage == "projecting" {
            // Dashboard materialization is a separately admitted bulk step.
            // A one-shot refresh may legitimately defer while the source tail
            // is already complete, so prove the worker retry converges instead
            // of treating that safe defer as a missing alert.
            let recent = refresh_projected_recent_alerts_until_fresh(&proxy).await;
            assert_eq!(recent.total_events, 1);
            assert!(!recent.stale);
            break;
        }
    }

    let status = proxy
        .dashboard_alert_projection_status()
        .await
        .expect("read final independent projection status");
    assert_eq!(status.recent_coverage, "ok");
    assert_eq!(status.coverage, "projecting");

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_does_not_offer_partial_tail_as_dashboard_data() {
    let db_path = temp_db_path("alert-projection-dashboard-partial");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_565_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-dashboard-partial".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "projection-unprojected", now).await;
    let raw_projection = proxy
        .recent_alerts_summary(24)
        .await
        .expect("inspect incomplete projection");
    assert!(raw_projection.stale);
    assert_eq!(raw_projection.coverage, "projecting");
    let (cold_dashboard_summary, _) = proxy
        .dashboard_recent_alerts_summary_for_cold_start_with_token(24)
        .await
        .expect("conservative cold Dashboard summary");
    assert!(cold_dashboard_summary.stale);
    assert_eq!(cold_dashboard_summary.total_events, 0);
    assert_eq!(cold_dashboard_summary.grouped_count, 0);
    assert!(
        proxy.dashboard_recent_alerts_summary(24).await.is_err(),
        "Dashboard must retain last-good data instead of accepting partial alerts"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_recent_summary_does_not_silently_truncate_events() {
    let db_path = temp_db_path("alert-projection-summary-exact-count");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_570_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-summary-exact-count".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    let payload = serde_json::json!({
        "alert_type": ALERT_TYPE_UPSTREAM_RATE_LIMITED_429,
        "token_id": "projection-summary-token",
    });
    let mut tx = proxy
        .key_store
        .pg()
        .expect("pg pool")
        .begin()
        .await
        .expect("begin projection seed");
    for index in 0..10_001_i64 {
        let source_id = format!("summary-{index}");
        let row_sort_id = format!("atl:{index:020}");
        let mut row = payload.clone();
        row["source_id"] = serde_json::Value::String(source_id.clone());
        row["row_sort_id"] = serde_json::Value::String(row_sort_id.clone());
        sqlx::query(
            r#"INSERT INTO observability.dashboard_alert_projection_events
                    (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at)
               VALUES ($1, $2, $3, $4, $5, $6)"#,
        )
        .bind(ALERT_SOURCE_AUTH_TOKEN_LOG)
        .bind(source_id)
        .bind(now)
        .bind(row_sort_id)
        .bind(row.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await
        .expect("seed exact projected alert count");
    }
    tx.commit().await.expect("commit projection seed");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state \
         SET phase = 'idle', observed_at = $1, stale_reason = NULL",
    )
    .bind(now)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("mark Dashboard tail complete");
    proxy
        .key_store
        .refresh_dashboard_alert_projection_summary()
        .await
        .expect("materialize exact derived summary");

    let summary = proxy
        .dashboard_recent_alerts_summary(24)
        .await
        .expect("read exact derived summary");
    assert_eq!(summary.total_events, 10_001);
    assert_eq!(
        summary
            .counts_by_type
            .iter()
            .find(|count| count.alert_type == ALERT_TYPE_UPSTREAM_RATE_LIMITED_429)
            .map(|count| count.count),
        Some(10_001)
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_preempts_backlog_for_a_new_idle_source() {
    let db_path = temp_db_path("alert-projection-tail-source-fairness");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_575_050;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-tail-source-fairness".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    advance_alert_projection_until_full_coverage(&proxy).await;
    for index in 0..26 {
        insert_projected_rate_limit_alert(
            &proxy,
            &format!("projection-fairness-token-{index}"),
            now,
        )
        .await;
    }
    let first = advance_alert_projection_slice_until_admitted(&proxy).await;
    assert!(matches!(
        first,
        AlertProjectionSliceOutcome::Advanced { rows: 25, .. }
    ));
    sqlx::query(
        r#"INSERT INTO scheduled_jobs
                (job_type, trigger_source, status, attempt, message, queued_at, started_at, finished_at)
           VALUES ('projection_fairness', 'scheduler', 'failed', 1, 'fresh failure', $1, $2, $3)"#,
    )
    .bind(now + 1)
    .bind(now + 1)
    .bind(now + 1)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert a fresh failed job alert");

    let second = advance_alert_projection_slice_until_admitted(&proxy).await;
    assert!(matches!(
        second,
        AlertProjectionSliceOutcome::Advanced { rows: 1, .. }
    ));
    let (scheduled_rows, auth_phase): (i64, String) = sqlx::query_as(
        "SELECT \
           (SELECT COUNT(*) FROM observability.dashboard_alert_projection_events \
             WHERE source_kind = 'scheduled_job'), \
           (SELECT phase FROM observability.dashboard_alert_projection_state \
             WHERE source_kind = 'auth_token_log')",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("verify idle-source preemption");
    assert_eq!(
        scheduled_rows, 1,
        "fresh scheduled-job alert must be projected"
    );
    assert_eq!(
        auth_phase, "catching_up",
        "the original backlog remains resumable"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_pages_same_second_scheduled_jobs_with_bounded_cursor_seek() {
    let db_path = temp_db_path("alert-projection-scheduled-same-second-page");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_575_075;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-scheduled-same-second-page".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state \
            SET phase = 'idle', generation = 100, fence_occurred_at = NULL, fence_row_sort_id = NULL",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("reset non-scheduled source lanes");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state \
            SET cursor_occurred_at = $1, cursor_row_sort_id = 'job:00000000000000000000', \
                fence_occurred_at = NULL, fence_row_sort_id = NULL, phase = 'catching_up', generation = 0 \
          WHERE source_kind = 'scheduled_job'",
    )
    .bind(now - 2)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed the scheduled-job cursor before its fence");

    for (index, occurred_at) in std::iter::once(now - 1)
        .chain(std::iter::repeat_n(now, 30))
        .enumerate()
    {
        sqlx::query(
            r#"INSERT INTO scheduled_jobs
                (job_type, trigger_source, status, attempt, message, queued_at, started_at, finished_at)
           VALUES ($1, 'scheduler', 'failed', 1, 'same-second projection failure', $2, $3, $4)"#,
        )
        .bind(format!("projection_same_second_{index}"))
        .bind(occurred_at)
        .bind(occurred_at)
        .bind(occurred_at)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("insert scheduled-job projection source row");
    }

    let first = advance_alert_projection_slice_until_admitted(&proxy).await;
    assert!(matches!(
        first,
        AlertProjectionSliceOutcome::Advanced {
            rows: 25,
            complete: false,
            ..
        }
    ));
    let second = advance_alert_projection_slice_until_admitted(&proxy).await;
    assert!(matches!(
        second,
        AlertProjectionSliceOutcome::Advanced {
            rows: 6,
            complete: true,
            ..
        }
    ));

    let projected_rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT occurred_at, row_sort_id \
           FROM observability.dashboard_alert_projection_events \
          WHERE source_kind = 'scheduled_job' \
          ORDER BY occurred_at ASC, row_sort_id ASC",
    )
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read scheduled-job projection rows");
    assert_eq!(projected_rows.len(), 31);
    assert_eq!(projected_rows[0].0, now - 1);
    assert_eq!(
        projected_rows
            .iter()
            .filter(|(occurred_at, _)| *occurred_at == now)
            .count(),
        30
    );
    assert!(projected_rows.windows(2).all(|rows| rows[0] < rows[1]));

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_idle_probe_does_not_persist_empty_cursors() {
    let db_path = temp_db_path("alert-projection-idle-no-write");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_575_100;
    let (backend_time, clock) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-idle-no-write".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    advance_alert_projection_until_full_coverage(&proxy).await;
    let before: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT SUM(generation)::bigint FROM observability.dashboard_alert_projection_state \
         UNION ALL \
         SELECT SUM(generation)::bigint FROM observability.dashboard_alert_projection_history_state",
    )
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read cursor generations before idle probe")
    .into_iter()
    .sum();
    let outcome = advance_alert_projection_slice_until_admitted(&proxy).await;
    assert_eq!(outcome, AlertProjectionSliceOutcome::Idle);
    let after: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT SUM(generation)::bigint FROM observability.dashboard_alert_projection_state \
         UNION ALL \
         SELECT SUM(generation)::bigint FROM observability.dashboard_alert_projection_history_state",
    )
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read cursor generations after idle probe")
    .into_iter()
    .sum();
    assert_eq!(
        after, before,
        "an empty probe must not write projection state"
    );

    clock.advance_wall(std::time::Duration::from_secs(91));
    let stale = proxy
        .dashboard_alert_projection_status()
        .await
        .expect("read expired tail coverage");
    assert_eq!(stale.recent_coverage, "stale");
    refresh_alert_projection_observation_until_admitted(&proxy).await;
    let recovered = proxy
        .dashboard_alert_projection_status()
        .await
        .expect("read refreshed tail coverage");
    assert_eq!(recovered.recent_coverage, "ok");
    let heartbeat_generation: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT SUM(generation)::bigint FROM observability.dashboard_alert_projection_state \
         UNION ALL \
         SELECT SUM(generation)::bigint FROM observability.dashboard_alert_projection_history_state",
    )
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read cursor generations after idle heartbeat")
    .into_iter()
    .sum();
    assert_eq!(
        heartbeat_generation, before,
        "the observation heartbeat must not advance a projection cursor"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_projection_marks_expired_observation_as_stale() {
    let db_path = temp_db_path("alert-projection-stale-observation");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_500_000;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-projection-stale".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    for _ in 0..3 {
        proxy
            .advance_dashboard_alert_projection_slice()
            .await
            .expect("observe each projection source");
    }
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state \
         SET phase = 'idle', observed_at = $1, stale_reason = NULL",
    )
    .bind(now - 91)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("expire projection observations");

    let status = proxy
        .dashboard_alert_projection_status()
        .await
        .expect("read alert projection coverage");
    assert_eq!(status.coverage, "stale");
    assert_eq!(status.stale_reason.as_deref(), Some("observation_expired"));

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn alert_payload_projection_rewrites_json_extract_for_postgres() {
    let sql = "SELECT json_extract(payload_json, '$.alert_type'), \
                      COALESCE(json_extract(payload_json, '$.job_id'), '') FROM alerts";
    let postgres = KeyStore::alert_payload_projection_sql(sql);
    assert!(
        !postgres.contains("json_extract"),
        "no SQLite JSON function may survive the rewrite: {postgres}"
    );
    assert!(
        postgres.contains("(payload_json::jsonb ->> 'alert_type')"),
        "{postgres}"
    );
    assert!(
        postgres.contains("(payload_json::jsonb ->> 'job_id')"),
        "{postgres}"
    );
}

#[tokio::test]
async fn admin_alerts_canonical_groups_clears_a_stale_generation_backlog_in_one_slice() {
    let db_path = temp_db_path("alert-canonical-groups-stale-backlog");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_556_100;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-stale-backlog".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    advance_alert_projection_until_full_coverage(&proxy).await;

    // A replaced build leaves its rows behind. Nothing is active, so the builder reuses
    // generation 1 and has to clear the whole backlog before it can start copying.
    let stale_rows = 1_000_i64;
    sqlx::query(
        r#"INSERT INTO observability.admin_alert_canonical_group_events
               (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                partition_key, payload_json)
           SELECT 1, 'auth_token_log', 'stale-' || series,
                  $1, 'atl:' || lpad(series::text, 20, '0'), 'stale', '{}'
             FROM generate_series(1, $2) AS series"#,
    )
    .bind(now)
    .bind(stale_rows)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed a stale canonical group event backlog");

    let staged = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the first slice stages the build");
    assert!(
        matches!(staged, ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"),
        "the first slice must keep the build staged: {staged:?}"
    );

    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_group_events \
         WHERE build_generation = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count the stale backlog after one slice");
    assert_eq!(
        remaining, 0,
        "one bounded clearing slice must drain a 1,000-row backlog"
    );
    let phase: String = sqlx::query_scalar(
        "SELECT build_phase FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the cleared build phase");
    assert_eq!(phase, "copying");

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_keeps_its_build_fence_when_the_projection_advances() {
    let db_path = temp_db_path("alert-canonical-groups-build-fence");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_556_150;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-build-fence".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    advance_alert_projection_until_full_coverage(&proxy).await;

    let staged = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the first slice stages the build");
    assert!(
        matches!(staged, ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"),
        "the first slice must keep the build staged: {staged:?}"
    );
    let captured: (i64, i64, String) = sqlx::query_as(
        "SELECT build_generation, build_projection_revision, build_phase \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the staged build fence");
    assert!(captured.0 > 0, "a build must be staged");
    assert_eq!(captured.2, "copying");

    // A projection slice bumps the revision and each lane's generation. The build must keep the
    // fence it captured at start instead of restarting under steady traffic.
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_revision_state \
         SET revision = revision + 1 WHERE singleton = 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the projection revision");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state \
         SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the recent projection lane");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state \
         SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the history projection lane");

    let advanced = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the in-progress build keeps its captured fence");
    assert!(
        matches!(advanced, ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"),
        "a projection advance must not replace the staged build: {advanced:?}"
    );
    let after: (i64, i64) = sqlx::query_as(
        "SELECT build_generation, build_projection_revision \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the build fence after the projection advance");
    assert_eq!(
        after,
        (captured.0, captured.1),
        "the build must keep the fence captured when it started"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_clears_a_large_backlog_under_a_bounded_slice_budget() {
    let db_path = temp_db_path("alert-canonical-groups-large-backlog");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_556_180;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-large-backlog".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    advance_alert_projection_until_full_coverage(&proxy).await;

    // A replaced build can leave a six-figure backlog. One warm slice must delete at most its
    // row budget, so this call has to stay in `clearing` instead of draining everything at once.
    let stale_rows = 150_000_i64;
    sqlx::query(
        r#"INSERT INTO observability.admin_alert_canonical_group_events
               (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                partition_key, payload_json)
           SELECT 1, 'auth_token_log', 'large-' || series,
                  $1, 'atl:' || lpad(series::text, 20, '0'), 'large', '{}'
             FROM generate_series(1, $2) AS series"#,
    )
    .bind(now)
    .bind(stale_rows)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed a large stale canonical group event backlog");

    let staged = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await
        .expect_err("the first slice stages the build");
    assert!(
        matches!(staged, ProxyError::Deferred { ref reason, .. } if reason == "groups_build_in_progress"),
        "the first slice must keep the build staged: {staged:?}"
    );
    let captured: (i64, i64, String) = sqlx::query_as(
        "SELECT build_generation, build_projection_revision, build_phase \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the staged clearing fence");
    assert_eq!(
        captured.2, "clearing",
        "the slice row budget must keep a 150k backlog in clearing"
    );
    let remaining_after_first: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_group_events \
         WHERE build_generation = $1",
    )
    .bind(captured.0)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count the backlog after the first clearing slice");
    assert!(
        remaining_after_first > 0,
        "the first slice must respect its row budget instead of draining the whole backlog"
    );
    let first_slice_budget: i64 = 100_000;
    assert!(
        remaining_after_first >= stale_rows - first_slice_budget,
        "the first slice must not delete more than its row budget"
    );

    // The live projection keeps committing while the backlog drains. The build must keep the
    // fence it captured at start instead of restarting from the new revision.
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_revision_state \
         SET revision = revision + 1 WHERE singleton = 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the projection revision during clearing");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the recent projection lane during clearing");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state \
         SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("advance the history projection lane during clearing");

    let mut after = None;
    for _ in 0..64 {
        let _ = proxy
            .key_store
            .admin_alert_canonical_groups_page_for_warm()
            .await;
        let state: (i64, i64, String) = sqlx::query_as(
            "SELECT build_generation, build_projection_revision, build_phase \
               FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        )
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read the resumed build fence");
        if state.2 != "clearing" {
            after = Some(state);
            break;
        }
    }
    let after = after.expect("the backlog must finish clearing");
    assert_eq!(
        (after.0, after.1),
        (captured.0, captured.1),
        "a projection advance during clearing must not recapture the build fence"
    );
    assert_ne!(after.2, "clearing");
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_group_events \
         WHERE build_generation = $1",
    )
    .bind(captured.0)
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count the cleared backlog");
    assert_eq!(remaining, 0, "clearing must drain the backlog");

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

#[tokio::test]
async fn admin_alerts_canonical_groups_reclaimer_preserves_active_and_build_generations() {
    let db_path = temp_db_path("alert-canonical-groups-reclaim-generations");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_556_200;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-reclaim-generations".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    // Generation 1 is the published snapshot, generation 2 is being built, and generation 3 is
    // retired. The reclaimer may only remove generation 3 and the active generation's rows beyond
    // its published row count.
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_groups_state \
            SET active_generation = 1, active_row_count = 1, build_generation = 2, \
                build_projection_revision = 7, build_phase = 'copying' \
          WHERE singleton = 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed the active and in-progress generations");
    for generation in [1_i64, 2, 3] {
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_group_events
                   (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                    partition_key, payload_json)
               VALUES ($1, 'auth_token_log', 'reclaim-' || $1, $2,
                       'atl:' || lpad($1::text, 20, '0'), 'reclaim', '{}')"#,
        )
        .bind(generation)
        .bind(now)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a canonical group event");
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_group_overrides
                   (build_generation, source_kind, source_id, occurred_at, row_sort_id, payload_json)
               VALUES ($1, 'auth_token_log', 'reclaim-' || $1, $2,
                       'atl:' || lpad($1::text, 20, '0'), '{}')"#,
        )
        .bind(generation)
        .bind(now)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a canonical group override");
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_group_fragments
                   (build_generation, partition_key, position, events_json)
               VALUES ($1, 'reclaim', 1, '[]')"#,
        )
        .bind(generation)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a canonical group fragment");
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_catalog_facets
                   (build_generation, facet_kind, facet_identity, facet_value, facet_label,
                    item_count)
               VALUES ($1, 'type', 'reclaim', 'reclaim', 'reclaim', 1)"#,
        )
        .bind(generation)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed a canonical catalog facet");
    }
    sqlx::query(
        r#"INSERT INTO observability.admin_alert_canonical_groups
               (build_generation, position, last_seen, total_count, alert_type, group_id,
                payload_json)
           VALUES (1, 1, $1, 1, 'reclaim', 'active', '{}'),
                  (1, 2, $1, 1, 'reclaim', 'active-tail', '{}'),
                  (2, 1, $1, 1, 'reclaim', 'build', '{}'),
                  (3, 1, $1, 1, 'reclaim', 'retired', '{}')"#,
    )
    .bind(now)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed canonical group rows");

    let has_more = proxy
        .key_store
        .reclaim_admin_alert_canonical_groups_generations()
        .await
        .expect("reclaim retired canonical Groups generations");
    assert!(!has_more, "one bounded reclaimer slice drains this backlog");

    for (table, key) in [
        ("admin_alert_canonical_group_events", "build_generation"),
        ("admin_alert_canonical_group_overrides", "build_generation"),
        ("admin_alert_canonical_group_fragments", "build_generation"),
        ("admin_alert_canonical_catalog_facets", "build_generation"),
    ] {
        let surviving: Vec<i64> = sqlx::query_scalar(&format!(
            "SELECT {key} FROM observability.{table} ORDER BY {key}"
        ))
        .fetch_all(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("read surviving canonical rows");
        assert_eq!(
            surviving,
            vec![1_i64, 2],
            "{table} must keep the active and in-progress generations"
        );
    }
    let groups: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT build_generation, position FROM observability.admin_alert_canonical_groups \
         ORDER BY build_generation, position",
    )
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read surviving canonical group rows");
    assert_eq!(
        groups,
        vec![(1_i64, 1_i64), (2, 1)],
        "the published row and the in-progress build must survive"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}
