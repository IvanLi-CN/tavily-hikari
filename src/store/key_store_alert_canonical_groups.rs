const ADMIN_ALERT_CANONICAL_GROUPS_READ_SLICE_ROWS: i64 = 250;
// One partition capture commits its fragments atomically with the cursor CAS,
// so it stays smaller than the source read: a batch of large event payloads
// cannot turn one owned transaction into an unbounded writer hold.
const ADMIN_ALERT_CANONICAL_GROUPS_CAPTURE_SLICE_ROWS: i64 = 25;
const ADMIN_ALERT_CANONICAL_FRAGMENT_MAX_BYTES: usize = 64 * 1024;

/// A partition whose events carry semantic windows is reduced by the semantic
/// reducer; every other partition is a compat group.
fn is_semantic_alert_event(event: &AlertEventRecord) -> bool {
    matches!(
        event.alert_type.as_str(),
        ALERT_TYPE_USER_REQUEST_RATE_LIMITED | ALERT_TYPE_USER_QUOTA_EXHAUSTED
    ) && event.semantic_window.is_some()
}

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

/// What the warm slot does with the canonical Groups snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdminAlertsCanonicalSlotAction {
    /// The published snapshot already covers the projection, so the slot serves
    /// it without staging a build, copying events, or aggregating groups.
    ServePublished,
    /// The projection wrote rows the published snapshot does not cover.
    StartBuild,
    /// A staged build owns the slot and resumes regardless of the live fence.
    ResumeBuild,
}

/// Decides the warm slot action for the canonical Groups snapshot.
///
/// The published snapshot is fenced by the projection revision its build
/// captured: every copied row has a projection revision at or below that bound.
/// A projection slice that only advances a source cursor writes no row and does
/// not bump the revision, so the bound still covers every projected row and the
/// snapshot stays current. The per-source generation counters are a projection
/// progress fence instead: they also advance for those cursor-only slices, so
/// comparing them rebuilds a full generation that cannot differ from the
/// published one.
pub(crate) fn admin_alert_canonical_groups_slot_action(
    build_generation: i64,
    active_generation: i64,
    published_projection_revision: i64,
    live_projection_revision: i64,
    resume_active: bool,
) -> AdminAlertsCanonicalSlotAction {
    if build_generation > 0 {
        return AdminAlertsCanonicalSlotAction::ResumeBuild;
    }
    if active_generation > 0
        && (resume_active || published_projection_revision == live_projection_revision)
    {
        return AdminAlertsCanonicalSlotAction::ServePublished;
    }
    AdminAlertsCanonicalSlotAction::StartBuild
}

