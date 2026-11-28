use super::*;

/// Ended merge groups are kept this long (30 days) before an observation of the repository drops them.
const MERGE_GROUP_KEEP_SECONDS: i64 = 2_592_000;

const MERGE_GROUP_COLUMNS: &str = "head_sha, head_ref, base_ref, base_sha, pr_number, pr_head_sha,
    context, ended_reason, observed_at, ended_at, state, binding_digest, description, phase,
    generation, updated_at, ruleset_requirement, status_source";

fn connection_row(row: &postgres::Row) -> ForgeConnection {
    ForgeConnection {
        id: row.get(0),
        provider: row.get(1),
        host: row.get(2),
        kind: row.get(3),
        app_id: row.get(4),
        app_slug: row.get(5),
        acts_as: row.get(6),
        outbound: row.get(7),
        status: row.get(8),
        status_detail: row.get(9),
        next_poll_at: row.get(10),
    }
}

fn connection_by_id(
    client: &mut impl postgres::GenericClient,
    id: &str,
) -> Result<Option<ForgeConnection>> {
    let row = client.query_opt(&format!("{CONNECTION_SELECT} WHERE id = $1"), &[&id])?;
    Ok(row.as_ref().map(connection_row))
}

fn repository_row(row: &postgres::Row) -> ConnectedRepository {
    ConnectedRepository {
        id: row.get(0),
        connection: row.get(1),
        host: row.get(2),
        repository_id: row.get(3),
        full_name: row.get(4),
        node_id: row.get(5),
        installation_id: row.get(6),
        pulls_etag: row.get(7),
    }
}

/// Locks the row: a repository's writes serialize on it.
fn repository_by_rep(tx: &mut postgres::Transaction<'_>, id: &str) -> Result<ConnectedRepository> {
    let row = tx.query_opt(
        &format!("{REPOSITORY_SELECT} WHERE id = $1 FOR UPDATE"),
        &[&id],
    )?;
    row.as_ref()
        .map(repository_row)
        .ok_or_else(|| HubError::Invalid("unknown repository".into()))
}

fn merge_group_row(row: &postgres::Row) -> MergeGroup {
    let head_sha: String = row.get(0);
    let phase: Option<String> = row.get(13);
    MergeGroup {
        check: phase.map(|phase| ForgeCheck {
            head_sha: head_sha.clone(),
            state: row.get(10),
            binding_digest: row.get(11),
            description: row.get(12),
            phase,
            generation: row.get(14),
            updated_at: row.get(15),
        }),
        head_sha,
        head_ref: row.get(1),
        base_ref: row.get(2),
        base_sha: row.get(3),
        pr_number: row.get(4),
        pr_head_sha: row.get(5),
        context: row.get(6),
        ended_reason: row.get(7),
        observed_at: row.get(8),
        ended_at: row.get(9),
        generation: row.get(14),
        ruleset_requirement: row.get(16),
        status_source: row.get(17),
    }
}

fn external_run_row(row: &postgres::Row) -> Result<ExternalRun> {
    let (Some(kind), Some(outcome), Some(source)) = (
        ExternalKind::parse(row.get(1)),
        ExternalOutcome::parse(row.get(8)),
        ExternalSource::parse(row.get(11)),
    ) else {
        return Err(HubError::Unavailable(
            "stored external run is invalid".into(),
        ));
    };
    Ok(ExternalRun {
        provider: row.get(0),
        kind,
        source,
        run_id: row.get(2),
        attempt: row.get(3),
        commit_sha: row.get(4),
        branch: row.get(5),
        environment: row.get(6),
        name: row.get(7),
        outcome,
        provider_updated_at: row.get(9),
        html_url: row.get(10),
    })
}

impl PgStore {
    fn repository_query(
        &self,
        tail: &str,
        args: &[&(dyn postgres::types::ToSql + Sync)],
    ) -> Result<Vec<ConnectedRepository>> {
        self.run(true, |client| {
            let rows = client.query(&format!("{REPOSITORY_SELECT} {tail}"), args)?;
            Ok(rows.iter().map(repository_row).collect())
        })
    }

    pub(super) fn repository_row(&self, id: &str) -> Result<Option<ConnectedRepository>> {
        Ok(self
            .repository_query("WHERE id = $1", &[&id])?
            .into_iter()
            .next())
    }

