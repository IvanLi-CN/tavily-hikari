//! Bounded in-memory MCP session records for the dedicated `core` role.
//!
//! The combined `all` role keeps `core.mcp_sessions` in PostgreSQL. The core role owns
//! the same records in process memory: lookups, touches, rate-limit marks, and revocations
//! never open a database. Key affinity for a session is still published to control with
//! `affinity/observe`, and a record that is missing locally can be recovered from
//! `affinity/resolve` as a rebalance binding.
//!
//! Records are bounded by [`MCP_SESSION_CACHE_MAX_ENTRIES`]; expired entries are dropped
//! lazily and the oldest `updated_at` is evicted first when the bound is reached.

use std::collections::{BTreeSet, HashMap};

use crate::{MCP_GATEWAY_MODE_REBALANCE, MCP_GATEWAY_MODE_UPSTREAM, McpSessionBinding};

/// Upper bound on locally held session records.
pub const MCP_SESSION_CACHE_MAX_ENTRIES: usize = 8_192;
/// How long a revoked record keeps blocking a resolve before it ages out.
pub const MCP_SESSION_TOMBSTONE_SECS: i64 = 60 * 60;

/// Bounded map of `proxy_session_id` to session record.
#[derive(Debug)]
pub struct McpSessionCache {
    max_entries: usize,
    sessions: HashMap<String, McpSessionBinding>,
    by_token: HashMap<String, BTreeSet<(i64, String)>>,
    order: BTreeSet<(i64, String)>,
}

impl Default for McpSessionCache {
    fn default() -> Self {
        Self::new(MCP_SESSION_CACHE_MAX_ENTRIES)
    }
}

