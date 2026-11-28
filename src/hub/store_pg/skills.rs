use super::*;

impl PgStore {
    pub(super) fn skill_adoption(&self, scope: &str) -> Result<Option<SkillAdoption>> {
        self.run(true, |client| {
            Ok(client
                .query_opt(
                    "SELECT repository, source, lock_json, default_branch, observed_at, reported_by,
                            local_skills, repository_scope
                     FROM hub_skill_adoptions WHERE repository_scope = $1",
                    &[&scope],
                )?
                .map(|row| SkillAdoption {
                    repository: row.get(0),
                    repository_scope: row.get(7),
                    source: row.get(1),
                    lock_json: row.get(2),
                    default_branch: row.get(3),
                    observed_at: row.get(4),
                    reported_by: row.get(5),
                    local_skills: row.get(6),
                }))
        })
    }

    pub(super) fn skill_adoption_put(&self, a: &SkillAdoption) -> Result<SkillAdoption> {
        self.run(false, |client| {
            client.execute(
                "INSERT INTO hub_skill_adoptions
                     (repository, source, lock_json, default_branch, observed_at, reported_by,
                      local_skills, repository_scope)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (repository_scope) DO UPDATE SET repository = excluded.repository,
                     source = excluded.source,
                     lock_json = excluded.lock_json, default_branch = excluded.default_branch,
                     observed_at = excluded.observed_at, reported_by = excluded.reported_by,
                     local_skills = excluded.local_skills
                 WHERE excluded.source = 'default_branch'
                    OR hub_skill_adoptions.source <> 'default_branch'",
                &[
                    &a.repository,
                    &a.source,
                    &a.lock_json,
                    &a.default_branch,
                    &a.observed_at,
                    &a.reported_by,
                    &a.local_skills,
                    &a.repository_scope,
                ],
            )?;
            Ok(())
        })?;
        self.skill_adoption(&a.repository_scope)?
            .ok_or_else(|| HubError::Unavailable("skill adoption vanished".into()))
    }

    pub(super) fn skill_adoption_clear(&self, scope: &str, source: Option<&str>) -> Result<()> {
        self.run(false, |client| {
            client.execute(
                "DELETE FROM hub_skill_adoptions
                 WHERE repository_scope = $1 AND ($2::TEXT IS NULL OR source = $2)",
                &[&scope, &source],
            )?;
            Ok(())
        })
    }

    pub(super) fn skill_evidence_add(&self, r: &EvidenceRow) -> Result<()> {
        self.run(false, |client| {
            client.execute(
                "INSERT INTO hub_skill_evidence (id, repository, branch, run_id, skill,
                     skill_sha256, gate, kind, head_sha, assurance, summary, url, pull_request,
                     detail, token_id, session, agent, recorded_at, repository_scope)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
                     $18, $19)",
                &[
                    &r.id,
                    &r.repository,
                    &r.branch,
                    &r.run_id,
                    &r.skill,
                    &r.skill_sha256,
                    &r.gate,
                    &r.kind,
                    &r.head_sha,
                    &r.assurance,
                    &r.summary,
                    &r.url,
                    &r.pull_request,
                    &r.detail,
                    &r.token_id,
                    &r.session,
                    &r.agent,
                    &r.recorded_at,
                    &r.repository_scope,
                ],
            )?;
            Ok(())
        })
    }

    pub(super) fn skill_evidence(&self, scope: &str, run_id: &str) -> Result<Vec<EvidenceRow>> {
        self.run(true, |client| {
            Ok(client
                .query(
                    "SELECT id, repository, branch, run_id, skill, skill_sha256, gate, kind,
                            head_sha, assurance, summary, url, pull_request, detail, token_id,
                            session, agent, recorded_at, repository_scope
                     FROM hub_skill_evidence WHERE repository_scope = $1 AND run_id = $2
                     ORDER BY seq",
                    &[&scope, &run_id],
                )?
                .iter()
                .map(|row| EvidenceRow {
                    id: row.get(0),
                    repository: row.get(1),
                    repository_scope: row.get(18),
                    branch: row.get(2),
                    run_id: row.get(3),
                    skill: row.get(4),
                    skill_sha256: row.get(5),
                    gate: row.get(6),
                    kind: row.get(7),
                    head_sha: row.get(8),
                    assurance: row.get(9),
                    summary: row.get(10),
                    url: row.get(11),
                    pull_request: row.get(12),
                    detail: row.get(13),
                    token_id: row.get(14),
                    session: row.get(15),
                    agent: row.get(16),
                    recorded_at: row.get(17),
                })
                .collect())
        })
    }

    pub(super) fn skill_run_heads(
        &self,
        scope: &str,
        branch: Option<&str>,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunHead>> {
        self.run(true, |client| {
            let limit = limit as i64;
            Ok(client
                .query(
                    "SELECT run_id, branch, skill, skill_sha256 FROM hub_skill_evidence
                     WHERE seq IN (SELECT MAX(seq) FROM hub_skill_evidence
                                   WHERE repository_scope = $1 GROUP BY run_id)
                       AND ($2::text IS NULL OR branch = $2) AND ($3::text IS NULL OR run_id = $3)
                     ORDER BY seq DESC LIMIT $4",
                    &[&scope, &branch, &run_id, &limit],
                )?
                .iter()
                .map(|row| RunHead {
                    run_id: row.get(0),
                    branch: row.get(1),
                    skill: row.get(2),
                    skill_sha256: row.get(3),
                })
                .collect())
        })
    }
}
