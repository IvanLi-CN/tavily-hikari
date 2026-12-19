#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Core,
    Control,
    All,
}

impl Role {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "core" => Ok(Self::Core),
            "control" => Ok(Self::Control),
            "all" => Ok(Self::All),
            other => Err(format!(
                "invalid role '{other}'; expected core, control, or all"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Control => "control",
            Self::All => "all",
        }
    }

    pub fn serves_control(self) -> bool {
        matches!(self, Self::Control | Self::All)
    }

    pub fn serves_core(self) -> bool {
        matches!(self, Self::Core | Self::All)
    }

    pub fn runs_schedulers(self) -> bool {
        self.serves_control()
    }
}

/// Startup source for the process proxy.
///
/// `control` and `all` arrive already assembled from PostgreSQL. The dedicated `core` role
/// builds its store-less shell here instead, because [`TavilyProxy::for_core`] reads its
/// offline forward-proxy defaults from the `CoreRuntime` snapshot and the runtime must
/// therefore be opened before the proxy exists.
pub enum ProxyStartup {
    Ready(Box<TavilyProxy>),
    Core {
        upstream: String,
        options: tavily_hikari::TavilyProxyOptions,
    },
}

impl ProxyStartup {
    /// The assembled proxy when the role opened its store during startup.
    pub fn ready(&self) -> Option<&TavilyProxy> {
        match self {
            Self::Ready(proxy) => Some(proxy.as_ref()),
            Self::Core { .. } => None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    addr: SocketAddr,
    proxy: ProxyStartup,
    static_dir: Option<PathBuf>,
    forward_auth: ForwardAuthConfig,
    admin_auth: AdminAuthOptions,
    dev_open_admin: bool,
    usage_base: String,
    api_key_ip_geo_origin: String,
    node_id: String,
    linuxdo_oauth: LinuxDoOAuthOptions,
    linuxdo_credit: LinuxDoCreditOptions,
    role: Role,
) -> Result<(), Box<dyn std::error::Error>> {
    serve_with_shutdown(
        addr,
        proxy,
        static_dir,
        forward_auth,
        admin_auth,
        dev_open_admin,
        usage_base,
        api_key_ip_geo_origin,
        node_id,
        linuxdo_oauth,
        linuxdo_credit,
        role,
        shutdown_signal(),
        None,
        #[cfg(test)]
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_with_shutdown(
    addr: SocketAddr,
    proxy: ProxyStartup,
    static_dir: Option<PathBuf>,
    forward_auth: ForwardAuthConfig,
    admin_auth: AdminAuthOptions,
    dev_open_admin: bool,
    usage_base: String,
    api_key_ip_geo_origin: String,
    node_id: String,
    linuxdo_oauth: LinuxDoOAuthOptions,
    linuxdo_credit: LinuxDoCreditOptions,
    role: Role,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ready: Option<tokio::sync::oneshot::Sender<Arc<AppState>>>,
    #[cfg(test)] prewarm_gate: Option<(
        tokio::sync::oneshot::Sender<Arc<AppState>>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
) -> Result<(), Box<dyn std::error::Error>> {
    let proxy = match proxy {
        ProxyStartup::Ready(proxy) => *proxy,
        ProxyStartup::Core { upstream, options } => {
            let core_config = tavily_hikari::core::CoreRuntimeConfig::from_env(&node_id)
                .map_err(|error| format!("core state configuration: {error}"))?;
            let runtime = tavily_hikari::core::CoreRuntime::open(core_config)
                .map_err(|error| format!("core state open failed: {error}"))?;
            let runtime_snapshot_revision = runtime.status().config_revision;
            let proxy = TavilyProxy::for_core(&upstream, options, runtime.clone())
                .await
                .map_err(|error| format!("core proxy shell unavailable: {error}"))?;
            tracing::info!(
                component = "startup",
                event = "core_runtime_attached",
                instance_id = %runtime.instance_id(),
                state_dir = %runtime.state_dir().display(),
                control_configured = runtime.client().is_some(),
                config_revision = runtime_snapshot_revision,
                "attached the core snapshot cache, lease journal, and usage spool"
            );
            // The runtime is attached before its pull/heartbeat/upload loops start, so the
            // loops only ever observe an already wired proxy shell.
            runtime.start().await;
            tracing::info!(
                component = "startup",
                event = "core_runtime_started",
                instance_id = %runtime.instance_id(),
                "started the core background loops"
            );
            proxy
        }
    };
    let blog_runtime_cors = if role.serves_control() {
        public_blog_runtime_cors_layer_from_env()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?
    } else {
        // The data plane does not serve the public blog metrics route, so control-plane
        // CORS configuration must not be able to block core startup.
        public_blog_runtime_cors_layer(Vec::new())
    };
    let AdminAuthOptions {
        forward_auth_enabled,
        builtin_auth_enabled,
        builtin_auth_password,
        builtin_auth_password_hash,
        passkey_auth_enabled,
        passkey_rp_id,
        passkey_rp_origin,
        passkey_challenge_ttl_secs,
        passkey_session_max_age_secs,
    } = admin_auth;
    let builtin_admin = BuiltinAdminAuth::new(
        builtin_auth_enabled,
        builtin_auth_password,
        builtin_auth_password_hash,
    );
    if role.serves_control() {
        match proxy.get_admin_password_settings().await {
            Ok(settings) => builtin_admin.apply_persisted_settings(settings),
            Err(err) => tracing::warn!(
                component = "startup",
                event = "admin_password_settings_load_failed",
                err = %err,
                "admin password settings load failed; using startup configuration"
            ),
        }
    }
    // The data plane serves no passkey endpoints, so control-plane passkey
    // configuration must not be able to block core startup either.
    let admin_passkey_scope = if role.serves_control() {
        match (&passkey_rp_id, &passkey_rp_origin) {
            (Some(rp_id), Some(rp_origin)) => Some(
                tavily_hikari::AdminPasskeyScope::new(&node_id, rp_id, rp_origin)
                    .map_err(|err| format!("invalid admin passkey scope: {err}"))?,
            ),
            _ => None,
        }
    } else {
        None
    };
    let admin_passkey = AdminPasskeyOptions {
        enabled: passkey_auth_enabled,
        rp_id: passkey_rp_id,
        rp_origin: passkey_rp_origin,
        scope: admin_passkey_scope,
        challenge_ttl_secs: passkey_challenge_ttl_secs.max(60),
        session_max_age_secs: passkey_session_max_age_secs.max(60),
    };
    if let Some(scope) = admin_passkey.scope.as_ref()
        && role.serves_control()
    {
        proxy.ensure_admin_passkey_scope(scope).await?;
    }
    if role.serves_control() {
        // The forward-proxy runtime persists xray and endpoint state through the key store;
        // the store-less core shell has none, so it leaves that startup to the control plane.
        proxy.ensure_forward_proxy_runtime_started().await?;
    }
    let state = Arc::new(AppState {
        proxy,
        static_dir: static_dir.clone(),
        forward_auth,
        forward_auth_enabled,
        builtin_admin,
        admin_passkey,
        linuxdo_oauth,
        linuxdo_credit,
        node_id,
        dev_open_admin,
        usage_base: usage_base.clone(),
        api_key_ip_geo_origin,
        dashboard_overview_cache: new_dashboard_overview_cache(),
        remote_attempt_admission: new_remote_attempt_admission(),
    });
    if role.serves_control() {
        match state.proxy.abandon_active_scheduled_jobs().await {
            Ok(count) if count > 0 => {
                tracing::warn!(
                    component = "scheduler",
                    event = "stale_jobs_abandoned",
                    count,
                    "scheduled-jobs: abandoned stale queued/running jobs from previous process"
                )
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(
                component = "scheduler",
                event = "stale_jobs_cleanup_failed",
                err = %err,
                "scheduled-jobs: stale queued/running cleanup warning"
            ),
        }
    }
    if role.serves_control() {
        tracing::info!(
            component = "startup",
            role = role.as_str(),
            event = "admin_auth_modes",
            forward_enabled = state.forward_auth_enabled,
            builtin_enabled = state.builtin_admin.is_enabled(),
            passkey_enabled = state.admin_passkey.enabled,
            passkey_configured = state.admin_passkey.is_configured(),
            dev_open_admin = state.dev_open_admin,
            "configured admin auth modes"
        );

        if !state.forward_auth_enabled {
            tracing::info!(
                component = "startup",
                event = "forward_auth_configuration",
                enabled = false,
                reason = "ADMIN_AUTH_FORWARD_ENABLED=false",
                "forward auth disabled"
            );
        } else if let Some(h) = state.forward_auth.user_header() {
            tracing::info!(
                component = "startup",
                event = "forward_auth_configuration",
                enabled = true,
                header = %h,
                admin_value_present = state.forward_auth.admin_value().is_some(),
                "forward auth enabled"
            );
        } else {
            tracing::warn!(
                component = "startup",
                event = "forward_auth_configuration",
                enabled = false,
                reason = "missing_user_header",
                admin_override_present = state.forward_auth.admin_override_name().is_some(),
                dev_open_admin = state.dev_open_admin,
                "forward auth disabled because no user header is configured"
            );
        }

        tracing::info!(
            component = "startup",
            event = "linuxdo_oauth_configuration",
            enabled = state.linuxdo_oauth.enabled,
            configured = state.linuxdo_oauth.is_enabled_and_configured(),
            redirect_configured = state.linuxdo_oauth.redirect_url.is_some(),
            "linuxdo oauth configuration loaded"
        );
        let (linuxdo_user_sync_hour, linuxdo_user_sync_minute) =
            state.linuxdo_oauth.user_sync_time();
        tracing::info!(
            component = "startup",
            event = "linuxdo_user_sync_configuration",
            scheduler_enabled = state.linuxdo_oauth.is_user_sync_scheduler_enabled(),
            oauth_ready = state.linuxdo_oauth.is_enabled_and_configured(),
            refresh_token_key = state.linuxdo_oauth.has_refresh_token_crypt_key(),
            sync_hour = linuxdo_user_sync_hour,
            sync_minute = linuxdo_user_sync_minute,
            "linuxdo user sync configuration loaded"
        );
        tracing::info!(
            component = "startup",
            event = "linuxdo_credit_configuration",
            enabled = state.linuxdo_credit.enabled,
            configured = state.linuxdo_credit.is_enabled_and_configured(),
            submit_url = %state.linuxdo_credit.submit_url,
            "linuxdo credit configuration loaded"
        );
    }
    let control_plane = if mounts_internal_control_plane(role) {
        let control_plane = Arc::new(
            tavily_hikari::control::ControlPlane::from_proxy(&state.proxy),
        );
        control_plane.spawn_fleet_startup();
        Some(control_plane)
    } else {
        None
    };
    let router = build_app_router(state.clone(), role, blog_runtime_cors, control_plane);

    // Reuse the same bounded singleflight that serves cold dashboard reads so
    // the first external clients after a rolling restart inherit its head
    // start instead of racing a one-second cold build.
    if role.serves_control() {
        prewarm_dashboard_overview_snapshot(&state).await;
    }

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound_addr = listener.local_addr()?;
    tracing::info!(
        component = "startup",
        event = "server_listening",
        role = role.as_str(),
        bind_addr = %bound_addr,
        "tavily proxy listening"
    );

    let mut metrics_exporter = tavily_hikari::observability::start_exporter(
        tavily_hikari::observability::global_metrics(),
    )
    .await;

    #[cfg(test)]
    if let Some((prewarm_blocked, prewarm_gate)) = prewarm_gate {
        let _ = prewarm_blocked.send(state.clone());
        let _ = prewarm_gate.await;
    }

    // Privacy status is an owner-facing derived read model. It must populate
    // last-good after readiness without delaying the listener or competing
    // with foreground work; requests only ever copy the immutable result.
    if role.serves_control() {
        prewarm_owner_read_models_after_ready(state.clone()).await;
    }
    if let Some(ready) = ready {
        let _ = ready.send(state.clone());
    }

    if role.runs_schedulers() {
        spawn_background_tasks_for_current_role(role, state.clone()).await;
        let post_ready_state = state.clone();
        tokio::spawn(async move {
            let _ = spawn_post_ready_serving_tasks(post_ready_state).await;
        });
    } else {
        tracing::info!(
            component = "startup",
            event = "schedulers_not_started",
            role = role.as_str(),
            "core role does not start control-plane schedulers or post-ready maintenance tasks"
        );
    }

    let shutdown_proxy = state.proxy.clone();
    let shutdown_state = state.clone();
    let post_shutdown_state = state.clone();
    let serve_result = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        if let Some(core) = shutdown_state.proxy.core_runtime() {
            // A graceful process stop is not an authoritative control drain. Persisting
            // `draining` here would make a Docker/host restart fail closed forever; the
            // control drain endpoint writes the durable desired state instead.
            core.shutdown().await;
        }
        if role.serves_control() {
            fence_admin_privacy_status_refresh(shutdown_state.as_ref()).await;
            fence_admin_alerts_workers(shutdown_state.as_ref()).await;
        }
        shutdown_proxy.shutdown_maintenance_runtime();
        shutdown_proxy.begin_sqlite_maintenance_run_shutdown();
        shutdown_proxy.nudge_request_stats_flush().await;
    })
    .await;
    if let Some(exporter) = metrics_exporter.take() {
        exporter.shutdown().await;
    }
    serve_result?;
    if role.serves_control() {
        shutdown_admin_privacy_status_refresh(post_shutdown_state.as_ref()).await;
        shutdown_admin_alerts_workers(post_shutdown_state.as_ref()).await;
    }
    if let Err(err) = post_shutdown_state
        .proxy
        .shutdown_request_stats_coalescer(Duration::from_secs(20))
        .await
    {
        tracing::warn!(
            component = "shutdown",
            event = "request_stats_drain_timeout",
            err = %err,
            "request stats coalescer did not drain before shutdown grace period"
        );
    }
    if !post_shutdown_state
        .proxy
        .shutdown_sqlite_maintenance_bulk(Duration::from_secs(5))
        .await
    {
        tracing::warn!(
            component = "shutdown",
            event = "sqlite_maintenance_drain_timeout",
            "SQLite maintenance did not reach a safe boundary before shutdown"
        );
    }
    tracing::info!(
        component = "shutdown",
        event = "server_shutdown_complete",
        "server shut down gracefully"
    );
    Ok(())
}

fn build_control_router(blog_runtime_cors: CorsLayer) -> Router<Arc<AppState>> {
    Router::new()
        .route("/health", get(health_check))
        .route("/api/debug/headers", get(debug_headers))
        .route("/api/debug/is-admin", get(debug_is_admin))
        .route("/api/debug/forward-auth", get(get_forward_auth_debug))
        .route("/api/debug/admin", get(get_admin_debug))
        .route("/api/public/events", get(sse_public))
        .route("/api/public/logs", get(get_public_logs))
        .route("/api/token/metrics", get(get_token_metrics_public))
        .route("/api/events", get(sse_dashboard))
        .route("/api/version", get(get_versions))
        .route("/api/profile", get(get_profile))
        .route("/api/dashboard/overview", get(get_dashboard_overview))
        .route(
            "/auth/linuxdo",
            get(get_linuxdo_auth).post(post_linuxdo_auth),
        )
        .route("/auth/linuxdo/callback", get(get_linuxdo_callback))
        .route("/auth/linuxdo/finalize", post(post_linuxdo_finalize))
        .route("/api/user/logout", post(post_user_logout))
        .route("/api/user/token", get(get_user_token))
        .route("/api/user/dashboard", get(get_user_dashboard))
        .route(
            "/api/user/dashboard/overview",
            get(get_user_dashboard_overview),
        )
        .route("/api/user/dashboard/events", get(sse_user_dashboard))
        .route("/api/user/billing/summary", get(get_user_billing_summary))
        .route(
            "/api/user/debug-info-sharing",
            put(put_user_debug_info_sharing),
        )
        .route("/api/user/announcements", get(get_user_announcements))
        .route(
            "/api/user/announcements/history",
            get(get_user_announcement_history),
        )
        .route("/api/user/recharge/config", get(get_user_recharge_config))
        .route("/api/user/recharge/quote", post(post_user_recharge_quote))
        .route(
            "/api/user/recharge/orders",
            get(get_user_recharge_orders).post(post_user_recharge_order),
        )
        .route(
            "/api/user/recharge/orders/:out_trade_no",
            get(get_user_recharge_order),
        )
        .route("/api/linuxdo-credit/notify", get(get_linuxdo_credit_notify))
        .route("/api/user/tokens", get(get_user_tokens))
        .route("/api/user/tokens/:id", get(get_user_token_detail))
        .route("/api/user/tokens/:id/secret", get(get_user_token_secret))
        .route(
            "/api/user/tokens/:id/secret/rotate",
            post(rotate_user_token_secret),
        )
        .route("/api/user/tokens/:id/logs", get(get_user_token_logs))
        .route("/api/user/tokens/:id/events", get(sse_user_token))
        .route(
            "/api/admin/registration",
            get(get_admin_registration_settings),
        )
        .route(
            "/api/admin/registration",
            patch(patch_admin_registration_settings),
        )
        .route("/api/admin/login", post(post_admin_login))
        .route("/api/admin/logout", post(post_admin_logout))
        .route(
            "/api/admin/password",
            get(get_admin_password)
                .put(put_admin_password)
                .patch(patch_admin_password)
                .delete(delete_admin_password),
        )
        .route(
            "/api/admin/passkey/authentication/start",
            post(post_admin_passkey_authentication_start),
        )
        .route(
            "/api/admin/passkey/authentication/finish",
            post(post_admin_passkey_authentication_finish),
        )
        .route(
            "/api/admin/passkey/reset/:token/registration/start",
            post(post_admin_passkey_reset_registration_start),
        )
        .route(
            "/api/admin/passkey/reset/:token/registration/finish",
            post(post_admin_passkey_reset_registration_finish),
        )
        .route("/api/admin/passkeys", get(get_admin_passkeys))
        .route(
            "/api/admin/passkeys/:credential_id",
            patch(patch_admin_passkey).delete(delete_admin_passkey),
        )
        .route(
            "/api/admin/passkeys/registration/start",
            post(post_admin_passkey_registration_start),
        )
        .route(
            "/api/admin/passkeys/registration/finish",
            post(post_admin_passkey_registration_finish),
        )
        .route("/api/tavily/usage", get(tavily_http_usage))
        .route("/api/summary", get(fetch_summary))
        .route("/api/summary/windows", get(fetch_summary_windows))
        .route(
            "/api/analysis/pressure",
            get(get_analysis_pressure_snapshot),
        )
        .route("/api/users/rankings", get(get_user_rankings))
        .route("/api/users/rankings/events", get(sse_user_rankings))
        .route("/api/settings", get(get_settings))
        .route("/api/settings/system", put(put_system_settings))
        .route(
            "/api/settings/system/status",
            get(get_upstream_privacy_status),
        )
        .route(
            "/api/settings/system/privacy-status",
            get(get_upstream_privacy_status),
        )
        .route(
            "/api/settings/system/mcp-session-bindings",
            get(get_admin_mcp_session_bindings),
        )
        .route(
            "/api/settings/system/mcp-session-bindings/revoke-selected",
            post(post_revoke_selected_admin_mcp_session_bindings),
        )
        .route(
            "/api/settings/system/mcp-session-bindings/revoke-filtered",
            post(post_revoke_filtered_admin_mcp_session_bindings),
        )
        .route("/api/admin/recharges", get(get_admin_recharges))
        .route(
            "/api/admin/recharges/:out_trade_no/refund",
            post(post_admin_recharge_refund),
        )
        .route(
            "/api/admin/recharges/:out_trade_no/refund-only",
            post(post_admin_recharge_refund_only),
        )
        .route("/api/admin/totp", get(get_admin_totp_status))
        .route("/api/admin/totp/setup", post(post_admin_totp_setup))
        .route("/api/admin/totp/confirm", post(post_admin_totp_confirm))
        .route("/api/admin/totp/reset", post(post_admin_totp_reset))
        .route("/api/admin/totp/disable", post(post_admin_totp_disable))
        .route(
            "/api/settings/client-ip/observed-headers",
            get(get_observed_client_ip_requests),
        )
        .route(
            "/api/settings/forward-proxy",
            get(get_forward_proxy_settings).put(put_forward_proxy_settings),
        )
        .route(
            "/api/settings/forward-proxy/validate",
            post(post_forward_proxy_candidate_validation),
        )
        .route(
            "/api/settings/forward-proxy/revalidate",
            post(post_forward_proxy_revalidate),
        )
        .route(
            "/api/settings/forward-proxy/nodes/state",
            post(post_forward_proxy_node_state),
        )
        .route(
            "/api/stats/forward-proxy/summary",
            get(get_forward_proxy_dashboard_summary),
        )
        .route(
            "/api/stats/forward-proxy/errors",
            get(get_forward_proxy_error_stats),
        )
        .route(
            "/api/stats/forward-proxy",
            get(get_forward_proxy_live_stats),
        )
        .route("/api/public/metrics", get(get_public_metrics))
        .route(
            "/api/public/metrics/v1/tavily-hikari",
            public_blog_runtime_method_router(blog_runtime_cors),
        )
        .route("/api/keys", get(list_keys))
        .route("/api/keys", post(create_api_key))
        .route("/api/keys/validate", post(post_validate_api_keys))
        .route("/api/keys/batch", post(create_api_keys_batch))
        .route("/api/keys/bulk-actions", post(post_api_key_bulk_actions))
        .route("/api/keys/:id", get(get_api_key_detail))
        .route(
            "/api/keys/:id/quarantine",
            delete(delete_api_key_quarantine),
        )
        .route("/api/keys/:id/sync-usage", post(post_sync_key_usage))
        .route("/api/keys/:id/secret", get(get_api_key_secret))
        .route("/api/keys/:id", delete(delete_api_key))
        .route("/api/keys/:id/status", patch(update_api_key_status))
        .route("/api/jobs", get(list_jobs))
        .route("/api/jobs/trigger", post(post_trigger_job))
        .route("/api/logs", get(list_logs))
        .route("/api/logs/list", get(list_logs_cursor))
        .route("/api/logs/catalog", get(get_logs_catalog))
        .route("/api/logs/:log_id/details", get(get_log_details))
        .route("/api/announcements", get(get_announcements))
        .route("/api/announcements", post(create_announcement))
        .route("/api/announcements/:id", patch(update_announcement))
        .route("/api/announcements/:id/publish", post(publish_announcement))
        .route("/api/announcements/:id/archive", post(archive_announcement))
        .route("/api/alerts/catalog", get(get_alert_catalog))
        .route("/api/alerts/events", get(get_alert_events))
        .route("/api/alerts/groups", get(get_alert_groups))
        .route("/api/user-tags", get(list_user_tags))
        .route("/api/user-tags", post(create_user_tag))
        .route("/api/user-tags/:tag_id", patch(update_user_tag))
        .route("/api/user-tags/:tag_id", delete(delete_user_tag))
        .route("/api/users", get(list_users))
        .route("/api/users/:id", get(get_user_detail))
        .route(
            "/api/users/:id/entitlements",
            get(list_user_entitlements).post(create_user_entitlement),
        )
        .route("/api/users/:id/usage-series", get(get_user_usage_series))
        .route("/api/users/:id/tokens", post(create_user_token))
        .route("/api/users/:id/tokens/:token_id", delete(delete_user_token))
        .route(
            "/api/users/:id/broken-key-limit",
            patch(update_user_broken_key_limit),
        )
        .route(
            "/api/users/:id/broken-keys",
            get(get_user_monthly_broken_keys),
        )
        .route("/api/users/:id/tags", post(bind_user_tag))
        .route("/api/users/:id/tags/:tag_id", delete(unbind_user_tag))
        // Key details
        .route("/api/keys/:id/metrics", get(get_key_metrics))
        .route("/api/keys/:id/logs", get(get_key_logs))
        .route("/api/keys/:id/logs/list", get(get_key_logs_list))
        .route("/api/keys/:id/logs/catalog", get(get_key_logs_catalog))
        .route("/api/keys/:id/logs/page", get(get_key_logs_page))
        .route(
            "/api/keys/:id/logs/:log_id/details",
            get(get_key_log_details),
        )
        .route("/api/keys/:id/sticky-users", get(get_key_sticky_users))
        .route("/api/keys/:id/sticky-nodes", get(get_key_sticky_nodes))
        // Token details
        .route("/api/tokens/:id", get(get_token_detail))
        .route("/api/tokens/:id/metrics", get(get_token_metrics))
        .route(
            "/api/tokens/:id/metrics/usage-series",
            get(get_token_usage_series),
        )
        .route(
            "/api/tokens/:id/metrics/hourly",
            get(get_token_hourly_breakdown),
        )
        .route("/api/tokens/leaderboard", get(get_token_leaderboard))
        .route("/api/tokens/unbound-usage", get(list_unbound_token_usage))
        .route("/api/tokens/:id/logs", get(get_token_logs))
        .route("/api/tokens/:id/logs/list", get(get_token_logs_list))
        .route("/api/tokens/:id/logs/catalog", get(get_token_logs_catalog))
        .route("/api/tokens/:id/logs/page", get(get_token_logs_page))
        .route(
            "/api/tokens/:id/logs/:log_id/details",
            get(get_token_log_details),
        )
        .route(
            "/api/tokens/:id/broken-keys",
            get(get_token_monthly_broken_keys),
        )
        .route("/api/tokens/:id/events", get(sse_token))
        // Access token management (admin only)
        .route("/api/tokens", get(list_tokens))
        .route("/api/tokens", post(create_token))
        .route("/api/tokens/groups", get(list_token_groups))
        .route("/api/tokens/batch", post(create_tokens_batch))
        .route(
            "/api/tokens/batch/status",
            patch(update_tokens_status_batch),
        )
        .route("/api/tokens/batch", delete(delete_tokens_batch))
        .route("/api/tokens/:id", delete(delete_token))
        .route("/api/tokens/:id/status", patch(update_token_status))
        .route("/api/tokens/:id/note", patch(update_token_note))
        .route("/api/tokens/:id/secret", get(get_token_secret))
        .route("/api/tokens/:id/secret/rotate", post(rotate_token_secret))
        .route("/", get(serve_index))
        .route("/index.html", get(serve_public_index_shell))
        .route("/admin", get(serve_admin_index))
        .route("/admin/", get(serve_admin_index))
        .route("/admin.html", get(serve_admin_shell))
        .route("/admin/*path", get(serve_admin_index))
        .route("/console", get(serve_console_index))
        .route("/console/", get(serve_console_index))
        .route("/console.html", get(serve_console_shell))
        .route("/console/*path", get(serve_console_shell))
        .route("/login", get(serve_login))
        .route("/login/", get(serve_login))
        .route("/login.html", get(serve_login_shell))
        .route("/registration-paused", get(serve_registration_paused_index))
        .route(
            "/registration-paused/",
            get(serve_registration_paused_index),
        )
        .route(
            "/registration-paused.html",
            get(serve_registration_paused_shell),
        )
        .route("/favicon.svg", get(serve_favicon))
        .route("/version.json", get(serve_version_json))
        .route("/manifest.webmanifest", get(serve_public_manifest))
        .route("/manifest-admin.webmanifest", get(serve_admin_manifest))
        .route("/sw-public.js", get(serve_public_sw))
        .route("/sw-admin.js", get(serve_admin_sw))
        .route("/pwa/*path", get(serve_pwa_asset))
        .route("/assets", get(serve_assets_root))
        .route("/assets/*path", get(serve_asset))
}

fn build_data_router(state: Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/mcp", any(proxy_handler))
        .route("/mcp/*path", any(mcp_subpath_reject_handler))
        .route("/api/tavily/search", post(tavily_http_search))
        .route("/api/tavily/extract", post(tavily_http_extract))
        .route("/api/tavily/crawl", post(tavily_http_crawl))
        .route("/api/tavily/map", post(tavily_http_map))
        .route("/api/tavily/research", post(tavily_http_research))
        .route(
            "/api/tavily/research/:request_id",
            get(tavily_http_research_result),
        )
        .layer(axum::middleware::from_fn_with_state(
            state,
            core_admission_gate,
        ))
}

async fn core_admission_gate(
    State(state): State<Arc<AppState>>,
    request: Request<Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(core) = state.proxy.core_runtime()
        && core.desired_state() != hikari_protocol::DesiredState::Active
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "core is draining
",
        )
            .into_response();
    }
    next.run(request).await
}

/// Administrator predicate handed to the fleet console router.
///
/// The console router lives in the library, which cannot see the host state, so session
/// validation stays here: the router only receives the answer, plus the operator to name
/// in the audit record of a mutation.
async fn console_admin(
    state: Arc<AppState>,
    headers: axum::http::HeaderMap,
) -> Option<tavily_hikari::control::console::ConsoleActor> {
    if !is_admin_request(state.as_ref(), &headers).await {
        return None;
    }
    // The request is already authorized; this only labels who made the change. An
    // unnamed administrator is still recorded, because an audit row with no actor at all
    // is the case worth avoiding.
    let actor = admin_maintenance_actor(state.as_ref(), &headers, None).await;
    let label = actor
        .actor_display_name
        .or(actor.actor_user_id)
        .unwrap_or_else(|| "administrator".to_string());
    Some(tavily_hikari::control::console::ConsoleActor(label))
}

/// Internal core/control endpoints belong to the dedicated control role only; the
/// combined `all` role intentionally keeps them unmounted.
fn mounts_internal_control_plane(role: Role) -> bool {
    role == Role::Control
}

/// Core-owned runtime endpoints are exposed only by the dedicated core role.
fn mounts_core_plane(role: Role) -> bool {
    role == Role::Core
}

fn build_app_router(
    state: Arc<AppState>,
    role: Role,
    blog_runtime_cors: CorsLayer,
    control_plane: Option<Arc<tavily_hikari::control::ControlPlane>>,
) -> Router {
    let mut router = Router::<Arc<AppState>>::new();
    if role.serves_control() {
        router = router.merge(build_control_router(blog_runtime_cors));
    }
    if mounts_internal_control_plane(role) {
        let control_plane = control_plane
            .unwrap_or_else(|| {
                Arc::new(tavily_hikari::control::ControlPlane::from_proxy(
                    &state.proxy,
                ))
            });
        tracing::info!(
            component = "startup",
            event = "control_internal_plane_mounted",
            token_configured = control_plane.control_token_configured(),
            postgresql_attached = control_plane.postgresql_attached(),
            "mounted control internal protocol routes"
        );
        // The console router is the only browser-facing surface over the fleet; it
        // authenticates the administrator session instead of the internal fleet token.
        let console_plane = Arc::clone(&control_plane);
        let guard_state: Arc<AppState> = state.clone();
        router = router.merge(tavily_hikari::control::console_router(
            console_plane.clone(),
            move |headers| {
                let state = guard_state.clone();
                async move { console_admin(state, headers).await }
            },
        ));
        router = router.merge(tavily_hikari::control::internal_router(control_plane));
    }
    if mounts_core_plane(role) {
        let core_internal = Router::new()
            .route(
                tavily_hikari::core::api::META_PATH,
                get(core_meta_endpoint),
            )
            .route(
                tavily_hikari::core::api::STATUS_PATH,
                get(core_status_endpoint),
            )
            .route(
                tavily_hikari::core::api::DRAIN_PATH,
                post(core_drain_endpoint),
            )
            .layer(axum::middleware::from_fn(require_core_drain_token));
        router = router.merge(core_internal);
    }
    if role.serves_core() {
        router = router.merge(build_data_router(state.clone()));
    }
    router = router
        .route("/healthz", get(healthz_probe))
        .route("/readyz", get(readyz_probe));
    if role.serves_control() {
        router = router
            .route("/__404", get(not_found_landing))
            .fallback(spa_not_found_fallback);
    } else {
        router = router.fallback(plain_not_found_fallback);
    }
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            db_maintenance_http_gate,
        ))
        // Keep operational request metrics on the complete business router,
        // including fallback and maintenance-gated terminal responses.
        .layer(axum::middleware::from_fn(
            tavily_hikari::observability::http_metrics_middleware,
        ))
        .with_state(state)
}

