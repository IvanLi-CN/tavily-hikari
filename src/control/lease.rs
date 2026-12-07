//! Authoritative user/token quota lease ledger.
//!
//! The ledger grants the requested block for every limited scope only when each requested
//! metric is still available. Availability is computed from the existing business usage
//! tables minus outstanding leases in `control.core_quota_leases` for the same window:
//!
//! - `credits`: minimum remaining of the daily and monthly credit windows;
//! - `business_calls`: remaining 1h business-call window;
//! - `raw_requests`: token hourly request window; the user scope is not separately
//!   request-limited in the current product and grants the requested block as-is.
//!
//! Scope checks and lease inserts share one PostgreSQL transaction, serialized per subject
//! with a transaction-scoped advisory lock. Retries with the same `request_id` replay the
//! stored leases instead of granting twice.

use chrono::{Local, Utc};
use hikari_protocol::{
    LeaseDecision, LeaseScope, LeaseSubject, PROTOCOL_VERSION, QuotaAmounts, QuotaLease,
    QuotaLeaseRequest, QuotaLeaseResponse, ScopeMode,
};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{ControlError, ControlPlane, config};
use crate::models::{next_local_day_start_utc_ts, start_of_local_day_utc_ts, start_of_month};

const MAX_LEASE_AMOUNT: i64 = 1_000_000;
const DENIED_RETRY_AFTER_SECS: u64 = 60;

#[derive(Debug, Clone)]
struct LimitedScope {
    scope: LeaseScope,
    subject_id: String,
    requested: QuotaAmounts,
}

#[derive(Debug, Clone, Copy, Default)]
struct Availability {
    credits: i64,
    raw_requests: i64,
    business_calls: i64,
}

/// Grants or denies a quota lease request.
pub(crate) async fn grant(
    plane: &ControlPlane,
    request: QuotaLeaseRequest,
) -> Result<QuotaLeaseResponse, ControlError> {
    if request.protocol_version != PROTOCOL_VERSION {
        return Err(ControlError::incompatible_version(request.protocol_version));
    }
    let request_id = request.request_id.trim();
    if request_id.is_empty() {
        return Err(ControlError::invalid_payload(
            "request_id must not be empty",
        ));
    }
    if request.instance_id.trim().is_empty() {
        return Err(ControlError::invalid_payload(
            "instance_id must not be empty",
        ));
    }
    if request.window.month_end <= request.window.month_start {
        return Err(ControlError::invalid_payload(
            "window.month_end must be later than month_start",
        ));
    }
    if request.subjects.user.is_none() && request.subjects.token.is_none() {
        return Err(ControlError::invalid_payload(
            "at least one lease subject is required",
        ));
    }

    let limited = collect_limited_scopes(&request)?;
    let snapshot = config::current(plane).await?;
    if request.snapshot_revision != snapshot.revision {
        return Err(ControlError::stale_revision(format!(
            "snapshot revision {} is stale; current revision is {}",
            request.snapshot_revision, snapshot.revision
        )));
    }

    let now = plane.now_ts();
    let expires_at = (now + plane.policy().lease_ttl_secs as i64).min(snapshot.expires_at);
    if expires_at <= now {
        return Err(ControlError::stale_revision(
            "control configuration snapshot is expired",
        ));
    }

    let pool = plane.pg()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| ControlError::database("begin lease transaction", error))?;

    for subject in &limited {
        acquire_subject_lock(&mut tx, subject, request.window.month_start).await?;
    }

    // Replay detection runs after the subject locks so a concurrent retry of the same
    // request observes the committed leases instead of racing the unique constraint.
    if let Some(replayed) = load_replayed_leases(&mut tx, request_id, &request).await? {
        tx.commit()
            .await
            .map_err(|error| ControlError::database("commit lease replay", error))?;
        return Ok(replayed);
    }

    let mut leases = Vec::with_capacity(limited.len());
    for subject in &limited {
        let availability =
            evaluate_scope(plane, &mut tx, subject, request.window.month_start, now).await?;
        if let Some(reason) = insufficient_metric(subject, availability) {
            tx.rollback().await.ok();
            crate::observability::global_metrics()
                .record_core_lease_denial(scope_label(subject.scope), reason);
            return Err(ControlError::quota_exhausted(
                subject.scope,
                reason,
                request_id,
                snapshot.revision,
                DENIED_RETRY_AFTER_SECS,
            ));
        }

        let lease_id = Uuid::new_v4().to_string();
        insert_lease(
            &mut tx,
            &lease_id,
            &request,
            subject,
            snapshot.revision,
            expires_at,
            now,
        )
        .await?;
        leases.push(QuotaLease {
            scope: subject.scope,
            subject_id: subject.subject_id.clone(),
            lease_id,
            granted: subject.requested,
            expires_at,
        });
    }

    tx.commit()
        .await
        .map_err(|error| ControlError::database("commit lease transaction", error))?;

    Ok(granted_response(request_id, snapshot.revision, leases))
}

