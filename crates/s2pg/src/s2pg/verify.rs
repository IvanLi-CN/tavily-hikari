//! `verify`: three checks per table against the loaded PostgreSQL target.
//!
//! 1. row count
//! 2. primary key set (ordered, hashed in chunks)
//! 3. column aggregates: exact integer sums/extremes, relative-tolerance double sums/extremes,
//!    text lengths plus an order-independent value digest, bytea byte lengths, exact numerics
//!
//! `jsonb` columns keep TEXT affinity (see `types`), but PostgreSQL re-renders a document instead
//! of storing its source spelling, so both sides are reduced with `canonical_json_text` before the
//! text aggregate hashes them. Comparing rendered bytes would report spelling as a data difference.
//!
//! A single repeatable-read snapshot holds the PostgreSQL view stable for the whole run. Any
//! mismatch makes the command exit non-zero; the JSON report keeps the evidence.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use futures_util::TryStreamExt;
use sqlx::{Connection, PgConnection, Row, SqliteConnection};

use crate::aggregate::AggregateState;
use crate::catalog::{self, Catalog, TargetTable};
use crate::cli::VerifyArgs;
use crate::error::{Error, Result, postgres_error, sqlite_error};
use crate::hash::{ChunkedDigest, encode_primary_key_value, sha256_file};
use crate::report::{
    ColumnReport, Failure, PrimaryKeyReport, RowReport, TableReport, VerificationReport,
};
use crate::sqlite::{self, SqliteTable, quote_ident};
use crate::types::{ColumnKind, SqlValue};

struct TableScan {
    rows: u64,
    pk_digest: String,
    columns: BTreeMap<String, AggregateState>,
}

