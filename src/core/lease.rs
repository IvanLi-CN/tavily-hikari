//! Local quota lease journal.
//!
//! Leases are granted by the control ledger and consumed locally. Every grant, consume,
//! settle, and expire is appended to `leases.jsonl`; reopening the journal replays the
//! tail so a core restart never forgets an open reservation. Limited scopes fail closed:
//! when the local journal cannot cover a request and control cannot grant more, the
//! request is denied instead of borrowing unmetered capacity.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use hikari_protocol::{
    LeaseDecision, LeasePolicy, LeaseScope, LeaseSettlement, LeaseSubject, LeaseSubjects,
    PROTOCOL_VERSION, QuotaAmounts, QuotaLease, QuotaLeaseRequest, QuotaWindow, ScopeMode,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::client::{ControlClient, ControlError};
use super::crypto::{atomic_write, read_json, write_json};

const JOURNAL_FILE: &str = "leases.jsonl";
const CHECKPOINT_FILE: &str = "checkpoint.json";
const JOURNAL_FORMAT_VERSION: u8 = 1;
pub const DEFAULT_LEASE_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldLease {
    pub scope: LeaseScope,
    pub subject_id: String,
    pub lease_id: String,
    pub granted: QuotaAmounts,
    pub consumed: QuotaAmounts,
    pub released: QuotaAmounts,
    pub window_start: i64,
    pub window_end: i64,
    pub expires_at: i64,
}

impl HeldLease {
    pub fn outstanding(&self) -> QuotaAmounts {
        QuotaAmounts {
            credits: (self.granted.credits - self.consumed.credits - self.released.credits).max(0),
            raw_requests: (self.granted.raw_requests
                - self.consumed.raw_requests
                - self.released.raw_requests)
                .max(0),
            business_calls: (self.granted.business_calls
                - self.consumed.business_calls
                - self.released.business_calls)
                .max(0),
        }
    }

    fn covers(&self, requested: QuotaAmounts) -> bool {
        let outstanding = self.outstanding();
        outstanding.credits >= requested.credits
            && outstanding.raw_requests >= requested.raw_requests
            && outstanding.business_calls >= requested.business_calls
    }

    fn terminal(&self) -> bool {
        let remaining = self.outstanding();
        remaining.credits == 0 && remaining.raw_requests == 0 && remaining.business_calls == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseReservation {
    /// Identity of one logical reservation, created once when the block is reserved.
    /// Settlement event ids derive from it so a retried terminal charge reuses the
    /// same ids instead of charging control a second time.
    pub reservation_id: String,
    pub consumptions: Vec<LeaseConsumption>,
}

impl Default for LeaseReservation {
    fn default() -> Self {
        Self {
            reservation_id: Uuid::new_v4().to_string(),
            consumptions: Vec::new(),
        }
    }
}

/// Stable id of the settlement event for one reservation and lease. Control keys its
/// materialization marker on this id, so a replay of the same settlement is a no-op.
fn settlement_event_id(reservation_id: &str, lease_id: &str) -> String {
    format!("settle-{reservation_id}-{lease_id}")
}

/// Settlements already applied in this journal file, keyed by reservation id.
///
/// A terminal charge can be retried after a later step failed. The reservation itself is
/// journaled when it consumes capacity, and the settle entry carries its `reservation_id`,
/// so the derived event ids are stable. Keeping the recorded events here lets the retry
/// return them instead of releasing the reservation a second time.
#[derive(Debug, Default)]
struct SettledReservations {
    events: HashMap<String, Vec<LeaseSettlement>>,
    order: VecDeque<String>,
}

/// Retries only happen while the pending billing record is in memory, so the cache is
/// bounded well above the request rate of one billing subject.
const SETTLED_RESERVATIONS: usize = 8_192;

impl SettledReservations {
    fn record(&mut self, reservation_id: &str, event: LeaseSettlement) {
        let entry = self
            .events
            .entry(reservation_id.to_string())
            .or_insert_with(|| {
                self.order.push_back(reservation_id.to_string());
                Vec::new()
            });
        entry.push(event);
        while self.order.len() > SETTLED_RESERVATIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.events.remove(&oldest);
            }
        }
    }

    fn contains(&self, reservation_id: &str) -> bool {
        self.events.contains_key(reservation_id)
    }

    fn forget_missing_leases(&mut self, leases: &HashMap<String, HeldLease>) {
        self.events.retain(|_, events| {
            events
                .iter()
                .any(|event| leases.contains_key(&event.lease_id))
        });
        self.order.retain(|id| self.events.contains_key(id));
    }
}

/// Local excess charge recorded for one reservation and scope.
///
/// A terminal charge may need credits above the reservation. The journal meters that from
/// the remaining local capacity and records which lease paid how much. The runtime then
/// spools one settlement per paid lease plus a debt event for the shortfall. Recording the
/// per-lease amounts, not just the total, lets a retried charge rebuild byte-identical
/// events (same ids and amounts); control's event-id marker makes the replay a no-op.
#[derive(Debug, Default)]
struct ExcessCharges {
    taken: HashMap<(String, LeaseScope), Vec<(String, i64)>>,
    order: VecDeque<(String, LeaseScope)>,
}

impl ExcessCharges {
    fn record(&mut self, reservation_id: &str, scope: LeaseScope, lease_id: &str, credits: i64) {
        let key = (reservation_id.to_string(), scope);
        let entry = self.taken.entry(key.clone()).or_insert_with(|| {
            self.order.push_back(key);
            Vec::new()
        });
        entry.push((lease_id.to_string(), credits));
        while self.order.len() > SETTLED_RESERVATIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.taken.remove(&oldest);
            }
        }
    }

    fn get(&self, reservation_id: &str, scope: LeaseScope) -> Option<&[(String, i64)]> {
        self.taken
            .get(&(reservation_id.to_string(), scope))
            .map(Vec::as_slice)
    }
}

/// One scope's share of a terminal excess charge.
#[derive(Debug)]
pub struct ExcessCharge {
    /// Credits actually taken from local leases for this scope.
    pub consumed_credits: i64,
    /// One settlement per lease that paid the excess. Rebuilt identically on a retry.
    pub settlements: Vec<LeaseSettlement>,
    /// True when this reservation already applied the charge in this journal.
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseConsumption {
    pub lease_id: String,
    pub scope: LeaseScope,
    pub subject_id: String,
    pub consumed: QuotaAmounts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseDenial {
    QuotaExhausted {
        scope: LeaseScope,
        reason: String,
    },
    StaleSnapshot,
    Unavailable(String),
    NoLocalLease {
        scope: LeaseScope,
        subject_id: String,
    },
}

impl std::fmt::Display for LeaseDenial {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QuotaExhausted { scope, reason } => {
                write!(formatter, "quota denied for {scope:?} scope: {reason}")
            }
            Self::StaleSnapshot => write!(formatter, "control requires a fresher snapshot"),
            Self::Unavailable(message) => write!(formatter, "lease control unavailable: {message}"),
            Self::NoLocalLease { scope, subject_id } => write!(
                formatter,
                "no local {scope:?} lease covers subject {subject_id}"
            ),
        }
    }
}

impl std::error::Error for LeaseDenial {}