fn collect_limited_scopes(request: &QuotaLeaseRequest) -> Result<Vec<LimitedScope>, ControlError> {
    let mut scopes = Vec::new();
    for (scope, subject) in [
        (LeaseScope::User, request.subjects.user.as_ref()),
        (LeaseScope::Token, request.subjects.token.as_ref()),
    ] {
        let Some(subject) = subject else { continue };
        if subject.mode != ScopeMode::Limited {
            continue;
        }
        scopes.push(limited_scope(scope, subject)?);
    }
    Ok(scopes)
}

fn limited_scope(scope: LeaseScope, subject: &LeaseSubject) -> Result<LimitedScope, ControlError> {
    let subject_id = subject
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            ControlError::invalid_payload(format!(
                "{} subject requires an id when mode is limited",
                scope_label(scope)
            ))
        })?;
    let requested = subject.requested.ok_or_else(|| {
        ControlError::invalid_payload(format!(
            "{} subject requires requested amounts when mode is limited",
            scope_label(scope)
        ))
    })?;
    for (metric, amount) in [
        ("credits", requested.credits),
        ("raw_requests", requested.raw_requests),
        ("business_calls", requested.business_calls),
    ] {
        if !(0..=MAX_LEASE_AMOUNT).contains(&amount) {
            return Err(ControlError::invalid_payload(format!(
                "{metric} request must be between 0 and {MAX_LEASE_AMOUNT}"
            )));
        }
    }
    Ok(LimitedScope {
        scope,
        subject_id: subject_id.to_owned(),
        requested,
    })
}

async fn load_replayed_leases(
    tx: &mut Transaction<'_, Postgres>,
    request_id: &str,
    request: &QuotaLeaseRequest,
) -> Result<Option<QuotaLeaseResponse>, ControlError> {
    let rows = sqlx::query_as::<_, (String, String, String, i64, i64, i64, i64)>(
        "SELECT scope, subject_id, lease_id, \
                granted_credits, granted_raw_requests, granted_business_calls, expires_at \
         FROM control.core_quota_leases \
         WHERE request_id = $1 AND instance_id = $2 \
         ORDER BY scope, subject_id",
    )
    .bind(request_id)
    .bind(request.instance_id.trim())
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| ControlError::database("load replayed leases", error))?;
    if rows.is_empty() {
        return Ok(None);
    }

    let mut leases = rows
        .into_iter()
        .map(
            |(scope, subject_id, lease_id, credits, raw_requests, business_calls, expires_at)| {
                QuotaLease {
                    scope: parse_scope(&scope),
                    subject_id,
                    lease_id,
                    granted: QuotaAmounts {
                        credits,
                        raw_requests,
                        business_calls,
                    },
                    expires_at,
                }
            },
        )
        .collect::<Vec<_>>();
    leases.sort_by_key(|lease| scope_rank(lease.scope));
    Ok(Some(granted_response(
        request_id,
        request.snapshot_revision,
        leases,
    )))
}

async fn acquire_subject_lock(
    tx: &mut Transaction<'_, Postgres>,
    subject: &LimitedScope,
    window_start: i64,
) -> Result<(), ControlError> {
    let key = format!(
        "hikari-lease:{}:{}:{}",
        scope_label(subject.scope),
        subject.subject_id,
        window_start
    );
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(&mut **tx)
        .await
        .map_err(|error| ControlError::database("acquire lease subject lock", error))?;
    Ok(())
}

