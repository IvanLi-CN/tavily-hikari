//! Cross-instance affinity bindings owned by the control plane.
//!
//! Four binding kinds are served: `mcp_session`, `api_route`, `http_project`, and
//! `research_request`. Every binding is keyed by `(kind, subject_hash)`, where
//! `subject_hash` is the opaque, owner-scoped key the core computes for the binding
//! subject. Control never needs the raw session/project/request id, so the existing
//! business tables are reused instead of introducing a duplicate fact table:
//!
//! - `mcp_session` -> `core.mcp_sessions.proxy_session_id`;
//! - `api_route` / `http_project` -> `core.http_project_api_key_affinity`
//!   (`owner_subject` is the kind label, so the two kinds cannot alias);
//! - `research_request` -> `core.research_requests.request_id`.
//!
//! Rows written here are control-authoritative and use a kind-scoped owner subject for the
//! project table. `resolve` also falls back to the caller's legacy owner-scoped row
//! (`user:<account>` / `token:<token_id>`) so a freshly split core still observes affinity
//! persisted by the coupled data plane. `invalidate` only touches the control-authoritative
//! rows.
//!
//! Invalidation commands are recorded in `control.core_affinity_invalidations`, keyed by a
//! caller-supplied monotonic `revision`: replaying the same revision with the same bindings
//! is idempotent, a lower revision is stale, and a reused revision with different bindings
//! is a conflict. Applying a command also raises `affinity_epoch` so heartbeat/config
//! propagation clears every core-side cache.

use hikari_protocol::{
    AffinityInvalidate, AffinityKind, AffinityObserveEvent, AffinityResolveRequest,
    AffinityResolveResponse, PROTOCOL_VERSION,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};

use super::{ControlError, ControlPlane};

/// Binding lifetime for observed rows that support expiry. Renewal never shortens a row.
const BINDING_TTL_SECS: i64 = 3600;
/// A replay inside the renewal window is a no-op, which keeps observe idempotent.
const RENEWAL_WINDOW_DIVISOR: i64 = 2;
const MAX_SUBJECT_HASH_LEN: usize = 256;
const MAX_INVALIDATE_BINDINGS: usize = 1000;
const INVALIDATE_LOCK_KEY: &str = "hikari-control:affinity:invalidate";

/// Response body for an accepted observe event.
#[derive(Debug, Serialize)]
pub(crate) struct ObserveAck {
    pub protocol_version: u32,
    pub event_id: String,
    pub binding_revision: i64,
    pub expires_at: Option<i64>,
}

/// Response body for an applied (or replayed) invalidation command.
#[derive(Debug, Serialize)]
pub(crate) struct InvalidateAck {
    pub protocol_version: u32,
    pub revision: u64,
    pub applied: bool,
    pub invalidated: usize,
}

/// Result of an authoritative binding lookup.
#[derive(Debug)]
enum Lookup {
    Found {
        key_id: String,
        revision: i64,
        expires_at: Option<i64>,
    },
    Forbidden,
    Expired,
    Revoked,
    Missing,
}

pub(crate) async fn resolve(
    plane: &ControlPlane,
    request: AffinityResolveRequest,
) -> Result<AffinityResolveResponse, ControlError> {
    if request.protocol_version != PROTOCOL_VERSION {
        return Err(ControlError::incompatible_version(request.protocol_version));
    }
    if request.request_id.trim().is_empty() {
        return Err(ControlError::invalid_payload(
            "request_id must not be empty",
        ));
    }
    if request.instance_id.trim().is_empty() {
        return Err(ControlError::invalid_payload(
            "instance_id must not be empty",
        ));
    }
    if request.token_id.trim().is_empty() {
        return Err(ControlError::invalid_payload("token_id must not be empty"));
    }
    let subject = validate_subject(&request.binding.subject_hash)?;

    let now = plane.now_ts();
    let pool = plane.pg()?;
    let kind = request.binding.kind;
    let lookup = match kind {
        AffinityKind::McpSession => {
            resolve_mcp_session(
                pool,
                subject,
                request.token_id.trim(),
                request.account_id.as_deref(),
                now,
            )
            .await?
        }
        AffinityKind::ResearchRequest => resolve_research_request(pool, subject, now).await?,
        AffinityKind::ApiRoute | AffinityKind::HttpProject => {
            resolve_project_binding(pool, kind, subject, legacy_owner(&request), now).await?
        }
    };

    let (found, key_id, binding_revision, expires_at, reason) = match lookup {
        Lookup::Found {
            key_id,
            revision,
            expires_at,
        } => (true, Some(key_id), Some(revision), expires_at, None),
        Lookup::Expired => (false, None, None, None, Some("expired".to_string())),
        Lookup::Revoked => (false, None, None, None, Some("revoked".to_string())),
        Lookup::Forbidden => (false, None, None, None, Some("forbidden".to_string())),
        Lookup::Missing => (false, None, None, None, Some("not_found".to_string())),
    };

    Ok(AffinityResolveResponse {
        protocol_version: PROTOCOL_VERSION,
        request_id: request.request_id,
        found,
        key_id,
        binding_revision,
        expires_at,
        reason,
    })
}

pub(crate) async fn observe(
    plane: &ControlPlane,
    event: AffinityObserveEvent,
) -> Result<ObserveAck, ControlError> {
    if event.event_id.trim().is_empty() {
        return Err(ControlError::invalid_payload("event_id must not be empty"));
    }
    if event.key_id.trim().is_empty() {
        return Err(ControlError::invalid_payload("key_id must not be empty"));
    }
    let kind = parse_kind(&event.binding_kind)?;
    let subject = validate_subject(&event.subject_hash)?;
    let key_id = event.key_id.trim();

    let now = plane.now_ts();
    let pool = plane.pg()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| ControlError::database("begin affinity observe", error))?;

    let (binding_revision, expires_at) = match kind {
        AffinityKind::McpSession => {
            observe_mcp_session(
                &mut tx,
                subject,
                key_id,
                event.owner_token_id.as_deref(),
                event.owner_account_id.as_deref(),
                now,
            )
            .await?
        }
        AffinityKind::ResearchRequest => {
            observe_research_request(&mut tx, subject, key_id, now).await?
        }
        AffinityKind::ApiRoute | AffinityKind::HttpProject => {
            observe_project_binding(&mut tx, kind, subject, key_id, now).await?
        }
    };

    tx.commit()
        .await
        .map_err(|error| ControlError::database("commit affinity observe", error))?;

    Ok(ObserveAck {
        protocol_version: PROTOCOL_VERSION,
        event_id: event.event_id,
        binding_revision,
        expires_at,
    })
}

