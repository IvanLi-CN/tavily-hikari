#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct RebalanceAuditEntry {
    pub auth_token_id: Option<String>,
    pub method: Method,
    pub path: String,
    pub request_body: Vec<u8>,
    pub request_kind: Option<String>,
    pub response_status: StatusCode,
    pub tavily_status_code: Option<i64>,
    pub response_body: Vec<u8>,
    pub result_status: String,
    pub failure_kind: Option<String>,
    pub proxy_session_id: Option<String>,
    pub routing_subject_hash: Option<String>,
    pub fallback_reason: Option<String>,
}

impl RebalanceAuditEntry {
    pub(crate) fn payload_len(&self) -> usize {
        self.path.len()
            .saturating_add(self.request_body.len())
            .saturating_add(self.request_kind.as_deref().map_or(0, str::len))
            .saturating_add(self.response_body.len())
            .saturating_add(self.auth_token_id.as_deref().map_or(0, str::len))
            .saturating_add(self.proxy_session_id.as_deref().map_or(0, str::len))
            .saturating_add(self.routing_subject_hash.as_deref().map_or(0, str::len))
            .saturating_add(self.fallback_reason.as_deref().map_or(0, str::len))
    }
}

impl TavilyProxy {
    /// Builds the terminal token-attempt event for the core usage spool.
    ///
    /// The event has no `attempts`: request logs come from the proxy attempt events and
    /// this one only materializes the token log on control.
    #[allow(clippy::too_many_arguments)]
    fn core_token_attempt_event(
        core: &crate::core::CoreRuntime,
        token_id: &str,
        method: &Method,
        path: &str,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        result_status: &str,
        failure_kind: Option<&str>,
        request_kind: &TokenRequestKind,
    ) -> hikari_protocol::RequestEvent {
        hikari_protocol::RequestEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            request_id: None,
            occurred_at: Some(
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            token_id: Some(token_id.to_string()),
            account_id: core.token_account_id(token_id),
            quota_leases: Vec::new(),
            method: Some(method.as_str().to_string()),
            path: Some(path.to_string()),
            endpoint: Some(path.to_string()),
            request_kind: Some(request_kind.key.clone()),
            upstream_operation:
                default_upstream_operation_for_request(path, &request_kind.key)
                    .map(str::to_string),
            counts_business_quota: None,
            gateway_mode: None,
            experiment_variant: None,
            proxy_session_id: None,
            routing_subject_hash: None,
            outcome: result_status.to_string(),
            http_status: http_status.and_then(|status| u16::try_from(status).ok()),
            tavily_status: mcp_status.and_then(|status| u16::try_from(status).ok()),
            failure_kind: failure_kind.map(str::to_string),
            credits: None,
            latency_ms: None,
            ttfb_ms: None,
            request_bytes: None,
            response_bytes: None,
            fallback_reason: None,
            operational_class: None,
            remote_addr: None,
            client_ip: None,
            client_ip_source: None,
            client_ip_trusted: None,
            ip_headers: Vec::new(),
            forwarded_headers: Vec::new(),
            dropped_headers: Vec::new(),
            request_body_sha256: None,
            response_body_sha256: None,
            request_body_bytes: None,
            response_body_bytes: None,
            body_state: None,
            body_dropped_reason: None,
            attempts: Vec::new(),
        }
    }

    /// Builds the rebalance-audit event for the core usage spool.
    fn core_rebalance_audit_event(entry: &RebalanceAuditEntry) -> hikari_protocol::RequestEvent {
        let request_kind = classify_token_request_kind(
            &entry.path,
            Some(entry.method.as_str()),
            Some(&entry.request_body),
        );
        let upstream_operation =
            default_upstream_operation_for_request(&entry.path, &request_kind.key)
                .map(str::to_string);
        let counts_business_quota =
            request_log_counts_business_quota(&request_kind.key, Some(&entry.request_body));
        hikari_protocol::RequestEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            request_id: None,
            occurred_at: Some(
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            token_id: entry.auth_token_id.clone(),
            account_id: None,
            quota_leases: Vec::new(),
            method: Some(entry.method.as_str().to_string()),
            path: Some(entry.path.clone()),
            endpoint: Some(entry.path.clone()),
            // The control side rebuilds this entry without the request body, so the
            // classification must travel with the event; an empty body would otherwise
            // turn every control-plane message into `mcp:keepalive`.
            request_kind: Some(request_kind.key),
            upstream_operation,
            counts_business_quota: Some(counts_business_quota),
            gateway_mode: None,
            experiment_variant: None,
            proxy_session_id: entry.proxy_session_id.clone(),
            routing_subject_hash: entry.routing_subject_hash.clone(),
            outcome: entry.result_status.clone(),
            http_status: Some(entry.response_status.as_u16()),
            tavily_status: entry
                .tavily_status_code
                .and_then(|status| u16::try_from(status).ok()),
            failure_kind: entry.failure_kind.clone(),
            credits: None,
            latency_ms: None,
            ttfb_ms: None,
            request_bytes: None,
            response_bytes: None,
            fallback_reason: entry.fallback_reason.clone(),
            operational_class: Some(
                crate::core::OPERATIONAL_CLASS_REBALANCE_AUDIT.to_string(),
            ),
            remote_addr: None,
            client_ip: None,
            client_ip_source: None,
            client_ip_trusted: None,
            ip_headers: Vec::new(),
            forwarded_headers: Vec::new(),
            dropped_headers: Vec::new(),
            request_body_sha256: None,
            response_body_sha256: None,
            request_body_bytes: Some(entry.request_body.len() as u64),
            response_body_bytes: Some(entry.response_body.len() as u64),
            body_state: None,
            body_dropped_reason: None,
            attempts: Vec::new(),
        }
    }