async fn healthz_probe() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn readyz_probe(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if let Some(core) = state.proxy.core_runtime() {
        // The core role owns no local xray runtime and serves from its snapshot cache, so a
        // valid, unexpired snapshot is the whole readiness contract. Without one the probe
        // fails closed instead of reporting ready on an empty key set.
        return if core.is_ready() {
            (StatusCode::OK, "ok")
        } else {
            (StatusCode::SERVICE_UNAVAILABLE, "core config not ready")
        };
    }
    if state.proxy.is_forward_proxy_xray_ready_strict().await {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "xray not ready")
    }
}

async fn core_meta_endpoint(
    State(state): State<Arc<AppState>>,
) -> Result<Json<tavily_hikari::core::client::MetaResponse>, StatusCode> {
    let core = state.proxy.core_runtime().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(tavily_hikari::core::api::meta(&core)))
}

async fn core_status_endpoint(
    State(state): State<Arc<AppState>>,
) -> Result<Json<tavily_hikari::core::CoreStatus>, StatusCode> {
    let core = state.proxy.core_runtime().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(tavily_hikari::core::api::status(&core)))
}

async fn require_core_drain_token(
    request: axum::http::Request<Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if tavily_hikari::core::api::internal_authorized(request.headers()) {
        return next.run(request).await;
    }
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(hikari_protocol::ErrorEnvelope {
            protocol_version: hikari_protocol::PROTOCOL_VERSION,
            code: "unauthorized".to_string(),
            message: "missing or invalid core internal bearer token".to_string(),
            retryable: false,
            details: serde_json::Value::Null,
        }),
    )
        .into_response();
    response.headers_mut().insert(
        axum::http::header::WWW_AUTHENTICATE,
        axum::http::HeaderValue::from_static("Bearer"),
    );
    response
}