/// Projects one affinity observation delivered through the usage spool.
///
/// The marker is claimed in the same transaction as the binding upsert, so a replayed
/// event is a no-op. Returns `false` when the event was already projected.
pub(crate) async fn materialize_observe(
    store: &crate::store::KeyStore,
    event: &AffinityObserveEvent,
    batch_id: &str,
) -> Result<bool, ControlError> {
    if event.event_id.trim().is_empty() {
        return Err(ControlError::invalid_payload("event_id must not be empty"));
    }
    if event.key_id.trim().is_empty() {
        return Err(ControlError::invalid_payload("key_id must not be empty"));
    }
    let kind = parse_kind(&event.binding_kind)?;
    let subject = validate_subject(&event.subject_hash)?;
    let key_id = event.key_id.trim();

    let now = store.backend_time.now_ts();
    let pool = store
        .pg()
        .map_err(|error| ControlError::internal("affinity materialization", error))?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| ControlError::database("begin affinity materialization", error))?;
    let inserted = sqlx::query(
        "INSERT INTO control.core_usage_materializations \
         (event_id, kind, batch_id, materialized_at) \
         VALUES ($1, $2, $3, $4) ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(event.event_id.trim())
    .bind("affinity_observe")
    .bind(batch_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|error| ControlError::database("claim affinity materialization", error))?
    .rows_affected()
        > 0;
    if !inserted {
        tx.rollback().await.ok();
        return Ok(false);
    }
    match kind {
        AffinityKind::McpSession => {
            observe_mcp_session(
                &mut tx,
                subject,
                key_id,
                event.owner_token_id.as_deref(),
                event.owner_account_id.as_deref(),
                now,
            )
            .await?
        }
        AffinityKind::ResearchRequest => {
            observe_research_request(&mut tx, subject, key_id, now).await?
        }
        AffinityKind::ApiRoute | AffinityKind::HttpProject => {
            observe_project_binding(&mut tx, kind, subject, key_id, now).await?
        }
    };
    tx.commit()
        .await
        .map_err(|error| ControlError::database("commit affinity materialization", error))?;
    Ok(true)
}

pub(crate) async fn invalidate(
    plane: &ControlPlane,
    request: AffinityInvalidate,
) -> Result<InvalidateAck, ControlError> {
    if request.protocol_version != PROTOCOL_VERSION {
        return Err(ControlError::incompatible_version(request.protocol_version));
    }
    if request.revision == 0 {
        return Err(ControlError::invalid_payload(
            "revision must be greater than zero",
        ));
    }
    if request.revision > i64::MAX as u64 {
        return Err(ControlError::invalid_payload("revision is out of range"));
    }
    if request.bindings.len() > MAX_INVALIDATE_BINDINGS {
        return Err(ControlError::invalid_payload(format!(
            "invalidate exceeds {MAX_INVALIDATE_BINDINGS} bindings"
        )));
    }

    let mut canonical = Vec::with_capacity(request.bindings.len());
    for binding in &request.bindings {
        let subject = validate_subject(&binding.subject_hash)?;
        canonical.push((kind_label(binding.kind).to_string(), subject.to_string()));
    }
    canonical.sort();
    canonical.dedup();

    let bindings_hash = bindings_digest(&canonical);
    let bindings_json = serde_json::to_value(&canonical)
        .map_err(|error| ControlError::internal("serialize affinity bindings", error))?;

    let pool = plane.pg()?;
    let now = plane.now_ts();
    let revision = request.revision as i64;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| ControlError::database("begin affinity invalidate", error))?;

    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(INVALIDATE_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .map_err(|error| ControlError::database("lock affinity invalidation", error))?;

    let latest = sqlx::query_as::<_, (i64, String, i32)>(
        "SELECT revision, bindings_sha256, invalidated \
         FROM control.core_affinity_invalidations \
         ORDER BY revision DESC LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| ControlError::database("read affinity revision", error))?;

    if let Some((latest_revision, latest_hash, invalidated)) = latest {
        if request.revision < latest_revision as u64 {
            return Err(ControlError::stale_revision(format!(
                "affinity revision {} is stale; latest applied revision is {}",
                request.revision, latest_revision
            )));
        }
        if request.revision == latest_revision as u64 {
            if latest_hash != bindings_hash {
                return Err(ControlError::revision_conflict(request.revision));
            }
            tx.rollback().await.ok();
            return Ok(InvalidateAck {
                protocol_version: PROTOCOL_VERSION,
                revision: request.revision,
                applied: false,
                invalidated: invalidated.max(0) as usize,
            });
        }
    }

    let mut invalidated = 0usize;
    for (kind, subject) in &canonical {
        invalidated += invalidate_binding(&mut tx, kind, subject, now).await?;
    }

    sqlx::query(
        "INSERT INTO control.core_affinity_invalidations \
         (revision, bindings, bindings_sha256, invalidated, applied_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(revision)
    .bind(bindings_json)
    .bind(&bindings_hash)
    .bind(invalidated as i32)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|error| ControlError::database("record affinity invalidation", error))?;

    sqlx::query(
        "UPDATE control.core_control_state \
         SET affinity_epoch = GREATEST(affinity_epoch, $1), updated_at = $2 \
         WHERE singleton = 1",
    )
    .bind(revision)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|error| ControlError::database("raise affinity epoch", error))?;

    tx.commit()
        .await
        .map_err(|error| ControlError::database("commit affinity invalidate", error))?;

    Ok(InvalidateAck {
        protocol_version: PROTOCOL_VERSION,
        revision: request.revision,
        applied: true,
        invalidated,
    })
}

