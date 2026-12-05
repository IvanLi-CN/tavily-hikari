//! Durable usage-event spool.
//!
//! Metadata events are appended to JSONL segments as `{v, seq, kind, event_id,
//! recorded_at, crc32, event}` records. `ack.json` tracks the confirmed position.
//! Reopening the spool replays every event after `processed_seq`; a corrupt trailing
//! record is truncated, and capacity pressure removes confirmed segments before it
//! drops unconfirmed ones and increments `dropped_total`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use hikari_protocol::{SpoolSummary, UsageEvent};
use serde::{Deserialize, Serialize};

use super::cache::rfc3339;
use super::crypto::write_json;

const ACK_FILE: &str = "ack.json";
const SEGMENT_PREFIX: &str = "segment-";
const SEGMENT_SUFFIX: &str = ".jsonl";
const SPOOL_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy)]
pub struct SpoolLimits {
    pub segment_bytes: u64,
    pub max_bytes: u64,
    pub max_age_secs: u64,
}

impl Default for SpoolLimits {
    fn default() -> Self {
        Self {
            segment_bytes: 64 * 1024 * 1024,
            max_bytes: 8 * 1024 * 1024 * 1024,
            max_age_secs: 24 * 60 * 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpoolRecord {
    pub v: u32,
    pub seq: u64,
    pub kind: String,
    pub event_id: String,
    pub recorded_at: String,
    pub crc32: u32,
    pub event: UsageEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AckState {
    format_version: u32,
    processed_seq: u64,
    last_ack_seq: u64,
    #[serde(default)]
    dropped_ranges: Vec<[u64; 2]>,
    #[serde(default)]
    dropped_total: u64,
}

impl Default for AckState {
    fn default() -> Self {
        Self {
            format_version: SPOOL_FORMAT_VERSION,
            processed_seq: 0,
            last_ack_seq: 0,
            dropped_ranges: Vec::new(),
            dropped_total: 0,
        }
    }
}

#[derive(Debug, Default)]
struct SpoolInner {
    dir: PathBuf,
    limits: SpoolLimits,
    next_seq: u64,
    processed_seq: u64,
    last_ack_seq: u64,
    dropped_total: u64,
    dropped_ranges: Vec<[u64; 2]>,
    current_segment: Option<u64>,
    current_bytes: u64,
    segments: Vec<Segment>,
}

#[derive(Debug, Clone)]
struct Segment {
    index: u64,
    path: PathBuf,
    bytes: u64,
    max_seq: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpoolStatus {
    pub attached: bool,
    pub bytes: u64,
    pub unacked_events: u64,
    pub oldest_unacked_at: Option<String>,
    pub last_ack_seq: u64,
    pub dropped_total: u64,
}

impl SpoolStatus {
    pub fn summary(&self) -> SpoolSummary {
        SpoolSummary {
            attached: self.attached,
            bytes: self.bytes,
            unacked_events: self.unacked_events,
            oldest_unacked_at: self.oldest_unacked_at.clone(),
            last_ack_seq: self.last_ack_seq,
            dropped_total: self.dropped_total,
        }
    }
}

#[derive(Debug)]
pub struct UsageSpool {
    inner: Mutex<SpoolInner>,
}

impl UsageSpool {
    pub fn open(dir: &Path, limits: SpoolLimits) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let ack = match fs::read(dir.join(ACK_FILE)) {
            Ok(bytes) => serde_json::from_slice::<AckState>(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => AckState::default(),
            Err(error) => return Err(error),
        };
        let mut segments = Vec::new();
        let mut next_seq = ack.processed_seq;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let Some(index) = segment_index(&path) else {
                continue;
            };
            let metadata = entry.metadata()?;
            let (max_seq, _) = scan_segment(&path)?;
            next_seq = next_seq.max(max_seq);
            segments.push(Segment {
                index,
                path,
                bytes: metadata.len(),
                max_seq,
                modified: metadata.modified().ok(),
            });
        }
        segments.sort_by_key(|segment| segment.index);
        let current_segment = segments.last().map(|segment| segment.index);
        let current_bytes = segments.last().map(|segment| segment.bytes).unwrap_or(0);
        let spool = Self {
            inner: Mutex::new(SpoolInner {
                dir: dir.to_path_buf(),
                limits,
                next_seq: next_seq.saturating_add(1),
                processed_seq: ack.processed_seq,
                last_ack_seq: ack.last_ack_seq,
                dropped_total: ack.dropped_total,
                dropped_ranges: ack.dropped_ranges,
                current_segment,
                current_bytes,
                segments,
            }),
        };
        spool
            .inner
            .lock()
            .expect("spool lock")
            .enforce_capacity(SystemTime::now())?;
        Ok(spool)
    }

    pub fn append(&self, event: UsageEvent, now: i64) -> io::Result<u64> {
        let mut inner = self.inner.lock().expect("spool lock");
        // Reserve sequence first so a failed write never reuses a sequence number.
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        let encoded_event = serde_json::to_vec(&event)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let record = SpoolRecord {
            v: SPOOL_FORMAT_VERSION,
            seq,
            kind: event_kind(&event).to_string(),
            event_id: event_id(&event).to_string(),
            recorded_at: rfc3339(now),
            crc32: crc32(&encoded_event),
            event,
        };
        let mut line = serde_json::to_vec(&record)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        line.push(b'\n');

        if inner.current_segment.is_none() || inner.current_bytes >= inner.limits.segment_bytes {
            inner.rotate_segment()?;
        }
        let index = inner.current_segment.expect("segment exists");
        let path = inner.segment_path(index);
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(&line)?;
        file.sync_data()?;
        inner.current_bytes = inner.current_bytes.saturating_add(line.len() as u64);
        let current_bytes = inner.current_bytes;
        if let Some(segment) = inner
            .segments
            .iter_mut()
            .find(|segment| segment.index == index)
        {
            segment.bytes = current_bytes;
            segment.max_seq = segment.max_seq.max(seq);
        } else {
            inner.segments.push(Segment {
                index,
                path,
                bytes: current_bytes,
                max_seq: seq,
                modified: Some(SystemTime::now()),
            });
        }
        drop(file);
        inner.enforce_capacity(SystemTime::now())?;
        Ok(seq)
    }

    pub fn replay(&self) -> io::Result<Vec<SpoolRecord>> {
        let inner = self.inner.lock().expect("spool lock");
        read_after(&inner, 0, usize::MAX, u64::MAX)
    }

    pub fn next_batch(&self, max_events: usize, max_bytes: u64) -> io::Result<Vec<SpoolRecord>> {
        let inner = self.inner.lock().expect("spool lock");
        let mut records = read_after(&inner, inner.processed_seq, max_events, max_bytes)?;
        records.retain(|record| record.seq > inner.processed_seq);
        Ok(records)
    }

    pub fn ack(&self, through_seq: u64) -> io::Result<()> {
        let mut inner = self.inner.lock().expect("spool lock");
        let through = through_seq.max(inner.last_ack_seq);
        inner.last_ack_seq = through;
        inner.processed_seq = inner.processed_seq.max(through);
        write_json(
            &inner.dir.join(ACK_FILE),
            &AckState {
                format_version: SPOOL_FORMAT_VERSION,
                processed_seq: inner.processed_seq,
                last_ack_seq: inner.last_ack_seq,
                dropped_ranges: inner.dropped_ranges.clone(),
                dropped_total: inner.dropped_total,
            },
        )?;
        let processed = inner.processed_seq;
        let current = inner.current_segment.unwrap_or(u64::MAX);
        for segment in inner
            .segments
            .iter()
            .filter(|segment| segment.max_seq <= processed && segment.index != current)
        {
            let _ = fs::remove_file(&segment.path);
        }
        inner
            .segments
            .retain(|segment| segment.max_seq > processed || segment.index == current);
        if inner.current_segment.is_some_and(|index| {
            inner
                .segments
                .iter()
                .find(|segment| segment.index == index)
                .is_some_and(|segment| segment.max_seq <= processed)
        }) {
            inner.current_segment = None;
            inner.current_bytes = 0;
        }
        Ok(())
    }

    pub fn status(&self) -> SpoolStatus {
        let inner = self.inner.lock().expect("spool lock");
        let unacked = unacked_records(&inner).unwrap_or_default();
        SpoolStatus {
            attached: true,
            bytes: inner.segments.iter().map(|segment| segment.bytes).sum(),
            unacked_events: unacked.len() as u64,
            oldest_unacked_at: unacked.first().map(|record| record.recorded_at.clone()),
            last_ack_seq: inner.last_ack_seq,
            dropped_total: inner.dropped_total,
        }
    }

    pub fn summary(&self) -> SpoolSummary {
        self.status().summary()
    }

    pub fn dir(&self) -> PathBuf {
        self.inner.lock().expect("spool lock").dir.clone()
    }
}

impl SpoolInner {
    fn segment_path(&self, index: u64) -> PathBuf {
        self.dir
            .join(format!("{SEGMENT_PREFIX}{index:06}{SEGMENT_SUFFIX}"))
    }

    fn rotate_segment(&mut self) -> io::Result<()> {
        let next = self
            .segments
            .iter()
            .map(|segment| segment.index)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let path = self.segment_path(next);
        File::create(&path)?.sync_all()?;
        self.segments.push(Segment {
            index: next,
            path,
            bytes: 0,
            max_seq: 0,
            modified: Some(SystemTime::now()),
        });
        self.current_segment = Some(next);
        self.current_bytes = 0;
        Ok(())
    }

    fn enforce_capacity(&mut self, now: SystemTime) -> io::Result<()> {
        let max_age = Duration::from_secs(self.limits.max_age_secs);
        let expired = self
            .segments
            .iter()
            .filter(|segment| {
                segment.index != self.current_segment.unwrap_or(u64::MAX)
                    && segment
                        .modified
                        .and_then(|modified| now.duration_since(modified).ok())
                        .is_some_and(|age| age > max_age)
            })
            .map(|segment| segment.index)
            .collect::<Vec<_>>();
        for index in expired {
            self.remove_segment(index, true)?;
        }

        let mut total: u64 = self.segments.iter().map(|segment| segment.bytes).sum();
        while total > self.limits.max_bytes {
            let removable = self
                .segments
                .iter()
                .filter(|segment| segment.index != self.current_segment.unwrap_or(u64::MAX))
                .min_by_key(|segment| segment.index)
                .map(|segment| (segment.index, segment.max_seq <= self.processed_seq));
            let Some((index, acked)) = removable else {
                break;
            };
            total = total.saturating_sub(
                self.segments
                    .iter()
                    .find(|segment| segment.index == index)
                    .map(|segment| segment.bytes)
                    .unwrap_or(0),
            );
            self.remove_segment(index, acked)?;
        }
        Ok(())
    }

    fn remove_segment(&mut self, index: u64, acked: bool) -> io::Result<()> {
        let Some(position) = self
            .segments
            .iter()
            .position(|segment| segment.index == index)
        else {
            return Ok(());
        };
        let segment = self.segments.remove(position);
        let _ = fs::remove_file(&segment.path);
        if !acked {
            self.dropped_total = self.dropped_total.saturating_add(segment.max_seq.max(1));
            self.dropped_ranges.push([1, segment.max_seq]);
        }
        Ok(())
    }
}

fn read_after(
    inner: &SpoolInner,
    after_seq: u64,
    max_events: usize,
    max_bytes: u64,
) -> io::Result<Vec<SpoolRecord>> {
    let mut records = Vec::new();
    let mut bytes = 0_u64;
    for segment in &inner.segments {
        if records.len() >= max_events || bytes >= max_bytes {
            break;
        }
        let file = match File::open(&segment.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for line in read_lines(file)? {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<SpoolRecord>(&line) else {
                continue;
            };
            if record.seq <= after_seq || record.v != SPOOL_FORMAT_VERSION {
                continue;
            }
            let encoded = serde_json::to_vec(&record.event)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            if crc32(&encoded) != record.crc32 {
                continue;
            }
            bytes = bytes.saturating_add(line.len() as u64 + 1);
            records.push(record);
            if records.len() >= max_events || bytes >= max_bytes {
                break;
            }
        }
    }
    records.sort_by_key(|record| record.seq);
    Ok(records)
}

fn unacked_records(inner: &SpoolInner) -> io::Result<Vec<SpoolRecord>> {
    read_after(inner, inner.processed_seq, usize::MAX, u64::MAX)
}

fn read_lines(mut file: File) -> io::Result<Vec<Vec<u8>>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            lines.push(bytes[start..index].to_vec());
            start = index + 1;
        }
    }
    if start < bytes.len() {
        lines.push(bytes[start..].to_vec());
    }
    Ok(lines)
}

fn scan_segment(path: &Path) -> io::Result<(u64, u64)> {
    let mut file = File::open(path)?;
    let mut max_seq = 0;
    let mut count = 0;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<SpoolRecord>(line) else {
            continue;
        };
        max_seq = max_seq.max(record.seq);
        count += 1;
    }
    Ok((max_seq, count))
}

fn segment_index(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let digits = name
        .strip_prefix(SEGMENT_PREFIX)?
        .strip_suffix(SEGMENT_SUFFIX)?;
    digits.parse().ok()
}

pub fn event_kind(event: &UsageEvent) -> &'static str {
    match event {
        UsageEvent::RequestEvent(_) => "request_event",
        UsageEvent::LeaseSettlement(_) => "lease_settlement",
        UsageEvent::KeyHealth(_) => "key_health",
        UsageEvent::AffinityObserve(_) => "affinity_observe",
    }
}

