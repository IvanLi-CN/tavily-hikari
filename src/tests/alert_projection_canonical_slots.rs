//! Canonical Groups warm-slot coverage.
//!
//! These tests drive the canonical Groups build through one warm slot: the slot keeps
//! committing bounded checkpoints until the build publishes or its budget is spent. They live
//! beside `alert_projection` so that module stays inside the repository line budget.

use super::alert_projection::{
    advance_alert_projection_until, advance_alert_projection_until_full_coverage,
    insert_projected_rate_limit_alert, warm_canonical_alert_groups_until_published,
};
use super::*;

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
        "SELECT payload_json::text FROM observability.dashboard_alert_projection_events LIMIT 1",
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

    let zero_budget = proxy
        .advance_admin_alert_canonical_groups_build_for_slot_with_resume(
            std::time::Duration::ZERO,
            true,
        )
        .await;
    assert!(
        matches!(
            zero_budget,
            Err(ProxyError::Deferred { ref reason, .. }) if reason == "groups_build_in_progress"
        ),
        "a zero-budget slot must return the typed in-progress defer"
    );

    let slot = proxy
        .advance_admin_alert_canonical_groups_build_for_slot(std::time::Duration::from_secs(30))
        .await
        .expect("one warm slot publishes both seeded compat partitions");
    assert_eq!(slot.groups.total, 2);
    assert_eq!(slot.build_generation, 2);
    let state: (i64, i64, i64) = sqlx::query_as(
        "SELECT active_generation, build_generation, active_row_count \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the published canonical state");
    assert_eq!(state, (2, 0, 2));

    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_state \
            SET generation = generation + 1, observed_at = $1, stale_reason = 'retention_pruned'",
    )
    .bind(now)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("move the projection fence");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_history_state \
            SET generation = generation + 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("move the history fence");
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_revision_state \
            SET revision = revision + 1 WHERE singleton = 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("move the projection revision");
    let resumed = proxy
        .advance_admin_alert_canonical_groups_build_for_slot_with_resume(
            std::time::Duration::from_secs(30),
            true,
        )
        .await
        .expect("a resumed slot must serve the published model after the fence moves");
    assert_eq!(resumed.groups.total, 2);
    assert_eq!(resumed.build_generation, 2);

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
        "SELECT payload_json::text FROM observability.dashboard_alert_projection_events LIMIT 1",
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

