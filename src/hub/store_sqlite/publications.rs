use super::*;

fn publication_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Publication> {
    Ok(Publication {
        id: row.get(0)?,
        repository: row.get(1)?,
        token: row.get(2)?,
        owner: row.get(20)?,
        authorization_binding: row.get(21)?,
        repository_scope: row.get(22)?,
        agent: row.get(3)?,
        owner_login: row.get(4)?,
        revision: row.get(5)?,
        event_seq: row.get(6)?,
        commit: row.get(7)?,
        branch: row.get(8)?,
        base: row.get(9)?,
        // PUBLICATION_SELECT returns NULL for an oversized manifest; publication_error maps it.
        manifest: row.get::<_, Option<String>>(10)?.ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                10,
                rusqlite::types::Type::Null,
                Box::new(HubError::Invalid(
                    "retained publication exceeds manifest budget".into(),
                )),
            )
        })?,
        branch_state: row.get(11)?,
        branch_message: row.get(12)?,
        pr_number: row.get(13)?,
        pr_node_id: row.get(14)?,
        pr_url: row.get(15)?,
        merge_commit: row.get(16)?,
        error: row.get(17)?,
        created_at: row.get(18)?,
        updated_at: row.get(19)?,
    })
}

pub(super) fn publication_by_id(tx: &Connection, id: &str) -> Result<Option<Publication>> {
    tx.query_row(
        &format!("{PUBLICATION_SELECT} WHERE p.id = ?1"),
        [id],
        publication_row,
    )
    .optional()
    .map_err(publication_error)
}

/// Surfaces `publication_row`'s oversized-manifest failure as `Invalid`, as PostgreSQL does.
fn publication_error(error: rusqlite::Error) -> HubError {
    if let rusqlite::Error::FromSqlConversionFailure(_, _, inner) = &error
        && let Some(HubError::Invalid(message)) = inner.downcast_ref::<HubError>()
    {
        return HubError::Invalid(message.clone());
    }
    error.into()
}