async fn core_drain_endpoint(
    State(state): State<Arc<AppState>>,
    payload: Result<
        Json<tavily_hikari::core::api::DrainRequest>,
        axum::extract::rejection::JsonRejection,
    >,
) -> axum::response::Response {
    let Some(core) = state.proxy.core_runtime() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let request = match payload {
        Ok(Json(request)) => request,
        Err(rejection) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(hikari_protocol::ErrorEnvelope {
                    protocol_version: hikari_protocol::PROTOCOL_VERSION,
                    code: "invalid_payload".to_string(),
                    message: rejection.body_text(),
                    retryable: false,
                    details: serde_json::Value::Null,
                }),
            )
                .into_response();
        }
    };
    match tavily_hikari::core::api::drain(&core, request) {
        Ok(response) => Json(response).into_response(),
        Err(error) => (error.status(), Json(error.envelope())).into_response(),
    }
}

async fn supports_html(headers: &HeaderMap) -> bool {
    let accept = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if accept.contains("text/html") {
        return true;
    }
    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    ua.contains("mozilla/")
}

async fn spa_not_found_fallback(req: Request<Body>) -> Response<Body> {
    let headers = req.headers().clone();
    if supports_html(&headers).await {
        // 302 for GET/HEAD; 303 for others
        let uri = req.uri();
        let pq = uri
            .path_and_query()
            .map(|v| v.as_str())
            .unwrap_or(uri.path());
        let target = format!("/__404?path={}", urlencoding::encode(pq));
        match *req.method() {
            Method::GET | Method::HEAD => Redirect::temporary(&target).into_response(),
            _ => Redirect::to(&target).into_response(), // 303 See Other
        }
    } else {
        (StatusCode::NOT_FOUND, Body::empty()).into_response()
    }
}

