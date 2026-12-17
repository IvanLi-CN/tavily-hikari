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

/// The pending-projection gauge sums each batch's shortfall inside its retry window and
/// nothing else. The marker trigger keeps `materialized_count` exact per batch: a marker
/// settles the inbox event it names and bumps the batch that owns that event, a per-attempt
/// marker has no inbox event and stays out, and a replayed marker conflicts and does not count
/// twice. A batch one second older than the window start stays out, one exactly at that start
/// stays in, and the count saturates at the sample limit. This pins the counting semantics,
/// not the plan shape.
#[tokio::test]
async fn usage_ingest_pending_counts_only_unmaterialized_events_in_the_window() {
    use sqlx::PgPool;

    let db_path = temp_db_path("usage-ingest-pending-probe");
    let db_str = db_path.to_string_lossy().to_string();
    let store = KeyStore::new(&db_str).await.expect("keystore created");
    let now = 1_700_000_000_i64;
    let pool = store.pg().expect("pg pool");

    // A literal 24h puts the window width under this test's control: shrinking the constant
    // drops `boundary-batch` out of the count.
    const PENDING_WINDOW_HOURS: i64 = 24;
    // Mirrors the telemetry cap; a backlog beyond it reports the cap, not its own size.
    const PENDING_SAMPLE_LIMIT: i64 = 1000;

    async fn insert_batch(pool: &PgPool, batch_id: &str, event_count: i32, received_at: i64) {
        sqlx::query(
            "INSERT INTO control.core_usage_batches \
             (batch_id, message_id, instance_id, core_version, sent_at, event_count, received_at) \
             VALUES ($1, $1 || '-message', 'pending-core', '0.0.0', '0', $2, $3)",
        )
        .bind(batch_id)
        .bind(event_count)
        .bind(received_at)
        .execute(pool)
        .await
        .expect("insert usage batch");
    }

    async fn insert_event(pool: &PgPool, event_id: &str, batch_id: &str, received_at: i64) {
        sqlx::query(
            "INSERT INTO control.core_usage_events \
             (event_id, batch_id, kind, instance_id, payload, received_at) \
             VALUES ($1, $2, 'request_log', 'pending-core', '{}'::jsonb, $3)",
        )
        .bind(event_id)
        .bind(batch_id)
        .bind(received_at)
        .execute(pool)
        .await
        .expect("insert usage event");
    }

    async fn mark(pool: &PgPool, event_id: &str, batch_id: &str, now: i64) {
        sqlx::query(
            "INSERT INTO control.core_usage_materializations \
             (event_id, kind, batch_id, materialized_at) \
             VALUES ($1, 'request_event', $2, $3) \
             ON CONFLICT (event_id) DO NOTHING",
        )
        .bind(event_id)
        .bind(batch_id)
        .bind(now)
        .execute(pool)
        .await
        .expect("mark the settled event");
    }

    async fn counter(pool: &PgPool, batch_id: &str) -> i32 {
        sqlx::query_scalar(
            "SELECT materialized_count FROM control.core_usage_batches WHERE batch_id = $1",
        )
        .bind(batch_id)
        .fetch_one(pool)
        .await
        .expect("read batch counter")
    }

    async fn sample(pool: &PgPool, now: i64) -> (Option<i64>, i64) {
        crate::control::telemetry::ingest_sample(pool, now)
            .await
            .expect("sample usage ingest")
    }

    assert_eq!(
        sample(pool, now).await,
        (None, 0),
        "an empty batch table owes nothing and has no lag anchor"
    );

    // A batch is the ingest unit and every event carries its batch's received_at, so the
    // window applies to the batch: inside, exactly at the start, and one second older.
    insert_batch(pool, "pending-batch", 5, now).await;
    insert_batch(
        pool,
        "boundary-batch",
        2,
        now - PENDING_WINDOW_HOURS * 60 * 60,
    )
    .await;
    insert_batch(
        pool,
        "outside-batch",
        7,
        now - PENDING_WINDOW_HOURS * 60 * 60 - 1,
    )
    .await;
    for index in 0..5 {
        insert_event(
            pool,
            &format!("pending-batch-event-{index}"),
            "pending-batch",
            now,
        )
        .await;
    }
    for index in 0..2 {
        insert_event(
            pool,
            &format!("boundary-batch-event-{index}"),
            "boundary-batch",
            now,
        )
        .await;
    }

    assert_eq!(
        sample(pool, now).await,
        (Some(0), 7),
        "the lag anchor is the fresh batch and only the two in-window batches owe projections"
    );

    // A request event writes one `<event_id>#<attempt>` marker per attempt plus its own. The
    // attempt marker has no inbox row, so it must not move the counter: counting it would
    // saturate a multi-attempt batch at `event_count` while its events were still pending.
    mark(pool, "pending-batch-event-0#0", "pending-batch", now).await;
    assert_eq!(
        sample(pool, now).await,
        (Some(0), 7),
        "an attempt marker belongs to no inbox event and stays out of the counter"
    );
    assert_eq!(
        counter(pool, "pending-batch").await,
        0,
        "the attempt marker did not touch the batch counter"
    );

    // One event marker moves one event out of the backlog: the counter is an increment, not a
    // per-batch flag.
    mark(pool, "pending-batch-event-0", "pending-batch", now).await;
    assert_eq!(
        sample(pool, now).await,
        (Some(0), 6),
        "one event marker reduces the shortfall by exactly one"
    );

    // Every event marker bumps its batch's counter; the replay of the first event conflicts
    // and must not bump again.
    for index in 0..5 {
        mark(
            pool,
            &format!("pending-batch-event-{index}"),
            "pending-batch",
            now,
        )
        .await;
    }
    for index in 0..2 {
        mark(
            pool,
            &format!("boundary-batch-event-{index}"),
            "boundary-batch",
            now,
        )
        .await;
    }
    assert_eq!(
        sample(pool, now).await,
        (Some(0), 0),
        "once every in-window batch is fully materialized nothing is pending"
    );
    assert_eq!(
        counter(pool, "pending-batch").await,
        5,
        "the trigger bumped once per event marker and skipped the conflicting replay"
    );
    assert_eq!(counter(pool, "boundary-batch").await, 2);
    assert_eq!(counter(pool, "outside-batch").await, 0);

    // A marker settles the event its id names and bumps the batch that owns that inbox row,
    // whatever batch id the marker claims: a retried batch claims its markers under a fresh
    // batch id while the event still belongs to the earlier batch.
    insert_batch(pool, "owner-batch", 1, now).await;
    insert_batch(pool, "other-batch", 1, now).await;
    insert_event(pool, "owner-event", "owner-batch", now).await;
    mark(pool, "owner-event", "other-batch", now).await;
    assert_eq!(
        counter(pool, "other-batch").await,
        0,
        "a marker does not settle a batch that holds no such event"
    );
    assert_eq!(
        counter(pool, "owner-batch").await,
        1,
        "the event's own batch is settled even when the marker claims another batch"
    );

    // The counter stops at the batch event count even if an inconsistent batch carries more
    // event rows than it declared.
    insert_batch(pool, "capped-batch", 1, now).await;
    insert_event(pool, "capped-event-0", "capped-batch", now).await;
    insert_event(pool, "capped-event-1", "capped-batch", now).await;
    mark(pool, "capped-event-0", "capped-batch", now).await;
    mark(pool, "capped-event-1", "capped-batch", now).await;
    assert_eq!(
        counter(pool, "capped-batch").await,
        1,
        "the counter saturates at the batch event count"
    );

    // A backlog larger than the sample limit reports the limit. `other-batch` still owes its
    // declared event, so the raw shortfall is 1001 + 1.
    insert_batch(
        pool,
        "saturated-batch",
        PENDING_SAMPLE_LIMIT as i32 + 1,
        now,
    )
    .await;
    assert_eq!(
        sample(pool, now).await,
        (Some(0), PENDING_SAMPLE_LIMIT),
        "a backlog larger than the sample limit saturates the gauge"
    );

    drop(store);
    let _ = std::fs::remove_file(&db_path);
}