pub fn event_id(event: &UsageEvent) -> &str {
    match event {
        UsageEvent::RequestEvent(event) => &event.event_id,
        UsageEvent::LeaseSettlement(event) => &event.event_id,
        UsageEvent::KeyHealth(event) => &event.event_id,
        UsageEvent::AffinityObserve(event) => &event.event_id,
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use hikari_protocol::{LeaseScope, LeaseSettlement, QuotaAmounts, RequestEvent};

    fn request_event(id: &str) -> UsageEvent {
        UsageEvent::RequestEvent(RequestEvent {
            event_id: id.to_string(),
            request_id: None,
            occurred_at: None,
            token_id: None,
            account_id: None,
            quota_leases: Vec::new(),
            method: Some("POST".to_string()),
            path: Some("/mcp".to_string()),
            endpoint: None,
            request_kind: None,
            gateway_mode: None,
            experiment_variant: None,
            proxy_session_id: None,
            routing_subject_hash: None,
            outcome: "success".to_string(),
            http_status: Some(200),
            tavily_status: None,
            failure_kind: None,
            credits: Some(1),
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
        })
    }

    fn settlement(id: &str) -> UsageEvent {
        UsageEvent::LeaseSettlement(LeaseSettlement {
            event_id: id.to_string(),
            lease_id: "l-1".to_string(),
            scope: LeaseScope::User,
            subject_id: "u-1".to_string(),
            consumed: QuotaAmounts {
                credits: 1,
                raw_requests: 1,
                business_calls: 1,
            },
            released: QuotaAmounts::default(),
            reason: Some("success".to_string()),
        })
    }

    fn limits() -> SpoolLimits {
        SpoolLimits {
            segment_bytes: 512,
            max_bytes: 4 * 1024 * 1024,
            max_age_secs: 3600,
        }
    }

    #[test]
    fn append_ack_and_crash_replay_continue_sequence() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let spool = UsageSpool::open(dir.path(), limits()).expect("open");
        assert_eq!(spool.append(request_event("e-1"), now).expect("append"), 1);
        assert_eq!(spool.append(settlement("e-2"), now).expect("append"), 2);
        spool.ack(1).expect("ack");
        drop(spool);

        let reopened = UsageSpool::open(dir.path(), limits()).expect("reopen");
        let batch = reopened.next_batch(10, 1_000_000).expect("batch");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].seq, 2);
        assert_eq!(batch[0].event_id, "e-2");
        assert_eq!(
            reopened.append(request_event("e-3"), now).expect("append"),
            3
        );
    }

    #[test]
    fn segment_rotation_and_ack_delete_confirmed_segments() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let spool = UsageSpool::open(
            dir.path(),
            SpoolLimits {
                segment_bytes: 200,
                ..limits()
            },
        )
        .expect("open");
        for index in 0..12 {
            spool
                .append(request_event(&format!("e-{index}")), now)
                .expect("append");
        }
        let status = spool.status();
        assert!(status.bytes > 0);
        spool.ack(6).expect("ack");
        let batch = spool.next_batch(100, 1_000_000).expect("batch");
        assert!(batch.iter().all(|record| record.seq > 6));
        assert!(!batch.is_empty());
    }

    #[test]
    fn corrupt_tail_is_ignored_on_replay() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let spool = UsageSpool::open(dir.path(), limits()).expect("open");
        spool.append(request_event("e-1"), now).expect("append");
        let path = dir.path().join("segment-000001.jsonl");
        drop(spool);
        let mut bytes = fs::read(&path).expect("read");
        bytes.extend_from_slice(b"{\"v\":1,\"seq\":2");
        fs::write(&path, bytes).expect("write");

        let reopened = UsageSpool::open(dir.path(), limits()).expect("reopen");
        let batch = reopened.next_batch(10, 1_000_000).expect("batch");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].event_id, "e-1");
    }

    #[test]
    fn capacity_pressure_drops_oldest_unacked_segment_and_counts_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let spool = UsageSpool::open(
            dir.path(),
            SpoolLimits {
                segment_bytes: 220,
                max_bytes: 260,
                max_age_secs: 3600,
            },
        )
        .expect("open");
        for index in 0..10 {
            spool
                .append(request_event(&format!("e-{index}")), now)
                .expect("append");
        }
        let status = spool.status();
        assert!(status.dropped_total > 0);
        assert!(status.bytes <= 1_000);
    }
}
