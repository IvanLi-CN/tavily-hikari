use super::*;

async fn offline_core_runtime() -> (Arc<crate::core::CoreRuntime>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("create core state dir");
    let config =
        crate::core::CoreRuntimeConfig::offline(dir.path().to_path_buf(), "core-shell-test");
    let runtime = crate::core::CoreRuntime::open(config).expect("open offline core runtime");
    (runtime, dir)
}

#[tokio::test]
async fn core_shell_assembles_without_a_key_store() {
    let (runtime, _dir) = offline_core_runtime().await;
    let proxy = TavilyProxy::for_core(
        "https://api.tavily.com",
        TavilyProxyOptions::from_database_path("unused.db"),
        runtime.clone(),
    )
    .await
    .expect("assemble the core shell");

    assert!(proxy.store().is_err(), "core shell must not attach a store");
    assert!(
        proxy.core_runtime().is_some(),
        "core shell keeps the attached runtime"
    );
    assert!(
        matches!(proxy.store(), Err(ProxyError::StoreUnavailable)),
        "detached slot must report the typed error"
    );
}

#[tokio::test]
async fn control_only_reads_report_store_unavailable_without_a_store() {
    let (runtime, _dir) = offline_core_runtime().await;
    let proxy = TavilyProxy::for_core(
        "https://api.tavily.com",
        TavilyProxyOptions::from_database_path("unused.db"),
        runtime,
    )
    .await
    .expect("assemble the core shell");

    let settings = proxy.get_system_settings().await;
    assert!(
        matches!(settings, Err(ProxyError::StoreUnavailable)),
        "settings read must not panic without a store: {settings:?}"
    );
    let verdict = proxy.peek_token_business_calls_1h_limit("token").await;
    assert!(
        matches!(verdict, Err(ProxyError::StoreUnavailable)),
        "control-only quota read must report StoreUnavailable: {verdict:?}"
    );
}
