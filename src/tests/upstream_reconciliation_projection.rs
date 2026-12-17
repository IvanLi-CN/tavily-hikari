use super::upstream_reconciliation::{local_ts, reconciliation_test_db_path};
use super::*;
use axum::{Json, Router, routing::get};
use std::{sync::atomic::Ordering, time::Duration};
use tokio::net::TcpListener;

#[tokio::test]
async fn reconciliation_candidates_prioritize_partial_observations() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-partial-priority"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-partial-priority")
        .await
        .expect("create shared upstream key");
    let period_start = now - 1_200;
    let period_end = now - 900;
    for (token_id, period_code) in [
        ("token-partial-observation", "2026-07-15/S1-partial"),
        ("token-fresh-candidate", "2026-07-15/S1-fresh"),
    ] {
        sqlx::query(
            r#"
            INSERT INTO upstream_reconciliation_usage (
                token_id, key_id, period_code, project_id, billing_subject, period_start, period_end,
                request_count, first_used_at, last_used_at, updated_at, settlement_mode
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9, $10, 'shadow')
            "#,
        )
        .bind(token_id)
        .bind(&key_id)
        .bind(period_code)
        .bind(format!("project-{token_id}"))
        .bind(format!("account:{token_id}"))
        .bind(period_start)
        .bind(period_end)
        .bind(period_start)
        .bind(period_end)
        .bind(period_end)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("insert candidate usage");
    }
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_key_observations (
             token_id, period_code, work_generation, key_id, upstream_usage, observed_at
           ) VALUES ($1, $2, 1, $3, 5, $4)"#,
    )
    .bind("token-partial-observation")
    .bind("2026-07-15/S1-partial")
    .bind(&key_id)
    .bind(now - 10)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert partial key observation");

    let batch = proxy
        .key_store
        .next_upstream_reconciliation_candidates(2)
        .await
        .expect("load candidate batch");
    assert_eq!(batch.candidates.len(), 2);
    assert_eq!(
        batch.candidates[0].token_id, "token-partial-observation",
        "a candidate with a durable partial observation must resume before a fresh candidate"
    );

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_projection_micro_slices_resume() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-projection-slices"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    sqlx::query("DROP TRIGGER trg_upstream_reconciliation_usage_work_insert ON core.upstream_reconciliation_usage")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("disable live projection for backfill fixture");
    proxy
        .key_store
        .set_meta_i64(
            META_KEY_UPSTREAM_RECONCILIATION_WORK_PROJECTION_COMPLETE_V1,
            0,
        )
        .await
        .expect("mark historical projection pending");
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 0 WHERE id = 'local'",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("reset projection controller state");
    sqlx::query(
        r#"WITH RECURSIVE rows(n) AS (
             VALUES(1) UNION ALL SELECT n + 1 FROM rows WHERE n < 60
           )
           INSERT INTO upstream_reconciliation_usage (
             token_id, key_id, period_code, project_id, billing_subject,
             period_start, period_end, request_count, first_used_at,
             last_used_at, updated_at, settlement_mode
           )
           SELECT ('slice-token-' || lpad(CAST(n AS text), 3, '0')), ('slice-key-' || lpad(CAST(n AS text), 3, '0')),
                  '2026-07-15/S1', ('slice-project-' || lpad(CAST(n AS text), 3, '0')),
                  ('token:slice-' || lpad(CAST(n AS text), 3, '0')), $1, $2, 1, $3, $4, $5, 'shadow'
           FROM rows"#,
    )
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 1_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert projection fixture");

    proxy
        .key_store
        .advance_upstream_reconciliation_work_projection()
        .await
        .expect("advance one projection slice");
    let projected: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM upstream_reconciliation_work")
        .fetch_one(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("count projected work");
    assert_eq!(
        projected, 25,
        "the first durable micro-slice starts at 25 rows"
    );

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
#[ignore = "SQLite-specific: query plan assertion"]
async fn reconciliation_research_selector_rotates_with_a_claim_fenced_cursor() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-research-selector"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    for index in 0..3 {
        let token_id = format!("selector-token-{index}");
        let key_id = format!("selector-key-{index}");
        let period_code = format!("2026-07-15/R{index}");
        let request_id = format!("selector-request-{index}");
        sqlx::query(
            r#"INSERT INTO upstream_reconciliation_usage (
                 token_id, key_id, period_code, project_id, billing_subject,
                 period_start, period_end, request_count, first_used_at, last_used_at,
                 updated_at, settlement_mode
               ) VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9, $10, 'shadow')"#,
        )
        .bind(&token_id)
        .bind(&key_id)
        .bind(&period_code)
        .bind(format!("selector-project-{index}"))
        .bind(format!("token:{token_id}"))
        .bind(now - 4_000)
        .bind(now - 900)
        .bind(now - 4_000)
        .bind(now - 900)
        .bind(now - 900)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed selector usage");
        sqlx::query(
            r#"INSERT INTO upstream_reconciliation_research (
                 request_id, token_id, key_id, period_code, created_at, terminal_at, updated_at
               ) VALUES ($1, $2, $3, $4, $5, NULL, $6)"#,
        )
        .bind(request_id)
        .bind(token_id)
        .bind(key_id)
        .bind(period_code)
        .bind(now - 900)
        .bind(now - 900)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed selector research");
    }

    let query_plan: Vec<String> = sqlx::query(
        "EXPLAIN QUERY PLAN SELECT request_id FROM upstream_reconciliation_research
          WHERE terminal_at IS NULL AND next_poll_at <= 9999999999
          ORDER BY next_poll_at, key_id, request_id LIMIT 80",
    )
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("explain research selector")
    .into_iter()
    .map(|row| row.try_get("detail").expect("read selector plan detail"))
    .collect();
    assert!(
        query_plan
            .iter()
            .any(|detail| detail.contains("idx_upstream_reconciliation_research_due_scan")),
        "research selection must seek through the covering due index"
    );

    let first = proxy
        .key_store
        .next_upstream_reconciliation_research_candidates(2)
        .await
        .expect("read first research page");
    assert_eq!(first.candidates.len(), 2);
    let first_ids = first
        .candidates
        .iter()
        .map(|candidate| candidate.request_id.clone())
        .collect::<std::collections::HashSet<_>>();
    proxy
        .key_store
        .accept_upstream_reconciliation_research_cursor(
            first.next_cursor.as_ref(),
            first.wrapped,
            None,
        )
        .await
        .expect("accept first cursor page");

    let second = proxy
        .key_store
        .next_upstream_reconciliation_research_candidates(2)
        .await
        .expect("read second research page");
    assert_eq!(second.candidates.len(), 1);
    assert!(
        second
            .candidates
            .iter()
            .all(|candidate| !first_ids.contains(&candidate.request_id)),
        "accepted cursor must not return a duplicate candidate"
    );
    proxy
        .key_store
        .accept_upstream_reconciliation_research_cursor(
            second.next_cursor.as_ref(),
            second.wrapped,
            None,
        )
        .await
        .expect("accept second cursor page");

    let wrapped = proxy
        .key_store
        .next_upstream_reconciliation_research_candidates(2)
        .await
        .expect("wrap the research cursor once");
    assert!(wrapped.wrapped);
    assert_eq!(wrapped.candidates.len(), 2);

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_research_selects_inside_the_settlement_window_and_expires_the_rest() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-research-window"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-research-window")
        .await
        .expect("create research window key");
    for (token_id, period_code, period_start, period_end, request_id) in [
        (
            "research-window-in-token",
            "2026-07-15/S1",
            now - 4_000,
            now - 900,
            "research-window-in-request",
        ),
        (
            "research-window-out-token",
            "2026-07-14/S1",
            now - 90_000,
            now - 90_000,
            "research-window-out-request",
        ),
    ] {
        sqlx::query(
            r#"INSERT INTO upstream_reconciliation_usage (
                 token_id, key_id, period_code, project_id, billing_subject,
                 period_start, period_end, request_count, first_used_at, last_used_at,
                 updated_at, settlement_mode
               ) VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9, $10, 'shadow')"#,
        )
        .bind(token_id)
        .bind(&key_id)
        .bind(period_code)
        .bind(format!("project-{token_id}"))
        .bind(format!("token:{token_id}"))
        .bind(period_start)
        .bind(period_end)
        .bind(period_start)
        .bind(period_end)
        .bind(period_end)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed research window usage");
        sqlx::query(
            r#"INSERT INTO upstream_reconciliation_research (
                 request_id, token_id, key_id, period_code, created_at, terminal_at, updated_at
               ) VALUES ($1, $2, $3, $4, $5, NULL, $6)"#,
        )
        .bind(request_id)
        .bind(token_id)
        .bind(&key_id)
        .bind(period_code)
        .bind(period_end)
        .bind(period_end)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed research window row");
    }

    let page = proxy
        .key_store
        .next_upstream_reconciliation_research_candidates(10)
        .await
        .expect("read research window page");
    let ids = page
        .candidates
        .iter()
        .map(|candidate| candidate.request_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["research-window-in-request"],
        "only rows inside the 24h settlement window may be polled"
    );

    assert_eq!(
        proxy
            .key_store
            .expire_upstream_reconciliation_research_past_window(10)
            .await
            .expect("expire past-window research"),
        1
    );
    assert_eq!(
        proxy
            .key_store
            .expire_upstream_reconciliation_research_past_window(10)
            .await
            .expect("repeat past-window expiry"),
        0,
        "expired rows must leave the pollable set"
    );
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        Option<i64>,
        i64,
        String,
        Option<String>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT request_id, terminal_at, next_poll_at, poll_resolution, \
                    last_poll_outcome, last_poll_error_kind \
             FROM upstream_reconciliation_research ORDER BY request_id",
    )
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read research window rows");
    assert_eq!(
        rows,
        vec![
            (
                "research-window-in-request".to_string(),
                None,
                0,
                "pollable".to_string(),
                None,
                None,
            ),
            (
                "research-window-out-request".to_string(),
                None,
                0,
                "expired".to_string(),
                Some("expired".to_string()),
                None,
            ),
        ]
    );
    assert!(
        proxy
            .key_store
            .has_due_upstream_reconciliation_research()
            .await
            .expect("read research due state"),
        "the in-window row must stay due"
    );
    proxy
        .key_store
        .mark_upstream_reconciliation_research_terminal("research-window-in-request")
        .await
        .expect("settle the in-window research row");
    assert!(
        !proxy
            .key_store
            .has_due_upstream_reconciliation_research()
            .await
            .expect("read research due state after terminal"),
        "expired and terminal rows must not keep Research due"
    );
    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_research_selector_skips_open_window_rows() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 8, 5, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-research-open"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-research-open")
        .await
        .expect("create open-window key");
    // Open-window rows are due (next_poll_at 0) but their period has not ended, so settlement
    // cannot use a poll yet. They sort ahead of the in-window row, and 120 of them exceed the
    // 80-row raw page: without a window predicate in the preselect the page stays empty.
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_usage (
             token_id, key_id, period_code, project_id, billing_subject,
             period_start, period_end, request_count, first_used_at, last_used_at,
             updated_at, settlement_mode
           ) SELECT 'open-window-token-' || g, $1, '2026-08-05/S2', 'open-project-' || g,
                    'token:open-window-' || g, $2, $3, 1, $2, $3, $3, 'shadow'
             FROM generate_series(0, 119) AS g"#,
    )
    .bind(&key_id)
    .bind(now - 60)
    .bind(now + 3_600)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed open-window usage");
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_research (
             request_id, token_id, key_id, period_code, created_at, terminal_at, updated_at
           ) SELECT 'aa-open-window-request-' || g, 'open-window-token-' || g, $1,
                    '2026-08-05/S2', $2, NULL, $3
             FROM generate_series(0, 119) AS g"#,
    )
    .bind(&key_id)
    .bind(now - 60)
    .bind(now - 60)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed open-window research");
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_usage (
             token_id, key_id, period_code, project_id, billing_subject,
             period_start, period_end, request_count, first_used_at, last_used_at,
             updated_at, settlement_mode
           ) VALUES ('closed-window-token', $1, '2026-08-05/S1', 'closed-project',
                    'token:closed-window', $2, $3, 1, $2, $3, $3, 'shadow')"#,
    )
    .bind(&key_id)
    .bind(now - 4_000)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed closed-window usage");
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_research (
             request_id, token_id, key_id, period_code, created_at, terminal_at, updated_at
           ) VALUES ('zz-closed-window-request', 'closed-window-token', $1, '2026-08-05/S1',
                    $2, NULL, $3)"#,
    )
    .bind(&key_id)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed closed-window research");

    let page = proxy
        .key_store
        .next_upstream_reconciliation_research_candidates(10)
        .await
        .expect("read research page with open-window rows");
    let ids = page
        .candidates
        .iter()
        .map(|candidate| candidate.request_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["zz-closed-window-request"],
        "open-window rows must not fill the page ahead of an in-window row"
    );
    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_reaches_two_candidates_inside_one_remote_window() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-two-candidates"],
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
        .expect("save compare-only settings");
    let key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-two-candidates")
        .await
        .expect("create reconciliation key");
    for token_id in ["first-candidate-token", "second-candidate-token"] {
        sqlx::query(
            r#"
            INSERT INTO upstream_reconciliation_usage (
                token_id, key_id, period_code, project_id, billing_subject, period_start, period_end,
                request_count, first_used_at, last_used_at, updated_at, settlement_mode
            ) VALUES ($1, $2, '2026-07-15/S1', $3, $4, $5, $6, 1, $7, $8, $9, 'shadow')
            "#,
        )
        .bind(token_id)
        .bind(&key_id)
        .bind(format!("project-{token_id}"))
        .bind(format!("token:{token_id}"))
        .bind(now - 4_000)
        .bind(now - 900)
        .bind(now - 1_000)
        .bind(now - 900)
        .bind(now - 900)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed reconciliation usage");
    }
    let usage_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let usage_hits_for_route = Arc::clone(&usage_hits);
    let app = Router::new().route(
        "/usage",
        get(move || {
            let usage_hits = Arc::clone(&usage_hits_for_route);
            async move {
                usage_hits.fetch_add(1, Ordering::SeqCst);
                Json(serde_json::json!({ "key": { "usage": 0 } }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind reconciliation upstream");
    let addr = listener
        .local_addr()
        .expect("read reconciliation upstream address");
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .expect("serve reconciliation upstream");
    });

    assert_eq!(
        proxy
            .run_upstream_reconciliation_once(&format!("http://{addr}"))
            .await
            .expect("run reconciliation over two candidates"),
        2
    );
    assert_eq!(
        usage_hits.load(Ordering::SeqCst),
        2,
        "both candidates must reach the upstream inside a single run"
    );

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_due_research_uses_reserved_budget_after_a_slow_main_attempt() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-research-reserve"],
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
    settings.upstream_precise_reconciliation_enabled = false;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("save compare-only settings");
    let key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-research-reserve")
        .await
        .expect("create reconciliation key");

    for (token_id, period_code, project_id, billing_subject) in [
        (
            "slow-main-token",
            "2026-07-15/S1",
            "project-slow-main",
            "token:slow-main-token",
        ),
        (
            "reserved-research-token",
            "2026-07-15/R1",
            "project-reserved-research",
            "token:reserved-research-token",
        ),
    ] {
        sqlx::query(
            r#"
            INSERT INTO upstream_reconciliation_usage (
                token_id, key_id, period_code, project_id, billing_subject, period_start, period_end,
                request_count, first_used_at, last_used_at, updated_at, settlement_mode
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9, $10, 'shadow')
            "#,
        )
        .bind(token_id)
        .bind(&key_id)
        .bind(period_code)
        .bind(project_id)
        .bind(billing_subject)
        .bind(now - 4_000)
        .bind(now - 900)
        .bind(now - 1_000)
        .bind(now - 900)
        .bind(now - 900)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed reconciliation usage");
    }
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_research (
            request_id, token_id, key_id, period_code, created_at, terminal_at, updated_at
        ) VALUES ($1, $2, $3, $4, $5, NULL, $6)
        "#,
    )
    .bind("reserved-research-request")
    .bind("reserved-research-token")
    .bind(&key_id)
    .bind("2026-07-15/R1")
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed due research");
    sqlx::query(
        r#"
        UPDATE upstream_reconciliation_work
        SET completed_generation = work_generation
        WHERE token_id = 'reserved-research-token' AND period_code = '2026-07-15/R1'
        "#,
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("keep pending research out of main settlement work");

    let usage_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let usage_hits_for_route = Arc::clone(&usage_hits);
    let research_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let research_hits_for_route = Arc::clone(&research_hits);
    let app = Router::new()
        .route(
            "/usage",
            get(move || {
                let usage_hits = Arc::clone(&usage_hits_for_route);
                async move {
                    usage_hits.fetch_add(1, Ordering::SeqCst);
                    // Slower than this candidate's share of the remote window.
                    tokio::time::sleep(Duration::from_millis(9_500)).await;
                    Json(serde_json::json!({ "key": { "usage": 0 } }))
                }
            }),
        )
        .route(
            "/research/reserved-research-request",
            get(move || {
                let research_hits = Arc::clone(&research_hits_for_route);
                async move {
                    research_hits.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "status": "completed" }))
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind reconciliation upstream");
    let addr = listener
        .local_addr()
        .expect("read reconciliation upstream address");
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .expect("serve reconciliation upstream");
    });

    assert_eq!(
        proxy
            .run_upstream_reconciliation_once_with_research_channel(
                &format!("http://{addr}"),
                crate::ReconciliationResearchChannel::BypassReserved,
            )
            .await
            .expect("run reconciliation with a slow main attempt"),
        0
    );
    // The candidate is bounded by its share of the remote window, so the slow
    // upstream is cut and recorded as a retryable main wait instead of
    // consuming the whole run. The proxy sender may use one direct fallback
    // inside that same bounded attempt, so the upstream sees the attempt's
    // wire sends rather than an unbounded retry loop.
    assert!(
        (1..=2).contains(&usage_hits.load(Ordering::SeqCst)),
        "a slow main candidate must stay inside one bounded attempt"
    );
    let slow_settlement: (String, Option<String>, i64) = sqlx::query_as(
        "SELECT status, degraded_reason, attempt_count FROM core.upstream_reconciliation_settlements WHERE settlement_key = 'v1:slow-main-token:2026-07-15/S1'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read slow main settlement");
    assert_eq!(slow_settlement.0, "waiting");
    assert_eq!(slow_settlement.2, 1);
    let slow_work: (i64, i64, i64, Option<String>) = sqlx::query_as(
        "SELECT work_generation, completed_generation, transport_failure_streak, last_outcome FROM core.upstream_reconciliation_work WHERE token_id = 'slow-main-token' AND period_code = '2026-07-15/S1'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read slow main work");
    assert!(
        slow_work.1 < slow_work.0,
        "a cut candidate keeps its work incomplete for the next run"
    );
    assert_eq!(slow_work.2, 1);
    assert_eq!(slow_work.3.as_deref(), Some("transport_failure"));
    assert_eq!(
        research_hits.load(Ordering::SeqCst),
        1,
        "a due research item must receive its reserved request window after the durable main retry"
    );
    let research_terminal_at: Option<i64> = sqlx::query_scalar(
        "SELECT terminal_at FROM upstream_reconciliation_research WHERE request_id = 'reserved-research-request'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read research terminal state");
    assert_eq!(research_terminal_at, Some(now));
    let (_, attempted_candidate_count, _, _, _, _) = proxy
        .key_store
        .upstream_reconciliation_last_run_stats()
        .await
        .expect("read reconciliation run stats");
    assert_eq!(
        attempted_candidate_count, 1,
        "the due research reservation must not turn one main work item into another candidate"
    );
    let actual_adjustments: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM billing_reconciliation_adjustments")
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("count actual billing adjustments");
    assert_eq!(actual_adjustments, 0);

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
#[ignore = "drives the SQLite admission runtime, which no longer exists after the PostgreSQL cutover"]
async fn reconciliation_unknown_research_eligibility_preserves_two_main_remote_attempts() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec![
            "tvly-reconciliation-main-capacity-one",
            "tvly-reconciliation-main-capacity-two",
        ],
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
    settings.upstream_precise_reconciliation_enabled = false;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("save compare-only settings");
    let first_key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-main-capacity-one")
        .await
        .expect("create first reconciliation key");
    let second_key_id = proxy
        .add_or_undelete_key("tvly-reconciliation-main-capacity-two")
        .await
        .expect("create second reconciliation key");
    for key_id in [&first_key_id, &second_key_id] {
        sqlx::query(
            r#"
            INSERT INTO upstream_reconciliation_usage (
                token_id, key_id, period_code, project_id, billing_subject, period_start, period_end,
                request_count, first_used_at, last_used_at, updated_at, settlement_mode
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9, $10, 'shadow')
            "#,
        )
        .bind("two-main-attempts-token")
        .bind(key_id)
        .bind("2026-07-15/S1")
        .bind("project-two-main-attempts")
        .bind("token:two-main-attempts-token")
        .bind(now - 4_000)
        .bind(now - 900)
        .bind(now - 1_000)
        .bind(now - 900)
        .bind(now - 900)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("seed two-key reconciliation usage");
    }
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_usage (
            token_id, key_id, period_code, project_id, billing_subject, period_start, period_end,
            request_count, first_used_at, last_used_at, updated_at, settlement_mode
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9, $10, 'shadow')
        "#,
    )
    .bind("current-period-research-token")
    .bind(&first_key_id)
    .bind("2026-07-15/S2")
    .bind("project-current-period-research")
    .bind("token:current-period-research-token")
    .bind(now - 900)
    .bind(now + 3_600)
    .bind(now - 900)
    .bind(now)
    .bind(now)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed current-period research usage");
    sqlx::query(
        r#"
        INSERT INTO upstream_reconciliation_research (
            request_id, token_id, key_id, period_code, created_at, terminal_at, updated_at
        ) VALUES ($1, $2, $3, $4, $5, NULL, $6)
        "#,
    )
    .bind("current-period-research-request")
    .bind("current-period-research-token")
    .bind(&first_key_id)
    .bind("2026-07-15/S2")
    .bind(now)
    .bind(now)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed current-period research");
    sqlx::query(
        r#"
        UPDATE upstream_reconciliation_work
        SET completed_generation = work_generation
        WHERE token_id = 'current-period-research-token' AND period_code = '2026-07-15/S2'
        "#,
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("keep current-period research out of main settlement work");
    assert!(
        !proxy
            .key_store
            .has_due_upstream_reconciliation_research()
            .await
            .expect("read Research eligibility"),
        "current-period Research must not reserve main settlement capacity"
    );

    let usage_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let usage_hits_for_route = Arc::clone(&usage_hits);
    let app = Router::new().route(
        "/usage",
        get(move || {
            let usage_hits = Arc::clone(&usage_hits_for_route);
            async move {
                usage_hits.fetch_add(1, Ordering::SeqCst);
                Json(serde_json::json!({ "key": { "usage": 0 } }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind reconciliation upstream");
    let addr = listener
        .local_addr()
        .expect("read reconciliation upstream address");
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .expect("serve reconciliation upstream");
    });

    proxy.fail_next_reconciliation_research_read_for_test();
    assert_eq!(
        proxy
            .run_upstream_reconciliation_once(&format!("http://{addr}"))
            .await
            .expect("run reconciliation with an unavailable Research eligibility probe"),
        1
    );
    assert_eq!(
        usage_hits.load(Ordering::SeqCst),
        2,
        "an unavailable Research eligibility probe must not defer main settlement"
    );
    let (_, attempted_candidate_count, _, _, _, _) = proxy
        .key_store
        .upstream_reconciliation_last_run_stats()
        .await
        .expect("read reconciliation run stats");
    assert_eq!(attempted_candidate_count, 1);
    let research_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM upstream_reconciliation_research WHERE terminal_at IS NULL",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("count current-period research");
    assert_eq!(
        research_count, 1,
        "current-period Research must remain unpolled"
    );
    let actual_adjustments: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM billing_reconciliation_adjustments")
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("count actual billing adjustments");
    assert_eq!(actual_adjustments, 0);

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
#[ignore = "SQLite-specific: query plan assertion"]
async fn reconciliation_projection_preserves_global_min_across_backfill_pages() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-projection-pages"],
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
    sqlx::query("DROP TRIGGER trg_upstream_reconciliation_usage_work_insert ON core.upstream_reconciliation_usage")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("disable live projection for backfill fixture");
    proxy
        .key_store
        .set_meta_i64(
            META_KEY_UPSTREAM_RECONCILIATION_WORK_PROJECTION_COMPLETE_V1,
            0,
        )
        .await
        .expect("mark existing usage projection pending");
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 0 WHERE id = 'local'",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("reset projection controller state");
    sqlx::query(
        r#"WITH RECURSIVE rows(n) AS (
             VALUES(1) UNION ALL SELECT n + 1 FROM rows WHERE n < 501
           )
           INSERT INTO upstream_reconciliation_usage (
             token_id, key_id, period_code, project_id, billing_subject,
             period_start, period_end, request_count, first_used_at,
             last_used_at, updated_at, settlement_mode
           )
           SELECT 'projection-token', ('key-' || lpad(CAST(n AS text), 3, '0')), '2026-07-15/S1',
                  CASE WHEN n = 501 THEN 'project-a' ELSE 'project-z' END,
                  CASE WHEN n = 501 THEN 'account:a' ELSE 'account:z' END,
                  $1, $2, 1, $3, $4, $5,
                  CASE WHEN n = 501 THEN 'actual' ELSE 'shadow' END
           FROM rows"#,
    )
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 1_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert paged projection fixture");
    let projection_plan: Vec<String> = sqlx::query(
        "EXPLAIN QUERY PLAN SELECT token_id, key_id, period_code FROM upstream_reconciliation_usage WHERE (token_id, key_id, period_code) > ('', '', '') ORDER BY token_id, key_id, period_code LIMIT 25",
    )
    .fetch_all(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("explain projection continuation cursor")
    .into_iter()
    .map(|row| row.try_get("detail").expect("read plan detail"))
    .collect();
    assert!(
        projection_plan.iter().any(|detail| detail
            .contains("USING COVERING INDEX sqlite_autoindex_upstream_reconciliation_usage_1")),
        "the projection cursor must seek through the stable usage primary key"
    );

    assert!(
        proxy
            .key_store
            .next_upstream_reconciliation_candidates(1)
            .await
            .expect("select candidates without advancing legacy projection")
            .candidates
            .is_empty(),
        "candidate selection must not write or scan the legacy projection before main settlement"
    );
    for _ in 0..24 {
        proxy
            .key_store
            .advance_upstream_reconciliation_work_projection()
            .await
            .expect("advance projection micro-slice");
    }
    let projected: (String, String, String) = sqlx::query_as(
        "SELECT project_id, billing_subject, settlement_mode FROM upstream_reconciliation_work WHERE token_id = 'projection-token' AND period_code = '2026-07-15/S1'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read merged projection");
    assert_eq!(
        projected,
        (
            "project-a".to_string(),
            "account:a".to_string(),
            "actual".to_string()
        )
    );

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn reconciliation_projection_continues_after_a_settled_backfill_page() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 7, 15, 12, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-projection-continuation"],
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
    sqlx::query("DROP TRIGGER trg_upstream_reconciliation_usage_work_insert ON core.upstream_reconciliation_usage")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("disable live projection for backfill fixture");
    proxy
        .key_store
        .set_meta_i64(
            META_KEY_UPSTREAM_RECONCILIATION_WORK_PROJECTION_COMPLETE_V1,
            0,
        )
        .await
        .expect("mark existing usage projection pending");
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 0 WHERE id = 'local'",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("reset projection controller state");
    sqlx::query(
        r#"WITH RECURSIVE rows(n) AS (
             VALUES(1) UNION ALL SELECT n + 1 FROM rows WHERE n < 501
           )
           INSERT INTO upstream_reconciliation_usage (
             token_id, key_id, period_code, project_id, billing_subject,
             period_start, period_end, request_count, first_used_at,
             last_used_at, updated_at, settlement_mode
           )
           SELECT ('projection-page-' || lpad(CAST(n AS text), 3, '0')), ('key-' || lpad(CAST(n AS text), 3, '0')),
                  '2026-07-15/S1', ('project-' || lpad(CAST(n AS text), 3, '0')), ('account:' || lpad(CAST(n AS text), 3, '0')),
                  $1, $2, 1, $3, $4, $5, 'shadow'
           FROM rows"#,
    )
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 1_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert paged projection fixture");

    proxy
        .key_store
        .advance_upstream_reconciliation_work_projection()
        .await
        .expect("project first page");
    sqlx::query("UPDATE upstream_reconciliation_work SET completed_generation = work_generation")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("settle first projection page");

    assert_eq!(
        proxy
            .key_store
            .upstream_reconciliation_continuation_at()
            .await
            .expect("continue incomplete source projection"),
        Some(now + 1),
        "low-pressure source projection must remain durable work after its current page drains"
    );
    proxy
        .ensure_upstream_reconciliation_representative_job()
        .await
        .expect("enqueue next projection page");
    let continuation: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), MAX(available_at) FROM scheduled_jobs WHERE job_type = 'upstream_reconciliation' AND status = 'queued'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read next-page representative");
    assert_eq!(continuation, (1, now + 1));

    proxy
        .key_store
        .advance_upstream_reconciliation_work_projection()
        .await
        .expect("project second page");
    let next_page = proxy
        .key_store
        .next_upstream_reconciliation_candidates(1)
        .await
        .expect("select second projected page");
    assert_eq!(next_page.candidates.len(), 1);
    assert_eq!(next_page.candidates[0].token_id, "projection-page-026");

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
#[ignore = "drives the SQLite admission runtime, which no longer exists after the PostgreSQL cutover"]
async fn projection_no_progress_gate_uses_durable_ladder_and_maximum() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 8, 21, 1, 30);
    let (backend_time, clock) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-projection-gate"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    proxy
        .key_store
        .sqlite_runtime()
        .expect("sqlite runtime")
        .disable_test_admission_bypass();
    let existing_gate = now + 90;
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 0, next_retry_at = $1, last_defer_reason = NULL WHERE id = 'local'",
    )
    .bind(existing_gate)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed incomplete projection gate");

    let queued = proxy
        .scheduled_job_enqueue("upstream_reconciliation", "auto", None, 1)
        .await
        .expect("enqueue representative");
    let claim = proxy
        .scheduled_job_mark_running(queued.job_id)
        .await
        .expect("claim representative")
        .expect("representative is claimed");
    let first = proxy
        .finalize_deferred_upstream_reconciliation_claim(
            claim.id,
            claim.claim_generation,
            "bulk_busy",
            now + 5,
        )
        .await
        .expect("persist first projection defer");
    let first_available_at: i64 =
        sqlx::query_scalar("SELECT available_at FROM scheduled_jobs WHERE id = $1")
            .bind(first.job_id)
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("read first continuation");
    assert_eq!(first_available_at, existing_gate);
    assert!(
        proxy
            .scheduled_job_mark_running(first.job_id)
            .await
            .expect("check early continuation")
            .is_none()
    );
    let first_state: (i64, Option<String>) = sqlx::query_as(
        "SELECT next_retry_at, last_defer_reason FROM upstream_reconciliation_projection_state WHERE id = 'local'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read first projection gate");
    assert_eq!(first_state, (existing_gate, Some("bulk_busy".to_string())));

    clock.set_now_ts(existing_gate);
    let second_claim = proxy
        .scheduled_job_mark_running(first.job_id)
        .await
        .expect("claim first continuation")
        .expect("continuation is due");
    let second = proxy
        .finalize_deferred_upstream_reconciliation_claim(
            second_claim.id,
            second_claim.claim_generation,
            "pool_pressure",
            existing_gate + 5,
        )
        .await
        .expect("persist second projection defer");
    let second_available_at: i64 =
        sqlx::query_scalar("SELECT available_at FROM scheduled_jobs WHERE id = $1")
            .bind(second.job_id)
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("read second continuation");
    assert_eq!(second_available_at, existing_gate + 60);
    let second_state: (i64, Option<String>) = sqlx::query_as(
        "SELECT next_retry_at, last_defer_reason FROM upstream_reconciliation_projection_state WHERE id = 'local'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read second projection gate");
    assert_eq!(
        second_state,
        (existing_gate + 60, Some("pool_pressure".to_string()))
    );

    clock.set_now_ts(existing_gate + 60);
    let third_claim = proxy
        .scheduled_job_mark_running(second.job_id)
        .await
        .expect("claim second continuation")
        .expect("second continuation is due");
    let third = proxy
        .finalize_deferred_upstream_reconciliation_claim(
            third_claim.id,
            third_claim.claim_generation,
            "foreground_pressure",
            existing_gate + 65,
        )
        .await
        .expect("persist third projection defer");
    let third_available_at: i64 =
        sqlx::query_scalar("SELECT available_at FROM scheduled_jobs WHERE id = $1")
            .bind(third.job_id)
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("read third continuation");
    assert_eq!(third_available_at, existing_gate + 180);
    let third_state: (i64, Option<String>) = sqlx::query_as(
        "SELECT next_retry_at, last_defer_reason FROM upstream_reconciliation_projection_state WHERE id = 'local'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read third projection gate");
    assert_eq!(
        third_state,
        (existing_gate + 180, Some("foreground_pressure".to_string()))
    );

    clock.set_now_ts(existing_gate + 180);
    let fourth_claim = proxy
        .scheduled_job_mark_running(third.job_id)
        .await
        .expect("claim third continuation")
        .expect("third continuation is due");
    let fourth = proxy
        .finalize_deferred_upstream_reconciliation_claim(
            fourth_claim.id,
            fourth_claim.claim_generation,
            "recent_contention",
            existing_gate + 125,
        )
        .await
        .expect("persist fourth projection defer");
    let fourth_available_at: i64 =
        sqlx::query_scalar("SELECT available_at FROM scheduled_jobs WHERE id = $1")
            .bind(fourth.job_id)
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("read fourth continuation");
    assert_eq!(fourth_available_at, existing_gate + 480);
    let fourth_state: (i64, Option<String>) = sqlx::query_as(
        "SELECT next_retry_at, last_defer_reason FROM upstream_reconciliation_projection_state WHERE id = 'local'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read fourth projection gate");
    assert_eq!(
        fourth_state,
        (existing_gate + 480, Some("recent_contention".to_string()))
    );

    assert!(matches!(
        proxy
            .finalize_deferred_upstream_reconciliation_claim(
                claim.id,
                claim.claim_generation,
                "local_pressure",
                existing_gate + 60,
            )
            .await,
        Err(ProxyError::StaleClaim { .. })
    ));
    let stale_state: (i64, Option<String>) = sqlx::query_as(
        "SELECT next_retry_at, last_defer_reason FROM upstream_reconciliation_projection_state WHERE id = 'local'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read stale projection gate");
    assert_eq!(stale_state, fourth_state);

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn projection_backoff_preserves_existing_durable_gate() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 8, 21, 2, 30);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-projection-backoff-gate"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let existing_gate = now + 300;
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 0, next_retry_at = $1, last_defer_reason = 'bulk_busy' WHERE id = 'local'",
    )
    .bind(existing_gate)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed projection backoff");

    let queued = proxy
        .scheduled_job_enqueue("upstream_reconciliation", "auto", None, 1)
        .await
        .expect("enqueue representative");
    let claim = proxy
        .scheduled_job_mark_running(queued.job_id)
        .await
        .expect("claim representative")
        .expect("representative is claimed");
    let continuation = proxy
        .finalize_deferred_upstream_reconciliation_claim(
            claim.id,
            claim.claim_generation,
            "projection_backoff",
            now + 5,
        )
        .await
        .expect("persist projection backoff");
    let continuation_available_at: i64 =
        sqlx::query_scalar("SELECT available_at FROM scheduled_jobs WHERE id = $1")
            .bind(continuation.job_id)
            .fetch_one(proxy.key_store.pg().expect("pg pool"))
            .await
            .expect("read continuation schedule");
    assert_eq!(
        continuation_available_at, existing_gate,
        "projection short-circuit must not override its durable retry gate"
    );
    let local_pressure_streak: String = sqlx::query_scalar(
        "SELECT COALESCE((SELECT value FROM meta WHERE key = 'upstream_reconciliation_local_pressure_streak_v1'), '0')",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read local pressure streak");
    assert_eq!(
        local_pressure_streak, "0",
        "projection short-circuit must not create a new local pressure streak"
    );

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn projection_progress_does_not_reapply_defer_gate() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 8, 21, 1, 45);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-projection-progress-reset"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 0, next_retry_at = 0, last_defer_reason = NULL WHERE id = 'local'",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("reset projection gate");
    let queued = proxy
        .scheduled_job_enqueue("upstream_reconciliation", "auto", None, 1)
        .await
        .expect("enqueue representative");
    let claim = proxy
        .scheduled_job_mark_running(queued.job_id)
        .await
        .expect("claim representative")
        .expect("representative is claimed");
    let continuation = proxy
        .finalize_deferred_upstream_reconciliation_claim_with_progress(
            claim.id,
            claim.claim_generation,
            "local_pressure",
            now + 5,
            true,
        )
        .await
        .expect("finalize after accepted projection progress");
    let state: (i64, Option<String>) = sqlx::query_as(
        "SELECT next_retry_at, last_defer_reason FROM upstream_reconciliation_projection_state WHERE id = 'local'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read projection state");
    assert_eq!(state, (0, None));
    assert_eq!(continuation.status, "queued");

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn projection_cursor_conflict_uses_durable_gate_reason() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 8, 21, 2, 15);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-projection-cursor-conflict"],
        "http://127.0.0.1:9",
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 0, next_retry_at = 0, last_defer_reason = NULL WHERE id = 'local'",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("reset projection gate");
    let queued = proxy
        .scheduled_job_enqueue("upstream_reconciliation", "auto", None, 1)
        .await
        .expect("enqueue representative");
    let claim = proxy
        .scheduled_job_mark_running(queued.job_id)
        .await
        .expect("claim representative")
        .expect("representative is claimed");
    let continuation = proxy
        .finalize_deferred_upstream_reconciliation_claim(
            claim.id,
            claim.claim_generation,
            "cursor_conflict",
            now + 5,
        )
        .await
        .expect("persist cursor-conflict defer");
    let state: (i64, Option<String>) = sqlx::query_as(
        "SELECT next_retry_at, last_defer_reason FROM upstream_reconciliation_projection_state WHERE id = 'local'",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read cursor-conflict state");
    assert_eq!(state, (now + 30, Some("cursor_conflict".to_string())));
    assert_eq!(continuation.status, "queued");

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
#[ignore = "drives the SQLite admission runtime, which no longer exists after the PostgreSQL cutover"]
async fn projection_defer_skips_research_candidates_in_the_same_turn() {
    let db_path = reconciliation_test_db_path();
    let db_string = db_path.to_string_lossy().to_string();
    let now = local_ts(2026, 8, 21, 2, 0);
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-reconciliation-projection-research-isolation"],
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
    settings.rebalance_mcp_enabled = true;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("enable compare reconciliation");
    sqlx::query("DROP TRIGGER trg_upstream_reconciliation_usage_work_insert ON core.upstream_reconciliation_usage")
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("disable live projection trigger");
    sqlx::query(
        "UPDATE upstream_reconciliation_projection_state SET completed = 0 WHERE id = 'local'",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("mark projection incomplete");
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_usage (
             token_id, key_id, period_code, project_id, billing_subject,
             period_start, period_end, request_count, first_used_at,
             last_used_at, updated_at, settlement_mode
           ) VALUES ('projection-isolation-source', 'projection-isolation-key', '2026-08-21/S0',
                     'projection-isolation-project', 'token:projection-isolation-source', $1, $2,
                     1, $3, $4, $5, 'shadow')"#,
    )
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed historical projection source");
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_work (
             token_id, period_code, project_id, billing_subject, settlement_mode,
             period_start, period_end, scheduling_key_id, updated_at
           ) VALUES ('projection-isolation-main', '2026-08-21/S1', 'main-project',
                     'token:projection-isolation-main', 'shadow', $1, $2,
                     'missing-key', $3)"#,
    )
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed existing main candidate");
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_usage (
             token_id, key_id, period_code, project_id, billing_subject,
             period_start, period_end, request_count, first_used_at,
             last_used_at, updated_at, settlement_mode
           ) VALUES ('projection-isolation-research', 'research-key', '2026-08-21/R0',
                     'research-project', 'token:projection-isolation-research', $1, $2,
                     1, $3, $4, $5, 'shadow')"#,
    )
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 4_000)
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed research source");
    sqlx::query(
        r#"INSERT INTO upstream_reconciliation_research (
             request_id, token_id, key_id, period_code, created_at, terminal_at, updated_at
           ) VALUES ('projection-isolation-request', 'projection-isolation-research',
                     'research-key', '2026-08-21/R0', $1, NULL, $2)"#,
    )
    .bind(now - 900)
    .bind(now - 900)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("seed due research candidate");
    sqlx::query(
        r#"CREATE TRIGGER fail_projection_isolation_work_insert
           BEFORE INSERT ON upstream_reconciliation_work
           BEGIN
             SELECT RAISE(ABORT, 'database is locked');
           END"#,
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("inject projection defer");
    proxy.fail_next_reconciliation_research_read_for_test();
    let queued = proxy
        .scheduled_job_enqueue("upstream_reconciliation", "auto", None, 1)
        .await
        .expect("enqueue representative");
    let claim = proxy
        .scheduled_job_mark_running(queued.job_id)
        .await
        .expect("claim representative")
        .expect("representative is claimed");
    let outcome = proxy
        .run_upstream_reconciliation_once_claimed_outcome(
            "http://127.0.0.1:9",
            claim.id,
            claim.claim_generation,
        )
        .await
        .expect("projection defer does not fail the main turn");
    assert!(
        matches!(outcome, ClaimedReconciliationRunOutcome::Completed { .. }),
        "projection no-progress must skip the same-turn Research sweep: {outcome:?}"
    );
    assert!(
        proxy
            .key_store
            .next_upstream_reconciliation_research_candidates(80)
            .await
            .is_err(),
        "the injected Research read must remain unused when projection makes no progress"
    );

    drop(proxy);
    let _ = std::fs::remove_file(db_path);
}
