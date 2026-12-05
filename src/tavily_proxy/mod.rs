use crate::analysis::*;

mod user_business_calls_memory;
include!("maintenance_runtime.rs");
use crate::backend_time::BackendTime;
use crate::models::*;
use crate::store::*;
use crate::*;
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering},
};

#[derive(Clone, Debug)]
struct TokenQuota {
    store: Option<Arc<KeyStore>>,
    cleanup: Arc<Mutex<CleanupState>>,
    hourly_limit: i64,
    daily_limit: i64,
    monthly_limit: i64,
    backend_time: BackendTime,
}

/// Lightweight per-token hourly request limiter that counts *all* authenticated
/// requests, regardless of MCP method or HTTP endpoint.
#[derive(Clone, Debug)]
struct TokenRequestLimit {
    store: Option<Arc<KeyStore>>,
    backend: RequestRateLimitBackend,
    request_limit: Arc<AtomicI64>,
    window_minutes: i64,
    window_secs: i64,
    backend_time: BackendTime,
}

#[derive(Clone, Debug)]
struct UserBusinessCalls1hWindow {
    store: Option<Arc<KeyStore>>,
    backend: UserBusinessCalls1hBackend,
    window_minutes: i64,
    rolling_window_secs: i64,
    retention_secs: i64,
    backend_time: BackendTime,
}

#[derive(Clone, Debug)]
enum RequestRateLimitBackend {
    Memory(Arc<MemoryRequestRateLimitBackend>),
}

#[derive(Clone, Debug)]
enum UserBusinessCalls1hBackend {
    Memory(Arc<MemoryUserBusinessCalls1hBackend>),
}

#[derive(Clone, Debug, Default)]
struct MemoryRequestRateLimitBackend {
    state: Arc<Mutex<MemoryRequestRateLimitState>>,
}

#[derive(Clone, Debug, Default)]
struct MemoryUserBusinessCalls1hBackend {
    state: Arc<Mutex<MemoryUserBusinessCalls1hState>>,
    backfill: Arc<Mutex<Option<MemoryUserBusinessCalls1hBackfill>>>,
}

#[derive(Clone, Debug, Default)]
struct MemoryRequestRateLimitState {
    entries: HashMap<String, VecDeque<i64>>,
    next_gc_at: i64,
}

#[derive(Clone, Debug, Default)]
struct MemoryUserBusinessCalls1hState {
    entries: HashMap<String, VecDeque<UserBusinessCallEvent>>,
    buckets: HashMap<String, BTreeMap<i64, UserBusinessCallCounts>>,
    backfill_live_buckets: Option<HashMap<String, BTreeMap<i64, UserBusinessCallCounts>>>,
    reservations: HashMap<String, VecDeque<UserBusinessCallReservationEntry>>,
    next_gc_at: i64,
    next_reservation_id: u64,
}

#[derive(Clone, Debug)]
struct MemoryUserBusinessCalls1hBackfill {
    state: MemoryUserBusinessCalls1hState,
    upper_bound_request_log_id: i64,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ServerPressureBucketKey {
    bucket_kind: &'static str,
    bucket_start: i64,
    bucket_secs: i64,
}

#[derive(Clone, Copy, Debug, Default)]
struct ServerPressureBucketCounts {
    source_success_count: i64,
    source_failure_count: i64,
    unsourced_success_count: i64,
    unsourced_failure_count: i64,
}

impl ServerPressureBucketCounts {
    fn record(&mut self, success: i64, failure: i64, source_backed: bool) {
        if source_backed {
            self.source_success_count = self.source_success_count.saturating_add(success);
            self.source_failure_count = self.source_failure_count.saturating_add(failure);
        } else {
            self.unsourced_success_count = self.unsourced_success_count.saturating_add(success);
            self.unsourced_failure_count = self.unsourced_failure_count.saturating_add(failure);
        }
    }

    fn merge(&mut self, other: Self) {
        self.source_success_count = self
            .source_success_count
            .saturating_add(other.source_success_count);
        self.source_failure_count = self
            .source_failure_count
            .saturating_add(other.source_failure_count);
        self.unsourced_success_count = self
            .unsourced_success_count
            .saturating_add(other.unsourced_success_count);
        self.unsourced_failure_count = self
            .unsourced_failure_count
            .saturating_add(other.unsourced_failure_count);
    }

    fn success_count(self) -> i64 {
        self.source_success_count
            .saturating_add(self.unsourced_success_count)
    }

    fn failure_count(self) -> i64 {
        self.source_failure_count
            .saturating_add(self.unsourced_failure_count)
    }

    fn has_unsourced(self) -> bool {
        self.unsourced_success_count > 0 || self.unsourced_failure_count > 0
    }

    fn discard_source_backed(&mut self) {
        self.source_success_count = 0;
        self.source_failure_count = 0;
    }

    fn is_empty(self) -> bool {
        self.success_count() == 0 && self.failure_count() == 0
    }
}

#[derive(Debug, Default)]
struct ObservabilityDeferredWriter {
    pressure_deltas: BTreeMap<ServerPressureBucketKey, ServerPressureBucketCounts>,
    flush_running: bool,
    prefer_rebalance_audit: bool,
    #[cfg(test)]
    flush_completed: std::sync::Arc<tokio::sync::Notify>,
    #[cfg(test)]
    worker_starts: usize,
    pressure_stale: bool,
    pressure_stale_since: Option<i64>,
    pressure_unrecoverable_overflow: bool,
    pressure_rebuild_requested: bool,
    last_pressure_rebuild_started_at: Option<i64>,
    consecutive_defers: u8,
    rebalance_audits: VecDeque<RebalanceAuditEntry>,
    rebalance_audit_payload_bytes: usize,
    rebalance_audit_stale: bool,
}

enum ObservabilityDeferredBatch {
    Pressure(Vec<(ServerPressureBucketKey, ServerPressureBucketCounts)>),
    RebalanceAudit(Vec<RebalanceAuditEntry>),
}

impl ObservabilityDeferredWriter {
    fn take_next_batch(&mut self) -> Option<ObservabilityDeferredBatch> {
        let take_audit = self.prefer_rebalance_audit && !self.rebalance_audits.is_empty()
            || self.pressure_deltas.is_empty() && !self.rebalance_audits.is_empty();
        if take_audit {
            let mut batch = Vec::new();
            while batch.len() < 10 {
                let Some(entry) = self.rebalance_audits.pop_front() else {
                    break;
                };
                self.rebalance_audit_payload_bytes = self
                    .rebalance_audit_payload_bytes
                    .saturating_sub(entry.payload_len());
                batch.push(entry);
            }
            self.prefer_rebalance_audit = false;
            return (!batch.is_empty())
                .then_some(ObservabilityDeferredBatch::RebalanceAudit(batch));
        }

        let keys: Vec<_> = self.pressure_deltas.keys().take(25).cloned().collect();
        if keys.is_empty() {
            // Clearing this flag while still holding the queue lock makes the
            // idle transition linearizable with the next enqueue. A new
            // producer either becomes this worker's next batch or sees false
            // and schedules the only replacement worker.
            self.flush_running = false;
            #[cfg(test)]
            // Tests obtain the notification handle before producing work, but
            // the waiter future is not registered until it is polled. Keep
            // one completion permit so a fast healthy flush is observable
            // instead of appearing to time out solely due to that race.
            self.flush_completed.notify_one();
            return None;
        }
        let batch = keys
            .into_iter()
            .filter_map(|key| {
                self.pressure_deltas
                    .remove(&key)
                    .map(|counts| (key, counts))
            })
            .collect::<Vec<_>>();
        self.prefer_rebalance_audit = true;
        Some(ObservabilityDeferredBatch::Pressure(batch))
    }
}

#[cfg(test)]
mod observability_deferred_writer_tests {
    use super::{ObservabilityDeferredWriter, ServerPressureBucketCounts, ServerPressureBucketKey};

