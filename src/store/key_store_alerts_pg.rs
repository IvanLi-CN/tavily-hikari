/// PostgreSQL branches of the alert readers.
///
/// The SQLite implementations stay in `key_store_alerts.rs` and keep serving the request path
/// until the cutover wave; these variants are reachable only through the attached PostgreSQL
/// pool. Both branches build their SQL from the same dialect-aware CTE helpers, so the query
/// text stays single-sourced.
impl KeyStore {
    /// PostgreSQL twin of [`Self::decode_alert_group_projection_row`].
    fn decode_alert_group_projection_row_pg(
        row: &sqlx::postgres::PgRow,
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

    /// PostgreSQL branch of the filtered projection page. The dialect-aware CTE builder supplies
    /// the JSONB rewrite and `$n` placeholders, so the SQL body stays single-sourced with SQLite.
    ///
    /// The SQLite path additionally refreshes projection coverage before reading; that step
    /// maintains SQLite projection state and has no PostgreSQL counterpart yet, so this branch
    /// reads whatever the projection writer has already produced.
    #[allow(clippy::too_many_arguments)]
    async fn fetch_admin_alert_events_page_pg(
        &self,
        alert_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        user_id: Option<&str>,
        token_id: Option<&str>,
        key_id: Option<&str>,
        request_kinds: &[String],
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertEvents, ProxyError> {
        let filters = self.retain_alert_filters(AlertEventFilters {
            alert_type,
            since,
            until,
            user_id,
            token_id,
            key_id,
            request_kinds,
        });
        let page = page.max(1);
        let per_page = per_page.clamp(1, 100);
        let offset = (page - 1) * per_page;
        let request_kind_expr = "COALESCE(NULLIF(TRIM(request_kind_key), ''), 'unknown')";
        let mut session = self.begin_pg_read_session().await?;

        let mut count = AlertSql::new();
        Self::push_projected_alert_events_cte_any(&mut count, filters);
        count.push(" SELECT COUNT(*) FROM alerts WHERE 1 = 1");
        Self::push_alert_request_kind_filter_any(&mut count, request_kind_expr, filters.request_kinds);
        let total = count
            .into_postgres()
            .expect("postgres alert builder")
            .build_query_scalar::<i64>()
            .fetch_one(&mut *session.connection())
            .await?;

        let mut query = AlertSql::new();
        Self::push_projected_alert_events_cte_any(&mut query, filters);
        query.push(" SELECT * FROM alerts WHERE 1 = 1");
        Self::push_alert_request_kind_filter_any(&mut query, request_kind_expr, filters.request_kinds);
        query.push(" ORDER BY occurred_at DESC, row_sort_id DESC LIMIT ");
        query.push_bind(per_page);
        query.push(" OFFSET ");
        query.push_bind(offset);
        let rows = query
            .into_postgres()
            .expect("postgres alert builder")
            .build()
            .fetch_all(&mut *session.connection())
            .await?;
        session.finish().await?;
        let items = rows
            .into_iter()
            .map(Self::decode_alert_event_projection_row_pg)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(Self::build_alert_event_from_projection)
            .collect();
        Ok(PaginatedAlertEvents {
            items,
            total,
            page,
            per_page,
        })
    }

    /// PostgreSQL branch of the canonical-snapshot page. One repeatable-read transaction keeps
    /// the total and the page on the same canonical build, matching the SQLite read session.
    async fn fetch_admin_alert_events_page_for_canonical_snapshot_pg(
        &self,
        build_generation: i64,
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertEvents, ProxyError> {
        let page = page.max(1);
        let per_page = per_page.clamp(1, 100);
        let offset = (page - 1) * per_page;
        let retention_since = self.alert_projection_retention_since();
        let mut session = self.begin_pg_read_session().await?;
        let total = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM observability.admin_alert_canonical_group_events \
             WHERE build_generation = $1 AND occurred_at >= $2",
        )
        .bind(build_generation)
        .bind(retention_since)
        .fetch_one(&mut *session.connection())
        .await?;
        let rows = sqlx::query(
            "SELECT source_kind, source_id, occurred_at, row_sort_id, payload_json \
             FROM observability.admin_alert_canonical_group_events \
             WHERE build_generation = $1 AND occurred_at >= $2 \
             ORDER BY occurred_at DESC, row_sort_id DESC LIMIT $3 OFFSET $4",
        )
        .bind(build_generation)
        .bind(retention_since)
        .bind(per_page)
        .bind(offset)
        .fetch_all(&mut *session.connection())
        .await?;
        session.finish().await?;
        let items = rows
            .into_iter()
            .map(Self::decode_default_alert_event_projection_row_pg)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(Self::build_alert_event_from_projection)
            .collect();
        Ok(PaginatedAlertEvents {
            items,
            total,
            page,
            per_page,
        })
    }

    /// PostgreSQL twin of [`Self::decode_default_alert_event_projection_row`]; the canonical
    /// relations keep the same column names, so only the row type changes.
    fn decode_default_alert_event_projection_row_pg(
        row: sqlx::postgres::PgRow,
    ) -> Result<AlertEventProjectionRow, ProxyError> {
        let payload_json = row.try_get::<String, _>("payload_json")?;
        let mut projection = serde_json::from_str::<AlertEventProjectionRow>(&payload_json)
            .map_err(|_| ProxyError::Other("invalid alert projection payload".to_string()))?;
        projection.source_kind = row.try_get("source_kind")?;
        projection.source_id = row.try_get("source_id")?;
        projection.row_sort_id = row.try_get("row_sort_id")?;
        projection.occurred_at = row.try_get("occurred_at")?;
        Ok(projection)
    }

    /// PostgreSQL twin of [`Self::decode_alert_event_projection_row`]. The projection relation
    /// keeps the SQLite column aliases, so only the row type and the boolean encoding differ:
    /// `counts_business_quota` is stored as `bigint` in the PG baseline.
    fn decode_alert_event_projection_row_pg(
        row: sqlx::postgres::PgRow,
    ) -> Result<AlertEventProjectionRow, sqlx::Error> {
        Ok(AlertEventProjectionRow {
            source_kind: row.try_get("source_kind")?,
            source_id: row.try_get("source_id")?,
            row_sort_id: row.try_get("row_sort_id")?,
            alert_type: row.try_get("alert_type")?,
            occurred_at: row.try_get("occurred_at")?,
            token_id: row.try_get("token_id")?,
            key_id: row.try_get("key_id")?,
            request_log_id: row.try_get("request_log_id")?,
            method: row.try_get("method")?,
            path: row.try_get("path")?,
            query: row.try_get("query")?,
            request_kind_key: row.try_get("request_kind_key")?,
            request_kind_label: row.try_get("request_kind_label")?,
            request_kind_detail: row.try_get("request_kind_detail")?,
            result_status: row.try_get("result_status")?,
            failure_kind: row.try_get("failure_kind")?,
            error_message: row.try_get("error_message")?,
            counts_business_quota: row
                .try_get::<Option<i64>, _>("counts_business_quota")?
                .map(|value| value != 0),
            user_id: row.try_get("user_id")?,
            user_display_name: row.try_get("user_display_name")?,
            user_username: row.try_get("user_username")?,
            reason_code: row.try_get("reason_code")?,
            reason_summary: row.try_get("reason_summary")?,
            reason_detail: row.try_get("reason_detail")?,
            job_id: row.try_get("job_id")?,
            job_type: row.try_get("job_type")?,
            job_trigger_source: row.try_get("job_trigger_source")?,
            job_status: row.try_get("job_status")?,
            job_attempt: row.try_get("job_attempt")?,
            job_message: row.try_get("job_message")?,
            job_queued_at: row.try_get("job_queued_at")?,
            job_started_at: row.try_get("job_started_at")?,
            job_finished_at: row.try_get("job_finished_at")?,
        })
    }
}

impl KeyStore {
    /// PostgreSQL branch of the admin alert groups page. One repeatable-read session covers the
    /// count, the page, the latest event per group, and the mother-group population, so the page
    /// cannot mix projection generations.
    async fn fetch_admin_alert_groups_page_pg(
        &self,
        filters: AlertEventFilters<'_>,
        page: i64,
        per_page: i64,
    ) -> Result<PaginatedAlertGroups, ProxyError> {
        let page = page.max(1);
        let per_page = per_page.clamp(1, 100);
        let mut session = self.begin_pg_read_session().await?;
        let (items, total) = self
            .fetch_alert_group_projection_page_in_pg_session(&mut session, filters, page, per_page)
            .await?;
        session.finish().await?;
        Ok(PaginatedAlertGroups {
            items,
            total,
            page,
            per_page,
        })
    }

    /// Grouped page and its total over one caller-owned snapshot.
    ///
    /// The recent-alerts summary and the admin page both read it, so a summary sees the count and
    /// the page from one projection generation instead of two.
    async fn fetch_alert_group_projection_page_in_pg_session(
        &self,
        session: &mut crate::store::PgReadSession,
        filters: AlertEventFilters<'_>,
        page: i64,
        per_page: i64,
    ) -> Result<(Vec<AlertGroupRecord>, i64), ProxyError> {
        let page = page.max(1);
        let per_page = per_page.clamp(1, 100);
        let offset = (page - 1) * per_page;

        let mut count = AlertSql::new();
        Self::push_projected_alert_groups_cte_any(&mut count, filters);
        count.push(" SELECT COUNT(*) FROM grouped_alerts");
        let total = count
            .into_postgres()
            .expect("postgres alert builder")
            .build_query_scalar::<i64>()
            .fetch_one(&mut *session.connection())
            .await?;

        let mut query = AlertSql::new();
        Self::push_projected_alert_groups_cte_any(&mut query, filters);
        query.push(" SELECT * FROM grouped_alerts");
        query.push(
            " ORDER BY last_seen DESC, total_count DESC, alert_type DESC, row_sort_id DESC LIMIT ",
        );
        query.push_bind(per_page);
        query.push(" OFFSET ");
        query.push_bind(offset);
        let rows = query
            .into_postgres()
            .expect("postgres alert builder")
            .build()
            .fetch_all(&mut *session.connection())
            .await?;
        let groups = rows
            .iter()
            .map(Self::decode_alert_group_projection_row_pg)
            .collect::<Result<Vec<_>, _>>()?;

        let latest_events = self
            .fetch_group_latest_events_in_pg_session(filters, &groups, &mut *session)
            .await?;
        let page_items = Self::build_alert_group_records(groups, latest_events);
        let items = self
            .populate_selected_mother_groups_in_pg_session(filters, page_items, &mut *session)
            .await?;
        Ok((items, total))
    }

    /// Source totals for the recent-alerts summary, over the caller's snapshot.
    ///
    /// Source totals for the recent-alerts summary, over the caller's snapshot. Both counts read
    /// the window index directly; the type counter parses each payload once for its single
    /// member, and the filter and GROUP BY repeat the same expression so PostgreSQL evaluates it
    /// once per row.
    async fn fetch_recent_alert_source_counts_pg(
        session: &mut sqlx::PgConnection,
        filters: AlertEventFilters<'_>,
    ) -> Result<(i64, Vec<(String, i64)>), ProxyError> {
        const ALERT_TYPE: &str = "jsonb_extract_path_text(payload_json::jsonb, 'alert_type')";
        let since = filters.since.ok_or_else(|| {
            ProxyError::Other("recent alert summary needs a lower window bound".to_string())
        })?;
        let total_events = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM observability.dashboard_alert_projection_events \
             WHERE occurred_at >= $1",
        )
        .bind(since)
        .fetch_one(&mut *session)
        .await?;
        let counts_sql = format!(
            "SELECT {ALERT_TYPE} AS alert_type, COUNT(*) AS count \
               FROM observability.dashboard_alert_projection_events \
              WHERE occurred_at >= $1 \
                AND COALESCE(NULLIF(TRIM({ALERT_TYPE}), ''), '') <> '' \
              GROUP BY {ALERT_TYPE}"
        );
        let count_rows = sqlx::query_as::<_, (String, i64)>(&counts_sql)
            .bind(since)
            .fetch_all(&mut *session)
            .await?;
        Ok((total_events, count_rows))
    }

    /// PostgreSQL twin of [`Self::fetch_projected_group_latest_events_in_admin_session`].
    async fn fetch_group_latest_events_in_pg_session(
        &self,
        filters: AlertEventFilters<'_>,
        groups: &[AlertGroupProjectionRow],
        session: &mut crate::store::PgReadSession,
    ) -> Result<HashMap<String, AlertEventRecord>, ProxyError> {
        if groups.is_empty() {
            return Ok(HashMap::new());
        }
        let mut query = AlertSql::new();
        Self::push_projected_alert_events_cte_any(&mut query, filters);
        query.push(" SELECT * FROM alerts WHERE row_sort_id IN (");
        {
            let mut separated = query.push("").separated(", ");
            for group in groups {
                separated.push_bind(group.row_sort_id.as_str());
            }
        }
        query.push(")");
        let rows = query
            .into_postgres()
            .expect("postgres alert builder")
            .build()
            .fetch_all(&mut *session.connection())
            .await?;
        let mut events_by_row_sort_id = HashMap::new();
        for row in rows {
            let decoded = Self::decode_alert_event_projection_row_pg(row)?;
            let row_sort_id = decoded.row_sort_id.clone();
            if let Some(event) = Self::build_alert_event_from_projection(decoded) {
                events_by_row_sort_id.insert(row_sort_id, event);
            }
        }
        Ok(events_by_row_sort_id)
    }

    /// PostgreSQL twin of [`Self::populate_selected_projected_mother_groups_in_admin_session`].
    async fn populate_selected_mother_groups_in_pg_session(
        &self,
        filters: AlertEventFilters<'_>,
        groups: Vec<AlertGroupRecord>,
        session: &mut crate::store::PgReadSession,
    ) -> Result<Vec<AlertGroupRecord>, ProxyError> {
        if groups.is_empty() {
            return Ok(groups);
        }
        let selected_mother_keys = groups
            .iter()
            .filter(|group| group.grouping_kind == "mother")
            .map(|group| {
                (
                    group.alert_type.clone(),
                    group.subject_kind.clone(),
                    group.subject_id.clone(),
                    group.first_seen,
                    group.last_seen,
                )
            })
            .collect::<HashSet<_>>();
        let selected_subjects = selected_mother_keys.iter().cloned().collect::<Vec<_>>();
        if selected_subjects.is_empty() {
            return Ok(groups);
        }

        let subject_kind_sql = Self::alert_subject_kind_sql("alerts");
        let subject_id_sql = Self::alert_subject_id_sql("alerts");
        let mut query = AlertSql::new();
        Self::push_projected_alert_events_cte_any(&mut query, filters);
        query.push(" SELECT * FROM alerts WHERE 1 = 1");
        Self::push_alert_request_kind_filter_any(
            &mut query,
            "COALESCE(NULLIF(TRIM(request_kind_key), ''), 'unknown')",
            filters.request_kinds,
        );
        query.push(" AND (");
        {
            let mut separated = query.push("").separated(" OR ");
            for (alert_type, subject_kind, subject_id, first_seen, last_seen) in
                &selected_subjects
            {
                separated.push("(");
                separated
                    .push_unseparated("alerts.alert_type = ")
                    .push_bind_unseparated(alert_type);
                separated.push_unseparated(" AND ");
                separated
                    .push_unseparated(subject_kind_sql.as_str())
                    .push_unseparated(" = ")
                    .push_bind_unseparated(subject_kind);
                separated.push_unseparated(" AND ");
                separated
                    .push_unseparated(subject_id_sql.as_str())
                    .push_unseparated(" = ")
                    .push_bind_unseparated(subject_id);
                separated
                    .push_unseparated(" AND alerts.occurred_at >= ")
                    .push_bind_unseparated(*first_seen);
                separated
                    .push_unseparated(" AND alerts.occurred_at <= ")
                    .push_bind_unseparated(*last_seen);
                separated.push_unseparated(")");
            }
        }
        query.push(") ORDER BY occurred_at DESC, row_sort_id DESC");
        let rows = query
            .into_postgres()
            .expect("postgres alert builder")
            .build()
            .fetch_all(&mut *session.connection())
            .await?;
        let all_events = rows
            .into_iter()
            .map(Self::decode_alert_event_projection_row_pg)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(Self::build_alert_event_from_projection)
            .collect::<Vec<_>>();
        let mut groups_by_mother_key = build_group_records_from_events(all_events)
            .top_level_items
            .into_iter()
            .filter_map(|group| {
                if group.grouping_kind != "mother" {
                    return None;
                }
                let key = (
                    group.alert_type.clone(),
                    group.subject_kind.clone(),
                    group.subject_id.clone(),
                    group.first_seen,
                    group.last_seen,
                );
                selected_mother_keys.contains(&key).then_some((key, group))
            })
            .collect::<HashMap<_, _>>();

        Ok(groups
            .into_iter()
            .map(|group| {
                if group.grouping_kind != "mother" {
                    return group;
                }
                let key = (
                    group.alert_type.clone(),
                    group.subject_kind.clone(),
                    group.subject_id.clone(),
                    group.first_seen,
                    group.last_seen,
                );
                groups_by_mother_key.remove(&key).unwrap_or(group)
            })
            .collect())
    }

    /// PostgreSQL twin of the SQLite source CTE selector.
    fn push_alert_events_for_source_cte_any<'a>(
        query: &mut AlertSql<'a>,
        filters: AlertEventFilters<'a>,
        source: &AlertReadSource,
    ) {
        match source {
            AlertReadSource::Raw => Self::push_alert_events_cte_any(query, filters),
            AlertReadSource::Projected => {
                Self::push_projected_alert_events_cte_any(query, filters)
            }
        }
    }