#[derive(Debug, Serialize, Deserialize)]
struct JournalEntry {
    v: u8,
    seq: u64,
    kind: String,
    lease_id: String,
    scope: LeaseScope,
    subject_id: String,
    #[serde(default)]
    granted: Option<QuotaAmounts>,
    #[serde(default)]
    consumed: Option<QuotaAmounts>,
    #[serde(default)]
    released: Option<QuotaAmounts>,
    #[serde(default)]
    window_start: Option<i64>,
    #[serde(default)]
    window_end: Option<i64>,
    #[serde(default)]
    expires_at: Option<i64>,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reservation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Checkpoint {
    format_version: u8,
    seq: u64,
    open_leases: usize,
    #[serde(default)]
    denied_total: u64,
    compacted_at: i64,
}

/// Append-only local lease journal.
pub struct LeaseJournal {
    dir: PathBuf,
    journal_path: PathBuf,
    file: File,
    bytes: u64,
    seq: u64,
    max_bytes: u64,
    leases: HashMap<String, HeldLease>,
    settled: SettledReservations,
    excess: ExcessCharges,
    denied_total: u64,
}

impl std::fmt::Debug for LeaseJournal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LeaseJournal")
            .field("dir", &self.dir)
            .field("seq", &self.seq)
            .field("open_leases", &self.leases.len())
            .field("bytes", &self.bytes)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl LeaseJournal {
    pub fn open(dir: &Path, max_bytes: u64, now: i64) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let journal_path = dir.join(JOURNAL_FILE);
        let mut leases = HashMap::new();
        let mut settled = SettledReservations::default();
        let mut excess = ExcessCharges::default();
        let mut seq = 0_u64;
        let mut valid_bytes = 0_u64;
        let mut denied_total = 0_u64;
        if let Ok(bytes) = fs::read(&journal_path) {
            let mut offset = 0_usize;
            for line in bytes.split_inclusive(|byte| *byte == b'\n') {
                let tail = !line.ends_with(b"\n");
                let text = std::str::from_utf8(line).unwrap_or("");
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    offset += line.len();
                    valid_bytes = offset as u64;
                    continue;
                }
                let parsed = serde_json::from_str::<JournalEntry>(trimmed)
                    .ok()
                    .filter(|entry| entry.v == JOURNAL_FORMAT_VERSION);
                let Some(entry) = parsed else {
                    if tail {
                        // A torn trailing write: the record never completed, so truncating it
                        // loses nothing and keeps the next append aligned.
                        break;
                    }
                    // A complete but unparsable record means later grants are still readable.
                    // Truncating here would erase them, so stop and report instead.
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "{JOURNAL_FILE} is corrupt at byte {offset}: the record is neither a \
                             valid journal entry nor a torn tail; later grants were not replayed"
                        ),
                    ));
                };
                seq = seq.max(entry.seq);
                apply_entry(&mut leases, &mut settled, &mut excess, &entry, now);
                offset += line.len();
                valid_bytes = offset as u64;
            }
            if valid_bytes < bytes.len() as u64 {
                let file = OpenOptions::new().write(true).open(&journal_path)?;
                file.set_len(valid_bytes)?;
                file.sync_all()?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&journal_path)?;
        if let Some(checkpoint) = read_json::<Checkpoint>(&dir.join(CHECKPOINT_FILE))? {
            denied_total = checkpoint.denied_total;
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            journal_path,
            file,
            bytes: valid_bytes,
            seq,
            max_bytes: max_bytes.max(1024 * 1024),
            leases,
            settled,
            excess,
            denied_total,
        })
    }

    pub fn leases(&self) -> impl Iterator<Item = &HeldLease> {
        self.leases.values()
    }

    pub fn denied_total(&self) -> u64 {
        self.denied_total
    }

    pub fn increment_denied(&mut self) -> u64 {
        self.denied_total = self.denied_total.saturating_add(1);
        self.denied_total
    }

    pub fn available(
        &self,
        scope: LeaseScope,
        subject_id: &str,
        window_start: i64,
        now: i64,
    ) -> QuotaAmounts {
        let mut total = QuotaAmounts::default();
        for lease in self.leases.values() {
            if lease.scope != scope
                || lease.subject_id != subject_id
                || lease.window_start != window_start
                || lease.expires_at <= now
            {
                continue;
            }
            let outstanding = lease.outstanding();
            total.credits = total.credits.saturating_add(outstanding.credits);
            total.raw_requests = total.raw_requests.saturating_add(outstanding.raw_requests);
            total.business_calls = total
                .business_calls
                .saturating_add(outstanding.business_calls);
        }
        total
    }

    pub fn grant(&mut self, lease: &QuotaLease, window: QuotaWindow, now: i64) -> io::Result<()> {
        if self.leases.contains_key(&lease.lease_id) {
            return Ok(());
        }
        let held = HeldLease {
            scope: lease.scope,
            subject_id: lease.subject_id.clone(),
            lease_id: lease.lease_id.clone(),
            granted: lease.granted,
            consumed: QuotaAmounts::default(),
            released: QuotaAmounts::default(),
            window_start: window.month_start,
            window_end: window.month_end,
            expires_at: lease.expires_at,
        };
        self.leases.insert(held.lease_id.clone(), held);
        self.append(JournalEntry {
            v: JOURNAL_FORMAT_VERSION,
            seq: 0,
            kind: "grant".to_string(),
            lease_id: lease.lease_id.clone(),
            scope: lease.scope,
            subject_id: lease.subject_id.clone(),
            granted: Some(lease.granted),
            consumed: None,
            released: None,
            window_start: Some(window.month_start),
            window_end: Some(window.month_end),
            expires_at: Some(lease.expires_at),
            request_id: None,
            reservation_id: None,
            reason: None,
            at: now,
        })
    }

    pub fn consume(
        &mut self,
        lease_id: &str,
        consumed: QuotaAmounts,
        request_id: Option<&str>,
        now: i64,
    ) -> io::Result<()> {
        self.consume_linked(lease_id, consumed, request_id, None, now)
    }

    /// Records a consume entry, optionally linked to the reservation of a terminal excess
    /// charge. The link lets journal replay rebuild which lease paid how much for that
    /// reservation, so a retried charge produces identical settlements.
    fn consume_linked(
        &mut self,
        lease_id: &str,
        consumed: QuotaAmounts,
        request_id: Option<&str>,
        reservation_id: Option<&str>,
        now: i64,
    ) -> io::Result<()> {
        let Some(lease) = self.leases.get_mut(lease_id) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "lease is not open in the local journal",
            ));
        };
        lease.consumed.credits = lease.consumed.credits.saturating_add(consumed.credits);
        lease.consumed.raw_requests = lease
            .consumed
            .raw_requests
            .saturating_add(consumed.raw_requests);
        lease.consumed.business_calls = lease
            .consumed
            .business_calls
            .saturating_add(consumed.business_calls);
        let scope = lease.scope;
        let subject_id = lease.subject_id.clone();
        self.append(JournalEntry {
            v: JOURNAL_FORMAT_VERSION,
            seq: 0,
            kind: "consume".to_string(),
            lease_id: lease_id.to_string(),
            scope,
            subject_id,
            granted: None,
            consumed: Some(consumed),
            released: None,
            window_start: None,
            window_end: None,
            expires_at: None,
            request_id: request_id.map(str::to_string),
            reservation_id: reservation_id.map(str::to_string),
            reason: None,
            at: now,
        })
    }

    /// Records a terminal settlement and returns the event to spool for control.
    pub fn settle(
        &mut self,
        reservation: &LeaseReservation,
        actual: QuotaAmounts,
        reason: Option<&str>,
        now: i64,
    ) -> io::Result<Vec<LeaseSettlement>> {
        self.settle_once(reservation, actual, reason, now)
            .map(|(events, _)| events)
    }

    /// Records a terminal settlement and reports whether this reservation was already
    /// settled. A replay returns the recorded events without touching the journal again.
    pub fn settle_once(
        &mut self,
        reservation: &LeaseReservation,
        actual: QuotaAmounts,
        reason: Option<&str>,
        now: i64,
    ) -> io::Result<(Vec<LeaseSettlement>, bool)> {
        // The same reservation can be settled again when a later step of the terminal
        // charge fails and the pending record is retried. Return the recorded events; the
        // journal must not release the reservation a second time.
        if let Some(events) = self.settled.events.get(&reservation.reservation_id) {
            return Ok((events.clone(), true));
        }
        let mut remaining = actual;
        let mut events = Vec::with_capacity(reservation.consumptions.len());
        for consumption in &reservation.consumptions {
            let Some(lease) = self.leases.get_mut(&consumption.lease_id) else {
                continue;
            };
            let consumed = QuotaAmounts {
                credits: remaining.credits.min(consumption.consumed.credits).max(0),
                raw_requests: remaining
                    .raw_requests
                    .min(consumption.consumed.raw_requests)
                    .max(0),
                business_calls: remaining
                    .business_calls
                    .min(consumption.consumed.business_calls)
                    .max(0),
            };
            remaining.credits = (remaining.credits - consumed.credits).max(0);
            remaining.raw_requests = (remaining.raw_requests - consumed.raw_requests).max(0);
            remaining.business_calls = (remaining.business_calls - consumed.business_calls).max(0);

            // The reservation pre-consumed its full requested block. The unused part
            // leaves this instance's capacity for good and is reported as released, so
            // control returns it to the global pool without any core still holding it.
            let released = QuotaAmounts {
                credits: (consumption.consumed.credits - consumed.credits).max(0),
                raw_requests: (consumption.consumed.raw_requests - consumed.raw_requests).max(0),
                business_calls: (consumption.consumed.business_calls - consumed.business_calls)
                    .max(0),
            };
            lease.consumed.credits = lease.consumed.credits.saturating_sub(released.credits);
            lease.consumed.raw_requests = lease
                .consumed
                .raw_requests
                .saturating_sub(released.raw_requests);
            lease.consumed.business_calls = lease
                .consumed
                .business_calls
                .saturating_sub(released.business_calls);
            lease.released.credits = lease.released.credits.saturating_add(released.credits);
            lease.released.raw_requests = lease
                .released
                .raw_requests
                .saturating_add(released.raw_requests);
            lease.released.business_calls = lease
                .released
                .business_calls
                .saturating_add(released.business_calls);
            let scope = lease.scope;
            let subject_id = lease.subject_id.clone();
            self.append(JournalEntry {
                v: JOURNAL_FORMAT_VERSION,
                seq: 0,
                kind: "settle".to_string(),
                lease_id: consumption.lease_id.clone(),
                scope,
                subject_id: subject_id.clone(),
                granted: None,
                consumed: Some(consumed),
                released: Some(released),
                window_start: None,
                window_end: None,
                expires_at: None,
                request_id: None,
                reservation_id: Some(reservation.reservation_id.clone()),
                reason: reason.map(str::to_string),
                at: now,
            })?;
            events.push(LeaseSettlement {
                event_id: settlement_event_id(&reservation.reservation_id, &consumption.lease_id),
                lease_id: consumption.lease_id.clone(),
                scope,
                subject_id,
                consumed,
                released,
                reason: reason.map(str::to_string),
            });
        }
        for event in &events {
            self.settled
                .record(&reservation.reservation_id, event.clone());
        }
        Ok((events, false))
    }

    /// Charges credits above a reservation from the remaining local capacity.
    ///
    /// The result is recorded against the reservation id, so a retried terminal charge
    /// reuses the recorded amount and does not consume the local journal twice. Control
    /// receives one settlement per touched lease, keyed by a deterministic event id.
    pub fn consume_excess(
        &mut self,
        reservation_id: &str,
        scope: LeaseScope,
        subject_id: &str,
        requested_credits: i64,
        window_start: i64,
        now: i64,
    ) -> io::Result<ExcessCharge> {
        if let Some(taken) = self.excess.get(reservation_id, scope) {
            // A retry of the same terminal charge: rebuild the settlements from the
            // journaled amounts. Control keys materialization on their ids, so sending
            // them again cannot double-charge; the local journal is not touched.
            let mut settlements = Vec::new();
            let mut consumed_credits = 0_i64;
            for (lease_id, credits) in taken {
                if *credits <= 0 {
                    continue;
                }
                consumed_credits += credits;
                settlements.push(LeaseSettlement {
                    event_id: format!("excess-{reservation_id}-{lease_id}"),
                    lease_id: lease_id.clone(),
                    scope,
                    subject_id: subject_id.to_string(),
                    consumed: QuotaAmounts {
                        credits: *credits,
                        raw_requests: 0,
                        business_calls: 0,
                    },
                    released: QuotaAmounts::default(),
                    reason: Some("quota_excess".to_string()),
                });
            }
            return Ok(ExcessCharge {
                consumed_credits,
                settlements,
                replayed: true,
            });
        }
        let mut remaining = requested_credits.max(0);
        let mut settlements = Vec::new();
        let mut lease_ids = self
            .leases
            .values()
            .filter(|lease| {
                lease.scope == scope
                    && lease.subject_id == subject_id
                    && lease.window_start == window_start
                    && lease.expires_at > now
                    && !lease.terminal()
            })
            .map(|lease| (lease.expires_at, lease.lease_id.clone()))
            .collect::<Vec<_>>();
        lease_ids.sort();
        for (_, lease_id) in lease_ids {
            if remaining <= 0 {
                break;
            }
            let Some(lease) = self.leases.get(&lease_id) else {
                continue;
            };
            let take = remaining.min(lease.outstanding().credits);
            if take <= 0 {
                continue;
            }
            let consumed = QuotaAmounts {
                credits: take,
                raw_requests: 0,
                business_calls: 0,
            };
            // One entry per lease: the consume carries the reservation link, so replay
            // can rebuild the same excess settlements without a second record kind.
            self.consume_linked(&lease_id, consumed, None, Some(reservation_id), now)?;
            self.excess.record(reservation_id, scope, &lease_id, take);
            remaining -= take;
            settlements.push(LeaseSettlement {
                event_id: format!("excess-{reservation_id}-{lease_id}"),
                lease_id,
                scope,
                subject_id: subject_id.to_string(),
                consumed,
                released: QuotaAmounts::default(),
                reason: Some("quota_excess".to_string()),
            });
        }
        let taken = requested_credits.max(0) - remaining;
        if taken == 0 {
            // Record the empty charge too, so a retry does not scan the journal again.
            self.excess.record(reservation_id, scope, "", 0);
        }
        Ok(ExcessCharge {
            consumed_credits: taken,
            settlements,
            replayed: false,
        })
    }

    pub fn expire(&mut self, now: i64) -> io::Result<Vec<String>> {
        let expired = self
            .leases
            .values()
            .filter(|lease| lease.expires_at <= now && !lease.terminal())
            .map(|lease| lease.lease_id.clone())
            .collect::<Vec<_>>();
        for lease_id in &expired {
            let Some(lease) = self.leases.get(lease_id) else {
                continue;
            };
            let scope = lease.scope;
            let subject_id = lease.subject_id.clone();
            self.append(JournalEntry {
                v: JOURNAL_FORMAT_VERSION,
                seq: 0,
                kind: "expire".to_string(),
                lease_id: lease_id.clone(),
                scope,
                subject_id,
                granted: None,
                consumed: None,
                released: None,
                window_start: None,
                window_end: None,
                expires_at: None,
                request_id: None,
                reservation_id: None,
                reason: None,
                at: now,
            })?;
        }
        Ok(expired)
    }

    pub fn compact(&mut self, now: i64) -> io::Result<()> {
        let mut lines = Vec::new();
        for lease in self.leases.values() {
            if lease.expires_at + 3600 <= now {
                continue;
            }
            let entry = JournalEntry {
                v: JOURNAL_FORMAT_VERSION,
                seq: self.seq,
                kind: "grant".to_string(),
                lease_id: lease.lease_id.clone(),
                scope: lease.scope,
                subject_id: lease.subject_id.clone(),
                granted: Some(lease.granted),
                consumed: Some(lease.consumed),
                released: Some(lease.released),
                window_start: Some(lease.window_start),
                window_end: Some(lease.window_end),
                expires_at: Some(lease.expires_at),
                request_id: None,
                reservation_id: None,
                reason: None,
                at: now,
            };
            let bytes = serde_json::to_vec(&entry)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            if !bytes.is_empty() {
                lines.extend_from_slice(&bytes);
                lines.push(b'\n');
            }
        }
        atomic_write(&self.journal_path, &lines)?;
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&self.journal_path)?;
        self.bytes = lines.len() as u64;
        self.settled.forget_missing_leases(&self.leases);
        self.excess
            .taken
            .retain(|(reservation_id, _), _| self.settled.contains(reservation_id));
        self.excess
            .order
            .retain(|key| self.excess.taken.contains_key(key));
        write_json(
            &self.dir.join(CHECKPOINT_FILE),
            &Checkpoint {
                format_version: JOURNAL_FORMAT_VERSION,
                seq: self.seq,
                open_leases: self
                    .leases
                    .values()
                    .filter(|lease| !lease.terminal())
                    .count(),
                denied_total: self.denied_total,
                compacted_at: now,
            },
        )
    }

    fn append(&mut self, mut entry: JournalEntry) -> io::Result<()> {
        self.seq = self.seq.saturating_add(1);
        entry.seq = self.seq;
        let mut bytes = serde_json::to_vec(&entry)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        bytes.push(b'\n');
        self.file.write_all(&bytes)?;
        self.file.sync_data()?;
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        if self.bytes > self.max_bytes {
            self.compact(entry.at)?;
        }
        Ok(())
    }
}