async fn resolve_mcp_session(
    pool: &PgPool,
    subject: &str,
    caller_token: &str,
    caller_account: Option<&str>,
    now: i64,
) -> Result<Lookup, ControlError> {
    let row = sqlx::query_as::<
        _,
        (
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
            i64,
            Option<i64>,
        ),
    >(
        "SELECT upstream_key_id, auth_token_id, user_id, updated_at, expires_at, revoked_at \
         FROM core.mcp_sessions \
         WHERE proxy_session_id = $1 OR routing_subject_hash = $1 \
         ORDER BY (proxy_session_id = $1) DESC, updated_at DESC \
         LIMIT 1",
    )
    .bind(subject)
    .fetch_optional(pool)
    .await
    .map_err(|error| ControlError::database("resolve mcp session affinity", error))?;

    Ok(match row {
        None => Lookup::Missing,
        Some((None, _, _, _, _, _)) => Lookup::Missing,
        Some((Some(key_id), owner_token, owner_account, revision, expires_at, revoked_at)) => {
            if revoked_at.is_some() {
                Lookup::Revoked
            } else if expires_at <= now {
                Lookup::Expired
            } else if !binding_owner_matches(
                owner_token.as_deref(),
                owner_account.as_deref(),
                caller_token,
                caller_account,
            ) {
                Lookup::Forbidden
            } else {
                Lookup::Found {
                    key_id,
                    revision,
                    expires_at: Some(expires_at),
                }
            }
        }
    })
}

/// A stored binding may only be resolved by the token that observed it. Legacy rows with
/// no recorded owner cannot prove an owner and are allowed so a freshly split core can
/// still recover sessions persisted before observations carried owner fields.
fn binding_owner_matches(
    stored_token: Option<&str>,
    stored_account: Option<&str>,
    caller_token: &str,
    caller_account: Option<&str>,
) -> bool {
    if let Some(owner) = stored_token {
        return owner == caller_token.trim();
    }
    if let Some(owner) = stored_account {
        return caller_account.is_some_and(|account| account.trim() == owner);
    }
    true
}

async fn resolve_research_request(
    pool: &PgPool,
    subject: &str,
    now: i64,
) -> Result<Lookup, ControlError> {
    let row = sqlx::query_as::<_, (String, i64, i64)>(
        "SELECT key_id, updated_at, expires_at \
         FROM core.research_requests WHERE request_id = $1",
    )
    .bind(subject)
    .fetch_optional(pool)
    .await
    .map_err(|error| ControlError::database("resolve research affinity", error))?;

    Ok(match row {
        None => Lookup::Missing,
        Some((_, _, expires_at)) if expires_at <= now => Lookup::Expired,
        Some((key_id, revision, expires_at)) => Lookup::Found {
            key_id,
            revision,
            expires_at: Some(expires_at),
        },
    })
}

async fn resolve_project_binding(
    pool: &PgPool,
    kind: AffinityKind,
    subject: &str,
    legacy_owner: Option<String>,
    _now: i64,
) -> Result<Lookup, ControlError> {
    let owner = kind_label(kind);
    if let Some((key_id, revision)) = fetch_project_binding(pool, owner, subject).await? {
        return Ok(Lookup::Found {
            key_id,
            revision,
            expires_at: None,
        });
    }
    if let Some(legacy_owner) = legacy_owner
        && legacy_owner != owner
        && let Some((key_id, revision)) =
            fetch_project_binding(pool, &legacy_owner, subject).await?
    {
        return Ok(Lookup::Found {
            key_id,
            revision,
            expires_at: None,
        });
    }
    Ok(Lookup::Missing)
}

async fn fetch_project_binding(
    pool: &PgPool,
    owner_subject: &str,
    subject: &str,
) -> Result<Option<(String, i64)>, ControlError> {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT api_key_id, updated_at \
         FROM core.http_project_api_key_affinity \
         WHERE owner_subject = $1 AND project_id_hash = $2",
    )
    .bind(owner_subject)
    .bind(subject)
    .fetch_optional(pool)
    .await
    .map_err(|error| ControlError::database("resolve project affinity", error))
}

async fn observe_mcp_session(
    tx: &mut Transaction<'_, Postgres>,
    subject: &str,
    key_id: &str,
    owner_token: Option<&str>,
    owner_account: Option<&str>,
    now: i64,
) -> Result<(i64, Option<i64>), ControlError> {
    let existing = sqlx::query_as::<
        _,
        (
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
            i64,
            Option<i64>,
        ),
    >(
        "SELECT upstream_key_id, auth_token_id, user_id, updated_at, expires_at, revoked_at \
         FROM core.mcp_sessions WHERE proxy_session_id = $1 FOR UPDATE",
    )
    .bind(subject)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| ControlError::database("load mcp session binding", error))?;

    if let Some((_, stored_token, stored_account, _, _, _)) = existing.as_ref()
        && observed_owner_conflicts(
            stored_token.as_deref(),
            stored_account.as_deref(),
            owner_token,
            owner_account,
        )
    {
        let (_, _, _, revision, expires_at, _) = existing.as_ref().expect("checked above");
        return Ok((*revision, Some(*expires_at)));
    }

    let renewal_floor = now + BINDING_TTL_SECS / RENEWAL_WINDOW_DIVISOR;
    let observes_owner = owner_token.is_some() || owner_account.is_some();
    if let Some((Some(existing_key), stored_token, stored_account, revision, expires_at, None)) =
        existing
        && existing_key == key_id
        && expires_at > renewal_floor
        && (!observes_owner || stored_token.is_some() || stored_account.is_some())
    {
        return Ok((revision, Some(expires_at)));
    }

    let expires_at = now + BINDING_TTL_SECS;
    sqlx::query(
        "INSERT INTO core.mcp_sessions \
         (proxy_session_id, upstream_key_id, auth_token_id, user_id, gateway_mode, \
          experiment_variant, routing_subject_hash, created_at, updated_at, expires_at) \
         VALUES ($1, $2, $3, $4, 'upstream_mcp', 'control', $1, $5, $5, $6) \
         ON CONFLICT (proxy_session_id) DO UPDATE SET \
            upstream_key_id = excluded.upstream_key_id, \
            auth_token_id = COALESCE(core.mcp_sessions.auth_token_id, excluded.auth_token_id), \
            user_id = COALESCE(core.mcp_sessions.user_id, excluded.user_id), \
            routing_subject_hash = \
                COALESCE(core.mcp_sessions.routing_subject_hash, excluded.routing_subject_hash), \
            updated_at = excluded.updated_at, \
            expires_at = GREATEST(core.mcp_sessions.expires_at, excluded.expires_at), \
            revoked_at = NULL, \
            revoke_reason = NULL",
    )
    .bind(subject)
    .bind(key_id)
    .bind(owner_token.map(str::trim).filter(|owner| !owner.is_empty()))
    .bind(
        owner_account
            .map(str::trim)
            .filter(|owner| !owner.is_empty()),
    )
    .bind(now)
    .bind(expires_at)
    .execute(&mut **tx)
    .await
    .map_err(|error| ControlError::database("upsert mcp session affinity", error))?;

    Ok((now, Some(expires_at)))
}

