#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerPressureBucketsRebuildOutcome {
    Completed { upper_bound_request_log_id: i64 },
    Cancelled,
}

/// A coalesced derived-pressure delta. It contains no request payload or
/// identity and can always be rebuilt from the observability request log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServerPressureBucketDelta {
    pub(crate) bucket_kind: &'static str,
    pub(crate) bucket_start: i64,
    pub(crate) bucket_secs: i64,
    pub(crate) success_count: i64,
    pub(crate) failure_count: i64,
}

impl KeyStore {
    pub(crate) fn try_admit_server_pressure_rebuild(
        &self,
    ) -> Result<MaintenanceBulkPermit, AdmissionDeferReason> {
        self.admit_maintenance_bulk_for_backend(DbOperation::ServerPressureRebuild)
    }

    pub(crate) fn try_admit_observability_deferred_write(
        &self,
    ) -> Result<MaintenanceBulkPermit, AdmissionDeferReason> {
        self.admit_maintenance_bulk_for_backend(DbOperation::ObservabilityDeferredWrite)
    }

    pub(crate) async fn upsert_server_pressure_bucket_deltas(
        &self,
        deltas: &[ServerPressureBucketDelta],
    ) -> Result<(), ProxyError> {
        self.upsert_server_pressure_bucket_deltas_pg(deltas).await
    }

    pub(crate) async fn upsert_server_pressure_bucket_deltas_pg(
        &self,
        deltas: &[ServerPressureBucketDelta],
    ) -> Result<(), ProxyError> {
        if deltas.is_empty() {
            return Ok(());
        }
        let updated_at = self.backend_time.now_ts();
        // The active generation read and the delta upserts must observe one stable
        // generation. The SQLite immediate-write lock used to guarantee that; in PostgreSQL
        // the pressure-lane advisory lock serializes them against rebuild publish.
        let mut tx = self.pg()?.begin().await?;
        Self::lock_server_pressure_lane_pg(&mut tx).await?;
        // The state row is created by the schema ensure, which a fresh deployment may not have
        // run yet; a flush must not fail just because no rebuild ever started.
        sqlx::query(
            r#"INSERT INTO observability.server_pressure_rebuild_state (
                   singleton, active_generation, last_allocated_generation
               ) VALUES (1, 0, 0)
               ON CONFLICT (singleton) DO NOTHING"#,
        )
        .execute(&mut *tx)
        .await?;
        let generation = sqlx::query_scalar::<_, i64>(
            "SELECT active_generation FROM observability.server_pressure_rebuild_state WHERE singleton = 1",
        )
        .fetch_one(&mut *tx)
        .await?;
        for delta in deltas {
            sqlx::query(
                r#"
                INSERT INTO observability.server_pressure_buckets (
                    bucket_kind, bucket_start, bucket_secs, success_count, failure_count, updated_at, generation
                ) VALUES ($1, $2, $3, $4, $5, $6, $7)
                ON CONFLICT(bucket_kind, bucket_start) DO UPDATE SET
                    success_count = server_pressure_buckets.success_count + excluded.success_count,
                    failure_count = server_pressure_buckets.failure_count + excluded.failure_count,
                    updated_at = excluded.updated_at,
                    generation = excluded.generation
                "#,
            )
            .bind(delta.bucket_kind)
            .bind(delta.bucket_start)
            .bind(delta.bucket_secs)
            .bind(delta.success_count)
            .bind(delta.failure_count)
            .bind(updated_at)
            .bind(generation)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn request_logs_support_server_pressure_rebuild(&self) -> Result<bool, ProxyError> {
        self.request_logs_support_server_pressure_rebuild_pg().await
    }

    async fn request_logs_support_server_pressure_rebuild_pg(&self) -> Result<bool, ProxyError> {
        let column_count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM information_schema.columns
            WHERE table_schema = 'observability'
              AND table_name = 'request_logs'
              AND column_name = ANY($1)
            "#,
        )
        .bind(vec![
            "request_user_id",
            "counts_business_quota",
            "upstream_operation",
            "result_status",
            "visibility",
            "created_at",
        ])
        .fetch_one(self.pg()?)
        .await?;
        Ok(column_count == 6)
    }