async fn plain_not_found_fallback() -> Response<Body> {
    (StatusCode::NOT_FOUND, Body::empty()).into_response()
}

fn spawn_business_background_tasks(state: Arc<AppState>) {
    tavily_hikari::observability::global_metrics().record_background(
        "background_tasks",
        "success",
        "started",
    );
    spawn_maintenance_worker(state.clone());
    spawn_upstream_reconciliation_startup_resume(state.clone());
    spawn_scheduled_job_stale_reaper(state.clone());
    spawn_quota_sync_scheduler(state.clone());
    spawn_token_usage_rollup_scheduler(state.clone());
    spawn_auth_token_logs_gc_scheduler(state.clone());
    spawn_mcp_sessions_gc_scheduler(state.clone());
    spawn_mcp_session_init_backoffs_gc_scheduler(state.clone());
    spawn_request_logs_gc_scheduler(state.clone());
    spawn_scheduled_jobs_retention_scheduler(state.clone());
    spawn_dashboard_rollup_integrity_scheduler(state.clone());
    spawn_dashboard_alert_projection_scheduler(state.clone());
    spawn_auth_token_logs_alert_index_ensure_scheduler(state.clone());
    if state.linuxdo_oauth.is_user_sync_scheduler_enabled() {
        spawn_linuxdo_user_status_sync_scheduler(state.clone());
    }
    spawn_linuxdo_user_tag_binding_refresh_scheduler(state.clone());
    let _linuxdo_credit_recharge_lifecycle_scheduler =
        spawn_linuxdo_credit_recharge_lifecycle_scheduler(state.clone());
    let _forward_proxy_geo_refresh_scheduler =
        spawn_forward_proxy_geo_refresh_scheduler(state.clone());
    spawn_forward_proxy_maintenance_scheduler(state.clone());
}

