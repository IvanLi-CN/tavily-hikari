//! Slow-statement attribution for the PostgreSQL pool.
//!
//! `sqlx` emits its slow-statement warning at `WARN` on target `sqlx::query` and records the
//! statement text in `db.statement`. That field is the raw, multi-line, unbounded SQL, and it is
//! empty for statements of four words or fewer, so a log pipeline that caps field size, flattens
//! JSON, or drops large values loses the only attributable part of the record.
//!
//! [`SlowStatementRecord`] wraps the runtime formatter and adds `db.operation`,
//! `db.statement_hash`, `db.statement_bytes` and `db.statement_preview` to that same record, so a
//! slow statement stays attributable even when `db.statement` is empty or dropped downstream. The
//! wrapper formats the record instead of emitting a second event: `tracing` does not nest
//! dispatch, so an event emitted from a layer is delivered to `Dispatch::none` and lost.
//!
//! Only the query text reaches this module; `sqlx` never formats bind values into it, and the
//! preview replaces string literals with `?`.

use std::{fmt, fmt::Write as _, time::Duration};

use sha2::{Digest, Sha256};
use sqlx::ConnectOptions;
use sqlx::postgres::PgConnectOptions;
use tracing::{Event, Subscriber};
use tracing_subscriber::{
    fmt::{
        FmtContext,
        format::{FormatEvent, FormatFields, Writer},
    },
    registry::LookupSpan,
};

/// Threshold above which `sqlx` logs a slow-statement warning.
pub(crate) const SLOW_STATEMENT_THRESHOLD: Duration = Duration::from_secs(1);

const PREVIEW_LIMIT: usize = 160;
const HASH_BYTES: usize = 8;

/// Field `sqlx` records only on a slow-statement event; its presence marks the record.
const SLOW_STATEMENT_MARKER: &str = "slow_threshold";

/// Pins `sqlx` slow-statement logging to the runtime contract.
///
/// The `log_statements` level only controls the non-slow per-statement records (kept at
/// `debug`, so they stay opt-in through `RUST_LOG=sqlx::query=debug`); the slow record is gated by
/// `log_slow_statements` and carries `db.statement` regardless of that level.
pub(crate) fn configure_slow_statement_logging(options: PgConnectOptions) -> PgConnectOptions {
    options
        .log_statements(log::LevelFilter::Debug)
        .log_slow_statements(log::LevelFilter::Warn, SLOW_STATEMENT_THRESHOLD)
}

/// Record syntax the wrapped formatter emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordStyle {
    Json,
    Text,
}

/// Formatter that adds bounded attribution to every `sqlx` slow-statement record.
///
/// Records that do not carry [`SLOW_STATEMENT_MARKER`] are handed to the wrapped formatter
/// untouched, so ordinary logging keeps its exact byte-for-byte output.
pub(crate) struct SlowStatementRecord<F> {
    inner: F,
    style: RecordStyle,
}

impl<F> SlowStatementRecord<F> {
    pub(crate) fn json(inner: F) -> Self {
        Self {
            inner,
            style: RecordStyle::Json,
        }
    }

    pub(crate) fn text(inner: F) -> Self {
        Self {
            inner,
            style: RecordStyle::Text,
        }
    }
}

impl<S, N, F> FormatEvent<S, N> for SlowStatementRecord<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'writer> FormatFields<'writer> + 'static,
    F: FormatEvent<S, N> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let Some(fingerprint) = slow_statement_fingerprint(event) else {
            return self.inner.format_event(ctx, writer, event);
        };
        let mut record = String::new();
        self.inner
            .format_event(ctx, Writer::new(&mut record), event)?;
        append_attribution(&mut record, self.style, &fingerprint);
        writer.write_str(&record)
    }
}

/// Bounded attribution derived from one statement text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatementFingerprint {
    /// Leading statement keyword; for a CTE, the top-level verb that follows it.
    pub(crate) operation: String,
    /// Lowercase hex of the first eight SHA-256 bytes of the normalized statement.
    pub(crate) hash: String,
    /// Length in bytes of the statement text the record carried.
    pub(crate) bytes: usize,
    /// Single-line preview with string literals replaced by `?`.
    pub(crate) preview: String,
}