fn apply_entry(
    leases: &mut HashMap<String, HeldLease>,
    settled: &mut SettledReservations,
    excess: &mut ExcessCharges,
    entry: &JournalEntry,
    _now: i64,
) {
    match entry.kind.as_str() {
        "grant" => {
            let Some(granted) = entry.granted else {
                return;
            };
            leases.entry(entry.lease_id.clone()).or_insert(HeldLease {
                scope: entry.scope,
                subject_id: entry.subject_id.clone(),
                lease_id: entry.lease_id.clone(),
                granted,
                consumed: entry.consumed.unwrap_or_default(),
                released: entry.released.unwrap_or_default(),
                window_start: entry.window_start.unwrap_or(0),
                window_end: entry.window_end.unwrap_or(0),
                expires_at: entry.expires_at.unwrap_or(0),
            });
        }
        "consume" => {
            if let Some(lease) = leases.get_mut(&entry.lease_id)
                && let Some(consumed) = entry.consumed
            {
                lease.consumed.credits = lease.consumed.credits.saturating_add(consumed.credits);
                lease.consumed.raw_requests = lease
                    .consumed
                    .raw_requests
                    .saturating_add(consumed.raw_requests);
                lease.consumed.business_calls = lease
                    .consumed
                    .business_calls
                    .saturating_add(consumed.business_calls);
                if let Some(reservation_id) = entry.reservation_id.as_deref() {
                    excess.record(
                        reservation_id,
                        entry.scope,
                        &entry.lease_id,
                        consumed.credits,
                    );
                }
            }
        }
        "settle" => {
            if let Some(lease) = leases.get_mut(&entry.lease_id)
                && let Some(released) = entry.released
            {
                lease.consumed.credits = lease.consumed.credits.saturating_sub(released.credits);
                lease.consumed.raw_requests = lease
                    .consumed
                    .raw_requests
                    .saturating_sub(released.raw_requests);
                lease.consumed.business_calls = lease
                    .consumed
                    .business_calls
                    .saturating_sub(released.business_calls);
                lease.released.credits = lease.released.credits.saturating_add(released.credits);
                lease.released.raw_requests = lease
                    .released
                    .raw_requests
                    .saturating_add(released.raw_requests);
                lease.released.business_calls = lease
                    .released
                    .business_calls
                    .saturating_add(released.business_calls);
                // Rebuild the same event the live settle call produced so a retry after a
                // restart is idempotent for this journal file.
                if let Some(reservation_id) = entry.reservation_id.as_deref() {
                    settled.record(
                        reservation_id,
                        LeaseSettlement {
                            event_id: settlement_event_id(reservation_id, &entry.lease_id),
                            lease_id: entry.lease_id.clone(),
                            scope: entry.scope,
                            subject_id: entry.subject_id.clone(),
                            consumed: entry.consumed.unwrap_or_default(),
                            released,
                            reason: entry.reason.clone(),
                        },
                    );
                }
            }
        }
        "expire" => {
            if let Some(lease) = leases.get_mut(&entry.lease_id) {
                let outstanding = lease.outstanding();
                lease.released.credits = lease.released.credits.saturating_add(outstanding.credits);
                lease.released.raw_requests = lease
                    .released
                    .raw_requests
                    .saturating_add(outstanding.raw_requests);
                lease.released.business_calls = lease
                    .released
                    .business_calls
                    .saturating_add(outstanding.business_calls);
            }
        }
        _ => {}
    }
}