    pub(crate) async fn fetch_server_pressure_event_for_request_log(
        &self,
        request_log_id: i64,
    ) -> Result<Option<UserBusinessCallEventWrite>, ProxyError> {
        self.fetch_server_pressure_event_for_request_log_pg(request_log_id).await
    }

    pub(crate) async fn fetch_server_pressure_event_for_request_log_pg(
        &self,
        request_log_id: i64,
    ) -> Result<Option<UserBusinessCallEventWrite>, ProxyError> {
        sqlx::query_as::<_, (i64, String, i64, String)>(
            r#"
            SELECT id, request_user_id, created_at, result_status
            FROM observability.request_logs
            WHERE id = $1
              AND visibility = $2
              AND request_user_id IS NOT NULL
              AND counts_business_quota = 1
              AND upstream_operation IS NOT NULL
              AND result_status != $3
            LIMIT 1
            "#,
        )
        .bind(request_log_id)
        .bind(REQUEST_LOG_VISIBILITY_VISIBLE)
        .bind(OUTCOME_QUOTA_EXHAUSTED)
        .fetch_optional(self.pg()?)
        .await
        .map(|row| {
            row.map(
                |(request_log_id, user_id, created_at, result_status)| {
                    UserBusinessCallEventWrite {
                        user_id,
                        request_log_id: Some(request_log_id),
                        created_at,
                        result_status,
                    }
                },
            )
        })
        .map_err(ProxyError::from)
    }

    /// Returns true when the active pressure generation has no recent bucket for the
    /// eligible source rows, for example after a control restart following a period where
    /// materialization did not feed pressure. Comparing the source bucket set, rather than
    /// only the newest bucket, also detects an interior gap below the latest bucket.
    pub(crate) async fn server_pressure_buckets_need_rebuild(
        &self,
        now: i64,
    ) -> Result<bool, ProxyError> {
        let state: Option<i64> = sqlx::query_scalar(
            r#"
            SELECT s.active_generation
            FROM observability.server_pressure_rebuild_state s
            WHERE s.singleton = 1
            "#,
        )
        .fetch_optional(self.pg()?)
        .await?;
        let Some(active_generation) = state else {
            return Ok(true);
        };
        let missing = sqlx::query_scalar::<_, bool>(
            r#"
            SELECT EXISTS (
                SELECT 1
                FROM (
                    SELECT DISTINCT created_at - (created_at % $2) AS bucket_start
                    FROM observability.request_logs
                    WHERE created_at >= $1
                      AND visibility = $4
                      AND request_user_id IS NOT NULL
                      AND counts_business_quota = 1
                      AND upstream_operation IS NOT NULL
                      AND result_status != $5
                ) AS source_buckets
                WHERE NOT EXISTS (
                    SELECT 1
                    FROM observability.server_pressure_buckets b
                    WHERE b.generation = $3
                      AND b.bucket_kind = 'five_minute'
                      AND b.bucket_start = source_buckets.bucket_start
                )
            )
            "#,
        )
        .bind(now.saturating_sub(48 * SECS_PER_HOUR))
        .bind(SECS_PER_FIVE_MINUTES)
        .bind(active_generation)
        .bind(REQUEST_LOG_VISIBILITY_VISIBLE)
        .bind(OUTCOME_QUOTA_EXHAUSTED)
        .fetch_one(self.pg()?)
        .await?;
        Ok(missing)
    }

    pub(crate) async fn ensure_server_pressure_bucket_schema(&self) -> Result<(), ProxyError> {
        self.ensure_server_pressure_bucket_schema_pg().await
    }

