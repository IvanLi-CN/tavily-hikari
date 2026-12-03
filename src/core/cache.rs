//! Encrypted configuration snapshot cache.
//!
//! `current.enc` and `previous.enc` hold the two most recent snapshots; `meta.json`
//! carries revision/schema/hash and validity timestamps without any secret. Applying a
//! snapshot validates protocol/schema/hash/signature/expiry, writes the previous file,
//! then atomically swaps the current file. An expired snapshot is never served, and
//! `/readyz` fails while no unexpired snapshot exists.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use hikari_protocol::{ConfigSnapshot, PROTOCOL_VERSION};
use ring::hmac;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::crypto::{InstanceKey, atomic_write, read_json, state_aad, write_json};

/// Snapshot schema version understood by this build.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

const CACHE_FORMAT_VERSION: u32 = 1;
const META_FILE: &str = "meta.json";
const CURRENT_FILE: &str = "current.enc";
const PREVIOUS_FILE: &str = "previous.enc";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSource {
    Control,
    Disk,
    Test,
}

/// `meta.json`: revision/schema/hash and validity timestamps, no secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub format_version: u32,
    pub instance_id: String,
    pub revision: u64,
    pub config_schema_version: u32,
    pub config_hash: String,
    pub issued_at: String,
    pub refresh_after: String,
    pub expires_at: String,
    pub written_at: String,
    pub signature_state: String,
}

#[derive(Debug, Clone)]
pub struct CachedSnapshot {
    pub snapshot: Arc<ConfigSnapshot>,
    pub meta: SnapshotMeta,
    pub source: SnapshotSource,
}

impl CachedSnapshot {
    pub fn revision(&self) -> u64 {
        self.snapshot.revision
    }

    pub fn expires_at_ts(&self) -> Option<i64> {
        parse_rfc3339(&self.meta.expires_at)
    }

    pub fn refresh_after_ts(&self) -> Option<i64> {
        parse_rfc3339(&self.meta.refresh_after)
    }

    pub fn expired(&self, now: i64) -> bool {
        self.expires_at_ts().is_none_or(|expires| expires <= now)
    }
}

#[derive(Debug, Default)]
struct CacheState {
    current: Option<CachedSnapshot>,
    previous: Option<CachedSnapshot>,
    last_error: Option<String>,
}

/// Thread-safe snapshot cache rooted at one instance state directory.
pub struct SnapshotCache {
    dir: PathBuf,
    instance_id: String,
    key: InstanceKey,
    signer: Option<hmac::Key>,
    state: RwLock<CacheState>,
}

impl std::fmt::Debug for SnapshotCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SnapshotCache")
            .field("dir", &self.dir)
            .field("instance_id", &self.instance_id)
            .field("signer", &self.signer.is_some())
            .finish_non_exhaustive()
    }
}

