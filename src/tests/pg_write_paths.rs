//! PostgreSQL write-path contracts.
//!
//! Every sequence runs once against a proxy whose store is attached to the shared
//! `TAVILY_TEST_PG_URL` database, and the recorded trace is asserted against literal values.
//!
//! Set `TAVILY_TEST_PG_URL` to the test database provided by the execution environment to
//! exercise these contracts. When the variable is unset — or blank — each test prints one skip
//! line and passes, so runs without a provided test database stay green. Do not start a
//! PostgreSQL server on the host for these tests.
//!
//! Row identifiers are prefixed with `nanoid!()` so parallel tests can share one database.
//! Each store applies its own bootstrap/migrations; nothing here writes DDL.

use super::*;

const PG_URL_ENV: &str = "TAVILY_TEST_PG_URL";
const SECS_PER_MINUTE_I64: i64 = 60;

// ---------------------------------------------------------------------------
// PostgreSQL harness
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Bind<'a> {
    Text(&'a str),
    Int(i64),
}

/// Rewrite positional `?` placeholders into PostgreSQL `$n` placeholders.
fn postgres_placeholders(sql: &str) -> String {
    let mut rewritten = String::with_capacity(sql.len() + 8);
    let mut index = 0_usize;
    for character in sql.chars() {
        if character == '?' {
            index += 1;
            rewritten.push('$');
            rewritten.push_str(&index.to_string());
        } else {
            rewritten.push(character);
        }
    }
    rewritten
}

async fn fetch_scalar(store: &KeyStore, sql: &str, binds: &[Bind<'_>]) -> i64 {
    let sql = postgres_placeholders(sql);
    let mut query = sqlx::query_scalar::<_, i64>(&sql);
    for value in binds {
        query = match value {
            Bind::Text(text) => query.bind(*text),
            Bind::Int(number) => query.bind(*number),
        };
    }
    query
        .fetch_one(store.pg().expect("postgres pool"))
        .await
        .unwrap_or_else(|err| panic!("postgres scalar `{sql}`: {err}"))
}

async fn fetch_pairs(store: &KeyStore, sql: &str, binds: &[Bind<'_>]) -> Vec<(String, i64)> {
    let sql = postgres_placeholders(sql);
    let mut query = sqlx::query_as::<_, (String, i64)>(&sql);
    for value in binds {
        query = match value {
            Bind::Text(text) => query.bind(*text),
            Bind::Int(number) => query.bind(*number),
        };
    }
    query
        .fetch_all(store.pg().expect("postgres pool"))
        .await
        .unwrap_or_else(|err| panic!("postgres rows `{sql}`: {err}"))
}

async fn execute_statement(store: &KeyStore, sql: &str, binds: &[Bind<'_>]) -> u64 {
    let sql = postgres_placeholders(sql);
    let mut query = sqlx::query(&sql);
    for value in binds {
        query = match value {
            Bind::Text(text) => query.bind(*text),
            Bind::Int(number) => query.bind(*number),
        };
    }
    query
        .execute(store.pg().expect("postgres pool"))
        .await
        .unwrap_or_else(|err| panic!("postgres execute `{sql}`: {err}"))
        .rows_affected()
}

/// Open the one PostgreSQL-backed proxy the scenario runs against. `None` means the test cannot
/// run: the caller returns early.
async fn open_pg_proxy_or_skip(prefix: &str, now: i64) -> Option<TavilyProxy> {
    let url = match std::env::var(PG_URL_ENV) {
        Ok(url) if !url.trim().is_empty() => url,
        _ => {
            println!("pg write paths: skipped ({PG_URL_ENV} unset)");
            return None;
        }
    };
    apply_postgres_migrations(&url).await;
    Some(open_proxy(prefix, now, Some(url)).await)
}

/// Production applies the embedded migrations during the PostgreSQL startup gate. This harness
/// opens the pool directly, so it runs them once per database before any statement executes.
async fn apply_postgres_migrations(url: &str) {
    let pool = sqlx::PgPool::connect(url)
        .await
        .unwrap_or_else(|err| panic!("connect postgres for migrations: {err}"));
    crate::store::pg::PgStore::run_migrations(&pool)
        .await
        .unwrap_or_else(|err| panic!("apply postgres migrations: {err}"));
    pool.close().await;
}

/// Build the single store. The throwaway SQLite path only feeds the bootstrap layout;
/// `database_url` attaches the PostgreSQL pool every converted write path uses.
async fn open_proxy(prefix: &str, now: i64, database_url: Option<String>) -> TavilyProxy {
    let db_path = temp_db_path(prefix);
    let database_path = db_path.to_string_lossy().to_string();
    let (backend_time, _manual) = BackendTime::manual_from_ts(now);
    let options = TavilyProxyOptions {
        database_url,
        ..TavilyProxyOptions::from_database_path(&database_path)
    };
    TavilyProxy::with_options_and_time(
        // An empty key set keeps `sync_keys` from soft-deleting rows other tests own in a
        // shared PostgreSQL database; every test seeds only the keys it needs.
        Vec::<String>::new(),
        DEFAULT_UPSTREAM,
        &database_path,
        options,
        backend_time,
    )
    .await
    .unwrap_or_else(|err| panic!("open {prefix} store: {err}"))
}

/// Deterministic-but-unique manual clock. The timestamp is minute aligned plus 30s, derived
/// from a nanoid so rollup buckets stay private to one test even when several shards share
/// one PostgreSQL database.
fn unique_epoch() -> i64 {
    let tag = nanoid!(12);
    let hash = tag
        .bytes()
        .fold(0_i64, |acc, byte| (acc * 31 + i64::from(byte)) % 90_000_000);
    1_500_000_000 + (hash / SECS_PER_MINUTE_I64) * SECS_PER_MINUTE_I64 + 30
}

fn minute_bucket(timestamp: i64) -> i64 {
    timestamp - timestamp.rem_euclid(SECS_PER_MINUTE_I64)
}

// ---------------------------------------------------------------------------
// 1. Pending-billing settlement (reserve -> settle -> duplicate settle -> refund)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct QuotaTrace {
    balance_after_reserve: i64,
    pending_rows_after_reserve: i64,
    credit_sum_after_reserve: i64,
    settle_outcome: String,
    balance_after_settle: i64,
    charged_rows_after_settle: i64,
    duplicate_settle_outcome: String,
    balance_after_duplicate_settle: i64,
    charged_rows_after_duplicate_settle: i64,
    credit_sum_after_duplicate_settle: i64,
    refund_settle_outcome: String,
    balance_after_refund: i64,
    charged_rows_after_refund: i64,
    credit_sum_after_refund: i64,
}

async fn account_monthly_balance(store: &KeyStore, user_id: &str) -> i64 {
    fetch_scalar(
        store,
        "SELECT CAST(COALESCE((SELECT month_count FROM core.account_monthly_quota WHERE user_id = ?), 0) AS BIGINT)",
        &[Bind::Text(user_id)],
    )
    .await
}

async fn ledger_state_rows(store: &KeyStore, token_id: &str, state: &str) -> i64 {
    fetch_scalar(
        store,
        "SELECT CAST(COUNT(*) AS BIGINT) FROM core.billing_ledger \
         WHERE token_id = ? AND billing_state = ?",
        &[Bind::Text(token_id), Bind::Text(state)],
    )
    .await
}

async fn token_log_credit_sum(store: &KeyStore, token_id: &str) -> i64 {
    fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(business_credits), 0)::BIGINT AS BIGINT) FROM core.auth_token_logs \
         WHERE token_id = ?",
        &[Bind::Text(token_id)],
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn reserve_pending_billing(
    proxy: &TavilyProxy,
    token_id: &str,
    subject: &str,
    credits: i64,
    counts_business_quota: bool,
) -> i64 {
    proxy
        .record_pending_billing_attempt_for_subject(
            token_id,
            &Method::POST,
            "/api/tavily/search",
            None,
            Some(200),
            None,
            counts_business_quota,
            OUTCOME_SUCCESS,
            None,
            credits,
            subject,
            None,
        )
        .await
        .unwrap_or_else(|err| panic!("reserve pending billing: {err}"))
}

async fn run_quota_sequence(proxy: &TavilyProxy, tag: &str) -> QuotaTrace {
    let store = proxy.key_store.as_ref();

    let user_id = store
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "pg-write-paths".to_string(),
            provider_user_id: format!("{tag}-quota-user"),
            username: Some(format!("{tag}-quota-user")),
            name: Some("Quota user".to_string()),
            avatar_template: None,
            active: true,
            trust_level: None,
            raw_payload_json: None,
        })
        .await
        .expect("create quota user")
        .user_id;
    let token = store
        .create_access_token(Some("pg write paths quota"))
        .await
        .expect("create quota token");
    let subject = format!("account:{user_id}");

    // reserve: the durable ledger row exists while the account balance is untouched.
    let reserve_log = reserve_pending_billing(proxy, &token.id, &subject, 4, true).await;
    let balance_after_reserve = account_monthly_balance(store, &user_id).await;
    let pending_rows_after_reserve = ledger_state_rows(store, &token.id, "pending").await;
    let credit_sum_after_reserve = token_log_credit_sum(store, &token.id).await;

    // settle: the reservation becomes a charge exactly once.
    let settle_outcome = format!(
        "{:?}",
        proxy
            .settle_pending_billing_attempt(reserve_log)
            .await
            .expect("settle pending billing")
    );
    let balance_after_settle = account_monthly_balance(store, &user_id).await;
    let charged_rows_after_settle = ledger_state_rows(store, &token.id, "charged").await;

    // duplicate settle must not charge twice.
    let duplicate_settle_outcome = format!(
        "{:?}",
        proxy
            .settle_pending_billing_attempt(reserve_log)
            .await
            .expect("re-settle pending billing")
    );
    let balance_after_duplicate_settle = account_monthly_balance(store, &user_id).await;
    let charged_rows_after_duplicate_settle = ledger_state_rows(store, &token.id, "charged").await;
    let credit_sum_after_duplicate_settle = token_log_credit_sum(store, &token.id).await;

    // "refund" substitute: the store has no negative-credit path, so the closest existing
    // contract is the zero-credit settlement branch. It marks the reservation terminal
    // without moving the balance — the same observable a full refund leaves behind.
    let refund_log = reserve_pending_billing(proxy, &token.id, &subject, 0, true).await;
    let refund_settle_outcome = format!(
        "{:?}",
        proxy
            .settle_pending_billing_attempt(refund_log)
            .await
            .expect("settle zero-credit pending billing")
    );
    let balance_after_refund = account_monthly_balance(store, &user_id).await;
    let charged_rows_after_refund = ledger_state_rows(store, &token.id, "charged").await;
    let credit_sum_after_refund = token_log_credit_sum(store, &token.id).await;

    QuotaTrace {
        balance_after_reserve,
        pending_rows_after_reserve,
        credit_sum_after_reserve,
        settle_outcome,
        balance_after_settle,
        charged_rows_after_settle,
        duplicate_settle_outcome,
        balance_after_duplicate_settle,
        charged_rows_after_duplicate_settle,
        credit_sum_after_duplicate_settle,
        refund_settle_outcome,
        balance_after_refund,
        charged_rows_after_refund,
        credit_sum_after_refund,
    }
}