/// Builds the attributable identity of one statement.
pub(crate) fn fingerprint_statement(sql: &str) -> StatementFingerprint {
    let normalized = normalize_statement(sql);
    let digest = Sha256::digest(normalized.as_bytes());
    StatementFingerprint {
        operation: statement_operation(&normalized),
        hash: data_encoding::HEXLOWER.encode(&digest[..HASH_BYTES]),
        bytes: sql.len(),
        preview: preview_statement(&normalized),
    }
}

/// Fingerprint of the statement a `sqlx` slow-statement event carries.
///
/// The marker is checked first so every other record costs one field-name comparison per field
/// and no allocation. `db.statement` is the formatted SQL when the statement has more than four
/// words; otherwise `sqlx` leaves it empty and only `summary` is left.
fn slow_statement_fingerprint(event: &Event<'_>) -> Option<StatementFingerprint> {
    let mut marker = SlowStatementMarker::default();
    event.record(&mut marker);
    if !marker.slow {
        return None;
    }
    let mut text = SlowStatementText::default();
    event.record(&mut text);
    let statement = text
        .statement
        .as_deref()
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .or(text.summary.as_deref())
        .unwrap_or_default();
    Some(fingerprint_statement(statement))
}

/// Inserts the attribution fields into an already formatted record.
fn append_attribution(record: &mut String, style: RecordStyle, fingerprint: &StatementFingerprint) {
    match style {
        RecordStyle::Json => {
            // The JSON formatter closes the root object last; the preview goes last because it is
            // the only value that can contain arbitrary text.
            let Some(index) = record.rfind('}') else {
                return;
            };
            let mut fields = String::with_capacity(192);
            fields.push_str(",\"db.operation\":");
            push_json_str(&mut fields, &fingerprint.operation);
            fields.push_str(",\"db.statement_hash\":");
            push_json_str(&mut fields, &fingerprint.hash);
            write!(fields, ",\"db.statement_bytes\":{}", fingerprint.bytes)
                .expect("write to String");
            fields.push_str(",\"db.statement_preview\":");
            push_json_str(&mut fields, &fingerprint.preview);
            record.insert_str(index, &fields);
        }
        RecordStyle::Text => {
            let index = record.rfind('\n').unwrap_or(record.len());
            let mut fields = String::with_capacity(192);
            write!(
                fields,
                " db.operation={} db.statement_hash={} db.statement_bytes={} db.statement_preview={}",
                fingerprint.operation, fingerprint.hash, fingerprint.bytes, fingerprint.preview
            )
            .expect("write to String");
            record.insert_str(index, &fields);
        }
    }
}

fn push_json_str(out: &mut String, value: &str) {
    // Escapes quotes, backslashes and control characters; serializing a `&str` cannot fail.
    out.push_str(&serde_json::to_string(value).expect("serialize json string"));
}

/// Allocation-free check for the marker `sqlx` puts on slow-statement records.
#[derive(Debug, Default)]
struct SlowStatementMarker {
    slow: bool,
}

impl tracing::field::Visit for SlowStatementMarker {
    fn record_debug(&mut self, field: &tracing::field::Field, _value: &dyn fmt::Debug) {
        if field.name() == SLOW_STATEMENT_MARKER {
            self.slow = true;
        }
    }
}

/// Statement text `sqlx` records on a slow-statement event.
#[derive(Debug, Default)]
struct SlowStatementText {
    summary: Option<String>,
    statement: Option<String>,
}

impl tracing::field::Visit for SlowStatementText {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "summary" => self.summary = Some(value.to_owned()),
            "db.statement" => self.statement = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn fmt::Debug) {}
}