    pub(crate) async fn ensure_server_pressure_bucket_schema_pg(&self) -> Result<(), ProxyError> {
        let missing: Option<String> = sqlx::query_scalar(
            r#"
            SELECT required.rel
            FROM unnest($1::text[]) AS required(rel)
            WHERE to_regclass(required.rel) IS NULL
            ORDER BY required.rel
            LIMIT 1
            "#,
        )
        .bind(vec![
            "observability.server_pressure_buckets",
            "observability.server_pressure_bucket_staging",
            "observability.server_pressure_rebuild_state",
            "observability.idx_server_pressure_buckets_kind_time",
            "observability.idx_server_pressure_buckets_time",
            "observability.idx_server_pressure_buckets_generation_kind_time",
        ])
        .fetch_optional(self.pg()?)
        .await?;
        if let Some(relation) = missing {
            return Err(ProxyError::Other(format!(
                "postgresql baseline is missing {relation}; apply src/store/pg/migrations first"
            )));
        }

        sqlx::query(
            r#"
            INSERT INTO observability.server_pressure_rebuild_state (
                singleton, active_generation, last_allocated_generation
            ) VALUES (1, 0, 0)
            ON CONFLICT(singleton) DO NOTHING
            "#,
        )
        .execute(self.pg()?)
        .await?;

        Ok(())
    }

    pub(crate) async fn rebuild_server_pressure_buckets_with_cancel<F>(
        &self,
        should_continue: F,
    ) -> Result<ServerPressureBucketsRebuildOutcome, ProxyError>
    where
        F: Fn() -> bool,
    {
        self.rebuild_server_pressure_buckets_with_cancel_pg(should_continue).await
    }

    pub(crate) async fn rebuild_server_pressure_buckets_with_cancel_pg<F>(
        &self,
        should_continue: F,
    ) -> Result<ServerPressureBucketsRebuildOutcome, ProxyError>
    where
        F: Fn() -> bool,
    {
        self.ensure_server_pressure_bucket_schema().await?;
        if !self.request_logs_support_server_pressure_rebuild().await? {
            return Ok(ServerPressureBucketsRebuildOutcome::Completed {
                upper_bound_request_log_id: 0,
            });
        }

        let updated_at = self.backend_time.now_ts();
        let five_minute_since = updated_at.saturating_sub(48 * SECS_PER_HOUR);
        let hour_since = updated_at.saturating_sub(8 * SECS_PER_DAY);
        let upper_bound_request_log_id = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COALESCE(MAX(id), 0)
            FROM observability.request_logs
            WHERE visibility = $1
              AND created_at >= $2
              AND request_user_id IS NOT NULL
              AND counts_business_quota = 1
              AND upstream_operation IS NOT NULL
              AND result_status != $3
            "#,
        )
        .bind(REQUEST_LOG_VISIBILITY_VISIBLE)
        .bind(hour_since)
        .bind(OUTCOME_QUOTA_EXHAUSTED)
        .fetch_one(self.pg()?)
        .await?;
        if !should_continue() {
            return Ok(ServerPressureBucketsRebuildOutcome::Cancelled);
        }

        // Allocate a private staging generation before scanning. The active
        // generation remains visible until the final short publish transaction.
        let mut generation_tx = self.pg()?.begin().await?;
        Self::lock_server_pressure_lane_pg(&mut generation_tx).await?;
        let generation = sqlx::query_scalar::<_, i64>(
            r#"
            UPDATE observability.server_pressure_rebuild_state
            SET last_allocated_generation = last_allocated_generation + 1
            WHERE singleton = 1
            RETURNING last_allocated_generation
            "#,
        )
        .fetch_one(&mut *generation_tx)
        .await?;
        generation_tx.commit().await?;

