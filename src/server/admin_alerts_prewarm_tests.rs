use super::{
    ADMIN_ALERTS_PREWARM_MIN_INTERVAL, AdminAlertsCanonicalToken, AdminAlertsReadCacheValue,
    AlertCatalog, DashboardOverviewCacheState, PaginatedAlertEvents, PaginatedAlertGroups,
    canonical_token_covers_live_fence, default_admin_alert_cache_key,
    publish_admin_alerts_canonical_into_cache,
};

fn empty_catalog() -> AlertCatalog {
    AlertCatalog {
        retention_days: 30,
        types: Vec::new(),
        request_kind_options: Vec::new(),
        users: Vec::new(),
        tokens: Vec::new(),
        keys: Vec::new(),
    }
}

fn empty_events() -> PaginatedAlertEvents {
    PaginatedAlertEvents {
        items: Vec::new(),
        total: 0,
        page: 1,
        per_page: 20,
    }
}

fn empty_groups() -> PaginatedAlertGroups {
    PaginatedAlertGroups {
        items: Vec::new(),
        total: 0,
        page: 1,
        per_page: 20,
    }
}

#[test]
fn admin_alerts_prewarm_coalesces_projection_updates_for_one_minute() {
    let mut cache = DashboardOverviewCacheState::default();
    let now = tokio::time::Instant::now();

    assert!(cache.try_start_admin_alerts_prewarm(now));
    assert!(
        !cache.try_start_admin_alerts_prewarm(now),
        "an in-flight prewarm must remain singleflight"
    );

    cache.finish_admin_alerts_prewarm();
    assert!(
        !cache.try_start_admin_alerts_prewarm(
            now + ADMIN_ALERTS_PREWARM_MIN_INTERVAL - std::time::Duration::from_secs(1)
        ),
        "a busy projection must not restart the full admin cache warmup every slice"
    );
    assert!(cache.try_start_admin_alerts_prewarm(
        now + ADMIN_ALERTS_PREWARM_MIN_INTERVAL + std::time::Duration::from_millis(1)
    ));
}

#[test]
fn admin_alerts_prewarm_backoff_is_bounded_and_recovers() {
    let mut cache = DashboardOverviewCacheState::default();
    let now = tokio::time::Instant::now();

    assert_eq!(cache.defer_admin_alerts_prewarm(now), std::time::Duration::from_secs(5));
    assert_eq!(cache.defer_admin_alerts_prewarm(now), std::time::Duration::from_secs(5));
    assert_eq!(cache.defer_admin_alerts_prewarm(now), std::time::Duration::from_secs(30));

    cache.finish_admin_alerts_prewarm();
    assert_eq!(cache.admin_alerts_prewarm_defers, 0);
}

#[test]
fn admin_alerts_prewarm_unchanged_fence_backs_off_to_the_slot_interval() {
    let mut cache = DashboardOverviewCacheState::default();
    let now = tokio::time::Instant::now();

    for expected_secs in [5, 10, 20, 40, 60, 60] {
        assert_eq!(
            cache.defer_admin_alerts_prewarm_unchanged_fence(now),
            std::time::Duration::from_secs(expected_secs)
        );
    }
    assert_eq!(
        cache.admin_alerts_prewarm_not_before,
        Some(now + std::time::Duration::from_secs(60)),
        "an idle projection must poll the source fence at most once per slot interval"
    );

    cache.record_admin_alerts_prewarm_build_progress();
    assert_eq!(
        cache.defer_admin_alerts_prewarm_unchanged_fence(now),
        std::time::Duration::from_secs(5),
        "a slot that advanced a build restores the fast probe"
    );
}

#[test]
fn initial_admin_alerts_prewarm_defer_keeps_the_worker_retryable() {
    let mut cache = DashboardOverviewCacheState::default();
    let now = tokio::time::Instant::now();

    assert!(cache.try_start_admin_alerts_prewarm(now));
    assert_eq!(
        cache.defer_admin_alerts_prewarm(now),
        std::time::Duration::from_secs(5)
    );
    assert!(cache.admin_alerts_prewarm_in_flight);
    assert_eq!(cache.admin_alerts_prewarm_defers, 1);
    assert!(
        !cache.try_start_admin_alerts_prewarm(now + std::time::Duration::from_secs(5)),
        "the original worker owns the first retry instead of losing its staged attempt"
    );
}

