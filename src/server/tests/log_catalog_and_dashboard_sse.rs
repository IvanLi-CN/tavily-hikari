use super::*;
use super::core_support_and_parsing::*;
use super::linuxdo_oauth_and_admin_keys::*;
use super::upstream_support_and_manual_jobs::*;

    #[tokio::test]
    async fn key_and_token_logs_catalog_scope_and_cache_ttl_work() {
        let db_path = temp_db_path("key-token-logs-catalog");
        let db_str = db_path.to_string_lossy().to_string();
        let expected_api_key = "tvly-key-token-logs-catalog";
        let (upstream_addr, _hits) =
            spawn_http_search_mock_with_usage(expected_api_key.to_string()).await;
        let upstream = format!("http://{upstream_addr}");

        let proxy =
            TavilyProxy::with_endpoint(vec![expected_api_key.to_string()], &upstream, &db_str)
                .await
                .expect("proxy created");
        let token = proxy
            .create_access_token(Some("catalog-scope"))
            .await
            .expect("create token");
        let key_id = proxy
            .list_api_key_metrics()
            .await
            .expect("list api key metrics")
            .into_iter()
            .next()
            .expect("seeded key exists")
            .id;

        let usage_base = format!("http://{}", upstream_addr);
        let direct_proxy = proxy.clone();
        let proxy_addr = spawn_proxy_server(proxy.clone(), usage_base).await;
        let admin_password = "key-token-logs-catalog-password";
        let admin_addr = spawn_builtin_keys_admin_server(proxy, admin_password).await;
        let (client, admin_cookie) = login_builtin_admin_cookie(admin_addr, admin_password).await;

        let since = Utc::now() - ChronoDuration::minutes(5);
        let until = Utc::now() + ChronoDuration::minutes(5);
        let token_since = since.to_rfc3339();
        let token_until = until.to_rfc3339();
        let pool = connect_test_pool(&db_str).await;

        let empty_key_catalog_resp = client
            .get(format!(
                "http://{}/api/keys/{}/logs/catalog?since=0",
                admin_addr, key_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("empty key catalog");
        assert_eq!(empty_key_catalog_resp.status(), reqwest::StatusCode::OK);
        let empty_key_catalog: serde_json::Value = empty_key_catalog_resp
            .json()
            .await
            .expect("empty key catalog json");
        assert_eq!(
            empty_key_catalog
                .pointer("/facets/tokens")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(0)
        );

        let empty_token_catalog_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/catalog?since={}&until={}",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until)
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("empty token catalog");
        assert_eq!(empty_token_catalog_resp.status(), reqwest::StatusCode::OK);
        let empty_token_catalog: serde_json::Value = empty_token_catalog_resp
            .json()
            .await
            .expect("empty token catalog json");
        assert_eq!(
            empty_token_catalog
                .get("retentionDays")
                .and_then(|value| value.as_i64()),
            Some(effective_auth_token_log_retention_days().expect("effective auth token retention"))
        );
        assert_eq!(
            empty_token_catalog
                .pointer("/facets/keys")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(0)
        );

        let search_resp = client
            .post(format!("http://{}/api/tavily/search", proxy_addr))
            .header("Authorization", format!("Bearer {}", token.token))
            .json(&serde_json::json!({ "query": "catalog invalidation" }))
            .send()
            .await
            .expect("search request");
        assert_eq!(search_resp.status(), reqwest::StatusCode::OK);
        direct_proxy
            .flush_request_stats_writes_for_test()
            .await
            .expect("persist request statistics before filtered catalog reads");

        let cached_key_catalog_resp = client
            .get(format!(
                "http://{}/api/keys/{}/logs/catalog?since=0",
                admin_addr, key_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("cached key catalog");
        assert_eq!(cached_key_catalog_resp.status(), reqwest::StatusCode::OK);
        let cached_key_catalog: serde_json::Value = cached_key_catalog_resp
            .json()
            .await
            .expect("cached key catalog json");
        assert_eq!(
            cached_key_catalog
                .get("retentionDays")
                .and_then(|value| value.as_i64()),
            Some(effective_request_logs_retention_days())
        );
        assert_eq!(
            cached_key_catalog
                .pointer("/facets/tokens")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(0),
            "unfiltered key catalog should stay on its TTL cache after a hot write"
        );
        let filtered_key_catalog_resp = client
            .get(format!(
                "http://{}/api/keys/{}/logs/catalog?since=0&request_kind=api:search&result=success",
                admin_addr, key_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("filtered key catalog");
        assert_eq!(filtered_key_catalog_resp.status(), reqwest::StatusCode::OK);
        let filtered_key_catalog: serde_json::Value = filtered_key_catalog_resp
            .json()
            .await
            .expect("filtered key catalog json");
        assert_eq!(
            filtered_key_catalog
                .pointer("/requestKindOptions/0/key")
                .and_then(|value| value.as_str()),
            Some("api:search")
        );
        assert_eq!(
            filtered_key_catalog
                .pointer("/facets/tokens/0/value")
                .and_then(|value| value.as_str()),
            Some(token.id.as_str())
        );
        let invalid_key_catalog_resp = client
            .get(format!(
                "http://{}/api/keys/{}/logs/catalog?since=0&operational_class=totally-invalid",
                admin_addr, key_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("invalid key catalog");
        assert_eq!(
            invalid_key_catalog_resp.status(),
            reqwest::StatusCode::BAD_REQUEST
        );

        let cached_token_catalog_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/catalog?since={}&until={}",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until)
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("cached token catalog");
        assert_eq!(cached_token_catalog_resp.status(), reqwest::StatusCode::OK);
        let cached_token_catalog: serde_json::Value = cached_token_catalog_resp
            .json()
            .await
            .expect("cached token catalog json");
        assert_eq!(
            cached_token_catalog
                .pointer("/facets/keys")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(0),
            "unfiltered token catalog should stay on its TTL cache after a hot write"
        );
        let filtered_token_catalog_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/catalog?since={}&until={}&request_kind=api:search&result=success&key_id={}",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until),
                key_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("filtered token catalog");
        let filtered_status = filtered_token_catalog_resp.status();
        if filtered_status != reqwest::StatusCode::OK {
            let url = filtered_token_catalog_resp.url().clone();
            let body = filtered_token_catalog_resp.text().await.unwrap_or_default();
            panic!("filtered token catalog failed: {filtered_status} {url} {body}");
        }
        let filtered_token_catalog: serde_json::Value = filtered_token_catalog_resp
            .json()
            .await
            .expect("filtered token catalog json");
        assert_eq!(
            filtered_token_catalog
                .pointer("/requestKindOptions/0/key")
                .and_then(|value| value.as_str()),
            Some("api:search")
        );
        assert_eq!(
            filtered_token_catalog
                .pointer("/facets/keys/0/value")
                .and_then(|value| value.as_str()),
            Some(key_id.as_str())
        );
        let invalid_token_catalog_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/catalog?since={}&until={}&operational_class=not-real",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until)
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("invalid token catalog");
        assert_eq!(
            invalid_token_catalog_resp.status(),
            reqwest::StatusCode::BAD_REQUEST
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
                request_kind_key,
                request_kind_label,
                request_kind_detail,
                result_status,
                error_message,
                failure_kind,
                key_effect_code,
                key_effect_summary,
                counts_business_quota,
                business_credits,
                billing_state,
                api_key_id,
                request_log_id,
                created_at
            ) VALUES
                ($1, 'POST', '/mcp', 'seed=a', 200, 200, 'mcp:search', 'MCP | search', NULL, 'success', NULL, NULL, 'none', NULL, 1, 1, 'charged', $2, NULL, $3),
                ($4, 'POST', '/mcp', 'seed=b', 200, 200, 'mcp:search', 'MCP | search', NULL, 'success', NULL, NULL, 'none', NULL, 1, 1, 'charged', $5, NULL, $6),
                ($7, 'POST', '/mcp', 'seed=c', 200, 200, 'mcp:search', 'MCP | search', NULL, 'success', NULL, NULL, 'none', NULL, 1, 1, 'charged', $8, NULL, $9)
            "#,
        )
        .bind(&token.id)
        .bind(&key_id)
        .bind(since.timestamp() + 1)
        .bind(&token.id)
        .bind(&key_id)
        .bind(since.timestamp() + 2)
        .bind(&token.id)
        .bind(&key_id)
        .bind(since.timestamp() + 3)
        .execute(&pool)
        .await
        .expect("seed token logs");

        let token_cursor_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/list?limit=2&since={}&until={}&request_kind=mcp:search",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until)
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("token cursor list");
        assert_eq!(token_cursor_resp.status(), reqwest::StatusCode::OK);
        let token_cursor_body: serde_json::Value = token_cursor_resp
            .json()
            .await
            .expect("token cursor list json");
        let token_next_cursor = token_cursor_body
            .get("nextCursor")
            .and_then(|value| value.as_str())
            .expect("token next cursor")
            .to_string();

        sqlx::query("DELETE FROM auth_token_logs WHERE token_id = $1 AND query = 'seed=a'")
            .bind(&token.id)
            .execute(&pool)
            .await
            .expect("delete oldest token log");

        let token_recovery_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/list?limit=2&since={}&until={}&request_kind=mcp:search&cursor={}&direction=older",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until),
                token_next_cursor
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("token recovery list");
        assert_eq!(token_recovery_resp.status(), reqwest::StatusCode::OK);
        let token_recovery_body: serde_json::Value = token_recovery_resp
            .json()
            .await
            .expect("token recovery list json");
        assert_eq!(
            token_recovery_body
                .get("items")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(0)
        );
        assert_eq!(
            token_recovery_body
                .get("hasOlder")
                .and_then(|value| value.as_bool()),
            Some(false)
        );
        assert_eq!(
            token_recovery_body
                .get("hasNewer")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            token_recovery_body
                .get("prevCursor")
                .and_then(|value| value.as_str()),
            Some(token_next_cursor.as_str())
        );

        let token_list_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/list?limit=1&since={}&until={}",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until)
            ))
            .header(reqwest::header::COOKIE, admin_cookie)
            .send()
            .await
            .expect("token list");
        assert_eq!(token_list_resp.status(), reqwest::StatusCode::OK);
        let token_list: serde_json::Value = token_list_resp.json().await.expect("token list json");
        assert!(
            token_list.get("total").is_none(),
            "token cursor endpoint should not expose total counts"
        );
        assert_eq!(
            token_list
                .pointer("/items/0/auth_token_id")
                .and_then(|value| value.as_str()),
            Some(token.id.as_str())
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn log_endpoints_allow_combining_binding_and_selection_filters() {
        let db_path = temp_db_path("compound-effect-filters");
        let db_str = db_path.to_string_lossy().to_string();
        let expected_api_key = "tvly-compound-effect-filters";
        let (upstream_addr, _hits) =
            spawn_http_search_mock_with_usage(expected_api_key.to_string()).await;
        let upstream = format!("http://{upstream_addr}");

        let proxy =
            TavilyProxy::with_endpoint(vec![expected_api_key.to_string()], &upstream, &db_str)
                .await
                .expect("proxy created");
        let token = proxy
            .create_access_token(Some("compound-effect-filters"))
            .await
            .expect("create token");
        let key_id = proxy
            .list_api_key_metrics()
            .await
            .expect("list api key metrics")
            .into_iter()
            .next()
            .expect("seeded key exists")
            .id;

        let admin_password = "compound-effect-filters-password";
        let admin_addr = spawn_builtin_keys_admin_server(proxy, admin_password).await;
        let (client, admin_cookie) = login_builtin_admin_cookie(admin_addr, admin_password).await;
        let pool = connect_test_pool(&db_str).await;

        let binding_effect = "http_project_affinity_rebound";
        let selection_effect = "http_project_affinity_cooldown_avoided";
        let created_at = Utc::now().timestamp();
        let since = Utc::now() - ChronoDuration::minutes(5);
        let until = Utc::now() + ChronoDuration::minutes(5);
        let token_since = since.to_rfc3339();
        let token_until = until.to_rfc3339();

        let request_log_id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO request_logs (
                api_key_id,
                auth_token_id,
                method,
                path,
                query,
                status_code,
                tavily_status_code,
                error_message,
                result_status,
                request_kind_key,
                request_kind_label,
                key_effect_code,
                binding_effect_code,
                selection_effect_code,
                request_body,
                response_body,
                forwarded_headers,
                dropped_headers,
                visibility,
                created_at
            ) VALUES ($1, $2, 'POST', '/api/tavily/search', 'q=compound', 200, 200, NULL, 'success', 'api:search', 'API | search', 'none', $3, $4, decode('7B7D', 'hex'), decode('5B5D', 'hex'), '[]', '[]', 'visible', $5)
            RETURNING id
            "#,
        )
        .bind(&key_id)
        .bind(&token.id)
        .bind(binding_effect)
        .bind(selection_effect)
        .bind(created_at)
        .fetch_one(&pool)
        .await
        .expect("insert request log");

        sqlx::query(
            r#"
            INSERT INTO auth_token_logs (
                token_id,
                method,
                path,
                query,
                http_status,
                mcp_status,
                request_kind_key,
                request_kind_label,
                result_status,
                key_effect_code,
                binding_effect_code,
                selection_effect_code,
                api_key_id,
                request_log_id,
                created_at
            ) VALUES ($1, 'POST', '/api/tavily/search', 'q=compound', 200, 200, 'api:search', 'API | search', 'success', 'none', $2, $3, $4, $5, $6)
            "#,
        )
        .bind(&token.id)
        .bind(binding_effect)
        .bind(selection_effect)
        .bind(&key_id)
        .bind(request_log_id)
        .bind(created_at)
        .execute(&pool)
        .await
        .expect("insert token log");

        let compound_query =
            format!("binding_effect={binding_effect}&selection_effect={selection_effect}");

        let admin_list_resp = client
            .get(format!(
                "http://{}/api/logs/list?limit=5&{}",
                admin_addr, compound_query
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("compound admin list");
        assert_eq!(admin_list_resp.status(), reqwest::StatusCode::OK);
        let admin_list: serde_json::Value = admin_list_resp.json().await.expect("admin list json");
        assert_eq!(
            admin_list
                .pointer("/items/0/binding_effect_code")
                .and_then(|value| value.as_str()),
            Some(binding_effect)
        );
        assert_eq!(
            admin_list
                .pointer("/items/0/selection_effect_code")
                .and_then(|value| value.as_str()),
            Some(selection_effect)
        );

        let admin_catalog_resp = client
            .get(format!(
                "http://{}/api/logs/catalog?{}",
                admin_addr, compound_query
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("compound admin catalog");
        assert_eq!(admin_catalog_resp.status(), reqwest::StatusCode::OK);
        let admin_catalog: serde_json::Value =
            admin_catalog_resp.json().await.expect("admin catalog json");
        assert_eq!(
            admin_catalog
                .pointer("/facets/bindingEffects/0/value")
                .and_then(|value| value.as_str()),
            Some(binding_effect)
        );
        assert_eq!(
            admin_catalog
                .pointer("/facets/selectionEffects/0/value")
                .and_then(|value| value.as_str()),
            Some(selection_effect)
        );

        let key_list_resp = client
            .get(format!(
                "http://{}/api/keys/{}/logs/list?limit=5&since=0&{}",
                admin_addr, key_id, compound_query
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("compound key list");
        assert_eq!(key_list_resp.status(), reqwest::StatusCode::OK);
        let key_list: serde_json::Value = key_list_resp.json().await.expect("key list json");
        assert_eq!(
            key_list
                .pointer("/items/0/binding_effect_code")
                .and_then(|value| value.as_str()),
            Some(binding_effect)
        );

        let key_catalog_resp = client
            .get(format!(
                "http://{}/api/keys/{}/logs/catalog?since=0&{}",
                admin_addr, key_id, compound_query
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("compound key catalog");
        assert_eq!(key_catalog_resp.status(), reqwest::StatusCode::OK);

        let token_list_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/list?limit=5&since={}&until={}&{}",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until),
                compound_query
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("compound token list");
        assert_eq!(token_list_resp.status(), reqwest::StatusCode::OK);
        let token_list: serde_json::Value = token_list_resp.json().await.expect("token list json");
        assert_eq!(
            token_list
                .pointer("/items/0/binding_effect_code")
                .and_then(|value| value.as_str()),
            Some(binding_effect)
        );
        assert_eq!(
            token_list
                .pointer("/items/0/selection_effect_code")
                .and_then(|value| value.as_str()),
            Some(selection_effect)
        );

        let token_catalog_resp = client
            .get(format!(
                "http://{}/api/tokens/{}/logs/catalog?since={}&until={}&{}",
                admin_addr,
                token.id,
                urlencoding::encode(&token_since),
                urlencoding::encode(&token_until),
                compound_query
            ))
            .header(reqwest::header::COOKIE, admin_cookie)
            .send()
            .await
            .expect("compound token catalog");
        assert_eq!(token_catalog_resp.status(), reqwest::StatusCode::OK);

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn admin_and_key_log_details_return_scoped_bodies_while_list_pages_keep_null_payloads() {
        let db_path = temp_db_path("admin-key-log-details");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(
            vec!["tvly-admin-key-log-details".to_string()],
            DEFAULT_UPSTREAM,
            &db_str,
        )
        .await
        .expect("proxy created");

        let key_id = proxy
            .list_api_key_metrics()
            .await
            .expect("list api key metrics")
            .into_iter()
            .next()
            .expect("seeded key exists")
            .id;

        let pool = connect_test_pool(&db_str).await;
        let created_at = chrono::Utc::now().timestamp();
        let request_log_id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO request_logs (
                api_key_id,
                auth_token_id,
                method,
                path,
                query,
                status_code,
                tavily_status_code,
                error_message,
                result_status,
                request_kind_key,
                request_kind_label,
                request_kind_detail,
                business_credits,
                failure_kind,
                key_effect_code,
                key_effect_summary,
                request_body,
                response_body,
                forwarded_headers,
                dropped_headers,
                visibility,
                created_at
            ) VALUES ($1, 'tok-admin-key-detail', 'POST', '/api/tavily/search', NULL, 200, 200, NULL, 'success', 'api:search', 'API | search', NULL, 2, NULL, 'none', NULL, $2, $3, '["x-request-id"]', '["authorization"]', 'visible', $4)
            RETURNING id
            "#,
        )
        .bind(&key_id)
        .bind(br#"{"query":"incident review"}"#.to_vec())
        .bind(br#"{"answer":"stable"}"#.to_vec())
        .bind(created_at)
        .fetch_one(&pool)
        .await
        .expect("insert request log");

        let admin_password = "admin-key-log-details-password";
        let admin_addr = spawn_builtin_keys_admin_server(proxy, admin_password).await;
        let (client, admin_cookie) = login_builtin_admin_cookie(admin_addr, admin_password).await;

        let logs_resp = client
            .get(format!("http://{}/api/logs?page=1&per_page=20", admin_addr))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("fetch admin logs page");
        assert_eq!(logs_resp.status(), reqwest::StatusCode::OK);
        let logs_body: serde_json::Value = logs_resp.json().await.expect("admin logs json");
        let inserted_admin_log = logs_body
            .get("items")
            .and_then(|value| value.as_array())
            .and_then(|items| {
                items.iter().find(|item| {
                    item.get("id")
                        .and_then(|value| value.as_i64())
                        .is_some_and(|value| value == request_log_id)
                })
            })
            .expect("inserted admin log");
        assert!(
            inserted_admin_log
                .get("request_body")
                .is_some_and(|value| value.is_null())
        );
        assert!(
            inserted_admin_log
                .get("response_body")
                .is_some_and(|value| value.is_null())
        );

        let logs_with_bodies_resp = client
            .get(format!(
                "http://{}/api/logs?page=1&per_page=20&include_bodies=true",
                admin_addr
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("fetch admin logs page with bodies");
        assert_eq!(logs_with_bodies_resp.status(), reqwest::StatusCode::OK);
        let logs_with_bodies: serde_json::Value = logs_with_bodies_resp
            .json()
            .await
            .expect("admin logs with bodies json");
        let inserted_admin_log_with_bodies = logs_with_bodies
            .get("items")
            .and_then(|value| value.as_array())
            .and_then(|items| {
                items.iter().find(|item| {
                    item.get("id")
                        .and_then(|value| value.as_i64())
                        .is_some_and(|value| value == request_log_id)
                })
            })
            .expect("inserted admin log with bodies");
        assert_eq!(
            inserted_admin_log_with_bodies
                .get("request_body")
                .and_then(|value| value.as_str()),
            Some(r#"{"query":"incident review"}"#)
        );
        assert_eq!(
            inserted_admin_log_with_bodies
                .get("response_body")
                .and_then(|value| value.as_str()),
            Some(r#"{"answer":"stable"}"#)
        );

        let log_detail_resp = client
            .get(format!(
                "http://{}/api/logs/{}/details",
                admin_addr, request_log_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("fetch admin log detail");
        assert_eq!(log_detail_resp.status(), reqwest::StatusCode::OK);
        let log_detail_body: serde_json::Value =
            log_detail_resp.json().await.expect("admin log detail json");
        assert_eq!(
            log_detail_body
                .get("request_body")
                .and_then(|value| value.as_str()),
            Some(r#"{"query":"incident review"}"#)
        );
        assert_eq!(
            log_detail_body
                .get("response_body")
                .and_then(|value| value.as_str()),
            Some(r#"{"answer":"stable"}"#)
        );

        let key_logs_resp = client
            .get(format!(
                "http://{}/api/keys/{}/logs/page?page=1&per_page=20",
                admin_addr, key_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("fetch key logs page");
        assert_eq!(key_logs_resp.status(), reqwest::StatusCode::OK);
        let key_logs_body: serde_json::Value = key_logs_resp.json().await.expect("key logs json");
        let inserted_key_log = key_logs_body
            .get("items")
            .and_then(|value| value.as_array())
            .and_then(|items| {
                items.iter().find(|item| {
                    item.get("id")
                        .and_then(|value| value.as_i64())
                        .is_some_and(|value| value == request_log_id)
                })
            })
            .expect("inserted key log");
        assert!(
            inserted_key_log
                .get("request_body")
                .is_some_and(|value| value.is_null())
        );
        assert!(
            inserted_key_log
                .get("response_body")
                .is_some_and(|value| value.is_null())
        );

        let key_log_detail_resp = client
            .get(format!(
                "http://{}/api/keys/{}/logs/{}/details",
                admin_addr, key_id, request_log_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("fetch key log detail");
        assert_eq!(key_log_detail_resp.status(), reqwest::StatusCode::OK);
        let key_log_detail_body: serde_json::Value = key_log_detail_resp
            .json()
            .await
            .expect("key log detail json");
        assert_eq!(
            key_log_detail_body
                .get("request_body")
                .and_then(|value| value.as_str()),
            Some(r#"{"query":"incident review"}"#)
        );
        assert_eq!(
            key_log_detail_body
                .get("response_body")
                .and_then(|value| value.as_str()),
            Some(r#"{"answer":"stable"}"#)
        );

        let wrong_scope_resp = client
            .get(format!(
                "http://{}/api/keys/wrong-scope/logs/{}/details",
                admin_addr, request_log_id
            ))
            .header(reqwest::header::COOKIE, admin_cookie)
            .send()
            .await
            .expect("fetch wrong-scope key log detail");
        assert_eq!(wrong_scope_resp.status(), reqwest::StatusCode::NOT_FOUND);

        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn admin_logs_endpoint_uses_canonical_request_kind_for_filters_and_view_metadata() {
        let db_path = temp_db_path("admin-logs-canonical-request-kind");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(
            vec!["tvly-admin-logs-canonical-request-kind".to_string()],
            DEFAULT_UPSTREAM,
            &db_str,
        )
        .await
        .expect("proxy created");

        let key_id = proxy
            .list_api_key_metrics()
            .await
            .expect("list api key metrics")
            .into_iter()
            .next()
            .expect("seeded key exists")
            .id;

        let pool = connect_test_pool(&db_str).await;
        let now = chrono::Utc::now().timestamp();
        sqlx::query(
            r#"
            INSERT INTO request_logs (
                api_key_id,
                auth_token_id,
                method,
                path,
                query,
                status_code,
                tavily_status_code,
                error_message,
                result_status,
                failure_kind,
                key_effect_code,
                key_effect_summary,
                request_kind_key,
                request_kind_label,
                request_body,
                response_body,
                forwarded_headers,
                dropped_headers,
                created_at
            ) VALUES
                ($1, 'token-backfilled-billable', 'POST', '/mcp', NULL, 200, 200, NULL, 'success', NULL, 'none', NULL, 'mcp:search', 'MCP | search', decode('6E6F742D6A736F6E', 'hex'), decode('5B5D', 'hex'), '[]', '[]', $2),
                ($3, 'token-backfilled-neutral', 'POST', '/mcp', NULL, 200, 200, NULL, 'success', NULL, 'none', NULL, 'mcp:notifications/initialized', 'MCP | notifications/initialized', decode('6E6F742D6A736F6E', 'hex'), decode('5B5D', 'hex'), '[]', '[]', $4)
            "#,
        )
        .bind(&key_id)
        .bind(now - 1)
        .bind(&key_id)
        .bind(now)
        .execute(&pool)
        .await
        .expect("insert canonical request log rows");

        let admin_password = "admin-logs-canonical-password";
        let admin_addr = spawn_builtin_keys_admin_server(proxy, admin_password).await;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build client");

        let login_resp = client
            .post(format!("http://{}/api/admin/login", admin_addr))
            .json(&serde_json::json!({ "password": admin_password }))
            .send()
            .await
            .expect("admin login");
        assert_eq!(login_resp.status(), reqwest::StatusCode::OK);
        let admin_cookie = find_cookie_pair(login_resp.headers(), BUILTIN_ADMIN_COOKIE_NAME)
            .expect("admin session cookie");

        let success_resp = client
            .get(format!(
                "http://{}/api/logs?page=1&per_page=20&operational_class=success",
                admin_addr
            ))
            .header(reqwest::header::COOKIE, admin_cookie.clone())
            .send()
            .await
            .expect("success admin logs request");
        assert_eq!(success_resp.status(), reqwest::StatusCode::OK);
        let success_body: serde_json::Value =
            success_resp.json().await.expect("success admin logs json");
        let success_items = success_body
            .get("items")
            .and_then(|value| value.as_array())
            .expect("success admin log items");
        let billable_log = success_items
            .iter()
            .find(|item| {
                item.get("auth_token_id")
                    .and_then(|value| value.as_str())
                    .is_some_and(|value| value == "token-backfilled-billable")
            })
            .expect("billable canonical request log");
        assert_eq!(
            billable_log
                .get("operationalClass")
                .and_then(|value| value.as_str()),
            Some("success")
        );
        assert_eq!(
            billable_log
                .get("requestKindBillingGroup")
                .and_then(|value| value.as_str()),
            Some("billable")
        );
        assert!(
            success_items.iter().all(|item| {
                item.get("auth_token_id").and_then(|value| value.as_str())
                    != Some("token-backfilled-neutral")
            }),
            "neutral canonical rows must not leak into the success filter"
        );

        let neutral_resp = client
            .get(format!(
                "http://{}/api/logs?page=1&per_page=20&operational_class=neutral",
                admin_addr
            ))
            .header(reqwest::header::COOKIE, admin_cookie)
            .send()
            .await
            .expect("neutral admin logs request");
        assert_eq!(neutral_resp.status(), reqwest::StatusCode::OK);
        let neutral_body: serde_json::Value =
            neutral_resp.json().await.expect("neutral admin logs json");
        let neutral_items = neutral_body
            .get("items")
            .and_then(|value| value.as_array())
            .expect("neutral admin log items");
        let neutral_log = neutral_items
            .iter()
            .find(|item| {
                item.get("auth_token_id")
                    .and_then(|value| value.as_str())
                    .is_some_and(|value| value == "token-backfilled-neutral")
            })
            .expect("neutral canonical request log");
        assert_eq!(
            neutral_log
                .get("operationalClass")
                .and_then(|value| value.as_str()),
            Some("neutral")
        );
        assert_eq!(
            neutral_log
                .get("requestKindBillingGroup")
                .and_then(|value| value.as_str()),
            Some("non_billable")
        );
        assert!(
            neutral_items.iter().all(|item| {
                item.get("auth_token_id").and_then(|value| value.as_str())
                    != Some("token-backfilled-billable")
            }),
            "billable canonical rows must not leak into the neutral filter"
        );

        let _ = std::fs::remove_file(db_path);
    }

    
    #[tokio::test]
    async fn admin_dashboard_sse_snapshot_includes_overview_segments() {
        let db_path = temp_db_path("admin-dashboard-snapshot-overview");
        let db_str = db_path.to_string_lossy().to_string();
        let proxy = TavilyProxy::with_endpoint(
            vec!["tvly-admin-dashboard-overview".to_string()],
            DEFAULT_UPSTREAM,
            &db_str,
        )
        .await
        .expect("proxy created");
        let summary_windows = proxy.summary_windows().await.expect("summary windows");
        let pool = connect_test_pool(&db_str).await;
        sqlx::query(
            r#"
            INSERT INTO dashboard_request_rollup_buckets (
                bucket_start,
                bucket_secs,
                total_requests,
                success_count,
                error_count,
                quota_exhausted_count,
                valuable_success_count,
                valuable_failure_count,
                valuable_failure_429_count,
                other_success_count,
                other_failure_count,
                unknown_count,
                mcp_non_billable,
                mcp_billable,
                api_non_billable,
                api_billable,
                local_estimated_credits,
                updated_at
            ) VALUES ($1, 86400, $2, $3, $4, 0, $5, $6, 0, 0, 0, 0, 0, 0, 0, $7, 0, $8)
            "#,
        )
        .bind(summary_windows.previous_month_start)
        .bind(4_i64)
        .bind(3_i64)
        .bind(1_i64)
        .bind(3_i64)
        .bind(1_i64)
        .bind(4_i64)
        .bind(summary_windows.previous_month_start + 60)
        .execute(&pool)
        .await
        .expect("insert previous month dashboard rollup");

        let admin_password = "admin-dashboard-overview-password";
        let admin_addr = spawn_builtin_keys_admin_server(proxy, admin_password).await;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build client");

        let login_resp = client
            .post(format!("http://{}/api/admin/login", admin_addr))
            .json(&serde_json::json!({ "password": admin_password }))
            .send()
            .await
            .expect("admin login");
        assert_eq!(login_resp.status(), reqwest::StatusCode::OK);
        let admin_cookie = find_cookie_pair(login_resp.headers(), BUILTIN_ADMIN_COOKIE_NAME)
            .expect("admin session cookie");

        let mut events_resp = client
            .get(format!("http://{}/api/events", admin_addr))
            .header(reqwest::header::COOKIE, admin_cookie)
            .send()
            .await
            .expect("admin events request");
        assert_eq!(events_resp.status(), reqwest::StatusCode::OK);

        let snapshot_event = read_sse_event_until(
            &mut events_resp,
            |chunk| chunk.contains("event: snapshot"),
            "admin snapshot event",
        )
        .await;
        let snapshot_line = snapshot_event
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("snapshot data line");
        let snapshot_json: serde_json::Value =
            serde_json::from_str(snapshot_line).expect("snapshot payload json");

        assert!(
            snapshot_json.get("summary").is_some(),
            "summary should exist"
        );
        assert!(
            snapshot_json.get("summaryWindows").is_some(),
            "summaryWindows should exist"
        );
        assert!(
            snapshot_json.get("siteStatus").is_some(),
            "siteStatus should exist"
        );
        assert!(
            snapshot_json.get("forwardProxy").is_some(),
            "forwardProxy should exist"
        );
        assert!(snapshot_json.get("trend").is_some(), "trend should exist");
        assert!(
            snapshot_json.get("hourlyRequestWindow").is_some(),
            "hourly request window should exist"
        );
        assert!(
            snapshot_json.get("monthSeries").is_some(),
            "month series should exist"
        );
        assert_eq!(
            snapshot_json
                .pointer("/summaryWindows/month/new_keys")
                .and_then(|value| value.as_i64()),
            Some(1)
        );
        assert!(
            snapshot_json
                .pointer("/summaryWindows/today/upstream_exhausted_key_count")
                .and_then(|value| value.as_i64())
                .is_some(),
            "snapshot summary windows should expose upstream exhausted key counts"
        );
        assert!(
            snapshot_json
                .pointer("/summaryWindows/today/valuable_success_count")
                .and_then(|value| value.as_i64())
                .is_some(),
            "snapshot summary windows should expose valuable success counts"
        );
        assert!(
            snapshot_json
                .pointer("/summaryWindows/month/unknown_count")
                .and_then(|value| value.as_i64())
                .is_some(),
            "snapshot summary windows should expose unknown request counts"
        );
        assert!(
            snapshot_json
                .pointer("/summaryWindows/today/quota_charge/local_estimated_credits")
                .and_then(|value| value.as_i64())
                .is_some(),
            "snapshot summary windows should expose quota charge local estimates"
        );
        assert!(
            snapshot_json
                .pointer("/summaryWindows/month/quota_charge/upstream_actual_credits")
                .and_then(|value| value.as_i64())
                .is_some(),
            "snapshot summary windows should expose quota charge upstream actual values"
        );
        assert!(
            snapshot_json
                .pointer("/summaryWindows/today_start")
                .and_then(|value| value.as_i64())
                .is_some(),
            "snapshot summary windows should expose server window boundaries"
        );
        assert!(
            snapshot_json
                .pointer("/summaryWindows/previous_month_start")
                .and_then(|value| value.as_i64())
                .is_some(),
            "snapshot summary windows should expose previous month boundaries"
        );
        assert_eq!(
            snapshot_json
                .pointer("/siteStatus/totalProxyNodes")
                .and_then(|value| value.as_i64()),
            Some(1)
        );
        assert_eq!(
            snapshot_json
                .pointer("/forwardProxy/availableNodes")
                .and_then(|value| value.as_i64()),
            Some(1)
        );
        assert!(
            snapshot_json.get("exhaustedKeys").is_some(),
            "snapshot should expose exhausted keys"
        );
        assert!(
            snapshot_json.get("recentLogs").is_some(),
            "snapshot should expose recent logs"
        );
        assert!(
            snapshot_json.get("recentJobs").is_some(),
            "snapshot should expose recent jobs"
        );
        assert_eq!(
            snapshot_json
                .pointer("/trend/request")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(8)
        );
        assert_eq!(
            snapshot_json
                .pointer("/trend/error")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(8)
        );
        assert_eq!(
            snapshot_json
                .pointer("/hourlyRequestWindow/buckets")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(589)
        );
        assert!(
            snapshot_json
                .pointer("/monthSeries/current")
                .and_then(|value| value.as_array())
                .map(|items| !items.is_empty())
                .unwrap_or(false),
            "snapshot should expose current month series buckets"
        );
        assert!(
            snapshot_json
                .pointer("/monthSeries/comparison")
                .and_then(|value| value.as_array())
                .map(|items| !items.is_empty())
                .unwrap_or(false),
            "snapshot should expose previous month comparison buckets"
        );
        let exhausted_key_count = snapshot_json
            .get("exhaustedKeys")
            .and_then(|value| value.as_array())
            .map(Vec::len)
            .expect("exhausted keys array");
        let legacy_key_count = snapshot_json
            .get("keys")
            .and_then(|value| value.as_array())
            .map(Vec::len)
            .expect("legacy keys array");
        assert_eq!(
            exhausted_key_count, legacy_key_count,
            "legacy keys alias should mirror exhausted keys"
        );
        assert!(
            legacy_key_count <= 5,
            "snapshot should keep keys payload lightweight"
        );
        let recent_log_count = snapshot_json
            .get("recentLogs")
            .and_then(|value| value.as_array())
            .map(Vec::len)
            .expect("recent logs array");
        let legacy_log_count = snapshot_json
            .get("logs")
            .and_then(|value| value.as_array())
            .map(Vec::len)
            .expect("legacy logs array");
        assert_eq!(
            recent_log_count, legacy_log_count,
            "legacy logs alias should mirror recent logs"
        );
        assert!(
            legacy_log_count <= 5,
            "snapshot should keep logs payload lightweight"
        );
        let ping_event =
            read_sse_event_until(&mut events_resp, |chunk| chunk.contains("event: ping"), "admin ping event").await;
        assert!(
            !ping_event.contains("event: snapshot"),
            "idle dashboard SSE should not emit another full snapshot just because window end timestamps advanced"
        );

        drop(events_resp);
        let _ = std::fs::remove_file(db_path);
    }

    
    
    
    
    
    