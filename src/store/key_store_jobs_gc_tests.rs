

    #[test]
    fn retention_status_set_excludes_live_queue() {
        for status in SCHEDULED_JOB_RETENTION_TERMINAL_STATUSES {
            assert!(
                !matches!(status, "queued" | "running"),
                "{status} must stay outside the retention set"
            );
        }
        assert_eq!(SCHEDULED_JOB_RETENTION_TERMINAL_STATUSES.len(), 5);
    }

    #[test]
    fn retention_batch_predicate_requires_terminal_status_and_finished_at() {
        assert!(SCHEDULED_JOB_DELETE_BATCH_SQL.contains("finished_at IS NOT NULL"));
        assert!(SCHEDULED_JOB_DELETE_BATCH_SQL.contains("status = $1"));
        assert!(SCHEDULED_JOB_DELETE_BATCH_SQL.contains("LIMIT $3"));
        assert!(!SCHEDULED_JOB_DELETE_BATCH_SQL.contains("'queued'"));
    }
