use crate::store::*;
use crate::tavily_proxy::*;
use crate::*;

use axum::{
    Json, Router,
    http::StatusCode,
    routing::{any, post},
};
use nanoid::nanoid;
use sqlx::Connection;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::TcpListener;

pub(super) fn env_lock() -> Arc<tokio::sync::Mutex<()>> {
    static LOCK: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();
    LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Environment gate for tests that need a real PostgreSQL server. Same variable and skip
/// idiom as the `pg_write_paths` cross-backend harness: unset (or blank) prints one skip line
/// and passes, so PostgreSQL-less local runs stay green.
pub(crate) const PG_TEST_URL_ENV: &str = "TAVILY_TEST_PG_URL";

pub(crate) fn pg_test_database_url() -> Option<String> {
    match std::env::var(PG_TEST_URL_ENV) {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => {
            println!("postgresql test: skipped ({PG_TEST_URL_ENV} unset)");
            None
        }
    }
}

/// Production applies the embedded migrations during the PostgreSQL startup gate. A test that
/// opens a pool directly runs them once per database before any statement executes.
pub(crate) async fn apply_pg_test_migrations(url: &str) {
    let pool = sqlx::PgPool::connect(url)
        .await
        .unwrap_or_else(|err| panic!("connect postgres for migrations: {err}"));
    crate::store::pg::PgStore::run_migrations(&pool)
        .await
        .unwrap_or_else(|err| panic!("apply postgres migrations: {err}"));
    pool.close().await;
}

/// `None` when no test database is configured, so the caller can return early.
pub(crate) async fn open_pg_test_pool() -> Option<sqlx::PgPool> {
    let url = pg_test_database_url()?;
    apply_pg_test_migrations(&url).await;
    Some(
        sqlx::PgPool::connect(&url)
            .await
            .unwrap_or_else(|err| panic!("connect postgres: {err}")),
    )
}

/// Opens a throwaway SQLite-file store with PostgreSQL attached through the same
/// `attach_postgres` path production uses. The SQLite file only carries the tables that are
/// still SQLite-only; every converted module reads and writes PostgreSQL.
///
/// Call it twice with the same `database_url` to model a restart: a fresh SQLite file plus
/// the same database reloads the persisted PostgreSQL state.
pub(crate) async fn open_pg_test_proxy_at(prefix: &str, database_url: &str) -> TavilyProxy {
    let database_path = temp_db_path(prefix).to_string_lossy().to_string();
    let options = TavilyProxyOptions {
        database_url: Some(database_url.to_string()),
        ..TavilyProxyOptions::from_database_path(&database_path)
    };
    TavilyProxy::with_options(
        // An empty key set keeps `sync_keys` from soft-deleting rows other tests own in a
        // shared PostgreSQL database; every test seeds only the keys it needs.
        Vec::<String>::new(),
        DEFAULT_UPSTREAM,
        &database_path,
        options,
    )
    .await
    .unwrap_or_else(|err| panic!("open {prefix} store: {err}"))
}

/// Migrates once, then opens the store: the single-call form for tests that restart nothing.
pub(crate) async fn open_migrated_pg_test_proxy(prefix: &str) -> Option<TavilyProxy> {
    let url = pg_test_database_url()?;
    apply_pg_test_migrations(&url).await;
    Some(open_pg_test_proxy_at(prefix, &url).await)
}

/// Serialises tests that rewrite the process-wide `core.forward_proxy_runtime` table. The
/// runtime snapshot persist prunes every row it does not name, so two such tests sharing one
/// database would delete each other's fixtures.
///
/// The lock is a PostgreSQL session advisory lock on a dedicated connection rather than a
/// process mutex: the same table is written from `crate::forward_proxy::tests`, which cannot
/// reach this module. `forward_proxy/tests.rs` opens the same key through
/// `hold_forward_proxy_runtime_lock`; change both together. Closing the connection (or
/// dropping the test) releases the lock server-side.
pub(crate) const FORWARD_PROXY_RUNTIME_ADVISORY_LOCK_KEY: i64 = 918_273_646;

pub(crate) async fn hold_forward_proxy_runtime_lock(url: &str) -> sqlx::PgConnection {
    use sqlx::Connection as _;
    let mut connection = sqlx::PgConnection::connect(url)
        .await
        .unwrap_or_else(|err| panic!("connect postgres for runtime lock: {err}"));
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(FORWARD_PROXY_RUNTIME_ADVISORY_LOCK_KEY)
        .execute(&mut connection)
        .await
        .unwrap_or_else(|err| panic!("acquire forward-proxy runtime advisory lock: {err}"));
    connection
}

/// Same advisory lock, taken on a connection borrowed from an existing pool. Hold the
/// returned connection for the whole test; releasing it back to the pool drops the lock.
pub(crate) async fn hold_forward_proxy_runtime_lock_on_pool(
    pool: &sqlx::PgPool,
) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    let mut connection = pool
        .acquire()
        .await
        .expect("acquire connection for the runtime advisory lock");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(FORWARD_PROXY_RUNTIME_ADVISORY_LOCK_KEY)
        .execute(&mut *connection)
        .await
        .expect("acquire forward-proxy runtime advisory lock");
    connection
}

