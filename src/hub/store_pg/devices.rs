use super::*;

/// Revokes a live computer, its agent tokens, and the human sessions bound to it, in `tx`.
fn revoke_device_in(
    tx: &mut postgres::Transaction<'_>,
    device: &str,
    owner: Option<&str>,
    by: &str,
    now: i64,
) -> Result<bool> {
    let changed = tx.execute(
        "UPDATE hub_devices SET revoked_at = $3, revoked_by = $4
         WHERE id = $1 AND revoked_at IS NULL AND ($2::text IS NULL OR owner = $2)",
        &[&device, &owner, &now, &by],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    tx.execute(
        "DELETE FROM hub_browser_sessions WHERE device_id = $1",
        &[&device],
    )?;
    append(tx, &Event::device_revoked(device, by)?)?;
    let tokens: Vec<String> = tx
        .query(
            "UPDATE hub_agent_tokens SET revoked = TRUE WHERE device_id = $1 AND NOT revoked
             RETURNING id",
            &[&device],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    for token in tokens {
        append(tx, &Event::token_revoked(&token, Some(by))?)?;
    }
    Ok(true)
}

fn local_ci_row(row: &postgres::Row) -> LocalCiRow {
    LocalCiRow {
        device_id: row.get(0),
        repository: row.get(1),
        owner: row.get(2),
        generation: row.get(3),
        document: row.get(4),
        digest: row.get(5),
        created_at: row.get(6),
        updated_at: row.get(7),
    }
}

fn local_ci_load(
    client: &mut impl postgres::GenericClient,
    device_id: &str,
) -> Result<Option<LocalCiDevice>> {
    client
        .query_opt(
            &format!("{LOCAL_CI_SELECT} WHERE device_id = $1"),
            &[&device_id],
        )?
        .map(|row| local_ci_row(&row).verify())
        .transpose()
}

fn local_ci_seen(
    client: &mut impl postgres::GenericClient,
    request_id: &str,
) -> Result<Option<(String, String)>> {
    Ok(client
        .query_opt(
            "SELECT device_id, fingerprint FROM local_ci_device_requests WHERE request_id = $1",
            &[&request_id],
        )?
        .map(|row| (row.get(0), row.get(1))))
}

/// A recorded request: the same fingerprint replays, any other use of the id conflicts.
fn local_ci_replay(
    tx: &mut postgres::Transaction<'_>,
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
    mut tx: postgres::Transaction<'_>,
    device_id: &str,
    request: &LocalCiRequest,
    plan: &LocalCiPlan,
) -> Result<LocalCiDeviceWrite> {
    for key in &plan.new_keys {
        let inserted = tx.execute(
            "INSERT INTO local_ci_device_keys (key_id, device_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
            &[key, &device_id],
        )?;
        if inserted == 0 {
            return Ok(LocalCiDeviceWrite::Refused(LocalCiRefusal::DuplicateKey));
        }
    }
    tx.execute(
        "INSERT INTO local_ci_device_requests (request_id, device_id, fingerprint)
         VALUES ($1, $2, $3)",
        &[&request.request_id, &device_id, &request.fingerprint],
    )?;
    append(&mut tx, &plan.event)?;
    let device = local_ci_load(&mut tx, device_id)?
        .ok_or_else(|| HubError::Unavailable("stored local CI device record is missing".into()))?;
    tx.commit()?;
    Ok(LocalCiDeviceWrite::Applied(device))
}

impl PgStore {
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
        let kind_str = kind.as_str();
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            // Taken before any other lock: without it two racing connects each miss the
            // other's uncommitted row below and both stay live.
            if let Some(app) = app {
                tx.execute(
                    "SELECT pg_advisory_xact_lock($1, hashtext($2))",
                    &[&APP_CONNECT_LOCK_CLASS, &format!("{owner}\n{app}")],
                )?;
            }
            let inserted = tx.execute(
                "INSERT INTO hub_devices (id, owner, name, digest, created_at, last_used_at, app_id, kind, mcp_write)
                 SELECT $1, id, $3, $4, $5, $5, $6, $7, $8 FROM hub_users WHERE id = $2 AND NOT disabled
                 FOR SHARE",
                &[&id, &owner, &name, &digest.as_str(), &now, &app, &kind_str, &mcp_write],
            )?;
            if inserted == 0 {
                return Err(HubError::Invalid("unknown or disabled owner".into()));
            }
            // The old computer goes first, so its row lock precedes the event lock, as a
            // concurrent mint through it takes them.
            if let Some(old) = replaces {
                revoke_device_in(&mut tx, old, Some(owner), owner, now)?;
            }
            // One credential per person per app: reconnecting retires the earlier ones.
            if let Some(app) = app {
                let earlier: Vec<String> = tx
                    .query(
                        "SELECT id FROM hub_devices
                         WHERE owner = $1 AND app_id = $2 AND id <> $3 AND revoked_at IS NULL
                         ORDER BY id",
                        &[&owner, &app, &id],
                    )?
                    .iter()
                    .map(|row| row.get(0))
                    .collect();
                for old in earlier {
                    revoke_device_in(&mut tx, &old, Some(owner), owner, now)?;
                }
            }
            append(
                &mut tx,
                &Event::device_created(&id, owner, name, app, mcp_write)?,
            )?;
            tx.commit()?;
            Ok(id.clone())
        })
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
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            tx.execute(
                "SELECT pg_advisory_xact_lock($1, 0)",
                &[&OAUTH_CLIENT_REGISTER_LOCK_CLASS],
            )?;
            tx.execute(
                "DELETE FROM hub_oauth_clients WHERE expires_at <= $1",
                &[&now],
            )?;
            let count: i64 = tx
                .query_one("SELECT COUNT(*) FROM hub_oauth_clients", &[])?
                .get(0);
            if count >= MAX_OAUTH_CLIENTS {
                let evicted = tx.execute(
                    "DELETE FROM hub_oauth_clients WHERE id IN (
                         SELECT id FROM hub_oauth_clients
                         WHERE last_used_at IS NULL
                         ORDER BY created_at ASC, id ASC
                         LIMIT 1
                     )",
                    &[],
                )?;
                if evicted == 0 {
                    tx.commit()?;
                    return Ok(None);
                }
            }
            tx.execute(
                "INSERT INTO hub_oauth_clients (id, name, redirect_uris_json, created_at, last_used_at, expires_at)
                 VALUES ($1, $2, $3, $4, NULL, $5)",
                &[&id, &name, &redirect_uris_json, &now, &expires_at],
            )?;
            tx.commit()?;
            Ok(Some(OAuthClient {
                id: id.clone(),
                name: name.to_owned(),
                redirect_uris: redirect_uris.to_vec(),
                created_at: now,
                last_used_at: None,
                expires_at,
            }))
        })
    }

    pub(super) fn oauth_client(
        &self,
        id: &str,
        activate: bool,
        now: i64,
    ) -> Result<Option<OAuthClient>> {
        self.run(false, |client| {
            let row = client.query_opt(
                "SELECT id, name, redirect_uris_json, created_at, last_used_at, expires_at
                 FROM hub_oauth_clients
                 WHERE id = $1 AND expires_at > $2",
                &[&id, &now],
            )?;
            let Some(row) = row else {
                return Ok(None);
            };
            let id: String = row.get(0);
            let name: String = row.get(1);
            let raw_uris: String = row.get(2);
            let created_at: i64 = row.get(3);
            let last_used_at: Option<i64> = row.get(4);
            let expires_at: i64 = row.get(5);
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
                client.execute(
                    "UPDATE hub_oauth_clients SET last_used_at = $2, expires_at = $3 WHERE id = $1",
                    &[&id, &now, &next_expires],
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
        })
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
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let inserted = tx.execute(
                "INSERT INTO hub_devices (id, owner, name, digest, created_at, last_used_at, app_id, kind, allowed_repositories)
                 SELECT $1, id, $3, $4, $5, $5, NULL, 'cloud', $6 FROM hub_users WHERE id = $2 AND NOT disabled
                 FOR SHARE",
                &[&id, &owner, &name, &digest.as_str(), &now, &encoded],
            )?;
            if inserted == 0 {
                return Err(HubError::Invalid("unknown or disabled owner".into()));
            }
            append(
                &mut tx,
                &Event::cloud_credential_created(&id, owner, name, validated.as_deref())?,
            )?;
            tx.commit()?;
            Ok(id.clone())
        })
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
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            // The inserts below take FOR KEY SHARE on these rows through their foreign keys, while
            // other writers lock a row FOR UPDATE and then take the event lock. Taking the row
            // locks first keeps one lock order: row locks, then the event lock. FOR KEY SHARE
            // does not conflict with a disable or a rename, so the label and the disabled flag
            // are read below, after the event lock that those writers hold until they commit.
            tx.execute(
                "SELECT 1 FROM hub_repositories WHERE id = $1 FOR KEY SHARE",
                &[&repository],
            )?;
            tx.execute(
                "SELECT 1 FROM hub_users WHERE id = $1 FOR KEY SHARE",
                &[&owner],
            )?;
            // Serializes device writes.
            tx.execute("SELECT pg_advisory_xact_lock($1)", &[&EVENT_LOCK])?;
            if let Some(write) = local_ci_replay(&mut tx, request, &authorization.device_id)? {
                return Ok(write);
            }
            let label = tx
                .query_opt(
                    "SELECT host, full_name FROM hub_repositories WHERE id = $1",
                    &[&repository],
                )?
                .map(|row| local_ci_label(&row.get::<_, String>(0), &row.get::<_, String>(1)));
            let enabled = tx
                .query_opt("SELECT NOT disabled FROM hub_users WHERE id = $1", &[&owner])?
                .map(|row| row.get::<_, bool>(0));
            if label.as_deref() != Some(authorization.repository.as_str()) {
                return Err(HubError::Invalid("unknown repository for that label".into()));
            }
            if enabled != Some(true) {
                return Err(HubError::Invalid("unknown or disabled owner".into()));
            }
            let inserted = tx.execute(
                "INSERT INTO local_ci_devices
                     (device_id, repository, owner, generation, document, digest, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $7) ON CONFLICT DO NOTHING",
                &[
                    &authorization.device_id,
                    &repository,
                    &owner,
                    &plan.generation,
                    &plan.document,
                    &plan.digest,
                    &now,
                ],
            )?;
            if inserted == 0 {
                return Ok(LocalCiDeviceWrite::Refused(LocalCiRefusal::DeviceExists));
            }
            local_ci_finish(tx, &authorization.device_id, request, &plan)
        })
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
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            tx.execute("SELECT pg_advisory_xact_lock($1)", &[&EVENT_LOCK])?;
            if let Some(write) = local_ci_replay(&mut tx, request, device_id)? {
                return Ok(write);
            }
            let Some(current) = local_ci_load(&mut tx, device_id)? else {
                return Ok(LocalCiDeviceWrite::Refused(LocalCiRefusal::UnknownDevice));
            };
            if current.authorization.generation != expected_generation {
                return Ok(LocalCiDeviceWrite::Refused(LocalCiRefusal::StaleGeneration {
                    current: current.authorization.generation,
                }));
            }
            let plan = plan_local_ci_change(&current, by, next, request)?;
            let changed = tx.execute(
                "UPDATE local_ci_devices SET generation = $2, document = $3, digest = $4, updated_at = $5
                 WHERE device_id = $1 AND generation = $6",
                &[
                    &device_id,
                    &plan.generation,
                    &plan.document,
                    &plan.digest,
                    &now,
                    &(plan.generation - 1),
                ],
            )?;
            if changed == 0 {
                return Ok(LocalCiDeviceWrite::Refused(LocalCiRefusal::StaleGeneration {
                    current: current.authorization.generation,
                }));
            }
            local_ci_finish(tx, device_id, request, &plan)
        })
    }

    pub(super) fn local_ci_device(&self, device_id: &str) -> Result<Option<LocalCiDevice>> {
        self.run(true, |client| local_ci_load(client, device_id))
    }

    pub(super) fn local_ci_devices(
        &self,
        repository: &str,
        owner: Option<&str>,
    ) -> Result<Vec<LocalCiDevice>> {
        self.run(true, |client| {
            client
                .query(
                    &format!(
                        "{LOCAL_CI_SELECT} WHERE repository = $1 AND ($2::TEXT IS NULL OR owner = $2)
                         ORDER BY device_id LIMIT $3"
                    ),
                    &[&repository, &owner, &LIST_LIMIT],
                )?
                .iter()
                .map(|row| local_ci_row(row).verify())
                .collect()
        })
    }

    pub(super) fn local_ci_request(&self, request_id: &str) -> Result<Option<(String, String)>> {
        self.run(true, |client| local_ci_seen(client, request_id))
    }

    pub(super) fn local_ci_device_events(&self, device_id: &str) -> Result<Vec<HubEvent>> {
        self.run(true, |client| {
            let rows = client.query(
                "SELECT seq, id, at, kind, subject, data FROM hub_events
                 WHERE subject = $1 AND kind IN ('local_ci_device_enrolled', 'local_ci_device_rotated',
                           'local_ci_device_revoked')
                 ORDER BY seq LIMIT $2",
                &[&device_id, &LIST_LIMIT],
            )?;
            Ok(rows
                .iter()
                .map(|row| HubEvent {
                    seq: row.get(0),
                    id: row.get(1),
                    at: row.get(2),
                    kind: row.get(3),
                    subject: row.get(4),
                    data: row.get(5),
                })
                .collect())
        })
    }

    pub(super) fn token_allowed_repositories(&self, token_id: &str) -> Result<Option<Vec<String>>> {
        self.run(true, |client| {
            let raw: Option<Option<String>> = client
                .query_opt(
                    "SELECT d.allowed_repositories
                     FROM hub_agent_tokens t
                     JOIN hub_devices d ON d.id = t.device_id
                     WHERE t.id = $1",
                    &[&token_id],
                )?
                .map(|row| row.get(0));
            crate::hub::device::decode_allowed_repositories(raw.flatten())
        })
    }

    pub(super) fn authenticate_device(
        &self,
        digest: &TokenDigest,
        now: i64,
        touch: bool,
    ) -> Result<Option<DevicePrincipal>> {
        self.run(false, |client| {
            let found = client
                .query_opt(
                    "SELECT d.id, d.name, d.created_at, d.last_used_at,
                            u.id, u.provider, u.host, u.forge_user_id, u.login, u.disabled,
                            d.app_id, d.kind, d.allowed_repositories, d.mcp_write
                     FROM hub_devices d JOIN hub_users u ON u.id = d.owner
                     WHERE d.digest = $1 AND d.revoked_at IS NULL
                       AND COALESCE(d.last_used_at, d.created_at) > $2",
                    &[&digest.as_str(), &(now - DEVICE_IDLE_SECONDS)],
                )?
                .map(|row| -> Result<DevicePrincipal> {
                    let app_id: Option<String> = row.get(10);
                    let kind_raw: String = row.get(11);
                    let allowed_raw: Option<String> = row.get(12);
                    let mcp_write: bool = row.get(13);
                    Ok(DevicePrincipal {
                        device_id: row.get(0),
                        name: row.get(1),
                        kind: crate::hub::device::DeviceKind::from_db(&kind_raw, app_id.as_deref()),
                        allowed_repositories: crate::hub::device::decode_allowed_repositories(
                            allowed_raw,
                        )?,
                        created_at: row.get(2),
                        last_used_at: row.get(3),
                        owner: User {
                            id: row.get(4),
                            identity: ForgeIdentity {
                                provider: row.get(5),
                                host: row.get(6),
                                user_id: row.get(7),
                            },
                            login: row.get(8),
                            name: None,
                            disabled: row.get(9),
                        },
                        app_id,
                        mcp_write,
                    })
                })
                .transpose()?;
            if touch
                && let Some(device) = found.as_ref()
                && device
                    .last_used_at
                    .is_none_or(|at| at <= now - DEVICE_TOUCH_SECONDS)
            {
                client.execute(
                    "UPDATE hub_devices SET last_used_at = $2 WHERE id = $1",
                    &[&device.device_id, &now],
                )?;
            }
            Ok(found)
        })
    }

    pub(super) fn devices(&self, owner: Option<&str>, now: i64) -> Result<Vec<Device>> {
        self.run(true, |client| {
            let rows = client.query(
                "SELECT d.id, d.name, d.created_at, d.last_used_at, d.revoked_at,
                        u.id, u.provider, u.host, u.forge_user_id, u.login, u.disabled,
                        COALESCE(ARRAY(
                            SELECT DISTINCT t.repository FROM hub_agent_tokens t
                            WHERE t.device_id = d.id AND NOT t.revoked AND t.expires_at > $3
                              AND NOT t.read_only
                            ORDER BY t.repository), '{}'),
                        d.app_id, d.kind, d.allowed_repositories, d.mcp_write
                 FROM hub_devices d JOIN hub_users u ON u.id = d.owner
                 WHERE ($1::text IS NULL OR d.owner = $1)
                   AND (d.revoked_at IS NULL OR d.revoked_at > $4)
                 ORDER BY d.revoked_at IS NULL DESC, d.created_at DESC, d.id DESC LIMIT $2",
                &[&owner, &MAX_DEVICES, &now, &(now - REFUSAL_SECONDS)],
            )?;
            rows.iter()
                .map(|row| -> Result<Device> {
                    let app_id: Option<String> = row.get(12);
                    let kind_raw: String = row.get(13);
                    let allowed_raw: Option<String> = row.get(14);
                    let mcp_write: bool = row.get(15);
                    Ok(Device {
                        id: row.get(0),
                        name: row.get(1),
                        kind: crate::hub::device::DeviceKind::from_db(&kind_raw, app_id.as_deref()),
                        allowed_repositories: crate::hub::device::decode_allowed_repositories(
                            allowed_raw,
                        )?,
                        created_at: row.get(2),
                        last_used_at: row.get(3),
                        revoked_at: row.get(4),
                        owner: User {
                            id: row.get(5),
                            identity: ForgeIdentity {
                                provider: row.get(6),
                                host: row.get(7),
                                user_id: row.get(8),
                            },
                            login: row.get(9),
                            name: None,
                            disabled: row.get(10),
                        },
                        repositories: row.get(11),
                        app_id,
                        mcp_write,
                    })
                })
                .collect()
        })
    }

    pub(super) fn revoke_device(
        &self,
        device: &str,
        owner: Option<&str>,
        by: &str,
        now: i64,
    ) -> Result<bool> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let revoked = revoke_device_in(&mut tx, device, owner, by, now)?;
            tx.commit()?;
            Ok(revoked)
        })
    }

    pub(super) fn revoke_unregistered_apps(
        &self,
        registered: &[String],
        by: &str,
        now: i64,
    ) -> Result<usize> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let stale: Vec<String> = tx
                .query(
                    "SELECT id FROM hub_devices
                     WHERE app_id IS NOT NULL
                       AND app_id NOT LIKE 'dcr\\_%' ESCAPE '\\'
                       AND revoked_at IS NULL
                       AND NOT (app_id = ANY($1))
                     ORDER BY id",
                    &[&registered],
                )?
                .iter()
                .map(|row| row.get(0))
                .collect();
            let mut revoked = 0;
            for id in stale {
                if revoke_device_in(&mut tx, &id, None, by, now)? {
                    revoked += 1;
                }
            }
            tx.commit()?;
            Ok(revoked)
        })
    }

    pub(super) fn rename_device(&self, device: &str, owner: &str, name: &str) -> Result<bool> {
        validate_device_name(name)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let changed = tx.execute(
                "UPDATE hub_devices SET name = $3
                 WHERE id = $1 AND owner = $2 AND revoked_at IS NULL AND name <> $3",
                &[&device, &owner, &name],
            )?;
            if changed > 0 {
                append(&mut tx, &Event::device_renamed(device, name)?)?;
            }
            tx.commit()?;
            Ok(changed > 0)
        })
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
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let inserted = tx.execute(
                "INSERT INTO hub_agent_tokens
                     (id, owner, name, repository, digest, expires_at, created_at, repository_id,
                      read_only, device_id)
                 SELECT $1, u.id, $3, $4, $5, $6, $7, $8, $9, d.id
                 FROM hub_users u JOIN hub_devices d ON d.owner = u.id
                 WHERE u.id = $2 AND NOT u.disabled AND d.id = $10 AND d.revoked_at IS NULL
                 FOR SHARE",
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
                    &device,
                ],
            )?;
            if inserted == 0 {
                return Err(HubError::Unauthorized);
            }
            append(&mut tx, &Event::token_created(&id, token)?)?;
            if auto {
                append(
                    &mut tx,
                    &Event::auto_connected(device, &id, &token.repository)?,
                )?;
            }
            tx.commit()?;
            Ok(id.clone())
        })
    }
}
