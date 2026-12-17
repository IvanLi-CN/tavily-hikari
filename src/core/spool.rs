//! Durable usage-event spool.
//!
//! Metadata events are appended to JSONL segments as `{v, seq, kind, event_id,
//! recorded_at, crc32, event}` records. `ack.json` tracks the confirmed position.
//! Reopening the spool replays every event after `processed_seq`; a torn trailing
//! record is truncated, an append to a segment without a final newline inserts the
//! separator first, and capacity pressure removes confirmed segments before it drops
//! unconfirmed ones and adds their record count to `dropped_total`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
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
    /// Batches control rejected permanently. Kept apart from the capacity ranges because
    /// the loss is a rejection, not pressure, and the ids are what make it auditable.
    #[serde(default)]
    dropped_batches: Vec<DroppedBatch>,
    #[serde(default)]
    dropped_total: u64,
}

/// One usage batch control answered with a permanent rejection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedBatch {
    pub first_seq: u64,
    pub last_seq: u64,
    pub batch_id: String,
    pub event_ids: Vec<String>,
    /// Control's error code, e.g. `invalid_payload`.
    pub reason: String,
}

impl Default for AckState {
    fn default() -> Self {
        Self {
            format_version: SPOOL_FORMAT_VERSION,
            processed_seq: 0,
            last_ack_seq: 0,
            dropped_ranges: Vec::new(),
            dropped_batches: Vec::new(),
            dropped_total: 0,
        }
    }
}

/// Position of the first record that is still unacknowledged.
#[derive(Debug, Clone, Copy)]
struct AckCursor {
    segment: u64,
    offset: u64,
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
    dropped_batches: Vec<DroppedBatch>,
    current_segment: Option<u64>,
    current_bytes: u64,
    segments: Vec<Segment>,
    /// Records currently present in `segments` whose sequence is above `processed_seq`.
    unacked_events: u64,
    oldest_unacked_at: Option<String>,
    /// First unacknowledged record; `None` once every present record is acknowledged.
    ack_cursor: Option<AckCursor>,
}

