const ANNOUNCEMENT_ID_ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";
const ANNOUNCEMENT_CONTENT_MAX_LEN: usize = 4200;
const ANNOUNCEMENT_TITLE_MAX_LEN: usize = 120;

struct ParsedAnnouncementContent {
    title_markdown: Option<String>,
    body_markdown: String,
}

fn normalize_announcement_newlines(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

fn normalize_announcement_content(value: &str) -> Result<String, ProxyError> {
    let normalized = normalize_announcement_newlines(value);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(ProxyError::Other("content is required".to_string()));
    }
    if trimmed.chars().count() > ANNOUNCEMENT_CONTENT_MAX_LEN {
        return Err(ProxyError::Other("content is too long".to_string()));
    }
    Ok(trimmed.to_string())
}

fn parse_atx_heading(line: &str) -> Option<String> {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    if indent > 3 {
        return None;
    }
    let trimmed = &line[indent..];
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let rest = rest.trim_start_matches([' ', '\t']);
    let title = rest
        .trim()
        .trim_end_matches('#')
        .trim_end()
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }
    Some(title)
}

fn is_setext_underline(line: &str) -> bool {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    if indent > 3 {
        return false;
    }
    let trimmed = line[indent..].trim();
    if trimmed.is_empty() {
        return false;
    }
    if !trimmed.chars().all(|c| c == '=' || c == '-') {
        return false;
    }
    matches!(trimmed.chars().next(), Some('=') | Some('-'))
}

fn parse_announcement_content(value: &str) -> ParsedAnnouncementContent {
    let normalized = normalize_announcement_newlines(value);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return ParsedAnnouncementContent {
            title_markdown: None,
            body_markdown: String::new(),
        };
    }

    let lines: Vec<&str> = trimmed.split('\n').collect();
    let mut first_non_empty_index = 0;
    while first_non_empty_index < lines.len() && lines[first_non_empty_index].trim().is_empty() {
        first_non_empty_index += 1;
    }
    if first_non_empty_index >= lines.len() {
        return ParsedAnnouncementContent {
            title_markdown: None,
            body_markdown: String::new(),
        };
    }

    if let Some(title_markdown) = parse_atx_heading(lines[first_non_empty_index]) {
        return ParsedAnnouncementContent {
            title_markdown: Some(title_markdown),
            body_markdown: lines[first_non_empty_index + 1..]
                .join("\n")
                .trim()
                .to_string(),
        };
    }

    if first_non_empty_index + 1 < lines.len()
        && !lines[first_non_empty_index].trim().is_empty()
        && is_setext_underline(lines[first_non_empty_index + 1])
    {
        return ParsedAnnouncementContent {
            title_markdown: Some(lines[first_non_empty_index].trim().to_string()),
            body_markdown: lines[first_non_empty_index + 2..]
                .join("\n")
                .trim()
                .to_string(),
        };
    }

    ParsedAnnouncementContent {
        title_markdown: None,
        body_markdown: trimmed.to_string(),
    }
}

fn normalize_announcement_display(value: &str) -> Result<String, ProxyError> {
    let normalized = value.trim().to_ascii_lowercase();
    if !is_supported_announcement_display(&normalized) {
        return Err(ProxyError::Other(
            "unsupported announcement display kind".to_string(),
        ));
    }
    Ok(normalized)
}

fn normalize_announcement_mutation(
    input: AnnouncementMutation,
) -> Result<AnnouncementMutation, ProxyError> {
    let display_kind = normalize_announcement_display(&input.display_kind)?;
    let content = normalize_announcement_content(&input.content)?;
    let parsed = parse_announcement_content(&content);

    if let Some(title) = parsed.title_markdown.as_ref()
        && title.chars().count() > ANNOUNCEMENT_TITLE_MAX_LEN
    {
        return Err(ProxyError::Other(
            "announcement title is too long".to_string(),
        ));
    }

    if display_kind == ANNOUNCEMENT_DISPLAY_MODAL {
        if parsed.title_markdown.is_none() {
            return Err(ProxyError::Other(
                "content must start with a markdown title".to_string(),
            ));
        }
        if parsed.body_markdown.is_empty() {
            return Err(ProxyError::Other(
                "modal announcements require body content after the leading title".to_string(),
            ));
        }
    }

    Ok(AnnouncementMutation {
        content,
        display_kind,
    })
}

