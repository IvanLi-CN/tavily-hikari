//! Bounded TTL cache for control-owned affinity bindings.
//!
//! Control is the authority for cross-instance affinity; this cache only short-circuits
//! `POST /internal/v1/affinity/resolve`. Positive entries live for
//! [`AFFINITY_POSITIVE_TTL_SECS`], authoritative misses for
//! [`AFFINITY_NEGATIVE_TTL_SECS`], and transport failures are never cached so the next
//! request retries control. `affinity_epoch` bumps and per-binding invalidations clear
//! the matching entries immediately.

use std::collections::{HashMap, HashSet, VecDeque};

use hikari_protocol::{AffinityBinding, AffinityKind};

/// Lifetime of a resolved binding.
pub const AFFINITY_POSITIVE_TTL_SECS: i64 = 300;
/// Lifetime of an authoritative "no binding" answer.
pub const AFFINITY_NEGATIVE_TTL_SECS: i64 = 30;
/// Upper bound on cached bindings, matching the L6 contract.
pub const AFFINITY_MAX_ENTRIES: usize = 100_000;

/// One resolved affinity binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffinityEntry {
    /// Bound key; `None` marks an authoritative negative answer.
    pub key_id: Option<String>,
    /// Owner token recorded by a local observe; control resolve does not return it.
    pub owner_token_id: Option<String>,
    pub binding_revision: Option<i64>,
    /// Binding expiry as reported by control; a binding past it is treated as absent.
    pub expires_at: Option<i64>,
    /// Local cache deadline.
    pub cached_until: i64,
}

