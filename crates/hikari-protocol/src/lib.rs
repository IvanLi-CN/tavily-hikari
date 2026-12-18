//! Shared v1 wire types for the core ↔ control exchange protocol.
//!
//! These types mirror `docs/specs/core-control-plane-split/contracts/exchange-v1.md`
//! and are validated against the golden fixtures in
//! `docs/specs/core-control-plane-split/contracts/fixtures/`.
//!
//! The crate intentionally describes the wire shape only: no HTTP clients, no
//! configuration caching, no lease state, and no persistence.

use serde::{Deserialize, Serialize};

/// Protocol major version carried by every exchange payload.
pub const PROTOCOL_VERSION: u32 = 1;

/// RFC 3339 UTC timestamp. Kept opaque at the protocol layer so the crate needs
/// no date-time dependency.
pub type Timestamp = String;

/// Desired lifecycle state owned by the control plane.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Active,
    Draining,
    Retired,
}

/// Scope mode for a quota subject or a configured subject.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScopeMode {
    Limited,
    Unlimited,
    Absent,
}

/// Quota scope carried by lease requests and responses.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LeaseScope {
    User,
    Token,
}

/// Build metadata reported by a core instance.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    pub commit: String,
    pub built_at: Timestamp,
}

// ---------------------------------------------------------------------------
// Register
// ---------------------------------------------------------------------------

/// `POST /internal/v1/register` request body.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RegisterRequest {
    pub protocol_version: u32,
    pub instance_id: String,
    pub version: String,
    pub build: BuildInfo,
    pub config_schema_min: u32,
    pub config_schema_max: u32,
    pub features: Vec<String>,
}

// ---------------------------------------------------------------------------
// Heartbeat
// ---------------------------------------------------------------------------

/// Message discriminator for heartbeat envelopes.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HeartbeatType {
    Heartbeat,
}

/// `POST /internal/v1/heartbeat` envelope.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Heartbeat {
    pub protocol_version: u32,
    pub message_id: String,
    pub sent_at: Timestamp,
    #[serde(rename = "type")]
    pub message_type: HeartbeatType,
    pub instance_id: String,
    pub payload: HeartbeatPayload,
}

/// Heartbeat payload describing runtime, spool, and lease state.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HeartbeatPayload {
    pub desired_state: DesiredState,
    pub state: String,
    pub version: String,
    pub config_revision: u64,
    pub config_source: String,
    #[serde(default)]
    pub config_expires_at: Option<Timestamp>,
    #[serde(default)]
    pub config_refresh_at: Option<Timestamp>,
    pub inflight: u64,
    pub spool: SpoolSummary,
    pub leases: LeaseSummary,
    #[serde(default)]
    pub last_error: Option<ErrorEnvelope>,
}

/// Durable spool summary reported in heartbeats and status responses.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SpoolSummary {
    pub attached: bool,
    pub bytes: u64,
    pub unacked_events: u64,
    #[serde(default)]
    pub oldest_unacked_at: Option<Timestamp>,
    pub last_ack_seq: u64,
    pub dropped_total: u64,
}

/// Locally held quota lease summary.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LeaseSummary {
    pub open: u64,
    pub expiring_soon: u64,
    pub denied_total: u64,
}

/// `POST /internal/v1/heartbeat` response body.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatResponse {
    pub protocol_version: u32,
    pub desired_state: DesiredState,
    #[serde(default)]
    pub drain_deadline: Option<i64>,
    pub config_revision: u64,
    pub affinity_epoch: u64,
    pub retry_after_secs: u64,
}

// ---------------------------------------------------------------------------
// Config snapshot
// ---------------------------------------------------------------------------

/// Full configuration snapshot exchanged by `GET`/`PUT /internal/v1/config`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfigSnapshot {
    pub protocol_version: u32,
    pub config_schema_version: u32,
    pub revision: u64,
    pub issued_at: Timestamp,
    pub refresh_after: Timestamp,
    pub expires_at: Timestamp,
    #[serde(default)]
    pub signature: Option<String>,
    pub features: Vec<String>,
    pub lease_policy: LeasePolicy,
    pub tokens: Vec<ConfigToken>,
    pub accounts: Vec<ConfigAccount>,
    pub keys: Vec<ConfigKey>,
    pub settings: serde_json::Value,
    pub routing: serde_json::Value,
    pub upstream: serde_json::Value,
    #[serde(default)]
    pub forward_proxy: Option<serde_json::Value>,
    pub retention: serde_json::Value,
    pub affinity_epoch: u64,
    pub config_hash: String,
}

/// Lease sizing and timeout policy distributed in the snapshot.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LeasePolicy {
    pub grant_block_credits: i64,
    pub grant_block_raw_requests: i64,
    pub grant_block_business_calls: i64,
    pub lease_ttl_secs: u64,
    pub control_timeout_ms: u64,
}

