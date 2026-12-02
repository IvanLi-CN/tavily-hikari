use std::process::Command;

use chrono::{Days, Local, TimeZone};
use serde_json::Value;
use sqlx::Connection;
use tavily_hikari::DEFAULT_UPSTREAM;

#[path = "common/support_binaries.rs"]
mod support_binaries;

/// The one-shot recovery must refuse a database another process owns.
///
/// PostgreSQL has no sidecar lock file, so ownership is a session advisory lock:
/// this test plays the running service and holds it while the CLI starts.
#[tokio::test]
async fn recovery_cli_reports_deferred_json_and_nonzero_status_when_service_is_active() {
    let base = std::env::var("TAVILY_TEST_PG_URL")
        .expect("TAVILY_TEST_PG_URL must name the test database");
    let database_url = tavily_hikari::with_test_search_path(
        &tavily_hikari::test_database_url_with_isolation(&base),
    );
    tavily_hikari::ensure_test_database(&database_url).await;

    let proxy = tavily_hikari::TavilyProxy::with_endpoint(
        Vec::<String>::new(),
        DEFAULT_UPSTREAM,
        &database_url,
    )
    .await
    .expect("create active service");
    let target_day = proxy.backend_time().local_now().date_naive() - Days::new(1);
    let target_day_start = Local
        .from_local_datetime(&target_day.and_hms_opt(0, 0, 0).expect("local midnight"))
        .single()
        .expect("unambiguous local midnight")
        .timestamp();
    drop(proxy);

    let mut owner = sqlx::PgConnection::connect(&database_url)
        .await
        .expect("open ownership connection");
    let acquired: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtext('tavily_hikari.request_statistics_recovery'))",
    )
    .fetch_one(&mut owner)
    .await
    .expect("take the recovery ownership lock");

    let output = Command::new(support_binaries::resolve_support_binary(
        "REQUEST_STATISTICS_RECOVERY_TEST_BIN",
        env!("CARGO_BIN_EXE_request_statistics_recovery_once"),
    ))
    .args([
        "--database-url",
        &database_url,
        "--target-day-start",
        &target_day_start.to_string(),
        "--max-runtime-secs",
        "1",
        "--json",
    ])
    .output()
    .expect("run recovery CLI");
    assert!(
        !output.status.success(),
        "a deferred recovery must fail the CLI"
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("parse recovery JSON");
    assert_eq!(report["outcome"], "deferred", "report={report}");
    assert!(
        report["error"]
            .as_str()
            .expect("deferred CLI error")
            .contains("exclusive database ownership"),
        "report={report}"
    );
    let _ = acquired;
    drop(owner);
}
