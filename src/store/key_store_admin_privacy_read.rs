// The privacy-status endpoint is an administrative diagnostic. Its response is assembled by
// `upstream_privacy_status_pg` in `key_store_admin_privacy_read_pg.rs` from one repeatable-read
// PostgreSQL session, so a busy pool cannot mix generations.
//
// This module keeps the meta accessor that reader shares. The SQLite snapshot reader it used to
// hold, its cooperative run-budget calls, and the alert-projection status query it duplicated are
// gone: the ported reader runs the same statements on PostgreSQL and reuses
// `alert_projection_status_pg`.

fn admin_privacy_meta_i64(values: &StdHashMap<String, String>, key: &str) -> Option<i64> {
    values.get(key).and_then(|value| value.parse().ok())
}