/// Collapses whitespace, drops SQL comments and replaces string literals with `?`.
fn normalize_statement(sql: &str) -> String {
    let mut normalized = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut pending_space = false;
    let mut in_string = false;
    while let Some(ch) = chars.next() {
        if in_string {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_string = false;
                }
            }
            continue;
        }
        match ch {
            '\'' => {
                if pending_space && !normalized.is_empty() {
                    normalized.push(' ');
                }
                pending_space = false;
                normalized.push('?');
                in_string = true;
            }
            '-' if chars.peek() == Some(&'-') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
                pending_space = true;
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = '\0';
                for next in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
                pending_space = true;
            }
            ch if ch.is_whitespace() => pending_space = true,
            ch => {
                if pending_space && !normalized.is_empty() {
                    normalized.push(' ');
                }
                pending_space = false;
                normalized.push(ch);
            }
        }
    }
    normalized
}

/// Leading keyword, or the top-level verb that follows a `WITH` clause.
fn statement_operation(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut depth = 0_usize;
    let mut index = 0;
    let mut first: Option<&str> = None;
    while index < bytes.len() {
        match bytes[index] {
            b'(' => {
                depth += 1;
                index += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                index += 1;
            }
            b'"' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    index += 1;
                }
                index += 1;
            }
            byte if depth == 0 && byte.is_ascii_alphabetic() => {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                let word = &sql[start..index];
                match first {
                    None if word.eq_ignore_ascii_case("with") => first = Some("WITH"),
                    None => return word.to_ascii_uppercase(),
                    Some(_) if is_query_verb(word) => return word.to_ascii_uppercase(),
                    Some(_) => {}
                }
            }
            _ => index += 1,
        }
    }
    first.unwrap_or("UNKNOWN").to_owned()
}

fn is_query_verb(word: &str) -> bool {
    [
        "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "VALUES", "TABLE",
    ]
    .iter()
    .any(|verb| word.eq_ignore_ascii_case(verb))
}

fn preview_statement(normalized: &str) -> String {
    match normalized.char_indices().nth(PREVIEW_LIMIT) {
        Some((index, _)) => {
            let mut preview = normalized[..index].to_owned();
            preview.push('…');
            preview
        }
        None => normalized.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::fingerprint_statement;

    #[test]
    fn fingerprint_is_stable_across_whitespace_and_literal_values() {
        let first_statement =
            "SELECT\n  id,\n  name\nFROM request_logs\nWHERE name = 'alice' AND token_id = $1";
        let first = fingerprint_statement(first_statement);
        let second = fingerprint_statement(
            "SELECT   id, name FROM request_logs WHERE name = 'bob' AND token_id = $1",
        );

        assert_eq!(first.operation, "SELECT");
        assert_eq!(first.hash, second.hash);
        assert_eq!(first.hash.len(), 16);
        assert!(first.hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!first.preview.contains("alice"));
        assert!(first.preview.contains("name = ?"));
        assert!(!first.preview.contains('\n'));
        assert_eq!(first.bytes, first_statement.len());
    }

    #[test]
    fn cte_operation_is_the_top_level_verb() {
        let fingerprint = fingerprint_statement(
            "WITH alerts AS (SELECT * FROM request_logs WHERE status = 'error') \
             INSERT INTO alert_events SELECT * FROM alerts",
        );

        assert_eq!(fingerprint.operation, "INSERT");
    }

    #[test]
    fn short_statements_still_get_an_operation_and_hash() {
        let fingerprint = fingerprint_statement("SELECT 1");

        assert_eq!(fingerprint.operation, "SELECT");
        assert_eq!(fingerprint.hash.len(), 16);
        assert_eq!(fingerprint.preview, "SELECT 1");
    }

    #[test]
    fn preview_is_bounded_and_redacts_escaped_quotes() {
        let fingerprint = fingerprint_statement(
            "SELECT id, request_user_id, token_id, method, path, query, request_kind_key, \
             result_status, http_status, upstream_status, elapsed_ms, created_at \
             FROM request_logs WHERE path = 'it''s a very long literal' AND \
             user_agent LIKE '%a very long agent string%' AND notes IS NOT NULL",
        );

        assert!(!fingerprint.preview.contains("very long"));
        assert!(fingerprint.preview.ends_with('…'));
        assert!(fingerprint.preview.chars().count() <= 161);
    }
}