impl SnapshotCache {
    /// Opens the cache. An existing encrypted current snapshot is loaded for diagnostics;
    /// [`Self::current`] returns it only while it is unexpired.
    pub fn open(
        dir: &Path,
        instance_id: &str,
        key: InstanceKey,
        signing_key: Option<&str>,
    ) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let signer = signing_key
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| hmac::Key::new(hmac::HMAC_SHA256, value.as_bytes()));
        let cache = Self {
            dir: dir.to_path_buf(),
            instance_id: instance_id.to_string(),
            key,
            signer,
            state: RwLock::new(CacheState::default()),
        };
        if let Err(error) = cache.load_from_disk() {
            let mut state = cache.state.write().expect("snapshot cache lock");
            state.last_error = Some(format!("snapshot cache load failed: {error}"));
        }
        Ok(cache)
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn current(&self, now: i64) -> Option<CachedSnapshot> {
        let state = self.state.read().expect("snapshot cache lock");
        state
            .current
            .clone()
            .filter(|snapshot| !snapshot.expired(now))
    }

    pub fn current_revision(&self) -> Option<u64> {
        self.state
            .read()
            .expect("snapshot cache lock")
            .current
            .as_ref()
            .map(CachedSnapshot::revision)
    }

    pub fn previous(&self) -> Option<CachedSnapshot> {
        self.state
            .read()
            .expect("snapshot cache lock")
            .previous
            .clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.state
            .read()
            .expect("snapshot cache lock")
            .last_error
            .clone()
    }

    pub fn record_error(&self, error: impl Into<String>) {
        self.state.write().expect("snapshot cache lock").last_error = Some(error.into());
    }

    /// Validates and applies `snapshot`. `raw` is the received payload; signatures cover
    /// the canonical snapshot bytes with `signature` cleared (a field cannot cover itself).
    pub fn apply(
        &self,
        mut snapshot: ConfigSnapshot,
        raw: &[u8],
        source: SnapshotSource,
        now: i64,
    ) -> Result<Option<CachedSnapshot>, SnapshotError> {
        let meta = self.validate(&snapshot, raw, source, now)?;
        if snapshot.config_hash.trim().is_empty() {
            snapshot.config_hash = meta.config_hash.clone();
        }

        let existing = {
            let state = self.state.read().expect("snapshot cache lock");
            state.current.clone()
        };
        if let Some(existing) = existing.as_ref() {
            let same_revision = existing.revision() == snapshot.revision;
            let same_hash = existing.snapshot.config_hash == snapshot.config_hash;
            if snapshot.revision < existing.revision() {
                return Err(SnapshotError::StaleRevision {
                    found: snapshot.revision,
                    current: existing.revision(),
                });
            }
            if same_revision && !same_hash {
                return Err(SnapshotError::RevisionConflict {
                    revision: snapshot.revision,
                });
            }
            if same_revision && same_hash {
                return Ok(Some(existing.clone()));
            }
        }

        let plaintext = serde_json::to_vec(&snapshot)
            .map_err(|error| SnapshotError::Invalid(format!("encode snapshot: {error}")))?;
        let aad = state_aad(&self.instance_id, "config");
        let sealed = self
            .key
            .seal(&aad, &plaintext)
            .map_err(|error| SnapshotError::Io(format!("seal snapshot: {error}")))?;

        let current_path = self.dir.join(CURRENT_FILE);
        let previous_path = self.dir.join(PREVIOUS_FILE);
        if let Some(previous) = existing.as_ref() {
            let previous_plaintext = serde_json::to_vec(previous.snapshot.as_ref())
                .map_err(|error| SnapshotError::Invalid(format!("encode previous: {error}")))?;
            let previous_sealed = self
                .key
                .seal(&aad, &previous_plaintext)
                .map_err(|error| SnapshotError::Io(format!("seal previous: {error}")))?;
            atomic_write(&previous_path, &previous_sealed)
                .map_err(|error| SnapshotError::Io(format!("write previous snapshot: {error}")))?;
        }

        atomic_write(&current_path, &sealed)
            .map_err(|error| SnapshotError::Io(format!("write current snapshot: {error}")))?;
        write_json(&self.dir.join(META_FILE), &meta)
            .map_err(|error| SnapshotError::Io(format!("write snapshot meta: {error}")))?;

        let cached = CachedSnapshot {
            snapshot: Arc::new(snapshot),
            meta,
            source,
        };
        let mut state = self.state.write().expect("snapshot cache lock");
        state.previous = existing;
        state.current = Some(cached.clone());
        state.last_error = None;
        Ok(Some(cached))
    }

    fn validate(
        &self,
        snapshot: &ConfigSnapshot,
        raw: &[u8],
        _source: SnapshotSource,
        now: i64,
    ) -> Result<SnapshotMeta, SnapshotError> {
        if snapshot.protocol_version != PROTOCOL_VERSION {
            return Err(SnapshotError::IncompatibleProtocol {
                found: snapshot.protocol_version,
            });
        }
        if snapshot.config_schema_version != CONFIG_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedSchema {
                found: snapshot.config_schema_version,
                supported: CONFIG_SCHEMA_VERSION,
            });
        }
        if snapshot.revision == 0 {
            return Err(SnapshotError::Invalid(
                "snapshot revision must be positive".to_string(),
            ));
        }
        let issued_at = parse_rfc3339(&snapshot.issued_at)
            .ok_or_else(|| SnapshotError::Invalid("invalid issued_at".to_string()))?;
        let refresh_after = parse_rfc3339(&snapshot.refresh_after)
            .ok_or_else(|| SnapshotError::Invalid("invalid refresh_after".to_string()))?;
        let expires_at = parse_rfc3339(&snapshot.expires_at)
            .ok_or_else(|| SnapshotError::Invalid("invalid expires_at".to_string()))?;
        if expires_at <= now {
            return Err(SnapshotError::Expired {
                expires_at: snapshot.expires_at.clone(),
            });
        }
        if expires_at < issued_at || refresh_after < issued_at {
            return Err(SnapshotError::Invalid(
                "snapshot validity timestamps are inconsistent".to_string(),
            ));
        }
        let expected_hash = compute_config_hash(snapshot);
        if !snapshot.config_hash.trim().is_empty() && snapshot.config_hash != expected_hash {
            return Err(SnapshotError::Invalid(format!(
                "config_hash mismatch: received {}, computed {expected_hash}",
                snapshot.config_hash
            )));
        }
        let signature_state = self.verify_signature(snapshot, raw)?;

        Ok(SnapshotMeta {
            format_version: CACHE_FORMAT_VERSION,
            instance_id: self.instance_id.clone(),
            revision: snapshot.revision,
            config_schema_version: snapshot.config_schema_version,
            config_hash: expected_hash,
            issued_at: snapshot.issued_at.clone(),
            refresh_after: snapshot.refresh_after.clone(),
            expires_at: snapshot.expires_at.clone(),
            written_at: rfc3339(now),
            signature_state: signature_state.to_string(),
        })
    }

    fn verify_signature(
        &self,
        snapshot: &ConfigSnapshot,
        _raw: &[u8],
    ) -> Result<&'static str, SnapshotError> {
        let Some(signer) = self.signer.as_ref() else {
            return Ok(if snapshot.signature.is_some() {
                "unverified"
            } else {
                "absent"
            });
        };
        let Some(signature) = snapshot.signature.as_deref() else {
            return Ok("absent");
        };
        let expected = signature.strip_prefix("sha256=").unwrap_or(signature);
        // The signature field cannot cover itself. Verify the canonical snapshot bytes
        // with `signature` cleared, which is stable regardless of where the field sits.
        let mut unsigned = snapshot.clone();
        unsigned.signature = None;
        let signed_bytes = serde_json::to_vec(&unsigned).map_err(|error| {
            SnapshotError::Invalid(format!("encode unsigned snapshot: {error}"))
        })?;
        let actual = hmac::sign(signer, &signed_bytes);
        let actual_hex = actual
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if !constant_time_eq(expected.as_bytes(), actual_hex.as_bytes()) {
            return Err(SnapshotError::BadSignature);
        }
        Ok("valid")
    }

    fn load_from_disk(&self) -> io::Result<()> {
        let Some(meta) = read_json::<SnapshotMeta>(&self.dir.join(META_FILE))? else {
            return Ok(());
        };
        if meta.format_version != CACHE_FORMAT_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported snapshot meta format",
            ));
        }
        if meta.instance_id != self.instance_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot meta belongs to a different instance",
            ));
        }
        if meta.config_schema_version != CONFIG_SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cached snapshot schema is not supported",
            ));
        }
        let aad = state_aad(&self.instance_id, "config");
        let current = self.load_encrypted(
            &self.dir.join(CURRENT_FILE),
            &aad,
            &meta,
            SnapshotSource::Disk,
        )?;
        let previous = if self.dir.join(PREVIOUS_FILE).exists() {
            self.load_encrypted(
                &self.dir.join(PREVIOUS_FILE),
                &aad,
                &meta,
                SnapshotSource::Disk,
            )
            .ok()
        } else {
            None
        };
        let mut state = self.state.write().expect("snapshot cache lock");
        state.current = Some(current);
        state.previous = previous;
        Ok(())
    }

    fn load_encrypted(
        &self,
        path: &Path,
        aad: &[u8],
        meta: &SnapshotMeta,
        source: SnapshotSource,
    ) -> io::Result<CachedSnapshot> {
        let sealed = fs::read(path)?;
        let plaintext = self.key.open(aad, &sealed)?;
        let snapshot: ConfigSnapshot = serde_json::from_slice(&plaintext)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        // The encrypted snapshot is the source of truth. Meta can lag by one file write
        // after a crash, so validity timestamps are re-derived from the payload.
        let meta = SnapshotMeta {
            revision: snapshot.revision,
            config_schema_version: snapshot.config_schema_version,
            config_hash: snapshot.config_hash.clone(),
            issued_at: snapshot.issued_at.clone(),
            refresh_after: snapshot.refresh_after.clone(),
            expires_at: snapshot.expires_at.clone(),
            ..meta.clone()
        };
        Ok(CachedSnapshot {
            snapshot: Arc::new(snapshot),
            meta,
            source,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    IncompatibleProtocol { found: u32 },
    UnsupportedSchema { found: u32, supported: u32 },
    Expired { expires_at: String },
    StaleRevision { found: u64, current: u64 },
    RevisionConflict { revision: u64 },
    BadSignature,
    Invalid(String),
    Io(String),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncompatibleProtocol { found } => {
                write!(formatter, "unsupported protocol version {found}")
            }
            Self::UnsupportedSchema { found, supported } => write!(
                formatter,
                "snapshot schema {found} is not supported (want {supported})"
            ),
            Self::Expired { expires_at } => {
                write!(formatter, "snapshot expired at {expires_at}")
            }
            Self::StaleRevision { found, current } => {
                write!(formatter, "stale revision {found}; current is {current}")
            }
            Self::RevisionConflict { revision } => {
                write!(formatter, "revision {revision} was reused with new content")
            }
            Self::BadSignature => write!(formatter, "snapshot signature is invalid"),
            Self::Invalid(message) | Self::Io(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for SnapshotError {}

/// Canonical SHA-256 of a snapshot, excluding `config_hash` and `signature`.
pub fn compute_config_hash(snapshot: &ConfigSnapshot) -> String {
    let mut canonical = snapshot.clone();
    canonical.config_hash.clear();
    canonical.signature = None;
    let bytes = serde_json::to_vec(&canonical).expect("config snapshot is serializable");
    format!("sha256:{:x}", Sha256::digest(bytes))
}

pub fn parse_rfc3339(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc).timestamp())
}

pub fn rfc3339(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use hikari_protocol::LeasePolicy;

    fn sample_snapshot(revision: u64, now: i64) -> ConfigSnapshot {
        ConfigSnapshot {
            protocol_version: PROTOCOL_VERSION,
            config_schema_version: CONFIG_SCHEMA_VERSION,
            revision,
            issued_at: rfc3339(now),
            refresh_after: rfc3339(now + 900),
            expires_at: rfc3339(now + 1800),
            signature: None,
            features: vec!["mcp".to_string()],
            lease_policy: LeasePolicy {
                grant_block_credits: 100,
                grant_block_raw_requests: 50,
                grant_block_business_calls: 50,
                lease_ttl_secs: 600,
                control_timeout_ms: 150,
            },
            tokens: Vec::new(),
            accounts: Vec::new(),
            keys: Vec::new(),
            settings: serde_json::json!({}),
            routing: serde_json::json!({}),
            upstream: serde_json::json!({}),
            forward_proxy: None,
            retention: serde_json::json!({}),
            affinity_epoch: 1,
            config_hash: String::new(),
        }
    }

    fn signed(mut snapshot: ConfigSnapshot, key: &[u8]) -> (ConfigSnapshot, Vec<u8>) {
        snapshot.config_hash = compute_config_hash(&snapshot);
        let raw = serde_json::to_vec(&snapshot).expect("snapshot json");
        let signature = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), &raw);
        let hex = signature
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        snapshot.signature = Some(format!("sha256={hex}"));
        let raw = serde_json::to_vec(&snapshot).expect("signed snapshot json");
        (snapshot, raw)
    }

    fn cache(dir: &Path) -> SnapshotCache {
        SnapshotCache::open(dir, "instance-1", InstanceKey::from_bytes([9_u8; 32]), None)
            .expect("cache")
    }

    #[test]
    fn apply_switches_current_and_keeps_previous_then_reloads_from_disk() {
        let dir = tempfile::tempdir().expect("temp dir");
        let snapshot_cache = cache(dir.path());
        let now = 1_800_000_000;
        let first = sample_snapshot(1, now);
        let raw = serde_json::to_vec(&first).expect("json");
        snapshot_cache
            .apply(first, &raw, SnapshotSource::Test, now)
            .expect("apply first");
        let second = sample_snapshot(2, now);
        let raw = serde_json::to_vec(&second).expect("json");
        snapshot_cache
            .apply(second, &raw, SnapshotSource::Control, now)
            .expect("apply second");

        assert_eq!(snapshot_cache.current(now).expect("current").revision(), 2);
        assert_eq!(snapshot_cache.previous().expect("previous").revision(), 1);

        let reopened = cache(dir.path());
        assert_eq!(reopened.current(now).expect("loaded current").revision(), 2);
        assert_eq!(reopened.previous().expect("loaded previous").revision(), 1);
    }

    #[test]
    fn expired_snapshot_is_not_current_and_fails_readiness_source() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache = cache(dir.path());
        let now = 1_800_000_000;
        let snapshot = sample_snapshot(1, now);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        cache
            .apply(snapshot, &raw, SnapshotSource::Test, now)
            .expect("apply");
        assert!(cache.current(now + 1800).is_none());
    }

    #[test]
    fn stale_revision_and_unsupported_schema_are_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache = cache(dir.path());
        let now = 1_800_000_000;
        let first = sample_snapshot(5, now);
        let raw = serde_json::to_vec(&first).expect("json");
        cache
            .apply(first, &raw, SnapshotSource::Test, now)
            .expect("apply");
        let stale = sample_snapshot(4, now);
        let raw = serde_json::to_vec(&stale).expect("json");
        assert!(matches!(
            cache.apply(stale, &raw, SnapshotSource::Test, now),
            Err(SnapshotError::StaleRevision { .. })
        ));

        let mut bad_schema = sample_snapshot(6, now);
        bad_schema.config_schema_version = 99;
        let raw = serde_json::to_vec(&bad_schema).expect("json");
        assert!(matches!(
            cache.apply(bad_schema, &raw, SnapshotSource::Test, now),
            Err(SnapshotError::UnsupportedSchema { .. })
        ));
    }

    #[test]
    fn signature_is_checked_over_canonical_snapshot_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let key = b"signing-secret";
        let cache = SnapshotCache::open(
            dir.path(),
            "instance-1",
            InstanceKey::from_bytes([9_u8; 32]),
            Some("signing-secret"),
        )
        .expect("cache");
        let now = 1_800_000_000;
        let (snapshot, raw) = signed(sample_snapshot(1, now), key);
        cache
            .apply(snapshot.clone(), &raw, SnapshotSource::Test, now)
            .expect("valid signature");

        let mut tampered = raw.clone();
        let position = tampered
            .windows(10)
            .position(|window| window == b"\"revision\"")
            .expect("revision key");
        tampered[position + 10] = b'9';
        let mut next = snapshot;
        next.revision = 2;
        assert!(
            cache
                .apply(next, &tampered, SnapshotSource::Test, now)
                .is_err()
        );
    }

    #[test]
    fn unsigned_snapshot_is_accepted_as_absent_when_signing_is_configured() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache = SnapshotCache::open(
            dir.path(),
            "instance-1",
            InstanceKey::from_bytes([9_u8; 32]),
            Some("signing-secret"),
        )
        .expect("cache");
        let now = 1_800_000_000;
        let snapshot = sample_snapshot(1, now);
        let raw = serde_json::to_vec(&snapshot).expect("json");
        let applied = cache
            .apply(snapshot, &raw, SnapshotSource::Test, now)
            .expect("unsigned snapshots remain valid per the optional signature contract");
        assert_eq!(applied.expect("snapshot").meta.signature_state, "absent");
    }
}