async fn evaluate_scope(
    plane: &ControlPlane,
    tx: &mut Transaction<'_, Postgres>,
    subject: &LimitedScope,
    window_start: i64,
    now: i64,
) -> Result<Availability, ControlError> {
    let now_utc = DateTimeFromTs::utc(now);
    let minute_bucket = now - (now % 60);
    let hour_start = minute_bucket - 59 * 60;
    let local_now = now_utc.with_timezone(&Local);
    let day_start = start_of_local_day_utc_ts(local_now);
    let day_end = next_local_day_start_utc_ts(day_start);
    let month_start = start_of_month(now_utc).timestamp();

    let (credits_limit_day, credits_limit_month, business_calls_limit, raw_requests_limit) =
        match subject.scope {
            LeaseScope::User => {
                let limits = plane
                    .store()?
                    .resolve_account_quota_resolution(&subject.subject_id)
                    .await
                    .map_err(|error| {
                        ControlError::internal("resolve account quota resolution", error)
                    })?
                    .effective;
                (
                    limits.daily_credits_limit,
                    limits.monthly_credits_limit,
                    limits.business_calls_1h_limit,
                    i64::MAX,
                )
            }
            LeaseScope::Token => (
                crate::effective_token_daily_limit(),
                crate::effective_token_monthly_limit(),
                crate::effective_token_hourly_limit(),
                crate::effective_token_hourly_request_limit(),
            ),
        };

    let hourly_used = match subject.scope {
        LeaseScope::User => {
            sum_account_usage(tx, &subject.subject_id, "minute", hour_start).await?
        }
        LeaseScope::Token => sum_token_usage(tx, &subject.subject_id, "minute", hour_start).await?,
    };
    let daily_used = match subject.scope {
        LeaseScope::User => {
            sum_account_usage(tx, &subject.subject_id, "day", day_start).await?
                + sum_account_usage_between(tx, &subject.subject_id, "hour", day_start, day_end)
                    .await?
        }
        LeaseScope::Token => {
            sum_token_usage(tx, &subject.subject_id, "day", day_start).await?
                + sum_token_usage_between(tx, &subject.subject_id, "hour", day_start, day_end)
                    .await?
        }
    };
    let monthly_used = match subject.scope {
        LeaseScope::User => account_monthly_used(tx, &subject.subject_id, month_start).await?,
        LeaseScope::Token => token_monthly_used(tx, &subject.subject_id, month_start).await?,
    };

    let outstanding = outstanding_leases(tx, subject, window_start, now).await?;

    let credits = if credits_limit_day <= 0 || credits_limit_month <= 0 {
        0
    } else {
        (credits_limit_day - daily_used)
            .min(credits_limit_month - monthly_used)
            .saturating_sub(outstanding.credits)
            .max(0)
    };
    let business_calls = if business_calls_limit <= 0 {
        0
    } else {
        (business_calls_limit - hourly_used)
            .saturating_sub(outstanding.business_calls)
            .max(0)
    };
    let raw_requests = if raw_requests_limit <= 0 {
        0
    } else if subject.scope == LeaseScope::User {
        i64::MAX
    } else {
        (raw_requests_limit - hourly_used)
            .saturating_sub(outstanding.raw_requests)
            .max(0)
    };

    Ok(Availability {
        credits,
        raw_requests,
        business_calls,
    })
}

async fn outstanding_leases(
    tx: &mut Transaction<'_, Postgres>,
    subject: &LimitedScope,
    window_start: i64,
    now: i64,
) -> Result<QuotaAmounts, ControlError> {
    let row = sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT \
            COALESCE(SUM(GREATEST(granted_credits - consumed_credits - released_credits, 0)), 0)::bigint, \
            COALESCE(SUM(GREATEST(granted_raw_requests - consumed_raw_requests - released_raw_requests, 0)), 0)::bigint, \
            COALESCE(SUM(GREATEST(granted_business_calls - consumed_business_calls - released_business_calls, 0)), 0)::bigint \
         FROM control.core_quota_leases \
         WHERE scope = $1 AND subject_id = $2 AND window_start = $3 AND expires_at > $4",
    )
    .bind(scope_label(subject.scope))
    .bind(&subject.subject_id)
    .bind(window_start)
    .bind(now)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| ControlError::database("sum outstanding leases", error))?;
    Ok(QuotaAmounts {
        credits: row.0,
        raw_requests: row.1,
        business_calls: row.2,
    })
}

async fn sum_account_usage(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    granularity: &str,
    bucket_start_at_least: i64,
) -> Result<i64, ControlError> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::bigint FROM core.account_usage_buckets \
         WHERE user_id = $1 AND granularity = $2 AND bucket_start >= $3",
    )
    .bind(user_id)
    .bind(granularity)
    .bind(bucket_start_at_least)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| ControlError::database("sum account usage", error))?;
    Ok(sum)
}

