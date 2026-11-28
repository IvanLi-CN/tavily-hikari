const ADMIN_ALERT_CANONICAL_GROUPS_READ_SLICE_ROWS: i64 = 250;
// Reduction output is committed atomically with its cursor CAS. Keep the
// write-side slice smaller than the source read so a batch of large event
// payloads cannot turn one owned transaction into an unbounded writer hold.
const ADMIN_ALERT_CANONICAL_GROUPS_CAPTURE_SLICE_ROWS: i64 = 25;
const ADMIN_ALERT_CANONICAL_GROUPS_WRITE_SLICE_ROWS: usize = 25;
const ADMIN_ALERT_CANONICAL_FRAGMENT_MAX_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct CompatGroupReductionState {
    event_count: i64,
    first_seen: i64,
    latest_event: AlertEventRecord,
}

enum CanonicalAlertFragmentPayload {
    Events(String),
    OversizedEventChunks(Vec<String>),
}

#[derive(Debug, serde::Deserialize)]
struct CanonicalAlertOversizedEventMarker {
    #[serde(rename = "__canonical_event_chunks")]
    chunk_count: i64,
}

const PAYLOAD_ASSEMBLY_LEVEL_SHIFT: u32 = 32;

fn encode_payload_assembly_cursor(level: i64, position: i64) -> i64 {
    -2 - ((level << PAYLOAD_ASSEMBLY_LEVEL_SHIFT) + position)
}

fn decode_payload_assembly_cursor(cursor: i64) -> (i64, i64) {
    if cursor == -1 {
        return (0, 0);
    }
    let encoded = (-cursor - 2).max(0);
    (
        encoded >> PAYLOAD_ASSEMBLY_LEVEL_SHIFT,
        encoded & ((1_i64 << PAYLOAD_ASSEMBLY_LEVEL_SHIFT) - 1),
    )
}

fn encode_payload_assembly_segment(level: i64, position: i64) -> i64 {
    (level << PAYLOAD_ASSEMBLY_LEVEL_SHIFT) + position
}

fn canonical_alert_event_fragment_payloads(
    events: Vec<AlertEventRecord>,
) -> Result<Vec<CanonicalAlertFragmentPayload>, ProxyError> {
    let mut fragments = Vec::new();
    let mut fragment = String::from("[");
    let mut has_event = false;
    for event in events {
        let (_, event_json) = serialize_alert_event_record_for_projection(event)?;
        if event_json.len() + 2 > ADMIN_ALERT_CANONICAL_FRAGMENT_MAX_BYTES {
            if has_event {
                fragment.push(']');
                fragments.push(CanonicalAlertFragmentPayload::Events(fragment));
                fragment = String::from("[");
                has_event = false;
            }
            fragments.push(CanonicalAlertFragmentPayload::OversizedEventChunks(
                canonical_alert_payload_chunks(&event_json),
            ));
            continue;
        }
        let separator_bytes = usize::from(has_event);
        if has_event
            && fragment.len() + separator_bytes + event_json.len() + 1
                > ADMIN_ALERT_CANONICAL_FRAGMENT_MAX_BYTES
        {
            fragment.push(']');
            fragments.push(CanonicalAlertFragmentPayload::Events(fragment));
            fragment = String::from("[");
            has_event = false;
        }
        if has_event {
            fragment.push(',');
        }
        fragment.push_str(&event_json);
        has_event = true;
    }
    if has_event {
        fragment.push(']');
        fragments.push(CanonicalAlertFragmentPayload::Events(fragment));
    }
    Ok(fragments)
}

fn canonical_alert_payload_chunks(payload: &str) -> Vec<String> {
    canonical_alert_payload_chunks_iter(payload).collect()
}

struct CanonicalAlertPayloadChunkIter<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    current: String,
}

impl<'a> Iterator for CanonicalAlertPayloadChunkIter<'a> {
    type Item = String;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(character) = self.chars.peek().copied() {
            if !self.current.is_empty()
                && self.current.len() + character.len_utf8()
                    > ADMIN_ALERT_CANONICAL_FRAGMENT_MAX_BYTES
            {
                return Some(std::mem::take(&mut self.current));
            }
            self.chars.next();
            self.current.push(character);
        }
        (!self.current.is_empty()).then(|| std::mem::take(&mut self.current))
    }
}