#[derive(Debug, Clone)]
struct Segment {
    index: u64,
    path: PathBuf,
    bytes: u64,
    first_seq: u64,
    max_seq: u64,
    record_count: u64,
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

/// Result of scanning one segment while opening the spool.
#[derive(Debug, Default)]
struct SegmentScan {
    first_seq: u64,
    max_seq: u64,
    record_count: u64,
    unacked_count: u64,
    /// First record above the acknowledged position.
    first_unacked: Option<(u64, String)>,
    /// Byte offset of `first_unacked`.
    first_unacked_offset: u64,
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
        let mut unacked_events = 0_u64;
        let mut oldest_unacked_at = None;
        let mut ack_cursor = None;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let Some(index) = segment_index(&path) else {
                continue;
            };
            let scan = scan_and_repair_segment(&path, ack.processed_seq)?;
            let metadata = entry.metadata()?;
            next_seq = next_seq.max(scan.max_seq);
            unacked_events = unacked_events.saturating_add(scan.unacked_count);
            if ack_cursor.is_none()
                && let Some((seq, recorded_at)) = scan.first_unacked
            {
                debug_assert!(seq > ack.processed_seq);
                ack_cursor = Some(AckCursor {
                    segment: index,
                    offset: scan.first_unacked_offset,
                });
                oldest_unacked_at = Some(recorded_at);
            }
            segments.push(Segment {
                index,
                path,
                bytes: metadata.len(),
                first_seq: scan.first_seq,
                max_seq: scan.max_seq,
                record_count: scan.record_count,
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
                dropped_batches: ack.dropped_batches,
                current_segment,
                current_bytes,
                segments,
                unacked_events,
                oldest_unacked_at,
                ack_cursor,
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
        let recorded_at = rfc3339(now);
        let record = SpoolRecord {
            v: SPOOL_FORMAT_VERSION,
            seq,
            kind: event_kind(&event).to_string(),
            event_id: event_id(&event).to_string(),
            recorded_at: recorded_at.clone(),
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
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)?;
        // A segment can end without a newline after a partial write or external damage.
        // Write the separator before the record so the two JSON objects never merge.
        let existing = file.metadata()?.len();
        let mut written = 0_u64;
        if existing > 0 {
            let mut last = [0_u8; 1];
            file.seek(SeekFrom::Start(existing - 1))?;
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
                written += 1;
            }
        }
        let record_offset = existing + written;
        if let Err(error) = file.write_all(&line).and_then(|()| file.sync_data()) {
            // Keep the bookkeeping honest: the file may hold a torn line now.
            inner.current_bytes = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            let torn_bytes = inner.current_bytes;
            if let Some(segment) = inner
                .segments
                .iter_mut()
                .find(|segment| segment.index == index)
            {
                segment.bytes = torn_bytes;
            }
            return Err(error);
        }
        drop(file);
        inner.current_bytes = record_offset.saturating_add(line.len() as u64);
        let current_bytes = inner.current_bytes;
        if let Some(segment) = inner
            .segments
            .iter_mut()
            .find(|segment| segment.index == index)
        {
            segment.bytes = current_bytes;
            if segment.record_count == 0 {
                segment.first_seq = seq;
            }
            segment.max_seq = segment.max_seq.max(seq);
            segment.record_count = segment.record_count.saturating_add(1);
        } else {
            inner.segments.push(Segment {
                index,
                path,
                bytes: current_bytes,
                first_seq: seq,
                max_seq: seq,
                record_count: 1,
                modified: Some(SystemTime::now()),
            });
        }
        inner.unacked_events = inner.unacked_events.saturating_add(1);
        if inner.oldest_unacked_at.is_none() {
            inner.oldest_unacked_at = Some(recorded_at);
        }
        if inner.ack_cursor.is_none() {
            inner.ack_cursor = Some(AckCursor {
                segment: index,
                offset: record_offset,
            });
        }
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
        if through > inner.processed_seq {
            let (acked, next) = advance_ack_cursor(&inner, through)?;
            inner.processed_seq = through;
            inner.unacked_events = inner.unacked_events.saturating_sub(acked);
            inner.ack_cursor = next;
            inner.oldest_unacked_at = match next {
                Some(cursor) => recorded_at_at_cursor(&inner, cursor)?,
                None => {
                    inner.unacked_events = 0;
                    None
                }
            };
        }
        inner.last_ack_seq = through;
        finish_ack(&mut inner)
    }

    /// Discards one batch control will never accept and keeps the rest uploading.
    ///
    /// A poison batch is unrecoverable: retrying it re-sends the same rejected payload and
    /// wedges every later batch behind it. The batch's range is recorded with its batch and
    /// event ids so the loss stays auditable, and the cursor moves past it.
    pub fn discard(&self, dropped: DroppedBatch) -> io::Result<()> {
        if dropped.event_ids.is_empty() {
            return Ok(());
        }
        let first_seq = dropped.first_seq;
        let last_seq = dropped.last_seq;
        let count = dropped.event_ids.len() as u64;
        let mut inner = self.inner.lock().expect("spool lock");
        let through = last_seq.max(inner.processed_seq);
        if through > inner.processed_seq {
            let (acked, next) = advance_ack_cursor(&inner, through)?;
            inner.processed_seq = through;
            inner.unacked_events = inner.unacked_events.saturating_sub(acked);
            inner.ack_cursor = next;
            inner.oldest_unacked_at = match next {
                Some(cursor) => recorded_at_at_cursor(&inner, cursor)?,
                None => {
                    inner.unacked_events = 0;
                    None
                }
            };
        }
        inner.last_ack_seq = inner.last_ack_seq.max(through);
        inner.dropped_total = inner.dropped_total.saturating_add(count);
        debug_assert!(first_seq <= last_seq);
        inner.dropped_batches.push(dropped);
        finish_ack(&mut inner)
    }

    /// Batches control rejected permanently, oldest first.
    pub fn dropped_batches(&self) -> Vec<DroppedBatch> {
        self.inner
            .lock()
            .expect("spool lock")
            .dropped_batches
            .clone()
    }

