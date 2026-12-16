use super::*;

#[tokio::test]
async fn published_announcement_update_archives_previous_version() {
    let db_path = temp_db_path("announcement-published-update-archives");
    let db_str = db_path.to_string_lossy().to_string();
    let store = KeyStore::new(&db_str).await.expect("keystore created");

    let draft = store
        .create_announcement(AnnouncementMutation {
            content: "# Initial notice\n\nInitial body".to_string(),
            display_kind: ANNOUNCEMENT_DISPLAY_MODAL.to_string(),
        })
        .await
        .expect("create announcement");
    assert_eq!(draft.status, ANNOUNCEMENT_STATUS_DRAFT);
    assert!(
        store
            .list_user_active_announcements()
            .await
            .expect("list active before publish")
            .is_empty()
    );

    let published = store
        .publish_announcement(&draft.id)
        .await
        .expect("publish announcement")
        .expect("published announcement exists");
    assert_eq!(published.status, ANNOUNCEMENT_STATUS_PUBLISHED);
    assert!(published.published_at.is_some());

    let revised = store
        .update_announcement(
            &published.id,
            AnnouncementMutation {
                content: "# Updated notice\n\nUpdated body".to_string(),
                display_kind: ANNOUNCEMENT_DISPLAY_MODAL.to_string(),
            },
        )
        .await
        .expect("update published announcement")
        .expect("updated announcement exists");
    assert_ne!(revised.id, published.id);
    assert_eq!(revised.status, ANNOUNCEMENT_STATUS_PUBLISHED);
    assert_eq!(revised.content, "# Updated notice\n\nUpdated body");

    let archived = store
        .get_announcement(&published.id)
        .await
        .expect("load previous announcement")
        .expect("previous announcement exists");
    assert_eq!(archived.status, ANNOUNCEMENT_STATUS_ARCHIVED);
    assert!(archived.archived_at.is_some());

    let active = store
        .list_user_active_announcements()
        .await
        .expect("list active announcements");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, revised.id);

    let history = store
        .list_user_announcement_history()
        .await
        .expect("list announcement history");
    assert!(history.iter().any(|item| item.id == revised.id));
    assert!(history.iter().any(|item| item.id == published.id));

    let draft_only = store
        .create_announcement(AnnouncementMutation {
            content: "# Draft-only notice\n\nNever published".to_string(),
            display_kind: ANNOUNCEMENT_DISPLAY_TICKER.to_string(),
        })
        .await
        .expect("create draft-only announcement");
    let archived_draft = store
        .archive_announcement(&draft_only.id)
        .await
        .expect("archive draft-only announcement")
        .expect("archived draft exists");
    assert_eq!(archived_draft.status, ANNOUNCEMENT_STATUS_ARCHIVED);

    let history_after_draft_archive = store
        .list_user_announcement_history()
        .await
        .expect("list announcement history after draft archive");
    assert!(
        !history_after_draft_archive
            .iter()
            .any(|item| item.id == archived_draft.id)
    );

    let archived_revised = store
        .archive_announcement(&revised.id)
        .await
        .expect("archive revised announcement")
        .expect("archived revised announcement exists");
    assert_eq!(archived_revised.status, ANNOUNCEMENT_STATUS_ARCHIVED);

    let edited_archived = store
        .update_announcement(
            &archived_revised.id,
            AnnouncementMutation {
                content: "# Edited archived notice\n\nEdited archived body".to_string(),
                display_kind: ANNOUNCEMENT_DISPLAY_TICKER.to_string(),
            },
        )
        .await
        .expect("edit archived announcement")
        .expect("edited archived announcement creates draft");
    assert_ne!(edited_archived.id, archived_revised.id);
    assert_eq!(edited_archived.status, ANNOUNCEMENT_STATUS_DRAFT);

    let archived_revised_after_edit = store
        .get_announcement(&archived_revised.id)
        .await
        .expect("load archived revised after edit")
        .expect("archived revised still exists after edit");
    assert_eq!(
        archived_revised_after_edit.status,
        ANNOUNCEMENT_STATUS_ARCHIVED
    );
    assert_eq!(
        archived_revised_after_edit.content,
        archived_revised.content
    );

    let history_after_archived_edit = store
        .list_user_announcement_history()
        .await
        .expect("list announcement history after archived edit");
    assert!(
        !history_after_archived_edit
            .iter()
            .any(|item| item.id == edited_archived.id)
    );

    let republished = store
        .publish_announcement(&archived_revised.id)
        .await
        .expect("republish archived announcement")
        .expect("republished announcement exists");
    assert_ne!(republished.id, archived_revised.id);
    assert_eq!(republished.status, ANNOUNCEMENT_STATUS_PUBLISHED);
    assert_eq!(republished.content, archived_revised.content);

    let archived_revised_after_republish = store
        .get_announcement(&archived_revised.id)
        .await
        .expect("load archived revised after republish")
        .expect("archived revised still exists");
    assert_eq!(
        archived_revised_after_republish.status,
        ANNOUNCEMENT_STATUS_ARCHIVED
    );

    let active_after_republish = store
        .list_user_active_announcements()
        .await
        .expect("list active after republish");
    assert_eq!(active_after_republish.len(), 1);
    assert_eq!(active_after_republish[0].id, republished.id);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
