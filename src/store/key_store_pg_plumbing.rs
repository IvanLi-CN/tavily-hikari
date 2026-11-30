/// PostgreSQL plumbing shared by the storage modules that have already been ported.
///
/// The pool lives on [`KeyStore`] itself; keeping the accessors here holds the module hub
/// within its line budget while the port is in progress.
impl KeyStore {
    /// SQLite pool for the storage modules that still serve the SQLite dialect.
    ///
    /// Absent when the process runs without a SQLite database. Callers that serve only the
    /// SQLite dialect rely on that, so reaching this accessor on a PostgreSQL-only process is
    /// a programming error rather than a user-facing condition.
    pub(crate) fn sqlite_pool(&self) -> Result<&SqlitePool, ProxyError> {
        self.pool.as_ref().ok_or_else(|| {
            ProxyError::Other("sqlite store is not configured for this process".to_string())
        })
    }

    /// SQLite runtime that owns admission, workload metrics, and the shared pool for the
    /// storage modules that still serve the SQLite dialect.
    pub(crate) fn sqlite_runtime(&self) -> Result<&SqliteRuntime, ProxyError> {
        self.sqlite_runtime.as_ref().ok_or_else(|| {
            ProxyError::Other("sqlite runtime is not configured for this process".to_string())
        })
    }

    /// Runtime for admission guards whose error type is the SQLite defer reason rather than
    /// [`ProxyError`]. Absent SQLite means there is no SQLite work to admit, so the guard
    /// defers instead of propagating a configuration error.
    pub(crate) fn sqlite_runtime_or_defer(
        &self,
    ) -> Result<&SqliteRuntime, SqliteAdmissionDeferReason> {
        self.sqlite_runtime
            .as_ref()
            .ok_or(SqliteAdmissionDeferReason::Other)
    }

    /// Admission for a maintenance slice on the active backend.
    ///
    /// The SQLite runtime implements the fairness the single-file writer needs. A
    /// PostgreSQL-only process has that runtime absent, and its concurrent writers do not
    /// contend for one `BEGIN IMMEDIATE` lock, so the slice is admitted without a permit
    /// hold. Deferring here would disable the maintenance path outright.
    pub(crate) fn admit_maintenance_bulk_for_backend(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        match self.sqlite_runtime.as_ref() {
            Some(runtime) => runtime.try_admit_maintenance_bulk(operation),
            None => Ok(SqliteMaintenanceBulkPermit::postgres_unrestricted()),
        }
    }

    /// Bounded recovery admission for a maintenance slice.
    ///
    /// Same rationale as [`Self::admit_maintenance_bulk_for_backend`]: without the SQLite
    /// runtime there is no recovery reserve to probe, so recovery proceeds.
    pub(crate) fn admit_bounded_recovery_bulk_for_backend(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        match self.sqlite_runtime.as_ref() {
            Some(runtime) => runtime.try_admit_bounded_recovery_bulk(operation),
            None => Ok(SqliteMaintenanceBulkPermit::postgres_unrestricted()),
        }
    }

    /// Exclusive recovery admission for a maintenance slice.
    ///
    /// The exclusive recovery lock is a SQLite writer concern. A PostgreSQL-only process
    /// holds no such lock, so the slice is admitted.
    pub(crate) fn admit_exclusive_recovery_bulk_for_backend(
        &self,
        operation: SqliteOperation,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        match self.sqlite_runtime.as_ref() {
            Some(runtime) => runtime.try_admit_exclusive_recovery_bulk(operation),
            None => Ok(SqliteMaintenanceBulkPermit::postgres_unrestricted()),
        }
    }

    /// PostgreSQL pool for the storage modules that have already been ported from the
    /// SQLite dialect. Absent when the process runs without a PostgreSQL target.
    #[allow(dead_code)] // consumed by the modules converted in this wave
    pub(crate) fn pg(&self) -> Result<&sqlx::PgPool, ProxyError> {
        self.pg_pool.as_ref().ok_or_else(|| {
            ProxyError::Other("postgresql store is not configured for this process".to_string())
        })
    }

    /// Attach a PostgreSQL pool to an existing store. Converted modules use it through
    /// [`KeyStore::pg`]; unconverted modules keep serving from SQLite until the cutover.
    pub(crate) async fn attach_postgres(&mut self, database_url: &str) -> Result<(), ProxyError> {
        let pg_store = crate::store::pg::PgStore::connect(database_url)
            .await
            .map_err(|err| ProxyError::Other(format!("failed to connect to postgresql: {err}")))?;
        self.pg_pool = Some(pg_store.pool().clone());
        // The singleton every forward-proxy reader expects, seeded here because the store's
        // schema bootstrap runs before a PostgreSQL pool exists.
        crate::forward_proxy::ensure_forward_proxy_schema(self.pg()?).await?;
        Ok(())
    }

    /// Opens the repeatable-read snapshot used by converted readers that must build one response
    /// from several statements.
    pub(crate) async fn begin_pg_read_session(&self) -> Result<PgReadSession, ProxyError> {
        PgReadSession::begin(self.pg()?).await
    }

    /// Opens a read-write transaction for converted writers. Row locks replace the SQLite
    /// immediate-transaction write lock where the caller needs claim fencing.
    pub(crate) async fn begin_pg_write(
        &self,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, ProxyError> {
        self.pg()?.begin().await.map_err(ProxyError::Database)
    }
}