/// One call that gates on the test database, migrates it, takes the shared runtime lock and
/// opens the store. Returns `None` when no test database is configured (the test skips).
///
/// Drop the returned connection at the end of the test; closing it releases the lock.
pub(crate) async fn open_pg_runtime_test(
    prefix: &str,
) -> Option<(TavilyProxy, String, sqlx::PgConnection)> {
    let url = pg_test_database_url()?;
    apply_pg_test_migrations(&url).await;
    let lock = hold_forward_proxy_runtime_lock(&url).await;
    let proxy = open_pg_test_proxy_at(prefix, &url).await;
    Some((proxy, url, lock))
}

/// A port that was free a moment ago and is closed again: connecting fails promptly.
pub(crate) fn closed_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback probe port");
    let port = listener.local_addr().expect("loopback probe addr").port();
    drop(listener);
    port
}

/// Loopback proxy URL on a closed port. The probe fails, and the random port keeps the
/// `core.forward_proxy_runtime` row private to one test on a shared database.
pub(crate) fn closed_loopback_proxy_url() -> String {
    format!("http://127.0.0.1:{}", closed_loopback_port())
}

/// Proxy URL whose host never resolves, with a random port for the same row privacy.
pub(crate) fn unresolvable_proxy_url() -> String {
    format!("http://proxy.invalid:{}", closed_loopback_port())
}

pub(super) fn dead_request_kind_migration_owner_pid() -> u32 {
    for candidate in [999_999_u32, 888_888, 777_777, 666_666] {
        if !request_kind_canonical_migration_owner_pid_is_live(candidate) {
            return candidate;
        }
    }
    panic!("unable to find a dead pid candidate for request-kind migration tests");
}