/// Lease manager that combines the local journal with the control grant endpoint.
pub struct LeaseManager {
    journal: Mutex<LeaseJournal>,
    client: Option<ControlClient>,
    policy: LeasePolicy,
    instance_id: String,
    denied_total: AtomicU64,
}

impl std::fmt::Debug for LeaseManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LeaseManager")
            .field("client", &self.client.is_some())
            .field("policy", &self.policy)
            .field("instance_id", &self.instance_id)
            .finish_non_exhaustive()
    }
}

impl LeaseManager {
    pub fn new(
        dir: &Path,
        client: Option<ControlClient>,
        policy: LeasePolicy,
        instance_id: &str,
        max_bytes: u64,
        now: i64,
    ) -> io::Result<Self> {
        let journal = LeaseJournal::open(dir, max_bytes, now)?;
        let denied_total = journal.denied_total();
        Ok(Self {
            journal: Mutex::new(journal),
            client,
            policy,
            instance_id: instance_id.to_string(),
            denied_total: AtomicU64::new(denied_total),
        })
    }

    pub fn policy(&self) -> &LeasePolicy {
        &self.policy
    }

    pub fn replace_policy(&mut self, policy: LeasePolicy) {
        self.policy = policy;
    }

    pub fn denied_total(&self) -> u64 {
        self.denied_total.load(Ordering::Relaxed)
    }

    pub fn available(
        &self,
        scope: LeaseScope,
        subject_id: &str,
        window_start: i64,
        now: i64,
    ) -> QuotaAmounts {
        self.journal()
            .available(scope, subject_id, window_start, now)
    }