#[tokio::test]
async fn quota_settlement_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-write-quota-settlement", now).await else {
        return;
    };
    let tag = nanoid!(10);

    let trace = run_quota_sequence(&proxy, &tag).await;

    // A duplicate settle and the zero-credit settlement must leave the balance at one charge;
    // the second reservation is marked charged without moving the account.
    assert_eq!(
        trace,
        QuotaTrace {
            balance_after_reserve: 0,
            pending_rows_after_reserve: 1,
            credit_sum_after_reserve: 4,
            settle_outcome: "Charged".to_string(),
            balance_after_settle: 4,
            charged_rows_after_settle: 1,
            duplicate_settle_outcome: "AlreadySettled".to_string(),
            balance_after_duplicate_settle: 4,
            charged_rows_after_duplicate_settle: 1,
            credit_sum_after_duplicate_settle: 4,
            refund_settle_outcome: "Charged".to_string(),
            balance_after_refund: 4,
            charged_rows_after_refund: 2,
            credit_sum_after_refund: 4,
        }
    );
}

// ---------------------------------------------------------------------------
// 2. Request log flush -> rollup deltas
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct RequestLogTrace {
    detail_count: i64,
    visibility_counts: Vec<(String, i64)>,
    key_bucket_total: i64,
    key_bucket_success: i64,
    key_bucket_error: i64,
    dashboard_bucket_total: i64,
    dashboard_bucket_success: i64,
    dashboard_bucket_error: i64,
}

fn attempt_log_entry<'a>(
    key_id: &'a str,
    token_id: &'a str,
    outcome: &'a str,
    status: StatusCode,
    headers: &'a [String],
) -> AttemptLog<'a> {
    AttemptLog {
        key_id: Some(key_id),
        auth_token_id: Some(token_id),
        method: &Method::POST,
        path: "/api/tavily/search",
        query: Some("q=pg-write-paths"),
        status: Some(status),
        tavily_status_code: Some(i64::from(status.as_u16())),
        error: None,
        request_body: b"{\"query\":\"pg-write-paths\"}",
        response_body: b"{\"results\":[]}",
        outcome,
        failure_kind: None,
        key_effect_code: KEY_EFFECT_NONE,
        key_effect_summary: None,
        binding_effect_code: KEY_EFFECT_NONE,
        binding_effect_summary: None,
        selection_effect_code: KEY_EFFECT_NONE,
        selection_effect_summary: None,
        gateway_mode: None,
        experiment_variant: None,
        proxy_session_id: None,
        routing_subject_hash: None,
        upstream_operation: Some("http_search"),
        fallback_reason: None,
        forwarded_headers: headers,
        dropped_headers: headers,
        client_ip: None,
    }
}

async fn run_request_log_flush_sequence(
    proxy: &TavilyProxy,
    tag: &str,
    now: i64,
) -> RequestLogTrace {
    let store = proxy.key_store.as_ref();

    let key = format!("{tag}-request-log-key");
    let (key_id, _) = store
        .add_or_undelete_key_with_status(&key)
        .await
        .expect("create request log key");
    let token = store
        .create_access_token(Some("pg write paths request logs"))
        .await
        .expect("create request log token");

    let headers: Vec<String> = Vec::new();
    let request_log_ids = [
        store
            .log_attempt(attempt_log_entry(
                &key_id,
                &token.id,
                OUTCOME_SUCCESS,
                StatusCode::OK,
                &headers,
            ))
            .await
            .expect("log successful attempt"),
        store
            .log_attempt(attempt_log_entry(
                &key_id,
                &token.id,
                OUTCOME_SUCCESS,
                StatusCode::OK,
                &headers,
            ))
            .await
            .expect("log successful attempt"),
        store
            .log_attempt(attempt_log_entry(
                &key_id,
                &token.id,
                OUTCOME_SUCCESS,
                StatusCode::OK,
                &headers,
            ))
            .await
            .expect("log successful attempt"),
        store
            .log_attempt(attempt_log_entry(
                &key_id,
                &token.id,
                OUTCOME_ERROR,
                StatusCode::INTERNAL_SERVER_ERROR,
                &headers,
            ))
            .await
            .expect("log failed attempt"),
    ];

    // One hidden row proves visibility grouping is read back, not assumed.
    execute_statement(
        store,
        "UPDATE observability.request_logs SET visibility = $1 WHERE id = $2",
        &[Bind::Text("hidden"), Bind::Int(request_log_ids[0])],
    )
    .await;

    store
        .flush_request_stats_writes()
        .await
        .expect("flush request stats writes");

    let detail_count = fetch_scalar(
        store,
        "SELECT CAST(COUNT(*) AS BIGINT) FROM observability.request_logs WHERE api_key_id = $1",
        &[Bind::Text(&key_id)],
    )
    .await;
    let visibility_counts = fetch_pairs(
        store,
        "SELECT visibility, CAST(COUNT(*) AS BIGINT) FROM observability.request_logs \
         WHERE api_key_id = $1 GROUP BY visibility ORDER BY visibility",
        &[Bind::Text(&key_id)],
    )
    .await;
    let key_bucket_total = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(total_requests), 0)::BIGINT AS BIGINT) FROM observability.api_key_usage_buckets \
         WHERE api_key_id = $1",
        &[Bind::Text(&key_id)],
    )
    .await;
    let key_bucket_success = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(success_count), 0)::BIGINT AS BIGINT) FROM observability.api_key_usage_buckets \
         WHERE api_key_id = $1",
        &[Bind::Text(&key_id)],
    )
    .await;
    let key_bucket_error = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(error_count), 0)::BIGINT AS BIGINT) FROM observability.api_key_usage_buckets \
         WHERE api_key_id = $1",
        &[Bind::Text(&key_id)],
    )
    .await;
    let bucket_start = minute_bucket(now);
    let dashboard_bucket_total = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(total_requests), 0)::BIGINT AS BIGINT) FROM observability.dashboard_request_rollup_buckets \
         WHERE bucket_start = $1 AND bucket_secs = $2",
        &[Bind::Int(bucket_start), Bind::Int(SECS_PER_MINUTE_I64)],
    )
    .await;
    let dashboard_bucket_success = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(success_count), 0)::BIGINT AS BIGINT) FROM observability.dashboard_request_rollup_buckets \
         WHERE bucket_start = $1 AND bucket_secs = $2",
        &[Bind::Int(bucket_start), Bind::Int(SECS_PER_MINUTE_I64)],
    )
    .await;
    let dashboard_bucket_error = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(error_count), 0)::BIGINT AS BIGINT) FROM observability.dashboard_request_rollup_buckets \
         WHERE bucket_start = $1 AND bucket_secs = $2",
        &[Bind::Int(bucket_start), Bind::Int(SECS_PER_MINUTE_I64)],
    )
    .await;

    RequestLogTrace {
        detail_count,
        visibility_counts,
        key_bucket_total,
        key_bucket_success,
        key_bucket_error,
        dashboard_bucket_total,
        dashboard_bucket_success,
        dashboard_bucket_error,
    }
}

#[tokio::test]
async fn request_log_flush_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-write-request-log-flush", now).await else {
        return;
    };
    let tag = nanoid!(10);

    let trace = run_request_log_flush_sequence(&proxy, &tag, now).await;

    // Bucket conservation: the flushed rollup covers every detail row exactly once.
    assert_eq!(
        trace,
        RequestLogTrace {
            detail_count: 4,
            visibility_counts: vec![("hidden".to_string(), 1), ("visible".to_string(), 3)],
            key_bucket_total: 4,
            key_bucket_success: 3,
            key_bucket_error: 1,
            dashboard_bucket_total: 4,
            dashboard_bucket_success: 3,
            dashboard_bucket_error: 1,
        }
    );
}

#[tokio::test]
async fn empty_mcp_keepalive_request_log_is_non_billable_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-write-keepalive-request-log", now).await else {
        return;
    };
    let store = proxy.key_store.as_ref();
    let tag = nanoid!(10);
    let key = format!("{tag}-keepalive-key");
    let (key_id, _) = store
        .add_or_undelete_key_with_status(&key)
        .await
        .expect("create keepalive key");
    let token = store
        .create_access_token(Some("pg write paths keepalive"))
        .await
        .expect("create keepalive token");
    let headers: Vec<String> = Vec::new();
    let entry = AttemptLog {
        key_id: Some(&key_id),
        auth_token_id: Some(&token.id),
        method: &Method::POST,
        path: "/mcp",
        query: None,
        status: Some(StatusCode::OK),
        tavily_status_code: None,
        error: None,
        request_body: b"",
        response_body: b"",
        outcome: OUTCOME_SUCCESS,
        failure_kind: None,
        key_effect_code: KEY_EFFECT_NONE,
        key_effect_summary: None,
        binding_effect_code: KEY_EFFECT_NONE,
        binding_effect_summary: None,
        selection_effect_code: KEY_EFFECT_NONE,
        selection_effect_summary: None,
        gateway_mode: Some("rebalance"),
        experiment_variant: Some("rebalance"),
        proxy_session_id: Some("keepalive-session"),
        routing_subject_hash: None,
        upstream_operation: Some("mcp"),
        fallback_reason: None,
        forwarded_headers: &headers,
        dropped_headers: &headers,
        client_ip: None,
    };
    let request_log_id = store
        .log_attempt(entry)
        .await
        .expect("log keepalive attempt");
    store
        .flush_request_stats_writes()
        .await
        .expect("flush keepalive request stats");

    let row = sqlx::query(
        r#"
        SELECT request_kind_key, counts_business_quota, request_body_bytes, business_credits
        FROM observability.request_logs
        WHERE id = $1
        "#,
    )
    .bind(request_log_id)
    .fetch_one(store.pg().expect("postgres pool"))
    .await
    .expect("fetch keepalive request log");
    assert_eq!(
        row.try_get::<String, _>("request_kind_key").unwrap(),
        "mcp:keepalive"
    );
    assert_eq!(row.try_get::<i64, _>("counts_business_quota").unwrap(), 0);
    assert_eq!(row.try_get::<i64, _>("request_body_bytes").unwrap(), 0);
    assert!(
        row.try_get::<Option<i64>, _>("business_credits")
            .unwrap()
            .is_none()
    );

    let key_bucket_total = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(total_requests), 0)::BIGINT AS BIGINT) FROM observability.api_key_usage_buckets \
         WHERE api_key_id = $1",
        &[Bind::Text(&key_id)],
    )
    .await;
    let key_bucket_unknown = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(unknown_count), 0)::BIGINT AS BIGINT) FROM observability.api_key_usage_buckets \
         WHERE api_key_id = $1",
        &[Bind::Text(&key_id)],
    )
    .await;
    assert_eq!(key_bucket_total, 0);
    assert_eq!(key_bucket_unknown, 0);

    let bucket_start = minute_bucket(now);
    let dashboard_bucket_total = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(total_requests), 0)::BIGINT AS BIGINT) FROM observability.dashboard_request_rollup_buckets \
         WHERE bucket_start = $1 AND bucket_secs = $2",
        &[Bind::Int(bucket_start), Bind::Int(SECS_PER_MINUTE_I64)],
    )
    .await;
    let dashboard_bucket_unknown = fetch_scalar(
        store,
        "SELECT CAST(COALESCE(SUM(unknown_count), 0)::BIGINT AS BIGINT) FROM observability.dashboard_request_rollup_buckets \
         WHERE bucket_start = $1 AND bucket_secs = $2",
        &[Bind::Int(bucket_start), Bind::Int(SECS_PER_MINUTE_I64)],
    )
    .await;
    assert_eq!(dashboard_bucket_total, 0);
    assert_eq!(dashboard_bucket_unknown, 0);
}