fn observed_owner_conflicts(
    stored_token: Option<&str>,
    stored_account: Option<&str>,
    observed_token: Option<&str>,
    observed_account: Option<&str>,
) -> bool {
    if let Some(stored) = stored_token
        && let Some(observed) = observed_token
    {
        return stored != observed.trim();
    }
    if let Some(stored) = stored_account
        && let Some(observed) = observed_account
    {
        return stored != observed.trim();
    }
    false
}

async fn observe_research_request(
    tx: &mut Transaction<'_, Postgres>,
    subject: &str,
    key_id: &str,
    now: i64,
) -> Result<(i64, Option<i64>), ControlError> {
    let existing = sqlx::query_as::<_, (String, i64, i64)>(
        "SELECT key_id, updated_at, expires_at \
         FROM core.research_requests WHERE request_id = $1 FOR UPDATE",
    )
    .bind(subject)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| ControlError::database("load research affinity", error))?;

    let renewal_floor = now + BINDING_TTL_SECS / RENEWAL_WINDOW_DIVISOR;
    if let Some((existing_key, revision, expires_at)) = existing
        && existing_key == key_id
        && expires_at > renewal_floor
    {
        return Ok((revision, Some(expires_at)));
    }

    let expires_at = now + BINDING_TTL_SECS;
    sqlx::query(
        "INSERT INTO core.research_requests \
         (request_id, key_id, token_id, expires_at, created_at, updated_at) \
         VALUES ($1, $2, '', $3, $4, $4) \
         ON CONFLICT (request_id) DO UPDATE SET \
            key_id = excluded.key_id, \
            updated_at = excluded.updated_at, \
            expires_at = GREATEST(core.research_requests.expires_at, excluded.expires_at)",
    )
    .bind(subject)
    .bind(key_id)
    .bind(expires_at)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(|error| ControlError::database("upsert research affinity", error))?;

    Ok((now, Some(expires_at)))
}

async fn observe_project_binding(
    tx: &mut Transaction<'_, Postgres>,
    kind: AffinityKind,
    subject: &str,
    key_id: &str,
    now: i64,
) -> Result<(i64, Option<i64>), ControlError> {
    let owner = kind_label(kind);
    let existing = sqlx::query_as::<_, (String, i64)>(
        "SELECT api_key_id, updated_at \
         FROM core.http_project_api_key_affinity \
         WHERE owner_subject = $1 AND project_id_hash = $2 FOR UPDATE",
    )
    .bind(owner)
    .bind(subject)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| ControlError::database("load project affinity", error))?;

    if let Some((existing_key, revision)) = existing
        && existing_key == key_id
    {
        return Ok((revision, None));
    }

    sqlx::query(
        "INSERT INTO core.http_project_api_key_affinity \
         (owner_subject, project_id_hash, api_key_id, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $4) \
         ON CONFLICT (owner_subject, project_id_hash) DO UPDATE SET \
            api_key_id = excluded.api_key_id, \
            updated_at = excluded.updated_at",
    )
    .bind(owner)
    .bind(subject)
    .bind(key_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(|error| ControlError::database("upsert project affinity", error))?;

    Ok((now, None))
}

async fn invalidate_binding(
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    subject: &str,
    now: i64,
) -> Result<usize, ControlError> {
    let result = if kind == kind_label(AffinityKind::McpSession) {
        sqlx::query(
            "UPDATE core.mcp_sessions \
             SET revoked_at = $2, revoke_reason = 'affinity_invalidated', updated_at = $2 \
             WHERE proxy_session_id = $1 AND revoked_at IS NULL",
        )
        .bind(subject)
        .bind(now)
        .execute(&mut **tx)
        .await
    } else if kind == kind_label(AffinityKind::ResearchRequest) {
        sqlx::query("DELETE FROM core.research_requests WHERE request_id = $1")
            .bind(subject)
            .execute(&mut **tx)
            .await
    } else {
        sqlx::query(
            "DELETE FROM core.http_project_api_key_affinity \
             WHERE owner_subject = $1 AND project_id_hash = $2",
        )
        .bind(kind)
        .bind(subject)
        .execute(&mut **tx)
        .await
    };

    result
        .map(|outcome| outcome.rows_affected() as usize)
        .map_err(|error| ControlError::database("invalidate affinity binding", error))
}

