//! Core role lifecycle: snapshot cache, control client, lease journal, spool, and the
//! background pull/heartbeat/upload loops. The core never starts control schedulers.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use hikari_protocol::{
    AffinityBinding, AffinityKind, AffinityObserveEvent, AffinityResolveRequest, BuildInfo,
    ConfigAccount, ConfigKey, ConfigSnapshot, ConfigToken, DesiredState, ErrorEnvelope, Heartbeat,
    HeartbeatPayload, HeartbeatResponse, HeartbeatType, LeasePolicy, LeaseScope, LeaseSettlement,
    LeaseSubject, LeaseSubjects, PROTOCOL_VERSION, QuotaAmounts, QuotaWindow, RegisterRequest,
    ScopeMode, SpoolSummary, UsageBatch, UsageBatchPayload, UsageBatchType, UsageEvent,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::affinity::{AffinityCache, AffinityEntry, kind_label};
use super::billing::{BillingBook, BillingSettleOutcome, PendingBilling};
use super::cache::{
    CONFIG_SCHEMA_VERSION, CachedSnapshot, SnapshotCache, SnapshotError, SnapshotSource, rfc3339,
};
use super::client::{ConfigFetch, ControlClient, ControlError, RegisterReply};
use super::crypto::{InstanceKey, read_json, write_json};
use super::lease::{
    DEFAULT_LEASE_JOURNAL_BYTES, LeaseDenial, LeaseManager, LeaseReservation, subjects_for_token,
};
use super::sessions::McpSessionCache;
use super::spool::{SpoolLimits, UsageSpool};
use crate::{
    MCP_EXPERIMENT_VARIANT_CONTROL, MCP_GATEWAY_MODE_REBALANCE, MCP_SESSION_RETENTION_SECS,
    McpSessionBinding,
};

const DEFAULT_HEARTBEAT_SECS: u64 = 15;
const DEFAULT_CONFIG_REFRESH_SECS: u64 = 30;
const DEFAULT_SPOOL_UPLOAD_SECS: u64 = 2;
const DEFAULT_SPOOL_MAX_EVENTS: usize = 1_000;
const DEFAULT_SPOOL_MAX_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_AFFINITY_TIMEOUT_MS: u64 = 150;
const INSTANCE_FILE: &str = "instance.json";
const CONFIG_DIR: &str = "config";
const SPOOL_DIR: &str = "spool/usage";

/// Key-health outcomes carried by `UsageEvent::KeyHealth`.
pub const KEY_HEALTH_MARKED_EXHAUSTED: &str = "marked_exhausted";
pub const KEY_HEALTH_RESTORED_ACTIVE: &str = "restored_active";
pub const KEY_HEALTH_LOW_QUOTA_DEPLETED: &str = "low_quota_depleted";
pub const KEY_HEALTH_QUARANTINED: &str = "quarantined";
pub const KEY_HEALTH_BACKOFF_SET: &str = "transient_backoff_set";
pub const KEY_HEALTH_BACKOFF_CLEARED: &str = "transient_backoff_cleared";

/// `RequestEvent.operational_class` values that are not terminal request logs.
pub const OPERATIONAL_CLASS_RECONCILIATION_USAGE: &str = "reconciliation_usage";
pub const OPERATIONAL_CLASS_RECONCILIATION_RESEARCH_TERMINAL: &str =
    "reconciliation_research_terminal";
pub const OPERATIONAL_CLASS_REBALANCE_AUDIT: &str = "rebalance_audit";
/// `RequestEvent.operational_class` for credits the local lease journal could not meter.
///
/// A terminal charge whose actual usage exceeds the reservation is first paid from the
/// remaining local capacity. When that capacity is short, the uncovered credits are
/// written to the usage spool as a durable IOU instead of being dropped: `credits`
/// carries the excess, `token_id` names the billed token, `account_id` names the bound
/// account when the charge belongs to account scope, and `request_id` carries the
/// reservation id. The control materializer charges it through the same usage counters
/// a lease settlement uses. This is the smallest existing wire shape: no protocol field
/// is added, and the event is never written as a request log.
pub const OPERATIONAL_CLASS_QUOTA_EXCESS_DEBT: &str = "quota_excess_debt";
const LEASE_DIR: &str = "leases";

#[derive(Debug, Clone)]
pub struct CoreRuntimeConfig {
    pub state_dir: PathBuf,
    pub instance_id: String,
    pub control_url: Option<String>,
    pub control_token: Option<String>,
    pub signing_key: Option<String>,
    pub state_key: Option<InstanceKey>,
    pub spool_limits: SpoolLimits,
    pub lease_journal_bytes: u64,
    pub version: String,
    pub build: BuildInfo,
    pub heartbeat_secs: u64,
    pub config_refresh_secs: u64,
    pub spool_upload_secs: u64,
}