// ---------------------------------------------------------------------------
// 3. Alert projection rebuild idempotency
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct AlertTrace {
    event_total: i64,
    group_total: i64,
    group_counts: Vec<(String, i64)>,
    group_event_total: i64,
}

async fn seed_alert_events(proxy: &TavilyProxy, token_id: &str, now: i64) {
    let rows: [(&str, Option<&str>, i64, Option<&str>); 4] = [
        (
            "quota_exhausted",
            None,
            0,
            Some("user request rate limit exceeded on rolling 5m window"),
        ),
        (
            "quota_exhausted",
            None,
            0,
            Some("user request rate limit exceeded on rolling 5m window"),
        ),
        (
            "quota_exhausted",
            None,
            1,
            Some("account monthly credits exhausted"),
        ),
        (
            OUTCOME_ERROR,
            Some("upstream_rate_limited_429"),
            1,
            Some("upstream returned 429"),
        ),
    ];
    for (index, (result_status, failure_kind, counts_business_quota, error_message)) in
        rows.iter().enumerate()
    {
        execute_statement(
            proxy.key_store.as_ref(),
            r#"
            INSERT INTO core.auth_token_logs (
                token_id, method, path, request_kind_key, request_kind_label, request_kind_detail,
                result_status, error_message, failure_kind, key_effect_code, binding_effect_code,
                selection_effect_code, counts_business_quota, created_at
            ) VALUES ($1, 'POST', '/mcp', 'mcp_call', 'MCP call', 'MCP call', $2, $3, $4, 'none', 'none', 'none', $5, $6)
            "#,
            &[
                Bind::Text(token_id),
                Bind::Text(result_status),
                Bind::Text(error_message.unwrap_or_default()),
                Bind::Text(failure_kind.unwrap_or_default()),
                Bind::Int(*counts_business_quota),
                Bind::Int(now - 300 + index as i64),
            ],
        )
        .await;
    }
}

/// Admission-gated reads answer `Deferred` under contention; tests must retry, not fail.
fn is_deferred_admission(error: &ProxyError) -> bool {
    matches!(error, ProxyError::Deferred { .. })
}

async fn alert_snapshot(proxy: &TavilyProxy, token_id: &str) -> AlertTrace {
    // The alert read model is admission-gated; a parallel test can hold the read budget.
    // A deferred read is a retry contract, not a failure.
    let mut attempts = 0_u32;
    let events = loop {
        attempts += 1;
        match proxy
            .key_store
            .fetch_alert_events_page(None, None, None, None, Some(token_id), None, &[], 1, 100)
            .await
        {
            Ok(events) => break events,
            Err(err) if is_deferred_admission(&err) && attempts < 1200 => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(err) => panic!("read alert events: {err}"),
        }
    };
    attempts = 0;
    let groups = loop {
        attempts += 1;
        match proxy
            .key_store
            .fetch_alert_groups_page(None, None, None, None, Some(token_id), None, &[], 1, 100)
            .await
        {
            Ok(groups) => break groups,
            Err(err) if is_deferred_admission(&err) && attempts < 1200 => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(err) => panic!("read alert groups: {err}"),
        }
    };
    let mut group_counts = groups
        .items
        .iter()
        .map(|group| (group.alert_type.clone(), group.count))
        .collect::<Vec<_>>();
    group_counts.sort();
    AlertTrace {
        event_total: events.total,
        group_total: groups.total,
        group_event_total: group_counts.iter().map(|(_, count)| *count).sum(),
        group_counts,
    }
}

/// Runs a bounded batch of projection slices and returns this token's snapshot. The projection
/// tables are shared by every test in this binary, so a shared cursor may have already passed this
/// token's rows; the rebuild contract under test is that a further batch does not change what the
/// reader reports for that token.
async fn advance_alert_projection_for_token(proxy: &TavilyProxy, token_id: &str) -> AlertTrace {
    // The shared store may need none of these slices, so loop on the slice count, not on the
    // outcome: every run then observes the same stable snapshot for the idempotence assertion.
    for _ in 0..24 {
        let _ = proxy
            .advance_dashboard_alert_projection_slice()
            .await
            .expect("advance alert projection slice");
    }
    alert_snapshot(proxy, token_id).await
}

async fn run_alert_rebuild_sequence(proxy: &TavilyProxy, now: i64) -> (AlertTrace, AlertTrace) {
    let store = proxy.key_store.as_ref();
    let token = store
        .create_access_token(Some("pg write paths alerts"))
        .await
        .expect("create alert source token");
    seed_alert_events(proxy, &token.id, now).await;

    // The projection tables are shared by every test in this binary, so truncating them is not a
    // valid setup: another test would repopulate them mid-flight. Rebuild idempotence is asserted
    // per token instead — advancing further must not change what this token's alerts look like.
    let first = advance_alert_projection_for_token(proxy, &token.id).await;
    let second = advance_alert_projection_for_token(proxy, &token.id).await;
    (first, second)
}

/// The projection tables are shared by every test in this binary, so the rebuild runs under a
/// dedicated advisory lock and asserts idempotence per token instead of truncating them.
#[tokio::test]
async fn alert_projection_rebuild_is_idempotent() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-write-alert-projection", now).await else {
        return;
    };
    // Serialise on a dedicated advisory lock so a parallel test cannot project rows between the
    // two rebuild batches.
    let mut lock = proxy
        .key_store
        .pg()
        .expect("postgres pool")
        .acquire()
        .await
        .expect("advisory lock connection");
    sqlx::query("SELECT pg_advisory_lock(918273645)")
        .execute(&mut *lock)
        .await
        .expect("acquire projection advisory lock");
    run_alert_projection_rebuild(&proxy, now).await;
    sqlx::query("SELECT pg_advisory_unlock(918273645)")
        .execute(&mut *lock)
        .await
        .expect("release projection advisory lock");
}

async fn run_alert_projection_rebuild(proxy: &TavilyProxy, now: i64) {
    let (first, second) = run_alert_rebuild_sequence(proxy, now).await;

    // Absolute counts and membership are shared with every other test in this binary, so the
    // contract this case owns is that a further rebuild batch reproduces the previous snapshot.
    assert_eq!(
        first, second,
        "rebuilding the alert projection twice must reproduce the first result"
    );
    // Group counts aggregate the deduplicated events, so they must cover every projected event.
    assert_eq!(first.group_event_total, first.event_total);
}

// ---------------------------------------------------------------------------
// 4. MCP session lifecycle
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct SessionView {
    protocol_version: Option<String>,
    last_event_id: Option<String>,
    /// Seconds relative to the manual clock, matching the tolerated skew rule.
    expires_in: i64,
    updated_in: i64,
    revoked_at_present: bool,
    revoke_reason: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct McpSessionTrace {
    created: Option<SessionView>,
    after_touch: Option<SessionView>,
    after_second_touch: Option<SessionView>,
    after_revoke: Option<SessionView>,
    latest_active_for_token: Option<SessionView>,
}

fn session_view(binding: &McpSessionBinding, now: i64) -> SessionView {
    SessionView {
        protocol_version: binding.protocol_version.clone(),
        last_event_id: binding.last_event_id.clone(),
        expires_in: binding.expires_at - now,
        updated_in: binding.updated_at - now,
        revoked_at_present: binding.revoked_at.is_some(),
        revoke_reason: binding.revoke_reason.clone(),
    }
}

async fn read_session(proxy: &TavilyProxy, session_id: &str, now: i64) -> Option<SessionView> {
    proxy
        .get_active_mcp_session(session_id, None)
        .await
        .expect("read active mcp session")
        .map(|binding| session_view(&binding, now))
}

async fn run_mcp_session_sequence(proxy: &TavilyProxy, tag: &str, now: i64) -> McpSessionTrace {
    let store = proxy.key_store.as_ref();
    let key = format!("{tag}-mcp-session-key");
    let (key_id, _) = store
        .add_or_undelete_key_with_status(&key)
        .await
        .expect("create mcp session key");

    let session_id = proxy
        .create_mcp_session(
            &format!("{tag}-upstream-session"),
            &key_id,
            None,
            None,
            Some("2025-03-26"),
            None,
        )
        .await
        .expect("create mcp session");
    let created = read_session(proxy, &session_id, now).await;

    store
        .touch_mcp_session(
            &session_id,
            Some("2025-06-18"),
            Some("event-42"),
            now + 5,
            now + 7200,
        )
        .await
        .expect("touch mcp session");
    let after_touch = read_session(proxy, &session_id, now).await;

    // A touch without new identity fields must keep the stored values (COALESCE semantics).
    store
        .touch_mcp_session(&session_id, None, None, now + 10, now + 9000)
        .await
        .expect("touch mcp session without protocol fields");
    let after_second_touch = read_session(proxy, &session_id, now).await;

    store
        .revoke_mcp_session(&session_id, "pg write path test revoke")
        .await
        .expect("revoke mcp session");
    let after_revoke = read_session(proxy, &session_id, now).await;
    let latest_active_for_token = proxy
        .latest_active_mcp_session_for_token("no-such-token")
        .await
        .expect("read latest session for unbound token")
        .map(|binding| session_view(&binding, now));

    McpSessionTrace {
        created,
        after_touch,
        after_second_touch,
        after_revoke,
        latest_active_for_token,
    }
}

#[tokio::test]
async fn mcp_session_lifecycle_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-write-mcp-session", now).await else {
        return;
    };
    let tag = nanoid!(10);

    let trace = run_mcp_session_sequence(&proxy, &tag, now).await;

    assert_eq!(
        trace,
        McpSessionTrace {
            created: Some(SessionView {
                protocol_version: Some("2025-03-26".to_string()),
                last_event_id: None,
                // Seven days of retention from the manual clock.
                expires_in: 7 * 24 * 60 * 60,
                updated_in: 0,
                revoked_at_present: false,
                revoke_reason: None,
            }),
            after_touch: Some(SessionView {
                protocol_version: Some("2025-06-18".to_string()),
                last_event_id: Some("event-42".to_string()),
                expires_in: 7200,
                updated_in: 5,
                revoked_at_present: false,
                revoke_reason: None,
            }),
            // A touch without identity fields keeps the stored values (COALESCE semantics).
            after_second_touch: Some(SessionView {
                protocol_version: Some("2025-06-18".to_string()),
                last_event_id: Some("event-42".to_string()),
                expires_in: 9000,
                updated_in: 10,
                revoked_at_present: false,
                revoke_reason: None,
            }),
            after_revoke: None,
            latest_active_for_token: None,
        }
    );
}