#[test]
fn admin_alerts_prewarm_gets_a_liveness_slot_after_two_minutes_without_progress() {
    let mut cache = DashboardOverviewCacheState::default();
    let now = tokio::time::Instant::now();

    assert!(cache.try_start_admin_alerts_prewarm(now));
    assert!(!cache.admin_alerts_prewarm_liveness_due(
        now + std::time::Duration::from_secs(119)
    ));
    assert!(cache.admin_alerts_prewarm_liveness_due(
        now + std::time::Duration::from_secs(120)
    ));

    cache.record_admin_alerts_prewarm_slice(now + std::time::Duration::from_secs(120));
    assert!(cache.admin_alerts_prewarm_liveness_due(
        now + std::time::Duration::from_secs(121)
    ));
    assert!(cache.admin_alerts_prewarm_liveness_due(
        now + std::time::Duration::from_secs(240)
    ));
}

#[test]
fn completed_admin_alerts_prewarm_keeps_publish_time_as_liveness_anchor() {
    let mut cache = DashboardOverviewCacheState::default();
    let started_at = tokio::time::Instant::now();
    let owner = cache
        .start_admin_alerts_prewarm(started_at)
        .expect("prewarm owner");
    let published_at = started_at + std::time::Duration::from_secs(7);

    cache.publish_admin_alerts_prewarm_owner(owner, published_at);

    assert_eq!(
        cache.admin_alerts_prewarm_last_progress_at,
        Some(published_at),
        "a complete canonical publish is the liveness anchor"
    );
    assert!(
        !cache.admin_alerts_prewarm_liveness_due(
            published_at + std::time::Duration::from_secs(119)
        ),
        "the next liveness slot waits 120s from the complete publish"
    );
    assert!(cache.admin_alerts_prewarm_liveness_due(
        published_at + std::time::Duration::from_secs(120)
    ));

    cache.admin_alerts_prewarm_not_before = None;
    let failed_owner = cache
        .start_admin_alerts_prewarm(tokio::time::Instant::now())
        .expect("retry owner after a completed publish");
    cache.finish_admin_alerts_prewarm_owner(failed_owner);
    assert_eq!(
        cache.admin_alerts_prewarm_last_progress_at,
        Some(published_at),
        "a failed retry must not erase the last complete publish anchor"
    );
}