fn validate_subject(raw: &str) -> Result<&str, ControlError> {
    let subject = raw.trim();
    if subject.is_empty() {
        return Err(ControlError::invalid_payload(
            "subject_hash must not be empty",
        ));
    }
    if subject.len() > MAX_SUBJECT_HASH_LEN {
        return Err(ControlError::invalid_payload(format!(
            "subject_hash exceeds {MAX_SUBJECT_HASH_LEN} bytes"
        )));
    }
    if subject.chars().any(char::is_control) {
        return Err(ControlError::invalid_payload(
            "subject_hash must not contain control characters",
        ));
    }
    Ok(subject)
}

fn parse_kind(raw: &str) -> Result<AffinityKind, ControlError> {
    match raw.trim() {
        "mcp_session" => Ok(AffinityKind::McpSession),
        "api_route" => Ok(AffinityKind::ApiRoute),
        "http_project" => Ok(AffinityKind::HttpProject),
        "research_request" => Ok(AffinityKind::ResearchRequest),
        other => Err(ControlError::invalid_payload(format!(
            "unknown affinity binding kind {other:?}"
        ))),
    }
}

fn kind_label(kind: AffinityKind) -> &'static str {
    match kind {
        AffinityKind::McpSession => "mcp_session",
        AffinityKind::ApiRoute => "api_route",
        AffinityKind::HttpProject => "http_project",
        AffinityKind::ResearchRequest => "research_request",
    }
}

fn legacy_owner(request: &AffinityResolveRequest) -> Option<String> {
    if let Some(account_id) = request
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(format!("user:{account_id}"));
    }
    let token_id = request.token_id.trim();
    (!token_id.is_empty()).then(|| format!("token:{token_id}"))
}

