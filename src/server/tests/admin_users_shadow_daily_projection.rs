use tavily_hikari::UpstreamProjectIdMode;
use super::*;
use super::core_support_and_parsing::temp_db_path;
use super::upstream_support_and_manual_jobs::spawn_admin_users_server;


#[tokio::test]
async fn list_users_hides_shadow_projection_until_compare_ready() {
    let db_path = temp_db_path("admin-users-shadow-daily-not-ready");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_options(
        vec!["tvly-admin-users-shadow-not-ready".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
        tavily_hikari::TavilyProxyOptions::from_database_path(&db_str),
    )
    .await
    .expect("proxy created");
    let mut settings = proxy.get_system_settings().await.expect("load settings");
    settings.upstream_project_id_mode = UpstreamProjectIdMode::AccessToken;
    settings.upstream_precise_reconciliation_enabled = false;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("save compare-only settings without shadow readiness");

    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "admin-users-shadow-not-ready".to_string(),
            username: Some("shadow-not-ready".to_string()),
            name: Some("Shadow Not Ready".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(1),
            raw_payload_json: None,
        })
        .await
        .expect("upsert user");
    let token = proxy
        .ensure_user_token_binding(&user.user_id, Some("shadow-not-ready-token"))
        .await
        .expect("bind user token");
    proxy
        .charge_token_quota(&token.id, 9)
        .await
        .expect("charge user quota");

    let addr = spawn_admin_users_server(proxy, true).await;
    let response = Client::new()
        .get(format!("http://{addr}/api/users?page=1&per_page=20"))
        .send()
        .await
        .expect("list users request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("list users json");
    let items = body["items"].as_array().expect("items array");
    let user_item = items
        .iter()
        .find(|item| item["userId"].as_str() == Some(user.user_id.as_str()))
        .expect("user row");
    assert!(user_item["shadowDailyCreditsUsed"].is_null());
    assert!(user_item["shadowDailyAvailability"].is_null());

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}



#[tokio::test]
async fn list_users_hides_unsettled_shadow_projection_after_gates_turn_off() {
    let db_path = temp_db_path("admin-users-shadow-daily-unsettled-after-gates-off");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_options(
        vec!["tvly-admin-users-shadow-unsettled".to_string()],
        DEFAULT_UPSTREAM,
        &db_str,
        tavily_hikari::TavilyProxyOptions::from_database_path(&db_str),
    )
    .await
    .expect("proxy created");
    let mut settings = proxy.get_system_settings().await.expect("load settings");
    settings.upstream_project_id_mode = UpstreamProjectIdMode::AccessToken;
    settings.api_rebalance_enabled = true;
    settings.api_rebalance_percent = 100;
    settings.rebalance_mcp_enabled = true;
    settings.rebalance_mcp_session_percent = 100;
    settings.upstream_precise_reconciliation_enabled = false;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("save compare-only settings");

    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "admin-users-shadow-unsettled".to_string(),
            username: Some("shadow-unsettled".to_string()),
            name: Some("Shadow Unsettled".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(1),
            raw_payload_json: None,
        })
        .await
        .expect("upsert user");
    let token = proxy
        .ensure_user_token_binding(&user.user_id, Some("shadow-unsettled-token"))
        .await
        .expect("bind user token");
    proxy
        .charge_token_quota(&token.id, 9)
        .await
        .expect("charge user quota");
    proxy
        .record_upstream_reconciliation_usage(
            &token.id,
            "key-shadow-unsettled",
            &format!("account:{}", user.user_id),
            None,
        )
        .await
        .expect("record shadow usage")
        .expect("shadow period");

    settings.api_rebalance_enabled = false;
    settings.api_rebalance_percent = 0;
    proxy
        .set_system_settings(&settings)
        .await
        .expect("disable gate before settlement");

    let addr = spawn_admin_users_server(proxy, true).await;
    let response = Client::new()
        .get(format!("http://{addr}/api/users?page=1&per_page=20"))
        .send()
        .await
        .expect("list users request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("list users json");
    let items = body["items"].as_array().expect("items array");
    let user_item = items
        .iter()
        .find(|item| item["userId"].as_str() == Some(user.user_id.as_str()))
        .expect("user row");
    assert!(user_item["shadowDailyCreditsUsed"].is_null());
    assert!(user_item["shadowDailyAvailability"].is_null());

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
}