#[tokio::test]
async fn cancelled_admin_alerts_flight_releases_its_owner() {
    let cache = std::sync::Arc::new(tokio::sync::Mutex::new(
        DashboardOverviewCacheState::default(),
    ));
    let owner = cache
        .lock()
        .await
        .start_admin_alerts_prewarm(tokio::time::Instant::now())
        .expect("flight owner");
    let task_cache = cache.clone();
    let guard = super::AdminAlertsFlightGuard::new(
        task_cache,
        super::AdminAlertsFlightKind::Prewarm,
        owner,
        None,
    );
    let task = tokio::spawn(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    task.abort();
    let _ = task.await;
    assert!(!cache.lock().await.admin_alerts_prewarm_in_flight);
}

fn canonical_token(
    generation: u64,
    build_generation: i64,
    source_fence: (i64, i64),
) -> AdminAlertsCanonicalToken {
    AdminAlertsCanonicalToken {
        generation,
        build_generation,
        source_fence,
        live_fence: source_fence,
    }
}

fn canonical_token_with_live_fence(
    generation: u64,
    build_generation: i64,
    source_fence: (i64, i64),
    live_fence: (i64, i64),
) -> AdminAlertsCanonicalToken {
    AdminAlertsCanonicalToken {
        generation,
        build_generation,
        source_fence,
        live_fence,
    }
}

fn publish_canonical_triple(
    cache: &mut DashboardOverviewCacheState,
    token: AdminAlertsCanonicalToken,
    observed_at: i64,
) {
    publish_admin_alerts_canonical_into_cache(
        cache,
        token,
        observed_at,
        tokio::time::Instant::now(),
        empty_catalog(),
        empty_events(),
        empty_groups(),
    );
}

#[test]
fn canonical_publish_accepts_a_durably_fenced_snapshot_after_projection_advance() {
    // The build captured generation 1, then one projection slice advanced the live
    // counter to 2 before the publish. The durable snapshot is still consistent, so
    // the publish must go through instead of deferring forever under steady traffic.
    let mut cache = DashboardOverviewCacheState {
        alert_projection_generation: 2,
        ..Default::default()
    };

    let token = canonical_token_with_live_fence(1, 1, (7, 9), (7, 10));
    publish_canonical_triple(&mut cache, token, 123);

    assert_eq!(cache.admin_alerts.entries.len(), 3);
    assert!(
        cache
            .admin_alerts
            .entries
            .iter()
            .all(|entry| entry.generation == 1 && entry.canonical),
        "the published triple keeps the generation captured by the build"
    );
    assert!(
        cache
            .admin_alerts
            .entries
            .iter()
            .all(|entry| entry.generation != cache.alert_projection_generation),
        "a snapshot older than the live generation is served as stale, not discarded"
    );
    assert!(
        !canonical_token_covers_live_fence(Some(&token)),
        "a build that finished behind the live fence must be served as stale"
    );
}

#[test]
fn canonical_token_only_covers_a_matching_live_fence() {
    let fresh = canonical_token(1, 1, (7, 9));
    assert!(canonical_token_covers_live_fence(Some(&fresh)));
    assert!(canonical_token_covers_live_fence(None));

    let stale = canonical_token_with_live_fence(1, 1, (7, 9), (7, 10));
    assert!(!canonical_token_covers_live_fence(Some(&stale)));
}

#[test]
fn canonical_publish_writes_one_generation_consistent_triple() {
    let mut cache = DashboardOverviewCacheState {
        alert_projection_generation: 4,
        ..Default::default()
    };
    let token = canonical_token(3, 2, (11, 13));

    publish_canonical_triple(&mut cache, token, 200);

    assert_eq!(cache.admin_alerts.entries.len(), 3);
    assert!(
        cache
            .admin_alerts
            .entries
            .iter()
            .all(|entry| entry.generation == 3
                && entry.canonical
                && entry.canonical_token == Some(token)
                && entry.observed_at == 200),
        "Catalog, Events, and Groups must share one captured generation and fence"
    );
    let keys: Vec<&str> = cache
        .admin_alerts
        .entries
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    let events_key = default_admin_alert_cache_key("events");
    let groups_key = default_admin_alert_cache_key("groups");
    assert!(keys.contains(&"catalog"));
    assert!(keys.contains(&events_key.as_str()));
    assert!(keys.contains(&groups_key.as_str()));
    assert!(cache
        .admin_alerts
        .entries
        .iter()
        .any(|entry| matches!(&entry.value, AdminAlertsReadCacheValue::Groups(_))));
}

#[test]
fn the_next_warm_replaces_the_durably_fenced_triple() {
    let mut cache = DashboardOverviewCacheState {
        alert_projection_generation: 2,
        ..Default::default()
    };
    publish_canonical_triple(&mut cache, canonical_token(1, 1, (3, 4)), 100);

    let replacement = canonical_token(2, 2, (8, 9));
    publish_canonical_triple(&mut cache, replacement, 200);

    assert_eq!(
        cache.admin_alerts.entries.len(),
        3,
        "the replacement must overwrite the three canonical keys instead of appending"
    );
    assert!(
        cache
            .admin_alerts
            .entries
            .iter()
            .all(|entry| entry.generation == 2
                && entry.canonical_token == Some(replacement)
                && entry.observed_at == 200),
        "the next warm publishes a newer captured generation and fence"
    );
}