impl CoreRuntimeConfig {
    pub fn from_env(node_id: &str) -> io::Result<Self> {
        let instance_id = env_non_empty("CORE_INSTANCE_ID")
            .or_else(|| {
                let trimmed = node_id.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            })
            .unwrap_or_else(|| format!("core-{}", std::process::id()));
        let state_dir = env_non_empty("CORE_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("data/core-state").join(&instance_id));
        let control_url =
            env_non_empty("CORE_CONTROL_URL").or_else(|| env_non_empty("TAVILY_CONTROL_URL"));
        Ok(Self {
            state_dir,
            instance_id,
            control_url,
            control_token: env_non_empty("CORE_CONTROL_TOKEN"),
            signing_key: env_non_empty("CORE_CONFIG_SIGNING_KEY"),
            state_key: None,
            spool_limits: SpoolLimits {
                segment_bytes: env_u64("CORE_SPOOL_SEGMENT_BYTES", 64 * 1024 * 1024, 1024),
                max_bytes: env_u64("CORE_SPOOL_MAX_BYTES", 8 * 1024 * 1024 * 1024, 1024),
                max_age_secs: env_u64("CORE_SPOOL_MAX_AGE_SECS", 24 * 60 * 60, 60),
            },
            lease_journal_bytes: env_u64(
                "CORE_LEASE_JOURNAL_BYTES",
                DEFAULT_LEASE_JOURNAL_BYTES,
                1024 * 1024,
            ),
            version: env!("APP_EFFECTIVE_VERSION").to_string(),
            build: BuildInfo {
                commit: option_env!("GIT_COMMIT").unwrap_or("unknown").to_string(),
                built_at: option_env!("BUILD_TIMESTAMP")
                    .map(str::to_string)
                    .unwrap_or_else(now_rfc3339),
            },
            heartbeat_secs: env_u64("CORE_HEARTBEAT_SECS", DEFAULT_HEARTBEAT_SECS, 1),
            config_refresh_secs: env_u64(
                "CORE_CONFIG_REFRESH_SECS",
                DEFAULT_CONFIG_REFRESH_SECS,
                1,
            ),
            spool_upload_secs: env_u64("CORE_SPOOL_UPLOAD_SECS", DEFAULT_SPOOL_UPLOAD_SECS, 1),
        })
    }

    pub fn offline(state_dir: PathBuf, instance_id: &str) -> Self {
        Self {
            state_dir,
            instance_id: instance_id.to_string(),
            control_url: None,
            control_token: None,
            signing_key: None,
            state_key: Some(InstanceKey::from_bytes([4_u8; 32])),
            spool_limits: SpoolLimits::default(),
            lease_journal_bytes: DEFAULT_LEASE_JOURNAL_BYTES,
            version: "test".to_string(),
            build: BuildInfo {
                commit: "test".to_string(),
                built_at: "2026-12-03T00:00:00Z".to_string(),
            },
            heartbeat_secs: 1,
            config_refresh_secs: 1,
            spool_upload_secs: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstanceFile {
    format_version: u32,
    instance_id: String,
    version: String,
    desired_state: DesiredState,
    #[serde(default)]
    drain_deadline: Option<i64>,
    #[serde(default)]
    last_drain_request_id: Option<String>,
    #[serde(default)]
    generated_at: String,
}

#[derive(Debug, Clone)]
pub struct SnapshotToken {
    pub token_id: String,
    pub user_id: Option<String>,
    pub scope_mode: ScopeMode,
    pub account_scope_mode: ScopeMode,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoreStatus {
    pub protocol_version: u32,
    pub instance_id: String,
    pub state: String,
    pub desired_state: DesiredState,
    pub version: String,
    pub config_revision: u64,
    pub config_source: String,
    pub config_expires_at: Option<String>,
    pub config_refresh_at: Option<String>,
    pub inflight: u64,
    pub active_streams: u64,
    pub drain_deadline: Option<i64>,
    pub started_at: i64,
    pub uptime_secs: u64,
    pub spool: SpoolSummary,
    pub leases: hikari_protocol::LeaseSummary,
    pub last_error: Option<ErrorEnvelope>,
    pub ready: bool,
}

pub struct CoreRuntime {
    config: CoreRuntimeConfig,
    client: Option<ControlClient>,
    cache: SnapshotCache,
    spool: UsageSpool,
    leases: LeaseManager,
    desired: Mutex<DesiredState>,
    drain_deadline: Mutex<Option<i64>>,
    last_drain_request: Mutex<Option<String>>,
    last_error: RwLock<Option<ErrorEnvelope>>,
    started_at: i64,
    inflight: AtomicU64,
    active_streams: AtomicU64,
    affinity_epoch: AtomicU64,
    key_rotation: AtomicU64,
    config_source: RwLock<String>,
    billing: Mutex<BillingBook>,
    affinity: Mutex<AffinityCache>,
    sessions: Mutex<McpSessionCache>,
    shutdown: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for CoreRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CoreRuntime")
            .field("instance_id", &self.config.instance_id)
            .field("state_dir", &self.config.state_dir)
            .field("control", &self.client.is_some())
            .field("version", &self.config.version)
            .finish_non_exhaustive()
    }
}

impl CoreRuntime {
    pub fn open(config: CoreRuntimeConfig) -> io::Result<Arc<Self>> {
        super::crypto::ensure_private_dir(&config.state_dir)?;
        let instance_path = config.state_dir.join(INSTANCE_FILE);
        let existing: Option<InstanceFile> = read_json(&instance_path)?;
        let desired = existing
            .as_ref()
            .map(|instance| instance.desired_state)
            .unwrap_or(DesiredState::Active);
        let drain_deadline = existing
            .as_ref()
            .and_then(|instance| instance.drain_deadline);
        let last_drain_request = existing
            .as_ref()
            .and_then(|instance| instance.last_drain_request_id.clone());
        write_json(
            &instance_path,
            &InstanceFile {
                format_version: 1,
                instance_id: config.instance_id.clone(),
                version: config.version.clone(),
                desired_state: desired,
                drain_deadline,
                last_drain_request_id: last_drain_request.clone(),
                generated_at: existing
                    .as_ref()
                    .map(|instance| instance.generated_at.clone())
                    .unwrap_or_else(now_rfc3339),
            },
        )?;

        let key = match config.state_key {
            Some(key) => key,
            None => InstanceKey::from_env_or_dir(&config.state_dir)?,
        };
        let cache = SnapshotCache::open(
            &config.state_dir.join(CONFIG_DIR),
            &config.instance_id,
            key,
            config.signing_key.as_deref(),
        )?;
        let now = now_ts();
        let policy = cache
            .current(now)
            .map(|snapshot| snapshot.snapshot.lease_policy.clone())
            .unwrap_or_else(default_lease_policy);
        let client = match config.control_url.as_deref() {
            Some(url) => Some(
                ControlClient::new(url, config.control_token.clone(), &config.instance_id)
                    .map_err(|error| {
                        io::Error::new(io::ErrorKind::InvalidInput, error.to_string())
                    })?,
            ),
            None => None,
        };
        let leases = LeaseManager::new(
            &config.state_dir.join(LEASE_DIR),
            client.clone(),
            policy,
            &config.instance_id,
            config.lease_journal_bytes,
            now,
        )?;
        let spool = UsageSpool::open(&config.state_dir.join(SPOOL_DIR), config.spool_limits)?;
        let config_source = if cache.current(now).is_some() {
            "disk"
        } else {
            "none"
        };
        let (shutdown, _) = watch::channel(false);
        Ok(Arc::new(Self {
            config,
            client,
            cache,
            spool,
            leases,
            desired: Mutex::new(desired),
            drain_deadline: Mutex::new(drain_deadline),
            last_drain_request: Mutex::new(last_drain_request),
            last_error: RwLock::new(None),
            started_at: now,
            inflight: AtomicU64::new(0),
            active_streams: AtomicU64::new(0),
            affinity_epoch: AtomicU64::new(0),
            key_rotation: AtomicU64::new(0),
            config_source: RwLock::new(config_source.to_string()),
            billing: Mutex::new(BillingBook::default()),
            affinity: Mutex::new(AffinityCache::new(super::affinity::AFFINITY_MAX_ENTRIES)),
            sessions: Mutex::new(McpSessionCache::default()),
            shutdown,
            tasks: Mutex::new(Vec::new()),
        }))
    }

    pub fn instance_id(&self) -> &str {
        &self.config.instance_id
    }

    pub fn state_dir(&self) -> &Path {
        &self.config.state_dir
    }

    pub fn version(&self) -> &str {
        &self.config.version
    }

    pub fn build(&self) -> &BuildInfo {
        &self.config.build
    }

    pub fn client(&self) -> Option<&ControlClient> {
        self.client.as_ref()
    }

    pub fn spool(&self) -> &UsageSpool {
        &self.spool
    }

    pub fn leases(&self) -> &LeaseManager {
        &self.leases
    }

    pub fn cache(&self) -> &SnapshotCache {
        &self.cache
    }

    pub fn snapshot(&self) -> Option<CachedSnapshot> {
        self.cache.current(now_ts())
    }

    pub fn snapshot_at(&self, now: i64) -> Option<CachedSnapshot> {
        self.cache.current(now)
    }

    pub fn desired_state(&self) -> DesiredState {
        *self.desired.lock().expect("desired state lock")
    }

    pub fn is_ready(&self) -> bool {
        self.is_ready_at(now_ts())
    }

    pub fn is_ready_at(&self, now: i64) -> bool {
        self.desired_state() == DesiredState::Active && self.snapshot_at(now).is_some()
    }

    pub fn inflight(&self) -> u64 {
        self.inflight.load(Ordering::Relaxed)
    }

    pub fn track_inflight(&self) -> InflightGuard<'_> {
        self.inflight.fetch_add(1, Ordering::Relaxed);
        InflightGuard { runtime: self }
    }

    pub fn record_usage(&self, event: UsageEvent) {
        let event_id = event_id(&event).to_string();
        if let Err(error) = self.spool.append(event, now_ts()) {
            tracing::warn!(
                component = "core",
                event = "usage_spool_append_failed",
                event_id = %event_id,
                err = %error,
                "usage event was not spooled"
            );
        }
    }

    /// Settles a reservation and spools its settlements only on the first application.
    ///
    /// A retried terminal charge returns the recorded settlements from the journal, but
    /// the spool is append-only: writing them again would duplicate event ids inside one
    /// later batch, which control rejects wholesale. Control's marker on the first
    /// attempt is the idempotency authority.
    pub fn settle_lease(
        &self,
        reservation: &LeaseReservation,
        actual: QuotaAmounts,
        reason: Option<&str>,
    ) -> io::Result<Vec<LeaseSettlement>> {
        let (settlements, replayed) =
            self.leases
                .settle_once(reservation, actual, reason, now_ts())?;
        if !replayed {
            for settlement in &settlements {
                self.record_usage(UsageEvent::LeaseSettlement(settlement.clone()));
            }
        }
        Ok(settlements)
    }

    /// Settles one preflight reservation with the request's actual usage and spools the
    /// resulting lease settlement. Any usage above the reservation is charged from the
    /// remaining local capacity so an underestimated request is still metered; whatever
    /// that capacity cannot cover is spooled as a durable debt event for control.
    pub fn settle_quota_charge(
        &self,
        token_id: &str,
        actual: QuotaAmounts,
        reservation: &LeaseReservation,
        now: i64,
    ) -> io::Result<()> {
        // A retried terminal charge replays the recorded settlement instead of releasing
        // the reservation again. The spool is append-only, so a replay is not re-spooled:
        // the first attempt already wrote the same deterministic ids, and a repeated
        // event id inside one batch is rejected by control.
        let settlements = self.settle_lease(reservation, actual, Some("request_charge"))?;
        let applied = settlements
            .iter()
            .map(|settlement| settlement.consumed.credits)
            .sum::<i64>();
        let excess = (actual.credits - applied).max(0);
        if excess <= 0 {
            return Ok(());
        }
        let Some(token) = self.token_entry(token_id) else {
            tracing::warn!(
                component = "core",
                event = "quota_excess_debt_unattributed",
                token_id = %token_id,
                credits = excess,
                "excess credits could not be attributed to a configured token"
            );
            return Ok(());
        };
        let account = token
            .user_id
            .as_deref()
            .and_then(|user_id| self.account_entry(user_id));
        let window_start = month_start_utc(now);
        // Only the scopes that are actually metered need the excess charge. A bound
        // token meters its account; an unbound token meters itself.
        if let Some(account) = account
            .as_ref()
            .filter(|account| account.scope_mode == ScopeMode::Limited && account.enabled)
        {
            self.charge_quota_excess(
                LeaseScope::User,
                &account.id,
                excess,
                reservation,
                window_start,
                now,
            )?;
        }
        if token.scope_mode == ScopeMode::Limited {
            self.charge_quota_excess(
                LeaseScope::Token,
                &token.id,
                excess,
                reservation,
                window_start,
                now,
            )?;
        }
        Ok(())
    }

    /// Charges credits above the reservation from the remaining local capacity.
    ///
    /// Whatever the local journal takes is spooled as an `excess` lease settlement; the
    /// rest is spooled as a [`OPERATIONAL_CLASS_QUOTA_EXCESS_DEBT`] event so control
    /// charges it later. Both event ids derive from the reservation, and the journal
    /// records the taken amount, so a retried terminal charge does not consume twice.
    fn charge_quota_excess(
        &self,
        scope: LeaseScope,
        subject_id: &str,
        excess: i64,
        reservation: &LeaseReservation,
        window_start: i64,
        now: i64,
    ) -> io::Result<()> {
        let charge = self.leases.consume_excess(
            &reservation.reservation_id,
            scope,
            subject_id,
            excess,
            window_start,
            now,
        )?;
        // A replayed charge already wrote its settlements and debt; the spool is
        // append-only and duplicate ids would be rejected with the whole batch.
        if charge.replayed {
            return Ok(());
        }
        for settlement in charge.settlements {
            self.record_usage(UsageEvent::LeaseSettlement(settlement));
        }
        let uncovered = (excess - charge.consumed_credits).max(0);
        if uncovered > 0 {
            self.record_usage(UsageEvent::RequestEvent(quota_excess_debt_event(
                reservation,
                scope,
                subject_id,
                uncovered,
                now,
            )));
        }
        Ok(())
    }

    pub async fn reserve_lease(
        &self,
        token: &SnapshotToken,
        requested: QuotaAmounts,
        window: QuotaWindow,
        request_kind: &str,
    ) -> Result<LeaseReservation, LeaseDenial> {
        let snapshot = self.snapshot().ok_or(LeaseDenial::StaleSnapshot)?;
        let subjects = subjects_for_token(
            &token.token_id,
            token.user_id.as_deref(),
            token.scope_mode,
            token.account_scope_mode,
            requested,
        );
        self.leases
            .reserve(
                &subjects,
                snapshot.revision(),
                window,
                now_ts(),
                request_kind,
            )
            .await
    }

    /// Builds the authenticated token view from the current snapshot.
    pub fn snapshot_token(&self, token_id: &str) -> Option<SnapshotToken> {
        let snapshot = self.snapshot()?;
        let entry = snapshot
            .snapshot
            .tokens
            .iter()
            .find(|entry| entry.id == token_id)?;
        let account = entry.user_id.as_deref().and_then(|user_id| {
            snapshot
                .snapshot
                .accounts
                .iter()
                .find(|account| account.id == user_id)
        });
        Some(SnapshotToken {
            token_id: entry.id.clone(),
            user_id: entry.user_id.clone(),
            scope_mode: entry.scope_mode,
            account_scope_mode: account
                .map(|account| account.scope_mode)
                .unwrap_or(ScopeMode::Absent),
        })
    }

    /// Reserves lease capacity for one billable request and keeps it as a preflight
    /// hold. The hold is journaled immediately, so concurrent requests cannot reuse the
    /// same full block for the whole lease TTL. Dropping [`CoreBillingHold`] without a
    /// terminal settlement returns the unused capacity to the local journal.
    pub async fn hold_billing_lease(
        self: &Arc<Self>,
        token_id: &str,
        billing_subject: &str,
        requested: QuotaAmounts,
        request_kind: &str,
    ) -> Result<CoreBillingHold, LeaseDenial> {
        let token = self
            .snapshot_token(token_id)
            .ok_or(LeaseDenial::StaleSnapshot)?;
        let now = now_ts();
        let window = QuotaWindow {
            month_start: month_start_utc(now),
            month_end: month_end_utc(now),
        };
        let reservation = self
            .reserve_lease(&token, requested, window, request_kind)
            .await?;
        let hold_id = self.billing().put_hold(billing_subject, reservation);
        Ok(CoreBillingHold {
            runtime: self.clone(),
            billing_subject: billing_subject.to_string(),
            hold_id,
        })
    }

    /// Records a billable attempt locally. The preflight hold for the subject moves into
    /// the pending record; the terminal charge is applied by settlement.
    pub fn record_pending_billing(
        &self,
        token_id: &str,
        billing_subject: &str,
        credits: i64,
        business_calls: i64,
        request_kind: &str,
        result_status: &str,
    ) -> i64 {
        self.billing().record(
            token_id,
            billing_subject,
            credits,
            1,
            business_calls,
            request_kind,
            result_status,
            now_ts(),
        )
    }

    pub fn take_pending_billing(&self, id: i64) -> Option<PendingBilling> {
        self.billing().take(id)
    }

    pub fn restore_pending_billing(&self, pending: PendingBilling) {
        self.billing().restore(pending);
    }

    pub fn complete_pending_billing(&self, id: i64) {
        self.billing().complete(id);
    }

    pub fn pending_billing_outcome(&self, id: i64) -> BillingSettleOutcome {
        self.billing().outcome(id)
    }

    pub fn annotate_pending_billing(&self, id: i64, message: &str) {
        self.billing().annotate(id, message);
    }

    pub fn pending_billing_ids_for_subject(&self, billing_subject: &str) -> Vec<i64> {
        self.billing().pending_ids_for_subject(billing_subject)
    }

    pub fn pending_billing_ids_for_token(&self, token_id: &str) -> Vec<i64> {
        self.billing().pending_ids_for_token(token_id)
    }

    /// Returns an unused preflight hold to the journal. A stale guard for a subject that
    /// was re-held by a later request does not release the newer reservation.
    pub fn release_billing_hold(&self, billing_subject: &str, hold_id: u64) {
        let reservation = self.billing().release_hold(billing_subject, hold_id);
        if let Some(reservation) = reservation
            && let Err(error) = self.settle_lease(
                &reservation,
                QuotaAmounts::default(),
                Some("preflight_release"),
            )
        {
            tracing::warn!(
                component = "core",
                event = "lease_settlement_failed",
                err = %error,
                "preflight hold could not be released in the lease journal"
            );
        }
    }

    /// Hands the terminal reservation of a pending charge to `charge_token_quota`.
    pub fn hand_off_pending_charge(
        &self,
        token_id: &str,
        reservation: LeaseReservation,
        actual: QuotaAmounts,
    ) {
        self.billing()
            .put_charge_hold(token_id, reservation, actual);
    }

    /// Takes the handoff for a token's terminal charge, if one is waiting.
    pub fn take_pending_charge(&self, token_id: &str) -> Option<(LeaseReservation, QuotaAmounts)> {
        self.billing().take_charge_hold(token_id)
    }

    pub fn clear_pending_charge(&self, token_id: &str) {
        let _ = self.billing().take_charge_hold(token_id);
    }

    fn billing(&self) -> std::sync::MutexGuard<'_, BillingBook> {
        self.billing.lock().expect("core billing lock")
    }

    /// Authenticates a `th-<id>-<secret>` token against the current snapshot.
    pub fn authenticate_token(&self, token: &str, now: i64) -> Option<SnapshotToken> {
        let snapshot = self.snapshot_at(now)?;
        let digest = format!("sha256:{:x}", Sha256::digest(token.as_bytes()));
        let entry = snapshot
            .snapshot
            .tokens
            .iter()
            .find(|entry| entry.enabled && matches_hash(entry, &digest, token))?;
        let account = entry
            .user_id
            .as_deref()
            .and_then(|user_id| snapshot.snapshot.accounts.iter().find(|a| a.id == user_id));
        // A token bound to an account only authenticates while that account exists and is
        // enabled. A bound token whose account is missing is an inconsistent snapshot and
        // fails closed, exactly like a disabled account.
        if entry.user_id.is_some() && !account.is_some_and(|account| account.enabled) {
            return None;
        }
        Some(SnapshotToken {
            token_id: entry.id.clone(),
            user_id: entry.user_id.clone(),
            scope_mode: entry.scope_mode,
            account_scope_mode: account.map(|a| a.scope_mode).unwrap_or(ScopeMode::Absent),
        })
    }

    pub fn token_account_id(&self, token_id: &str) -> Option<String> {
        self.snapshot()?
            .snapshot
            .tokens
            .iter()
            .find(|token| token.id == token_id)
            .and_then(|token| token.user_id.clone())
    }

    pub fn token_entry(&self, token_id: &str) -> Option<ConfigToken> {
        self.snapshot()?
            .snapshot
            .tokens
            .iter()
            .find(|token| token.id == token_id)
            .cloned()
    }

    // ----- MCP sessions (core role) -------------------------------------

    /// Local session record; `None` when absent, revoked, or expired.
    pub fn mcp_session(&self, proxy_session_id: &str, now: i64) -> Option<McpSessionBinding> {
        self.sessions
            .lock()
            .expect("session cache lock")
            .get_active(proxy_session_id, now)
    }

    /// Whether any record, including a revoked tombstone, is held for the session.
    pub fn knows_mcp_session(&self, proxy_session_id: &str) -> bool {
        self.sessions
            .lock()
            .expect("session cache lock")
            .contains(proxy_session_id)
    }

    pub fn put_mcp_session(&self, binding: McpSessionBinding) {
        self.sessions
            .lock()
            .expect("session cache lock")
            .insert(binding);
    }

    pub fn touch_mcp_session(
        &self,
        proxy_session_id: &str,
        protocol_version: Option<&str>,
        last_event_id: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.sessions.lock().expect("session cache lock").touch(
            proxy_session_id,
            protocol_version,
            last_event_id,
            now,
            expires_at,
        )
    }

    pub fn update_mcp_session_upstream_identity(
        &self,
        proxy_session_id: &str,
        upstream_session_id: &str,
        protocol_version: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.sessions
            .lock()
            .expect("session cache lock")
            .update_upstream_identity(
                proxy_session_id,
                upstream_session_id,
                protocol_version,
                now,
                expires_at,
            )
    }

    pub fn update_mcp_session_rebalance_metadata(
        &self,
        proxy_session_id: &str,
        routing_subject_hash: Option<&str>,
        fallback_reason: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.sessions
            .lock()
            .expect("session cache lock")
            .update_rebalance_metadata(
                proxy_session_id,
                routing_subject_hash,
                fallback_reason,
                now,
                expires_at,
            )
    }

    pub fn mark_mcp_session_rate_limited(
        &self,
        proxy_session_id: &str,
        rate_limited_until: i64,
        reason: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.sessions
            .lock()
            .expect("session cache lock")
            .mark_rate_limited(
                proxy_session_id,
                rate_limited_until,
                reason,
                now,
                expires_at,
            )
    }

    pub fn clear_mcp_session_rate_limit(
        &self,
        proxy_session_id: &str,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.sessions
            .lock()
            .expect("session cache lock")
            .clear_rate_limit(proxy_session_id, now, expires_at)
    }

    pub fn revoke_mcp_session(&self, proxy_session_id: &str, reason: &str, now: i64) -> bool {
        self.sessions
            .lock()
            .expect("session cache lock")
            .revoke(proxy_session_id, reason, now)
    }

    pub fn revoke_mcp_sessions_for_token_key(
        &self,
        token_id: &str,
        upstream_key_id: &str,
        reason: &str,
        now: i64,
    ) -> usize {
        self.sessions
            .lock()
            .expect("session cache lock")
            .revoke_for_token_key(token_id, upstream_key_id, reason, now)
    }

    pub fn revoke_mcp_sessions_for_user_key(
        &self,
        user_id: &str,
        upstream_key_id: &str,
        reason: &str,
        now: i64,
    ) -> usize {
        self.sessions
            .lock()
            .expect("session cache lock")
            .revoke_for_user_key(user_id, upstream_key_id, reason, now)
    }

    pub fn latest_mcp_session_for_token(
        &self,
        token_id: &str,
        now: i64,
    ) -> Option<McpSessionBinding> {
        self.sessions
            .lock()
            .expect("session cache lock")
            .latest_for_token(token_id, now)
    }

    pub fn token_has_mcp_session(&self, token_id: &str, now: i64) -> bool {
        self.sessions
            .lock()
            .expect("session cache lock")
            .has_active_for_token(token_id, now)
    }

    pub fn token_has_non_rebalance_mcp_session(&self, token_id: &str, now: i64) -> bool {
        self.sessions
            .lock()
            .expect("session cache lock")
            .has_non_rebalance_for_token(token_id, now)
    }

    pub fn active_upstream_mcp_session_count(&self, now: i64) -> i64 {
        self.sessions
            .lock()
            .expect("session cache lock")
            .count_active_upstream(now)
    }

    /// Rebuilds a rebalance binding for a session this instance no longer holds.
    ///
    /// The record itself is instance-local, so a miss after a restart is answered by
    /// `affinity/resolve`: control still knows the key the session is pinned to. The
    /// recovered record never carries an upstream session id, so it can only serve the
    /// rebalance gateway, and it is attributed to the caller token that presented the
    /// session id. A locally known record, revoked included, is never overwritten.
    pub async fn recover_mcp_session(
        &self,
        proxy_session_id: &str,
        token_id: Option<&str>,
    ) -> Option<McpSessionBinding> {
        if self.knows_mcp_session(proxy_session_id) {
            return None;
        }
        let account_id = token_id
            .and_then(|token_id| self.token_entry(token_id))
            .and_then(|token| token.user_id);
        let resolved = self
            .resolve_affinity(
                AffinityKind::McpSession,
                proxy_session_id,
                token_id,
                account_id.as_deref(),
            )
            .await?;
        let key_id = resolved.key_id?;
        let now = now_ts();
        let binding = McpSessionBinding {
            proxy_session_id: proxy_session_id.to_string(),
            upstream_session_id: None,
            upstream_key_id: Some(key_id),
            auth_token_id: token_id.map(str::to_string),
            user_id: account_id,
            protocol_version: None,
            last_event_id: None,
            gateway_mode: MCP_GATEWAY_MODE_REBALANCE.to_string(),
            experiment_variant: MCP_EXPERIMENT_VARIANT_CONTROL.to_string(),
            ab_bucket: None,
            routing_subject_hash: None,
            fallback_reason: Some("affinity_recovered".to_string()),
            rate_limited_until: None,
            last_rate_limited_at: None,
            last_rate_limit_reason: None,
            created_at: now,
            updated_at: now,
            expires_at: resolved
                .expires_at
                .unwrap_or(now.saturating_add(MCP_SESSION_RETENTION_SECS)),
            revoked_at: None,
            revoke_reason: None,
        };
        self.put_mcp_session(binding.clone());
        Some(binding)
    }

    // ----- Affinity cache ------------------------------------------------

    pub fn affinity_epoch(&self) -> u64 {
        self.affinity_epoch.load(Ordering::Relaxed)
    }

    /// Resolves a binding from the local cache first, then from control. A control
    /// timeout or transport failure degrades to `None` so the caller keeps serving.
    ///
    /// Control requires the caller token, so a token-less lookup is local-only; the
    /// cache is then the only authority for this instance.
    pub async fn resolve_affinity(
        &self,
        kind: AffinityKind,
        subject_hash: &str,
        token_id: Option<&str>,
        account_id: Option<&str>,
    ) -> Option<AffinityEntry> {
        let now = now_ts();
        let cached =
            self.affinity
                .lock()
                .expect("affinity cache lock")
                .get(kind, subject_hash, now);
        if let Some(entry) = cached {
            // A binding resolved for one token is never served to another token. Returning
            // a miss (instead of falling through to control) keeps a foreign session id
            // from being rebound to the caller before control's ownership check runs.
            if entry
                .owner_token_id
                .as_deref()
                .is_some_and(|owner| token_id != Some(owner))
            {
                return None;
            }
            return Some(entry);
        }
        let client = self.client.as_ref()?;
        let token_id = token_id.map(str::trim).filter(|token| !token.is_empty())?;
        let request = AffinityResolveRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::new_v4().to_string(),
            instance_id: self.config.instance_id.clone(),
            snapshot_revision: self
                .snapshot_at(now)
                .map(|snapshot| snapshot.revision())
                .unwrap_or(0),
            token_id: token_id.to_string(),
            account_id: account_id.map(str::to_string),
            binding: AffinityBinding {
                kind,
                subject_hash: subject_hash.to_string(),
            },
        };
        match client
            .resolve_affinity(&request, self.affinity_timeout())
            .await
        {
            Ok(response) => {
                let mut cache = self.affinity.lock().expect("affinity cache lock");
                match response.key_id.as_deref().filter(|_| response.found) {
                    Some(key_id) => {
                        cache.put_positive_with_owner(
                            kind,
                            subject_hash,
                            key_id,
                            Some(token_id),
                            response.binding_revision,
                            response.expires_at,
                            now,
                        );
                        cache.get(kind, subject_hash, now)
                    }
                    None => {
                        cache.put_negative(kind, subject_hash, now);
                        None
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    component = "core",
                    event = "affinity_resolve_degraded",
                    kind = kind_label(kind),
                    error = %error,
                    "affinity resolve failed; serving from the local cache"
                );
                None
            }
        }
    }

    /// Publishes an affinity observation on a background task; a failure never blocks
    /// the request that produced it.
    pub fn observe_affinity(
        &self,
        kind: AffinityKind,
        subject_hash: &str,
        key_id: &str,
        source_request_id: Option<&str>,
        owner_token_id: Option<&str>,
        owner_account_id: Option<&str>,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let event = affinity_observe_event(
            kind,
            subject_hash,
            key_id,
            source_request_id,
            owner_token_id,
            owner_account_id,
        );
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            if let Err(error) = client.observe_affinity(&event).await {
                tracing::debug!(
                    component = "core",
                    event = "affinity_observe_dropped",
                    error = %error,
                    "affinity observation was not accepted by control"
                );
            }
        });
    }