    fn journal(&self) -> MutexGuard<'_, LeaseJournal> {
        self.journal.lock().expect("lease journal lock")
    }

    /// Requests one lease block for every limited subject, then consumes `requested`.
    pub async fn reserve(
        &self,
        subjects: &LeaseSubjects,
        snapshot_revision: u64,
        window: QuotaWindow,
        now: i64,
        request_kind: &str,
    ) -> Result<LeaseReservation, LeaseDenial> {
        let required = limited_requirements(subjects)?;
        // One logical reservation owns one request id. A transport retry inside
        // `request_control` reuses it so control replays the committed grant instead of
        // issuing a second block.
        let request_id = Uuid::new_v4().to_string();
        if !self.can_cover(&required, window, now)
            && let Err(error) = self
                .request_control(
                    subjects,
                    snapshot_revision,
                    window,
                    now,
                    request_kind,
                    &request_id,
                )
                .await
        {
            if matches!(error, LeaseDenial::QuotaExhausted { .. }) {
                let mut journal = self.journal();
                journal.increment_denied();
                self.denied_total
                    .store(journal.denied_total(), Ordering::Relaxed);
            }
            return Err(error);
        }
        let mut journal = self.journal();
        if !journal_can_cover(&journal, &required, window, now) {
            journal.increment_denied();
            self.denied_total
                .store(journal.denied_total(), Ordering::Relaxed);
            let (scope, subject_id) = required
                .first()
                .map(|(scope, subject, _)| (*scope, subject.clone()))
                .unwrap_or((LeaseScope::Token, String::new()));
            return Err(LeaseDenial::NoLocalLease { scope, subject_id });
        }

        let mut reservation = LeaseReservation::default();
        for (scope, subject_id, requested) in required {
            let mut remaining = requested;
            let mut lease_ids = journal
                .leases
                .values()
                .filter(|lease| {
                    lease.scope == scope
                        && lease.subject_id == subject_id
                        && lease.window_start == window.month_start
                        && lease.expires_at > now
                        && !lease.terminal()
                })
                .map(|lease| (lease.expires_at, lease.lease_id.clone()))
                .collect::<Vec<_>>();
            lease_ids.sort();
            for (_, lease_id) in lease_ids {
                if remaining.credits <= 0
                    && remaining.raw_requests <= 0
                    && remaining.business_calls <= 0
                {
                    break;
                }
                let Some(lease) = journal.leases.get(&lease_id) else {
                    continue;
                };
                let outstanding = lease.outstanding();
                let take = QuotaAmounts {
                    credits: remaining.credits.min(outstanding.credits),
                    raw_requests: remaining.raw_requests.min(outstanding.raw_requests),
                    business_calls: remaining.business_calls.min(outstanding.business_calls),
                };
                if take.credits == 0 && take.raw_requests == 0 && take.business_calls == 0 {
                    continue;
                }
                reservation.consumptions.push(LeaseConsumption {
                    lease_id: lease_id.clone(),
                    scope,
                    subject_id: subject_id.clone(),
                    consumed: take,
                });
                journal
                    .consume(&lease_id, take, None, now)
                    .map_err(|error| {
                        LeaseDenial::Unavailable(format!("write lease journal: {error}"))
                    })?;
                remaining.credits -= take.credits;
                remaining.raw_requests -= take.raw_requests;
                remaining.business_calls -= take.business_calls;
            }
        }
        Ok(reservation)
    }

    /// Returns unused capacity and emits settlement events for the spool.
    pub fn settle(
        &self,
        reservation: &LeaseReservation,
        actual: QuotaAmounts,
        reason: Option<&str>,
        now: i64,
    ) -> io::Result<Vec<LeaseSettlement>> {
        let mut journal = self.journal();
        journal.settle(reservation, actual, reason, now)
    }

    /// Settles a reservation once and reports whether it was a replay.
    pub fn settle_once(
        &self,
        reservation: &LeaseReservation,
        actual: QuotaAmounts,
        reason: Option<&str>,
        now: i64,
    ) -> io::Result<(Vec<LeaseSettlement>, bool)> {
        let mut journal = self.journal();
        journal.settle_once(reservation, actual, reason, now)
    }

    /// Charges credits above the reservation from the remaining local capacity.
    pub fn consume_excess(
        &self,
        reservation_id: &str,
        scope: LeaseScope,
        subject_id: &str,
        requested_credits: i64,
        window_start: i64,
        now: i64,
    ) -> io::Result<ExcessCharge> {
        let mut journal = self.journal();
        journal.consume_excess(
            reservation_id,
            scope,
            subject_id,
            requested_credits,
            window_start,
            now,
        )
    }

    pub fn expire(&self, now: i64) -> io::Result<Vec<String>> {
        self.journal().expire(now)
    }

    /// Asks control for one lease block for every limited subject. No local capacity is
    /// consumed here; the preflight and terminal paths consume from the journal.
    pub async fn request_block(
        &self,
        subjects: &LeaseSubjects,
        snapshot_revision: u64,
        window: QuotaWindow,
        now: i64,
        request_kind: &str,
    ) -> Result<(), LeaseDenial> {
        let request_id = Uuid::new_v4().to_string();
        self.request_control(
            subjects,
            snapshot_revision,
            window,
            now,
            request_kind,
            &request_id,
        )
        .await
    }

    /// Consumes up to `requested` from open leases without a prior reservation. Used by
    /// the terminal charge path after the preflight verdict was derived from leases.
    pub fn consume_available(
        &self,
        scope: LeaseScope,
        subject_id: &str,
        window_start: i64,
        requested: QuotaAmounts,
        request_id: Option<&str>,
        now: i64,
    ) -> io::Result<Vec<LeaseSettlement>> {
        let mut journal = self.journal();
        let mut lease_ids = journal
            .leases
            .values()
            .filter(|lease| {
                lease.scope == scope
                    && lease.subject_id == subject_id
                    && lease.window_start == window_start
                    && lease.expires_at > now
                    && !lease.terminal()
            })
            .map(|lease| (lease.expires_at, lease.lease_id.clone()))
            .collect::<Vec<_>>();
        lease_ids.sort();
        let mut remaining = requested;
        let mut settlements = Vec::new();
        for (_, lease_id) in lease_ids {
            if remaining.credits <= 0
                && remaining.raw_requests <= 0
                && remaining.business_calls <= 0
            {
                break;
            }
            let Some(lease) = journal.leases.get(&lease_id) else {
                continue;
            };
            let outstanding = lease.outstanding();
            let take = QuotaAmounts {
                credits: remaining.credits.min(outstanding.credits),
                raw_requests: remaining.raw_requests.min(outstanding.raw_requests),
                business_calls: remaining.business_calls.min(outstanding.business_calls),
            };
            if take.credits == 0 && take.raw_requests == 0 && take.business_calls == 0 {
                continue;
            }
            journal.consume(&lease_id, take, request_id, now)?;
            settlements.push(LeaseSettlement {
                event_id: Uuid::new_v4().to_string(),
                lease_id,
                scope,
                subject_id: subject_id.to_string(),
                consumed: take,
                released: QuotaAmounts::default(),
                reason: Some("request_charge".to_string()),
            });
            remaining.credits -= take.credits;
            remaining.raw_requests -= take.raw_requests;
            remaining.business_calls -= take.business_calls;
        }
        Ok(settlements)
    }

    pub fn compact(&self, now: i64) -> io::Result<()> {
        self.journal().compact(now)
    }

    pub fn summary(&self, now: i64) -> hikari_protocol::LeaseSummary {
        let journal = self.journal();
        let open = journal
            .leases()
            .filter(|lease| lease.expires_at > now && !lease.terminal())
            .count() as u64;
        let expiring_soon = journal
            .leases()
            .filter(|lease| lease.expires_at > now && lease.expires_at <= now + 60)
            .count() as u64;
        hikari_protocol::LeaseSummary {
            open,
            expiring_soon,
            denied_total: journal.denied_total(),
        }
    }

    fn can_cover(
        &self,
        required: &[(LeaseScope, String, QuotaAmounts)],
        window: QuotaWindow,
        now: i64,
    ) -> bool {
        journal_can_cover(&self.journal(), required, window, now)
    }

    async fn request_control(
        &self,
        subjects: &LeaseSubjects,
        snapshot_revision: u64,
        window: QuotaWindow,
        now: i64,
        request_kind: &str,
        request_id: &str,
    ) -> Result<(), LeaseDenial> {
        let Some(client) = self.client.as_ref() else {
            return Err(LeaseDenial::Unavailable(
                "control client is not configured".to_string(),
            ));
        };
        let mut requested_subjects = subjects.clone();
        if let Some(user) = requested_subjects.user.as_mut()
            && user.mode == ScopeMode::Limited
        {
            user.requested = Some(QuotaAmounts {
                credits: self.policy.grant_block_credits,
                raw_requests: self.policy.grant_block_raw_requests,
                business_calls: self.policy.grant_block_business_calls,
            });
        }
        if let Some(token) = requested_subjects.token.as_mut()
            && token.mode == ScopeMode::Limited
        {
            token.requested = Some(QuotaAmounts {
                credits: self.policy.grant_block_credits,
                raw_requests: self.policy.grant_block_raw_requests,
                business_calls: self.policy.grant_block_business_calls,
            });
        }
        let request = QuotaLeaseRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: request_id.to_string(),
            instance_id: self.instance_id.clone(),
            snapshot_revision,
            window,
            subjects: requested_subjects,
            request_kind: request_kind.to_string(),
            reason: "preflight".to_string(),
        };
        // A timed-out request may already be committed on the control side. Retrying the
        // same logical reservation with the same request id replays that decision; a new
        // id would ask control to grant a second block.
        let mut attempts = 0_u8;
        let response = loop {
            attempts = attempts.saturating_add(1);
            match client.lease(&request, self.policy.control_timeout_ms).await {
                Ok(response) => break response,
                Err(error) if attempts < 2 && error.is_transport() => {
                    tracing::warn!(
                        component = "core",
                        event = "lease_request_retry",
                        request_id = request_id,
                        err = %error,
                        "lease request failed in transport; retrying with the same request id"
                    );
                }
                Err(error) => return Err(map_control_denial(error)),
            }
        };
        match response.decision {
            LeaseDecision::Granted => {
                let mut journal = self.journal();
                for lease in &response.leases {
                    journal.grant(lease, window, now).map_err(|error| {
                        LeaseDenial::Unavailable(format!("write lease grant: {error}"))
                    })?;
                }
                Ok(())
            }
            LeaseDecision::Denied => {
                let mut journal = self.journal();
                journal.increment_denied();
                Err(LeaseDenial::QuotaExhausted {
                    scope: response.denied_scope.unwrap_or(LeaseScope::Token),
                    reason: response
                        .reason
                        .unwrap_or_else(|| "control denied the lease".to_string()),
                })
            }
            LeaseDecision::StaleSnapshot => Err(LeaseDenial::StaleSnapshot),
            LeaseDecision::Unavailable => Err(LeaseDenial::Unavailable(
                "control reported an unavailable lease decision".to_string(),
            )),
        }
    }
}