    #[test]
    fn idle_transition_releases_the_worker_flag_before_the_next_enqueue() {
        let mut writer = ObservabilityDeferredWriter {
            flush_running: true,
            ..Default::default()
        };

        assert!(writer.take_next_batch().is_none());
        assert!(
            !writer.flush_running,
            "the empty dequeue must release ownership while the queue lock is still held"
        );

        writer.pressure_deltas.insert(
            ServerPressureBucketKey {
                bucket_kind: "five_minute",
                bucket_start: 0,
                bucket_secs: 300,
            },
            ServerPressureBucketCounts::default(),
        );
        assert!(
            !writer.flush_running,
            "a producer arriving after the atomic idle transition can schedule a replacement"
        );
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RequestRateSubject {
    key: String,
    scope: RequestRateScope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UserBusinessCallEvent {
    request_log_id: Option<i64>,
    created_at: i64,
    outcome: UserBusinessCallOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserBusinessCallEventBridgeReceipt {
    Applied {
        request_log_id: Option<i64>,
        created_at: i64,
        outcome: UserBusinessCallOutcome,
    },
    Skipped {
        request_log_id: Option<i64>,
        reason: UserBusinessCallEventSkipReason,
    },
    /// The dedicated core role appended the terminal attempt to its usage spool.
    CoreSpooled { request_log_id: Option<i64> },
}

#[derive(Debug)]
struct UserBusinessCallBridgeDiagnostics {
    window_started_at: Instant,
    applied: u64,
    missing_user_id: u64,
    not_business_quota: u64,
    missing_upstream_operation: u64,
    quota_exhausted: u64,
}

impl UserBusinessCallBridgeDiagnostics {
    fn new(window_started_at: Instant) -> Self {
        Self {
            window_started_at,
            applied: 0,
            missing_user_id: 0,
            not_business_quota: 0,
            missing_upstream_operation: 0,
            quota_exhausted: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserBusinessCallReservation {
    user_id: String,
    reservation_id: u64,
    created_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UserBusinessCallReserveRequest {
    now_ts: i64,
    limit: i64,
    window_minutes: i64,
    rolling_window_secs: i64,
    retention_secs: i64,
    reservation_ttl_secs: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UserBusinessCallReservationEntry {
    reservation_id: u64,
    created_at: i64,
    expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ServerPressureBufferedEvent {
    generation: u64,
    request_log_id: Option<i64>,
    created_at: i64,
    result_status: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserBusinessCallOutcome {
    Success,
    Failure,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct UserBusinessCallCounts {
    success_count: i64,
    failure_count: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct UserBusinessCallEnforcementCounts {
    completed: UserBusinessCallCounts,
    reservation_count: i64,
}

#[derive(Clone, Debug)]
pub enum BusinessCalls1hReservationOutcome {
    NotApplicable,
    Reserved(UserBusinessCallReservation),
    Denied(BusinessCalls1hLimitVerdict),
}

#[derive(Clone, Debug)]
struct UserBusinessCalls1hBackfillRow {
    request_log_id: Option<i64>,
    user_id: String,
    created_at: i64,
    outcome: UserBusinessCallOutcome,
}

#[derive(Clone, Debug)]
struct CurrentUserBusinessCalls1hRow {
    user_id: String,
    counts: UserBusinessCallCounts,
}

#[derive(Clone, Debug, Default)]
struct UserBusinessCallSeriesData {
    raw_events: Vec<UserBusinessCallEvent>,
    buckets: BTreeMap<i64, UserBusinessCallCounts>,
}

impl RequestRateSubject {
    fn user(user_id: &str) -> Self {
        Self {
            key: format!("user:{user_id}"),
            scope: RequestRateScope::User,
        }
    }

    fn token(token_id: &str) -> Self {
        Self {
            key: format!("token:{token_id}"),
            scope: RequestRateScope::Token,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct CachedForwardProxyAffinityRecord {
    record: forward_proxy::ForwardProxyAffinityRecord,
    has_persisted_row: bool,
}

#[derive(Clone, Debug)]
struct LoadedProxyAffinityState {
    record: forward_proxy::ForwardProxyAffinityRecord,
    registration_ip: Option<String>,
    registration_region: Option<String>,
    has_explicit_empty_marker: bool,
}

#[derive(Clone, Debug)]
struct CachedSummaryWindows {
    generated_at: Instant,
    value: SummaryWindows,
}

#[derive(Clone, Debug)]
struct CachedDashboardQuotaChargeSnapshot {
    token: [i64; 5],
    model: DashboardQuotaChargeReadModel,
}

#[derive(Clone, Debug)]
struct CachedDashboardHourlyRequestWindow {
    generated_at: Instant,
    value: DashboardHourlyRequestWindow,
}

#[derive(Clone, Debug)]
struct CachedUserRankingsSnapshot {
    generated_at: Instant,
    request_stats_version: u64,
    value: UserRankingsSnapshot,
}

#[derive(Clone, Debug)]
struct CachedAnalysisPressureSnapshot {
    generated_at: Instant,
    value: AnalysisPressureSnapshot,
}

#[derive(Clone, Debug)]
struct SummaryWindowsCacheState {
    cached: Option<CachedSummaryWindows>,
    loading: bool,
    notify: Arc<tokio::sync::Notify>,
}

impl Default for SummaryWindowsCacheState {
    fn default() -> Self {
        Self {
            cached: None,
            loading: false,
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

#[derive(Clone, Debug)]
struct DashboardQuotaChargeCacheState {
    cached: Option<CachedDashboardQuotaChargeSnapshot>,
    loading: bool,
    notify: Arc<tokio::sync::Notify>,
}

impl Default for DashboardQuotaChargeCacheState {
    fn default() -> Self {
        Self {
            cached: None,
            loading: false,
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

#[derive(Clone, Debug)]
struct DashboardHourlyRequestWindowCacheState {
    cached: Option<CachedDashboardHourlyRequestWindow>,
    loading: bool,
    notify: Arc<tokio::sync::Notify>,
}

#[derive(Clone, Debug)]
struct UserRankingsCacheState {
    cached: Option<CachedUserRankingsSnapshot>,
    loading: bool,
    notify: Arc<tokio::sync::Notify>,
}

#[derive(Clone, Debug)]
struct AnalysisPressureCacheState {
    cached: Option<CachedAnalysisPressureSnapshot>,
    loading: bool,
    notify: Arc<tokio::sync::Notify>,
}

type SharedTokenBillingLockMap = Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>;

fn shared_token_billing_locks() -> SharedTokenBillingLockMap {
    static LOCKS: OnceLock<SharedTokenBillingLockMap> = OnceLock::new();
    LOCKS
        .get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
        .clone()
}

impl Default for DashboardHourlyRequestWindowCacheState {
    fn default() -> Self {
        Self {
            cached: None,
            loading: false,
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl Default for UserRankingsCacheState {
    fn default() -> Self {
        Self {
            cached: None,
            loading: false,
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl Default for AnalysisPressureCacheState {
    fn default() -> Self {
        Self {
            cached: None,
            loading: false,
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

struct SummaryWindowsLoadGuard {
    state: Arc<Mutex<SummaryWindowsCacheState>>,
    armed: bool,
}

impl SummaryWindowsLoadGuard {
    fn new(state: Arc<Mutex<SummaryWindowsCacheState>>) -> Self {
        Self { state, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SummaryWindowsLoadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let state = self.state.clone();
        tokio::spawn(async move {
            let mut cache = state.lock().await;
            if cache.loading {
                cache.loading = false;
                cache.notify.notify_waiters();
            }
        });
    }
}

struct DashboardQuotaChargeLoadGuard {
    state: Arc<Mutex<DashboardQuotaChargeCacheState>>,
    armed: bool,
}

impl DashboardQuotaChargeLoadGuard {
    fn new(state: Arc<Mutex<DashboardQuotaChargeCacheState>>) -> Self {
        Self { state, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DashboardQuotaChargeLoadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let state = self.state.clone();
        tokio::spawn(async move {
            let mut cache = state.lock().await;
            if cache.loading {
                cache.loading = false;
                cache.notify.notify_waiters();
            }
        });
    }
}

struct DashboardHourlyRequestWindowLoadGuard {
    state: Arc<Mutex<DashboardHourlyRequestWindowCacheState>>,
    armed: bool,
}

impl DashboardHourlyRequestWindowLoadGuard {
    fn new(state: Arc<Mutex<DashboardHourlyRequestWindowCacheState>>) -> Self {
        Self { state, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DashboardHourlyRequestWindowLoadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let state = self.state.clone();
        tokio::spawn(async move {
            let mut cache = state.lock().await;
            if cache.loading {
                cache.loading = false;
                cache.notify.notify_waiters();
            }
        });
    }
}

struct UserRankingsLoadGuard {
    state: Arc<Mutex<UserRankingsCacheState>>,
    armed: bool,
}

impl UserRankingsLoadGuard {
    fn new(state: Arc<Mutex<UserRankingsCacheState>>) -> Self {
        Self { state, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UserRankingsLoadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let state = self.state.clone();
        tokio::spawn(async move {
            let mut cache = state.lock().await;
            if cache.loading {
                cache.loading = false;
                cache.notify.notify_waiters();
            }
        });
    }
}

struct AnalysisPressureLoadGuard {
    state: Arc<Mutex<AnalysisPressureCacheState>>,
    armed: bool,
}

impl AnalysisPressureLoadGuard {
    fn new(state: Arc<Mutex<AnalysisPressureCacheState>>) -> Self {
        Self { state, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AnalysisPressureLoadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let state = self.state.clone();
        tokio::spawn(async move {
            let mut cache = state.lock().await;
            if cache.loading {
                cache.loading = false;
                cache.notify.notify_waiters();
            }
        });
    }
}

/// Store attachment for one proxy runtime.
///
/// The combined `all` role and the dedicated `control` role always attach a store. The
/// dedicated `core` role starts without one and reaches storage only through
/// [`TavilyProxy::store`], which reports `ProxyError::StoreUnavailable` instead of panicking.
///
/// `Deref` stays available for the storeful control plane and for tests that inspect the
/// database directly; it is a guard rail, not an API for request paths.
#[derive(Debug)]
pub(crate) struct KeyStoreSlot(Option<Arc<KeyStore>>);

impl KeyStoreSlot {
    pub(crate) fn attached(store: Arc<KeyStore>) -> Self {
        Self(Some(store))
    }

    pub(crate) fn detached() -> Self {
        Self(None)
    }

    pub(crate) fn get(&self) -> Option<&Arc<KeyStore>> {
        self.0.as_ref()
    }

    pub(crate) fn require(&self) -> Result<&Arc<KeyStore>, ProxyError> {
        self.0.as_ref().ok_or(ProxyError::StoreUnavailable)
    }

    fn clone_slot(&self) -> Self {
        Self(self.0.clone())
    }
}

#[cfg(test)]
impl std::ops::Deref for KeyStoreSlot {
    type Target = Arc<KeyStore>;

    fn deref(&self) -> &Arc<KeyStore> {
        self.0
            .as_ref()
            .expect("key store is not attached in the core-only role")
    }
}

/// 负责均衡 Tavily API key 并透传请求的代理。
#[derive(Debug)]
pub struct TavilyProxy {
    pub(crate) client: Client,
    pub(crate) forward_proxy_clients: forward_proxy::ForwardProxyClientPool,
    pub(crate) forward_proxy: Arc<Mutex<forward_proxy::ForwardProxyManager>>,
    forward_proxy_affinity: Arc<Mutex<HashMap<String, CachedForwardProxyAffinityRecord>>>,
    pub(crate) forward_proxy_trace_url: Url,
    #[cfg(test)]
    pub(crate) forward_proxy_trace_overrides: Arc<Mutex<HashMap<String, (String, String)>>>,
    pub(crate) xray_supervisor: Arc<Mutex<forward_proxy::XraySupervisor>>,
    pub(crate) upstream: Url,
    pub(crate) key_store: KeyStoreSlot,
    pub(crate) upstream_origin: String,
    pub(crate) api_key_geo_origin: String,
    token_quota: TokenQuota,
    token_request_limit: TokenRequestLimit,
    user_business_calls_1h_window: UserBusinessCalls1hWindow,
    user_business_call_bridge_diagnostics: Arc<Mutex<UserBusinessCallBridgeDiagnostics>>,
    pub(crate) research_request_affinity: Arc<Mutex<TokenAffinityState>>,
    pub(crate) research_request_owner_affinity: Arc<Mutex<TokenAffinityState>>,
    summary_windows_cache: Arc<Mutex<SummaryWindowsCacheState>>,
    dashboard_quota_charge_cache: Arc<Mutex<DashboardQuotaChargeCacheState>>,
    dashboard_hourly_request_window_cache: Arc<Mutex<DashboardHourlyRequestWindowCacheState>>,
    user_rankings_cache: Arc<Mutex<UserRankingsCacheState>>,
    analysis_pressure_cache: Arc<Mutex<AnalysisPressureCacheState>>,
    maintenance_runtime: MaintenanceRuntime,
    // External `TavilyProxy` clones own this token. Background loops only
    // retain a weak reference so they cannot keep a discarded runtime alive.
    background_task_owner: Arc<()>,
    // Fast in-process lock to collapse duplicate work within one instance.
    pub(crate) token_billing_locks: Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    pub(crate) mcp_session_init_locks: Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    pub(crate) mcp_session_request_locks: Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    pub(crate) low_quota_depletion_threshold: i64,
    pub(crate) forward_proxy_runtime_started: Arc<AtomicBool>,
    pub(crate) forward_proxy_runtime_transition_lock: Arc<Mutex<()>>,
    post_ready_serving_tasks_started: Arc<AtomicBool>,
    post_ready_serving_tasks_suppressed_logged: Arc<AtomicBool>,
    user_business_calls_backfill_started: Arc<AtomicBool>,
    server_pressure_rebuild_phase: Arc<AtomicU8>,
    server_pressure_rebuild_generation: Arc<AtomicU64>,
    server_pressure_rebuild_transition_gate: Arc<RwLock<()>>,
    server_pressure_rebuild_buffered_events: Arc<Mutex<Vec<ServerPressureBufferedEvent>>>,
    observability_deferred_writer: Arc<Mutex<ObservabilityDeferredWriter>>,
    #[cfg(test)]
    server_pressure_tail_replay_test_gate: Arc<ServerPressureTailReplayTestGate>,
    #[cfg(test)]
    reconciliation_controlled_retry: Arc<AtomicBool>,
    health_readiness_grace_until: tokio::time::Instant,
    pub(crate) backend_time: BackendTime,
    /// Attached only in the dedicated core role. The combined `all` role keeps the
    /// database-backed rollback path and never populates this slot.
    core_runtime: Arc<std::sync::OnceLock<Arc<crate::core::CoreRuntime>>>,
}

impl Clone for TavilyProxy {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            forward_proxy_clients: self.forward_proxy_clients.clone(),
            forward_proxy: self.forward_proxy.clone(),
            forward_proxy_affinity: self.forward_proxy_affinity.clone(),
            forward_proxy_trace_url: self.forward_proxy_trace_url.clone(),
            #[cfg(test)]
            forward_proxy_trace_overrides: self.forward_proxy_trace_overrides.clone(),
            xray_supervisor: self.xray_supervisor.clone(),
            upstream: self.upstream.clone(),
            key_store: self.key_store.clone_slot(),
            upstream_origin: self.upstream_origin.clone(),
            api_key_geo_origin: self.api_key_geo_origin.clone(),
            token_quota: self.token_quota.clone(),
            token_request_limit: self.token_request_limit.clone(),
            user_business_calls_1h_window: self.user_business_calls_1h_window.clone(),
            user_business_call_bridge_diagnostics: self
                .user_business_call_bridge_diagnostics
                .clone(),
            research_request_affinity: self.research_request_affinity.clone(),
            research_request_owner_affinity: self.research_request_owner_affinity.clone(),
            summary_windows_cache: self.summary_windows_cache.clone(),
            dashboard_quota_charge_cache: self.dashboard_quota_charge_cache.clone(),
            dashboard_hourly_request_window_cache: self
                .dashboard_hourly_request_window_cache
                .clone(),
            user_rankings_cache: self.user_rankings_cache.clone(),
            analysis_pressure_cache: self.analysis_pressure_cache.clone(),
            maintenance_runtime: self.maintenance_runtime.clone(),
            background_task_owner: self.background_task_owner.clone(),
            token_billing_locks: self.token_billing_locks.clone(),
            mcp_session_init_locks: self.mcp_session_init_locks.clone(),
            mcp_session_request_locks: self.mcp_session_request_locks.clone(),
            low_quota_depletion_threshold: self.low_quota_depletion_threshold,
            forward_proxy_runtime_started: self.forward_proxy_runtime_started.clone(),
            forward_proxy_runtime_transition_lock: self
                .forward_proxy_runtime_transition_lock
                .clone(),
            post_ready_serving_tasks_started: self.post_ready_serving_tasks_started.clone(),
            post_ready_serving_tasks_suppressed_logged: self
                .post_ready_serving_tasks_suppressed_logged
                .clone(),
            user_business_calls_backfill_started: self.user_business_calls_backfill_started.clone(),
            server_pressure_rebuild_phase: self.server_pressure_rebuild_phase.clone(),
            server_pressure_rebuild_generation: self.server_pressure_rebuild_generation.clone(),
            server_pressure_rebuild_transition_gate: self
                .server_pressure_rebuild_transition_gate
                .clone(),
            server_pressure_rebuild_buffered_events: self
                .server_pressure_rebuild_buffered_events
                .clone(),
            observability_deferred_writer: self.observability_deferred_writer.clone(),
            #[cfg(test)]
            server_pressure_tail_replay_test_gate: self
                .server_pressure_tail_replay_test_gate
                .clone(),
            #[cfg(test)]
            reconciliation_controlled_retry: self.reconciliation_controlled_retry.clone(),
            health_readiness_grace_until: self.health_readiness_grace_until,
            backend_time: self.backend_time.clone(),
            core_runtime: self.core_runtime.clone(),
        }
    }
}

/// Admission token for a bounded maintenance SQLite slice. Bulk work retains
/// a runtime permit; the compatibility privacy-status admission is detached
/// because that endpoint owns its separate bounded read session.
#[derive(Debug)]
pub struct MaintenanceAdmission {
    _kind: MaintenanceAdmissionKind,
}

impl MaintenanceAdmission {
    /// Keep a fair SQLite maintenance turn for a productive request-log GC continuation.
    pub fn retain_request_logs_gc_progress_continuation(&self) {
        if let MaintenanceAdmissionKind::Bulk { _permit } = &self._kind {
            _permit.retain_progress_continuation();
        }
    }
}

#[derive(Debug)]
enum MaintenanceAdmissionKind {
    Bulk { _permit: MaintenanceBulkPermit },
    DetachedRead,
}

#[derive(Debug)]
pub enum AdmissionOutcome {
    Admitted(MaintenanceAdmission),
    Deferred { reason: &'static str },
}

#[cfg(test)]
#[derive(Debug, Default)]
struct ServerPressureTailReplayTestGate {
    paused: AtomicBool,
    fail_next_replay_upsert: AtomicBool,
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostReadyServingTasksClaim {
    Start,
    Suppressed { should_log: bool },
}

#[derive(Clone, Debug)]
pub struct TavilyProxyOptions {
    pub xray_binary: String,
    pub xray_runtime_dir: std::path::PathBuf,
    pub forward_proxy_trace_url: Url,
    pub low_quota_depletion_threshold: i64,
    pub health_readiness_grace_period: Duration,
    /// PostgreSQL target for the already ported storage modules. `None` keeps the process
    /// fully on SQLite, which is the default until the cutover wave.
    pub database_url: Option<String>,
}

impl TavilyProxyOptions {
    pub fn from_database_path(database_path: &str) -> Self {
        let layout = DatabaseLayout::from_database_path(database_path);
        Self {
            xray_binary: forward_proxy::default_xray_binary(),
            xray_runtime_dir: forward_proxy::default_xray_runtime_dir(&layout.core_database_path),
            forward_proxy_trace_url: default_forward_proxy_trace_url(),
            low_quota_depletion_threshold: low_quota_depletion_threshold_from_env(),
            health_readiness_grace_period: Duration::from_secs(90),
            database_url: test_database_url_override(),
        }
    }

    /// Same fields as [`Self::from_database_path`], but the SQLite choice stands even when the
    /// run exports `TAVILY_TEST_PG_URL`. Cross-backend contract tests need one leg pinned to
    /// SQLite as their oracle.
    #[cfg(test)]
    pub fn from_database_path_without_test_override(database_path: &str) -> Self {
        let layout = DatabaseLayout::from_database_path(database_path);
        Self {
            xray_binary: forward_proxy::default_xray_binary(),
            xray_runtime_dir: forward_proxy::default_xray_runtime_dir(&layout.core_database_path),
            forward_proxy_trace_url: default_forward_proxy_trace_url(),
            low_quota_depletion_threshold: low_quota_depletion_threshold_from_env(),
            health_readiness_grace_period: Duration::from_secs(90),
            database_url: None,
        }
    }
}

// Set while a test builds a store that must stay on SQLite regardless of the environment.
//
// `tokio::task_local!` rather than `thread_local!`: constructing a store awaits, and the
// await points must keep the suspension visible to the nested constructor.
#[cfg(test)]
tokio::task_local! {
    static TEST_PG_OVERRIDE_SUSPENDED: bool;
}

/// Runs `body` with the `TAVILY_TEST_PG_URL` override suspended.
#[cfg(test)]
pub async fn without_test_database_url_override<F, T>(body: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_PG_OVERRIDE_SUSPENDED.scope(true, body).await
}

/// The store layer resolves the same override, including its suspension.
pub(crate) fn test_database_url_override_for_store() -> Option<String> {
    test_database_url_override()
}

/// The suite selects its database through `TAVILY_TEST_PG_URL`.
///
/// The override is read from the environment rather than gated on `cfg(test)`: the binary
/// targets run their tests against the library as a compiled dependency, where `cfg(test)` is
/// absent, and they need the same database. A deployment never sets this variable.
fn test_database_url_override() -> Option<String> {
    #[cfg(test)]
    if TEST_PG_OVERRIDE_SUSPENDED
        .try_with(|suspended| *suspended)
        .unwrap_or(false)
    {
        return None;
    }
    match std::env::var("TAVILY_TEST_PG_URL") {
        Ok(url) if !url.trim().is_empty() => Some(crate::store::with_test_search_path(
            &crate::store::test_database_url_with_isolation(&url),
        )),
        _ => None,
    }
}

#[derive(Debug)]
struct QuotaSubjectLockGuard {
    store: Arc<KeyStore>,
    subject: String,
}

impl QuotaSubjectLockGuard {
    pub(crate) fn new(store: Arc<KeyStore>, subject: String) -> Self {
        Self { store, subject }
    }

    pub(crate) fn ensure_live(&self) -> Result<(), ProxyError> {
        let mut forced = self
            .store
            .forced_quota_subject_lock_loss_subjects
            .lock()
            .expect("forced quota subject lock loss mutex poisoned");
        if forced.remove(&self.subject) {
            return Err(ProxyError::Other(format!(
                "quota subject lock lost for {}",
                self.subject,
            )));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct TokenBillingGuard {
    billing_subject: String,
    _local: tokio::sync::OwnedMutexGuard<()>,
    /// Store-backed roles serialize the subject across processes with a database lease.
    /// The dedicated core role has no store and relies on the in-process mutex alone.
    _subject_lock: Option<QuotaSubjectLockGuard>,
}

impl TokenBillingGuard {
    pub fn billing_subject(&self) -> &str {
        &self.billing_subject
    }

    pub fn ensure_live(&self) -> Result<(), ProxyError> {
        match self._subject_lock.as_ref() {
            Some(guard) => guard.ensure_live(),
            None => Ok(()),
        }
    }
}

#[derive(Debug)]
pub struct McpSessionInitGuard {
    _local: tokio::sync::OwnedMutexGuard<()>,
    /// The dedicated core role has no store to hold a cross-process lease, so it
    /// serializes only in this process.
    _subject_lock: Option<QuotaSubjectLockGuard>,
}

impl McpSessionInitGuard {
    pub fn ensure_live(&self) -> Result<(), ProxyError> {
        match self._subject_lock.as_ref() {
            Some(guard) => guard.ensure_live(),
            None => Ok(()),
        }
    }
}

#[derive(Debug)]
pub struct McpSessionRequestGuard {
    _local: tokio::sync::OwnedMutexGuard<()>,
    _subject_lock: Option<QuotaSubjectLockGuard>,
}

impl McpSessionRequestGuard {
    pub fn ensure_live(&self) -> Result<(), ProxyError> {
        match self._subject_lock.as_ref() {
            Some(guard) => guard.ensure_live(),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingBillingSettleOutcome {
    Charged,
    AlreadySettled,
    RetryLater,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKeyUpsertStatus {
    Created,
    Undeleted,
    Existed,
}

impl ApiKeyUpsertStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Undeleted => "undeleted",
            Self::Existed => "existed",
        }
    }
}

pub(crate) const FORWARD_PROXY_PROGRESS_OPERATION_SAVE: &str = "save";
pub(crate) const FORWARD_PROXY_PROGRESS_OPERATION_VALIDATE: &str = "validate";
pub(crate) const FORWARD_PROXY_PROGRESS_OPERATION_REVALIDATE: &str = "revalidate";

pub(crate) const FORWARD_PROXY_PHASE_SAVE_SETTINGS: &str = "save_settings";
pub(crate) const FORWARD_PROXY_PHASE_VALIDATE_EGRESS_SOCKS5: &str = "validate_egress_socks5";
pub(crate) const FORWARD_PROXY_PHASE_APPLY_EGRESS_SOCKS5: &str = "apply_egress_socks5";
pub(crate) const FORWARD_PROXY_PHASE_REFRESH_SUBSCRIPTION: &str = "refresh_subscription";
pub(crate) const FORWARD_PROXY_PHASE_BOOTSTRAP_PROBE: &str = "bootstrap_probe";
pub(crate) const FORWARD_PROXY_PHASE_NORMALIZE_INPUT: &str = "normalize_input";
pub(crate) const FORWARD_PROXY_PHASE_PARSE_INPUT: &str = "parse_input";
pub(crate) const FORWARD_PROXY_PHASE_FETCH_SUBSCRIPTION: &str = "fetch_subscription";
pub(crate) const FORWARD_PROXY_PHASE_PROBE_NODES: &str = "probe_nodes";
pub(crate) const FORWARD_PROXY_PHASE_GENERATE_RESULT: &str = "generate_result";

pub(crate) const FORWARD_PROXY_LABEL_SAVE_SETTINGS: &str = "Saving forward proxy settings";
pub(crate) const FORWARD_PROXY_LABEL_VALIDATE_EGRESS_SOCKS5: &str =
    "Validating global SOCKS5 relay";
pub(crate) const FORWARD_PROXY_LABEL_APPLY_EGRESS_SOCKS5: &str = "Applying global SOCKS5 relay";
pub(crate) const FORWARD_PROXY_LABEL_REFRESH_SUBSCRIPTION: &str = "Refreshing subscription nodes";
pub(crate) const FORWARD_PROXY_LABEL_BOOTSTRAP_PROBE: &str = "Running bootstrap probes";
pub(crate) const FORWARD_PROXY_LABEL_NORMALIZE_INPUT: &str = "Normalizing input";
pub(crate) const FORWARD_PROXY_LABEL_PARSE_INPUT: &str = "Parsing input";
pub(crate) const FORWARD_PROXY_LABEL_FETCH_SUBSCRIPTION: &str = "Fetching subscription";
pub(crate) const FORWARD_PROXY_LABEL_PROBE_NODES: &str = "Probing nodes";
pub(crate) const FORWARD_PROXY_LABEL_GENERATE_RESULT: &str = "Preparing result";
pub(crate) const FORWARD_PROXY_TRACE_URL: &str = "http://cloudflare.com/cdn-cgi/trace";
pub(crate) const FORWARD_PROXY_TRACE_TIMEOUT_MS: u64 = 900;
pub(crate) const FORWARD_PROXY_GEO_NEGATIVE_RETRY_COOLDOWN_SECS: i64 = 15 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpSessionInitCandidate {
    pub(crate) key_id: String,
    pub(crate) stable_rank_index: usize,
    pub(crate) cooldown_until: Option<i64>,
    pub(crate) recent_rate_limited_count: i64,
    pub(crate) recent_billable_request_count: i64,
    pub(crate) active_session_count: i64,
    pub(crate) last_used_at: i64,
}

#[derive(Debug)]
pub(crate) struct McpSessionInitSelection {
    pub(crate) lease: ApiKeyLease,
    pub(crate) key_effect: KeyEffect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpProjectAffinityCandidate {
    pub(crate) key_id: String,
    pub(crate) stable_rank_index: usize,
    pub(crate) cooldown_until: Option<i64>,
    pub(crate) recent_rate_limited_count: i64,
    pub(crate) recent_billable_request_count: i64,
    pub(crate) last_used_at: i64,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct HttpProjectAffinitySelection {
    pub(crate) lease: ApiKeyLease,
    pub(crate) binding_effect: KeyEffect,
    pub(crate) selection_effect: KeyEffect,
}

#[derive(Debug)]
pub(crate) struct ApiRouteAffinitySelection {
    pub(crate) lease: ApiKeyLease,
    pub(crate) binding_effect: KeyEffect,
    pub(crate) selection_effect: KeyEffect,
}

fn default_forward_proxy_trace_url() -> Url {
    std::env::var("FORWARD_PROXY_TRACE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .and_then(|value| Url::parse(&value).ok())
        .unwrap_or_else(|| Url::parse(FORWARD_PROXY_TRACE_URL).expect("valid trace url"))
}

pub fn parse_low_quota_depletion_threshold(raw: Option<&str>, source: &str) -> i64 {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return LOW_QUOTA_DEPLETION_THRESHOLD_DEFAULT;
    };
    match raw.parse::<i64>() {
        Ok(value) if value >= 0 => value,
        _ => {
            eprintln!(
                "warning: {source} must be a non-negative integer; using default {LOW_QUOTA_DEPLETION_THRESHOLD_DEFAULT}"
            );
            LOW_QUOTA_DEPLETION_THRESHOLD_DEFAULT
        }
    }
}

fn low_quota_depletion_threshold_from_env() -> i64 {
    parse_low_quota_depletion_threshold(
        std::env::var("LOW_QUOTA_DEPLETION_THRESHOLD")
            .ok()
            .as_deref(),
        "LOW_QUOTA_DEPLETION_THRESHOLD",
    )
}

include!("proxy_core.rs");
include!("proxy_affinity.rs");
include!("proxy_http_and_logs.rs");
include!("proxy_auth_and_oauth.rs");
include!("proxy_usage_and_metrics.rs");
include!("proxy_request_limits.rs");
include!("proxy_alerts.rs");
include!("proxy_announcements.rs");
include!("proxy_admin_user_usage_series.rs");
include!("reconciliation_reservation.rs");
include!("reconciliation_quota_sync_api.rs");
include!("proxy_user_dashboard_overview.rs");
include!("proxy_quota_sync_and_jobs.rs");
include!("proxy_forward_proxy_maintenance.rs");
include!("proxy_maintenance.rs");

impl TokenQuota {
    pub(crate) fn new(store: Option<Arc<KeyStore>>, backend_time: BackendTime) -> Self {
        Self {
            store,
            cleanup: Arc::new(Mutex::new(CleanupState::default())),
            hourly_limit: effective_token_hourly_limit(),
            daily_limit: effective_token_daily_limit(),
            monthly_limit: effective_token_monthly_limit(),
            backend_time,
        }
    }

    fn require_store(&self) -> Result<&Arc<KeyStore>, ProxyError> {
        self.store.as_ref().ok_or(ProxyError::StoreUnavailable)
    }

    pub(crate) async fn resolve_subject(&self, token_id: &str) -> Result<QuotaSubject, ProxyError> {
        if let Some(user_id) = self
            .require_store()?
            .find_user_id_by_token_fresh(token_id)
            .await?
        {
            Ok(QuotaSubject::Account(user_id))
        } else {
            Ok(QuotaSubject::Token(token_id.to_string()))
        }
    }

    async fn current_token_daily_used(
        &self,
        token_id: &str,
        day_start: i64,
        day_end: i64,
    ) -> Result<i64, ProxyError> {
        let current_day = self
            .require_store()?
            .sum_usage_buckets(token_id, GRANULARITY_DAY, day_start)
            .await?;
        let legacy_same_day = self
            .require_store()?
            .sum_usage_buckets_between(token_id, GRANULARITY_HOUR, day_start, day_end)
            .await?;
        Ok(current_day + legacy_same_day)
    }

    async fn current_account_daily_used(
        &self,
        user_id: &str,
        day_start: i64,
        day_end: i64,
    ) -> Result<i64, ProxyError> {
        let current_day = self
            .require_store()?
            .sum_account_usage_buckets(user_id, GRANULARITY_DAY, day_start)
            .await?;
        let legacy_same_day = self
            .require_store()?
            .sum_account_usage_buckets_between(user_id, GRANULARITY_HOUR, day_start, day_end)
            .await?;
        Ok(current_day + legacy_same_day)
    }

    pub(crate) async fn check(&self, token_id: &str) -> Result<TokenQuotaVerdict, ProxyError> {
        let now = self.backend_time.now_utc();
        let now_ts = now.timestamp();
        let minute_bucket = now_ts - (now_ts % SECS_PER_MINUTE);
        let local_now = now.with_timezone(&Local);
        let day_bucket = start_of_local_day_utc_ts(local_now);
        let day_bucket_end = next_local_day_start_utc_ts(day_bucket);

        let hour_window_start = minute_bucket - 59 * SECS_PER_MINUTE;
        let month_start = start_of_month(now).timestamp();

        let verdict = match self.resolve_subject(token_id).await? {
            QuotaSubject::Account(user_id) => {
                let resolution = self
                    .require_store()?
                    .resolve_account_quota_resolution(&user_id)
                    .await?;
                let limits = resolution.effective;
                if limits.business_calls_1h_limit <= 0
                    || limits.daily_credits_limit <= 0
                    || limits.monthly_credits_limit <= 0
                {
                    let hourly_used = self
                        .require_store()?
                        .sum_account_usage_buckets(&user_id, GRANULARITY_MINUTE, hour_window_start)
                        .await?;
                    let daily_used = self
                        .current_account_daily_used(&user_id, day_bucket, day_bucket_end)
                        .await?;
                    let monthly_used = self
                        .require_store()?
                        .fetch_account_monthly_count(&user_id, month_start)
                        .await?;
                    TokenQuotaVerdict::new_without_hourly_enforcement(
                        hourly_used,
                        limits.business_calls_1h_limit,
                        daily_used,
                        limits.daily_credits_limit,
                        monthly_used,
                        limits.monthly_credits_limit,
                    )
                } else {
                    self.require_store()?
                        .increment_account_usage_bucket(&user_id, minute_bucket, GRANULARITY_MINUTE)
                        .await?;
                    self.require_store()?
                        .increment_account_usage_bucket(&user_id, day_bucket, GRANULARITY_DAY)
                        .await?;
                    let hourly_used = self
                        .require_store()?
                        .sum_account_usage_buckets(&user_id, GRANULARITY_MINUTE, hour_window_start)
                        .await?;
                    let daily_used = self
                        .current_account_daily_used(&user_id, day_bucket, day_bucket_end)
                        .await?;
                    let monthly_used = self
                        .require_store()?
                        .increment_account_monthly_quota(&user_id, month_start)
                        .await?;
                    TokenQuotaVerdict::new_without_hourly_enforcement(
                        hourly_used,
                        limits.business_calls_1h_limit,
                        daily_used,
                        limits.daily_credits_limit,
                        monthly_used,
                        limits.monthly_credits_limit,
                    )
                }
            }
            QuotaSubject::Token(token_id) => {
                // Increment usage buckets and monthly quota as an approximate, cheap counter
                // for *business* quota decisions. This path is allowed to drift slightly
                // from the detailed logs in exchange for lower per-request overhead.
                self.require_store()?
                    .increment_usage_bucket(&token_id, minute_bucket, GRANULARITY_MINUTE)
                    .await?;
                self.require_store()?
                    .increment_usage_bucket(&token_id, day_bucket, GRANULARITY_DAY)
                    .await?;

                let hourly_used = self
                    .require_store()?
                    .sum_usage_buckets(&token_id, GRANULARITY_MINUTE, hour_window_start)
                    .await?;
                let daily_used = self
                    .current_token_daily_used(&token_id, day_bucket, day_bucket_end)
                    .await?;
                let monthly_used = self
                    .require_store()?
                    .increment_monthly_quota(&token_id, month_start)
                    .await?;

                TokenQuotaVerdict::new(
                    hourly_used,
                    self.hourly_limit,
                    daily_used,
                    self.daily_limit,
                    monthly_used,
                    self.monthly_limit,
                )
            }
        };

        self.maybe_cleanup(now_ts).await?;
        Ok(verdict)
    }

    pub(crate) async fn charge(&self, token_id: &str, credits: i64) -> Result<(), ProxyError> {
        if credits <= 0 {
            return Ok(());
        }

        let now = self.backend_time.now_utc();
        let now_ts = now.timestamp();
        let minute_bucket = now_ts - (now_ts % SECS_PER_MINUTE);
        let day_bucket = start_of_local_day_utc_ts(now.with_timezone(&Local));
        let month_start = start_of_month(now).timestamp();

        match self.resolve_subject(token_id).await? {
            QuotaSubject::Account(user_id) => {
                self.require_store()?
                    .increment_account_usage_bucket_by(
                        &user_id,
                        minute_bucket,
                        GRANULARITY_MINUTE,
                        credits,
                    )
                    .await?;
                self.require_store()?
                    .increment_account_usage_bucket_by(
                        &user_id,
                        day_bucket,
                        GRANULARITY_DAY,
                        credits,
                    )
                    .await?;
                let _ = self
                    .require_store()?
                    .increment_account_monthly_quota_by(&user_id, month_start, credits)
                    .await?;
            }
            QuotaSubject::Token(token_id) => {
                self.require_store()?
                    .increment_usage_bucket_by(
                        &token_id,
                        minute_bucket,
                        GRANULARITY_MINUTE,
                        credits,
                    )
                    .await?;
                self.require_store()?
                    .increment_usage_bucket_by(&token_id, day_bucket, GRANULARITY_DAY, credits)
                    .await?;
                let _ = self
                    .require_store()?
                    .increment_monthly_quota_by(&token_id, month_start, credits)
                    .await?;
            }
        }

        self.maybe_cleanup(now_ts).await?;
        Ok(())
    }

    pub(crate) async fn snapshot_for_token(
        &self,
        token_id: &str,
        now: chrono::DateTime<Utc>,
    ) -> Result<TokenQuotaVerdict, ProxyError> {
        let subject = self.resolve_subject(token_id).await?;
        self.snapshot_for_subject(&subject, now).await
    }

    pub(crate) async fn snapshot_for_billing_subject(
        &self,
        billing_subject: &str,
        now: chrono::DateTime<Utc>,
    ) -> Result<TokenQuotaVerdict, ProxyError> {
        let subject = QuotaSubject::from_billing_subject(billing_subject)?;
        self.snapshot_for_subject(&subject, now).await
    }

    pub(crate) async fn snapshot_for_subject(
        &self,
        subject: &QuotaSubject,
        now: chrono::DateTime<Utc>,
    ) -> Result<TokenQuotaVerdict, ProxyError> {
        let now_ts = now.timestamp();
        let minute_bucket = now_ts - (now_ts % SECS_PER_MINUTE);
        let local_now = now.with_timezone(&Local);
        let hour_window_start = minute_bucket - 59 * SECS_PER_MINUTE;
        let day_window_start = start_of_local_day_utc_ts(local_now);
        let day_window_end = next_local_day_start_utc_ts(day_window_start);
        let month_start = start_of_month(now).timestamp();
        match subject {
            QuotaSubject::Account(user_id) => {
                let limits = self
                    .require_store()?
                    .resolve_account_quota_resolution(user_id)
                    .await?
                    .effective;
                let hourly_used = self
                    .require_store()?
                    .sum_account_usage_buckets(user_id, GRANULARITY_MINUTE, hour_window_start)
                    .await?;
                let daily_used = self
                    .current_account_daily_used(user_id, day_window_start, day_window_end)
                    .await?;
                let monthly_used = self
                    .require_store()?
                    .fetch_account_monthly_count(user_id, month_start)
                    .await?;
                Ok(TokenQuotaVerdict::new_without_hourly_enforcement(
                    hourly_used,
                    limits.business_calls_1h_limit,
                    daily_used,
                    limits.daily_credits_limit,
                    monthly_used,
                    limits.monthly_credits_limit,
                ))
            }
            QuotaSubject::Token(token_id) => {
                let hourly_used = self
                    .require_store()?
                    .sum_usage_buckets(token_id, GRANULARITY_MINUTE, hour_window_start)
                    .await?;
                let daily_used = self
                    .current_token_daily_used(token_id, day_window_start, day_window_end)
                    .await?;
                let monthly_used = self
                    .require_store()?
                    .fetch_monthly_count(token_id, month_start)
                    .await?;
                Ok(TokenQuotaVerdict::new(
                    hourly_used,
                    self.hourly_limit,
                    daily_used,
                    self.daily_limit,
                    monthly_used,
                    self.monthly_limit,
                ))
            }
        }
    }

    pub(crate) async fn snapshot_many(
        &self,
        token_ids: &[String],
    ) -> Result<HashMap<String, TokenQuotaVerdict>, ProxyError> {
        if token_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let now = self.backend_time.now_utc();
        let now_ts = now.timestamp();
        let minute_bucket = now_ts - (now_ts % SECS_PER_MINUTE);
        let local_now = now.with_timezone(&Local);
        let hour_window_start = minute_bucket - 59 * SECS_PER_MINUTE;
        let day_window_start = start_of_local_day_utc_ts(local_now);
        let day_window_end = next_local_day_start_utc_ts(day_window_start);
        let month_start = start_of_month(now).timestamp();

        let token_bindings = self
            .require_store()?
            .list_user_bindings_for_tokens(token_ids)
            .await?;
        let mut token_subjects: Vec<String> = Vec::new();
        let mut account_subjects: Vec<(String, String)> = Vec::new();
        let mut account_user_ids: Vec<String> = Vec::new();
        for token_id in token_ids {
            if let Some(user_id) = token_bindings.get(token_id) {
                account_subjects.push((token_id.clone(), user_id.clone()));
                account_user_ids.push(user_id.clone());
            } else {
                token_subjects.push(token_id.clone());
            }
        }
        account_user_ids.sort_unstable();
        account_user_ids.dedup();

        let token_hourly_totals = self
            .require_store()?
            .sum_usage_buckets_bulk(&token_subjects, GRANULARITY_MINUTE, hour_window_start)
            .await?;
        let token_daily_totals = self
            .require_store()?
            .sum_usage_buckets_bulk(&token_subjects, GRANULARITY_DAY, day_window_start)
            .await?;
        let token_legacy_daily_totals = self
            .require_store()?
            .sum_usage_buckets_bulk_between(
                &token_subjects,
                GRANULARITY_HOUR,
                day_window_start,
                day_window_end,
            )
            .await?;
        let token_monthly_totals = self
            .require_store()?
            .fetch_monthly_counts(&token_subjects, month_start)
            .await?;

        let mut verdicts = HashMap::new();
        for token_id in token_subjects {
            let hourly_used = token_hourly_totals.get(&token_id).copied().unwrap_or(0);
            let daily_used = token_daily_totals.get(&token_id).copied().unwrap_or(0)
                + token_legacy_daily_totals
                    .get(&token_id)
                    .copied()
                    .unwrap_or(0);
            let monthly_used = token_monthly_totals.get(&token_id).copied().unwrap_or(0);
            verdicts.insert(
                token_id,
                TokenQuotaVerdict::new(
                    hourly_used,
                    self.hourly_limit,
                    daily_used,
                    self.daily_limit,
                    monthly_used,
                    self.monthly_limit,
                ),
            );
        }
        if !account_user_ids.is_empty() {
            let account_limits = self
                .require_store()?
                .resolve_account_quota_limits_bulk(&account_user_ids)
                .await?;
            let account_hourly_totals = self
                .require_store()?
                .sum_account_usage_buckets_bulk(
                    &account_user_ids,
                    GRANULARITY_MINUTE,
                    hour_window_start,
                )
                .await?;
            let account_daily_totals = self
                .require_store()?
                .sum_account_usage_buckets_bulk(
                    &account_user_ids,
                    GRANULARITY_DAY,
                    day_window_start,
                )
                .await?;
            let account_legacy_daily_totals = self
                .require_store()?
                .sum_account_usage_buckets_bulk_between(
                    &account_user_ids,
                    GRANULARITY_HOUR,
                    day_window_start,
                    day_window_end,
                )
                .await?;
            let account_monthly_totals = self
                .require_store()?
                .fetch_account_monthly_counts(&account_user_ids, month_start)
                .await?;
            let default_limits = AccountQuotaLimits::zero_base();

            for (token_id, user_id) in account_subjects {
                let limits = account_limits
                    .get(&user_id)
                    .cloned()
                    .unwrap_or_else(|| default_limits.clone());
                let hourly_used = account_hourly_totals.get(&user_id).copied().unwrap_or(0);
                let daily_used = account_daily_totals.get(&user_id).copied().unwrap_or(0)
                    + account_legacy_daily_totals
                        .get(&user_id)
                        .copied()
                        .unwrap_or(0);
                let monthly_used = account_monthly_totals.get(&user_id).copied().unwrap_or(0);
                verdicts.insert(
                    token_id,
                    TokenQuotaVerdict::new_without_hourly_enforcement(
                        hourly_used,
                        limits.business_calls_1h_limit,
                        daily_used,
                        limits.daily_credits_limit,
                        monthly_used,
                        limits.monthly_credits_limit,
                    ),
                );
            }
        }
        Ok(verdicts)
    }

    pub(crate) async fn maybe_cleanup(&self, now_ts: i64) -> Result<(), ProxyError> {
        let should_prune = {
            let mut guard = self.cleanup.lock().await;
            if now_ts - guard.last_pruned < CLEANUP_INTERVAL_SECS {
                false
            } else {
                guard.last_pruned = now_ts;
                true
            }
        };

        if should_prune {
            let threshold = now_ts - BUCKET_RETENTION_SECS;
            self.require_store()?
                .delete_old_usage_buckets(GRANULARITY_MINUTE, threshold)
                .await?;
            self.require_store()?
                .delete_old_usage_buckets(GRANULARITY_HOUR, threshold)
                .await?;
            self.require_store()?
                .delete_old_usage_buckets(GRANULARITY_DAY, threshold)
                .await?;
            self.require_store()?
                .delete_old_account_usage_buckets(GRANULARITY_MINUTE, threshold)
                .await?;
            self.require_store()?
                .delete_old_account_usage_buckets(GRANULARITY_HOUR, threshold)
                .await?;
            self.require_store()?
                .delete_old_account_usage_buckets(GRANULARITY_DAY, threshold)
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::RequestCount,
                    AccountUsageRollupBucketKind::FiveMinute,
                    now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_FIVE_MINUTE_RETENTION_SECS),
                )
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::PrimarySuccess,
                    AccountUsageRollupBucketKind::FiveMinute,
                    now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_FIVE_MINUTE_RETENTION_SECS),
                )
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::RequestCount,
                    AccountUsageRollupBucketKind::Day,
                    now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_RETENTION_SECS),
                )
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::PrimarySuccess,
                    AccountUsageRollupBucketKind::Day,
                    now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_RETENTION_SECS),
                )
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::SecondarySuccess,
                    AccountUsageRollupBucketKind::FiveMinute,
                    now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_FIVE_MINUTE_RETENTION_SECS),
                )
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::SecondarySuccess,
                    AccountUsageRollupBucketKind::Day,
                    now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_REQUEST_DAY_RETENTION_SECS),
                )
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::BusinessCredits,
                    AccountUsageRollupBucketKind::Hour,
                    now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_HOUR_RETENTION_SECS),
                )
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::BusinessCredits,
                    AccountUsageRollupBucketKind::Day,
                    now_ts.saturating_sub(ACCOUNT_USAGE_ROLLUP_DAY_RETENTION_SECS),
                )
                .await?;
            self.require_store()?
                .delete_old_account_usage_rollup_buckets(
                    AccountUsageRollupMetricKind::BusinessCredits,
                    AccountUsageRollupBucketKind::Month,
                    shift_month_start_utc_ts(
                        start_of_month(self.backend_time.now_utc()).timestamp(),
                        -ACCOUNT_USAGE_ROLLUP_MONTH_RETENTION_MONTHS,
                    ),
                )
                .await?;
        }

        Ok(())
    }
}

impl TokenRequestLimit {
    pub(crate) fn new(store: Option<Arc<KeyStore>>, backend_time: BackendTime) -> Self {
        Self {
            store,
            backend: RequestRateLimitBackend::Memory(Arc::new(
                MemoryRequestRateLimitBackend::default(),
            )),
            request_limit: Arc::new(AtomicI64::new(request_rate_limit())),
            window_minutes: request_rate_limit_window_minutes(),
            window_secs: request_rate_limit_window_secs(),
            backend_time,
        }
    }

    fn require_store(&self) -> Result<&Arc<KeyStore>, ProxyError> {
        self.store.as_ref().ok_or(ProxyError::StoreUnavailable)
    }

    pub(crate) fn current_request_limit(&self) -> i64 {
        self.request_limit
            .load(Ordering::Relaxed)
            .max(REQUEST_RATE_LIMIT_MIN)
    }

    pub(crate) fn set_request_limit(&self, request_limit: i64) {
        self.request_limit
            .store(request_limit.max(REQUEST_RATE_LIMIT_MIN), Ordering::Relaxed);
    }

    pub(crate) async fn check(
        &self,
        token_id: &str,
    ) -> Result<TokenHourlyRequestVerdict, ProxyError> {
        let now_ts = self.backend_time.now_ts();
        let subject = self.resolve_subject_for_token(token_id).await?;
        let request_limit = self.current_request_limit();
        Ok(self
            .check_for_subject(&subject, now_ts, request_limit)
            .await)
    }

    /// Counts and checks one raw request against an explicit subject and limit.
    /// Core resolves both from the snapshot instead of the store.
    pub(crate) async fn check_for_subject(
        &self,
        subject: &RequestRateSubject,
        now_ts: i64,
        request_limit: i64,
    ) -> TokenHourlyRequestVerdict {
        self.backend
            .check(
                subject,
                now_ts,
                request_limit.max(REQUEST_RATE_LIMIT_MIN),
                self.window_minutes,
                self.window_secs,
            )
            .await
    }

    /// Read-only snapshot of rolling request-rate usage for a set of tokens.
    /// This does NOT increment counters and is intended for dashboards / leaderboards.
    pub(crate) async fn snapshot_many(
        &self,
        token_ids: &[String],
    ) -> Result<HashMap<String, TokenHourlyRequestVerdict>, ProxyError> {
        if token_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let now_ts = self.backend_time.now_ts();
        let request_limit = self.current_request_limit();
        let subjects_by_token = self.resolve_subjects_for_tokens(token_ids).await?;
        let mut unique_subjects: Vec<RequestRateSubject> =
            subjects_by_token.values().cloned().collect();
        unique_subjects.sort_by(|left, right| left.key.cmp(&right.key));
        unique_subjects.dedup_by(|left, right| left.key == right.key);
        let verdicts = self
            .backend
            .snapshot_many(
                &unique_subjects,
                now_ts,
                request_limit,
                self.window_minutes,
                self.window_secs,
            )
            .await;
        Ok(token_ids
            .iter()
            .filter_map(|token_id| {
                subjects_by_token
                    .get(token_id)
                    .and_then(|subject| verdicts.get(&subject.key).cloned())
                    .map(|verdict| (token_id.clone(), verdict))
            })
            .collect())
    }

    pub(crate) async fn snapshot_for_users(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, TokenHourlyRequestVerdict>, ProxyError> {
        if user_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let now_ts = self.backend_time.now_ts();
        let request_limit = self.current_request_limit();
        let mut unique_subjects: Vec<RequestRateSubject> = user_ids
            .iter()
            .map(|user_id| RequestRateSubject::user(user_id))
            .collect();
        unique_subjects.sort_by(|left, right| left.key.cmp(&right.key));
        unique_subjects.dedup_by(|left, right| left.key == right.key);
        let verdicts = self
            .backend
            .snapshot_many(
                &unique_subjects,
                now_ts,
                request_limit,
                self.window_minutes,
                self.window_secs,
            )
            .await;
        Ok(user_ids
            .iter()
            .filter_map(|user_id| {
                let subject = RequestRateSubject::user(user_id);
                verdicts
                    .get(&subject.key)
                    .cloned()
                    .map(|verdict| (user_id.clone(), verdict))
            })
            .collect())
    }

    pub(crate) async fn recent_timestamps_for_user(&self, user_id: &str) -> Vec<i64> {
        let subject = RequestRateSubject::user(user_id);
        self.backend
            .recent_timestamps(&subject, self.backend_time.now_ts(), self.window_secs)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn debug_memory_subject_count(&self) -> usize {
        self.backend.debug_subject_count().await
    }

    #[cfg(test)]
    pub(crate) async fn debug_prune_idle_subjects_at(&self, now_ts: i64) {
        self.backend
            .debug_prune_idle_subjects(now_ts, self.window_secs)
            .await;
    }

    async fn resolve_subject_for_token(
        &self,
        token_id: &str,
    ) -> Result<RequestRateSubject, ProxyError> {
        Ok(
            if let Some(user_id) = self
                .require_store()?
                .find_user_id_by_token_fresh(token_id)
                .await?
            {
                RequestRateSubject::user(&user_id)
            } else {
                RequestRateSubject::token(token_id)
            },
        )
    }

    async fn resolve_subjects_for_tokens(
        &self,
        token_ids: &[String],
    ) -> Result<HashMap<String, RequestRateSubject>, ProxyError> {
        let bindings = self
            .require_store()?
            .list_user_bindings_for_tokens(token_ids)
            .await?;
        Ok(token_ids
            .iter()
            .map(|token_id| {
                let subject = bindings
                    .get(token_id)
                    .map(|user_id| RequestRateSubject::user(user_id))
                    .unwrap_or_else(|| RequestRateSubject::token(token_id));
                (token_id.clone(), subject)
            })
            .collect())
    }
}

impl UserBusinessCallCounts {
    fn total_count(&self) -> i64 {
        self.success_count + self.failure_count
    }

    fn record(&mut self, outcome: UserBusinessCallOutcome) {
        match outcome {
            UserBusinessCallOutcome::Success => self.success_count += 1,
            UserBusinessCallOutcome::Failure => self.failure_count += 1,
        }
    }

    fn add(&mut self, other: &Self) {
        self.success_count = self.success_count.saturating_add(other.success_count);
        self.failure_count = self.failure_count.saturating_add(other.failure_count);
    }

    fn add_from_events(&mut self, events: &[UserBusinessCallEvent], start: i64, end: i64) {
        for event in events
            .iter()
            .filter(|event| event.created_at >= start && event.created_at < end)
        {
            self.record(event.outcome);
        }
    }
}

impl UserBusinessCallSeriesData {
    fn count_between(&self, start: i64, end: i64) -> UserBusinessCallCounts {
        let mut counts = UserBusinessCallCounts::default();
        // The exact one-hour tail in `raw_events` covers partially overlapping
        // edge buckets. Aggregated five-minute buckets are only safe to add
        // when wholly contained, otherwise they would include pre-window data.
        for (bucket_start, bucket_counts) in self.buckets.range(start..end) {
            let bucket_end = bucket_start.saturating_add(SECS_PER_FIVE_MINUTES);
            if *bucket_start >= start && bucket_end <= end {
                counts.add(bucket_counts);
            }
        }
        counts.add_from_events(&self.raw_events, start, end);
        counts
    }
}

impl UserBusinessCallEnforcementCounts {
    fn total_count(&self) -> i64 {
        self.completed
            .total_count()
            .saturating_add(self.reservation_count)
    }
}

impl UserBusinessCalls1hWindow {
    const WINDOW_MINUTES: i64 = 60;
    const ROLLING_WINDOW_SECS: i64 = SECS_PER_HOUR;
    const RETENTION_SECS: i64 = 25 * SECS_PER_HOUR;
    const RESERVATION_TTL_SECS: i64 = 5 * SECS_PER_MINUTE;

    pub(crate) fn new(store: Option<Arc<KeyStore>>, backend_time: BackendTime) -> Self {
        Self {
            store,
            backend: UserBusinessCalls1hBackend::Memory(Arc::new(
                MemoryUserBusinessCalls1hBackend::default(),
            )),
            window_minutes: Self::WINDOW_MINUTES,
            rolling_window_secs: Self::ROLLING_WINDOW_SECS,
            retention_secs: Self::RETENTION_SECS,
            backend_time,
        }
    }

    fn require_store(&self) -> Result<&Arc<KeyStore>, ProxyError> {
        self.store.as_ref().ok_or(ProxyError::StoreUnavailable)
    }

    pub(crate) async fn backfill_recent(&self) -> Result<(), ProxyError> {
        // Listener startup may overlap with a short control write. Keep this
        // read-only cache warm-up recoverable instead of surfacing a transient
        // SQLite lock as a final startup error.
        let retry_deadline = self
            .backend_time
            .instant_now()
            .checked_add(Duration::from_secs(15))
            .unwrap_or_else(Instant::now);
        let mut retry_attempt = 0;
        loop {
            match self.backfill_recent_impl().await {
                Ok(()) => return Ok(()),
                Err(err)
                    if sleep_before_sqlite_transient_read_retry(
                        &self.backend_time,
                        "user business calls backfill",
                        retry_attempt,
                        retry_deadline,
                        &err,
                    )
                    .await =>
                {
                    self.backend.abort_backfill().await;
                    retry_attempt += 1;
                }
                Err(err) => {
                    self.backend.abort_backfill().await;
                    return Err(err);
                }
            }
        }
    }

    /// PostgreSQL twin of [`Self::backfill_recent_impl`]. `INDEXED BY` and `?` placeholders are
    /// SQLite-only, so the scan is spelled out separately rather than shared.
    async fn backfill_recent_impl_pg(&self) -> Result<(), ProxyError> {
        let now_ts = self.backend_time.now_ts();
        let since_ts = now_ts.saturating_sub(self.retention_secs);
        let upper_bound_request_log_id = sqlx::query_scalar::<_, i64>(
            "SELECT COALESCE(MAX(id), 0) FROM observability.request_logs",
        )
        .fetch_one(self.require_store()?.pg()?)
        .await?;
        if upper_bound_request_log_id == 0 {
            self.backend
                .replace_from_backfill(&[], upper_bound_request_log_id, now_ts, self.retention_secs)
                .await;
            return Ok(());
        }
        self.backend
            .begin_backfill(upper_bound_request_log_id, now_ts, self.retention_secs)
            .await;
        let mut cursor_created_at = since_ts.saturating_sub(1);
        let mut cursor_id = 0_i64;
        loop {
            let rows = sqlx::query(
                r#"
                SELECT id, request_user_id, created_at, result_status
                FROM observability.request_logs
                WHERE created_at >= $1
                  AND request_user_id IS NOT NULL
                  AND counts_business_quota = 1
                  AND result_status != $2
                  AND upstream_operation IS NOT NULL
                  AND (created_at > $3 OR (created_at = $4 AND id > $5))
                  AND id <= $6
                ORDER BY created_at ASC, id ASC
                LIMIT 500
                "#,
            )
            .bind(since_ts)
            .bind(OUTCOME_QUOTA_EXHAUSTED)
            .bind(cursor_created_at)
            .bind(cursor_created_at)
            .bind(cursor_id)
            .bind(upper_bound_request_log_id)
            .fetch_all(self.require_store()?.pg()?)
            .await?;
            if rows.is_empty() {
                break;
            }
            if let Some(row) = rows.last() {
                cursor_created_at = row
                    .try_get::<i64, _>("created_at")
                    .unwrap_or(cursor_created_at);
                cursor_id = row.try_get::<i64, _>("id").unwrap_or(cursor_id);
            }
            let events = rows
                .into_iter()
                .filter_map(|row| {
                    let request_log_id = row.try_get::<i64, _>("id").ok();
                    let user_id = row.try_get::<String, _>("request_user_id").ok()?;
                    let created_at = row.try_get::<i64, _>("created_at").ok()?;
                    let result_status = row.try_get::<String, _>("result_status").ok()?;
                    let outcome = if result_status == OUTCOME_SUCCESS {
                        UserBusinessCallOutcome::Success
                    } else {
                        UserBusinessCallOutcome::Failure
                    };
                    Some(UserBusinessCalls1hBackfillRow {
                        request_log_id,
                        user_id,
                        created_at,
                        outcome,
                    })
                })
                .collect::<Vec<_>>();
            self.backend
                .append_backfill_page(&events, now_ts, self.retention_secs)
                .await;
        }
        self.backend
            .finish_backfill(now_ts, self.retention_secs)
            .await;
        Ok(())
    }

    async fn backfill_recent_impl(&self) -> Result<(), ProxyError> {
        self.backfill_recent_impl_pg().await
    }

    pub(crate) async fn record_event(
        &self,
        user_id: &str,
        request_log_id: Option<i64>,
        created_at: i64,
        outcome: UserBusinessCallOutcome,
    ) {
        self.backend
            .record_event(
                user_id,
                UserBusinessCallEvent {
                    request_log_id,
                    created_at,
                    outcome,
                },
                self.backend_time.now_ts(),
                self.retention_secs,
            )
            .await;
    }

    pub(crate) async fn snapshot_for_users(
        &self,
        user_ids: &[String],
    ) -> HashMap<String, BusinessCalls1hSummary> {
        if user_ids.is_empty() {
            return HashMap::new();
        }
        let now_ts = self.backend_time.now_ts();
        let counts = self
            .backend
            .snapshot_many(
                user_ids,
                now_ts,
                self.rolling_window_secs,
                self.retention_secs,
            )
            .await;
        user_ids
            .iter()
            .map(|user_id| {
                let counts = counts.get(user_id).cloned().unwrap_or_default();
                (
                    user_id.clone(),
                    BusinessCalls1hSummary {
                        success_count: counts.success_count,
                        failure_count: counts.failure_count,
                        total_count: counts.total_count(),
                        limit: 0,
                        window_minutes: self.window_minutes,
                    },
                )
            })
            .collect()
    }

    async fn enforcement_summary_for_user(
        &self,
        user_id: &str,
        limit: i64,
    ) -> BusinessCalls1hSummary {
        let now_ts = self.backend_time.now_ts();
        let counts = self
            .backend
            .enforcement_counts(
                user_id,
                now_ts,
                self.rolling_window_secs,
                self.retention_secs,
                Self::RESERVATION_TTL_SECS,
            )
            .await;
        BusinessCalls1hSummary {
            success_count: counts.completed.success_count,
            failure_count: counts.completed.failure_count,
            total_count: counts.total_count(),
            limit: limit.max(0),
            window_minutes: self.window_minutes,
        }
    }

    pub(crate) async fn reserve_for_user(
        &self,
        user_id: &str,
        limit: i64,
    ) -> BusinessCalls1hReservationOutcome {
        self.backend
            .reserve(
                user_id,
                UserBusinessCallReserveRequest {
                    now_ts: self.backend_time.now_ts(),
                    limit,
                    window_minutes: self.window_minutes,
                    rolling_window_secs: self.rolling_window_secs,
                    retention_secs: self.retention_secs,
                    reservation_ttl_secs: Self::RESERVATION_TTL_SECS,
                },
            )
            .await
    }

    pub(crate) async fn finalize_reservation(
        &self,
        reservation: UserBusinessCallReservation,
        request_log_id: Option<i64>,
        outcome: UserBusinessCallOutcome,
    ) {
        self.backend
            .finalize_reservation(
                reservation,
                request_log_id,
                outcome,
                self.backend_time.now_ts(),
                self.retention_secs,
                Self::RESERVATION_TTL_SECS,
            )
            .await;
    }

    pub(crate) async fn release_reservation(&self, reservation: UserBusinessCallReservation) {
        self.backend
            .release_reservation(
                reservation,
                self.backend_time.now_ts(),
                self.retention_secs,
                Self::RESERVATION_TTL_SECS,
            )
            .await;
    }

    pub(crate) async fn usage_series(&self, user_id: &str) -> Vec<AdminUserBusinessCalls1hPoint> {
        let now_ts = self.backend_time.now_ts();
        let current_bucket_start = now_ts - now_ts.rem_euclid(SECS_PER_FIVE_MINUTES);
        let start = current_bucket_start - 287 * SECS_PER_FIVE_MINUTES;
        let bucket_starts: Vec<i64> = (0..288)
            .map(|index| start + index * SECS_PER_FIVE_MINUTES)
            .collect();
        let series = self
            .backend
            .series_data_for_user(user_id, now_ts, self.retention_secs)
            .await;
        if bucket_starts.is_empty() {
            return Vec::new();
        }

        let coverage_floor = now_ts.saturating_sub(self.retention_secs);
        let mut points = Vec::with_capacity(bucket_starts.len());
        for (index, bucket_start) in bucket_starts.iter().copied().enumerate() {
            let bucket_end = bucket_start + SECS_PER_FIVE_MINUTES;
            let pressure_at = if index + 1 == bucket_starts.len() {
                now_ts
            } else {
                bucket_end
            };
            let mut bars = series
                .buckets
                .get(&bucket_start)
                .cloned()
                .unwrap_or_default();
            bars.add_from_events(&series.raw_events, bucket_start, bucket_end);
            let rolling_end = if index + 1 == bucket_starts.len() {
                now_ts.saturating_add(1)
            } else {
                pressure_at
            };
            let rolling = series.count_between(
                pressure_at.saturating_sub(self.rolling_window_secs),
                rolling_end,
            );
            let has_coverage = bucket_start >= coverage_floor;
            points.push(AdminUserBusinessCalls1hPoint {
                bucket_start,
                display_bucket_start: None,
                bars: AdminUserBusinessCalls1hBarsPoint {
                    success: has_coverage.then_some(bars.success_count),
                    failure: has_coverage.then_some(bars.failure_count),
                },
                pressure: has_coverage.then_some(rolling.total_count()),
                limit_value: None,
            });
        }
        points
    }

    pub(crate) async fn current_distribution(&self) -> Vec<CurrentUserBusinessCalls1hRow> {
        let now_ts = self.backend_time.now_ts();
        self.backend
            .snapshot_all(now_ts, self.rolling_window_secs, self.retention_secs)
            .await
            .into_iter()
            .map(|(user_id, counts)| CurrentUserBusinessCalls1hRow { user_id, counts })
            .collect()
    }
}

impl TavilyProxy {
    /// Test-only admission escape used by suites that assert deferral behaviour.
    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    pub fn disable_test_admission_bypass_for_test(&self) {
        // PostgreSQL admission is never bypassed; there is nothing to disable.
    }

    #[cfg(test)]
    pub(crate) fn enable_controlled_reconciliation_retry_for_test(&self) {
        self.reconciliation_controlled_retry
            .store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn controlled_reconciliation_retry_enabled(&self) -> bool {
        self.reconciliation_controlled_retry.load(Ordering::Relaxed)
    }

    #[cfg(not(test))]
    pub(crate) fn controlled_reconciliation_retry_enabled(&self) -> bool {
        false
    }
    async fn business_calls_1h_limit_verdict_for_subject(
        &self,
        subject: &QuotaSubject,
    ) -> Result<Option<BusinessCalls1hLimitVerdict>, ProxyError> {
        let QuotaSubject::Account(user_id) = subject else {
            return Ok(None);
        };
        let limit = self.business_calls_1h_limit_for_account(user_id).await?;
        let summary = self
            .user_business_calls_1h_window
            .enforcement_summary_for_user(user_id, limit)
            .await;
        Ok(Some(BusinessCalls1hLimitVerdict::new(summary)))
    }

    /// Effective 1h business-call limit for a billed account. Core reads the value the
    /// control plane wrote into the snapshot; control/all keep resolving it from the store.
    async fn business_calls_1h_limit_for_account(&self, user_id: &str) -> Result<i64, ProxyError> {
        if let Some(core) = self.core_runtime() {
            if core.account_entry(user_id).is_none() {
                return Ok(0);
            }
            return Ok(core
                .account_business_calls_1h_limit(user_id)
                .unwrap_or_else(crate::effective_token_hourly_limit));
        }
        Ok(self
            .store()?
            .resolve_account_quota_resolution(user_id)
            .await?
            .effective
            .business_calls_1h_limit
            .max(0))
    }

    /// Resolves the quota subject for a token without touching the store in core.
    async fn quota_subject_for_token(&self, token_id: &str) -> Result<QuotaSubject, ProxyError> {
        if let Some(core) = self.core_runtime() {
            if core.snapshot().is_none() {
                return Err(ProxyError::StoreUnavailable);
            }
            if let Some(user_id) = core.token_account_id(token_id) {
                return Ok(QuotaSubject::Account(user_id));
            }
            if core.token_entry(token_id).is_none() {
                return Err(ProxyError::QuotaDataMissing {
                    reason: format!("token {token_id} is missing from the snapshot"),
                });
            }
            return Ok(QuotaSubject::Token(token_id.to_string()));
        }
        self.token_quota.resolve_subject(token_id).await
    }

    pub async fn peek_token_business_calls_1h_limit(
        &self,
        token_id: &str,
    ) -> Result<Option<BusinessCalls1hLimitVerdict>, ProxyError> {
        let subject = self.quota_subject_for_token(token_id).await?;
        self.business_calls_1h_limit_verdict_for_subject(&subject)
            .await
    }

    pub async fn peek_token_business_calls_1h_limit_for_subject(
        &self,
        billing_subject: &str,
    ) -> Result<Option<BusinessCalls1hLimitVerdict>, ProxyError> {
        let subject = QuotaSubject::from_billing_subject(billing_subject)?;
        self.business_calls_1h_limit_verdict_for_subject(&subject)
            .await
    }

    async fn reserve_business_calls_1h_limit_for_subject(
        &self,
        subject: &QuotaSubject,
    ) -> Result<BusinessCalls1hReservationOutcome, ProxyError> {
        let QuotaSubject::Account(user_id) = subject else {
            return Ok(BusinessCalls1hReservationOutcome::NotApplicable);
        };
        let limit = self.business_calls_1h_limit_for_account(user_id).await?;
        Ok(self
            .user_business_calls_1h_window
            .reserve_for_user(user_id, limit)
            .await)
    }

    pub async fn reserve_token_business_calls_1h_limit(
        &self,
        token_id: &str,
    ) -> Result<BusinessCalls1hReservationOutcome, ProxyError> {
        let subject = self.quota_subject_for_token(token_id).await?;
        self.reserve_business_calls_1h_limit_for_subject(&subject)
            .await
    }

    pub async fn reserve_token_business_calls_1h_limit_for_subject(
        &self,
        billing_subject: &str,
    ) -> Result<BusinessCalls1hReservationOutcome, ProxyError> {
        let subject = QuotaSubject::from_billing_subject(billing_subject)?;
        self.reserve_business_calls_1h_limit_for_subject(&subject)
            .await
    }

    pub async fn finalize_business_calls_1h_reservation_from_status(
        &self,
        reservation: Option<UserBusinessCallReservation>,
        result_status: &str,
        request_log_id: Option<i64>,
    ) {
        let Some(reservation) = reservation else {
            return;
        };
        if result_status == OUTCOME_QUOTA_EXHAUSTED {
            self.user_business_calls_1h_window
                .release_reservation(reservation)
                .await;
            return;
        }
        let outcome = if result_status == OUTCOME_SUCCESS {
            UserBusinessCallOutcome::Success
        } else {
            UserBusinessCallOutcome::Failure
        };
        self.user_business_calls_1h_window
            .finalize_reservation(reservation, request_log_id, outcome)
            .await;
    }

    pub async fn release_business_calls_1h_reservation(
        &self,
        reservation: Option<UserBusinessCallReservation>,
    ) {
        let Some(reservation) = reservation else {
            return;
        };
        self.user_business_calls_1h_window
            .release_reservation(reservation)
            .await;
    }
}

impl RequestRateLimitBackend {
    async fn check(
        &self,
        subject: &RequestRateSubject,
        now_ts: i64,
        request_limit: i64,
        window_minutes: i64,
        window_secs: i64,
    ) -> TokenHourlyRequestVerdict {
        match self {
            Self::Memory(backend) => {
                backend
                    .check(subject, now_ts, request_limit, window_minutes, window_secs)
                    .await
            }
        }
    }

    async fn snapshot_many(
        &self,
        subjects: &[RequestRateSubject],
        now_ts: i64,
        request_limit: i64,
        window_minutes: i64,
        window_secs: i64,
    ) -> HashMap<String, TokenHourlyRequestVerdict> {
        match self {
            Self::Memory(backend) => {
                backend
                    .snapshot_many(subjects, now_ts, request_limit, window_minutes, window_secs)
                    .await
            }
        }
    }

    async fn recent_timestamps(
        &self,
        subject: &RequestRateSubject,
        now_ts: i64,
        window_secs: i64,
    ) -> Vec<i64> {
        match self {
            Self::Memory(backend) => {
                backend
                    .recent_timestamps(subject, now_ts, window_secs)
                    .await
            }
        }
    }

    #[cfg(test)]
    async fn debug_subject_count(&self) -> usize {
        match self {
            Self::Memory(backend) => backend.debug_subject_count().await,
        }
    }

    #[cfg(test)]
    async fn debug_prune_idle_subjects(&self, now_ts: i64, window_secs: i64) {
        match self {
            Self::Memory(backend) => backend.debug_prune_idle_subjects(now_ts, window_secs).await,
        }
    }
}

impl UserBusinessCalls1hBackend {
    async fn begin_backfill(
        &self,
        upper_bound_request_log_id: i64,
        now_ts: i64,
        retention_secs: i64,
    ) {
        match self {
            Self::Memory(backend) => {
                backend
                    .begin_backfill(upper_bound_request_log_id, now_ts, retention_secs)
                    .await
            }
        }
    }

    async fn append_backfill_page(
        &self,
        rows: &[UserBusinessCalls1hBackfillRow],
        now_ts: i64,
        retention_secs: i64,
    ) {
        match self {
            Self::Memory(backend) => {
                backend
                    .append_backfill_page(rows, now_ts, retention_secs)
                    .await
            }
        }
    }

    async fn finish_backfill(&self, now_ts: i64, retention_secs: i64) {
        match self {
            Self::Memory(backend) => backend.finish_backfill(now_ts, retention_secs).await,
        }
    }

    async fn abort_backfill(&self) {
        match self {
            Self::Memory(backend) => backend.abort_backfill().await,
        }
    }

    async fn replace_from_backfill(
        &self,
        rows: &[UserBusinessCalls1hBackfillRow],
        upper_bound_request_log_id: i64,
        now_ts: i64,
        retention_secs: i64,
    ) {
        match self {
            Self::Memory(backend) => {
                backend
                    .replace_from_backfill(rows, upper_bound_request_log_id, now_ts, retention_secs)
                    .await
            }
        }
    }

    async fn record_event(
        &self,
        user_id: &str,
        event: UserBusinessCallEvent,
        now_ts: i64,
        retention_secs: i64,
    ) {
        match self {
            Self::Memory(backend) => {
                backend
                    .record_event(user_id, event, now_ts, retention_secs)
                    .await
            }
        }
    }

    async fn snapshot_many(
        &self,
        user_ids: &[String],
        now_ts: i64,
        rolling_window_secs: i64,
        retention_secs: i64,
    ) -> HashMap<String, UserBusinessCallCounts> {
        match self {
            Self::Memory(backend) => {
                backend
                    .snapshot_many(user_ids, now_ts, rolling_window_secs, retention_secs)
                    .await
            }
        }
    }

    async fn enforcement_counts(
        &self,
        user_id: &str,
        now_ts: i64,
        rolling_window_secs: i64,
        retention_secs: i64,
        reservation_ttl_secs: i64,
    ) -> UserBusinessCallEnforcementCounts {
        match self {
            Self::Memory(backend) => {
                backend
                    .enforcement_counts(
                        user_id,
                        now_ts,
                        rolling_window_secs,
                        retention_secs,
                        reservation_ttl_secs,
                    )
                    .await
            }
        }
    }

    async fn reserve(
        &self,
        user_id: &str,
        request: UserBusinessCallReserveRequest,
    ) -> BusinessCalls1hReservationOutcome {
        match self {
            Self::Memory(backend) => backend.reserve(user_id, request).await,
        }
    }

    async fn finalize_reservation(
        &self,
        reservation: UserBusinessCallReservation,
        request_log_id: Option<i64>,
        outcome: UserBusinessCallOutcome,
        now_ts: i64,
        retention_secs: i64,
        reservation_ttl_secs: i64,
    ) {
        match self {
            Self::Memory(backend) => {
                backend
                    .finalize_reservation(
                        reservation,
                        request_log_id,
                        outcome,
                        now_ts,
                        retention_secs,
                        reservation_ttl_secs,
                    )
                    .await
            }
        }
    }

    async fn release_reservation(
        &self,
        reservation: UserBusinessCallReservation,
        now_ts: i64,
        retention_secs: i64,
        reservation_ttl_secs: i64,
    ) {
        match self {
            Self::Memory(backend) => {
                backend
                    .release_reservation(reservation, now_ts, retention_secs, reservation_ttl_secs)
                    .await
            }
        }
    }

    async fn series_data_for_user(
        &self,
        user_id: &str,
        now_ts: i64,
        retention_secs: i64,
    ) -> UserBusinessCallSeriesData {
        match self {
            Self::Memory(backend) => {
                backend
                    .series_data_for_user(user_id, now_ts, retention_secs)
                    .await
            }
        }
    }

    async fn snapshot_all(
        &self,
        now_ts: i64,
        rolling_window_secs: i64,
        retention_secs: i64,
    ) -> HashMap<String, UserBusinessCallCounts> {
        match self {
            Self::Memory(backend) => {
                backend
                    .snapshot_all(now_ts, rolling_window_secs, retention_secs)
                    .await
            }
        }
    }
}

impl MemoryRequestRateLimitBackend {
    async fn check(
        &self,
        subject: &RequestRateSubject,
        now_ts: i64,
        request_limit: i64,
        window_minutes: i64,
        window_secs: i64,
    ) -> TokenHourlyRequestVerdict {
        if request_limit <= 0 {
            return TokenHourlyRequestVerdict::new(
                0,
                request_limit,
                window_minutes,
                subject.scope,
                window_secs.max(1),
            );
        }

        let mut state = self.state.lock().await;
        Self::maybe_gc(&mut state, now_ts, window_secs);
        let queue = state.entries.entry(subject.key.clone()).or_default();
        Self::prune_queue(queue, now_ts, window_secs);
        if (queue.len() as i64) >= request_limit {
            let retry_after_seconds = queue
                .front()
                .map(|oldest| (oldest + window_secs - now_ts).max(1))
                .unwrap_or(1);
            let used = queue.len() as i64;
            if queue.is_empty() {
                state.entries.remove(&subject.key);
            }
            return TokenHourlyRequestVerdict::new(
                used.saturating_add(1),
                request_limit,
                window_minutes,
                subject.scope,
                retry_after_seconds,
            );
        }

        queue.push_back(now_ts);
        let used = queue.len() as i64;
        TokenHourlyRequestVerdict::new(used, request_limit, window_minutes, subject.scope, 0)
    }

    async fn snapshot_many(
        &self,
        subjects: &[RequestRateSubject],
        now_ts: i64,
        request_limit: i64,
        window_minutes: i64,
        window_secs: i64,
    ) -> HashMap<String, TokenHourlyRequestVerdict> {
        let mut state = self.state.lock().await;
        Self::maybe_gc(&mut state, now_ts, window_secs);
        let mut verdicts = HashMap::new();
        let mut empty_keys = Vec::new();
        for subject in subjects {
            let (used, retry_after_seconds, should_remove) =
                if let Some(queue) = state.entries.get_mut(&subject.key) {
                    Self::prune_queue(queue, now_ts, window_secs);
                    let used = queue.len() as i64;
                    let retry_after_seconds = if used >= request_limit {
                        queue
                            .front()
                            .map(|oldest| (oldest + window_secs - now_ts).max(1))
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    (used, retry_after_seconds, queue.is_empty())
                } else {
                    (0, 0, false)
                };
            if should_remove {
                empty_keys.push(subject.key.clone());
            }
            verdicts.insert(
                subject.key.clone(),
                TokenHourlyRequestVerdict::new(
                    used,
                    request_limit,
                    window_minutes,
                    subject.scope,
                    retry_after_seconds,
                ),
            );
        }
        for key in empty_keys {
            state.entries.remove(&key);
        }
        verdicts
    }

    fn maybe_gc(state: &mut MemoryRequestRateLimitState, now_ts: i64, window_secs: i64) {
        if now_ts < state.next_gc_at {
            return;
        }
        state.entries.retain(|_, queue| {
            Self::prune_queue(queue, now_ts, window_secs);
            !queue.is_empty()
        });
        state.next_gc_at = now_ts.saturating_add(window_secs.max(60));
    }

    fn prune_queue(queue: &mut VecDeque<i64>, now_ts: i64, window_secs: i64) {
        let expires_at = now_ts - window_secs;
        while queue
            .front()
            .is_some_and(|timestamp| *timestamp <= expires_at)
        {
            queue.pop_front();
        }
    }

    async fn recent_timestamps(
        &self,
        subject: &RequestRateSubject,
        now_ts: i64,
        window_secs: i64,
    ) -> Vec<i64> {
        let mut state = self.state.lock().await;
        Self::maybe_gc(&mut state, now_ts, window_secs);
        let Some(queue) = state.entries.get_mut(&subject.key) else {
            return Vec::new();
        };
        Self::prune_queue(queue, now_ts, window_secs);
        let values = queue.iter().copied().collect();
        if queue.is_empty() {
            state.entries.remove(&subject.key);
        }
        values
    }

    #[cfg(test)]
    async fn debug_subject_count(&self) -> usize {
        self.state.lock().await.entries.len()
    }

    #[cfg(test)]
    async fn debug_prune_idle_subjects(&self, now_ts: i64, window_secs: i64) {
        let mut state = self.state.lock().await;
        state.next_gc_at = 0;
        Self::maybe_gc(&mut state, now_ts, window_secs);
    }
}

#[cfg(test)]
mod store_optional_shell_tests {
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
}

#[cfg(test)]
mod core_data_plane_tests {
    use super::*;
    use crate::core::cache::{CONFIG_SCHEMA_VERSION, SnapshotSource, compute_config_hash, rfc3339};
    use crate::core::{CoreRuntime, CoreRuntimeConfig};
    use axum::http::{HeaderMap, HeaderValue};
    use hikari_protocol::{
        ConfigAccount, ConfigSnapshot, ConfigToken, PROTOCOL_VERSION, ScopeMode,
    };

    const CORE_TOKEN_ID: &str = "tok1";
    const CORE_TOKEN_SECRET: &str = "th-tok1-secret";

    fn core_snapshot(now: i64) -> ConfigSnapshot {
        let mut snapshot = ConfigSnapshot {
            protocol_version: PROTOCOL_VERSION,
            config_schema_version: CONFIG_SCHEMA_VERSION,
            revision: 1,
            issued_at: rfc3339(now - 10),
            refresh_after: rfc3339(now + 300),
            expires_at: rfc3339(now + 1_800),
            signature: None,
            features: vec!["mcp".to_string(), "http_tavily".to_string()],
            lease_policy: hikari_protocol::LeasePolicy {
                grant_block_credits: 10,
                grant_block_raw_requests: 10,
                grant_block_business_calls: 10,
                lease_ttl_secs: 600,
                control_timeout_ms: 150,
            },
            tokens: vec![ConfigToken {
                id: CORE_TOKEN_ID.to_string(),
                secret_sha256: format!("sha256:{:x}", Sha256::digest(CORE_TOKEN_SECRET.as_bytes())),
                enabled: true,
                user_id: None,
                scope_mode: ScopeMode::Limited,
                limits: None,
            }],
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
        snapshot
    }

    fn rehash(snapshot: &mut ConfigSnapshot) {
        snapshot.config_hash = compute_config_hash(snapshot);
    }

    fn bound_account(enabled: bool, business_calls_1h: i64) -> ConfigAccount {
        ConfigAccount {
            id: "usr1".to_string(),
            enabled,
            scope_mode: ScopeMode::Limited,
            limits: Some(serde_json::json!({"business_calls_1h": business_calls_1h})),
        }
    }

    async fn core_proxy(
        mut snapshot: ConfigSnapshot,
    ) -> (TavilyProxy, Arc<CoreRuntime>, tempfile::TempDir) {
        let now = chrono::Utc::now().timestamp();
        snapshot.issued_at = rfc3339(now - 10);
        snapshot.refresh_after = rfc3339(now + 300);
        snapshot.expires_at = rfc3339(now + 1_800);
        rehash(&mut snapshot);
        let dir = tempfile::tempdir().expect("create core state dir");
        let runtime = CoreRuntime::open(CoreRuntimeConfig::offline(
            dir.path().to_path_buf(),
            "core-data-plane-test",
        ))
        .expect("open offline core runtime");
        let raw = serde_json::to_vec(&snapshot).expect("snapshot json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply snapshot");
        let proxy = TavilyProxy::for_core(
            "https://api.tavily.com",
            TavilyProxyOptions::from_database_path("unused.db"),
            runtime.clone(),
        )
        .await
        .expect("assemble the core shell");
        (proxy, runtime, dir)
    }

    #[tokio::test]
    async fn core_spools_terminal_attempts_and_key_health() {
        use crate::models::{ApiKeyLease, AttemptAnalysis, KeyEffect, KeyHealthAction};
        use axum::http::{Method, StatusCode};

        let now = chrono::Utc::now().timestamp();
        let (proxy, runtime, _dir) = core_proxy(core_snapshot(now)).await;

        proxy
            .record_token_attempt(
                CORE_TOKEN_ID,
                &Method::POST,
                "/api/tavily/search",
                None,
                Some(200),
                None,
                true,
                "success",
                None,
            )
            .await
            .expect("record token attempt");
        proxy
            .record_local_request_log_without_key(
                None,
                &Method::POST,
                "/mcp",
                None,
                StatusCode::OK,
                None,
                b"{}",
                b"{}",
                "success",
                None,
                &[],
                &[],
                None,
            )
            .await
            .expect("record local request log");
        let lease = ApiKeyLease {
            id: "key1".to_string(),
            secret: "sk-secret".to_string(),
        };
        let analysis = AttemptAnalysis {
            status: crate::OUTCOME_ERROR,
            tavily_status_code: Some(432),
            key_health_action: KeyHealthAction::MarkExhausted,
            failure_kind: None,
            key_effect: KeyEffect::none(),
            api_key_id: Some("key1".to_string()),
        };
        proxy
            .reconcile_key_health(&lease, "/api/tavily/search", &analysis, None)
            .await
            .expect("reconcile key health");

        let records = runtime.spool().replay().expect("replay spool");
        assert_eq!(records.len(), 3, "token, attempt, and key health events");
        let token_event = records
            .iter()
            .find_map(|record| match &record.event {
                hikari_protocol::UsageEvent::RequestEvent(event) if event.attempts.is_empty() => {
                    Some(event)
                }
                _ => None,
            })
            .expect("token event");
        assert_eq!(token_event.token_id.as_deref(), Some(CORE_TOKEN_ID));
        assert_eq!(token_event.request_kind.as_deref(), Some("api:search"));
        let attempt_event = records
            .iter()
            .find_map(|record| match &record.event {
                hikari_protocol::UsageEvent::RequestEvent(event) if !event.attempts.is_empty() => {
                    Some(event)
                }
                _ => None,
            })
            .expect("attempt event");
        assert_eq!(attempt_event.attempts.len(), 1);
        assert!(attempt_event.attempts[0].key_id.is_empty());
        let health = records
            .iter()
            .find_map(|record| match &record.event {
                hikari_protocol::UsageEvent::KeyHealth(event) => Some(event),
                _ => None,
            })
            .expect("key health event");
        assert_eq!(health.key_id, "key1");
        assert_eq!(health.outcome, crate::core::KEY_HEALTH_MARKED_EXHAUSTED);
        assert_eq!(health.scope.as_deref(), Some("quota"));
    }

    #[tokio::test]
    async fn core_auth_follows_the_snapshot_account_state() {
        let now = chrono::Utc::now().timestamp();

        let mut enabled = core_snapshot(now);
        enabled.tokens[0].user_id = Some("usr1".to_string());
        enabled.accounts = vec![bound_account(true, 10)];
        let (proxy, _, _dir) = core_proxy(enabled).await;
        assert!(
            proxy
                .validate_access_token(CORE_TOKEN_SECRET)
                .await
                .expect("core auth"),
            "an enabled bound account authenticates its token"
        );

        let mut disabled = core_snapshot(now);
        disabled.tokens[0].user_id = Some("usr1".to_string());
        disabled.accounts = vec![bound_account(false, 10)];
        let (proxy, _, _dir) = core_proxy(disabled).await;
        assert!(
            !proxy
                .validate_access_token(CORE_TOKEN_SECRET)
                .await
                .expect("core auth"),
            "a disabled bound account rejects its token"
        );

        let mut missing = core_snapshot(now);
        missing.tokens[0].user_id = Some("usr1".to_string());
        let (proxy, _, _dir) = core_proxy(missing).await;
        assert!(
            !proxy
                .validate_access_token(CORE_TOKEN_SECRET)
                .await
                .expect("core auth"),
            "a bound token whose account is missing fails closed"
        );

        let (proxy, _, _dir) = core_proxy(core_snapshot(now)).await;
        assert!(
            proxy
                .validate_access_token(CORE_TOKEN_SECRET)
                .await
                .expect("core auth"),
            "an unbound token needs no account"
        );
        assert!(
            !proxy
                .validate_access_token("th-tok1-wrong-secret")
                .await
                .expect("core auth"),
            "a wrong secret never authenticates"
        );
    }

    #[tokio::test]
    async fn core_hourly_requests_use_the_snapshot_limit_and_local_window() {
        let now = chrono::Utc::now().timestamp();
        let mut snapshot = core_snapshot(now);
        snapshot.tokens[0].limits = Some(serde_json::json!({"raw_requests_hour": 1}));
        let (proxy, _, _dir) = core_proxy(snapshot).await;

        let first = proxy
            .check_token_hourly_requests(CORE_TOKEN_ID)
            .await
            .expect("first request");
        assert!(first.allowed, "the first request fits the snapshot limit");
        assert_eq!(first.hourly_limit, 1, "the snapshot limit wins over env");

        let second = proxy
            .check_token_hourly_requests(CORE_TOKEN_ID)
            .await
            .expect("second request");
        assert!(
            !second.allowed,
            "the rolling local window rejects the second"
        );
    }

    #[tokio::test]
    async fn core_business_calls_use_the_snapshot_limit_and_local_window() {
        let now = chrono::Utc::now().timestamp();
        let mut snapshot = core_snapshot(now);
        snapshot.tokens[0].user_id = Some("usr1".to_string());
        snapshot.tokens[0].scope_mode = ScopeMode::Unlimited;
        snapshot.accounts = vec![bound_account(true, 1)];
        let (proxy, _, _dir) = core_proxy(snapshot).await;

        let peek = proxy
            .peek_token_business_calls_1h_limit(CORE_TOKEN_ID)
            .await
            .expect("peek business calls")
            .expect("a bound token has an account limit");
        assert_eq!(peek.summary.limit, 1);

        let first = proxy
            .reserve_token_business_calls_1h_limit(CORE_TOKEN_ID)
            .await
            .expect("first reservation");
        let BusinessCalls1hReservationOutcome::Reserved(first) = first else {
            panic!("the first business call fits the limit");
        };
        let second = proxy
            .reserve_token_business_calls_1h_limit(CORE_TOKEN_ID)
            .await
            .expect("second reservation");
        assert!(
            matches!(second, BusinessCalls1hReservationOutcome::Denied(_)),
            "the live reservation counts against the 1h window"
        );

        proxy
            .release_business_calls_1h_reservation(Some(first))
            .await;
        let third = proxy
            .reserve_token_business_calls_1h_limit(CORE_TOKEN_ID)
            .await
            .expect("third reservation");
        let BusinessCalls1hReservationOutcome::Reserved(third) = third else {
            panic!("releasing the reservation frees the window");
        };
        proxy
            .finalize_business_calls_1h_reservation_from_status(Some(third), "success", None)
            .await;

        let peek = proxy
            .peek_token_business_calls_1h_limit(CORE_TOKEN_ID)
            .await
            .expect("peek after finalize")
            .expect("a bound token has an account limit");
        assert_eq!(peek.summary.total_count, 1);
    }

    #[tokio::test]
    async fn core_quota_preflight_dispatches_billing_subject_prefixes() {
        let now = chrono::Utc::now().timestamp();
        let mut snapshot = core_snapshot(now);
        snapshot.tokens[0].user_id = Some("usr1".to_string());
        snapshot.tokens[0].scope_mode = ScopeMode::Unlimited;
        snapshot.accounts = vec![bound_account(true, 10)];
        let (proxy, _, _dir) = core_proxy(snapshot).await;

        for subject in ["account:usr1", "token:tok1"] {
            let verdict = proxy
                .peek_token_quota_for_subject(subject)
                .await
                .unwrap_or_else(|error| panic!("{subject} must dispatch in core: {error}"));
            assert!(
                !verdict.allowed,
                "the offline journal has no credits for {subject}"
            );
        }
        let error = proxy
            .peek_token_quota_for_subject("usr1")
            .await
            .expect_err("a billing subject needs its prefix");
        assert!(
            matches!(error, ProxyError::QuotaDataMissing { .. }),
            "an unprefixed subject is rejected, got {error:?}"
        );
    }

    #[tokio::test]
    async fn core_project_id_header_derives_from_the_snapshot() {
        let now = chrono::Utc::now().timestamp();
        let mut fixed = core_snapshot(now);
        fixed.settings = serde_json::json!({
            "upstream_project_id_mode": "fixed",
            "upstream_project_id_fixed_value": "proj-fixed",
        });
        let (proxy, _, _dir) = core_proxy(fixed).await;
        let mut sanitized = crate::SanitizedHeaders {
            headers: HeaderMap::new(),
            forwarded: Vec::new(),
            dropped: Vec::new(),
        };
        let project_id = proxy
            .apply_upstream_project_id_header(
                &mut sanitized,
                &HeaderMap::new(),
                Some(CORE_TOKEN_ID),
            )
            .await
            .expect("fixed project id");
        assert_eq!(project_id.as_deref(), Some("proj-fixed"));
        assert_eq!(
            sanitized
                .headers
                .get("x-project-id")
                .and_then(|value| value.to_str().ok()),
            Some("proj-fixed")
        );

        let mut derived = core_snapshot(now);
        derived.settings = serde_json::json!({"upstream_project_id_mode": "accessToken"});
        let (mut proxy, runtime, _dir) = core_proxy(derived).await;
        let (clock, _manual) = BackendTime::manual_from_ts(now);
        proxy.backend_time = clock;
        let period = crate::upstream_privacy::business_period_for_timestamp(now);
        let expected = runtime
            .derive_upstream_project_id(CORE_TOKEN_ID, &period.code)
            .expect("snapshot derivation");
        let mut sanitized = crate::SanitizedHeaders {
            headers: HeaderMap::new(),
            forwarded: Vec::new(),
            dropped: Vec::new(),
        };
        let project_id = proxy
            .apply_upstream_project_id_header(
                &mut sanitized,
                &HeaderMap::new(),
                Some(CORE_TOKEN_ID),
            )
            .await
            .expect("derived project id");
        assert_eq!(project_id.as_deref(), Some(expected.as_str()));
        assert!(!expected.is_empty(), "the derived id is a non-empty HMAC");

        let mut passthrough = core_snapshot(now);
        passthrough.settings = serde_json::json!({"upstream_project_id_mode": "passthrough"});
        let (proxy, _, _dir) = core_proxy(passthrough).await;
        let mut original = HeaderMap::new();
        original.insert("x-project-id", HeaderValue::from_static("caller-project"));
        let mut sanitized = crate::SanitizedHeaders {
            headers: HeaderMap::new(),
            forwarded: Vec::new(),
            dropped: Vec::new(),
        };
        let project_id = proxy
            .apply_upstream_project_id_header(&mut sanitized, &original, Some(CORE_TOKEN_ID))
            .await
            .expect("passthrough project id");
        assert_eq!(project_id.as_deref(), Some("caller-project"));
    }

    #[tokio::test]
    async fn core_mcp_sessions_live_in_the_local_cache() {
        let now = chrono::Utc::now().timestamp();
        let (proxy, core, _dir) = core_proxy(core_snapshot(now)).await;
        let session_id = "session-1";
        proxy
            .create_or_replace_mcp_session_record(
                session_id,
                Some("upstream-1"),
                Some("key-1"),
                Some(CORE_TOKEN_ID),
                None,
                Some("2025-06-18"),
                None,
                MCP_GATEWAY_MODE_UPSTREAM,
                MCP_EXPERIMENT_VARIANT_CONTROL,
                None,
                None,
                None,
            )
            .await
            .expect("session record");

        let session = proxy
            .get_active_mcp_session(session_id, Some(CORE_TOKEN_ID))
            .await
            .expect("lookup")
            .expect("session");
        assert_eq!(session.upstream_key_id.as_deref(), Some("key-1"));
        assert_eq!(
            proxy
                .latest_active_mcp_session_for_token(CORE_TOKEN_ID)
                .await
                .expect("latest")
                .expect("session")
                .proxy_session_id,
            session_id
        );
        assert!(
            proxy
                .token_has_active_non_rebalance_mcp_session(CORE_TOKEN_ID)
                .await
                .expect("non rebalance")
        );
        assert!(
            proxy
                .token_has_active_mcp_session(CORE_TOKEN_ID)
                .await
                .expect("has active")
        );
        assert_eq!(
            proxy
                .active_upstream_mcp_session_count()
                .await
                .expect("count"),
            1
        );

        proxy
            .touch_mcp_session(session_id, Some("2025-06-18"), Some("event-2"))
            .await
            .expect("touch");
        proxy
            .mark_mcp_session_rate_limited(session_id, now + 30, Some("rate_limited"))
            .await
            .expect("mark");
        let limited = proxy
            .get_active_mcp_session(session_id, None)
            .await
            .expect("lookup")
            .expect("session");
        assert_eq!(limited.rate_limited_until, Some(now + 30));
        assert_eq!(limited.last_event_id.as_deref(), Some("event-2"));
        proxy
            .clear_mcp_session_rate_limit(session_id)
            .await
            .expect("clear");

        proxy
            .revoke_mcp_session(session_id, "pinned_key_unavailable")
            .await
            .expect("revoke");
        assert!(
            proxy
                .get_active_mcp_session(session_id, Some(CORE_TOKEN_ID))
                .await
                .expect("lookup")
                .is_none()
        );
        assert!(
            !proxy
                .token_has_active_mcp_session(CORE_TOKEN_ID)
                .await
                .expect("has active")
        );
        assert!(
            core.knows_mcp_session(session_id),
            "the tombstone blocks a later resolve from resurrecting the session"
        );
    }

    #[tokio::test]
    async fn core_research_affinity_round_trips_without_a_store() {
        let now = chrono::Utc::now().timestamp();
        let (proxy, core, _dir) = core_proxy(core_snapshot(now)).await;
        proxy
            .record_research_request_affinity("research-1", "key-1", CORE_TOKEN_ID)
            .await
            .expect("record");

        let (key_id, token_id, expires_at) = proxy
            .get_research_request_affinity("research-1")
            .await
            .expect("get")
            .expect("affinity");
        assert_eq!(key_id, "key-1");
        assert_eq!(token_id, CORE_TOKEN_ID);
        assert!(expires_at > now);
        assert!(
            proxy
                .is_research_request_owned_by("research-1", Some(CORE_TOKEN_ID))
                .await
                .expect("owner")
        );
        assert!(
            !proxy
                .is_research_request_owned_by("research-1", Some("other-token"))
                .await
                .expect("owner")
        );

        core.clear_affinity_cache();
        assert!(
            proxy
                .get_research_request_affinity("research-1")
                .await
                .expect("get")
                .is_none(),
            "an epoch clear drops the local research binding"
        );
    }

    #[tokio::test]
    async fn core_session_lookup_recovers_a_rebalance_binding_from_control() {
        use axum::extract::State;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        #[derive(Clone)]
        struct Mock(Arc<AtomicUsize>);

        async fn resolve(State(mock): State<Mock>) -> axum::Json<serde_json::Value> {
            mock.0.fetch_add(1, AtomicOrdering::SeqCst);
            axum::Json(serde_json::json!({
                "protocol_version": PROTOCOL_VERSION,
                "request_id": "r-1",
                "found": true,
                "key_id": "key-9",
                "binding_revision": 5,
                "expires_at": chrono::Utc::now().timestamp() + 600
            }))
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .route(
                "/internal/v1/affinity/resolve",
                axum::routing::post(resolve),
            )
            .with_state(Mock(calls.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock control");
        });

        let now = chrono::Utc::now().timestamp();
        let mut snapshot = core_snapshot(now);
        snapshot.issued_at = rfc3339(now - 10);
        snapshot.refresh_after = rfc3339(now + 300);
        snapshot.expires_at = rfc3339(now + 1_800);
        rehash(&mut snapshot);
        let dir = tempfile::tempdir().expect("create core state dir");
        let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), "core-recovery-test");
        config.control_url = Some(format!("http://{address}"));
        config.control_token = Some("secret".to_string());
        let runtime = CoreRuntime::open(config).expect("open core runtime");
        let raw = serde_json::to_vec(&snapshot).expect("snapshot json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply snapshot");
        let proxy = TavilyProxy::for_core(
            "https://api.tavily.com",
            TavilyProxyOptions::from_database_path("unused.db"),
            runtime,
        )
        .await
        .expect("assemble the core shell");

        let recovered = proxy
            .get_active_mcp_session("session-x", Some(CORE_TOKEN_ID))
            .await
            .expect("lookup")
            .expect("recovered session");
        assert_eq!(recovered.gateway_mode, MCP_GATEWAY_MODE_REBALANCE);
        assert_eq!(recovered.upstream_key_id.as_deref(), Some("key-9"));
        assert_eq!(recovered.auth_token_id.as_deref(), Some(CORE_TOKEN_ID));
        assert_eq!(recovered.upstream_session_id, None);

        let cached = proxy
            .get_active_mcp_session("session-x", Some(CORE_TOKEN_ID))
            .await
            .expect("lookup")
            .expect("cached session");
        assert_eq!(cached.proxy_session_id, "session-x");
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            1,
            "the recovered record is cached locally"
        );
    }
}
