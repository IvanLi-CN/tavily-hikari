// Core-version traffic series for the kernel console timeline.
//
// The console shows how completed requests split across core versions, bucketed so the
// stacked area chart can step through a cutover. Only request events count: settlements
// and operational events describe money and health, not served traffic.
//
// `control.core_usage_events` keeps one row per event with the batch's `core_version`, so
// the version dimension comes from the batch table rather than the payload.

/// One bucket of completed requests, keyed by core version.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TrafficPoint {
    /// Bucket start, Unix seconds.
    pub at: i64,
    /// Requests completed in this bucket, per version. Versions with no traffic are absent.
    pub requests: BTreeMap<String, i64>,
}

/// `occurred_at` is a protocol string, not a database type: nothing validates it at
/// ingest, so a single malformed value would fail the whole read on a cast.
/// `pg_input_is_valid` runs the type's own input function instead of matching a pattern, so
/// an in-range-looking value such as `2026-13-45T99:99:99` cannot reach the cast and abort
/// the read; such values fall back to ingestion time.
const COMPLETED_AT: &str = "COALESCE( \
     CASE WHEN pg_input_is_valid(e.payload->>'occurred_at', 'timestamptz') \
          THEN (e.payload->>'occurred_at')::timestamptz END, \
     to_timestamp(e.received_at))";

impl KeyStore {
    /// Counts completed request events per core version over the last `minutes`.
    ///
    /// Events are bucketed by the time the core reported them completing (`occurred_at`),
    /// falling back to ingestion time when a core did not stamp one. Buckets are aligned to
    /// the epoch so consecutive polls describe the same windows.
    ///
    /// The aggregation happens in SQL: the console polls this every few seconds, so
    /// returning one row per event would move the whole window into memory on each poll.
    pub async fn core_version_traffic(
        &self,
        minutes: i64,
        interval_secs: i64,
    ) -> Result<Vec<TrafficPoint>, ProxyError> {
        let interval_secs = interval_secs.max(1);
        let minutes = minutes.clamp(1, 60);
        let now = chrono::Utc::now().timestamp();
        let window_start = now - minutes * 60;
        let aligned_start = window_start - window_start.rem_euclid(interval_secs);
        // A freshly started core can report ahead of the control plane; keep one bucket of
        // slack so its traffic is counted instead of silently dropped.
        let window_end = now + interval_secs;
        let query = format!(
            "SELECT b.core_version AS version, \
                    (floor(EXTRACT(EPOCH FROM {COMPLETED_AT}) / $3) * $3)::bigint AS at, \
                    count(*)::bigint AS requests \
             FROM control.core_usage_events e \
             JOIN control.core_usage_batches b ON b.batch_id = e.batch_id \
             WHERE e.kind = 'request_event' \
               AND e.payload->>'operational_class' IS NULL \
               AND e.received_at >= $1 \
               AND {COMPLETED_AT} >= to_timestamp($2) \
               AND {COMPLETED_AT} < to_timestamp($4) \
             GROUP BY 1, 2"
        );
        let rows = sqlx::query(&query)
            // Both bounds describe the same window: the fill loop below starts at
            // `aligned_start`, so a tighter ingestion prefilter would decide the leading
            // bucket by latency instead of by completion time.
            .bind(aligned_start)
            .bind(aligned_start)
            .bind(interval_secs)
            .bind(window_end)
            .fetch_all(self.pg()?)
            .await
            .map_err(ProxyError::from)?;

        let mut buckets: BTreeMap<i64, BTreeMap<String, i64>> = BTreeMap::new();
        let mut cursor = aligned_start;
        while cursor <= now {
            buckets.insert(cursor, BTreeMap::new());
            cursor += interval_secs;
        }
        for row in rows {
            let at: i64 = row.try_get("at").map_err(ProxyError::from)?;
            let version: String = row.try_get("version").map_err(ProxyError::from)?;
            let requests: i64 = row.try_get("requests").map_err(ProxyError::from)?;
            // Buckets past `now` are dropped by the fill loop above; clamp instead of
            // losing the count, so a clock-skewed core still shows traffic.
            let bucket = at - at.rem_euclid(interval_secs);
            let bucket = bucket.min(now - now.rem_euclid(interval_secs));
            if let Some(entry) = buckets.get_mut(&bucket) {
                *entry.entry(version).or_insert(0) += requests;
            }
        }
        Ok(buckets
            .into_iter()
            .map(|(at, requests)| TrafficPoint { at, requests })
            .collect())
    }
}
