//! Column type mapping and strict value handling shared by `load` and `verify`.
//!
//! The mapping is affinity preserving (SPEC REQ-PG-006): SQLite INTEGER/INT/BOOLEAN become
//! `bigint`, REAL becomes `double precision`, TEXT becomes `text`, BLOB becomes `bytea` and
//! NUMERIC becomes `numeric`. Time columns keep integer epoch values. Anything that cannot be
//! represented exactly by the target column fails instead of being coerced silently.
//!
//! A `jsonb` target reads as TEXT, its only affinity-preserving SQLite class: the snapshot keeps
//! the document as text, and a COPY into `jsonb` parses that text back into the same document.
//! PostgreSQL never preserves the source spelling of a document, so `verify` compares `jsonb`
//! columns through [`canonical_json_text`] instead of by bytes.

use crate::decimal::Decimal;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnKind {
    Integer,
    Double,
    Text,
    Bytes,
    Numeric,
}

impl ColumnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Integer => "integer",
            Self::Double => "double",
            Self::Text => "text",
            Self::Bytes => "bytes",
            Self::Numeric => "numeric",
        }
    }

    pub fn pg_type_name(self) -> &'static str {
        match self {
            Self::Integer => "bigint",
            Self::Double => "double precision",
            Self::Text => "text",
            Self::Bytes => "bytea",
            Self::Numeric => "numeric",
        }
    }

    /// Maps a SQLite declared column type to the PG column kind it must land in.
    pub fn from_sqlite_declared(declared: &str) -> Result<Self, String> {
        let base = declared
            .trim()
            .split(|ch: char| ch == '(' || ch.is_whitespace())
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        match base.as_str() {
            "INTEGER" | "INT" | "BIGINT" | "SMALLINT" | "BOOLEAN" => Ok(Self::Integer),
            "REAL" | "DOUBLE" | "FLOAT" => Ok(Self::Double),
            "TEXT" | "VARCHAR" | "CHAR" | "CLOB" => Ok(Self::Text),
            "BLOB" => Ok(Self::Bytes),
            "NUMERIC" | "DECIMAL" => Ok(Self::Numeric),
            "" => Err(format!(
                "SQLite column has no declared type (declared {declared:?})"
            )),
            other => Err(format!(
                "SQLite declared type {other:?} has no affinity-preserving PostgreSQL mapping"
            )),
        }
    }

    /// Maps a `information_schema.columns.data_type` value to the kind this tool accepts.
    ///
    /// Only types that cannot silently narrow or pad a migrated value are accepted: `real`,
    /// `character varying(n)` and `character(n)` are rejected even though they are nominally
    /// numeric or textual, because copying into them rounds or truncates values.
    pub fn from_pg_data_type(data_type: &str) -> Result<Self, String> {
        match data_type {
            "bigint" | "integer" => Ok(Self::Integer),
            "double precision" => Ok(Self::Double),
            "text" => Ok(Self::Text),
            // `jsonb` takes TEXT affinity rather than a kind of its own: `load` matches the target
            // kind against the snapshot's TEXT kind, and only `verify` has to know that the two
            // sides spell the same document differently.
            "jsonb" => Ok(Self::Text),
            "bytea" => Ok(Self::Bytes),
            "numeric" => Ok(Self::Numeric),
            other => Err(format!(
                "PostgreSQL data type {other:?} has no affinity-preserving SQLite mapping"
            )),
        }
    }
}

/// A runtime value read from either database, keeping the storage class instead of coercing.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl SqlValue {
    pub fn runtime_kind(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Integer(_) => "integer",
            Self::Real(_) => "real",
            Self::Text(_) => "text",
            Self::Bytes(_) => "blob",
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Renders the value for diagnostics (primary key reporting and report details).
    pub fn render_debug(&self) -> String {
        match self {
            Self::Null => "NULL".to_string(),
            Self::Integer(value) => value.to_string(),
            Self::Real(value) => format_float(*value),
            Self::Text(value) => format!("{value:?}"),
            Self::Bytes(value) => {
                let mut rendered = String::with_capacity(3 + value.len() * 2);
                rendered.push_str("x'");
                for byte in value {
                    rendered.push_str(&format!("{byte:02x}"));
                }
                rendered.push('\'');
                rendered
            }
        }
    }
}

