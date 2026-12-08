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
//! preview replaces single-quoted, escape (`E'...'`, `U&'...'`) and dollar-quoted (`$$...$$`,
//! `$tag$...$tag$`) literals with `?`.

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
    let mut pending_space = false;
    let mut index = 0;
    while index < sql.len() {
        if let Some(prefix_len) = escape_literal_prefix_len(sql, index) {
            push_redaction(&mut normalized, &mut pending_space);
            index = skip_quoted(sql, index + prefix_len + 1, true);
            continue;
        }
        let ch = sql[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        match ch {
            '\'' => {
                push_redaction(&mut normalized, &mut pending_space);
                index = skip_quoted(sql, index + 1, false);
            }
            '"' => {
                push_char(&mut normalized, &mut pending_space, ch);
                index += ch.len_utf8();
                while index < sql.len() {
                    let next = sql[index..]
                        .chars()
                        .next()
                        .expect("index is a char boundary");
                    if next == '"' {
                        if sql[index + 1..].starts_with('"') {
                            push_char(&mut normalized, &mut pending_space, '"');
                            push_char(&mut normalized, &mut pending_space, '"');
                            index += 2;
                        } else {
                            push_char(&mut normalized, &mut pending_space, '"');
                            index += 1;
                            break;
                        }
                    } else {
                        push_char(&mut normalized, &mut pending_space, next);
                        index += next.len_utf8();
                    }
                }
            }
            '$' => {
                if let Some(delimiter) = dollar_quote_delimiter(sql, index) {
                    push_redaction(&mut normalized, &mut pending_space);
                    index = skip_dollar_quoted(sql, index, delimiter);
                } else {
                    push_char(&mut normalized, &mut pending_space, ch);
                    index += ch.len_utf8();
                }
            }
            '-' if sql[index..].starts_with("--") => {
                index += 2;
                while index < sql.len() && !sql[index..].starts_with('\n') {
                    index += next_char_len(sql, index);
                }
                pending_space = true;
            }
            '/' if sql[index..].starts_with("/*") => {
                index = skip_block_comment(sql, index);
                pending_space = true;
            }
            ch if ch.is_whitespace() => {
                pending_space = true;
                index += ch.len_utf8();
            }
            ch => {
                push_char(&mut normalized, &mut pending_space, ch);
                index += ch.len_utf8();
            }
        }
    }
    normalized
}

fn push_redaction(normalized: &mut String, pending_space: &mut bool) {
    if *pending_space && !normalized.is_empty() {
        normalized.push(' ');
    }
    *pending_space = false;
    normalized.push('?');
}

fn push_char(normalized: &mut String, pending_space: &mut bool, ch: char) {
    if *pending_space && !normalized.is_empty() {
        normalized.push(' ');
    }
    *pending_space = false;
    normalized.push(ch);
}

/// Advances `cursor` over whitespace.
fn skip_whitespace(input: &str, cursor: &mut usize) {
    while let Some(ch) = input[*cursor..].chars().next() {
        if !ch.is_whitespace() {
            break;
        }
        *cursor += ch.len_utf8();
    }
}

/// Length of an escape-string prefix (`E` or `U&`) before its opening quote.
///
/// `sqlformat` separates the prefix from its quote and the `&` with spaces, so `e '...'` and
/// `U & '...'` must be recognized in addition to the raw `E'...'` and `U&'...'` forms. The prefix
/// only counts at a token boundary; `nameE'...'` is an identifier followed by a plain string
/// constant, not an escape string.
fn escape_literal_prefix_len(sql: &str, index: usize) -> Option<usize> {
    if preceded_by_identifier_char(sql, index) {
        return None;
    }
    let rest = &sql[index..];
    let first = rest.chars().next()?;
    let mut cursor = first.len_utf8();
    match first {
        'E' | 'e' => {}
        'U' | 'u' => {
            skip_whitespace(rest, &mut cursor);
            if !rest[cursor..].starts_with('&') {
                return None;
            }
            cursor += 1;
        }
        _ => return None,
    }
    skip_whitespace(rest, &mut cursor);
    rest[cursor..].starts_with('\'').then_some(cursor)
}

