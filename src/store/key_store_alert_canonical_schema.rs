// SQLite observability schema for the alert canonical and alert projection tables.
//
// Shapes mirror `src/store/pg/migrations/0001_baseline.sql` through the type-affinity
// mapping the migration tool uses: bigint/integer/smallint/boolean -> INTEGER,
// real/double precision/numeric -> REAL, text/varchar/json/jsonb -> TEXT, bytea -> BLOB.
// They used to be built by the versioned schema-migration stack, which is retired.

impl KeyStore {
    async fn ensure_alert_canonical_schema_in_pool(pool: &SqlitePool) -> Result<(), ProxyError> {
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_groups_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    active_generation INTEGER NOT NULL DEFAULT 0,
    source_recent_generation INTEGER NOT NULL DEFAULT -1,
    source_history_generation INTEGER NOT NULL DEFAULT -1,
    active_row_count INTEGER NOT NULL DEFAULT 0,
    active_projection_revision INTEGER NOT NULL DEFAULT -1,
    build_generation INTEGER NOT NULL DEFAULT 0,
    build_projection_revision INTEGER NOT NULL DEFAULT -1,
    build_source_recent_generation INTEGER NOT NULL DEFAULT -1,
    build_source_history_generation INTEGER NOT NULL DEFAULT -1,
    build_cursor_occurred_at INTEGER NOT NULL DEFAULT -9223372036854775808,
    build_cursor_row_sort_id TEXT NOT NULL DEFAULT '',
    build_source_rowid_upper_bound INTEGER NOT NULL DEFAULT 0,
    build_cursor_source_rowid INTEGER NOT NULL DEFAULT 0,
    build_phase TEXT NOT NULL DEFAULT 'idle',
    build_partition_key TEXT NOT NULL DEFAULT '',
    build_partition_after_key TEXT NOT NULL DEFAULT '',
    build_partition_cursor_occurred_at INTEGER NOT NULL DEFAULT -9223372036854775808,
    build_partition_cursor_row_sort_id TEXT NOT NULL DEFAULT '',
    build_partition_events_json TEXT NOT NULL DEFAULT '[]',
    build_next_position INTEGER NOT NULL DEFAULT 1,
    build_partition_source_complete INTEGER NOT NULL DEFAULT 0,
    build_partition_fragment_next_position INTEGER NOT NULL DEFAULT 1,
    build_partition_finalize_fragment_position INTEGER NOT NULL DEFAULT 1,
    payload_read_generation INTEGER NOT NULL DEFAULT 0,
    payload_read_position INTEGER NOT NULL DEFAULT 0,
    payload_read_chunk_position INTEGER NOT NULL DEFAULT 0,
    payload_read_json TEXT NOT NULL DEFAULT ''
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_groups (
    build_generation INTEGER NOT NULL,
    position INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    total_count INTEGER NOT NULL,
    alert_type TEXT NOT NULL,
    group_id TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    PRIMARY KEY(build_generation, position)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.dashboard_alert_projection_revision_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    revision INTEGER NOT NULL DEFAULT 0
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_events (
    build_generation INTEGER NOT NULL,
    source_kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    occurred_at INTEGER NOT NULL,
    row_sort_id TEXT NOT NULL,
    partition_key TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    PRIMARY KEY(build_generation, source_kind, source_id)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_overrides (
    build_generation INTEGER NOT NULL,
    source_kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    occurred_at INTEGER NOT NULL,
    row_sort_id TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    PRIMARY KEY(build_generation, source_kind, source_id)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_fragments (
    build_generation INTEGER NOT NULL,
    partition_key TEXT NOT NULL,
    position INTEGER NOT NULL,
    events_json TEXT NOT NULL,
    PRIMARY KEY(build_generation, partition_key, position)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_catalog_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    build_generation INTEGER NOT NULL DEFAULT 0,
    cursor_occurred_at INTEGER NOT NULL DEFAULT -9223372036854775808,
    cursor_row_sort_id TEXT NOT NULL DEFAULT '',
    source_complete INTEGER NOT NULL DEFAULT 0
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_catalog_facets (
    build_generation INTEGER NOT NULL,
    facet_kind TEXT NOT NULL,
    facet_identity TEXT NOT NULL,
    facet_value TEXT NOT NULL,
    facet_label TEXT NOT NULL,
    item_count INTEGER NOT NULL,
    PRIMARY KEY(build_generation, facet_kind, facet_identity)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_catalog_payloads (
    build_generation INTEGER NOT NULL,
    facet_kind TEXT NOT NULL,
    cursor_item_count INTEGER NOT NULL DEFAULT 9223372036854775807,
    cursor_label TEXT NOT NULL DEFAULT '',
    cursor_value TEXT NOT NULL DEFAULT '',
    payload_json TEXT NOT NULL DEFAULT '[]',
    payload_status TEXT NOT NULL DEFAULT 'building',
    PRIMARY KEY(build_generation, facet_kind)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_catalog_payload_items (
    build_generation INTEGER NOT NULL,
    facet_kind TEXT NOT NULL,
    facet_value TEXT NOT NULL,
    facet_label TEXT NOT NULL,
    item_count INTEGER NOT NULL,
    PRIMARY KEY(build_generation, facet_kind, facet_value)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_payload_chunks (
    build_generation INTEGER NOT NULL,
    position INTEGER NOT NULL,
    chunk_position INTEGER NOT NULL,
    payload_chunk TEXT NOT NULL,
    PRIMARY KEY(build_generation, position, chunk_position)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_catalog_payload_items_v2 (
    build_generation INTEGER NOT NULL,
    facet_kind TEXT NOT NULL,
    facet_value TEXT NOT NULL,
    facet_label TEXT NOT NULL,
    item_count INTEGER NOT NULL,
    PRIMARY KEY(build_generation, facet_kind, facet_value, facet_label)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_reduction_events (
    build_generation INTEGER NOT NULL,
    partition_key TEXT NOT NULL,
    event_position INTEGER NOT NULL,
    child_ordinal INTEGER NOT NULL,
    event_json TEXT NOT NULL,
    PRIMARY KEY(build_generation, partition_key, event_position)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_reduction_children (
    build_generation INTEGER NOT NULL,
    partition_key TEXT NOT NULL,
    child_ordinal INTEGER NOT NULL,
    mother_ordinal INTEGER NOT NULL,
    first_event_position INTEGER NOT NULL,
    last_event_position INTEGER NOT NULL,
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    event_count INTEGER NOT NULL,
    latest_event_json TEXT NOT NULL,
    semantic_kind TEXT NOT NULL,
    semantic_window_minutes INTEGER,
    semantic_window_start INTEGER,
    semantic_window_end INTEGER,
    semantic_window_key TEXT,
    PRIMARY KEY(build_generation, partition_key, child_ordinal)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_reduction_mothers (
    build_generation INTEGER NOT NULL,
    partition_key TEXT NOT NULL,
    mother_ordinal INTEGER NOT NULL,
    first_child_ordinal INTEGER NOT NULL,
    last_child_ordinal INTEGER NOT NULL,
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    event_count INTEGER NOT NULL,
    child_count INTEGER NOT NULL,
    latest_event_json TEXT NOT NULL,
    semantic_kind TEXT NOT NULL,
    semantic_window_minutes INTEGER,
    semantic_window_start INTEGER,
    semantic_window_end INTEGER,
    semantic_window_key TEXT,
    PRIMARY KEY(build_generation, partition_key, mother_ordinal)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_payload_read_chunks (
    build_generation INTEGER NOT NULL,
    position INTEGER NOT NULL,
    chunk_position INTEGER NOT NULL,
    payload_chunk TEXT NOT NULL,
    PRIMARY KEY(build_generation, position, chunk_position)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.admin_alert_canonical_group_payload_read_chunks_v2 (
    build_generation INTEGER NOT NULL,
    build_projection_revision INTEGER NOT NULL,
    source_recent_generation INTEGER NOT NULL,
    source_history_generation INTEGER NOT NULL,
    position INTEGER NOT NULL,
    chunk_position INTEGER NOT NULL,
    payload_chunk TEXT NOT NULL,
    PRIMARY KEY( build_generation, build_projection_revision, source_recent_generation, source_history_generation, position, chunk_position )
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.dashboard_alert_projection_state (
    source_kind TEXT PRIMARY KEY,
    cursor_occurred_at INTEGER NOT NULL DEFAULT 0,
    cursor_row_sort_id TEXT NOT NULL DEFAULT '',
    fence_occurred_at INTEGER,
    fence_row_sort_id TEXT,
    generation INTEGER NOT NULL DEFAULT 0,
    phase TEXT NOT NULL DEFAULT 'catching_up' CHECK(phase IN ('catching_up', 'idle')),
    observed_at INTEGER,
    stale_reason TEXT
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.dashboard_alert_projection_events (
    source_kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    occurred_at INTEGER NOT NULL,
    row_sort_id TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    projected_at INTEGER NOT NULL,
    projection_revision INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(source_kind, source_id)
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.dashboard_alert_projection_history_state (
    source_kind TEXT PRIMARY KEY,
    cursor_occurred_at INTEGER NOT NULL DEFAULT 0,
    cursor_row_sort_id TEXT NOT NULL DEFAULT '',
    fence_occurred_at INTEGER,
    fence_row_sort_id TEXT,
    generation INTEGER NOT NULL DEFAULT 0,
    phase TEXT NOT NULL DEFAULT 'catching_up' CHECK(phase IN ('catching_up', 'idle'))
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.dashboard_alert_projection_recent_summaries (
    window_hours INTEGER PRIMARY KEY,
    source_generation INTEGER NOT NULL,
    computed_at INTEGER NOT NULL,
    summary_json TEXT NOT NULL
)
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_dashboard_alert_projection_events_time
               ON dashboard_alert_projection_events(occurred_at DESC, row_sort_id DESC)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_groups_page
               ON admin_alert_canonical_groups(build_generation, last_seen DESC, total_count DESC, alert_type DESC, group_id DESC)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_group_events_time
               ON admin_alert_canonical_group_events(build_generation, occurred_at, row_sort_id)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_group_events_partition
               ON admin_alert_canonical_group_events(build_generation, partition_key, occurred_at DESC, row_sort_id DESC)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_group_events_partition_scan
               ON admin_alert_canonical_group_events(build_generation, partition_key, occurred_at, row_sort_id)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_group_fragments_scan
               ON admin_alert_canonical_group_fragments(build_generation, partition_key, position)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_catalog_facets_read
               ON admin_alert_canonical_catalog_facets(build_generation, facet_kind, item_count DESC, facet_label, facet_value)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_catalog_payload_items_read
               ON admin_alert_canonical_catalog_payload_items(build_generation, facet_kind, item_count DESC, facet_label, facet_value)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_catalog_payload_items_v2_read
               ON admin_alert_canonical_catalog_payload_items_v2(build_generation, facet_kind, item_count DESC, facet_label, facet_value)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_group_reduction_events_child
               ON admin_alert_canonical_group_reduction_events(build_generation, partition_key, child_ordinal, event_position DESC)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_group_payload_read_chunks_lookup
               ON admin_alert_canonical_group_payload_read_chunks(build_generation, position, chunk_position)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_admin_alert_canonical_group_payload_read_chunks_v2_lookup
               ON admin_alert_canonical_group_payload_read_chunks_v2(build_generation, build_projection_revision, source_recent_generation,source_history_generation, position, chunk_position)"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_groups_state(singleton) VALUES (1) ON CONFLICT(singleton) DO NOTHING"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"INSERT INTO observability.dashboard_alert_projection_revision_state(singleton) VALUES (1) ON CONFLICT(singleton) DO NOTHING"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"INSERT INTO observability.admin_alert_canonical_catalog_state(singleton) VALUES (1) ON CONFLICT(singleton) DO NOTHING"#,
        )
        .execute(pool)
        .await?;
        for source_kind in ALERT_PROJECTION_SOURCES {
            sqlx::query(
                r#"INSERT INTO observability.dashboard_alert_projection_state (source_kind)
                   VALUES (?) ON CONFLICT(source_kind) DO NOTHING"#,
            )
            .bind(source_kind)
            .execute(pool)
            .await?;
        }
        sqlx::query(
            r#"INSERT INTO observability.dashboard_alert_projection_history_state
                    (source_kind, cursor_occurred_at, cursor_row_sort_id,
                     fence_occurred_at, fence_row_sort_id, generation, phase)
               SELECT source_kind,
                      0,
                      '',
                      CASE WHEN cursor_occurred_at > 0 THEN cursor_occurred_at - 1 ELSE NULL END,
                      CASE WHEN cursor_occurred_at > 0 THEN '' ELSE NULL END,
                      0,
                      CASE WHEN cursor_occurred_at > 0 THEN 'catching_up' ELSE 'idle' END
                 FROM observability.dashboard_alert_projection_state
                WHERE 1 = 1
               ON CONFLICT(source_kind) DO NOTHING"#,
        )
        .execute(pool)
        .await?;

        Ok(())
    }
}
