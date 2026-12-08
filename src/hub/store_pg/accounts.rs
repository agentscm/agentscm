use super::*;

fn user_from_row(row: &postgres::Row) -> User {
    User {
        id: row.get(0),
        identity: ForgeIdentity {
            provider: row.get(1),
            host: row.get(2),
            user_id: row.get(3),
        },
        login: row.get(4),
        name: row.get(6),
        disabled: row.get(5),
    }
}

impl PgStore {
    pub(super) fn upsert_user(&self, identity: &ForgeIdentity, login: &str) -> Result<User> {
        identity.validate()?;
        validate_login(login)?;
        let select_sql = store_sql::user_for_upsert_select(store_sql::SqlDialect::Postgres);
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let id = new_id("usr")?;
            let inserted = tx.execute(
                store_sql::USER_INSERT,
                &[
                    &id,
                    &identity.provider,
                    &identity.host,
                    &identity.user_id,
                    &login,
                    &unix_now(),
                ],
            )?;
            let (id, name, disabled) = if inserted > 0 {
                append(&mut tx, &Event::user_created(&id, identity, login)?)?;
                (id, None, false)
            } else {
                // The lock serializes concurrent logins for the same identity.
                let row = tx.query_one(
                    &select_sql,
                    &[&identity.provider, &identity.host, &identity.user_id],
                )?;
                let (id, previous): (String, String) = (row.get(0), row.get(1));
                if previous != login {
                    tx.execute(store_sql::USER_UPDATE_LOGIN, &[&id, &login])?;
                    append(&mut tx, &Event::user_login_changed(&id, &previous, login)?)?;
                }
                (id, row.get(2), row.get(3))
            };
            tx.commit()?;
            Ok(User {
                id,
                identity: identity.clone(),
                login: login.to_owned(),
                name,
                disabled,
            })
        })
    }

    pub(super) fn set_user_name(&self, user: &str, name: Option<&str>) -> Result<()> {
        validate_display_name(name)?;
        self.run(false, |client| {
            let changed = client.execute(store_sql::USER_UPDATE_NAME, &[&user, &name])?;
            if changed == 0 {
                return Err(HubError::Invalid("unknown user".into()));
            }
            Ok(())
        })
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
        let sql = store_sql::agent_token_insert(store_sql::SqlDialect::Postgres);
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let inserted = tx.execute(
                &sql,
                &[
                    &id,
                    &token.owner,
                    &token.name,
                    &token.repository,
                    &token.digest.as_str(),
                    &token.expires_at,
                    &now,
                    &token.repository_id,
                    &token.read_only,
                ],
            )?;
            if inserted == 0 {
                return Err(HubError::Invalid("unknown or disabled owner".into()));
            }
            append(&mut tx, &Event::token_created(&id, token)?)?;
            tx.commit()?;
            Ok(id.clone())
        })
    }

    pub(super) fn revoke_owned_agent_token(&self, owner: &str, token: &str) -> Result<bool> {
        self.revoke(Some(owner), token)
    }

    pub(super) fn list_agent_tokens(&self, owner: &str) -> Result<Vec<AgentToken>> {
        self.run(true, |client| {
            let rows = client.query(store_sql::AGENT_TOKEN_LIST, &[&owner, &LIST_LIMIT])?;
            Ok(rows
                .iter()
                .map(|row| AgentToken {
                    id: row.get(0),
                    name: row.get(1),
                    repository: row.get(2),
                    repository_id: row.get(3),
                    expires_at: row.get(4),
                    revoked: row.get(5),
                    created_at: row.get(6),
                    read_only: row.get(7),
                })
                .collect())
        })
    }

    pub(super) fn list_users(&self) -> Result<Vec<User>> {
        self.run(true, |client| {
            let rows = client.query(store_sql::USER_LIST, &[&LIST_LIMIT])?;
            Ok(rows.iter().map(user_from_row).collect())
        })
    }

    pub(super) fn user_by_id(&self, id: &str) -> Result<Option<User>> {
        self.run(true, |client| {
            Ok(client
                .query_opt(store_sql::USER_BY_ID, &[&id])?
                .as_ref()
                .map(user_from_row))
        })
    }

    pub(super) fn user_created_at(&self, id: &str) -> Result<Option<i64>> {
        self.run(true, |client| {
            Ok(client
                .query_opt(store_sql::USER_CREATED_AT, &[&id])?
                .map(|row| row.get(0)))
        })
    }

    pub(super) fn user_for_identity(&self, identity: &ForgeIdentity) -> Result<Option<User>> {
        identity.validate()?;
        self.run(true, |client| {
            Ok(client
                .query_opt(
                    store_sql::USER_BY_IDENTITY,
                    &[&identity.provider, &identity.host, &identity.user_id],
                )?
                .as_ref()
                .map(user_from_row))
        })
    }

    pub(super) fn record_sign_in(&self, user: &str, method: &str, admin: bool) -> Result<()> {
        let exists_sql = store_sql::user_exists_select(store_sql::SqlDialect::Postgres);
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            if tx.query_opt(&exists_sql, &[&user])?.is_none() {
                return Err(HubError::Invalid("unknown user".into()));
            }
            append(&mut tx, &Event::user_signed_in(user, method, admin)?)?;
            Ok(tx.commit()?)
        })
    }

    pub(super) fn authenticate(&self, digest: &TokenDigest, now: i64) -> Result<Option<Principal>> {
        let sql = store_sql::authenticate_select(store_sql::SqlDialect::Postgres);
        self.run(true, |client| {
            let row = client.query_opt(&sql, &[&digest.as_str(), &now])?;
            Ok(row.map(|row| Principal {
                token_id: row.get(0),
                name: row.get(1),
                repository: row.get(2),
                repository_id: row.get(9),
                expires_at: row.get(3),
                read_only: row.get(10),
                owner: User {
                    id: row.get(4),
                    identity: ForgeIdentity {
                        provider: row.get(5),
                        host: row.get(6),
                        user_id: row.get(7),
                    },
                    login: row.get(8),
                    name: None,
                    disabled: false,
                },
            }))
        })
    }

    pub(super) fn insert_browser_session(
        &self,
        owner: &str,
        digest: &TokenDigest,
        expires_at: i64,
        now: i64,
    ) -> Result<()> {
        let insert_sql = store_sql::browser_session_insert(store_sql::SqlDialect::Postgres);
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            tx.execute(store_sql::BROWSER_SESSION_PRUNE_EXPIRED, &[&now])?;
            let inserted =
                tx.execute(&insert_sql, &[&digest.as_str(), &owner, &now, &expires_at])?;
            if inserted == 0 {
                return Err(HubError::Invalid("unknown or disabled owner".into()));
            }
            tx.execute(
                store_sql::BROWSER_SESSION_PRUNE_EXCESS,
                &[&owner, &MAX_BROWSER_SESSIONS],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub(super) fn browser_session(
        &self,
        digest: &TokenDigest,
        now: i64,
        slide_to: i64,
    ) -> Result<Option<(User, i64)>> {
        self.run(false, |client| {
            let Some(row) = client.query_opt(
                store_sql::BROWSER_SESSION_SELECT,
                &[&digest.as_str(), &now, &(now - BROWSER_SESSION_MAX_SECONDS)],
            )?
            else {
                return Ok(None);
            };
            let expires_at: i64 = row.get(6);
            let user = User {
                id: row.get(0),
                identity: ForgeIdentity {
                    provider: row.get(1),
                    host: row.get(2),
                    user_id: row.get(3),
                },
                login: row.get(4),
                name: row.get(7),
                disabled: row.get(5),
            };
            if slide_to <= expires_at + SLIDE_STEP_SECONDS {
                return Ok(Some((user, expires_at)));
            }
            client.execute(
                store_sql::BROWSER_SESSION_SLIDE,
                &[&digest.as_str(), &slide_to],
            )?;
            Ok(Some((user, slide_to)))
        })
    }

    pub(super) fn delete_browser_session(&self, digest: &TokenDigest) -> Result<bool> {
        self.run(false, |client| {
            Ok(client.execute(store_sql::BROWSER_SESSION_DELETE, &[&digest.as_str()])? > 0)
        })
    }
}
