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

impl KeyStore {
    /// Counts completed request events per core version over the last `minutes`.
    ///
    /// Events are bucketed by the time the core reported them completing (`occurred_at`),
    /// falling back to ingestion time when a core did not stamp one. Buckets are aligned to
    /// the epoch so consecutive polls describe the same windows.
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
        let rows = sqlx::query(
            "SELECT b.core_version AS version, \
                    EXTRACT(EPOCH FROM COALESCE(
                        NULLIF(e.payload->>'occurred_at', '')::timestamptz,
                        to_timestamp(e.received_at)))::bigint AS at \
             FROM control.core_usage_events e \
             JOIN control.core_usage_batches b ON b.batch_id = e.batch_id \
             WHERE e.kind = 'request_event' \
               AND e.received_at >= $1 \
               AND COALESCE(NULLIF(e.payload->>'occurred_at', '')::timestamptz, \
                            to_timestamp(e.received_at)) >= to_timestamp($2)",
        )
        .bind(window_start)
        .bind(aligned_start)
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
            let at: i64 = row
                .try_get("at")
                .map_err(ProxyError::from)?;
            let version: String = row.try_get("version").map_err(ProxyError::from)?;
            let bucket = at - at.rem_euclid(interval_secs);
            if let Some(entry) = buckets.get_mut(&bucket) {
                *entry.entry(version).or_insert(0) += 1;
            }
        }
        Ok(buckets
            .into_iter()
            .map(|(at, requests)| TrafficPoint { at, requests })
            .collect())
    }
}
