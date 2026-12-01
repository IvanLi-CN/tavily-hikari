impl KeyStore {

    #[cfg(test)]
    async fn acquire_test_schema_init_guard() -> tokio::sync::OwnedSemaphorePermit {
        static LOCK: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
            std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(4)))
            .clone()
            .acquire_owned()
            .await
            .expect("test schema init semaphore closed")
    }

    async fn main_table_exists(&self, table: &str) -> Result<bool, ProxyError> {
        let exists = sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
        )
        .bind(table)
        .fetch_optional(self.sqlite_pool()?)
        .await?;
        Ok(exists.is_some())
    }

    async fn table_has_foreign_key_to(
        &self,
        table: &str,
        parent_table: &str,
    ) -> Result<bool, ProxyError> {
        if !self.main_table_exists(table).await? {
            return Ok(false);
        }

        let rows = sqlx::query(&format!("PRAGMA foreign_key_list({table})"))
            .fetch_all(self.sqlite_pool()?)
            .await?;
        Ok(rows.into_iter().any(|row| {
            row.try_get::<String, _>("table")
                .map(|value| value == parent_table)
                .unwrap_or(false)
        }))
    }

    async fn rebuild_billing_ledger_without_request_log_foreign_key(
        &self,
    ) -> Result<(), ProxyError> {
        if !self.main_table_exists("billing_ledger").await? {
            return Ok(());
        }
        let has_updated_at = self.table_column_exists("billing_ledger", "updated_at").await?;
        let updated_at_select_expr = if has_updated_at {
            "updated_at"
        } else {
            "created_at"
        };

        let mut conn = self.sqlite_pool()?.acquire().await?;
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await?;
        let rebuild_result = async {
            sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
            sqlx::query("DROP TABLE IF EXISTS billing_ledger_new")
                .execute(&mut *conn)
                .await?;
            sqlx::query(
                r#"
                CREATE TABLE billing_ledger_new (
                    auth_token_log_id INTEGER PRIMARY KEY,
                    token_id TEXT NOT NULL,
                    billing_subject TEXT,
                    billing_state TEXT NOT NULL DEFAULT 'none',
                    business_credits INTEGER,
                    request_user_id TEXT,
                    api_key_id TEXT,
                    request_log_id INTEGER,
                    result_status TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    settled_at INTEGER,
                    error_message TEXT
                )
                "#,
            )
            .execute(&mut *conn)
            .await?;
            let copy_sql = format!(
                r#"
                INSERT INTO billing_ledger_new (
                    auth_token_log_id,
                    token_id,
                    billing_subject,
                    billing_state,
                    business_credits,
                    request_user_id,
                    api_key_id,
                    request_log_id,
                    result_status,
                    created_at,
                    updated_at,
                    settled_at,
                    error_message
                )
                SELECT
                    auth_token_log_id,
                    token_id,
                    billing_subject,
                    billing_state,
                    business_credits,
                    request_user_id,
                    api_key_id,
                    request_log_id,
                    result_status,
                    created_at,
                    {updated_at_select_expr},
                    settled_at,
                    error_message
                FROM billing_ledger
                "#
            );
            sqlx::query(&copy_sql).execute(&mut *conn).await?;
            sqlx::query("DROP TABLE billing_ledger")
                .execute(&mut *conn)
                .await?;
            sqlx::query("ALTER TABLE billing_ledger_new RENAME TO billing_ledger")
                .execute(&mut *conn)
                .await?;
            sqlx::query("COMMIT").execute(&mut *conn).await?;
            Ok::<(), ProxyError>(())
        }
        .await;

        if rebuild_result.is_err() {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        }
        let reenable = sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *conn)
            .await;
        rebuild_result?;
        reenable?;
        self.ensure_billing_ledger_indexes().await?;
        Ok(())
    }

    async fn ensure_billing_ledger_ha_shape(&self) -> Result<(), ProxyError> {
        let missing_updated_at = self.main_table_exists("billing_ledger").await?
            && !self.table_column_exists("billing_ledger", "updated_at").await?;
        let has_auth_token_fk = self
            .table_has_foreign_key_to("billing_ledger", "auth_token_logs")
            .await?;
        if !missing_updated_at && !has_auth_token_fk {
            return Ok(());
        }
        self.rebuild_billing_ledger_without_request_log_foreign_key()
            .await
    }

    /// Warm-start semantic maintenance that used to hang off the deleted versioned
    /// SQLite schema stack. It is not schema creation, so it stays.
    #[cfg(not(test))]
    async fn run_warm_schema_semantic_maintenance(&self) -> Result<(), ProxyError> {
        // The suppression row is a SQLite-only artifact; a PostgreSQL process has no file
        // store to read it from.
        if let Ok(pool) = self.sqlite_pool() {
            let suppression_present = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(SELECT 1 FROM ha_outbox_suppression WHERE id = 'local')",
            )
            .fetch_one(pool)
            .await?;
            if suppression_present != 0 {
                sqlx::query("DELETE FROM ha_outbox_suppression WHERE id = 'local'")
                    .execute(pool)
                    .await?;
            }
        }
        // The semantic maintenance below is PostgreSQL work; a SQLite-only store
        // has no pool to run it against.
        if self.pg_pool.is_none() {
            return Ok(());
        }
        self.run_postgres_semantic_maintenance().await
    }

    /// The PostgreSQL half of the warm-start maintenance, shared by both constructors.
    async fn run_postgres_semantic_maintenance(&self) -> Result<(), ProxyError> {
        // The SQLite startup creates and seeds this singleton; the PostgreSQL baseline only
        // creates the table, so the lifecycle reader would get no row without it.
        sqlx::query(
            r#"INSERT INTO core.api_key_membership_history_state (singleton, tracked_from)
               VALUES (1, $1)
               ON CONFLICT (singleton) DO NOTHING"#,
        )
        .bind(self.backend_time.now_ts())
        .execute(self.pg()?)
        .await?;
        self.seed_linuxdo_system_tags().await?;
        self.sync_linuxdo_system_tag_default_deltas_with_env().await?;
        self.backfill_linuxdo_user_tag_bindings().await?;
        self.sync_account_quota_limits_with_defaults().await?;
        // The one-time account quota and entitlement backfills that the SQLite startup runs
        // also apply here; each is guarded by its own meta key so a deployment applies it once.
        if self
            .get_meta_i64(META_KEY_ACCOUNT_QUOTA_BACKFILL_V1)
            .await?
            .is_none()
        {
            self.backfill_account_quota_v1().await?;
            self.set_meta_i64(META_KEY_ACCOUNT_QUOTA_BACKFILL_V1, 1)
                .await?;
        }
        if self
            .get_meta_i64(META_KEY_FORCE_USER_RELOGIN_V1)
            .await?
            .is_none()
        {
            self.force_user_relogin_v1().await?;
            self.set_meta_i64(
                META_KEY_FORCE_USER_RELOGIN_V1,
                self.backend_time.now_ts(),
            )
            .await?;
        }
        if self
            .get_meta_i64(META_KEY_ACCOUNT_QUOTA_INHERITS_DEFAULTS_BACKFILL_V1)
            .await?
            .is_none()
        {
            self.backfill_account_quota_inherits_defaults_v1().await?;
            self.set_meta_i64(
                META_KEY_ACCOUNT_QUOTA_INHERITS_DEFAULTS_BACKFILL_V1,
                self.backend_time.now_ts(),
            )
            .await?;
        }
        if self
            .get_meta_i64(META_KEY_ACCOUNT_BASE_ENTITLEMENT_BACKFILL_V1)
            .await?
            .is_none()
        {
            self.backfill_account_base_entitlements_from_custom_limits_v1()
                .await?;
            self.set_meta_i64(
                META_KEY_ACCOUNT_BASE_ENTITLEMENT_BACKFILL_V1,
                self.backend_time.now_ts(),
            )
            .await?;
        }
        let account_usage_rollup_v1_done = self
            .get_meta_i64(META_KEY_ACCOUNT_USAGE_ROLLUP_V1_DONE)
            .await?
            .unwrap_or_default();
        if account_usage_rollup_v1_done <= 0
            || self.account_usage_rollup_request_day_rebuild_needed().await?
        {
            self.rebuild_account_usage_rollup_buckets_v1().await?;
        }
        self.backfill_account_limit_snapshot_history_v1().await?;
        match maybe_rebase_current_month_business_quota_with_pool(
            self.pg()?,
            || self.backend_time.now_utc(),
            META_KEY_BUSINESS_QUOTA_MONTHLY_REBASE_V1,
            true,
        )
        .await
        {
            Ok(_) => Ok(()),
            Err(err) if is_invalid_current_month_billing_subject_error(&err) => {
                tracing::debug!(
                    component = "schema_migration",
                    event = "semantic_maintenance_skipped",
                    reason = "invalid_current_month_billing_subject",
                );
                Ok(())
            }
            Err(err) => Err(err),
        }
    }


    async fn ensure_billing_ledger_indexes(&self) -> Result<(), ProxyError> {
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_billing_ledger_state_subject
               ON billing_ledger(billing_state, billing_subject, auth_token_log_id)"#,
        )
        .execute(self.sqlite_pool()?)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_billing_ledger_token_state
               ON billing_ledger(token_id, billing_state, auth_token_log_id)"#,
        )
        .execute(self.sqlite_pool()?)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_billing_ledger_charged_window
               ON billing_ledger(billing_state, created_at, auth_token_log_id)"#,
        )
        .execute(self.sqlite_pool()?)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_billing_ledger_updated_at
               ON billing_ledger(updated_at, auth_token_log_id)"#,
        )
        .execute(self.sqlite_pool()?)
        .await?;
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_billing_ledger_request_log
               ON billing_ledger(request_log_id, auth_token_log_id)"#,
        )
        .execute(self.sqlite_pool()?)
        .await?;
        Ok(())
    }

    async fn billing_ledger_startup_repair_upper_bound(&self) -> Result<Option<i64>, ProxyError> {
        sqlx::query_scalar::<_, Option<i64>>(
            r#"
            SELECT MAX(id)
            FROM auth_token_logs
            WHERE billing_state <> 'none'
               OR billing_subject IS NOT NULL
               OR business_credits IS NOT NULL
            "#,
        )
        .fetch_one(self.sqlite_pool()?)
        .await
        .map_err(ProxyError::Database)
    }

    async fn billing_ledger_startup_repair_needs_reconcile(
        &self,
        upper_bound: i64,
    ) -> Result<bool, ProxyError> {
        let persisted_high_watermark = self
            .get_meta_i64(META_KEY_BILLING_LEDGER_STARTUP_HIGH_WATERMARK_V1)
            .await?
            .unwrap_or_default();
        if persisted_high_watermark >= upper_bound {
            let has_gap = sqlx::query_scalar::<_, i64>(
                r#"
                SELECT 1
                FROM auth_token_logs atl
                WHERE atl.id <= ?
                  AND (
                    atl.billing_state <> 'none'
                    OR atl.billing_subject IS NOT NULL
                    OR atl.business_credits IS NOT NULL
                  )
                  AND NOT EXISTS (
                    SELECT 1
                    FROM billing_ledger bl
                    WHERE bl.auth_token_log_id = atl.id
                  )
                LIMIT 1
                "#,
            )
            .bind(upper_bound)
            .fetch_optional(self.sqlite_pool()?)
            .await?;
            if has_gap.is_none() {
                return Ok(false);
            }
        }

        let mismatch = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT 1
            FROM auth_token_logs atl
            LEFT JOIN billing_ledger bl ON bl.auth_token_log_id = atl.id
            WHERE atl.id <= ?
              AND (
                atl.billing_state <> 'none'
                OR atl.billing_subject IS NOT NULL
                OR atl.business_credits IS NOT NULL
              )
              AND (
                bl.auth_token_log_id IS NULL
                OR bl.token_id <> atl.token_id
                OR COALESCE(bl.billing_subject, '') <> COALESCE(atl.billing_subject, '')
                OR bl.billing_state <> atl.billing_state
                OR COALESCE(bl.business_credits, -1) <> COALESCE(atl.business_credits, -1)
                OR COALESCE(bl.request_user_id, '') <> COALESCE(atl.request_user_id, '')
                OR COALESCE(bl.api_key_id, '') <> COALESCE(atl.api_key_id, '')
                OR bl.result_status <> atl.result_status
                OR bl.created_at <> atl.created_at
                OR COALESCE(bl.error_message, '') <> COALESCE(atl.error_message, '')
              )
            LIMIT 1
            "#,
        )
        .bind(upper_bound)
        .fetch_optional(self.sqlite_pool()?)
        .await?;
        Ok(mismatch.is_some())
    }

    async fn maybe_repair_billing_ledger_from_auth_token_logs(&self) -> Result<(), ProxyError> {
        let Some(upper_bound) = self.billing_ledger_startup_repair_upper_bound().await? else {
            self.set_meta_i64(META_KEY_BILLING_LEDGER_STARTUP_HIGH_WATERMARK_V1, 0)
                .await?;
            tracing::debug!(
                component = "db",
                event = "billing_ledger_startup_precheck_skipped",
                upper_bound = 0,
                reason = "no_billable_logs",
                "billing ledger startup precheck skipped"
            );
            return Ok(());
        };

        let precheck_started = Instant::now();
        let needs_reconcile = self
            .billing_ledger_startup_repair_needs_reconcile(upper_bound)
            .await?;
        log_slow_db_operation(
            "billing ledger startup precheck",
            precheck_started.elapsed(),
            Some("component=startup"),
        );

        if !needs_reconcile {
            self.set_meta_i64(META_KEY_BILLING_LEDGER_STARTUP_HIGH_WATERMARK_V1, upper_bound)
                .await?;
            eprintln!(
                "billing ledger startup precheck skipped: upper_bound={upper_bound}, reason=no_gap"
            );
            return Ok(());
        }

        eprintln!("billing ledger startup repair started: upper_bound={upper_bound}");
        let repair_started = Instant::now();
        self.backfill_billing_ledger_from_auth_token_logs().await?;
        self.set_meta_i64(META_KEY_BILLING_LEDGER_STARTUP_HIGH_WATERMARK_V1, upper_bound)
            .await?;
        let elapsed = repair_started.elapsed();
        log_slow_db_operation(
            "billing ledger startup repair",
            elapsed,
            Some("component=startup"),
        );
        eprintln!(
            "billing ledger startup repair completed: upper_bound={upper_bound}, elapsed_ms={}",
            elapsed.as_millis()
        );
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) async fn new(database_path: &str) -> Result<Self, ProxyError> {
        Self::new_with_time(database_path, BackendTime::system()).await
    }

    /// Opens a store backed only by PostgreSQL.
    ///
    /// A deployment that configures `database_url` must not touch SQLite at all:
    /// no file layout, no schema bootstrap, no admission runtime. The field set is
    /// otherwise identical to [`Self::new_with_time`], so every caller sees the
    /// same caches and semaphores.
    pub(crate) async fn new_postgres_with_time(
        database_url: &str,
        backend_time: BackendTime,
    ) -> Result<Self, ProxyError> {
        #[cfg(test)]
        ensure_test_database(database_url).await;
        let pg_store = crate::store::pg::PgStore::connect(database_url)
            .await
            .map_err(|err| ProxyError::Other(format!("failed to connect to postgresql: {err}")))?;
        let mut store = Self {
            database_path: String::new(),
            observability_database_path: None,
            _observability_lock: None,
            pool: None,
            pg_pool: None,
            backend_time,
            token_binding_cache: RwLock::new(HashMap::new()),
            account_quota_resolution_cache: Arc::new(RwLock::new(HashMap::new())),
            account_quota_resolution_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            account_quota_resolution_transitions: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            account_quota_resolution_user_generations: RwLock::new(HashMap::new()),
            request_logs_catalog_cache: RwLock::new(HashMap::new()),
            request_log_retention_cache: RwLock::new(None),
            request_log_diagnostic_handoff: Mutex::new(RequestLogDiagnosticHandoff::default()),
            user_debug_info_shared_cache: RwLock::new(HashMap::new()),
            request_stats_coalescer: RequestStatsCoalescer::default(),
            reconciliation_maintenance_hint: Arc::new(
                UpstreamReconciliationMaintenanceHint::default(),
            ),
            admin_heavy_read_semaphore: Semaphore::new(ADMIN_HEAVY_READ_CONCURRENCY),
            #[cfg(test)]
            forced_pending_claim_miss_log_ids: Mutex::new(HashSet::new()),
            #[cfg(debug_assertions)]
            dashboard_overview_read_pause: Arc::new(Mutex::new(None)),
            #[cfg(debug_assertions)]
            admin_privacy_read_pause: Arc::new(Mutex::new(None)),
            forced_quota_subject_lock_loss_subjects: std::sync::Mutex::new(HashSet::new()),
        };
        store.pg_pool = Some(pg_store.pool().clone());
        crate::forward_proxy::ensure_forward_proxy_schema(store.pg()?).await?;
        // The warm-start maintenance carries the one-time backfills: account quota, base
        // entitlements, limit snapshot history and the forced relogin. Running only the
        // lighter variant would leave every upgraded deployment without them.
        store.run_postgres_semantic_maintenance().await?;
        #[cfg(not(test))]
        store.run_warm_schema_semantic_maintenance().await?;
        Ok(store)
    }

    pub(crate) async fn new_with_time(
        database_path: &str,
        backend_time: BackendTime,
    ) -> Result<Self, ProxyError> {
        // The file store is gone: a caller that cannot name a PostgreSQL database is a
        // configuration error. Tests select their database through `TAVILY_TEST_PG_URL`.
        #[cfg(test)]
        if let Some(database_url) = test_postgres_url() {
            return Self::new_postgres_with_time(&database_url, backend_time).await;
        }
        let _ = (database_path, backend_time);
        Err(ProxyError::Other(
            "PostgreSQL is required: set --database-url or DATABASE_URL; the SQLite file store was removed"
                .to_string(),
        ))
    }
 
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn open_for_request_logs_gc(
        database_path: &str,
    ) -> Result<Self, ProxyError> {
        Self::open_for_request_logs_gc_with_time(database_path, BackendTime::system()).await
    }

    pub(crate) async fn open_for_request_logs_gc_with_time(
        database_path: &str,
        backend_time: BackendTime,
    ) -> Result<Self, ProxyError> {
        Self::open_for_request_logs_gc_with_lock(database_path, backend_time, false).await
    }

    pub(crate) async fn open_for_request_statistics_recovery_with_time(
        database_path: &str,
        backend_time: BackendTime,
    ) -> Result<Self, ProxyError> {
        Self::open_for_request_logs_gc_with_lock(database_path, backend_time, true).await
    }

    async fn open_for_request_logs_gc_with_lock(
        database_path: &str,
        backend_time: BackendTime,
        exclusive: bool,
    ) -> Result<Self, ProxyError> {
        #[cfg(test)]
        let _schema_init_guard = Self::acquire_test_schema_init_guard().await;
        let layout = SqliteDatabaseLayout::from_database_path(database_path);
        let _schema_startup_lock = acquire_schema_startup_lock(&layout.core_database_path)?;
        let observability_lock = if exclusive {
            acquire_observability_service_exclusive_lock(&layout.core_database_path)?
        } else {
            acquire_observability_service_shared_lock(&layout.core_database_path)?
        };
        let operation_name = if exclusive {
            "request-statistics-recovery"
        } else {
            "request-logs-gc"
        };
        let gc_context =
            sqlite_runtime_log_context(&layout.core_database_path, operation_name, false, true);
        let pool = instrument_db_operation(
            if exclusive {
                "sqlite request statistics recovery open pool"
            } else {
                "sqlite request logs gc open pool"
            },
            Some(gc_context.as_str()),
            open_sqlite_pool_with_observability(
                &layout.core_database_path,
                layout.observability_database_path.as_deref(),
                true,
                false,
            ),
        )
        .await?;
        let observability_database_path = attached_database_path(&pool, "observability").await?;
        let store = Self {
            database_path: layout.core_database_path.clone(),
            observability_database_path,
            _observability_lock: Some(observability_lock),
            pg_pool: None,
            pool: Some(pool),
            backend_time,
            token_binding_cache: RwLock::new(HashMap::new()),
            account_quota_resolution_cache: Arc::new(RwLock::new(HashMap::new())),
            account_quota_resolution_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            account_quota_resolution_transitions: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            account_quota_resolution_user_generations: RwLock::new(HashMap::new()),
            request_logs_catalog_cache: RwLock::new(HashMap::new()),
            request_log_retention_cache: RwLock::new(None),
            request_log_diagnostic_handoff: Mutex::new(RequestLogDiagnosticHandoff::default()),
            user_debug_info_shared_cache: RwLock::new(HashMap::new()),
            request_stats_coalescer: RequestStatsCoalescer::default(),
            reconciliation_maintenance_hint: Arc::new(
                UpstreamReconciliationMaintenanceHint::default(),
            ),
            admin_heavy_read_semaphore: Semaphore::new(ADMIN_HEAVY_READ_CONCURRENCY),
            #[cfg(test)]
            forced_pending_claim_miss_log_ids: Mutex::new(HashSet::new()),
            #[cfg(debug_assertions)]
            dashboard_overview_read_pause: Arc::new(Mutex::new(None)),
            #[cfg(debug_assertions)]
            admin_privacy_read_pause: Arc::new(Mutex::new(None)),
            forced_quota_subject_lock_loss_subjects: std::sync::Mutex::new(HashSet::new()),
        };
        instrument_db_operation(
            if exclusive {
                "sqlite request statistics recovery bootstrap schema"
            } else {
                "sqlite request logs gc bootstrap schema"
            },
            Some(gc_context.as_str()),
            async {
                sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS observability.request_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                api_key_id TEXT,
                auth_token_id TEXT,
                request_user_id TEXT,
                method TEXT NOT NULL,
                path TEXT NOT NULL,
                query TEXT,
                status_code INTEGER,
                tavily_status_code INTEGER,
                error_message TEXT,
                result_status TEXT NOT NULL DEFAULT 'unknown',
                request_kind_key TEXT,
                request_kind_label TEXT,
                request_kind_detail TEXT,
                counts_business_quota INTEGER,
                business_credits INTEGER,
                failure_kind TEXT,
                key_effect_code TEXT NOT NULL DEFAULT 'none',
                key_effect_summary TEXT,
                binding_effect_code TEXT NOT NULL DEFAULT 'none',
                binding_effect_summary TEXT,
                selection_effect_code TEXT NOT NULL DEFAULT 'none',
                selection_effect_summary TEXT,
                gateway_mode TEXT,
                experiment_variant TEXT,
                proxy_session_id TEXT,
                routing_subject_hash TEXT,
                upstream_operation TEXT,
                fallback_reason TEXT,
                request_body BLOB,
                response_body BLOB,
                request_body_bytes INTEGER,
                response_body_bytes INTEGER,
                request_body_sha256 TEXT,
                response_body_sha256 TEXT,
                body_retention_days INTEGER,
                body_retention_profile TEXT,
                body_cleaned_reason TEXT,
                body_cleaned_at INTEGER,
                forwarded_headers TEXT,
                dropped_headers TEXT,
                remote_addr TEXT,
                client_ip TEXT,
                client_ip_source TEXT,
                client_ip_trusted INTEGER NOT NULL DEFAULT 0,
                ip_headers TEXT,
                visibility TEXT NOT NULL DEFAULT 'visible',
                created_at INTEGER NOT NULL
            )
            "#,
                )
                .execute(store.sqlite_pool()?)
                .await?;
                store.ensure_meta_schema().await?;
                store.ensure_users_debug_info_shared_column().await?;
                store.upgrade_request_logs_schema().await?;
                store.ensure_request_logs_gc_support_indexes().await?;
                // Standalone GC must fail closed before it can remove source logs,
                // including when it runs against a legacy single-database layout.
                sqlx::query(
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
                )
                .execute(store.sqlite_pool()?)
                .await?;
                Self::ensure_observability_sidecar_derived_schema_in_pool(store.sqlite_pool()?)
                    .await?;
                Self::ensure_dashboard_rollup_integrity_blocked_ranges_for_gc_in_pool(
                    store.sqlite_pool()?,
                )
                .await?;
                Self::ensure_dashboard_rollup_gc_reaudit_schema_in_pool(store.sqlite_pool()?)
                    .await?;
                Ok(())
            },
        )
        .await?;
        Ok(store)
    }



    async fn backfill_billing_ledger_from_auth_token_logs(&self) -> Result<(), ProxyError> {
        sqlx::query(
            r#"
            INSERT INTO billing_ledger (
                auth_token_log_id,
                token_id,
                billing_subject,
                billing_state,
                business_credits,
                request_user_id,
                api_key_id,
                request_log_id,
                result_status,
                created_at,
                updated_at,
                settled_at,
                error_message
            )
            SELECT
                atl.id,
                atl.token_id,
                atl.billing_subject,
                atl.billing_state,
                atl.business_credits,
                atl.request_user_id,
                atl.api_key_id,
                atl.request_log_id,
                atl.result_status,
                atl.created_at,
                atl.created_at,
                CASE
                    WHEN atl.billing_state = 'charged' THEN atl.created_at
                    ELSE NULL
                END,
                atl.error_message
            FROM auth_token_logs atl
            WHERE atl.billing_state <> 'none'
               OR atl.billing_subject IS NOT NULL
               OR atl.business_credits IS NOT NULL
            ON CONFLICT(auth_token_log_id) DO UPDATE SET
                token_id = excluded.token_id,
                billing_subject = excluded.billing_subject,
                billing_state = excluded.billing_state,
                business_credits = excluded.business_credits,
                request_user_id = excluded.request_user_id,
                api_key_id = excluded.api_key_id,
                request_log_id = excluded.request_log_id,
                result_status = excluded.result_status,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at,
                settled_at = excluded.settled_at,
                error_message = excluded.error_message
            "#,
        )
        .execute(self.sqlite_pool()?)
        .await?;
        Ok(())
    }

    

    pub(crate) async fn try_claim_request_kind_canonical_migration_v1(
        &self,
        now_ts: i64,
    ) -> Result<RequestKindCanonicalMigrationClaim, ProxyError> {
        match read_request_kind_canonical_migration_status(self.sqlite_pool()?).await? {
            Some(RequestKindCanonicalMigrationState::Done(done_at)) => {
                return Ok(RequestKindCanonicalMigrationClaim::AlreadyDone(done_at));
            }
            Some(state)
                if request_kind_canonical_migration_state_blocks_reentry(now_ts, state)
                    .is_some() =>
            {
                return Ok(RequestKindCanonicalMigrationClaim::RunningElsewhere(
                    request_kind_canonical_migration_state_blocks_reentry(now_ts, state)
                        .expect("running state should expose heartbeat"),
                ));
            }
            _ => {}
        }

        let mut conn = match begin_immediate_sqlite_connection(self.sqlite_pool()?).await {
            Ok(conn) => conn,
            Err(err) if is_transient_write_error(&err) => {
                return match read_request_kind_canonical_migration_status(self.sqlite_pool()?).await? {
                    Some(RequestKindCanonicalMigrationState::Done(done_at)) => {
                        Ok(RequestKindCanonicalMigrationClaim::AlreadyDone(done_at))
                    }
                    Some(state)
                        if request_kind_canonical_migration_state_blocks_reentry(now_ts, state)
                            .is_some() =>
                    {
                        Ok(RequestKindCanonicalMigrationClaim::RunningElsewhere(
                            request_kind_canonical_migration_state_blocks_reentry(now_ts, state)
                                .expect("running state should expose heartbeat"),
                        ))
                    }
                    _ => Ok(RequestKindCanonicalMigrationClaim::RetryLater),
                };
            }
            Err(err) => return Err(err),
        };

        let state = read_request_kind_canonical_migration_status_with_connection(&mut conn).await?;
        match state {
            Some(RequestKindCanonicalMigrationState::Done(done_at)) => {
                write_meta_string_with_connection(
                    &mut conn,
                    META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_DONE,
                    &done_at.to_string(),
                )
                .await?;
                write_meta_string_with_connection(
                    &mut conn,
                    META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_STATE,
                    &RequestKindCanonicalMigrationState::Done(done_at).as_meta_value(),
                )
                .await?;
                conn.commit().await?;
                Ok(RequestKindCanonicalMigrationClaim::AlreadyDone(done_at))
            }
            Some(state)
                if request_kind_canonical_migration_state_blocks_reentry(now_ts, state)
                    .is_some() =>
            {
                conn.commit().await?;
                Ok(RequestKindCanonicalMigrationClaim::RunningElsewhere(
                    request_kind_canonical_migration_state_blocks_reentry(now_ts, state)
                        .expect("running state should expose heartbeat"),
                ))
            }
            _ => {
                let upper_bounds = match state {
                    Some(RequestKindCanonicalMigrationState::Running { .. })
                    | Some(RequestKindCanonicalMigrationState::Failed(_)) => {
                        match read_request_kind_canonical_backfill_upper_bounds_with_connection(
                            &mut conn,
                        )
                        .await?
                        {
                            Some(upper_bounds) => upper_bounds,
                            None => {
                                capture_request_kind_canonical_backfill_upper_bounds_with_connection(
                                    &mut conn,
                                )
                                .await?
                            }
                        }
                    }
                    _ => {
                        capture_request_kind_canonical_backfill_upper_bounds_with_connection(
                            &mut conn,
                        )
                        .await?
                    }
                };
                write_request_kind_canonical_backfill_upper_bounds_with_connection(
                    &mut conn,
                    upper_bounds,
                )
                .await?;
                write_meta_string_with_connection(
                    &mut conn,
                    META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_STATE,
                    &current_request_kind_canonical_migration_running_state(now_ts).as_meta_value(),
                )
                .await?;
                delete_meta_key_with_connection(
                    &mut conn,
                    META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_DONE,
                )
                .await?;
                conn.commit().await?;
                Ok(RequestKindCanonicalMigrationClaim::Claimed)
            }
        }
    }

    pub(crate) async fn finish_request_kind_canonical_migration_v1(
        &self,
        state: RequestKindCanonicalMigrationState,
    ) -> Result<(), ProxyError> {
        let mut conn = begin_immediate_sqlite_connection(self.sqlite_pool()?).await?;
        let done_at = read_meta_string_with_connection(
            &mut conn,
            META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_DONE,
        )
        .await?
        .and_then(|value| value.parse::<i64>().ok());

        if let Some(done_at) = done_at {
            let done_state = RequestKindCanonicalMigrationState::Done(done_at);
            write_meta_string_with_connection(
                &mut conn,
                META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_STATE,
                &done_state.as_meta_value(),
            )
            .await?;
            conn.commit().await?;
            return Ok(());
        }
        match state {
            RequestKindCanonicalMigrationState::Done(done_at) => {
                write_meta_string_with_connection(
                    &mut conn,
                    META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_DONE,
                    &done_at.to_string(),
                )
                .await?;
                write_meta_string_with_connection(
                    &mut conn,
                    META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_STATE,
                    &state.as_meta_value(),
                )
                .await?;
            }
            RequestKindCanonicalMigrationState::Running { .. } => {}
            RequestKindCanonicalMigrationState::Failed(_) => {
                write_meta_string_with_connection(
                    &mut conn,
                    META_KEY_REQUEST_KIND_CANONICAL_MIGRATION_V1_STATE,
                    &state.as_meta_value(),
                )
                .await?;
            }
        }

        conn.commit().await?;
        Ok(())
    }

    async fn ensure_users_debug_info_shared_column(&self) -> Result<(), ProxyError> {
        if !self.table_exists("users").await? {
            return Ok(());
        }
        if !self
            .table_column_exists("users", "debug_info_shared")
            .await?
        {
            sqlx::query(
                "ALTER TABLE users ADD COLUMN debug_info_shared INTEGER NOT NULL DEFAULT 0",
            )
            .execute(self.sqlite_pool()?)
            .await?;
        }
        Ok(())
    }

    async fn ensure_meta_schema(&self) -> Result<(), ProxyError> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )
            "#,
        )
        .execute(self.sqlite_pool()?)
        .await?;
        Ok(())
    }

    async fn ensure_request_logs_read_indexes(&self) -> Result<(), ProxyError> {
        for sql in [
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_logs_request_kind_time
               ON request_logs(request_kind_key, created_at DESC, id DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_logs_binding_effect_time
               ON request_logs(binding_effect_code, created_at DESC, id DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_logs_selection_effect_time
               ON request_logs(selection_effect_code, created_at DESC, id DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS observability.idx_request_logs_user_ip_time
               ON request_logs(request_user_id, client_ip, created_at DESC)"#,
        ] {
            sqlx::query(sql).execute(self.sqlite_pool()?).await?;
        }
        Ok(())
    }
}

/// The PostgreSQL server a test run should use, if any. Mirrors
/// [`crate::tavily_proxy::TavilyProxyOptions::from_database_path`] so stores opened directly
/// follow the same selection.
#[cfg(test)]
fn test_postgres_url() -> Option<String> {
    crate::tavily_proxy::test_database_url_override_for_store()
        .map(|url| test_database_url_with_isolation(&url))
        .map(|url| with_test_search_path(&url))
}

/// The schemas are `core` and `observability`, while the suite asserts against bare names such
/// as `request_logs`. Raising them in `search_path` keeps those statements unchanged.
#[cfg(test)]
pub(crate) fn with_test_search_path(url: &str) -> String {
    const OPTION: &str = "options=-csearch_path%3Dcore%2Cobservability%2Cpublic";
    if url.contains("search_path") {
        return url.to_string();
    }
    if url.contains('?') {
        format!("{url}&{OPTION}")
    } else {
        format!("{url}?{OPTION}")
    }
}

/// Per-test database isolation.
///
/// The suite shares one PostgreSQL server and seeds rows freely, so a single database makes the
/// pass/fail count depend on execution order (observed 394/482 vs 374/491 on identical code).
/// `libtest` names the worker thread after the running test, which gives a stable per-test key.
#[cfg(test)]
pub(crate) fn test_database_url_with_isolation(base: &str) -> String {
    let key = std::thread::current()
        .name()
        .map(test_database_key)
        .unwrap_or_else(|| "main".to_string());
    // The process id keeps each `cargo test` run on a fresh database: a test that seeds a
    // primary key would otherwise collide with the rows its previous run left behind.
    with_test_database_name(base, &format!("th_t_{}_{key}", std::process::id()))
}

/// Database names are limited to 63 bytes and test names are long, so the key is a hash.
#[cfg(test)]
fn test_database_key(name: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Replaces the database component of a `postgres://` URL, keeping credentials, host and query.
#[cfg(test)]
fn with_test_database_name(url: &str, database: &str) -> String {
    match url.rsplit_once('/') {
        Some((prefix, tail)) => {
            let suffix = match tail.find('?') {
                Some(index) => &tail[index..],
                None => "",
            };
            format!("{prefix}/{database}{suffix}")
        }
        None => url.to_string(),
    }
}

/// Creates the per-test database by cloning `th_test_template`, so each test starts from the
/// migrated-but-empty schema without paying for a migration run.
#[cfg(test)]
pub(crate) async fn ensure_test_database(database_url: &str) {
    use sqlx::postgres::PgPoolOptions;

    const TEMPLATE: &str = "th_test_template";

    let Some(base) = std::env::var("TAVILY_TEST_PG_URL").ok() else {
        return;
    };
    let database = database_url
        .rsplit_once('/')
        .map(|(_, tail)| tail.split('?').next().unwrap_or(tail).to_string())
        .unwrap_or_default();
    if database.is_empty() {
        return;
    }

    let Ok(admin) = PgPoolOptions::new()
        .max_connections(1)
        .connect(&base)
        .await
    else {
        return;
    };

    // The template carries the migrated schema with no rows. Build it once per server.
    let template_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)",
    )
    .bind(TEMPLATE)
    .fetch_one(&admin)
    .await
    .unwrap_or(false);
    if !template_exists {
        let _ = sqlx::query(&format!("CREATE DATABASE \"{TEMPLATE}\""))
            .execute(&admin)
            .await;
        if let Ok(pool) = PgPoolOptions::new()
            .max_connections(1)
            .connect(&with_test_database_name(&base, TEMPLATE))
            .await
        {
            let _ = crate::store::pg::PgStore::run_migrations(&pool).await;
            pool.close().await;
        }
    }

    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)",
    )
    .bind(&database)
    .fetch_one(&admin)
    .await
    .unwrap_or(false);
    if !exists {
        let _ = sqlx::query(&format!(
            "CREATE DATABASE \"{database}\" TEMPLATE \"{TEMPLATE}\""
        ))
        .execute(&admin)
        .await;
    }
    admin.close().await;
}