async fn sum_account_usage_between(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    granularity: &str,
    bucket_start_at_least: i64,
    bucket_start_before: i64,
) -> Result<i64, ControlError> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::bigint FROM core.account_usage_buckets \
         WHERE user_id = $1 AND granularity = $2 AND bucket_start >= $3 AND bucket_start < $4",
    )
    .bind(user_id)
    .bind(granularity)
    .bind(bucket_start_at_least)
    .bind(bucket_start_before)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| ControlError::database("sum account usage window", error))?;
    Ok(sum)
}

async fn sum_token_usage(
    tx: &mut Transaction<'_, Postgres>,
    token_id: &str,
    granularity: &str,
    bucket_start_at_least: i64,
) -> Result<i64, ControlError> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::bigint FROM core.token_usage_buckets \
         WHERE token_id = $1 AND granularity = $2 AND bucket_start >= $3",
    )
    .bind(token_id)
    .bind(granularity)
    .bind(bucket_start_at_least)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| ControlError::database("sum token usage", error))?;
    Ok(sum)
}

async fn sum_token_usage_between(
    tx: &mut Transaction<'_, Postgres>,
    token_id: &str,
    granularity: &str,
    bucket_start_at_least: i64,
    bucket_start_before: i64,
) -> Result<i64, ControlError> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::bigint FROM core.token_usage_buckets \
         WHERE token_id = $1 AND granularity = $2 AND bucket_start >= $3 AND bucket_start < $4",
    )
    .bind(token_id)
    .bind(granularity)
    .bind(bucket_start_at_least)
    .bind(bucket_start_before)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| ControlError::database("sum token usage window", error))?;
    Ok(sum)
}

async fn account_monthly_used(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    month_start: i64,
) -> Result<i64, ControlError> {
    let used: Option<i64> = sqlx::query_scalar(
        "SELECT CASE WHEN month_start >= $2 THEN month_count ELSE 0 END \
         FROM core.account_monthly_quota WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(month_start)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| ControlError::database("read account monthly usage", error))?;
    Ok(used.unwrap_or(0))
}

async fn token_monthly_used(
    tx: &mut Transaction<'_, Postgres>,
    token_id: &str,
    month_start: i64,
) -> Result<i64, ControlError> {
    let used: Option<i64> = sqlx::query_scalar(
        "SELECT CASE WHEN month_start >= $2 THEN month_count ELSE 0 END \
         FROM core.auth_token_quota WHERE token_id = $1",
    )
    .bind(token_id)
    .bind(month_start)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| ControlError::database("read token monthly usage", error))?;
    Ok(used.unwrap_or(0))
}

async fn insert_lease(
    tx: &mut Transaction<'_, Postgres>,
    lease_id: &str,
    request: &QuotaLeaseRequest,
    subject: &LimitedScope,
    snapshot_revision: u64,
    expires_at: i64,
    now: i64,
) -> Result<(), ControlError> {
    sqlx::query(
        "INSERT INTO control.core_quota_leases \
         (lease_id, request_id, instance_id, scope, subject_id, snapshot_revision, \
          window_start, window_end, granted_credits, granted_raw_requests, granted_business_calls, \
          expires_at, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13)",
    )
    .bind(lease_id)
    .bind(request.request_id.trim())
    .bind(request.instance_id.trim())
    .bind(scope_label(subject.scope))
    .bind(&subject.subject_id)
    .bind(snapshot_revision as i64)
    .bind(request.window.month_start)
    .bind(request.window.month_end)
    .bind(subject.requested.credits)
    .bind(subject.requested.raw_requests)
    .bind(subject.requested.business_calls)
    .bind(expires_at)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(|error| ControlError::database("insert quota lease", error))?;
    Ok(())
}

fn insufficient_metric(subject: &LimitedScope, available: Availability) -> Option<&'static str> {
    if available.credits < subject.requested.credits {
        return Some("insufficient_credits");
    }
    if available.raw_requests < subject.requested.raw_requests {
        return Some("insufficient_raw_requests");
    }
    if available.business_calls < subject.requested.business_calls {
        return Some("insufficient_business_calls");
    }
    None
}

fn granted_response(
    request_id: &str,
    snapshot_revision: u64,
    leases: Vec<QuotaLease>,
) -> QuotaLeaseResponse {
    QuotaLeaseResponse {
        protocol_version: PROTOCOL_VERSION,
        request_id: request_id.to_owned(),
        decision: LeaseDecision::Granted,
        leases,
        snapshot_revision,
        denied_scope: None,
        reason: None,
        retry_after_secs: 0,
    }
}