    /// Awaits one affinity observation; used where the caller wants the outcome.
    pub async fn send_affinity_observe(
        &self,
        kind: AffinityKind,
        subject_hash: &str,
        key_id: &str,
        source_request_id: Option<&str>,
        owner_token_id: Option<&str>,
        owner_account_id: Option<&str>,
    ) -> Result<(), ControlError> {
        let Some(client) = self.client.as_ref() else {
            return Err(ControlError::NotConfigured);
        };
        let event = affinity_observe_event(
            kind,
            subject_hash,
            key_id,
            source_request_id,
            owner_token_id,
            owner_account_id,
        );
        client.observe_affinity(&event).await.map(|_| ())
    }

    /// Drops the bindings named by a control invalidation command.
    ///
    /// Returns the number of cached bindings and local session records removed.
    pub fn invalidate_affinity(&self, bindings: &[AffinityBinding]) -> usize {
        let cached = self
            .affinity
            .lock()
            .expect("affinity cache lock")
            .invalidate(bindings);
        let sessions = self
            .sessions
            .lock()
            .expect("session cache lock")
            .apply_invalidate(bindings);
        cached + sessions
    }

    pub fn clear_affinity_cache(&self) -> usize {
        self.affinity.lock().expect("affinity cache lock").clear()
    }

