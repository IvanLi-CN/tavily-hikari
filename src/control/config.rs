//! Configuration snapshot issuance.
//!
//! A snapshot is built from the existing PostgreSQL business tables and persisted in
//! `control.core_config_revisions` so later reads are cheap and revision-conditional.
//! `config_hash` covers the canonical JSON of the snapshot (with `config_hash` and
//! `signature` cleared), which makes idempotent pushes and `If-None-Match` checks stable.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, SecondsFormat, Utc};
use hikari_protocol::{
    ConfigAccount, ConfigKey, ConfigSnapshot, ConfigToken, DesiredState, PROTOCOL_VERSION,
    ScopeMode,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use super::{ControlError, ControlPlane};
use crate::store::KeyStore;

/// Snapshot schema version understood by this build.
pub(crate) const CONFIG_SCHEMA_VERSION: u32 = 1;

/// A snapshot as persisted and served.
#[derive(Debug, Clone)]
pub(crate) struct StoredConfig {
    pub revision: u64,
    pub config_hash: String,
    pub affinity_epoch: u64,
    pub issued_at: i64,
    pub expires_at: i64,
    pub snapshot: ConfigSnapshot,
}

impl StoredConfig {
    /// Strong entity tag combining revision and content hash.
    pub(crate) fn etag(&self) -> String {
        format!("\"{}-{}\"", self.revision, self.config_hash)
    }
}

/// Lifecycle state reported to core on register/heartbeat.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlStatus {
    pub desired_state: DesiredState,
    pub drain_deadline: Option<i64>,
    pub config_revision: u64,
    pub affinity_epoch: u64,
}

/// Returns the current snapshot, issuing a new revision when none exists or it expired.
pub(crate) async fn current(plane: &ControlPlane) -> Result<StoredConfig, ControlError> {
    let pool = plane.pg()?;
    let latest = load_latest(pool).await?;
    let now = plane.now_ts();
    if let Some(latest) = &latest
        && is_fresh(latest, now)
    {
        return Ok(latest.clone());
    }

    issue(plane, latest.as_ref()).await
}

/// Issues a fresh revision immediately instead of waiting for `refresh_after`.
///
/// A key or token that became unselectable changes what core may serve, so control spends a
/// revision on it whenever an existing hook projects such a change rather than letting the
/// stale snapshot stand until its refresh point.
pub(crate) async fn bump(plane: &ControlPlane) -> Result<StoredConfig, ControlError> {
    let pool = plane.pg()?;
    let latest = load_latest(pool).await?;
    issue(plane, latest.as_ref()).await
}

async fn issue(
    plane: &ControlPlane,
    latest: Option<&StoredConfig>,
) -> Result<StoredConfig, ControlError> {
    let pool = plane.pg()?;
    let revision = latest.map(|stored| stored.revision + 1).unwrap_or(1);
    let affinity_epoch = affinity_epoch(pool).await?;
    let snapshot = build_snapshot(plane, revision, affinity_epoch).await?;
    persist(pool, &snapshot).await?;
    load_latest(pool)
        .await?
        .ok_or_else(|| ControlError::unavailable("config snapshot was not persisted"))
}

/// Whether the stored snapshot may still be served as-is.
///
/// `expires_at` is the hard deadline and `refresh_after` the point where control reissues,
/// so a key or token disabled between two full TTLs is not served until `expires_at`.
fn is_fresh(stored: &StoredConfig, now: i64) -> bool {
    if stored.expires_at <= now {
        return false;
    }
    match parse_timestamp("refresh_after", &stored.snapshot.refresh_after) {
        Ok(refresh_after) => now < refresh_after,
        // An unreadable `refresh_after` cannot be honoured; fall back to the hard deadline
        // instead of reissuing on every read.
        Err(_) => true,
    }
}

