//! Local pending billing for the dedicated core role.
//!
//! The core role has no database, so a billable attempt is tracked in process memory and
//! settled against the local lease journal. The preflight reservation is journaled first
//! as a capacity hold; terminal settlement releases that hold and then charges the actual
//! amounts through the shared quota charge path, which spools one `LeaseSettlement` per
//! consumed lease. A pending record never carries a request log id: the core role does not
//! write request logs.

use std::collections::{HashMap, HashSet, VecDeque};

use hikari_protocol::QuotaAmounts;

use super::lease::LeaseReservation;

const SETTLED_HISTORY: usize = 1_024;

/// Terminal outcome of settling one local pending billing record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillingSettleOutcome {
    AlreadySettled,
    RetryLater,
}

/// One billable attempt recorded before the local charge is applied.
#[derive(Debug, Clone)]
pub struct PendingBilling {
    pub id: i64,
    pub token_id: String,
    pub billing_subject: String,
    pub credits: i64,
    pub raw_requests: i64,
    pub business_calls: i64,
    pub request_kind: String,
    pub result_status: String,
    pub created_at: i64,
    /// Preflight capacity hold. It is released before the terminal charge and cleared so
    /// a retried settlement never releases the same hold twice.
    pub reservation: Option<LeaseReservation>,
    pub notes: Vec<String>,
}

impl PendingBilling {
    pub fn actual(&self) -> QuotaAmounts {
        QuotaAmounts {
            credits: self.credits.max(0),
            raw_requests: self.raw_requests.max(0),
            business_calls: self.business_calls.max(0),
        }
    }
}

#[derive(Debug)]
struct HeldBillingLease {
    hold_id: u64,
    reservation: LeaseReservation,
}

/// In-memory pending billing and preflight hold book for one core instance.
#[derive(Debug, Default)]
pub struct BillingBook {
    next_id: i64,
    next_hold_id: u64,
    pending: HashMap<i64, PendingBilling>,
    settled: HashSet<i64>,
    settled_order: VecDeque<i64>,
    holds: HashMap<String, HeldBillingLease>,
    charge_holds: HashMap<String, (LeaseReservation, QuotaAmounts)>,
}

impl BillingBook {
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        token_id: &str,
        billing_subject: &str,
        credits: i64,
        raw_requests: i64,
        business_calls: i64,
        request_kind: &str,
        result_status: &str,
        created_at: i64,
    ) -> i64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        let reservation = self.take_hold(billing_subject);
        self.pending.insert(
            id,
            PendingBilling {
                id,
                token_id: token_id.to_string(),
                billing_subject: billing_subject.to_string(),
                credits: credits.max(0),
                raw_requests: raw_requests.max(0),
                business_calls: business_calls.max(0),
                request_kind: request_kind.to_string(),
                result_status: result_status.to_string(),
                created_at,
                reservation,
                notes: Vec::new(),
            },
        );
        id
    }

    /// Removes a pending record for settlement. A missing record is either already
    /// settled or unknown; [`Self::outcome`] tells the two apart.
    pub fn take(&mut self, id: i64) -> Option<PendingBilling> {
        self.pending.remove(&id)
    }

    pub fn restore(&mut self, pending: PendingBilling) {
        self.pending.insert(pending.id, pending);
    }

    pub fn complete(&mut self, id: i64) {
        if self.settled.insert(id) {
            self.settled_order.push_back(id);
            while self.settled_order.len() > SETTLED_HISTORY {
                if let Some(old) = self.settled_order.pop_front() {
                    self.settled.remove(&old);
                }
            }
        }
    }

    pub fn outcome(&self, id: i64) -> BillingSettleOutcome {
        if self.settled.contains(&id) {
            BillingSettleOutcome::AlreadySettled
        } else {
            BillingSettleOutcome::RetryLater
        }
    }

    pub fn annotate(&mut self, id: i64, message: &str) {
        if let Some(pending) = self.pending.get_mut(&id) {
            pending.notes.push(message.to_string());
        }
    }

    pub fn pending_ids_for_subject(&self, billing_subject: &str) -> Vec<i64> {
        let mut ids = self
            .pending
            .values()
            .filter(|pending| pending.billing_subject == billing_subject)
            .map(|pending| pending.id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    }

    pub fn pending_ids_for_token(&self, token_id: &str) -> Vec<i64> {
        let mut ids = self
            .pending
            .values()
            .filter(|pending| pending.token_id == token_id)
            .map(|pending| pending.id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    }

    pub fn put_hold(&mut self, billing_subject: &str, reservation: LeaseReservation) -> u64 {
        self.next_hold_id = self.next_hold_id.saturating_add(1);
        let hold_id = self.next_hold_id;
        self.holds.insert(
            billing_subject.to_string(),
            HeldBillingLease {
                hold_id,
                reservation,
            },
        );
        hold_id
    }

    pub fn take_hold(&mut self, billing_subject: &str) -> Option<LeaseReservation> {
        self.holds
            .remove(billing_subject)
            .map(|held| held.reservation)
    }

    /// Releases a hold only when the caller still owns it. A stale guard for a subject
    /// that was re-held by a later request must not release the newer reservation.
    pub fn release_hold(
        &mut self,
        billing_subject: &str,
        hold_id: u64,
    ) -> Option<LeaseReservation> {
        if self
            .holds
            .get(billing_subject)
            .is_some_and(|held| held.hold_id == hold_id)
        {
            self.holds
                .remove(billing_subject)
                .map(|held| held.reservation)
        } else {
            None
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Hands a terminal reservation and its actual usage to the charge path for this
    /// token. The billing subject lock serializes billable requests, so one token owns at
    /// most one handoff.
    pub fn put_charge_hold(
        &mut self,
        token_id: &str,
        reservation: LeaseReservation,
        actual: QuotaAmounts,
    ) {
        self.charge_holds
            .insert(token_id.to_string(), (reservation, actual));
    }

    pub fn take_charge_hold(&mut self, token_id: &str) -> Option<(LeaseReservation, QuotaAmounts)> {
        self.charge_holds.remove(token_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_takes_its_subject_hold_and_completion_is_idempotent() {
        let mut book = BillingBook::default();
        let hold_id = book.put_hold("token:tok1", LeaseReservation::default());
        let id = book.record(
            "tok1",
            "token:tok1",
            3,
            1,
            1,
            "api:search",
            "success",
            1_800_000_000,
        );
        assert_eq!(book.outcome(id), BillingSettleOutcome::RetryLater);
        assert_eq!(book.release_hold("token:tok1", hold_id), None);

        let pending = book.take(id).expect("pending record");
        assert!(pending.reservation.is_some());
        assert_eq!(pending.actual().credits, 3);
        book.complete(id);
        assert_eq!(book.outcome(id), BillingSettleOutcome::AlreadySettled);
        assert!(book.take(id).is_none());
        assert_eq!(book.pending_count(), 0);
    }

    #[test]
    fn a_stale_hold_guard_does_not_release_a_newer_hold() {
        let mut book = BillingBook::default();
        let first = book.put_hold("token:tok1", LeaseReservation::default());
        let second = book.put_hold("token:tok1", LeaseReservation::default());
        assert_ne!(first, second);
        assert!(book.release_hold("token:tok1", first).is_none());
        assert!(book.release_hold("token:tok1", second).is_some());
        assert!(book.release_hold("token:tok1", second).is_none());
    }
}
