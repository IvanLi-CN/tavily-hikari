impl KeyStore {
    fn decode_alert_group_projection_row(
        row: &sqlx::sqlite::SqliteRow,
    ) -> Result<AlertGroupProjectionRow, sqlx::Error> {
        Ok(AlertGroupProjectionRow {
            grouping_kind: row.try_get("grouping_kind")?,
            row_sort_id: row.try_get("row_sort_id")?,
            alert_type: row.try_get("alert_type")?,
            subject_kind: row.try_get("subject_kind")?,
            subject_id: row.try_get("subject_id")?,
            count: row.try_get("total_count")?,
            first_seen: row.try_get("first_seen")?,
            last_seen: row.try_get("last_seen")?,
            semantic_window_kind: row.try_get("semantic_window_kind")?,
            semantic_window_minutes: row.try_get("semantic_window_minutes")?,
            semantic_window_start: row.try_get("semantic_window_start")?,
            semantic_window_end: row.try_get("semantic_window_end")?,
            child_count: row.try_get("child_count")?,
        })
    }

    fn build_alert_group_records(
        groups: Vec<AlertGroupProjectionRow>,
        latest_events_by_row_sort_id: HashMap<String, AlertEventRecord>,
    ) -> Vec<AlertGroupRecord> {
        groups
            .into_iter()
            .filter_map(|group| {
                let latest_event = latest_events_by_row_sort_id.get(&group.row_sort_id)?.clone();
                let semantic_window_kind = latest_event
                    .semantic_window
                    .as_ref()
                    .map(|value| value.kind.as_str().to_string())
                    .or_else(|| group.semantic_window_kind.clone());
                let semantic_window_minutes = latest_event
                    .semantic_window
                    .as_ref()
                    .and_then(|value| value.window_minutes)
                    .or(group.semantic_window_minutes);
                Some(AlertGroupRecord {
                    id: if group.grouping_kind == "mother" {
                        semantic_mother_id_from_child(&latest_event, 0)
                    } else {
                        alert_group_id(&latest_event)
                    },
                    alert_type: group.alert_type,
                    subject_kind: group.subject_kind,
                    subject_id: group.subject_id,
                    subject_label: latest_event.subject_label.clone(),
                    user: latest_event.user.clone(),
                    token: latest_event.token.clone(),
                    key: latest_event.key.clone(),
                    job: latest_event.job.clone(),
                    request_kind: (group.grouping_kind == "compat")
                        .then(|| latest_event.request_kind.clone())
                        .flatten(),
                    count: group.count,
                    first_seen: group.first_seen,
                    last_seen: group.last_seen,
                    latest_event,
                    grouping_kind: group.grouping_kind,
                    semantic_window_kind,
                    semantic_window_minutes,
                    semantic_window_start: group.semantic_window_start,
                    semantic_window_end: group.semantic_window_end,
                    semantic_window_key: None,
                    child_count: group.child_count,
                    event_count: group.count,
                    children: Vec::new(),
                    child_events: Vec::new(),
                })
            })
            .collect()
    }
}