    /// Facet aggregation for the admin alert catalog, read straight from PostgreSQL.
    async fn fetch_alert_catalog_from_source_pg(
        &self,
        source: AlertReadSource,
    ) -> Result<AlertCatalog, ProxyError> {
        let filters = self.retain_alert_filters(AlertEventFilters {
            alert_type: None,
            since: None,
            until: None,
            user_id: None,
            token_id: None,
            key_id: None,
            request_kinds: &[],
        });
        let mut session = self.begin_pg_read_session().await?;

        let mut request_kinds = AlertSql::new();
        Self::push_alert_events_for_source_cte_any(&mut request_kinds, filters, &source);
        request_kinds.push(
            " SELECT request_kind_key AS key, \
                MIN(request_kind_label) AS label, \
                COUNT(*) AS count \
              FROM alerts \
              WHERE COALESCE(NULLIF(TRIM(request_kind_key), ''), '') <> '' \
                AND COALESCE(NULLIF(TRIM(request_kind_key), ''), 'unknown') <> 'unknown' \
              GROUP BY request_kind_key \
              ORDER BY count DESC, label ASC, key ASC",
        );
        let request_kind_rows = request_kinds
            .into_postgres()
            .expect("postgres alert builder")
            .build_query_as::<(String, Option<String>, i64)>()
            .fetch_all(&mut *session.connection())
            .await?;
        let request_kind_options = request_kind_rows
            .into_iter()
            .map(|(key, label, count)| TokenRequestKindOption {
                label: label.unwrap_or_else(|| key.clone()),
                protocol_group: token_request_kind_protocol_group(&key).to_string(),
                billing_group: token_request_kind_billing_group(&key).to_string(),
                key,
                count,
            })
            .collect();

        let users = self
            .alert_catalog_facet_options_pg(&mut session, filters, &source, r#" SELECT user_id AS value, COALESCE(NULLIF(TRIM(user_display_name), ''), NULLIF(TRIM(user_username), ''), user_id) AS label, COUNT(*) AS count FROM alerts WHERE user_id IS NOT NULL GROUP BY user_id, label ORDER BY count DESC, label ASC, value ASC"#)
            .await?;
        let tokens = self
            .alert_catalog_facet_options_pg(&mut session, filters, &source, r#" SELECT token_id AS value, token_id AS label, COUNT(*) AS count FROM alerts WHERE token_id IS NOT NULL GROUP BY token_id ORDER BY count DESC, label ASC, value ASC"#)
            .await?;
        let keys = self
            .alert_catalog_facet_options_pg(&mut session, filters, &source, r#" SELECT key_id AS value, key_id AS label, COUNT(*) AS count FROM alerts WHERE key_id IS NOT NULL GROUP BY key_id ORDER BY count DESC, label ASC, value ASC"#)
            .await?;

        let mut types_query = AlertSql::new();
        Self::push_alert_events_for_source_cte_any(&mut types_query, filters, &source);
        types_query.push(
            " SELECT alert_type AS value, COUNT(*) AS count \
              FROM alerts \
              WHERE COALESCE(NULLIF(TRIM(alert_type), ''), '') <> '' \
              GROUP BY alert_type",
        );
        let type_rows = types_query
            .into_postgres()
            .expect("postgres alert builder")
            .build_query_as::<(String, i64)>()
            .fetch_all(&mut *session.connection())
            .await?;
        session.finish().await?;

        let mut counts_by_type = default_alert_type_counts();
        let index_by_type: HashMap<String, usize> = counts_by_type
            .iter()
            .enumerate()
            .map(|(index, item)| (item.alert_type.clone(), index))
            .collect();
        for (alert_type, count) in type_rows {
            if let Some(index) = index_by_type.get(&alert_type).copied() {
                counts_by_type[index].count = count;
            }
        }

        Ok(AlertCatalog {
            retention_days: ALERT_PROJECTION_RETENTION_DAYS,
            types: counts_by_type
                .into_iter()
                .map(|value| LogFacetOption {
                    value: value.alert_type,
                    count: value.count,
                })
                .collect(),
            request_kind_options,
            users,
            tokens,
            keys,
        })
    }

    async fn alert_catalog_facet_options_pg(
        &self,
        session: &mut crate::store::PgReadSession,
        filters: AlertEventFilters<'_>,
        source: &AlertReadSource,
        sql: &'static str,
    ) -> Result<Vec<AlertFacetOption>, ProxyError> {
        let mut query = AlertSql::new();
        Self::push_alert_events_for_source_cte_any(&mut query, filters, source);
        query.push(sql);
        let rows = query
            .into_postgres()
            .expect("postgres alert builder")
            .build_query_as::<(String, String, i64)>()
            .fetch_all(&mut *session.connection())
            .await?;
        Ok(rows
            .into_iter()
            .map(|(value, label, count)| AlertFacetOption {
                value,
                label,
                count,
            })
            .collect())
    }
}
