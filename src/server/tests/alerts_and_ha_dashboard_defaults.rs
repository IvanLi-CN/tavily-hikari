use super::*;
use super::core_support_and_parsing::*;
use super::linuxdo_oauth_and_admin_keys::*;
use super::upstream_support_and_manual_jobs::*;
use tavily_hikari::AdmissionOutcome;


#[tokio::test]
#[ignore = "SQLite-specific: query plan assertion"]
async fn admin_alerts_canonical_events_use_bounded_projection_reads() {
    let db_path = temp_db_path("admin-alerts-indexed-events");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-admin-alerts-indexed-events".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
    )
    .await
    .expect("proxy created");

    let pool = connect_test_pool(&db_str).await;
    let occurred_at = Utc::now().timestamp().saturating_sub(60);
    let payload = serde_json::json!({
        "source_kind": "auth_token_log",
        "source_id": "alert-source-1",
        "row_sort_id": "alert-sort-1",
        "alert_type": "upstream_rate_limited_429",
        "occurred_at": occurred_at,
        "token_id": "token-1",
        "key_id": "key-1",
        "request_log_id": null,
        "method": "POST",
        "path": "/mcp",
        "query": null,
        "request_kind_key": "tavily_search",
        "request_kind_label": "Tavily Search",
        "request_kind_detail": "POST /mcp",
        "result_status": "error",
        "failure_kind": "upstream_rate_limited_429",
        "error_message": "HTTP 429",
        "counts_business_quota": true,
        "user_id": "user-1",
        "user_display_name": "Test User",
        "user_username": "tester",
        "reason_code": null,
        "reason_summary": null,
        "reason_detail": null,
        "job_id": null,
        "job_type": null,
        "job_trigger_source": null,
        "job_status": null,
        "job_attempt": null,
        "job_message": null,
        "job_queued_at": null,
        "job_started_at": null,
        "job_finished_at": null
    })
    .to_string();
    sqlx::query(
        r#"INSERT INTO observability.dashboard_alert_projection_events
               (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at)
           VALUES ('auth_token_log', 'alert-source-1', $1, 'alert-sort-1', $2::jsonb, $3)"#,
    )
    .bind(occurred_at)
    .bind(&payload)
    .bind(occurred_at)
    .execute(&pool)
    .await
    .expect("seed projected alert event");
    let plan_rows = sqlx::query(
        r#"EXPLAIN QUERY PLAN
             SELECT source_kind, source_id, occurred_at, row_sort_id, payload_json
               FROM observability.dashboard_alert_projection_events
              ORDER BY occurred_at DESC, row_sort_id DESC
              LIMIT 20 OFFSET 0"#,
    )
    .fetch_all(&pool)
    .await
    .expect("explain canonical event page");
    let plan = plan_rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("detail").ok())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        plan.contains("idx_dashboard_alert_projection_events_time"),
        "canonical Events page must use the projection time index: {plan}"
    );

    let count_plan_rows = sqlx::query(
        r#"EXPLAIN QUERY PLAN
             SELECT COUNT(*)
               FROM observability.dashboard_alert_projection_events"#,
    )
    .fetch_all(&pool)
    .await
    .expect("explain canonical event count");
    let count_plan = count_plan_rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("detail").ok())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        count_plan.contains("idx_dashboard_alert_projection_events_time"),
        "canonical Events count must use a projection index: {count_plan}"
    );

    let groups_plan_rows = sqlx::query(
        r#"EXPLAIN QUERY PLAN
             SELECT current.rowid
               FROM observability.dashboard_alert_projection_events AS current
                    INDEXED BY idx_dashboard_alert_projection_events_time
              WHERE current.rowid <= $1
                AND current.occurred_at >= $2
                AND (current.occurred_at, current.row_sort_id) < ($3, $4)
              ORDER BY current.occurred_at DESC, current.row_sort_id DESC
              LIMIT 50"#,
    )
    .bind(i64::MAX)
    .bind(occurred_at.saturating_sub(86_400))
    .bind(char::MAX.to_string())
    .bind(char::MAX.to_string())
    .fetch_all(&pool)
    .await
    .expect("explain canonical groups time-keyset page");
    let groups_plan = groups_plan_rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("detail").ok())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        groups_plan.contains("idx_dashboard_alert_projection_events_time"),
        "canonical Groups source page must use the projection time index: {groups_plan}"
    );
    assert!(
        !groups_plan.contains("USE TEMP B-TREE"),
        "canonical Groups source page must not materialize an unbounded sort: {groups_plan}"
    );

    let events = proxy
        .admin_default_projected_alert_events_page_for_canonical_warm()
        .await
        .expect("indexed canonical event page from the projection");
    assert_eq!(events.total, 1);
    assert_eq!(events.items.len(), 1);
    assert_eq!(events.items[0].id, "auth_token_log:alert-source-1");
    assert_eq!(events.items[0].alert_type, "upstream_rate_limited_429");

    sqlx::query(
        r#"INSERT INTO observability.admin_alert_canonical_group_events
               (build_generation, source_kind, source_id, occurred_at, row_sort_id, partition_key, payload_json)
           VALUES (17, 'auth_token_log', 'alert-source-1', $1, 'alert-sort-1', 'key:key-1', $2)"#,
    )
    .bind(occurred_at)
    .bind(&payload)
    .execute(&pool)
    .await
    .expect("seed an immutable snapshot for catalog facets");
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_groups_state \
         SET active_generation = 17 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("mark the seeded snapshot active for the catalog builder");
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_catalog_state \
         SET build_generation = 17, cursor_occurred_at = -9223372036854775808, \
             cursor_row_sort_id = '', source_complete = 0 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("initialize bounded catalog progress for the seeded snapshot");
    let catalog = {
        let mut catalog = None;
        for _ in 0..16 {
            match proxy.admin_alert_catalog_for_canonical_snapshot(17).await {
                Ok(value) => {
                    catalog = Some(value);
                    break;
                }
                Err(ProxyError::Deferred { reason, .. })
                    if reason == "catalog_payload_build_in_progress" =>
                {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("stream canonical catalog facets from indexed event slices: {error:?}"),
            }
        }
        catalog.expect("all five bounded catalog payloads must publish")
    };
    assert_eq!(
        catalog
            .types
            .iter()
            .find(|item| item.value == "upstream_rate_limited_429")
            .map(|item| item.count),
        Some(1)
    );
    assert_eq!(catalog.tokens[0].value, "token-1");
    assert_eq!(catalog.keys[0].value, "key-1");
    assert_eq!(catalog.users[0].label, "Test User");
    assert_eq!(catalog.request_kind_options[0].key, "tavily_search");
    let completed_payloads: (i64, i64, i64) = sqlx::query_as(
        "SELECT \
            (SELECT COUNT(*) FROM observability.admin_alert_canonical_catalog_payloads \
              WHERE build_generation = 17 AND payload_status = 'complete'), \
            (SELECT COUNT(*) FROM observability.admin_alert_canonical_catalog_payload_items_v2 \
              WHERE build_generation = 17), \
            (SELECT COALESCE(MAX(LENGTH(payload_json)), 0) \
               FROM observability.admin_alert_canonical_catalog_payloads \
              WHERE build_generation = 17 AND payload_status = 'complete')",
    )
    .fetch_one(&pool)
    .await
    .expect("read bounded catalog payload checkpoints");
    assert_eq!(completed_payloads.0, 5);
    assert!(completed_payloads.1 >= 5);
    assert!(completed_payloads.2 <= 2);

    sqlx::query(
        "UPDATE observability.admin_alert_canonical_groups_state \
         SET active_generation = 18 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("advance the immutable catalog fixture generation");
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_catalog_state \
         SET build_generation = 18, cursor_occurred_at = -9223372036854775808, \
             cursor_row_sort_id = '', source_complete = 0 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("reset the bounded catalog cursor for the next generation");
    for index in 0..51_i64 {
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_group_events
                   (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                    partition_key, payload_json)
               VALUES (18, 'auth_token_log', $1, $2, $3, 'key:key-1', $4)"#,
        )
        .bind(format!("catalog-source-{index}"))
        .bind(occurred_at + 100 + index)
        .bind(format!("catalog-sort-{index:020}"))
        .bind(&payload)
        .execute(&pool)
        .await
        .expect("seed a catalog checkpoint event");
    }
    let first_catalog_slice = proxy
        .admin_alert_catalog_for_canonical_snapshot(18)
        .await
        .expect_err("the first catalog slice must checkpoint before publication");
    assert!(matches!(
        first_catalog_slice,
        ProxyError::Deferred { ref reason, .. } if reason == "catalog_build_in_progress"
    ));
    let catalog_checkpoint: (i64, bool) = sqlx::query_as(
        "SELECT cursor_occurred_at, source_complete \
         FROM observability.admin_alert_canonical_catalog_state WHERE singleton = 1",
    )
    .fetch_one(&pool)
    .await
    .expect("read the durable catalog checkpoint");
    assert_eq!(catalog_checkpoint, (occurred_at + 149, false));
    let resumed_catalog = {
        let mut catalog = None;
        for _ in 0..16 {
            match proxy.admin_alert_catalog_for_canonical_snapshot(18).await {
                Ok(value) => {
                    catalog = Some(value);
                    break;
                }
                Err(ProxyError::Deferred { reason, .. })
                    if reason == "catalog_payload_build_in_progress" =>
                {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("resume the final catalog slice without rescanning the first one: {error:?}"),
            }
        }
        catalog.expect("the resumed catalog payload must publish")
    };
    assert_eq!(
        resumed_catalog
            .types
            .iter()
            .find(|item| item.value == "upstream_rate_limited_429")
            .map(|item| item.count),
        Some(51)
    );

    sqlx::query(
        "UPDATE observability.admin_alert_canonical_groups_state \
         SET active_generation = 19 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("activate a multi-page catalog payload fixture");
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_catalog_state \
         SET build_generation = 19, cursor_occurred_at = 0, cursor_row_sort_id = '', \
             source_complete = 1 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("mark the facet source complete for payload assembly");
    for index in 0..501_i64 {
        let value = format!("token-{index:04}");
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_catalog_facets
                   (build_generation, facet_kind, facet_identity, facet_value, facet_label, item_count)
               VALUES (19, 'token', $1, $2, $3, 1)"#,
        )
        .bind(&value)
        .bind(&value)
        .bind(format!("Token {index:04}"))
        .execute(&pool)
        .await
        .expect("seed one catalog payload facet");
    }
    for _ in 0..8 {
        let payload_slice = proxy
            .admin_alert_catalog_for_canonical_snapshot(19)
            .await
            .expect_err("one bounded catalog payload slice must defer before final publication");
        assert!(matches!(
            payload_slice,
            ProxyError::Deferred { ref reason, .. } if reason == "catalog_payload_build_in_progress"
        ));
    }
    let token_payload_checkpoint: (String, i64, i64, i64) = sqlx::query_as(
        "SELECT \
            (SELECT payload_status FROM observability.admin_alert_canonical_catalog_payloads \
              WHERE build_generation = 19 AND facet_kind = 'token'), \
            (SELECT cursor_item_count FROM observability.admin_alert_canonical_catalog_payloads \
              WHERE build_generation = 19 AND facet_kind = 'token'), \
            (SELECT COUNT(*) FROM observability.admin_alert_canonical_catalog_payload_items_v2 \
              WHERE build_generation = 19 AND facet_kind = 'token'), \
            (SELECT LENGTH(payload_json) FROM observability.admin_alert_canonical_catalog_payloads \
              WHERE build_generation = 19 AND facet_kind = 'token') \
        ",
    )
    .fetch_one(&pool)
    .await
    .expect("read the durable first catalog payload page");
    assert_eq!(
        token_payload_checkpoint,
        ("building".to_string(), 1, 250, 2)
    );
    let multi_page_catalog = {
        let mut catalog = None;
        for _ in 0..8 {
            match proxy.admin_alert_catalog_for_canonical_snapshot(19).await {
                Ok(value) => {
                    catalog = Some(value);
                    break;
                }
                Err(ProxyError::Deferred { reason, .. })
                    if reason == "catalog_payload_build_in_progress" =>
                {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("resume the second catalog payload page: {error:?}"),
            }
        }
        catalog.expect("the multi-page catalog payload must publish")
    };
    assert_eq!(multi_page_catalog.tokens.len(), 501);

    sqlx::query(
        "UPDATE observability.admin_alert_canonical_groups_state \
         SET active_generation = 20 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("activate an oversized exact catalog payload fixture");
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_catalog_state \
         SET build_generation = 20, cursor_occurred_at = 0, cursor_row_sort_id = '', \
             source_complete = 1 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("mark the oversized catalog source complete");
    for facet_kind in ["type", "request_kind", "user", "key"] {
        sqlx::query(
            "INSERT INTO observability.admin_alert_canonical_catalog_payloads \
             (build_generation, facet_kind, payload_status) VALUES (20, $1, 'complete')",
        )
        .bind(facet_kind)
        .execute(&pool)
        .await
        .expect("seed completed empty catalog payload");
    }
    for index in 0..4_000_i64 {
        let value = format!("token-{index:04}");
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_catalog_facets
                   (build_generation, facet_kind, facet_identity, facet_value, facet_label, item_count)
               VALUES (20, 'token', $1, $2, $3, 1)"#,
        )
        .bind(&value)
        .bind(&value)
        .bind(format!("Token {index:04} {}", "x".repeat(300)))
        .execute(&pool)
        .await
        .expect("seed an independently staged token facet");
    }
    let oversized_catalog = {
        let mut catalog = None;
        for _ in 0..24 {
            match proxy.admin_alert_catalog_for_canonical_snapshot(20).await {
                Ok(value) => {
                    catalog = Some(value);
                    break;
                }
                Err(ProxyError::Deferred { reason, .. })
                    if reason == "catalog_payload_build_in_progress" =>
                {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!(
                    "an exact large catalog must publish from independently staged rows: {error:?}"
                ),
            }
        }
        catalog.expect("the independently staged catalog must complete")
    };
    assert_eq!(oversized_catalog.tokens.len(), 4_000);
    let oversized_status: (String, i64, i64) = sqlx::query_as(
        "SELECT \
            (SELECT payload_status FROM observability.admin_alert_canonical_catalog_payloads \
              WHERE build_generation = 20 AND facet_kind = 'token'), \
            (SELECT COUNT(*) FROM observability.admin_alert_canonical_catalog_payload_items_v2 \
              WHERE build_generation = 20 AND facet_kind = 'token'), \
            (SELECT LENGTH(payload_json) FROM observability.admin_alert_canonical_catalog_payloads \
              WHERE build_generation = 20 AND facet_kind = 'token')",
    )
    .fetch_one(&pool)
    .await
    .expect("read completed oversized payload checkpoint");
    assert_eq!(oversized_status.0, "complete");
    assert_eq!(oversized_status.1, 4_000);
    assert_eq!(oversized_status.2, 2);

    sqlx::query(
        "UPDATE observability.admin_alert_canonical_groups_state \
         SET active_generation = 21 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("activate a label-sensitive catalog fixture");
    sqlx::query(
        "UPDATE observability.admin_alert_canonical_catalog_state \
         SET build_generation = 21, cursor_occurred_at = 0, cursor_row_sort_id = '', \
             source_complete = 1 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("mark label-sensitive catalog facets complete");
    for (identity, label) in [
        ("user-1\u{001f}Former name", "Former name"),
        ("user-1\u{001f}Current name", "Current name"),
    ] {
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_catalog_facets
                   (build_generation, facet_kind, facet_identity, facet_value, facet_label, item_count)
               VALUES (21, 'user', $1, 'user-1', $2, 1)"#,
        )
        .bind(identity)
        .bind(label)
        .execute(&pool)
        .await
        .expect("seed distinct labels for one user identity");
    }
    let label_sensitive_catalog = {
        let mut catalog = None;
        for _ in 0..16 {
            match proxy.admin_alert_catalog_for_canonical_snapshot(21).await {
                Ok(value) => {
                    catalog = Some(value);
                    break;
                }
                Err(ProxyError::Deferred { reason, .. })
                    if reason == "catalog_payload_build_in_progress" =>
                {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("publish label-sensitive catalog payload: {error:?}"),
            }
        }
        catalog.expect("label-sensitive catalog payload must complete")
    };
    assert_eq!(
        label_sensitive_catalog
            .users
            .iter()
            .map(|item| (item.value.as_str(), item.label.as_str(), item.count))
            .collect::<Vec<_>>(),
        vec![("user-1", "Current name", 1), ("user-1", "Former name", 1)],
        "staged output must retain every label-sensitive facet identity"
    );
    let label_sensitive_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_catalog_payload_items_v2 \
         WHERE build_generation = 21 AND facet_kind = 'user' AND facet_value = 'user-1'",
    )
    .fetch_one(&pool)
    .await
    .expect("count lossless staged catalog rows");
    assert_eq!(label_sensitive_rows, 2);

    let _ = std::fs::remove_file(db_path);
}






#[tokio::test]
#[ignore = "SQLite-specific: bulk-admission permit required"]
async fn admin_privacy_status_uses_a_dedicated_read_session_outside_bulk_admission() {
    let db_path = temp_db_path("admin-privacy-status-last-good");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-admin-privacy-status-last-good".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
    )
    .await
    .expect("proxy created");
    let password = "admin-privacy-status-last-good-password";
    let (admin_addr, state) = spawn_builtin_keys_admin_server_with_state(proxy, password).await;
    prime_admin_privacy_status_for_test(state.clone()).await;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build client");
    let login = client
        .post(format!("http://{admin_addr}/api/admin/login"))
        .json(&serde_json::json!({ "password": password }))
        .send()
        .await
        .expect("admin login");
    let cookie = find_cookie_pair(login.headers(), BUILTIN_ADMIN_COOKIE_NAME)
        .expect("admin session cookie");
    let privacy_status_url = format!("http://{admin_addr}/api/settings/system/privacy-status");

    let warm = client
        .get(&privacy_status_url)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .expect("warm privacy status");
    assert_eq!(warm.status(), reqwest::StatusCode::OK);
    let warm_body: serde_json::Value = warm.json().await.expect("warm privacy status json");
    assert!(warm_body.get("dailyReconciliationProgress").is_some());
    assert!(warm_body.get("retryBuckets").is_some());
    let refresh_count_before = admin_privacy_refresh_count_for_test(state.as_ref()).await;
    expire_admin_privacy_status_last_good_for_test(state.as_ref()).await;

    let held = match state.proxy.admit_dashboard_rollup_integrity() {
        AdmissionOutcome::Admitted(permit) => permit,
        AdmissionOutcome::Deferred { reason } => {
            panic!("test must hold the shared bulk permit, got {reason}")
        }
    };
    let stale = client
        .get(&privacy_status_url)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .expect("stale privacy status");
    assert_eq!(stale.status(), reqwest::StatusCode::OK);
    let stale_body: serde_json::Value = stale.json().await.expect("stale privacy status json");
    assert_eq!(stale_body.get("coverage").and_then(|v| v.as_str()), Some("stale"));
    assert!(
        stale_body
            .get("staleReason")
            .and_then(|value| value.as_str())
            .is_some()
    );
    assert_eq!(
        stale_body.get("staleReason").and_then(|value| value.as_str()),
        Some("refresh_in_flight"),
        "the controller must start the detached read while bulk work is held"
    );
    assert_eq!(
        admin_privacy_refresh_count_for_test(state.as_ref()).await,
        refresh_count_before + 1,
        "bulk admission must not defer the privacy-status singleflight refresh"
    );
    let _ = &held;
    wait_for_admin_privacy_status_refresh(state.as_ref()).await;
    let refreshed = client
        .get(&privacy_status_url)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .expect("refreshed privacy status");
    assert_eq!(refreshed.status(), reqwest::StatusCode::OK);
    let refreshed_body: serde_json::Value = refreshed
        .json()
        .await
        .expect("refreshed privacy status json");
    assert_eq!(
        refreshed_body.get("coverage").and_then(|value| value.as_str()),
        Some("ok")
    );

    let cold_db_path = temp_db_path("admin-privacy-status-cold-pressure");
    let cold_db_str = cold_db_path.to_string_lossy().to_string();
    let cold_proxy = TavilyProxy::with_endpoint(
        vec!["tvly-admin-privacy-status-cold-pressure".to_string()],
        DEFAULT_UPSTREAM,
        &cold_db_str,
    )
    .await
    .expect("cold proxy created");
    let cold_password = "admin-privacy-status-cold-pressure-password";
    let (cold_addr, cold_state) =
        spawn_builtin_keys_admin_server_with_state(cold_proxy, cold_password).await;
    let cold_login = client
        .post(format!("http://{cold_addr}/api/admin/login"))
        .json(&serde_json::json!({ "password": cold_password }))
        .send()
        .await
        .expect("cold admin login");
    let cold_cookie = find_cookie_pair(cold_login.headers(), BUILTIN_ADMIN_COOKIE_NAME)
        .expect("cold admin session cookie");
    let cold_held = match cold_state.proxy.admit_dashboard_rollup_integrity() {
        AdmissionOutcome::Admitted(permit) => permit,
        AdmissionOutcome::Deferred { reason } => {
            panic!("test must hold the cold shared bulk permit, got {reason}")
        }
    };
    let cold_lock_pool = connect_test_pool(&cold_db_str).await;
    let mut cold_writer = cold_lock_pool.acquire().await.expect("acquire cold writer");
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut *cold_writer)
        .await
        .expect("hold exclusive cold read lock");
    // A WAL sidecar lets the detached read keep using its prior snapshot while
    // this writer holds the uncommitted maintenance update.
    let lock_result = sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state SET stale_reason = 'cold-lock'",
    )
        .execute(&mut *cold_writer)
        .await
        .expect("hold sidecar write lock for cold privacy status");
    assert!(lock_result.rows_affected() > 0, "sidecar lock must touch a state row");
    let cold_started = std::time::Instant::now();
    let cold = client
        .get(format!("http://{cold_addr}/api/settings/system/privacy-status"))
        .header(reqwest::header::COOKIE, &cold_cookie)
        .send()
        .await
        .expect("cold privacy status");
    assert_eq!(
        cold.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        "a cold privacy read under SQLite pressure must return a bounded retry response"
    );
    assert_eq!(
        cold.headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert!(cold_started.elapsed() < std::time::Duration::from_millis(250));
    wait_for_admin_privacy_status_refresh(cold_state.as_ref()).await;
    assert_eq!(
        cold_state.proxy.admin_privacy_read_discards_for_test(),
        0,
        "a cold privacy read must preserve its connection while a WAL writer is active"
    );
    sqlx::query("ROLLBACK")
        .execute(&mut *cold_writer)
        .await
        .expect("release exclusive cold read lock");
    let _ = &cold_held;
    cold_state
        .proxy
        .verify_admin_privacy_read_connection_clean_for_test()
        .await
        .expect("the cold refresh must leave the next SQLite transaction clean");
    wait_for_admin_privacy_status_last_good(cold_state.as_ref()).await;
    let ready = client
        .get(format!("http://{cold_addr}/api/settings/system/privacy-status"))
        .header(reqwest::header::COOKIE, &cold_cookie)
        .send()
        .await
        .expect("privacy status after autonomous cold refresh");
    assert_eq!(ready.status(), reqwest::StatusCode::OK);
    let ready_body: serde_json::Value = ready
        .json()
        .await
        .expect("cold refresh privacy status json");
    assert_eq!(ready_body.get("coverage").and_then(|v| v.as_str()), Some("ok"));

    let _ = std::fs::remove_file(db_path);
    let _ = std::fs::remove_file(cold_db_path);
}

#[tokio::test]
async fn admin_privacy_status_serves_stale_last_good_without_cancelling_its_read_snapshot() {
    let db_path = temp_db_path("admin-privacy-status-singleflight-stale");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-admin-privacy-status-singleflight-stale".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
    )
    .await
    .expect("proxy created");
    let password = "admin-privacy-status-singleflight-stale-password";
    let (admin_addr, state) = spawn_builtin_keys_admin_server_with_state(proxy, password).await;
    prime_admin_privacy_status_for_test(state.clone()).await;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build client");
    let login = client
        .post(format!("http://{admin_addr}/api/admin/login"))
        .json(&serde_json::json!({ "password": password }))
        .send()
        .await
        .expect("admin login");
    let cookie = find_cookie_pair(login.headers(), BUILTIN_ADMIN_COOKIE_NAME)
        .expect("admin session cookie");
    let privacy_status_url = format!("http://{admin_addr}/api/settings/system/privacy-status");

    let warm = client
        .get(&privacy_status_url)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .expect("warm privacy status");
    assert_eq!(warm.status(), reqwest::StatusCode::OK);
    let refresh_count_before = admin_privacy_refresh_count_for_test(state.as_ref()).await;
    expire_admin_privacy_status_last_good_for_test(state.as_ref()).await;
    let pause = state
        .proxy
        .install_admin_privacy_read_pause_for_test()
        .await;
    let first_request = {
        let client = client.clone();
        let cookie = cookie.clone();
        let privacy_status_url = privacy_status_url.clone();
        tokio::spawn(async move {
            client
                .get(privacy_status_url)
                .header(reqwest::header::COOKIE, cookie)
                .send()
                .await
                .expect("stale privacy status")
        })
    };
    let stale = tokio::time::timeout(std::time::Duration::from_millis(225), first_request)
        .await
        .expect("last-good request must not wait for the refresh")
        .expect("stale request task joins");
    assert_eq!(stale.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = stale.json().await.expect("stale privacy status json");
    assert_eq!(body.get("coverage").and_then(|value| value.as_str()), Some("stale"));
    tokio::time::timeout(std::time::Duration::from_secs(2), pause.wait_until_arrived())
        .await
        .expect("the background refresh reached its controlled read pause");
    let second_started = std::time::Instant::now();
    let second = client
        .get(&privacy_status_url)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .expect("second stale privacy status");
    assert_eq!(second.status(), reqwest::StatusCode::OK);
    assert!(
        second_started.elapsed() < std::time::Duration::from_millis(225),
        "a refresh already in flight must not delay another stale reader"
    );
    assert_eq!(
        admin_privacy_refresh_count_for_test(state.as_ref()).await,
        refresh_count_before + 1,
        "concurrent request refreshes must be singleflight"
    );
    assert_eq!(
        state.proxy.admin_privacy_read_discards_for_test(),
        0,
        "the request budget must not discard an open read snapshot"
    );
    pause.release();
    wait_for_admin_privacy_status_refresh(state.as_ref()).await;
    let refresh_count_after_completion = admin_privacy_refresh_count_for_test(state.as_ref()).await;
    assert_eq!(
        start_admin_privacy_status_refresh(state.clone()).await,
        AdminPrivacyStatusRefreshStart::Fresh,
        "a completed refresh must publish fresh last-good before another claim can start"
    );
    assert_eq!(
        admin_privacy_refresh_count_for_test(state.as_ref()).await,
        refresh_count_after_completion,
        "a completion-boundary claim must not start a redundant privacy refresh"
    );

    expire_admin_privacy_status_last_good_for_test(state.as_ref()).await;
    let shutdown_pause = state
        .proxy
        .install_admin_privacy_read_pause_for_test()
        .await;
    let shutdown_stale = client
        .get(&privacy_status_url)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .expect("stale privacy status before shutdown");
    assert_eq!(shutdown_stale.status(), reqwest::StatusCode::OK);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        shutdown_pause.wait_until_arrived(),
    )
    .await
    .expect("the shutdown refresh reached its controlled read pause");
    let shutdown = {
        let state = state.clone();
        tokio::spawn(async move {
            shutdown_admin_privacy_status_refresh(state.as_ref()).await;
        })
    };
    tokio::task::yield_now().await;
    assert!(
        !shutdown.is_finished(),
        "shutdown must wait for the refresh close boundary"
    );
    assert_eq!(
        state.proxy.admin_privacy_read_discards_for_test(),
        0,
        "shutdown must not discard an open read snapshot"
    );
    shutdown_pause.release();
    shutdown.await.expect("shutdown task joins");
    state
        .proxy
        .verify_admin_privacy_read_connection_clean_for_test()
        .await
        .expect("the next SQLite transaction must be clean after refresh");

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn alerts_and_dashboard_recent_alerts_include_api_key_exhausted_and_job_failed() {
    let db_path = temp_db_path("alerts-dashboard-api-key-exhausted-job-failed");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-alerts-dashboard-api-key-exhausted-job-failed".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
    )
    .await
    .expect("proxy created");

    let key_id = proxy
        .list_api_key_metrics()
        .await
        .expect("list api key metrics")
        .into_iter()
        .next()
        .expect("seeded key exists")
        .id;

    let pool = connect_test_pool(&db_str).await;
    let now = Utc::now().timestamp();

    sqlx::query(
        r#"
        INSERT INTO api_key_maintenance_records (
            id,
            key_id,
            source,
            operation_code,
            operation_summary,
            reason_code,
            reason_summary,
            reason_detail,
            request_log_id,
            auth_token_log_id,
            auth_token_id,
            actor_user_id,
            actor_display_name,
            status_before,
            status_after,
            quarantine_before,
            quarantine_after,
            created_at
        ) VALUES (
            $1, $2, 'system', 'auto_mark_exhausted', '自动标记为 exhausted', 'quota_exhausted', '上游额度耗尽', NULL, NULL, NULL, NULL, NULL, NULL, 'active', 'exhausted', 0, 0, $3
        )
        "#,
    )
    .bind("maint-api-key-exhausted-1")
    .bind(&key_id)
    .bind(now - 30)
    .execute(&pool)
    .await
    .expect("insert api key exhausted alert");

    sqlx::query(
        r#"
        INSERT INTO scheduled_jobs (
            job_type, trigger_source, key_id, status, attempt, message, queued_at, started_at, finished_at
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        "#,
    )
    .bind("quota_sync")
    .bind("manual")
    .bind(&key_id)
    .bind("failed")
    .bind(2_i64)
    .bind("quota sync failed after upstream timeout")
    .bind(now - 25)
    .bind(now - 24)
    .bind(now - 20)
    .execute(&pool)
    .await
    .expect("insert failed scheduled job");

    for _ in 0..48 {
        proxy
            .advance_dashboard_alert_projection_slice()
            .await
            .expect("advance projected recent alerts before Dashboard read");
        tokio::task::yield_now().await;
        let summary = proxy
            .recent_alerts_summary(24)
            .await
            .expect("read projected recent alerts");
        if !summary.stale && summary.total_events == 2 {
            break;
        }
    }
    let projected_summary = proxy
        .recent_alerts_summary(24)
        .await
        .expect("read final projected recent alerts");
    assert_eq!(projected_summary.coverage, "ok");
    assert_eq!(projected_summary.total_events, 2);
    assert!(!projected_summary.stale);
    let mut direct_alerts = None;
    for _ in 0..128 {
        proxy
            .advance_dashboard_alert_projection_scheduler_step()
            .await
            .expect("advance full alert projection before admin read");
        if let Ok(events) = proxy
            .admin_alert_events_page(None, None, None, None, None, None, &[], 1, 20)
            .await
        {
            direct_alerts = Some(events);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(direct_alerts.is_some(), "direct admin alerts read did not become ready");
    let canonical_groups = proxy
        .admin_alert_groups_page(None, None, None, None, None, None, &[], 1, 20)
        .await
        .expect("canonical groups fixture");

    let admin_password = "alerts-dashboard-api-key-exhausted-job-failed-password";
    let (admin_addr, state) =
        spawn_builtin_keys_admin_server_with_state(proxy, admin_password).await;
    let canonical_events = direct_alerts
        .as_ref()
        .expect("canonical events fixture")
        .clone();
    super::super::record_admin_alerts_last_good(
        state.as_ref(),
        super::super::default_admin_alert_cache_key("events"),
        super::super::AdminAlertsReadCacheValue::Events(canonical_events),
    )
    .await;
    super::super::record_admin_alerts_last_good(
        state.as_ref(),
        super::super::default_admin_alert_cache_key("groups"),
        super::super::AdminAlertsReadCacheValue::Groups(canonical_groups),
    )
    .await;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build client");

    let login_resp = client
        .post(format!("http://{}/api/admin/login", admin_addr))
        .json(&serde_json::json!({ "password": admin_password }))
        .send()
        .await
        .expect("admin login");
    assert_eq!(login_resp.status(), reqwest::StatusCode::OK);
    let admin_cookie = find_cookie_pair(login_resp.headers(), BUILTIN_ADMIN_COOKIE_NAME)
        .expect("admin session cookie");
    let events_resp = client
        .get(format!("http://{}/api/alerts/events", admin_addr))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("alert events request");
    assert_eq!(events_resp.status(), reqwest::StatusCode::OK);
    let events_body: serde_json::Value = events_resp.json().await.expect("alert events json");
    let event_types: Vec<String> = events_body
        .get("items")
        .and_then(|value| value.as_array())
        .expect("events items")
        .iter()
        .filter_map(|item| item.get("type").and_then(|value| value.as_str()))
        .map(str::to_string)
        .collect();
    assert!(event_types.contains(&"api_key_exhausted".to_string()));
    assert!(event_types.contains(&"job_failed".to_string()));
    assert_eq!(
        events_body
            .get("items")
            .and_then(|value| value.as_array())
            .and_then(|items| items.iter().find(|item| item.get("type").and_then(|value| value.as_str()) == Some("job_failed")))
            .and_then(|item| item.pointer("/job/id"))
            .and_then(|value| value.as_i64()),
        Some(1)
    );

    let groups_resp = client
        .get(format!("http://{}/api/alerts/groups", admin_addr))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("alert groups request");
    assert_eq!(groups_resp.status(), reqwest::StatusCode::OK);
    let groups_body: serde_json::Value = groups_resp.json().await.expect("alert groups json");
    let group_types: Vec<String> = groups_body
        .get("items")
        .and_then(|value| value.as_array())
        .expect("group items")
        .iter()
        .filter_map(|item| item.get("type").and_then(|value| value.as_str()))
        .map(str::to_string)
        .collect();
    assert!(group_types.contains(&"api_key_exhausted".to_string()));
    assert!(group_types.contains(&"job_failed".to_string()));

    let overview_resp = client
        .get(format!("http://{}/api/dashboard/overview", admin_addr))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("dashboard overview request");
    assert_eq!(overview_resp.status(), reqwest::StatusCode::OK);
    let overview_body: serde_json::Value =
        overview_resp.json().await.expect("dashboard overview json");

    let counts_by_type = overview_body
        .pointer("/recentAlerts/countsByType")
        .and_then(|value| value.as_array())
        .expect("recent alerts counts by type");
    let recent_alert_types: Vec<String> = counts_by_type
        .iter()
        .filter_map(|item| item.get("type").and_then(|value| value.as_str()))
        .map(str::to_string)
        .collect();
    assert!(recent_alert_types.contains(&"api_key_exhausted".to_string()));
    assert!(recent_alert_types.contains(&"job_failed".to_string()));

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn admin_alerts_canonical_build_advances_through_a_retention_prune() {
    let db_path = temp_db_path("admin-alerts-canonical-retention-prune");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-admin-alerts-canonical-retention-prune".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
    )
    .await
    .expect("proxy created");
    let pool = connect_test_pool(&db_str).await;
    let now = chrono::Utc::now().timestamp();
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
    .execute(&pool)
    .await
    .expect("seed a resumable canonical aggregation");
    let payload = serde_json::json!({
        "source_kind": "auth_token_log",
        "source_id": "retention-prune-source",
        "row_sort_id": "atl:retention-prune",
        "alert_type": "upstream_error",
        "occurred_at": now,
        "token_id": "retention-prune-token",
        "key_id": null,
        "request_log_id": null,
        "method": "POST",
        "path": "/mcp",
        "query": null,
        "request_kind_key": "mcp_call",
        "request_kind_label": "MCP call",
        "request_kind_detail": "POST /mcp",
        "result_status": "error",
        "failure_kind": "other",
        "error_message": "HTTP 500",
        "counts_business_quota": false,
        "user_id": null,
        "user_display_name": null,
        "user_username": null,
        "reason_code": null,
        "reason_summary": null,
        "reason_detail": null,
        "job_id": null,
        "job_type": null,
        "job_trigger_source": null,
        "job_status": null,
        "job_attempt": null,
        "job_message": null,
        "job_queued_at": null,
        "job_started_at": null,
        "job_finished_at": null
    })
    .to_string();
    sqlx::query(
        r#"INSERT INTO observability.admin_alert_canonical_group_events
               (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                partition_key, payload_json)
           VALUES (2, 'auth_token_log', 'retention-prune-source', $1,
                   'auth_token_log:retention-prune-source',
                   'upstream_error:token:retention-prune-token:mcp_call', $2)"#,
    )
    .bind(now)
    .bind(payload)
    .execute(&pool)
    .await
    .expect("seed a compat partition event");

    // A retention prune marks every projection source stale and moves the fence.
    let pruned = sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state \
            SET generation = generation + 1, observed_at = $1, \
                stale_reason = 'retention_pruned'",
    )
    .bind(now)
    .execute(&pool)
    .await
    .expect("mark projection sources pruned")
    .rows_affected();
    assert_eq!(pruned, 3, "the projection state has three sources");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state \
            SET generation = generation + 1",
    )
    .execute(&pool)
    .await
    .expect("move the history fence");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_revision_state \
            SET revision = revision + 1 WHERE singleton = 1",
    )
    .execute(&pool)
    .await
    .expect("move the projection revision");

    let state = Arc::new(AppState {
        proxy,
        static_dir: None,
        forward_auth: ForwardAuthConfig::new(None, None, None, None),
        forward_auth_enabled: false,
        builtin_admin: BuiltinAdminAuth::new(false, None, None),
        admin_passkey: AdminPasskeyOptions::disabled(),
        linuxdo_oauth: LinuxDoOAuthOptions::disabled(),
        linuxdo_credit: LinuxDoCreditOptions::disabled(),
        node_id: "canonical-retention-prune".to_string(),
        dev_open_admin: false,
        usage_base: "http://127.0.0.1:58088".to_string(),
        api_key_ip_geo_origin: "https://api.country.is".to_string(),
        dashboard_overview_cache: new_dashboard_overview_cache(),
        remote_attempt_admission: new_remote_attempt_admission(),
    });
    let pause = install_admin_alerts_warm_after_groups_pause_for_test(state.as_ref()).await;
    prewarm_admin_alerts(state.clone()).await;
    tokio::time::timeout(std::time::Duration::from_secs(20), pause.wait_until_arrived())
        .await
        .expect("the staged canonical build must deliver its model through the prune");
    let published: (i64, i64, i64) = sqlx::query_as(
        "SELECT active_generation, build_generation, active_row_count \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(&pool)
    .await
    .expect("read the published canonical state");
    assert_eq!(published, (2, 0, 1));
    pause.release();
    stop_admin_alerts_prewarm_for_test(state.as_ref()).await;

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn admin_alerts_warm_slot_drives_a_staged_build_without_idling() {
    let db_path = temp_db_path("admin-alerts-canonical-warm-continuous");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-admin-alerts-canonical-warm-continuous".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
    )
    .await
    .expect("proxy created");
    let pool = connect_test_pool(&db_str).await;
    let now = chrono::Utc::now().timestamp();
    // Enough staged partitions that the build cannot finish inside one warm slot.
    const PARTITIONS: i64 = 600;
    let source_fence = proxy
        .admin_alerts_canonical_warm_projection_fence()
        .await
        .expect("read source fence");
    sqlx::query(
        r#"UPDATE observability.admin_alert_canonical_groups_state
              SET active_generation = 1, active_row_count = 3, active_projection_revision = 1,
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
    .execute(&pool)
    .await
    .expect("seed a staged canonical build");
    sqlx::query(
        r#"INSERT INTO observability.admin_alert_canonical_groups
               (build_generation, position, last_seen, total_count, alert_type, group_id,
                payload_json)
           SELECT 1, g, $1, 1, 'upstream_error', 'served-' || g, ''
             FROM generate_series(1, 3) AS g"#,
    )
    .bind(now)
    .execute(&pool)
    .await
    .expect("seed the served generation");

    let mut source_ids = Vec::with_capacity(PARTITIONS as usize);
    let mut occurred_ats = Vec::with_capacity(PARTITIONS as usize);
    let mut row_sort_ids = Vec::with_capacity(PARTITIONS as usize);
    let mut partition_keys = Vec::with_capacity(PARTITIONS as usize);
    let mut payloads = Vec::with_capacity(PARTITIONS as usize);
    for index in 0..PARTITIONS {
        let source_id = format!("warm-continuous-source-{index:04}");
        let row_sort_id = format!("atl:warm-continuous-{index:04}");
        let token_id = format!("warm-continuous-token-{index:04}");
        let occurred_at = now + index;
        partition_keys.push(format!("upstream_error:token:{token_id}:mcp_call"));
        payloads.push(
            serde_json::json!({
                "source_kind": "auth_token_log",
                "source_id": source_id,
                "row_sort_id": row_sort_id,
                "alert_type": "upstream_error",
                "occurred_at": occurred_at,
                "token_id": token_id,
                "key_id": null,
                "request_log_id": null,
                "method": "POST",
                "path": "/mcp",
                "query": null,
                "request_kind_key": "mcp_call",
                "request_kind_label": "MCP call",
                "request_kind_detail": "POST /mcp",
                "result_status": "error",
                "failure_kind": "other",
                "error_message": "HTTP 500",
                "counts_business_quota": false,
                "user_id": null,
                "user_display_name": null,
                "user_username": null,
                "reason_code": null,
                "reason_summary": null,
                "reason_detail": null,
                "job_id": null,
                "job_type": null,
                "job_trigger_source": null,
                "job_status": null,
                "job_attempt": null,
                "job_message": null,
                "job_queued_at": null,
                "job_started_at": null,
                "job_finished_at": null
            })
            .to_string(),
        );
        source_ids.push(source_id);
        occurred_ats.push(occurred_at);
        row_sort_ids.push(row_sort_id);
    }
    sqlx::query(
        r#"INSERT INTO observability.admin_alert_canonical_group_events
               (build_generation, source_kind, source_id, occurred_at, row_sort_id,
                partition_key, payload_json)
           SELECT 2, 'auth_token_log', seeded.source_id, seeded.occurred_at,
                  seeded.row_sort_id, seeded.partition_key, seeded.payload_json
             FROM UNNEST($1::text[], $2::bigint[], $3::text[], $4::text[], $5::text[])
                  AS seeded(source_id, occurred_at, row_sort_id, partition_key, payload_json)"#,
    )
    .bind(&source_ids)
    .bind(&occurred_ats)
    .bind(&row_sort_ids)
    .bind(&partition_keys)
    .bind(&payloads)
    .execute(&pool)
    .await
    .expect("seed one staged partition per source row");

    let state = Arc::new(AppState {
        proxy,
        static_dir: None,
        forward_auth: ForwardAuthConfig::new(None, None, None, None),
        forward_auth_enabled: false,
        builtin_admin: BuiltinAdminAuth::new(false, None, None),
        admin_passkey: AdminPasskeyOptions::disabled(),
        linuxdo_oauth: LinuxDoOAuthOptions::disabled(),
        linuxdo_credit: LinuxDoCreditOptions::disabled(),
        node_id: "canonical-warm-continuous".to_string(),
        dev_open_admin: false,
        usage_base: "http://127.0.0.1:58088".to_string(),
        api_key_ip_geo_origin: "https://api.country.is".to_string(),
        dashboard_overview_cache: new_dashboard_overview_cache(),
        remote_attempt_admission: new_remote_attempt_admission(),
    });
    // An aged generation is what production runs: the warm loop takes a
    // liveness slot for every staged build slot, which is the state the removed
    // inter-slot pause used to idle in.
    age_admin_alerts_prewarm_progress_for_test(state.as_ref(), std::time::Duration::from_secs(130))
        .await;
    prewarm_admin_alerts(state.clone()).await;

    // The controller owns the build, so watch what a reader sees: the staged
    // generation must keep being served, and the replacement must not stall
    // between slots. A slot that passed its budget and then idled would show up
    // as a multi-second gap without a published group.
    let started = tokio::time::Instant::now();
    let mut last_progress_at = started;
    let mut longest_stall = std::time::Duration::ZERO;
    let mut staged_groups = 0_i64;
    let published = loop {
        let (build_generation, active_generation, active_row_count, next_position): (
            i64,
            i64,
            i64,
            i64,
        ) = sqlx::query_as(
            "SELECT build_generation, active_generation, active_row_count, build_next_position \
               FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        )
        .fetch_one(&pool)
        .await
        .expect("read the canonical build state");
        let observed_at = tokio::time::Instant::now();
        if build_generation == 0 && active_generation == 2 {
            break active_row_count;
        }
        assert_eq!(
            (active_generation, active_row_count),
            (1, 3),
            "the served generation must keep answering reads while the replacement stages"
        );
        if next_position > staged_groups {
            staged_groups = next_position;
            last_progress_at = observed_at;
        } else {
            longest_stall = longest_stall.max(observed_at.duration_since(last_progress_at));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(120),
            "the staged canonical build did not publish within 120 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_eq!(
        published, PARTITIONS,
        "every staged partition publishes in the swapped generation"
    );
    assert!(
        longest_stall < std::time::Duration::from_secs(3),
        "a warm controller slot must keep driving a staged build; the longest gap without a \
         published group was {longest_stall:?}"
    );

    stop_admin_alerts_prewarm_for_test(state.as_ref()).await;
    let _ = std::fs::remove_file(db_path);
}