/// One warm slot stages a whole read slice per checkpoint, and the previous
/// generation keeps serving until the new one publishes.
///
/// The copy phase used to write a 250-row read slice as ten 25-row
/// transactions: ten commits and ten cursor CAS round trips for 250 rows. This
/// pins the batched checkpoint, and asserts the publish contract on that path:
/// the active generation and its row count do not move while the build stages,
/// the swap happens only on publish, and the retired generation is retained.
#[tokio::test]
async fn canonical_groups_copy_stages_one_checkpoint_per_read_slice() {
    let db_path = temp_db_path("alert-canonical-groups-copy-slice");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_800;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-copy-slice".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let pool = proxy.key_store.pg().expect("pg pool");

    insert_projected_rate_limit_alert(&proxy, "copy-slice-token", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let payload_json: String = sqlx::query_scalar(
        "SELECT payload_json::text FROM observability.dashboard_alert_projection_events LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .expect("read a projected event payload");
    // Every source row joins one compat partition, so the copy is what the slot
    // is measured on rather than a fan-out of single-event groups.
    let mut payload: serde_json::Value =
        serde_json::from_str(&payload_json).expect("parse the projected payload");
    payload["alert_type"] = serde_json::json!("upstream_error");
    payload["key_id"] = serde_json::Value::Null;
    payload["user_id"] = serde_json::Value::Null;
    let payload_json = serde_json::to_string(&payload).expect("serialize the compat payload");
    let revision: i64 = sqlx::query_scalar(
        "SELECT revision FROM observability.dashboard_alert_projection_revision_state \
         WHERE singleton = 1",
    )
    .fetch_one(pool)
    .await
    .expect("read the projection revision");
    // 700 source rows plus the projected alert: the copy needs three read slices.
    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_events SET payload_json = $1::jsonb",
    )
    .bind(&payload_json)
    .execute(pool)
    .await
    .expect("rewrite the projected payload as one compat partition");
    sqlx::query(
        r#"INSERT INTO observability.dashboard_alert_projection_events
               (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at,
                projection_revision)
           SELECT 'auth_token_log', 'copy-slice-source-' || g, $1 + g,
                  'copy-slice:' || lpad(g::text, 20, '0'), $2::jsonb, $1, $3
             FROM generate_series(1, 700) AS g"#,
    )
    .bind(now)
    .bind(&payload_json)
    .bind(revision)
    .execute(pool)
    .await
    .expect("seed reusable source rows");
    // A generation built against a stale source fence keeps serving while the
    // replacement stages: its captured fence no longer matches the live one.
    sqlx::query(
        r#"UPDATE observability.admin_alert_canonical_groups_state
              SET active_generation = 1, active_row_count = 3,
                  active_projection_revision = $1 - 1,
                  build_generation = 0, build_projection_revision = -1, build_phase = 'idle'
            WHERE singleton = 1"#,
    )
    .bind(revision)
    .execute(pool)
    .await
    .expect("publish a last-good generation");
    sqlx::query(
        r#"INSERT INTO observability.admin_alert_canonical_groups
               (build_generation, position, last_seen, total_count, alert_type, group_id,
                payload_json)
           SELECT 1, g, $1, 1, 'upstream_error', 'retained-' || g, ''
             FROM generate_series(1, 3) AS g"#,
    )
    .bind(now)
    .execute(pool)
    .await
    .expect("seed the retained generation rows");

    let clearing = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await;
    assert!(
        matches!(
            clearing,
            Err(ProxyError::Deferred { ref reason, .. }) if reason == "groups_build_in_progress"
        ),
        "the first warm call must stage a build: {clearing:?}"
    );
    let (phase, active): (String, (i64, i64)) = sqlx::query_as(
        "SELECT build_phase, (active_generation, active_row_count) \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(pool)
    .await
    .expect("read the staged build state");
    assert_eq!(phase, "copying");
    assert_eq!(
        active,
        (1, 3),
        "the last-good generation keeps serving while the build stages"
    );

    // Count the checkpoints this slice writes. Server-wide counters cannot serve
    // here: CI runs sibling tests against the same server, so the probe lives in
    // this test's own database and watches the build cursor it must advance once.
    sqlx::query(
        "CREATE TABLE observability.canonical_groups_copy_checkpoint_probe ( \
             checkpoints BIGINT NOT NULL)",
    )
    .execute(pool)
    .await
    .expect("create the copy checkpoint probe");
    sqlx::query("INSERT INTO observability.canonical_groups_copy_checkpoint_probe VALUES (0)")
        .execute(pool)
        .await
        .expect("seed the copy checkpoint probe");
    sqlx::query(
        r#"CREATE FUNCTION observability.canonical_groups_copy_checkpoint_probe_fn()
           RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
               IF NEW.build_cursor_occurred_at IS DISTINCT FROM OLD.build_cursor_occurred_at THEN
                   UPDATE observability.canonical_groups_copy_checkpoint_probe
                      SET checkpoints = checkpoints + 1;
               END IF;
               RETURN NULL;
           END
           $$"#,
    )
    .execute(pool)
    .await
    .expect("create the copy checkpoint probe function");
    sqlx::query(
        r#"CREATE TRIGGER canonical_groups_copy_checkpoint_probe
             AFTER UPDATE ON observability.admin_alert_canonical_groups_state
             FOR EACH ROW
             EXECUTE FUNCTION observability.canonical_groups_copy_checkpoint_probe_fn()"#,
    )
    .execute(pool)
    .await
    .expect("create the copy checkpoint probe trigger");
    let checkpoints_before: i64 = sqlx::query_scalar(
        "SELECT checkpoints FROM observability.canonical_groups_copy_checkpoint_probe",
    )
    .fetch_one(pool)
    .await
    .expect("read the checkpoint counter before the copy slice");
    let copying = proxy
        .key_store
        .admin_alert_canonical_groups_page_for_warm()
        .await;
    let checkpoints_after: i64 = sqlx::query_scalar(
        "SELECT checkpoints FROM observability.canonical_groups_copy_checkpoint_probe",
    )
    .fetch_one(pool)
    .await
    .expect("read the checkpoint counter after the copy slice");
    assert!(
        matches!(
            copying,
            Err(ProxyError::Deferred { ref reason, .. }) if reason == "groups_build_in_progress"
        ),
        "one copy slice leaves the build in progress: {copying:?}"
    );
    let staged: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_group_events \
         WHERE build_generation = 2",
    )
    .fetch_one(pool)
    .await
    .expect("count staged source rows");
    assert_eq!(staged, 250, "one warm slot stages a whole read slice");
    assert_eq!(
        checkpoints_after - checkpoints_before,
        1,
        "a 250-row copy slice advances the cursor in one checkpoint"
    );
    let retained: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_groups \
         WHERE build_generation = 1",
    )
    .fetch_one(pool)
    .await
    .expect("count the retained generation rows");
    assert_eq!(
        retained, 3,
        "the served generation is untouched while staging"
    );

    let groups = warm_canonical_alert_groups_until_published(&proxy).await;
    assert_eq!(groups.total, 1);
    let published: (i64, i64, i64) = sqlx::query_as(
        "SELECT active_generation, active_row_count, build_generation \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(pool)
    .await
    .expect("read the published generation");
    assert_eq!(
        published,
        (2, 1, 0),
        "publish swaps the generation atomically and leaves no build staged"
    );
    let retained: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM observability.admin_alert_canonical_groups \
         WHERE build_generation = 1",
    )
    .fetch_one(pool)
    .await
    .expect("count the retained generation after publish");
    assert_eq!(
        retained, 3,
        "the retired generation stays until it is reclaimed"
    );

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

/// Production-sized throughput harness for the canonical Groups build.
///
/// Gated on TAVILY_CANONICAL_THROUGHPUT_ROWS: CI keeps the bounded slot
/// contract tests, and only a measurement run pays for the large fixture.
/// Prints source rows, staged rows, published groups and the wall time of the
/// whole clearing -> copying -> aggregating -> publish pass.
#[tokio::test]
async fn canonical_groups_build_throughput_measurement() {
    let Ok(rows_env) = std::env::var("TAVILY_CANONICAL_THROUGHPUT_ROWS") else {
        println!("canonical Groups throughput: skipped (TAVILY_CANONICAL_THROUGHPUT_ROWS unset)");
        return;
    };
    let rows: i64 = rows_env.parse().expect("TAVILY_CANONICAL_THROUGHPUT_ROWS");
    let groups: i64 = std::env::var("TAVILY_CANONICAL_THROUGHPUT_GROUPS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(rows / 4)
        .max(1);
    let duty_sleep_ms: u64 = std::env::var("TAVILY_CANONICAL_THROUGHPUT_DUTY_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let slot_budget = std::time::Duration::from_millis(
        std::env::var("TAVILY_CANONICAL_THROUGHPUT_SLOT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(2_000),
    );
    let report_path = std::env::var("TAVILY_CANONICAL_THROUGHPUT_OUT")
        .unwrap_or_else(|_| "/tmp/canonical-throughput.log".to_string());
    let report = |line: String| {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&report_path)
        {
            let _ = writeln!(file, "{line}");
        }
    };

    let db_path = temp_db_path("alert-canonical-groups-throughput");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_900;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-throughput".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");
    let pool = proxy.key_store.pg().expect("pg pool");

    insert_projected_rate_limit_alert(&proxy, "throughput-seed", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;
    let base_payload: serde_json::Value = serde_json::from_str(
        &sqlx::query_scalar::<_, String>(
            "SELECT payload_json::text FROM observability.dashboard_alert_projection_events LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .expect("read a projected payload"),
    )
    .expect("parse a projected payload");
    let revision: i64 = sqlx::query_scalar(
        r#"SELECT revision FROM observability.dashboard_alert_projection_revision_state
            WHERE singleton = 1"#,
    )
    .fetch_one(pool)
    .await
    .expect("read the projection revision");

    let seed_started = std::time::Instant::now();
    let mut seeded = 0_i64;
    const INSERT_BATCH: i64 = 5_000;
    while seeded < rows {
        let count = INSERT_BATCH.min(rows - seeded);
        let mut source_ids = Vec::with_capacity(count as usize);
        let mut occurred_ats = Vec::with_capacity(count as usize);
        let mut row_sort_ids = Vec::with_capacity(count as usize);
        let mut payloads = Vec::with_capacity(count as usize);
        for offset in 0..count {
            let sequence = seeded + offset;
            let row_sort_id = format!("atl:throughput-{sequence:08}");
            let source_id = format!("throughput-source-{sequence:08}");
            let occurred_at = now - 3_600 + (sequence % 3_600);
            let mut payload = base_payload.clone();
            payload["alert_type"] = serde_json::json!("upstream_error");
            payload["token_id"] =
                serde_json::json!(format!("throughput-token-{:06}", sequence % groups));
            payload["key_id"] = serde_json::Value::Null;
            payload["user_id"] = serde_json::Value::Null;
            payload["source_id"] = serde_json::json!(source_id);
            payload["row_sort_id"] = serde_json::json!(row_sort_id);
            payload["occurred_at"] = serde_json::json!(occurred_at);
            payload["error_message"] = serde_json::json!("HTTP 500");
            source_ids.push(source_id);
            occurred_ats.push(occurred_at);
            row_sort_ids.push(row_sort_id);
            payloads.push(serde_json::to_string(&payload).expect("serialize fixture payload"));
        }
        sqlx::query(
            r#"INSERT INTO observability.dashboard_alert_projection_events
                   (source_kind, source_id, occurred_at, row_sort_id, payload_json,
                    projected_at, projection_revision)
               SELECT source_kind, source_id, occurred_at, row_sort_id, payload_json::jsonb,
                      projected_at, projection_revision
                 FROM UNNEST($1::text[], $2::text[], $3::bigint[], $4::text[],
                                    $5::text[], $6::bigint[], $7::bigint[])
                 AS t(source_kind, source_id, occurred_at, row_sort_id, payload_json,
                      projected_at, projection_revision)"#,
        )
        .bind(vec!["auth_token_log".to_string(); count as usize])
        .bind(&source_ids)
        .bind(&occurred_ats)
        .bind(&row_sort_ids)
        .bind(&payloads)
        .bind(vec![now; count as usize])
        .bind(vec![revision; count as usize])
        .execute(pool)
        .await
        .expect("seed the projection fixture");
        seeded += count;
    }
    report(format!(
        "fixture: rows={rows} groups={groups} seeded_in={:?}",
        seed_started.elapsed()
    ));

    sqlx::query(
        r#"UPDATE observability.admin_alert_canonical_groups_state
              SET active_generation = 0, active_row_count = 0,
                  active_projection_revision = -1,
                  build_generation = 0, build_projection_revision = -1, build_phase = 'idle'
            WHERE singleton = 1"#,
    )
    .execute(pool)
    .await
    .expect("reset the canonical Groups state");

    let build_started = std::time::Instant::now();
    let mut slots = 0_u32;
    let mut resume = false;
    let mut slot_samples: Vec<std::time::Duration> = Vec::new();
    let mut stage_totals: std::collections::BTreeMap<&'static str, (u32, std::time::Duration)> =
        std::collections::BTreeMap::new();
    let mut copy_done_at = None;
    let published = loop {
        slots += 1;
        let (phase, partition_key, source_complete): (String, String, i64) = sqlx::query_as(
            "SELECT build_phase, build_partition_key, build_partition_source_complete \
               FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        )
        .fetch_one(pool)
        .await
        .expect("sample the canonical build phase");
        let stage = match phase.as_str() {
            "clearing" => "clearing",
            "copying" => "copying",
            "aggregating" if partition_key.is_empty() => "select",
            "aggregating" if source_complete == 0 => "capture",
            "aggregating" => "finalize",
            _ => "publish",
        };
        let slot_started = std::time::Instant::now();
        let outcome = proxy
            .advance_admin_alert_canonical_groups_build_for_slot_with_resume(slot_budget, resume)
            .await;
        let slot_elapsed = slot_started.elapsed();
        slot_samples.push(slot_elapsed);
        let entry = stage_totals
            .entry(stage)
            .or_insert((0, std::time::Duration::ZERO));
        entry.0 += 1;
        entry.1 += slot_elapsed;
        if phase != "copying" && copy_done_at.is_none() {
            copy_done_at = Some(build_started.elapsed());
        }
        match outcome {
            Ok(slot) => {
                report(format!(
                    "published generation {} with {} groups after {slots} slots in {:?}",
                    slot.build_generation,
                    slot.groups.total,
                    build_started.elapsed()
                ));
                break slot.groups;
            }
            Err(ProxyError::Deferred { reason, .. })
                if reason == "groups_build_in_progress" || reason == "groups_build_replaced" =>
            {
                resume = true;
            }
            Err(error) => panic!("canonical Groups build failed: {error}"),
        }
        if duty_sleep_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(duty_sleep_ms)).await;
        }
    };

    let elapsed = build_started.elapsed();
    let mut sorted = slot_samples.clone();
    sorted.sort_unstable();
    report(format!(
        "throughput: rows={rows} groups={} slots={slots} wall={:?} rows/min={:.0} groups/min={:.0} copy_phase={:?} slot_ms=[min={} p50={} max={}]",
        published.total,
        elapsed,
        rows as f64 / elapsed.as_secs_f64() * 60.0,
        published.total as f64 / elapsed.as_secs_f64() * 60.0,
        copy_done_at,
        sorted.first().map_or(0, std::time::Duration::as_millis),
        sorted
            .get(sorted.len() / 2)
            .map_or(0, std::time::Duration::as_millis),
        sorted.last().map_or(0, std::time::Duration::as_millis),
    ));
    for (stage, (count, total)) in &stage_totals {
        report(format!(
            "stage {stage}: slots={count} wall_ms={} mean_ms={:.1}",
            total.as_millis(),
            total.as_secs_f64() * 1000.0 / f64::from(*count)
        ));
    }

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

/// Reads the canonical Groups build row as one comparable value: a slot that
/// serves the published snapshot must leave every fence, cursor, and checkpoint
/// identical.
async fn canonical_groups_build_row(proxy: &TavilyProxy) -> String {
    sqlx::query_scalar(
        "SELECT ROW(active_generation, active_row_count, active_projection_revision,
                    source_recent_generation, source_history_generation,
                    build_generation, build_projection_revision,
                    build_cursor_occurred_at, build_cursor_row_sort_id, build_phase,
                    build_partition_key, payload_read_position)::text
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
    )
    .fetch_one(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("read the canonical Groups build row")
}

#[tokio::test]
async fn admin_alerts_canonical_groups_slot_serves_the_published_snapshot_while_the_fence_holds() {
    let db_path = temp_db_path("alert-canonical-groups-unchanged-fence");
    let db_string = db_path.to_string_lossy().to_string();
    let now = 1_752_555_900;
    let (backend_time, _) = BackendTime::manual_from_ts(now);
    let proxy = TavilyProxy::with_options_and_time(
        vec!["tvly-alert-canonical-groups-unchanged-fence".to_string()],
        DEFAULT_UPSTREAM,
        &db_string,
        TavilyProxyOptions::from_database_path(&db_string),
        backend_time,
    )
    .await
    .expect("create proxy");

    insert_projected_rate_limit_alert(&proxy, "canonical-groups-fence-seed", now).await;
    advance_alert_projection_until(&proxy, 1).await;
    advance_alert_projection_until_full_coverage(&proxy).await;

    let published = proxy
        .advance_admin_alert_canonical_groups_build_for_slot(std::time::Duration::from_secs(30))
        .await
        .expect("one warm slot publishes the seeded canonical groups");
    assert_eq!(published.groups.total, 1);
    assert!(
        !published.source_fence_current,
        "the slot that stages the build cannot report a current source fence"
    );

    let published_row = canonical_groups_build_row(&proxy).await;
    for attempt in 0..2 {
        let slot = proxy
            .advance_admin_alert_canonical_groups_build_for_slot(std::time::Duration::from_secs(30))
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "slot {attempt} over a current fence must serve the published snapshot: {error}"
                )
            });
        assert!(slot.source_fence_current);
        assert_eq!(slot.groups.total, 1);
        assert_eq!(slot.build_generation, published.build_generation);
        assert_eq!(slot.source_fence, published.source_fence);
    }
    assert_eq!(
        canonical_groups_build_row(&proxy).await,
        published_row,
        "a slot over an unchanged source fence must not stage, checkpoint, or publish a build"
    );

    sqlx::query(
        "UPDATE observability.dashboard_alert_projection_revision_state \
            SET revision = revision + 1 WHERE singleton = 1",
    )
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("move the projection revision");

    let rebuilt = proxy
        .advance_admin_alert_canonical_groups_build_for_slot(std::time::Duration::from_secs(30))
        .await
        .expect("an advanced projection revision republishes the canonical groups");
    assert!(!rebuilt.source_fence_current);
    assert_ne!(
        rebuilt.build_generation, published.build_generation,
        "an advanced fence must build a fresh generation"
    );
    assert_eq!(rebuilt.groups.total, 1);

    drop(proxy);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}
