use super::*;
use super::core_support_and_parsing::*;
use super::linuxdo_oauth_and_admin_keys::*;
use super::upstream_support_and_manual_jobs::*;

    
        
    
    
    
    
    
    
    
    
    #[tokio::test]
    async fn builtin_admin_login_allows_admin_endpoints_and_logout_revokes() {
        let db_path = temp_db_path("builtin-admin-login");
        let db_str = db_path.to_string_lossy().to_string();

        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");

        let password = "pw-123";
        let addr = spawn_builtin_keys_admin_server(proxy, password).await;

        let client = Client::new();
        let keys_url = format!("http://{}/api/keys/batch", addr);

        let resp = client
            .post(&keys_url)
            .json(&serde_json::json!({ "api_keys": ["k1"] }))
            .send()
            .await
            .expect("request succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

        let login_url = format!("http://{}/api/admin/login", addr);
        let resp = client
            .post(&login_url)
            .json(&serde_json::json!({ "password": "wrong" }))
            .send()
            .await
            .expect("login request succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        let resp = client
            .post(&login_url)
            .json(&serde_json::json!({ "password": password }))
            .send()
            .await
            .expect("login request succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);

        let set_cookie = resp
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .expect("set-cookie header")
            .to_str()
            .expect("set-cookie header string");
        let cookie = set_cookie
            .split(';')
            .next()
            .expect("cookie pair")
            .to_string();

        let resp = client
            .post(&keys_url)
            .header(reqwest::header::COOKIE, cookie.clone())
            .json(&serde_json::json!({ "api_keys": ["k1"] }))
            .send()
            .await
            .expect("request succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);

        let logout_url = format!("http://{}/api/admin/logout", addr);
        let resp = client
            .post(&logout_url)
            .header(reqwest::header::COOKIE, cookie.clone())
            .send()
            .await
            .expect("logout request succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

        let resp = client
            .post(&keys_url)
            .header(reqwest::header::COOKIE, cookie)
            .json(&serde_json::json!({ "api_keys": ["k2"] }))
            .send()
            .await
            .expect("request succeeds");
        assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn announcement_http_lifecycle_feeds_user_active_and_history_views() {
        let db_path = temp_db_path("announcement-http-lifecycle");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");

        let user = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "linuxdo-announcement-user".to_string(),
                username: Some("announcement_user".to_string()),
                name: Some("Announcement User".to_string()),
                avatar_template: None,
                active: true,
                trust_level: Some(2),
                raw_payload_json: None,
            })
            .await
            .expect("upsert oauth user");
        let user_session = proxy
            .create_user_session(&user, 3600)
            .await
            .expect("create user session");

        let forward_auth = ForwardAuthConfig::new(
            Some(HeaderName::from_static("x-forward-user")),
            Some("admin".to_string()),
            None,
            None,
        );
        let admin_addr = spawn_keys_admin_server(proxy.clone(), forward_auth, false).await;
        let user_addr = spawn_user_oauth_server(proxy).await;
        let client = Client::new();
        let admin_base = format!("http://{admin_addr}");
        let user_base = format!("http://{user_addr}");
        let user_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", user_session.token);

        let forbidden = client
            .post(format!("{admin_base}/api/announcements"))
            .json(&serde_json::json!({
                "content": "# Hidden notice\n\nMissing admin header",
                "displayKind": "modal"
            }))
            .send()
            .await
            .expect("anonymous admin request");
        assert_eq!(forbidden.status(), reqwest::StatusCode::FORBIDDEN);

        let draft_resp = client
            .post(format!("{admin_base}/api/announcements"))
            .header("x-forward-user", "admin")
            .json(&serde_json::json!({
                "content": "# Launch notice\n\nInitial announcement body",
                "displayKind": "modal"
            }))
            .send()
            .await
            .expect("create announcement request");
        assert_eq!(draft_resp.status(), reqwest::StatusCode::OK);
        let draft: serde_json::Value = draft_resp.json().await.expect("draft json");
        let draft_id = draft
            .get("id")
            .and_then(|value| value.as_str())
            .expect("draft id")
            .to_string();
        assert_eq!(draft.get("status").and_then(|value| value.as_str()), Some("draft"));
        assert_eq!(
            draft.get("content").and_then(|value| value.as_str()),
            Some("# Launch notice\n\nInitial announcement body")
        );

        let publish_resp = client
            .post(format!("{admin_base}/api/announcements/{draft_id}/publish"))
            .header("x-forward-user", "admin")
            .send()
            .await
            .expect("publish announcement request");
        assert_eq!(publish_resp.status(), reqwest::StatusCode::OK);
        let published: serde_json::Value = publish_resp.json().await.expect("published json");
        assert_eq!(
            published.get("status").and_then(|value| value.as_str()),
            Some("published")
        );

        let active_resp = client
            .get(format!("{user_base}/api/user/announcements"))
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user active announcements request");
        assert_eq!(active_resp.status(), reqwest::StatusCode::OK);
        let active: serde_json::Value = active_resp.json().await.expect("active json");
        assert_eq!(
            active
                .get("items")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(
            active
                .pointer("/items/0/id")
                .and_then(|value| value.as_str()),
            Some(draft_id.as_str())
        );

        let updated_resp = client
            .patch(format!("{admin_base}/api/announcements/{draft_id}"))
            .header("x-forward-user", "admin")
            .json(&serde_json::json!({
                "content": "# Updated notice\n\nUpdated announcement body",
                "displayKind": "modal"
            }))
            .send()
            .await
            .expect("update announcement request");
        assert_eq!(updated_resp.status(), reqwest::StatusCode::OK);
        let updated: serde_json::Value = updated_resp.json().await.expect("updated json");
        let updated_id = updated
            .get("id")
            .and_then(|value| value.as_str())
            .expect("updated id")
            .to_string();
        assert_ne!(updated_id, draft_id);
        assert_eq!(
            updated.get("status").and_then(|value| value.as_str()),
            Some("published")
        );
        assert_eq!(
            updated.get("content").and_then(|value| value.as_str()),
            Some("# Updated notice\n\nUpdated announcement body")
        );

        let history_resp = client
            .get(format!("{user_base}/api/user/announcements/history"))
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user announcement history request");
        assert_eq!(history_resp.status(), reqwest::StatusCode::OK);
        let history: serde_json::Value = history_resp.json().await.expect("history json");
        let history_ids = history
            .get("items")
            .and_then(|value| value.as_array())
            .expect("history items")
            .iter()
            .filter_map(|item| item.get("id").and_then(|value| value.as_str()))
            .collect::<Vec<_>>();
        assert!(history_ids.contains(&updated_id.as_str()));
        assert!(history_ids.contains(&draft_id.as_str()));

        let archive_resp = client
            .post(format!("{admin_base}/api/announcements/{updated_id}/archive"))
            .header("x-forward-user", "admin")
            .send()
            .await
            .expect("archive announcement request");
        assert_eq!(archive_resp.status(), reqwest::StatusCode::OK);
        let archived: serde_json::Value = archive_resp.json().await.expect("archived json");
        assert_eq!(
            archived.get("status").and_then(|value| value.as_str()),
            Some("archived")
        );

        let active_after_archive_resp = client
            .get(format!("{user_base}/api/user/announcements"))
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user active announcements after archive request");
        assert_eq!(active_after_archive_resp.status(), reqwest::StatusCode::OK);
        let active_after_archive: serde_json::Value = active_after_archive_resp
            .json()
            .await
            .expect("active after archive json");
        assert_eq!(
            active_after_archive
                .get("items")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(0)
        );

        let anonymous_user_resp = client
            .get(format!("{user_base}/api/user/announcements"))
            .send()
            .await
            .expect("anonymous user announcements request");
        assert_eq!(anonymous_user_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn announcement_http_allows_bodyless_ticker_but_rejects_bodyless_modal() {
        let db_path = temp_db_path("announcement-http-bodyless-ticker");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        let forward_auth = ForwardAuthConfig::new(
            Some(HeaderName::from_static("x-forward-user")),
            Some("admin".to_string()),
            None,
            None,
        );
        let admin_addr = spawn_keys_admin_server(proxy, forward_auth, false).await;
        let client = Client::new();
        let admin_base = format!("http://{admin_addr}");

        let ticker_resp = client
            .post(format!("{admin_base}/api/announcements"))
            .header("x-forward-user", "admin")
            .json(&serde_json::json!({
                "content": "# Bodyless banner",
                "displayKind": "ticker"
            }))
            .send()
            .await
            .expect("create bodyless ticker request");
        assert_eq!(ticker_resp.status(), reqwest::StatusCode::OK);
        let ticker: serde_json::Value = ticker_resp.json().await.expect("ticker json");
        assert_eq!(ticker.get("content").and_then(|value| value.as_str()), Some("# Bodyless banner"));
        assert_eq!(
            ticker.get("displayKind").and_then(|value| value.as_str()),
            Some("ticker")
        );
        let ticker_id = ticker
            .get("id")
            .and_then(|value| value.as_str())
            .expect("ticker id")
            .to_string();

        let modal_resp = client
            .post(format!("{admin_base}/api/announcements"))
            .header("x-forward-user", "admin")
            .json(&serde_json::json!({
                "content": "# Bodyless modal",
                "displayKind": "modal"
            }))
            .send()
            .await
            .expect("create bodyless modal request");
        assert_eq!(modal_resp.status(), reqwest::StatusCode::BAD_REQUEST);
        let modal_error = modal_resp.text().await.expect("modal error text");
        assert!(modal_error.contains("body content after the leading title"));

        let modal_without_title_resp = client
            .post(format!("{admin_base}/api/announcements"))
            .header("x-forward-user", "admin")
            .json(&serde_json::json!({
                "content": "Plain paragraph first",
                "displayKind": "modal"
            }))
            .send()
            .await
            .expect("create modal without title request");
        assert_eq!(modal_without_title_resp.status(), reqwest::StatusCode::BAD_REQUEST);
        let modal_without_title_error = modal_without_title_resp
            .text()
            .await
            .expect("modal without title error text");
        assert!(modal_without_title_error.contains("content must start with a markdown title"));

        let updated_resp = client
            .patch(format!("{admin_base}/api/announcements/{ticker_id}"))
            .header("x-forward-user", "admin")
            .json(&serde_json::json!({
                "content": "Still bodyless ticker copy",
                "displayKind": "ticker"
            }))
            .send()
            .await
            .expect("update bodyless ticker request");
        assert_eq!(updated_resp.status(), reqwest::StatusCode::OK);
        let updated: serde_json::Value = updated_resp.json().await.expect("updated ticker json");
        assert_eq!(
            updated.get("content").and_then(|value| value.as_str()),
            Some("Still bodyless ticker copy")
        );
        assert_eq!(
            updated.get("displayKind").and_then(|value| value.as_str()),
            Some("ticker")
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn user_profile_and_user_token_reflect_linuxdo_session() {
        let db_path = temp_db_path("linuxdo-profile-token");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");

        let user = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "linuxdo-user-1".to_string(),
                username: Some("linuxdo_alice".to_string()),
                name: Some("LinuxDO Alice".to_string()),
                avatar_template: Some(
                    "/user_avatar/connect.linux.do/linuxdo_alice/{size}/1_2.png".to_string(),
                ),
                active: true,
                trust_level: Some(2),
                raw_payload_json: None,
            })
            .await
            .expect("upsert oauth user");
        let bound_token = proxy
            .ensure_user_token_binding(&user.user_id, Some("linuxdo:linuxdo_alice"))
            .await
            .expect("ensure token binding");
        let session = proxy
            .create_user_session(&user, 3600)
            .await
            .expect("create user session");
        let pool = connect_test_pool(&db_str).await;
        let now = Utc::now().timestamp();
        for offset in 0..55 {
            let billable = offset % 2 == 0;
            let (
                path,
                business_credits,
                billing_state,
                request_kind_key,
                request_kind_label,
                counts_business_quota,
            ) = if billable {
                (
                    "/api/tavily/search",
                    Some(7),
                    "charged",
                    "api:search",
                    "API | search",
                    1,
                )
            } else {
                (
                    "/api/tavily/usage",
                    None,
                    "none",
                    "api:usage",
                    "API | usage",
                    0,
                )
            };
            sqlx::query(
                r#"
                INSERT INTO auth_token_logs (
                    token_id,
                    method,
                    path,
                    query,
                    http_status,
                    mcp_status,
                    business_credits,
                    billing_state,
                    result_status,
                    error_message,
                    request_kind_key,
                    request_kind_label,
                    counts_business_quota,
                    created_at
                ) VALUES ($1, 'POST', $2, NULL, 200, 200, $3, $4, 'success', NULL, $5, $6, $7, $8)
                "#,
            )
            .bind(&bound_token.id)
            .bind(path)
            .bind(business_credits)
            .bind(billing_state)
            .bind(request_kind_key)
            .bind(request_kind_label)
            .bind(counts_business_quota)
            .bind(now - offset)
            .execute(&pool)
            .await
            .expect("insert user token log");
        }
        let proxy_for_test = proxy.clone();

        let mut oauth_options = linuxdo_oauth_options_for_test();
        oauth_options.authorize_url = "http://oauth.internal:3000/oauth2/authorize".to_string();
        oauth_options.userinfo_url = "http://discourse.internal:3000/api/user".to_string();

        let addr = spawn_user_oauth_server_with_options(proxy, oauth_options).await;
        let client = Client::new();

        let profile_url = format!("http://{}/api/profile", addr);
        let anonymous_profile_resp = client
            .get(&profile_url)
            .send()
            .await
            .expect("anonymous profile request");
        assert_eq!(anonymous_profile_resp.status(), reqwest::StatusCode::OK);
        let anonymous_profile: serde_json::Value = anonymous_profile_resp
            .json()
            .await
            .expect("anonymous profile json");
        assert_eq!(
            anonymous_profile.get("userLoggedIn"),
            Some(&serde_json::Value::Bool(false))
        );

        let user_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", session.token);
        let logged_in_profile_resp = client
            .get(&profile_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("logged-in profile request");
        assert_eq!(logged_in_profile_resp.status(), reqwest::StatusCode::OK);
        let logged_in_profile: serde_json::Value = logged_in_profile_resp
            .json()
            .await
            .expect("logged-in profile json");
        assert_eq!(
            logged_in_profile.get("userLoggedIn"),
            Some(&serde_json::Value::Bool(true))
        );
        assert_eq!(
            logged_in_profile.get("userProvider"),
            Some(&serde_json::Value::String("linuxdo".to_string()))
        );
        assert_eq!(
            logged_in_profile.get("userDisplayName"),
            Some(&serde_json::Value::String("LinuxDO Alice".to_string()))
        );
        assert_eq!(
            logged_in_profile.get("userAvatarUrl"),
            Some(&serde_json::Value::String(
                "https://connect.linux.do/user_avatar/connect.linux.do/linuxdo_alice/96/1_2.png"
                    .to_string(),
            ))
        );

        let token_url = format!("http://{}/api/user/token", addr);
        let unauth_resp = client
            .get(&token_url)
            .send()
            .await
            .expect("user token anonymous request");
        assert_eq!(unauth_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        let token_resp = client
            .get(&token_url)
            .header(reqwest::header::COOKIE, user_cookie)
            .send()
            .await
            .expect("user token request");
        assert_eq!(token_resp.status(), reqwest::StatusCode::OK);
        let token_body: serde_json::Value = token_resp.json().await.expect("user token json");
        assert_eq!(
            token_body.get("token").and_then(|value| value.as_str()),
            Some(bound_token.token.as_str())
        );

        let user_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", session.token);
        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build no-redirect client");
        let root_url = format!("http://{}/", addr);
        let root_resp = no_redirect
            .get(&root_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("root request with user session");
        assert_eq!(root_resp.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            root_resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok()),
            Some("/console")
        );

        let dashboard_url = format!("http://{}/api/user/dashboard", addr);
        let dashboard_resp = client
            .get(&dashboard_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user dashboard request");
        assert_eq!(dashboard_resp.status(), reqwest::StatusCode::OK);
        let dashboard_body: serde_json::Value =
            dashboard_resp.json().await.expect("user dashboard json");

        let overview_url = format!("http://{}/api/user/dashboard/overview", addr);
        let overview_resp = client
            .get(&overview_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user dashboard overview request");
        assert_eq!(overview_resp.status(), reqwest::StatusCode::OK);
        let overview_body: serde_json::Value =
            overview_resp.json().await.expect("user dashboard overview json");

        let tokens_url = format!("http://{}/api/user/tokens", addr);
        let tokens_resp = client
            .get(&tokens_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user tokens request");
        assert_eq!(tokens_resp.status(), reqwest::StatusCode::OK);
        let tokens_body: serde_json::Value = tokens_resp.json().await.expect("user tokens json");
        let items = tokens_body.as_array().expect("tokens response is array");
        assert_eq!(items.len(), 1);
        let first_item = items.first().expect("user token row");
        assert_eq!(
            dashboard_body
                .get("requestRate")
                .and_then(|value| value.get("limit"))
                .and_then(|value| value.as_i64()),
            Some(request_rate_limit())
        );
        assert_eq!(
            dashboard_body
                .get("requestRate")
                .and_then(|value| value.get("windowMinutes"))
                .and_then(|value| value.as_i64()),
            Some(request_rate_limit_window_minutes())
        );
        assert_eq!(
            dashboard_body
                .get("requestRate")
                .and_then(|value| value.get("scope"))
                .and_then(|value| value.as_str()),
            Some("user")
        );
        assert_eq!(
            overview_body
                .get("summary")
                .and_then(|value| value.get("requestRate"))
                .and_then(|value| value.get("limit"))
                .and_then(|value| value.as_i64()),
            Some(request_rate_limit())
        );
        assert_eq!(
            overview_body
                .get("progress")
                .and_then(|value| value.get("requestRate"))
                .and_then(|value| value.get("points"))
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some((request_rate_limit_window_secs() / 5) as usize)
        );
        assert_eq!(
            dashboard_body
                .get("businessCalls1h")
                .and_then(|value| value.get("limit"))
                .and_then(|value| value.as_i64()),
            first_item
                .get("businessCalls1h")
                .and_then(|value| value.get("limit"))
                .and_then(|value| value.as_i64())
        );
        assert_eq!(
            first_item
                .get("requestRate")
                .and_then(|value| value.get("limit"))
                .and_then(|value| value.as_i64()),
            Some(request_rate_limit())
        );
        assert_eq!(
            first_item
                .get("requestRate")
                .and_then(|value| value.get("scope"))
                .and_then(|value| value.as_str()),
            Some("user")
        );
        assert_eq!(
            first_item.get("tokenId").and_then(|value| value.as_str()),
            Some(bound_token.id.as_str())
        );

        let token_detail_url = format!("http://{}/api/user/tokens/{}", addr, bound_token.id);
        let token_detail_resp = client
            .get(&token_detail_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user token detail request");
        assert_eq!(token_detail_resp.status(), reqwest::StatusCode::OK);

        let token_secret_url = format!("http://{}/api/user/tokens/{}/secret", addr, bound_token.id);
        let token_secret_resp = client
            .get(&token_secret_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user token secret request");
        assert_eq!(token_secret_resp.status(), reqwest::StatusCode::OK);
        let token_secret_body: serde_json::Value = token_secret_resp
            .json()
            .await
            .expect("user token secret json");
        assert_eq!(
            token_secret_body
                .get("token")
                .and_then(|value| value.as_str()),
            Some(bound_token.token.as_str())
        );

        let token_rotate_url = format!(
            "http://{}/api/user/tokens/{}/secret/rotate",
            addr, bound_token.id
        );
        let unauth_rotate_resp = client
            .post(&token_rotate_url)
            .send()
            .await
            .expect("anonymous user token rotate request");
        assert_eq!(unauth_rotate_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        let rotate_resp = client
            .post(&token_rotate_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user token rotate request");
        assert_eq!(rotate_resp.status(), reqwest::StatusCode::OK);
        let rotate_body: serde_json::Value =
            rotate_resp.json().await.expect("user token rotate json");
        let rotated_token = rotate_body
            .get("token")
            .and_then(|value| value.as_str())
            .expect("rotated token is present");
        assert_ne!(rotated_token, bound_token.token.as_str());
        assert!(
            rotated_token.starts_with(&format!("th-{}-", bound_token.id)),
            "rotated token should keep the same token id"
        );

        let token_secret_after_rotate_resp = client
            .get(&token_secret_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user token secret after rotate request");
        assert_eq!(
            token_secret_after_rotate_resp.status(),
            reqwest::StatusCode::OK
        );
        let token_secret_after_rotate_body: serde_json::Value =
            token_secret_after_rotate_resp
                .json()
                .await
                .expect("user token secret after rotate json");
        assert_eq!(
            token_secret_after_rotate_body
                .get("token")
                .and_then(|value| value.as_str()),
            Some(rotated_token)
        );

        let token_logs_url = format!(
            "http://{}/api/user/tokens/{}/logs?limit=50",
            addr, bound_token.id
        );
        let token_logs_resp = client
            .get(&token_logs_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("user token logs request");
        assert_eq!(token_logs_resp.status(), reqwest::StatusCode::OK);
        let token_logs_body: serde_json::Value =
            token_logs_resp.json().await.expect("user token logs json");
        let token_log_items = token_logs_body.as_array().expect("user token logs array");
        assert_eq!(token_log_items.len(), 50);
        assert_eq!(
            token_log_items
                .first()
                .and_then(|value| value.get("businessCredits"))
                .and_then(|value| value.as_i64()),
            Some(7)
        );
        assert_eq!(
            token_log_items
                .first()
                .and_then(|value| value.get("countsBusinessQuota"))
                .and_then(|value| value.as_bool()),
            Some(true)
        );

        let billable_logs_url = format!(
            "http://{}/api/user/tokens/{}/logs?limit=50&billing=billable",
            addr, bound_token.id
        );
        let billable_logs_resp = client
            .get(&billable_logs_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("billable user token logs request");
        assert_eq!(billable_logs_resp.status(), reqwest::StatusCode::OK);
        let billable_logs_body: serde_json::Value = billable_logs_resp
            .json()
            .await
            .expect("billable user token logs json");
        let billable_items = billable_logs_body
            .as_array()
            .expect("billable user token logs array");
        assert_eq!(billable_items.len(), 28);
        assert!(
            billable_items.iter().all(|value| value
                .get("countsBusinessQuota")
                .and_then(|inner| inner.as_bool())
                == Some(true)),
            "billing=billable should only return request kinds that count business quota"
        );

        proxy_for_test
            .set_access_token_enabled(&bound_token.id, false)
            .await
            .expect("disable user token");
        let disabled_rotate_resp = client
            .post(&token_rotate_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("disabled user token rotate request");
        assert_eq!(
            disabled_rotate_resp.status(),
            reqwest::StatusCode::NOT_FOUND
        );

        let forbidden_detail_url = format!("http://{}/api/user/tokens/notmine", addr);
        let forbidden_detail_resp = client
            .get(&forbidden_detail_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("forbidden token detail request");
        assert_eq!(
            forbidden_detail_resp.status(),
            reqwest::StatusCode::NOT_FOUND
        );

        let forbidden_rotate_url = format!("http://{}/api/user/tokens/notmine/secret/rotate", addr);
        let forbidden_rotate_resp = client
            .post(&forbidden_rotate_url)
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("forbidden token rotate request");
        assert_eq!(
            forbidden_rotate_resp.status(),
            reqwest::StatusCode::NOT_FOUND
        );

        let unauth_dashboard = client
            .get(&dashboard_url)
            .send()
            .await
            .expect("unauth dashboard request");
        assert_eq!(unauth_dashboard.status(), reqwest::StatusCode::UNAUTHORIZED);

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn user_recharge_default_switches_hide_config_and_reject_orders() {
        let db_path = temp_db_path("linuxdo-recharge-default-off");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        let user = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "linuxdo-recharge-default-user".to_string(),
                username: Some("default_user".to_string()),
                name: Some("Default User".to_string()),
                avatar_template: None,
                active: true,
                trust_level: Some(2),
                raw_payload_json: None,
            })
            .await
            .expect("upsert oauth user");
        let session = proxy
            .create_user_session(&user, 3600)
            .await
            .expect("create user session");

        let addr =
            spawn_user_oauth_recharge_server(proxy.clone(), linuxdo_credit_options_for_test(), true)
                .await;
        let client = Client::new();
        let user_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", session.token);
        let config_resp = client
            .get(format!("http://{addr}/api/user/recharge/config"))
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("recharge config request");
        assert_eq!(config_resp.status(), reqwest::StatusCode::OK);
        let config_body: serde_json::Value =
            config_resp.json().await.expect("recharge config json");
        assert_eq!(config_body.get("visible"), Some(&serde_json::Value::Bool(false)));
        assert_eq!(config_body.get("enabled"), Some(&serde_json::Value::Bool(false)));

        let order_resp = client
            .post(format!("http://{addr}/api/user/recharge/orders"))
            .header(reqwest::header::COOKIE, user_cookie)
            .json(&serde_json::json!({ "credits": 1, "months": 1 }))
            .send()
            .await
            .expect("create recharge order request");
        assert_eq!(order_resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn user_recharge_non_admin_switch_keeps_admin_preview_enabled() {
        let db_path = temp_db_path("linuxdo-recharge-user-off");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        let user = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "linuxdo-recharge-admin-preview".to_string(),
                username: Some("admin_preview".to_string()),
                name: Some("Admin Preview".to_string()),
                avatar_template: None,
                active: true,
                trust_level: Some(3),
                raw_payload_json: None,
            })
            .await
            .expect("upsert oauth user");
        let session = proxy
            .create_user_session(&user, 3600)
            .await
            .expect("create user session");
        let mut settings = proxy
            .get_system_settings()
            .await
            .expect("load system settings");
        settings.recharge_feature_enabled = true;
        settings.recharge_user_enabled = false;
        proxy
            .set_system_settings(&settings)
            .await
            .expect("disable non-admin recharge");

        let client = Client::new();
        let user_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", session.token);
        let non_admin_addr = spawn_user_oauth_recharge_server(
            proxy.clone(),
            linuxdo_credit_options_for_test(),
            false,
        )
        .await;
        let non_admin_config = client
            .get(format!("http://{non_admin_addr}/api/user/recharge/config"))
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .send()
            .await
            .expect("non-admin recharge config request");
        assert_eq!(non_admin_config.status(), reqwest::StatusCode::OK);
        let non_admin_body: serde_json::Value =
            non_admin_config.json().await.expect("non-admin config json");
        assert_eq!(
            non_admin_body.get("visible"),
            Some(&serde_json::Value::Bool(false))
        );
        assert_eq!(
            non_admin_body.get("enabled"),
            Some(&serde_json::Value::Bool(false))
        );
        let non_admin_order = client
            .post(format!("http://{non_admin_addr}/api/user/recharge/orders"))
            .header(reqwest::header::COOKIE, user_cookie.clone())
            .json(&serde_json::json!({ "credits": 1, "months": 1 }))
            .send()
            .await
            .expect("non-admin create recharge order request");
        assert_eq!(
            non_admin_order.status(),
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        );

        let admin_addr =
            spawn_user_oauth_recharge_server(proxy.clone(), linuxdo_credit_options_for_test(), true)
                .await;
        let admin_config = client
            .get(format!("http://{admin_addr}/api/user/recharge/config"))
            .header(reqwest::header::COOKIE, user_cookie)
            .send()
            .await
            .expect("admin recharge config request");
        assert_eq!(admin_config.status(), reqwest::StatusCode::OK);
        let admin_body: serde_json::Value =
            admin_config.json().await.expect("admin config json");
        assert_eq!(admin_body.get("visible"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(admin_body.get("enabled"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(admin_body.get("unitPriceLdc").and_then(|v| v.as_i64()), Some(50));
        assert_eq!(
            admin_body
                .get("hourlyDeltaPerQuotaUnit")
                .and_then(|v| v.as_i64()),
            Some(20)
        );
        assert_eq!(
            admin_body
                .get("dailyDeltaPerQuotaUnit")
                .and_then(|v| v.as_i64()),
            Some(100)
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn user_billing_summary_endpoint_returns_composition_and_timeline() {
        use chrono::{Datelike as _, TimeZone as _};

        let db_path = temp_db_path("user-billing-summary-endpoint");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        let user = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "linuxdo-user-billing-summary".to_string(),
                username: Some("billing_summary".to_string()),
                name: Some("Billing Summary".to_string()),
                avatar_template: None,
                active: true,
                trust_level: Some(2),
                raw_payload_json: None,
            })
            .await
            .expect("upsert oauth user");
        let session = proxy
            .create_user_session(&user, 3600)
            .await
            .expect("create user session");
        let now = Utc::now().timestamp();

        proxy
            .update_account_business_quota_limits(&user.user_id, 10, 20, 30)
            .await
            .expect("set base quota");
        let negative_tag = proxy
            .create_user_tag(
                "billing_negative",
                "Billing Negative",
                Some("minus"),
                "quota_delta",
                -20,
                -20,
                -6_000,
            )
            .await
            .expect("create negative tag");
        proxy
            .bind_user_tag_to_user(&user.user_id, &negative_tag.id)
            .await
            .expect("bind negative tag");

        let now_local = Local::now();
        let quote_month_start_naive =
            chrono::NaiveDate::from_ymd_opt(now_local.year(), now_local.month(), 1)
                .expect("valid month start")
                .and_hms_opt(0, 0, 0)
                .expect("valid local midnight");
        let quote_month_start = match Local.from_local_datetime(&quote_month_start_naive) {
            chrono::LocalResult::Single(dt) => dt.with_timezone(&Utc).timestamp(),
            chrono::LocalResult::Ambiguous(dt, _) => dt.with_timezone(&Utc).timestamp(),
            chrono::LocalResult::None => now_local.with_timezone(&Utc).timestamp(),
        };
        proxy
            .create_account_entitlement(&tavily_hikari::AccountEntitlementRecord {
                id: 0,
                user_id: user.user_id.clone(),
                scope_kind: tavily_hikari::ACCOUNT_ENTITLEMENT_SCOPE_PERMANENT.to_string(),
                month_start: 0,
                business_calls_1h_delta: 1,
                daily_credits_delta: 2,
                monthly_credits_delta: 3,
                backend_note: "permanent".to_string(),
                frontend_note: "permanent".to_string(),
                source_kind: tavily_hikari::ACCOUNT_ENTITLEMENT_SOURCE_KIND_ADMIN.to_string(),
                source_id: "perm-1".to_string(),
                actor_user_id: Some("admin".to_string()),
                actor_display_name: Some("Admin".to_string()),
                created_at: now,
            })
            .await
            .expect("create permanent entitlement");
        proxy
            .create_account_entitlement(&tavily_hikari::AccountEntitlementRecord {
                id: 0,
                user_id: user.user_id.clone(),
                scope_kind: tavily_hikari::ACCOUNT_ENTITLEMENT_SCOPE_MONTH.to_string(),
                month_start: quote_month_start,
                business_calls_1h_delta: 4,
                daily_credits_delta: 5,
                monthly_credits_delta: 6,
                backend_note: "monthly".to_string(),
                frontend_note: "monthly".to_string(),
                source_kind: tavily_hikari::ACCOUNT_ENTITLEMENT_SOURCE_KIND_ADMIN.to_string(),
                source_id: "month-1".to_string(),
                actor_user_id: Some("admin".to_string()),
                actor_display_name: Some("Admin".to_string()),
                created_at: now,
            })
            .await
            .expect("create monthly entitlement");

        let order = tavily_hikari::LinuxDoCreditRechargeOrder {
            out_trade_no: "ldc_user_billing_summary".to_string(),
            user_id: user.user_id.clone(),
            status: tavily_hikari::LINUXDO_CREDIT_RECHARGE_STATUS_PENDING.to_string(),
            credits: 1000,
            months: 2,
            money_cents: 10_000,
            quote_month_start,
            final_money_cents: 10_000,
            final_hourly_delta: 7,
            final_daily_delta: 8,
            final_monthly_delta: 9,
            month_end_clamp_applied: true,
            quote_snapshot_json: None,
            trade_no: None,
            payment_url: None,
            order_name: "Billing summary recharge".to_string(),
            notify_payload: None,
            pay_expires_at: tavily_hikari::linuxdo_credit_recharge_pay_expires_at(now),
            cancel_after_at: tavily_hikari::linuxdo_credit_recharge_cancel_after_at(now),
            created_at: now,
            updated_at: now,
            paid_at: None,
            cancelled_at: None,
            refunded_at: None,
            refund_actor: None,
            refund_payload: None,
            refund_retry_after_at: None,
            refund_attempts: 0,
            last_notify_at: None,
            last_error: None,
        };
        proxy
            .create_linuxdo_credit_recharge_order(&order)
            .await
            .expect("create recharge order");
        proxy
            .apply_linuxdo_credit_recharge_payment(
                &order.out_trade_no,
                "trade-user-billing-summary",
                "ok=1",
                now + 60,
            )
            .await
            .expect("apply recharge payment");

        let addr =
            spawn_user_oauth_recharge_server(proxy.clone(), linuxdo_credit_options_for_test(), true)
                .await;
        let client = Client::new();
        let user_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", session.token);
        let resp = client
            .get(format!("http://{addr}/api/user/billing/summary"))
            .header(reqwest::header::COOKIE, user_cookie)
            .send()
            .await
            .expect("billing summary request");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.expect("billing summary json");
        assert_eq!(
            body.pointer("/composition/baseAccess/monthly").and_then(|value| value.as_i64()),
            Some(30)
        );
        assert_eq!(
            body.pointer("/composition/permanentEntitlements/monthly")
                .and_then(|value| value.as_i64()),
            Some(3)
        );
        assert_eq!(
            body.pointer("/composition/monthlyAdjustments/monthly")
                .and_then(|value| value.as_i64()),
            Some(6)
        );
        assert_eq!(
            body.pointer("/composition/recharge/credits").and_then(|value| value.as_i64()),
            Some(1000)
        );
        let current_month_start = body
            .pointer("/currentMonthStart")
            .and_then(|value| value.as_i64())
            .expect("currentMonthStart");
        let effective_until_month_start = body
            .pointer("/effectiveUntilMonthStart")
            .and_then(|value| value.as_i64())
            .expect("effectiveUntilMonthStart");
        let timeline = body
            .pointer("/timeline")
            .and_then(|value| value.as_array())
            .expect("timeline array");
        assert_eq!(timeline.len(), 4);
        assert!(
            timeline
                .first()
                .and_then(|value| value.pointer("/monthStart"))
                .and_then(|value| value.as_i64())
                .unwrap_or_default()
                < current_month_start
        );
        assert!(
            timeline
                .last()
                .and_then(|value| value.pointer("/monthStart"))
                .and_then(|value| value.as_i64())
                .unwrap_or_default()
                > effective_until_month_start
        );
        let current_entry = timeline
            .iter()
            .find(|value| {
                value
                    .pointer("/isCurrentMonth")
                    .and_then(|field| field.as_bool())
                    == Some(true)
            })
            .expect("current timeline entry");
        let current_effective_monthly = current_entry
            .pointer("/effectiveTotal/monthly")
            .and_then(|value| value.as_i64())
            .unwrap_or_default();
        assert_eq!(current_effective_monthly, 0);
        assert_eq!(
            body.pointer("/currentTotal/monthly")
                .and_then(|value| value.as_i64()),
            Some(0)
        );
        let future_recharge_entry = timeline
            .iter()
            .find(|value| {
                value
                    .pointer("/monthStart")
                    .and_then(|field| field.as_i64())
                    .unwrap_or_default()
                    > current_month_start
                    && value.pointer("/recharge/credits").and_then(|field| field.as_i64()) == Some(1000)
            })
            .expect("future recharge timeline entry");
        assert_eq!(
            future_recharge_entry
                .pointer("/recharge/credits")
                .and_then(|value| value.as_i64()),
            Some(1000)
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn user_token_events_stream_snapshot_and_enforce_owner_scope() {
        let db_path = temp_db_path("linuxdo-user-token-events");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");

        let owner = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "linuxdo-owner-1".to_string(),
                username: Some("owner".to_string()),
                name: Some("Owner".to_string()),
                avatar_template: None,
                active: true,
                trust_level: Some(2),
                raw_payload_json: None,
            })
            .await
            .expect("upsert owner");
        let outsider = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "linuxdo-outsider-1".to_string(),
                username: Some("outsider".to_string()),
                name: Some("Outsider".to_string()),
                avatar_template: None,
                active: true,
                trust_level: Some(1),
                raw_payload_json: None,
            })
            .await
            .expect("upsert outsider");

        let bound_token = proxy
            .ensure_user_token_binding(&owner.user_id, Some("linuxdo:owner"))
            .await
            .expect("ensure owner token binding");
        let owner_session = proxy
            .create_user_session(&owner, 3600)
            .await
            .expect("create owner session");
        let outsider_session = proxy
            .create_user_session(&outsider, 3600)
            .await
            .expect("create outsider session");

        let pool = connect_test_pool(&db_str).await;
        sqlx::query(
            r#"
            INSERT INTO auth_token_logs (
                token_id,
                method,
                path,
                query,
                http_status,
                mcp_status,
                business_credits,
                billing_state,
                result_status,
                error_message,
                created_at
            ) VALUES ($1, 'POST', '/mcp', 'q=health', 200, 200, 7, 'charged', 'success', NULL, $2)
            "#,
        )
        .bind(&bound_token.id)
        .bind(Utc::now().timestamp())
        .execute(&pool)
        .await
        .expect("insert first auth token log");

        let addr = spawn_user_oauth_server(proxy).await;
        let client = Client::new();
        let owner_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", owner_session.token);
        let outsider_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", outsider_session.token);
        let events_url = format!("http://{}/api/user/tokens/{}/events", addr, bound_token.id);

        let anonymous = client
            .get(&events_url)
            .send()
            .await
            .expect("anonymous events request");
        assert_eq!(anonymous.status(), reqwest::StatusCode::UNAUTHORIZED);

        let outsider_resp = client
            .get(&events_url)
            .header(reqwest::header::COOKIE, outsider_cookie)
            .send()
            .await
            .expect("outsider events request");
        assert_eq!(outsider_resp.status(), reqwest::StatusCode::NOT_FOUND);

        let mut response = client
            .get(&events_url)
            .header(reqwest::header::COOKIE, owner_cookie)
            .send()
            .await
            .expect("owner events request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(content_type.contains("text/event-stream"));

        let first_snapshot_chunk = read_sse_event_until(
            &mut response,
            |chunk| chunk.contains("event: snapshot"),
            "owner token events initial snapshot",
        )
        .await;
        let first_snapshot_data = first_snapshot_chunk
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n");
        let first_snapshot: serde_json::Value =
            serde_json::from_str(&first_snapshot_data).expect("decode first user token snapshot");
        assert_eq!(
            first_snapshot["token"]["tokenId"].as_str(),
            Some(bound_token.id.as_str())
        );
        assert_eq!(
            first_snapshot["logs"].as_array().map(Vec::len),
            Some(1),
            "initial snapshot should include the current recent logs",
        );
        assert_eq!(
            first_snapshot["logs"][0]["businessCredits"].as_i64(),
            Some(7),
            "initial snapshot should expose charged credits to the token owner",
        );

        sqlx::query(
            r#"
            INSERT INTO auth_token_logs (
                token_id,
                method,
                path,
                query,
                http_status,
                mcp_status,
                business_credits,
                billing_state,
                result_status,
                error_message,
                created_at
            ) VALUES ($1, 'POST', '/api/tavily/search', 'q=live', 200, 200, 3, 'charged', 'success', NULL, $2)
            "#,
        )
        .bind(&bound_token.id)
        .bind(Utc::now().timestamp() + 1)
        .execute(&pool)
        .await
        .expect("insert second auth token log");

        let refreshed_snapshot_chunk = read_sse_event_until(
            &mut response,
            |chunk| chunk.contains("event: snapshot"),
            "owner token events refreshed snapshot",
        )
        .await;
        let refreshed_snapshot_data = refreshed_snapshot_chunk
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n");
        let refreshed_snapshot: serde_json::Value = serde_json::from_str(&refreshed_snapshot_data)
            .expect("decode refreshed user token snapshot");
        assert_eq!(
            refreshed_snapshot["logs"].as_array().map(Vec::len),
            Some(2),
            "refreshed snapshot should include the new token log",
        );
        assert_eq!(
            refreshed_snapshot["logs"][0]["businessCredits"].as_i64(),
            Some(3),
            "refreshed snapshot should expose the latest charged credits",
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn dashboard_overview_events_stream_changed_only_snapshots() {
        let db_path = temp_db_path("linuxdo-user-dashboard-overview-events");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        let owner = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "user-dashboard-events".to_string(),
                username: Some("user_dashboard_events".to_string()),
                name: Some("User Dashboard Events".to_string()),
                avatar_template: None,
                active: true,
                trust_level: None,
                raw_payload_json: None,
            })
            .await
            .expect("create owner");
        let owner_session = proxy
            .create_user_session(&owner, 3600)
            .await
            .expect("create owner session");

        let addr = spawn_user_oauth_server(proxy.clone()).await;
        let client = Client::new();
        let owner_cookie = format!("{USER_SESSION_COOKIE_NAME}={}", owner_session.token);
        let events_url = format!("http://{}/api/user/dashboard/events", addr);

        let anonymous = client
            .get(&events_url)
            .send()
            .await
            .expect("anonymous dashboard events request");
        assert_eq!(anonymous.status(), reqwest::StatusCode::UNAUTHORIZED);

        let mut response = client
            .get(&events_url)
            .header(reqwest::header::COOKIE, owner_cookie)
            .send()
            .await
            .expect("owner dashboard events request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(content_type.contains("text/event-stream"));

        let first_snapshot_chunk = read_sse_event_until(
            &mut response,
            |chunk| chunk.contains("event: snapshot"),
            "user dashboard events initial snapshot",
        )
        .await;
        let first_snapshot_data = first_snapshot_chunk
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n");
        let first_snapshot: serde_json::Value =
            serde_json::from_str(&first_snapshot_data).expect("decode first dashboard overview snapshot");
        assert_eq!(
            first_snapshot["summary"]["requestRate"]["limit"].as_i64(),
            Some(request_rate_limit())
        );
        assert!(
            first_snapshot["progress"]["businessCalls1h"]["points"]
                .as_array()
                .is_some_and(|points| !points.is_empty())
        );

        proxy
            .set_user_debug_info_shared(&owner.user_id, true)
            .await
            .expect("enable debug sharing");

        let refreshed_snapshot_chunk = read_sse_event_until(
            &mut response,
            |chunk| {
                if !chunk.contains("event: snapshot") {
                    return false;
                }
                let snapshot_data = chunk
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\n");
                serde_json::from_str::<serde_json::Value>(&snapshot_data)
                    .ok()
                    .and_then(|snapshot| snapshot["summary"]["debugInfoShared"].as_bool())
                    == Some(true)
            },
            "user dashboard events refreshed snapshot with debug sharing enabled",
        )
        .await;
        let refreshed_snapshot_data = refreshed_snapshot_chunk
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n");
        let refreshed_snapshot: serde_json::Value =
            serde_json::from_str(&refreshed_snapshot_data).expect("decode refreshed dashboard overview snapshot");
        assert_eq!(
            refreshed_snapshot["summary"]["debugInfoShared"].as_bool(),
            Some(true)
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn profile_exposes_allow_registration_setting() {
        let db_path = temp_db_path("linuxdo-profile-allow-registration");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        proxy
            .set_allow_registration(false)
            .await
            .expect("disable registration");

        let addr = spawn_user_oauth_server(proxy).await;
        let profile_resp = Client::new()
            .get(format!("http://{}/api/profile", addr))
            .send()
            .await
            .expect("profile request");
        assert_eq!(profile_resp.status(), reqwest::StatusCode::OK);
        let profile_body: serde_json::Value = profile_resp.json().await.expect("profile json");
        assert_eq!(
            profile_body.get("allowRegistration"),
            Some(&serde_json::Value::Bool(false))
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn console_route_serves_spa_when_user_oauth_is_disabled() {
        let db_path = temp_db_path("console-route-disabled");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("create proxy");

        let addr =
            spawn_user_oauth_server_with_options(proxy, LinuxDoOAuthOptions::disabled()).await;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build no-redirect client");

        let console_resp = client
            .get(format!("http://{}/console", addr))
            .send()
            .await
            .expect("console request");
        assert_eq!(console_resp.status(), reqwest::StatusCode::OK);
        let console_html = console_resp.text().await.expect("console html");
        assert!(console_html.contains("<title>console</title>"));

        let profile_resp = client
            .get(format!("http://{}/api/profile", addr))
            .send()
            .await
            .expect("profile request");
        assert_eq!(profile_resp.status(), reqwest::StatusCode::OK);
        let profile_body: serde_json::Value = profile_resp.json().await.expect("profile json");
        assert!(profile_body.get("userLoggedIn").is_none());

        let dashboard_resp = client
            .get(format!("http://{}/api/user/dashboard", addr))
            .send()
            .await
            .expect("dashboard request");
        assert_eq!(dashboard_resp.status(), reqwest::StatusCode::NOT_FOUND);

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn console_deep_link_route_serves_spa_when_user_oauth_is_disabled() {
        let db_path = temp_db_path("console-deep-link-disabled");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("create proxy");

        let addr =
            spawn_user_oauth_server_with_options(proxy, LinuxDoOAuthOptions::disabled()).await;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build no-redirect client");

        let console_resp = client
            .get(format!("http://{}/console/tokens/a1b2", addr))
            .send()
            .await
            .expect("console deep-link request");
        assert_eq!(console_resp.status(), reqwest::StatusCode::OK);
        let console_html = console_resp.text().await.expect("console deep-link html");
        assert!(console_html.contains("<title>console</title>"));

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn registration_paused_route_serves_dedicated_spa() {
        let db_path = temp_db_path("registration-paused-route");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("create proxy");

        let addr = spawn_user_oauth_server(proxy).await;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build no-redirect client");

        let resp = client
            .get(format!("http://{}/registration-paused", addr))
            .send()
            .await
            .expect("registration paused request");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let html = resp.text().await.expect("registration paused html");
        assert!(html.contains("<title>registration-paused</title>"));

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn registration_paused_route_falls_back_to_index_when_dedicated_spa_is_missing() {
        let db_path = temp_db_path("registration-paused-route-fallback");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("create proxy");
        let static_dir = temp_static_dir("registration-paused-fallback");
        std::fs::remove_file(static_dir.join("registration-paused.html"))
            .expect("remove dedicated registration paused spa");
        let state = Arc::new(AppState {
            proxy,
            static_dir: Some(static_dir),
            forward_auth: ForwardAuthConfig::new(None, None, None, None),
            forward_auth_enabled: false,
            builtin_admin: BuiltinAdminAuth::new(false, None, None),
            admin_passkey: AdminPasskeyOptions::disabled(),
            linuxdo_oauth: linuxdo_oauth_options_for_test(),
            linuxdo_credit: LinuxDoCreditOptions::disabled(),
            node_id: "single".to_string(),
            dev_open_admin: false,
            usage_base: "http://127.0.0.1:58088".to_string(),
            api_key_ip_geo_origin: "https://api.country.is".to_string(),
            dashboard_overview_cache: new_dashboard_overview_cache(),
        remote_attempt_admission: new_remote_attempt_admission(),
        });

        let app = Router::new()
            .route("/registration-paused", get(serve_registration_paused_index))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("listener addr");
        tokio::spawn(async move {
            axum::serve(listener, app.into_make_service())
                .await
                .expect("serve app");
        });

        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build no-redirect client");

        let resp = client
            .get(format!("http://{}/registration-paused", addr))
            .send()
            .await
            .expect("registration paused request");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let html = resp.text().await.expect("registration paused html");
        assert!(html.contains("<title>index</title>"));

        let _ = std::fs::remove_file(db_path);
    }

    
    #[tokio::test]
    async fn post_linuxdo_auth_follow_redirect_uses_get_method() {
        let db_path = temp_db_path("linuxdo-auth-post-follow-redirect-method");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        let preferred = proxy
            .create_access_token(Some("linuxdo:preferred"))
            .await
            .expect("create preferred token");

        let method_probe = Arc::new(Mutex::new(None));
        let oauth_upstream =
            spawn_linuxdo_authorize_method_probe_server(method_probe.clone()).await;
        let mut oauth_options = linuxdo_oauth_options_for_test();
        oauth_options.authorize_url = format!("http://{oauth_upstream}/oauth2/authorize");

        let addr = spawn_user_oauth_server_with_options(proxy, oauth_options).await;
        let client = Client::new();
        let auth_url = format!("http://{}/auth/linuxdo", addr);
        let response = client
            .post(&auth_url)
            .form(&[("token", preferred.token.clone())])
            .send()
            .await
            .expect("post linuxdo auth");

        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "redirect follow should succeed when authorize endpoint receives GET"
        );
        assert_eq!(
            *method_probe.lock().expect("method probe lock poisoned"),
            Some(Method::GET),
            "authorize endpoint should be called with GET (303 See Other redirect)"
        );

        let _ = std::fs::remove_file(db_path);
    }

    
    
    #[tokio::test]
    async fn linuxdo_callback_keeps_paused_route_when_registration_page_is_missing() {
        let db_path = temp_db_path("linuxdo-callback-registration-paused-fallback");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");
        proxy
            .set_allow_registration(false)
            .await
            .expect("disable registration");

        let oauth_upstream = spawn_linuxdo_oauth_mock_server(
            "linuxdo-new-user-fallback",
            "linuxdo_new_user_fallback",
            "LinuxDO New User Fallback",
        )
        .await;
        let mut oauth_options = linuxdo_oauth_options_for_test();
        oauth_options.authorize_url = format!("http://{oauth_upstream}/oauth2/authorize");
        oauth_options.token_url = format!("http://{oauth_upstream}/oauth2/token");
        oauth_options.userinfo_url = format!("http://{oauth_upstream}/api/user");

        let static_dir = temp_static_dir("linuxdo-user-oauth-fallback");
        std::fs::remove_file(static_dir.join("registration-paused.html"))
            .expect("remove dedicated paused page");
        let state = Arc::new(AppState {
            proxy,
            static_dir: Some(static_dir),
            forward_auth: ForwardAuthConfig::new(None, None, None, None),
            forward_auth_enabled: false,
            builtin_admin: BuiltinAdminAuth::new(false, None, None),
            admin_passkey: AdminPasskeyOptions::disabled(),
            linuxdo_oauth: oauth_options,
            linuxdo_credit: LinuxDoCreditOptions::disabled(),
            node_id: "single".to_string(),
            dev_open_admin: false,
            usage_base: "http://127.0.0.1:58088".to_string(),
            api_key_ip_geo_origin: "https://api.country.is".to_string(),
            dashboard_overview_cache: new_dashboard_overview_cache(),
        remote_attempt_admission: new_remote_attempt_admission(),
        });

        let app = Router::new()
            .route("/", get(serve_index))
            .route(
                "/auth/linuxdo",
                get(get_linuxdo_auth).post(post_linuxdo_auth),
            )
            .route("/auth/linuxdo/callback", get(get_linuxdo_callback))
            .route("/auth/linuxdo/finalize", post(post_linuxdo_finalize))
            .route("/api/profile", get(get_profile))
            .with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app.into_make_service())
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build no-redirect client");

        let auth_resp = client
            .get(format!("http://{}/auth/linuxdo", addr))
            .send()
            .await
            .expect("start linuxdo auth");
        assert_eq!(auth_resp.status(), reqwest::StatusCode::SEE_OTHER);

        let location = auth_resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .expect("auth redirect location");
        let state = reqwest::Url::parse(location)
            .expect("parse redirect url")
            .query_pairs()
            .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
            .expect("oauth state");
        let binding_cookie = find_cookie_pair(auth_resp.headers(), OAUTH_LOGIN_BINDING_COOKIE_NAME)
            .expect("oauth binding cookie");

        let callback_resp = client
            .post(format!("http://{addr}/auth/linuxdo/finalize"))
            .header(reqwest::header::COOKIE, binding_cookie)
            .json(&json!({ "code": "e2e-code", "state": state }))
            .send()
            .await
            .expect("oauth finalize");
        assert_eq!(callback_resp.status(), reqwest::StatusCode::OK);
        let finalize_body: serde_json::Value =
            callback_resp.json().await.expect("oauth finalize body");
        assert_eq!(
            finalize_body.get("outcome").and_then(|value| value.as_str()),
            Some("registration_paused")
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn linuxdo_callback_allows_existing_user_when_registration_is_disabled() {
        let db_path = temp_db_path("linuxdo-callback-registration-paused-existing-user");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
            .await
            .expect("proxy created");

        let user = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: "linuxdo-existing-user".to_string(),
                username: Some("linuxdo_existing".to_string()),
                name: Some("LinuxDO Existing".to_string()),
                avatar_template: None,
                active: true,
                trust_level: Some(2),
                raw_payload_json: None,
            })
            .await
            .expect("seed existing user");
        proxy
            .ensure_user_token_binding(&user.user_id, Some("linuxdo:linuxdo_existing"))
            .await
            .expect("seed token binding");
        proxy
            .set_allow_registration(false)
            .await
            .expect("disable registration");

        let oauth_upstream = spawn_linuxdo_oauth_mock_server(
            "linuxdo-existing-user",
            "linuxdo_existing",
            "LinuxDO Existing",
        )
        .await;
        let mut oauth_options = linuxdo_oauth_options_for_test();
        oauth_options.authorize_url = format!("http://{oauth_upstream}/oauth2/authorize");
        oauth_options.token_url = format!("http://{oauth_upstream}/oauth2/token");
        oauth_options.userinfo_url = format!("http://{oauth_upstream}/api/user");

        let addr = spawn_user_oauth_server_with_options(proxy, oauth_options).await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build no-redirect client");

        let auth_resp = client
            .get(format!("http://{}/auth/linuxdo", addr))
            .send()
            .await
            .expect("start linuxdo auth");
        assert_eq!(auth_resp.status(), reqwest::StatusCode::SEE_OTHER);

        let location = auth_resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .expect("auth redirect location");
        let state = reqwest::Url::parse(location)
            .expect("parse redirect url")
            .query_pairs()
            .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
            .expect("oauth state");
        let binding_cookie = find_cookie_pair(auth_resp.headers(), OAUTH_LOGIN_BINDING_COOKIE_NAME)
            .expect("oauth binding cookie");

        let callback_resp = client
            .post(format!("http://{addr}/auth/linuxdo/finalize"))
            .header(reqwest::header::COOKIE, binding_cookie)
            .json(&json!({ "code": "e2e-code", "state": state }))
            .send()
            .await
            .expect("oauth finalize");
        assert_eq!(callback_resp.status(), reqwest::StatusCode::OK);
        let user_cookie = find_cookie_pair(callback_resp.headers(), USER_SESSION_COOKIE_NAME)
            .expect("user session cookie");
        let finalize_body: serde_json::Value =
            callback_resp.json().await.expect("oauth finalize body");
        assert_eq!(
            finalize_body.get("outcome").and_then(|value| value.as_str()),
            Some("success")
        );
        assert_eq!(
            finalize_body.get("redirectTo").and_then(|value| value.as_str()),
            Some("/console")
        );
        assert!(
            user_cookie.starts_with(&format!("{USER_SESSION_COOKIE_NAME}=")),
            "expected existing user login to create a user session"
        );

        let _ = std::fs::remove_file(db_path);
    }