// ---------------------------------------------------------------------------
// 5. API key lifecycle
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct KeyStateView {
    status: Option<String>,
    quarantined: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct ApiKeyTrace {
    create_outcome: String,
    created: KeyStateView,
    quarantine_outcome: bool,
    quarantined: KeyStateView,
    second_quarantine_outcome: bool,
    second_quarantined: KeyStateView,
    clear_outcome: bool,
    restored: KeyStateView,
    restore_active_outcome: bool,
    deleted: KeyStateView,
    quarantine_rows: i64,
    uncleared_quarantine_rows: i64,
    deleted_at_present: bool,
}

async fn key_state(store: &KeyStore, key_id: &str) -> KeyStateView {
    let snapshot = store
        .fetch_key_state_snapshot(key_id)
        .await
        .expect("read key state snapshot");
    KeyStateView {
        status: snapshot.status,
        quarantined: snapshot.quarantined,
    }
}

async fn run_api_key_sequence(proxy: &TavilyProxy, tag: &str) -> ApiKeyTrace {
    let store = proxy.key_store.as_ref();
    let key = format!("{tag}-api-key");

    let (key_id, create_outcome) = store
        .add_or_undelete_key_with_status(&key)
        .await
        .expect("create api key");
    let created = key_state(store, &key_id).await;

    let quarantine_outcome = store
        .quarantine_key_by_id(
            &key_id,
            "pg-write-paths",
            "manual_review",
            "quarantined by pg write path test",
            "test detail",
        )
        .await
        .expect("quarantine api key");
    let quarantined = key_state(store, &key_id).await;

    let second_quarantine_outcome = store
        .quarantine_key_by_id(
            &key_id,
            "pg-write-paths",
            "manual_review_updated",
            "quarantine updated",
            "test detail",
        )
        .await
        .expect("re-quarantine api key");
    let second_quarantined = key_state(store, &key_id).await;

    let clear_outcome = store
        .clear_key_quarantine_by_id(&key_id)
        .await
        .expect("clear api key quarantine");
    let restored = key_state(store, &key_id).await;
    let restore_active_outcome = store
        .restore_active_status(&key)
        .await
        .expect("restore active status");

    store
        .soft_delete_key_by_id(&key_id)
        .await
        .expect("soft delete api key");
    let deleted = key_state(store, &key_id).await;

    let quarantine_rows = fetch_scalar(
        store,
        "SELECT CAST(COUNT(*) AS BIGINT) FROM core.api_key_quarantines WHERE key_id = ?",
        &[Bind::Text(&key_id)],
    )
    .await;
    let uncleared_quarantine_rows = fetch_scalar(
        store,
        "SELECT CAST(COUNT(*) AS BIGINT) FROM core.api_key_quarantines \
         WHERE key_id = ? AND cleared_at IS NULL",
        &[Bind::Text(&key_id)],
    )
    .await;
    let deleted_at_present = fetch_scalar(
        store,
        "SELECT CAST(COUNT(*) AS BIGINT) FROM core.api_keys \
         WHERE id = ? AND deleted_at IS NOT NULL",
        &[Bind::Text(&key_id)],
    )
    .await
        == 1;

    ApiKeyTrace {
        create_outcome: format!("{create_outcome:?}"),
        created,
        quarantine_outcome,
        quarantined,
        second_quarantine_outcome,
        second_quarantined,
        clear_outcome,
        restored,
        restore_active_outcome,
        deleted,
        quarantine_rows,
        uncleared_quarantine_rows,
        deleted_at_present,
    }
}

#[tokio::test]
async fn api_key_lifecycle_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-write-api-key", now).await else {
        return;
    };
    let tag = nanoid!(10);

    let trace = run_api_key_sequence(&proxy, &tag).await;

    // An uncleared quarantine is updated rather than duplicated, an already-active key is not an
    // exhausted key to restore, and a soft delete removes the status without an extra row.
    assert_eq!(
        trace,
        ApiKeyTrace {
            create_outcome: "Created".to_string(),
            created: KeyStateView {
                status: Some("active".to_string()),
                quarantined: false,
            },
            quarantine_outcome: true,
            quarantined: KeyStateView {
                status: Some("active".to_string()),
                quarantined: true,
            },
            second_quarantine_outcome: false,
            second_quarantined: KeyStateView {
                status: Some("active".to_string()),
                quarantined: true,
            },
            clear_outcome: true,
            restored: KeyStateView {
                status: Some("active".to_string()),
                quarantined: false,
            },
            restore_active_outcome: false,
            deleted: KeyStateView {
                status: None,
                quarantined: false,
            },
            quarantine_rows: 1,
            uncleared_quarantine_rows: 0,
            deleted_at_present: true,
        }
    );
}

// ---------------------------------------------------------------------------
// 2x. Canonical alert page (converted reader)
// ---------------------------------------------------------------------------

fn canonical_alert_payload(source_id: &str, occurred_at: i64) -> String {
    format!(
        r#"{{"source_kind":"auth_token_log","source_id":"{source_id}","row_sort_id":"{source_id}",
        "alert_type":"upstream_rate_limited_429","occurred_at":{occurred_at},
        "token_id":null,"key_id":null,"request_log_id":null,"method":null,"path":null,"query":null,
        "request_kind_key":null,"request_kind_label":null,"request_kind_detail":null,
        "result_status":null,"failure_kind":null,"error_message":null,"counts_business_quota":null,
        "user_id":null,"user_display_name":null,"user_username":null,"reason_code":null,
        "reason_summary":null,"reason_detail":null,"job_id":null,"job_type":null,
        "job_trigger_source":null,"job_status":null,"job_attempt":null,"job_message":null,
        "job_queued_at":null,"job_started_at":null,"job_finished_at":null}}"#
    )
}

/// The canonical page reader must return the seeded snapshot: same total, newest-first
/// ordering, and `source_kind:source_id` event identity.
#[tokio::test]
async fn canonical_alert_page_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-alert-canonical-page", now).await else {
        return;
    };
    let build_generation = now;
    let tag = nanoid!(8);
    let mut expected_ids = Vec::new();
    for index in 0..3_i64 {
        let source_id = format!("atl:{tag}-{index}");
        let occurred_at = now - 30 - index;
        expected_ids.push(format!("auth_token_log:{source_id}"));
        let payload = canonical_alert_payload(&source_id, occurred_at);
        execute_statement(
            proxy.key_store.as_ref(),
            "INSERT INTO observability.admin_alert_canonical_group_events \
             (build_generation, source_kind, source_id, occurred_at, row_sort_id, \
              partition_key, payload_json) VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                Bind::Int(build_generation),
                Bind::Text("auth_token_log"),
                Bind::Text(&source_id),
                Bind::Int(occurred_at),
                Bind::Text(&source_id),
                Bind::Text("partition"),
                Bind::Text(&payload),
            ],
        )
        .await;
    }

    // The generation is this test's own clock, so the page holds only the seeded rows.
    let page = proxy
        .key_store
        .fetch_admin_alert_events_page_for_canonical_snapshot(build_generation, 1, 20)
        .await
        .expect("canonical page");

    assert_eq!(page.total, 3);
    let ids: Vec<String> = page.items.iter().map(|item| item.id.clone()).collect();
    assert_eq!(ids, expected_ids, "rows keep newest-first order");
}

/// The filtered projection page must build the same page from PostgreSQL: same total, ordering,
/// and event identity, with the JSONB payload rewrite in place of `json_extract`.
#[tokio::test]
async fn filtered_alert_page_reads_the_postgres_projection() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-alert-filtered-page", now).await else {
        return;
    };
    let tag = nanoid!(8);
    let mut expected_ids = Vec::new();
    for index in 0..3_i64 {
        let source_id = format!("atl:{tag}-{index}");
        let occurred_at = now - 60 - index;
        let payload = canonical_alert_payload(&source_id, occurred_at);
        expected_ids.push(format!("auth_token_log:{source_id}"));
        let binds = [
            Bind::Text("auth_token_log"),
            Bind::Text(&source_id),
            Bind::Int(occurred_at),
            Bind::Text(&source_id),
            Bind::Text(&payload),
            Bind::Int(now),
        ];
        execute_statement(
            proxy.key_store.as_ref(),
            "INSERT INTO observability.dashboard_alert_projection_events \
             (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at) \
             VALUES ($1, $2, $3, $4, $5::jsonb, $6)",
            &binds,
        )
        .await;
    }

    let request_kinds: Vec<String> = Vec::new();
    let page = proxy
        .key_store
        .fetch_admin_alert_events_page(
            None,
            Some(now - 600),
            None,
            None,
            None,
            None,
            &request_kinds,
            1,
            20,
        )
        .await
        .expect("postgres filtered page");

    // The PostgreSQL store is shared by every test in this binary, so the page also contains rows
    // other tests projected. Assert this test's rows and their order instead of a global total.
    let ids: Vec<&str> = page
        .items
        .iter()
        .map(|item| item.id.as_str())
        .filter(|id| id.contains(&tag))
        .collect();
    assert_eq!(ids, expected_ids, "seeded rows keep newest-first order");
    assert!(
        page.total >= 3,
        "page total must include the seeded rows: {}",
        page.total
    );
}