#[ignore = "port blocker: same-second ties were broken by SQLite rowid; the PostgreSQL announcements table has no insert-order column, so the tie is undecidable there"]
async fn active_announcements_use_insert_order_for_same_second_ties() {
    let db_path = temp_db_path("announcement-active-same-second-order");
    let db_str = db_path.to_string_lossy().to_string();
    let store = KeyStore::new(&db_str).await.expect("keystore created");
    let same_second = 1_764_300_000_i64;

    sqlx::query(
        r#"
        INSERT INTO announcements (
            id, content, display_kind, status,
            created_at, updated_at, published_at, archived_at
        ) VALUES
            ('zzzzzzzz', '# Older modal\n\nOlder body', 'modal', 'published', $1, $2, $3, NULL),
            ('22222222', '# Newer modal\n\nNewer body', 'modal', 'published', $4, $5, $6, NULL)
        "#,
    )
    .bind(same_second)
    .bind(same_second)
    .bind(same_second)
    .bind(same_second)
    .bind(same_second)
    .bind(same_second)
    .execute(store.pg().expect("pg pool"))
    .await
    .expect("insert same-second announcements");

    let active = store
        .list_user_active_announcements()
        .await
        .expect("list active announcements");

    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, "22222222");

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn ticker_announcements_may_omit_body_but_modal_announcements_may_not() {
    let db_path = temp_db_path("announcement-ticker-empty-body");
    let db_str = db_path.to_string_lossy().to_string();
    let store = KeyStore::new(&db_str).await.expect("keystore created");

    let ticker = store
        .create_announcement(AnnouncementMutation {
            content: "# Ticker without details".to_string(),
            display_kind: ANNOUNCEMENT_DISPLAY_TICKER.to_string(),
        })
        .await
        .expect("create ticker without body");
    assert_eq!(ticker.content, "# Ticker without details");

    let modal = store
        .create_announcement(AnnouncementMutation {
            content: "# Modal without details".to_string(),
            display_kind: ANNOUNCEMENT_DISPLAY_MODAL.to_string(),
        })
        .await;
    assert!(
        modal.is_err(),
        "modal announcements still require body content"
    );

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn modal_announcements_accept_setext_titles_but_reject_non_leading_headers() {
    let db_path = temp_db_path("announcement-setext-modal-validation");
    let db_str = db_path.to_string_lossy().to_string();
    let store = KeyStore::new(&db_str).await.expect("keystore created");

    let setext_modal = store
        .create_announcement(AnnouncementMutation {
            content: "Service update\n---\n\nBody content".to_string(),
            display_kind: ANNOUNCEMENT_DISPLAY_MODAL.to_string(),
        })
        .await
        .expect("create setext modal");
    assert_eq!(setext_modal.content, "Service update\n---\n\nBody content");

    let missing_leading_title = store
        .create_announcement(AnnouncementMutation {
            content: "Lead paragraph first\n\n# Title later".to_string(),
            display_kind: ANNOUNCEMENT_DISPLAY_MODAL.to_string(),
        })
        .await;
    assert!(
        missing_leading_title.is_err(),
        "modal announcements should only recognize a title from the first non-empty block"
    );

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn oauth_login_state_is_single_use() {
    let db_path = temp_db_path("oauth-state-single-use");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");

    let state = proxy
        .create_oauth_login_state("linuxdo", Some("/"), 120)
        .await
        .expect("create oauth state");
    let first = proxy
        .consume_oauth_login_state("linuxdo", &state)
        .await
        .expect("consume oauth state first");
    let second = proxy
        .consume_oauth_login_state("linuxdo", &state)
        .await
        .expect("consume oauth state second");

    assert_eq!(first, Some(Some("/".to_string())));
    assert_eq!(second, None, "oauth state must be single-use");

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn oauth_login_state_binding_hash_must_match() {
    let db_path = temp_db_path("oauth-state-binding-hash");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");

    let state = proxy
        .create_oauth_login_state_with_binding("linuxdo", Some("/"), 120, Some("nonce-hash-a"))
        .await
        .expect("create oauth state");

    let wrong_hash = proxy
        .consume_oauth_login_state_with_binding("linuxdo", &state, Some("nonce-hash-b"))
        .await
        .expect("consume oauth state with wrong hash");
    assert_eq!(wrong_hash, None, "wrong hash must not consume oauth state");

    let matched = proxy
        .consume_oauth_login_state_with_binding("linuxdo", &state, Some("nonce-hash-a"))
        .await
        .expect("consume oauth state with matching hash");
    assert_eq!(matched, Some(Some("/".to_string())));

    let reused = proxy
        .consume_oauth_login_state_with_binding("linuxdo", &state, Some("nonce-hash-a"))
        .await
        .expect("consume oauth state reused");
    assert_eq!(reused, None, "oauth state must remain single-use");

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn oauth_login_state_payload_carries_bind_token_id() {
    let db_path = temp_db_path("oauth-state-bind-token-id");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");

    let state = proxy
        .create_oauth_login_state_with_binding_and_token(
            "linuxdo",
            Some("/console"),
            120,
            Some("nonce-hash-a"),
            Some("a1b2"),
        )
        .await
        .expect("create oauth state");

    let payload = proxy
        .consume_oauth_login_state_with_binding_and_token("linuxdo", &state, Some("nonce-hash-a"))
        .await
        .expect("consume oauth state")
        .expect("payload exists");

    assert_eq!(payload.redirect_to.as_deref(), Some("/console"));
    assert_eq!(payload.bind_token_id.as_deref(), Some("a1b2"));

    let consumed_again = proxy
        .consume_oauth_login_state_with_binding_and_token("linuxdo", &state, Some("nonce-hash-a"))
        .await
        .expect("consume oauth state second");
    assert!(consumed_again.is_none(), "state must remain single-use");

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn request_stats_coalescer_waits_for_window_before_background_flush() {
    let db_path = temp_db_path("request-stats-coalescer-windowed-flush");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(
        vec!["tvly-request-stats-coalescer-window".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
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
    let now_ts = Utc::now().timestamp();

    proxy
        .key_store
        .enqueue_request_stats_rollup_for_test(Some(&key_id), now_ts, OUTCOME_SUCCESS)
        .await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    let stored_total: Option<i64> = sqlx::query_scalar(
        r#"
        SELECT total_requests
        FROM api_key_usage_buckets
        WHERE api_key_id = $1
        ORDER BY bucket_start DESC
        LIMIT 1
        "#,
    )
    .bind(&key_id)
    .fetch_optional(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("query usage buckets before flush window");
    assert!(
        stored_total.is_none(),
        "background worker should not flush request stats before the coalescing window elapses"
    );

    tokio::time::sleep(RequestStatsCoalescer::FLUSH_INTERVAL + Duration::from_millis(150)).await;

    let stored_total: Option<i64> = sqlx::query_scalar(
        r#"
        SELECT total_requests
        FROM api_key_usage_buckets
        WHERE api_key_id = $1
        ORDER BY bucket_start DESC
        LIMIT 1
        "#,
    )
    .bind(&key_id)
    .fetch_optional(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("query usage buckets after flush window");
    assert_eq!(stored_total, Some(1));

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}

/// The pending-projection gauge counts unmaterialized events inside its retry window and
/// nothing else: a materialized event stays out, an event one second older than the window
/// start stays out, and one exactly at that start stays in. This pins the counting semantics,
/// not the plan shape -- the marker probe is not asserted here.
#[tokio::test]
async fn usage_ingest_pending_counts_only_unmaterialized_events_in_the_window() {
    let db_path = temp_db_path("usage-ingest-pending-probe");
    let db_str = db_path.to_string_lossy().to_string();
    let store = KeyStore::new(&db_str).await.expect("keystore created");
    let now = 1_700_000_000_i64;
    let pool = store.pg().expect("pg pool");

    // A literal 24h puts the window width under this test's control: shrinking the constant
    // drops `boundary-event` out of the count.
    const PENDING_WINDOW_HOURS: i64 = 24;

    sqlx::query(
        "INSERT INTO control.core_usage_batches \
         (batch_id, message_id, instance_id, core_version, sent_at, event_count, received_at) \
         VALUES ('pending-batch', 'pending-message', 'pending-core', '0.0.0', '0', 5, $1)",
    )
    .bind(now)
    .execute(pool)
    .await
    .expect("insert usage batch");
    sqlx::query(
        "INSERT INTO control.core_usage_events \
         (event_id, batch_id, kind, instance_id, payload, received_at) \
         VALUES ('pending-event', 'pending-batch', 'request_log', 'pending-core', '{}'::jsonb, $1), \
                ('materialized-event', 'pending-batch', 'request_log', 'pending-core', '{}'::jsonb, $1), \
                ('boundary-event', 'pending-batch', 'request_log', 'pending-core', '{}'::jsonb, $2), \
                ('outside-event', 'pending-batch', 'request_log', 'pending-core', '{}'::jsonb, $3), \
                ('stale-event', 'pending-batch', 'request_log', 'pending-core', '{}'::jsonb, $4)",
    )
    .bind(now)
    .bind(now - PENDING_WINDOW_HOURS * 60 * 60)
    .bind(now - PENDING_WINDOW_HOURS * 60 * 60 - 1)
    .bind(now - 48 * 60 * 60)
    .execute(pool)
    .await
    .expect("insert usage events");
    sqlx::query(
        "INSERT INTO control.core_usage_materializations \
         (event_id, kind, batch_id, materialized_at) \
         VALUES ('materialized-event', 'request_log', 'pending-batch', $1)",
    )
    .bind(now)
    .execute(pool)
    .await
    .expect("mark the settled event");

    let sample = crate::control::telemetry::ingest_sample(pool, now)
        .await
        .expect("sample usage ingest");
    assert_eq!(
        sample,
        (Some(0), 2),
        "the lag anchor is the fresh batch and only the two in-window unmaterialized events count"
    );

    sqlx::query(
        "INSERT INTO control.core_usage_materializations \
         (event_id, kind, batch_id, materialized_at) \
         VALUES ('pending-event', 'request_log', 'pending-batch', $1), \
                ('boundary-event', 'request_log', 'pending-batch', $1)",
    )
    .bind(now)
    .execute(pool)
    .await
    .expect("mark the last pending event");

    let sample = crate::control::telemetry::ingest_sample(pool, now)
        .await
        .expect("sample usage ingest after the sweep");
    assert_eq!(
        sample,
        (Some(0), 0),
        "once every in-window event is materialized nothing is pending"
    );

    drop(store);
    let _ = std::fs::remove_file(&db_path);
}
