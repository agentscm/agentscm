use super::*;

impl SqliteStore {
    pub(super) fn upsert_user(&self, identity: &ForgeIdentity, login: &str) -> Result<User> {
        identity.validate()?;
        validate_login(login)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = new_id("usr")?;
        let inserted = tx.execute(
            "INSERT INTO hub_users (id, provider, host, forge_user_id, login, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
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
            let (id, previous, name, disabled): (String, String, Option<String>, bool) = tx
                .query_row(
                    "SELECT id, login, display_name, disabled FROM hub_users
                     WHERE provider = ?1 AND host = ?2 AND forge_user_id = ?3",
                    params![identity.provider, identity.host, identity.user_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
            if previous != login {
                tx.execute(
                    "UPDATE hub_users SET login = ?2 WHERE id = ?1",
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
            "UPDATE hub_users SET display_name = ?2 WHERE id = ?1",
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
        let inserted = tx.execute(
            "INSERT INTO hub_agent_tokens
                 (id, owner, name, repository, digest, expires_at, created_at, repository_id, read_only)
             SELECT ?1, id, ?3, ?4, ?5, ?6, ?7, ?8, ?9 FROM hub_users WHERE id = ?2 AND disabled = 0",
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
        let mut statement = conn.prepare(
            "SELECT id, name, repository, repository_id, expires_at, revoked, created_at, read_only
             FROM hub_agent_tokens WHERE owner = ?1
             ORDER BY created_at DESC, id DESC LIMIT ?2",
        )?;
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
        let mut statement = conn.prepare(
            "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users
             ORDER BY created_at, id LIMIT ?1",
        )?;
        let users = statement
            .query_map([LIST_LIMIT], |row| {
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
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(users)
    }

    pub(super) fn user_by_id(&self, id: &str) -> Result<Option<User>> {
        Ok(self.conn().query_row(
            "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users WHERE id = ?1",
            [id],
            |row| Ok(User {
                id: row.get(0)?,
                identity: ForgeIdentity { provider: row.get(1)?, host: row.get(2)?, user_id: row.get(3)? },
                login: row.get(4)?, name: row.get(6)?, disabled: row.get(5)?,
            }),
        ).optional()?)
    }

    pub(super) fn user_created_at(&self, id: &str) -> Result<Option<i64>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT created_at FROM hub_users WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(super) fn user_for_identity(&self, identity: &ForgeIdentity) -> Result<Option<User>> {
        identity.validate()?;
        Ok(self.conn().query_row(
            "SELECT id, provider, host, forge_user_id, login, disabled, display_name FROM hub_users WHERE provider=?1 AND host=?2 AND forge_user_id=?3",
            params![identity.provider,identity.host,identity.user_id],
            |row| Ok(User { id:row.get(0)?, identity:ForgeIdentity {provider:row.get(1)?,host:row.get(2)?,user_id:row.get(3)?}, login:row.get(4)?,name:row.get(6)?,disabled:row.get(5)? }),
        ).optional()?)
    }

    pub(super) fn record_sign_in(&self, user: &str, method: &str, admin: bool) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx
            .query_row("SELECT 1 FROM hub_users WHERE id = ?1", [user], |_| Ok(()))
            .optional()?
            .is_none()
        {
            return Err(HubError::Invalid("unknown user".into()));
        }
        append(&tx, &Event::user_signed_in(user, method, admin)?)?;
        Ok(tx.commit()?)
    }

    pub(super) fn authenticate(&self, digest: &TokenDigest, now: i64) -> Result<Option<Principal>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT t.id, t.name, t.repository, t.expires_at,
                        u.id, u.provider, u.host, u.forge_user_id, u.login, t.repository_id,
                        t.read_only
                 FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
                 WHERE t.digest = ?1 AND t.revoked = 0 AND t.expires_at > ?2 AND u.disabled = 0",
                params![digest.as_str(), now],
                |row| {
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
                },
            )
            .optional()?)
    }

    pub(super) fn insert_browser_session(
        &self,
        owner: &str,
        digest: &TokenDigest,
        expires_at: i64,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM hub_browser_sessions WHERE expires_at <= ?1",
            [now],
        )?;
        let inserted = tx.execute(
            "INSERT INTO hub_browser_sessions (digest, owner, created_at, expires_at)
             SELECT ?1, id, ?3, ?4 FROM hub_users WHERE id = ?2 AND disabled = 0",
            params![digest.as_str(), owner, now, expires_at],
        )?;
        if inserted == 0 {
            return Err(HubError::Invalid("unknown or disabled owner".into()));
        }
        tx.execute(
            "DELETE FROM hub_browser_sessions WHERE owner = ?1 AND digest NOT IN
                 (SELECT digest FROM hub_browser_sessions WHERE owner = ?1
                  ORDER BY created_at DESC, digest LIMIT ?2)",
            params![owner, MAX_BROWSER_SESSIONS],
        )?;
        Ok(tx.commit()?)
    }

    pub(super) fn browser_session(
        &self,
        digest: &TokenDigest,
        now: i64,
        slide_to: i64,
    ) -> Result<Option<(User, i64)>> {
        let conn = self.conn();
        let found = conn
            .query_row(
                "SELECT u.id, u.provider, u.host, u.forge_user_id, u.login, u.disabled, s.expires_at, u.display_name
                 FROM hub_browser_sessions s JOIN hub_users u ON u.id = s.owner
                 WHERE s.digest = ?1 AND s.expires_at > ?2 AND s.created_at > ?3",
                params![digest.as_str(), now, now - BROWSER_SESSION_MAX_SECONDS],
                |row| {
                    Ok((
                        User {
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
                        row.get::<_, i64>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((user, expires_at)) = found else {
            return Ok(None);
        };
        if slide_to <= expires_at + SLIDE_STEP_SECONDS {
            return Ok(Some((user, expires_at)));
        }
        conn.execute(
            "UPDATE hub_browser_sessions SET expires_at = ?2 WHERE digest = ?1",
            params![digest.as_str(), slide_to],
        )?;
        Ok(Some((user, slide_to)))
    }

    pub(super) fn delete_browser_session(&self, digest: &TokenDigest) -> Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM hub_browser_sessions WHERE digest = ?1",
            [digest.as_str()],
        )? > 0)
    }
}