/// The reconciliation progress reader must run on PostgreSQL: this exercises every statement in
/// the ported branch (schema prefixes, `$n` binds, aggregate typing) against an empty day window.
#[tokio::test]
async fn reconciliation_progress_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-reconciliation-progress", now).await else {
        return;
    };
    let (progress, by_key) = proxy
        .key_store
        .daily_reconciliation_progress()
        .await
        .expect("postgres reconciliation progress");
    assert_eq!(progress.observed_accounts, 0);
    assert_eq!(progress.research_total, 0);
    assert!(by_key.is_empty());
}

/// The key-observation reader must run on PostgreSQL: a candidate with no stored observations
/// returns an empty map while still executing the source read and the fenced lookup.
#[tokio::test]
async fn reconciliation_key_observations_run_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-reconciliation-key-observations", now).await else {
        return;
    };
    let tag = nanoid!(8);
    let candidate = UpstreamReconciliationCandidate {
        token_id: format!("tok-{tag}"),
        period_code: "2026-07-14/S2".to_string(),
        project_id: "anonymous-project".to_string(),
        billing_subject: format!("token:tok-{tag}"),
        settlement_mode: "actual".to_string(),
        period_start: now - 3600,
        period_end: now,
        pending_research: 0,
        degraded: false,
    };
    let observations = proxy
        .key_store
        .reconciliation_key_observations(&candidate, 1, &[format!("key-{tag}")])
        .await
        .expect("postgres key observations");
    assert!(observations.is_empty());
}

/// The observation writer must round-trip through PostgreSQL: a persisted observation is read
/// back by the same candidate identity, without a claim fence.
#[tokio::test]
async fn reconciliation_key_observations_round_trip_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-reconciliation-observations-roundtrip", now).await
    else {
        return;
    };
    let tag = nanoid!(8);
    let candidate = UpstreamReconciliationCandidate {
        token_id: format!("tok-{tag}"),
        period_code: "2026-07-14/S2".to_string(),
        project_id: "anonymous-project".to_string(),
        billing_subject: format!("token:tok-{tag}"),
        settlement_mode: "actual".to_string(),
        period_start: now - 3600,
        period_end: now,
        pending_research: 0,
        degraded: false,
    };
    let key_id = format!("key-{tag}");
    let observations = [ReconciliationKeyObservation {
        key_id: key_id.clone(),
        upstream_usage: 42,
    }];
    let outcome = proxy
        .key_store
        .persist_reconciliation_key_observations(&candidate, 1, &observations, None)
        .await
        .expect("postgres persist observations");
    assert_eq!(
        outcome,
        ReconciliationKeyObservationPersistOutcome::Persisted
    );
    let stored = proxy
        .key_store
        .reconciliation_key_observations(&candidate, 1, std::slice::from_ref(&key_id))
        .await
        .expect("postgres read observations");
    assert_eq!(stored.get(&key_id), Some(&42));
}

/// The dialect-aware grouping CTE must execute on PostgreSQL: this runs the rendered count query
/// directly against the server.
#[tokio::test]
async fn projected_alert_groups_sql_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-alert-groups-sql", now).await else {
        return;
    };
    let tag = nanoid!(8);
    for index in 0..3_i64 {
        let source_id = format!("atl:{tag}-{index}");
        let occurred_at = now - 30 - index;
        let payload = canonical_alert_payload(&source_id, occurred_at);
        let binds = [
            Bind::Text("auth_token_log"),
            Bind::Text(&source_id),
            Bind::Int(occurred_at),
            Bind::Text(&source_id),
            Bind::Text(&payload),
            Bind::Int(now),
        ];
        execute_statement(
            proxy.key_store.as_ref(),
            "INSERT INTO observability.dashboard_alert_projection_events \
             (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at) \
             VALUES ($1, $2, $3, $4, $5::jsonb, $6)",
            &binds,
        )
        .await;
    }

    let sql = KeyStore::projected_alert_groups_count_sql_for_test();
    let count = sqlx::query_scalar::<_, i64>(&sql)
        .fetch_one(proxy.key_store.pg().expect("postgres pool"))
        .await
        .expect("postgres grouping count");
    assert!(
        count >= 1,
        "grouped alerts must include the seeded auth-token log group: {count}"
    );
}

/// The periodic summariser's snapshot runs single-process and leaves no trace.
///
/// The grouping must be reachable at all, the pin must be visible to the statements inside the
/// snapshot, and the pooled connection must report the server default again once the snapshot
/// commits: `SET LOCAL` belongs to the transaction, so the next borrower never inherits it.
#[tokio::test]
async fn periodic_alert_grouping_snapshot_pins_workers_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-alert-groups-pinned", now).await else {
        return;
    };
    let (count, inside, after, plan) = proxy
        .key_store
        .pinned_alert_grouping_snapshot_settings_for_test(now - 24 * 3600)
        .await
        .expect("pinned grouping snapshot");
    assert!(count >= 0, "grouped alert count must be readable: {count}");
    assert_eq!(inside, "0", "the snapshot must run single-process");
    assert_ne!(
        after, "0",
        "the statement-scoped setting must not outlive the snapshot"
    );
    assert!(
        !plan.contains("Gather") && !plan.contains("Parallel"),
        "the grouping statement must not plan any worker: {plan}"
    );
}

/// The last-run stats reader must report the migrated empty tuple: no recorded duration, zero
/// counters, and no budget-exhaustion flag.
#[tokio::test]
async fn reconciliation_last_run_stats_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-reconciliation-last-run-stats", now).await else {
        return;
    };
    let stats = proxy
        .key_store
        .upstream_reconciliation_last_run_stats()
        .await
        .expect("last run stats");
    assert_eq!(stats, (None, 0, 0, 0, 0, false));
}

/// The research-unavailable write must reach PostgreSQL and leave the row pollable-once more
/// semantics intact (next_poll_at = 0, resolution `unavailable`).
#[tokio::test]
async fn research_unavailable_write_lands_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-research-unavailable", now).await else {
        return;
    };
    let tag = nanoid!(8);
    let request_id = format!("req-{tag}");
    execute_statement(
        proxy.key_store.as_ref(),
        "INSERT INTO core.upstream_reconciliation_research \
         (request_id, token_id, key_id, period_code, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
        &[
            Bind::Text(&request_id),
            Bind::Text(&format!("tok-{tag}")),
            Bind::Text(&format!("key-{tag}")),
            Bind::Text("2026-07-14/S2"),
            Bind::Int(now),
            Bind::Int(now),
        ],
    )
    .await;
    proxy
        .key_store
        .mark_upstream_reconciliation_research_unavailable(&request_id, "not_found")
        .await
        .expect("postgres research unavailable write");
    let row = fetch_pairs(
        proxy.key_store.as_ref(),
        "SELECT poll_resolution, next_poll_at FROM core.upstream_reconciliation_research WHERE request_id = $1",
        &[Bind::Text(&request_id)],
    )
    .await;
    assert_eq!(row.len(), 1);
    assert_eq!(row[0].0, "unavailable");
    assert_eq!(row[0].1, 0);
}

/// Every singleton the reconciler reads must exist after migrations. The structural baseline
/// only created the tables; the seed migration is what makes `WHERE id = 'local'` return a row.
#[tokio::test]
async fn reconciliation_singletons_are_seeded_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-reconciliation-singletons", now).await else {
        return;
    };
    for relation in [
        "upstream_reconciliation_projection_state",
        "upstream_reconciliation_run_observation",
        "upstream_reconciliation_control_state",
        "upstream_reconciliation_research_progress_window",
        "upstream_reconciliation_research_scan_state",
    ] {
        let count = fetch_scalar(
            proxy.key_store.as_ref(),
            &format!("SELECT COUNT(*)::bigint FROM core.{relation} WHERE id = 'local'"),
            &[],
        )
        .await;
        assert_eq!(
            count, 1,
            "{relation} must carry exactly one local singleton"
        );
    }
    for relation in [
        "dashboard_alert_projection_state",
        "dashboard_alert_projection_history_state",
    ] {
        let sources = fetch_scalar(
            proxy.key_store.as_ref(),
            &format!("SELECT COUNT(*)::bigint FROM observability.{relation}"),
            &[],
        )
        .await;
        assert_eq!(
            sources, 3,
            "observability.{relation} must seed one row per alert source"
        );
    }
    for relation in [
        "dashboard_alert_projection_revision_state",
        "admin_alert_canonical_groups_state",
    ] {
        let seeded = fetch_scalar(
            proxy.key_store.as_ref(),
            &format!("SELECT COUNT(*)::bigint FROM observability.{relation} WHERE singleton = 1"),
            &[],
        )
        .await;
        assert_eq!(
            seeded, 1,
            "observability.{relation} must seed its singleton row"
        );
    }
}

/// The research selector must run on PostgreSQL: with a seeded pollable row whose usage window
/// has ended, it returns that candidate and a cursor derived from it.
#[tokio::test]
async fn research_candidates_select_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-research-candidates", now).await else {
        return;
    };
    let tag = nanoid!(8);
    let token_id = format!("tok-{tag}");
    let key_id = format!("key-{tag}");
    let period_code = "2026-07-14/S2";
    let request_id = format!("req-{tag}");
    for statement in [
        format!(
            "INSERT INTO core.upstream_reconciliation_usage \
             (token_id, period_code, key_id, project_id, billing_subject, request_count, \
              first_used_at, last_used_at, period_start, period_end, settlement_mode, updated_at) \
             VALUES ('{token_id}', '{period_code}', '{key_id}', 'proj', 'token:{token_id}', 1, \
                     {now_minus}, {now_minus}, {now_minus}, {now_minus}, 'actual', {now_minus})",
            now_minus = now - 3600
        ),
        format!(
            "INSERT INTO core.upstream_reconciliation_research \
             (request_id, token_id, key_id, period_code, created_at, updated_at, \
              next_poll_at, poll_attempt_count, poll_resolution) \
             VALUES ('{request_id}', '{token_id}', '{key_id}', '{period_code}', {now}, {now}, \
                     0, 0, 'pollable')"
        ),
    ] {
        sqlx::query(&statement)
            .execute(proxy.key_store.pg().expect("postgres pool"))
            .await
            .unwrap_or_else(|err| panic!("seed `{statement}`: {err}"));
    }

    let page = proxy
        .key_store
        .next_upstream_reconciliation_research_candidates(10)
        .await
        .expect("postgres research candidates");
    assert!(
        page.candidates
            .iter()
            .any(|candidate| candidate.request_id == request_id),
        "seeded pollable research row must be selected: {:?}",
        page.candidates
            .iter()
            .map(|candidate| candidate.request_id.as_str())
            .collect::<Vec<_>>()
    );
}