fn background_tasks_disabled_via_env() -> bool {
    std::env::var("TAVILY_DISABLE_BACKGROUND_TASKS")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

async fn spawn_background_tasks_for_current_role(role: Role, state: Arc<AppState>) -> bool {
    if !role.runs_schedulers() {
        tracing::info!(
            component = "startup",
            event = "schedulers_not_started",
            role = role.as_str(),
            "background schedulers are owned by the control role"
        );
        return false;
    }
    if background_tasks_disabled_via_env() {
        state.proxy.stop_maintenance_runtime_for_writable_tenure();
        tracing::info!(
            component = "startup",
            event = "background_tasks_disabled_via_env",
            "background tasks disabled via TAVILY_DISABLE_BACKGROUND_TASKS"
        );
        return false;
    }
    spawn_business_background_tasks(state);
    true
}

async fn spawn_post_ready_serving_tasks(state: Arc<AppState>) -> bool {
    if background_tasks_disabled_via_env() {
        state.proxy.stop_maintenance_runtime_for_writable_tenure();
        tracing::info!(
            component = "startup",
            event = "post_ready_tasks_disabled_via_env",
            "post-ready non-core tasks disabled via TAVILY_DISABLE_BACKGROUND_TASKS"
        );
        return false;
    }
    match state
        .proxy
        .claim_post_ready_serving_tasks_for_writable_tenure()
    {
        tavily_hikari::PostReadyServingTasksClaim::Start => {}
        tavily_hikari::PostReadyServingTasksClaim::Suppressed { should_log } => {
            if should_log {
                tracing::info!(
                    component = "startup",
                    event = "post_ready_tasks_suppressed",
                    node_id = %state.node_id,
                    pressure_spawned = false,
                    business_calls_spawned = false,
                    reason = "already_started",
                    "post-ready non-core tasks already started"
                );
            }
            return false;
        }
    }
    state
        .proxy
        .start_maintenance_runtime_for_writable_tenure(maintenance_worker_wake_for_state(
            state.as_ref(),
        ));
    let pressure = state
        .proxy
        .spawn_server_pressure_buckets_rebuild_if_stale_on_startup()
        .await;
    let business_calls = state.proxy.spawn_user_business_calls_1h_backfill_once();
    tracing::info!(
        component = "startup",
        event = "post_ready_tasks_started",
        node_id = %state.node_id,
        pressure_spawned = pressure,
        business_calls_spawned = business_calls,
        reason = "post_ready",
        "post-ready non-core tasks started"
    );
    pressure || business_calls
}

async fn wait_for_ctrl_c() -> &'static str {
    match signal::ctrl_c().await {
        Ok(()) => "ctrl_c",
        Err(err) => {
            tracing::error!(
                component = "shutdown",
                event = "ctrl_c_listener_failed",
                err = %err,
                "Failed to listen for Ctrl+C"
            );
            "ctrl_c_error"
        }
    }
}

