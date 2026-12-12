//! High-churn table storage governance contracts.
//!
//! `0016_log_table_bloat_governance.sql` drops keys that only duplicate or prefix another key
//! and pins the autovacuum cost model on the tables that carry the production bloat. These
//! tests read the catalog after the embedded migrations ran, so a migration that silently
//! fails to apply (wrong schema, misspelled option, an IF EXISTS that hides a typo) is caught.
//!
//! Set `TAVILY_TEST_PG_URL` to the test database provided by the execution environment. When
//! it is unset — or blank — each test prints one skip line and passes. Do not start a
//! PostgreSQL server on the host for these tests.

const EXPECTED_SCALE_FACTOR: f64 = 0.02;
const EXPECTED_VACUUM_THRESHOLD: i64 = 5000;

const GOVERNED_TABLES: &[&str] = &[
    "core.auth_token_logs",
    "observability.request_logs",
    "core.forward_proxy_attempts",
    "core.account_usage_rollup_buckets",
    "core.scheduled_jobs",
];

/// Indexes 0016 retires. The effect-code keys on both log tables stay: they are the only keys
/// that carry the effect column next to the time ordering the admin log pages filter and sort by.
const DROPPED_INDEXES: &[&str] = &[
    "idx_account_usage_rollup_lookup",
    "idx_forward_proxy_attempts_proxy_time",
];

async fn governed_pool() -> Option<sqlx::PgPool> {
    let database_url = crate::tests::support::pg_test_database_url()?;
    crate::tests::support::apply_pg_test_migrations(&database_url).await;
    Some(
        sqlx::PgPool::connect(&database_url)
            .await
            .unwrap_or_else(|err| panic!("connect postgres: {err}")),
    )
}

#[tokio::test]
async fn bloat_governance_removes_duplicate_high_churn_indexes() {
    let Some(pool) = governed_pool().await else {
        return;
    };
    let present: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname IN ('core', 'observability')
            AND c.relkind = 'i'
            AND c.relname::text = ANY($1::text[])
          ORDER BY c.relname::text",
    )
    .bind(DROPPED_INDEXES)
    .fetch_all(&pool)
    .await
    .expect("read index catalog");
    pool.close().await;

    assert!(
        present.is_empty(),
        "governance drops these high-churn indexes, catalog still has: {present:?}"
    );
}

#[tokio::test]
async fn bloat_governance_pins_autovacuum_reloptions() {
    let Some(pool) = governed_pool().await else {
        return;
    };
    let rows: Vec<(String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT c.oid::regclass::text, c.reloptions
           FROM pg_class c
          WHERE c.oid IN (SELECT to_regclass(t) FROM unnest($1::text[]) AS t)",
    )
    .bind(GOVERNED_TABLES)
    .fetch_all(&pool)
    .await
    .expect("read table reloptions");
    pool.close().await;

    assert_eq!(
        rows.len(),
        GOVERNED_TABLES.len(),
        "every governed table must exist: {rows:?}"
    );
    for (table, options) in rows {
        let options = options.unwrap_or_default();
        let scale_factor = options
            .iter()
            .find_map(|option| option.strip_prefix("autovacuum_vacuum_scale_factor="))
            .and_then(|value| value.parse::<f64>().ok());
        let vacuum_threshold = options
            .iter()
            .find_map(|option| option.strip_prefix("autovacuum_vacuum_threshold="))
            .and_then(|value| value.parse::<i64>().ok());
        assert_eq!(
            scale_factor,
            Some(EXPECTED_SCALE_FACTOR),
            "{table} autovacuum_vacuum_scale_factor must be {EXPECTED_SCALE_FACTOR}: {options:?}"
        );
        assert_eq!(
            vacuum_threshold,
            Some(EXPECTED_VACUUM_THRESHOLD),
            "{table} autovacuum_vacuum_threshold must be {EXPECTED_VACUUM_THRESHOLD}: {options:?}"
        );
    }
}
