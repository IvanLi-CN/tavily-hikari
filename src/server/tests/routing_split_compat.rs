    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use futures_util::StreamExt;
    use std::path::PathBuf;
    use tavily_hikari::DEFAULT_UPSTREAM;
    use tower::ServiceExt;

    /// Deterministic linuxdo OAuth configuration so user-facing endpoints can be
    /// distinguished from unmounted routes: with OAuth enabled, an anonymous
    /// `/api/user/*` request is a `401`; when the route is not mounted at all the
    /// control-plane fallback answers `404`.
    fn split_linuxdo_oauth() -> LinuxDoOAuthOptions {
        let mut oauth = LinuxDoOAuthOptions::disabled();
        oauth.enabled = true;
        oauth.client_id = Some("split-test-client".to_string());
        oauth.client_secret = Some("split-test-secret".to_string());
        oauth.redirect_url = Some("http://127.0.0.1:58088/auth/linuxdo/callback".to_string());
        oauth
    }

    async fn split_state(
        db_path: &std::path::Path,
        static_dir: Option<PathBuf>,
        dev_open_admin: bool,
    ) -> Arc<AppState> {
        if std::env::var_os("CORE_CONTROL_TOKEN").is_none() {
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
            linuxdo_oauth: split_linuxdo_oauth(),
            linuxdo_credit: LinuxDoCreditOptions::disabled(),
            node_id: "split-compat".to_string(),
            dev_open_admin,
            usage_base: "http://127.0.0.1:58088".to_string(),
            api_key_ip_geo_origin: "https://api.country.is".to_string(),
            dashboard_overview_cache: new_dashboard_overview_cache(),
            remote_attempt_admission: new_remote_attempt_admission(),
        })
    }

    fn build_split_router(state: Arc<AppState>, role: Role) -> Router {
        build_app_router(
            state,
            role,
            public_blog_runtime_cors_layer(Vec::new()),
            None,
        )
    }

    fn split_static_dir(temp_dir: &tempfile::TempDir) -> PathBuf {
        let static_dir = temp_dir.path().join("dist");
        std::fs::create_dir_all(&static_dir).expect("static dir");
        for name in [
            "index.html",
            "admin.html",
            "console.html",
            "login.html",
            "registration-paused.html",
        ] {
            std::fs::write(
                static_dir.join(name),
                format!("<html>{name}</html>"),
            )
            .expect("static file");
        }
        static_dir
    }

    /// JSON/API clients never see the control SPA fallback redirect, so a `404`
    /// here means "no backend route owns this path".
    async fn split_request(
        app: &Router,
        method: Method,
        path: &str,
        body: Option<&str>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("accept", "application/json");
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let request = builder
            .body(Body::from(body.unwrap_or_default().to_string()))
            .expect("test request");
        let response = app.clone().oneshot(request).await.expect("router response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        (status, headers, bytes)
    }

    async fn split_request_with_auth(
        app: &Router,
        method: Method,
        path: &str,
        body: Option<&str>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("accept", "application/json")
            .header(
                "authorization",
                format!("Bearer {}", std::env::var("CORE_CONTROL_TOKEN").unwrap_or_default()),
            );
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let request = builder
            .body(Body::from(body.unwrap_or_default().to_string()))
            .expect("test request");
        let response = app.clone().oneshot(request).await.expect("router response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        (status, headers, bytes)
    }

    async fn split_status(app: &Router, method: Method, path: &str) -> StatusCode {
        split_request(app, method, path, None).await.0
    }

    async fn split_status_with_auth(app: &Router, method: Method, path: &str) -> StatusCode {
        split_request_with_auth(app, method, path, None).await.0
    }

    async fn split_post_status(app: &Router, path: &str) -> StatusCode {
        split_request(app, Method::POST, path, Some("{}")).await.0
    }

    fn event_names_from(buffer: &str) -> Vec<String> {
        buffer
            .lines()
            .filter_map(|line| line.strip_prefix("event: "))
            .map(str::trim)
            .map(str::to_string)
            .collect()
    }

    async fn read_sse_event_names(app: &Router, path: &str, wanted: usize) -> Vec<String> {
        let request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .expect("sse request");
        let response = app.clone().oneshot(request).await.expect("sse response");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "SSE endpoint {path} must be owned and open"
        );
        let mut stream = response.into_body().into_data_stream();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut buffer = String::new();
        let mut names = Vec::new();
        while names.len() < wanted {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for {wanted} SSE events from {path}; saw {names:?}"
            );
            let Some(chunk) = tokio::time::timeout(remaining, StreamExt::next(&mut stream))
                .await
                .expect("SSE stream should keep producing frames")
            else {
                break;
            };
            let chunk = chunk.expect("SSE frame chunk");
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            names = event_names_from(&buffer);
        }
        names
    }

    #[tokio::test]
    async fn control_role_owns_control_surface_and_spa() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let static_dir = split_static_dir(&temp_dir);
        let state = split_state(
            &temp_dir.path().join("split-control-owner.db"),
            Some(static_dir),
            false,
        )
        .await;
        let app = build_split_router(state, Role::Control);

        assert_eq!(
            split_status(&app, Method::GET, "/api/version").await,
            StatusCode::OK
        );
        // Admin routes answer the unchanged no-session status even though the
        // route exists; this pins ownership without touching auth behavior.
        assert_eq!(
            split_status(&app, Method::GET, "/api/keys").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            split_status(&app, Method::GET, "/api/settings").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            split_status(&app, Method::GET, "/api/tavily/usage").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            split_status(&app, Method::GET, "/api/user/dashboard").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            split_status(&app, Method::GET, "/api/user/dashboard/events").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            split_status(&app, Method::GET, "/api/user/token").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            split_status(&app, Method::GET, "/api/events").await,
            StatusCode::FORBIDDEN
        );
        let auth_redirect = split_status(&app, Method::GET, "/auth/linuxdo").await;
        assert!(
            auth_redirect.is_redirection(),
            "/auth/linuxdo should start the OAuth redirect, got {auth_redirect}"
        );
        assert_eq!(
            split_status(&app, Method::GET, "/version.json").await,
            StatusCode::OK
        );
        assert_eq!(
            split_status(&app, Method::GET, "/").await,
            StatusCode::OK
        );
        assert_eq!(
            split_status(&app, Method::GET, "/admin").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            split_status(&app, Method::GET, "/admin/keys").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            split_status(&app, Method::GET, "/console").await,
            StatusCode::TEMPORARY_REDIRECT
        );
    }

    #[tokio::test]
    async fn control_role_rejects_data_plane_routes() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let static_dir = split_static_dir(&temp_dir);
        let state = split_state(
            &temp_dir.path().join("split-control-reject.db"),
            Some(static_dir),
            false,
        )
        .await;
        let app = build_split_router(state, Role::Control);

        for path in [
            "/mcp",
            "/mcp/messages",
            "/api/tavily/search",
            "/api/tavily/extract",
            "/api/tavily/crawl",
            "/api/tavily/map",
            "/api/tavily/research",
        ] {
            assert_eq!(
                split_post_status(&app, path).await,
                StatusCode::NOT_FOUND,
                "{path} belongs to the core data plane"
            );
        }
        assert_eq!(
            split_status(&app, Method::GET, "/api/tavily/research/req-1").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            split_status(&app, Method::GET, "/health").await,
            StatusCode::OK,
            "control keeps the legacy /health probe"
        );
        assert_eq!(
            split_status(&app, Method::GET, "/healthz").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn core_role_owns_data_plane_and_rejects_control_routes() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let state = split_state(&temp_dir.path().join("split-core-owner.db"), None, false).await;
        let app = build_split_router(state, Role::Core);

        for path in [
            "/mcp",
            "/mcp/messages",
            "/api/tavily/search",
            "/api/tavily/extract",
            "/api/tavily/crawl",
            "/api/tavily/map",
            "/api/tavily/research",
        ] {
            assert_eq!(
                split_post_status(&app, path).await,
                StatusCode::UNAUTHORIZED,
                "{path} must stay owned by the core data plane"
            );
        }
        assert_eq!(
            split_status(&app, Method::GET, "/api/tavily/research/req-1").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            split_status(&app, Method::GET, "/healthz").await,
            StatusCode::OK
        );
        for path in [
            "/api/version",
            "/api/keys",
            "/api/settings",
            "/api/tavily/usage",
            "/api/user/dashboard",
            "/api/user/dashboard/events",
            "/api/events",
            "/auth/linuxdo",
            "/version.json",
            "/manifest.webmanifest",
        ] {
            assert_eq!(
                split_status(&app, Method::GET, path).await,
                StatusCode::NOT_FOUND,
                "{path} belongs to the control plane"
            );
        }
        for path in ["/", "/admin", "/console", "/__404"] {
            assert_eq!(
                split_status(&app, Method::GET, path).await,
                StatusCode::NOT_FOUND,
                "{path} is a control-plane SPA route"
            );
        }
        assert_eq!(
            split_status(&app, Method::GET, "/health").await,
            StatusCode::NOT_FOUND,
            "core must not expose the control-plane legacy /health probe"
        );
    }

    #[tokio::test]
    async fn split_usage_route_is_control_only() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let core_state = split_state(&temp_dir.path().join("split-usage-core.db"), None, false).await;
        let core = build_split_router(core_state, Role::Core);
        assert_eq!(
            split_status(&core, Method::GET, "/api/tavily/usage").await,
            StatusCode::NOT_FOUND,
            "/api/tavily/usage must never be served by the core pool"
        );

        let control_state = split_state(
            &temp_dir.path().join("split-usage-control.db"),
            None,
            false,
        )
        .await;
        let control = build_split_router(control_state, Role::Control);
        assert_eq!(
            split_status(&control, Method::GET, "/api/tavily/usage").await,
            StatusCode::UNAUTHORIZED,
            "control owns /api/tavily/usage and keeps its bearer-token gate"
        );
    }

    #[tokio::test]
    async fn internal_control_routes_mount_only_on_the_control_role() {
        let temp_dir = tempfile::tempdir().expect("temp dir");

        // The control role mounts the internal protocol endpoints behind the bearer gate.
        let control_state = split_state(
            &temp_dir.path().join("split-internal-control.db"),
            None,
            false,
        )
        .await;
        let control = build_split_router(control_state, Role::Control);
        for (method, path) in [
            (Method::GET, "/internal/v1/config"),
            (Method::POST, "/internal/v1/register"),
            (Method::POST, "/internal/v1/heartbeat"),
            (Method::POST, "/internal/v1/quota/lease"),
            (Method::POST, "/internal/v1/usage/batch"),
        ] {
            let (status, _, _) = split_request(&control, method.clone(), path, None).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{path} must be mounted on the control role behind auth"
            );
        }
        // Core-owned status/meta paths are not part of the control internal router.
        for path in ["/internal", "/internal/v1/status"] {
            assert_eq!(
                split_status(&control, Method::GET, path).await,
                StatusCode::NOT_FOUND,
                "{path} is not owned by the control role"
            );
        }

        // The core role owns only its own meta/status endpoints; it never exposes the
        // control protocol routes. Without an attached runtime the core endpoints report
        // unavailable, which still proves they are mounted.
        let core_state =
            split_state(&temp_dir.path().join("split-internal-core.db"), None, false).await;
        let core = build_split_router(core_state, Role::Core);
        assert_eq!(
            split_status_with_auth(&core, Method::GET, "/internal/v1/meta").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            split_status_with_auth(&core, Method::GET, "/internal/v1/status").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        for (method, path) in [
            (Method::GET, "/internal"),
            (Method::GET, "/internal/v1/config"),
            (Method::POST, "/internal/v1/register"),
            (Method::POST, "/internal/v1/heartbeat"),
            (Method::POST, "/internal/v1/quota/lease"),
            (Method::POST, "/internal/v1/usage/batch"),
        ] {
            let (status, _, _) = split_request(&core, method.clone(), path, None).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{path} must not be exposed by the core role"
            );
        }

        // The combined role deliberately keeps both internal planes unmounted.
        let all_state =
            split_state(&temp_dir.path().join("split-internal-all.db"), None, false).await;
        let all = build_split_router(all_state, Role::All);
        for (method, path) in [
            (Method::GET, "/internal"),
            (Method::GET, "/internal/v1/meta"),
            (Method::GET, "/internal/v1/status"),
            (Method::GET, "/internal/v1/config"),
            (Method::POST, "/internal/v1/register"),
            (Method::POST, "/internal/v1/usage/batch"),
        ] {
            let (status, _, _) = split_request(&all, method.clone(), path, None).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{path} must stay at the edge on the all role"
            );
        }
    }

    #[tokio::test]
    async fn data_plane_unauthenticated_requests_keep_401_body_semantics() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let state = split_state(&temp_dir.path().join("split-data-401.db"), None, false).await;
        let app = build_split_router(state, Role::Core);

        for path in [
            "/mcp",
            "/mcp/messages",
            "/api/tavily/search",
            "/api/tavily/extract",
            "/api/tavily/crawl",
            "/api/tavily/map",
            "/api/tavily/research",
        ] {
            let (status, headers, body) =
                split_request(&app, Method::POST, path, Some("{}")).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(
                headers
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok()),
                Some("application/json; charset=utf-8"),
                "{path} keeps its JSON error content type"
            );
            assert_eq!(
                body.as_ref(),
                b"{\"error\":\"missing token\"}".as_slice(),
                "{path} keeps the missing-token error body"
            );
        }
        let (status, _, body) = split_request(
            &app,
            Method::GET,
            "/api/tavily/research/req-1",
            Some("{}"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body.as_ref(), b"{\"error\":\"missing token\"}".as_slice());
    }

    #[tokio::test]
    async fn data_plane_invalid_token_keeps_401_body_semantics() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let state = split_state(&temp_dir.path().join("split-data-401-invalid.db"), None, false).await;
        let app = build_split_router(state, Role::Core);

        let request = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("authorization", "Bearer th-missing-secret")
            .body(Body::empty())
            .expect("mcp request");
        let response = app.clone().oneshot(request).await.expect("mcp response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("mcp body");
        assert_eq!(
            bytes.as_ref(),
            b"{\"error\":\"invalid or disabled token\"}".as_slice()
        );
    }

    #[tokio::test]
    async fn control_role_keeps_admin_and_user_auth_statuses() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let static_dir = split_static_dir(&temp_dir);
        let state = split_state(
            &temp_dir.path().join("split-control-auth.db"),
            Some(static_dir),
            false,
        )
        .await;
        let app = build_split_router(state, Role::Control);

        for path in [
            "/api/keys",
            "/api/jobs",
            "/api/settings",
            "/api/events",
            "/api/summary/windows",
        ] {
            assert_eq!(
                split_status(&app, Method::GET, path).await,
                StatusCode::FORBIDDEN,
                "{path} keeps its unauthenticated admin status"
            );
        }
        for path in [
            "/api/user/dashboard",
            "/api/user/dashboard/events",
            "/api/user/token",
            "/api/user/tokens",
        ] {
            assert_eq!(
                split_status(&app, Method::GET, path).await,
                StatusCode::UNAUTHORIZED,
                "{path} keeps its unauthenticated user status"
            );
        }
    }

    #[tokio::test]
    async fn control_sse_events_keep_contract_event_names() {
        const CONTRACT_EVENTS: [&str; 4] = ["snapshot", "metrics", "degraded", "ping"];

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let state = split_state(
            &temp_dir.path().join("split-sse-events.db"),
            None,
            true,
        )
        .await;
        let app = build_split_router(state, Role::Control);

        let dashboard_events = read_sse_event_names(&app, "/api/events", 1).await;
        assert!(
            dashboard_events.len() == 1,
            "dashboard SSE should emit at least one event: {dashboard_events:?}"
        );
        assert!(
            CONTRACT_EVENTS.contains(&dashboard_events[0].as_str()),
            "dashboard SSE event name changed: {dashboard_events:?}"
        );
        assert!(
            dashboard_events[0] == "snapshot" || dashboard_events[0] == "degraded",
            "dashboard SSE must open with snapshot or degraded: {dashboard_events:?}"
        );

        let public_events = read_sse_event_names(&app, "/api/public/events", 2).await;
        assert!(
            public_events.len() == 2,
            "public SSE should emit metrics then ping: {public_events:?}"
        );
        assert_eq!(
            public_events[0], "metrics",
            "public SSE must keep the metrics event name"
        );
        assert_eq!(
            public_events[1], "ping",
            "public SSE must keep the ping event name"
        );
    }
