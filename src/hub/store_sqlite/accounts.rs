use super::*;
use crate::hub::store::{HUMAN_SESSION_MAX_SECONDS, HumanSessionKind, StoredHumanSession};

fn user_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        identity: ForgeIdentity {
            provider: row.get(1)?,
            host: row.get(2)?,
            user_id: row.get(3)?,
        },
        login: row.get(4)?,
        name: row.get(6)?,
        disabled: row.get(5)?,
    })
}

impl SqliteStore {
    pub(super) fn upsert_user(&self, identity: &ForgeIdentity, login: &str) -> Result<User> {
        identity.validate()?;
        validate_login(login)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = new_id("usr")?;
        let inserted = tx.execute(
            &store_sql::sqlite(store_sql::USER_INSERT),
            params![
                id,
                identity.provider,
                identity.host,
                identity.user_id,
                login,
                unix_now()
            ],
        )?;
        let user = if inserted > 0 {
            append(&tx, &Event::user_created(&id, identity, login)?)?;
            User {
                id,
                identity: identity.clone(),
                login: login.to_owned(),
                name: None,
                disabled: false,
            }
        } else {
            let select = store_sql::user_for_upsert_select(store_sql::SqlDialect::Sqlite);
            let (id, previous, name, disabled): (String, String, Option<String>, bool) = tx
                .query_row(
                    &select,
                    params![identity.provider, identity.host, identity.user_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
            if previous != login {
                tx.execute(
                    &store_sql::sqlite(store_sql::USER_UPDATE_LOGIN),
                    params![id, login],
                )?;
                append(&tx, &Event::user_login_changed(&id, &previous, login)?)?;
            }
            User {
                id,
                identity: identity.clone(),
                login: login.to_owned(),
                name,
                disabled,
            }
        };
        tx.commit()?;
        Ok(user)
    }

    pub(super) fn set_user_name(&self, user: &str, name: Option<&str>) -> Result<()> {
        validate_display_name(name)?;
        let changed = self.conn().execute(
            &store_sql::sqlite(store_sql::USER_UPDATE_NAME),
            params![user, name],
        )?;
        if changed == 0 {
            return Err(HubError::Invalid("unknown user".into()));
        }
        Ok(())
    }

    pub(super) fn set_user_disabled_by(
        &self,
        actor: &str,
        user: &str,
        disabled: bool,
    ) -> Result<()> {
        self.set_disabled(Some(actor), user, disabled)
    }

    pub(super) fn insert_agent_token(&self, token: &NewAgentToken) -> Result<String> {
        let now = unix_now();
        token.validate(now)?;
        let id = new_id("tok")?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = store_sql::agent_token_insert(store_sql::SqlDialect::Sqlite);
        let inserted = tx.execute(
            &sql,
            params![
                id,
                token.owner,
                token.name,
                token.repository,
                token.digest.as_str(),
                token.expires_at,
                now,
                token.repository_id,
                token.read_only
            ],
        )?;
        if inserted == 0 {
            return Err(HubError::Invalid("unknown or disabled owner".into()));
        }
        append(&tx, &Event::token_created(&id, token)?)?;
        tx.commit()?;
        Ok(id)
    }

    pub(super) fn revoke_owned_agent_token(&self, owner: &str, token: &str) -> Result<bool> {
        self.revoke(Some(owner), token)
    }

    pub(super) fn list_agent_tokens(&self, owner: &str) -> Result<Vec<AgentToken>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&store_sql::sqlite(store_sql::AGENT_TOKEN_LIST))?;
        let tokens = statement
            .query_map(params![owner, LIST_LIMIT], |row| {
                Ok(AgentToken {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    repository: row.get(2)?,
                    repository_id: row.get(3)?,
                    expires_at: row.get(4)?,
                    revoked: row.get(5)?,
                    created_at: row.get(6)?,
                    read_only: row.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(tokens)
    }

    pub(super) fn list_users(&self) -> Result<Vec<User>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&store_sql::sqlite(store_sql::USER_LIST))?;
        let users = statement
            .query_map([LIST_LIMIT], user_from_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(users)
    }

    pub(super) fn user_by_id(&self, id: &str) -> Result<Option<User>> {
        Ok(self
            .conn()
            .query_row(
                &store_sql::sqlite(store_sql::USER_BY_ID),
                [id],
                user_from_row,
            )
            .optional()?)
    }

    pub(super) fn user_created_at(&self, id: &str) -> Result<Option<i64>> {
        Ok(self
            .conn()
            .query_row(
                &store_sql::sqlite(store_sql::USER_CREATED_AT),
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(super) fn user_for_identity(&self, identity: &ForgeIdentity) -> Result<Option<User>> {
        identity.validate()?;
        Ok(self
            .conn()
            .query_row(
                &store_sql::sqlite(store_sql::USER_BY_IDENTITY),
                params![identity.provider, identity.host, identity.user_id],
                user_from_row,
            )
            .optional()?)
    }

    pub(super) fn record_sign_in(&self, user: &str, method: &str, admin: bool) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists_sql = store_sql::user_exists_select(store_sql::SqlDialect::Sqlite);
        if tx
            .query_row(&exists_sql, [user], |_| Ok(()))
            .optional()?
            .is_none()
        {
            return Err(HubError::Invalid("unknown user".into()));
        }
        append(&tx, &Event::user_signed_in(user, method, admin)?)?;
        Ok(tx.commit()?)
    }

    pub(super) fn authenticate(&self, digest: &TokenDigest, now: i64) -> Result<Option<Principal>> {
        let sql = store_sql::authenticate_select(store_sql::SqlDialect::Sqlite);
        Ok(self
            .conn()
            .query_row(&sql, params![digest.as_str(), now], |row| {
                Ok(Principal {
                    token_id: row.get(0)?,
                    name: row.get(1)?,
                    repository: row.get(2)?,
                    repository_id: row.get(9)?,
                    expires_at: row.get(3)?,
                    read_only: row.get(10)?,
                    owner: User {
                        id: row.get(4)?,
                        identity: ForgeIdentity {
                            provider: row.get(5)?,
                            host: row.get(6)?,
                            user_id: row.get(7)?,
                        },
                        login: row.get(8)?,
                        name: None,
                        disabled: false,
                    },
                })
            })
            .optional()?)
    }

    pub(super) fn upsert_human_session(
        &self,
        owner: &str,
        digest: &TokenDigest,
        kind: HumanSessionKind,
        device_id: Option<&str>,
        expires_at: i64,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.conn();
        if let Some(device_id) = device_id {
            let bind_sql = store_sql::human_session_bind_device(store_sql::SqlDialect::Sqlite);
            let updated = conn.execute(
                &bind_sql,
                params![digest.as_str(), owner, device_id, kind.as_str(), now],
            )?;
            if updated == 0 {
                return Err(HubError::Unauthorized);
            }
            return Ok(());
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            &store_sql::sqlite(store_sql::HUMAN_SESSION_PRUNE_EXPIRED),
            [now],
        )?;
        let insert_sql = store_sql::human_session_insert(store_sql::SqlDialect::Sqlite);
        let inserted = tx.execute(
            &insert_sql,
            params![digest.as_str(), owner, now, expires_at, kind.as_str()],
        )?;
        if inserted == 0 {
            return Err(HubError::Invalid("unknown or disabled owner".into()));
        }
        tx.execute(
            &store_sql::sqlite(store_sql::HUMAN_SESSION_PRUNE_EXCESS),
            params![owner, kind.as_str(), MAX_BROWSER_SESSIONS],
        )?;
        Ok(tx.commit()?)
    }

    pub(super) fn human_session(
        &self,
        digest: &TokenDigest,
        kind: HumanSessionKind,
        now: i64,
        slide_to: i64,
    ) -> Result<Option<StoredHumanSession>> {
        let max_age = match kind {
            HumanSessionKind::Browser => BROWSER_SESSION_MAX_SECONDS,
            HumanSessionKind::Bearer => HUMAN_SESSION_MAX_SECONDS,
        };
        let conn = self.conn();
        let found = conn
            .query_row(
                &store_sql::sqlite(store_sql::HUMAN_SESSION_SELECT),
                params![digest.as_str(), kind.as_str(), now, now - max_age],
                |row| {
                    Ok(StoredHumanSession {
                        user: User {
                            id: row.get(0)?,
                            identity: ForgeIdentity {
                                provider: row.get(1)?,
                                host: row.get(2)?,
                                user_id: row.get(3)?,
                            },
                            login: row.get(4)?,
                            name: row.get(7)?,
                            disabled: row.get(5)?,
                        },
                        expires_at: row.get(6)?,
                        device_id: row.get(8)?,
                    })
                },
            )
            .optional()?;
        let Some(mut session) = found else {
            return Ok(None);
        };
        if kind == HumanSessionKind::Browser && slide_to > session.expires_at + SLIDE_STEP_SECONDS {
            conn.execute(
                &store_sql::sqlite(store_sql::HUMAN_SESSION_SLIDE),
                params![digest.as_str(), slide_to],
            )?;
            session.expires_at = slide_to;
        }
        Ok(Some(session))
    }

    pub(super) fn delete_human_session(&self, digest: &TokenDigest) -> Result<bool> {
        Ok(self.conn().execute(
            &store_sql::sqlite(store_sql::HUMAN_SESSION_DELETE),
            [digest.as_str()],
        )? > 0)
    }
}