    /// Local research-request affinity as `(key_id, owner_token_id, expires_at)`.
    pub fn research_affinity(&self, request_id: &str, now: i64) -> Option<(String, String, i64)> {
        let entry = self.affinity.lock().expect("affinity cache lock").get(
            AffinityKind::ResearchRequest,
            request_id,
            now,
        )?;
        Some((
            entry.key_id?,
            entry.owner_token_id?,
            entry.expires_at.unwrap_or(entry.cached_until),
        ))
    }

    /// Records a research-request binding locally so the next lookup needs no control call.
    pub fn record_research_affinity(
        &self,
        request_id: &str,
        key_id: &str,
        token_id: &str,
        expires_at: i64,
        now: i64,
    ) {
        self.affinity
            .lock()
            .expect("affinity cache lock")
            .put_owned(
                AffinityKind::ResearchRequest,
                request_id,
                key_id,
                token_id,
                Some(expires_at),
                now,
            );
    }

    fn affinity_timeout(&self) -> Duration {
        let millis = self
            .snapshot()
            .map(|snapshot| snapshot.snapshot.lease_policy.control_timeout_ms)
            .unwrap_or(DEFAULT_AFFINITY_TIMEOUT_MS);
        Duration::from_millis(millis.clamp(50, 2_000))
    }

    /// Applies a new `affinity_epoch`; a strictly newer epoch drops every cached binding.
    fn apply_affinity_epoch(&self, epoch: u64) {
        let previous = self.affinity_epoch.swap(epoch, Ordering::Relaxed);
        if epoch > previous {
            let removed = self.clear_affinity_cache();
            if removed > 0 {
                tracing::debug!(
                    component = "core",
                    event = "affinity_cache_cleared",
                    epoch,
                    removed,
                    "affinity epoch advanced"
                );
            }
        }
    }

    /// Hourly raw-request limit the control plane wrote into the snapshot for this token.
    pub fn token_hourly_request_limit(&self, token_id: &str) -> Option<i64> {
        snapshot_limit(&self.token_entry(token_id)?.limits, "raw_requests_hour")
    }

    /// Hourly business-call limit for an unbound token.
    pub fn token_business_calls_1h_limit(&self, token_id: &str) -> Option<i64> {
        snapshot_limit(&self.token_entry(token_id)?.limits, "business_calls_1h")
    }

    /// Effective hourly business-call limit for a billed account.
    pub fn account_business_calls_1h_limit(&self, account_id: &str) -> Option<i64> {
        snapshot_limit(&self.account_entry(account_id)?.limits, "business_calls_1h")
    }

    /// Derives the upstream `x-project-id` from snapshot data only.
    ///
    /// The control plane may ship `upstream_project_id_hmac_secret_v1` (base64url, no pad)
    /// in `settings`. Older snapshots do not carry it; the snapshot content hash then acts
    /// as the deterministic per-revision secret so core never falls back to the database.
    pub fn derive_upstream_project_id(&self, token_id: &str, period_code: &str) -> Option<String> {
        let snapshot = self.snapshot()?;
        let secret = snapshot
            .snapshot
            .settings
            .get("upstream_project_id_hmac_secret_v1")
            .and_then(serde_json::Value::as_str)
            .and_then(|encoded| URL_SAFE_NO_PAD.decode(encoded).ok())
            .filter(|secret| secret.len() == 32)
            .unwrap_or_else(|| Sha256::digest(snapshot.snapshot.config_hash.as_bytes()).to_vec());
        Some(crate::upstream_privacy::derive_access_token_project_id(
            &secret,
            token_id,
            period_code,
        ))
    }

    /// Builds a quota verdict from the local lease journal. Limits are the locally
    /// available lease amounts, so the existing preflight arithmetic still blocks when a
    /// reservation would exceed the block.
    pub fn quota_verdict_for_token(
        &self,
        token_id: &str,
        now: i64,
    ) -> Option<crate::TokenQuotaVerdict> {
        let token = self.token_entry(token_id)?;
        let account = token
            .user_id
            .as_deref()
            .and_then(|user_id| self.account_entry(user_id));
        Some(self.quota_verdict_from_entries(Some(&token), account.as_ref(), now))
    }

    pub fn quota_verdict_for_account(
        &self,
        account_id: &str,
        now: i64,
    ) -> Option<crate::TokenQuotaVerdict> {
        let account = self.account_entry(account_id)?;
        Some(self.quota_verdict_from_entries(None, Some(&account), now))
    }

    /// Ensures at least one control lease block exists for a token's limited scopes.
    /// No local capacity is consumed; only the control grant endpoint is called.
    pub async fn ensure_quota_block(
        &self,
        token_id: &str,
        request_kind: &str,
    ) -> Result<(), LeaseDenial> {
        let Some(token) = self.token_entry(token_id) else {
            return Ok(());
        };
        let account = token
            .user_id
            .as_deref()
            .and_then(|user_id| self.account_entry(user_id));
        let account_mode = account
            .as_ref()
            .map(|account| account.scope_mode)
            .unwrap_or(ScopeMode::Absent);
        if token.scope_mode != ScopeMode::Limited && account_mode != ScopeMode::Limited {
            return Ok(());
        }
        let snapshot = self.snapshot().ok_or(LeaseDenial::StaleSnapshot)?;
        let now = now_ts();
        let subjects = subjects_for_token(
            &token.id,
            token.user_id.as_deref(),
            token.scope_mode,
            account_mode,
            QuotaAmounts {
                credits: 1,
                raw_requests: 1,
                business_calls: 1,
            },
        );
        self.leases
            .request_block(
                &subjects,
                snapshot.revision(),
                QuotaWindow {
                    month_start: month_start_utc(now),
                    month_end: month_end_utc(now),
                },
                now,
                request_kind,
            )
            .await
    }

    pub fn has_local_quota(&self, token_id: &str, now: i64) -> bool {
        self.quota_verdict_for_token(token_id, now)
            .is_some_and(|verdict| verdict.allowed && verdict.monthly_limit > 0)
    }

    pub fn has_local_account_quota(&self, account_id: &str, now: i64) -> bool {
        self.quota_verdict_for_account(account_id, now)
            .is_some_and(|verdict| verdict.allowed && verdict.monthly_limit > 0)
    }

    /// Ensures at least one control lease block exists for a billed account.
    pub async fn ensure_quota_block_for_account(
        &self,
        account_id: &str,
        request_kind: &str,
    ) -> Result<(), LeaseDenial> {
        let Some(account) = self.account_entry(account_id) else {
            return Ok(());
        };
        if account.scope_mode != ScopeMode::Limited || !account.enabled {
            return Ok(());
        }
        let snapshot = self.snapshot().ok_or(LeaseDenial::StaleSnapshot)?;
        let now = now_ts();
        let subjects = LeaseSubjects {
            user: Some(LeaseSubject {
                id: Some(account.id),
                mode: ScopeMode::Limited,
                requested: Some(QuotaAmounts {
                    credits: 1,
                    raw_requests: 1,
                    business_calls: 1,
                }),
            }),
            token: Some(LeaseSubject {
                id: None,
                mode: ScopeMode::Absent,
                requested: None,
            }),
        };
        self.leases
            .request_block(
                &subjects,
                snapshot.revision(),
                QuotaWindow {
                    month_start: month_start_utc(now),
                    month_end: month_end_utc(now),
                },
                now,
                request_kind,
            )
            .await
    }

