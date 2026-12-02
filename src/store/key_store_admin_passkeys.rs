use sha2::{Digest as _, Sha256};

fn admin_passkey_reset_token_hash(token: &str) -> String {
    let digest = Sha256::digest(token.trim().as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl KeyStore {
    pub async fn ensure_admin_passkey_scope(
        &self,
        scope: &AdminPasskeyScope,
    ) -> Result<(), ProxyError> {
        let pool = self.pg()?;
        let now = self.backend_time.now_ts();
        sqlx::query(
            r#"INSERT INTO core.admin_passkey_scopes
           (scope_id, node_id, rp_id, rp_origin, created_at, last_seen_at)
           VALUES ($1, $2, $3, $4, $5, $6)
           ON CONFLICT (scope_id) DO UPDATE SET last_seen_at = excluded.last_seen_at"#,
        )
        .bind(&scope.id)
        .bind(&scope.node_id)
        .bind(&scope.rp_id)
        .bind(&scope.rp_origin)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn admin_passkey_scope_status(
        &self,
        scope: &AdminPasskeyScope,
    ) -> Result<AdminPasskeyScopeStatus, ProxyError> {
        let pool = self.pg()?;

        let inactive_credential_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM core.admin_passkey_credentials WHERE scope_id != $1 AND scope_id != $2 AND revoked_at IS NULL",
        )
        .bind(&scope.id)
        .bind(LEGACY_ADMIN_PASSKEY_SCOPE_ID)
        .fetch_one(pool)
        .await?;
        let legacy_credential_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM core.admin_passkey_credentials WHERE scope_id = $1 AND revoked_at IS NULL",
        )
        .bind(LEGACY_ADMIN_PASSKEY_SCOPE_ID)
        .fetch_one(pool)
        .await?;
        Ok(AdminPasskeyScopeStatus {
            inactive_credential_count,
            legacy_credential_count,
        })
    }

    pub async fn get_admin_password_settings(
        &self,
    ) -> Result<Option<AdminPasswordSettingsRecord>, ProxyError> {
        let pool = self.pg()?;
        let row = sqlx::query_as::<_, (Option<String>, Option<i64>, i64, i64)>(
            r#"SELECT password_hash, disabled_at, updated_at, login_totp_required
           FROM core.admin_password_settings
           WHERE id = 1
           LIMIT 1"#,
        )
        .fetch_optional(pool)
        .await?;

        Ok(row.map(
            |(password_hash, disabled_at, updated_at, login_totp_required)| {
                AdminPasswordSettingsRecord {
                    password_hash,
                    disabled_at,
                    updated_at,
                    login_totp_required: login_totp_required != 0,
                }
            },
        ))
    }

    pub async fn set_admin_password_hash(
        &self,
        password_hash: &str,
    ) -> Result<AdminPasswordSettingsRecord, ProxyError> {
        let pool = self.pg()?;

        let now = self.backend_time.now_ts();
        sqlx::query(
            r#"INSERT INTO core.admin_password_settings (id, password_hash, disabled_at, updated_at, login_totp_required)
               VALUES (1, $1, NULL, $2, 0)
               ON CONFLICT (id) DO UPDATE SET
                   password_hash = excluded.password_hash,
                   disabled_at = NULL,
                   updated_at = excluded.updated_at"#,
        )
        .bind(password_hash)
        .bind(now)
        .execute(pool)
        .await?;
        let login_totp_required = self
            .get_admin_password_settings()
            .await?
            .map(|settings| settings.login_totp_required)
            .unwrap_or(false);
        Ok(AdminPasswordSettingsRecord {
            password_hash: Some(password_hash.to_string()),
            disabled_at: None,
            updated_at: now,
            login_totp_required,
        })
    }

    pub async fn disable_admin_password_preserving_login(
        &self,
        external_admin_login_available: bool,
        runtime_passkey_login_available: bool,
        passkey_scope: Option<&AdminPasskeyScope>,
    ) -> Result<AdminPasswordSettingsRecord, ProxyError> {
        let pool = self.pg()?;
        let now = self.backend_time.now_ts();
        if !external_admin_login_available {
            if !runtime_passkey_login_available {
                return Err(ProxyError::LastAdminLoginMethod);
            }
            let active_passkey_count = match passkey_scope {
                Some(scope) => sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM core.admin_passkey_credentials WHERE scope_id = $1 AND revoked_at IS NULL",
                )
                .bind(&scope.id)
                .fetch_one(pool)
                .await?,
                None => sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM core.admin_passkey_credentials WHERE revoked_at IS NULL",
                )
                .fetch_one(pool)
                .await?,
            };
            if active_passkey_count == 0 {
                return Err(ProxyError::LastAdminLoginMethod);
            }
        }
        let mut tx = pool.begin().await?;
        sqlx::query(
            r#"INSERT INTO core.admin_password_settings (id, password_hash, disabled_at, updated_at, login_totp_required)
               VALUES (1, NULL, $1, $2, 0)
               ON CONFLICT (id) DO UPDATE SET
                   password_hash = NULL,
                   disabled_at = excluded.disabled_at,
                   updated_at = excluded.updated_at"#,
        )
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let login_totp_required = sqlx::query_scalar::<_, i64>(
            r#"SELECT login_totp_required
               FROM core.admin_password_settings
               WHERE id = 1
               LIMIT 1"#,
        )
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(0)
            != 0;
        tx.commit().await?;
        Ok(AdminPasswordSettingsRecord {
            password_hash: None,
            disabled_at: Some(now),
            updated_at: now,
            login_totp_required,
        })
    }

    pub async fn set_admin_login_totp_required(
        &self,
        required: bool,
        passkey_scope: Option<&AdminPasskeyScope>,
    ) -> Result<AdminPasswordSettingsRecord, ProxyError> {
        let pool = self.pg()?;
        let now = self.backend_time.now_ts();
        let mut tx = pool.begin().await?;
        sqlx::query(
            r#"INSERT INTO core.admin_password_settings (
                   id, password_hash, disabled_at, updated_at, login_totp_required
               )
               VALUES (1, NULL, NULL, $1, $2)
               ON CONFLICT (id) DO UPDATE SET
                   login_totp_required = excluded.login_totp_required,
                   updated_at = excluded.updated_at"#,
        )
        .bind(now)
        .bind(if required { 1_i64 } else { 0_i64 })
        .execute(&mut *tx)
        .await?;
        if required {
            if let Some(scope) = passkey_scope {
                sqlx::query(
                    "UPDATE core.admin_passkey_sessions SET revoked_at = $1 WHERE scope_id = $2 AND revoked_at IS NULL",
                )
                .bind(now)
                .bind(&scope.id)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "UPDATE core.admin_passkey_sessions SET revoked_at = $1 WHERE revoked_at IS NULL",
                )
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
        }
        let settings = sqlx::query_as::<_, (Option<String>, Option<i64>, i64, i64)>(
            "SELECT password_hash, disabled_at, updated_at, login_totp_required FROM core.admin_password_settings WHERE id = 1 LIMIT 1",
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(AdminPasswordSettingsRecord {
            password_hash: settings.0,
            disabled_at: settings.1,
            updated_at: settings.2,
            login_totp_required: settings.3 != 0,
        })
    }

    pub async fn admin_passkey_enabled(
        &self,
        scope: &AdminPasskeyScope,
    ) -> Result<bool, ProxyError> {
        let pool = self.pg()?;

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM core.admin_passkey_credentials WHERE scope_id = $1 AND revoked_at IS NULL",
        )
        .bind(&scope.id)
        .fetch_one(pool)
        .await?;
        Ok(count > 0)
    }

    pub async fn create_admin_passkey_reset_token(
        &self,
        scope: &AdminPasskeyScope,
        ttl_secs: i64,
    ) -> Result<AdminPasskeyResetTokenRecord, ProxyError> {
        let pool = self.pg()?;

        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let now = self.backend_time.now_ts();
        let expires_at = now + ttl_secs.max(60);

        sqlx::query(
            "DELETE FROM core.admin_passkey_reset_tokens WHERE scope_id = $1 AND (expires_at < $2 OR consumed_at IS NOT NULL)",
        )
        .bind(&scope.id)
        .bind(now)
        .execute(pool)
        .await?;

        loop {
            let token = random_string(ALPHABET, 48);
            let token_hash = admin_passkey_reset_token_hash(&token);
            let res = sqlx::query(
                r#"INSERT INTO core.admin_passkey_reset_tokens
                   (token_hash, scope_id, created_at, expires_at, consumed_at)
                   VALUES ($1, $2, $3, $4, NULL)"#,
            )
            .bind(&token_hash)
            .bind(&scope.id)
            .bind(now)
            .bind(expires_at)
            .execute(pool)
            .await;

            match res {
                Ok(_) => {
                    return Ok(AdminPasskeyResetTokenRecord {
                        token: Some(token),
                        token_hash,
                        created_at: now,
                        expires_at,
                        consumed_at: None,
                    });
                }
                Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => continue,
                Err(err) => return Err(ProxyError::Database(err)),
            }
        }
    }

    pub async fn get_active_admin_passkey_reset_token(
        &self,
        scope: &AdminPasskeyScope,
        token: &str,
    ) -> Result<Option<AdminPasskeyResetTokenRecord>, ProxyError> {
        let pool = self.pg()?;

        let now = self.backend_time.now_ts();
        let token_hash = admin_passkey_reset_token_hash(token);
        let row = sqlx::query_as::<_, (String, i64, i64, Option<i64>)>(
            r#"SELECT token_hash, created_at, expires_at, consumed_at
               FROM core.admin_passkey_reset_tokens
               WHERE token_hash = $1 AND scope_id = $2 AND consumed_at IS NULL AND expires_at >= $3
               LIMIT 1"#,
        )
        .bind(&token_hash)
        .bind(&scope.id)
        .bind(now)
        .fetch_optional(pool)
        .await?;

        Ok(
            row.map(|(token_hash, created_at, expires_at, consumed_at)| {
                AdminPasskeyResetTokenRecord {
                    token: None,
                    token_hash,
                    created_at,
                    expires_at,
                    consumed_at,
                }
            }),
        )
    }

    pub async fn consume_admin_passkey_reset_token_hash(
        &self,
        scope: &AdminPasskeyScope,
        token_hash: &str,
    ) -> Result<bool, ProxyError> {
        let pool = self.pg()?;

        let now = self.backend_time.now_ts();
        sqlx::query(
            "DELETE FROM core.admin_passkey_reset_tokens WHERE scope_id = $1 AND (expires_at < $2 OR consumed_at IS NOT NULL)",
        )
        .bind(&scope.id)
        .bind(now)
        .execute(pool)
        .await?;

        let updated = sqlx::query(
            r#"UPDATE core.admin_passkey_reset_tokens
               SET consumed_at = $1
               WHERE token_hash = $2 AND scope_id = $3 AND consumed_at IS NULL AND expires_at >= $4"#,
        )
        .bind(now)
        .bind(token_hash)
        .bind(&scope.id)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn complete_admin_passkey_reset_registration(
        &self,
        scope: &AdminPasskeyScope,
        token_hash: &str,
        credential_id: &str,
        passkey_json: &str,
        label: Option<&str>,
        revoke_credential_ids: &[String],
    ) -> Result<bool, ProxyError> {
        let pool = self.pg()?;

        let now = self.backend_time.now_ts();
        let mut tx = pool.begin().await?;

        sqlx::query(
            "DELETE FROM core.admin_passkey_reset_tokens WHERE scope_id = $1 AND (expires_at < $2 OR consumed_at IS NOT NULL)",
        )
        .bind(&scope.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        let consumed = sqlx::query(
            r#"UPDATE core.admin_passkey_reset_tokens
               SET consumed_at = $1
               WHERE token_hash = $2 AND scope_id = $3 AND consumed_at IS NULL AND expires_at >= $4"#,
        )
        .bind(now)
        .bind(token_hash)
        .bind(&scope.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if consumed.rows_affected() == 0 {
            tx.rollback().await.ok();
            return Ok(false);
        }

        sqlx::query(
            r#"INSERT INTO core.admin_passkey_credentials
               (credential_id, scope_id, passkey_json, label, created_at, updated_at, last_used_at, revoked_at)
               VALUES ($1, $2, $3, $4, $5, $6, NULL, NULL)
               ON CONFLICT (scope_id, credential_id) DO UPDATE SET
                   passkey_json = excluded.passkey_json,
                   label = excluded.label,
                   updated_at = excluded.updated_at,
                   revoked_at = NULL"#,
        )
        .bind(credential_id)
        .bind(&scope.id)
        .bind(passkey_json)
        .bind(label.map(str::trim).filter(|value| !value.is_empty()))
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        for old_credential_id in revoke_credential_ids {
            if old_credential_id == credential_id {
                continue;
            }
            sqlx::query(
                r#"UPDATE core.admin_passkey_credentials
                   SET revoked_at = $1, updated_at = $2
                   WHERE credential_id = $3 AND scope_id = $4 AND revoked_at IS NULL"#,
            )
            .bind(now)
            .bind(now)
            .bind(old_credential_id)
            .bind(&scope.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                r#"UPDATE core.admin_passkey_sessions
                   SET revoked_at = $1
                   WHERE credential_id = $2 AND scope_id = $3 AND revoked_at IS NULL"#,
            )
            .bind(now)
            .bind(old_credential_id)
            .bind(&scope.id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(true)
    }

    pub async fn list_active_admin_passkey_credentials(
        &self,
        scope: &AdminPasskeyScope,
    ) -> Result<Vec<AdminPasskeyCredentialRecord>, ProxyError> {
        let pool = self.pg()?;

        let rows = sqlx::query_as::<
            _,
            (
                String,
                String,
                Option<String>,
                i64,
                i64,
                Option<i64>,
                Option<i64>,
            ),
        >(
            r#"SELECT credential_id, passkey_json, label, created_at, updated_at, last_used_at, revoked_at
               FROM core.admin_passkey_credentials
               WHERE scope_id = $1 AND revoked_at IS NULL
               ORDER BY created_at ASC"#,
        )
        .bind(&scope.id)
        .fetch_all(pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(
                |(
                    credential_id,
                    passkey_json,
                    label,
                    created_at,
                    updated_at,
                    last_used_at,
                    revoked_at,
                )| AdminPasskeyCredentialRecord {
                    credential_id,
                    passkey_json,
                    label,
                    created_at,
                    updated_at,
                    last_used_at,
                    revoked_at,
                },
            )
            .collect())
    }

    pub async fn upsert_admin_passkey_credential(
        &self,
        scope: &AdminPasskeyScope,
        credential_id: &str,
        passkey_json: &str,
        label: Option<&str>,
    ) -> Result<(), ProxyError> {
        let pool = self.pg()?;

        let now = self.backend_time.now_ts();
        sqlx::query(
            r#"INSERT INTO core.admin_passkey_credentials
               (credential_id, scope_id, passkey_json, label, created_at, updated_at, last_used_at, revoked_at)
               VALUES ($1, $2, $3, $4, $5, $6, NULL, NULL)
               ON CONFLICT (scope_id, credential_id) DO UPDATE SET
                   passkey_json = excluded.passkey_json,
                   label = excluded.label,
                   updated_at = excluded.updated_at,
                   revoked_at = NULL"#,
        )
        .bind(credential_id)
        .bind(&scope.id)
        .bind(passkey_json)
        .bind(label.map(str::trim).filter(|value| !value.is_empty()))
        .bind(now)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn update_admin_passkey_credential_after_auth(
        &self,
        scope: &AdminPasskeyScope,
        credential_id: &str,
        passkey_json: &str,
    ) -> Result<bool, ProxyError> {
        let pool = self.pg()?;
        let now = self.backend_time.now_ts();
        let updated = sqlx::query(
            r#"UPDATE core.admin_passkey_credentials
           SET passkey_json = $1, updated_at = $2, last_used_at = $3
           WHERE credential_id = $4 AND scope_id = $5 AND revoked_at IS NULL"#,
        )
        .bind(passkey_json)
        .bind(now)
        .bind(now)
        .bind(credential_id)
        .bind(&scope.id)
        .execute(pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn update_admin_passkey_credential_label(
        &self,
        scope: &AdminPasskeyScope,
        credential_id: &str,
        label: Option<&str>,
    ) -> Result<bool, ProxyError> {
        let pool = self.pg()?;
        let now = self.backend_time.now_ts();
        let updated = sqlx::query(
            r#"UPDATE core.admin_passkey_credentials
           SET label = $1, updated_at = $2
           WHERE credential_id = $3 AND scope_id = $4 AND revoked_at IS NULL"#,
        )
        .bind(label.map(str::trim).filter(|value| !value.is_empty()))
        .bind(now)
        .bind(credential_id)
        .bind(&scope.id)
        .execute(pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn revoke_admin_passkey_credential_preserving_login(
        &self,
        scope: &AdminPasskeyScope,
        credential_id: &str,
        external_admin_login_available: bool,
        runtime_password_available: bool,
    ) -> Result<bool, ProxyError> {
        let pool = self.pg()?;
        let now = self.backend_time.now_ts();
        let mut tx = pool.begin().await?;
        let target_active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM core.admin_passkey_credentials WHERE credential_id = $1 AND scope_id = $2 AND revoked_at IS NULL",
        )
        .bind(credential_id)
        .bind(&scope.id)
        .fetch_one(&mut *tx)
        .await?;
        if target_active == 0 {
            tx.commit().await?;
            return Ok(false);
        }
        if !external_admin_login_available {
            let other_active_passkey_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM core.admin_passkey_credentials WHERE credential_id != $1 AND scope_id = $2 AND revoked_at IS NULL",
            )
            .bind(credential_id)
            .bind(&scope.id)
            .fetch_one(&mut *tx)
            .await?;
            let password_row = sqlx::query_as::<_, (Option<String>, Option<i64>)>(
                r#"SELECT password_hash, disabled_at
                   FROM core.admin_password_settings
                   WHERE id = 1
                   LIMIT 1"#,
            )
            .fetch_optional(&mut *tx)
            .await?;
            let password_disabled = password_row
                .as_ref()
                .and_then(|(_, disabled_at)| *disabled_at)
                .is_some();
            let persisted_password_available = runtime_password_available
                && password_row
                    .as_ref()
                    .and_then(|(password_hash, _)| password_hash.as_deref())
                    .is_some_and(|password_hash| !password_hash.trim().is_empty())
                && !password_disabled;
            let runtime_password_available = runtime_password_available && !password_disabled;
            if other_active_passkey_count == 0
                && !persisted_password_available
                && !runtime_password_available
            {
                let _ = tx.rollback().await;
                return Err(ProxyError::LastAdminLoginMethod);
            }
        }
        let updated = sqlx::query(
            r#"UPDATE core.admin_passkey_credentials
               SET revoked_at = $1, updated_at = $2
               WHERE credential_id = $3 AND scope_id = $4 AND revoked_at IS NULL"#,
        )
        .bind(now)
        .bind(now)
        .bind(credential_id)
        .bind(&scope.id)
        .execute(&mut *tx)
        .await?;
        let revoked = updated.rows_affected() > 0;
        tx.commit().await?;
        Ok(revoked)
    }

    pub async fn insert_admin_passkey_challenge(
        &self,
        scope: &AdminPasskeyScope,
        kind: AdminPasskeyChallengeKind,
        reset_token: Option<&str>,
        state_json: &str,
        ttl_secs: i64,
    ) -> Result<AdminPasskeyChallengeRecord, ProxyError> {
        let pool = self.pg()?;

        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let now = self.backend_time.now_ts();
        let expires_at = now + ttl_secs.max(60);

        sqlx::query(
            "DELETE FROM core.admin_passkey_challenges WHERE scope_id = $1 AND (expires_at < $2 OR consumed_at IS NOT NULL)",
        )
        .bind(&scope.id)
        .bind(now)
        .execute(pool)
        .await?;

        loop {
            let id = random_string(ALPHABET, 32);
            let res = sqlx::query(
                r#"INSERT INTO core.admin_passkey_challenges
                   (id, scope_id, kind, reset_token, state_json, created_at, expires_at, consumed_at)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, NULL)"#,
            )
            .bind(&id)
            .bind(&scope.id)
            .bind(kind.as_str())
            .bind(reset_token)
            .bind(state_json)
            .bind(now)
            .bind(expires_at)
            .execute(pool)
            .await;

            match res {
                Ok(_) => {
                    return Ok(AdminPasskeyChallengeRecord {
                        id,
                        kind,
                        reset_token: reset_token.map(str::to_string),
                        state_json: state_json.to_string(),
                        created_at: now,
                        expires_at,
                        consumed_at: None,
                    });
                }
                Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => continue,
                Err(err) => return Err(ProxyError::Database(err)),
            }
        }
    }

    pub async fn consume_admin_passkey_challenge(
        &self,
        scope: &AdminPasskeyScope,
        id: &str,
        kind: AdminPasskeyChallengeKind,
    ) -> Result<Option<AdminPasskeyChallengeRecord>, ProxyError> {
        let pool = self.pg()?;

        let now = self.backend_time.now_ts();
        let mut tx = pool.begin().await?;

        sqlx::query(
            "DELETE FROM core.admin_passkey_challenges WHERE scope_id = $1 AND (expires_at < $2 OR consumed_at IS NOT NULL)",
        )
        .bind(&scope.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        let row = sqlx::query_as::<
            _,
            (String, String, Option<String>, String, i64, i64, Option<i64>),
        >(
            r#"SELECT id, kind, reset_token, state_json, created_at, expires_at, consumed_at
               FROM core.admin_passkey_challenges
               WHERE id = $1 AND scope_id = $2 AND kind = $3 AND consumed_at IS NULL AND expires_at >= $4
               LIMIT 1"#,
        )
        .bind(id)
        .bind(&scope.id)
        .bind(kind.as_str())
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;

        let Some((id, kind_raw, reset_token, state_json, created_at, expires_at, consumed_at)) =
            row
        else {
            tx.rollback().await.ok();
            return Ok(None);
        };

        let updated = sqlx::query(
            r#"UPDATE core.admin_passkey_challenges
               SET consumed_at = $1
               WHERE id = $2 AND scope_id = $3 AND consumed_at IS NULL"#,
        )
        .bind(now)
        .bind(&id)
        .bind(&scope.id)
        .execute(&mut *tx)
        .await?;

        if updated.rows_affected() == 0 {
            tx.rollback().await.ok();
            return Ok(None);
        }

        tx.commit().await?;
        Ok(Some(AdminPasskeyChallengeRecord {
            id,
            kind: AdminPasskeyChallengeKind::parse(&kind_raw).unwrap_or(kind),
            reset_token,
            state_json,
            created_at,
            expires_at,
            consumed_at,
        }))
    }

    pub async fn create_admin_passkey_session(
        &self,
        scope: &AdminPasskeyScope,
        credential_id: Option<&str>,
        ttl_secs: i64,
    ) -> Result<AdminPasskeySessionRecord, ProxyError> {
        let pool = self.pg()?;

        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let now = self.backend_time.now_ts();
        let expires_at = now + ttl_secs.max(60);

        sqlx::query(
            "DELETE FROM core.admin_passkey_sessions WHERE scope_id = $1 AND (expires_at < $2 OR revoked_at IS NOT NULL)",
        )
        .bind(&scope.id)
        .bind(now)
        .execute(pool)
        .await?;

        loop {
            let token = random_string(ALPHABET, 48);
            let res = sqlx::query(
                r#"INSERT INTO core.admin_passkey_sessions
                   (token, scope_id, credential_id, created_at, expires_at, revoked_at)
                   VALUES ($1, $2, $3, $4, $5, NULL)"#,
            )
            .bind(&token)
            .bind(&scope.id)
            .bind(credential_id)
            .bind(now)
            .bind(expires_at)
            .execute(pool)
            .await;

            match res {
                Ok(_) => {
                    return Ok(AdminPasskeySessionRecord {
                        token,
                        credential_id: credential_id.map(str::to_string),
                        created_at: now,
                        expires_at,
                        revoked_at: None,
                    });
                }
                Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => continue,
                Err(err) => return Err(ProxyError::Database(err)),
            }
        }
    }

    pub async fn get_active_admin_passkey_session(
        &self,
        scope: &AdminPasskeyScope,
        token: &str,
    ) -> Result<Option<AdminPasskeySessionRecord>, ProxyError> {
        let pool = self.pg()?;
        let now = self.backend_time.now_ts();
        let mut connection = pool.acquire().await?;
        let row_result = sqlx::query_as::<_, (String, Option<String>, i64, i64, Option<i64>)>(
            r#"SELECT s.token, s.credential_id, s.created_at, s.expires_at, s.revoked_at
           FROM core.admin_passkey_sessions s
           LEFT JOIN core.admin_passkey_credentials c
             ON s.credential_id = c.credential_id AND c.scope_id = s.scope_id
           WHERE s.token = $1
             AND s.scope_id = $2
             AND s.revoked_at IS NULL
             AND s.expires_at >= $3
             AND (s.credential_id IS NULL OR c.revoked_at IS NULL)
           LIMIT 1"#,
        )
        .bind(token)
        .bind(&scope.id)
        .bind(now)
        .fetch_optional(&mut *connection)
        .await;
        let row = row_result?;

        Ok(row.map(
            |(token, credential_id, created_at, expires_at, revoked_at)| {
                AdminPasskeySessionRecord {
                    token,
                    credential_id,
                    created_at,
                    expires_at,
                    revoked_at,
                }
            },
        ))
    }

    pub async fn revoke_admin_passkey_session(
        &self,
        scope: &AdminPasskeyScope,
        token: &str,
    ) -> Result<(), ProxyError> {
        let pool = self.pg()?;

        let now = self.backend_time.now_ts();
        sqlx::query(
            "UPDATE core.admin_passkey_sessions SET revoked_at = $1 WHERE token = $2 AND scope_id = $3 AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(token)
        .bind(&scope.id)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn revoke_admin_passkey_sessions_for_credential(
        &self,
        scope: &AdminPasskeyScope,
        credential_id: &str,
    ) -> Result<(), ProxyError> {
        let pool = self.pg()?;
        let now = self.backend_time.now_ts();
        sqlx::query(
            r#"UPDATE core.admin_passkey_sessions
           SET revoked_at = $1
           WHERE credential_id = $2 AND scope_id = $3 AND revoked_at IS NULL"#,
        )
        .bind(now)
        .bind(credential_id)
        .bind(&scope.id)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn revoke_all_admin_passkey_sessions(
        &self,
        scope: &AdminPasskeyScope,
    ) -> Result<(), ProxyError> {
        let pool = self.pg()?;

        let now = self.backend_time.now_ts();
        sqlx::query(
            "UPDATE core.admin_passkey_sessions SET revoked_at = $1 WHERE scope_id = $2 AND revoked_at IS NULL",
        )
            .bind(now)
            .bind(&scope.id)
            .execute(pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod admin_passkey_store_tests {
    use super::*;
    use std::time::Duration;

    fn temp_db_path(name: &str) -> (tempfile::TempDir, String) {
        let temp = tempfile::tempdir().expect("temp dir");
        let db_path = temp.path().join(name).to_string_lossy().to_string();
        (temp, db_path)
    }

    fn test_scope() -> AdminPasskeyScope {
        AdminPasskeyScope::new(
            "node-test",
            "admin.test.example",
            "https://admin.test.example",
        )
        .expect("test passkey scope")
    }

    #[tokio::test]
    async fn challenge_is_kind_scoped_one_time_and_expires() {
        let (_temp, db_path) = temp_db_path("challenge.db");
        let (backend_time, manual_time) = BackendTime::manual_from_ts(1_700_000_000);
        let store = KeyStore::new_with_time(&db_path, backend_time)
            .await
            .expect("create store");

        let challenge = store
            .insert_admin_passkey_challenge(
                &test_scope(),
                AdminPasskeyChallengeKind::Registration,
                Some("reset-token"),
                r#"{"state":true}"#,
                120,
            )
            .await
            .expect("insert challenge");

        assert!(
            store
                .consume_admin_passkey_challenge(
                    &test_scope(),
                    &challenge.id,
                    AdminPasskeyChallengeKind::Authentication
                )
                .await
                .expect("wrong kind lookup")
                .is_none()
        );

        let consumed = store
            .consume_admin_passkey_challenge(
                &test_scope(),
                &challenge.id,
                AdminPasskeyChallengeKind::Registration,
            )
            .await
            .expect("consume challenge")
            .expect("challenge exists");
        assert_eq!(consumed.reset_token.as_deref(), Some("reset-token"));
        assert_eq!(consumed.state_json, r#"{"state":true}"#);

        assert!(
            store
                .consume_admin_passkey_challenge(
                    &test_scope(),
                    &challenge.id,
                    AdminPasskeyChallengeKind::Registration
                )
                .await
                .expect("second consume")
                .is_none()
        );

        let expiring = store
            .insert_admin_passkey_challenge(
                &test_scope(),
                AdminPasskeyChallengeKind::Authentication,
                None,
                r#"{"state":"expired"}"#,
                60,
            )
            .await
            .expect("insert expiring challenge");
        manual_time.advance_wall(Duration::from_secs(61));

        assert!(
            store
                .consume_admin_passkey_challenge(
                    &test_scope(),
                    &expiring.id,
                    AdminPasskeyChallengeKind::Authentication
                )
                .await
                .expect("consume expired challenge")
                .is_none()
        );
    }

    #[tokio::test]
    async fn reset_token_is_hash_backed_one_time_and_expires() {
        let (_temp, db_path) = temp_db_path("reset-token.db");
        let (backend_time, manual_time) = BackendTime::manual_from_ts(1_700_000_000);
        let store = KeyStore::new_with_time(&db_path, backend_time)
            .await
            .expect("create store");

        let reset = store
            .create_admin_passkey_reset_token(&test_scope(), 120)
            .await
            .expect("create reset token");
        let token = reset.token.as_deref().expect("raw token returned once");
        assert_ne!(token, reset.token_hash);
        assert!(
            store
                .get_active_admin_passkey_reset_token(&test_scope(), "wrong-token")
                .await
                .expect("wrong token lookup")
                .is_none()
        );
        let active = store
            .get_active_admin_passkey_reset_token(&test_scope(), token)
            .await
            .expect("active token lookup")
            .expect("active token exists");
        assert_eq!(active.token, None);
        assert_eq!(active.token_hash, reset.token_hash);
        assert!(
            store
                .consume_admin_passkey_reset_token_hash(&test_scope(), &active.token_hash)
                .await
                .expect("consume reset token")
        );
        assert!(
            !store
                .consume_admin_passkey_reset_token_hash(&test_scope(), &active.token_hash)
                .await
                .expect("second consume reset token")
        );

        let expiring = store
            .create_admin_passkey_reset_token(&test_scope(), 60)
            .await
            .expect("create expiring reset token");
        let expiring_token = expiring.token.as_deref().expect("expiring raw token");
        manual_time.advance_wall(Duration::from_secs(61));
        assert!(
            store
                .get_active_admin_passkey_reset_token(&test_scope(), expiring_token)
                .await
                .expect("expired token lookup")
                .is_none()
        );
    }

    #[tokio::test]
    async fn cli_reset_token_helper_uses_store_without_proxy_startup() {
        let (_temp, db_path) = temp_db_path("cli-reset-token.db");
        let reset =
            crate::create_admin_passkey_reset_token_for_database(
                &db_path,
                crate::tavily_proxy::test_database_url_override_for_store().as_deref(),
                &test_scope(),
                120,
            )
                .await
                .expect("create reset token");
        let token = reset.token.as_deref().expect("raw token returned once");

        let store = KeyStore::new_with_time(&db_path, BackendTime::system())
            .await
            .expect("reopen store");
        let active = store
            .get_active_admin_passkey_reset_token(&test_scope(), token)
            .await
            .expect("active token lookup")
            .expect("active token exists");

        assert_eq!(active.token, None);
        assert_eq!(active.token_hash, reset.token_hash);
    }

    #[tokio::test]
    async fn reset_registration_consumes_token_and_rotates_credentials_atomically() {
        let (_temp, db_path) = temp_db_path("reset-registration.db");
        let (backend_time, _manual_time) = BackendTime::manual_from_ts(1_700_000_000);
        let store = KeyStore::new_with_time(&db_path, backend_time)
            .await
            .expect("create store");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "old-credential",
                r#"{"credential":"old"}"#,
                None,
            )
            .await
            .expect("insert old credential");
        let old_session = store
            .create_admin_passkey_session(&test_scope(), Some("old-credential"), 120)
            .await
            .expect("create old session");
        let reset = store
            .create_admin_passkey_reset_token(&test_scope(), 120)
            .await
            .expect("create reset token");
        let token = reset.token.as_deref().expect("raw token returned");
        let active = store
            .get_active_admin_passkey_reset_token(&test_scope(), token)
            .await
            .expect("active reset token")
            .expect("reset token exists");

        assert!(
            store
                .complete_admin_passkey_reset_registration(
                    &test_scope(),
                    &active.token_hash,
                    "new-credential",
                    r#"{"credential":"new"}"#,
                    Some("New passkey"),
                    &["old-credential".to_string()],
                )
                .await
                .expect("complete reset registration")
        );

        assert!(
            store
                .get_active_admin_passkey_reset_token(&test_scope(), token)
                .await
                .expect("consumed reset token")
                .is_none()
        );
        assert!(
            !store
                .complete_admin_passkey_reset_registration(
                    &test_scope(),
                    &active.token_hash,
                    "another-credential",
                    r#"{"credential":"another"}"#,
                    None,
                    &[],
                )
                .await
                .expect("second reset registration attempt")
        );
        let credentials = store
            .list_active_admin_passkey_credentials(&test_scope())
            .await
            .expect("list credentials");
        assert_eq!(credentials.len(), 1);
        assert_eq!(credentials[0].credential_id, "new-credential");
        assert_eq!(credentials[0].label.as_deref(), Some("New passkey"));
        assert!(
            store
                .get_active_admin_passkey_session(&test_scope(), &old_session.token)
                .await
                .expect("old session lookup")
                .is_none()
        );
    }

    #[tokio::test]
    async fn admin_passkey_totp_flag_does_not_disable_unpersisted_password() {
        let (_temp, db_path) = temp_db_path("totp-settings.db");
        let (backend_time, _manual_time) = BackendTime::manual_from_ts(1_700_000_000);
        let store = KeyStore::new_with_time(&db_path, backend_time)
            .await
            .expect("create store");

        let settings = store
            .set_admin_login_totp_required(true, Some(&test_scope()))
            .await
            .expect("set totp flag");

        assert_eq!(settings.password_hash, None);
        assert_eq!(settings.disabled_at, None);
        assert!(settings.login_totp_required);
    }

    #[tokio::test]
    async fn passkey_session_must_be_active_and_can_be_revoked() {
        let (_temp, db_path) = temp_db_path("session.db");
        let (backend_time, manual_time) = BackendTime::manual_from_ts(1_700_000_000);
        let store = KeyStore::new_with_time(&db_path, backend_time)
            .await
            .expect("create store");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-1",
                r#"{"credential":1}"#,
                None,
            )
            .await
            .expect("insert credential");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-2",
                r#"{"credential":2}"#,
                None,
            )
            .await
            .expect("insert expiring credential");

        let session = store
            .create_admin_passkey_session(&test_scope(), Some("credential-1"), 120)
            .await
            .expect("create session");
        assert_eq!(session.credential_id.as_deref(), Some("credential-1"));
        assert!(
            store
                .get_active_admin_passkey_session(&test_scope(), &session.token)
                .await
                .expect("active session")
                .is_some()
        );
        assert!(
            store
                .revoke_admin_passkey_credential_preserving_login(
                    &test_scope(),
                    "credential-1",
                    true,
                    true
                )
                .await
                .expect("revoke credential")
        );
        assert!(
            store
                .get_active_admin_passkey_session(&test_scope(), &session.token)
                .await
                .expect("session with revoked credential")
                .is_none()
        );
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-1",
                r#"{"credential":1}"#,
                None,
            )
            .await
            .expect("restore credential");

        store
            .revoke_admin_passkey_session(&test_scope(), &session.token)
            .await
            .expect("revoke session");
        assert!(
            store
                .get_active_admin_passkey_session(&test_scope(), &session.token)
                .await
                .expect("revoked session")
                .is_none()
        );

        let expiring = store
            .create_admin_passkey_session(&test_scope(), Some("credential-2"), 60)
            .await
            .expect("create expiring session");
        manual_time.advance_wall(Duration::from_secs(61));

        assert!(
            store
                .get_active_admin_passkey_session(&test_scope(), &expiring.token)
                .await
                .expect("expired session")
                .is_none()
        );
    }

    #[tokio::test]
    async fn revoke_all_admin_passkey_sessions_expires_all_active_sessions() {
        let (_temp, db_path) = temp_db_path("revoke-all-passkey-sessions.db");
        let store = KeyStore::new_with_time(&db_path, BackendTime::system())
            .await
            .expect("create store");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-1",
                r#"{"credential":1}"#,
                None,
            )
            .await
            .expect("insert first credential");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-2",
                r#"{"credential":2}"#,
                None,
            )
            .await
            .expect("insert second credential");
        let first = store
            .create_admin_passkey_session(&test_scope(), Some("credential-1"), 120)
            .await
            .expect("create first session");
        let second = store
            .create_admin_passkey_session(&test_scope(), Some("credential-2"), 120)
            .await
            .expect("create second session");

        store
            .revoke_all_admin_passkey_sessions(&test_scope())
            .await
            .expect("revoke all sessions");

        assert!(
            store
                .get_active_admin_passkey_session(&test_scope(), &first.token)
                .await
                .expect("lookup first session")
                .is_none()
        );
        assert!(
            store
                .get_active_admin_passkey_session(&test_scope(), &second.token)
                .await
                .expect("lookup second session")
                .is_none()
        );
    }

    #[tokio::test]
    async fn preserving_login_rejects_password_then_final_passkey_removal() {
        let (_temp, db_path) = temp_db_path("preserve-password-passkey.db");
        let store = KeyStore::new_with_time(&db_path, BackendTime::system())
            .await
            .expect("create store");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-1",
                r#"{"credential":1}"#,
                None,
            )
            .await
            .expect("insert credential");

        store
            .disable_admin_password_preserving_login(false, true, Some(&test_scope()))
            .await
            .expect("passkey keeps admin login available");
        let err = store
            .revoke_admin_passkey_credential_preserving_login(
                &test_scope(),
                "credential-1",
                false,
                true,
            )
            .await
            .expect_err("cannot revoke final passkey after password disable");
        assert!(matches!(err, ProxyError::LastAdminLoginMethod));
    }

    #[tokio::test]
    async fn password_removal_ignores_passkey_rows_when_passkey_runtime_is_disabled() {
        let (_temp, db_path) = temp_db_path("disabled-runtime-passkey.db");
        let store = KeyStore::new_with_time(&db_path, BackendTime::system())
            .await
            .expect("create store");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-1",
                r#"{"credential":1}"#,
                None,
            )
            .await
            .expect("insert stale passkey credential");

        let err = store
            .disable_admin_password_preserving_login(false, false, Some(&test_scope()))
            .await
            .expect_err("disabled runtime passkey cannot preserve login");

        assert!(matches!(err, ProxyError::LastAdminLoginMethod));
    }

    #[tokio::test]
    async fn passkey_removal_ignores_persisted_password_when_password_runtime_is_disabled() {
        let (_temp, db_path) = temp_db_path("disabled-runtime-password.db");
        let store = KeyStore::new_with_time(&db_path, BackendTime::system())
            .await
            .expect("create store");
        store
            .set_admin_password_hash("stored-password-hash")
            .await
            .expect("seed stale persisted password");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-1",
                r#"{"credential":1}"#,
                None,
            )
            .await
            .expect("insert credential");

        let err = store
            .revoke_admin_passkey_credential_preserving_login(
                &test_scope(),
                "credential-1",
                false,
                false,
            )
            .await
            .expect_err("disabled runtime password cannot preserve login");

        assert!(matches!(err, ProxyError::LastAdminLoginMethod));
        let credentials = store
            .list_active_admin_passkey_credentials(&test_scope())
            .await
            .expect("list credentials");
        assert_eq!(credentials.len(), 1);
    }

    #[tokio::test]
    async fn preserving_login_rejects_second_passkey_removal_without_password() {
        let (_temp, db_path) = temp_db_path("preserve-two-passkeys.db");
        let store = KeyStore::new_with_time(&db_path, BackendTime::system())
            .await
            .expect("create store");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-1",
                r#"{"credential":1}"#,
                None,
            )
            .await
            .expect("insert first credential");
        store
            .upsert_admin_passkey_credential(
                &test_scope(),
                "credential-2",
                r#"{"credential":2}"#,
                None,
            )
            .await
            .expect("insert second credential");

        assert!(
            store
                .revoke_admin_passkey_credential_preserving_login(
                    &test_scope(),
                    "credential-1",
                    false,
                    false
                )
                .await
                .expect("first passkey revoke keeps second")
        );
        let err = store
            .revoke_admin_passkey_credential_preserving_login(
                &test_scope(),
                "credential-2",
                false,
                false,
            )
            .await
            .expect_err("cannot revoke final passkey");
        assert!(matches!(err, ProxyError::LastAdminLoginMethod));
    }
}