    pub(super) fn insert_connection(
        &self,
        new: &NewConnection,
        actor: &str,
    ) -> Result<ForgeConnection> {
        new.validate()?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let inserted = tx.execute(
                "INSERT INTO hub_connections
                     (id, provider, host, kind, app_id, app_slug, acts_as, status, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 'enabled', $8) ON CONFLICT DO NOTHING",
                &[
                    &new.id,
                    &new.provider,
                    &new.host,
                    &new.kind,
                    &new.app_id,
                    &new.app_slug,
                    &new.acts_as,
                    &unix_now(),
                ],
            )?;
            if inserted == 0 {
                return Err(HubError::Invalid("connection id is in use".into()));
            }
            append(&mut tx, &Event::connection_created(new, actor)?)?;
            let created = connection_by_id(&mut tx, &new.id)?;
            tx.commit()?;
            created.ok_or_else(|| HubError::Unavailable("connection not found".into()))
        })
    }

    pub(super) fn connections(&self) -> Result<Vec<ForgeConnection>> {
        self.run(true, |client| {
            let rows = client.query(
                &format!("{CONNECTION_SELECT} ORDER BY created_at, id LIMIT $1"),
                &[&LIST_LIMIT],
            )?;
            Ok(rows.iter().map(connection_row).collect())
        })
    }

    pub(super) fn connection(&self, id: &str) -> Result<Option<ForgeConnection>> {
        self.run(true, |client| connection_by_id(client, id))
    }

    pub(super) fn pat_connection(&self, host: &str) -> Result<Option<ForgeConnection>> {
        self.run(true, |client| {
            let row = client.query_opt(
                &format!(
                    "{CONNECTION_SELECT} WHERE kind = 'pat' AND host = $1 ORDER BY created_at, id LIMIT 1"
                ),
                &[&host],
            )?;
            Ok(row.as_ref().map(connection_row))
        })
    }

    pub(super) fn refresh_connection_app_slug(
        &self,
        id: &str,
        app_id: i64,
        previous: Option<&str>,
        slug: &str,
    ) -> Result<bool> {
        self.run(false, |client| {
            let changed = client.execute(
                "UPDATE hub_connections SET app_slug = $4
                 WHERE id = $1 AND kind = 'app' AND app_id = $2
                    AND app_slug IS NOT DISTINCT FROM $3 AND app_slug IS DISTINCT FROM $4",
                &[&id, &app_id, &previous, &slug],
            )?;
            Ok(changed > 0
                || connection_by_id(client, id)?.is_some_and(|current| {
                    current.kind == "app"
                        && current.app_id == Some(app_id)
                        && current.app_slug.as_deref() == Some(slug)
                }))
        })
    }

    pub(super) fn set_connection_status(
        &self,
        id: &str,
        status: &str,
        detail: Option<&str>,
    ) -> Result<()> {
        validate_status(status, detail)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let changed = tx.execute(
                "UPDATE hub_connections SET status = $2, status_detail = $3
                 WHERE id = $1 AND (status <> $2 OR status_detail IS DISTINCT FROM $3)",
                &[&id, &status, &detail],
            )?;
            if changed > 0 {
                append(&mut tx, &Event::connection_status(id, status, detail)?)?;
            } else if connection_by_id(&mut tx, id)?.is_none() {
                return Err(HubError::Invalid("unknown connection".into()));
            }
            Ok(tx.commit()?)
        })
    }

    pub(super) fn set_connection_outbound(
        &self,
        id: &str,
        enabled: bool,
        actor: &str,
    ) -> Result<()> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let changed = tx.execute(
                "UPDATE hub_connections SET outbound = $2 WHERE id = $1 AND outbound <> $2",
                &[&id, &enabled],
            )?;
            if changed > 0 {
                append(&mut tx, &Event::connection_outbound(id, enabled, actor)?)?;
            } else if connection_by_id(&mut tx, id)?.is_none() {
                return Err(HubError::Invalid("unknown connection".into()));
            }
            Ok(tx.commit()?)
        })
    }

    pub(super) fn set_next_poll(&self, id: &str, at: i64) -> Result<()> {
        self.run(false, |client| {
            client.execute(
                "UPDATE hub_connections SET next_poll_at = $2 WHERE id = $1",
                &[&id, &at],
            )?;
            Ok(())
        })
    }

    pub(super) fn upsert_repository(
        &self,
        connection: &str,
        host: &str,
        repository_id: i64,
        full_name: &str,
        node_id: Option<&str>,
        installation_id: Option<i64>,
    ) -> Result<ConnectedRepository> {
        validate_repository_row(repository_id, full_name)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let connected_host = tx
                .query_opt("SELECT host FROM hub_connections WHERE id = $1", &[&connection])?
                .map(|row| row.get::<_, String>(0));
            if connected_host.as_deref() != Some(host) {
                return Err(HubError::Invalid("unknown connection for that host".into()));
            }
            let id = new_id("rep")?;
            let inserted = tx.execute(
                "INSERT INTO hub_repositories
                     (id, connection, host, repository_id, full_name, node_id, installation_id, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (host, repository_id) DO NOTHING",
                &[&id, &connection, &host, &repository_id, &full_name, &node_id, &installation_id, &unix_now()],
            )?;
            let repo = if inserted > 0 {
                let repo = ConnectedRepository {
                    id,
                    connection: connection.to_owned(),
                    host: host.to_owned(),
                    repository_id,
                    full_name: full_name.to_owned(),
                    node_id: node_id.map(str::to_owned),
                    installation_id,
                    pulls_etag: None,
                };
                append(&mut tx, &Event::repository_connected(&repo)?)?;
                adopt_name_scope(&mut tx, &repo)?;
                repo
            } else {
                let row = tx.query_one(
                    &format!("{REPOSITORY_SELECT} WHERE host = $1 AND repository_id = $2 FOR UPDATE"),
                    &[&host, &repository_id],
                )?;
                let mut repo = repository_row(&row);
                if repo.connection == connection {
                    let mut renamed_from = None;
                    if repo.full_name != full_name {
                        let previous = std::mem::replace(&mut repo.full_name, full_name.to_owned());
                        adopt_name_scope(&mut tx, &repo)?;
                        renamed_from = Some(previous);
                    }
                    // Not events: they say how to reach the repository, not what it is.
                    repo.node_id = node_id.map(str::to_owned).or(repo.node_id);
                    repo.installation_id = installation_id.or(repo.installation_id);
                    tx.execute(
                        "UPDATE hub_repositories SET full_name = $2, node_id = $3, installation_id = $4 WHERE id = $1",
                        &[&repo.id, &repo.full_name, &repo.node_id, &repo.installation_id],
                    )?;
                    if let Some(previous) = renamed_from {
                        // Appended after the repair so the event can say how it went.
                        let outcome =
                            repair_renamed_work(&mut tx, connection, &repo, previous.clone());
                        append(
                            &mut tx,
                            &Event::repository_renamed(&repo, &previous, outcome.event_fields())?,
                        )?;
                    }
                }
                repo
            };
            tx.commit()?;
            Ok(repo)
        })
    }

    pub(super) fn transfer_repository(
        &self,
        repo: &str,
        expect_from: &str,
        to: &str,
        installation_id: Option<i64>,
        actor: &str,
        apply: bool,
    ) -> Result<RepositoryTransfer> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            // The lock the validation publication journal takes for this repository.
            lock_repository(&mut tx, repo)?;
            let found = tx
                .query_opt(
                    &format!("{REPOSITORY_SELECT} WHERE id = $1 FOR UPDATE"),
                    &[&repo],
                )?
                .ok_or_else(|| HubError::Invalid("unknown repository".into()))?;
            let mut row = repository_row(&found);
            let host = tx
                .query_opt(
                    "SELECT host FROM hub_connections WHERE id = $1 AND kind = 'app'",
                    &[&to],
                )?
                .map(|r| r.get::<_, String>(0));
            if host.as_deref() != Some(row.host.as_str()) || row.connection == to {
                return Err(HubError::Invalid(
                    "the target must be another App connection on the repository's host".into(),
                ));
            }
            let mut count = |sql: &str| -> Result<i64> {
                Ok(tx.query_one(sql, &[&repo])?.get::<_, i64>(0))
            };
            let outbound = count("SELECT COUNT(*) FROM hub_outbound WHERE repository = $1")?;
            let forge_checks =
                count("SELECT COUNT(*) FROM hub_forge_checks WHERE repository = $1")?;
            let merge_group_posts = count(
                "SELECT COUNT(*) FROM hub_merge_groups WHERE repository = $1 AND phase IS NOT NULL",
            )?;
            let checks_mid_write = count(
                "SELECT (SELECT COUNT(*) FROM hub_forge_checks
                         WHERE repository = $1 AND phase = 'attempting')
                      + (SELECT COUNT(*) FROM hub_merge_groups
                         WHERE repository = $1 AND phase = 'attempting')",
            )?;
            let states: Vec<String> = tx
                .query(
                    "SELECT state FROM hub_validation_publication WHERE repository = $1
                     FOR UPDATE",
                    &[&repo],
                )?
                .iter()
                .map(|r| r.get(0))
                .collect();
            let mut out = RepositoryTransfer {
                moved: false,
                connection_changed: row.connection != expect_from,
                outbound,
                forge_checks,
                merge_group_posts,
                publications: states.len() as i64,
                mid_write: checks_mid_write
                    + states.iter().filter(|s| publication_mid_write(s)).count() as i64,
            };
            if !apply || out.connection_changed || out.mid_write > 0 {
                return Ok(out);
            }
            tx.execute(
                "UPDATE hub_repositories SET connection = $2, installation_id = $3,
                     pulls_etag = NULL
                 WHERE id = $1",
                &[&repo, &to, &installation_id],
            )?;
            tx.execute(
                "UPDATE hub_validation_summary_config SET connection = $2, enabled = 0
                 WHERE repository = $1",
                &[&repo, &to],
            )?;
            for table in ["hub_validation_publication", "hub_outbound", "hub_forge_checks"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE repository = $1"),
                    &[&repo],
                )?;
            }
            // Identity stays; the old App's post goes, and the generation fences its reservations.
            tx.execute(
                "UPDATE hub_merge_groups SET state = NULL, binding_digest = NULL, description = NULL,
                     phase = NULL, ruleset_requirement = NULL, status_source = NULL,
                     generation = generation + 1, updated_at = $2
                 WHERE repository = $1",
                &[&repo, &unix_now()],
            )?;
            let from = std::mem::replace(&mut row.connection, to.to_owned());
            row.installation_id = installation_id;
            row.pulls_etag = None;
            append(&mut tx, &Event::repository_transferred(&row, &from, actor)?)?;
            tx.commit()?;
            out.moved = true;
            Ok(out)
        })
    }

    pub(super) fn repositories(&self, connection: &str) -> Result<Vec<ConnectedRepository>> {
        self.repository_query(
            "WHERE connection = $1 ORDER BY created_at, id LIMIT $2",
            &[&connection, &LIST_LIMIT],
        )
    }

    pub(super) fn repository_named(
        &self,
        host: &str,
        full_name: &str,
    ) -> Result<Option<ConnectedRepository>> {
        Ok(self
            .repository_query(
                "WHERE host = $1 AND lower(full_name) = lower($2) ORDER BY created_at, id LIMIT 1",
                &[&host, &full_name],
            )?
            .into_iter()
            .next())
    }

    pub(super) fn repository_by_id(
        &self,
        host: &str,
        repository_id: i64,
    ) -> Result<Option<ConnectedRepository>> {
        Ok(self
            .repository_query(
                "WHERE host = $1 AND repository_id = $2",
                &[&host, &repository_id],
            )?
            .into_iter()
            .next())
    }

    pub(super) fn repositories_on(
        &self,
        host: &str,
        limit: usize,
    ) -> Result<Vec<ConnectedRepository>> {
        self.repository_query(
            "WHERE host = $1 ORDER BY full_name COLLATE \"C\", id LIMIT $2",
            &[&host, &event_limit(limit)],
        )
    }

    pub(super) fn set_pulls_etag(&self, repo: &str, etag: Option<&str>) -> Result<()> {
        self.run(false, |client| {
            client.execute(
                "UPDATE hub_repositories SET pulls_etag = $2 WHERE id = $1",
                &[&repo, &etag],
            )?;
            Ok(())
        })
    }

    pub(super) fn record_delivery(
        &self,
        connection: &str,
        delivery: &str,
        now: i64,
    ) -> Result<bool> {
        self.run(false, |client| {
            client.execute(
                "DELETE FROM hub_webhook_deliveries WHERE received_at < $1",
                &[&(now - DELIVERY_KEEP_SECONDS)],
            )?;
            let inserted = client.execute(
                "INSERT INTO hub_webhook_deliveries (connection, delivery, received_at)
                 VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                &[&connection, &delivery, &now],
            )?;
            Ok(inserted > 0)
        })
    }

    pub(super) fn observation_floor(&self, repo: &str) -> Result<i64> {
        self.run(true, |client| {
            Ok(client
                .query_one(
                    "SELECT COALESCE(MAX(observed_at), 0) FROM hub_observations
                     WHERE repository = $1",
                    &[&repo],
                )?
                .get(0))
        })
    }

    pub(super) fn observe(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
        data: &str,
        observed_at: i64,
    ) -> Result<Observed> {
        validate_observation(kind, key, data)?;
        let (observed_kind, _) = observation_kinds(kind)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            // The repository row lock serializes its observations.
            let repository = repository_by_rep(&mut tx, repo)?;
            let existing = tx
                .query_opt(
                    "SELECT data, observed_at, deleted FROM hub_observations
                     WHERE repository = $1 AND kind = $2 AND key = $3",
                    &[&repo, &kind, &key],
                )?
                .map(|row| {
                    (
                        row.get::<_, String>(0),
                        row.get::<_, i64>(1),
                        row.get::<_, bool>(2),
                    )
                });
            let previous = match existing {
                Some((_, at, _)) if at > observed_at => return Ok(Observed::Stale),
                Some((old, at, deleted)) if kind == "pull_request" && at == observed_at && (deleted || old != data) => {
                    tx.execute("UPDATE hub_observations SET data = '{\"state\":\"unknown\",\"observation_conflict\":true}', deleted = TRUE WHERE repository = $1 AND kind = $2 AND key = $3", &[&repo, &kind, &key])?;
                    tx.commit()?;
                    return Ok(Observed::Stale);
                }
                Some((old, _, false)) if old == data => {
                    tx.execute(
                        "UPDATE hub_observations SET observed_at = $4
                         WHERE repository = $1 AND kind = $2 AND key = $3",
                        &[&repo, &kind, &key, &observed_at],
                    )?;
                    tx.commit()?;
                    return Ok(Observed::Unchanged);
                }
                Some((old, _, deleted)) => (!deleted).then_some(old),
                None => None,
            };
            tx.execute(
                "INSERT INTO hub_observations (repository, kind, key, data, observed_at, deleted)
                 VALUES ($1, $2, $3, $4, $5, FALSE)
                 ON CONFLICT (repository, kind, key) DO UPDATE SET data = excluded.data,
                     observed_at = excluded.observed_at, deleted = FALSE",
                &[&repo, &kind, &key, &data, &observed_at],
            )?;
            append(
                &mut tx,
                &Event::observation(observed_kind, &repository, key, data)?,
            )?;
            tx.commit()?;
            Ok(Observed::Changed { previous })
        })
    }

    pub(super) fn forget(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
        observed_at: i64,
        data: &str,
        event: &str,
    ) -> Result<bool> {
        validate_observation(kind, key, data)?;
        let gone_kind = gone_event(kind, event)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let repository = repository_by_rep(&mut tx, repo)?;
            let existing = tx
                .query_opt(
                    "SELECT observed_at, deleted, data FROM hub_observations
                     WHERE repository = $1 AND kind = $2 AND key = $3",
                    &[&repo, &kind, &key],
                )?
                .map(|row| (row.get::<_, i64>(0), row.get::<_, bool>(1), row.get::<_, String>(2)));
            let gone = match existing {
                Some((at, _, _)) if at > observed_at => return Ok(false),
                Some((at, deleted, old)) if kind == "pull_request" && at == observed_at && (!deleted || old != data) => {
                    tx.execute("UPDATE hub_observations SET data = '{\"state\":\"unknown\",\"observation_conflict\":true}', deleted = TRUE WHERE repository = $1 AND kind = $2 AND key = $3", &[&repo, &kind, &key])?;
                    tx.commit()?;
                    return Ok(false);
                }
                Some((_, deleted, _)) => deleted,
                // Never seen: leave a marker so an older read cannot add it later.
                None => true,
            };
            tx.execute(
                "INSERT INTO hub_observations (repository, kind, key, data, observed_at, deleted)
                 VALUES ($1, $2, $3, $4, $5, TRUE)
                 ON CONFLICT (repository, kind, key) DO UPDATE SET data = excluded.data,
                     observed_at = excluded.observed_at, deleted = TRUE",
                &[&repo, &kind, &key, &data, &observed_at],
            )?;
            // An already-forgotten row only moves its read time forward.
            if !gone {
                append(
                    &mut tx,
                    &Event::observation(gone_kind, &repository, key, data)?,
                )?;
            }
            tx.commit()?;
            Ok(!gone)
        })
    }

    pub(super) fn observation(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
    ) -> Result<Option<Observation>> {
        observation_kinds(kind)?;
        self.run(true, |client| {
            Ok(client.query_opt(
                "SELECT kind,key,data,observed_at FROM hub_observations WHERE repository=$1 AND kind=$2 AND key=$3 AND NOT deleted",
                &[&repo,&kind,&key])?.map(|row| Observation {kind:row.get(0),key:row.get(1),data:row.get(2),observed_at:row.get(3)}))
        })
    }

    pub(super) fn observation_retained(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
    ) -> Result<Option<(Observation, bool)>> {
        observation_kinds(kind)?;
        self.run(true, |client| {
            Ok(client.query_opt(
                "SELECT kind,key,data,observed_at,deleted FROM hub_observations WHERE repository=$1 AND kind=$2 AND key=$3",
                &[&repo,&kind,&key])?.map(|row| (Observation {kind:row.get(0),key:row.get(1),data:row.get(2),observed_at:row.get(3)}, row.get(4))))
        })
    }

    pub(super) fn observations(&self, repo: &str, kind: &str) -> Result<Vec<Observation>> {
        observation_kinds(kind)?;
        self.run(true, |client| {
            let rows = client.query(
                "SELECT kind, key, data, observed_at FROM hub_observations
                 WHERE repository = $1 AND kind = $2 AND NOT deleted
                 ORDER BY key COLLATE \"C\" LIMIT $3",
                &[&repo, &kind, &LIST_LIMIT],
            )?;
            Ok(rows
                .iter()
                .map(|row| Observation {
                    kind: row.get(0),
                    key: row.get(1),
                    data: row.get(2),
                    observed_at: row.get(3),
                })
                .collect())
        })
    }

    pub(super) fn prune_tombstones(&self, before: i64) -> Result<usize> {
        self.run(false, |client| {
            let removed = client.execute(
                "DELETE FROM hub_observations WHERE deleted AND observed_at < $1",
                &[&before],
            )?;
            Ok(removed as usize)
        })
    }

    pub(super) fn outbound(&self, repo: &str, number: i64) -> Result<Option<Outbound>> {
        self.run(true, |client| {
            let row = client.query_opt(
                "SELECT comment_id, body_sha256, status_sha, status_description
                 FROM hub_outbound WHERE repository = $1 AND number = $2",
                &[&repo, &number],
            )?;
            Ok(row.map(|row| Outbound {
                comment_id: row.get(0),
                body_sha256: row.get(1),
                status_sha: row.get(2),
                status_description: row.get(3),
            }))
        })
    }

    pub(super) fn set_outbound_comment(
        &self,
        repo: &str,
        number: i64,
        comment_id: i64,
        body_sha256: &str,
    ) -> Result<()> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let repository = repository_by_rep(&mut tx, repo)?;
            tx.execute(
                "INSERT INTO hub_outbound (repository, number, comment_id, body_sha256)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (repository, number) DO UPDATE SET
                     comment_id = excluded.comment_id, body_sha256 = excluded.body_sha256",
                &[&repo, &number, &comment_id, &body_sha256],
            )?;
            append(
                &mut tx,
                &Event::pr_comment_written(&repository, number, comment_id)?,
            )?;
            Ok(tx.commit()?)
        })
    }

    pub(super) fn set_outbound_status(
        &self,
        repo: &str,
        number: i64,
        sha: &str,
        description: &str,
    ) -> Result<()> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let repository = repository_by_rep(&mut tx, repo)?;
            tx.execute(
                "INSERT INTO hub_outbound (repository, number, status_sha, status_description)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (repository, number) DO UPDATE SET
                     status_sha = excluded.status_sha, status_description = excluded.status_description",
                &[&repo, &number, &sha, &description],
            )?;
            append(&mut tx, &Event::pr_status_written(&repository, number, sha, description)?)?;
            Ok(tx.commit()?)
        })
    }

    pub(super) fn forge_check(
        &self,
        repo: &str,
        number: i64,
        context: &str,
    ) -> Result<Option<ForgeCheck>> {
        self.run(true, |client| {
            let row = client.query_opt(
                "SELECT head_sha, state, binding_digest, description, phase, generation, updated_at
                 FROM hub_forge_checks WHERE repository = $1 AND number = $2 AND context = $3",
                &[&repo, &number, &context],
            )?;
            Ok(row.map(|row| ForgeCheck {
                head_sha: row.get(0),
                state: row.get(1),
                binding_digest: row.get(2),
                description: row.get(3),
                phase: row.get(4),
                generation: row.get(5),
                updated_at: row.get(6),
            }))
        })
    }

    pub(super) fn forge_checks_showing_success(
        &self,
        repo: &str,
        scope: &str,
        enabled: &[String],
        limit: usize,
    ) -> Result<Vec<(i64, String, ForgeCheck)>> {
        self.run(true, |client| {
            let limit = limit as i64;
            Ok(client
                .query(
                    "SELECT number, context, head_sha, state, binding_digest, description, phase,
                            generation, updated_at
                     FROM hub_forge_checks
                     WHERE repository = $1 AND (state = 'success' OR phase = 'attempting')
                       AND context <> ALL($3)
                       AND (SELECT q.merge_commit FROM hub_publications q
                            WHERE q.repository_scope = $2
                              AND q.pr_number = hub_forge_checks.number
                            ORDER BY q.created_at DESC, q.id DESC LIMIT 1) IS NULL
                     ORDER BY number, context LIMIT $4",
                    &[&repo, &scope, &enabled, &limit],
                )?
                .iter()
                .map(|row| {
                    (
                        row.get(0),
                        row.get(1),
                        ForgeCheck {
                            head_sha: row.get(2),
                            state: row.get(3),
                            binding_digest: row.get(4),
                            description: row.get(5),
                            phase: row.get(6),
                            generation: row.get(7),
                            updated_at: row.get(8),
                        },
                    )
                })
                .collect())
        })
    }

    pub(super) fn reserve_forge_check(
        &self,
        repo: &str,
        number: i64,
        context: &str,
        expected: Option<i64>,
        new: &NewForgeCheck,
        now: i64,
    ) -> Result<ForgeCheckReserve> {
        validate_check_key(number, context)?;
        new.validate()?;
        self.run(false, |client| {
            let (changed, generation) = match expected {
                None => (
                    client.execute(
                        "INSERT INTO hub_forge_checks (repository, number, context, head_sha,
                             state, binding_digest, description, phase, generation, updated_at)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, 'attempting', 1, $8)
                         ON CONFLICT (repository, number, context) DO NOTHING",
                        &[
                            &repo,
                            &number,
                            &context,
                            &new.head_sha,
                            &new.state,
                            &new.binding_digest,
                            &new.description,
                            &now,
                        ],
                    )?,
                    1,
                ),
                Some(expected) => (
                    client.execute(
                        "UPDATE hub_forge_checks SET head_sha = $5, state = $6,
                             binding_digest = $7, description = $8, phase = 'attempting',
                             generation = generation + 1, updated_at = $9
                         WHERE repository = $1 AND number = $2 AND context = $3
                             AND generation = $4",
                        &[
                            &repo,
                            &number,
                            &context,
                            &expected,
                            &new.head_sha,
                            &new.state,
                            &new.binding_digest,
                            &new.description,
                            &now,
                        ],
                    )?,
                    expected.saturating_add(1),
                ),
            };
            Ok(if changed == 1 {
                ForgeCheckReserve::Reserved(generation)
            } else {
                ForgeCheckReserve::Conflict
            })
        })
    }

    pub(super) fn complete_forge_check(
        &self,
        repo: &str,
        number: i64,
        context: &str,
        generation: i64,
        phase: &str,
        now: i64,
    ) -> Result<bool> {
        validate_check_key(number, context)?;
        validate_check_phase(phase)?;
        self.run(false, |client| {
            Ok(client.execute(
                "UPDATE hub_forge_checks SET phase = $6, generation = generation + 1,
                     updated_at = $5
                 WHERE repository = $1 AND number = $2 AND context = $3 AND generation = $4",
                &[&repo, &number, &context, &generation, &now, &phase],
            )? == 1)
        })
    }

    pub(super) fn observe_merge_group(
        &self,
        repo: &str,
        group: &NewMergeGroup,
        ended: Option<&str>,
        now: i64,
    ) -> Result<MergeGroup> {
        group.validate()?;
        ended.map(validate_group_note).transpose()?;
        let cutoff = now.saturating_sub(MERGE_GROUP_KEEP_SECONDS);
        let ended_at = ended.map(|_| now);
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            // The repository row lock serializes its observations.
            repository_by_rep(&mut tx, repo)?;
            tx.execute(
                "DELETE FROM hub_merge_groups
                 WHERE repository = $1 AND ended_reason IS NOT NULL AND ended_at < $2",
                &[&repo, &cutoff],
            )?;
            tx.execute(
                "INSERT INTO hub_merge_groups (repository, head_sha, head_ref, base_ref,
                     base_sha, pr_number, pr_head_sha, context, ended_reason, observed_at,
                     ended_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $10)
                 ON CONFLICT (repository, head_sha) DO NOTHING",
                &[
                    &repo,
                    &group.head_sha,
                    &group.head_ref,
                    &group.base_ref,
                    &group.base_sha,
                    &group.pr_number,
                    &group.pr_head_sha,
                    &group.context,
                    &ended,
                    &now,
                    &ended_at,
                ],
            )?;
            if let Some(reason) = ended {
                tx.execute(
                    "UPDATE hub_merge_groups SET ended_reason = $3, ended_at = $4, updated_at = $4
                     WHERE repository = $1 AND head_sha = $2 AND ended_reason IS NULL",
                    &[&repo, &group.head_sha, &reason, &now],
                )?;
            }
            let stored = tx.query_one(
                &format!(
                    "SELECT {MERGE_GROUP_COLUMNS} FROM hub_merge_groups
                     WHERE repository = $1 AND head_sha = $2"
                ),
                &[&repo, &group.head_sha],
            )?;
            tx.commit()?;
            Ok(merge_group_row(&stored))
        })
    }

    pub(super) fn merge_group(&self, repo: &str, head_sha: &str) -> Result<Option<MergeGroup>> {
        if !is_lower_hex(head_sha, 40) {
            return Err(HubError::Invalid("merge group is out of bounds".into()));
        }
        self.run(true, |client| {
            Ok(client
                .query_opt(
                    &format!(
                        "SELECT {MERGE_GROUP_COLUMNS} FROM hub_merge_groups
                         WHERE repository = $1 AND head_sha = $2"
                    ),
                    &[&repo, &head_sha],
                )?
                .map(|row| merge_group_row(&row)))
        })
    }

    pub(super) fn active_merge_groups(&self, repo: &str, limit: usize) -> Result<Vec<MergeGroup>> {
        self.run(true, |client| {
            let limit = limit as i64;
            Ok(client
                .query(
                    &format!(
                        "SELECT {MERGE_GROUP_COLUMNS} FROM hub_merge_groups
                         WHERE repository = $1 AND ended_reason IS NULL
                         ORDER BY observed_at, head_sha COLLATE \"C\" LIMIT $2"
                    ),
                    &[&repo, &limit],
                )?
                .iter()
                .map(merge_group_row)
                .collect())
        })
    }

    pub(super) fn merge_groups_for_pull(
        &self,
        repo: &str,
        pr_number: i64,
        limit: usize,
    ) -> Result<Vec<MergeGroup>> {
        self.run(true, |client| {
            let limit = limit as i64;
            Ok(client
                .query(
                    &format!(
                        "SELECT {MERGE_GROUP_COLUMNS} FROM hub_merge_groups
                         WHERE repository = $1 AND pr_number = $2
                         ORDER BY observed_at DESC, head_sha COLLATE \"C\" LIMIT $3"
                    ),
                    &[&repo, &pr_number, &limit],
                )?
                .iter()
                .map(merge_group_row)
                .collect())
        })
    }

    pub(super) fn end_merge_group(
        &self,
        repo: &str,
        head_sha: &str,
        reason: &str,
        now: i64,
    ) -> Result<bool> {
        if !is_lower_hex(head_sha, 40) {
            return Err(HubError::Invalid("merge group is out of bounds".into()));
        }
        validate_group_note(reason)?;
        self.run(false, |client| {
            Ok(client.execute(
                "UPDATE hub_merge_groups SET ended_reason = $3, ended_at = $4, updated_at = $4
                 WHERE repository = $1 AND head_sha = $2 AND ended_reason IS NULL",
                &[&repo, &head_sha, &reason, &now],
            )? == 1)
        })
    }

    pub(super) fn reserve_merge_group_check(
        &self,
        repo: &str,
        head_sha: &str,
        expected: i64,
        new: &NewForgeCheck,
        now: i64,
    ) -> Result<ForgeCheckReserve> {
        new.validate()?;
        if new.head_sha != head_sha {
            return Err(HubError::Invalid(
                "forge check is not for this merge group".into(),
            ));
        }
        self.run(false, |client| {
            Ok(
                if client.execute(
                    "UPDATE hub_merge_groups SET state = $4, binding_digest = $5,
                         description = $6, phase = 'attempting', generation = generation + 1,
                         updated_at = $7
                     WHERE repository = $1 AND head_sha = $2 AND generation = $3
                         AND ended_reason IS NULL",
                    &[
                        &repo,
                        &head_sha,
                        &expected,
                        &new.state,
                        &new.binding_digest,
                        &new.description,
                        &now,
                    ],
                )? == 1
                {
                    ForgeCheckReserve::Reserved(expected.saturating_add(1))
                } else {
                    ForgeCheckReserve::Conflict
                },
            )
        })
    }

    pub(super) fn complete_merge_group_check(
        &self,
        repo: &str,
        head_sha: &str,
        generation: i64,
        phase: &str,
        now: i64,
    ) -> Result<bool> {
        if !is_lower_hex(head_sha, 40) {
            return Err(HubError::Invalid("merge group is out of bounds".into()));
        }
        validate_check_phase(phase)?;
        // No lifecycle guard: a post that happened after the group ended is still recorded.
        self.run(false, |client| {
            Ok(client.execute(
                "UPDATE hub_merge_groups SET phase = $4, generation = generation + 1,
                     updated_at = $5
                 WHERE repository = $1 AND head_sha = $2 AND generation = $3",
                &[&repo, &head_sha, &generation, &phase, &now],
            )? == 1)
        })
    }

    pub(super) fn note_merge_group_source(
        &self,
        repo: &str,
        head_sha: &str,
        ruleset_requirement: &str,
        status_source: &str,
    ) -> Result<()> {
        if !is_lower_hex(head_sha, 40) {
            return Err(HubError::Invalid("merge group is out of bounds".into()));
        }
        validate_group_note(ruleset_requirement)?;
        validate_group_note(status_source)?;
        self.run(false, |client| {
            client.execute(
                "UPDATE hub_merge_groups SET ruleset_requirement = $3, status_source = $4
                 WHERE repository = $1 AND head_sha = $2",
                &[&repo, &head_sha, &ruleset_requirement, &status_source],
            )?;
            Ok(())
        })
    }

    pub(super) fn observe_external_run(
        &self,
        repo: &str,
        run: &ExternalRun,
    ) -> Result<ExternalObserved> {
        run.validate()?;
        let kind = run.kind.as_str();
        let outcome = run.outcome.as_str();
        let source = run.source.as_str();
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            // The repository row lock serializes its observations.
            repository_by_rep(&mut tx, repo)?;
            let stored = tx
                .query_opt(
                    &format!(
                        "SELECT {EXTERNAL_RUN_COLUMNS} FROM hub_external_runs
                         WHERE repository = $1 AND provider = $2 AND kind = $3 AND run_id = $4
                             AND attempt = $5 AND source = $6"
                    ),
                    &[
                        &repo,
                        &run.provider,
                        &kind,
                        &run.run_id,
                        &run.attempt,
                        &source,
                    ],
                )?
                .map(|row| external_run_row(&row))
                .transpose()?;
            match &stored {
                Some(stored) if stored == run => return Ok(ExternalObserved::Unchanged),
                Some(stored) if !supersedes(stored, run) => return Ok(ExternalObserved::Stale),
                _ => {}
            }
            tx.execute(
                "INSERT INTO hub_external_runs (repository, provider, kind, run_id, attempt,
                     commit_sha, branch, environment, name, outcome, provider_updated_at,
                     html_url, source)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                 ON CONFLICT (repository, provider, kind, source, run_id, attempt) DO UPDATE SET
                     commit_sha = excluded.commit_sha, branch = excluded.branch,
                     environment = excluded.environment, name = excluded.name,
                     outcome = excluded.outcome,
                     provider_updated_at = excluded.provider_updated_at,
                     html_url = excluded.html_url",
                &[
                    &repo,
                    &run.provider,
                    &kind,
                    &run.run_id,
                    &run.attempt,
                    &run.commit_sha,
                    &run.branch,
                    &run.environment,
                    &run.name,
                    &outcome,
                    &run.provider_updated_at,
                    &run.html_url,
                    &source,
                ],
            )?;
            append(&mut tx, &Event::external_run_observed(repo, run)?)?;
            tx.commit()?;
            Ok(ExternalObserved::Changed)
        })
    }

    pub(super) fn external_runs(
        &self,
        repo: &str,
        commit_sha: &str,
        kind: ExternalKind,
        limit: usize,
    ) -> Result<Vec<ExternalRun>> {
        self.run(true, |client| {
            let limit = limit as i64;
            let kind = kind.as_str();
            client
                .query(
                    &format!(
                        "SELECT {EXTERNAL_RUN_COLUMNS} FROM hub_external_runs
                         WHERE repository = $1 AND commit_sha = $2 AND kind = $3
                         ORDER BY COALESCE(environment, '') COLLATE \"C\", run_id, attempt
                         LIMIT $4"
                    ),
                    &[&repo, &commit_sha, &kind, &limit],
                )?
                .iter()
                .map(external_run_row)
                .collect()
        })
    }

    pub(super) fn mark_external_reconciled(
        &self,
        repo: &str,
        commit_sha: &str,
        at: i64,
        complete: bool,
    ) -> Result<()> {
        self.run(false, |client| {
            client.execute(
                "INSERT INTO hub_external_reconciles
                     (repository, commit_sha, reconciled_at, complete)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (repository, commit_sha) DO UPDATE SET
                     reconciled_at = excluded.reconciled_at, complete = excluded.complete",
                &[&repo, &commit_sha, &at, &complete],
            )?;
            Ok(())
        })
    }

    pub(super) fn external_reconciled(
        &self,
        repo: &str,
        commit_sha: &str,
    ) -> Result<Option<(i64, bool)>> {
        self.run(true, |client| {
            Ok(client
                .query_opt(
                    "SELECT reconciled_at, complete FROM hub_external_reconciles
                     WHERE repository = $1 AND commit_sha = $2",
                    &[&repo, &commit_sha],
                )?
                .map(|row| (row.get(0), row.get(1))))
        })
    }
}