pub(super) async fn spawn_api_key_geo_mock_server() -> SocketAddr {
    let app = Router::new().route(
        "/geo",
        post(|Json(ips): Json<Vec<String>>| async move {
            let entries = ips
                .into_iter()
                .map(|ip| match ip.as_str() {
                    "18.183.246.69" => serde_json::json!({
                        "ip": ip,
                        "country": "JP",
                        "city": "Tokyo",
                        "subdivision": "13"
                    }),
                    "1.1.1.1" => serde_json::json!({
                        "ip": ip,
                        "country": "HK",
                        "city": null,
                        "subdivision": null
                    }),
                    "1.0.0.1" => serde_json::json!({
                        "ip": ip,
                        "country": "HK",
                        "city": null,
                        "subdivision": null
                    }),
                    "8.8.8.8" => serde_json::json!({
                        "ip": ip,
                        "country": "US",
                        "city": null,
                        "subdivision": null
                    }),
                    _ => serde_json::json!({
                        "ip": ip,
                        "country": null,
                        "city": null,
                        "subdivision": null
                    }),
                })
                .collect::<Vec<_>>();
            Json(entries)
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    addr
}

pub(super) async fn spawn_fake_forward_proxy_with_body(body: String) -> SocketAddr {
    let app = Router::new().fallback(any(move || {
        let body = body.clone();
        async move { (StatusCode::OK, body) }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    addr
}

pub(super) fn temp_db_path(prefix: &str) -> PathBuf {
    static CLEANUP_ONCE: OnceLock<()> = OnceLock::new();
    CLEANUP_ONCE.get_or_init(cleanup_stale_test_db_dirs);
    let dir = std::env::temp_dir().join(format!(
        "tavily-hikari-libtestdb-{}-{}",
        std::process::id(),
        nanoid!(8)
    ));
    std::fs::create_dir_all(&dir).expect("create lib test temp dir");
    dir.join(format!("{prefix}.db"))
}

/// SQLite pool of a store under test. Tests that exercise the SQLite dialect hold a real
/// pool, so an absent one is a broken fixture rather than a condition to handle.
pub(super) fn test_pg_pool(store: &KeyStore) -> &sqlx::PgPool {
    store.pg().expect("pg pool")
}

fn cleanup_stale_test_db_dirs() {
    let tmp_dir = std::env::temp_dir();
    let Ok(entries) = std::fs::read_dir(&tmp_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(pid_part) = name
            .strip_prefix("tavily-hikari-libtestdb-")
            .and_then(|suffix| suffix.split('-').next())
        else {
            continue;
        };
        let Ok(pid) = pid_part.parse::<u32>() else {
            continue;
        };
        let is_live = unsafe { libc::kill(pid as i32, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if pid == std::process::id() || is_live {
            continue;
        }
        let _ = std::fs::remove_dir_all(path);
    }
}

pub(super) fn sqlite_test_layout(database_path: &str) -> SqliteDatabaseLayout {
    SqliteDatabaseLayout::from_database_path(database_path)
}

pub(super) async fn connect_sqlite_test_connection(
    db_str: &str,
    create_if_missing: bool,
    read_only: bool,
    busy_timeout: Duration,
) -> sqlx::SqliteConnection {
    let layout = sqlite_test_layout(db_str);
    let mut options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&layout.core_database_path)
        .create_if_missing(create_if_missing)
        .read_only(read_only)
        .busy_timeout(busy_timeout);
    if !read_only {
        options = options.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    }
    let mut conn = sqlx::SqliteConnection::connect_with(&options)
        .await
        .expect("connect sqlite test connection");
    if let Some(observability_database_path) = layout.observability_database_path {
        let attach_sql = format!(
            "ATTACH DATABASE '{}' AS observability",
            observability_database_path.replace('\'', "''")
        );
        sqlx::query(&attach_sql)
            .execute(&mut conn)
            .await
            .expect("attach observability sidecar");
    }
    conn
}

pub(super) async fn insert_summary_window_bucket(
    proxy: &TavilyProxy,
    key_id: &str,
    bucket_start: i64,
    total_requests: i64,
    success_count: i64,
    error_count: i64,
    quota_exhausted_count: i64,
) {
    sqlx::query(
        r#"
        INSERT INTO api_key_usage_buckets (
            api_key_id,
            bucket_start,
            bucket_secs,
            total_requests,
            success_count,
            error_count,
            quota_exhausted_count,
            valuable_success_count,
            valuable_failure_count,
            other_success_count,
            other_failure_count,
            unknown_count,
            updated_at
        ) VALUES ($1, $2, 86400, $3, $4, $5, $6, $7, $8, 0, 0, 0, $9)
        "#,
    )
    .bind(key_id)
    .bind(bucket_start)
    .bind(total_requests)
    .bind(success_count)
    .bind(error_count)
    .bind(quota_exhausted_count)
    .bind(success_count)
    .bind(error_count + quota_exhausted_count)
    .bind(bucket_start + 60)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert summary window bucket");
}

pub(super) async fn insert_dashboard_summary_rollup_day_bucket(
    proxy: &TavilyProxy,
    bucket_start: i64,
    total_requests: i64,
    success_count: i64,
    error_count: i64,
    quota_exhausted_count: i64,
) {
    sqlx::query(
        r#"
        INSERT INTO dashboard_request_rollup_buckets (
            bucket_start,
            bucket_secs,
            total_requests,
            success_count,
            error_count,
            quota_exhausted_count,
            valuable_success_count,
            valuable_failure_count,
            valuable_failure_429_count,
            other_success_count,
            other_failure_count,
            unknown_count,
            mcp_non_billable,
            mcp_billable,
            api_non_billable,
            api_billable,
            local_estimated_credits,
            updated_at
        ) VALUES ($1, 86400, $2, $3, $4, $5, $6, $7, 0, 0, 0, 0, 0, 0, 0, $8, 0, $9)
        "#,
    )
    .bind(bucket_start)
    .bind(total_requests)
    .bind(success_count)
    .bind(error_count)
    .bind(quota_exhausted_count)
    .bind(success_count)
    .bind(error_count + quota_exhausted_count)
    .bind(total_requests)
    .bind(bucket_start + 60)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert dashboard summary rollup day bucket");
}

pub(super) async fn insert_summary_window_logs(
    proxy: &TavilyProxy,
    key_id: &str,
    created_at: i64,
    outcome: &str,
    count: usize,
) {
    insert_summary_window_logs_with_visibility(
        proxy,
        key_id,
        created_at,
        outcome,
        count,
        REQUEST_LOG_VISIBILITY_VISIBLE,
    )
    .await;
}

pub(super) async fn insert_summary_window_logs_with_visibility(
    proxy: &TavilyProxy,
    key_id: &str,
    created_at: i64,
    outcome: &str,
    count: usize,
    visibility: &str,
) {
    for offset in 0..count {
        sqlx::query(
            r#"
            INSERT INTO request_logs (
                api_key_id,
                auth_token_id,
                method,
                path,
                query,
                status_code,
                tavily_status_code,
                error_message,
                result_status,
                request_body,
                response_body,
                forwarded_headers,
                dropped_headers,
                visibility,
                created_at
            ) VALUES ($1, NULL, 'GET', '/api/tavily/search', NULL, 200, 200, NULL, $2, NULL, NULL, '[]', '[]', $3, $4)
            "#,
        )
        .bind(key_id)
        .bind(outcome)
        .bind(visibility)
        .bind(created_at + offset as i64)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("insert summary window log");
    }

    proxy
        .key_store
        .rebuild_dashboard_request_rollup_buckets_window(
            Some(created_at),
            Some(created_at + count as i64),
        )
        .await
        .expect("rebuild dashboard rollup after summary log seed");
}

#[derive(Clone)]
pub(super) struct DashboardHourlyLogSeed<'a> {
    pub(super) created_at: i64,
    pub(super) path: &'a str,
    pub(super) request_kind_key: &'a str,
    pub(super) request_kind_label: &'a str,
    pub(super) result_status: &'a str,
    pub(super) failure_kind: Option<&'a str>,
    pub(super) request_body: Option<&'a [u8]>,
    pub(super) visibility: &'a str,
}

pub(super) async fn insert_dashboard_hourly_log(
    proxy: &TavilyProxy,
    key_id: &str,
    seed: DashboardHourlyLogSeed<'_>,
) {
    let status_code = match seed.result_status {
        OUTCOME_SUCCESS => 200,
        OUTCOME_QUOTA_EXHAUSTED => 429,
        _ => 500,
    };
    let tavily_status_code = if seed.failure_kind == Some(FAILURE_KIND_UPSTREAM_RATE_LIMITED_429)
        || seed.result_status == OUTCOME_QUOTA_EXHAUSTED
    {
        Some(429)
    } else if seed.result_status == OUTCOME_SUCCESS {
        Some(200)
    } else {
        Some(500)
    };

    sqlx::query(
        r#"
        INSERT INTO request_logs (
            api_key_id,
            auth_token_id,
            method,
            path,
            query,
            status_code,
            tavily_status_code,
            error_message,
            result_status,
            request_kind_key,
            request_kind_label,
            request_body,
            response_body,
            forwarded_headers,
            dropped_headers,
            visibility,
            failure_kind,
            created_at
        ) VALUES ($1, NULL, 'POST', $2, NULL, $3, $4, NULL, $5, $6, $7, $8, NULL, '[]', '[]', $9, $10, $11)
        "#,
    )
    .bind(key_id)
    .bind(seed.path)
    .bind(status_code)
    .bind(tavily_status_code)
    .bind(seed.result_status)
    .bind(seed.request_kind_key)
    .bind(seed.request_kind_label)
    .bind(seed.request_body)
    .bind(seed.visibility)
    .bind(seed.failure_kind)
    .bind(seed.created_at)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert dashboard hourly log");

    proxy
        .key_store
        .rebuild_dashboard_request_rollup_buckets_window(
            Some(seed.created_at),
            Some(seed.created_at + 1),
        )
        .await
        .expect("rebuild dashboard rollup after hourly log seed");
}

pub(super) async fn insert_summary_window_charged_logs(
    proxy: &TavilyProxy,
    key_id: &str,
    created_at: i64,
    credits: i64,
    count: usize,
) {
    for offset in 0..count {
        sqlx::query(
            r#"
            INSERT INTO request_logs (
                api_key_id,
                auth_token_id,
                method,
                path,
                query,
                status_code,
                tavily_status_code,
                error_message,
                result_status,
                business_credits,
                request_body,
                response_body,
                forwarded_headers,
                dropped_headers,
                visibility,
                created_at
            ) VALUES ($1, NULL, 'GET', '/api/tavily/search', NULL, 200, 200, NULL, $2, $3, NULL, NULL, '[]', '[]', $4, $5)
            "#,
        )
        .bind(key_id)
        .bind(OUTCOME_SUCCESS)
        .bind(credits)
        .bind(REQUEST_LOG_VISIBILITY_VISIBLE)
        .bind(created_at + offset as i64)
        .execute(proxy.key_store.pg().expect("pg pool"))
        .await
        .expect("insert summary window charged log");
    }

    proxy
        .key_store
        .rebuild_dashboard_request_rollup_buckets_window(
            Some(created_at),
            Some(created_at + count as i64),
        )
        .await
        .expect("rebuild dashboard rollup after charged log seed");
}

pub(super) async fn insert_summary_window_maintenance_record(
    proxy: &TavilyProxy,
    key_id: &str,
    created_at: i64,
    source: &str,
    operation_code: &str,
    reason_code: Option<&str>,
) {
    let reason_summary = reason_code.map(|code| format!("{code} summary"));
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
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, NULL, NULL, NULL, NULL, NULL, 'active', 'exhausted', 0, 0, $8)
        "#,
    )
    .bind(format!("summary-window-maint-{}", nanoid!(8)))
    .bind(key_id)
    .bind(source)
    .bind(operation_code)
    .bind(format!("{operation_code} summary"))
    .bind(reason_code)
    .bind(reason_summary)
    .bind(created_at)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert summary window maintenance record");
}

pub(super) async fn insert_auth_token_metric_log(
    proxy: &TavilyProxy,
    token_id: &str,
    created_at: i64,
    result_status: &str,
) {
    sqlx::query(
        r#"
        INSERT INTO auth_token_logs (
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            result_status,
            error_message,
            created_at,
            counts_business_quota
        ) VALUES ($1, 'POST', '/api/tavily/search', NULL, 200, 200, $2, NULL, $3, 1)
        "#,
    )
    .bind(token_id)
    .bind(result_status)
    .bind(created_at)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert auth token metric log");
}

/// PostgreSQL stand-in for SQLite's single-writer lock. Tests that gate work on "a writer holds
/// the database" take a session advisory lock, which blocks the same way for their purposes.
const TEST_WRITER_LOCK_KEY: i64 = 0x5448_0001;

/// Handle returned by [`begin_held_sqlite_write_lock_for_test`].
pub(super) struct HeldWriterTransaction<'a> {
    tx: Option<sqlx::Transaction<'a, sqlx::Postgres>>,
}

impl std::ops::Deref for HeldWriterTransaction<'_> {
    type Target = sqlx::PgConnection;

    fn deref(&self) -> &Self::Target {
        self.tx.as_ref().expect("writer transaction")
    }
}

impl std::ops::DerefMut for HeldWriterTransaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut *self.tx.as_mut().expect("writer transaction")
    }
}

