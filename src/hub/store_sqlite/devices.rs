use super::*;

/// Revokes a live computer, its agent tokens, and the human sessions bound to it, in `tx`.
fn revoke_device_in(
    tx: &Transaction<'_>,
    device: &str,
    owner: Option<&str>,
    by: &str,
    now: i64,
) -> Result<bool> {
    let changed = tx.execute(
        "UPDATE hub_devices SET revoked_at = ?3, revoked_by = ?4
         WHERE id = ?1 AND revoked_at IS NULL AND (?2 IS NULL OR owner = ?2)",
        params![device, owner, now, by],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    tx.execute(
        "DELETE FROM hub_browser_sessions WHERE device_id = ?1",
        [device],
    )?;
    append(tx, &Event::device_revoked(device, by)?)?;
    let tokens = tx
        .prepare("SELECT id FROM hub_agent_tokens WHERE device_id = ?1 AND revoked = 0")?
        .query_map([device], |row| row.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    tx.execute(
        "UPDATE hub_agent_tokens SET revoked = 1 WHERE device_id = ?1 AND revoked = 0",
        [device],
    )?;
    for token in tokens {
        append(tx, &Event::token_revoked(&token, Some(by))?)?;
    }
    Ok(true)
}

fn local_ci_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LocalCiRow> {
    Ok(LocalCiRow {
        device_id: row.get(0)?,
        repository: row.get(1)?,
        owner: row.get(2)?,
        generation: row.get(3)?,
        document: row.get(4)?,
        digest: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn local_ci_load(conn: &Connection, device_id: &str) -> Result<Option<LocalCiDevice>> {
    conn.query_row(
        &format!("{LOCAL_CI_SELECT} WHERE device_id = ?1"),
        [device_id],
        local_ci_row,
    )
    .optional()?
    .map(LocalCiRow::verify)
    .transpose()
}

fn local_ci_seen(conn: &Connection, request_id: &str) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT device_id, fingerprint FROM local_ci_device_requests WHERE request_id = ?1",
            [request_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?)
}

/// A recorded request: the same fingerprint replays, any other use of the id conflicts.
fn local_ci_replay(
    tx: &Transaction<'_>,
    request: &LocalCiRequest,
    device_id: &str,
) -> Result<Option<LocalCiDeviceWrite>> {
    let Some((seen_device, fingerprint)) = local_ci_seen(tx, &request.request_id)? else {
        return Ok(None);
    };
    if seen_device != device_id || fingerprint != request.fingerprint {
        return Ok(Some(LocalCiDeviceWrite::Refused(
            LocalCiRefusal::RequestConflict,
        )));
    }
    let device = local_ci_load(tx, device_id)?
        .ok_or_else(|| HubError::Unavailable("stored local CI device record is missing".into()))?;
    Ok(Some(LocalCiDeviceWrite::Replayed(device)))
}

/// Records the new keys, the request and the event, then commits. A key already enrolled anywhere
/// refuses, and the dropped transaction rolls back the document write.
fn local_ci_finish(
    tx: Transaction<'_>,
    device_id: &str,
    request: &LocalCiRequest,
    plan: &LocalCiPlan,
) -> Result<LocalCiDeviceWrite> {
    for key in &plan.new_keys {
        let inserted = tx.execute(
            "INSERT INTO local_ci_device_keys (key_id, device_id) VALUES (?1, ?2)
             ON CONFLICT DO NOTHING",
            params![key, device_id],
        )?;
        if inserted == 0 {
            return Ok(LocalCiDeviceWrite::Refused(LocalCiRefusal::DuplicateKey));
        }
    }
    tx.execute(
        "INSERT INTO local_ci_device_requests (request_id, device_id, fingerprint)
         VALUES (?1, ?2, ?3)",
        params![request.request_id, device_id, request.fingerprint],
    )?;
    append(&tx, &plan.event)?;
    let device = local_ci_load(&tx, device_id)?
        .ok_or_else(|| HubError::Unavailable("stored local CI device record is missing".into()))?;
    tx.commit()?;
    Ok(LocalCiDeviceWrite::Applied(device))
}

impl SqliteStore {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn insert_device(
        &self,
        owner: &str,
        name: &str,
        digest: &TokenDigest,
        replaces: Option<&str>,
        app: Option<&str>,
        mcp_write: bool,
        now: i64,
    ) -> Result<String> {
        validate_device_name(name)?;
        let id = new_id("dev")?;
        let kind = if app.is_some() {
            crate::hub::device::DeviceKind::App
        } else {
            crate::hub::device::DeviceKind::Computer
        };
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
            "INSERT INTO hub_devices (id, owner, name, digest, created_at, last_used_at, app_id, kind, mcp_write)
             SELECT ?1, id, ?3, ?4, ?5, ?5, ?6, ?7, ?8 FROM hub_users WHERE id = ?2 AND disabled = 0",
            params![id, owner, name, digest.as_str(), now, app, kind.as_str(), i64::from(mcp_write)],
        )?;
        if inserted == 0 {
            return Err(HubError::Invalid("unknown or disabled owner".into()));
        }
        if let Some(old) = replaces {
            revoke_device_in(&tx, old, Some(owner), owner, now)?;
        }
        // One credential per person per app: reconnecting retires the earlier ones.
        if let Some(app) = app {
            let earlier = tx
                .prepare(
                    "SELECT id FROM hub_devices
                     WHERE owner = ?1 AND app_id = ?2 AND id <> ?3 AND revoked_at IS NULL",
                )?
                .query_map(params![owner, app, id], |row| row.get(0))?
                .collect::<std::result::Result<Vec<String>, _>>()?;
            for old in earlier {
                revoke_device_in(&tx, &old, Some(owner), owner, now)?;
            }
        }
        append(
            &tx,
            &Event::device_created(&id, owner, name, app, mcp_write)?,
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub(super) fn register_oauth_client(
        &self,
        name: &str,
        redirect_uris: &[String],
        now: i64,
    ) -> Result<Option<OAuthClient>> {
        validate_device_name(name)?;
        if redirect_uris.is_empty() {
            return Err(HubError::Invalid("redirect_uris must not be empty".into()));
        }
        let redirect_uris_json = serde_json::to_string(redirect_uris)
            .map_err(|e| HubError::Invalid(format!("encode redirect_uris: {e}")))?;
        let id = new_id("dcr")?;
        let expires_at = now + OAUTH_CLIENT_UNACTIVATED_TTL_SECONDS;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM hub_oauth_clients WHERE expires_at <= ?1",
            params![now],
        )?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM hub_oauth_clients", [], |row| {
            row.get(0)
        })?;
        if count >= MAX_OAUTH_CLIENTS {
            // Evict the oldest unactivated registration before refusing, so unauthenticated
            // floods cannot lock out legitimate clients or evict activated ones.
            let evicted = tx.execute(
                "DELETE FROM hub_oauth_clients WHERE id IN (
                     SELECT id FROM hub_oauth_clients
                     WHERE last_used_at IS NULL
                     ORDER BY created_at ASC, id ASC
                     LIMIT 1
                 )",
                [],
            )?;
            if evicted == 0 {
                tx.commit()?;
                return Ok(None);
            }
        }
        tx.execute(
            "INSERT INTO hub_oauth_clients (id, name, redirect_uris_json, created_at, last_used_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
            params![id, name, redirect_uris_json, now, expires_at],
        )?;
        tx.commit()?;
        Ok(Some(OAuthClient {
            id,
            name: name.to_owned(),
            redirect_uris: redirect_uris.to_vec(),
            created_at: now,
            last_used_at: None,
            expires_at,
        }))
    }

    pub(super) fn oauth_client(
        &self,
        id: &str,
        activate: bool,
        now: i64,
    ) -> Result<Option<OAuthClient>> {
        let conn = self.conn();
        let row = conn
            .query_row(
                "SELECT id, name, redirect_uris_json, created_at, last_used_at, expires_at
                 FROM hub_oauth_clients
                 WHERE id = ?1 AND expires_at > ?2",
                params![id, now],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, name, raw_uris, created_at, last_used_at, expires_at)) = row else {
            return Ok(None);
        };
        let redirect_uris: Vec<String> = serde_json::from_str(&raw_uris)
            .map_err(|_| HubError::Unavailable("corrupt oauth client redirect_uris".into()))?;
        if redirect_uris.is_empty() {
            return Err(HubError::Unavailable(
                "corrupt oauth client redirect_uris".into(),
            ));
        }
        let mut updated_last_used = last_used_at;
        let mut updated_expires = expires_at;
        if activate && last_used_at.is_none_or(|at| at <= now - DEVICE_TOUCH_SECONDS) {
            let next_expires = now + OAUTH_CLIENT_TTL_SECONDS;
            conn.execute(
                "UPDATE hub_oauth_clients SET last_used_at = ?2, expires_at = ?3 WHERE id = ?1",
                params![id, now, next_expires],
            )?;
            updated_last_used = Some(now);
            updated_expires = next_expires;
        }
        Ok(Some(OAuthClient {
            id,
            name,
            redirect_uris,
            created_at,
            last_used_at: updated_last_used,
            expires_at: updated_expires,
        }))
    }

    pub(super) fn insert_cloud_credential(
        &self,
        owner: &str,
        name: &str,
        digest: &TokenDigest,
        allowed_repositories: Option<&[String]>,
        now: i64,
    ) -> Result<String> {
        validate_device_name(name)?;
        let validated = allowed_repositories
            .map(crate::hub::device::validate_allowed_repositories)
            .transpose()?;
        let encoded = crate::hub::device::encode_allowed_repositories(validated.as_deref())?;
        let id = new_id("dev")?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
            "INSERT INTO hub_devices (id, owner, name, digest, created_at, last_used_at, app_id, kind, allowed_repositories)
             SELECT ?1, id, ?3, ?4, ?5, ?5, NULL, 'cloud', ?6 FROM hub_users WHERE id = ?2 AND disabled = 0",
            params![id, owner, name, digest.as_str(), now, encoded],
        )?;
        if inserted == 0 {
            return Err(HubError::Invalid("unknown or disabled owner".into()));
        }
        append(
            &tx,
            &Event::cloud_credential_created(&id, owner, name, validated.as_deref())?,
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub(super) fn enroll_local_ci_device(
        &self,
        repository: &str,
        owner: &str,
        by: &str,
        authorization: &DeviceAuthorization,
        request: &LocalCiRequest,
        now: i64,
    ) -> Result<LocalCiDeviceWrite> {
        let plan = plan_local_ci_enroll(repository, by, authorization, request)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(write) = local_ci_replay(&tx, request, &authorization.device_id)? {
            return Ok(write);
        }
        let label = tx
            .query_row(
                "SELECT host, full_name FROM hub_repositories WHERE id = ?1",
                [repository],
                |row| {
                    Ok(local_ci_label(
                        &row.get::<_, String>(0)?,
                        &row.get::<_, String>(1)?,
                    ))
                },
            )
            .optional()?;
        if label.as_deref() != Some(authorization.repository.as_str()) {
            return Err(HubError::Invalid(
                "unknown repository for that label".into(),
            ));
        }
        let enabled = tx
            .query_row(
                "SELECT disabled = 0 FROM hub_users WHERE id = ?1",
                [owner],
                |row| row.get::<_, bool>(0),
            )
            .optional()?;
        if enabled != Some(true) {
            return Err(HubError::Invalid("unknown or disabled owner".into()));
        }
        let inserted = tx.execute(
            "INSERT INTO local_ci_devices
                 (device_id, repository, owner, generation, document, digest, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7) ON CONFLICT DO NOTHING",
            params![
                authorization.device_id,
                repository,
                owner,
                plan.generation,
                plan.document,
                plan.digest,
                now
            ],
        )?;
        if inserted == 0 {
            return Ok(LocalCiDeviceWrite::Refused(LocalCiRefusal::DeviceExists));
        }
        local_ci_finish(tx, &authorization.device_id, request, &plan)
    }

    pub(super) fn change_local_ci_device(
        &self,
        device_id: &str,
        expected_generation: u64,
        by: &str,
        next: &DeviceAuthorization,
        request: &LocalCiRequest,
        now: i64,
    ) -> Result<LocalCiDeviceWrite> {
        request.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(write) = local_ci_replay(&tx, request, device_id)? {
            return Ok(write);
        }
        let Some(current) = local_ci_load(&tx, device_id)? else {
            return Ok(LocalCiDeviceWrite::Refused(LocalCiRefusal::UnknownDevice));
        };
        if current.authorization.generation != expected_generation {
            return Ok(LocalCiDeviceWrite::Refused(
                LocalCiRefusal::StaleGeneration {
                    current: current.authorization.generation,
                },
            ));
        }
        let plan = plan_local_ci_change(&current, by, next, request)?;
        let changed = tx.execute(
            "UPDATE local_ci_devices SET generation = ?2, document = ?3, digest = ?4, updated_at = ?5
             WHERE device_id = ?1 AND generation = ?6",
            params![device_id, plan.generation, plan.document, plan.digest, now, plan.generation - 1],
        )?;
        if changed == 0 {
            return Ok(LocalCiDeviceWrite::Refused(
                LocalCiRefusal::StaleGeneration {
                    current: current.authorization.generation,
                },
            ));
        }
        local_ci_finish(tx, device_id, request, &plan)
    }

    pub(super) fn local_ci_device(&self, device_id: &str) -> Result<Option<LocalCiDevice>> {
        local_ci_load(&self.conn(), device_id)
    }

    pub(super) fn local_ci_devices(
        &self,
        repository: &str,
        owner: Option<&str>,
    ) -> Result<Vec<LocalCiDevice>> {
        let conn = self.conn();
        conn.prepare(&format!(
            "{LOCAL_CI_SELECT} WHERE repository = ?1 AND (?2 IS NULL OR owner = ?2)
             ORDER BY device_id LIMIT ?3"
        ))?
        .query_map(params![repository, owner, LIST_LIMIT], local_ci_row)?
        .map(|row| row?.verify())
        .collect()
    }

    pub(super) fn local_ci_request(&self, request_id: &str) -> Result<Option<(String, String)>> {
        local_ci_seen(&self.conn(), request_id)
    }

    pub(super) fn local_ci_device_events(&self, device_id: &str) -> Result<Vec<HubEvent>> {
        let conn = self.conn();
        conn.prepare(
            "SELECT seq, id, at, kind, subject, data FROM hub_events
             WHERE subject = ?1 AND kind IN ('local_ci_device_enrolled', 'local_ci_device_rotated',
                           'local_ci_device_revoked')
             ORDER BY seq LIMIT ?2",
        )?
        .query_map(params![device_id, LIST_LIMIT], |row| {
            Ok(HubEvent {
                seq: row.get(0)?,
                id: row.get(1)?,
                at: row.get(2)?,
                kind: row.get(3)?,
                subject: row.get(4)?,
                data: row.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
    }

    pub(super) fn token_allowed_repositories(&self, token_id: &str) -> Result<Option<Vec<String>>> {
        let conn = self.conn();
        let raw: Option<Option<String>> = conn
            .query_row(
                "SELECT d.allowed_repositories
                 FROM hub_agent_tokens t
                 JOIN hub_devices d ON d.id = t.device_id
                 WHERE t.id = ?1",
                [token_id],
                |row| row.get(0),
            )
            .optional()?;
        crate::hub::device::decode_allowed_repositories(raw.flatten())
    }

    pub(super) fn authenticate_device(
        &self,
        digest: &TokenDigest,
        now: i64,
        touch: bool,
    ) -> Result<Option<DevicePrincipal>> {
        let conn = self.conn();
        let raw_found = conn
            .query_row(
                "SELECT d.id, d.name, d.created_at, d.last_used_at,
                        u.id, u.provider, u.host, u.forge_user_id, u.login, u.disabled,
                        d.app_id, d.kind, d.allowed_repositories, d.mcp_write
                 FROM hub_devices d JOIN hub_users u ON u.id = d.owner
                 WHERE d.digest = ?1 AND d.revoked_at IS NULL
                   AND COALESCE(d.last_used_at, d.created_at) > ?2",
                params![digest.as_str(), now - DEVICE_IDLE_SECONDS],
                |row| {
                    let app_id: Option<String> = row.get(10)?;
                    let kind_raw: String = row.get(11)?;
                    let allowed_raw: Option<String> = row.get(12)?;
                    let mcp_write = row.get::<_, i64>(13)? != 0;
                    Ok((
                        DevicePrincipal {
                            device_id: row.get(0)?,
                            name: row.get(1)?,
                            kind: crate::hub::device::DeviceKind::from_db(
                                &kind_raw,
                                app_id.as_deref(),
                            ),
                            allowed_repositories: None,
                            created_at: row.get(2)?,
                            last_used_at: row.get(3)?,
                            owner: User {
                                id: row.get(4)?,
                                identity: ForgeIdentity {
                                    provider: row.get(5)?,
                                    host: row.get(6)?,
                                    user_id: row.get(7)?,
                                },
                                login: row.get(8)?,
                                name: None,
                                disabled: row.get(9)?,
                            },
                            app_id,
                            mcp_write,
                        },
                        allowed_raw,
                    ))
                },
            )
            .optional()?;
        let found = match raw_found {
            Some((mut device, allowed_raw)) => {
                device.allowed_repositories =
                    crate::hub::device::decode_allowed_repositories(allowed_raw)?;
                Some(device)
            }
            None => None,
        };
        if touch
            && let Some(device) = found.as_ref()
            && device
                .last_used_at
                .is_none_or(|at| at <= now - DEVICE_TOUCH_SECONDS)
        {
            conn.execute(
                "UPDATE hub_devices SET last_used_at = ?2 WHERE id = ?1",
                params![device.device_id, now],
            )?;
        }
        Ok(found)
    }

    pub(super) fn devices(&self, owner: Option<&str>, now: i64) -> Result<Vec<Device>> {
        let conn = self.conn();
        let raw_devices = conn
            .prepare(
                "SELECT d.id, d.name, d.created_at, d.last_used_at, d.revoked_at,
                        u.id, u.provider, u.host, u.forge_user_id, u.login, u.disabled,
                        d.app_id, d.kind, d.allowed_repositories, d.mcp_write
                 FROM hub_devices d JOIN hub_users u ON u.id = d.owner
                 WHERE (?1 IS NULL OR d.owner = ?1)
                   AND (d.revoked_at IS NULL OR d.revoked_at > ?3)
                 ORDER BY d.revoked_at IS NULL DESC, d.created_at DESC, d.id DESC LIMIT ?2",
            )?
            .query_map(params![owner, MAX_DEVICES, now - REFUSAL_SECONDS], |row| {
                let app_id: Option<String> = row.get(11)?;
                let kind_raw: String = row.get(12)?;
                let allowed_raw: Option<String> = row.get(13)?;
                let mcp_write = row.get::<_, i64>(14)? != 0;
                Ok((
                    Device {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        kind: crate::hub::device::DeviceKind::from_db(&kind_raw, app_id.as_deref()),
                        allowed_repositories: None,
                        created_at: row.get(2)?,
                        last_used_at: row.get(3)?,
                        revoked_at: row.get(4)?,
                        owner: User {
                            id: row.get(5)?,
                            identity: ForgeIdentity {
                                provider: row.get(6)?,
                                host: row.get(7)?,
                                user_id: row.get(8)?,
                            },
                            login: row.get(9)?,
                            name: None,
                            disabled: row.get(10)?,
                        },
                        repositories: Vec::new(),
                        app_id,
                        mcp_write,
                    },
                    allowed_raw,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut devices = Vec::with_capacity(raw_devices.len());
        for (mut device, allowed_raw) in raw_devices {
            device.allowed_repositories =
                crate::hub::device::decode_allowed_repositories(allowed_raw)?;
            devices.push(device);
        }
        let mut statement = conn.prepare(
            "SELECT DISTINCT repository FROM hub_agent_tokens
             WHERE device_id = ?1 AND revoked = 0 AND expires_at > ?2 AND read_only = 0
             ORDER BY repository",
        )?;
        for device in &mut devices {
            device.repositories = statement
                .query_map(params![device.id, now], |row| row.get(0))?
                .collect::<std::result::Result<Vec<String>, _>>()?;
        }
        Ok(devices)
    }

    pub(super) fn revoke_device(
        &self,
        device: &str,
        owner: Option<&str>,
        by: &str,
        now: i64,
    ) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let revoked = revoke_device_in(&tx, device, owner, by, now)?;
        tx.commit()?;
        Ok(revoked)
    }

    pub(super) fn revoke_unregistered_apps(
        &self,
        registered: &[String],
        by: &str,
        now: i64,
    ) -> Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stale = tx
            .prepare("SELECT id, app_id FROM hub_devices WHERE app_id IS NOT NULL AND revoked_at IS NULL")?
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut revoked = 0;
        for (id, app) in stale {
            if !is_dynamic_oauth_client(&app)
                && !registered.contains(&app)
                && revoke_device_in(&tx, &id, None, by, now)?
            {
                revoked += 1;
            }
        }
        tx.commit()?;
        Ok(revoked)
    }

    pub(super) fn rename_device(&self, device: &str, owner: &str, name: &str) -> Result<bool> {
        validate_device_name(name)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE hub_devices SET name = ?3
             WHERE id = ?1 AND owner = ?2 AND revoked_at IS NULL AND name <> ?3",
            params![device, owner, name],
        )?;
        if changed > 0 {
            append(&tx, &Event::device_renamed(device, name)?)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub(super) fn insert_device_token(
        &self,
        token: &NewAgentToken,
        device: &str,
        auto: bool,
    ) -> Result<String> {
        let now = unix_now();
        token.validate(now)?;
        let id = new_id("tok")?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
            "INSERT INTO hub_agent_tokens
                 (id, owner, name, repository, digest, expires_at, created_at, repository_id,
                  read_only, device_id)
             SELECT ?1, u.id, ?3, ?4, ?5, ?6, ?7, ?8, ?9, d.id
             FROM hub_users u JOIN hub_devices d ON d.owner = u.id
             WHERE u.id = ?2 AND u.disabled = 0 AND d.id = ?10 AND d.revoked_at IS NULL",
            params![
                id,
                token.owner,
                token.name,
                token.repository,
                token.digest.as_str(),
                token.expires_at,
                now,
                token.repository_id,
                token.read_only,
                device
            ],
        )?;
        if inserted == 0 {
            return Err(HubError::Unauthorized);
        }
        append(&tx, &Event::token_created(&id, token)?)?;
        if auto {
            append(&tx, &Event::auto_connected(device, &id, &token.repository)?)?;
        }
        tx.commit()?;
        Ok(id)
    }
}