/// Publishes a full snapshot with revision/hash idempotency.
///
/// A push at or below the stored revision is rejected unless it is byte-for-byte the
/// snapshot already stored (same revision and hash), which keeps retries safe.
pub(crate) async fn publish(
    plane: &ControlPlane,
    mut snapshot: ConfigSnapshot,
) -> Result<StoredConfig, ControlError> {
    if snapshot.protocol_version != PROTOCOL_VERSION {
        return Err(ControlError::incompatible_version(
            snapshot.protocol_version,
        ));
    }
    if snapshot.config_schema_version != CONFIG_SCHEMA_VERSION {
        return Err(ControlError::invalid_payload(format!(
            "unsupported config_schema_version {}",
            snapshot.config_schema_version
        )));
    }
    if snapshot.revision == 0 {
        return Err(ControlError::invalid_payload("revision must be positive"));
    }

    let issued_at = parse_timestamp("issued_at", &snapshot.issued_at)?;
    let expires_at = parse_timestamp("expires_at", &snapshot.expires_at)?;
    if expires_at <= issued_at {
        return Err(ControlError::invalid_payload(
            "expires_at must be later than issued_at",
        ));
    }

    let provided_hash = std::mem::take(&mut snapshot.config_hash);
    let computed_hash = compute_config_hash(&snapshot);
    if !provided_hash.is_empty() && provided_hash != computed_hash {
        return Err(ControlError::invalid_payload(
            "config_hash does not match the snapshot content",
        ));
    }
    snapshot.config_hash = computed_hash.clone();

    let pool = plane.pg()?;
    if let Some(latest) = load_latest(pool).await? {
        if snapshot.revision < latest.revision {
            return Err(ControlError::stale_revision(format!(
                "snapshot revision {} is older than stored revision {}",
                snapshot.revision, latest.revision
            )));
        }
        if snapshot.revision == latest.revision {
            if latest.config_hash == computed_hash {
                return Ok(latest);
            }
            return Err(ControlError::stale_revision(format!(
                "snapshot revision {} already exists with different content",
                snapshot.revision
            )));
        }
    }

    persist(pool, &snapshot).await?;
    load_latest(pool)
        .await?
        .ok_or_else(|| ControlError::unavailable("config snapshot was not persisted"))
}