#[derive(Debug, Clone)]
struct AdminAlertCanonicalGroupsState {
    active_generation: i64,
    active_projection_revision: i64,
    active_source_fence: (i64, i64),
    live_projection_revision: i64,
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
        self.admin_alert_canonical_groups_page_for_warm_with_resume(false)
            .await
            .map(|(groups, snapshot, _)| (groups, snapshot))
    }

    /// Advances the canonical Groups build for one warm attempt.
    ///
    /// `resume_active` is set once this attempt has staged a build. A build that
    /// publishes after the projection advanced keeps its captured fence; the
    /// caller must still receive its model so the triple can be published as
    /// stale. Without the flag the next attempt starts a fresh build instead.
    ///
    /// Returns the served model, its snapshot, and whether the slot served a
    /// published snapshot whose source fence had not advanced. Such a slot stages
    /// no build: it writes no build state and copies no events.
    pub(crate) async fn admin_alert_canonical_groups_page_for_warm_with_resume(
        &self,
        resume_active: bool,
    ) -> Result<(PaginatedAlertGroups, AdminAlertsCanonicalSnapshot, bool), ProxyError> {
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
        // Only a published generation is compared with the live fence; a staged build
        // keeps the fence it captured, so one state load serves the whole slice.
        if admin_alert_canonical_groups_slot_action(
            state.build_generation,
            state.active_generation,
            state.active_projection_revision,
            state.live_projection_revision,
            resume_active,
        ) == AdminAlertsCanonicalSlotAction::ServePublished
        {
            let snapshot = AdminAlertsCanonicalSnapshot {
                build_generation: state.active_generation,
                projection_revision: state.active_projection_revision,
                source_fence: state.active_source_fence,
            };
            let groups = self
                .read_admin_alert_canonical_groups_model(snapshot)
                .await?;
            return Ok((groups, snapshot, !resume_active));
        }

        // A staged snapshot keeps the fence captured when the build started. The
        // projection advances its generation on every committed slice, so resetting
        // the build here would restart it under any steady traffic and never let it
        // reach `copying`. The warm controller records the live fence when it
        // publishes the triple; readers serve this snapshot as stale until a later
        // warm publishes a triple built from a newer fence. The build itself is
        // allowed to finish so its fenced rows stay consistent with the revision
        // recorded at build start.
        //
        // Coverage gates only a *new* snapshot: it proves the projection had no
        // unprojected rows when the revision was captured. A build that already
        // captured its revision is fenced by that revision, so later projection
        // advances (including a retention prune that marks every source stale)
        // must not starve it.
        let snapshot = if state.build_generation > 0 {
            AdminAlertsCanonicalSnapshot {
                build_generation: state.build_generation,
                projection_revision: state.build_projection_revision,
                source_fence: state.build_source_fence,
            }
        } else {
            self.prepare_admin_alerts_canonical_warm().await?;
            self.start_admin_alert_canonical_groups_build().await?
        };
        // The slice already loaded the state; hand it over instead of reading the
        // same row again. A newly started build has no loaded state yet.
        let state = if state.build_generation == snapshot.build_generation {
            state
        } else {
            self.load_admin_alert_canonical_groups_state().await?
        };
        self.advance_admin_alert_canonical_groups_build(snapshot, state)
            .await?;
        let state = self.load_admin_alert_canonical_groups_state().await?;
        if state.build_generation > 0 {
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
        let groups = self
            .read_admin_alert_canonical_groups_model(published)
            .await?;
        Ok((groups, published, false))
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
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        if let Some(reason) = self.admin_alerts_cache_warm_defer_reason() {
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: reason.to_string(),
            });
        }
        if state.build_generation != snapshot.build_generation {
            return Err(ProxyError::Deferred {
                operation: "admin_alerts_cache_warm",
                reason: "groups_build_replaced".to_string(),
            });
        }
        match state.build_phase.as_str() {
            "clearing" => self.clear_admin_alert_canonical_groups_build_slot(snapshot).await,
            "copying" => self.copy_admin_alert_canonical_groups_snapshot_slice(snapshot, state).await,
            // A selected partition is captured and then reduced one fragment per slice. Only
            // an empty partition key asks for the next partition; re-selecting a partition that
            // is already in flight fails its `build_partition_key = ''` CAS and would defer the
            // build forever.
            "aggregating" => {
                if state.build_partition_key.is_empty() {
                    self.aggregate_admin_alert_canonical_groups_partition(snapshot, state)
                        .await
                } else if !state.build_partition_source_complete {
                    self.capture_admin_alert_canonical_groups_partition_slice(snapshot, state)
                        .await
                } else {
                    self.finalize_admin_alert_canonical_groups_partition(snapshot, state)
                        .await
                }
            }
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
        self
            .select_admin_alert_canonical_groups_partition_pg(snapshot, state)
            .await
    }

    async fn capture_admin_alert_canonical_groups_partition_slice(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        self
            .capture_admin_alert_canonical_groups_partition_slice_pg(snapshot, state)
            .await
    }

    async fn finalize_admin_alert_canonical_groups_partition(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        self
            .finalize_admin_alert_canonical_groups_partition_pg(snapshot, state)
            .await
    }

    async fn finalize_admin_alert_canonical_semantic_partition(
        &self,
        snapshot: AdminAlertsCanonicalSnapshot,
        state: AdminAlertCanonicalGroupsState,
    ) -> Result<(), ProxyError> {
        self.advance_admin_alert_canonical_semantic_reduction(snapshot, state)
            .await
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