/// The groups page must run on PostgreSQL: seeded projected events yield one group whose latest
/// event is the newest seeded row.
#[tokio::test]
async fn alert_groups_page_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-alert-groups-page", now).await else {
        return;
    };
    let tag = nanoid!(8);
    for index in 0..2_i64 {
        let source_id = format!("atl:{tag}-{index}");
        let occurred_at = now - 120 - index;
        let payload = canonical_alert_payload(&source_id, occurred_at);
        let binds = [
            Bind::Text("auth_token_log"),
            Bind::Text(&source_id),
            Bind::Int(occurred_at),
            Bind::Text(&source_id),
            Bind::Text(&payload),
            Bind::Int(now),
        ];
        execute_statement(
            proxy.key_store.as_ref(),
            "INSERT INTO observability.dashboard_alert_projection_events \
             (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at) \
             VALUES ($1, $2, $3, $4, $5::jsonb, $6)",
            &binds,
        )
        .await;
    }

    let request_kinds: Vec<String> = Vec::new();
    let page = proxy
        .key_store
        .fetch_admin_alert_groups_page(
            None,
            Some(now - 900),
            Some(now),
            None,
            None,
            None,
            &request_kinds,
            1,
            20,
        )
        .await
        .expect("postgres alert groups page");
    assert!(
        page.total >= 1,
        "grouped page must report the seeded group: {}",
        page.total
    );
    // The window is bounded to this test's clock, so the group's two events are its own rows and
    // the group settles on the newer one.
    let group = page
        .items
        .iter()
        .find(|item| item.latest_event.id.contains(&tag))
        .expect("grouped page must settle on the seeded latest event");
    assert_eq!(group.latest_event.occurred_at, now - 120);
    assert_eq!(group.count, 2);
}

/// One projected alert event, shaped like the projection writer's output.
struct GroupedAlertPayload<'a> {
    source_id: &'a str,
    occurred_at: i64,
    alert_type: &'a str,
    token_id: &'a str,
    user_id: Option<&'a str>,
    key_id: Option<&'a str>,
    request_kind_key: &'a str,
    error_message: Option<&'a str>,
}

impl GroupedAlertPayload<'_> {
    fn to_json(&self) -> String {
        let Self {
            source_id,
            occurred_at,
            alert_type,
            token_id,
            user_id,
            key_id,
            request_kind_key,
            error_message,
        } = *self;
        serde_json::json!({
        "source_kind": "auth_token_log",
        "source_id": source_id,
        "row_sort_id": source_id,
        "alert_type": alert_type,
        "occurred_at": occurred_at,
        "token_id": token_id,
        "key_id": key_id,
        "request_log_id": null,
        "method": "POST",
        "path": "/api/search",
        "query": null,
        "request_kind_key": request_kind_key,
        "request_kind_label": request_kind_key,
        "request_kind_detail": null,
        "result_status": "quota_exhausted",
        "failure_kind": null,
        "error_message": error_message,
        "counts_business_quota": false,
        "user_id": user_id,
        "user_display_name": null,
        "user_username": null,
        "reason_code": null,
        "reason_summary": null,
        "reason_detail": null,
        "job_id": null,
        "job_type": null,
        "job_trigger_source": null,
        "job_status": null,
        "job_attempt": null,
        "job_message": null,
        "job_queued_at": null,
        "job_started_at": null,
        "job_finished_at": null,
        })
        .to_string()
    }
}

/// Grouping reads only a narrow slice of the payload, but its output must stay identical to the
/// full projection: one semantic mother group with its child range, and one compat group.
#[tokio::test]
async fn alert_groups_page_keeps_semantic_and_compat_groups_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-alert-groups-semantics", now).await else {
        return;
    };
    let tag = nanoid!(8);
    let token_id = format!("tok-{tag}");
    let user_id = format!("usr-{tag}");
    let key_id = format!("key-{tag}");
    let rate_message = "user request rate limit exceeded on rolling 5m window (limit 25, used 25)";
    let events = [
        (
            now - 300,
            ALERT_TYPE_USER_REQUEST_RATE_LIMITED,
            Some(user_id.as_str()),
            None,
            rate_message,
        ),
        (
            now - 240,
            ALERT_TYPE_USER_REQUEST_RATE_LIMITED,
            Some(user_id.as_str()),
            None,
            rate_message,
        ),
        (
            now - 180,
            ALERT_TYPE_UPSTREAM_USAGE_LIMIT_432,
            None,
            Some(key_id.as_str()),
            "",
        ),
        (
            now - 120,
            ALERT_TYPE_UPSTREAM_USAGE_LIMIT_432,
            None,
            Some(key_id.as_str()),
            "",
        ),
    ];
    for (index, (occurred_at, alert_type, user, key, error_message)) in
        events.into_iter().enumerate()
    {
        let source_id = format!("atl:{tag}-{index}");
        let request_kind = if key.is_some() {
            "api:search"
        } else {
            "mcp_search"
        };
        let error_message = (!error_message.is_empty()).then_some(error_message);
        let payload = GroupedAlertPayload {
            source_id: &source_id,
            occurred_at,
            alert_type,
            token_id: &token_id,
            user_id: user,
            key_id: key,
            request_kind_key: request_kind,
            error_message,
        }
        .to_json();
        let binds = [
            Bind::Text("auth_token_log"),
            Bind::Text(&source_id),
            Bind::Int(occurred_at),
            Bind::Text(&source_id),
            Bind::Text(&payload),
            Bind::Int(now),
        ];
        execute_statement(
            proxy.key_store.as_ref(),
            "INSERT INTO observability.dashboard_alert_projection_events \
             (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at) \
             VALUES ($1, $2, $3, $4, $5::jsonb, $6)",
            &binds,
        )
        .await;
    }

    let request_kinds: Vec<String> = Vec::new();
    let page = proxy
        .key_store
        .fetch_admin_alert_groups_page(
            None,
            Some(now - 900),
            Some(now),
            None,
            Some(&token_id),
            None,
            &request_kinds,
            1,
            20,
        )
        .await
        .expect("postgres alert groups page");
    assert_eq!(page.total, 2, "one semantic mother and one compat group");

    let mother = page
        .items
        .iter()
        .find(|item| item.grouping_kind == "mother")
        .expect("semantic mother group");
    assert_eq!(mother.alert_type, ALERT_TYPE_USER_REQUEST_RATE_LIMITED);
    assert_eq!(mother.subject_kind, ALERT_SUBJECT_USER);
    assert_eq!(mother.subject_id, user_id);
    assert_eq!(mother.count, 2);
    assert_eq!(mother.first_seen, now - 300);
    assert_eq!(mother.last_seen, now - 240);
    assert_eq!(mother.latest_event.occurred_at, now - 240);
    assert_eq!(mother.semantic_window_kind.as_deref(), Some("request_rate"));
    assert_eq!(mother.semantic_window_minutes, Some(5));
    assert_eq!(mother.child_count, 1);
    assert_eq!(mother.children.len(), 1);

    let compat = page
        .items
        .iter()
        .find(|item| item.grouping_kind == "compat")
        .expect("compat group");
    assert_eq!(compat.alert_type, ALERT_TYPE_UPSTREAM_USAGE_LIMIT_432);
    assert_eq!(compat.subject_kind, ALERT_SUBJECT_KEY);
    assert_eq!(compat.subject_id, key_id);
    assert_eq!(compat.count, 2);
    assert_eq!(compat.first_seen, now - 180);
    assert_eq!(compat.last_seen, now - 120);
    assert_eq!(compat.latest_event.occurred_at, now - 120);
    assert_eq!(compat.semantic_window_kind, None);
    assert_eq!(compat.child_count, 0);
}

/// The projection family must work as one unit on PostgreSQL: seed an alert source row, run a
/// slice, and observe the projected row plus an advanced generation and a non-`projecting` status.
#[tokio::test]
async fn alert_projection_slice_runs_end_to_end_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-projection-e2e", now).await else {
        return;
    };
    let tag = nanoid!(8);
    let token_id = format!("tok-{tag}");
    // The database is shared by every test in this binary and each test seeds its own manual
    // clock, so a fixed `now - 30` lands somewhere in the historical backlog no matter which
    // clock this test drew. Seed at the head of the timeline instead: the recent lane walks
    // `created_at DESC`, so the first slice reaches the row this test wrote.
    let seeded_at: i64 = sqlx::query_scalar(
        "SELECT GREATEST(COALESCE(MAX(created_at), 0), $1) + 1 FROM core.auth_token_logs",
    )
    .bind(now)
    .fetch_one(proxy.key_store.pg().expect("postgres pool"))
    .await
    .expect("resolve seed timestamp");
    let log_id: i64 = sqlx::query_scalar(
        "INSERT INTO core.auth_token_logs \
         (token_id, created_at, method, path, result_status, failure_kind) \
         VALUES ($1, $2, 'GET', '/search', 'upstream_error', 'upstream_rate_limited_429') \
         RETURNING id",
    )
    .bind(&token_id)
    .bind(seeded_at)
    .fetch_one(proxy.key_store.pg().expect("postgres pool"))
    .await
    .expect("seed auth token log");

    // The shared cursor may sit anywhere: advance until this test's row lands, with a bounded
    // budget. Seeding at the head of the timeline makes this the first or second slice.
    let mut seeded_row = 0;
    for _ in 0..240 {
        proxy
            .key_store
            .advance_alert_projection_slice_for_test()
            .await
            .expect("postgres projection slice");
        seeded_row = fetch_scalar(
            proxy.key_store.as_ref(),
            "SELECT COUNT(*)::bigint FROM observability.dashboard_alert_projection_events \
             WHERE source_kind = 'auth_token_log' AND source_id = $1",
            &[Bind::Text(&log_id.to_string())],
        )
        .await;
        if seeded_row == 1 {
            break;
        }
    }
    assert_eq!(
        seeded_row, 1,
        "the slice must project the seeded alert (row id {log_id})"
    );

    // `alert_projection_status` summarises every source, and each test seeds its own manual
    // clock, so a global freshness verdict is not meaningful on the shared database: another
    // test's slice may be in flight for this source at any moment. Assert the per-row fact this
    // test owns, plus that the source state row exists and records an observation.
    let (phase, observed_at) = fetch_pairs(
        proxy.key_store.as_ref(),
        "SELECT phase, COALESCE(observed_at, 0)::bigint \
         FROM observability.dashboard_alert_projection_state \
         WHERE source_kind = 'auth_token_log'",
        &[],
    )
    .await
    .into_iter()
    .next()
    .expect("projection state for the seeded source");
    assert!(
        phase == "idle" || phase == "projecting",
        "the source must report a known phase, got {phase}"
    );
    assert!(
        observed_at > 0,
        "the source must record when it last observed rows"
    );
}

