use super::*;

impl SqliteStore {
    pub(super) fn skill_adoption(&self, scope: &str) -> Result<Option<SkillAdoption>> {
        Ok(self
            .conn()
            .query_row(
                &store_sql::sqlite(store_sql::SKILL_ADOPTION_SELECT),
                [scope],
                |row| {
                    Ok(SkillAdoption {
                        repository: row.get(0)?,
                        repository_scope: row.get(7)?,
                        source: row.get(1)?,
                        lock_json: row.get(2)?,
                        default_branch: row.get(3)?,
                        observed_at: row.get(4)?,
                        reported_by: row.get(5)?,
                        local_skills: row.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    pub(super) fn skill_adoption_put(&self, a: &SkillAdoption) -> Result<SkillAdoption> {
        self.conn().execute(
            &store_sql::sqlite(store_sql::SKILL_ADOPTION_UPSERT),
            params![
                a.repository,
                a.source,
                a.lock_json,
                a.default_branch,
                a.observed_at,
                a.reported_by,
                a.local_skills,
                a.repository_scope
            ],
        )?;
        self.skill_adoption(&a.repository_scope)?
            .ok_or_else(|| HubError::Unavailable("skill adoption vanished".into()))
    }

    pub(super) fn skill_adoption_clear(&self, scope: &str, source: Option<&str>) -> Result<()> {
        let sql = store_sql::skill_adoption_clear(store_sql::SqlDialect::Sqlite);
        self.conn().execute(&sql, params![scope, source])?;
        Ok(())
    }

    pub(super) fn skill_evidence_add(&self, r: &EvidenceRow) -> Result<()> {
        self.conn().execute(
            &store_sql::sqlite(store_sql::SKILL_EVIDENCE_INSERT),
            params![
                r.id,
                r.repository,
                r.branch,
                r.run_id,
                r.skill,
                r.skill_sha256,
                r.gate,
                r.kind,
                r.head_sha,
                r.assurance,
                r.summary,
                r.url,
                r.pull_request,
                r.detail,
                r.token_id,
                r.session,
                r.agent,
                r.recorded_at,
                r.repository_scope
            ],
        )?;
        Ok(())
    }

    pub(super) fn skill_evidence(&self, scope: &str, run_id: &str) -> Result<Vec<EvidenceRow>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&store_sql::sqlite(store_sql::SKILL_EVIDENCE_SELECT))?;
        let rows = statement
            .query_map(params![scope, run_id], |row| {
                Ok(EvidenceRow {
                    id: row.get(0)?,
                    repository: row.get(1)?,
                    repository_scope: row.get(18)?,
                    branch: row.get(2)?,
                    run_id: row.get(3)?,
                    skill: row.get(4)?,
                    skill_sha256: row.get(5)?,
                    gate: row.get(6)?,
                    kind: row.get(7)?,
                    head_sha: row.get(8)?,
                    assurance: row.get(9)?,
                    summary: row.get(10)?,
                    url: row.get(11)?,
                    pull_request: row.get(12)?,
                    detail: row.get(13)?,
                    token_id: row.get(14)?,
                    session: row.get(15)?,
                    agent: row.get(16)?,
                    recorded_at: row.get(17)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(super) fn skill_run_heads(
        &self,
        scope: &str,
        branch: Option<&str>,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunHead>> {
        let conn = self.conn();
        let sql = store_sql::skill_run_heads(store_sql::SqlDialect::Sqlite);
        let mut statement = conn.prepare(&sql)?;
        let rows = statement
            .query_map(params![scope, branch, run_id, limit as i64], |row| {
                Ok(RunHead {
                    run_id: row.get(0)?,
                    branch: row.get(1)?,
                    skill: row.get(2)?,
                    skill_sha256: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}