fn map_control_denial(error: ControlError) -> LeaseDenial {
    if error.is_stale() {
        return LeaseDenial::StaleSnapshot;
    }
    if error.is_denied() {
        let reason = error.to_string();
        return LeaseDenial::QuotaExhausted {
            scope: LeaseScope::Token,
            reason,
        };
    }
    LeaseDenial::Unavailable(error.to_string())
}

fn limited_requirements(
    subjects: &LeaseSubjects,
) -> Result<Vec<(LeaseScope, String, QuotaAmounts)>, LeaseDenial> {
    let mut required = Vec::new();
    for (scope, subject) in [
        (LeaseScope::User, subjects.user.as_ref()),
        (LeaseScope::Token, subjects.token.as_ref()),
    ] {
        let Some(subject) = subject else {
            continue;
        };
        if subject.mode != ScopeMode::Limited {
            continue;
        }
        let Some(subject_id) = subject
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Err(LeaseDenial::NoLocalLease {
                scope,
                subject_id: String::new(),
            });
        };
        required.push((
            scope,
            subject_id.to_string(),
            subject.requested.unwrap_or_default(),
        ));
    }
    Ok(required)
}

fn journal_can_cover(
    journal: &LeaseJournal,
    required: &[(LeaseScope, String, QuotaAmounts)],
    window: QuotaWindow,
    now: i64,
) -> bool {
    required.iter().all(|(scope, subject_id, requested)| {
        let available = journal.available(*scope, subject_id, window.month_start, now);
        available.credits >= requested.credits
            && available.raw_requests >= requested.raw_requests
            && available.business_calls >= requested.business_calls
    })
}