    fn quota_verdict_from_entries(
        &self,
        token: Option<&ConfigToken>,
        account: Option<&ConfigAccount>,
        now: i64,
    ) -> crate::TokenQuotaVerdict {
        let window_start = month_start_utc(now);
        let mut credits = i64::MAX / 4;
        let mut business_calls = i64::MAX / 4;
        let mut limited = false;
        if let Some(token) = token
            && token.scope_mode == ScopeMode::Limited
        {
            limited = true;
            let available = self
                .leases
                .available(LeaseScope::Token, &token.id, window_start, now);
            credits = credits.min(available.credits);
            business_calls = business_calls.min(available.business_calls);
        }
        if let Some(account) = account
            && account.scope_mode == ScopeMode::Limited
            && account.enabled
        {
            limited = true;
            let available = self
                .leases
                .available(LeaseScope::User, &account.id, window_start, now);
            credits = credits.min(available.credits);
            business_calls = business_calls.min(available.business_calls);
        }
        if !limited {
            return crate::TokenQuotaVerdict::new_without_hourly_enforcement(
                0,
                i64::MAX / 4,
                0,
                i64::MAX / 4,
                0,
                i64::MAX / 4,
            );
        }
        // The verdict's hourly window is the 1h business-call window; raw requests are
        // enforced by `check_token_hourly_requests` and have no slot here.
        if token.is_some_and(|token| token.scope_mode == ScopeMode::Limited) {
            crate::TokenQuotaVerdict::new(0, business_calls, 0, credits, 0, credits)
        } else {
            crate::TokenQuotaVerdict::new_without_hourly_enforcement(
                0,
                business_calls,
                0,
                credits,
                0,
                credits,
            )
        }
    }

    /// Consumes actual credits plus one raw/business call from every limited scope.
    pub fn consume_quota(
        &self,
        token_id: &str,
        credits: i64,
        request_id: Option<&str>,
        now: i64,
    ) -> io::Result<u64> {
        if credits <= 0 {
            return Ok(0);
        }
        self.consume_quota_amounts(
            token_id,
            QuotaAmounts {
                credits,
                raw_requests: 1,
                business_calls: 1,
            },
            request_id,
            now,
        )
    }

    /// Consumes the given amounts from every limited scope of the token.
    fn consume_quota_amounts(
        &self,
        token_id: &str,
        requested: QuotaAmounts,
        request_id: Option<&str>,
        now: i64,
    ) -> io::Result<u64> {
        if requested.credits <= 0 && requested.raw_requests <= 0 && requested.business_calls <= 0 {
            return Ok(0);
        }
        let Some(token) = self.token_entry(token_id) else {
            return Ok(0);
        };
        let account = token
            .user_id
            .as_deref()
            .and_then(|user_id| self.account_entry(user_id));
        let window_start = month_start_utc(now);
        let mut consumed = 0_u64;
        if let Some(account) = account.as_ref()
            && account.scope_mode == ScopeMode::Limited
            && account.enabled
        {
            let settlements = self.leases.consume_available(
                LeaseScope::User,
                &account.id,
                window_start,
                requested,
                request_id,
                now,
            )?;
            consumed += settlements.len() as u64;
            for settlement in settlements {
                self.record_usage(UsageEvent::LeaseSettlement(settlement));
            }
        }
        if token.scope_mode == ScopeMode::Limited {
            let settlements = self.leases.consume_available(
                LeaseScope::Token,
                &token.id,
                window_start,
                requested,
                request_id,
                now,
            )?;
            consumed += settlements.len() as u64;
            for settlement in settlements {
                self.record_usage(UsageEvent::LeaseSettlement(settlement));
            }
        }
        Ok(consumed)
    }

    pub fn account_entry(&self, account_id: &str) -> Option<ConfigAccount> {
        self.snapshot()?
            .snapshot
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .cloned()
    }

    /// Selects the next enabled upstream key. `excluded` skips the key that just failed.
    pub fn select_key(&self, excluded: Option<&str>, now: i64) -> Option<ConfigKey> {
        let snapshot = self.snapshot_at(now)?;
        let rotation = self.key_rotation.fetch_add(1, Ordering::Relaxed);
        let key_count = snapshot.snapshot.keys.len();
        if key_count == 0 {
            return None;
        }
        for offset in 0..key_count {
            let index = (rotation as usize + offset) % key_count;
            let key = &snapshot.snapshot.keys[index];
            if excluded.is_some_and(|excluded| excluded == key.id) {
                continue;
            }
            if key.secret.trim().is_empty() || !key_usable(key, now) {
                continue;
            }
            return Some(key.clone());
        }
        None
    }

    /// Returns one specific enabled upstream key from the snapshot.
    pub fn key_by_id(&self, key_id: &str, now: i64) -> Option<ConfigKey> {
        let snapshot = self.snapshot_at(now)?;
        snapshot
            .snapshot
            .keys
            .iter()
            .find(|key| key.id == key_id && !key.secret.trim().is_empty() && key_status_usable(key))
            .cloned()
    }

    /// Current snapshot status of one upstream key, if the key is still present.
    pub fn key_status(&self, key_id: &str, now: i64) -> Option<String> {
        let snapshot = self.snapshot_at(now)?;
        snapshot
            .snapshot
            .keys
            .iter()
            .find(|key| key.id == key_id)
            .map(|key| key.status.clone())
    }

    /// Whether the snapshot still carries an active transient backoff for the key.
    pub fn key_transient_backoff_active(&self, key_id: &str, now: i64) -> bool {
        let Some(snapshot) = self.snapshot_at(now) else {
            return false;
        };
        let Some(key) = snapshot.snapshot.keys.iter().find(|key| key.id == key_id) else {
            return false;
        };
        key.transient_backoff
            .as_ref()
            .and_then(|value| value.as_array())
            .is_some_and(|backoffs| {
                backoffs.iter().any(|backoff| {
                    backoff
                        .get("cooldown_until")
                        .and_then(|value| value.as_i64())
                        .is_some_and(|cooldown| cooldown > now)
                })
            })
    }

    /// Spools one key-health transition for control to project into the key tables.
    pub fn report_key_health(
        &self,
        key_id: &str,
        outcome: &str,
        scope: Option<&str>,
        cooldown_until: Option<i64>,
        retry_after_secs: Option<u64>,
        source_request_id: Option<&str>,
    ) {
        if key_id.trim().is_empty() {
            return;
        }
        self.record_usage(UsageEvent::KeyHealth(hikari_protocol::KeyHealthEvent {
            event_id: Uuid::new_v4().to_string(),
            key_id: key_id.to_string(),
            scope: scope.map(str::to_string),
            outcome: outcome.to_string(),
            cooldown_until,
            retry_after_secs,
            source_request_id: source_request_id.map(str::to_string),
        }));
    }

    /// Spools a transient-backoff clear for the key.
    pub fn report_core_key_clear(&self, key_id: &str, scope: Option<&str>) {
        self.report_key_health(key_id, KEY_HEALTH_BACKOFF_CLEARED, scope, None, None, None);
    }

    /// The snapshot `lease_policy` may change with each revision.
    pub fn current_lease_policy(&self) -> LeasePolicy {
        self.snapshot()
            .map(|snapshot| snapshot.snapshot.lease_policy.clone())
            .unwrap_or_else(default_lease_policy)
    }

    pub fn settings(&self) -> Option<crate::SystemSettings> {
        let snapshot = self.snapshot()?;
        Some(settings_from_snapshot(&snapshot.snapshot))
    }

    pub fn status(&self) -> CoreStatus {
        let now = now_ts();
        let snapshot = self.snapshot_at(now);
        let last_error = self.last_error.read().expect("last error lock").clone();
        CoreStatus {
            protocol_version: PROTOCOL_VERSION,
            instance_id: self.config.instance_id.clone(),
            state: self.state_name(now).to_string(),
            desired_state: self.desired_state(),
            version: self.config.version.clone(),
            config_revision: snapshot.as_ref().map(CachedSnapshot::revision).unwrap_or(0),
            config_source: self
                .config_source
                .read()
                .expect("config source lock")
                .clone(),
            config_expires_at: snapshot
                .as_ref()
                .map(|snapshot| snapshot.snapshot.expires_at.clone()),
            config_refresh_at: snapshot
                .as_ref()
                .map(|snapshot| snapshot.snapshot.refresh_after.clone()),
            inflight: self.inflight(),
            active_streams: self.active_streams.load(Ordering::Relaxed),
            drain_deadline: *self.drain_deadline.lock().expect("drain deadline lock"),
            started_at: self.started_at,
            uptime_secs: now.saturating_sub(self.started_at).max(0) as u64,
            spool: self.spool.summary(),
            leases: self.leases.summary(now),
            last_error,
            ready: self.is_ready_at(now),
        }
    }