    pub fn status(&self) -> SpoolStatus {
        let inner = self.inner.lock().expect("spool lock");
        SpoolStatus {
            attached: true,
            bytes: inner.segments.iter().map(|segment| segment.bytes).sum(),
            unacked_events: inner.unacked_events,
            oldest_unacked_at: inner.oldest_unacked_at.clone(),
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
            first_seq: 0,
            max_seq: 0,
            record_count: 0,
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
            .map(|segment| (segment.index, segment.max_seq <= self.processed_seq))
            .collect::<Vec<_>>();
        for (index, acked) in expired {
            self.remove_segment(index, acked)?;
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
        let unacked = if acked {
            0
        } else {
            count_unacked_in_file(&segment.path, self.processed_seq)?
        };
        let _ = fs::remove_file(&segment.path);
        if !acked {
            // Count records, not the global sequence number: a spool that started at a high
            // sequence must not report an inflated drop total.
            self.dropped_total = self.dropped_total.saturating_add(segment.record_count);
            if segment.record_count > 0 {
                self.dropped_ranges
                    .push([segment.first_seq, segment.max_seq]);
            }
            self.unacked_events = self.unacked_events.saturating_sub(unacked);
            if self
                .ack_cursor
                .is_some_and(|cursor| cursor.segment <= segment.index)
            {
                self.ack_cursor = None;
                self.oldest_unacked_at = None;
                self.refresh_cursor()?;
            }
        }
        Ok(())
    }

    /// Recomputes the cursor and the oldest unacked timestamp after a segment removal.
    fn refresh_cursor(&mut self) -> io::Result<()> {
        if self.unacked_events == 0 {
            self.ack_cursor = None;
            self.oldest_unacked_at = None;
            return Ok(());
        }
        for segment in &self.segments {
            if segment.max_seq <= self.processed_seq {
                continue;
            }
            if let Some((offset, seq, recorded_at)) =
                first_unacked_in_file(&segment.path, self.processed_seq)?
            {
                debug_assert!(seq > self.processed_seq);
                self.ack_cursor = Some(AckCursor {
                    segment: segment.index,
                    offset,
                });
                self.oldest_unacked_at = Some(recorded_at);
                return Ok(());
            }
        }
        self.unacked_events = 0;
        self.ack_cursor = None;
        self.oldest_unacked_at = None;
        Ok(())
    }
}

/// Persists the cursor checkpoint and drops the segments it fully confirmed.
fn finish_ack(inner: &mut SpoolInner) -> io::Result<()> {
    write_json(
        &inner.dir.join(ACK_FILE),
        &AckState {
            format_version: SPOOL_FORMAT_VERSION,
            processed_seq: inner.processed_seq,
            last_ack_seq: inner.last_ack_seq,
            dropped_ranges: inner.dropped_ranges.clone(),
            dropped_batches: inner.dropped_batches.clone(),
            dropped_total: inner.dropped_total,
        },
    )?;
    let processed = inner.processed_seq;
    let current = inner.current_segment.unwrap_or(u64::MAX);
    let removable = inner
        .segments
        .iter()
        .filter(|segment| segment.max_seq <= processed && segment.index != current)
        .map(|segment| segment.index)
        .collect::<Vec<_>>();
    for index in removable {
        inner.remove_segment(index, true)?;
    }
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

/// Advances the ack cursor to the first record above `through` and returns how many records
/// were confirmed.
fn advance_ack_cursor(inner: &SpoolInner, through: u64) -> io::Result<(u64, Option<AckCursor>)> {
    let Some(mut cursor) = inner.ack_cursor else {
        return Ok((0, None));
    };
    let mut acked = 0_u64;
    loop {
        let Some(segment) = inner
            .segments
            .iter()
            .find(|segment| segment.index == cursor.segment)
        else {
            let Some(next) = next_segment_after(inner, cursor.segment) else {
                return Ok((acked, None));
            };
            cursor = AckCursor {
                segment: next.index,
                offset: 0,
            };
            continue;
        };
        let mut file = match File::open(&segment.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(next) = next_segment_after(inner, cursor.segment) else {
                    return Ok((acked, None));
                };
                cursor = AckCursor {
                    segment: next.index,
                    offset: 0,
                };
                continue;
            }
            Err(error) => return Err(error),
        };
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(cursor.offset.min(length)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut base = cursor.offset.min(length);
        let mut start = 0_usize;
        while start < bytes.len() {
            let line_end = bytes[start..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|position| start + position + 1)
                .unwrap_or(bytes.len());
            let line = &bytes[start..line_end];
            if let Some(record) = parse_line(line) {
                if record.seq > through {
                    return Ok((
                        acked,
                        Some(AckCursor {
                            segment: cursor.segment,
                            offset: base + start as u64,
                        }),
                    ));
                }
                acked = acked.saturating_add(1);
            }
            base += line_end as u64 - start as u64;
            start = line_end;
        }
        let Some(next) = next_segment_after(inner, cursor.segment) else {
            return Ok((acked, None));
        };
        cursor = AckCursor {
            segment: next.index,
            offset: 0,
        };
    }
}

fn next_segment_after(inner: &SpoolInner, index: u64) -> Option<&Segment> {
    inner
        .segments
        .iter()
        .filter(|segment| segment.index > index)
        .min_by_key(|segment| segment.index)
}

/// Reads the recorded timestamp of the record at the ack cursor.
fn recorded_at_at_cursor(inner: &SpoolInner, cursor: AckCursor) -> io::Result<Option<String>> {
    let Some(segment) = inner
        .segments
        .iter()
        .find(|segment| segment.index == cursor.segment)
    else {
        return Ok(None);
    };
    let mut file = match File::open(&segment.path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let length = file.metadata()?.len();
    if cursor.offset >= length {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(cursor.offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let line_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .unwrap_or(bytes.len());
    Ok(parse_line(&bytes[..line_end]).map(|record| record.recorded_at))
}

fn first_unacked_in_file(
    path: &Path,
    processed_seq: u64,
) -> io::Result<Option<(u64, u64, String)>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut offset = 0_u64;
    let mut start = 0_usize;
    while start < bytes.len() {
        let line_end = bytes[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|position| start + position + 1)
            .unwrap_or(bytes.len());
        let line = &bytes[start..line_end];
        if let Some(record) = parse_line(line)
            && record.seq > processed_seq
        {
            return Ok(Some((offset, record.seq, record.recorded_at)));
        }
        offset += line_end as u64 - start as u64;
        start = line_end;
    }
    Ok(None)
}

fn count_unacked_in_file(path: &Path, processed_seq: u64) -> io::Result<u64> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut count = 0_u64;
    let mut start = 0_usize;
    while start < bytes.len() {
        let line_end = bytes[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|position| start + position + 1)
            .unwrap_or(bytes.len());
        if let Some(record) = parse_line(&bytes[start..line_end])
            && record.seq > processed_seq
        {
            count = count.saturating_add(1);
        }
        start = line_end;
    }
    Ok(count)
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
            if !record_crc_matches(&record) {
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

/// Scans one segment, truncates a torn trailing record, and reports its identity.
fn scan_and_repair_segment(path: &Path, processed_seq: u64) -> io::Result<SegmentScan> {
    let mut file = OpenOptions::new().read(true).open(path)?;
    let length = file.metadata()?.len();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut usable = bytes.len();
    if usable > 0 && bytes[usable - 1] != b'\n' {
        usable = bytes[..usable]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|position| position + 1)
            .unwrap_or(0);
    }
    let mut scan = SegmentScan::default();
    let mut offset = 0_u64;
    let mut start = 0_usize;
    while start < usable {
        let line_end = bytes[start..usable]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|position| start + position + 1)
            .unwrap_or(usable);
        let line = &bytes[start..line_end];
        if let Some(record) = parse_line(line) {
            if scan.record_count == 0 {
                scan.first_seq = record.seq;
            }
            scan.max_seq = scan.max_seq.max(record.seq);
            scan.record_count = scan.record_count.saturating_add(1);
            if record.seq > processed_seq {
                scan.unacked_count = scan.unacked_count.saturating_add(1);
                if scan.first_unacked.is_none() {
                    scan.first_unacked = Some((record.seq, record.recorded_at.clone()));
                    scan.first_unacked_offset = offset;
                }
            }
        }
        offset += line_end as u64 - start as u64;
        start = line_end;
    }
    if usable < length as usize {
        OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(usable as u64)?;
    }
    Ok(scan)
}

fn parse_line(line: &[u8]) -> Option<SpoolRecord> {
    if line.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let record = serde_json::from_slice::<SpoolRecord>(line).ok()?;
    if record.v != SPOOL_FORMAT_VERSION || !record_crc_matches(&record) {
        return None;
    }
    Some(record)
}

fn record_crc_matches(record: &SpoolRecord) -> bool {
    serde_json::to_vec(&record.event)
        .map(|encoded| crc32(&encoded) == record.crc32)
        .unwrap_or(false)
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
            upstream_operation: None,
            counts_business_quota: None,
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
        let status = spool.status();
        assert_eq!(status.unacked_events, 1);
        assert!(status.oldest_unacked_at.is_some());
        drop(spool);

        let reopened = UsageSpool::open(dir.path(), limits()).expect("reopen");
        let batch = reopened.next_batch(10, 1_000_000).expect("batch");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].seq, 2);
        assert_eq!(batch[0].event_id, "e-2");
        assert_eq!(reopened.status().unacked_events, 1);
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
        assert_eq!(status.unacked_events, 12);
        spool.ack(6).expect("ack");
        assert_eq!(spool.status().unacked_events, 6);
        let batch = spool.next_batch(100, 1_000_000).expect("batch");
        assert!(batch.iter().all(|record| record.seq > 6));
        assert_eq!(batch.len(), 6);
    }

    #[test]
    fn torn_trailing_line_is_truncated_on_open() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let spool = UsageSpool::open(dir.path(), limits()).expect("open");
        spool.append(request_event("e-1"), now).expect("append");
        let path = dir.path().join("segment-000001.jsonl");
        drop(spool);
        let committed = fs::read(&path).expect("read");
        let mut bytes = committed.clone();
        bytes.extend_from_slice(b"{\"v\":1,\"seq\":2");
        fs::write(&path, &bytes).expect("write");

        let reopened = UsageSpool::open(dir.path(), limits()).expect("reopen");
        assert_eq!(fs::read(&path).expect("read"), committed);
        let batch = reopened.next_batch(10, 1_000_000).expect("batch");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].event_id, "e-1");
        assert_eq!(reopened.status().unacked_events, 1);
        assert_eq!(
            reopened.append(request_event("e-2"), now).expect("append"),
            2
        );
        let batch = reopened.next_batch(10, 1_000_000).expect("batch");
        assert_eq!(batch.len(), 2);
    }

    #[test]
    fn append_inserts_a_separator_when_the_segment_lacks_a_final_newline() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let spool = UsageSpool::open(dir.path(), limits()).expect("open");
        spool.append(request_event("e-1"), now).expect("append");
        let path = dir.path().join("segment-000001.jsonl");
        // Simulate an externally appended complete record without its newline.
        let event = request_event("e-50");
        let manual = SpoolRecord {
            v: SPOOL_FORMAT_VERSION,
            seq: 50,
            kind: "request_event".to_string(),
            event_id: "e-50".to_string(),
            recorded_at: rfc3339(now),
            crc32: crc32(&serde_json::to_vec(&event).expect("json")),
            event,
        };
        let mut bytes = fs::read(&path).expect("read");
        bytes.extend_from_slice(&serde_json::to_vec(&manual).expect("json"));
        fs::write(&path, bytes).expect("write");

        spool.append(request_event("e-2"), now).expect("append");
        let ids = spool
            .replay()
            .expect("replay")
            .into_iter()
            .map(|record| record.event_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["e-1", "e-2", "e-50"]);
    }

    #[test]
    fn a_discarded_batch_keeps_its_range_and_ids_and_the_rest_uploads() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let spool = UsageSpool::open(dir.path(), limits()).expect("open");
        spool.append(request_event("poison"), now).expect("append");
        spool.append(request_event("good"), now).expect("append");

        let batch = spool.next_batch(10, 1_000_000).expect("batch");
        assert_eq!(batch.len(), 2);

        // A poison batch is the first record alone; control rejects it permanently.
        spool
            .discard(DroppedBatch {
                first_seq: batch[0].seq,
                last_seq: batch[0].seq,
                batch_id: "batch-1".to_string(),
                event_ids: vec![batch[0].event_id.clone()],
                reason: "invalid_payload".to_string(),
            })
            .expect("discard poison batch");

        let remaining = spool.next_batch(10, 1_000_000).expect("next batch");
        assert_eq!(
            remaining
                .iter()
                .map(|record| record.event_id.as_str())
                .collect::<Vec<_>>(),
            vec!["good"],
            "the batch after the dropped one still uploads"
        );
        assert_eq!(
            spool.dropped_batches(),
            vec![DroppedBatch {
                first_seq: 1,
                last_seq: 1,
                batch_id: "batch-1".to_string(),
                event_ids: vec!["poison".to_string()],
                reason: "invalid_payload".to_string(),
            }]
        );
        assert_eq!(spool.status().dropped_total, 1);

        spool.ack(remaining[0].seq).expect("ack remainder");
        let reopened = UsageSpool::open(dir.path(), limits()).expect("reopen");
        assert_eq!(
            reopened.dropped_batches()[0].event_ids,
            vec!["poison".to_string()],
            "the dropped batch survives a restart"
        );
        assert_eq!(reopened.status().unacked_events, 0);
    }

    #[test]
    fn capacity_pressure_counts_dropped_records_not_sequence_numbers() {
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
        assert!(
            status.dropped_total <= 10,
            "dropped_total counts records, got {}",
            status.dropped_total
        );
        assert_eq!(status.dropped_total + status.unacked_events, 10);
        assert!(status.bytes <= 1_000);
    }

    #[test]
    fn expired_unacked_segments_are_counted_as_dropped() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = 1_800_000_000;
        let spool = UsageSpool::open(
            dir.path(),
            SpoolLimits {
                segment_bytes: 180,
                max_bytes: 4 * 1024 * 1024,
                max_age_secs: 3600,
            },
        )
        .expect("open");
        for index in 0..6 {
            spool
                .append(request_event(&format!("e-{index}")), now)
                .expect("append");
        }
        drop(spool);
        // Reopen with a zero age budget: every non-current segment is older than it.
        let reopened = UsageSpool::open(
            dir.path(),
            SpoolLimits {
                segment_bytes: 180,
                max_bytes: 4 * 1024 * 1024,
                max_age_secs: 0,
            },
        )
        .expect("reopen");
        let status = reopened.status();
        assert!(status.dropped_total > 0, "{status:?}");
        assert_eq!(status.dropped_total + status.unacked_events, 6);
    }

    #[test]
    fn status_tracks_unacked_count_and_oldest_across_acks() {
        let dir = tempfile::tempdir().expect("temp dir");
        let spool = UsageSpool::open(dir.path(), limits()).expect("open");
        assert_eq!(spool.status().unacked_events, 0);
        assert!(spool.status().oldest_unacked_at.is_none());
        spool
            .append(request_event("e-1"), 1_800_000_000)
            .expect("append");
        spool
            .append(request_event("e-2"), 1_800_000_001)
            .expect("append");
        let status = spool.status();
        assert_eq!(status.unacked_events, 2);
        assert_eq!(
            status.oldest_unacked_at.as_deref(),
            Some(rfc3339(1_800_000_000).as_str())
        );
        spool.ack(1).expect("ack");
        let status = spool.status();
        assert_eq!(status.unacked_events, 1);
        assert_eq!(
            status.oldest_unacked_at.as_deref(),
            Some(rfc3339(1_800_000_001).as_str())
        );
        spool.ack(2).expect("ack");
        let status = spool.status();
        assert_eq!(status.unacked_events, 0);
        assert!(status.oldest_unacked_at.is_none());
    }
}
