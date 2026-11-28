use super::*;

/// First key of the advisory lock that serializes publication creates per token, so the
/// open-publication cap holds across hub processes.
const PUBLICATION_LOCK_CLASS: i32 = 0x6167_6570;

fn publication_row(row: &postgres::Row) -> Result<Publication> {
    Ok(Publication {
        id: row.get(0),
        repository: row.get(1),
        token: row.get(2),
        owner: row.get(20),
        authorization_binding: row.get(21),
        repository_scope: row.get(22),
        agent: row.get(3),
        owner_login: row.get(4),
        revision: row.get(5),
        event_seq: row.get(6),
        commit: row.get(7),
        branch: row.get(8),
        base: row.get(9),
        manifest: row.get::<_, Option<String>>(10).ok_or_else(|| {
            HubError::Invalid("retained publication exceeds manifest budget".into())
        })?,
        branch_state: row.get(11),
        branch_message: row.get(12),
        pr_number: row.get(13),
        pr_node_id: row.get(14),
        pr_url: row.get(15),
        merge_commit: row.get(16),
        error: row.get(17),
        created_at: row.get(18),
        updated_at: row.get(19),
    })
}

/// `lock` adds `FOR UPDATE OF p` so a concurrent update waits for this transaction.
pub(super) fn publication_by_id(
    tx: &mut postgres::Transaction<'_>,
    id: &str,
    lock: bool,
) -> Result<Option<Publication>> {
    let tail = if lock { " FOR UPDATE OF p" } else { "" };
    let row = tx.query_opt(
        &format!("{PUBLICATION_SELECT} WHERE p.id = $1{tail}"),
        &[&id],
    )?;
    row.as_ref().map(publication_row).transpose()
}

impl PgStore {
    pub(super) fn merged_publications(
        &self,
        scope: &str,
        after: &str,
        oldest: i64,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        self.run(true, |client| {
            let limit = limit as i64;
            client
                .query(
                    &format!(
                        "{PUBLICATION_SELECT} WHERE p.repository_scope = $1 AND p.id > $2
                         AND p.merge_commit IS NOT NULL AND p.updated_at >= $3
                         ORDER BY p.id LIMIT $4"
                    ),
                    &[&scope, &after, &oldest, &limit],
                )?
                .iter()
                .map(publication_row)
                .collect()
        })
    }