/// Downstream token entry in the snapshot.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfigToken {
    pub id: String,
    pub secret_sha256: String,
    pub enabled: bool,
    #[serde(default)]
    pub user_id: Option<String>,
    pub scope_mode: ScopeMode,
    /// Token-specific limits/rate parameters; shape evolves with the snapshot schema.
    #[serde(default)]
    pub limits: Option<serde_json::Value>,
}

/// Billed account entry in the snapshot.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfigAccount {
    pub id: String,
    pub enabled: bool,
    pub scope_mode: ScopeMode,
    /// User-scope limits; shape evolves with the snapshot schema.
    #[serde(default)]
    pub limits: Option<serde_json::Value>,
}

/// Upstream key entry in the snapshot.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfigKey {
    pub id: String,
    pub secret: String,
    pub status: String,
    #[serde(default)]
    pub quota_limit: Option<i64>,
    #[serde(default)]
    pub quota_remaining: Option<i64>,
    #[serde(default)]
    pub quota_synced_at: Option<Timestamp>,
    #[serde(default)]
    pub transient_backoff: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Quota leases
// ---------------------------------------------------------------------------

/// Three quota dimensions granted or requested for a lease.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QuotaAmounts {
    pub credits: i64,
    pub raw_requests: i64,
    pub business_calls: i64,
}

/// Billing window covered by a lease request.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaWindow {
    pub month_start: i64,
    pub month_end: i64,
}

/// One user or token subject in a lease request.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LeaseSubject {
    #[serde(default)]
    pub id: Option<String>,
    pub mode: ScopeMode,
    #[serde(default)]
    pub requested: Option<QuotaAmounts>,
}

/// `user` and `token` subjects of a lease request. A subject is null when absent.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LeaseSubjects {
    #[serde(default)]
    pub user: Option<LeaseSubject>,
    #[serde(default)]
    pub token: Option<LeaseSubject>,
}

/// `POST /internal/v1/quota/lease` request body.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct QuotaLeaseRequest {
    pub protocol_version: u32,
    pub request_id: String,
    pub instance_id: String,
    pub snapshot_revision: u64,
    pub window: QuotaWindow,
    pub subjects: LeaseSubjects,
    pub request_kind: String,
    pub reason: String,
}

/// Lease decision returned by the control plane.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LeaseDecision {
    Granted,
    Denied,
    StaleSnapshot,
    Unavailable,
}

/// One granted lease.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct QuotaLease {
    pub scope: LeaseScope,
    pub subject_id: String,
    pub lease_id: String,
    pub granted: QuotaAmounts,
    pub expires_at: i64,
}

/// `POST /internal/v1/quota/lease` response body.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct QuotaLeaseResponse {
    pub protocol_version: u32,
    pub request_id: String,
    pub decision: LeaseDecision,
    #[serde(default)]
    pub leases: Vec<QuotaLease>,
    pub snapshot_revision: u64,
    #[serde(default)]
    pub denied_scope: Option<LeaseScope>,
    #[serde(default)]
    pub reason: Option<String>,
    pub retry_after_secs: u64,
}

// ---------------------------------------------------------------------------
// Usage batches
// ---------------------------------------------------------------------------

/// Message discriminator for usage batch envelopes.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UsageBatchType {
    UsageBatch,
}

/// `POST /internal/v1/usage/batch` envelope.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct UsageBatch {
    pub protocol_version: u32,
    pub message_id: String,
    pub sent_at: Timestamp,
    #[serde(rename = "type")]
    pub message_type: UsageBatchType,
    pub instance_id: String,
    pub payload: UsageBatchPayload,
}

/// Usage batch payload; events may arrive out of order.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct UsageBatchPayload {
    pub batch_id: String,
    pub core_version: String,
    pub events: Vec<UsageEvent>,
}

/// A single usage event, tagged by `kind`.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UsageEvent {
    RequestEvent(RequestEvent),
    LeaseSettlement(LeaseSettlement),
    KeyHealth(KeyHealthEvent),
    AffinityObserve(AffinityObserveEvent),
}

/// Lease reference attached to a request event.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct QuotaLeaseRef {
    pub scope: LeaseScope,
    pub subject_id: String,
    pub lease_id: String,
}

/// One upstream attempt inside a request event.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RequestAttempt {
    pub attempt_index: u32,
    pub key_id: String,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub tavily_status: Option<u16>,
    pub outcome: String,
    #[serde(default)]
    pub failure_kind: Option<String>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
}

