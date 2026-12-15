use super::*;

#[test]
fn retention_job_type_is_a_bounded_maintenance_job() {
    assert_eq!(SCHEDULED_JOB_RETENTION_JOB_TYPE, "scheduled_jobs_retention");
    assert!(scheduled_job_uses_db_execution_gate(
        SCHEDULED_JOB_RETENTION_JOB_TYPE
    ));
    assert!(!scheduled_job_uses_remote_io(
        SCHEDULED_JOB_RETENTION_JOB_TYPE
    ));
}

#[test]
fn retention_options_bound_each_pass() {
    let options = ScheduledJobRetentionOptions::default();
    assert!(options.batch_size > 0);
    assert!(options.max_batches > 0);
    assert!(options.max_runtime_secs > 0);
    // One pass must stay well inside the enqueue interval so a backlog drains over hours,
    // not in a single long-lived transaction.
    assert!(
        options.max_runtime_secs < SCHEDULED_JOB_RETENTION_INTERVAL_SECS,
        "a pass must finish before the next scheduler tick"
    );
}

#[test]
fn retention_report_message_carries_progress_fields() {
    let message = format_scheduled_job_retention_report(&ScheduledJobRetentionReport {
        retention_days: 30,
        threshold: 1_700_000_000,
        batch_size: 500,
        max_batches: 10,
        deleted_rows: 4_500,
        batches: 9,
        completed: true,
        elapsed_ms: 1_200,
    });
    assert!(message.contains("deleted_rows=4500"));
    assert!(message.contains("batches=9"));
    assert!(message.contains("completed=true"));
    assert!(message.contains("retention_days=30"));
}