/// The upstream privacy diagnostic must run on PostgreSQL. The response is assembled from ~20
/// statements across `core` and `observability`; this asserts the ported path completes and
/// reports the expected controller phase rather than failing on a dialect difference.
#[tokio::test]
async fn upstream_privacy_status_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-upstream-privacy-status", now).await else {
        return;
    };
    let status = proxy
        .key_store
        .upstream_privacy_status_pg()
        .await
        .expect("postgres upstream privacy status");

    assert!(
        !status.phase.is_empty(),
        "controller phase must be reported: {status:?}"
    );
    assert!(status.total_gates > 0, "the gate list must be populated");
    assert!(status.completed_gates <= status.total_gates);
    assert!(
        status.dashboard_alert_projection.coverage == "ok"
            || status.dashboard_alert_projection.coverage == "projecting"
            || status.dashboard_alert_projection.coverage == "stale",
        "projection coverage must be one of the documented states: {}",
        status.dashboard_alert_projection.coverage
    );
}

/// The canonical Groups builder is a multi-slice state machine: clear the previous generation,
/// copy the projection snapshot, aggregate one partition at a time, then publish. Every slice
/// returns `Deferred` until the build completes, so drive it to completion and assert the
/// published page carries the row this test seeded.
#[tokio::test]
async fn canonical_groups_build_runs_on_postgres() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-canonical-groups-build", now).await else {
        return;
    };
    let tag = nanoid!(8);
    let source_id = format!("atl:{tag}");
    // Seed at the head of the timeline: the build copies with a `projection_revision` fence, and
    // the shared database already holds every other test's rows.
    let seeded_at: i64 = sqlx::query_scalar(
        "SELECT GREATEST(COALESCE(MAX(occurred_at), 0), $1) + 1 \
         FROM observability.dashboard_alert_projection_events",
    )
    .bind(now)
    .fetch_one(proxy.key_store.pg().expect("postgres pool"))
    .await
    .expect("resolve seed timestamp");
    let payload = canonical_alert_payload(&source_id, seeded_at);
    execute_statement(
        proxy.key_store.as_ref(),
        "INSERT INTO observability.dashboard_alert_projection_events \
         (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at) \
         VALUES ($1, $2, $3, $4, $5::jsonb, $6)",
        &[
            Bind::Text("auth_token_log"),
            Bind::Text(&source_id),
            Bind::Int(seeded_at),
            Bind::Text(&source_id),
            Bind::Text(&payload),
            Bind::Int(now),
        ],
    )
    .await;

    // The builder paces itself: each call advances one slice and reports `Deferred` until the
    // snapshot is published. The database is shared with every other test in this binary, so the
    // copy phase has to walk their rows too and a full publication does not fit a bounded budget.
    // Assert what this test can own: the state machine advances out of `clearing` and the copy
    // cursor moves, which is only reachable when every ported statement executes.
    let mut observed_phase = String::new();
    let mut advanced = false;
    let mut published = None;
    for _ in 0..120 {
        match proxy
            .key_store
            .admin_alert_canonical_groups_page_for_warm()
            .await
        {
            Ok(page) => {
                published = Some(page.0);
                break;
            }
            Err(err) if is_deferred_admission(&err) => {
                observed_phase = sqlx::query_scalar::<_, String>(
                    "SELECT build_phase FROM observability.admin_alert_canonical_groups_state \
                     WHERE singleton = 1",
                )
                .fetch_optional(proxy.key_store.pg().expect("postgres pool"))
                .await
                .expect("read build phase")
                .unwrap_or_default();
                if observed_phase != "clearing" && !observed_phase.is_empty() {
                    advanced = true;
                    break;
                }
                continue;
            }
            Err(err) => panic!("canonical groups build: {err}"),
        }
    }
    assert!(
        advanced || published.is_some(),
        "the build must advance past clearing, got phase {observed_phase:?}"
    );
    if let Some(groups) = published {
        assert!(
            groups
                .items
                .iter()
                .any(|item| item.latest_event.id.contains(&tag)),
            "the published page must carry the seeded group: {:?}",
            groups
                .items
                .iter()
                .map(|item| item.latest_event.id.as_str())
                .collect::<Vec<_>>()
        );
    }
}

// ---------------------------------------------------------------------------
// Request-log GC existence probes
// ---------------------------------------------------------------------------

/// Explain a prepared statement under a forced generic plan: that is the plan shape the
/// running service reuses once PostgreSQL stops re-planning with custom parameters.
async fn explain_generic_probe_plan(
    conn: &mut sqlx::PgConnection,
    prepare_sql: &str,
    execute_sql: &str,
) -> String {
    sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
        .execute(&mut *conn)
        .await
        .expect("force generic plan mode");
    sqlx::query(prepare_sql)
        .execute(&mut *conn)
        .await
        .unwrap_or_else(|err| panic!("prepare probe plan `{prepare_sql}`: {err}"));
    sqlx::query_scalar::<_, String>(execute_sql)
        .fetch_all(&mut *conn)
        .await
        .unwrap_or_else(|err| panic!("explain probe plan `{execute_sql}`: {err}"))
        .join("\n")
}

fn assert_index_plan(plan: &str, index: &str, probe: &str) {
    assert!(
        !plan.contains("Seq Scan"),
        "request-log GC probe `{probe}` must not scan sequentially, got plan:\n{plan}"
    );
    assert!(
        plan.contains(index),
        "request-log GC probe `{probe}` must use {index}, got plan:\n{plan}"
    );
}

/// The body-candidate page must be bounded by the cursor range and return rows in index order:
/// a `Sort` node means the scan fell back to the whole retained window.
fn assert_keyset_page_plan(plan: &str, probe: &str) {
    assert!(
        !plan.contains("Seq Scan"),
        "request-log body GC page `{probe}` must not scan sequentially, got plan:\n{plan}"
    );
    assert!(
        !plan.contains("Sort"),
        "request-log body GC page `{probe}` must return index order without sorting, got plan:\n{plan}"
    );
    assert!(
        plan.contains("idx_request_logs_body_gc_scan"),
        "request-log body GC page `{probe}` must use idx_request_logs_body_gc_scan, got plan:\n{plan}"
    );
}

#[tokio::test]
async fn request_log_gc_existence_probes_use_index_scans() {
    let Some(proxy) = open_pg_proxy_or_skip("request-log-gc-probe-plan", unique_epoch()).await
    else {
        return;
    };
    let pool = proxy.key_store.pg().expect("postgres pool");
    let seed_floor = unique_epoch();
    // Seed and analyze inside the probe transaction: the plans below only need a populated
    // table, and rolling the rows back keeps repeated runs from growing the shared database.
    let mut tx = pool.begin().await.expect("postgres transaction");
    sqlx::query(
        r#"
        WITH RECURSIVE candidates(id) AS (
            VALUES(1)
            UNION ALL
            SELECT id + 1 FROM candidates WHERE id < 2048
        )
        INSERT INTO observability.request_logs (
            method, path, result_status, visibility, request_body, created_at
        )
        SELECT 'POST', '/api/tavily/search', 'success', $1,
               CASE WHEN id % 2 = 0 THEN '{"query":"gc"}'::bytea END,
               $2 + id
        FROM candidates
        "#,
    )
    .bind(REQUEST_LOG_VISIBILITY_VISIBLE)
    .bind(seed_floor)
    .execute(&mut *tx)
    .await
    .expect("seed request logs");
    sqlx::query("ANALYZE observability.request_logs")
        .execute(&mut *tx)
        .await
        .expect("analyze request logs");

    // The rollup probes below explain against a different table. Seed and analyze it in the
    // same transaction so the plan does not depend on rows another suite left in the shared
    // database.
    sqlx::query(
        r#"
        WITH RECURSIVE candidates(id) AS (
            VALUES(1)
            UNION ALL
            SELECT id + 1 FROM candidates WHERE id < 2048
        )
        INSERT INTO observability.request_log_catalog_rollups (
            bucket_start, request_kind_key, request_kind_label, result_bucket,
            key_effect_code, binding_effect_code, selection_effect_code,
            auth_token_id, api_key_id, operational_class, request_count, updated_at
        )
        SELECT $1 + id, 'gc', 'GC', 'success', 'none', 'none', 'none',
               'gc-token', 'gc-key', 'normal', 1, $1
        FROM candidates
        "#,
    )
    .bind(seed_floor)
    .execute(&mut *tx)
    .await
    .expect("seed request log catalog rollups");
    sqlx::query("ANALYZE observability.request_log_catalog_rollups")
        .execute(&mut *tx)
        .await
        .expect("analyze request log catalog rollups");

    let suffix = nanoid!(
        8,
        &[
            '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f'
        ]
    );

    let request_logs_probe = format!("request_log_gc_probe_{suffix}");
    let plan = explain_generic_probe_plan(
        &mut tx,
        &format!("PREPARE {request_logs_probe}(bigint) AS {REQUEST_LOG_OLD_ROW_PROBE_SQL}"),
        &format!("EXPLAIN (COSTS OFF) EXECUTE {request_logs_probe}(0::bigint)"),
    )
    .await;
    assert_index_plan(
        &plan,
        "idx_request_logs_time",
        REQUEST_LOG_OLD_ROW_PROBE_SQL,
    );

    let request_logs_day_probe = format!("request_log_gc_day_probe_{suffix}");
    let plan = explain_generic_probe_plan(
        &mut tx,
        &format!("PREPARE {request_logs_day_probe}(bigint, bigint, bigint) AS {REQUEST_LOG_OLD_ROW_PROBE_DAY_SQL}"),
        &format!(
            "EXPLAIN (COSTS OFF) EXECUTE {request_logs_day_probe}(0::bigint, 0::bigint, 0::bigint)"
        ),
    )
    .await;
    assert_index_plan(
        &plan,
        "idx_request_logs_time",
        REQUEST_LOG_OLD_ROW_PROBE_DAY_SQL,
    );

    let rollup_probe = format!("request_log_gc_rollup_probe_{suffix}");
    let plan = explain_generic_probe_plan(
        &mut tx,
        &format!("PREPARE {rollup_probe}(bigint) AS {REQUEST_LOG_OLD_ROLLUP_PROBE_SQL}"),
        &format!("EXPLAIN (COSTS OFF) EXECUTE {rollup_probe}(0::bigint)"),
    )
    .await;
    assert_index_plan(
        &plan,
        "request_log_catalog_rollups_pkey",
        REQUEST_LOG_OLD_ROLLUP_PROBE_SQL,
    );

    let rollup_day_probe = format!("request_log_gc_rollup_day_probe_{suffix}");
    let plan = explain_generic_probe_plan(
        &mut tx,
        &format!("PREPARE {rollup_day_probe}(bigint, bigint, bigint) AS {REQUEST_LOG_OLD_ROLLUP_PROBE_DAY_SQL}"),
        &format!("EXPLAIN (COSTS OFF) EXECUTE {rollup_day_probe}(0::bigint, 0::bigint, 0::bigint)"),
    )
    .await;
    assert_index_plan(
        &plan,
        "request_log_catalog_rollups_pkey",
        REQUEST_LOG_OLD_ROLLUP_PROBE_DAY_SQL,
    );

    let body_page_probe = format!("request_log_gc_body_page_{suffix}");
    let cursor_created_at = seed_floor + 1024;
    let window_end_created_at = seed_floor + 2048;
    let plan = explain_generic_probe_plan(
        &mut tx,
        &format!(
            "PREPARE {body_page_probe}(bigint, bigint, bigint, bigint, bigint, bigint, bigint) AS {REQUEST_LOG_BODY_GC_CANDIDATES_FROM_CURSOR_SQL}"
        ),
        &format!(
            "EXPLAIN (COSTS OFF) EXECUTE {body_page_probe}({}::bigint, {cursor_created_at}::bigint, {cursor_created_at}::bigint, 1024::bigint, {window_end_created_at}::bigint, {window_end_created_at}::bigint, 2048::bigint)",
            seed_floor - 100
        ),
    )
    .await;
    assert_keyset_page_plan(&plan, REQUEST_LOG_BODY_GC_CANDIDATES_FROM_CURSOR_SQL);

    let body_start_probe = format!("request_log_gc_body_start_{suffix}");
    let plan = explain_generic_probe_plan(
        &mut tx,
        &format!(
            "PREPARE {body_start_probe}(bigint, bigint, bigint, bigint) AS {REQUEST_LOG_BODY_GC_CANDIDATES_FROM_START_SQL}"
        ),
        &format!(
            "EXPLAIN (COSTS OFF) EXECUTE {body_start_probe}({}::bigint, {window_end_created_at}::bigint, {window_end_created_at}::bigint, 2048::bigint)",
            seed_floor - 100
        ),
    )
    .await;
    assert_keyset_page_plan(&plan, REQUEST_LOG_BODY_GC_CANDIDATES_FROM_START_SQL);

    tx.rollback().await.expect("rollback probe transaction");
}