    #[doc(hidden)]
    pub async fn public_blog_runtime_data(
        &self,
        metric_start: i64,
        history_start: i64,
        now: i64,
        historical_quota_timestamps: &[i64],
    ) -> Result<PublicBlogRuntimeData, ProxyError> {
        self.store()?
            .fetch_public_blog_runtime_data(
                metric_start,
                history_start,
                now,
                historical_quota_timestamps,
            )
            .await
    }

    #[doc(hidden)]
    pub async fn enqueue_rebalance_audit(&self, entry: RebalanceAuditEntry) -> bool {
        if let Some(core) = self.core_runtime() {
            let event = Self::core_rebalance_audit_event(&entry);
            core.record_usage(hikari_protocol::UsageEvent::RequestEvent(event));
            return true;
        }
        const MAX_AUDITS: usize = 64;
        const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;
        let entry_size = entry.payload_len();
        {
            let mut writer = self.observability_deferred_writer.lock().await;
            if entry_size > MAX_PAYLOAD_BYTES
                || writer.rebalance_audits.len() >= MAX_AUDITS
                || writer
                    .rebalance_audit_payload_bytes
                    .saturating_add(entry_size)
                    > MAX_PAYLOAD_BYTES
            {
                writer.rebalance_audit_stale = true;
                return false;
            }
            writer.rebalance_audit_payload_bytes = writer
                .rebalance_audit_payload_bytes
                .saturating_add(entry_size);
            writer.rebalance_audits.push_back(entry);
        }
        self.schedule_observability_deferred_writer().await;
        true
    }

