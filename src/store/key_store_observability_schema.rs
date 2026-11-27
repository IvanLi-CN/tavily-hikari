// SQLite `observability` schema objects.
//
// PostgreSQL owns these tables through `src/store/pg/migrations/`, so the SQLite
// startup paths still create them in the attached `observability` database. The
// sidecar *migration* chain that used to live beside this DDL is gone: with two
// PostgreSQL schemas in one database there is no second file to reconcile.

enum DashboardRollupSourceRevisionTransaction {
    Immediate(ImmediateSqliteTransaction),
    LegacySavepoint(SavepointSqliteTransaction),
}

impl DashboardRollupSourceRevisionTransaction {
    async fn commit(self) -> Result<(), ProxyError> {
        match self {
            Self::Immediate(transaction) => transaction.commit().await,
            Self::LegacySavepoint(transaction) => transaction.commit().await,
        }
    }

    async fn rollback(self) -> Result<(), ProxyError> {
        match self {
            Self::Immediate(transaction) => transaction.rollback().await,
            Self::LegacySavepoint(transaction) => transaction.rollback().await,
        }
    }
}

impl std::ops::Deref for DashboardRollupSourceRevisionTransaction {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Immediate(transaction) => transaction,
            Self::LegacySavepoint(transaction) => transaction,
        }
    }
}

impl std::ops::DerefMut for DashboardRollupSourceRevisionTransaction {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Immediate(transaction) => transaction,
            Self::LegacySavepoint(transaction) => transaction,
        }
    }
}