/// Terminal request event with billing, routing, client, and attempt details.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RequestEvent {
    pub event_id: String,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub occurred_at: Option<Timestamp>,
    #[serde(default)]
    pub token_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub quota_leases: Vec<QuotaLeaseRef>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub request_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_operation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts_business_quota: Option<bool>,
    #[serde(default)]
    pub gateway_mode: Option<String>,
    #[serde(default)]
    pub experiment_variant: Option<String>,
    #[serde(default)]
    pub proxy_session_id: Option<String>,
    #[serde(default)]
    pub routing_subject_hash: Option<String>,
    pub outcome: String,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub tavily_status: Option<u16>,
    #[serde(default)]
    pub failure_kind: Option<String>,
    #[serde(default)]
    pub credits: Option<i64>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub ttfb_ms: Option<u64>,
    #[serde(default)]
    pub request_bytes: Option<u64>,
    #[serde(default)]
    pub response_bytes: Option<u64>,
    #[serde(default)]
    pub fallback_reason: Option<String>,
    #[serde(default)]
    pub operational_class: Option<String>,
    #[serde(default)]
    pub remote_addr: Option<String>,
    #[serde(default)]
    pub client_ip: Option<String>,
    #[serde(default)]
    pub client_ip_source: Option<String>,
    #[serde(default)]
    pub client_ip_trusted: Option<bool>,
    #[serde(default)]
    pub ip_headers: Vec<String>,
    #[serde(default)]
    pub forwarded_headers: Vec<String>,
    #[serde(default)]
    pub dropped_headers: Vec<String>,
    #[serde(default)]
    pub request_body_sha256: Option<String>,
    #[serde(default)]
    pub response_body_sha256: Option<String>,
    #[serde(default)]
    pub request_body_bytes: Option<u64>,
    #[serde(default)]
    pub response_body_bytes: Option<u64>,
    #[serde(default)]
    pub body_state: Option<String>,
    #[serde(default)]
    pub body_dropped_reason: Option<String>,
    #[serde(default)]
    pub attempts: Vec<RequestAttempt>,
}

/// Settlement of one scope lease: consumed and released amounts.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LeaseSettlement {
    pub event_id: String,
    pub lease_id: String,
    pub scope: LeaseScope,
    pub subject_id: String,
    pub consumed: QuotaAmounts,
    pub released: QuotaAmounts,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Upstream key health, cooldown, or isolation change.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct KeyHealthEvent {
    pub event_id: String,
    pub key_id: String,
    #[serde(default)]
    pub scope: Option<String>,
    pub outcome: String,
    #[serde(default)]
    pub cooldown_until: Option<i64>,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    #[serde(default)]
    pub source_request_id: Option<String>,
}

/// Affinity observation written back after a successful terminal request.
///
/// The event discriminator already occupies `kind`; the contract also names a
/// binding `kind`, so this type carries it as `binding_kind` to keep the JSON
/// object unambiguous.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AffinityObserveEvent {
    pub event_id: String,
    /// Serialized as `binding_kind`; a standalone observe payload may also spell it
    /// `kind` as the contract table does.
    #[serde(alias = "kind")]
    pub binding_kind: String,
    pub subject_hash: String,
    pub key_id: String,
    pub observed_at: Timestamp,
    /// Downstream token that owns the binding. Control refuses to resolve the binding
    /// for a different token, so an observed session cannot be re-attributed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_token_id: Option<String>,
    /// Account backing `owner_token_id`, when the observation knew it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_account_id: Option<String>,
    #[serde(default)]
    pub source_request_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Affinity
// ---------------------------------------------------------------------------

/// Affinity binding kind supported by v1.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AffinityKind {
    McpSession,
    ApiRoute,
    HttpProject,
    ResearchRequest,
}

/// Affinity binding subject.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AffinityBinding {
    pub kind: AffinityKind,
    pub subject_hash: String,
}

/// `POST /internal/v1/affinity/resolve` request body.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AffinityResolveRequest {
    pub protocol_version: u32,
    pub request_id: String,
    pub instance_id: String,
    pub snapshot_revision: u64,
    pub token_id: String,
    #[serde(default)]
    pub account_id: Option<String>,
    pub binding: AffinityBinding,
}

/// `POST /internal/v1/affinity/resolve` response body.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AffinityResolveResponse {
    pub protocol_version: u32,
    pub request_id: String,
    pub found: bool,
    #[serde(default)]
    pub key_id: Option<String>,
    #[serde(default)]
    pub binding_revision: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /internal/v1/affinity/invalidate` request body.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AffinityInvalidate {
    pub protocol_version: u32,
    pub revision: u64,
    pub bindings: Vec<AffinityBinding>,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Error body shared by every internal endpoint.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ErrorEnvelope {
    pub protocol_version: u32,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(default)]
    pub details: serde_json::Value,
}

#[cfg(test)]
mod tests;