impl SqliteStore {
    pub(super) fn merged_publications(
        &self,
        scope: &str,
        after: &str,
        oldest: i64,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "{PUBLICATION_SELECT} WHERE p.repository_scope = ?1 AND p.id > ?2
             AND p.merge_commit IS NOT NULL AND p.updated_at >= ?3 ORDER BY p.id LIMIT ?4"
        ))?;
        let rows = statement
            .query_map(params![scope, after, oldest, limit as i64], publication_row)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(publication_error)?;
        Ok(rows)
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
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = active_token(&tx, token, now)?;
        new.validate(&who.repository)?;
        let m = &new.manifest;
        let manifest = m.canonical();
        if let Some(found) = publication_by_id(&tx, &new.id)? {
            return Ok(if found.authorization_binding.as_deref() == binding {
                Create::of_existing(found, &who.scope, &manifest)
            } else {
                Create::Conflict
            });
        }
        let head: Option<String> = tx
            .query_row(
                "SELECT publication FROM hub_candidate_heads WHERE repository_scope=?1 AND branch=?2",
                params![who.scope, m.branch],
                |r| r.get(0),
            )
            .optional()?;
        let previous = head
            .as_ref()
            .map(|id| publication_by_id(&tx, id))
            .transpose()?
            .flatten();
        if head.is_some() && previous.is_none() {
            return Err(HubError::Unavailable(
                "candidate lineage record missing".into(),
            ));
        }
        if binding.is_none()
            && previous
                .as_ref()
                .is_some_and(|p| p.authorization_binding.is_some())
        {
            return Ok(Create::Conflict);
        }
        if !crate::hub::publish::candidate_continuation(new, previous.as_ref(), &who.owner.id)? {
            return Ok(Create::Conflict);
        }
        if m.candidate.is_some() && head.is_none() {
            let occupied: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM hub_publications WHERE repository_scope=?1 AND branch=?2)",
                params![who.scope, m.branch],
                |r| r.get(0),
            )?;
            if occupied {
                return Ok(Create::Conflict);
            }
        }
        if m.candidate.is_some() {
            tx.execute("INSERT INTO hub_candidate_heads (repository_scope, branch, publication) VALUES(?1,?2,?3) ON CONFLICT(repository_scope,branch) DO UPDATE SET publication=excluded.publication", params![who.scope, m.branch, new.id])?;
        }
        let unfinished: i64 = tx.query_row(
            "SELECT count(*) FROM hub_publications
             WHERE token = ?1 AND pr_number IS NULL AND branch_state <> 'rejected'",
            [token],
            |row| row.get(0),
        )?;
        if unfinished >= MAX_UNFINISHED {
            return Ok(Create::TooMany);
        }
        tx.execute(
            "INSERT INTO hub_publications (id, repository, token, revision, event_seq, commit_sha,
                 branch, base, manifest, created_at, updated_at, authorization_binding,
                 repository_scope)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12)",
            params![
                new.id,
                who.repository,
                token,
                m.revision,
                m.event_seq,
                m.commit,
                m.branch,
                m.base,
                manifest,
                now,
                binding,
                who.scope
            ],
        )?;
        append(&tx, &Event::publication_requested(&who.repository, new)?)?;
        let found = publication_by_id(&tx, &new.id)?
            .ok_or_else(|| HubError::Unavailable("publication not found after insert".into()))?;
        tx.commit()?;
        Ok(if found.authorization_binding.as_deref() == binding {
            Create::of_existing(found, &who.scope, &manifest)
        } else {
            Create::Conflict
        })
    }

    pub(super) fn publication(&self, scope: &str, id: &str) -> Result<Option<Publication>> {
        Ok(publication_by_id(&self.conn(), id)?.filter(|p| p.repository_scope == scope))
    }

    pub(super) fn publications(
        &self,
        scope: &str,
        before: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "{PUBLICATION_SELECT} WHERE p.repository_scope = ?1
             AND (?2 IS NULL OR (p.created_at, p.id) < (SELECT q.created_at, q.id
                 FROM hub_publications q WHERE q.repository_scope = ?1 AND q.id = ?2))
             ORDER BY p.created_at DESC, p.id DESC LIMIT ?3"
        ))?;
        let rows = statement
            .query_map(params![scope, before, limit as i64], publication_row)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(publication_error)?;
        Ok(rows)
    }

    pub(super) fn publication_search(
        &self,
        scope: &str,
        before: Option<&str>,
        search: &str,
        limit: usize,
    ) -> Result<PublicationSearch> {
        let conn = self.conn();
        let window = conn
            .prepare(
                "SELECT p.created_at, p.id FROM hub_publications p WHERE p.repository_scope = ?1
                 AND (?2 IS NULL OR (p.created_at, p.id) < (SELECT q.created_at, q.id
                     FROM hub_publications q WHERE q.repository_scope = ?1 AND q.id = ?2))
                 ORDER BY p.created_at DESC, p.id DESC LIMIT ?3",
            )?
            .query_map(params![scope, before, SEARCH_SCAN_ROWS as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let Some((oldest_at, oldest_id)) = window.last().cloned() else {
            return Ok(PublicationSearch {
                rows: vec![],
                searched_to: None,
                window_full: false,
            });
        };
        let pattern = like_pattern(search);
        let number = search_number(search);
        let mut statement = conn.prepare(&format!(
            "{PUBLICATION_SELECT} WHERE p.repository_scope = ?1
             AND (?2 IS NULL OR (p.created_at, p.id) < (SELECT q.created_at, q.id
                 FROM hub_publications q WHERE q.repository_scope = ?1 AND q.id = ?2))
             AND (p.created_at, p.id) >= (?6, ?7)
             AND (p.pr_number = ?5
                 OR lower(p.branch) LIKE ?4 ESCAPE '\\' OR lower(p.base) LIKE ?4 ESCAPE '\\'
                 OR lower(p.id) LIKE ?4 ESCAPE '\\' OR lower(u.login) LIKE ?4 ESCAPE '\\'
                 OR lower(t.name) LIKE ?4 ESCAPE '\\'
                 OR lower(json_extract(CASE WHEN length(p.manifest) <= 2097152 AND json_valid(p.manifest)
                     THEN p.manifest END,
                     '$.title')) LIKE ?4 ESCAPE '\\')
             ORDER BY p.created_at DESC, p.id DESC LIMIT ?3"
        ))?;
        let rows = statement
            .query_map(
                params![
                    scope,
                    before,
                    limit as i64,
                    pattern,
                    number,
                    oldest_at,
                    oldest_id
                ],
                publication_row,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(publication_error)?;
        Ok(PublicationSearch {
            rows,
            searched_to: Some(oldest_id),
            window_full: window.len() == SEARCH_SCAN_ROWS,
        })
    }

    pub(super) fn pull_publications(
        &self,
        scope: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<Publication>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "{PUBLICATION_SELECT} WHERE p.repository_scope = ?1 AND p.pr_number > ?2
             AND p.merge_commit IS NULL
             AND p.id = (SELECT q.id FROM hub_publications q
                 WHERE q.repository_scope = ?1 AND q.pr_number = p.pr_number
                 ORDER BY q.created_at DESC, q.id DESC LIMIT 1)
             ORDER BY p.pr_number LIMIT ?3"
        ))?;
        let rows = statement
            .query_map(params![scope, after, limit as i64], publication_row)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(publication_error)?;
        Ok(rows)
    }

    pub(super) fn update_publication(
        &self,
        id: &str,
        update: &Update,
        now: i64,
    ) -> Result<Publication> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut p = publication_by_id(&tx, id)?
            .ok_or_else(|| HubError::Invalid("unknown publication".into()))?;
        if matches!(update, Update::PullRequestAttempt) && p.event_seq.is_none() {
            let head: Option<String> = tx
                .query_row(
                    "SELECT publication FROM hub_candidate_heads WHERE repository_scope=?1 AND branch=?2",
                    params![p.repository_scope, p.branch],
                    |r| r.get(0),
                )
                .optional()?;
            if head.as_deref() != Some(id) {
                return Err(HubError::Invalid(
                    "candidate was superseded before PR attempt".into(),
                ));
            }
        }
        let retry_catchup = if let Update::Merged { merge_commit } = update {
            p.merge_commit.as_deref() == Some(merge_commit.as_str())
                && sqlite_publication_catchup_merge(&p, now).is_ok()
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM hub_catchup_publication_failures WHERE publication=?1)",
                    [id],
                    |row| row.get::<_, bool>(0),
                )?
        } else {
            false
        };
        let (changed, event) = p.apply(update, now)?;
        if changed {
            tx.execute(
                "UPDATE hub_publications SET branch_state = ?2, branch_message = ?3, pr_number = ?4,
                     pr_node_id = ?5, pr_url = ?6, merge_commit = ?7, error = ?8, updated_at = ?9
                 WHERE id = ?1",
                params![
                    id, p.branch_state, p.branch_message, p.pr_number, p.pr_node_id, p.pr_url,
                    p.merge_commit, p.error, p.updated_at
                ],
            )?;
        }
        if let Some(event) = event {
            append(&tx, &event)?;
        }
        if (changed && matches!(update, Update::Merged { .. })) || retry_catchup {
            let (provider, host, repository, repository_id): (String, String, String, Option<i64>) =
                tx.query_row(
                    "SELECT u.provider,u.host,t.repository,t.repository_id
                     FROM hub_agent_tokens t JOIN hub_users u ON u.id=t.owner WHERE t.id=?1",
                    [&p.token],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
            let scope = CatchupRepositoryScope {
                provider,
                host,
                repository,
                repository_id,
            };
            match sqlite_publication_catchup_merge(&p, now)
                .and_then(|merge| sqlite_record_catchup_merge(&tx, &scope, &merge, now).map(|_| ()))
            {
                Ok(()) => sqlite_clear_publication_failure(&tx, &scope, &p.id)?,
                Err(_) => sqlite_record_publication_failure(&tx, &scope, &p.id, now)?,
            }
            sqlite_refresh_publication_coverage(&tx, &scope, now)?;
        }
        tx.commit()?;
        Ok(p)
    }
}