fn announcement_from_row<'r, R>(row: &'r R) -> Result<Announcement, sqlx::Error>
where
    R: sqlx::Row,
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    String: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    i64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    Option<i64>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    Ok(Announcement {
        id: row.try_get("id")?,
        content: row.try_get("content")?,
        display_kind: row.try_get("display_kind")?,
        status: row.try_get("status")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        published_at: row.try_get("published_at")?,
        archived_at: row.try_get("archived_at")?,
    })
}

impl KeyStore {

    fn new_announcement_id() -> String {
        random_string(ANNOUNCEMENT_ID_ALPHABET, 8)
    }

    async fn insert_announcement_with_status(
        &self,
        input: AnnouncementMutation,
        status: &str,
        now: i64,
    ) -> Result<Announcement, ProxyError> {
        let input = normalize_announcement_mutation(input)?;
        let published_at = (status == ANNOUNCEMENT_STATUS_PUBLISHED).then_some(now);
        loop {
            let id = Self::new_announcement_id();
            let res = sqlx::query(
                r#"
                INSERT INTO core.announcements (
                    id, content, display_kind, status,
                    created_at, updated_at, published_at, archived_at
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, NULL)
                "#,
            )
            .bind(&id)
            .bind(&input.content)
            .bind(&input.display_kind)
            .bind(status)
            .bind(now)
            .bind(now)
            .bind(published_at)
            .execute(self.pg()?)
            .await;

            match res {
                Ok(_) => {
                    return Ok(Announcement {
                        id,
                        content: input.content,
                        display_kind: input.display_kind,
                        status: status.to_string(),
                        created_at: now,
                        updated_at: now,
                        published_at,
                        archived_at: None,
                    });
                }
                Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => continue,
                Err(err) => return Err(ProxyError::Database(err)),
            }
        }
    }

    pub(crate) async fn create_announcement(
        &self,
        input: AnnouncementMutation,
    ) -> Result<Announcement, ProxyError> {
        self.insert_announcement_with_status(
            input,
            ANNOUNCEMENT_STATUS_DRAFT,
            self.backend_time.now_ts(),
        )
        .await
    }

    pub(crate) async fn list_announcements(&self) -> Result<Vec<Announcement>, ProxyError> {
        let rows = sqlx::query(
            r#"
            SELECT id, content, display_kind, status, created_at, updated_at, published_at, archived_at
              FROM core.announcements
             ORDER BY
               CASE status
                 WHEN 'published' THEN 0
                 WHEN 'draft' THEN 1
                 ELSE 2
               END,
               COALESCE(published_at, updated_at, created_at) DESC,
               id DESC
            "#,
        )
        .try_map(|row| announcement_from_row(&row))
        .fetch_all(self.pg()?)
        .await?;
        Ok(rows)
    }

    pub(crate) async fn update_announcement(
        &self,
        id: &str,
        input: AnnouncementMutation,
    ) -> Result<Option<Announcement>, ProxyError> {
        let input = normalize_announcement_mutation(input)?;
        let now = self.backend_time.now_ts();
        self.update_announcement_pg(id, input, now).await
    }