fn canonical_alert_payload_chunks_iter(payload: &str) -> CanonicalAlertPayloadChunkIter<'_> {
    CanonicalAlertPayloadChunkIter {
        chars: payload.chars().peekable(),
        current: String::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdminAlertsCanonicalSnapshot {
    pub(crate) build_generation: i64,
    pub(crate) projection_revision: i64,
    pub(crate) source_fence: (i64, i64),
}

#[derive(Debug, Clone)]
struct AdminAlertCanonicalGroupsState {
    active_generation: i64,
    active_projection_revision: i64,
    active_source_fence: (i64, i64),
    build_generation: i64,
    build_projection_revision: i64,
    build_source_fence: (i64, i64),
    build_source_rowid_upper_bound: i64,
    build_cursor_occurred_at: i64,
    build_cursor_row_sort_id: String,
    build_phase: String,
    build_partition_key: String,
    build_partition_after_key: String,
    build_partition_cursor: (i64, String),
    build_partition_events_json: String,
    build_partition_source_complete: bool,
    build_partition_fragment_next_position: i64,
    build_partition_finalize_fragment_position: i64,
    build_next_position: i64,
    payload_read_generation: i64,
    payload_read_position: i64,
    payload_read_chunk_position: i64,
    payload_read_json: String,
}

impl KeyStore {
    async fn fetch_admin_alert_canonical_groups_page(
        &self,
    ) -> Result<PaginatedAlertGroups, ProxyError> {
        // This compatibility path retains the controller's one-slice contract.
        // Callers receive a typed defer while a new immutable snapshot is
        // staged; only AppState owns retrying subsequent slices.
        self.admin_alert_canonical_groups_page_for_warm()
            .await
            .map(|(groups, _)| groups)
    }

    pub(crate) async fn admin_alert_canonical_groups_page_for_warm(
        &self,
    ) -> Result<(PaginatedAlertGroups, AdminAlertsCanonicalSnapshot), ProxyError> {
        let current_fence = self.admin_alerts_canonical_warm_projection_fence().await?;
        let state = self.load_admin_alert_canonical_groups_state().await?;
        // Builds created before the time-keyset cursor existed have a rowid-only
        // cursor and cannot be resumed safely with the new ordering. Discard
        // only that inactive staged generation; the next call starts a fenced
        // snapshot from the retention boundary without touching business data.
        if state.build_generation > 0
            && state.build_phase == "copying"
            && state.build_cursor_occurred_at == i64::MIN
            && state.build_cursor_row_sort_id.is_empty()
        {
            self.discard_admin_alert_canonical_groups_build(&state)
                .await?;
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: "groups_legacy_cursor_reset".to_string(),
            });
        }
        if state.build_generation == 0
            && state.active_generation > 0
            && state.active_source_fence == current_fence
        {
            let snapshot = AdminAlertsCanonicalSnapshot {
                build_generation: state.active_generation,
                projection_revision: state.active_projection_revision,
                source_fence: state.active_source_fence,
            };
            return self
                .read_admin_alert_canonical_groups_model(snapshot)
                .await
                .map(|groups| (groups, snapshot));
        }

        // A staged snapshot is valid only for the projection fence captured
        // before its first source slice. Publishing it after either lane moves
        // would mix an old Groups payload with newer Catalog/Events data.
        if state.build_generation > 0 && state.build_source_fence != current_fence {
            self.discard_admin_alert_canonical_groups_build(&state)
                .await?;
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: "groups_source_fence_changed".to_string(),
            });
        }

        let snapshot = if state.build_generation > 0 {
            AdminAlertsCanonicalSnapshot {
                build_generation: state.build_generation,
                projection_revision: state.build_projection_revision,
                source_fence: state.build_source_fence,
            }
        } else {
            self.start_admin_alert_canonical_groups_build().await?
        };
        self.advance_admin_alert_canonical_groups_build(snapshot).await?;
        let state = self.load_admin_alert_canonical_groups_state().await?;
        if state.build_generation > 0 {
            self.sqlite_runtime()?.record_admin_alerts_canonical_group_defer();
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: "groups_build_in_progress".to_string(),
            });
        }
        let published = AdminAlertsCanonicalSnapshot {
            build_generation: state.active_generation,
            projection_revision: state.active_projection_revision,
            source_fence: state.active_source_fence,
        };
        self.read_admin_alert_canonical_groups_model(published)
            .await
            .map(|groups| (groups, published))
    }

    async fn load_admin_alert_canonical_groups_state(
        &self,
    ) -> Result<AdminAlertCanonicalGroupsState, ProxyError> {
        self.load_admin_alert_canonical_groups_state_pg().await
    }

    async fn start_admin_alert_canonical_groups_build(
        &self,
    ) -> Result<AdminAlertsCanonicalSnapshot, ProxyError> {
        self.start_admin_alert_canonical_groups_build_pg().await
    }

    async fn discard_admin_alert_canonical_groups_build(
        &self,
        state: &AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        self.discard_admin_alert_canonical_groups_build_pg(state).await
    }

    async fn advance_admin_alert_canonical_groups_build(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
    ) -> Result<(), ProxyError> {
        if let Some(reason) = self.admin_alerts_cache_warm_defer_reason() {
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: reason.to_string(),
            });
        }
        let state = self.load_admin_alert_canonical_groups_state().await?;
        if state.build_generation != snapshot.build_generation {
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: "groups_build_replaced".to_string(),
            });
        }
        match state.build_phase.as_str() {
            "clearing" => self.clear_admin_alert_canonical_groups_build_slot(snapshot).await,
            "copying" => self.copy_admin_alert_canonical_groups_snapshot_slice(snapshot, state).await,
            "aggregating" => self.aggregate_admin_alert_canonical_groups_partition(snapshot, state).await,
            _ => Err(ProxyError::Other("unknown canonical alert Groups build phase".to_string())),
        }
    }

    async fn clear_admin_alert_canonical_groups_build_slot(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
    ) -> Result<(), ProxyError> {
        self
            .clear_admin_alert_canonical_groups_build_slot_pg(snapshot)
            .await
    }

    async fn copy_admin_alert_canonical_groups_snapshot_slice(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        self
            .copy_admin_alert_canonical_groups_snapshot_slice_pg(snapshot, state)
            .await
    }

    async fn aggregate_admin_alert_canonical_groups_partition(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        if state.build_partition_key.is_empty() {
        self
                .select_admin_alert_canonical_groups_partition_pg(snapshot, state)
                .await;
        }
        return self
            .select_admin_alert_canonical_groups_partition(snapshot, state)
            .await
    }

    async fn finalize_admin_alert_canonical_groups_partition(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        if serde_json::from_str::<SemanticReductionProgress>(&state.build_partition_events_json)
            .is_ok()
        {
            return self
                .finalize_admin_alert_canonical_semantic_partition(snapshot, state)
                .await;
        }
        let Some((fragment_position, events)) = self
            .read_admin_alert_canonical_groups_partition_fragment(
                snapshot,
                &state.build_partition_key,
                state.build_partition_finalize_fragment_position,
            )
            .await?
        else {
            return self
                .publish_admin_alert_canonical_compat_partition(snapshot, state)
                .await;
        };
        if events.iter().any(|event| {
            matches!(
                event.alert_type.as_str(),
                ALERT_TYPE_USER_REQUEST_RATE_LIMITED | ALERT_TYPE_USER_QUOTA_EXHAUSTED
            ) && event.semantic_window.is_some()
        }) {
            return self
                .finalize_admin_alert_canonical_semantic_partition(snapshot, state)
                .await;
        }

        let current = serde_json::from_str::<CompatGroupReductionState>(
            &state.build_partition_events_json,
        )
        .ok();
        let Some(latest_event) = events.last().cloned() else {
            return Err(ProxyError::Other(
                "canonical alert group fragment cannot be empty".to_string(),
            ));
        };
        let next = CompatGroupReductionState {
            event_count: current
                .as_ref()
                .map_or(events.len() as i64, |reduction| {
                    reduction.event_count + events.len() as i64
                }),
            first_seen: current
                .as_ref()
                .map_or_else(|| events[0].occurred_at, |reduction| reduction.first_seen),
            latest_event,
        };
        let reduction_json = serde_json::to_string(&next).map_err(|error| {
            ProxyError::Other(format!("serialize canonical compat reduction state: {error}"))
        })?;
        let partition = state.build_partition_key.clone();
        self.ensure_admin_alerts_cache_warm_write_admitted()?;
        let advanced = self.sqlite_runtime()?.run_owned_immediate(SqliteOperation::AlertProjection, move |tx| {
            Box::pin(async move {
                let changed = sqlx::query(
                    r#"UPDATE observability.admin_alert_canonical_groups_state
                          SET build_partition_events_json = ?,
                              build_partition_finalize_fragment_position = ?
                        WHERE singleton = 1 AND build_generation = ?
                          AND build_projection_revision = ? AND build_phase = 'aggregating'
                          AND build_partition_key = ?
                          AND build_partition_finalize_fragment_position = ?
                          AND build_source_recent_generation = (
                              SELECT COALESCE(SUM(generation), 0)
                                FROM observability.dashboard_alert_projection_state
                          )
                          AND build_source_history_generation = (
                              SELECT COALESCE(SUM(generation), 0)
                                FROM observability.dashboard_alert_projection_history_state
                          )"#,
                )
                .bind(reduction_json)
                .bind(fragment_position + 1)
                .bind(snapshot.build_generation)
                .bind(snapshot.projection_revision)
                .bind(&partition)
                .bind(state.build_partition_finalize_fragment_position)
                .execute(&mut **tx)
                .await?;
                Ok::<_, ProxyError>(changed.rows_affected() == 1)
            })
        })
            .await?;
        if !advanced {
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: "groups_build_replaced".to_string(),
            });
        }
        self.record_admin_alerts_warm_slice();
        self.sqlite_runtime()?.record_admin_alerts_canonical_group_reduction_slice();
        Ok(())
    }

    async fn publish_admin_alert_canonical_compat_partition(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        let reduction = serde_json::from_str::<CompatGroupReductionState>(
            &state.build_partition_events_json,
        )
        .map_err(|_| {
            ProxyError::Other("canonical compat reduction state is unavailable".to_string())
        })?;
        let mut group = build_compat_group_record(std::slice::from_ref(&reduction.latest_event)).ok_or_else(|| {
            ProxyError::Other("canonical compat reduction has no latest event".to_string())
        })?;
        group.count = reduction.event_count;
        group.event_count = reduction.event_count;
        group.first_seen = reduction.first_seen;
        let payload_json = serde_json::to_string(&group)
            .map_err(|error| ProxyError::Other(format!("serialize canonical alert group: {error}")))?;
        let position = state.build_next_position;
        let payload_chunks = canonical_alert_payload_chunks(&payload_json);
        let partition = state.build_partition_key.clone();
        let expected_finalize_position = state.build_partition_finalize_fragment_position;
        let build_generation = snapshot.build_generation;
        let projection_revision = snapshot.projection_revision;
        let last_seen = group.last_seen;
        let count = group.count;
        let alert_type = group.alert_type.clone();
        let group_id = group.id.clone();
        self.ensure_admin_alerts_cache_warm_write_admitted()?;
        let finalized = self.sqlite_runtime()?.run_owned_immediate(SqliteOperation::AlertProjection, move |tx| {
            Box::pin(async move {
                for (chunk_position, payload_chunk) in payload_chunks.into_iter().enumerate() {
                    sqlx::query(
                        r#"INSERT OR REPLACE INTO observability.admin_alert_canonical_group_payload_chunks
                               (build_generation, position, chunk_position, payload_chunk)
                           VALUES (?, ?, ?, ?)"#,
                    )
                    .bind(build_generation)
                    .bind(position)
                    .bind(chunk_position as i64)
                    .bind(payload_chunk)
                    .execute(&mut **tx)
                    .await?;
                }
                sqlx::query(
                    r#"INSERT OR REPLACE INTO observability.admin_alert_canonical_groups
                           (build_generation, position, last_seen, total_count,
                            alert_type, group_id, payload_json)
                       VALUES (?, ?, ?, ?, ?, ?, ?)"#,
                )
                .bind(build_generation)
                .bind(position)
                .bind(last_seen)
                .bind(count)
                .bind(alert_type)
                .bind(group_id)
                .bind("")
                .execute(&mut **tx)
                .await?;
                let changed = sqlx::query(
                    r#"UPDATE observability.admin_alert_canonical_groups_state
                          SET build_partition_key = '', build_partition_after_key = ?,
                              build_partition_cursor_occurred_at = -9223372036854775808,
                              build_partition_cursor_row_sort_id = '',
                              build_partition_events_json = '[]',
                              build_partition_source_complete = 0,
                              build_partition_fragment_next_position = 1,
                              build_partition_finalize_fragment_position = 1,
                              build_next_position = ?
                        WHERE singleton = 1 AND build_generation = ?
                          AND build_projection_revision = ? AND build_phase = 'aggregating'
                          AND build_partition_key = ?
                          AND build_partition_finalize_fragment_position = ?
                          AND build_source_recent_generation = (
                              SELECT COALESCE(SUM(generation), 0)
                                FROM observability.dashboard_alert_projection_state
                          )
                          AND build_source_history_generation = (
                              SELECT COALESCE(SUM(generation), 0)
                                FROM observability.dashboard_alert_projection_history_state
                          )"#,
                )
                .bind(&partition)
                .bind(position + 1)
                .bind(build_generation)
                .bind(projection_revision)
                .bind(&partition)
                .bind(expected_finalize_position)
                .execute(&mut **tx)
                .await?;
                if changed.rows_affected() != 1 {
                    return Err(ProxyError::Deferred {
                        operation: "admin_alerts_cache_warm",
                        reason: "groups_build_replaced".to_string(),
                    });
                }
                Ok::<_, ProxyError>(true)
            })
        })
            .await?;
        debug_assert!(finalized);
        self.record_admin_alerts_warm_slice();
        self.sqlite_runtime()?.record_admin_alerts_canonical_group_reduction_slice();
        Ok(())
    }

    async fn finalize_admin_alert_canonical_semantic_partition(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        self.advance_admin_alert_canonical_semantic_reduction(snapshot, state)
            .await
    }

    async fn capture_admin_alert_canonical_groups_partition_slice(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        let partition = state.build_partition_key.clone();
        let mut session = self
            .begin_admin_alerts_read_session_for_operation(SqliteOperation::AdminAlertsCacheWarm)
            .await?;
        let rows_result = sqlx::query(
            "SELECT source_kind, source_id, occurred_at, row_sort_id, payload_json \
             FROM observability.admin_alert_canonical_group_events \
             WHERE build_generation = ? AND partition_key = ? \
               AND (occurred_at > ? OR (occurred_at = ? AND row_sort_id > ?)) \
             ORDER BY occurred_at ASC, row_sort_id ASC LIMIT ?",
        )
        .bind(snapshot.build_generation)
        .bind(&partition)
        .bind(state.build_partition_cursor.0)
        .bind(state.build_partition_cursor.0)
        .bind(&state.build_partition_cursor.1)
        .bind(ADMIN_ALERT_CANONICAL_GROUPS_CAPTURE_SLICE_ROWS)
        .fetch_all(&mut *session)
        .await;
        let rows = session.query(rows_result).await;
        let finish = session.finish().await;
        finish?;
        let rows = rows?;
        let complete = rows.len() < ADMIN_ALERT_CANONICAL_GROUPS_CAPTURE_SLICE_ROWS as usize;
        let next_cursor = rows
            .last()
            .map(|row| {
                Ok::<_, sqlx::Error>((
                    row.try_get::<i64, _>("occurred_at")?,
                    row.try_get::<String, _>("row_sort_id")?,
                ))
            })
            .transpose()?
            .unwrap_or_else(|| state.build_partition_cursor.clone());
        let events = rows
            .into_iter()
            .map(Self::decode_default_alert_event_projection_row)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(Self::build_alert_event_from_projection)
            .collect::<Vec<_>>();
        let fragments = canonical_alert_event_fragment_payloads(events)?;
        let fragment_position = state.build_partition_fragment_next_position;
        let fragment_count = fragments.len();
        let mut fragment_writes = Vec::with_capacity(fragment_count);
        for (offset, fragment_payload) in fragments.into_iter().enumerate() {
            let position = fragment_position + offset as i64;
            let (events_json, oversized_chunks) = match fragment_payload {
                CanonicalAlertFragmentPayload::Events(events_json) => (events_json, None),
                CanonicalAlertFragmentPayload::OversizedEventChunks(chunks) => {
                    let marker = format!(
                        r#"{{"__canonical_event_chunks":{}}}"#,
                        chunks.len()
                    );
                    (marker, Some(chunks))
                }
            };
            fragment_writes.push((position, events_json, oversized_chunks.unwrap_or_default()));
        }
        self.ensure_admin_alerts_cache_warm_write_admitted()?;
        let next_fragment_position = fragment_position + fragment_count as i64;
        let build_generation = snapshot.build_generation;
        let projection_revision = snapshot.projection_revision;
        let expected_cursor = state.build_partition_cursor.clone();
        let changed = self.sqlite_runtime()?.run_owned_immediate(SqliteOperation::AlertProjection, move |tx| {
            Box::pin(async move {
                for (position, events_json, chunks) in fragment_writes {
                    sqlx::query(
                        r#"INSERT OR REPLACE INTO observability.admin_alert_canonical_group_fragments
                               (build_generation, partition_key, position, events_json)
                           VALUES (?, ?, ?, ?)"#,
                    )
                    .bind(build_generation)
                    .bind(&partition)
                    .bind(position)
                    .bind(events_json)
                    .execute(&mut **tx)
                    .await?;
                    for (chunk_position, payload_chunk) in chunks.into_iter().enumerate() {
                        sqlx::query(
                            r#"INSERT OR REPLACE INTO observability.admin_alert_canonical_group_payload_chunks
                                   (build_generation, position, chunk_position, payload_chunk)
                               VALUES (?, ?, ?, ?)"#,
                        )
                        .bind(build_generation)
                        .bind(-position)
                        .bind(chunk_position as i64)
                        .bind(payload_chunk)
                        .execute(&mut **tx)
                        .await?;
                    }
                }
                let changed = sqlx::query(
                    r#"UPDATE observability.admin_alert_canonical_groups_state
                          SET build_partition_cursor_occurred_at = ?,
                              build_partition_cursor_row_sort_id = ?,
                              build_partition_source_complete = ?,
                              build_partition_fragment_next_position = ?
                        WHERE singleton = 1 AND build_generation = ?
                          AND build_projection_revision = ? AND build_phase = 'aggregating'
                          AND build_partition_key = ?
                          AND build_partition_cursor_occurred_at = ?
                          AND build_partition_cursor_row_sort_id = ?
                          AND build_source_recent_generation = (
                              SELECT COALESCE(SUM(generation), 0)
                                FROM observability.dashboard_alert_projection_state
                          )
                          AND build_source_history_generation = (
                              SELECT COALESCE(SUM(generation), 0)
                                FROM observability.dashboard_alert_projection_history_state
                          )"#,
                )
                .bind(next_cursor.0)
                .bind(next_cursor.1)
                .bind(complete)
                .bind(next_fragment_position)
                .bind(build_generation)
                .bind(projection_revision)
                .bind(&partition)
                .bind(expected_cursor.0)
                .bind(expected_cursor.1)
                    .execute(&mut **tx)
                    .await?;
                if changed.rows_affected() != 1 {
                    return Err(ProxyError::Deferred {
                        operation: "admin_alerts_cache_warm",
                        reason: "groups_build_replaced".to_string(),
                    });
                }
                Ok::<_, ProxyError>(true)
            })
        })
            .await?;
        debug_assert!(changed);
        self.record_admin_alerts_warm_slice();
        self.sqlite_runtime()?.record_admin_alerts_canonical_group_build_slice();
        Ok(())
    }

    async fn read_admin_alert_canonical_groups_partition_fragment(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        partition_key: &str,
        position: i64,
    ) -> Result<Option<(i64, Vec<AlertEventRecord>)>, ProxyError> {
        self
            .read_admin_alert_canonical_groups_partition_fragment_pg(
                snapshot,
                partition_key,
                position,
            )
            .await
    }

    async fn select_admin_alert_canonical_groups_partition(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        let mut session = self
            .begin_admin_alerts_read_session_for_operation(SqliteOperation::AdminAlertsCacheWarm)
            .await?;
        let result = sqlx::query_scalar::<_, String>(
            "SELECT partition_key FROM observability.admin_alert_canonical_group_events \
             WHERE build_generation = ? AND partition_key > '' AND partition_key > ? \
             ORDER BY partition_key ASC LIMIT 1",
        )
        .bind(snapshot.build_generation)
        .bind(&state.build_partition_after_key)
        .fetch_optional(&mut *session)
        .await;
        let partition = session.query(result).await?;
        let finish = session.finish().await;
        finish?;
        let Some(partition) = partition else {
            return self
                .publish_admin_alert_canonical_groups_snapshot(snapshot, state.build_next_position - 1)
                .await;
        };
        self.ensure_admin_alerts_cache_warm_write_admitted()?;
        self.sqlite_runtime()?.run_owned_immediate(SqliteOperation::AlertProjection, move |tx| {
            Box::pin(async move {
                let changed = sqlx::query(
                    r#"UPDATE observability.admin_alert_canonical_groups_state
                          SET build_partition_key = ?,
                              build_partition_cursor_occurred_at = -9223372036854775808,
                              build_partition_cursor_row_sort_id = '',
                              build_partition_events_json = '[]',
                              build_partition_source_complete = 0,
                              build_partition_fragment_next_position = 1,
                              build_partition_finalize_fragment_position = 1
                        WHERE singleton = 1 AND build_generation = ?
                          AND build_projection_revision = ? AND build_phase = 'aggregating'
                          AND build_partition_key = ''"#,
                )
                .bind(partition)
                .bind(snapshot.build_generation)
                .bind(snapshot.projection_revision)
                .execute(&mut **tx)
                .await?;
                Ok::<_, ProxyError>(changed.rows_affected() == 1)
            })
        })
            .await?
            .then_some(())
            .ok_or_else(|| ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: "groups_build_replaced".to_string(),
            })?;
        self.record_admin_alerts_warm_slice();
        self.sqlite_runtime()?.record_admin_alerts_canonical_group_build_slice();
        Ok(())
    }

    async fn publish_admin_alert_canonical_groups_snapshot(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        row_count: i64,
    ) -> Result<(), ProxyError> {
        self
            .publish_admin_alert_canonical_groups_snapshot_pg(snapshot, row_count)
            .await
    }

    pub(crate) async fn reclaim_admin_alert_canonical_groups_generations(
        &self,
    ) -> Result<bool, ProxyError> {
        self
            .reclaim_admin_alert_canonical_groups_generations_pg()
            .await
    }

    async fn reset_admin_alert_canonical_group_payload_read(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        position: i64,
    ) -> Result<(), ProxyError> {
        self
            .reset_admin_alert_canonical_group_payload_read_pg(snapshot, position)
            .await
    }

    async fn checkpoint_admin_alert_canonical_group_payload_read(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        position: i64,
        prior_chunk_position: i64,
        next_chunk_position: i64,
        chunks: Vec<(i64, String)>,
    ) -> Result<(), ProxyError> {
        self
            .checkpoint_admin_alert_canonical_group_payload_read_pg(
                snapshot,
                position,
                prior_chunk_position,
                next_chunk_position,
                chunks,
            )
            .await
    }

    async fn mark_admin_alert_canonical_group_payload_read_ready(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        position: i64,
        prior_chunk_position: i64,
    ) -> Result<(), ProxyError> {
        self
            .mark_admin_alert_canonical_group_payload_read_ready_pg(
                snapshot,
                position,
                prior_chunk_position,
            )
            .await
    }

    async fn checkpoint_admin_alert_canonical_group_payload_assembly(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        position: i64,
        prior_chunk_position: i64,
        next_chunk_position: i64,
        segment_position: i64,
        segment_payload: String,
    ) -> Result<(), ProxyError> {
        self
            .checkpoint_admin_alert_canonical_group_payload_assembly_pg(
                snapshot,
                position,
                prior_chunk_position,
                next_chunk_position,
                segment_position,
                segment_payload,
            )
            .await
    }

    async fn complete_admin_alert_canonical_group_payload(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        position: i64,
        payload: String,
    ) -> Result<(), ProxyError> {
        self
            .complete_admin_alert_canonical_group_payload_pg(snapshot, position, payload)
            .await
    }

    pub(crate) async fn clear_admin_alert_canonical_group_payload_read(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        position: i64,
    ) -> Result<(), ProxyError> {
        self
            .clear_admin_alert_canonical_group_payload_read_pg(snapshot, position)
            .await
    }

    pub(crate) async fn read_admin_alert_canonical_group_payload_chunks(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        position: i64,
        expected_chunks: Option<i64>,
    ) -> Result<String, ProxyError> {
        self
            .read_admin_alert_canonical_group_payload_chunks_pg(
                snapshot,
                position,
                expected_chunks,
            )
            .await
    }

    async fn read_admin_alert_canonical_group_payload(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        position: i64,
    ) -> Result<AlertGroupRecord, ProxyError> {
        self
            .read_admin_alert_canonical_group_payload_pg(snapshot, position)
            .await
    }

    async fn read_admin_alert_canonical_groups_model(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
    ) -> Result<PaginatedAlertGroups, ProxyError> {
        self.read_admin_alert_canonical_groups_model_pg(snapshot).await
    }
}
