// Dashboard consumes only recent alerts, while administrator Events and Groups
// wait for the same sidecar to finish its full durable history. Keep every
// write well below the foreground writer budget; catch-up remains durable via
// the source fence and cursor rather than a large transaction.
const ALERT_PROJECTION_BATCH_ROWS: i64 = 25;
const ALERT_PROJECTION_STALE_SECS: i64 = 90;
const ALERT_PROJECTION_SUMMARY_REFRESH_SECS: i64 = 60;
const ALERT_PROJECTION_DASHBOARD_WINDOW_HOURS: i64 = 24;
// Match the repository's minimum request-log retention window. Alerts are a
// derived operator view and must not outlive the source horizon.
const ALERT_PROJECTION_RETENTION_DAYS: i64 = 32;
const ALERT_PROJECTION_RETENTION_SECS: i64 = ALERT_PROJECTION_RETENTION_DAYS * 24 * 60 * 60;
const ALERT_PROJECTION_SOURCES: [&str; 3] = [
    ALERT_SOURCE_AUTH_TOKEN_LOG,
    ALERT_SOURCE_API_KEY_MAINTENANCE_RECORD,
    ALERT_SOURCE_SCHEDULED_JOB,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlertProjectionStatus {
    pub(crate) coverage: String,
    pub(crate) recent_coverage: String,
    pub(crate) observed_at: Option<i64>,
    pub(crate) stale_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlertProjectionLane {
    RecentTail,
    History,
}

#[derive(Debug, Clone)]
struct AlertProjectionSourceState {
    source_kind: String,
    cursor_occurred_at: i64,
    cursor_row_sort_id: String,
    fence_occurred_at: Option<i64>,
    fence_row_sort_id: Option<String>,
    generation: i64,
    phase: String,
    lane: AlertProjectionLane,
}

#[derive(Debug, Clone)]
struct AlertProjectionSourceKey {
    source_id: String,
    occurred_at: i64,
    row_sort_id: String,
}

#[derive(Debug, Clone, Copy)]
enum AlertProjectionCandidateRange {
    CursorSecond,
    Middle,
    FenceSecond,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlertProjectionSliceOutcome {
    Advanced {
        rows: i64,
        complete: bool,
        dashboard_dirty: bool,
    },
    Idle,
    Deferred { reason: SqliteAdmissionDeferReason },
}

impl KeyStore {
    fn alert_projection_retention_since(&self) -> i64 {
        self.backend_time
            .now_ts()
            .saturating_sub(ALERT_PROJECTION_RETENTION_SECS)
    }

    pub(crate) fn try_admit_alert_projection(
        &self,
    ) -> Result<SqliteMaintenanceBulkPermit, SqliteAdmissionDeferReason> {
        self.sqlite_runtime_or_defer()?
            .try_admit_maintenance_bulk(SqliteOperation::AlertProjection)
    }

    async fn alert_projection_source_state(
        &self,
        lane: AlertProjectionLane,
    ) -> Result<Option<AlertProjectionSourceState>, ProxyError> {
        // SQLite branch removed; always use PostgreSQL implementation.
        return self.alert_projection_source_state_pg(lane).await;
    }

    async fn alert_projection_source_state_for_kind(
        &self,
        lane: AlertProjectionLane,
        source_kind: &str,
    ) -> Result<Option<AlertProjectionSourceState>, ProxyError> {
        // SQLite branch removed; always use PostgreSQL implementation.
        return self
            .alert_projection_source_state_for_kind_pg(lane, source_kind)
            .await;
    }

    async fn alert_projection_source_fence(
        &self,
        source_kind: &str,
    ) -> Result<Option<(i64, String)>, ProxyError> {
        // SQLite branch removed; always use PostgreSQL implementation.
        return self.alert_projection_source_fence_pg(source_kind).await;
    }

    fn alert_projection_source_cursor_id(source_kind: &str, row_sort_id: &str) -> String {
        match source_kind {
            ALERT_SOURCE_AUTH_TOKEN_LOG => row_sort_id
                .strip_prefix("atl:")
                .unwrap_or_default()
                .trim_start_matches('0')
                .to_string(),
            ALERT_SOURCE_API_KEY_MAINTENANCE_RECORD => row_sort_id
                .strip_prefix("maint:")
                .unwrap_or_default()
                .to_string(),
            ALERT_SOURCE_SCHEDULED_JOB => row_sort_id
                .strip_prefix("job:")
                .unwrap_or_default()
                .trim_start_matches('0')
                .to_string(),
            _ => String::new(),
        }
    }

    async fn alert_projection_source_keys(
        &self,
        source_kind: &str,
        cursor: (i64, &str),
        fence: (i64, &str),
    ) -> Result<Vec<AlertProjectionSourceKey>, ProxyError> {
        // SQLite branch removed; always use PostgreSQL implementation.
        return self
            .alert_projection_source_keys_pg(source_kind, cursor, fence)
            .await;
    }

    async fn alert_projection_hydrate_source_keys(
        &self,
        source_kind: &str,
        source_keys: &[AlertProjectionSourceKey],
    ) -> Result<Vec<AlertEventProjectionRow>, ProxyError> {
        if source_keys.is_empty() {
            return Ok(Vec::new());
        }
        // SQLite branch removed; always use PostgreSQL implementation.
        return self
            .alert_projection_hydrate_source_keys_pg(source_kind, source_keys)
            .await;
    }

    async fn prune_expired_alert_projection_slice(&self) -> Result<bool, ProxyError> {
        // SQLite branch removed; always use PostgreSQL implementation.
        return self.prune_expired_alert_projection_slice_pg().await;
    }

    pub(crate) async fn advance_alert_projection_slice(
        &self,
    ) -> Result<AlertProjectionSliceOutcome, ProxyError> {
        match self.advance_admitted_alert_projection_slice().await {
            Ok(outcome) => Ok(outcome),
            Err(ProxyError::Deferred { .. }) => {
                // The bounded source read hit its own deadline. Its cursor has not
                // committed, so report the result as a normal slice defer instead of
                // escalating it to scheduler failure logging.
                Ok(AlertProjectionSliceOutcome::Deferred {
                    reason: SqliteAdmissionDeferReason::QueryDeadline,
                })
            }
            Err(err) if crate::is_transient_write_error(&err) => {
                // No cursor update has committed, so a later scheduler wake
                // can replay this exact fenced page. Treat all bounded slice
                // contention uniformly; an acquire/read timeout is just as
                // recoverable as a contended final write.
                tracing::debug!(
                    component = "dashboard_alert_projection",
                    event = "deferred",
                    defer_reason = "write_contention",
                    "deferred an alert projection slice after write contention"
                );
                Ok(AlertProjectionSliceOutcome::Deferred {
                    reason: SqliteAdmissionDeferReason::RecentContention,
                })
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn refresh_alert_projection_observation(
        &self,
    ) -> Result<bool, ProxyError> {
        let now = self.backend_time.now_ts();
        let changed = sqlx::query(
            r#"UPDATE observability.dashboard_alert_projection_state
                   SET observed_at = $1, stale_reason = NULL
                 WHERE phase = 'idle'
                   AND (observed_at IS NULL OR observed_at < $2)"#,
        )
        .bind(now)
        .bind(now.saturating_sub(ALERT_PROJECTION_STALE_SECS / 2))
        .execute(self.pg()?)
        .await?;
        Ok(changed.rows_affected() > 0)
    }

    async fn advance_admitted_alert_projection_slice(
        &self,
    ) -> Result<AlertProjectionSliceOutcome, ProxyError> {
        if self.prune_expired_alert_projection_slice().await? {
            return Ok(AlertProjectionSliceOutcome::Advanced {
                rows: 0,
                complete: false,
                dashboard_dirty: true,
            });
        }
        let mut recent = self
            .alert_projection_source_state(AlertProjectionLane::RecentTail)
            .await?
            .ok_or_else(|| ProxyError::Other("missing alert projection tail state".to_string()))?;
        let history = self
            .alert_projection_source_state(AlertProjectionLane::History)
            .await?;
        let mut recent_fence = match (
            recent.fence_occurred_at,
            recent.fence_row_sort_id.as_deref(),
        ) {
            (Some(occurred_at), Some(row_sort_id)) => Some((occurred_at, row_sort_id.to_string())),
            _ => self.alert_projection_source_fence(&recent.source_kind).await?,
        };
        let mut recent_has_debt = recent_fence.as_ref().is_some_and(|fence| {
            (fence.0, fence.1.as_str())
                > (recent.cursor_occurred_at, recent.cursor_row_sort_id.as_str())
        });
        // A catching-up source must not hide a newly arrived alert from an
        // otherwise idle source. Probe the other two bounded watermarks every
        // slice and let newly eligible tail work preempt historical backlog.
        // This advances a cursor only when there is actual source work.
        for source_kind in ALERT_PROJECTION_SOURCES {
            if source_kind == recent.source_kind {
                continue;
            }
            let Some(candidate) = self
                .alert_projection_source_state_for_kind(
                    AlertProjectionLane::RecentTail,
                    source_kind,
                )
                .await?
            else {
                continue;
            };
            if candidate.phase != "idle" {
                continue;
            }
            let candidate_fence = match (
                candidate.fence_occurred_at,
                candidate.fence_row_sort_id.as_deref(),
            ) {
                (Some(occurred_at), Some(row_sort_id)) => {
                    Some((occurred_at, row_sort_id.to_string()))
                }
                _ => self.alert_projection_source_fence(&candidate.source_kind).await?,
            };
            let candidate_has_debt = candidate_fence.as_ref().is_some_and(|fence| {
                (fence.0, fence.1.as_str())
                    > (candidate.cursor_occurred_at, candidate.cursor_row_sort_id.as_str())
            });
            if candidate_has_debt {
                recent = candidate;
                recent_fence = candidate_fence;
                recent_has_debt = true;
                break;
            }
        }
        // The durable history lane owns catch-up whenever the selected recent
        // source is already current. A bounded recent fence probe before each
        // history slice keeps the Dashboard tail responsive without using tail
        // generation bumps as an implicit round-robin clock.
        let (state, fence) = match history {
            Some(history) if !recent_has_debt && recent.phase == "idle" => (history, None),
            _ => (recent, recent_fence),
        };
        let fence = match (
            fence,
            state.fence_occurred_at,
            state.fence_row_sort_id.as_deref(),
        ) {
            (Some(fence), _, _) => Some(fence),
            (None, Some(occurred_at), Some(row_sort_id)) => {
                Some((occurred_at, row_sort_id.to_string()))
            }
            (None, _, _) if state.lane == AlertProjectionLane::RecentTail => {
                self.alert_projection_source_fence(&state.source_kind).await?
            }
            (None, _, _) => None,
        };
        let now = self.backend_time.now_ts();
        let Some(fence) = fence else {
            if state.lane == AlertProjectionLane::RecentTail && state.phase == "idle" {
                return Ok(AlertProjectionSliceOutcome::Idle);
            }
            self.persist_alert_projection_slice(&state, None, &[], None, true, now)
                .await?;
            return Ok(AlertProjectionSliceOutcome::Advanced {
                rows: 0,
                complete: true,
                dashboard_dirty: false,
            });
        };
        if state.lane == AlertProjectionLane::RecentTail
            && state.phase == "idle"
            && (fence.0, fence.1.as_str())
                <= (state.cursor_occurred_at, state.cursor_row_sort_id.as_str())
        {
            return Ok(AlertProjectionSliceOutcome::Idle);
        }
        let source_keys = self
            .alert_projection_source_keys(
                &state.source_kind,
                (state.cursor_occurred_at, &state.cursor_row_sort_id),
                (fence.0, &fence.1),
            )
            .await?;
        let rows = self
            .alert_projection_hydrate_source_keys(&state.source_kind, &source_keys)
            .await?;
        // When the durable cursor predates the retention window, an empty
        // bounded keyset means every remaining source row is intentionally
        // expired. Advance to the already captured fence so that the next
        // scheduler wake does not rescan that empty interval forever.
        let next_cursor = source_keys
            .last()
            .map(|row| (row.occurred_at, row.row_sort_id.clone()))
            .or_else(|| Some(fence.clone()));
        let complete = next_cursor
            .as_ref()
            .map(|cursor| cursor.0 == fence.0 && cursor.1 == fence.1)
            .unwrap_or(true)
            || source_keys.len() < ALERT_PROJECTION_BATCH_ROWS as usize;
        self.persist_alert_projection_slice(
            &state,
            Some(&fence),
            &rows,
            next_cursor,
            complete,
            now,
        )
            .await?;
        tracing::debug!(
            component = "dashboard_alert_projection",
            event = "slice",
            source = state.source_kind,
            lane = ?state.lane,
            rows = rows.len(),
            complete,
            "advanced a bounded alert projection slice"
        );
        Ok(AlertProjectionSliceOutcome::Advanced {
            rows: rows.len() as i64,
            complete,
            dashboard_dirty: state.lane == AlertProjectionLane::RecentTail && !rows.is_empty(),
        })
    }

    async fn persist_alert_projection_slice(
        &self,
        state: &AlertProjectionSourceState,
        fence: Option<&(i64, String)>,
        rows: &[AlertEventProjectionRow],
        next_cursor: Option<(i64, String)>,
        complete: bool,
        observed_at: i64,
    ) -> Result<(), ProxyError> {
        // SQLite branch removed; always use PostgreSQL implementation.
        return self
            .persist_alert_projection_slice_pg(
                state,
                fence,
                rows,
                next_cursor,
                complete,
                observed_at,
            )
            .await;
    }

    /// Test-only driver for one projection slice on the attached backend. The production advancer
    /// also runs admission and dashboard bookkeeping; this exposes the slice alone so the
    /// `pg-write-paths` job can prove the read/hydrate/write chain end to end.
    #[cfg(test)]
    pub(crate) async fn advance_alert_projection_slice_for_test(
        &self,
    ) -> Result<AlertProjectionSliceOutcome, ProxyError> {
        self.advance_admitted_alert_projection_slice().await
    }

    pub(crate) async fn alert_projection_status(&self) -> Result<AlertProjectionStatus, ProxyError> {
        self.alert_projection_status_pg().await
    }

    pub(crate) async fn fetch_projected_recent_alerts_summary(
        &self,
        window_hours: i64,
    ) -> Result<RecentAlertsSummary, ProxyError> {
        let clamped_window_hours = window_hours.clamp(1, 24 * 30);
        let status = self.alert_projection_status().await?;
        let (source_generation, materialized_summary) = self
            .load_materialized_projected_recent_alerts_summary_with_generation(
                clamped_window_hours,
            )
            .await?;
        if let Some((cached_generation, summary)) = materialized_summary
        {
            return Ok(Self::apply_alert_projection_status(
                summary,
                &status,
                cached_generation != source_generation,
            ));
        }
        // Dashboard and SSE reads own no aggregation work. Until the worker
        // materializes its first snapshot, callers receive an explicit stale
        // value rather than rebuilding the alert projection CTE themselves.
        Ok(Self::unavailable_projected_recent_alerts_summary(
            clamped_window_hours,
            &status,
        ))
    }

    pub(crate) async fn refresh_dashboard_alert_projection_summary(&self) -> Result<bool, ProxyError> {
        let window_hours = ALERT_PROJECTION_DASHBOARD_WINDOW_HOURS;
        let now = self.backend_time.now_ts();
        let status = self.alert_projection_status().await?;
        // A materialized Dashboard summary is all-or-nothing for the recent
        // tail. Waiting until every source reaches its fence prevents the
        // first completed source from publishing a partial value that would
        // otherwise consume the 60-second refresh window.
        if status.recent_coverage != "ok" {
            return Ok(false);
        }
        if let Some((_cached_generation, computed_at)) = self
            .materialized_projected_recent_alerts_summary_metadata(window_hours)
            .await?
            && now.saturating_sub(computed_at) < ALERT_PROJECTION_SUMMARY_REFRESH_SECS
        {
            return Ok(false);
        }
        let source_generation = self.alert_projection_recent_generation().await?;
        let summary = self
            .compute_projected_recent_alerts_summary(window_hours, &status)
            .await?;
        self.persist_materialized_projected_recent_alerts_summary(
            window_hours,
            source_generation,
            &summary,
        )
        .await?;
        Ok(true)
    }

    async fn alert_projection_recent_generation(&self) -> Result<i64, ProxyError> {
        sqlx::query_scalar::<_, i64>(
            "SELECT COALESCE(SUM(generation), 0) FROM observability.dashboard_alert_projection_state",
        )
        .fetch_one(self.pg()?)
        .await
        .map_err(Into::into)
    }

    async fn materialized_projected_recent_alerts_summary_metadata(
        &self,
        window_hours: i64,
    ) -> Result<Option<(i64, i64)>, ProxyError> {
        sqlx::query_as::<_, (i64, i64)>(
            r#"SELECT source_generation, computed_at
                 FROM observability.dashboard_alert_projection_recent_summaries
                WHERE window_hours = $1"#,
        )
        .bind(window_hours)
        .fetch_optional(self.pg()?)
        .await
        .map_err(Into::into)
    }

    async fn load_materialized_projected_recent_alerts_summary_with_generation(
        &self,
        window_hours: i64,
    ) -> Result<(i64, Option<(i64, RecentAlertsSummary)>), ProxyError> {
        let (source_generation, payload_generation, payload_json) =
            sqlx::query_as::<_, (i64, Option<i64>, Option<String>)>(
                r#"SELECT state.source_generation,
                          summary.source_generation,
                          summary.summary_json
                     FROM (
                         SELECT COALESCE(SUM(generation), 0) AS source_generation
                           FROM observability.dashboard_alert_projection_state
                     ) AS state
                     LEFT JOIN observability.dashboard_alert_projection_recent_summaries AS summary
                       ON summary.window_hours = $1"#,
            )
            .bind(window_hours)
            .fetch_one(self.pg()?)
            .await?;
        let (source_generation, payload) = (source_generation, payload_generation.zip(payload_json));
        let summary = payload
            .map(|(source_generation, payload)| {
                serde_json::from_str(&payload).map_err(|err| {
                    ProxyError::Other(format!(
                        "deserialize materialized recent alert summary: {err}"
                    ))
                }).map(|summary| {
                    (
                        source_generation,
                        key_store_alert_event_projection::
                            normalize_recent_alerts_summary_for_projection(summary),
                    )
                })
            })
            .transpose()?;
        Ok((source_generation, summary))
    }

    async fn persist_materialized_projected_recent_alerts_summary(
        &self,
        window_hours: i64,
        source_generation: i64,
        summary: &RecentAlertsSummary,
    ) -> Result<(), ProxyError> {
        let payload = serde_json::to_string(summary).map_err(|err| {
            ProxyError::Other(format!("serialize materialized recent alert summary: {err}"))
        })?;
        let computed_at = self.backend_time.now_ts();
        sqlx::query(
            r#"INSERT INTO observability.dashboard_alert_projection_recent_summaries
                (window_hours, source_generation, computed_at, summary_json)
           VALUES ($1, $2, $3, $4)
           ON CONFLICT(window_hours) DO UPDATE SET
               source_generation = excluded.source_generation,
               computed_at = excluded.computed_at,
               summary_json = excluded.summary_json"#,
        )
        .bind(window_hours)
        .bind(source_generation)
        .bind(computed_at)
        .bind(payload)
        .execute(self.pg()?)
        .await?;
        Ok(())
    }

    fn apply_alert_projection_status(
        mut summary: RecentAlertsSummary,
        status: &AlertProjectionStatus,
        materialization_stale: bool,
    ) -> RecentAlertsSummary {
        summary.coverage = if status.recent_coverage == "projecting" {
            "projecting".to_string()
        } else if status.recent_coverage == "ok" && !materialization_stale {
            "ok".to_string()
        } else {
            "stale".to_string()
        };
        summary.stale = summary.coverage != "ok" || status.stale_reason.is_some();
        summary.error = status
            .stale_reason
            .clone()
            .or_else(|| {
                (status.recent_coverage != "ok").then(|| "projection_catching_up".to_string())
            })
            .or_else(|| materialization_stale.then(|| "summary_refresh_pending".to_string()));
        summary
    }

    fn unavailable_projected_recent_alerts_summary(
        window_hours: i64,
        status: &AlertProjectionStatus,
    ) -> RecentAlertsSummary {
        let summary = RecentAlertsSummary {
            window_hours,
            ..Default::default()
        };
        Self::apply_alert_projection_status(summary, status, true)
    }

    async fn compute_projected_recent_alerts_summary(
        &self,
        clamped_window_hours: i64,
        status: &AlertProjectionStatus,
    ) -> Result<RecentAlertsSummary, ProxyError> {
        let now = self.backend_time.now_ts();
        let since = now.saturating_sub(clamped_window_hours.saturating_mul(3600));
        let filters = AlertEventFilters {
            alert_type: None,
            since: Some(since),
            until: None,
            user_id: None,
            token_id: None,
            key_id: None,
            request_kinds: &[],
        };
        let (top_groups, grouped_count) = self
            .fetch_projected_alert_group_page_for_operation(
                filters,
                1,
                10,
                SqliteOperation::AlertProjection,
            )
            .await?;
        let mut grouped_count_windows = Vec::with_capacity(3);
        for window_hours in [1_i64, 24, 24 * 7] {
            let grouped_since = now.saturating_sub(window_hours.saturating_mul(3600));
            let grouped_filters = AlertEventFilters {
                alert_type: None,
                since: Some(grouped_since),
                until: None,
                user_id: None,
                token_id: None,
                key_id: None,
                request_kinds: &[],
            };
            let grouped_count = if window_hours == clamped_window_hours {
                grouped_count
            } else {
                self.fetch_projected_alert_group_count_for_operation(
                    grouped_filters,
                    SqliteOperation::AlertProjection,
                )
                .await?
            };
            grouped_count_windows.push(RecentAlertsGroupedWindowCount {
                window_hours,
                grouped_count,
            });
        }
        let mut count_query = QueryBuilder::new(
            "SELECT payload_json::jsonb ->> 'alert_type' AS alert_type, COUNT(*) AS count \
             FROM observability.dashboard_alert_projection_events WHERE occurred_at >= ",
        );
        count_query.push_bind(since);
        count_query.push(" GROUP BY payload_json::jsonb ->> 'alert_type'");
        let count_rows: Vec<(Option<String>, i64)> = count_query
            .build_query_as()
            .fetch_all(self.pg()?)
            .await?;
        let mut counts_by_type = default_alert_type_counts();
        let index_by_type: HashMap<String, usize> = counts_by_type
            .iter()
            .enumerate()
            .map(|(index, item)| (item.alert_type.clone(), index))
            .collect();
        for (alert_type, count) in count_rows {
            let Some(alert_type) = alert_type else { continue };
            if let Some(index) = index_by_type.get(&alert_type).copied() {
                counts_by_type[index].count = count;
            }
        }
        let total_events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observability.dashboard_alert_projection_events WHERE occurred_at >= $1",
        )
        .bind(since)
        .fetch_one(self.pg()?)
        .await?;
        Ok(RecentAlertsSummary {
            window_hours: clamped_window_hours,
            total_events,
            grouped_count,
            grouped_count_windows,
            counts_by_type,
            top_groups,
            coverage: status.recent_coverage.clone(),
            stale: status.recent_coverage != "ok" || status.stale_reason.is_some(),
            error: status.stale_reason.clone().or_else(|| {
                (status.recent_coverage != "ok").then(|| "projection_catching_up".to_string())
            }),
        })
    }
}
