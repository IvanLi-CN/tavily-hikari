//! Transient-failure classification for PostgreSQL writes.
//!
//! PostgreSQL reports contention through SQLSTATE codes rather than the SQLite
//! `SQLITE_BUSY` / "database is locked" vocabulary. Only the two codes that mean
//! "the whole transaction was rolled back, run it again" are retryable here:
//!
//! | SQLSTATE | Name                    | Why it is retryable                           |
//! | -------- | ----------------------- | --------------------------------------------- |
//! | `40001`  | `serialization_failure` | the backend aborted on a serialization race    |
//! | `40P01`  | `deadlock_detected`     | the backend picked this transaction as victim  |
//!
//! Everything else is a real error: `unique_violation` (`23505`) or a constraint
//! failure fails identically on retry, so retrying only multiplies load.

use crate::models::ProxyError;

/// `serialization_failure`: the transaction must be retried as a whole.
pub(crate) const SERIALIZATION_FAILURE: &str = "40001";
/// `deadlock_detected`: the server aborted this transaction to break a cycle.
pub(crate) const DEADLOCK_DETECTED: &str = "40P01";

/// Whether `err` is a transient PostgreSQL write failure that a retry can clear.
///
/// `PoolTimedOut` is included because a saturated pool is a contention signal, not a
/// permanent fault; the caller's retry budget still bounds the total wait.
pub(crate) fn is_transient_pg_write_error(err: &ProxyError) -> bool {
    if matches!(err, ProxyError::Database(sqlx::Error::PoolTimedOut)) {
        return true;
    }
    let ProxyError::Database(sqlx::Error::Database(db_err)) = err else {
        return false;
    };
    matches!(
        db_err.code().as_deref(),
        Some(SERIALIZATION_FAILURE) | Some(DEADLOCK_DETECTED)
    )
}