impl HeldWriterTransaction<'_> {
    pub(super) async fn commit(mut self) -> Result<(), sqlx::Error> {
        match self.tx.take() {
            Some(tx) => tx.commit().await,
            None => Ok(()),
        }
    }

    pub(super) async fn rollback(mut self) -> Result<(), sqlx::Error> {
        match self.tx.take() {
            Some(tx) => tx.rollback().await,
            None => Ok(()),
        }
    }
}

pub(super) async fn hold_sqlite_write_lock_for_test(
    pool: &sqlx::PgPool,
) -> tokio::task::JoinHandle<()> {
    hold_sqlite_write_lock_for_test_for(pool, Duration::from_millis(120)).await
}

pub(super) async fn begin_held_sqlite_write_lock_for_test<'a>(
    pool: &'a sqlx::PgPool,
) -> HeldWriterTransaction<'a> {
    let mut tx = pool.begin().await.expect("begin writer transaction");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(TEST_WRITER_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .expect("take writer lock");
    HeldWriterTransaction { tx: Some(tx) }
}

pub(super) async fn hold_sqlite_write_lock_for_test_for(
    pool: &sqlx::PgPool,
    hold_for: Duration,
) -> tokio::task::JoinHandle<()> {
    hold_sqlite_write_lock_for_test_for_with_release(pool, hold_for, None).await
}