    pub fn state_name(&self, now: i64) -> &'static str {
        match self.desired_state() {
            DesiredState::Draining => "draining",
            DesiredState::Retired => "retired",
            DesiredState::Active => {
                if self.snapshot_at(now).is_some() {
                    "ready"
                } else {
                    "starting"
                }
            }
        }
    }

    pub async fn pull_config(&self) -> Result<Option<CachedSnapshot>, ControlError> {
        let Some(client) = self.client.as_ref() else {
            return Ok(None);
        };
        let fetch = client.get_config(None).await?;
        match fetch {
            ConfigFetch::NotModified { .. } => Ok(None),
            ConfigFetch::Snapshot {
                snapshot,
                raw,
                etag: _,
            } => match self.apply_snapshot(snapshot, &raw, SnapshotSource::Control) {
                Ok(snapshot) => Ok(snapshot),
                Err(error) => {
                    self.cache.record_error(error.to_string());
                    Err(ControlError::Decode(error.to_string()))
                }
            },
        }
    }

    pub fn apply_snapshot(
        &self,
        snapshot: ConfigSnapshot,
        raw: &[u8],
        source: SnapshotSource,
    ) -> Result<Option<CachedSnapshot>, SnapshotError> {
        let applied = self.cache.apply(snapshot, raw, source, now_ts())?;
        if let Some(snapshot) = applied.as_ref() {
            *self.config_source.write().expect("config source lock") = match source {
                SnapshotSource::Control => "control",
                SnapshotSource::Disk => "disk",
                SnapshotSource::Test => "test",
            }
            .to_string();
            self.apply_affinity_epoch(snapshot.snapshot.affinity_epoch);
            self.last_error.write().expect("last error lock").take();
        }
        Ok(applied)
    }

    pub async fn register(&self) -> Result<RegisterReply, ControlError> {
        let Some(client) = self.client.as_ref() else {
            return Err(ControlError::NotConfigured);
        };
        let request = RegisterRequest {
            protocol_version: PROTOCOL_VERSION,
            instance_id: self.config.instance_id.clone(),
            version: self.config.version.clone(),
            build: self.config.build.clone(),
            config_schema_min: CONFIG_SCHEMA_VERSION,
            config_schema_max: CONFIG_SCHEMA_VERSION,
            features: features(),
        };
        let reply = client.register(&request).await?;
        self.apply_heartbeat_fields(
            reply.desired_state,
            None,
            reply.config_revision,
            reply.affinity_epoch,
        );
        Ok(reply)
    }

    pub fn heartbeat(&self) -> Option<Heartbeat> {
        let snapshot = self.snapshot_at(now_ts());
        let payload = HeartbeatPayload {
            desired_state: self.desired_state(),
            state: self.state_name(now_ts()).to_string(),
            version: self.config.version.clone(),
            config_revision: snapshot.as_ref().map(CachedSnapshot::revision).unwrap_or(0),
            config_source: self
                .config_source
                .read()
                .expect("config source lock")
                .clone(),
            config_expires_at: snapshot
                .as_ref()
                .map(|snapshot| snapshot.snapshot.expires_at.clone()),
            config_refresh_at: snapshot
                .as_ref()
                .map(|snapshot| snapshot.snapshot.refresh_after.clone()),
            inflight: self.inflight(),
            spool: self.spool.summary(),
            leases: self.leases.summary(now_ts()),
            last_error: self.last_error.read().expect("last error lock").clone(),
        };
        Some(Heartbeat {
            protocol_version: PROTOCOL_VERSION,
            message_id: Uuid::new_v4().to_string(),
            sent_at: now_rfc3339(),
            message_type: HeartbeatType::Heartbeat,
            instance_id: self.config.instance_id.clone(),
            payload,
        })
    }

    pub fn apply_heartbeat_response(&self, response: &HeartbeatResponse) -> bool {
        self.apply_heartbeat_fields(
            response.desired_state,
            response.drain_deadline,
            response.config_revision,
            response.affinity_epoch,
        )
    }

    fn apply_heartbeat_fields(
        &self,
        desired: DesiredState,
        drain_deadline: Option<i64>,
        config_revision: u64,
        affinity_epoch: u64,
    ) -> bool {
        // Per-instance drain is monotonic: a heartbeat whose desired state is the global
        // `active` must not resurrect an instance that control already drained or retired.
        let (effective, effective_deadline) = {
            let current = *self.desired.lock().expect("desired state lock");
            if desired == DesiredState::Active && current != DesiredState::Active {
                (
                    current,
                    *self.drain_deadline.lock().expect("drain deadline lock"),
                )
            } else {
                (desired, drain_deadline)
            }
        };
        let changed = {
            let mut current = self.desired.lock().expect("desired state lock");
            if *current != effective {
                *current = effective;
                let _ = write_json(
                    &self.config.state_dir.join(INSTANCE_FILE),
                    &InstanceFile {
                        format_version: 1,
                        instance_id: self.config.instance_id.clone(),
                        version: self.config.version.clone(),
                        desired_state: effective,
                        drain_deadline: effective_deadline,
                        last_drain_request_id: self
                            .last_drain_request
                            .lock()
                            .expect("drain request lock")
                            .clone(),
                        generated_at: now_rfc3339(),
                    },
                );
                true
            } else {
                false
            }
        };
        *self.drain_deadline.lock().expect("drain deadline lock") = effective_deadline;
        self.apply_affinity_epoch(affinity_epoch);
        let current_revision = self.cache.current_revision().unwrap_or(0);
        changed || config_revision > current_revision
    }

    /// Marks the instance draining and flushes the spool to disk (already fsynced).
    pub fn begin_drain(&self) -> io::Result<()> {
        self.apply_drain(DesiredState::Draining, None, "local-begin-drain")
            .map(|_| ())
    }

    /// Applies a drain request from control and persists it before acknowledging.
    ///
    /// A repeated `request_id` is a no-op so control can retry the fast path safely.
    /// `active` is never accepted here: control reactivates instances through the
    /// heartbeat `desired_state`, not through the drain endpoint.
    pub fn apply_drain(
        &self,
        desired: DesiredState,
        deadline: Option<i64>,
        request_id: &str,
    ) -> io::Result<bool> {
        if desired == DesiredState::Active {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "drain must target draining or retired",
            ));
        }
        if request_id.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "drain request_id must not be empty",
            ));
        }
        {
            let last = self.last_drain_request.lock().expect("drain request lock");
            if last.as_deref() == Some(request_id) {
                return Ok(true);
            }
        }
        write_json(
            &self.config.state_dir.join(INSTANCE_FILE),
            &InstanceFile {
                format_version: 1,
                instance_id: self.config.instance_id.clone(),
                version: self.config.version.clone(),
                desired_state: desired,
                drain_deadline: deadline,
                last_drain_request_id: Some(request_id.to_string()),
                generated_at: now_rfc3339(),
            },
        )?;
        {
            let mut current = self.desired.lock().expect("desired state lock");
            *current = desired;
        }
        *self.drain_deadline.lock().expect("drain deadline lock") = deadline;
        *self.last_drain_request.lock().expect("drain request lock") = Some(request_id.to_string());
        Ok(false)
    }

    pub async fn start(self: &Arc<Self>) {
        self.spawn_loop("core-heartbeat", self.config.heartbeat_secs, {
            let runtime = self.clone();
            move || {
                let runtime = runtime.clone();
                async move {
                    if let Some(client) = runtime.client.as_ref()
                        && let Some(heartbeat) = runtime.heartbeat()
                    {
                        match client.heartbeat(&heartbeat).await {
                            Ok(response) => {
                                let refresh = runtime.apply_heartbeat_response(&response);
                                if refresh {
                                    let _ = runtime.pull_config().await;
                                }
                            }
                            Err(error) => {
                                tracing::warn!(
                                    component = "core",
                                    event = "heartbeat_failed",
                                    err = %error,
                                    "core heartbeat failed"
                                );
                            }
                        }
                    }
                }
            }
        });
        self.spawn_loop("core-config", self.config.config_refresh_secs, {
            let runtime = self.clone();
            move || {
                let runtime = runtime.clone();
                async move {
                    if runtime.client.is_none() {
                        return;
                    }
                    if let Err(error) = runtime.pull_config().await {
                        runtime.cache.record_error(error.to_string());
                        tracing::warn!(
                            component = "core",
                            event = "config_refresh_failed",
                            err = %error,
                            "core config refresh failed"
                        );
                    }
                }
            }
        });
        self.spawn_loop("core-spool", self.config.spool_upload_secs, {
            let runtime = self.clone();
            move || {
                let runtime = runtime.clone();
                async move {
                    let Some(client) = runtime.client.as_ref() else {
                        return;
                    };
                    let batch = match runtime
                        .spool
                        .next_batch(DEFAULT_SPOOL_MAX_EVENTS, DEFAULT_SPOOL_MAX_BYTES)
                    {
                        Ok(batch) if batch.is_empty() => return,
                        Ok(batch) => batch,
                        Err(error) => {
                            tracing::warn!(
                                component = "core",
                                event = "spool_read_failed",
                                err = %error,
                                "failed to read the usage spool"
                            );
                            return;
                        }
                    };
                    let through = batch.iter().map(|record| record.seq).max().unwrap_or(0);
                    let envelope = UsageBatch {
                        protocol_version: PROTOCOL_VERSION,
                        message_id: Uuid::new_v4().to_string(),
                        sent_at: now_rfc3339(),
                        message_type: UsageBatchType::UsageBatch,
                        instance_id: runtime.config.instance_id.clone(),
                        payload: UsageBatchPayload {
                            batch_id: Uuid::new_v4().to_string(),
                            core_version: runtime.config.version.clone(),
                            events: batch.into_iter().map(|record| record.event).collect(),
                        },
                    };
                    match client.usage_batch(&envelope).await {
                        Ok(_) => {
                            if let Err(error) = runtime.spool.ack(through) {
                                tracing::warn!(
                                    component = "core",
                                    event = "spool_ack_failed",
                                    err = %error,
                                    "failed to acknowledge the usage spool"
                                );
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                component = "core",
                                event = "usage_upload_failed",
                                err = %error,
                                "usage batch upload failed; the spool will retry"
                            );
                        }
                    }
                }
            }
        });
        // Registration and the first pull run off the listener path: a valid disk cache
        // can make the instance ready before control answers, and a slow control plane
        // must never delay binding the data port.
        let runtime = self.clone();
        let handle = tokio::spawn(async move {
            if let Err(error) = runtime.register().await {
                tracing::warn!(
                    component = "core",
                    event = "register_failed",
                    err = %error,
                    "core register failed; cached configuration may still be served"
                );
            }
            if runtime.snapshot().is_none()
                && let Err(error) = runtime.pull_config().await
            {
                tracing::warn!(
                    component = "core",
                    event = "initial_config_pull_failed",
                    err = %error,
                    "core has no valid snapshot and could not pull one"
                );
            }
        });
        self.tasks.lock().expect("task lock").push(handle);
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown.send(true);
        let tasks = self.tasks.lock().expect("task lock");
        for task in tasks.iter() {
            task.abort();
        }
    }

    fn spawn_loop<F, Fut>(self: &Arc<Self>, name: &'static str, interval_secs: u64, action: F)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let mut shutdown = self.shutdown.subscribe();
        let interval = Duration::from_secs(interval_secs.max(1));
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = ticker.tick() => action().await,
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
        self.tasks.lock().expect("task lock").push(handle);
        let _ = name;
    }
}

pub struct InflightGuard<'a> {
    runtime: &'a CoreRuntime,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.runtime.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Request-scoped lease hold taken by the core quota preflight.
///
/// The hold keeps reserved capacity out of the local journal for the whole request. A
/// terminal settlement moves the reservation into its pending record; dropping the guard
/// without one releases the unused capacity immediately.
#[derive(Debug)]
pub struct CoreBillingHold {
    runtime: Arc<CoreRuntime>,
    billing_subject: String,
    hold_id: u64,
}

impl CoreBillingHold {
    pub fn billing_subject(&self) -> &str {
        &self.billing_subject
    }
}

impl Drop for CoreBillingHold {
    fn drop(&mut self) {
        self.runtime
            .release_billing_hold(&self.billing_subject, self.hold_id);
    }
}

fn matches_hash(entry: &ConfigToken, digest: &str, token: &str) -> bool {
    let stored = entry.secret_sha256.trim();
    stored == digest
        || stored.strip_prefix("sha256:").is_some_and(|stored| {
            stored.eq_ignore_ascii_case(digest.strip_prefix("sha256:").unwrap_or(""))
        })
        || (!stored.starts_with("sha256:") && stored.eq_ignore_ascii_case(&sha256_hex(token)))
}