    pub(super) fn create_bound_publication(
        &self,
        token: &str,
        new: &NewPublication,
        binding: Option<&str>,
        now: i64,
    ) -> Result<Create> {
        if binding.is_some_and(|value| {
            value.len() > 65536 || serde_json::from_str::<serde_json::Value>(value).is_err()
        }) {
            return Err(HubError::Invalid(
                "invalid publication authorization binding".into(),
            ));
        }
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = active_token(&mut tx, token, now)?;
            new.validate(&who.repository)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock($1, hashtext($2))",
                &[&PUBLICATION_LOCK_CLASS, &token],
            )?;
            let m = &new.manifest;
            let manifest = m.canonical();
            if let Some(found) = publication_by_id(&mut tx, &new.id, false)? {
                return Ok(if found.authorization_binding.as_deref() == binding { Create::of_existing(found, &who.scope, &manifest) } else { Create::Conflict });
            }
            // Serialize candidate/integrated reservations for this repository/branch,
            // including tokens owned by different actors.
            tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&PUBLICATION_LOCK_CLASS, &format!("branch:{}:{}", who.scope, m.branch)])?;
            let head: Option<String> = tx.query_opt("SELECT publication FROM hub_candidate_heads WHERE repository_scope=$1 AND branch=$2", &[&who.scope, &m.branch])?.map(|r| r.get(0));
            let previous = match &head { Some(id) => publication_by_id(&mut tx,id,false)?, None => None };
            if head.is_some() && previous.is_none() { return Err(HubError::Unavailable("candidate lineage record missing".into())); }
            if binding.is_none() && previous.as_ref().is_some_and(|p| p.authorization_binding.is_some()) {
                return Ok(Create::Conflict);
            }
            if !crate::hub::publish::candidate_continuation(new, previous.as_ref(), &who.owner.id)? { return Ok(Create::Conflict); }
            if m.candidate.is_some() && head.is_none() {
                let occupied: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM hub_publications WHERE repository_scope=$1 AND branch=$2)", &[&who.scope, &m.branch])?.get(0);
                if occupied { return Ok(Create::Conflict); }
            }
            if m.candidate.is_some() {
                tx.execute("INSERT INTO hub_candidate_heads (repository_scope, branch, publication) VALUES($1,$2,$3) ON CONFLICT(repository_scope,branch) DO UPDATE SET publication=excluded.publication", &[&who.scope, &m.branch, &new.id])?;
            }
            let unfinished: i64 = tx
                .query_one(
                    "SELECT count(*) FROM hub_publications
                     WHERE token = $1 AND pr_number IS NULL AND branch_state <> 'rejected'",
                    &[&token],
                )?
                .get(0);
            if unfinished >= MAX_UNFINISHED {
                return Ok(Create::TooMany);
            }
            let inserted = tx.execute(
                "INSERT INTO hub_publications (id, repository, token, revision, event_seq,
                     commit_sha, branch, base, manifest, created_at, updated_at, authorization_binding,
                     repository_scope)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, $11, $12)
                 ON CONFLICT (id) DO NOTHING",
                &[
                    &new.id,
                    &who.repository,
                    &token,
                    &m.revision,
                    &m.event_seq,
                    &m.commit,
                    &m.branch,
                    &m.base,
                    &manifest,
                    &now,
                    &binding,
                    &who.scope,
                ],
            )?;
            if inserted > 0 {
                append(
                    &mut tx,
                    &Event::publication_requested(&who.repository, new)?,
                )?;
            }
            let found = publication_by_id(&mut tx, &new.id, false)?.ok_or_else(|| {
                HubError::Unavailable("publication not found after insert".into())
            })?;
            tx.commit()?;
            Ok(if found.authorization_binding.as_deref() == binding { Create::of_existing(found, &who.scope, &manifest) } else { Create::Conflict })
        })
    }

    pub(super) fn publication(&self, scope: &str, id: &str) -> Result<Option<Publication>> {
        self.run(true, |client| {
            let mut tx = client.transaction()?;
            Ok(publication_by_id(&mut tx, id, false)?.filter(|p| p.repository_scope == scope))
        })
    }

    pub(super) fn publications(
        &self,
        scope: &str,
        before: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        self.run(true, |client| {
            let limit = limit as i64;
            client
                .query(
                    &format!(
                        "{PUBLICATION_SELECT} WHERE p.repository_scope = $1
                         AND ($2::text IS NULL OR (p.created_at, p.id) < (SELECT q.created_at, q.id
                             FROM hub_publications q WHERE q.repository_scope = $1 AND q.id = $2))
                         ORDER BY p.created_at DESC, p.id DESC LIMIT $3"
                    ),
                    &[&scope, &before, &limit],
                )?
                .iter()
                .map(publication_row)
                .collect()
        })
    }

    pub(super) fn publication_search(
        &self,
        scope: &str,
        before: Option<&str>,
        search: &str,
        limit: usize,
    ) -> Result<PublicationSearch> {
        self.run(true, |client| {
            let scan = SEARCH_SCAN_ROWS as i64;
            let window: Vec<(i64, String)> = client
                .query(
                    "SELECT p.created_at, p.id FROM hub_publications p WHERE p.repository_scope = $1
                     AND ($2::text IS NULL OR (p.created_at, p.id) < (SELECT q.created_at, q.id
                         FROM hub_publications q WHERE q.repository_scope = $1 AND q.id = $2))
                     ORDER BY p.created_at DESC, p.id DESC LIMIT $3",
                    &[&scope, &before, &scan],
                )?
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect();
            let Some((oldest_at, oldest_id)) = window.last().cloned() else {
                return Ok(PublicationSearch {
                    rows: vec![],
                    searched_to: None,
                    window_full: false,
                });
            };
            let limit = limit as i64;
            let pattern = like_pattern(search);
            let number = search_number(search);
            let rows = client
                .query(
                    &format!(
                        "{PUBLICATION_SELECT} WHERE p.repository_scope = $1
                         AND ($2::text IS NULL OR (p.created_at, p.id) < (SELECT q.created_at, q.id
                             FROM hub_publications q WHERE q.repository_scope = $1 AND q.id = $2))
                         AND (p.created_at, p.id) >= ($6::bigint, $7::text)
                         AND (p.pr_number = $5::bigint
                             OR p.branch ILIKE $4 ESCAPE '\\' OR p.base ILIKE $4 ESCAPE '\\'
                             OR p.id ILIKE $4 ESCAPE '\\' OR u.login ILIKE $4 ESCAPE '\\'
                             OR t.name ILIKE $4 ESCAPE '\\'
                             OR (CASE WHEN octet_length(p.manifest) <= 2097152
                                 AND p.manifest IS JSON OBJECT
                                 THEN p.manifest::jsonb ->> 'title' END) ILIKE $4 ESCAPE '\\')
                         ORDER BY p.created_at DESC, p.id DESC LIMIT $3"
                    ),
                    &[
                        &scope, &before, &limit, &pattern, &number, &oldest_at, &oldest_id,
                    ],
                )?
                .iter()
                .map(publication_row)
                .collect::<Result<Vec<_>>>()?;
            Ok(PublicationSearch {
                rows,
                searched_to: Some(oldest_id),
                window_full: window.len() == SEARCH_SCAN_ROWS,
            })
        })
    }

    pub(super) fn pull_publications(
        &self,
        scope: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        self.run(true, |client| {
            let limit = limit as i64;
            client
                .query(
                    &format!(
                        "{PUBLICATION_SELECT} WHERE p.repository_scope = $1 AND p.pr_number > $2
                         AND p.merge_commit IS NULL
                         AND p.id = (SELECT q.id FROM hub_publications q
                             WHERE q.repository_scope = $1 AND q.pr_number = p.pr_number
                             ORDER BY q.created_at DESC, q.id DESC LIMIT 1)
                         ORDER BY p.pr_number LIMIT $3"
                    ),
                    &[&scope, &after, &limit],
                )?
                .iter()
                .map(publication_row)
                .collect()
        })
    }

    pub(super) fn update_publication(
        &self,
        id: &str,
        update: &Update,
        now: i64,
    ) -> Result<Publication> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            // Same branch lock and ordering as create_publication: a successor
            // reservation and an old candidate's dispatch fence are indivisible.
            if matches!(update, Update::PullRequestAttempt) {
                let current = publication_by_id(&mut tx, id, false)?
                    .ok_or_else(|| HubError::Invalid("unknown publication".into()))?;
                if current.event_seq.is_none() {
                    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&PUBLICATION_LOCK_CLASS, &format!("branch:{}:{}", current.repository_scope, current.branch)])?;
                    let head: Option<String> = tx.query_opt("SELECT publication FROM hub_candidate_heads WHERE repository_scope=$1 AND branch=$2", &[&current.repository_scope, &current.branch])?.map(|r| r.get(0));
                    if head.as_deref() != Some(id) {
                        return Err(HubError::Invalid("candidate was superseded before PR attempt".into()));
                    }
                }
            }
            let mut p = publication_by_id(&mut tx, id, true)?
                .ok_or_else(|| HubError::Invalid("unknown publication".into()))?;
            let retry_catchup = if let Update::Merged { merge_commit } = update {
                p.merge_commit.as_deref() == Some(merge_commit.as_str())
                    && pg_publication_catchup_merge(&p, now).is_ok()
                    && tx
                        .query_one(
                            "SELECT EXISTS(SELECT 1 FROM hub_catchup_publication_failures WHERE publication=$1)",
                            &[&id],
                        )?
                        .get::<_, bool>(0)
            } else {
                false
            };
            let (changed, event) = p.apply(update, now)?;
            if changed {
                tx.execute(
                    "UPDATE hub_publications SET branch_state = $2, branch_message = $3,
                         pr_number = $4, pr_node_id = $5, pr_url = $6, merge_commit = $7,
                         error = $8, updated_at = $9
                     WHERE id = $1",
                    &[
                        &id,
                        &p.branch_state,
                        &p.branch_message,
                        &p.pr_number,
                        &p.pr_node_id,
                        &p.pr_url,
                        &p.merge_commit,
                        &p.error,
                        &p.updated_at,
                    ],
                )?;
            }
            if let Some(event) = event {
                append(&mut tx, &event)?;
            }
            if (changed && matches!(update, Update::Merged { .. })) || retry_catchup {
                let row = tx.query_one(
                    "SELECT u.provider,u.host,t.repository,t.repository_id
                     FROM hub_agent_tokens t JOIN hub_users u ON u.id=t.owner WHERE t.id=$1",
                    &[&p.token],
                )?;
                let scope = CatchupRepositoryScope {
                    provider: row.get(0),
                    host: row.get(1),
                    repository: row.get(2),
                    repository_id: row.get(3),
                };
                pg_retain_publication_projection(&mut tx, &scope, &p, now)?;
                pg_refresh_publication_coverage(&mut tx, &scope, now)?;
            }
            tx.commit()?;
            Ok(p)
        })
    }
}