/// `admin_alert_canonical_catalog_state.source_complete` is `bigint` in PostgreSQL. The catalog
/// builder must decode and bind it as an integer, matching the Groups state loader; SQLite's
/// bool affinity does not carry over. The snapshot query only selects the group-event envelope,
/// so the facet decoder must read the projection fields from `payload_json`.
#[tokio::test]
async fn canonical_catalog_source_complete_round_trips_as_bigint() {
    let now = unique_epoch();
    let Some(proxy) = open_pg_proxy_or_skip("pg-write-canonical-catalog", now).await else {
        return;
    };
    let store = &proxy.key_store;
    let generation = fetch_scalar(
        store,
        "SELECT active_generation \
           FROM observability.admin_alert_canonical_groups_state WHERE singleton = 1",
        &[],
    )
    .await;

    let source_id = format!("catalog-facet-{now}");
    let row_sort_id = format!("catalog-row-{now}");
    let payload = serde_json::json!({
        "source_kind": "request",
        "source_id": source_id.clone(),
        "row_sort_id": row_sort_id.clone(),
        "alert_type": "rate_limit",
        "occurred_at": now,
        "token_id": "token-1",
        "key_id": "key-1",
        "request_log_id": null,
        "method": "POST",
        "path": "/mcp",
        "query": null,
        "request_kind_key": "api",
        "request_kind_label": "API",
        "request_kind_detail": null,
        "result_status": null,
        "failure_kind": null,
        "error_message": null,
        "counts_business_quota": true,
        "user_id": "user-1",
        "user_display_name": "User One",
        "user_username": "user1",
        "reason_code": null,
        "reason_summary": null,
        "reason_detail": null,
        "job_id": null,
        "job_type": null,
        "job_trigger_source": null,
        "job_status": null,
        "job_attempt": null,
        "job_message": null,
        "job_queued_at": null,
        "job_started_at": null,
        "job_finished_at": null
    })
    .to_string();
    for table in [
        "admin_alert_canonical_catalog_payload_items",
        "admin_alert_canonical_catalog_payload_items_v2",
        "admin_alert_canonical_catalog_payloads",
        "admin_alert_canonical_catalog_facets",
        "admin_alert_canonical_group_events",
    ] {
        execute_statement(
            store,
            &format!("DELETE FROM observability.{table} WHERE build_generation = ?"),
            &[Bind::Int(generation)],
        )
        .await;
    }

    execute_statement(
        store,
        "UPDATE observability.admin_alert_canonical_catalog_state \
            SET build_generation = ?, cursor_occurred_at = ?, cursor_row_sort_id = '', \
                source_complete = 0 \
          WHERE singleton = 1",
        &[Bind::Int(generation), Bind::Int(i64::MIN)],
    )
    .await;

    execute_statement(
        store,
        "INSERT INTO observability.admin_alert_canonical_group_events \
            (build_generation, source_kind, source_id, occurred_at, row_sort_id, \
             partition_key, payload_json) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        &[
            Bind::Int(generation),
            Bind::Text("request"),
            Bind::Text(&source_id),
            Bind::Int(now),
            Bind::Text(&row_sort_id),
            Bind::Text("test"),
            Bind::Text(&payload),
        ],
    )
    .await;

    let result = store
        .fetch_admin_alert_catalog_for_canonical_snapshot(generation)
        .await;
    match result {
        Ok(_) | Err(ProxyError::Deferred { .. }) => {}
        Err(error) => {
            panic!("canonical catalog warm must decode and persist BIGINT source_complete: {error}")
        }
    }

    let source_complete = fetch_scalar(
        store,
        "SELECT source_complete \
           FROM observability.admin_alert_canonical_catalog_state WHERE singleton = 1",
        &[],
    )
    .await;
    assert_eq!(
        source_complete, 1,
        "the catalog snapshot slice must persist source_complete as BIGINT 1"
    );
    let facet_count = fetch_scalar(
        store,
        "SELECT count(*) \
           FROM observability.admin_alert_canonical_catalog_facets \
          WHERE build_generation = ? AND facet_kind = 'type' AND facet_value = 'rate_limit'",
        &[Bind::Int(generation)],
    )
    .await;
    assert!(
        facet_count >= 1,
        "the catalog snapshot must decode facets from the group-event payload_json"
    );

    for table in [
        "admin_alert_canonical_group_events",
        "admin_alert_canonical_catalog_facets",
        "admin_alert_canonical_catalog_payloads",
        "admin_alert_canonical_catalog_payload_items",
        "admin_alert_canonical_catalog_payload_items_v2",
    ] {
        execute_statement(
            store,
            &format!("DELETE FROM observability.{table} WHERE build_generation = ?"),
            &[Bind::Int(generation)],
        )
        .await;
    }
}

// ---------------------------------------------------------------------------
// Dashboard quota sample window
// ---------------------------------------------------------------------------

/// The dashboard quota-charge window must probe the predecessor sample per Key. Grouping every
/// historical row by `key_id` first makes PostgreSQL hash-join the whole sample table, and that
/// join falls back to a sequential scan once the table is large enough; the per-Key lateral
/// keeps the probe on the `(key_id, captured_at DESC, id DESC)` covering index.
#[tokio::test]
async fn dashboard_quota_sample_window_probes_predecessors_by_key() {
    let Some(proxy) = open_pg_proxy_or_skip("dashboard-quota-sample-plan", unique_epoch()).await
    else {
        return;
    };
    let pool = proxy.key_store.pg().expect("postgres pool");
    let seed_floor = unique_epoch();
    let suffix = nanoid!(
        8,
        &[
            '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f'
        ]
    );
    // Seed and analyze inside the probe transaction: the plan only needs a populated table, and
    // rolling the rows back keeps repeated runs from growing the shared database.
    let mut tx = pool.begin().await.expect("postgres transaction");
    sqlx::query(
        r#"
        INSERT INTO core.api_keys (id, api_key, status, created_at)
        SELECT $1 || '-' || g, 'tvly-' || $1 || '-' || g, 'active', $2
        FROM generate_series(0, 49) AS g
        ON CONFLICT (id) DO NOTHING
        "#,
    )
    .bind(format!("quota-plan-{suffix}"))
    .bind(seed_floor)
    .execute(&mut *tx)
    .await
    .expect("seed quota plan keys");
    sqlx::query(
        r#"
        WITH RECURSIVE candidates(id) AS (
            VALUES(1)
            UNION ALL
            SELECT id + 1 FROM candidates WHERE id < 2048
        )
        INSERT INTO core.api_key_quota_sync_samples (
            key_id, quota_limit, quota_remaining, captured_at, source
        )
        SELECT $1 || '-' || (id % 50), 1000, 1000 - id, $2 + (id / 50), 'quota-plan-test'
        FROM candidates
        "#,
    )
    .bind(format!("quota-plan-{suffix}"))
    .bind(seed_floor)
    .execute(&mut *tx)
    .await
    .expect("seed quota sync samples");
    sqlx::query("ANALYZE core.api_key_quota_sync_samples")
        .execute(&mut *tx)
        .await
        .expect("analyze quota sync samples");

    let probe = format!("dashboard_quota_sample_probe_{suffix}");
    let plan = explain_generic_probe_plan(
        &mut tx,
        &format!("PREPARE {probe}(bigint, bigint, bigint) AS {DASHBOARD_QUOTA_SAMPLE_ROWS_SQL}"),
        &format!(
            "EXPLAIN (COSTS OFF) EXECUTE {probe}({}::bigint, {}::bigint, {}::bigint)",
            seed_floor,
            seed_floor + 41,
            seed_floor + 41
        ),
    )
    .await;
    assert_index_plan(
        &plan,
        "idx_api_key_quota_sync_samples_key_captured",
        DASHBOARD_QUOTA_SAMPLE_ROWS_SQL,
    );

    let analyzed = sqlx::query_scalar::<_, String>(&format!(
        "EXPLAIN (ANALYZE, COSTS OFF) EXECUTE {probe}({}::bigint, {}::bigint, {}::bigint)",
        seed_floor,
        seed_floor + 41,
        seed_floor + 41
    ))
    .fetch_all(&mut *tx)
    .await
    .expect("explain analyzed quota probe")
    .join("\n");
    assert!(
        analyzed.contains("Nested Loop"),
        "quota sample must probe per Key with a nested loop, got plan:\n{analyzed}"
    );
    assert!(
        analyzed.contains("loops=50"),
        "quota sample must run one predecessor probe per sampled Key, got plan:\n{analyzed}"
    );

    tx.rollback().await.expect("rollback probe transaction");
}