/// Renders a COPY text field for `value`, failing when the storage class contradicts `kind`.
pub fn copy_field(kind: ColumnKind, value: &SqlValue) -> Result<String, String> {
    match (kind, value) {
        (_, SqlValue::Null) => Ok("\\N".to_string()),
        (ColumnKind::Integer, SqlValue::Integer(raw)) => Ok(raw.to_string()),
        (ColumnKind::Double, SqlValue::Real(raw)) => Ok(format_float(*raw)),
        (ColumnKind::Double, SqlValue::Integer(raw)) => {
            // An integer is exact in a double column only while it fits the 53-bit mantissa.
            if raw.unsigned_abs() <= (1u64 << 53) {
                Ok(raw.to_string())
            } else {
                Err(format!(
                    "integer {raw} cannot be represented exactly as double precision"
                ))
            }
        }
        (ColumnKind::Text, SqlValue::Text(raw)) => escape_copy_text(raw),
        (ColumnKind::Bytes, SqlValue::Bytes(raw)) => Ok(render_bytea(raw)),
        (ColumnKind::Numeric, SqlValue::Integer(raw)) => Ok(raw.to_string()),
        (ColumnKind::Numeric, SqlValue::Real(raw)) => Decimal::from_f64(*raw).map(|v| v.render()),
        (ColumnKind::Numeric, SqlValue::Text(raw)) => {
            Decimal::parse(raw).map(|value| value.render())
        }
        (kind, value) => Err(format!(
            "target column maps to {} but the SQLite value is {}",
            kind.pg_type_name(),
            value.runtime_kind()
        )),
    }
}

/// Renders a finite or infinite f64 the way PostgreSQL accepts it.
pub fn format_float(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_string()
    } else if value == f64::INFINITY {
        "Infinity".to_string()
    } else if value == f64::NEG_INFINITY {
        "-Infinity".to_string()
    } else {
        format!("{value:?}")
    }
}

/// Renders JSON text in the one form both sides of a `jsonb` comparison can produce.
///
/// PostgreSQL does not store the source spelling of a document: `jsonb::text` re-renders it with
/// `", "` and `": "` separators, keys ordered by length then bytes, and numbers in their numeric
/// form. The snapshot still holds the original text, so comparing the two as bytes reports a
/// difference that is not a data difference. Parsing and re-serialising both sides compares the
/// documents instead of their spelling; duplicate keys collapse to the last value, as `jsonb`
/// already does on input.
///
/// Numbers are compared through their `serde_json` rendering, so a document whose only difference
/// is a number spelling `serde_json` normalises (`1e2` against `100`) still matches, while a
/// genuinely different value does not.
pub fn canonical_json_text(text: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|err| {
        format!("value is not valid JSON, so it cannot be compared as jsonb: {err}")
    })?;
    serde_json::to_string(&value).map_err(|err| format!("re-serialise a JSON value: {err}"))
}

fn escape_copy_text(value: &str) -> Result<String, String> {
    if value.contains('\0') {
        return Err("text value contains NUL, which PostgreSQL text cannot store".to_string());
    }
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{0008}' => escaped.push_str("\\b"),
            '\u{000c}' => escaped.push_str("\\f"),
            '\u{000b}' => escaped.push_str("\\v"),
            other => escaped.push(other),
        }
    }
    Ok(escaped)
}