impl McpSessionCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            sessions: HashMap::new(),
            by_token: HashMap::new(),
            order: BTreeSet::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// True while a record is held, revoked or not; used to keep a revocation authoritative
    /// against a control resolve that has not caught up yet.
    ///
    /// A record past its expiry is dropped first, so a revocation tombstone stops blocking
    /// a resolve once it ages out instead of pinning the id forever.
    pub fn holds(&mut self, proxy_session_id: &str, now: i64) -> bool {
        if self
            .sessions
            .get(proxy_session_id)
            .is_some_and(|binding| binding.expires_at <= now)
        {
            self.remove(proxy_session_id);
            return false;
        }
        self.sessions.contains_key(proxy_session_id)
    }

    /// Inserts or replaces one record, as `create_or_replace_mcp_session` does.
    pub fn insert(&mut self, binding: McpSessionBinding) {
        if let Some(existing) = self.sessions.remove(&binding.proxy_session_id) {
            self.unindex(&existing);
        }
        self.index(&binding);
        self.sessions
            .insert(binding.proxy_session_id.clone(), binding);
        self.enforce_capacity();
    }

    /// Returns the active record; expired records are dropped and revoked ones are skipped.
    pub fn get_active(&mut self, proxy_session_id: &str, now: i64) -> Option<McpSessionBinding> {
        let expired = self
            .sessions
            .get(proxy_session_id)
            .is_some_and(|binding| binding.expires_at <= now);
        if expired {
            self.remove(proxy_session_id);
            return None;
        }
        let binding = self.sessions.get(proxy_session_id)?;
        if binding.revoked_at.is_some() {
            return None;
        }
        Some(binding.clone())
    }

    /// Most recently updated active record for a token.
    pub fn latest_for_token(&mut self, token_id: &str, now: i64) -> Option<McpSessionBinding> {
        for id in self.token_ids_newest_first(token_id) {
            if let Some(binding) = self.get_active(&id, now) {
                return Some(binding);
            }
        }
        None
    }

    /// Whether the token has any active record.
    pub fn has_active_for_token(&mut self, token_id: &str, now: i64) -> bool {
        self.latest_for_token(token_id, now).is_some()
    }

    /// Whether the token has an active session outside the rebalance gateway.
    pub fn has_non_rebalance_for_token(&mut self, token_id: &str, now: i64) -> bool {
        for id in self.token_ids_newest_first(token_id) {
            if let Some(binding) = self.get_active(&id, now)
                && binding.gateway_mode != MCP_GATEWAY_MODE_REBALANCE
            {
                return true;
            }
        }
        false
    }

    /// Number of active upstream-gateway sessions.
    pub fn count_active_upstream(&mut self, now: i64) -> i64 {
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        ids.iter()
            .filter(|id| {
                self.get_active(id, now)
                    .is_some_and(|binding| binding.gateway_mode == MCP_GATEWAY_MODE_UPSTREAM)
            })
            .count() as i64
    }

    pub fn touch(
        &mut self,
        proxy_session_id: &str,
        protocol_version: Option<&str>,
        last_event_id: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.mutate(proxy_session_id, now, Some(expires_at), |binding| {
            if protocol_version.is_some() {
                binding.protocol_version = protocol_version.map(str::to_string);
            }
            if last_event_id.is_some() {
                binding.last_event_id = last_event_id.map(str::to_string);
            }
        })
    }

    pub fn update_upstream_identity(
        &mut self,
        proxy_session_id: &str,
        upstream_session_id: &str,
        protocol_version: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.mutate(proxy_session_id, now, Some(expires_at), |binding| {
            binding.upstream_session_id = Some(upstream_session_id.to_string());
            if protocol_version.is_some() {
                binding.protocol_version = protocol_version.map(str::to_string);
            }
        })
    }

    pub fn update_rebalance_metadata(
        &mut self,
        proxy_session_id: &str,
        routing_subject_hash: Option<&str>,
        fallback_reason: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.mutate(proxy_session_id, now, Some(expires_at), |binding| {
            if routing_subject_hash.is_some() {
                binding.routing_subject_hash = routing_subject_hash.map(str::to_string);
            }
            if fallback_reason.is_some() {
                binding.fallback_reason = fallback_reason.map(str::to_string);
            }
        })
    }

    pub fn mark_rate_limited(
        &mut self,
        proxy_session_id: &str,
        rate_limited_until: i64,
        reason: Option<&str>,
        now: i64,
        expires_at: i64,
    ) -> bool {
        self.mutate(proxy_session_id, now, Some(expires_at), |binding| {
            binding.rate_limited_until = Some(rate_limited_until);
            binding.last_rate_limited_at = Some(now);
            binding.last_rate_limit_reason = reason.map(str::to_string);
        })
    }

    pub fn clear_rate_limit(&mut self, proxy_session_id: &str, now: i64, expires_at: i64) -> bool {
        self.mutate(proxy_session_id, now, Some(expires_at), |binding| {
            binding.rate_limited_until = None;
        })
    }

    /// Marks the record revoked. The record stays as a tombstone so a later control
    /// resolve cannot resurrect it; it ages out after [`MCP_SESSION_TOMBSTONE_SECS`]
    /// so revocations cannot crowd live sessions out of the bounded cache.
    pub fn revoke(&mut self, proxy_session_id: &str, reason: &str, now: i64) -> bool {
        let tombstone_until = now.saturating_add(MCP_SESSION_TOMBSTONE_SECS);
        let expires_at = self
            .sessions
            .get(proxy_session_id)
            .map(|binding| binding.expires_at.min(tombstone_until));
        self.mutate(proxy_session_id, now, expires_at, |binding| {
            binding.revoked_at = Some(now);
            binding.revoke_reason = Some(reason.to_string());
        })
    }

    /// Revokes every session the token pinned to `upstream_key_id`, returning their ids so
    /// the caller can publish the revocation instead of leaving control's row live.
    pub fn revoke_for_token_key(
        &mut self,
        token_id: &str,
        upstream_key_id: &str,
        reason: &str,
        now: i64,
    ) -> Vec<String> {
        let ids: Vec<String> = self
            .sessions
            .values()
            .filter(|binding| {
                binding.auth_token_id.as_deref() == Some(token_id)
                    && binding.upstream_key_id.as_deref() == Some(upstream_key_id)
                    && binding.revoked_at.is_none()
            })
            .map(|binding| binding.proxy_session_id.clone())
            .collect();
        ids.into_iter()
            .filter(|id| self.revoke(id, reason, now))
            .collect()
    }

    /// Revokes every session the user pinned to `upstream_key_id`, returning their ids.
    pub fn revoke_for_user_key(
        &mut self,
        user_id: &str,
        upstream_key_id: &str,
        reason: &str,
        now: i64,
    ) -> Vec<String> {
        let ids: Vec<String> = self
            .sessions
            .values()
            .filter(|binding| {
                binding.user_id.as_deref() == Some(user_id)
                    && binding.upstream_key_id.as_deref() == Some(upstream_key_id)
                    && binding.revoked_at.is_none()
            })
            .map(|binding| binding.proxy_session_id.clone())
            .collect();
        ids.into_iter()
            .filter(|id| self.revoke(id, reason, now))
            .collect()
    }

    /// Removes records named by a control invalidation command.
    pub fn apply_invalidate(&mut self, bindings: &[hikari_protocol::AffinityBinding]) -> usize {
        let mut removed = 0;
        for binding in bindings {
            if binding.kind != hikari_protocol::AffinityKind::McpSession {
                continue;
            }
            let subject = binding.subject_hash.as_str();
            let ids: Vec<String> = self
                .sessions
                .values()
                .filter(|binding| {
                    binding.proxy_session_id == subject
                        || binding.routing_subject_hash.as_deref() == Some(subject)
                })
                .map(|binding| binding.proxy_session_id.clone())
                .collect();
            for id in ids {
                if self.remove(&id) {
                    removed += 1;
                }
            }
        }
        removed
    }

    /// Subjects a control invalidation names for a session record.
    ///
    /// A record is reachable by its proxy session id and by its routing subject hash, so a
    /// command naming either one must purge both affinity keys as well as the record.
    pub fn subjects_for_invalidate(
        &self,
        bindings: &[hikari_protocol::AffinityBinding],
    ) -> Vec<String> {
        let mut subjects = Vec::new();
        for binding in bindings {
            if binding.kind != hikari_protocol::AffinityKind::McpSession {
                continue;
            }
            let named = binding.subject_hash.as_str();
            for record in self.sessions.values() {
                if record.proxy_session_id != named
                    && record.routing_subject_hash.as_deref() != Some(named)
                {
                    continue;
                }
                for subject in [
                    Some(record.proxy_session_id.as_str()),
                    record.routing_subject_hash.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if !subjects.iter().any(|seen| seen == subject) {
                        subjects.push(subject.to_string());
                    }
                }
            }
        }
        subjects
    }

    /// Every affinity subject under which a record may be cached.
    pub fn subjects_for(&self, proxy_session_id: &str) -> Vec<String> {
        let Some(record) = self.sessions.get(proxy_session_id) else {
            return Vec::new();
        };
        let mut subjects = vec![record.proxy_session_id.clone()];
        if let Some(routing) = record.routing_subject_hash.as_deref()
            && routing != record.proxy_session_id
        {
            subjects.push(routing.to_string());
        }
        subjects
    }

    pub fn prune(&mut self, now: i64) -> usize {
        let ids: Vec<String> = self
            .sessions
            .values()
            .filter(|binding| binding.expires_at <= now)
            .map(|binding| binding.proxy_session_id.clone())
            .collect();
        ids.iter().filter(|id| self.remove(id)).count()
    }

    fn mutate(
        &mut self,
        proxy_session_id: &str,
        now: i64,
        expires_at: Option<i64>,
        apply: impl FnOnce(&mut McpSessionBinding),
    ) -> bool {
        let Some(mut binding) = self.sessions.remove(proxy_session_id) else {
            return false;
        };
        self.unindex(&binding);
        if binding.revoked_at.is_some() {
            self.index(&binding);
            self.sessions.insert(proxy_session_id.to_string(), binding);
            return false;
        }
        apply(&mut binding);
        binding.updated_at = now;
        if let Some(expires_at) = expires_at {
            binding.expires_at = expires_at;
        }
        self.index(&binding);
        self.sessions.insert(proxy_session_id.to_string(), binding);
        self.enforce_capacity();
        true
    }

    fn remove(&mut self, proxy_session_id: &str) -> bool {
        let Some(binding) = self.sessions.remove(proxy_session_id) else {
            return false;
        };
        self.unindex(&binding);
        true
    }

    fn token_ids_newest_first(&self, token_id: &str) -> Vec<String> {
        self.by_token
            .get(token_id)
            .map(|ids| ids.iter().rev().map(|(_, id)| id.clone()).collect())
            .unwrap_or_default()
    }

    fn index(&mut self, binding: &McpSessionBinding) {
        self.order
            .insert((binding.updated_at, binding.proxy_session_id.clone()));
        if let Some(token_id) = binding.auth_token_id.as_deref() {
            self.by_token
                .entry(token_id.to_string())
                .or_default()
                .insert((binding.updated_at, binding.proxy_session_id.clone()));
        }
    }

    fn unindex(&mut self, binding: &McpSessionBinding) {
        self.order
            .remove(&(binding.updated_at, binding.proxy_session_id.clone()));
        if let Some(token_id) = binding.auth_token_id.as_deref()
            && let Some(ids) = self.by_token.get_mut(token_id)
        {
            ids.remove(&(binding.updated_at, binding.proxy_session_id.clone()));
            if ids.is_empty() {
                self.by_token.remove(token_id);
            }
        }
    }

    fn enforce_capacity(&mut self) {
        while self.sessions.len() > self.max_entries {
            let Some((_, id)) = self.order.first().cloned() else {
                break;
            };
            self.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, token: &str, key: &str, gateway: &str, now: i64) -> McpSessionBinding {
        McpSessionBinding {
            proxy_session_id: id.to_string(),
            upstream_session_id: Some(format!("upstream-{id}")),
            upstream_key_id: Some(key.to_string()),
            auth_token_id: Some(token.to_string()),
            user_id: Some("usr1".to_string()),
            protocol_version: Some("2025-06-18".to_string()),
            last_event_id: None,
            gateway_mode: gateway.to_string(),
            experiment_variant: "control".to_string(),
            ab_bucket: None,
            routing_subject_hash: None,
            fallback_reason: None,
            rate_limited_until: None,
            last_rate_limited_at: None,
            last_rate_limit_reason: None,
            created_at: now,
            updated_at: now,
            expires_at: now + 60,
            revoked_at: None,
            revoke_reason: None,
        }
    }

    #[test]
    fn lookup_touch_and_expiry_follow_the_database_contract() {
        let mut cache = McpSessionCache::new(8);
        cache.insert(session(
            "s-1",
            "tok1",
            "key1",
            MCP_GATEWAY_MODE_UPSTREAM,
            100,
        ));
        assert!(cache.get_active("s-1", 110).is_some());
        assert!(cache.touch("s-1", None, Some("event-9"), 120, 180));
        let touched = cache.get_active("s-1", 130).expect("active");
        assert_eq!(touched.last_event_id.as_deref(), Some("event-9"));
        assert_eq!(touched.updated_at, 120);
        assert_eq!(touched.expires_at, 180);
        assert!(
            cache.get_active("s-1", 181).is_none(),
            "an expired record is not served"
        );
        assert!(cache.is_empty(), "expired records are dropped lazily");
    }

    #[test]
    fn token_indexes_serve_latest_and_non_rebalance_checks() {
        let mut cache = McpSessionCache::new(8);
        cache.insert(session(
            "s-1",
            "tok1",
            "key1",
            MCP_GATEWAY_MODE_UPSTREAM,
            100,
        ));
        cache.insert(session(
            "s-2",
            "tok1",
            "key2",
            MCP_GATEWAY_MODE_REBALANCE,
            110,
        ));
        cache.insert(session(
            "s-3",
            "tok2",
            "key3",
            MCP_GATEWAY_MODE_REBALANCE,
            120,
        ));

        let latest = cache.latest_for_token("tok1", 130).expect("latest");
        assert_eq!(latest.proxy_session_id, "s-2");
        assert!(cache.has_non_rebalance_for_token("tok1", 130));
        assert!(!cache.has_non_rebalance_for_token("tok2", 130));
        assert!(cache.has_active_for_token("tok2", 130));
        assert_eq!(cache.count_active_upstream(130), 1);
    }

    #[test]
    fn rate_limits_and_identity_updates_apply_in_place() {
        let mut cache = McpSessionCache::new(8);
        cache.insert(session(
            "s-1",
            "tok1",
            "key1",
            MCP_GATEWAY_MODE_UPSTREAM,
            100,
        ));
        assert!(cache.mark_rate_limited("s-1", 160, Some("rate_limited"), 110, 200));
        let limited = cache.get_active("s-1", 111).expect("active");
        assert_eq!(limited.rate_limited_until, Some(160));
        assert_eq!(limited.last_rate_limited_at, Some(110));
        assert!(cache.clear_rate_limit("s-1", 112, 200));
        assert!(cache.update_upstream_identity("s-1", "upstream-new", Some("v2"), 113, 200));
        assert!(cache.update_rebalance_metadata("s-1", Some("hash-1"), Some("fallback"), 114, 200));
        let updated = cache.get_active("s-1", 115).expect("active");
        assert_eq!(updated.upstream_session_id.as_deref(), Some("upstream-new"));
        assert_eq!(updated.protocol_version.as_deref(), Some("v2"));
        assert_eq!(updated.routing_subject_hash.as_deref(), Some("hash-1"));
        assert_eq!(updated.fallback_reason.as_deref(), Some("fallback"));
        assert_eq!(updated.rate_limited_until, None);
    }

    #[test]
    fn revocations_are_tombstones_and_skip_the_active_indexes() {
        let mut cache = McpSessionCache::new(8);
        cache.insert(session(
            "s-1",
            "tok1",
            "key1",
            MCP_GATEWAY_MODE_UPSTREAM,
            100,
        ));
        assert!(cache.revoke("s-1", "pinned_key_unavailable", 120));
        assert!(
            cache.holds("s-1", 130),
            "the tombstone stays while it is held"
        );
        assert!(cache.get_active("s-1", 130).is_none());
        assert!(!cache.has_active_for_token("tok1", 130));
        assert!(!cache.touch("s-1", None, Some("e"), 140, 400));
        assert!(
            cache
                .revoke_for_token_key("tok1", "key1", "rebound", 150)
                .is_empty(),
            "an already revoked record is not revoked twice"
        );
        assert!(
            cache.get_active("s-1", 161).is_none(),
            "the tombstone never becomes active again"
        );
        assert!(
            !cache.holds("s-1", 900),
            "the tombstone ages out with its bounded expiry"
        );
    }

    #[test]
    fn invalidation_removes_sessions_by_id_or_routing_hash() {
        let mut cache = McpSessionCache::new(8);
        let mut routed = session("s-2", "tok1", "key2", MCP_GATEWAY_MODE_REBALANCE, 100);
        routed.routing_subject_hash = Some("hash-2".to_string());
        cache.insert(session(
            "s-1",
            "tok1",
            "key1",
            MCP_GATEWAY_MODE_UPSTREAM,
            100,
        ));
        cache.insert(routed);
        let removed = cache.apply_invalidate(&[
            hikari_protocol::AffinityBinding {
                kind: hikari_protocol::AffinityKind::McpSession,
                subject_hash: "hash-2".to_string(),
            },
            hikari_protocol::AffinityBinding {
                kind: hikari_protocol::AffinityKind::ApiRoute,
                subject_hash: "s-1".to_string(),
            },
        ]);
        assert_eq!(removed, 1);
        assert!(!cache.holds("s-2", 110));
        assert!(
            cache.holds("s-1", 110),
            "other kinds do not remove sessions"
        );
    }

    #[test]
    fn capacity_evicts_the_oldest_updated_record() {
        let mut cache = McpSessionCache::new(2);
        cache.insert(session(
            "s-1",
            "tok1",
            "key1",
            MCP_GATEWAY_MODE_UPSTREAM,
            100,
        ));
        cache.insert(session(
            "s-2",
            "tok1",
            "key2",
            MCP_GATEWAY_MODE_UPSTREAM,
            110,
        ));
        cache.insert(session(
            "s-3",
            "tok1",
            "key3",
            MCP_GATEWAY_MODE_UPSTREAM,
            120,
        ));
        assert_eq!(cache.len(), 2);
        assert!(!cache.holds("s-1", 120));
        assert!(cache.holds("s-2", 120));
        assert!(cache.holds("s-3", 120));
        assert_eq!(
            cache
                .latest_for_token("tok1", 130)
                .expect("latest")
                .proxy_session_id,
            "s-3"
        );
    }
}