impl KeyStore {
    async fn ensure_observability_sidecar_derived_schema_in_pool(
        pool: &SqlitePool,
    ) -> Result<(), ProxyError> {
        Self::ensure_dashboard_rollup_gc_reaudit_schema_in_pool(pool).await?;
        Self::ensure_alert_canonical_schema_in_pool(pool).await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS observability.api_key_usage_buckets (
                api_key_id TEXT NOT NULL,
                bucket_start INTEGER NOT NULL,
                bucket_secs INTEGER NOT NULL,
                total_requests INTEGER NOT NULL,
                success_count INTEGER NOT NULL,
                error_count INTEGER NOT NULL,
                quota_exhausted_count INTEGER NOT NULL,
                valuable_success_count INTEGER NOT NULL DEFAULT 0,
                valuable_failure_count INTEGER NOT NULL DEFAULT 0,
                valuable_failure_429_count INTEGER NOT NULL DEFAULT 0,
                other_success_count INTEGER NOT NULL DEFAULT 0,
                other_failure_count INTEGER NOT NULL DEFAULT 0,
                unknown_count INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (api_key_id, bucket_start, bucket_secs)
            )
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_api_key_usage_buckets_time
               ON api_key_usage_buckets(bucket_start DESC)"#,
        )
        .execute(pool)
        .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_request_rollup_buckets (
                bucket_start INTEGER NOT NULL,
                bucket_secs INTEGER NOT NULL,
                total_requests INTEGER NOT NULL,
                success_count INTEGER NOT NULL,
                error_count INTEGER NOT NULL,
                quota_exhausted_count INTEGER NOT NULL,
                valuable_success_count INTEGER NOT NULL DEFAULT 0,
                valuable_failure_count INTEGER NOT NULL DEFAULT 0,
                valuable_failure_429_count INTEGER NOT NULL DEFAULT 0,
                other_success_count INTEGER NOT NULL DEFAULT 0,
                other_failure_count INTEGER NOT NULL DEFAULT 0,
                unknown_count INTEGER NOT NULL DEFAULT 0,
                mcp_non_billable INTEGER NOT NULL DEFAULT 0,
                mcp_billable INTEGER NOT NULL DEFAULT 0,
                api_non_billable INTEGER NOT NULL DEFAULT 0,
                api_billable INTEGER NOT NULL DEFAULT 0,
                local_estimated_credits INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (bucket_start, bucket_secs)
            )
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_dashboard_request_rollup_buckets_scope_time
               ON dashboard_request_rollup_buckets(bucket_secs, bucket_start DESC)"#,
        )
        .execute(pool)
        .await?;

        // Integrity metadata stays small and lives beside derived rollups. It
        // deliberately does not add another index to the raw request log table.
        for sql in [
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_integrity_state (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                hot_cursor INTEGER,
                hot_fence INTEGER,
                hot_reaudit_cursor INTEGER,
                history_cursor INTEGER,
                last_history_attempt_at INTEGER,
                last_day_reaudit_attempt_at INTEGER,
                last_seal_attempt_at INTEGER,
                seal_cursor INTEGER,
                last_verified_at INTEGER,
                stalled_since INTEGER,
                last_error TEXT,
                next_attempt_at INTEGER,
                updated_at INTEGER NOT NULL
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_integrity_work_items (
                range_start INTEGER PRIMARY KEY,
                range_end INTEGER NOT NULL,
                source_fence INTEGER NOT NULL,
                source_version INTEGER NOT NULL DEFAULT 0,
                durable_source_version INTEGER NOT NULL DEFAULT 0,
                cursor_created_at INTEGER,
                cursor_id INTEGER,
                counts_json TEXT NOT NULL,
                status TEXT NOT NULL,
                priority INTEGER NOT NULL DEFAULT 0,
                recovery INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_integrity_gaps (
                range_start INTEGER PRIMARY KEY,
                range_end INTEGER NOT NULL,
                detected_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                reason TEXT NOT NULL
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_daily_seals (
                bucket_start INTEGER PRIMARY KEY,
                counts_json TEXT NOT NULL,
                verified_at INTEGER NOT NULL,
                source_fence INTEGER,
                source_version INTEGER NOT NULL DEFAULT 0,
                durable_source_version INTEGER NOT NULL DEFAULT 0
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_gc_deleted_source_contributions (
                bucket_start INTEGER PRIMARY KEY,
                counts_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_rebalance_recovery (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                version INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                range_start INTEGER,
                range_end INTEGER,
                source_fence INTEGER,
                cursor INTEGER,
                last_error TEXT,
                completed_at INTEGER,
                updated_at INTEGER NOT NULL
            )
            "#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_dashboard_rollup_integrity_work_status
               ON dashboard_rollup_integrity_work_items(status, updated_at ASC, range_start ASC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_dashboard_rollup_integrity_gaps_range
               ON dashboard_rollup_integrity_gaps(range_start ASC, range_end ASC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_dashboard_rollup_integrity_day_reaudits_status
               ON dashboard_rollup_integrity_day_reaudits(status, updated_at ASC, bucket_start ASC)"#,
        ] {
            sqlx::query(sql).execute(pool).await?;
        }
        let has_daily_seal_source_fence: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_daily_seals') WHERE name = 'source_fence' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_daily_seal_source_fence.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_daily_seals ADD COLUMN source_fence INTEGER",
            )
            .execute(pool)
            .await?;
        }
        let has_daily_seal_source_version: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_daily_seals') WHERE name = 'source_version' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_daily_seal_source_version.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_daily_seals ADD COLUMN source_version INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
            .await?;
        }
        let has_daily_seal_durable_source_version: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_daily_seals') WHERE name = 'durable_source_version' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_daily_seal_durable_source_version.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_daily_seals ADD COLUMN durable_source_version INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
            .await?;
        }
        // The recovery opener does not run the full startup migration path, so
        // it must still repair the one derived column used by recovery writes.
        let has_rollup_429_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_request_rollup_buckets') WHERE name = 'valuable_failure_429_count' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_rollup_429_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_request_rollup_buckets ADD COLUMN valuable_failure_429_count INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
            .await?;
        }
        Self::ensure_dashboard_rollup_source_revision_schema_in_pool(pool).await?;
        let has_history_schedule_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_state') WHERE name = 'last_history_attempt_at' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_history_schedule_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_state ADD COLUMN last_history_attempt_at INTEGER",
            )
            .execute(pool)
            .await?;
        }
        let has_day_reaudit_schedule_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_state') WHERE name = 'last_day_reaudit_attempt_at' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_day_reaudit_schedule_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_state ADD COLUMN last_day_reaudit_attempt_at INTEGER",
            )
            .execute(pool)
            .await?;
        }
        let has_hot_reaudit_cursor_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_state') WHERE name = 'hot_reaudit_cursor' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_hot_reaudit_cursor_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_state ADD COLUMN hot_reaudit_cursor INTEGER",
            )
            .execute(pool)
            .await?;
        }
        let has_seal_schedule_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_state') WHERE name = 'last_seal_attempt_at' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_seal_schedule_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_state ADD COLUMN last_seal_attempt_at INTEGER",
            )
            .execute(pool)
            .await?;
        }
        let has_source_version_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_work_items') WHERE name = 'source_version' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_source_version_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_work_items ADD COLUMN source_version INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
            .await?;
        }
        let has_durable_source_version_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_work_items') WHERE name = 'durable_source_version' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_durable_source_version_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_work_items ADD COLUMN durable_source_version INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
            .await?;
        }
        let has_priority_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_work_items') WHERE name = 'priority' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_priority_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_work_items ADD COLUMN priority INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
            .await?;
        }
        let has_recovery_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_work_items') WHERE name = 'recovery' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_recovery_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_work_items ADD COLUMN recovery INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
            .await?;
        }
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_dashboard_rollup_integrity_work_priority
               ON dashboard_rollup_integrity_work_items(status, priority DESC, updated_at ASC, range_start ASC)"#,
        )
        .execute(pool)
        .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS observability.request_log_catalog_rollups (
                bucket_start INTEGER NOT NULL,
                request_kind_key TEXT NOT NULL,
                request_kind_label TEXT NOT NULL,
                result_bucket TEXT NOT NULL,
                key_effect_code TEXT NOT NULL,
                binding_effect_code TEXT NOT NULL,
                selection_effect_code TEXT NOT NULL,
                auth_token_id TEXT NOT NULL,
                api_key_id TEXT NOT NULL,
                operational_class TEXT NOT NULL,
                request_count INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (
                    bucket_start,
                    request_kind_key,
                    request_kind_label,
                    result_bucket,
                    key_effect_code,
                    binding_effect_code,
                    selection_effect_code,
                    auth_token_id,
                    api_key_id,
                    operational_class
                )
            )
            "#,
        )
        .execute(pool)
        .await?;
        for sql in [
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_log_catalog_rollups_kind_time
               ON request_log_catalog_rollups(request_kind_key, bucket_start DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_log_catalog_rollups_result_time
               ON request_log_catalog_rollups(result_bucket, bucket_start DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_log_catalog_rollups_token_time
               ON request_log_catalog_rollups(auth_token_id, bucket_start DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_log_catalog_rollups_key_time
               ON request_log_catalog_rollups(api_key_id, bucket_start DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_log_catalog_rollups_operational_time
               ON request_log_catalog_rollups(operational_class, bucket_start DESC)"#,
        ] {
            sqlx::query(sql).execute(pool).await?;
        }

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS observability.server_pressure_buckets (
                bucket_kind TEXT NOT NULL,
                bucket_start INTEGER NOT NULL,
                bucket_secs INTEGER NOT NULL,
                success_count INTEGER NOT NULL,
                failure_count INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                generation INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (bucket_kind, bucket_start)
            )
            "#,
        )
        .execute(pool)
        .await?;
        let has_generation = sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM observability.pragma_table_info('server_pressure_buckets') \
             WHERE name = 'generation' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?
        .is_some();
        if !has_generation {
            sqlx::query(
                "ALTER TABLE observability.server_pressure_buckets \
                 ADD COLUMN generation INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
            .await?;
        }
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS observability.server_pressure_bucket_staging (
                generation INTEGER NOT NULL,
                bucket_kind TEXT NOT NULL,
                bucket_start INTEGER NOT NULL,
                bucket_secs INTEGER NOT NULL,
                success_count INTEGER NOT NULL,
                failure_count INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (generation, bucket_kind, bucket_start)
            )
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS observability.server_pressure_rebuild_state (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                active_generation INTEGER NOT NULL,
                last_allocated_generation INTEGER NOT NULL
            )
            "#,
        )
        .execute(pool)
        .await?;
        for sql in [
            r#"CREATE INDEX IF NOT EXISTS observability.idx_server_pressure_buckets_kind_time
               ON server_pressure_buckets(bucket_kind, bucket_start DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_server_pressure_buckets_time
               ON server_pressure_buckets(bucket_start DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_server_pressure_buckets_generation_kind_time
               ON server_pressure_buckets(generation, bucket_kind, bucket_start DESC)"#,
        ] {
            sqlx::query(sql).execute(pool).await?;
        }


        Ok(())
    }

    async fn ensure_dashboard_rollup_gc_reaudit_schema_in_pool(pool: &SqlitePool) -> Result<(), ProxyError> {
        sqlx::query(r#"CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_integrity_day_reaudits (
            bucket_start INTEGER PRIMARY KEY,
            bucket_end INTEGER NOT NULL,
            cursor INTEGER NOT NULL,
            status TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            source_fence INTEGER,
            gc_blocking INTEGER NOT NULL DEFAULT 0
        )"#).execute(pool).await?;
        let has_gc_blocking_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_day_reaudits') WHERE name = 'gc_blocking' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_gc_blocking_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_day_reaudits ADD COLUMN gc_blocking INTEGER NOT NULL DEFAULT 0",
            )
            .execute(pool)
                .await?;
        }
        let has_source_fence_column: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.pragma_table_info('dashboard_rollup_integrity_day_reaudits') WHERE name = 'source_fence' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if has_source_fence_column.is_none() {
            sqlx::query(
                "ALTER TABLE observability.dashboard_rollup_integrity_day_reaudits ADD COLUMN source_fence INTEGER",
            )
            .execute(pool)
            .await?;
        }
        Ok(())
    }

    async fn ensure_dashboard_rollup_integrity_blocked_ranges_schema_in_pool(
        pool: &SqlitePool,
    ) -> Result<(), ProxyError> {
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_integrity_blocked_ranges (
                day_start INTEGER PRIMARY KEY,
                day_end INTEGER NOT NULL,
                reason TEXT NOT NULL,
                next_probe_at INTEGER NOT NULL,
                source_fence INTEGER,
                source_revision INTEGER,
                probe_generation INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            )"#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS observability.idx_dashboard_rollup_integrity_blocked_probe
               ON dashboard_rollup_integrity_blocked_ranges(next_probe_at ASC, day_start ASC)"#,
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn ensure_dashboard_rollup_integrity_blocked_ranges_for_gc_in_pool(
        pool: &SqlitePool,
    ) -> Result<(), ProxyError> {
        let ledger_exists: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        )
        .fetch_one(pool)
        .await?;
        let migration_applied = ledger_exists != 0
            && sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(SELECT 1 FROM main.schema_migrations WHERE version = 46)",
            )
            .fetch_one(pool)
            .await?
                != 0;
        if migration_applied {
            let table_exists: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM observability.sqlite_master WHERE type = 'table' AND name = 'dashboard_rollup_integrity_blocked_ranges')",
            )
            .fetch_one(pool)
            .await?;
            let index_exists: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM observability.sqlite_master WHERE type = 'index' AND name = 'idx_dashboard_rollup_integrity_blocked_probe')",
            )
            .fetch_one(pool)
            .await?;
            if table_exists == 0 || index_exists == 0 {
                return Err(ProxyError::Other(
                    "schema migration object validation failed at version 46".to_string(),
                ));
            }
            return Ok(());
        }
        Self::ensure_dashboard_rollup_integrity_blocked_ranges_schema_in_pool(pool).await
    }

    async fn ensure_dashboard_rollup_source_revision_schema_in_pool(
        pool: &SqlitePool,
    ) -> Result<(), ProxyError> {
        let request_logs_exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM observability.sqlite_master WHERE type = 'table' AND name = 'request_logs' LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if request_logs_exists.is_none() {
            return Ok(());
        }
        for sql in [
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_source_revisions (
                bucket_start INTEGER PRIMARY KEY,
                revision INTEGER NOT NULL DEFAULT 0
            )
            "#,
            r#"
            CREATE INDEX IF NOT EXISTS observability.idx_dashboard_rollup_source_revisions_time
            ON dashboard_rollup_source_revisions(bucket_start)
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS observability.dashboard_rollup_gc_delete_state (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                active INTEGER NOT NULL DEFAULT 0
            )
            "#,
        ] {
            sqlx::query(sql).execute(pool).await?;
        }
        sqlx::query("INSERT INTO observability.dashboard_rollup_gc_delete_state (id, active) VALUES (1, 0) ON CONFLICT(id) DO NOTHING")
            .execute(pool)
            .await?;
        // Replacing both triggers must be one SQLite write transaction. A
        // shared-lock opener can otherwise observe the gap between DROP and
        // CREATE and mutate request_logs without recording a source revision.
        // SQLite rejects BEGIN IMMEDIATE when the legacy layout attaches the
        // same file as both main and observability, so that compatibility path
        // uses a connection-owned savepoint instead.
        let legacy_single_db = match (
            attached_database_path(pool, "main").await?,
            attached_database_path(pool, "observability").await?,
        ) {
            (Some(main_path), Some(observability_path)) => {
                sqlite_paths_match(&main_path, &observability_path)
            }
            _ => false,
        };
        let mut trigger_tx = if legacy_single_db {
            DashboardRollupSourceRevisionTransaction::LegacySavepoint(
                SavepointSqliteTransaction::begin(pool.acquire().await?).await?,
            )
        } else {
            DashboardRollupSourceRevisionTransaction::Immediate(
                ImmediateSqliteTransaction::begin(pool.acquire().await?).await?,
            )
        };
        let trigger_result = async {
            sqlx::query("DROP TRIGGER IF EXISTS observability.trg_dashboard_rollup_source_revision")
                .execute(&mut *trigger_tx)
                .await?;
            sqlx::query(
                "DROP TRIGGER IF EXISTS observability.trg_dashboard_rollup_source_revision_delete",
            )
            .execute(&mut *trigger_tx)
            .await?;
            for sql in [
            r#"
            CREATE TRIGGER IF NOT EXISTS observability.trg_dashboard_rollup_source_revision
            AFTER UPDATE OF created_at, result_status, failure_kind, request_kind_key, request_body,
                path, business_credits, counts_business_quota, visibility
            ON request_logs
            BEGIN
                INSERT INTO dashboard_rollup_source_revisions (bucket_start, revision)
                VALUES (OLD.created_at - (OLD.created_at % 300), 1)
                ON CONFLICT(bucket_start) DO UPDATE SET revision = revision + excluded.revision;
                INSERT INTO dashboard_rollup_source_revisions (bucket_start, revision)
                VALUES (
                    NEW.created_at - (NEW.created_at % 300),
                    CASE
                        WHEN OLD.created_at - (OLD.created_at % 300)
                            = NEW.created_at - (NEW.created_at % 300)
                        THEN 0
                        ELSE 1
                    END
                )
                ON CONFLICT(bucket_start) DO UPDATE SET revision = revision + excluded.revision;
                INSERT OR IGNORE INTO dashboard_rollup_integrity_day_reaudits (
                    bucket_start, bucket_end, cursor, status, updated_at, source_fence, gc_blocking
                )
                SELECT bucket_start,
                       CAST(strftime(
                           '%s',
                           date(bucket_start, 'unixepoch', 'localtime', '+1 day') || ' 00:00:00',
                           'utc'
                       ) AS INTEGER),
                       bucket_start, 'pending',
                       CAST(strftime('%s', 'now') AS INTEGER), NULL, 1
                FROM dashboard_rollup_daily_seals
                WHERE bucket_start <= OLD.created_at
                  AND CAST(strftime(
                      '%s',
                      date(bucket_start, 'unixepoch', 'localtime', '+1 day') || ' 00:00:00',
                      'utc'
                  ) AS INTEGER) > OLD.created_at;
                INSERT OR IGNORE INTO dashboard_rollup_integrity_day_reaudits (
                    bucket_start, bucket_end, cursor, status, updated_at, source_fence, gc_blocking
                )
                SELECT bucket_start,
                       CAST(strftime(
                           '%s',
                           date(bucket_start, 'unixepoch', 'localtime', '+1 day') || ' 00:00:00',
                           'utc'
                       ) AS INTEGER),
                       bucket_start, 'pending',
                       CAST(strftime('%s', 'now') AS INTEGER), NULL, 1
                FROM dashboard_rollup_daily_seals
                WHERE bucket_start <= NEW.created_at
                  AND CAST(strftime(
                      '%s',
                      date(bucket_start, 'unixepoch', 'localtime', '+1 day') || ' 00:00:00',
                      'utc'
                  ) AS INTEGER) > NEW.created_at;
                UPDATE dashboard_rollup_integrity_day_reaudits
                SET cursor = bucket_start, status = 'pending', updated_at = CAST(strftime('%s', 'now') AS INTEGER)
                WHERE bucket_start <= OLD.created_at AND bucket_end > OLD.created_at;
                UPDATE dashboard_rollup_integrity_day_reaudits
                SET cursor = bucket_start, status = 'pending', updated_at = CAST(strftime('%s', 'now') AS INTEGER)
                WHERE bucket_start <= NEW.created_at AND bucket_end > NEW.created_at;
            END
            "#,
            r#"
            CREATE TRIGGER IF NOT EXISTS observability.trg_dashboard_rollup_source_revision_delete
            AFTER DELETE ON request_logs
            WHEN NOT EXISTS (
                SELECT 1 FROM dashboard_rollup_gc_delete_state WHERE id = 1 AND active = 1
            )
            BEGIN
                INSERT INTO dashboard_rollup_source_revisions (bucket_start, revision)
                VALUES (OLD.created_at - (OLD.created_at % 300), 1)
                ON CONFLICT(bucket_start) DO UPDATE SET revision = revision + excluded.revision;
                INSERT OR IGNORE INTO dashboard_rollup_integrity_day_reaudits (
                    bucket_start, bucket_end, cursor, status, updated_at, source_fence, gc_blocking
                )
                SELECT bucket_start,
                       CAST(strftime(
                           '%s',
                           date(bucket_start, 'unixepoch', 'localtime', '+1 day') || ' 00:00:00',
                           'utc'
                       ) AS INTEGER),
                       bucket_start, 'pending',
                       CAST(strftime('%s', 'now') AS INTEGER), NULL, 1
                FROM dashboard_rollup_daily_seals
                WHERE bucket_start <= OLD.created_at
                  AND CAST(strftime(
                      '%s',
                      date(bucket_start, 'unixepoch', 'localtime', '+1 day') || ' 00:00:00',
                      'utc'
                  ) AS INTEGER) > OLD.created_at;
                UPDATE dashboard_rollup_integrity_day_reaudits
                SET cursor = bucket_start, status = 'pending', updated_at = CAST(strftime('%s', 'now') AS INTEGER)
                WHERE bucket_start <= OLD.created_at AND bucket_end > OLD.created_at;
            END
            "#,
            ] {
                sqlx::query(sql).execute(&mut *trigger_tx).await?;
            }
            Ok::<(), ProxyError>(())
        }
        .await;
        match trigger_result {
            Ok(()) => trigger_tx.commit().await?,
            Err(err) => {
                let _ = trigger_tx.rollback().await;
                return Err(err);
            }
        }
        Ok(())
    }
}