fn sha256_hex(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

fn snapshot_limit(limits: &Option<serde_json::Value>, key: &str) -> Option<i64> {
    limits
        .as_ref()?
        .get(key)
        .and_then(serde_json::Value::as_i64)
        .map(|limit| limit.max(0))
}

fn key_usable(key: &ConfigKey, now: i64) -> bool {
    if !key_status_usable(key) {
        return false;
    }
    if let Some(backoffs) = key
        .transient_backoff
        .as_ref()
        .and_then(|value| value.as_array())
    {
        for backoff in backoffs {
            let cooldown = backoff
                .get("cooldown_until")
                .and_then(|value| value.as_i64())
                .unwrap_or(0);
            if cooldown > now {
                return false;
            }
        }
    }
    true
}

/// Status and quota checks shared by rotation and pinned lookups. A pinned key bypasses
/// only the rotation transient-backoff filter, never quarantine, depletion, or disablement.
fn key_status_usable(key: &ConfigKey) -> bool {
    if matches!(
        key.status.as_str(),
        "disabled" | "deleted" | KEY_HEALTH_QUARANTINED | KEY_HEALTH_LOW_QUOTA_DEPLETED
    ) {
        return false;
    }
    key.quota_remaining.is_none_or(|remaining| remaining > 0)
}

fn settings_from_snapshot(snapshot: &ConfigSnapshot) -> crate::SystemSettings {
    let settings = &snapshot.settings;
    let routing = &snapshot.routing;
    let field_i64 = |value: &serde_json::Value, key: &str, default: i64| {
        value
            .get(key)
            .and_then(|value| value.as_i64())
            .unwrap_or(default)
    };
    let field_bool = |value: &serde_json::Value, key: &str, default: bool| {
        value
            .get(key)
            .and_then(|value| value.as_bool())
            .unwrap_or(default)
    };
    let field_string = |value: &serde_json::Value, key: &str, default: &str| {
        value
            .get(key)
            .and_then(|value| value.as_str())
            .unwrap_or(default)
            .to_string()
    };
    let field_strings = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let retention = snapshot
        .retention
        .get("profiles")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_else(crate::default_request_log_retention_settings);
    crate::SystemSettings {
        request_rate_limit: field_i64(settings, "request_rate_limit", crate::REQUEST_RATE_LIMIT),
        auth_token_log_retention_days: field_i64(
            settings,
            "auth_token_log_retention_days",
            crate::default_auth_token_log_retention_days(),
        ),
        mcp_session_affinity_key_count: field_i64(
            routing,
            "mcp_session_affinity_key_count",
            crate::MCP_SESSION_AFFINITY_KEY_COUNT_DEFAULT,
        ),
        rebalance_mcp_enabled: field_bool(routing, "rebalance_mcp_enabled", false),
        rebalance_mcp_session_percent: field_i64(routing, "rebalance_mcp_session_percent", 0),
        api_rebalance_enabled: field_bool(routing, "api_rebalance_enabled", false),
        api_rebalance_percent: field_i64(routing, "api_rebalance_percent", 0),
        upstream_project_id_mode: crate::UpstreamProjectIdMode::from_meta_value(&field_string(
            settings,
            "upstream_project_id_mode",
            "accessToken",
        ))
        .unwrap_or_default(),
        upstream_project_id_fixed_value: field_string(
            settings,
            "upstream_project_id_fixed_value",
            "",
        ),
        upstream_mcp_user_agent: field_string(settings, "upstream_mcp_user_agent", ""),
        upstream_precise_reconciliation_enabled: field_bool(
            settings,
            "upstream_precise_reconciliation_enabled",
            false,
        ),
        recharge_feature_enabled: false,
        recharge_user_enabled: false,
        admin_default_active_users_only: false,
        user_blocked_key_base_limit: 0,
        global_ip_limit: field_i64(settings, "global_ip_limit", 0),
        trusted_proxy_cidrs: field_strings(settings, "trusted_proxy_cidrs"),
        trusted_client_ip_headers: field_strings(settings, "trusted_client_ip_headers"),
        request_log_retention: retention,
    }
}

fn features() -> Vec<String> {
    ["mcp", "http_tavily", "stream_usage", "affinity"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn default_lease_policy() -> LeasePolicy {
    LeasePolicy {
        grant_block_credits: 100,
        grant_block_raw_requests: 50,
        grant_block_business_calls: 50,
        lease_ttl_secs: 600,
        control_timeout_ms: 150,
    }
}

fn event_id(event: &UsageEvent) -> &str {
    super::spool::event_id(event)
}

fn now_ts() -> i64 {
    Utc::now().timestamp()
}

fn affinity_observe_event(
    kind: AffinityKind,
    subject_hash: &str,
    key_id: &str,
    source_request_id: Option<&str>,
    owner_token_id: Option<&str>,
    owner_account_id: Option<&str>,
) -> AffinityObserveEvent {
    AffinityObserveEvent {
        event_id: Uuid::new_v4().to_string(),
        binding_kind: kind_label(kind).to_string(),
        subject_hash: subject_hash.to_string(),
        key_id: key_id.to_string(),
        observed_at: rfc3339(now_ts()),
        owner_token_id: owner_token_id.map(str::to_string),
        owner_account_id: owner_account_id.map(str::to_string),
        source_request_id: source_request_id.map(str::to_string),
    }
}

fn month_start_utc(now: i64) -> i64 {
    use chrono::{Datelike, TimeZone};
    let time = Utc.timestamp_opt(now, 0).single().unwrap_or_else(Utc::now);
    Utc.with_ymd_and_hms(time.year(), time.month(), 1, 0, 0, 0)
        .single()
        .map(|time| time.timestamp())
        .unwrap_or(now)
}

/// Builds the durable IOU for credits the local lease journal could not meter.
///
/// The `RequestEvent` shape is reused instead of adding a protocol variant: `credits`
/// carries the excess, `token_id` or `account_id` names the billed subject, and
/// `request_id` carries the reservation id that produced it. Control keys the event on
/// `event_id`, so the same reservation always maps to one charge per scope.
fn quota_excess_debt_event(
    reservation: &LeaseReservation,
    scope: LeaseScope,
    subject_id: &str,
    credits: i64,
    now: i64,
) -> hikari_protocol::RequestEvent {
    let (token_id, account_id) = match scope {
        LeaseScope::User => (None, Some(subject_id.to_string())),
        LeaseScope::Token => (Some(subject_id.to_string()), None),
    };
    hikari_protocol::RequestEvent {
        event_id: format!(
            "debt-{}-{}-{subject_id}",
            reservation.reservation_id,
            match scope {
                LeaseScope::User => "user",
                LeaseScope::Token => "token",
            }
        ),
        request_id: Some(reservation.reservation_id.clone()),
        occurred_at: Some(rfc3339(now)),
        token_id,
        account_id,
        quota_leases: Vec::new(),
        method: None,
        path: None,
        endpoint: None,
        request_kind: None,
        gateway_mode: None,
        experiment_variant: None,
        proxy_session_id: None,
        routing_subject_hash: None,
        outcome: crate::OUTCOME_SUCCESS.to_string(),
        http_status: None,
        tavily_status: None,
        failure_kind: None,
        credits: Some(credits),
        latency_ms: None,
        ttfb_ms: None,
        request_bytes: None,
        response_bytes: None,
        fallback_reason: None,
        operational_class: Some(OPERATIONAL_CLASS_QUOTA_EXCESS_DEBT.to_string()),
        remote_addr: None,
        client_ip: None,
        client_ip_source: None,
        client_ip_trusted: None,
        ip_headers: Vec::new(),
        forwarded_headers: Vec::new(),
        dropped_headers: Vec::new(),
        request_body_sha256: None,
        response_body_sha256: None,
        request_body_bytes: None,
        response_body_bytes: None,
        body_state: None,
        body_dropped_reason: None,
        attempts: Vec::new(),
    }
}

fn month_end_utc(now: i64) -> i64 {
    use chrono::{Datelike, TimeZone};
    let time = Utc.timestamp_opt(now, 0).single().unwrap_or_else(Utc::now);
    let (year, month) = if time.month() == 12 {
        (time.year() + 1, 1)
    } else {
        (time.year(), time.month() + 1)
    };
    Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0)
        .single()
        .map(|time| time.timestamp())
        .unwrap_or(now)
}

fn now_rfc3339() -> String {
    rfc3339(now_ts())
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_u64(key: &str, default: u64, min: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|value| value.max(min))
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::cache::compute_config_hash;
    use hikari_protocol::QuotaLease;

    async fn mock_control(status: axum::http::StatusCode) -> String {
        use axum::response::IntoResponse;
        let app = axum::Router::new().route(
            "/internal/v1/config",
            axum::routing::get(move || async move { (status, "unavailable").into_response() }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock control");
        });
        format!("http://{address}")
    }

    fn snapshot(revision: u64, now: i64, desired_keys: bool) -> ConfigSnapshot {
        let full_token = "th-tok1-secret";
        ConfigSnapshot {
            protocol_version: PROTOCOL_VERSION,
            config_schema_version: CONFIG_SCHEMA_VERSION,
            revision,
            issued_at: rfc3339(now),
            refresh_after: rfc3339(now + 900),
            expires_at: rfc3339(now + 1800),
            signature: None,
            features: features(),
            lease_policy: default_lease_policy(),
            tokens: vec![ConfigToken {
                id: "tok1".to_string(),
                secret_sha256: format!("sha256:{:x}", Sha256::digest(full_token.as_bytes())),
                enabled: true,
                user_id: Some("usr1".to_string()),
                scope_mode: ScopeMode::Unlimited,
                limits: None,
            }],
            accounts: vec![ConfigAccount {
                id: "usr1".to_string(),
                enabled: true,
                scope_mode: ScopeMode::Limited,
                limits: None,
            }],
            keys: if desired_keys {
                vec![ConfigKey {
                    id: "key1".to_string(),
                    secret: "tvly-secret".to_string(),
                    status: "active".to_string(),
                    quota_limit: None,
                    quota_remaining: Some(10),
                    quota_synced_at: None,
                    transient_backoff: None,
                }]
            } else {
                Vec::new()
            },
            settings: serde_json::json!({
                "request_rate_limit": 12,
                "trusted_proxy_cidrs": ["10.0.0.0/8"],
            }),
            routing: serde_json::json!({
                "rebalance_mcp_enabled": true,
                "mcp_session_affinity_key_count": 3
            }),
            upstream: serde_json::json!({}),
            forward_proxy: None,
            retention: serde_json::json!({}),
            affinity_epoch: 4,
            config_hash: String::new(),
        }
    }

    fn runtime(dir: &Path) -> Arc<CoreRuntime> {
        CoreRuntime::open(CoreRuntimeConfig::offline(dir.to_path_buf(), "instance-1"))
            .expect("runtime")
    }

    #[test]
    fn offline_runtime_is_not_ready_without_a_snapshot_then_becomes_ready() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        assert!(!runtime.is_ready());
        let now = now_ts();
        let mut snapshot = snapshot(1, now, true);
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");
        assert!(runtime.is_ready());
        assert_eq!(runtime.status().config_revision, 1);
        assert_eq!(
            runtime
                .snapshot()
                .expect("snapshot")
                .snapshot
                .affinity_epoch,
            4
        );
    }

    #[test]
    fn snapshot_authenticates_token_and_selects_key() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        let now = now_ts();
        let mut snapshot = snapshot(1, now, true);
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");

        let token = runtime
            .authenticate_token("th-tok1-secret", now)
            .expect("token");
        assert_eq!(token.token_id, "tok1");
        assert_eq!(token.user_id.as_deref(), Some("usr1"));
        assert!(runtime.authenticate_token("th-tok1-wrong", now).is_none());

        let settings = runtime.settings().expect("settings");
        assert_eq!(settings.request_rate_limit, 12);
        assert!(settings.rebalance_mcp_enabled);
        assert_eq!(settings.mcp_session_affinity_key_count, 3);

        let key = runtime.select_key(None, now).expect("key");
        assert_eq!(key.id, "key1");
        assert!(runtime.select_key(Some("key1"), now).is_none());
    }

    #[test]
    fn rotation_and_pinned_lookup_reject_quarantined_and_depleted_keys() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        let now = now_ts();
        let mut snapshot = snapshot(1, now, false);
        let key = |id: &str, status: &str| ConfigKey {
            id: id.to_string(),
            secret: format!("tvly-{id}"),
            status: status.to_string(),
            quota_limit: None,
            quota_remaining: Some(10),
            quota_synced_at: None,
            transient_backoff: None,
        };
        let mut backed_off = key("key-backoff", "active");
        backed_off.transient_backoff = Some(serde_json::json!([{
            "scope": "key",
            "cooldown_until": now + 600,
            "retry_after_secs": 600
        }]));
        snapshot.keys = vec![
            key("key-active", "active"),
            key("key-quarantined", KEY_HEALTH_QUARANTINED),
            key("key-depleted", KEY_HEALTH_LOW_QUOTA_DEPLETED),
            backed_off,
        ];
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");

        assert_eq!(
            runtime.select_key(None, now).expect("active key").id,
            "key-active"
        );
        assert!(runtime.key_by_id("key-quarantined", now).is_none());
        assert!(runtime.key_by_id("key-depleted", now).is_none());
        assert!(
            runtime.key_by_id("key-backoff", now).is_some(),
            "a pinned lookup bypasses rotation transient backoff"
        );
        assert!(
            runtime.select_key(None, now).map(|key| key.id) != Some("key-backoff".to_string()),
            "rotation still skips a backed-off key"
        );
    }

    /// An excess charge that outgrows the local lease journal must still reach control:
    /// the uncovered credits become a durable debt event, and a retry of the same
    /// reservation neither consumes nor spools again.
    #[test]
    fn settle_quota_charge_spools_uncovered_excess_as_debt() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        let now = now_ts();
        let mut snapshot = snapshot(1, now, true);
        snapshot.tokens = vec![ConfigToken {
            id: "tok-excess".to_string(),
            secret_sha256: format!("sha256:{:x}", Sha256::digest(b"th-tok-excess-secret")),
            enabled: true,
            user_id: None,
            scope_mode: ScopeMode::Limited,
            limits: None,
        }];
        snapshot.accounts = Vec::new();
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");

        // The lease journal lives in the same state directory; stop the runtime first so
        // the test can write the grant and reservation directly.
        let window = QuotaWindow {
            month_start: month_start_utc(now),
            month_end: month_end_utc(now),
        };
        let mut reservation = LeaseReservation::default();
        drop(runtime);
        let dir_leases = dir.path().join("leases");
        {
            let mut journal = super::super::lease::LeaseJournal::open(
                &dir_leases,
                super::super::lease::DEFAULT_LEASE_JOURNAL_BYTES,
                now,
            )
            .expect("journal");
            journal
                .grant(
                    &QuotaLease {
                        scope: LeaseScope::Token,
                        subject_id: "tok-excess".to_string(),
                        lease_id: "lease-excess".to_string(),
                        granted: QuotaAmounts {
                            credits: 100,
                            raw_requests: 10,
                            business_calls: 10,
                        },
                        expires_at: now + 600,
                    },
                    window,
                    now,
                )
                .expect("grant");
            journal
                .consume(
                    "lease-excess",
                    QuotaAmounts {
                        credits: 100,
                        raw_requests: 1,
                        business_calls: 1,
                    },
                    None,
                    now,
                )
                .expect("reserve");
        }
        let runtime = CoreRuntime::open(CoreRuntimeConfig::offline(
            dir.path().to_path_buf(),
            "instance-1",
        ))
        .expect("reopen");
        reservation
            .consumptions
            .push(super::super::lease::LeaseConsumption {
                lease_id: "lease-excess".to_string(),
                scope: LeaseScope::Token,
                subject_id: "tok-excess".to_string(),
                consumed: QuotaAmounts {
                    credits: 100,
                    raw_requests: 1,
                    business_calls: 1,
                },
            });

        let actual = QuotaAmounts {
            credits: 120,
            raw_requests: 1,
            business_calls: 1,
        };
        runtime
            .settle_quota_charge("tok-excess", actual, &reservation, now)
            .expect("first settlement");
        runtime
            .settle_quota_charge("tok-excess", actual, &reservation, now + 1)
            .expect("retried settlement");

        let events = runtime
            .spool()
            .replay()
            .expect("spool")
            .into_iter()
            .map(|record| record.event)
            .collect::<Vec<_>>();
        let debts = events
            .iter()
            .filter_map(|event| match event {
                UsageEvent::RequestEvent(request)
                    if request.operational_class.as_deref()
                        == Some(OPERATIONAL_CLASS_QUOTA_EXCESS_DEBT) =>
                {
                    Some(request)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(debts.len(), 1, "one debt event per reservation: {events:?}");
        assert_eq!(
            debts[0].credits,
            Some(20),
            "the uncovered excess is recorded"
        );
        assert_eq!(debts[0].token_id.as_deref(), Some("tok-excess"));
        assert_eq!(
            debts[0].request_id.as_deref(),
            Some(reservation.reservation_id.as_str())
        );
        assert_eq!(
            debts[0].event_id,
            format!("debt-{}-token-tok-excess", reservation.reservation_id)
        );
        let settlements = events
            .iter()
            .filter(|event| matches!(event, UsageEvent::LeaseSettlement(_)))
            .count();
        assert_eq!(settlements, 1, "the retried settle does not re-spool");
    }

    #[test]
    fn draining_desired_state_fails_readiness_after_restart() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        let now = now_ts();
        let mut snapshot = snapshot(1, now, true);
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");
        assert!(runtime.is_ready());
        runtime.begin_drain().expect("drain");
        assert!(!runtime.is_ready());

        let reopened = CoreRuntime::open(CoreRuntimeConfig::offline(
            dir.path().to_path_buf(),
            "instance-1",
        ))
        .expect("reopen");
        assert_eq!(reopened.desired_state(), DesiredState::Draining);
        assert!(!reopened.is_ready());
    }

    #[test]
    fn retired_drain_persists_deadline_and_never_becomes_ready_after_restart() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        let now = now_ts();
        let mut snapshot = snapshot(1, now, true);
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");
        assert!(runtime.is_ready());

        let duplicate = runtime
            .apply_drain(DesiredState::Retired, Some(now + 60), "req-retire")
            .expect("retire");
        assert!(!duplicate);
        assert!(!runtime.is_ready());
        assert_eq!(runtime.status().drain_deadline, Some(now + 60));

        // Replaying the same request id is idempotent and keeps the original deadline.
        assert!(
            runtime
                .apply_drain(DesiredState::Retired, None, "req-retire")
                .expect("repeat")
        );
        assert_eq!(runtime.status().drain_deadline, Some(now + 60));

        let reopened = CoreRuntime::open(CoreRuntimeConfig::offline(
            dir.path().to_path_buf(),
            "instance-1",
        ))
        .expect("reopen");
        assert_eq!(reopened.desired_state(), DesiredState::Retired);
        assert_eq!(reopened.status().drain_deadline, Some(now + 60));
        assert!(!reopened.is_ready());
        assert_eq!(reopened.state_name(now), "retired");
    }

    #[test]
    fn heartbeat_active_does_not_resurrect_a_drained_instance() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        let now = now_ts();
        let mut snapshot = snapshot(1, now, true);
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");
        runtime
            .apply_drain(DesiredState::Retired, Some(now + 60), "req-retire")
            .expect("retire");

        // The global control state is still `active`; the heartbeat response must not
        // overwrite the per-instance retired state or its drain deadline.
        assert!(!runtime.apply_heartbeat_fields(DesiredState::Active, None, 0, 0));
        assert_eq!(runtime.desired_state(), DesiredState::Retired);
        assert_eq!(runtime.status().drain_deadline, Some(now + 60));
        assert!(!runtime.is_ready());
    }

    #[test]
    fn usage_events_are_spooled_and_offsets_survive_reopen() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        runtime.record_usage(UsageEvent::RequestEvent(hikari_protocol::RequestEvent {
            event_id: "e-1".to_string(),
            request_id: None,
            occurred_at: None,
            token_id: None,
            account_id: None,
            quota_leases: Vec::new(),
            method: None,
            path: None,
            endpoint: None,
            request_kind: None,
            gateway_mode: None,
            experiment_variant: None,
            proxy_session_id: None,
            routing_subject_hash: None,
            outcome: "success".to_string(),
            http_status: None,
            tavily_status: None,
            failure_kind: None,
            credits: None,
            latency_ms: None,
            ttfb_ms: None,
            request_bytes: None,
            response_bytes: None,
            fallback_reason: None,
            operational_class: None,
            remote_addr: None,
            client_ip: None,
            client_ip_source: None,
            client_ip_trusted: None,
            ip_headers: Vec::new(),
            forwarded_headers: Vec::new(),
            dropped_headers: Vec::new(),
            request_body_sha256: None,
            response_body_sha256: None,
            request_body_bytes: None,
            response_body_bytes: None,
            body_state: None,
            body_dropped_reason: None,
            attempts: Vec::new(),
        }));
        assert_eq!(runtime.status().spool.unacked_events, 1);
        let reopened = CoreRuntime::open(CoreRuntimeConfig::offline(
            dir.path().to_path_buf(),
            "instance-1",
        ))
        .expect("reopen");
        let batch = reopened.spool().next_batch(10, 1_000_000).expect("batch");
        assert_eq!(batch.len(), 1);
        reopened.spool().ack(1).expect("ack");
        assert_eq!(reopened.status().spool.unacked_events, 0);
    }

    #[test]
    fn expired_snapshot_no_longer_authenticates_or_readies() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = runtime(dir.path());
        let now = now_ts();
        let mut snapshot = snapshot(1, now, true);
        snapshot.expires_at = rfc3339(now + 1);
        snapshot.refresh_after = rfc3339(now);
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");
        assert!(runtime.authenticate_token("th-tok1-secret", now).is_some());
        assert!(
            runtime
                .authenticate_token("th-tok1-secret", now + 60)
                .is_none()
        );
        assert!(!runtime.is_ready_at(now + 60));
    }

    #[tokio::test]
    async fn control_outage_keeps_a_valid_cached_snapshot_ready() {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = mock_control(axum::http::StatusCode::SERVICE_UNAVAILABLE).await;
        let mut config = CoreRuntimeConfig::offline(dir.path().to_path_buf(), "instance-1");
        config.control_url = Some(base);
        let runtime = CoreRuntime::open(config).expect("runtime");
        let now = now_ts();
        let mut snapshot = snapshot(1, now, true);
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        runtime
            .apply_snapshot(snapshot, &raw, SnapshotSource::Test)
            .expect("apply");

        let error = runtime.pull_config().await.expect_err("control is down");
        assert!(error.is_unavailable());
        assert!(runtime.is_ready());
        assert!(runtime.authenticate_token("th-tok1-secret", now).is_some());
    }
}

#[cfg(test)]
mod affinity_tests {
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
        let (base, resolve_calls, _observe_calls) =
            affinity_control(Duration::from_millis(0)).await;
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
        let (base, resolve_calls, _observe_calls) =
            affinity_control(Duration::from_millis(0)).await;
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
        let (base, resolve_calls, _observe_calls) =
            affinity_control(Duration::from_millis(0)).await;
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
}