    pub(crate) async fn flush_rebalance_audit_batch(
        &self,
        batch: Vec<RebalanceAuditEntry>,
    ) -> Result<(), Duration> {
        let Some(store) = self.key_store.get() else {
            return Err(self.requeue_rebalance_audits(batch, true).await);
        };
        let permit = match store.try_admit_observability_deferred_write() {
            Ok(permit) => permit,
            Err(reason) => {
                let delay = self.requeue_rebalance_audits(batch, true).await;
                tracing::debug!(
                    component = "observability",
                    event = "rebalance_audit_deferred",
                    defer_reason = reason.as_str(),
                );
                return Err(delay);
            }
        };
        let committed = store.log_rebalance_audit_entries(batch.clone()).await;
        let _ = &permit;
        let receipts = match committed {
            Ok(receipts) => receipts,
            Err(error) => {
                let transient = crate::store::is_transient_write_error(&error);
                let mut writer = self.observability_deferred_writer.lock().await;
                writer.rebalance_audit_stale = true;
                drop(writer);
                let delay = self.requeue_rebalance_audits(batch, true).await;
                if transient {
                    tracing::debug!(
                        component = "observability",
                        event = "rebalance_audit_flush_deferred",
                        defer_reason = "sqlite_contention",
                    );
                } else {
                    tracing::warn!(
                        component = "observability",
                        event = "rebalance_audit_flush_failed",
                        error_kind = "sqlite_write",
                    );
                }
                return Err(delay);
            }
        };
        for (entry, (_request_log_id, created_at)) in batch.into_iter().zip(receipts) {
            if self
                .record_server_pressure_event_from_deferred_audit(
                    // Rebalance audit rows intentionally do not carry the
                    // request-log fields used as rebuild source facts. Keep
                    // their derived delta through a source-fenced rebuild.
                    created_at,
                    &entry.result_status,
                )
                .await
                .is_err()
            {
                let mut writer = self.observability_deferred_writer.lock().await;
                writer.pressure_stale = true;
            }
        }
        self.reset_observability_deferred_backoff().await;
        Ok(())
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn wait_for_rebalance_audits_idle_for_test(&self) {
        loop {
            let idle = {
                let writer = self.observability_deferred_writer.lock().await;
                writer.rebalance_audits.is_empty() && !writer.flush_running
            };
            if idle {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) async fn requeue_rebalance_audits(
        &self,
        mut entries: Vec<RebalanceAuditEntry>,
        deferred: bool,
    ) -> Duration {
        let mut writer = self.observability_deferred_writer.lock().await;
        while let Some(entry) = entries.pop() {
            let entry_size = entry.payload_len();
            // The in-flight batch predates entries accepted while the write was
            // contended. Preserve it atomically; dropped newer best-effort
            // entries make coverage stale and are recoverable as diagnostics.
            while writer.rebalance_audits.len() >= 64
                || writer
                    .rebalance_audit_payload_bytes
                    .saturating_add(entry_size)
                    > 1024 * 1024
            {
                let Some(dropped) = writer.rebalance_audits.pop_back() else {
                    break;
                };
                writer.rebalance_audit_payload_bytes = writer
                    .rebalance_audit_payload_bytes
                    .saturating_sub(dropped.payload_len());
                writer.rebalance_audit_stale = true;
            }
            if writer.rebalance_audits.len() >= 64
                || writer
                    .rebalance_audit_payload_bytes
                    .saturating_add(entry_size)
                    > 1024 * 1024
            {
                writer.rebalance_audit_stale = true;
                continue;
            }
            writer.rebalance_audit_payload_bytes = writer
                .rebalance_audit_payload_bytes
                .saturating_add(entry_size);
            writer.rebalance_audits.push_front(entry);
        }
        if deferred {
            writer.consecutive_defers = writer.consecutive_defers.saturating_add(1);
        }
        Self::observability_defer_delay(writer.consecutive_defers)
    }

    /// Record a token usage log. Intended for /mcp proxy handler.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_local_request_log_without_key(
        &self,
        auth_token_id: Option<&str>,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: StatusCode,
        mcp_status: Option<i64>,
        request_body: &[u8],
        response_body: &[u8],
        result_status: &str,
        failure_kind: Option<&str>,
        forwarded_headers: &[String],
        dropped_headers: &[String],
        client_ip: Option<&ClientIpInfo>,
    ) -> Result<i64, ProxyError> {
        self.record_local_request_log_without_key_with_diagnostics(
            auth_token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            request_body,
            response_body,
            result_status,
            failure_kind,
            None,
            None,
            None,
            None,
            None,
            None,
            forwarded_headers,
            dropped_headers,
            client_ip,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_local_request_log_without_key_with_diagnostics(
        &self,
        auth_token_id: Option<&str>,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: StatusCode,
        mcp_status: Option<i64>,
        request_body: &[u8],
        response_body: &[u8],
        result_status: &str,
        failure_kind: Option<&str>,
        gateway_mode: Option<&str>,
        experiment_variant: Option<&str>,
        proxy_session_id: Option<&str>,
        routing_subject_hash: Option<&str>,
        upstream_operation: Option<&str>,
        fallback_reason: Option<&str>,
        forwarded_headers: &[String],
        dropped_headers: &[String],
        client_ip: Option<&ClientIpInfo>,
    ) -> Result<i64, ProxyError> {
        let request_log_id = self.log_attempt(AttemptLog {
                key_id: None,
                auth_token_id,
                method,
                path,
                query,
                status: Some(http_status),
                tavily_status_code: mcp_status,
                error: None,
                request_body,
                response_body,
                outcome: result_status,
                failure_kind,
                key_effect_code: KEY_EFFECT_NONE,
                key_effect_summary: None,
                binding_effect_code: KEY_EFFECT_NONE,
                binding_effect_summary: None,
                selection_effect_code: KEY_EFFECT_NONE,
                selection_effect_summary: None,
                gateway_mode,
                experiment_variant,
                proxy_session_id,
                routing_subject_hash,
                upstream_operation,
                fallback_reason,
                forwarded_headers,
                dropped_headers,
                client_ip,
            })
            .await?;

        if self.core_runtime().is_some() {
            // The core spooled the terminal request event; control derives pressure buckets.
            return Ok(request_log_id);
        }
        if let Err(err) = self
            .record_local_request_log_pressure_event(request_log_id)
            .await
        {
            tracing::warn!(
                component = "analysis_pressure",
                event = "server_pressure_local_request_log_upsert_failed",
                request_log_id,
                error = %err,
                "failed to update server pressure buckets for local request log"
            );
        }

        Ok(request_log_id)
    }

    pub(crate) async fn record_local_request_log_pressure_event(
        &self,
        request_log_id: i64,
    ) -> Result<(), ProxyError> {
        let event = self
            .store()?
            .fetch_server_pressure_event_for_request_log(request_log_id)
            .await?;
        if let Some(event) = event {
            let outcome = if event.result_status == OUTCOME_SUCCESS {
                UserBusinessCallOutcome::Success
            } else {
                UserBusinessCallOutcome::Failure
            };
            self.user_business_calls_1h_window
                .record_event(&event.user_id, event.request_log_id, event.created_at, outcome)
                .await;
            self.record_server_pressure_event(
                event.request_log_id,
                event.created_at,
                &event.result_status,
            )
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn record_control_materialized_request_log_pressure_event(
        &self,
        request_log_id: i64,
    ) -> Result<(), ProxyError> {
        let result = self
            .record_local_request_log_pressure_event(request_log_id)
            .await;
        if result.is_err() {
            self.mark_server_pressure_rebuild_needed().await;
        }
        result
    }

    pub async fn create_or_replace_mcp_session_binding(
        &self,
        binding: &McpSessionBinding,
    ) -> Result<(), ProxyError> {
        if let Some(core) = self.core_runtime() {
            if let Some(key_id) = binding.upstream_key_id.as_deref() {
                let subject = binding
                    .routing_subject_hash
                    .as_deref()
                    .unwrap_or(&binding.proxy_session_id);
                core.observe_affinity(
                    hikari_protocol::AffinityKind::McpSession,
                    subject,
                    key_id,
                    Some(&binding.proxy_session_id),
                    binding.auth_token_id.as_deref(),
                    binding.user_id.as_deref(),
                );
            }
            core.put_mcp_session(binding.clone());
            return Ok(());
        }
        self.store()?.create_or_replace_mcp_session(binding).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_or_replace_mcp_session_record(
        &self,
        proxy_session_id: &str,
        upstream_session_id: Option<&str>,
        upstream_key_id: Option<&str>,
        auth_token_id: Option<&str>,
        user_id: Option<&str>,
        protocol_version: Option<&str>,
        last_event_id: Option<&str>,
        gateway_mode: &str,
        experiment_variant: &str,
        ab_bucket: Option<i64>,
        routing_subject_hash: Option<&str>,
        fallback_reason: Option<&str>,
    ) -> Result<(), ProxyError> {
        let now = self.backend_time.now_ts();
        let binding = McpSessionBinding {
            proxy_session_id: proxy_session_id.to_string(),
            upstream_session_id: upstream_session_id.map(str::to_string),
            upstream_key_id: upstream_key_id.map(str::to_string),
            auth_token_id: auth_token_id.map(str::to_string),
            user_id: user_id.map(str::to_string),
            protocol_version: protocol_version.map(str::to_string),
            last_event_id: last_event_id.map(str::to_string),
            gateway_mode: gateway_mode.to_string(),
            experiment_variant: experiment_variant.to_string(),
            ab_bucket,
            routing_subject_hash: routing_subject_hash.map(str::to_string),
            fallback_reason: fallback_reason.map(str::to_string),
            rate_limited_until: None,
            last_rate_limited_at: None,
            last_rate_limit_reason: None,
            created_at: now,
            updated_at: now,
            expires_at: now + MCP_SESSION_RETENTION_SECS,
            revoked_at: None,
            revoke_reason: None,
        };
        if let Some(core) = self.core_runtime() {
            if let Some(key_id) = binding.upstream_key_id.as_deref() {
                let subject = binding
                    .routing_subject_hash
                    .as_deref()
                    .unwrap_or(&binding.proxy_session_id);
                core.observe_affinity(
                    hikari_protocol::AffinityKind::McpSession,
                    subject,
                    key_id,
                    Some(&binding.proxy_session_id),
                    binding.auth_token_id.as_deref(),
                    binding.user_id.as_deref(),
                );
            }
            core.put_mcp_session(binding.clone());
            return Ok(());
        }
        self.store()?.create_or_replace_mcp_session(&binding).await
    }

    pub async fn update_mcp_session_rebalance_metadata(
        &self,
        proxy_session_id: &str,
        routing_subject_hash: Option<&str>,
        fallback_reason: Option<&str>,
    ) -> Result<(), ProxyError> {
        let now = self.backend_time.now_ts();
        if let Some(core) = self.core_runtime() {
            core.update_mcp_session_rebalance_metadata(
                proxy_session_id,
                routing_subject_hash,
                fallback_reason,
                now,
                now + MCP_SESSION_RETENTION_SECS,
            );
            return Ok(());
        }
        self.store()?
            .update_mcp_session_rebalance_metadata(
                proxy_session_id,
                routing_subject_hash,
                fallback_reason,
                now,
                now + MCP_SESSION_RETENTION_SECS,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_token_attempt(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
    ) -> Result<(), ProxyError> {
        self.record_token_attempt_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_token_attempt_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
    ) -> Result<(), ProxyError> {
        self.record_token_attempt_request_log_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_token_attempt_request_log_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
        binding_effect_code: Option<&str>,
        binding_effect_summary: Option<&str>,
        selection_effect_code: Option<&str>,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<(), ProxyError> {
        let request_kind = classify_token_request_kind(path, Some(method.as_str()), None);
        self.record_token_attempt_with_kind_request_log_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            &request_kind,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            binding_effect_code,
            binding_effect_summary,
            selection_effect_code,
            selection_effect_summary,
            request_log_id,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_token_attempt_with_kind(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        request_kind: &TokenRequestKind,
    ) -> Result<(), ProxyError> {
        self.record_token_attempt_with_kind_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            request_kind,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_token_attempt_with_kind_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        request_kind: &TokenRequestKind,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
    ) -> Result<(), ProxyError> {
        self.record_token_attempt_with_kind_request_log_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            request_kind,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_token_attempt_with_kind_request_log_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        request_kind: &TokenRequestKind,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
        binding_effect_code: Option<&str>,
        binding_effect_summary: Option<&str>,
        selection_effect_code: Option<&str>,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<(), ProxyError> {
        self.record_token_attempt_with_kind_request_log_metadata_receipt(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            request_kind,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            binding_effect_code,
            binding_effect_summary,
            selection_effect_code,
            selection_effect_summary,
            request_log_id,
        )
        .await
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_token_attempt_with_kind_request_log_metadata_receipt(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        request_kind: &TokenRequestKind,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
        binding_effect_code: Option<&str>,
        binding_effect_summary: Option<&str>,
        selection_effect_code: Option<&str>,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<UserBusinessCallEventBridgeReceipt, ProxyError> {
        if let Some(core) = self.core_runtime() {
            // The core has no token-log table: the terminal attempt becomes one
            // `RequestEvent` on the usage spool and control materializes the token log.
            let event = Self::core_token_attempt_event(
                &core,
                token_id,
                method,
                path,
                http_status,
                mcp_status,
                result_status,
                failure_kind,
                request_kind,
            );
            core.record_usage(hikari_protocol::UsageEvent::RequestEvent(event));
            return Ok(UserBusinessCallEventBridgeReceipt::CoreSpooled { request_log_id });
        }
        let decision = self
            .store()?
            .insert_token_log(
                token_id,
                method,
                path,
                query,
                http_status,
                mcp_status,
                counts_business_quota,
                result_status,
                error_message,
                request_kind,
                failure_kind,
                key_effect_code.unwrap_or(KEY_EFFECT_NONE),
                key_effect_summary,
                binding_effect_code.unwrap_or(KEY_EFFECT_NONE),
                binding_effect_summary,
                selection_effect_code.unwrap_or(KEY_EFFECT_NONE),
                selection_effect_summary,
                request_log_id,
            )
            .await?;
        let receipt = self.apply_user_business_call_event_write(decision).await;
        if let UserBusinessCallEventBridgeReceipt::Applied {
            request_log_id,
            created_at,
            outcome,
        } = receipt
        {
            self.record_server_pressure_event(
                request_log_id,
                created_at,
                match outcome {
                    UserBusinessCallOutcome::Success => OUTCOME_SUCCESS,
                    UserBusinessCallOutcome::Failure => "error",
                },
            )
            .await?;
        }
        Ok(receipt)
    }

    async fn apply_user_business_call_event_write(
        &self,
        decision: UserBusinessCallEventWriteDecision,
    ) -> UserBusinessCallEventBridgeReceipt {
        let receipt = match decision {
            UserBusinessCallEventWriteDecision::Applied(event) => {
                let outcome = if event.result_status == OUTCOME_SUCCESS {
                    UserBusinessCallOutcome::Success
                } else {
                    UserBusinessCallOutcome::Failure
                };
                self.user_business_calls_1h_window
                    .record_event(&event.user_id, event.request_log_id, event.created_at, outcome)
                    .await;
                UserBusinessCallEventBridgeReceipt::Applied {
                    request_log_id: event.request_log_id,
                    created_at: event.created_at,
                    outcome,
                }
            }
            UserBusinessCallEventWriteDecision::Skipped {
                request_log_id,
                reason,
            } => UserBusinessCallEventBridgeReceipt::Skipped {
                request_log_id,
                reason,
            },
        };
        self.record_user_business_call_bridge_diagnostic(&receipt)
            .await;
        receipt
    }

    async fn record_user_business_call_bridge_diagnostic(
        &self,
        receipt: &UserBusinessCallEventBridgeReceipt,
    ) {
        const LOG_INTERVAL: Duration = Duration::from_secs(60);

        let now = self.backend_time.instant_now();
        let mut diagnostics = self.user_business_call_bridge_diagnostics.lock().await;
        match receipt {
            UserBusinessCallEventBridgeReceipt::Applied { .. } => {
                diagnostics.applied = diagnostics.applied.saturating_add(1);
            }
            UserBusinessCallEventBridgeReceipt::CoreSpooled { .. } => {}
            UserBusinessCallEventBridgeReceipt::Skipped { reason, .. } => match reason {
                UserBusinessCallEventSkipReason::MissingUserId => {
                    diagnostics.missing_user_id = diagnostics.missing_user_id.saturating_add(1);
                }
                UserBusinessCallEventSkipReason::NotBusinessQuota => {
                    diagnostics.not_business_quota =
                        diagnostics.not_business_quota.saturating_add(1);
                }
                UserBusinessCallEventSkipReason::MissingUpstreamOperation => {
                    diagnostics.missing_upstream_operation =
                        diagnostics.missing_upstream_operation.saturating_add(1);
                }
                UserBusinessCallEventSkipReason::QuotaExhausted => {
                    diagnostics.quota_exhausted = diagnostics.quota_exhausted.saturating_add(1);
                }
            },
        }
        if now.saturating_duration_since(diagnostics.window_started_at) < LOG_INTERVAL {
            return;
        }
        tracing::info!(
            component = "user_business_calls_1h",
            event = "business_call_event_bridge_summary",
            window_secs = now
                .saturating_duration_since(diagnostics.window_started_at)
                .as_secs(),
            applied = diagnostics.applied,
            skipped_missing_user_id = diagnostics.missing_user_id,
            skipped_not_business_quota = diagnostics.not_business_quota,
            skipped_missing_upstream_operation = diagnostics.missing_upstream_operation,
            skipped_quota_exhausted = diagnostics.quota_exhausted,
            "business-call event bridge summary"
        );
        *diagnostics = UserBusinessCallBridgeDiagnostics::new(now);
    }

    /// Persist a billable attempt before quota counters are charged, so it can be replayed if the
    /// process crashes after the upstream call succeeds.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        api_key_id: Option<&str>,
    ) -> Result<i64, ProxyError> {
        self.record_pending_billing_attempt_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            api_key_id,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
    ) -> Result<i64, ProxyError> {
        self.record_pending_billing_attempt_request_log_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            api_key_id,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_request_log_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
        binding_effect_code: Option<&str>,
        binding_effect_summary: Option<&str>,
        selection_effect_code: Option<&str>,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<i64, ProxyError> {
        let request_kind = classify_token_request_kind(path, Some(method.as_str()), None);
        self.record_pending_billing_attempt_with_kind_request_log_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            &request_kind,
            api_key_id,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            binding_effect_code,
            binding_effect_summary,
            selection_effect_code,
            selection_effect_summary,
            request_log_id,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_with_kind(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        request_kind: &TokenRequestKind,
        api_key_id: Option<&str>,
    ) -> Result<i64, ProxyError> {
        self.record_pending_billing_attempt_with_kind_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            request_kind,
            api_key_id,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_with_kind_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        request_kind: &TokenRequestKind,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
    ) -> Result<i64, ProxyError> {
        self.record_pending_billing_attempt_with_kind_request_log_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            request_kind,
            api_key_id,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_with_kind_request_log_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        request_kind: &TokenRequestKind,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
        binding_effect_code: Option<&str>,
        binding_effect_summary: Option<&str>,
        selection_effect_code: Option<&str>,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<i64, ProxyError> {
        let billing_subject = self.billing_subject_for_token(token_id).await?;
        self.record_pending_billing_attempt_for_subject_with_kind_request_log(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            &billing_subject,
            request_kind,
            api_key_id,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            binding_effect_code,
            binding_effect_summary,
            selection_effect_code,
            selection_effect_summary,
            request_log_id,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_for_subject(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        billing_subject: &str,
        api_key_id: Option<&str>,
    ) -> Result<i64, ProxyError> {
        self.record_pending_billing_attempt_for_subject_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            billing_subject,
            api_key_id,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_for_subject_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        billing_subject: &str,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
    ) -> Result<i64, ProxyError> {
        self.record_pending_billing_attempt_for_subject_request_log_metadata(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            billing_subject,
            api_key_id,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_for_subject_request_log_metadata(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        billing_subject: &str,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
        binding_effect_code: Option<&str>,
        binding_effect_summary: Option<&str>,
        selection_effect_code: Option<&str>,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<i64, ProxyError> {
        let request_kind = classify_token_request_kind(path, Some(method.as_str()), None);
        self.record_pending_billing_attempt_for_subject_with_kind_request_log(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            billing_subject,
            &request_kind,
            api_key_id,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            binding_effect_code,
            binding_effect_summary,
            selection_effect_code,
            selection_effect_summary,
            request_log_id,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_for_subject_with_kind(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        billing_subject: &str,
        request_kind: &TokenRequestKind,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
    ) -> Result<i64, ProxyError> {
        self.record_pending_billing_attempt_for_subject_with_kind_request_log(
            token_id,
            method,
            path,
            query,
            http_status,
            mcp_status,
            counts_business_quota,
            result_status,
            error_message,
            business_credits,
            billing_subject,
            request_kind,
            api_key_id,
            failure_kind,
            key_effect_code,
            key_effect_summary,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_pending_billing_attempt_for_subject_with_kind_request_log(
        &self,
        token_id: &str,
        method: &Method,
        path: &str,
        query: Option<&str>,
        http_status: Option<i64>,
        mcp_status: Option<i64>,
        counts_business_quota: bool,
        result_status: &str,
        error_message: Option<&str>,
        business_credits: i64,
        billing_subject: &str,
        request_kind: &TokenRequestKind,
        api_key_id: Option<&str>,
        failure_kind: Option<&str>,
        key_effect_code: Option<&str>,
        key_effect_summary: Option<&str>,
        binding_effect_code: Option<&str>,
        binding_effect_summary: Option<&str>,
        selection_effect_code: Option<&str>,
        selection_effect_summary: Option<&str>,
        request_log_id: Option<i64>,
    ) -> Result<i64, ProxyError> {
        if let Some(core) = self.core_runtime() {
            // The core role has no request log table. Record the attempt in the local
            // pending book (taking the preflight lease hold) and settle it against the
            // lease journal; no request log id is read or written.
            return Ok(core.record_pending_billing(
                token_id,
                billing_subject,
                business_credits,
                i64::from(counts_business_quota),
                &request_kind.key,
                result_status,
            ));
        }
        let (log_id, event) = self
            .store()?
            .insert_token_log_pending_billing(
                token_id,
                method,
                path,
                query,
                http_status,
                mcp_status,
                counts_business_quota,
                result_status,
                error_message,
                business_credits,
                billing_subject,
                request_kind,
                api_key_id,
                failure_kind,
                key_effect_code.unwrap_or(KEY_EFFECT_NONE),
                key_effect_summary,
                binding_effect_code.unwrap_or(KEY_EFFECT_NONE),
                binding_effect_summary,
                selection_effect_code.unwrap_or(KEY_EFFECT_NONE),
                selection_effect_summary,
                request_log_id,
            )
            .await?;
        let receipt = self.apply_user_business_call_event_write(event).await;
        if let UserBusinessCallEventBridgeReceipt::Applied {
            request_log_id,
            created_at,
            outcome,
        } = receipt
        {
            self.record_server_pressure_event(
                request_log_id,
                created_at,
                match outcome {
                    UserBusinessCallOutcome::Success => OUTCOME_SUCCESS,
                    UserBusinessCallOutcome::Failure => "error",
                },
            )
            .await?;
        }
        Ok(log_id)
    }

    pub async fn settle_pending_billing_attempt(
        &self,
        log_id: i64,
    ) -> Result<PendingBillingSettleOutcome, ProxyError> {
        if let Some(core) = self.core_runtime() {
            let Some(pending) = core.take_pending_billing(log_id) else {
                return Ok(match core.pending_billing_outcome(log_id) {
                    crate::core::BillingSettleOutcome::AlreadySettled => {
                        PendingBillingSettleOutcome::AlreadySettled
                    }
                    crate::core::BillingSettleOutcome::RetryLater => {
                        PendingBillingSettleOutcome::RetryLater
                    }
                });
            };
            // The terminal charge settles the preflight reservation with the actual
            // usage, so the spool carries one lease settlement for the request. Without
            // a reservation (no hold was taken) the charge consumes local leases directly.
            if let Some(reservation) = pending.reservation.as_ref() {
                core.hand_off_pending_charge(
                    &pending.token_id,
                    reservation.clone(),
                    pending.actual(),
                );
            }
            let charge = self
                .charge_token_quota(&pending.token_id, pending.credits)
                .await;
            core.clear_pending_charge(&pending.token_id);
            return match charge {
                Ok(()) => {
                    core.complete_pending_billing(log_id);
                    Ok(PendingBillingSettleOutcome::Charged)
                }
                Err(error) => {
                    core.restore_pending_billing(pending);
                    Err(error)
                }
            };
        }
        self.store()?.apply_pending_billing_log(log_id).await
    }

    pub async fn annotate_pending_billing_attempt(
        &self,
        log_id: i64,
        message: &str,
    ) -> Result<(), ProxyError> {
        if let Some(core) = self.core_runtime() {
            core.annotate_pending_billing(log_id, message);
            return Ok(());
        }
        self.store()?
            .annotate_pending_billing_log(log_id, message)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn force_pending_billing_claim_miss_once(&self, log_id: i64) {
        let Some(store) = self.key_store.get() else {
            return;
        };
        let mut forced = store.forced_pending_claim_miss_log_ids.lock().await;
        forced.insert(log_id);
    }

    #[doc(hidden)]
    #[allow(dead_code)]
    pub fn force_quota_subject_lock_loss_once_for_subject(&self, billing_subject: &str) {
        let Some(store) = self.key_store.get() else {
            return;
        };
        let mut forced = store
            .forced_quota_subject_lock_loss_subjects
            .lock()
            .expect("forced quota subject lock loss mutex poisoned");
        forced.insert(billing_subject.to_string());
    }

    /// Token summary since a timestamp
    pub async fn token_summary_since(
        &self,
        token_id: &str,
        since: i64,
        until: Option<i64>,
    ) -> Result<TokenSummary, ProxyError> {
        self.store()?
            .fetch_token_summary_since(token_id, since, until)
            .await
    }

    /// Token recent logs with optional before-id pagination
    pub async fn token_recent_logs(
        &self,
        token_id: &str,
        limit: usize,
        before_id: Option<i64>,
    ) -> Result<Vec<TokenLogRecord>, ProxyError> {
        self.store()?
            .fetch_token_logs(token_id, limit, before_id)
            .await
    }

    pub async fn token_recent_logs_by_billing(
        &self,
        token_id: &str,
        limit: usize,
        before_id: Option<i64>,
        billing_filter: TokenLogBillingFilter,
    ) -> Result<Vec<TokenLogRecord>, ProxyError> {
        self.store()?
            .fetch_token_logs_by_billing(token_id, limit, before_id, billing_filter)
            .await
    }

    /// Check and update quota usage for a token. Returns the latest counts and verdict.
    pub async fn check_token_quota(&self, token_id: &str) -> Result<TokenQuotaVerdict, ProxyError> {
        self.token_quota.check(token_id).await
    }

    /// Read-only snapshot of the current business quota usage for a token (hour/day/month).
    /// This does NOT increment any counters.
    pub async fn peek_token_quota(&self, token_id: &str) -> Result<TokenQuotaVerdict, ProxyError> {
        if let Some(core) = self.core_runtime() {
            let now = self.backend_time.now_ts();
            if !core.has_local_quota(token_id, now)
                && let Err(error) = core.ensure_quota_block(token_id, "preflight").await
            {
                tracing::warn!(
                    component = "core",
                    event = "lease_grant_failed",
                    token_id = %token_id,
                    err = %error,
                    "core lease grant failed; the local journal remains the only capacity"
                );
            }
            if let Some(verdict) = core.quota_verdict_for_token(token_id, now) {
                return Ok(verdict);
            }
        }
        let now = self.backend_time.now_utc();
        self.token_quota.snapshot_for_token(token_id, now).await
    }

    /// Read-only snapshot for a locked billing subject. Use this when a request must keep the
    /// same quota subject from precheck through charge even if token bindings change mid-flight.
    pub async fn peek_token_quota_for_subject(
        &self,
        billing_subject: &str,
    ) -> Result<TokenQuotaVerdict, ProxyError> {
        if let Some(core) = self.core_runtime() {
            let now = self.backend_time.now_ts();
            let subject = QuotaSubject::from_billing_subject(billing_subject)?;
            match &subject {
                QuotaSubject::Token(token_id) => {
                    if !core.has_local_quota(token_id, now)
                        && let Err(error) =
                            core.ensure_quota_block(token_id, "preflight").await
                    {
                        tracing::warn!(
                            component = "core",
                            event = "lease_grant_failed",
                            token_id = %token_id,
                            err = %error,
                            "core lease grant failed; the local journal remains the only capacity"
                        );
                    }
                    if let Some(verdict) = core.quota_verdict_for_token(token_id, now) {
                        return Ok(verdict);
                    }
                }
                QuotaSubject::Account(user_id) => {
                    if !core.has_local_account_quota(user_id, now)
                        && let Err(error) = core
                            .ensure_quota_block_for_account(user_id, "preflight")
                            .await
                    {
                        tracing::warn!(
                            component = "core",
                            event = "lease_grant_failed",
                            account_id = %user_id,
                            err = %error,
                            "core lease grant failed; the local journal remains the only capacity"
                        );
                    }
                    if let Some(verdict) = core.quota_verdict_for_account(user_id, now) {
                        return Ok(verdict);
                    }
                }
            }
        }
        let now = self.backend_time.now_utc();
        self.token_quota
            .snapshot_for_billing_subject(billing_subject, now)
            .await
    }

    /// Reserves local lease capacity for one billable request in the dedicated core role.
    ///
    /// Store-backed roles keep their existing preflight path and return `None`. In core
    /// the hold decrements the local lease journal immediately, so a block cannot be
    /// reused in full for its whole TTL; dropping the guard without a terminal settlement
    /// releases the unused capacity. When the remaining block does not cover the request,
    /// the reservation asks control for a new block.
    pub async fn hold_token_quota(
        &self,
        token_id: &str,
        billing_subject: Option<&str>,
        reserved_credits: i64,
        request_kind: &str,
    ) -> Result<Option<crate::core::CoreBillingHold>, ProxyError> {
        let Some(core) = self.core_runtime() else {
            return Ok(None);
        };
        let billing_subject = match billing_subject {
            Some(subject) => subject.to_string(),
            None => self.billing_subject_for_token(token_id).await?,
        };
        let requested = hikari_protocol::QuotaAmounts {
            credits: reserved_credits.max(0),
            raw_requests: 1,
            business_calls: 1,
        };
        core.hold_billing_lease(token_id, &billing_subject, requested, request_kind)
            .await
            .map(Some)
            .map_err(|denial| ProxyError::Other(format!("core lease hold denied: {denial}")))
    }

    /// Charge business quota usage for a token by Tavily credits (1:1).
    /// `credits <= 0` is treated as a no-op.
    pub async fn charge_token_quota(&self, token_id: &str, credits: i64) -> Result<(), ProxyError> {
        if let Some(core) = self.core_runtime() {
            let now = self.backend_time.now_ts();
            if let Some((reservation, actual)) = core.take_pending_charge(token_id) {
                return core
                    .settle_quota_charge(token_id, actual, &reservation, now)
                    .map_err(|error| {
                        ProxyError::Other(format!("settle core lease: {error}"))
                    });
            }
            core.consume_quota(token_id, credits, None, now)
                .map_err(|error| ProxyError::Other(format!("consume core lease: {error}")))?;
            return Ok(());
        }
        self.token_quota.charge(token_id, credits).await
    }
}

#[cfg(test)]
mod rebalance_audit_event_tests {
    use super::*;

    fn entry(path: &str, body: &[u8]) -> RebalanceAuditEntry {
        RebalanceAuditEntry {
            auth_token_id: None,
            method: Method::POST,
            path: path.to_string(),
            request_body: body.to_vec(),
            request_kind: None,
            response_status: StatusCode::OK,
            tavily_status_code: None,
            response_body: Vec::new(),
            result_status: "success".to_string(),
            failure_kind: None,
            proxy_session_id: None,
            routing_subject_hash: None,
            fallback_reason: None,
        }
    }

    #[test]
    fn audit_event_carries_control_plane_request_kind() {
        let ping_body = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let ping = TavilyProxy::core_rebalance_audit_event(&entry("/mcp", ping_body));
        assert_eq!(ping.request_kind.as_deref(), Some("mcp:ping"));
        assert_eq!(ping.request_body_bytes, Some(ping_body.len() as u64));

        let initialize = TavilyProxy::core_rebalance_audit_event(&entry(
            "/mcp",
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        ));
        assert_eq!(initialize.request_kind.as_deref(), Some("mcp:initialize"));

        let keepalive = TavilyProxy::core_rebalance_audit_event(&entry("/mcp", b""));
        assert_eq!(keepalive.request_kind.as_deref(), Some("mcp:keepalive"));
        assert_eq!(keepalive.upstream_operation.as_deref(), Some("mcp"));

        let http = TavilyProxy::core_rebalance_audit_event(&entry("/api/tavily/search", b""));
        assert_eq!(http.request_kind.as_deref(), Some("api:search"));
        assert_eq!(http.upstream_operation.as_deref(), Some("http_search"));
    }
}