    async fn update_announcement_pg(
        &self,
        id: &str,
        input: AnnouncementMutation,
        now: i64,
    ) -> Result<Option<Announcement>, ProxyError> {
        let mut tx = self.pg()?.begin().await?;
        let existing = sqlx::query(
            r#"
            SELECT id, content, display_kind, status, created_at, updated_at, published_at, archived_at
              FROM core.announcements
             WHERE id = $1
            "#,
        )
        .bind(id)
        .try_map(|row| announcement_from_row(&row))
        .fetch_optional(&mut *tx)
        .await?;

        let Some(existing) = existing else {
            tx.rollback().await?;
            return Ok(None);
        };

        if existing.status == ANNOUNCEMENT_STATUS_PUBLISHED {
            sqlx::query(
                r#"UPDATE core.announcements
                      SET status = $1, updated_at = $2, archived_at = $3
                    WHERE id = $4"#,
            )
            .bind(ANNOUNCEMENT_STATUS_ARCHIVED)
            .bind(now)
            .bind(now)
            .bind(id)
            .execute(&mut *tx)
            .await?;

            loop {
                let new_id = Self::new_announcement_id();
                let res = sqlx::query(
                    r#"
                    INSERT INTO core.announcements (
                        id, content, display_kind, status,
                        created_at, updated_at, published_at, archived_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, NULL)
                    "#,
                )
                .bind(&new_id)
                .bind(&input.content)
                .bind(&input.display_kind)
                .bind(ANNOUNCEMENT_STATUS_PUBLISHED)
                .bind(now)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await;

                match res {
                    Ok(_) => {
                        tx.commit().await?;
                        return Ok(Some(Announcement {
                            id: new_id,
                            content: input.content,
                            display_kind: input.display_kind,
                            status: ANNOUNCEMENT_STATUS_PUBLISHED.to_string(),
                            created_at: now,
                            updated_at: now,
                            published_at: Some(now),
                            archived_at: None,
                        }));
                    }
                    Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => continue,
                    Err(err) => return Err(ProxyError::Database(err)),
                }
            }
        }

        if existing.status == ANNOUNCEMENT_STATUS_ARCHIVED {
            loop {
                let new_id = Self::new_announcement_id();
                let res = sqlx::query(
                    r#"
                    INSERT INTO core.announcements (
                        id, content, display_kind, status,
                        created_at, updated_at, published_at, archived_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, NULL, NULL)
                    "#,
                )
                .bind(&new_id)
                .bind(&input.content)
                .bind(&input.display_kind)
                .bind(ANNOUNCEMENT_STATUS_DRAFT)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await;

                match res {
                    Ok(_) => {
                        tx.commit().await?;
                        return Ok(Some(Announcement {
                            id: new_id,
                            content: input.content,
                            display_kind: input.display_kind,
                            status: ANNOUNCEMENT_STATUS_DRAFT.to_string(),
                            created_at: now,
                            updated_at: now,
                            published_at: None,
                            archived_at: None,
                        }));
                    }
                    Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => continue,
                    Err(err) => return Err(ProxyError::Database(err)),
                }
            }
        }

        sqlx::query(
            r#"UPDATE core.announcements
                  SET content = $1, display_kind = $2, updated_at = $3
                WHERE id = $4"#,
        )
        .bind(&input.content)
        .bind(&input.display_kind)
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(Some(Announcement {
            id: existing.id,
            content: input.content,
            display_kind: input.display_kind,
            status: existing.status,
            created_at: existing.created_at,
            updated_at: now,
            published_at: existing.published_at,
            archived_at: existing.archived_at,
        }))
    }

    pub(crate) async fn publish_announcement(
        &self,
        id: &str,
    ) -> Result<Option<Announcement>, ProxyError> {
        let now = self.backend_time.now_ts();
        let mut tx = self.pg()?.begin().await?;
        let existing = sqlx::query(
            r#"
            SELECT id, content, display_kind, status, created_at, updated_at, published_at, archived_at
              FROM core.announcements
             WHERE id = $1
            "#,
        )
        .bind(id)
        .try_map(|row| announcement_from_row(&row))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(existing) = existing else {
            tx.rollback().await?;
            return Ok(None);
        };
        if existing.status == ANNOUNCEMENT_STATUS_PUBLISHED {
            tx.commit().await?;
            return Ok(Some(existing));
        }
        if existing.status == ANNOUNCEMENT_STATUS_DRAFT {
            let published_at = existing.published_at.or(Some(now));
            sqlx::query(
                r#"UPDATE core.announcements
                      SET status = $1, updated_at = $2, published_at = $3, archived_at = NULL
                    WHERE id = $4"#,
            )
            .bind(ANNOUNCEMENT_STATUS_PUBLISHED)
            .bind(now)
            .bind(published_at)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(Some(Announcement {
                id: existing.id,
                content: existing.content,
                display_kind: existing.display_kind,
                status: ANNOUNCEMENT_STATUS_PUBLISHED.to_string(),
                created_at: existing.created_at,
                updated_at: now,
                published_at,
                archived_at: None,
            }));
        }
        loop {
            let new_id = Self::new_announcement_id();
            let res = sqlx::query(
                r#"
                INSERT INTO core.announcements (
                    id, content, display_kind, status,
                    created_at, updated_at, published_at, archived_at
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, NULL)
                "#,
            )
            .bind(&new_id)
            .bind(&existing.content)
            .bind(&existing.display_kind)
            .bind(ANNOUNCEMENT_STATUS_PUBLISHED)
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await;
            match res {
                Ok(_) => {
                    tx.commit().await?;
                    return Ok(Some(Announcement {
                        id: new_id,
                        content: existing.content,
                        display_kind: existing.display_kind,
                        status: ANNOUNCEMENT_STATUS_PUBLISHED.to_string(),
                        created_at: now,
                        updated_at: now,
                        published_at: Some(now),
                        archived_at: None,
                    }));
                }
                Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => continue,
                Err(err) => return Err(ProxyError::Database(err)),
            }
        }
    }