#[cfg(unix)]
async fn wait_for_sigterm() -> &'static str {
    match unix_signal(SignalKind::terminate()) {
        Ok(mut sigterm) => {
            sigterm.recv().await;
            "sigterm"
        }
        Err(err) => {
            tracing::error!(
                component = "shutdown",
                event = "sigterm_listener_failed",
                err = %err,
                "Failed to listen for SIGTERM"
            );
            wait_for_ctrl_c().await
        }
    }
}

async fn shutdown_signal() {
    let signal = {
        #[cfg(unix)]
        {
            tokio::select! {
                reason = wait_for_ctrl_c() => reason,
                reason = wait_for_sigterm() => reason,
            }
        }

        #[cfg(not(unix))]
        {
            wait_for_ctrl_c().await
        }
    };

    tracing::info!(
        component = "shutdown",
        event = "shutdown_signal_received",
        signal,
        "shutdown signal received, waiting for in-flight requests to finish"
    );
}

async fn prewarm_owner_read_models_after_ready(state: Arc<AppState>) {
    prewarm_admin_privacy_status(state.clone()).await;
    prewarm_admin_alerts(state).await;
}

const BODY_LIMIT: usize = 16 * 1024 * 1024; // 16 MiB 默认限制
const DEFAULT_LOG_LIMIT: usize = 200;

#[cfg(test)]
mod serve_tests {
    use super::*;
    use tavily_hikari::DEFAULT_UPSTREAM;
    use tower::ServiceExt;

