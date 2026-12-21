// Projection of control-ingested core usage events into the existing tables.
//
// The control plane is the only writer of the business/observability tables; the core
// sends terminal request events, key health changes, lease settlements, and affinity
// observations through the usage spool. `control.core_usage_events` is the durable inbox
// and `control.core_usage_materializations` marks a projected event.
//
// Request/token logs and lease settlements claim their marker inside the same transaction
// as the projected rows, so a replay or the pending sweep applies them exactly once.
// Reconciliation usage and rebalance audits are lower volume; they check the marker first
// and record it after the existing store helper commits.

/// Result of projecting one usage event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaterializeOutcome {
    /// The event was projected (or was a documented no-op for the current policy).
    Applied,
    /// The marker already existed; nothing was written.
    AlreadyApplied,
    /// The event cannot be projected yet and stays pending for the retry sweep.
    Pending(&'static str),
}

impl KeyStore {
    /// Writes one request-log row for an attempt (or the token-only event) and claims the
    /// event marker in the same transaction.
    pub(crate) async fn materialize_request_log(
        &self,
        event_id: &str,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
        attempt: Option<&hikari_protocol::RequestAttempt>,
        billing_credits: Option<i64>,
    ) -> Result<(MaterializeOutcome, Option<i64>), ProxyError> {
        let now = self.backend_time.now_ts();
        let created_at = event
            .occurred_at
            .as_deref()
            .and_then(crate::core::cache::parse_rfc3339)
            .unwrap_or(now);
        let path = event.path.as_deref().unwrap_or_default();
        let mut request_kind = classify_token_request_kind(path, event.method.as_deref(), None);
        if let Some(key) = event.request_kind.as_deref().map(str::trim)
            && !key.is_empty()
        {
            request_kind.key = key.to_string();
        }
        let outcome = event.outcome.as_str();
        let failure_kind = event.failure_kind.as_deref();
        let counts_business_quota = event
            .counts_business_quota
            .unwrap_or_else(|| request_log_counts_business_quota(&request_kind.key, None));
        let upstream_operation = event
            .upstream_operation
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                default_upstream_operation_for_request(path, &request_kind.key)
                    .map(str::to_string)
            });
        let business_credits = billing_credits.filter(|credits| *credits > 0);
        let request_user_id = match event.token_id.as_deref() {
            Some(token_id) => self.resolve_request_rollup_user_id(token_id, None).await?,
            None => event.account_id.clone(),
        };
        let key_id = attempt
            .map(|attempt| attempt.key_id.as_str())
            .filter(|key_id| !key_id.is_empty())
            .or_else(|| {
                event
                    .attempts
                    .first()
                    .map(|attempt| attempt.key_id.as_str())
                    .filter(|key_id| !key_id.is_empty())
            });
        let dashboard_counts = Self::dashboard_rollup_counts_for_request(
            &request_kind.key,
            None,
            outcome,
            failure_kind,
            0,
            counts_business_quota,
        );
        let request_log_catalog_key = (outcome != OUTCOME_UNKNOWN
            && request_kind.key.trim() != "api:unknown-path")
            .then(|| {
                Self::request_log_catalog_rollup_key_for_request(
                    created_at,
                    &request_kind.key,
                    &request_kind.label,
                    counts_business_quota,
                    outcome,
                    failure_kind,
                    KEY_EFFECT_NONE,
                    KEY_EFFECT_NONE,
                    KEY_EFFECT_NONE,
                    event.token_id.as_deref(),
                    key_id,
                )
            });
        let forwarded_json =
            serde_json::to_string(&event.forwarded_headers).unwrap_or_else(|_| "[]".to_string());
        let dropped_json =
            serde_json::to_string(&event.dropped_headers).unwrap_or_else(|_| "[]".to_string());
        let ip_headers_json =
            serde_json::to_string(&event.ip_headers).unwrap_or_else(|_| "[]".to_string());
        let status_code = attempt
            .and_then(|attempt| attempt.status)
            .or(event.http_status)
            .map(i64::from);
        let tavily_status = attempt
            .and_then(|attempt| attempt.tavily_status)
            .or(event.tavily_status)
            .map(i64::from);
        let attempt_failure_kind = attempt
            .and_then(|attempt| attempt.failure_kind.as_deref())
            .or(failure_kind);

        let mut tx = self.begin_pg_write().await?;
        if !claim_materialization(&mut tx, event_id, "request_event", batch_id, now).await? {
            tx.rollback().await?;
            return Ok((MaterializeOutcome::AlreadyApplied, None));
        }
        let request_log_id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO observability.request_logs (
                api_key_id, auth_token_id, request_user_id, method, path, query,
                status_code, tavily_status_code, error_message, result_status,
                request_kind_key, request_kind_label, request_kind_detail,
                counts_business_quota, business_credits, failure_kind,
                key_effect_code, key_effect_summary,
                binding_effect_code, binding_effect_summary,
                selection_effect_code, selection_effect_summary,
                gateway_mode, experiment_variant, proxy_session_id, routing_subject_hash,
                upstream_operation, fallback_reason,
                request_body, response_body, request_body_bytes, response_body_bytes,
                request_body_sha256, response_body_sha256,
                body_retention_days, body_retention_profile, body_cleaned_reason,
                body_cleaned_at, forwarded_headers, dropped_headers, remote_addr,
                client_ip, client_ip_source, client_ip_trusted, ip_headers, created_at
            ) VALUES (
                $1, $2, $3, $4, $5, NULL, $6, $7, NULL, $8, $9, $10, $11, $12, $13, $14,
                $15, NULL, $16, NULL, $17, NULL, $18, $19, $20, $21, $35, $22,
                NULL, NULL, $23, $24, $25, $26, NULL, NULL, NULL, NULL, $27, $28, $29,
                $30, $31, $32, $33, $34
            )
            RETURNING id
            "#,
        )
        .bind(key_id)
        .bind(event.token_id.as_deref())
        .bind(request_user_id.as_deref())
        .bind(event.method.as_deref().unwrap_or("POST"))
        .bind(path)
        .bind(status_code)
        .bind(tavily_status)
        .bind(outcome)
        .bind(&request_kind.key)
        .bind(&request_kind.label)
        .bind(request_kind.detail.as_deref())
        .bind(i64::from(counts_business_quota))
        .bind(business_credits)
        .bind(attempt_failure_kind)
        .bind(KEY_EFFECT_NONE)
        .bind(KEY_EFFECT_NONE)
        .bind(KEY_EFFECT_NONE)
        .bind(event.gateway_mode.as_deref())
        .bind(event.experiment_variant.as_deref())
        .bind(event.proxy_session_id.as_deref())
        .bind(event.routing_subject_hash.as_deref())
        .bind(event.fallback_reason.as_deref())
        .bind(event.request_body_bytes.map(|bytes| bytes as i64))
        .bind(event.response_body_bytes.map(|bytes| bytes as i64))
        .bind(event.request_body_sha256.as_deref())
        .bind(event.response_body_sha256.as_deref())
        .bind(forwarded_json)
        .bind(dropped_json)
        .bind(event.remote_addr.as_deref())
        .bind(event.client_ip.as_deref())
        .bind(event.client_ip_source.as_deref())
        .bind(i64::from(event.client_ip_trusted.unwrap_or(false)))
        .bind(ip_headers_json)
        .bind(created_at)
        .bind(upstream_operation.as_deref())
        .fetch_one(&mut *tx)
        .await?;
        if let Some(key_id) = key_id.filter(|key_id| !key_id.is_empty()) {
            sqlx::query(
                "UPDATE core.api_keys SET last_used_at = $2 \
                 WHERE id = $1 \
                   AND deleted_at IS NULL \
                   AND (last_used_at IS NULL OR last_used_at < $2)",
            )
            .bind(key_id)
            .bind(created_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.request_stats_coalescer
            .enqueue_request_log_rollups(RequestLogRollupInput {
                api_key_id: key_id,
                auth_token_id: event.token_id.as_deref().unwrap_or_default(),
                request_user_id: request_user_id.as_deref(),
                request_log_id: Some(request_log_id),
                created_at,
                dashboard_counts,
                request_log_catalog_key,
            })
            .await;
        if let Some(credits) = business_credits {
            self.request_stats_coalescer
                .enqueue_dashboard_credit_rollups_for_request_log(
                    created_at,
                    credits,
                    Some(request_log_id),
                )
                .await;
        }
        Ok((MaterializeOutcome::Applied, Some(request_log_id)))
    }

    /// Writes one `core.auth_token_logs` row and claims the event marker in one transaction.
    pub(crate) async fn materialize_token_log(
        &self,
        event_id: &str,
        batch_id: &str,
        event: &hikari_protocol::RequestEvent,
    ) -> Result<MaterializeOutcome, ProxyError> {
        let Some(token_id) = event.token_id.as_deref() else {
            // Nothing to write, but the event must still leave the pending set.
            let inserted = self
                .record_usage_materialization(
                    event_id,
                    "request_event",
                    batch_id,
                    serde_json::json!({ "projection": "token_log", "skipped": "no_token" }),
                )
                .await?;
            return Ok(if inserted {
                MaterializeOutcome::Applied
            } else {
                MaterializeOutcome::AlreadyApplied
            });
        };
        let now = self.backend_time.now_ts();
        let created_at = event
            .occurred_at
            .as_deref()
            .and_then(crate::core::cache::parse_rfc3339)
            .unwrap_or(now);
        let path = event.path.as_deref().unwrap_or_default();
        let mut request_kind = classify_token_request_kind(path, event.method.as_deref(), None);
        if let Some(key) = event.request_kind.as_deref().map(str::trim)
            && !key.is_empty()
        {
            request_kind.key = key.to_string();
        }
        let counts_business_quota = i64::from(event.counts_business_quota.unwrap_or_else(|| {
            request_log_counts_business_quota(&request_kind.key, None)
        }));
        let upstream_operation = event
            .upstream_operation
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                default_upstream_operation_for_request(path, &request_kind.key)
                    .map(str::to_string)
            });
        let request_user_id = self
            .resolve_request_rollup_user_id(token_id, None)
            .await?
            .or_else(|| event.account_id.clone());
        let mut tx = self.begin_pg_write().await?;
        if !claim_materialization(&mut tx, event_id, "request_event", batch_id, now).await? {
            tx.rollback().await?;
            return Ok(MaterializeOutcome::AlreadyApplied);
        }
        sqlx::query(
            r#"
            INSERT INTO core.auth_token_logs (
                token_id, method, path, query, http_status, mcp_status,
                request_kind_key, request_kind_label, request_kind_detail,
                result_status, error_message, failure_kind,
                key_effect_code, key_effect_summary,
                binding_effect_code, binding_effect_summary,
                selection_effect_code, selection_effect_summary,
                gateway_mode, experiment_variant, proxy_session_id, routing_subject_hash,
                upstream_operation, fallback_reason,
                counts_business_quota, request_user_id, created_at
            ) VALUES (
                $1, $2, $3, NULL, $4, $5, $6, $7, $8, $9, NULL, $10,
                $11, NULL, $12, NULL, $13, NULL,
                $14, $15, $16, $17, $22, $18, $19, $20, $21
            )
            "#,
        )
        .bind(token_id)
        .bind(event.method.as_deref().unwrap_or("POST"))
        .bind(path)
        .bind(event.http_status.map(i64::from))
        .bind(event.tavily_status.map(i64::from))
        .bind(&request_kind.key)
        .bind(&request_kind.label)
        .bind(request_kind.detail.as_deref())
        .bind(event.outcome.as_str())
        .bind(event.failure_kind.as_deref())
        .bind(KEY_EFFECT_NONE)
        .bind(KEY_EFFECT_NONE)
        .bind(KEY_EFFECT_NONE)
        .bind(event.gateway_mode.as_deref())
        .bind(event.experiment_variant.as_deref())
        .bind(event.proxy_session_id.as_deref())
        .bind(event.routing_subject_hash.as_deref())
        .bind(event.fallback_reason.as_deref())
        .bind(counts_business_quota)
        .bind(request_user_id.as_deref())
        .bind(created_at)
        .bind(upstream_operation.as_deref())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.request_stats_coalescer
            .enqueue_auth_token_activity(token_id, request_user_id.as_deref(), created_at)
            .await;
        Ok(MaterializeOutcome::Applied)
    }

    /// Applies one lease settlement to the control ledger and claims the marker atomically.
    pub(crate) async fn materialize_lease_settlement(
        &self,
        event_id: &str,
        batch_id: &str,
        settlement: &hikari_protocol::LeaseSettlement,
        now: i64,
    ) -> Result<MaterializeOutcome, ProxyError> {
        let mut tx = self.begin_pg_write().await?;
        if !claim_materialization(&mut tx, event_id, "lease_settlement", batch_id, now).await? {
            tx.rollback().await?;
            return Ok(MaterializeOutcome::AlreadyApplied);
        }
        let changed = sqlx::query(
            "UPDATE control.core_quota_leases SET \
                consumed_credits = consumed_credits + $2, \
                consumed_raw_requests = consumed_raw_requests + $3, \
                consumed_business_calls = consumed_business_calls + $4, \
                released_credits = released_credits + $5, \
                released_raw_requests = released_raw_requests + $6, \
                released_business_calls = released_business_calls + $7, \
                settled_at = COALESCE(settled_at, $8), \
                last_settlement_event_id = $9, \
                updated_at = $8 \
             WHERE lease_id = $1 AND scope = $10 AND subject_id = $11",
        )
        .bind(&settlement.lease_id)
        .bind(settlement.consumed.credits)
        .bind(settlement.consumed.raw_requests)
        .bind(settlement.consumed.business_calls)
        .bind(settlement.released.credits)
        .bind(settlement.released.raw_requests)
        .bind(settlement.released.business_calls)
        .bind(now)
        .bind(&settlement.event_id)
        .bind(lease_scope_label(settlement.scope))
        .bind(&settlement.subject_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            // The lease may arrive later (out-of-order delivery). Leave the event pending.
            tx.rollback().await?;
            return Ok(MaterializeOutcome::Pending("lease_not_found"));
        }
        // The settlement is the core's business-quota charge: mirror
        // `TavilyProxy::charge_token_quota` so the consumed credits affect the same
        // minute/day/month usage rows that lease availability reads. The marker above
        // makes this exactly once even when the batch is replayed.
        add_consumed_credits_to_usage(
            &mut tx,
            settlement.scope,
            &settlement.subject_id,
            settlement.consumed.credits,
            now,
        )
        .await?;
        // The lease settlement carries the actual credits charged by core, so it is the
        // single split-era source for the per-user credit rollups behind rankings and the
        // dashboard charts. Request events may omit credits a failed or batched path still
        // charged, so summarizing them would undercount the account ledger.
        if matches!(settlement.scope, hikari_protocol::LeaseScope::User) {
            self.record_account_business_credit_rollups_pg(
                &mut tx,
                &settlement.subject_id,
                now,
                settlement.consumed.credits,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(MaterializeOutcome::Applied)
    }

    /// Charges credits a core could not meter against its local lease journal.
    ///
    /// The core sends an excess `RequestEvent` (see
    /// `CoreRuntime::settle_quota_charge`) instead of dropping the shortfall. Control is
    /// the ledger of record, so this adds those credits to the same usage counters the
    /// lease-settlement path feeds and claims the event marker in the same transaction.
    pub(crate) async fn materialize_quota_excess_debt(
        &self,
        event_id: &str,
        batch_id: &str,
        scope: hikari_protocol::LeaseScope,
        subject_id: &str,
        credits: i64,
        now: i64,
    ) -> Result<MaterializeOutcome, ProxyError> {
        let mut tx = self.begin_pg_write().await?;
        if !claim_materialization(&mut tx, event_id, "quota_excess_debt", batch_id, now).await? {
            tx.rollback().await?;
            return Ok(MaterializeOutcome::AlreadyApplied);
        }
        add_consumed_credits_to_usage(&mut tx, scope, subject_id, credits, now).await?;
        if matches!(scope, hikari_protocol::LeaseScope::User) {
            self.record_account_business_credit_rollups_pg(&mut tx, subject_id, now, credits)
                .await?;
        }
        tx.commit().await?;
        Ok(MaterializeOutcome::Applied)
    }

    /// Applies one key-health transition. Every action is idempotent and shares the marker
    /// transaction with the existing key tables.
    pub(crate) async fn materialize_key_health(
        &self,
        event_id: &str,
        batch_id: &str,
        event: &hikari_protocol::KeyHealthEvent,
    ) -> Result<MaterializeOutcome, ProxyError> {
        let now = self.backend_time.now_ts();
        let mut tx = self.begin_pg_write().await?;
        if !claim_materialization(&mut tx, event_id, "key_health", batch_id, now).await? {
            tx.rollback().await?;
            return Ok(MaterializeOutcome::AlreadyApplied);
        }
        let key_id = event.key_id.trim();
        match event.outcome.as_str() {
            crate::core::KEY_HEALTH_MARKED_EXHAUSTED => {
                sqlx::query(
                    "UPDATE core.api_keys \
                     SET status = 'exhausted', status_changed_at = $2, last_used_at = $2 \
                     WHERE id = $1 AND status NOT IN ('disabled', 'exhausted') AND deleted_at IS NULL",
                )
                .bind(key_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            crate::core::KEY_HEALTH_RESTORED_ACTIVE => {
                sqlx::query(
                    "UPDATE core.api_keys \
                     SET status = 'active', status_changed_at = $2 \
                     WHERE id = $1 AND status = 'exhausted' AND deleted_at IS NULL",
                )
                .bind(key_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            crate::core::KEY_HEALTH_QUARANTINED => {
                let reason_code = event.scope.as_deref().unwrap_or("core_reported");
                let source = event.source_request_id.as_deref().unwrap_or("core");
                sqlx::query(
                    "INSERT INTO core.api_key_quarantines \
                     (id, key_id, source, reason_code, reason_summary, reason_detail, created_at, cleared_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, NULL) \
                     ON CONFLICT (key_id) WHERE cleared_at IS NULL DO UPDATE SET \
                        source = excluded.source, reason_code = excluded.reason_code, \
                        reason_summary = excluded.reason_summary, reason_detail = excluded.reason_detail",
                )
                .bind(nanoid!(12))
                .bind(key_id)
                .bind(source)
                .bind(reason_code)
                .bind("core reported an unrecoverable upstream failure")
                .bind(format!("source={source}"))
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            crate::core::KEY_HEALTH_BACKOFF_SET => {
                let scope = event.scope.as_deref().unwrap_or("core");
                let retry_after_secs = event.retry_after_secs.unwrap_or(0) as i64;
                let cooldown_until = event.cooldown_until.unwrap_or(now + retry_after_secs);
                sqlx::query(
                    "INSERT INTO core.api_key_transient_backoffs \
                     (key_id, scope, cooldown_until, retry_after_secs, reason_code, \
                      source_request_log_id, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, NULL, NULL, $5, $5) \
                     ON CONFLICT (key_id, scope) DO UPDATE SET \
                        cooldown_until = GREATEST(core.api_key_transient_backoffs.cooldown_until, excluded.cooldown_until), \
                        retry_after_secs = CASE \
                            WHEN excluded.cooldown_until >= core.api_key_transient_backoffs.cooldown_until \
                                THEN excluded.retry_after_secs \
                            ELSE core.api_key_transient_backoffs.retry_after_secs \
                        END, \
                        updated_at = excluded.updated_at",
                )
                .bind(key_id)
                .bind(scope)
                .bind(cooldown_until)
                .bind(retry_after_secs)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            crate::core::KEY_HEALTH_BACKOFF_CLEARED => {
                match event.scope.as_deref() {
                    Some(scope) if !scope.trim().is_empty() => {
                        sqlx::query(
                            "DELETE FROM core.api_key_transient_backoffs \
                             WHERE key_id = $1 AND scope = $2 AND cooldown_until > $3",
                        )
                        .bind(key_id)
                        .bind(scope)
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;
                    }
                    _ => {
                        sqlx::query(
                            "DELETE FROM core.api_key_transient_backoffs \
                             WHERE key_id = $1 AND cooldown_until > $2",
                        )
                        .bind(key_id)
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
            }
            other => {
                tracing::debug!(
                    component = "control",
                    event = "key_health_unknown_outcome",
                    outcome = other,
                    "key health event carried an unknown outcome"
                );
            }
        }
        tx.commit().await?;
        Ok(MaterializeOutcome::Applied)
    }

    /// Records that an event was projected by a helper that commits its own transaction.
    pub(crate) async fn record_usage_materialization(
        &self,
        event_id: &str,
        kind: &str,
        batch_id: &str,
        detail: serde_json::Value,
    ) -> Result<bool, ProxyError> {
        let now = self.backend_time.now_ts();
        let inserted = sqlx::query(
            "INSERT INTO control.core_usage_materializations \
             (event_id, kind, batch_id, materialized_at, detail) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (event_id) DO NOTHING",
        )
        .bind(event_id)
        .bind(kind)
        .bind(batch_id)
        .bind(now)
        .bind(detail)
        .execute(self.pg()?)
        .await?
        .rows_affected()
            > 0;
        Ok(inserted)
    }

    /// Returns whether the event was already projected.
    pub(crate) async fn usage_materialization_done(
        &self,
        event_id: &str,
    ) -> Result<bool, ProxyError> {
        let done = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM control.core_usage_materializations WHERE event_id = $1)",
        )
        .bind(event_id)
        .fetch_one(self.pg()?)
        .await?;
        Ok(done)
    }

    /// Pending usage events (no marker yet), oldest first, bounded by `limit`.
    ///
    /// The marker check is a `NOT EXISTS` probe instead of an outer join. Together with
    /// `core_usage_events_received_idx` that lets the planner take the range as a bitmap
    /// index scan and resolve each candidate through the marker primary key, so an empty
    /// range costs a scan of the window's index entries instead of a heap read of the whole
    /// inbox plus a hash anti-join against every marker.
    ///
    /// The window is the caller's, and it has to stay narrow: the plan degrades back to the
    /// hash anti-join as soon as the range covers most of the inbox.
    pub(crate) async fn pending_usage_events(
        &self,
        limit: usize,
        received_after: i64,
    ) -> Result<Vec<(String, String, String, serde_json::Value)>, ProxyError> {
        let rows = sqlx::query_as::<_, (String, String, String, serde_json::Value)>(
            "SELECT e.event_id, e.batch_id, e.kind, e.payload \
             FROM control.core_usage_events e \
             WHERE e.received_at >= $1 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM control.core_usage_materializations m \
                   WHERE m.event_id = e.event_id \
               ) \
             ORDER BY e.received_at, e.event_id LIMIT $2",
        )
        .bind(received_after)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(self.pg()?)
        .await?;
        Ok(rows)
    }
}

async fn claim_materialization(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_id: &str,
    kind: &str,
    batch_id: &str,
    now: i64,
) -> Result<bool, ProxyError> {
    let inserted = sqlx::query(
        "INSERT INTO control.core_usage_materializations \
         (event_id, kind, batch_id, materialized_at) \
         VALUES ($1, $2, $3, $4) ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(event_id)
    .bind(kind)
    .bind(batch_id)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        > 0;
    Ok(inserted)
}

fn lease_scope_label(scope: hikari_protocol::LeaseScope) -> &'static str {
    match scope {
        hikari_protocol::LeaseScope::User => "user",
        hikari_protocol::LeaseScope::Token => "token",
    }
}

/// Applies one settlement's consumed credits to the same business-quota counters that
/// `TavilyProxy::charge_token_quota` updates in the coupled data plane.
async fn add_consumed_credits_to_usage(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: hikari_protocol::LeaseScope,
    subject_id: &str,
    credits: i64,
    now: i64,
) -> Result<(), ProxyError> {
    if credits <= 0 {
        return Ok(());
    }
    let now_utc = chrono::DateTime::<chrono::Utc>::from_timestamp(now, 0).unwrap_or_else(|| {
        chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("unix epoch is representable")
    });
    let minute_bucket = now - now.rem_euclid(60);
    let day_bucket =
        crate::models::start_of_local_day_utc_ts(now_utc.with_timezone(&chrono::Local));
    let month_start = crate::models::start_of_month(now_utc).timestamp();
    match scope {
        hikari_protocol::LeaseScope::User => {
            for (bucket_start, granularity) in [
                (minute_bucket, crate::GRANULARITY_MINUTE),
                (day_bucket, crate::GRANULARITY_DAY),
            ] {
                sqlx::query(
                    "INSERT INTO core.account_usage_buckets \
                     (user_id, bucket_start, granularity, count) VALUES ($1, $2, $3, $4) \
                     ON CONFLICT(user_id, bucket_start, granularity) \
                     DO UPDATE SET count = account_usage_buckets.count + excluded.count",
                )
                .bind(subject_id)
                .bind(bucket_start)
                .bind(granularity)
                .bind(credits)
                .execute(&mut **tx)
                .await?;
            }
            sqlx::query(
                "INSERT INTO core.account_monthly_quota (user_id, month_start, month_count) \
                 VALUES ($1, $2, $3) \
                 ON CONFLICT(user_id) DO UPDATE SET \
                    month_start = CASE WHEN excluded.month_start > account_monthly_quota.month_start \
                        THEN excluded.month_start ELSE account_monthly_quota.month_start END, \
                    month_count = CASE \
                        WHEN excluded.month_start > account_monthly_quota.month_start \
                            THEN excluded.month_count \
                        WHEN excluded.month_start < account_monthly_quota.month_start \
                            THEN account_monthly_quota.month_count \
                        ELSE account_monthly_quota.month_count + excluded.month_count END",
            )
            .bind(subject_id)
            .bind(month_start)
            .bind(credits)
            .execute(&mut **tx)
            .await?;
        }
        hikari_protocol::LeaseScope::Token => {
            for (bucket_start, granularity) in [
                (minute_bucket, crate::GRANULARITY_MINUTE),
                (day_bucket, crate::GRANULARITY_DAY),
            ] {
                sqlx::query(
                    "INSERT INTO core.token_usage_buckets \
                     (token_id, bucket_start, granularity, count) VALUES ($1, $2, $3, $4) \
                     ON CONFLICT(token_id, bucket_start, granularity) \
                     DO UPDATE SET count = token_usage_buckets.count + excluded.count",
                )
                .bind(subject_id)
                .bind(bucket_start)
                .bind(granularity)
                .bind(credits)
                .execute(&mut **tx)
                .await?;
            }
            sqlx::query(
                "INSERT INTO core.auth_token_quota (token_id, month_start, month_count) \
                 VALUES ($1, $2, $3) \
                 ON CONFLICT(token_id) DO UPDATE SET \
                    month_start = CASE WHEN excluded.month_start > auth_token_quota.month_start \
                        THEN excluded.month_start ELSE auth_token_quota.month_start END, \
                    month_count = CASE \
                        WHEN excluded.month_start > auth_token_quota.month_start \
                            THEN excluded.month_count \
                        WHEN excluded.month_start < auth_token_quota.month_start \
                            THEN auth_token_quota.month_count \
                        ELSE auth_token_quota.month_count + excluded.month_count END",
            )
            .bind(subject_id)
            .bind(month_start)
            .bind(credits)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}
