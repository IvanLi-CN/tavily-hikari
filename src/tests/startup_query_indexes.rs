//! Index contract for the startup probes and dashboard aggregates.
//!
//! `0013_dashboard_startup_indexes.sql` keeps the production-sized startup and dashboard scans
//! off the heap. The rollup rebuild probe reads `MIN(created_at)` from `core.auth_token_logs`,
//! the dashboard aggregates read `(metric_kind, bucket_kind, bucket_start)` windows of
//! `core.account_usage_rollup_buckets`, and the day-seal probe asks
//! `observability.request_logs` for `MAX(id)` inside a `visibility` + `created_at` window.
//!
//! `0020_request_log_and_cooling_indexes.sql` does the same for the two aggregates the hot read
//! paths re-run on every tick: the retained success window and the research drain wake.
//!
//! `0021_usage_materialization_probe_index.sql` does the same for the pending-projection
//! sweep: `control.core_usage_events` had no index leading on `received_at`, so the probe
//! read the whole retry window from the heap and hash anti-joined every materialization
//! marker. The index gives the range predicate an access path and the plan a tiebreaker for
//! its ORDER BY.
//!
//! `0022_usage_batch_materialized_count.sql` / `0023_usage_batch_materialized_backfill.sql`
//! move the pending-projection gauge off the inbox: the marker trigger keeps
//! `materialized_count` exact per batch, and the partial index holds only batches that still
//! owe projections, so an idle gauge answers from an empty index.
//!
//! The query results themselves are covered by their behavior tests. This module pins the index
//! shapes that keep them cheap, because a reordered or non-covering index still returns correct
//! rows while putting the heap fetch back on every matched row.

use super::*;

/// `(qualified index name, fragment the stored definition must keep)`.
///
/// `include (value)` is the part that turns both rollup aggregates into index-only scans; the
/// key order matches the predicates the two queries carry.
const EXPECTED_INDEXES: &[(&str, &str)] = &[
    ("core.idx_token_logs_created_at", "(created_at)"),
    (
        "core.idx_account_usage_rollup_metric_cover",
        "(metric_kind, bucket_kind, bucket_start desc, user_id) include (value)",
    ),
    (
        "observability.idx_request_logs_visibility_time",
        "(visibility, created_at desc, id desc) include (result_status)",
    ),
    (
        "observability.idx_request_logs_time",
        "(created_at desc, id desc)",
    ),
    (
        "core.idx_backoffs_cooling_cover",
        "(scope, cooldown_until, key_id)",
    ),
    (
        "control.core_usage_events_received_idx",
        "(received_at, event_id)",
    ),
];

/// The covering metric index makes this one redundant: same key columns in the same order plus
/// the included column. Keeping both would pay a fourth index write on every rollup flush upsert.
const SUPERSEDED_INDEX: &str = "core.idx_account_usage_rollup_metric_lookup";

/// `(qualified index name, fragment the stored definition must keep)` for indexes that only
/// serve one probe: the predicate and the range key must survive together, or the planner
/// falls back to scanning the full table.
const EXPECTED_PARTIAL_INDEXES: &[(&str, &str)] = &[(
    "control.core_usage_batches_pending_idx",
    "(received_at) where (materialized_count < event_count)",
)];

#[tokio::test]
async fn startup_query_indexes_exist_with_expected_shape() {
    let Some(pool) = open_pg_test_pool().await else {
        return;
    };

    for (name, fragment) in EXPECTED_INDEXES {
        let row: Option<(String, bool, bool, bool)> = sqlx::query_as(
            "SELECT pg_get_indexdef(indexrelid), indisvalid, indpred IS NULL, indisunique \
             FROM pg_index WHERE indexrelid = to_regclass($1)",
        )
        .bind(name)
        .fetch_optional(&pool)
        .await
        .expect("read index definition");
        let (definition, valid, full, unique) =
            row.unwrap_or_else(|| panic!("migrations must create {name}"));
        assert!(valid, "{name} must be a valid index, not a failed build");
        assert!(
            full,
            "{name} must be non-partial: its probe carries no matching predicate"
        );
        assert!(
            !unique,
            "{name} must not be unique; it is an access-path index"
        );
        assert!(
            definition.to_lowercase().contains(fragment),
            "{name} must keep the shape its query needs, found: {definition}"
        );
    }

    let superseded: Option<String> = sqlx::query_scalar(
        "SELECT pg_get_indexdef(indexrelid) FROM pg_index WHERE indexrelid = to_regclass($1)",
    )
    .bind(SUPERSEDED_INDEX)
    .fetch_optional(&pool)
    .await
    .expect("read superseded index");
    assert!(
        superseded.is_none(),
        "{SUPERSEDED_INDEX} must be dropped once the covering index exists"
    );

    for (name, fragment) in EXPECTED_PARTIAL_INDEXES {
        let row: Option<(String, bool, bool, bool)> = sqlx::query_as(
            "SELECT pg_get_indexdef(indexrelid), indisvalid, indpred IS NOT NULL, indisunique \
             FROM pg_index WHERE indexrelid = to_regclass($1)",
        )
        .bind(name)
        .fetch_optional(&pool)
        .await
        .expect("read partial index definition");
        let (definition, valid, partial, unique) =
            row.unwrap_or_else(|| panic!("migrations must create {name}"));
        assert!(valid, "{name} must be a valid index, not a failed build");
        assert!(
            partial,
            "{name} must be partial: it holds only the rows its probe selects"
        );
        assert!(
            !unique,
            "{name} must not be unique; several batches share a received_at second"
        );
        assert!(
            definition.to_lowercase().contains(fragment),
            "{name} must keep the predicate its query carries, found: {definition}"
        );
    }
}