        // Read the eligible source rows once in storage order. Ordering by time
        // forced an index scan with random heap lookups per slice; the fence on
        // the captured upper id already keeps the generation consistent, and the
        // aggregation only needs the bucket totals. Streaming keeps memory bounded
        // to the bucket maps while allowing cancellation between rows.
        let mut buckets = std::collections::BTreeMap::<
            (&'static str, i64, i64),
            (i64, i64),
        >::new();
        let mut rows = sqlx::query_as::<_, (i64, String)>(
            r#"
            SELECT created_at, result_status
            FROM observability.request_logs
            WHERE created_at >= $1
              AND id <= $2
              AND visibility = $3
              AND request_user_id IS NOT NULL
              AND counts_business_quota = 1
              AND upstream_operation IS NOT NULL
              AND result_status != $4
            "#,
        )
        .bind(hour_since)
        .bind(upper_bound_request_log_id)
        .bind(REQUEST_LOG_VISIBILITY_VISIBLE)
        .bind(OUTCOME_QUOTA_EXHAUSTED)
        .fetch(self.pg()?);
        while let Some((created_at, result_status)) = rows.try_next().await? {
            if !should_continue() {
                return Ok(ServerPressureBucketsRebuildOutcome::Cancelled);
            }
            let (success, failure) = if result_status == OUTCOME_SUCCESS {
                (1, 0)
            } else {
                (0, 1)
            };
            if created_at >= five_minute_since {
                let bucket_start = created_at - created_at.rem_euclid(SECS_PER_FIVE_MINUTES);
                let counts = buckets
                    .entry(("five_minute", bucket_start, SECS_PER_FIVE_MINUTES))
                    .or_default();
                counts.0 += success;
                counts.1 += failure;
            }
            let Some(utc_dt) = chrono::Utc.timestamp_opt(created_at, 0).single() else {
                continue;
            };
            let bucket_start = start_of_local_hour_utc_ts(utc_dt.with_timezone(&chrono::Local));
            let counts = buckets.entry(("hour", bucket_start, SECS_PER_HOUR)).or_default();
            counts.0 += success;
            counts.1 += failure;
        }

        if !should_continue() {
            return Ok(ServerPressureBucketsRebuildOutcome::Cancelled);
        }
        let mut stage_tx = self.pg()?.begin().await?;
        Self::lock_server_pressure_lane_pg(&mut stage_tx).await?;
        for ((bucket_kind, bucket_start, bucket_secs), (success_count, failure_count)) in buckets {
            sqlx::query(
                r#"
                INSERT INTO observability.server_pressure_bucket_staging (
                    generation, bucket_kind, bucket_start, bucket_secs,
                    success_count, failure_count, updated_at
                ) VALUES ($1, $2, $3, $4, $5, $6, $7)
                ON CONFLICT(generation, bucket_kind, bucket_start) DO UPDATE SET
                    success_count = server_pressure_bucket_staging.success_count + excluded.success_count,
                    failure_count = server_pressure_bucket_staging.failure_count + excluded.failure_count,
                    updated_at = excluded.updated_at
                "#,
            )
            .bind(generation)
            .bind(bucket_kind)
            .bind(bucket_start)
            .bind(bucket_secs)
            .bind(success_count)
            .bind(failure_count)
            .bind(updated_at)
            .execute(&mut *stage_tx)
            .await?;
        }
        stage_tx.commit().await?;

        if !should_continue() {
            return Ok(ServerPressureBucketsRebuildOutcome::Cancelled);
        }
        let mut publish_tx = self.pg()?.begin().await?;
        Self::lock_server_pressure_lane_pg(&mut publish_tx).await?;
        let publish = async {
            sqlx::query(
                r#"
                INSERT INTO observability.server_pressure_buckets (
                    bucket_kind, bucket_start, bucket_secs, success_count,
                    failure_count, updated_at, generation
                )
                SELECT bucket_kind, bucket_start, bucket_secs, success_count,
                       failure_count, updated_at, generation
                FROM observability.server_pressure_bucket_staging
                WHERE generation = $1
                ON CONFLICT(bucket_kind, bucket_start) DO UPDATE SET
                    bucket_secs = excluded.bucket_secs,
                    success_count = excluded.success_count,
                    failure_count = excluded.failure_count,
                    updated_at = excluded.updated_at,
                    generation = excluded.generation
                "#,
            )
            .bind(generation)
            .execute(&mut *publish_tx)
            .await?;
            sqlx::query(
                r#"
                UPDATE observability.server_pressure_rebuild_state
                SET active_generation = $1
                WHERE singleton = 1
                "#,
            )
            .bind(generation)
            .execute(&mut *publish_tx)
            .await?;
            // Retire only a bounded slice of old data. Readers select the
            // active generation, so this cleanup cannot expose mixed results.
            sqlx::query(
                r#"
                DELETE FROM observability.server_pressure_buckets
                WHERE (bucket_kind, bucket_start) IN (
                    SELECT bucket_kind, bucket_start FROM observability.server_pressure_buckets
                    WHERE generation <> $1
                    LIMIT 25
                )
                "#,
            )
            .bind(generation)
            .execute(&mut *publish_tx)
            .await?;
            sqlx::query(
                r#"
                DELETE FROM observability.server_pressure_bucket_staging
                WHERE (generation, bucket_kind, bucket_start) IN (
                    SELECT generation, bucket_kind, bucket_start
                    FROM observability.server_pressure_bucket_staging
                    WHERE generation <> $1
                    LIMIT 25
                )
                "#,
            )
            .bind(generation)
            .execute(&mut *publish_tx)
            .await?;
            Ok::<_, ProxyError>(())
        }
        .await;
        match publish {
            Ok(()) => {
                publish_tx.commit().await?;
                Ok(ServerPressureBucketsRebuildOutcome::Completed {
                    upper_bound_request_log_id,
                })
            }
            Err(error) => {
                let _ = publish_tx.rollback().await;
                Err(error)
            }
        }
    }