/// Builds lease subjects from a configured token entry. Bound tokens use user scope; the
/// current product treats them as unlimited at token scope. Unbound tokens use token scope.
pub fn subjects_for_token(
    token_id: &str,
    user_id: Option<&str>,
    token_mode: ScopeMode,
    account_mode: ScopeMode,
    requested: QuotaAmounts,
) -> LeaseSubjects {
    let (user, token) = match (user_id, token_mode) {
        (Some(user_id), _) => (
            Some(LeaseSubject {
                id: Some(user_id.to_string()),
                mode: account_mode,
                requested: (account_mode == ScopeMode::Limited).then_some(requested),
            }),
            Some(LeaseSubject {
                id: Some(token_id.to_string()),
                mode: ScopeMode::Unlimited,
                requested: None,
            }),
        ),
        (None, mode) => (
            Some(LeaseSubject {
                id: None,
                mode: ScopeMode::Absent,
                requested: None,
            }),
            Some(LeaseSubject {
                id: Some(token_id.to_string()),
                mode,
                requested: (mode == ScopeMode::Limited).then_some(requested),
            }),
        ),
    };
    LeaseSubjects { user, token }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hikari_protocol::QuotaLeaseResponse;

    async fn mock_lease(status: u16, body: serde_json::Value) -> String {
        use axum::response::IntoResponse;
        let status = axum::http::StatusCode::from_u16(status).expect("status");
        let app = axum::Router::new().route(
            "/internal/v1/quota/lease",
            axum::routing::post(move || {
                let body = body.clone();
                async move { (status, axum::Json(body)).into_response() }
            }),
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

    fn lease(id: &str, scope: LeaseScope, subject: &str, _window: QuotaWindow) -> QuotaLease {
        QuotaLease {
            scope,
            subject_id: subject.to_string(),
            lease_id: id.to_string(),
            granted: QuotaAmounts {
                credits: 100,
                raw_requests: 50,
                business_calls: 50,
            },
            expires_at: 1_800_000_600,
        }
    }

    fn window() -> QuotaWindow {
        QuotaWindow {
            month_start: 1_799_000_000,
            month_end: 1_801_000_000,
        }
    }

    #[test]
    fn journal_round_trips_and_expires() {
        let dir = tempfile::tempdir().expect("temp dir");
        let window = window();
        let now = 1_800_000_000;
        {
            let mut journal =
                LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("open");
            journal
                .grant(&lease("l-1", LeaseScope::User, "u-1", window), window, now)
                .expect("grant");
            journal
                .consume(
                    "l-1",
                    QuotaAmounts {
                        credits: 2,
                        raw_requests: 1,
                        business_calls: 1,
                    },
                    Some("req-1"),
                    now,
                )
                .expect("consume");
            assert_eq!(
                journal.available(LeaseScope::User, "u-1", window.month_start, now),
                QuotaAmounts {
                    credits: 98,
                    raw_requests: 49,
                    business_calls: 49
                }
            );
        }

        let mut reopened =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("reopen");
        assert_eq!(
            reopened.available(LeaseScope::User, "u-1", window.month_start, now),
            QuotaAmounts {
                credits: 98,
                raw_requests: 49,
                business_calls: 49
            }
        );
        let expired = reopened.expire(1_800_000_601).expect("expire");
        assert_eq!(expired, vec!["l-1".to_string()]);
        assert!(
            reopened
                .available(LeaseScope::User, "u-1", window.month_start, 1_800_000_601)
                .credits
                == 0
        );
    }

    #[test]
    fn corrupt_tail_is_truncated_and_valid_prefix_replays() {
        let dir = tempfile::tempdir().expect("temp dir");
        let window = window();
        let now = 1_800_000_000;
        let mut journal =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("open");
        journal
            .grant(&lease("l-1", LeaseScope::User, "u-1", window), window, now)
            .expect("grant");
        drop(journal);
        let path = dir.path().join(JOURNAL_FILE);
        let mut bytes = fs::read(&path).expect("read");
        bytes.extend_from_slice(br#"{"v":1,"seq":2,"kind":"gran"#);
        fs::write(&path, bytes).expect("write corrupt tail");

        let journal =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("open");
        assert_eq!(
            journal
                .available(LeaseScope::User, "u-1", window.month_start, now)
                .credits,
            100
        );
    }

    /// A complete record in the middle of the journal is corruption, not a torn tail:
    /// stopping at it would silently discard every grant written after it.
    #[test]
    fn mid_file_corruption_stops_and_reports_instead_of_truncating_later_grants() {
        let dir = tempfile::tempdir().expect("temp dir");
        let window = window();
        let now = 1_800_000_000;
        let mut journal =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("open");
        journal
            .grant(&lease("l-1", LeaseScope::User, "u-1", window), window, now)
            .expect("first grant");
        journal
            .grant(&lease("l-2", LeaseScope::User, "u-1", window), window, now)
            .expect("second grant");
        drop(journal);

        let path = dir.path().join(JOURNAL_FILE);
        let bytes = fs::read_to_string(&path).expect("read");
        let mut lines: Vec<&str> = bytes.lines().collect();
        assert_eq!(lines.len(), 2);
        lines.insert(1, "{\"v\":1,\"seq\":9,\"kind\":\"gran");
        let corrupted = format!("{}\n", lines.join("\n"));
        fs::write(&path, &corrupted).expect("write corrupt middle");

        let error = LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now)
            .expect_err("a complete unparsable record must be reported");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("corrupt at byte"),
            "the error names the position: {error}"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read after failure"),
            corrupted,
            "the later grants are never discarded"
        );
    }

    #[tokio::test]
    async fn limited_scope_fails_closed_without_control() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let manager = LeaseManager::new(
            dir.path(),
            None,
            LeasePolicy {
                grant_block_credits: 10,
                grant_block_raw_requests: 10,
                grant_block_business_calls: 10,
                lease_ttl_secs: 60,
                control_timeout_ms: 150,
            },
            "instance-1",
            DEFAULT_LEASE_JOURNAL_BYTES,
            now,
        )
        .expect("manager");
        let subjects = LeaseSubjects {
            user: Some(LeaseSubject {
                id: Some("u-1".to_string()),
                mode: ScopeMode::Limited,
                requested: Some(QuotaAmounts {
                    credits: 1,
                    raw_requests: 1,
                    business_calls: 1,
                }),
            }),
            token: None,
        };
        let error = manager
            .reserve(&subjects, 9, window(), now, "api:search")
            .await
            .expect_err("must fail closed");
        assert!(matches!(error, LeaseDenial::Unavailable(_)));
        assert_eq!(manager.denied_total(), 0);
    }

    #[tokio::test]
    async fn unlimited_token_needs_no_lease() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let manager = LeaseManager::new(
            dir.path(),
            None,
            LeasePolicy {
                grant_block_credits: 10,
                grant_block_raw_requests: 10,
                grant_block_business_calls: 10,
                lease_ttl_secs: 60,
                control_timeout_ms: 150,
            },
            "instance-1",
            DEFAULT_LEASE_JOURNAL_BYTES,
            now,
        )
        .expect("manager");
        let subjects = subjects_for_token(
            "tok-1",
            Some("u-1"),
            ScopeMode::Unlimited,
            ScopeMode::Unlimited,
            QuotaAmounts {
                credits: 1,
                raw_requests: 1,
                business_calls: 1,
            },
        );
        let reservation = manager
            .reserve(&subjects, 9, window(), now, "api:search")
            .await
            .expect("unlimited scopes need no grants");
        assert!(reservation.consumptions.is_empty());
    }

    #[tokio::test]
    async fn local_lease_is_consumed_and_settled_back() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let manager = LeaseManager::new(
            dir.path(),
            None,
            LeasePolicy {
                grant_block_credits: 10,
                grant_block_raw_requests: 10,
                grant_block_business_calls: 10,
                lease_ttl_secs: 60,
                control_timeout_ms: 150,
            },
            "instance-1",
            DEFAULT_LEASE_JOURNAL_BYTES,
            now,
        )
        .expect("manager");
        manager
            .journal()
            .grant(
                &lease("l-1", LeaseScope::Token, "tok-1", window()),
                window(),
                now,
            )
            .expect("grant");
        let subjects = LeaseSubjects {
            user: None,
            token: Some(LeaseSubject {
                id: Some("tok-1".to_string()),
                mode: ScopeMode::Limited,
                requested: Some(QuotaAmounts {
                    credits: 2,
                    raw_requests: 1,
                    business_calls: 1,
                }),
            }),
        };
        let reservation = manager
            .reserve(&subjects, 9, window(), now, "api:search")
            .await
            .expect("reserve");
        assert_eq!(reservation.consumptions.len(), 1);

        let settlements = manager
            .settle(
                &reservation,
                QuotaAmounts {
                    credits: 1,
                    raw_requests: 1,
                    business_calls: 1,
                },
                Some("success"),
                now,
            )
            .expect("settle");
        assert_eq!(settlements.len(), 1);
        let available = manager.available(LeaseScope::Token, "tok-1", window().month_start, now);
        // The unused reservation leaves local capacity and is reported as released; the
        // remaining 98 credits are the part of the grant that was never reserved.
        assert_eq!(available.credits, 98);
        assert_eq!(settlements[0].released.credits, 1);
    }

    /// Settling the same reservation twice must reuse the deterministic event ids and
    /// leave the released capacity in the journal exactly once. This is the retry path
    /// after a later step of the terminal charge failed.
    #[test]
    fn repeated_settlement_of_one_reservation_is_idempotent() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let window = window();
        let mut journal =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("open");
        journal
            .grant(&lease("l-1", LeaseScope::User, "u-1", window), window, now)
            .expect("grant 100");
        let mut reservation = LeaseReservation::default();
        reservation.consumptions.push(LeaseConsumption {
            lease_id: "l-1".to_string(),
            scope: LeaseScope::User,
            subject_id: "u-1".to_string(),
            consumed: QuotaAmounts {
                credits: 50,
                raw_requests: 0,
                business_calls: 0,
            },
        });
        journal
            .consume(
                "l-1",
                QuotaAmounts {
                    credits: 50,
                    raw_requests: 0,
                    business_calls: 0,
                },
                None,
                now,
            )
            .expect("reserve 50");

        let actual = QuotaAmounts {
            credits: 10,
            raw_requests: 0,
            business_calls: 0,
        };
        let first = journal
            .settle(&reservation, actual, Some("request_charge"), now)
            .expect("first settle");
        let second = journal
            .settle(&reservation, actual, Some("request_charge"), now + 1)
            .expect("retried settle");
        assert_eq!(first, second, "a retry reuses the recorded settlement");
        assert_eq!(
            first[0].event_id,
            format!("settle-{}-l-1", reservation.reservation_id)
        );
        assert_eq!(
            journal
                .available(LeaseScope::User, "u-1", window.month_start, now)
                .credits,
            50,
            "a retry must not release the unused reservation twice"
        );
        drop(journal);

        let mut reopened =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("reopen");
        assert_eq!(
            reopened
                .settle(&reservation, actual, Some("request_charge"), now)
                .expect("settle after reopen"),
            first,
            "the reservation identity survives a journal replay"
        );
        assert_eq!(
            reopened
                .available(LeaseScope::User, "u-1", window.month_start, now)
                .credits,
            50
        );
    }

    /// Excess credits above a reservation are taken from remaining local capacity and
    /// recorded against the reservation; the shortfall is reported so the runtime can
    /// spool it as debt instead of dropping it.
    #[test]
    fn excess_charge_reports_the_uncovered_shortfall_once() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let window = window();
        let mut journal =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("open");
        journal
            .grant(&lease("l-1", LeaseScope::User, "u-1", window), window, now)
            .expect("grant 100");
        let reservation_id = "res-1";
        let first = journal
            .consume_excess(
                reservation_id,
                LeaseScope::User,
                "u-1",
                120,
                window.month_start,
                now,
            )
            .expect("excess charge");
        assert!(!first.replayed);
        assert_eq!(first.consumed_credits, 100, "local capacity covers 100");
        assert_eq!(first.settlements.len(), 1);
        assert_eq!(first.settlements[0].consumed.credits, 100);
        assert_eq!(
            first.settlements[0].event_id,
            format!("excess-{reservation_id}-l-1")
        );

        let retry = journal
            .consume_excess(
                reservation_id,
                LeaseScope::User,
                "u-1",
                120,
                window.month_start,
                now,
            )
            .expect("retried excess charge");
        assert!(retry.replayed, "the retry reuses the journaled charge");
        assert_eq!(retry.consumed_credits, 100);
        assert_eq!(retry.settlements, first.settlements);
        assert_eq!(
            journal
                .available(LeaseScope::User, "u-1", window.month_start, now)
                .credits,
            0,
            "the excess is taken from local capacity exactly once"
        );
        drop(journal);

        let mut reopened =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("reopen");
        let replay = reopened
            .consume_excess(
                reservation_id,
                LeaseScope::User,
                "u-1",
                120,
                window.month_start,
                now,
            )
            .expect("replayed excess charge");
        assert!(replay.replayed);
        assert_eq!(replay.consumed_credits, 100);
    }

    /// A released reservation may be granted to another core, but never to both: the
    /// first core can only spend the part of its grant that was never reserved.
    #[test]
    fn settle_moves_the_unused_reservation_out_of_local_capacity() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let window = window();
        let mut journal =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("open");
        journal
            .grant(&lease("l-1", LeaseScope::User, "u-1", window), window, now)
            .expect("grant 100");
        let mut reservation = LeaseReservation::default();
        reservation.consumptions.push(LeaseConsumption {
            lease_id: "l-1".to_string(),
            scope: LeaseScope::User,
            subject_id: "u-1".to_string(),
            consumed: QuotaAmounts {
                credits: 50,
                raw_requests: 0,
                business_calls: 0,
            },
        });
        journal
            .consume(
                "l-1",
                QuotaAmounts {
                    credits: 50,
                    raw_requests: 0,
                    business_calls: 0,
                },
                None,
                now,
            )
            .expect("reserve 50");

        let settlements = journal
            .settle(
                &reservation,
                QuotaAmounts {
                    credits: 10,
                    raw_requests: 0,
                    business_calls: 0,
                },
                Some("success"),
                now,
            )
            .expect("settle actual 10");
        assert_eq!(settlements[0].consumed.credits, 10);
        assert_eq!(settlements[0].released.credits, 40);
        assert_eq!(
            journal
                .available(LeaseScope::User, "u-1", window.month_start, now)
                .credits,
            50,
            "the released 40 is no longer spendable on this core"
        );
        drop(journal);

        let reopened =
            LeaseJournal::open(dir.path(), DEFAULT_LEASE_JOURNAL_BYTES, now).expect("reopen");
        assert_eq!(
            reopened
                .available(LeaseScope::User, "u-1", window.month_start, now)
                .credits,
            50,
            "replay keeps the released reservation out of local capacity"
        );
    }

    #[tokio::test]
    async fn control_grant_fills_the_local_journal() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let window = window();
        let base = mock_lease(
            200,
            serde_json::json!({
                "protocol_version": 1,
                "request_id": "req-1",
                "decision": "granted",
                "leases": [{
                    "scope": "user",
                    "subject_id": "u-1",
                    "lease_id": "l-1",
                    "granted": {"credits": 10, "raw_requests": 10, "business_calls": 10},
                    "expires_at": now + 60
                }],
                "snapshot_revision": 9,
                "retry_after_secs": 0
            }),
        )
        .await;
        let client =
            ControlClient::new(&base, Some("token".to_string()), "instance-1").expect("client");
        let manager = LeaseManager::new(
            dir.path(),
            Some(client),
            LeasePolicy {
                grant_block_credits: 10,
                grant_block_raw_requests: 10,
                grant_block_business_calls: 10,
                lease_ttl_secs: 60,
                control_timeout_ms: 150,
            },
            "instance-1",
            DEFAULT_LEASE_JOURNAL_BYTES,
            now,
        )
        .expect("manager");
        let subjects = LeaseSubjects {
            user: Some(LeaseSubject {
                id: Some("u-1".to_string()),
                mode: ScopeMode::Limited,
                requested: Some(QuotaAmounts {
                    credits: 1,
                    raw_requests: 1,
                    business_calls: 1,
                }),
            }),
            token: None,
        };
        let reservation = manager
            .reserve(&subjects, 9, window, now, "api:search")
            .await
            .expect("control grants a block");
        assert_eq!(reservation.consumptions.len(), 1);
        assert_eq!(
            manager
                .available(LeaseScope::User, "u-1", window.month_start, now)
                .credits,
            9
        );
    }

    #[tokio::test]
    async fn control_quota_denial_is_reported_and_counted() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let base = mock_lease(
            429,
            serde_json::json!({
                "protocol_version": 1,
                "code": "quota_exhausted",
                "message": "quota lease denied",
                "retryable": false,
                "details": {"denied_scope": "user"}
            }),
        )
        .await;
        let client =
            ControlClient::new(&base, Some("token".to_string()), "instance-1").expect("client");
        let manager = LeaseManager::new(
            dir.path(),
            Some(client),
            LeasePolicy {
                grant_block_credits: 10,
                grant_block_raw_requests: 10,
                grant_block_business_calls: 10,
                lease_ttl_secs: 60,
                control_timeout_ms: 150,
            },
            "instance-1",
            DEFAULT_LEASE_JOURNAL_BYTES,
            now,
        )
        .expect("manager");
        let subjects = LeaseSubjects {
            user: Some(LeaseSubject {
                id: Some("u-1".to_string()),
                mode: ScopeMode::Limited,
                requested: Some(QuotaAmounts {
                    credits: 1,
                    raw_requests: 1,
                    business_calls: 1,
                }),
            }),
            token: None,
        };
        let error = manager
            .reserve(&subjects, 9, window(), now, "api:search")
            .await
            .expect_err("control denies");
        assert!(matches!(error, LeaseDenial::QuotaExhausted { .. }));
        assert_eq!(manager.denied_total(), 1);
    }

    /// Control commits the grant but the response misses the client timeout. The retry
    /// must replay the same logical reservation id instead of asking for a second block.
    #[tokio::test]
    async fn lease_retry_reuses_the_logical_request_id() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/internal/v1/quota/lease",
            axum::routing::post({
                let seen = seen.clone();
                let calls = calls.clone();
                move |axum::Json(request): axum::Json<QuotaLeaseRequest>| {
                    let seen = seen.clone();
                    let calls = calls.clone();
                    async move {
                        seen.lock()
                            .expect("seen lock")
                            .push(request.request_id.clone());
                        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            // Longer than the 150 ms control timeout: the first attempt
                            // times out in transport after control already decided.
                            tokio::time::sleep(Duration::from_millis(400)).await;
                        }
                        axum::Json(QuotaLeaseResponse {
                            protocol_version: PROTOCOL_VERSION,
                            request_id: request.request_id,
                            decision: LeaseDecision::Granted,
                            leases: vec![lease("l-1", LeaseScope::User, "u-1", window())],
                            snapshot_revision: 9,
                            denied_scope: None,
                            reason: None,
                            retry_after_secs: 0,
                        })
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock control");
        });

        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let client =
            ControlClient::new(&format!("http://{address}"), None, "instance-1").expect("client");
        let manager = LeaseManager::new(
            dir.path(),
            Some(client),
            LeasePolicy {
                grant_block_credits: 10,
                grant_block_raw_requests: 10,
                grant_block_business_calls: 10,
                lease_ttl_secs: 60,
                control_timeout_ms: 150,
            },
            "instance-1",
            DEFAULT_LEASE_JOURNAL_BYTES,
            now,
        )
        .expect("manager");
        let subjects = LeaseSubjects {
            user: Some(LeaseSubject {
                id: Some("u-1".to_string()),
                mode: ScopeMode::Limited,
                requested: Some(QuotaAmounts {
                    credits: 1,
                    raw_requests: 1,
                    business_calls: 1,
                }),
            }),
            token: None,
        };
        let reservation = manager
            .reserve(&subjects, 9, window(), now, "api:search")
            .await
            .expect("the retry grants the block");
        assert_eq!(reservation.consumptions.len(), 1);

        let seen = seen.lock().expect("seen lock");
        assert_eq!(
            seen.len(),
            2,
            "one logical reservation, two transport attempts"
        );
        assert_eq!(
            seen[0], seen[1],
            "a timeout retry must replay the same lease request id"
        );
    }

    /// A request whose reserved credits exceed the remaining block asks control for a
    /// new block instead of failing with the partially drained lease.
    #[tokio::test]
    async fn reserve_requests_a_new_block_when_the_remainder_is_too_small() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/internal/v1/quota/lease",
            axum::routing::post({
                let calls = calls.clone();
                move |axum::Json(request): axum::Json<QuotaLeaseRequest>| {
                    let calls = calls.clone();
                    async move {
                        let index = calls.fetch_add(1, Ordering::SeqCst);
                        let lease_id = format!("l-{}", index + 1);
                        axum::Json(QuotaLeaseResponse {
                            protocol_version: PROTOCOL_VERSION,
                            request_id: request.request_id,
                            decision: LeaseDecision::Granted,
                            leases: vec![QuotaLease {
                                scope: LeaseScope::User,
                                subject_id: "u-1".to_string(),
                                lease_id,
                                granted: QuotaAmounts {
                                    credits: 10,
                                    raw_requests: 10,
                                    business_calls: 10,
                                },
                                expires_at: 1_800_000_600,
                            }],
                            snapshot_revision: 9,
                            denied_scope: None,
                            reason: None,
                            retry_after_secs: 0,
                        })
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock control");
        });

        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let client =
            ControlClient::new(&format!("http://{address}"), None, "instance-1").expect("client");
        let manager = LeaseManager::new(
            dir.path(),
            Some(client),
            LeasePolicy {
                grant_block_credits: 10,
                grant_block_raw_requests: 10,
                grant_block_business_calls: 10,
                lease_ttl_secs: 60,
                control_timeout_ms: 150,
            },
            "instance-1",
            DEFAULT_LEASE_JOURNAL_BYTES,
            now,
        )
        .expect("manager");

        // Drain the first block down to one credit.
        let subjects_for = |credits: i64| LeaseSubjects {
            user: Some(LeaseSubject {
                id: Some("u-1".to_string()),
                mode: ScopeMode::Limited,
                requested: Some(QuotaAmounts {
                    credits,
                    raw_requests: 1,
                    business_calls: 1,
                }),
            }),
            token: None,
        };
        manager
            .reserve(&subjects_for(9), 9, window(), now, "api:search")
            .await
            .expect("first block");
        assert_eq!(
            manager
                .available(LeaseScope::User, "u-1", window().month_start, now)
                .credits,
            1
        );
        manager
            .reserve(&subjects_for(2), 9, window(), now, "api:search")
            .await
            .expect("a new block covers the larger reservation");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the top-up asks control once"
        );
        assert_eq!(
            manager
                .available(LeaseScope::User, "u-1", window().month_start, now)
                .credits,
            9
        );
    }
}