/// Returns the delimiter that opens a dollar-quoted literal at `index`, if one starts there.
///
/// `$$` and `$tag$` are literals; `$1` and a bare `$` are not. `sqlformat` separates the `$`
/// operator from its tag and closing `$` with spaces, so `$ $` and `$ tag $` must be recognized
/// alongside the raw forms. A tag follows unquoted-identifier rules and cannot contain `$`, so
/// the next `$` closes the tag.
fn dollar_quote_delimiter(sql: &str, index: usize) -> Option<&str> {
    if preceded_by_identifier_char(sql, index) {
        return None;
    }
    let rest = sql[index..].strip_prefix('$')?;
    let mut cursor = 0;
    skip_whitespace(rest, &mut cursor);
    if rest[cursor..].starts_with('$') {
        return Some(&sql[index..index + 1 + cursor + 1]);
    }
    let first = rest[cursor..].chars().next()?;
    if !(first.is_alphabetic() || first == '_') {
        return None;
    }
    cursor += first.len_utf8();
    while let Some(ch) = rest[cursor..].chars().next() {
        if ch.is_alphanumeric() || ch == '_' {
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }
    skip_whitespace(rest, &mut cursor);
    if rest[cursor..].starts_with('$') {
        Some(&sql[index..index + 1 + cursor + 1])
    } else {
        None
    }
}

/// Whether the character before `index` continues an unquoted identifier.
///
/// Both escape strings and dollar quotes must start at a token boundary; `foo$tag$` and
/// `nameE'...'` are identifiers followed by another token, not literal openings.
fn preceded_by_identifier_char(sql: &str, index: usize) -> bool {
    sql[..index]
        .chars()
        .next_back()
        .is_some_and(|previous| previous.is_alphanumeric() || previous == '_' || previous == '$')
}

/// Skips a quoted literal body that starts after its opening quote.
///
/// Doubled quotes always escape; backslash escapes are only active for `E'...'`/`U&'...'`.
/// An unterminated literal consumes the rest of the statement so its content is never previewed.
fn skip_quoted(sql: &str, mut index: usize, backslash_escapes: bool) -> usize {
    while index < sql.len() {
        match sql.as_bytes()[index] {
            b'\\' if backslash_escapes => {
                index += 1;
                if index < sql.len() {
                    index += next_char_len(sql, index);
                }
            }
            b'\'' => {
                if sql.as_bytes().get(index + 1) == Some(&b'\'') {
                    index += 2;
                } else {
                    return index + 1;
                }
            }
            _ => index += next_char_len(sql, index),
        }
    }
    sql.len()
}

fn skip_dollar_quoted(sql: &str, index: usize, delimiter: &str) -> usize {
    let body_start = index + delimiter.len();
    sql[body_start..]
        .find(delimiter)
        .map_or(sql.len(), |offset| body_start + offset + delimiter.len())
}

/// Skips a block comment; PostgreSQL block comments nest.
fn skip_block_comment(sql: &str, index: usize) -> usize {
    let mut index = index + 2;
    let mut depth = 1_usize;
    while index < sql.len() {
        if sql[index..].starts_with("/*") {
            depth += 1;
            index += 2;
        } else if sql[index..].starts_with("*/") {
            depth -= 1;
            index += 2;
            if depth == 0 {
                return index;
            }
        } else {
            index += next_char_len(sql, index);
        }
    }
    sql.len()
}

fn next_char_len(sql: &str, index: usize) -> usize {
    sql[index..].chars().next().map_or(1, char::len_utf8)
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
    match normalized.char_indices().nth(PREVIEW_LIMIT - 1) {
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
        assert!(fingerprint.preview.chars().count() <= 160);
    }

    #[test]
    fn ordinary_single_quoted_literals_remain_redacted() {
        let fingerprint =
            fingerprint_statement("SELECT 'plain secret', 'it''s doubled' FROM request_logs");

        assert_eq!(fingerprint.preview, "SELECT ?, ? FROM request_logs");
        assert!(!fingerprint.preview.contains("secret"));
    }

    #[test]
    fn dollar_quoted_literals_are_redacted() {
        let fingerprint = fingerprint_statement(
            "SELECT $$top secret$$, $body$it's \"secret\" with $inner$ tags$body$ \
             FROM request_logs WHERE token_id = $1",
        );

        assert_eq!(fingerprint.operation, "SELECT");
        assert_eq!(
            fingerprint.preview,
            "SELECT ?, ? FROM request_logs WHERE token_id = $1"
        );
        assert!(!fingerprint.preview.contains("secret"));
    }

    #[test]
    fn nested_tagged_dollar_quotes_do_not_end_the_outer_literal() {
        let fingerprint =
            fingerprint_statement("SELECT $outer$secret $$ still secret$outer$ AS value");

        assert_eq!(fingerprint.preview, "SELECT ? AS value");
        assert!(!fingerprint.preview.contains("secret"));
    }

    #[test]
    fn escape_string_literals_are_redacted() {
        let fingerprint = fingerprint_statement(
            r"SELECT E'it\'s a secret', E'back\\slash secret', 'plain secret' FROM request_logs",
        );

        assert_eq!(fingerprint.preview, "SELECT ?, ?, ? FROM request_logs");
        assert!(!fingerprint.preview.contains("secret"));
    }

    #[test]
    fn unicode_escape_string_literals_are_redacted() {
        let fingerprint =
            fingerprint_statement(r"SELECT U&'d\0061t\+000061 secret' FROM request_logs");

        assert_eq!(fingerprint.preview, "SELECT ? FROM request_logs");
        assert!(!fingerprint.preview.contains("secret"));
    }

    #[test]
    fn quoted_identifiers_with_apostrophes_do_not_open_literals() {
        let fingerprint = fingerprint_statement("SELECT \"it's\", 'secret' FROM request_logs");

        assert_eq!(fingerprint.preview, "SELECT \"it's\", ? FROM request_logs");
        assert!(!fingerprint.preview.contains("secret"));

        let first = fingerprint_statement("SELECT \"it's\", 'alpha' FROM request_logs");
        let second = fingerprint_statement("SELECT \"it's\", 'beta' FROM request_logs");
        assert_eq!(first.hash, second.hash);
    }

    #[test]
    fn sqlformat_reformatted_unicode_escape_strings_are_redacted() {
        let spaced =
            fingerprint_statement("SELECT u & 'd\\0061t\\+000061 secret' FROM request_logs");
        let raw = fingerprint_statement(r"SELECT U&'d\0061t\+000061 secret' FROM request_logs");

        assert_eq!(spaced.preview, "SELECT ? FROM request_logs");
        assert!(!spaced.preview.contains("secret"));
        assert_eq!(spaced.hash, raw.hash);
    }

    #[test]
    fn hash_is_stable_across_dollar_and_escape_literal_values() {
        let first = fingerprint_statement(
            "SELECT $$alpha$$, $tag$beta$tag$, E'gamma\\'s' FROM request_logs WHERE id = $1",
        );
        let second = fingerprint_statement(
            "SELECT $$delta$$, $tag$epsilon$tag$, E'zeta\\\\' FROM request_logs WHERE id = $1",
        );

        assert_eq!(first.hash, second.hash);
        assert_eq!(first.preview, second.preview);
    }

    #[test]
    fn preview_stays_single_line_and_bounded_with_literal_forms() {
        let columns = (0..40)
            .map(|index| format!("column_name_{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let fingerprint = fingerprint_statement(&format!(
            "SELECT $$secret\nvalue$$, E'secret\\nvalue', 'secret', {columns} FROM request_logs"
        ));

        assert!(fingerprint.preview.chars().count() <= 160);
        assert!(!fingerprint.preview.contains('\n'));
        assert!(fingerprint.preview.ends_with('…'));
        assert!(!fingerprint.preview.contains("secret"));
    }

    #[test]
    fn sqlformat_reformatted_dollar_quotes_are_redacted() {
        let fingerprint = fingerprint_statement(
            "SELECT $ $ top secret $ $, $ body $ it's \"secret\" with $ inner $ tags $ body $ \
             FROM request_logs WHERE token_id = $ 1",
        );

        assert_eq!(fingerprint.operation, "SELECT");
        assert_eq!(
            fingerprint.preview,
            "SELECT ?, ? FROM request_logs WHERE token_id = $ 1"
        );
        assert!(!fingerprint.preview.contains("secret"));
        assert!(!fingerprint.preview.contains("tags"));
    }

    #[test]
    fn sqlformat_reformatted_lowercase_escape_strings_are_redacted() {
        let fingerprint = fingerprint_statement(
            r"SELECT e 'it\'s a secret', E 'back\\slash secret' FROM request_logs",
        );

        assert_eq!(fingerprint.preview, "SELECT ?, ? FROM request_logs");
        assert!(!fingerprint.preview.contains("secret"));
    }

    #[test]
    fn sqlformat_reformatted_literal_values_do_not_change_the_fingerprint() {
        let first = fingerprint_statement("SELECT $ $ alpha secret $ $ FROM request_logs");
        let second = fingerprint_statement("SELECT $ $ beta secret $ $ FROM request_logs");

        assert_eq!(first.hash, second.hash);
        assert_eq!(first.preview, second.preview);
    }
}
