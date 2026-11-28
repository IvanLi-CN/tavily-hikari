//! Warm-start maintenance contracts that survived the PostgreSQL cutover.
//!
//! Four tests from the SQLite era were removed with the storage engine. Each one held a
//! `BEGIN IMMEDIATE` writer lock on a second connection and asserted that a complete-state
//! warm-start step returned without waiting for it:
//!
//! - `current_month_quota_rebase_skips_complete_state_under_lock`
//! - `linuxdo_system_tag_seed_skips_complete_state_under_lock`
//! - `linuxdo_system_tag_delta_sync_skips_unchanged_state_under_lock`
//! - `account_quota_default_sync_skips_unchanged_state_under_lock`
//!
//! Single-writer contention is a SQLite file-lock property. On PostgreSQL the same steps take
//! advisory and row locks only when they have work to do (`LockScope::QuotaRebase`,
//! `RowLock::MetaEntry`), so there is no "does this wait for a writer" behaviour to assert.
//!
//! The replay case below is real product behaviour on either engine and is exercised against
//! PostgreSQL.

use super::*;

#[tokio::test]
async fn account_quota_default_sync_replays_missing_snapshot_when_limits_are_unchanged() {
    let Some(proxy) =
        open_migrated_pg_test_proxy("schema-migration-account-quota-snapshot-replay").await
    else {
        return;
    };
    let provider_user_id = format!(
        "schema-migration-account-quota-snapshot-replay-{}",
        nanoid!(10)
    );
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "github".to_string(),
            provider_user_id,
            username: Some("schema_migration_account_quota_snapshot_replay".to_string()),
            name: Some("Schema Migration Account Quota Snapshot Replay".to_string()),
            avatar_template: None,
            active: true,
            trust_level: None,
            raw_payload_json: None,
        })
        .await
        .expect("create account");
    proxy
        .user_dashboard_summary(&user.user_id, None)
        .await
        .expect("create account quota row and initial snapshot");
    let defaults = proxy
        .key_store
        .default_account_quota_limits_for_user(&user.user_id)
        .await
        .expect("read account quota defaults");
    sqlx::query(
        "UPDATE core.account_quota_limits \
         SET business_calls_1h_limit = $1, daily_credits_limit = $2, \
             monthly_credits_limit = $3, inherits_defaults = 1 \
         WHERE user_id = $4",
    )
    .bind(defaults.business_calls_1h_limit)
    .bind(defaults.daily_credits_limit)
    .bind(defaults.monthly_credits_limit)
    .bind(&user.user_id)
    .execute(proxy.key_store.pg().expect("postgres pool"))
    .await
    .expect("mark account quota row as unchanged defaults");
    sqlx::query("DELETE FROM core.account_quota_limit_snapshots WHERE user_id = $1")
        .bind(&user.user_id)
        .execute(proxy.key_store.pg().expect("postgres pool"))
        .await
        .expect("remove snapshot to simulate an interrupted prior sync");

    proxy
        .key_store
        .sync_account_quota_limits_with_defaults()
        .await
        .expect("unchanged defaults must replay the missing snapshot");

    let snapshot = sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT business_calls_1h_limit, daily_credits_limit, monthly_credits_limit \
         FROM core.account_quota_limit_snapshots WHERE user_id = $1 \
         ORDER BY changed_at DESC, id DESC LIMIT 1",
    )
    .bind(&user.user_id)
    .fetch_optional(proxy.key_store.pg().expect("postgres pool"))
    .await
    .expect("read replayed snapshot")
    .expect("replayed snapshot exists");
    assert_eq!(
        snapshot,
        (
            defaults.business_calls_1h_limit,
            defaults.daily_credits_limit,
            defaults.monthly_credits_limit,
        )
    );
}