    pub(crate) async fn archive_announcement(
        &self,
        id: &str,
    ) -> Result<Option<Announcement>, ProxyError> {
        let now = self.backend_time.now_ts();
        sqlx::query(
            r#"UPDATE core.announcements
                  SET status = $1, updated_at = $2, archived_at = COALESCE(archived_at, $3)
                WHERE id = $4
                  AND status != $5"#,
        )
        .bind(ANNOUNCEMENT_STATUS_ARCHIVED)
        .bind(now)
        .bind(now)
        .bind(id)
        .bind(ANNOUNCEMENT_STATUS_ARCHIVED)
        .execute(self.pg()?)
        .await?;
        self.get_announcement(id).await
    }

    pub(crate) async fn get_announcement(
        &self,
        id: &str,
    ) -> Result<Option<Announcement>, ProxyError> {
        sqlx::query(
            r#"
            SELECT id, content, display_kind, status, created_at, updated_at, published_at, archived_at
              FROM core.announcements
             WHERE id = $1
            "#,
        )
        .bind(id)
        .try_map(|row| announcement_from_row(&row))
        .fetch_optional(self.pg()?)
        .await
        .map_err(ProxyError::Database)
    }

    pub(crate) async fn list_user_active_announcements(
        &self,
    ) -> Result<Vec<Announcement>, ProxyError> {
        let mut out = Vec::new();
        for display_kind in [ANNOUNCEMENT_DISPLAY_MODAL, ANNOUNCEMENT_DISPLAY_TICKER] {
            if let Some(item) = sqlx::query(
                r#"
                SELECT id, content, display_kind, status, created_at, updated_at, published_at, archived_at
                  FROM core.announcements
                 WHERE status = $1 AND display_kind = $2
                 ORDER BY COALESCE(published_at, updated_at, created_at) DESC, id DESC
                 LIMIT 1
                "#,
            )
            .bind(ANNOUNCEMENT_STATUS_PUBLISHED)
            .bind(display_kind)
            .try_map(|row| announcement_from_row(&row))
            .fetch_optional(self.pg()?)
            .await?
            {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub(crate) async fn list_user_announcement_history(
        &self,
    ) -> Result<Vec<Announcement>, ProxyError> {
        sqlx::query(
            r#"
            SELECT id, content, display_kind, status, created_at, updated_at, published_at, archived_at
              FROM core.announcements
             WHERE status IN ($1, $2)
               AND (status != $3 OR published_at IS NOT NULL)
             ORDER BY
               CASE
                 WHEN status = 'archived' THEN COALESCE(archived_at, published_at, updated_at, created_at)
                 ELSE COALESCE(published_at, updated_at, created_at)
               END DESC,
               id DESC
            "#,
        )
        .bind(ANNOUNCEMENT_STATUS_PUBLISHED)
        .bind(ANNOUNCEMENT_STATUS_ARCHIVED)
        .bind(ANNOUNCEMENT_STATUS_ARCHIVED)
        .try_map(|row| announcement_from_row(&row))
        .fetch_all(self.pg()?)
        .await
        .map_err(ProxyError::Database)
    }
}