/// Reads lifecycle state and the current revision without issuing a snapshot.
pub(crate) async fn status(plane: &ControlPlane) -> Result<ControlStatus, ControlError> {
    let pool = plane.pg()?;
    let revision = current_revision(pool).await?;
    let row = sqlx::query_as::<_, (String, i64, Option<i64>)>(
        "SELECT desired_state, affinity_epoch, drain_deadline \
         FROM control.core_control_state WHERE singleton = 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|error| ControlError::database("read control state", error))?;

    let (desired_state, affinity_epoch, drain_deadline) = match row {
        Some((state, epoch, deadline)) => {
            (parse_desired_state(&state), epoch.max(0) as u64, deadline)
        }
        None => (DesiredState::Active, 0, None),
    };
    Ok(ControlStatus {
        desired_state,
        drain_deadline,
        config_revision: revision,
        affinity_epoch,
    })
}

fn parse_desired_state(raw: &str) -> DesiredState {
    match raw {
        "draining" => DesiredState::Draining,
        "retired" => DesiredState::Retired,
        _ => DesiredState::Active,
    }
}

/// Canonical SHA-256 of a snapshot. `config_hash` and `signature` are excluded because
/// they are derived from the content itself.
pub(crate) fn compute_config_hash(snapshot: &ConfigSnapshot) -> String {
    let mut canonical = snapshot.clone();
    canonical.config_hash.clear();
    canonical.signature = None;
    let bytes = serde_json::to_vec(&canonical).expect("config snapshot is serializable");
    format!("sha256:{:x}", Sha256::digest(bytes))
}

async fn load_latest(pool: &PgPool) -> Result<Option<StoredConfig>, ControlError> {
    let row = sqlx::query_as::<_, (i64, String, i64, i64, i64, Value)>(
        "SELECT revision, config_hash, affinity_epoch, issued_at, expires_at, snapshot \
         FROM control.core_config_revisions ORDER BY revision DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|error| ControlError::database("load config revision", error))?;

    let Some((revision, config_hash, affinity_epoch, issued_at, expires_at, snapshot)) = row else {
        return Ok(None);
    };
    let snapshot: ConfigSnapshot = serde_json::from_value(snapshot)
        .map_err(|error| ControlError::internal("decode persisted config snapshot", error))?;
    Ok(Some(StoredConfig {
        revision: revision.max(0) as u64,
        config_hash,
        affinity_epoch: affinity_epoch.max(0) as u64,
        issued_at,
        expires_at,
        snapshot,
    }))
}

async fn persist(pool: &PgPool, snapshot: &ConfigSnapshot) -> Result<(), ControlError> {
    let issued_at = parse_timestamp("issued_at", &snapshot.issued_at)?;
    let expires_at = parse_timestamp("expires_at", &snapshot.expires_at)?;
    let payload = serde_json::to_value(snapshot)
        .map_err(|error| ControlError::internal("encode config snapshot", error))?;
    sqlx::query(
        "INSERT INTO control.core_config_revisions \
         (revision, config_hash, affinity_epoch, issued_at, expires_at, snapshot, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (revision) DO NOTHING",
    )
    .bind(snapshot.revision as i64)
    .bind(&snapshot.config_hash)
    .bind(snapshot.affinity_epoch as i64)
    .bind(issued_at)
    .bind(expires_at)
    .bind(payload)
    .bind(Utc::now().timestamp())
    .execute(pool)
    .await
    .map_err(|error| ControlError::database("persist config revision", error))?;
    Ok(())
}

/// Current served snapshot revision, for readers outside this module (fleet metrics).
pub(crate) async fn current_revision(pool: &PgPool) -> Result<u64, ControlError> {
    let revision: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(revision), 0)::bigint FROM control.core_config_revisions",
    )
    .fetch_one(pool)
    .await
    .map_err(|error| ControlError::database("read config revision", error))?;
    Ok(revision.max(0) as u64)
}