pub async fn run(args: &VerifyArgs) -> Result<VerificationReport> {
    let snapshot_path = canonical_snapshot(&args.snapshot)?;
    let (_, snapshot_id) = sha256_file(&snapshot_path)?;
    let mut sqlite = sqlite::open_read_only(&snapshot_path).await?;
    let mut tables = Vec::new();
    for name in sqlite::list_tables(&mut sqlite, "main").await? {
        tables.push(sqlite::read_table(&mut sqlite, "main", &name).await?);
    }

    let mut pg = PgConnection::connect(&args.database_url)
        .await
        .map_err(|err| Error::msg(format!("connect to PostgreSQL: {err}")))?;
    sqlx::query("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut pg)
        .await
        .map_err(|err| postgres_error("begin verification snapshot", err))?;
    let outcome = verify_all(&mut pg, &mut sqlite, &tables, snapshot_id, snapshot_path).await;
    let _ = sqlx::query("COMMIT").execute(&mut pg).await;
    let report = outcome?;
    report.write(&args.report)?;
    Ok(report)
}

async fn verify_all(
    pg: &mut PgConnection,
    sqlite: &mut SqliteConnection,
    tables: &[SqliteTable],
    snapshot_id: String,
    snapshot_path: PathBuf,
) -> Result<VerificationReport> {
    let catalog = catalog::load_catalog(pg).await?;
    let mut report =
        VerificationReport::new(snapshot_id, snapshot_path.to_string_lossy().to_string());
    for table in tables {
        let table_report = verify_table(pg, sqlite, table, &catalog, &mut report.failures).await?;
        report.tables.push(table_report);
    }
    report.finalize();
    Ok(report)
}

async fn verify_table(
    pg: &mut PgConnection,
    sqlite: &mut SqliteConnection,
    table: &SqliteTable,
    catalog: &Catalog,
    failures: &mut Vec<Failure>,
) -> Result<TableReport> {
    let sqlite_rows = sqlite::count_rows(sqlite, "main", &table.name).await?;
    let pk_columns: Vec<String> = table
        .primary_key()
        .iter()
        .map(|column| column.name.clone())
        .collect();

    let Some(target) = catalog.table(&table.name) else {
        failures.push(Failure {
            schema: "?".to_string(),
            table: table.name.clone(),
            check: "table".to_string(),
            column: None,
            detail: "table exists in the snapshot but not in core/observability".to_string(),
        });
        return Ok(TableReport {
            schema: "?".to_string(),
            table: table.name.clone(),
            rows: RowReport {
                sqlite: sqlite_rows,
                postgres: 0,
                ok: false,
            },
            primary_key: PrimaryKeyReport {
                columns: pk_columns,
                sqlite: String::new(),
                postgres: String::new(),
                ok: false,
            },
            columns: Vec::new(),
            ok: false,
        });
    };

    let postgres_rows = pg_count(pg, target).await?;
    let mut table_report = TableReport {
        schema: target.schema.clone(),
        table: target.name.clone(),
        rows: RowReport {
            sqlite: sqlite_rows,
            postgres: postgres_rows,
            ok: sqlite_rows == postgres_rows,
        },
        primary_key: PrimaryKeyReport {
            columns: pk_columns.clone(),
            sqlite: String::new(),
            postgres: String::new(),
            ok: true,
        },
        columns: Vec::new(),
        ok: true,
    };
    if !table_report.rows.ok {
        failures.push(Failure {
            schema: target.schema.clone(),
            table: target.name.clone(),
            check: "rows".to_string(),
            column: None,
            detail: format!("sqlite={sqlite_rows} postgres={postgres_rows}"),
        });
    }

    if let Err(detail) = check_column_sets(table, target) {
        failures.push(Failure {
            schema: target.schema.clone(),
            table: target.name.clone(),
            check: "column".to_string(),
            column: None,
            detail: detail.clone(),
        });
        table_report.ok = false;
        table_report.primary_key.ok = false;
        table_report.primary_key.sqlite = format!("unavailable: {detail}");
        return Ok(table_report);
    }

    let sqlite_pk = pk_columns.clone();
    let target_pk = target.primary_key.clone();
    if sqlite_pk != target_pk {
        table_report.primary_key.ok = false;
        failures.push(Failure {
            schema: target.schema.clone(),
            table: target.name.clone(),
            check: "primaryKey".to_string(),
            column: None,
            detail: format!("sqlite pk={sqlite_pk:?} postgres pk={target_pk:?}"),
        });
    }
    if sqlite_pk.is_empty() {
        table_report.primary_key.ok = false;
        failures.push(Failure {
            schema: target.schema.clone(),
            table: target.name.clone(),
            check: "primaryKey".to_string(),
            column: None,
            detail: "snapshot table has no primary key".to_string(),
        });
    }

    let sqlite_scan = match scan_sqlite(sqlite, table, target).await {
        Ok(scan) => scan,
        Err(err) => {
            failures.push(Failure {
                schema: target.schema.clone(),
                table: target.name.clone(),
                check: "column".to_string(),
                column: None,
                detail: err.to_string(),
            });
            table_report.ok = false;
            return Ok(table_report);
        }
    };
    let postgres_scan = match scan_postgres(pg, target).await {
        Ok(scan) => scan,
        Err(err) => {
            failures.push(Failure {
                schema: target.schema.clone(),
                table: target.name.clone(),
                check: "column".to_string(),
                column: None,
                detail: err.to_string(),
            });
            table_report.ok = false;
            return Ok(table_report);
        }
    };

    if table_report.rows.ok
        && (sqlite_scan.rows != table_report.rows.sqlite
            || postgres_scan.rows != table_report.rows.postgres)
    {
        table_report.rows.ok = false;
        failures.push(Failure {
            schema: target.schema.clone(),
            table: target.name.clone(),
            check: "rows".to_string(),
            column: None,
            detail: format!(
                "scan counts sqlite={} postgres={} differ from count(*) sqlite={} postgres={}",
                sqlite_scan.rows,
                postgres_scan.rows,
                table_report.rows.sqlite,
                table_report.rows.postgres
            ),
        });
    }

    table_report.primary_key.sqlite = sqlite_scan.pk_digest.clone();
    table_report.primary_key.postgres = postgres_scan.pk_digest.clone();
    if table_report.primary_key.ok && sqlite_scan.pk_digest != postgres_scan.pk_digest {
        table_report.primary_key.ok = false;
        failures.push(Failure {
            schema: target.schema.clone(),
            table: target.name.clone(),
            check: "primaryKey".to_string(),
            column: None,
            detail: format!(
                "digest sqlite={} postgres={}",
                sqlite_scan.pk_digest, postgres_scan.pk_digest
            ),
        });
    }

    for column in &table.columns {
        let kind = column.kind;
        let left = sqlite_scan.columns.get(&column.name).ok_or_else(|| {
            Error::msg(format!(
                "internal: missing sqlite aggregate {}",
                column.name
            ))
        })?;
        let right = postgres_scan.columns.get(&column.name).ok_or_else(|| {
            Error::msg(format!(
                "internal: missing postgres aggregate {}",
                column.name
            ))
        })?;
        let comparison = left.compare(right);
        if !comparison.ok {
            failures.push(Failure {
                schema: target.schema.clone(),
                table: target.name.clone(),
                check: "column".to_string(),
                column: Some(column.name.clone()),
                detail: comparison
                    .detail
                    .clone()
                    .unwrap_or_else(|| format!("{} aggregate mismatch", kind.as_str())),
            });
        }
        table_report.columns.push(ColumnReport {
            column: column.name.clone(),
            kind,
            ok: comparison.ok,
            detail: comparison.detail,
            tolerance: comparison.tolerance,
            sqlite: left.view(),
            postgres: right.view(),
        });
    }

    table_report.ok = table_report.rows.ok
        && table_report.primary_key.ok
        && table_report.columns.iter().all(|column| column.ok);
    Ok(table_report)
}

fn check_column_sets(table: &SqliteTable, target: &TargetTable) -> std::result::Result<(), String> {
    // Column order is not part of the contract: `load` matches columns by name, and the PG
    // baseline groups related columns differently from the historical SQLite column order.
    // Comparing ordered names reported 18 false failures on the first production-scale drill.
    let mut sqlite_names: Vec<&str> = table.column_names();
    let mut target_names: Vec<&str> = target
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect();
    sqlite_names.sort_unstable();
    target_names.sort_unstable();
    if sqlite_names != target_names {
        return Err(format!(
            "column set differs: sqlite={sqlite_names:?} postgres={target_names:?}"
        ));
    }
    for column in &table.columns {
        if let Some(target_column) = target.column(&column.name)
            && target_column.kind != column.kind
        {
            return Err(format!(
                "column {}: SQLite {} maps to {} but the target column is {}",
                column.name,
                column.declared_type,
                column.kind.pg_type_name(),
                target_column.kind.pg_type_name()
            ));
        }
    }
    Ok(())
}

async fn pg_count(pg: &mut PgConnection, target: &TargetTable) -> Result<u64> {
    let sql = format!("SELECT count(*) FROM {}", target.qualified());
    let count: i64 = sqlx::query_scalar(&sql)
        .fetch_one(&mut *pg)
        .await
        .map_err(|err| postgres_error(format!("count rows of {}", target.name), err))?;
    Ok(count.max(0) as u64)
}

async fn scan_sqlite(
    sqlite: &mut SqliteConnection,
    table: &SqliteTable,
    target: &TargetTable,
) -> Result<TableScan> {
    let index_by_name: BTreeMap<String, usize> = table
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| (column.name.clone(), index))
        .collect();
    let pk_indexes: Vec<usize> = table
        .primary_key()
        .iter()
        .filter_map(|column| index_by_name.get(&column.name).copied())
        .collect();
    let mut states: BTreeMap<String, AggregateState> = table
        .columns
        .iter()
        .map(|column| (column.name.clone(), AggregateState::new(column.kind)))
        .collect();

    let select = sqlite::select_sql("main", table, true);
    let mut reader = sqlx::query(&select).fetch(&mut *sqlite);
    let mut digest = ChunkedDigest::new();
    let mut rows = 0u64;
    while let Some(row) = reader
        .try_next()
        .await
        .map_err(|err| sqlite_error(format!("stream rows of {}", table.name), err))?
    {
        rows += 1;
        let mut values = Vec::with_capacity(table.columns.len());
        for (index, column) in table.columns.iter().enumerate() {
            let value = sqlite::row_value(&row, index)?;
            values.push(match target.column(&column.name) {
                Some(target_column) if target_column.is_jsonb() => canonical_json_value(value)?,
                _ => value,
            });
        }
        let mut key = Vec::new();
        for index in &pk_indexes {
            key.extend(encode_primary_key_value(&values[*index]));
        }
        digest.push_row(&key);
        for (name, state) in states.iter_mut() {
            let index = index_by_name
                .get(name)
                .ok_or_else(|| Error::msg(format!("internal: unknown column {name}")))?;
            state.observe(name, &values[*index]).map_err(|detail| {
                Error::msg(format!("table {} column {name}: {detail}", table.name))
            })?;
        }
    }
    Ok(TableScan {
        rows,
        pk_digest: digest.finish(),
        columns: states,
    })
}