pub(super) async fn hold_sqlite_write_lock_for_test_for_with_release(
    pool: &sqlx::PgPool,
    hold_for: Duration,
    release: Option<crate::ManualBackendTime>,
) -> tokio::task::JoinHandle<()> {
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut conn = pool.acquire().await.expect("acquire writer connection");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(TEST_WRITER_LOCK_KEY)
            .execute(&mut *conn)
            .await
            .expect("take writer lock");
        if let Some(release) = release {
            release.advance(hold_for).await;
        } else {
            tokio::time::sleep(hold_for).await;
        }
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(TEST_WRITER_LOCK_KEY)
            .execute(&mut *conn)
            .await
            .expect("release writer lock");
    })
}

pub(super) async fn seal_request_log_day_for_gc(pool: &sqlx::PgPool, created_at: i64) {
    let empty_seal = serde_json::to_string(&DashboardRequestRollupCounts::default())
        .expect("serialize empty day seal");
    let day_start = local_day_bucket_start_utc_ts(created_at);
    let day_end = next_local_day_start_utc_ts(day_start);
    let source_fence: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(id), 0) FROM request_logs WHERE visibility = 'visible' AND created_at >= $1 AND created_at < $2",
    )
    .bind(day_start)
    .bind(day_end)
    .fetch_one(pool)
    .await
    .expect("read request-log source fence for GC seal");
    let source_version: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(revision), 0)::BIGINT FROM dashboard_rollup_source_revisions WHERE bucket_start >= $1 AND bucket_start < $2",
    )
    .bind(day_start)
    .bind(day_end)
    .fetch_one(pool)
    .await
    .expect("read request-log source version for GC seal");
    sqlx::query(
        r#"
        INSERT INTO dashboard_rollup_daily_seals (
            bucket_start, counts_json, verified_at, source_fence, source_version, durable_source_version
        )
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT(bucket_start) DO UPDATE SET
            counts_json = excluded.counts_json,
            verified_at = excluded.verified_at,
            source_fence = excluded.source_fence,
            source_version = excluded.source_version,
            durable_source_version = excluded.durable_source_version
        "#,
    )
    .bind(day_start)
    .bind(empty_seal)
    .bind(created_at)
    .bind(source_fence)
    .bind(source_version)
    .bind(source_version)
    .execute(pool)
    .await
    .expect("seal request-log day for GC");
}

