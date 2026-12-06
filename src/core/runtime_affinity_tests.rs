use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

#[derive(Clone)]
struct AffinityMock {
    resolve_calls: Arc<AtomicUsize>,
    observe_calls: Arc<AtomicUsize>,
    delay: Duration,
}

async fn resolve(
    axum::extract::State(mock): axum::extract::State<AffinityMock>,
) -> axum::Json<serde_json::Value> {
    mock.resolve_calls.fetch_add(1, AtomicOrdering::SeqCst);
    tokio::time::sleep(mock.delay).await;
    axum::Json(serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": "r-1",
        "found": true,
        "key_id": "key-1",
        "binding_revision": 3,
        "expires_at": now_ts() + 600
    }))
}

async fn observe(
    axum::extract::State(mock): axum::extract::State<AffinityMock>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    mock.observe_calls.fetch_add(1, AtomicOrdering::SeqCst);
    (
        axum::http::StatusCode::ACCEPTED,
        axum::Json(serde_json::json!({
            "protocol_version": PROTOCOL_VERSION,
            "event_id": "e-1",
            "binding_revision": 4,
            "expires_at": null
        })),
    )
}

async fn affinity_control(delay: Duration) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let resolve_calls = Arc::new(AtomicUsize::new(0));
    let observe_calls = Arc::new(AtomicUsize::new(0));
    let mock = AffinityMock {
        resolve_calls: resolve_calls.clone(),
        observe_calls: observe_calls.clone(),
        delay,
    };
    let app = axum::Router::new()
        .route(
            "/internal/v1/affinity/resolve",
            axum::routing::post(resolve),
        )
        .route(
            "/internal/v1/affinity/observe",
            axum::routing::post(observe),
        )
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("mock affinity control");
    });
    (format!("http://{address}"), resolve_calls, observe_calls)
}

fn control_runtime(dir: &Path, base: &str) -> Arc<CoreRuntime> {
    let mut config = CoreRuntimeConfig::offline(dir.to_path_buf(), "instance-1");
    config.control_url = Some(base.to_string());
    config.control_token = Some("secret".to_string());
    CoreRuntime::open(config).expect("runtime")
}

#[tokio::test]
async fn resolve_hits_the_cache_before_control() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (base, resolve_calls, _observe_calls) = affinity_control(Duration::from_millis(0)).await;
    let runtime = control_runtime(dir.path(), &base);

    let first = runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok1"), None)
        .await
        .expect("resolved binding");
    assert_eq!(first.key_id.as_deref(), Some("key-1"));
    assert_eq!(first.binding_revision, Some(3));
    assert_eq!(resolve_calls.load(AtomicOrdering::SeqCst), 1);

    let second = runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok1"), None)
        .await
        .expect("cached binding");
    assert_eq!(second.key_id.as_deref(), Some("key-1"));
    assert_eq!(
        resolve_calls.load(AtomicOrdering::SeqCst),
        1,
        "a cache hit must not reach control"
    );
}

#[tokio::test]
async fn a_cached_binding_is_never_served_to_a_different_token() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (base, resolve_calls, _observe_calls) = affinity_control(Duration::from_millis(0)).await;
    let runtime = control_runtime(dir.path(), &base);

    let owner = runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok1"), None)
        .await
        .expect("owner resolves");
    assert_eq!(owner.key_id.as_deref(), Some("key-1"));

    let foreign = runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok2"), None)
        .await;
    assert!(
        foreign.is_none(),
        "another token must not reuse the binding"
    );
    assert_eq!(
        resolve_calls.load(AtomicOrdering::SeqCst),
        1,
        "the foreign lookup must not query control through the cached binding"
    );

    assert!(
        runtime
            .recover_mcp_session("s-1", Some("tok2"))
            .await
            .is_none(),
        "recovery must not re-attribute the session to a different token"
    );
    assert!(!runtime.knows_mcp_session("s-1"));

    let recovered = runtime
        .recover_mcp_session("s-1", Some("tok1"))
        .await
        .expect("the owner recovers the session");
    assert_eq!(recovered.auth_token_id.as_deref(), Some("tok1"));
}

#[tokio::test]
async fn a_slow_control_degrades_to_the_local_cache_without_panicking() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (base, resolve_calls, _observe_calls) = affinity_control(Duration::from_secs(5)).await;
    let runtime = control_runtime(dir.path(), &base);

    let started = Instant::now();
    let resolved = runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok1"), None)
        .await;
    assert!(resolved.is_none(), "a timeout is a miss, not a panic");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the request waits for the bounded lease timeout, not for control"
    );
    assert_eq!(resolve_calls.load(AtomicOrdering::SeqCst), 1);
}

#[tokio::test]
async fn a_new_affinity_epoch_drops_the_cached_bindings() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (base, resolve_calls, _observe_calls) = affinity_control(Duration::from_millis(0)).await;
    let runtime = control_runtime(dir.path(), &base);
    runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok1"), None)
        .await
        .expect("first resolve");
    assert_eq!(resolve_calls.load(AtomicOrdering::SeqCst), 1);

    runtime.apply_heartbeat_fields(DesiredState::Active, None, 0, runtime.affinity_epoch() + 1);
    assert_eq!(
        runtime.clear_affinity_cache(),
        0,
        "the epoch already cleared it"
    );

    runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok1"), None)
        .await
        .expect("second resolve");
    assert_eq!(
        resolve_calls.load(AtomicOrdering::SeqCst),
        2,
        "the advanced epoch forces a fresh resolve"
    );
}

#[tokio::test]
async fn invalidation_drops_only_the_named_binding_and_observe_reaches_control() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (base, resolve_calls, observe_calls) = affinity_control(Duration::from_millis(0)).await;
    let runtime = control_runtime(dir.path(), &base);
    runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok1"), None)
        .await
        .expect("resolve");

    runtime
        .send_affinity_observe(
            AffinityKind::McpSession,
            "s-1",
            "key-1",
            Some("req-1"),
            Some("tok1"),
            None,
        )
        .await
        .expect("observe");
    assert_eq!(observe_calls.load(AtomicOrdering::SeqCst), 1);

    let removed = runtime.invalidate_affinity(&[AffinityBinding {
        kind: AffinityKind::McpSession,
        subject_hash: "s-1".to_string(),
    }]);
    assert_eq!(removed, 1);
    runtime
        .resolve_affinity(AffinityKind::McpSession, "s-1", Some("tok1"), None)
        .await
        .expect("re-resolved");
    assert_eq!(resolve_calls.load(AtomicOrdering::SeqCst), 2);
}