impl AffinityEntry {
    pub fn is_positive(&self) -> bool {
        self.key_id.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    kind: &'static str,
    subject: String,
    /// Owner scope of an authoritative miss; only [`AffinityKind::McpSession`] misses carry
    /// one, so a miss for one token is never an answer for another token.
    owner: Option<String>,
}

#[derive(Debug)]
struct Slot {
    entry: AffinityEntry,
    generation: u64,
}

/// Bounded cache keyed by binding kind, subject hash, and (for session misses) owner token.
#[derive(Debug)]
pub struct AffinityCache {
    max_entries: usize,
    positive_ttl_secs: i64,
    negative_ttl_secs: i64,
    entries: HashMap<CacheKey, Slot>,
    order: VecDeque<(CacheKey, u64)>,
    generation: u64,
}

impl AffinityCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            positive_ttl_secs: AFFINITY_POSITIVE_TTL_SECS,
            negative_ttl_secs: AFFINITY_NEGATIVE_TTL_SECS,
            entries: HashMap::new(),
            order: VecDeque::new(),
            generation: 0,
        }
    }

    /// Overrides the default TTLs; tests use this to age entries without sleeping.
    pub fn with_ttls(mut self, positive_ttl_secs: i64, negative_ttl_secs: i64) -> Self {
        self.positive_ttl_secs = positive_ttl_secs.max(1);
        self.negative_ttl_secs = negative_ttl_secs.max(1);
        self
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns a live entry, dropping it once either TTL elapsed.
    ///
    /// A positive binding is keyed by `(kind, subject)` and carries its owner, so the caller
    /// can refuse to serve it to a different token instead of falling through to control.
    /// An authoritative miss is keyed with `owner_token_id`, because one token's miss must
    /// never answer for another token.
    pub fn get(
        &mut self,
        kind: AffinityKind,
        subject: &str,
        owner_token_id: Option<&str>,
        now: i64,
    ) -> Option<AffinityEntry> {
        self.live(Self::key(kind, subject, None), now)
            .or_else(|| self.live(Self::key(kind, subject, owner_token_id), now))
    }

    fn live(&mut self, key: CacheKey, now: i64) -> Option<AffinityEntry> {
        let slot = self.entries.get(&key)?;
        if slot.entry.cached_until <= now
            || slot
                .entry
                .expires_at
                .is_some_and(|expires_at| expires_at <= now)
        {
            self.entries.remove(&key);
            return None;
        }
        Some(slot.entry.clone())
    }

    pub fn put_positive(
        &mut self,
        kind: AffinityKind,
        subject: &str,
        key_id: &str,
        binding_revision: Option<i64>,
        expires_at: Option<i64>,
        now: i64,
    ) {
        self.put_positive_with_owner(
            kind,
            subject,
            key_id,
            None,
            binding_revision,
            expires_at,
            now,
        );
    }

    /// Records a positive binding together with the owner token a local observe knew.
    #[allow(clippy::too_many_arguments)]
    pub fn put_positive_with_owner(
        &mut self,
        kind: AffinityKind,
        subject: &str,
        key_id: &str,
        owner_token_id: Option<&str>,
        binding_revision: Option<i64>,
        expires_at: Option<i64>,
        now: i64,
    ) {
        let ttl_deadline = now.saturating_add(self.positive_ttl_secs);
        let cached_until = expires_at
            .map(|expires_at| expires_at.min(ttl_deadline))
            .unwrap_or(ttl_deadline);
        let entry = AffinityEntry {
            key_id: Some(key_id.to_string()),
            owner_token_id: owner_token_id.map(str::to_string),
            binding_revision,
            expires_at,
            cached_until,
        };
        self.insert(kind, subject, None, entry);
    }

    /// Records a binding this instance owns, such as a research-request affinity.
    ///
    /// Unlike a control-owned binding it is not re-resolved from control on a cache
    /// miss, so it keeps the record's own expiry instead of the short resolve TTL.
    pub fn put_owned(
        &mut self,
        kind: AffinityKind,
        subject: &str,
        key_id: &str,
        owner_token_id: &str,
        expires_at: Option<i64>,
        now: i64,
    ) {
        let entry = AffinityEntry {
            key_id: Some(key_id.to_string()),
            owner_token_id: Some(owner_token_id.to_string()),
            binding_revision: None,
            expires_at,
            cached_until: expires_at.unwrap_or_else(|| now.saturating_add(self.positive_ttl_secs)),
        };
        self.insert(kind, subject, None, entry);
    }

    /// Records an authoritative miss for `owner_token_id`; a miss for one token is never an
    /// answer for another token.
    pub fn put_negative(
        &mut self,
        kind: AffinityKind,
        subject: &str,
        owner_token_id: Option<&str>,
        now: i64,
    ) {
        let entry = AffinityEntry {
            key_id: None,
            owner_token_id: None,
            binding_revision: None,
            expires_at: None,
            cached_until: now.saturating_add(self.negative_ttl_secs),
        };
        self.insert(kind, subject, owner_token_id, entry);
    }

    /// Drops every entry for the bindings named by a control invalidation command,
    /// including the owner-scoped variants of the same subject.
    pub fn invalidate(&mut self, bindings: &[AffinityBinding]) -> usize {
        if bindings.is_empty() {
            return 0;
        }
        let named: HashSet<(&'static str, &str)> = bindings
            .iter()
            .map(|binding| (kind_label(binding.kind), binding.subject_hash.as_str()))
            .collect();
        let before = self.entries.len();
        self.entries
            .retain(|key, _| !named.contains(&(key.kind, key.subject.as_str())));
        let removed = before - self.entries.len();
        if removed > 0 {
            self.compact_order();
        }
        removed
    }

    /// Drops every entry; called when `affinity_epoch` advances.
    pub fn clear(&mut self) -> usize {
        let removed = self.entries.len();
        self.entries.clear();
        self.order.clear();
        removed
    }

    pub fn prune(&mut self, now: i64) {
        self.entries.retain(|_, slot| {
            slot.entry.cached_until > now
                && slot
                    .entry
                    .expires_at
                    .is_none_or(|expires_at| expires_at > now)
        });
        self.compact_order();
    }

    fn key(kind: AffinityKind, subject: &str, owner_token_id: Option<&str>) -> CacheKey {
        CacheKey {
            kind: kind_label(kind),
            subject: subject.to_string(),
            owner: Self::owner_scope(kind, owner_token_id),
        }
    }

    /// Only an authoritative session miss is owner-scoped; every other key is the bare
    /// `(kind, subject)` pair.
    fn owner_scope(kind: AffinityKind, owner_token_id: Option<&str>) -> Option<String> {
        if kind != AffinityKind::McpSession {
            return None;
        }
        owner_token_id
            .map(str::trim)
            .filter(|owner| !owner.is_empty())
            .map(str::to_string)
    }

    fn insert(
        &mut self,
        kind: AffinityKind,
        subject: &str,
        owner_token_id: Option<&str>,
        entry: AffinityEntry,
    ) {
        let key = Self::key(kind, subject, owner_token_id);
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.entries.insert(key.clone(), Slot { entry, generation });
        self.order.push_back((key, generation));
        self.enforce_capacity();
        if self.order.len() > self.entries.len().saturating_mul(4).saturating_add(64) {
            self.compact_order();
        }
    }

    fn enforce_capacity(&mut self) {
        while self.entries.len() > self.max_entries {
            let Some((key, generation)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&key)
                .is_some_and(|slot| slot.generation == generation)
            {
                self.entries.remove(&key);
            }
        }
    }

    fn compact_order(&mut self) {
        let mut live: Vec<(CacheKey, u64)> = self
            .entries
            .iter()
            .map(|(key, slot)| (key.clone(), slot.generation))
            .collect();
        live.sort_by_key(|(_, generation)| *generation);
        self.order = live.into();
    }
}

/// Wire label for a binding kind, matching the control endpoint.
pub fn kind_label(kind: AffinityKind) -> &'static str {
    match kind {
        AffinityKind::McpSession => "mcp_session",
        AffinityKind::ApiRoute => "api_route",
        AffinityKind::HttpProject => "http_project",
        AffinityKind::ResearchRequest => "research_request",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(kind: AffinityKind, subject: &str) -> AffinityBinding {
        AffinityBinding {
            kind,
            subject_hash: subject.to_string(),
        }
    }

    #[test]
    fn positive_entries_serve_until_their_ttl_elapses() {
        let mut cache = AffinityCache::new(8);
        cache.put_positive(AffinityKind::McpSession, "s-1", "key-1", Some(3), None, 100);
        let hit = cache
            .get(AffinityKind::McpSession, "s-1", None, 150)
            .expect("cached binding");
        assert_eq!(hit.key_id.as_deref(), Some("key-1"));
        assert_eq!(hit.binding_revision, Some(3));
        assert!(
            cache
                .get(
                    AffinityKind::McpSession,
                    "s-1",
                    None,
                    100 + AFFINITY_POSITIVE_TTL_SECS + 1
                )
                .is_none(),
            "an expired entry must not be served"
        );
        assert!(cache.is_empty(), "the expired entry is dropped");
    }

    #[test]
    fn binding_expiry_shadows_the_cache_ttl() {
        let mut cache = AffinityCache::new(8);
        cache.put_positive(
            AffinityKind::McpSession,
            "s-1",
            "key-1",
            None,
            Some(120),
            100,
        );
        assert!(
            cache
                .get(AffinityKind::McpSession, "s-1", None, 110)
                .is_some()
        );
        assert!(
            cache
                .get(AffinityKind::McpSession, "s-1", None, 121)
                .is_none(),
            "a binding past expires_at is absent even inside the cache TTL"
        );
    }

    #[test]
    fn negative_entries_expire_faster_than_positive_ones() {
        let mut cache = AffinityCache::new(8);
        cache.put_negative(AffinityKind::ResearchRequest, "r-1", None, 100);
        let miss = cache
            .get(AffinityKind::ResearchRequest, "r-1", None, 110)
            .expect("negative answer cached");
        assert!(!miss.is_positive());
        assert!(
            cache
                .get(
                    AffinityKind::ResearchRequest,
                    "r-1",
                    None,
                    100 + AFFINITY_NEGATIVE_TTL_SECS + 1
                )
                .is_none(),
            "a negative answer is retried after its short TTL"
        );
    }

    #[test]
    fn the_cache_stays_bounded_and_keeps_the_newest_entry() {
        let mut cache = AffinityCache::new(2);
        cache.put_positive(AffinityKind::McpSession, "a", "k-a", None, None, 100);
        cache.put_positive(AffinityKind::McpSession, "b", "k-b", None, None, 100);
        cache.put_positive(AffinityKind::McpSession, "c", "k-c", None, None, 100);
        assert_eq!(cache.len(), 2);
        assert!(
            cache
                .get(AffinityKind::McpSession, "a", None, 100)
                .is_none(),
            "the oldest entry is evicted first"
        );
        assert!(
            cache
                .get(AffinityKind::McpSession, "b", None, 100)
                .is_some()
        );
        assert!(
            cache
                .get(AffinityKind::McpSession, "c", None, 100)
                .is_some()
        );
    }

    #[test]
    fn invalidation_removes_only_the_named_bindings() {
        let mut cache = AffinityCache::new(8);
        cache.put_positive(AffinityKind::McpSession, "s-1", "k-1", None, None, 100);
        cache.put_positive(AffinityKind::ResearchRequest, "r-1", "k-2", None, None, 100);
        let removed = cache.invalidate(&[
            binding(AffinityKind::McpSession, "s-1"),
            binding(AffinityKind::McpSession, "missing"),
        ]);
        assert_eq!(removed, 1);
        assert!(
            cache
                .get(AffinityKind::McpSession, "s-1", None, 100)
                .is_none()
        );
        assert!(
            cache
                .get(AffinityKind::ResearchRequest, "r-1", None, 100)
                .is_some(),
            "other kinds survive the invalidation"
        );
    }

    #[test]
    fn owned_bindings_keep_their_own_expiry() {
        let mut cache = AffinityCache::new(8);
        cache.put_owned(
            AffinityKind::ResearchRequest,
            "r-1",
            "k-1",
            "tok1",
            Some(100 + 86_400),
            100,
        );
        assert!(
            cache
                .get(
                    AffinityKind::ResearchRequest,
                    "r-1",
                    None,
                    100 + AFFINITY_POSITIVE_TTL_SECS + 1
                )
                .is_some(),
            "a locally owned binding outlives the resolve TTL"
        );
        assert!(
            cache
                .get(AffinityKind::ResearchRequest, "r-1", None, 100 + 86_400)
                .is_none()
        );
    }

    #[test]
    fn a_miss_for_one_token_is_not_an_answer_for_another() {
        let mut cache = AffinityCache::new(8);
        cache.put_negative(AffinityKind::McpSession, "s-1", Some("tok2"), 100);
        assert!(
            cache
                .get(AffinityKind::McpSession, "s-1", Some("tok1"), 100)
                .is_none(),
            "the owner of a cached miss must not answer for another token"
        );
        assert!(
            cache
                .get(AffinityKind::McpSession, "s-1", Some("tok2"), 100)
                .is_some_and(|entry| !entry.is_positive())
        );
    }

    #[test]
    fn a_positive_binding_is_never_keyed_away_from_its_subject() {
        let mut cache = AffinityCache::new(8);
        cache.put_positive_with_owner(
            AffinityKind::McpSession,
            "s-1",
            "k-1",
            Some("tok1"),
            Some(1),
            None,
            100,
        );
        assert_eq!(
            cache.len(),
            1,
            "a positive binding occupies the subject key even when it carries an owner"
        );
        let foreign = cache
            .get(AffinityKind::McpSession, "s-1", Some("tok2"), 100)
            .expect("the entry is found so the caller can refuse to serve it");
        assert_eq!(foreign.owner_token_id.as_deref(), Some("tok1"));
    }

    #[test]
    fn clearing_reports_every_dropped_entry() {
        let mut cache = AffinityCache::new(8);
        cache.put_positive(AffinityKind::McpSession, "s-1", "k-1", None, None, 100);
        cache.put_negative(AffinityKind::ApiRoute, "a-1", None, 100);
        assert_eq!(cache.clear(), 2);
        assert!(cache.is_empty());
    }
}