pub(super) async fn seed_request_log_rollup_for_gc(pool: &sqlx::PgPool, bucket_start: i64) {
    sqlx::query(
        r#"
        INSERT INTO observability.request_log_catalog_rollups (
            bucket_start,
            request_kind_key,
            request_kind_label,
            result_bucket,
            key_effect_code,
            binding_effect_code,
            selection_effect_code,
            auth_token_id,
            api_key_id,
            operational_class,
            request_count,
            updated_at
        )
        VALUES ($1, 'search', 'Search', 'success', 'none', 'none', 'none', '', '', 'api', 1, $2)
        "#,
    )
    .bind(bucket_start)
    .bind(chrono::Utc::now().timestamp())
    .execute(pool)
    .await
    .expect("seed request log rollup");
}

pub(super) async fn ensure_quota_subject_lock_schema_for_test(pool: &sqlx::PgPool) {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS quota_subject_locks (
            subject TEXT PRIMARY KEY,
            owner TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        )
        "#,
    )
    .execute(pool)
    .await
    .expect("create quota_subject_locks table");
    sqlx::query(
        r#"CREATE INDEX IF NOT EXISTS idx_quota_subject_locks_expires_at
           ON quota_subject_locks(expires_at)"#,
    )
    .execute(pool)
    .await
    .expect("create quota_subject_locks expires index");
}

pub(super) async fn seed_request_log_for_gc(
    pool: &sqlx::PgPool,
    created_at: i64,
    path: &str,
) -> i64 {
    sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO observability.request_logs (
            api_key_id,
            auth_token_id,
            method,
            path,
            result_status,
            visibility,
            created_at
        )
        VALUES (NULL, NULL, 'POST', $1, 'success', $2, $3)
        RETURNING id
        "#,
    )
    .bind(path)
    .bind("visible")
    .bind(created_at)
    .fetch_one(pool)
    .await
    .expect("seed request log")
}

/// Pool for the PostgreSQL test database selected by `TAVILY_TEST_PG_URL`.
///
/// The argument is kept so the call sites that still name their scratch database keep
/// compiling; the pool always points at the shared PostgreSQL test database.
pub(super) async fn connect_test_pool(_db_str: &str) -> sqlx::PgPool {
    let url = std::env::var("TAVILY_TEST_PG_URL")
        .expect("TAVILY_TEST_PG_URL must name the test database");
    sqlx::PgPool::connect(&url)
        .await
        .expect("connect the PostgreSQL test database")
}
