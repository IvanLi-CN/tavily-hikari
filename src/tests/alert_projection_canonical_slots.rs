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
    assert_eq!(resumed.0.total, 2);
    assert_eq!(resumed.1, 2);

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