/// COPY text format for `bytea` is the hex input form with the leading backslash escaped.
fn render_bytea(value: &[u8]) -> String {
    let mut rendered = String::with_capacity(4 + value.len() * 2);
    rendered.push_str("\\\\x");
    for byte in value {
        rendered.push_str(&format!("{byte:02x}"));
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::{ColumnKind, SqlValue, canonical_json_text, copy_field};

    #[test]
    fn maps_declared_sqlite_types() {
        let cases = [
            ("INTEGER", ColumnKind::Integer),
            ("INT", ColumnKind::Integer),
            ("BOOLEAN", ColumnKind::Integer),
            ("REAL", ColumnKind::Double),
            ("DOUBLE", ColumnKind::Double),
            ("TEXT", ColumnKind::Text),
            ("VARCHAR(32)", ColumnKind::Text),
            ("BLOB", ColumnKind::Bytes),
            ("NUMERIC", ColumnKind::Numeric),
            ("DECIMAL(10,2)", ColumnKind::Numeric),
        ];
        for (declared, expected) in cases {
            assert_eq!(
                ColumnKind::from_sqlite_declared(declared).unwrap(),
                expected,
                "{declared}"
            );
        }
        assert!(ColumnKind::from_sqlite_declared("DATETIME").is_err());
        assert!(ColumnKind::from_sqlite_declared("").is_err());
    }

    #[test]
    fn maps_postgres_data_types() {
        assert_eq!(
            ColumnKind::from_pg_data_type("bigint").unwrap(),
            ColumnKind::Integer
        );
        assert_eq!(
            ColumnKind::from_pg_data_type("double precision").unwrap(),
            ColumnKind::Double
        );
        assert_eq!(
            ColumnKind::from_pg_data_type("bytea").unwrap(),
            ColumnKind::Bytes
        );
        assert_eq!(
            ColumnKind::from_pg_data_type("jsonb").unwrap(),
            ColumnKind::Text,
            "jsonb keeps TEXT affinity: the snapshot stores the document as text"
        );
        assert!(ColumnKind::from_pg_data_type("real").is_err());
        assert!(ColumnKind::from_pg_data_type("character varying").is_err());
        assert!(ColumnKind::from_pg_data_type("character").is_err());
    }

    #[test]
    fn rejects_values_that_would_be_coerced() {
        let text = SqlValue::Text("42".to_string());
        assert!(copy_field(ColumnKind::Integer, &text).is_err());
        let real = SqlValue::Real(1.5);
        assert!(copy_field(ColumnKind::Integer, &real).is_err());
        let bytes = SqlValue::Bytes(vec![1, 2]);
        assert!(copy_field(ColumnKind::Text, &bytes).is_err());
        let too_large = SqlValue::Integer(9_007_199_254_740_993);
        assert!(copy_field(ColumnKind::Double, &too_large).is_err());
    }

    #[test]
    fn canonical_json_text_ignores_spelling() {
        // PostgreSQL re-renders what it stores, so the same document reaches verify spelled
        // differently on the two sides; both go through this form before they are compared.
        let snapshot = r#"{"b" : 1,   "a": [2, 3], "c": {"z": null, "y": true}}"#;
        let target = r#"{"a": [2, 3], "b": 1, "c": {"y": true, "z": null}}"#;
        assert_eq!(
            canonical_json_text(snapshot).unwrap(),
            canonical_json_text(target).unwrap()
        );
        assert_ne!(
            canonical_json_text(snapshot).unwrap(),
            canonical_json_text(r#"{"a": [2, 4], "b": 1, "c": {"y": true, "z": null}}"#).unwrap()
        );
        let error = canonical_json_text("not json").unwrap_err();
        assert!(error.contains("not valid JSON"), "{error}");
    }

    #[test]
    fn renders_copy_fields() {
        assert_eq!(
            copy_field(ColumnKind::Integer, &SqlValue::Null).unwrap(),
            "\\N"
        );
        assert_eq!(
            copy_field(ColumnKind::Text, &SqlValue::Text("a\tb\\c".to_string())).unwrap(),
            "a\\tb\\\\c"
        );
        assert_eq!(
            copy_field(ColumnKind::Bytes, &SqlValue::Bytes(vec![0x00, 0xff])).unwrap(),
            "\\\\x00ff"
        );
        assert_eq!(
            copy_field(ColumnKind::Double, &SqlValue::Real(1.5)).unwrap(),
            "1.5"
        );
        assert_eq!(
            copy_field(ColumnKind::Double, &SqlValue::Real(f64::INFINITY)).unwrap(),
            "Infinity"
        );
    }
}