    pub(crate) async fn upsert_server_pressure_event(
        &self,
        created_at: i64,
        result_status: &str,
    ) -> Result<(), ProxyError> {
        let success = if result_status == OUTCOME_SUCCESS { 1_i64 } else { 0_i64 };
        let failure = if result_status == OUTCOME_SUCCESS { 0_i64 } else { 1_i64 };
        let Some(utc_dt) = chrono::Utc.timestamp_opt(created_at, 0).single() else {
            return Ok(());
        };
        let local_dt = utc_dt.with_timezone(&chrono::Local);
        let five_minute_bucket_start = created_at - created_at.rem_euclid(SECS_PER_FIVE_MINUTES);
        let hour_bucket_start = start_of_local_hour_utc_ts(local_dt);

        self.upsert_server_pressure_bucket_deltas(&[
            ServerPressureBucketDelta {
                bucket_kind: "five_minute",
                bucket_start: five_minute_bucket_start,
                bucket_secs: SECS_PER_FIVE_MINUTES,
                success_count: success,
                failure_count: failure,
            },
            ServerPressureBucketDelta {
                bucket_kind: "hour",
                bucket_start: hour_bucket_start,
                bucket_secs: SECS_PER_HOUR,
                success_count: success,
                failure_count: failure,
            },
        ])
        .await
    }

    pub(crate) async fn fetch_server_pressure_points(
        &self,
        bucket_kind: &str,
        since: i64,
        until: i64,
    ) -> Result<Vec<AnalysisPressurePoint>, ProxyError> {
        self.fetch_server_pressure_points_pg(bucket_kind, since, until).await
    }

    pub(crate) async fn fetch_server_pressure_points_pg(
        &self,
        bucket_kind: &str,
        since: i64,
        until: i64,
    ) -> Result<Vec<AnalysisPressurePoint>, ProxyError> {
        self.ensure_server_pressure_bucket_schema().await?;
        let rows = sqlx::query_as::<_, (i64, i64, i64, i64)>(
            r#"
            SELECT bucket_start, success_count, failure_count, bucket_secs
            FROM observability.server_pressure_buckets
            WHERE bucket_kind = $1
              AND bucket_start >= $2
              AND bucket_start < $3
              AND generation = (
                  SELECT active_generation
                  FROM observability.server_pressure_rebuild_state
                  WHERE singleton = 1
              )
            ORDER BY bucket_start ASC
            "#,
        )
        .bind(bucket_kind)
        .bind(since)
        .bind(until)
        .fetch_all(self.pg()?)
        .await?;

        Ok(rows
            .into_iter()
            .map(|(bucket_start, success_count, failure_count, _bucket_secs)| AnalysisPressurePoint {
                bucket_start,
                display_bucket_start: bucket_start,
                pressure: success_count + failure_count,
                success_count,
                failure_count,
            })
            .collect())
    }
}