    #[tokio::test]
    async fn passkey_admin_session_sets_maintenance_actor() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let db_path = temp_dir.path().join("passkey-maintenance-actor.db");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(
            vec!["tvly-passkey-maintenance-actor".to_string()],
            DEFAULT_UPSTREAM,
            &db_str,
        )
        .await
        .expect("proxy created");
        let passkey_scope = tavily_hikari::AdminPasskeyScope::new(
            "node-passkey-actor",
            "example.com",
            "https://example.com",
        )
        .expect("test passkey scope");
        proxy
            .upsert_admin_passkey_credential(
                &passkey_scope,
                "credential-actor-1234567890",
                r#"{"credential":1}"#,
                None,
            )
            .await
            .expect("insert passkey credential");
        let session = proxy
            .create_admin_passkey_session(&passkey_scope, Some("credential-actor-1234567890"), 120)
            .await
            .expect("create passkey session");
        let state = AppState {
            proxy,
            static_dir: None,
            forward_auth: ForwardAuthConfig::new(None, None, None, None),
            forward_auth_enabled: false,
            builtin_admin: BuiltinAdminAuth::new(false, None, None),
            admin_passkey: AdminPasskeyOptions {
                enabled: true,
                rp_id: Some("example.com".to_string()),
                rp_origin: Some("https://example.com".to_string()),
                scope: Some(passkey_scope),
                challenge_ttl_secs: 300,
                session_max_age_secs: 120,
            },
            linuxdo_oauth: LinuxDoOAuthOptions::disabled(),
            linuxdo_credit: LinuxDoCreditOptions::disabled(),
            node_id: "single".to_string(),
            dev_open_admin: false,
            usage_base: "http://127.0.0.1:58088".to_string(),
            api_key_ip_geo_origin: "https://api.country.is".to_string(),
            dashboard_overview_cache: new_dashboard_overview_cache(),
            remote_attempt_admission: new_remote_attempt_admission(),
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&format!("{ADMIN_PASSKEY_COOKIE_NAME}={}", session.token))
                .expect("cookie header should be valid"),
        );

        assert!(is_admin_request(&state, &headers).await);
        let actor = admin_maintenance_actor(&state, &headers, None).await;

        assert_eq!(
            actor.actor_display_name.as_deref(),
            Some("admin-passkey:credential-actor")
        );
    }

    #[tokio::test]
    async fn passkey_authentication_start_reports_conflict_before_enrollment() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let db_path = temp_dir.path().join("passkey-auth-start.db");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        let passkey_scope = tavily_hikari::AdminPasskeyScope::new(
            "node-passkey-auth-start",
            "hikari.example.com",
            "https://hikari.example.com",
        )
        .expect("test passkey scope");
        let state = Arc::new(AppState {
            proxy,
            static_dir: None,
            forward_auth: ForwardAuthConfig::new(None, None, None, None),
            forward_auth_enabled: false,
            builtin_admin: BuiltinAdminAuth::new(false, None, None),
            admin_passkey: AdminPasskeyOptions {
                enabled: true,
                rp_id: Some("hikari.example.com".to_string()),
                rp_origin: Some("https://hikari.example.com".to_string()),
                scope: Some(passkey_scope),
                challenge_ttl_secs: 300,
                session_max_age_secs: 60 * 60,
            },
            linuxdo_oauth: LinuxDoOAuthOptions::disabled(),
            linuxdo_credit: LinuxDoCreditOptions::disabled(),
            node_id: "node-passkey-auth-start".to_string(),
            dev_open_admin: false,
            usage_base: "http://127.0.0.1:58088".to_string(),
            api_key_ip_geo_origin: "https://api.country.is".to_string(),
            dashboard_overview_cache: new_dashboard_overview_cache(),
            remote_attempt_admission: new_remote_attempt_admission(),
        });

        let result = post_admin_passkey_authentication_start(State(state)).await;

        assert_eq!(
            result.expect_err("no passkey credentials yet"),
            StatusCode::CONFLICT
        );
    }

    async fn build_role_test_state(
        db_path: &std::path::Path,
        static_dir: Option<PathBuf>,
        dev_open_admin: bool,
    ) -> Arc<AppState> {
        if std::env::var_os("CORE_CONTROL_TOKEN").is_none() {
            // Bin integration tests compile the library without cfg(test); give the
            // internal-route middleware a deterministic credential for this process.
            unsafe { std::env::set_var("CORE_CONTROL_TOKEN", "test-core-control-token") };
        }
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        Arc::new(AppState {
            proxy,
            static_dir,
            forward_auth: ForwardAuthConfig::new(None, None, None, None),
            forward_auth_enabled: false,
            builtin_admin: BuiltinAdminAuth::new(false, None, None),
            admin_passkey: AdminPasskeyOptions::disabled(),
            linuxdo_oauth: LinuxDoOAuthOptions::disabled(),
            linuxdo_credit: LinuxDoCreditOptions::disabled(),
            node_id: "single".to_string(),
            dev_open_admin,
            usage_base: "http://127.0.0.1:58088".to_string(),
            api_key_ip_geo_origin: "https://api.country.is".to_string(),
            dashboard_overview_cache: new_dashboard_overview_cache(),
            remote_attempt_admission: new_remote_attempt_admission(),
        })
    }

    async fn status_without_auth(app: &Router, method: Method, path: &str) -> StatusCode {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("test request");
        app.clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status()
    }

    async fn status_for(app: &Router, method: Method, path: &str) -> StatusCode {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer test-core-control-token")
            .body(Body::empty())
            .expect("test request");
        app.clone()
            .oneshot(request)
            .await
            .expect("router response")
            .status()
    }

    async fn build_core_shell_test_state(
        state_dir: &std::path::Path,
        runtime: Arc<tavily_hikari::core::CoreRuntime>,
    ) -> Arc<AppState> {
        if std::env::var_os("CORE_CONTROL_TOKEN").is_none() {
            unsafe { std::env::set_var("CORE_CONTROL_TOKEN", "test-core-control-token") };
        }
        let database_path = state_dir.join("unused.db").to_string_lossy().to_string();
        let proxy = TavilyProxy::for_core(
            DEFAULT_UPSTREAM,
            tavily_hikari::TavilyProxyOptions::from_database_path(&database_path),
            runtime,
        )
        .await
        .expect("core shell assembles without a key store");
        Arc::new(AppState {
            proxy,
            static_dir: None,
            forward_auth: ForwardAuthConfig::new(None, None, None, None),
            forward_auth_enabled: false,
            builtin_admin: BuiltinAdminAuth::new(false, None, None),
            admin_passkey: AdminPasskeyOptions::disabled(),
            linuxdo_oauth: LinuxDoOAuthOptions::disabled(),
            linuxdo_credit: LinuxDoCreditOptions::disabled(),
            node_id: "core-no-db-test".to_string(),
            dev_open_admin: false,
            usage_base: "http://127.0.0.1:58088".to_string(),
            api_key_ip_geo_origin: "https://api.country.is".to_string(),
            dashboard_overview_cache: new_dashboard_overview_cache(),
            remote_attempt_admission: new_remote_attempt_admission(),
        })
    }

    #[test]
    fn role_parser_accepts_supported_roles() {
        assert_eq!(Role::parse("core").expect("core role"), Role::Core);
        assert_eq!(Role::parse("control").expect("control role"), Role::Control);
        assert_eq!(Role::parse("all").expect("all role"), Role::All);
        assert!(Role::parse("data").is_err());
    }

    #[tokio::test]
    async fn control_role_owns_control_routes_and_rejects_data_routes() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let static_dir = temp_dir.path().join("dist");
        std::fs::create_dir_all(&static_dir).expect("static dir");
        std::fs::write(static_dir.join("index.html"), "<html>public</html>").expect("index");
        std::fs::write(static_dir.join("admin.html"), "<html>admin</html>").expect("admin");
        let state = build_role_test_state(
            &temp_dir.path().join("control-role.db"),
            Some(static_dir),
            true,
        )
        .await;
        let app = build_app_router(
            state,
            Role::Control,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        );

        assert_eq!(
            status_for(&app, Method::GET, "/api/version").await,
            StatusCode::OK
        );
        assert_eq!(
            status_for(&app, Method::GET, "/").await,
            StatusCode::TEMPORARY_REDIRECT
        );
        assert_eq!(
            status_for(&app, Method::GET, "/admin").await,
            StatusCode::OK
        );
        assert_eq!(
            status_for(&app, Method::POST, "/mcp").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&app, Method::POST, "/api/tavily/search").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&app, Method::POST, "/api/tavily/usage").await,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[tokio::test]
    async fn core_role_owns_data_routes_and_rejects_control_routes() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let state = build_role_test_state(&temp_dir.path().join("core-role.db"), None, false).await;
        let app = build_app_router(
            state,
            Role::Core,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        );

        assert_eq!(
            status_for(&app, Method::POST, "/mcp").await,
            StatusCode::UNAUTHORIZED
        );
        let search = Request::builder()
            .method(Method::POST)
            .uri("/api/tavily/search")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"query":"hikari"}"#))
            .expect("search request");
        assert_eq!(
            app.clone()
                .oneshot(search)
                .await
                .expect("search response")
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_for(&app, Method::GET, "/healthz").await,
            StatusCode::OK
        );
        assert_eq!(
            status_for(&app, Method::GET, "/api/version").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&app, Method::GET, "/api/keys").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&app, Method::GET, "/internal/v1/meta").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status_for(&app, Method::GET, "/internal/v1/status").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status_for(&app, Method::GET, "/internal/v1/config").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&app, Method::GET, "/admin").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&app, Method::GET, "/health").await,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn core_role_never_starts_schedulers() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let state =
            build_role_test_state(&temp_dir.path().join("core-schedulers.db"), None, false).await;

        assert!(!spawn_background_tasks_for_current_role(Role::Core, state).await);
    }

    #[tokio::test]
    async fn all_role_serves_both_planes_without_route_conflicts() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let state = build_role_test_state(&temp_dir.path().join("all-role.db"), None, false).await;
        let app = build_app_router(
            state,
            Role::All,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        );

        assert_eq!(
            status_for(&app, Method::GET, "/api/version").await,
            StatusCode::OK
        );
        assert_eq!(
            status_for(&app, Method::POST, "/mcp").await,
            StatusCode::UNAUTHORIZED
        );
        let search = Request::builder()
            .method(Method::POST)
            .uri("/api/tavily/search")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"query":"hikari"}"#))
            .expect("search request");
        assert_eq!(
            app.clone()
                .oneshot(search)
                .await
                .expect("search response")
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_for(&app, Method::GET, "/healthz").await,
            StatusCode::OK
        );
    }

    #[test]
    fn internal_control_plane_is_mounted_only_for_control_role() {
        assert!(mounts_internal_control_plane(Role::Control));
        assert!(!mounts_internal_control_plane(Role::Core));
        assert!(!mounts_internal_control_plane(Role::All));
    }

    #[test]
    fn core_plane_is_mounted_only_for_core_role() {
        assert!(mounts_core_plane(Role::Core));
        assert!(!mounts_core_plane(Role::Control));
        assert!(!mounts_core_plane(Role::All));
    }

    #[tokio::test]
    async fn core_runtime_endpoints_and_readiness_follow_the_attached_runtime() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let state =
            build_role_test_state(&temp_dir.path().join("core-runtime.db"), None, false).await;
        let runtime = tavily_hikari::core::CoreRuntime::open(
            tavily_hikari::core::CoreRuntimeConfig::offline(
                temp_dir.path().join("core-state"),
                "core-role-test",
            ),
        )
        .expect("core runtime");
        state.proxy.attach_core_runtime(runtime);
        let app = build_app_router(
            state,
            Role::Core,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        );

        let meta = Request::builder()
            .method(Method::GET)
            .uri("/internal/v1/meta")
            .header("authorization", "Bearer test-core-control-token")
            .body(Body::empty())
            .expect("meta request");
        let response = app.clone().oneshot(meta).await.expect("meta response");
        assert_eq!(response.status(), StatusCode::OK);

        let status = Request::builder()
            .method(Method::GET)
            .uri("/internal/v1/status")
            .header("authorization", "Bearer test-core-control-token")
            .body(Body::empty())
            .expect("status request");
        let response = app.clone().oneshot(status).await.expect("status response");
        assert_eq!(response.status(), StatusCode::OK);

        assert_eq!(
            status_for(&app, Method::GET, "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn core_shell_starts_without_a_database_and_readyz_tracks_the_snapshot() {
        use hikari_protocol::{ConfigSnapshot, LeasePolicy, PROTOCOL_VERSION};
        use tavily_hikari::core::cache::{
            CONFIG_SCHEMA_VERSION, compute_config_hash, rfc3339,
        };

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let runtime = tavily_hikari::core::CoreRuntime::open(
            tavily_hikari::core::CoreRuntimeConfig::offline(
                temp_dir.path().join("core-state"),
                "core-no-db-test",
            ),
        )
        .expect("core runtime");
        let state = build_core_shell_test_state(temp_dir.path(), runtime.clone()).await;
        assert!(state.proxy.core_runtime().is_some());
        let app = build_app_router(
            state,
            Role::Core,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        );

        assert_eq!(
            status_for(&app, Method::GET, "/healthz").await,
            StatusCode::OK
        );
        // Fail closed: no snapshot yet, so the data plane is not ready.
        assert_eq!(
            status_for(&app, Method::GET, "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // The data plane stays reachable without storage; control and SPA routes do not mount.
        assert_eq!(
            status_for(&app, Method::POST, "/mcp").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_for(&app, Method::GET, "/api/version").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&app, Method::GET, "/admin").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_for(&app, Method::GET, "/internal/v1/status").await,
            StatusCode::OK
        );

        let now = chrono::Utc::now().timestamp();
        let mut snapshot = ConfigSnapshot {
            protocol_version: PROTOCOL_VERSION,
            config_schema_version: CONFIG_SCHEMA_VERSION,
            revision: 1,
            issued_at: rfc3339(now),
            refresh_after: rfc3339(now + 900),
            expires_at: rfc3339(now + 1800),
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
            settings: serde_json::json!({}),
            routing: serde_json::json!({}),
            upstream: serde_json::json!({}),
            forward_proxy: None,
            retention: serde_json::json!({}),
            affinity_epoch: 1,
            config_hash: String::new(),
        };
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("snapshot json");
        runtime
            .apply_snapshot(snapshot, &raw, tavily_hikari::core::SnapshotSource::Test)
            .expect("apply snapshot");

        assert_eq!(
            status_for(&app, Method::GET, "/readyz").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn internal_control_routes_are_control_role_only_and_require_auth() {
        // The remaining assertions need a PostgreSQL-backed proxy; CI provides it through
        // TAVILY_TEST_PG_URL, while a bare local checkout cannot construct one.
        let pg_configured = std::env::var("TAVILY_TEST_PG_URL")
            .ok()
            .is_some_and(|url| !url.trim().is_empty());
        if !pg_configured {
            return;
        }
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let control_state = build_role_test_state(
            &temp_dir.path().join("internal-control.db"),
            None,
            false,
        )
        .await;
        let control_app = build_app_router(
            control_state,
            Role::Control,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        );
        for (method, path) in [
            (Method::GET, "/internal/v1/config"),
            (Method::POST, "/internal/v1/register"),
            (Method::POST, "/internal/v1/heartbeat"),
            (Method::POST, "/internal/v1/quota/lease"),
            (Method::POST, "/internal/v1/usage/batch"),
            (Method::GET, "/internal/v1/fleet/instances"),
            (Method::POST, "/internal/v1/fleet/releases"),
            (Method::POST, "/internal/v1/fleet/deploy"),
            (Method::POST, "/internal/v1/fleet/weights"),
            (Method::POST, "/internal/v1/fleet/drain"),
            (Method::POST, "/internal/v1/fleet/rollback"),
            (Method::POST, "/internal/v1/fleet/prune"),
            (Method::POST, "/internal/v1/fleet/reconcile"),
        ] {
            assert_eq!(
                status_without_auth(&control_app, method.clone(), path).await,
                StatusCode::UNAUTHORIZED,
                "control role must mount {method} {path} behind auth"
            );
        }

        let core_state = build_role_test_state(
            &temp_dir.path().join("internal-core.db"),
            None,
            false,
        )
        .await;
        let core_app = build_app_router(
            core_state,
            Role::Core,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        );
        let all_state = build_role_test_state(
            &temp_dir.path().join("internal-all.db"),
            None,
            false,
        )
        .await;
        let all_app = build_app_router(
            all_state,
            Role::All,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        );
        for app in [&core_app, &all_app] {
            for (method, path) in [
                (Method::GET, "/internal/v1/config"),
                (Method::POST, "/internal/v1/usage/batch"),
            ] {
                assert_eq!(
                    status_for(app, method.clone(), path).await,
                    StatusCode::NOT_FOUND,
                    "{method} {path} must not be exposed outside the control role"
                );
            }
        }

        assert_eq!(
            status_without_auth(&core_app, Method::POST, "/internal/v1/drain").await,
            StatusCode::UNAUTHORIZED,
            "core drain must stay behind the control bearer token"
        );
        assert_eq!(
            status_for(&all_app, Method::POST, "/internal/v1/drain").await,
            StatusCode::NOT_FOUND,
            "the combined role keeps the rollback data plane and mounts no drain route"
        );
    }
}
