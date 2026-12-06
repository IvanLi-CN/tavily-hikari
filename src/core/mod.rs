//! Core role: configuration snapshots, control client, quota leases, and the durable
//! usage spool.
//!
//! The shared wire types live in the `hikari-protocol` crate. This module owns the
//! instance-local state described by `docs/specs/core-control-plane-split/contracts/
//! core-state.md`: an encrypted snapshot cache, a local lease journal, and an append-only
//! usage spool that is replayed after a crash.

pub mod affinity;
pub mod api;
pub mod billing;
pub mod cache;
pub mod client;
pub mod crypto;
pub mod lease;
pub mod runtime;
pub mod sessions;
pub mod spool;

#[cfg(test)]
mod contract_tests;

pub use affinity::{AffinityCache, AffinityEntry};
pub use billing::{BillingSettleOutcome, PendingBilling};
pub use cache::{CachedSnapshot, SnapshotCache, SnapshotMeta, SnapshotSource};
pub use client::{ConfigFetch, ControlClient, ControlError, RegisterReply, UsageAck};
pub use lease::{HeldLease, LeaseDenial, LeaseJournal, LeaseManager, LeaseReservation};
pub use runtime::{
    CoreBillingHold, CoreRuntime, CoreRuntimeConfig, CoreStatus, KEY_HEALTH_BACKOFF_CLEARED,
    KEY_HEALTH_BACKOFF_SET, KEY_HEALTH_LOW_QUOTA_DEPLETED, KEY_HEALTH_MARKED_EXHAUSTED,
    KEY_HEALTH_QUARANTINED, KEY_HEALTH_RESTORED_ACTIVE, OPERATIONAL_CLASS_QUOTA_EXCESS_DEBT,
    OPERATIONAL_CLASS_REBALANCE_AUDIT, OPERATIONAL_CLASS_RECONCILIATION_RESEARCH_TERMINAL,
    OPERATIONAL_CLASS_RECONCILIATION_USAGE,
};
pub use sessions::McpSessionCache;
pub use spool::{SpoolLimits, SpoolRecord, UsageSpool};
