//! Instance-local cryptography helpers.
//!
//! Snapshot and body files are sealed with AES-256-GCM under an instance key. The key is
//! never part of a configuration snapshot or a log line; it comes from `CORE_STATE_KEY`
//! or, when that variable is absent, from the `state.key` file created with `0600`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use ring::aead;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const ENVELOPE_FORMAT_VERSION: u32 = 1;
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstanceKey([u8; KEY_LEN]);

impl InstanceKey {
    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Reads `CORE_STATE_KEY` or creates/reads `<dir>/state.key` with `0600` permissions.
    pub fn from_env_or_dir(dir: &Path) -> io::Result<Self> {
        if let Ok(raw) = std::env::var("CORE_STATE_KEY") {
            let raw = raw.trim();
            if !raw.is_empty() {
                return Self::parse(raw).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "CORE_STATE_KEY must be 32 raw bytes, 64 hex chars, or base64",
                    )
                });
            }
        }

        let path = dir.join("state.key");
        if path.exists() {
            let raw = fs::read(&path)?;
            if raw.len() == KEY_LEN {
                let mut bytes = [0_u8; KEY_LEN];
                bytes.copy_from_slice(&raw);
                return Ok(Self(bytes));
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "state.key must contain exactly 32 bytes",
            ));
        }

        let mut bytes = [0_u8; KEY_LEN];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("failed to generate an instance key"))?;
        atomic_write(&path, &bytes)?;
        restrict_permissions(&path)?;
        Ok(Self(bytes))
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let raw_bytes = raw.as_bytes();
        let candidate = if raw_bytes.len() == KEY_LEN {
            raw_bytes.to_vec()
        } else if raw.len() == KEY_LEN * 2 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            let mut out = Vec::with_capacity(KEY_LEN);
            for pair in raw.as_bytes().chunks(2) {
                let text = std::str::from_utf8(pair).ok()?;
                out.push(u8::from_str_radix(text, 16).ok()?);
            }
            out
        } else {
            B64.decode(raw).ok()?
        };
        if candidate.len() != KEY_LEN {
            return None;
        }
        let mut bytes = [0_u8; KEY_LEN];
        bytes.copy_from_slice(&candidate);
        Some(Self(bytes))
    }

    pub fn key_id(&self) -> String {
        let digest = Sha256::digest(self.0);
        digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn seal(&self, aad: &[u8], plaintext: &[u8]) -> io::Result<Vec<u8>> {
        let mut nonce = [0_u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| io::Error::other("failed to generate an envelope nonce"))?;
        let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &self.0)
            .map_err(|_| io::Error::other("invalid instance key"))?;
        let key = aead::LessSafeKey::new(unbound);
        let mut in_out = plaintext.to_vec();
        key.seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(aad),
            &mut in_out,
        )
        .map_err(|_| io::Error::other("failed to seal the state envelope"))?;
        let envelope = Envelope {
            format_version: ENVELOPE_FORMAT_VERSION,
            key_id: self.key_id(),
            nonce: B64.encode(nonce),
            ciphertext: B64.encode(in_out),
            aad: B64.encode(aad),
        };
        serde_json::to_vec(&envelope)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    pub fn open(&self, expected_aad: &[u8], raw: &[u8]) -> io::Result<Vec<u8>> {
        let envelope: Envelope = serde_json::from_slice(raw)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if envelope.format_version != ENVELOPE_FORMAT_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported state envelope format",
            ));
        }
        if envelope.key_id != self.key_id() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "state envelope was sealed with a different instance key",
            ));
        }
        let nonce = B64
            .decode(&envelope.nonce)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid envelope nonce"))?;
        if nonce.len() != NONCE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid envelope nonce length",
            ));
        }
        let aad = B64
            .decode(&envelope.aad)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid envelope aad"))?;
        if aad != expected_aad {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "state envelope aad does not match this instance",
            ));
        }
        let mut ciphertext = B64
            .decode(&envelope.ciphertext)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid ciphertext"))?;
        let mut nonce_bytes = [0_u8; NONCE_LEN];
        nonce_bytes.copy_from_slice(&nonce);
        let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &self.0)
            .map_err(|_| io::Error::other("invalid instance key"))?;
        let key = aead::LessSafeKey::new(unbound);
        let plaintext = key
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce_bytes),
                aead::Aad::from(aad),
                &mut ciphertext,
            )
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "state envelope failed authenticated decryption",
                )
            })?;
        Ok(plaintext.to_vec())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    format_version: u32,
    key_id: String,
    nonce: String,
    ciphertext: String,
    aad: String,
}

/// AAD binding an envelope to one instance, one state kind, and the format version.
pub fn state_aad(instance_id: &str, kind: &str) -> Vec<u8> {
    format!("hikari-core|instance={instance_id}|kind={kind}|format={ENVELOPE_FORMAT_VERSION}")
        .into_bytes()
}

/// Writes `bytes` to a sibling temporary file, fsyncs it, renames it over `path`, and
/// fsyncs the directory so a crash never leaves a partially written state file.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
    {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> io::Result<Option<T>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let value = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(value))
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write(path, &bytes)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn json_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

#[cfg(unix)]
pub fn restrict_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
pub fn restrict_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub fn ensure_private_dir(path: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(path)?;
    restrict_permissions(path)?;
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_round_trips_and_rejects_aad_or_key_changes() {
        let key = InstanceKey::from_bytes([7_u8; KEY_LEN]);
        let aad = state_aad("instance-a", "config");
        let sealed = key.seal(&aad, b"snapshot").expect("seal");
        assert_eq!(key.open(&aad, &sealed).expect("open"), b"snapshot");

        let other_aad = state_aad("instance-b", "config");
        assert!(key.open(&other_aad, &sealed).is_err());

        let other_key = InstanceKey::from_bytes([8_u8; KEY_LEN]);
        assert!(other_key.open(&aad, &sealed).is_err());
    }

    #[test]
    fn key_parsing_accepts_hex_and_base64() {
        let raw = [3_u8; KEY_LEN];
        let hex = raw
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(InstanceKey::parse(&hex), Some(InstanceKey(raw)));
        assert_eq!(InstanceKey::parse(&B64.encode(raw)), Some(InstanceKey(raw)));
        assert_eq!(InstanceKey::parse("short"), None);
    }

    #[test]
    fn atomic_write_replaces_contents() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("state/meta.json");
        atomic_write(&path, b"one").expect("first write");
        atomic_write(&path, b"two").expect("second write");
        assert_eq!(fs::read(&path).expect("read"), b"two");
    }
}