async fn affinity_epoch(pool: &PgPool) -> Result<u64, ControlError> {
    let epoch: Option<i64> = sqlx::query_scalar(
        "SELECT affinity_epoch FROM control.core_control_state WHERE singleton = 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|error| ControlError::database("read affinity epoch", error))?;
    Ok(epoch.unwrap_or(0).max(0) as u64)
}

fn parse_timestamp(field: &'static str, raw: &str) -> Result<i64, ControlError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|value| value.timestamp())
        .map_err(|_| ControlError::invalid_payload(format!("{field} must be RFC 3339")))
}

fn rfc3339(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"))
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

async fn build_snapshot(
    plane: &ControlPlane,
    revision: u64,
    affinity_epoch: u64,
) -> Result<ConfigSnapshot, ControlError> {
    let pool = plane.pg()?;
    let store = plane.store()?;
    let now = plane.now_ts();
    let expires_at = now + plane.config_ttl_secs();
    let refresh_after = now + plane.config_ttl_secs() / 2;

    let token_rows = sqlx::query_as::<_, (String, String, i64, Option<String>)>(
        "SELECT t.id, t.secret, t.enabled, b.user_id \
         FROM core.auth_tokens t \
         LEFT JOIN core.user_token_bindings b ON b.token_id = t.id \
         WHERE t.deleted_at IS NULL \
         ORDER BY t.id",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| ControlError::database("load auth tokens", error))?;

    let user_rows =
        sqlx::query_as::<_, (String, i64)>("SELECT id, active FROM core.users ORDER BY id")
            .fetch_all(pool)
            .await
            .map_err(|error| ControlError::database("load users", error))?;

    let user_ids: Vec<String> = user_rows.iter().map(|(id, _)| id.clone()).collect();
    let account_limits = store
        .resolve_account_quota_limits_bulk(&user_ids)
        .await
        .map_err(|error| ControlError::internal("resolve account quota limits", error))?;

    let key_rows = sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            Option<i64>,
            Option<i64>,
            Option<i64>,
        ),
    >(
        "SELECT id, api_key, status, quota_limit, quota_remaining, quota_synced_at \
         FROM core.api_keys WHERE deleted_at IS NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| ControlError::database("load api keys", error))?;

    let backoff_rows = sqlx::query_as::<_, (String, String, i64, i64)>(
        "SELECT key_id, scope, cooldown_until, retry_after_secs \
         FROM core.api_key_transient_backoffs ORDER BY key_id, scope",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| ControlError::database("load key backoffs", error))?;

    // A quarantined or low-quota-depleted key is not selectable by a split core. The
    // coupled data plane filters those keys in SQL; the snapshot carries the same fact as
    // a status so rotation and pinned lookups both reject it without a database.
    let quarantined: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT key_id FROM core.api_key_quarantines WHERE cleared_at IS NULL",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| ControlError::database("load key quarantines", error))?
    .into_iter()
    .collect();
    let local_now = DateTime::<Utc>::from_timestamp(now, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"))
        .with_timezone(&chrono::Local);
    let month_start = crate::models::start_of_local_month_utc_ts(local_now);
    let depleted: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT key_id FROM core.api_key_low_quota_depletions WHERE month_start = $1",
    )
    .bind(month_start)
    .fetch_all(pool)
    .await
    .map_err(|error| ControlError::database("load key depletions", error))?
    .into_iter()
    .collect();

    let settings = store
        .get_system_settings()
        .await
        .map_err(|error| ControlError::internal("read system settings", error))?;

    let tokens = token_rows
        .into_iter()
        .map(|(id, secret, enabled, user_id)| {
            let full_token = KeyStore::compose_full_token(&id, &secret);
            let scope_mode = if user_id.is_some() {
                ScopeMode::Unlimited
            } else {
                ScopeMode::Limited
            };
            ConfigToken {
                // Core receives the full downstream token; hashing it lets core verify the
                // presented credential without the plaintext secret ever reaching storage.
                secret_sha256: format!("sha256:{:x}", Sha256::digest(full_token.as_bytes())),
                id,
                enabled: enabled != 0,
                user_id,
                scope_mode,
                limits: Some(token_limits()),
            }
        })
        .collect::<Vec<_>>();

    let accounts = user_rows
        .into_iter()
        .map(|(id, active)| {
            let limits = account_limits.get(&id).map(|limits| {
                json!({
                    "business_calls_1h": limits.business_calls_1h_limit,
                    "credits_day": limits.daily_credits_limit,
                    "credits_month": limits.monthly_credits_limit,
                    "inherits_defaults": limits.inherits_defaults,
                })
            });
            ConfigAccount {
                id,
                enabled: active != 0,
                scope_mode: ScopeMode::Limited,
                limits,
            }
        })
        .collect::<Vec<_>>();

    let mut backoffs: HashMap<String, Vec<Value>> = HashMap::new();
    for (key_id, scope, cooldown_until, retry_after_secs) in backoff_rows {
        backoffs.entry(key_id).or_default().push(json!({
            "scope": scope,
            "cooldown_until": cooldown_until,
            "retry_after_secs": retry_after_secs,
        }));
    }

    let keys = key_rows
        .into_iter()
        .map(
            |(id, secret, status, quota_limit, quota_remaining, quota_synced_at)| ConfigKey {
                transient_backoff: backoffs.remove(&id).map(Value::Array),
                status: if quarantined.contains(&id) {
                    crate::core::KEY_HEALTH_QUARANTINED.to_string()
                } else if depleted.contains(&id) {
                    crate::core::KEY_HEALTH_LOW_QUOTA_DEPLETED.to_string()
                } else {
                    status
                },
                id,
                secret,
                quota_limit,
                quota_remaining,
                quota_synced_at: quota_synced_at.map(rfc3339),
            },
        )
        .collect::<Vec<_>>();

    let retention = &settings.request_log_retention;
    let body_enabled = [
        retention.global.business_body_days,
        retention.global.non_business_body_days,
        retention.global.non_success_body_days,
        retention.heavy_usage.business_body_days,
        retention.heavy_usage.non_business_body_days,
        retention.heavy_usage.non_success_body_days,
        retention.debug_shared.business_body_days,
        retention.debug_shared.non_business_body_days,
        retention.debug_shared.non_success_body_days,
    ]
    .into_iter()
    .any(|days| days > 0);

    let mut snapshot = ConfigSnapshot {
        protocol_version: PROTOCOL_VERSION,
        config_schema_version: CONFIG_SCHEMA_VERSION,
        revision,
        issued_at: rfc3339(now),
        refresh_after: rfc3339(refresh_after),
        expires_at: rfc3339(expires_at),
        signature: None,
        features: default_features(),
        lease_policy: plane.policy().clone(),
        tokens,
        accounts,
        keys,
        settings: snapshot_settings(&settings),
        routing: snapshot_routing(&settings),
        upstream: snapshot_upstream(plane, &settings),
        forward_proxy: None,
        retention: json!({
            "body_enabled": body_enabled,
            "max_log_retention_days": retention.max_log_retention_days,
            "heavy_usage_threshold_percent": retention.heavy_usage_threshold_percent,
            "auth_token_log_retention_days": settings.auth_token_log_retention_days,
            "profiles": serde_json::to_value(retention).unwrap_or(Value::Null),
        }),
        affinity_epoch,
        config_hash: String::new(),
    };
    snapshot.config_hash = compute_config_hash(&snapshot);
    Ok(snapshot)
}

fn default_features() -> Vec<String> {
    ["mcp", "http_tavily", "stream_usage", "affinity"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn token_limits() -> Value {
    json!({
        "raw_requests_hour": crate::effective_token_hourly_request_limit(),
        "business_calls_1h": crate::effective_token_hourly_limit(),
        "credits_day": crate::effective_token_daily_limit(),
        "credits_month": crate::effective_token_monthly_limit(),
    })
}

fn snapshot_settings(settings: &crate::SystemSettings) -> Value {
    json!({
        "request_rate_limit": settings.request_rate_limit,
        "request_rate_limit_window_secs": crate::request_rate_limit_window_secs(),
        "global_ip_limit": settings.global_ip_limit,
        "trusted_proxy_cidrs": settings.trusted_proxy_cidrs,
        "trusted_client_ip_headers": settings.trusted_client_ip_headers,
        "upstream_project_id_mode": settings.upstream_project_id_mode,
        "upstream_project_id_fixed_value": settings.upstream_project_id_fixed_value,
        "upstream_mcp_user_agent": settings.upstream_mcp_user_agent,
        "upstream_precise_reconciliation_enabled": settings.upstream_precise_reconciliation_enabled,
        "auth_token_log_retention_days": settings.auth_token_log_retention_days,
    })
}

fn snapshot_routing(settings: &crate::SystemSettings) -> Value {
    json!({
        "rebalance_mcp_enabled": settings.rebalance_mcp_enabled,
        "rebalance_mcp_session_percent": settings.rebalance_mcp_session_percent,
        "api_rebalance_enabled": settings.api_rebalance_enabled,
        "api_rebalance_percent": settings.api_rebalance_percent,
        "mcp_session_affinity_key_count": settings.mcp_session_affinity_key_count,
    })
}

fn snapshot_upstream(plane: &ControlPlane, settings: &crate::SystemSettings) -> Value {
    json!({
        "mcp_url": plane.upstream_mcp_url(),
        "http_base": plane.upstream_http_base(),
        "mcp_user_agent": settings.upstream_mcp_user_agent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use hikari_protocol::{LeasePolicy, UsageBatch, UsageBatchPayload, UsageBatchType, UsageEvent};

    /// A control plane with PostgreSQL and the real materializer, serialized against the
    /// other PostgreSQL suites by an advisory lock (config revisions are global rows).
    async fn pg_plane() -> Option<(
        ControlPlane,
        PgPool,
        sqlx::pool::PoolConnection<sqlx::Postgres>,
    )> {
        let url = crate::tests::support::pg_test_database_url()?;
        crate::tests::support::apply_pg_test_migrations(&url).await;
        let pool = sqlx::PgPool::connect(&url).await.expect("connect postgres");
        let mut lock = pool.acquire().await.expect("acquire config test lock");
        sqlx::query("SELECT pg_advisory_lock(918_273_648)")
            .execute(&mut *lock)
            .await
            .expect("take config test lock");
        let store = Arc::new(
            crate::store::KeyStore::new_postgres_with_time(&url, crate::BackendTime::system())
                .await
                .expect("open store"),
        );
        let mut plane = ControlPlane::for_tests_with_pg(Some("token"), pool.clone());
        plane.store = Some(store.clone());
        plane.materializer = Arc::new(super::super::ingest::PostgresMaterializer::new(store));
        Some((plane, pool, lock))
    }

    fn usage_batch(events: Vec<UsageEvent>) -> UsageBatch {
        UsageBatch {
            protocol_version: PROTOCOL_VERSION,
            message_id: format!("msg-{}", uuid::Uuid::new_v4().simple()),
            sent_at: rfc3339(Utc::now().timestamp()),
            message_type: UsageBatchType::UsageBatch,
            instance_id: "core-1".to_string(),
            payload: UsageBatchPayload {
                batch_id: format!("batch-{}", uuid::Uuid::new_v4().simple()),
                core_version: "0.3.0".to_string(),
                events,
            },
        }
    }

    /// A snapshot whose `refresh_after` has passed is reissued: control must not keep
    /// serving a revision built before a key or token was disabled.
    #[tokio::test]
    async fn a_snapshot_past_refresh_after_is_reissued() {
        let Some((plane, pool, _lock)) = pg_plane().await else {
            return;
        };
        let now = plane.now_ts();
        let issued = current(&plane).await.expect("issue snapshot");
        let refresh_after = parse_timestamp("refresh_after", &issued.snapshot.refresh_after)
            .expect("refresh_after");
        let expires_at =
            parse_timestamp("expires_at", &issued.snapshot.expires_at).expect("expires_at");
        assert!(refresh_after < expires_at);

        // Still inside the refresh window: the stored revision is served unchanged.
        let again = current(&plane).await.expect("serve snapshot");
        assert_eq!(again.revision, issued.revision);

        // Simulate the refresh point passing while the hard deadline is still ahead by
        // publishing a revision whose `refresh_after` is already behind us.
        let mut stale = issued.snapshot.clone();
        stale.revision = issued.revision + 1;
        stale.issued_at = rfc3339(now - 600);
        stale.refresh_after = rfc3339(now - 60);
        stale.expires_at = rfc3339(now + 600);
        stale.config_hash = compute_config_hash(&stale);
        publish(&plane, stale.clone()).await.expect("publish stale");

        let reissued = current(&plane).await.expect("reissue snapshot");
        assert_eq!(
            reissued.revision,
            stale.revision + 1,
            "a snapshot past refresh_after is replaced instead of served"
        );
        assert!(reissued.config_hash != stale.config_hash);

        // The fresh revision is served as-is on the next read.
        let served = current(&plane).await.expect("serve reissued");
        assert_eq!(served.revision, reissued.revision);

        // Leave no reissue window behind for the next test sharing this database.
        let _ = pool;
    }

    /// A key that becomes unselectable changes the served snapshot, so control reissues it
    /// from the existing key-health projection instead of waiting for `refresh_after`.
    #[tokio::test]
    async fn key_health_that_changes_selectability_reissues_the_snapshot() {
        let Some((plane, pool, _lock)) = pg_plane().await else {
            return;
        };
        let key_id = format!("key-{}", uuid::Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO core.api_keys (id, api_key, status, created_at, last_used_at) \
             VALUES ($1, $2, 'active', 0, 0) ON CONFLICT (id) DO NOTHING",
        )
        .bind(&key_id)
        .bind(format!("secret-{key_id}"))
        .execute(&pool)
        .await
        .expect("seed key");

        let before = current(&plane).await.expect("issue snapshot").revision;
        let batch = usage_batch(vec![UsageEvent::KeyHealth(
            hikari_protocol::KeyHealthEvent {
                event_id: format!("evt-{}", uuid::Uuid::new_v4().simple()),
                key_id: key_id.clone(),
                scope: None,
                outcome: crate::core::KEY_HEALTH_QUARANTINED.to_string(),
                cooldown_until: None,
                retry_after_secs: None,
                source_request_id: Some("core".to_string()),
            },
        )]);
        super::super::ingest::accept(&plane, batch)
            .await
            .expect("ingest key health");

        let after = current(&plane).await.expect("read snapshot").revision;
        assert!(
            after > before,
            "a quarantined key must not wait for refresh_after (before={before}, after={after})"
        );
        let stored = current(&plane).await.expect("read snapshot");
        assert!(
            stored
                .snapshot
                .keys
                .iter()
                .any(|key| key.id == key_id && key.status == crate::core::KEY_HEALTH_QUARANTINED),
            "the reissued snapshot reflects the quarantine"
        );
    }

    fn sample_snapshot() -> ConfigSnapshot {
        ConfigSnapshot {
            protocol_version: PROTOCOL_VERSION,
            config_schema_version: CONFIG_SCHEMA_VERSION,
            revision: 7,
            issued_at: "2026-12-03T00:00:00Z".to_string(),
            refresh_after: "2026-12-03T00:15:00Z".to_string(),
            expires_at: "2026-12-03T00:30:00Z".to_string(),
            signature: None,
            features: vec!["mcp".to_string()],
            lease_policy: LeasePolicy {
                grant_block_credits: 100,
                grant_block_raw_requests: 50,
                grant_block_business_calls: 50,
                lease_ttl_secs: 600,
                control_timeout_ms: 150,
            },
            tokens: Vec::new(),
            accounts: Vec::new(),
            keys: Vec::new(),
            settings: json!({}),
            routing: json!({}),
            upstream: json!({}),
            forward_proxy: None,
            retention: json!({}),
            affinity_epoch: 3,
            config_hash: String::new(),
        }
    }

    #[test]
    fn config_hash_is_stable_and_excludes_itself() {
        let mut first = sample_snapshot();
        first.config_hash = "sha256:stale".to_string();
        let second = sample_snapshot();
        assert_eq!(compute_config_hash(&first), compute_config_hash(&second));
    }

    #[test]
    fn config_hash_changes_with_content() {
        let base = sample_snapshot();
        let mut changed = sample_snapshot();
        changed.revision = 8;
        assert_ne!(compute_config_hash(&base), compute_config_hash(&changed));
    }

    #[test]
    fn etag_combines_revision_and_hash() {
        let stored = StoredConfig {
            revision: 7,
            config_hash: "sha256:abc".to_string(),
            affinity_epoch: 0,
            issued_at: 0,
            expires_at: 1,
            snapshot: sample_snapshot(),
        };
        assert_eq!(stored.etag(), "\"7-sha256:abc\"");
    }

    #[test]
    fn timestamps_round_trip() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(parse_timestamp("t", "1970-01-01T00:00:00Z").unwrap(), 0);
        assert!(parse_timestamp("t", "not-a-timestamp").is_err());
    }
}