fn scope_label(scope: LeaseScope) -> &'static str {
    match scope {
        LeaseScope::User => "user",
        LeaseScope::Token => "token",
    }
}

fn parse_scope(raw: &str) -> LeaseScope {
    if raw == "user" {
        LeaseScope::User
    } else {
        LeaseScope::Token
    }
}

fn scope_rank(scope: LeaseScope) -> u8 {
    match scope {
        LeaseScope::User => 0,
        LeaseScope::Token => 1,
    }
}

/// Timestamp conversion kept local so the ledger needs no extra dependency surface.
struct DateTimeFromTs;

impl DateTimeFromTs {
    fn utc(ts: i64) -> chrono::DateTime<Utc> {
        chrono::DateTime::<Utc>::from_timestamp(ts, 0).unwrap_or_else(|| {
            chrono::DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is representable")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hikari_protocol::QuotaWindow;

    fn request_with(subjects: hikari_protocol::LeaseSubjects) -> QuotaLeaseRequest {
        QuotaLeaseRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: "req-1".to_string(),
            instance_id: "core-1".to_string(),
            snapshot_revision: 1,
            window: QuotaWindow {
                month_start: 100,
                month_end: 200,
            },
            subjects,
            request_kind: "api:search".to_string(),
            reason: "preflight".to_string(),
        }
    }

    fn limited(id: &str, credits: i64, raw: i64, business: i64) -> LeaseSubject {
        LeaseSubject {
            id: Some(id.to_string()),
            mode: ScopeMode::Limited,
            requested: Some(QuotaAmounts {
                credits,
                raw_requests: raw,
                business_calls: business,
            }),
        }
    }

    #[test]
    fn limited_scopes_require_id_and_requested_amounts() {
        let missing_id = LeaseSubject {
            id: None,
            mode: ScopeMode::Limited,
            requested: Some(QuotaAmounts::default()),
        };
        let err = limited_scope(LeaseScope::User, &missing_id).expect_err("missing id must fail");
        assert_eq!(err.code(), "invalid_payload");

        let missing_requested = LeaseSubject {
            id: Some("u1".to_string()),
            mode: ScopeMode::Limited,
            requested: None,
        };
        let err = limited_scope(LeaseScope::Token, &missing_requested)
            .expect_err("missing requested must fail");
        assert_eq!(err.code(), "invalid_payload");
    }

    #[test]
    fn unlimited_and_absent_subjects_are_not_limited() {
        let request = request_with(hikari_protocol::LeaseSubjects {
            user: Some(LeaseSubject {
                id: Some("u1".to_string()),
                mode: ScopeMode::Unlimited,
                requested: None,
            }),
            token: Some(LeaseSubject {
                id: None,
                mode: ScopeMode::Absent,
                requested: None,
            }),
        });
        assert!(collect_limited_scopes(&request).unwrap().is_empty());
    }

    #[test]
    fn limited_subjects_are_collected_in_user_then_token_order() {
        let request = request_with(hikari_protocol::LeaseSubjects {
            user: Some(limited("u1", 2, 1, 1)),
            token: Some(limited("t1", 1, 1, 1)),
        });
        let scopes = collect_limited_scopes(&request).unwrap();
        assert_eq!(scopes.len(), 2);
        assert_eq!(scopes[0].scope, LeaseScope::User);
        assert_eq!(scopes[1].scope, LeaseScope::Token);
    }

    #[test]
    fn oversized_amounts_are_rejected() {
        let err = limited_scope(
            LeaseScope::Token,
            &limited("t1", MAX_LEASE_AMOUNT + 1, 0, 0),
        )
        .expect_err("oversized request must fail");
        assert_eq!(err.code(), "invalid_payload");
    }

    #[test]
    fn insufficiency_reports_the_first_metric() {
        let subject = limited_scope(LeaseScope::User, &limited("u1", 5, 0, 0)).unwrap();
        assert_eq!(
            insufficient_metric(
                &subject,
                Availability {
                    credits: 4,
                    raw_requests: 0,
                    business_calls: 0,
                }
            ),
            Some("insufficient_credits")
        );
        assert_eq!(
            insufficient_metric(
                &subject,
                Availability {
                    credits: 5,
                    raw_requests: 0,
                    business_calls: 0,
                }
            ),
            None
        );
    }
}