async fn scan_postgres(pg: &mut PgConnection, target: &TargetTable) -> Result<TableScan> {
    let index_by_name: BTreeMap<String, usize> = target
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| (column.name.clone(), index))
        .collect();
    let pk_indexes: Vec<usize> = target
        .primary_key
        .iter()
        .filter_map(|name| index_by_name.get(name).copied())
        .collect();
    let mut states: BTreeMap<String, AggregateState> = target
        .columns
        .iter()
        .map(|column| (column.name.clone(), AggregateState::new(column.kind)))
        .collect();

    let select_list = target
        .columns
        .iter()
        .map(|column| {
            // `numeric` and `jsonb` are read as text so both databases hand the aggregate the same
            // shape: numeric renders exactly, and jsonb goes through the canonical form below.
            if column.kind == ColumnKind::Numeric || column.is_jsonb() {
                format!("{}::text", quote_ident(&column.name))
            } else {
                quote_ident(&column.name)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let order_list = target
        .primary_key
        .iter()
        .map(|name| match target.column(name) {
            // `jsonb` supports no collation, so a key column is ordered through its text rendering.
            Some(column) if column.is_jsonb() => format!("{}::text", quote_ident(name)),
            Some(column) if column.kind == ColumnKind::Text => {
                format!("{} COLLATE \"C\"", quote_ident(name))
            }
            _ => quote_ident(name),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!("SELECT {select_list} FROM {}", target.qualified());
    if !order_list.is_empty() {
        sql.push_str(" ORDER BY ");
        sql.push_str(&order_list);
    }

    let mut digest = ChunkedDigest::new();
    let mut rows = 0u64;
    let mut stream = sqlx::query(&sql).fetch(&mut *pg);
    while let Some(row) = stream
        .try_next()
        .await
        .map_err(|err| postgres_error(format!("stream rows of {}", target.name), err))?
    {
        rows += 1;
        let mut values = Vec::with_capacity(target.columns.len());
        for (index, column) in target.columns.iter().enumerate() {
            let value = pg_value(&row, index)?;
            values.push(if column.is_jsonb() {
                canonical_json_value(value)?
            } else {
                value
            });
        }
        let mut key = Vec::new();
        for index in &pk_indexes {
            key.extend(encode_primary_key_value(&values[*index]));
        }
        digest.push_row(&key);
        for (name, state) in states.iter_mut() {
            let index = index_by_name
                .get(name)
                .ok_or_else(|| Error::msg(format!("internal: unknown column {name}")))?;
            state.observe(name, &values[*index]).map_err(|detail| {
                Error::msg(format!("table {} column {name}: {detail}", target.name))
            })?;
        }
    }
    Ok(TableScan {
        rows,
        pk_digest: digest.finish(),
        columns: states,
    })
}

/// Reduces a `jsonb` column value to the form both databases can produce.
fn canonical_json_value(value: SqlValue) -> Result<SqlValue> {
    match value {
        SqlValue::Text(text) => crate::types::canonical_json_text(&text)
            .map(SqlValue::Text)
            .map_err(|detail| Error::msg(format!("compare a jsonb value: {detail}"))),
        other => Ok(other),
    }
}

fn pg_value(row: &sqlx::postgres::PgRow, index: usize) -> Result<SqlValue> {
    use sqlx::{TypeInfo, ValueRef};

    let raw = row
        .try_get_raw(index)
        .map_err(|err| postgres_error(format!("read column {index}"), err))?;
    if raw.is_null() {
        return Ok(SqlValue::Null);
    }
    match raw.type_info().name() {
        "INT8" | "INT4" | "INT2" => row
            .try_get::<i64, _>(index)
            .map(SqlValue::Integer)
            .map_err(|err| postgres_error(format!("decode integer column {index}"), err)),
        "FLOAT8" | "FLOAT4" => row
            .try_get::<f64, _>(index)
            .map(SqlValue::Real)
            .map_err(|err| postgres_error(format!("decode float column {index}"), err)),
        "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" => row
            .try_get::<String, _>(index)
            .map(SqlValue::Text)
            .map_err(|err| postgres_error(format!("decode text column {index}"), err)),
        "BYTEA" => row
            .try_get::<Vec<u8>, _>(index)
            .map(SqlValue::Bytes)
            .map_err(|err| postgres_error(format!("decode bytea column {index}"), err)),
        other => Err(Error::msg(format!(
            "PostgreSQL returned unsupported type {other} for column {index}"
        ))),
    }
}

fn canonical_snapshot(path: &Path) -> Result<PathBuf> {
    if !path.exists() {
        return Err(Error::msg(format!(
            "snapshot {} does not exist",
            path.display()
        )));
    }
    std::fs::canonicalize(path)
        .map_err(|err| Error::msg(format!("resolve {}: {err}", path.display())))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::str::FromStr;

    use sqlx::Connection;
    use sqlx::SqliteConnection;
    use sqlx::postgres::{PgConnectOptions, PgConnection};

    use super::check_column_sets;
    use crate::cli::{LoadArgs, VerifyArgs};
    use crate::report::Verdict;
    use crate::sqlite::{SqliteColumn, SqliteTable};
    use crate::types::ColumnKind;

    fn table() -> SqliteTable {
        SqliteTable {
            name: "api_keys".to_string(),
            columns: vec![SqliteColumn {
                name: "id".to_string(),
                declared_type: "TEXT".to_string(),
                kind: ColumnKind::Text,
                primary_key_ordinal: Some(1),
            }],
        }
    }

    fn target(kind: ColumnKind) -> crate::catalog::TargetTable {
        crate::catalog::TargetTable {
            schema: "core".to_string(),
            name: "api_keys".to_string(),
            columns: vec![crate::catalog::TargetColumn {
                name: "id".to_string(),
                kind,
                data_type: "text".to_string(),
                is_identity: false,
            }],
            primary_key: vec!["id".to_string()],
        }
    }

    #[test]
    fn column_set_checks_accept_matching_schema() {
        assert!(check_column_sets(&table(), &target(ColumnKind::Text)).is_ok());
    }

    #[test]
    fn column_set_checks_reject_kind_drift() {
        let error = check_column_sets(&table(), &target(ColumnKind::Integer)).unwrap_err();
        assert!(error.contains("maps to text but the target column is bigint"));
    }

    #[test]
    fn column_set_checks_reject_extra_column() {
        let mut sqlite = table();
        sqlite.columns.push(SqliteColumn {
            name: "name".to_string(),
            declared_type: "TEXT".to_string(),
            kind: ColumnKind::Text,
            primary_key_ordinal: None,
        });
        let error = check_column_sets(&sqlite, &target(ColumnKind::Text)).unwrap_err();
        assert!(error.contains("column set differs"));
    }

    #[test]
    fn column_set_checks_accept_reordered_columns() {
        let mut sqlite = table();
        sqlite.columns.push(SqliteColumn {
            name: "status".to_string(),
            declared_type: "TEXT".to_string(),
            kind: ColumnKind::Text,
            primary_key_ordinal: None,
        });
        let mut target = target(ColumnKind::Text);
        target.columns.push(crate::catalog::TargetColumn {
            name: "status".to_string(),
            kind: ColumnKind::Text,
            data_type: "text".to_string(),
            is_identity: false,
        });
        target.columns.reverse();
        assert!(check_column_sets(&sqlite, &target).is_ok());
    }

    /// A `jsonb` target column must load from the snapshot's TEXT column and verify against it,
    /// even though PostgreSQL never stores a document the way the snapshot spells it.
    ///
    /// Runs against `S2PG_TEST_PG_URL` (the crate's CI job sets it) in a scratch database this
    /// test creates and drops, because `load` only writes into an empty target.
    #[tokio::test]
    async fn jsonb_column_loads_and_verifies() {
        let Ok(base_url) = std::env::var("S2PG_TEST_PG_URL") else {
            eprintln!("skipped (S2PG_TEST_PG_URL unset)");
            return;
        };
        let base = PgConnectOptions::from_str(&base_url).expect("parse S2PG_TEST_PG_URL");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos();
        let database = format!("s2pg_jsonb_{}_{nanos}", std::process::id());
        let mut server = PgConnection::connect_with(&base)
            .await
            .expect("connect to the test server");
        sqlx::query(&format!(
            "CREATE DATABASE {}",
            crate::sqlite::quote_ident(&database)
        ))
        .execute(&mut server)
        .await
        .expect("create the scratch database");
        let target_url = database_url_with(&base_url, &database);

        let dir = tempfile::tempdir().expect("scratch directory");
        let snapshot = dir.path().join("snapshot.db");
        seed_jsonb_snapshot(&snapshot).await;

        let summary = crate::load::run(&LoadArgs {
            snapshot: snapshot.clone(),
            database_url: target_url.clone(),
            reset: false,
        })
        .await
        .expect("load the snapshot into the scratch database");
        assert_eq!(summary.tables, 1, "only the seeded table is loaded");
        assert_eq!(summary.rows, 3);

        // The migration is what makes this a jsonb column; a regression to text would leave the
        // rest of the test green while the production read path lost its parse-free column.
        let mut target = PgConnection::connect(&target_url)
            .await
            .expect("connect to the scratch database");
        let data_type: String = sqlx::query_scalar(
            "SELECT data_type FROM information_schema.columns \
             WHERE table_schema = 'observability' \
               AND table_name = 'dashboard_alert_projection_events' \
               AND column_name = 'payload_json'",
        )
        .fetch_one(&mut target)
        .await
        .expect("read the loaded column type");
        assert_eq!(data_type, "jsonb", "migration 0019 must provide jsonb");

        let report = crate::verify::run(&VerifyArgs {
            snapshot: snapshot.clone(),
            database_url: target_url.clone(),
            report: dir.path().join("verify.json"),
        })
        .await
        .expect("verify the loaded snapshot");
        assert_eq!(report.overall, Verdict::Ok, "{:?}", report.failures);

        // The comparison must not be vacuous: PostgreSQL re-rendering a document is not a
        // difference, but a changed document is.
        sqlx::query(
            "UPDATE observability.dashboard_alert_projection_events \
                SET payload_json = '{\"b\": 2, \"a\": \"x\"}'::jsonb WHERE source_id = 'jsonb-1'",
        )
        .execute(&mut target)
        .await
        .expect("mutate one loaded document");
        let mutated = crate::verify::run(&VerifyArgs {
            snapshot,
            database_url: target_url,
            report: dir.path().join("verify-mutated.json"),
        })
        .await
        .expect("verify the mutated target");
        assert_eq!(
            mutated.overall,
            Verdict::Mismatch,
            "a changed document must fail verification"
        );
        assert!(
            mutated
                .failures
                .iter()
                .any(|failure| failure.column.as_deref() == Some("payload_json")),
            "{:?}",
            mutated.failures
        );

        target.close().await.ok();
        sqlx::query(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            crate::sqlite::quote_ident(&database)
        ))
        .execute(&mut server)
        .await
        .expect("drop the scratch database");
    }

    /// The snapshot keeps the payload as text, spelled the way the application wrote it: no sorted
    /// keys, no `", "` separators. Loading it into jsonb re-renders all of that.
    async fn seed_jsonb_snapshot(path: &Path) {
        use sqlx::sqlite::SqliteConnectOptions;

        let mut snapshot = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .expect("create the snapshot database");
        sqlx::query(
            "CREATE TABLE dashboard_alert_projection_events (
                 source_kind TEXT NOT NULL,
                 source_id TEXT NOT NULL,
                 occurred_at INTEGER NOT NULL,
                 row_sort_id TEXT NOT NULL,
                 payload_json TEXT NOT NULL,
                 projected_at INTEGER NOT NULL,
                 projection_revision INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY(source_kind, source_id)
             )",
        )
        .execute(&mut snapshot)
        .await
        .expect("create the snapshot table");
        for (source_id, payload) in [
            ("jsonb-1", r#"{"b": 1, "a": "x"}"#),
            (
                "jsonb-2",
                r#"{"list":[1,2,{"deep":null}],"unicode":"héllo ✓"}"#,
            ),
            ("jsonb-3", r#"{"nested": {"z": 1, "a": 2}}"#),
        ] {
            sqlx::query(
                "INSERT INTO dashboard_alert_projection_events \
                 (source_kind, source_id, occurred_at, row_sort_id, payload_json, projected_at, \
                  projection_revision) \
                 VALUES ('auth_token_log', ?, 1797000000, ?, ?, 1797000005, 1)",
            )
            .bind(source_id)
            .bind(format!("auth_token_log:{source_id}"))
            .bind(payload)
            .execute(&mut snapshot)
            .await
            .expect("seed a snapshot row");
        }
        snapshot.close().await.ok();
    }

    /// Replaces the database segment of a connection URL, keeping credentials and query options.
    fn database_url_with(url: &str, database: &str) -> String {
        let (head, query) = match url.find('?') {
            Some(index) => (&url[..index], &url[index..]),
            None => (url, ""),
        };
        let base = match head.rfind('/') {
            Some(index) => &head[..index],
            None => head,
        };
        format!("{base}/{database}{query}")
    }
}