fn bindings_digest(canonical: &[(String, String)]) -> String {
    let mut hasher = Sha256::new();
    for (kind, subject) in canonical {
        hasher.update(kind.as_bytes());
        hasher.update([0]);
        hasher.update(subject.as_bytes());
        hasher.update([0xff]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use hikari_protocol::AffinityBinding;

    fn resolve_request(kind: AffinityKind, subject: &str) -> AffinityResolveRequest {
        AffinityResolveRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: "req-1".to_string(),
            instance_id: "core-1".to_string(),
            snapshot_revision: 1,
            token_id: "tok-1".to_string(),
            account_id: Some("usr-1".to_string()),
            binding: AffinityBinding {
                kind,
                subject_hash: subject.to_string(),
            },
        }
    }

    fn observe_event(kind: &str, subject: &str, key_id: &str) -> AffinityObserveEvent {
        AffinityObserveEvent {
            event_id: format!("evt-{subject}"),
            binding_kind: kind.to_string(),
            subject_hash: subject.to_string(),
            key_id: key_id.to_string(),
            observed_at: "2026-12-04T00:00:00Z".to_string(),
            owner_token_id: None,
            owner_account_id: None,
            source_request_id: None,
        }
    }

    fn unique_subject() -> String {
        format!("sha256:{}", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn subject_validation_rejects_empty_oversized_and_control_characters() {
        for bad in ["", "   ", &"x".repeat(MAX_SUBJECT_HASH_LEN + 1), "bad\nkey"] {
            let error = validate_subject(bad).expect_err("invalid subject must fail");
            assert_eq!(error.code(), "invalid_payload");
        }
        assert_eq!(validate_subject(" sha256:abc ").unwrap(), "sha256:abc");
    }

    #[test]
    fn kind_parsing_covers_every_v1_binding() {
        for kind in [
            AffinityKind::McpSession,
            AffinityKind::ApiRoute,
            AffinityKind::HttpProject,
            AffinityKind::ResearchRequest,
        ] {
            assert_eq!(parse_kind(kind_label(kind)).unwrap(), kind);
        }
        assert_eq!(
            parse_kind("forward_proxy")
                .expect_err("unknown kind must fail")
                .code(),
            "invalid_payload"
        );
    }

    #[test]
    fn legacy_owner_prefers_the_account() {
        let mut request = resolve_request(AffinityKind::HttpProject, "p1");
        assert_eq!(legacy_owner(&request).as_deref(), Some("user:usr-1"));
        request.account_id = None;
        assert_eq!(legacy_owner(&request).as_deref(), Some("token:tok-1"));
    }

    #[test]
    fn binding_digest_is_order_independent_and_deduplicated() {
        let mut left = vec![
            ("http_project".to_string(), "a".to_string()),
            ("api_route".to_string(), "b".to_string()),
        ];
        let mut right = vec![
            ("api_route".to_string(), "b".to_string()),
            ("api_route".to_string(), "b".to_string()),
            ("http_project".to_string(), "a".to_string()),
        ];
        left.sort();
        right.sort();
        right.dedup();
        assert_eq!(left, right);
        assert_eq!(bindings_digest(&left), bindings_digest(&right));
    }

    #[tokio::test]
    async fn resolve_requires_protocol_identity_and_token() {
        let plane = ControlPlane::for_tests(Some("token"));
        let mut request = resolve_request(AffinityKind::McpSession, "sha256:a");
        request.protocol_version = PROTOCOL_VERSION + 1;
        assert_eq!(
            resolve(&plane, request)
                .await
                .expect_err("version must fail")
                .code(),
            "incompatible_version"
        );

        let mut request = resolve_request(AffinityKind::McpSession, "sha256:a");
        request.instance_id = " ".to_string();
        assert_eq!(
            resolve(&plane, request)
                .await
                .expect_err("instance must fail")
                .code(),
            "invalid_payload"
        );

        let mut request = resolve_request(AffinityKind::McpSession, "sha256:a");
        request.token_id.clear();
        assert_eq!(
            resolve(&plane, request)
                .await
                .expect_err("token must fail")
                .code(),
            "invalid_payload"
        );
    }

    #[tokio::test]
    async fn observe_rejects_unknown_kinds_before_storage() {
        let plane = ControlPlane::for_tests(Some("token"));
        let error = observe(&plane, observe_event("bogus", "sha256:a", "key-1"))
            .await
            .expect_err("unknown kind must fail");
        assert_eq!(error.code(), "invalid_payload");
    }

    #[tokio::test]
    async fn affinity_without_postgres_reports_unavailable() {
        let plane = ControlPlane::for_tests(Some("token"));
        let error = resolve(
            &plane,
            resolve_request(AffinityKind::McpSession, "sha256:a"),
        )
        .await
        .expect_err("no pg must fail");
        assert_eq!(error.code(), "unavailable");
    }

    // PostgreSQL coverage. Skipped (with a printed note) when TAVILY_TEST_PG_URL is unset.

    struct PgFixture {
        plane: ControlPlane,
        pool: PgPool,
        _lock: sqlx::pool::PoolConnection<Postgres>,
    }

    async fn pg_fixture() -> Option<PgFixture> {
        let pool = crate::tests::support::open_pg_test_pool().await?;
        let mut lock = pool.acquire().await.expect("acquire affinity test lock");
        sqlx::query("SELECT pg_advisory_lock(918_273_647)")
            .execute(&mut *lock)
            .await
            .expect("take affinity test lock");
        Some(PgFixture {
            plane: ControlPlane::for_tests_with_pg(Some("token"), pool.clone()),
            pool,
            _lock: lock,
        })
    }

    async fn next_revision(pool: &PgPool) -> u64 {
        let latest: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(revision), 0)::bigint FROM control.core_affinity_invalidations",
        )
        .fetch_one(pool)
        .await
        .expect("read affinity revision");
        (latest as u64) + 1
    }

    /// Affinity rows reference `core.api_keys`; tests must seed every key they observe.
    async fn seed_key(pool: &PgPool, key_id: &str) {
        sqlx::query(
            "INSERT INTO core.api_keys (id, api_key, status, created_at, last_used_at) \
             VALUES ($1, $2, 'active', 0, 0) ON CONFLICT (id) DO NOTHING",
        )
        .bind(key_id)
        .bind(format!("secret-{key_id}"))
        .execute(pool)
        .await
        .expect("seed api key");
    }

    async fn assert_found(plane: &ControlPlane, kind: AffinityKind, subject: &str, key: &str) {
        let response = resolve(plane, resolve_request(kind, subject))
            .await
            .expect("resolve binding");
        assert!(response.found, "{kind:?} should resolve");
        assert_eq!(response.key_id.as_deref(), Some(key));
        assert!(response.binding_revision.is_some());
        assert!(response.reason.is_none());
    }

    #[tokio::test]
    async fn observe_resolve_and_invalidate_roundtrip_every_kind() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        let plane = &fixture.plane;
        let kinds = [
            ("mcp_session", AffinityKind::McpSession),
            ("api_route", AffinityKind::ApiRoute),
            ("http_project", AffinityKind::HttpProject),
            ("research_request", AffinityKind::ResearchRequest),
        ];

        let mut bindings = Vec::new();
        for (label, kind) in kinds {
            let subject = unique_subject();
            let key = format!("key-{label}");
            seed_key(&fixture.pool, &key).await;
            let ack = observe(plane, observe_event(label, &subject, &key))
                .await
                .expect("observe binding");
            assert!(ack.binding_revision > 0);
            assert_found(plane, kind, &subject, &key).await;
            bindings.push(AffinityBinding {
                kind,
                subject_hash: subject,
            });
        }

        let revision = next_revision(&fixture.pool).await;
        let ack = invalidate(
            plane,
            AffinityInvalidate {
                protocol_version: PROTOCOL_VERSION,
                revision,
                bindings: bindings.clone(),
            },
        )
        .await
        .expect("invalidate bindings");
        assert!(ack.applied);
        assert_eq!(ack.invalidated, 4);

        for binding in bindings {
            let response = resolve(plane, resolve_request(binding.kind, &binding.subject_hash))
                .await
                .expect("resolve after invalidate");
            assert!(!response.found, "{:?} should be invalidated", binding.kind);
        }
    }

    #[tokio::test]
    async fn observe_is_idempotent_for_every_kind() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        let plane = &fixture.plane;
        for label in [
            "mcp_session",
            "api_route",
            "http_project",
            "research_request",
        ] {
            let subject = unique_subject();
            let key = format!("key-{label}");
            seed_key(&fixture.pool, &key).await;
            let first = observe(plane, observe_event(label, &subject, &key))
                .await
                .expect("first observe");
            let second = observe(plane, observe_event(label, &subject, &key))
                .await
                .expect("second observe");
            assert_eq!(
                first.binding_revision, second.binding_revision,
                "{label} replay must not advance the revision"
            );
            assert_eq!(first.expires_at, second.expires_at);
        }
    }

    /// A locally revoked session must not come back once its tombstone ages out: control
    /// still holds the row, so the core has to publish the revocation.
    #[tokio::test]
    async fn a_revoked_session_does_not_resurrect_after_the_local_tombstone_ages_out() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        let plane = std::sync::Arc::new(ControlPlane::for_tests_with_pg(
            Some("token"),
            fixture.pool.clone(),
        ));
        let server = control_stub(plane.clone()).await;
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = crate::core::CoreRuntime::open({
            let mut config =
                crate::core::CoreRuntimeConfig::offline(dir.path().to_path_buf(), "instance-1");
            config.control_url = Some(server);
            config.control_token = Some("token".to_string());
            config
        })
        .expect("runtime");
        // A core publishes one revision above the newest epoch it has seen, which it learns
        // from a heartbeat or snapshot; control rejects a revision it already applied.
        let epoch: i64 = sqlx::query_scalar(
            "SELECT GREATEST( \
                 COALESCE((SELECT affinity_epoch FROM control.core_control_state \
                           WHERE singleton = 1), 0), \
                 COALESCE((SELECT MAX(revision) FROM control.core_affinity_invalidations), 0) \
             )::bigint",
        )
        .fetch_one(&fixture.pool)
        .await
        .expect("read affinity epoch");
        runtime.apply_heartbeat_response(&hikari_protocol::HeartbeatResponse {
            protocol_version: PROTOCOL_VERSION,
            desired_state: hikari_protocol::DesiredState::Active,
            drain_deadline: None,
            config_revision: 0,
            affinity_epoch: epoch.max(0) as u64,
            retry_after_secs: 0,
        });
        let subject = unique_subject();
        let now = chrono::Utc::now().timestamp();
        seed_key(&fixture.pool, "key-revoked").await;
        let mut event = observe_event("mcp_session", &subject, "key-revoked");
        event.owner_token_id = Some("tok-1".to_string());
        observe(&fixture.plane, event).await.expect("observe");
        assert_found(
            &fixture.plane,
            AffinityKind::McpSession,
            &subject,
            "key-revoked",
        )
        .await;

        // The record outlives the tombstone, so the tombstone is what expires first.
        runtime.put_mcp_session(crate::McpSessionBinding {
            proxy_session_id: subject.clone(),
            upstream_session_id: Some("upstream-1".to_string()),
            upstream_key_id: Some("key-revoked".to_string()),
            auth_token_id: Some("tok-1".to_string()),
            user_id: Some("usr-1".to_string()),
            protocol_version: Some("2025-06-18".to_string()),
            last_event_id: None,
            gateway_mode: crate::MCP_GATEWAY_MODE_UPSTREAM.to_string(),
            experiment_variant: crate::MCP_EXPERIMENT_VARIANT_CONTROL.to_string(),
            ab_bucket: None,
            routing_subject_hash: None,
            fallback_reason: None,
            rate_limited_until: None,
            last_rate_limited_at: None,
            last_rate_limit_reason: None,
            created_at: now,
            updated_at: now,
            expires_at: now + 86_400,
            revoked_at: None,
            revoke_reason: None,
        });
        assert!(runtime.revoke_mcp_session(&subject, "pinned_key_unavailable", now));
        runtime
            .send_session_revocation(&subject)
            .await
            .expect("publish the revocation");

        // Control now answers `revoked` instead of serving the row.
        let response = resolve(
            &fixture.plane,
            resolve_request(AffinityKind::McpSession, &subject),
        )
        .await
        .expect("resolve revoked session");
        assert!(!response.found);
        assert_eq!(response.reason.as_deref(), Some("revoked"));

        // Age the tombstone out and resolve again: the session must not come back.
        let later = now + crate::core::sessions::MCP_SESSION_TOMBSTONE_SECS + 1;
        assert_eq!(runtime.prune_mcp_sessions(later), 1);
        assert!(!runtime.knows_mcp_session(&subject, later));
        assert!(
            runtime
                .recover_mcp_session(&subject, Some("tok-1"))
                .await
                .is_none(),
            "an aged-out tombstone must not resurrect a revoked session"
        );
    }

    /// A control stub that answers resolve and invalidate through the real handlers.
    async fn control_stub(plane: std::sync::Arc<ControlPlane>) -> String {
        async fn resolve_route(
            axum::extract::State(plane): axum::extract::State<std::sync::Arc<ControlPlane>>,
            axum::Json(request): axum::Json<AffinityResolveRequest>,
        ) -> axum::Json<AffinityResolveResponse> {
            axum::Json(resolve(&plane, request).await.expect("resolve"))
        }
        async fn invalidate_route(
            axum::extract::State(plane): axum::extract::State<std::sync::Arc<ControlPlane>>,
            axum::Json(request): axum::Json<AffinityInvalidate>,
        ) -> axum::Json<serde_json::Value> {
            let ack = invalidate(&plane, request).await.expect("invalidate");
            axum::Json(serde_json::json!({
                "protocol_version": ack.protocol_version,
                "revision": ack.revision,
                "applied": ack.applied,
                "invalidated": ack.invalidated,
            }))
        }
        let app = axum::Router::new()
            .route(
                "/internal/v1/affinity/resolve",
                axum::routing::post(resolve_route),
            )
            .route(
                "/internal/v1/affinity/invalidate",
                axum::routing::post(invalidate_route),
            )
            .with_state(plane);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("control stub");
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn expired_mcp_binding_is_reported_as_expired() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        let subject = unique_subject();
        let now = chrono::Utc::now().timestamp();
        seed_key(&fixture.pool, "key-old").await;
        sqlx::query(
            "INSERT INTO core.mcp_sessions \
             (proxy_session_id, upstream_key_id, gateway_mode, experiment_variant, \
              created_at, updated_at, expires_at) \
             VALUES ($1, 'key-old', 'upstream_mcp', 'control', $2, $2, $3)",
        )
        .bind(&subject)
        .bind(now - 120)
        .bind(now - 60)
        .execute(&fixture.pool)
        .await
        .expect("seed expired session");

        let response = resolve(
            &fixture.plane,
            resolve_request(AffinityKind::McpSession, &subject),
        )
        .await
        .expect("resolve expired session");
        assert!(!response.found);
        assert_eq!(response.reason.as_deref(), Some("expired"));
    }

    #[tokio::test]
    async fn mcp_session_resolution_requires_the_observing_owner() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        let plane = &fixture.plane;
        let subject = unique_subject();
        seed_key(&fixture.pool, "key-owner").await;
        seed_key(&fixture.pool, "key-other").await;
        let mut event = observe_event("mcp_session", &subject, "key-owner");
        event.owner_token_id = Some("tok-1".to_string());
        event.owner_account_id = Some("usr-1".to_string());
        observe(plane, event).await.expect("observe owned session");
        let stored_owner: Option<String> = sqlx::query_scalar(
            "SELECT auth_token_id FROM core.mcp_sessions WHERE proxy_session_id = $1",
        )
        .bind(&subject)
        .fetch_one(&fixture.pool)
        .await
        .expect("stored owner");
        assert_eq!(stored_owner.as_deref(), Some("tok-1"));

        // The same subject with the same owner resolves.
        assert_found(plane, AffinityKind::McpSession, &subject, "key-owner").await;

        // A different token presenting the same proxy session id is rejected.
        let mut foreign = resolve_request(AffinityKind::McpSession, &subject);
        foreign.token_id = "tok-2".to_string();
        foreign.account_id = Some("usr-2".to_string());
        let response = resolve(plane, foreign.clone())
            .await
            .expect("foreign resolve");
        assert!(!response.found);
        assert_eq!(response.reason.as_deref(), Some("forbidden"));

        // A foreign observation cannot take over the stored key or owner.
        let mut foreign_event = observe_event("mcp_session", &subject, "key-other");
        foreign_event.owner_token_id = Some("tok-2".to_string());
        foreign_event.owner_account_id = Some("usr-2".to_string());
        observe(plane, foreign_event)
            .await
            .expect("foreign observe is a no-op");
        assert_found(plane, AffinityKind::McpSession, &subject, "key-owner").await;

        // The same proxy session is also rejected when it is looked up by routing hash.
        let routing_hash = unique_subject();
        sqlx::query(
            "UPDATE core.mcp_sessions SET routing_subject_hash = $1 \
             WHERE proxy_session_id = $2",
        )
        .bind(&routing_hash)
        .bind(&subject)
        .execute(&fixture.pool)
        .await
        .expect("set routing hash");
        let mut routed = foreign;
        routed.binding.subject_hash = routing_hash.clone();
        let response = resolve(plane, routed)
            .await
            .expect("foreign routing resolve");
        assert!(!response.found);
        assert_eq!(response.reason.as_deref(), Some("forbidden"));

        let mut owner = resolve_request(AffinityKind::McpSession, &routing_hash);
        owner.token_id = "tok-1".to_string();
        owner.account_id = Some("usr-1".to_string());
        let response = resolve(plane, owner).await.expect("owner routing resolve");
        assert!(response.found);
        assert_eq!(response.key_id.as_deref(), Some("key-owner"));
    }

    #[tokio::test]
    async fn missing_subject_is_not_found_for_every_kind() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        for kind in [
            AffinityKind::McpSession,
            AffinityKind::ApiRoute,
            AffinityKind::HttpProject,
            AffinityKind::ResearchRequest,
        ] {
            let response = resolve(&fixture.plane, resolve_request(kind, &unique_subject()))
                .await
                .expect("resolve missing subject");
            assert!(!response.found);
            assert_eq!(response.reason.as_deref(), Some("not_found"));
        }
    }

    #[tokio::test]
    async fn invalidate_replays_conflicts_and_rejects_stale_revisions() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        let plane = &fixture.plane;
        let subject = unique_subject();
        let binding = AffinityBinding {
            kind: AffinityKind::HttpProject,
            subject_hash: subject.clone(),
        };
        seed_key(&fixture.pool, "key-1").await;
        observe(plane, observe_event("http_project", &subject, "key-1"))
            .await
            .expect("observe binding");

        let revision = next_revision(&fixture.pool).await;
        let command = AffinityInvalidate {
            protocol_version: PROTOCOL_VERSION,
            revision,
            bindings: vec![binding.clone()],
        };
        let applied = invalidate(plane, command.clone())
            .await
            .expect("apply invalidation");
        assert!(applied.applied);
        assert_eq!(applied.invalidated, 1);

        let replay = invalidate(plane, command.clone())
            .await
            .expect("replay invalidation");
        assert!(!replay.applied);
        assert_eq!(replay.invalidated, 1);

        let conflict = invalidate(
            plane,
            AffinityInvalidate {
                bindings: vec![AffinityBinding {
                    kind: AffinityKind::ApiRoute,
                    subject_hash: unique_subject(),
                }],
                ..command.clone()
            },
        )
        .await
        .expect_err("changed bindings must conflict");
        assert_eq!(conflict.code(), "revision_conflict");

        let stale = invalidate(
            plane,
            AffinityInvalidate {
                revision: revision - 1,
                ..command
            },
        )
        .await
        .expect_err("older revision must be stale");
        assert_eq!(stale.code(), "stale_revision");
    }

    #[tokio::test]
    async fn invalidate_dedupes_duplicate_bindings_and_zero_revision_is_rejected() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        let subject = unique_subject();
        let binding = AffinityBinding {
            kind: AffinityKind::ResearchRequest,
            subject_hash: subject.clone(),
        };
        seed_key(&fixture.pool, "key-1").await;
        observe(
            &fixture.plane,
            observe_event("research_request", &subject, "key-1"),
        )
        .await
        .expect("observe binding");

        let revision = next_revision(&fixture.pool).await;
        let ack = invalidate(
            &fixture.plane,
            AffinityInvalidate {
                protocol_version: PROTOCOL_VERSION,
                revision,
                bindings: vec![binding.clone(), binding],
            },
        )
        .await
        .expect("invalidate duplicates");
        assert_eq!(ack.invalidated, 1);

        let error = invalidate(
            &fixture.plane,
            AffinityInvalidate {
                protocol_version: PROTOCOL_VERSION,
                revision: 0,
                bindings: Vec::new(),
            },
        )
        .await
        .expect_err("zero revision must fail");
        assert_eq!(error.code(), "invalid_payload");
    }

    #[tokio::test]
    async fn resolve_falls_back_to_the_legacy_owner_row() {
        let Some(fixture) = pg_fixture().await else {
            return;
        };
        let subject = unique_subject();
        seed_key(&fixture.pool, "key-legacy").await;
        sqlx::query(
            "INSERT INTO core.http_project_api_key_affinity \
             (owner_subject, project_id_hash, api_key_id, created_at, updated_at) \
             VALUES ('user:usr-1', $1, 'key-legacy', 1, 7)",
        )
        .bind(&subject)
        .execute(&fixture.pool)
        .await
        .expect("seed legacy project affinity");

        let response = resolve(
            &fixture.plane,
            resolve_request(AffinityKind::HttpProject, &subject),
        )
        .await
        .expect("resolve legacy binding");
        assert!(response.found);
        assert_eq!(response.key_id.as_deref(), Some("key-legacy"));
        assert_eq!(response.binding_revision, Some(7));
    }
}
