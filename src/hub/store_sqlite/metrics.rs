use super::*;
use crate::hub::insights::TokenColumns;

/// SQL for "every branch of this Work has a merged pull request since it was created, and one
/// postdates its last check-in".
/// `item` aliases `hub_work_items`; `state`, `branch` and `snapshot` are the expressions to judge
/// (the live row for overviews, the version for a briefing). `p` are the numbered placeholders for
/// provider, host, catch-up repository namespace, repository key and the auto-pause summary.
/// Blocked or blocker-bearing Work and merge bases never settle.
pub(super) fn settled_work_sql(
    item: &str,
    state: &str,
    branch: &str,
    snapshot: &str,
    p: [usize; 5],
) -> String {
    let [provider, host, repository, key, auto_pause] = p;
    format!(
        "({branch} IS NOT NULL AND {state} NOT IN ('finished','blocked')
          AND json_extract({snapshot},'$.blocker') IS NULL
          AND NOT EXISTS (SELECT 1 FROM json_each({snapshot},'$.branches') b
            WHERE NOT EXISTS (SELECT 1 FROM hub_catchup_branch_merges m
              WHERE m.provider=?{provider} AND m.host=?{host} AND m.repository=?{repository}
                AND m.repository_key=?{key} AND m.branch=b.value AND m.is_base=0
                AND m.merged_at >= {item}.created_at))
          AND EXISTS (SELECT 1 FROM hub_catchup_branch_merges m
            WHERE m.provider=?{provider} AND m.host=?{host} AND m.repository=?{repository}
              AND m.repository_key=?{key} AND m.is_base=0
              AND m.branch IN (SELECT {branch}
                UNION SELECT value FROM json_each({snapshot},'$.branches'))
              AND m.merged_at >= CASE WHEN {state}='paused'
                    AND json_extract({snapshot},'$.current.summary')=?{auto_pause}
                  THEN COALESCE(json_extract({snapshot},'$.reported_at'), {item}.created_at)
                  ELSE json_extract({snapshot},'$.last_checkin_at') END))"
    )
}

fn sqlite_usage_summary(
    tx: &Transaction<'_>,
    work: &str,
    group_limit: usize,
) -> Result<UsageSummary> {
    // The cache counts have no column of their own: they are read from the stored report, where
    // an absent count and a null are both unknown, so neither is summed or counted as known.
    let summary = tx.query_row(
        "SELECT COUNT(*), SUM(input_tokens), SUM(output_tokens),
                SUM(json_extract(request,'$.cache_read_input_tokens')),
                SUM(json_extract(request,'$.cache_creation_input_tokens')),
                SUM(json_extract(request,'$.cache_creation_5m_input_tokens')),
                SUM(json_extract(request,'$.cache_creation_1h_input_tokens')),
                COUNT(input_tokens), COUNT(output_tokens),
                COUNT(json_extract(request,'$.cache_read_input_tokens')),
                COUNT(json_extract(request,'$.cache_creation_input_tokens')),
                COUNT(json_extract(request,'$.cache_creation_5m_input_tokens')),
                COUNT(json_extract(request,'$.cache_creation_1h_input_tokens')),
                COALESCE(SUM(CASE WHEN cost_amount_micros IS NULL THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN outcome='failed' THEN 1 ELSE 0 END),0)
           FROM hub_work_model_usage WHERE work=?1
             AND COALESCE(json_extract(request,'$.measurement_scope'),'request')<>'session_cumulative'",
        [work],
        |r| {
            Ok(UsageSummary::from_columns(
                r.get(0)?,
                TokenColumns {
                    sums: [
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ],
                    known: [
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                        r.get(12)?,
                    ],
                },
                r.get(13)?,
                r.get(14)?,
            ))
        },
    )?;
    let mut statement = tx.prepare(
        "SELECT agent,model_provider,model,usage_basis,COUNT(*),SUM(input_tokens),SUM(output_tokens),
                SUM(json_extract(request,'$.cache_read_input_tokens')),
                SUM(json_extract(request,'$.cache_creation_input_tokens')),
                SUM(json_extract(request,'$.cache_creation_5m_input_tokens')),
                SUM(json_extract(request,'$.cache_creation_1h_input_tokens')),
                COUNT(input_tokens),COUNT(output_tokens),
                COUNT(json_extract(request,'$.cache_read_input_tokens')),
                COUNT(json_extract(request,'$.cache_creation_input_tokens')),
                COUNT(json_extract(request,'$.cache_creation_5m_input_tokens')),
                COUNT(json_extract(request,'$.cache_creation_1h_input_tokens'))
           FROM hub_work_model_usage WHERE work=?1
             AND COALESCE(json_extract(request,'$.measurement_scope'),'request')<>'session_cumulative'
          GROUP BY agent,model_provider,model,usage_basis ORDER BY agent,model_provider,model,usage_basis LIMIT ?2")?;
    let token_groups = statement
        .query_map(params![work, (group_limit + 1) as i64], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, String>(3)?,
                r.get(4)?,
                TokenColumns {
                    sums: [
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                    ],
                    known: [
                        r.get(11)?,
                        r.get(12)?,
                        r.get(13)?,
                        r.get(14)?,
                        r.get(15)?,
                        r.get(16)?,
                    ],
                },
            ))
        })?
        .map(|row| {
            let (agent, provider, model, basis, observations, tokens) = row?;
            TokenGroup::from_columns(agent, provider, model, &basis, observations, tokens)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut statement = tx.prepare(
        "SELECT cost_kind,cost_currency,cost_basis,usage_basis,agent,model_provider,model,SUM(cost_amount_micros),COUNT(*)
           FROM hub_work_model_usage WHERE work=?1 AND cost_amount_micros IS NOT NULL
             AND COALESCE(json_extract(request,'$.measurement_scope'),'request')<>'session_cumulative'
          GROUP BY cost_kind,cost_currency,cost_basis,usage_basis,agent,model_provider,model
          ORDER BY agent,model_provider,model,usage_basis,cost_kind,cost_currency,cost_basis LIMIT ?2")?;
    let cost_groups = statement
        .query_map(params![work, (group_limit + 1) as i64], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })?
        .map(|row| CostGroup::from_columns(row?))
        .collect::<Result<Vec<_>>>()?;
    Ok(summary.with_groups(token_groups, cost_groups, group_limit))
}

fn sqlite_insight_input(
    tx: &Transaction<'_>,
    mut item: WorkItem,
    now: i64,
    group_limit: usize,
) -> Result<InsightInput> {
    let mut statement=tx.prepare("SELECT event_seq,json_extract(snapshot,'$.updated_at','$.state','$.generation','$.last_checkin_at','$.current.source_refs') FROM hub_work_versions WHERE work=?1 ORDER BY event_seq LIMIT 257")?;
    let rows = statement
        .query_map([&item.id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut history = Vec::with_capacity(rows.len().min(MAX_HISTORY));
    let mut projections = Vec::with_capacity(rows.len());
    for (_, projection) in &rows {
        projections.push(json_value::<(
            i64,
            WorkState,
            i64,
            i64,
            Option<Vec<SourceRef>>,
        )>(projection)?);
    }
    for ((seq, _), (at, state, generation, last_checkin_at, _)) in
        rows.iter().zip(&projections).take(MAX_HISTORY)
    {
        history.push(HistoryPoint {
            seq: *seq,
            at: *at,
            state: *state,
            generation: *generation,
            last_checkin_at: *last_checkin_at,
        });
    }
    let floors:(i64,i64)=tx.query_row("SELECT COALESCE(event_floor_seq,0),COALESCE(snapshot_floor_seq,0) FROM hub_work_retention WHERE provider=(SELECT provider FROM hub_work_items WHERE id=?1) AND host=(SELECT host FROM hub_work_items WHERE id=?1) AND repository=(SELECT repository FROM hub_work_items WHERE id=?1) AND repository_id IS (SELECT repository_id FROM hub_work_items WHERE id=?1)",[&item.id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.unwrap_or((0,0));
    let retention_gap =
        item.created_seq <= 0 || floors.0 >= item.created_seq || floors.1 >= item.created_seq;
    let mut checkpoint_commits = Vec::new();
    let mut seen_commits = BTreeSet::new();
    let mut checkpoint_overflow = false;
    for source in item
        .current
        .as_ref()
        .into_iter()
        .flat_map(|c| &c.source_refs)
    {
        if let SourceRef::Commit { oid, .. } = source
            && crate::hub::insights::valid_oid(oid)
            && seen_commits.insert(oid.clone())
        {
            checkpoint_commits.push(oid.clone());
            if checkpoint_commits.len() > MAX_PUBLICATIONS {
                checkpoint_overflow = true;
                break;
            }
        }
    }
    'history_commits: for (_, _, _, _, refs) in projections.iter().take(MAX_HISTORY) {
        for source in refs.iter().flatten() {
            if let SourceRef::Commit { oid, .. } = source
                && crate::hub::insights::valid_oid(oid)
                && seen_commits.insert(oid.clone())
            {
                checkpoint_commits.push(oid.clone());
                if checkpoint_commits.len() > MAX_PUBLICATIONS {
                    checkpoint_overflow = true;
                    break 'history_commits;
                }
            }
        }
    }
    checkpoint_overflow |= rows.len() > MAX_HISTORY;
    checkpoint_commits.truncate(MAX_PUBLICATIONS);
    let mut commits = checkpoint_commits.clone();
    let mut usage_commits = tx.prepare("SELECT source_commit FROM hub_work_model_usage WHERE work=?1 AND source_commit IS NOT NULL GROUP BY source_commit ORDER BY MIN(received_at),source_commit LIMIT 17")?;
    for oid in usage_commits.query_map([&item.id], |r| r.get::<_, String>(0))? {
        let oid = oid?;
        if !commits.contains(&oid) {
            commits.push(oid);
        }
    }
    let commits_truncated = checkpoint_overflow || commits.len() > MAX_PUBLICATIONS;
    commits.truncate(MAX_PUBLICATIONS);
    let (provider, host, repository_id): (String, String, Option<i64>) = tx.query_row(
        "SELECT provider,host,repository_id FROM hub_work_items WHERE id=?1",
        [&item.id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut publications = Vec::new();
    let mut publications_complete = !commits_truncated;
    if let Some(repository_id) = repository_id {
        let connected: Option<String> = tx.query_row("SELECT r.id FROM hub_repositories r JOIN hub_connections c ON c.id=r.connection WHERE r.host=?1 AND r.repository_id=?2 AND c.provider=?3", params![host,repository_id,provider], |r| r.get(0)).optional()?;
        let connected = connected.unwrap_or_default();
        {
            for commit in &commits {
                let remaining = MAX_PUBLICATIONS.saturating_sub(publications.len());
                if remaining == 0 {
                    publications_complete = false;
                    break;
                }
                let mut s=tx.prepare("SELECT p.id,p.branch_state,p.pr_number,p.merge_commit,p.updated_at FROM hub_publications p JOIN hub_agent_tokens t ON t.id=p.token JOIN hub_users u ON u.id=t.owner WHERE p.commit_sha=?1 AND p.repository=t.repository AND t.repository_id=?2 AND u.provider=?3 AND u.host=?4 ORDER BY p.updated_at,p.id LIMIT ?5")?;
                let found = s
                    .query_map(
                        params![
                            commit,
                            repository_id,
                            provider,
                            host,
                            (remaining + 1) as i64
                        ],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<i64>>(2)?,
                                r.get::<_, Option<String>>(3)?,
                                r.get::<_, i64>(4)?,
                            ))
                        },
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if found.len() > remaining {
                    publications_complete = false;
                }
                for (id, branch_state, pr_number, merge_commit, observed_at) in
                    found.into_iter().take(remaining)
                {
                    if pr_number.is_some() && connected.is_empty() {
                        publications_complete = false;
                    }
                    let mut checks = if let Some(number) =
                        pr_number.filter(|_| !connected.is_empty())
                    {
                        let mut cs=tx.prepare("SELECT head_sha,state,phase,binding_digest,updated_at FROM hub_forge_checks WHERE repository=?1 AND number=?2 AND head_sha=?3 ORDER BY context LIMIT 17")?;
                        cs.query_map(params![connected, number, commit], |r| {
                            Ok(RecordedCheck {
                                head_sha: r.get(0)?,
                                state: r.get(1)?,
                                phase: r.get(2)?,
                                binding_digest: r.get(3)?,
                                observed_at: r.get(4)?,
                            })
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                    } else {
                        Vec::new()
                    };
                    if checks.len() > 16 {
                        publications_complete = false;
                        checks.truncate(16);
                    }
                    publications.push(PublicationEvidence {
                        publication_id: id,
                        commit: commit.clone(),
                        branch_state,
                        pr_number,
                        merge_commit,
                        observed_at,
                        checks,
                        association: if checkpoint_commits.contains(commit) {
                            "claimed_by_checkpoint"
                        } else {
                            "claimed_by_usage"
                        }
                        .into(),
                    });
                }
            }
        }
    } else {
        publications_complete = false;
    }
    project_claim(tx, &mut item, now)?;
    let outcome_column: Option<String> = tx.query_row(
        "SELECT terminal_outcome FROM hub_work_items WHERE id = ?1",
        [&item.id],
        |row| row.get(0),
    )?;
    let lifecycle = WorkLifecycleState::from_outcome_column(item.state, outcome_column.as_deref());
    Ok(InsightInput {
        usage: sqlite_usage_summary(tx, &item.id, group_limit)?,
        lifecycle,
        item,
        history,
        history_complete: rows.len() <= MAX_HISTORY && !retention_gap,
        retention_gap,
        publications,
        publications_complete,
        commits_truncated,
        as_of: now,
    })
}

/// Records this touch's overlap notices in `hub_contested_edits` (see `refusal_outcomes`).
/// Rows are kept 30 days and at most 1,000 per token.
pub(super) fn contested_in(
    tx: &Transaction<'_>,
    who: &Who,
    session: &str,
    noticed: &[Overlap],
    now: i64,
) -> Result<()> {
    use crate::hub::refusal_outcomes::{MAX_ROWS_PER_TOKEN, RETAIN_SECONDS};
    let token = who.token.as_str();
    let rows = noticed.iter().flat_map(|overlap| {
        overlap
            .your_paths
            .iter()
            .map(|key| (key.as_str(), overlap.intent.id.as_str()))
    });
    let mut wrote = false;
    for (key, hold) in rows {
        // The call that drew a notice took the file: its hook edit went ahead, or it claimed it.
        wrote |=
            tx.prepare_cached(
                "INSERT INTO hub_contested_edits
                     (repository, token, session, path, hold, kind, outcome, observed_at,
                      resolved_at, repository_scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'notice', 'proceeded', ?6, ?6, ?7)
                 ON CONFLICT DO NOTHING",
            )?
            .execute(params![
                who.repository,
                token,
                session,
                key,
                hold,
                now,
                who.scope
            ])? > 0;
    }
    if wrote {
        tx.execute(
            "DELETE FROM hub_contested_edits WHERE repository_scope = ?1 AND observed_at < ?2",
            params![who.scope, now - RETAIN_SECONDS],
        )?;
        tx.execute(
            "DELETE FROM hub_contested_edits WHERE (token, session, path, hold, kind) IN (
                 SELECT token, session, path, hold, kind FROM hub_contested_edits
                 WHERE token = ?1 ORDER BY observed_at DESC, session, path, hold, kind
                 LIMIT -1 OFFSET ?2)",
            params![token, MAX_ROWS_PER_TOKEN],
        )?;
    }
    Ok(())
}

/// The session asked for a file it was refused (`granted` false), or its holder granted it
/// (`granted` true). Matches the file under any hold, so a hold renewed past its cap under a new
/// id still settles the refusal. Only a grant hands the file off; an ask may still be declined.
pub(super) fn contested_settle(
    tx: &Transaction<'_>,
    token: &str,
    session: &str,
    key: &str,
    granted: bool,
    now: i64,
) -> Result<()> {
    let (outcome, from) = if granted {
        ("handed_off", "asked")
    } else {
        ("asked", "pending")
    };
    tx.prepare_cached(
        "UPDATE hub_contested_edits SET outcome = ?4, resolved_at = ?5
         WHERE token = ?1 AND session = ?2 AND path = ?3 AND kind = 'refusal'
           AND outcome IN ('pending', ?6)",
    )?
    .execute(params![token, session, key, outcome, now, from])?;
    Ok(())
}

/// The window's contested-edit rows with each hold as it stands now, and whether all are there.
fn contested_facts(
    tx: &Transaction<'_>,
    scope: &str,
    since: i64,
    until: i64,
    now: i64,
) -> Result<(Vec<crate::hub::refusal_outcomes::Observed>, bool)> {
    use crate::hub::refusal_outcomes::{MAX_READ, MAX_ROWS_PER_TOKEN, complete, observed};
    let rows = tx
        .prepare(
            "SELECT c.kind, c.outcome, c.observed_at,
                 EXISTS (SELECT 1 FROM hub_intent_paths p JOIN hub_intents i ON i.id = p.intent
                     WHERE p.key = c.path AND p.expires_at > ?4 AND i.token =
                         (SELECT h.token FROM hub_intents h WHERE h.id = c.hold)
                       AND i.id NOT IN (SELECT s.intent FROM hub_sessions s
                         WHERE s.token = c.token AND s.session = c.session
                           AND s.intent IS NOT NULL)),
                 EXISTS (SELECT 1 FROM hub_intents i WHERE i.id = c.hold)
             FROM hub_contested_edits c
             WHERE c.repository_scope = ?1 AND c.observed_at >= ?2 AND c.observed_at <= ?3
             ORDER BY c.observed_at, c.token, c.session, c.path, c.hold, c.kind LIMIT ?5",
        )?
        .query_map(
            params![scope, since, until, now, MAX_READ as i64 + 1],
            |r| {
                Ok(observed(
                    &r.get::<_, String>(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // A token at its cap pruned rows only if its oldest kept row is newer than the window start.
    let pruned: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM hub_contested_edits WHERE repository_scope = ?1
             GROUP BY token HAVING COUNT(*) >= ?2 AND MIN(observed_at) > ?3)",
        params![scope, MAX_ROWS_PER_TOKEN, since],
        |r| r.get(0),
    )?;
    let complete = complete(rows.len(), since, now, pruned);
    Ok((
        rows.into_iter().take(MAX_READ).flatten().collect(),
        complete,
    ))
}

/// Records a lead start that named another person's unfinished Work (see `duplicate_starts`),
/// once per session and Work, with its activity event. Rows are kept 30 days and at most 1,000
/// per token.
pub(super) fn duplicate_start_in(
    tx: &Transaction<'_>,
    who: &WorkWho,
    start: &WorkStart,
    seen: &crate::hub::duplicate_starts::Seen,
    answer: serde_json::Value,
    now: i64,
) -> Result<()> {
    use crate::hub::duplicate_starts::{MAX_ROWS_PER_TOKEN, RETAIN_SECONDS, event};
    let scope = token_scope(tx, &who.token)?;
    let inserted = tx
        .prepare_cached(
            "INSERT INTO hub_duplicate_starts (repository, token, session, owner, holder_work,
                 holder_owner, observed_at, repository_scope)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT DO NOTHING",
        )?
        .execute(params![
            who.repository,
            who.token,
            start.session,
            who.owner.id,
            seen.holder_work,
            seen.holder_owner,
            now,
            scope
        ])?;
    if inserted == 0 {
        return Ok(());
    }
    append(tx, &event(&who.token, seen, answer, now)?)?;
    tx.execute(
        "DELETE FROM hub_duplicate_starts WHERE repository_scope = ?1 AND observed_at < ?2",
        params![scope, now - RETAIN_SECONDS],
    )?;
    tx.execute(
        "DELETE FROM hub_duplicate_starts WHERE (token, session, holder_work) IN (
             SELECT token, session, holder_work FROM hub_duplicate_starts
             WHERE token = ?1 ORDER BY observed_at DESC, session, holder_work
             LIMIT -1 OFFSET ?2)",
        params![who.token, MAX_ROWS_PER_TOKEN],
    )?;
    Ok(())
}

/// The window's duplicate-start rows, each settled as it stands now, and whether all are there.
/// The asking person proceeded when, within the window, they joined or led the holder's Work,
/// created Work of their own linked to the issue, or drew a contested-edit row on a holder's file.
fn duplicate_start_facts(
    tx: &Transaction<'_>,
    scope: &str,
    since: i64,
    until: i64,
    now: i64,
) -> Result<(Vec<crate::hub::duplicate_starts::Outcome>, bool)> {
    use crate::hub::duplicate_starts::{
        MAX_READ, MAX_ROWS_PER_TOKEN, WINDOW_SECONDS, complete, outcome,
    };
    // shortcut: a holder token's other holds count as the holder's (as refusal_outcomes); key
    // holds by Work if that ever misleads.
    let rows = tx
        .prepare(
            "SELECT d.observed_at, w.id IS NOT NULL,
                 EXISTS (SELECT 1 FROM hub_work_participants p
                     WHERE p.work = d.holder_work AND p.owner = d.owner
                       AND p.updated_at >= d.observed_at AND p.created_at <= d.observed_at + ?4)
                 OR EXISTS (SELECT 1 FROM hub_work_items o
                     WHERE o.provider = w.provider AND o.host = w.host
                       AND o.repository = w.repository AND o.repository_id IS w.repository_id
                       AND o.owner = d.owner
                       AND o.created_at BETWEEN d.observed_at AND d.observed_at + ?4
                       AND lower(w.source_repository) = lower(w.repository)
                       AND json_extract(o.snapshot, '$.issue_link.repository_id')
                           = w.repository_id
                       AND json_extract(o.snapshot, '$.issue_link.number')
                           = CAST(w.source_issue AS INTEGER))
                 OR EXISTS (SELECT 1 FROM hub_contested_edits c
                     JOIN hub_agent_tokens t ON t.id = c.token
                     JOIN hub_intents i ON i.id = c.hold
                     WHERE t.owner = d.owner AND c.repository_scope = d.repository_scope
                       AND i.token = w.lead_token
                       AND c.observed_at BETWEEN d.observed_at AND d.observed_at + ?4)
             FROM hub_duplicate_starts d LEFT JOIN hub_work_items w ON w.id = d.holder_work
             WHERE d.repository_scope = ?1 AND d.observed_at >= ?2 AND d.observed_at <= ?3
             ORDER BY d.observed_at, d.token, d.session, d.holder_work LIMIT ?5",
        )?
        .query_map(
            params![scope, since, until, WINDOW_SECONDS, MAX_READ as i64 + 1],
            |r| Ok(outcome(r.get(0)?, r.get(1)?, r.get(2)?, now)),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // A token at its cap pruned rows only if its oldest kept row is newer than the window start.
    let pruned: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM hub_duplicate_starts WHERE repository_scope = ?1
             GROUP BY token HAVING COUNT(*) >= ?2 AND MIN(observed_at) > ?3)",
        params![scope, MAX_ROWS_PER_TOKEN, since],
        |r| r.get(0),
    )?;
    let complete = complete(rows.len(), since, now, pruned);
    Ok((rows.into_iter().take(MAX_READ).collect(), complete))
}

/// The hook overhead rows of sessions active in the window, and whether all are there.
fn overhead_facts(
    tx: &Transaction<'_>,
    scope: &str,
    since: i64,
    until: i64,
    now: i64,
) -> Result<(Vec<crate::hub::hook_overhead::SessionOverhead>, bool)> {
    use crate::hub::hook_overhead::{MAX_READ, MAX_ROWS_PER_TOKEN, SessionOverhead, complete};
    let count = |n: i64| u64::try_from(n).unwrap_or_default();
    let rows = tx
        .prepare(
            "SELECT session, agent, hub_calls, injected_start, injected_refusal, injected_other,
                 client_calls, client_ms_total, client_ms_max, client_timeouts,
                 client_failed_open, first_at, updated_at
             FROM hub_hook_overhead
             WHERE repository_scope = ?1 AND updated_at >= ?2 AND first_at <= ?3
             ORDER BY updated_at DESC, token, session, agent LIMIT ?4",
        )?
        .query_map(params![scope, since, until, MAX_READ as i64 + 1], |r| {
            Ok(SessionOverhead {
                session: r.get(0)?,
                agent: r.get(1)?,
                hub_calls: count(r.get(2)?),
                injected_start: count(r.get(3)?),
                injected_refusal: count(r.get(4)?),
                injected_other: count(r.get(5)?),
                client_calls: count(r.get(6)?),
                client_ms_total: count(r.get(7)?),
                client_ms_max: count(r.get(8)?),
                client_timeouts: count(r.get(9)?),
                client_failed_open: count(r.get(10)?),
                first_at: r.get(11)?,
                updated_at: r.get(12)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let pruned: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM hub_hook_overhead WHERE repository_scope = ?1
             GROUP BY token HAVING COUNT(*) >= ?2 AND MIN(updated_at) > ?3)",
        params![scope, MAX_ROWS_PER_TOKEN, since],
        |r| r.get(0),
    )?;
    // Calls this process dropped, or has not written yet, are missing from the rows.
    let complete = complete(rows.len(), since, now, pruned)
        && crate::hub::hook_overhead::all_written(scope, since, until);
    Ok((rows.into_iter().take(MAX_READ).collect(), complete))
}

impl SqliteStore {
    pub(super) fn record_refusal(&self, refusal: &Refusal) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO hub_sign_in_refusals
                 (provider, host, forge_user_id, login, reason, via, at, count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)
             ON CONFLICT (provider, host, forge_user_id, reason) DO UPDATE SET
                 login = excluded.login, via = excluded.via, at = excluded.at,
                 count = hub_sign_in_refusals.count + 1",
            params![
                refusal.provider,
                refusal.host,
                refusal.forge_user_id,
                refusal.login,
                refusal.reason,
                refusal.via,
                refusal.at
            ],
        )?;
        tx.execute(
            "DELETE FROM hub_sign_in_refusals WHERE at <= ?1",
            [refusal.at - REFUSAL_SECONDS],
        )?;
        tx.execute(
            "DELETE FROM hub_sign_in_refusals WHERE (provider, host, forge_user_id, reason) NOT IN
                 (SELECT provider, host, forge_user_id, reason FROM hub_sign_in_refusals
                  ORDER BY at DESC, provider, host, forge_user_id, reason LIMIT ?1)",
            [MAX_REFUSALS],
        )?;
        Ok(tx.commit()?)
    }

    pub(super) fn refusals(&self, now: i64) -> Result<Vec<Refusal>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT provider, host, forge_user_id, login, reason, via, at, count
                 FROM hub_sign_in_refusals WHERE at > ?1
                 ORDER BY at DESC, provider, host, forge_user_id, reason LIMIT ?2",
            )?
            .query_map(params![now - REFUSAL_SECONDS, MAX_REFUSALS], |row| {
                Ok(Refusal {
                    provider: row.get(0)?,
                    host: row.get(1)?,
                    forge_user_id: row.get(2)?,
                    login: row.get(3)?,
                    reason: row.get(4)?,
                    via: row.get(5)?,
                    at: row.get(6)?,
                    count: row.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(super) fn record_capacity_refusal(&self, refusal: &CapacityRefusal) -> Result<()> {
        let r = &refusal.repository;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO hub_capacity_refusals
                 (provider, host, repository, repository_key, limit_kind, at, count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (provider, host, repository, repository_key, limit_kind) DO UPDATE SET
                 at = MAX(hub_capacity_refusals.at, excluded.at),
                 count = hub_capacity_refusals.count + excluded.count",
            params![
                r.provider,
                r.host,
                r.repository,
                r.repository_id.unwrap_or(-1),
                refusal.limit.as_str(),
                refusal.at,
                refusal.count
            ],
        )?;
        tx.execute(
            "DELETE FROM hub_capacity_refusals WHERE at <= ?1",
            [refusal.at - capacity::RETAIN_SECONDS],
        )?;
        tx.execute(
            "DELETE FROM hub_capacity_refusals
             WHERE (provider, host, repository, repository_key, limit_kind) NOT IN
                 (SELECT provider, host, repository, repository_key, limit_kind
                  FROM hub_capacity_refusals
                  ORDER BY at DESC, provider, host, repository, repository_key, limit_kind
                  LIMIT ?1)",
            [capacity::MAX_REFUSALS],
        )?;
        Ok(tx.commit()?)
    }

    pub(super) fn capacity_refusals(&self, now: i64) -> Result<Vec<CapacityRefusal>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT provider, host, repository, repository_key, limit_kind, at, count
                 FROM hub_capacity_refusals WHERE at > ?1
                 ORDER BY at DESC, provider, host, repository, repository_key, limit_kind
                 LIMIT ?2",
            )?
            .query_map(
                params![now - capacity::RETAIN_SECONDS, capacity::MAX_REFUSALS],
                |row| {
                    Ok((
                        CapacityRepository {
                            provider: row.get(0)?,
                            host: row.get(1)?,
                            repository: row.get(2)?,
                            repository_id: Some(row.get::<_, i64>(3)?).filter(|id| *id >= 0),
                        },
                        row.get::<_, String>(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        // A limit this binary does not know (a newer Hub wrote it) is left out.
        Ok(rows
            .into_iter()
            .filter_map(|(repository, limit, at, count)| {
                Some(CapacityRefusal {
                    limit: CapacityLimit::parse(&limit)?,
                    repository,
                    at,
                    count,
                })
            })
            .collect())
    }

    pub(super) fn repository_usage(&self, now: i64) -> Result<Vec<RepositoryUsage>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT r.full_name, r.host, r.connection,
                        COUNT(DISTINCT CASE WHEN u.host = r.host THEN t.device_id END),
                        COUNT(CASE WHEN u.host = r.host THEN t.id END), r.id
                 FROM hub_repositories r
                 LEFT JOIN hub_agent_tokens t ON t.repository = r.full_name
                     AND t.revoked = 0 AND t.expires_at > ?1 AND t.read_only = 0
                 LEFT JOIN hub_users u ON u.id = t.owner
                 GROUP BY r.id, r.full_name, r.host, r.connection
                 ORDER BY r.full_name, r.host LIMIT ?2",
            )?
            .query_map(params![now, LIST_LIMIT], |row| {
                Ok(RepositoryUsage {
                    full_name: row.get(0)?,
                    host: row.get(1)?,
                    connection: row.get(2)?,
                    devices: row.get(3)?,
                    agent_tokens: row.get(4)?,
                    id: row.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(super) fn value_scope(
        &self,
        token: &str,
        now: i64,
    ) -> Result<crate::hub::value_metrics::ValueScope> {
        let who = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            work_who(&tx, token, now)?
        };
        Ok(crate::hub::value_metrics::ValueScope {
            provider: who.owner.identity.provider,
            host: who.owner.identity.host,
            repository: who.repository,
            repository_id: who.repository_id,
        })
    }

    pub(super) fn value_metrics(
        &self,
        token: &str,
        query: &crate::hub::value_metrics::ValueMetricsQuery,
        now: i64,
    ) -> Result<crate::hub::value_metrics::ValueMetrics> {
        let who = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            work_who(&tx, token, now)?
        };
        let principal = Principal {
            token_id: token.into(),
            name: who.agent,
            repository: who.repository,
            repository_id: who.repository_id,
            expires_at: now + 1,
            read_only: who.read_only,
            owner: who.owner,
        };
        let facts = self.repository_value_facts(&principal, query, now)?;
        crate::hub::value_metrics::project_cached(vec![facts], query, now, token)
    }

    pub(super) fn repository_value_facts(
        &self,
        who: &Principal,
        query: &crate::hub::value_metrics::ValueMetricsQuery,
        now: i64,
    ) -> Result<crate::hub::value_metrics::ValueFacts> {
        use crate::hub::value_metrics::*;
        let (since, until) = query.window(now)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if !who.token_id.is_empty() {
            let live = work_who(&tx, &who.token_id, now)?;
            if live.repository != who.repository
                || live.repository_id != who.repository_id
                || live.owner.id != who.owner.id
            {
                return Err(HubError::Unauthorized);
            }
        }
        let lock: Option<String> = tx
            .query_row(
                "SELECT lock_json FROM hub_skill_adoptions WHERE repository_scope=?1",
                [resolved_scope(
                    &tx,
                    &who.owner.identity.host,
                    &who.repository,
                    who.repository_id,
                )?],
                |r| r.get(0),
            )
            .optional()?;
        let current_configuration = configuration(lock.as_deref());
        let scope = ValueScope {
            provider: who.owner.identity.provider.clone(),
            host: who.owner.identity.host.clone(),
            repository: who.repository.clone(),
            repository_id: who.repository_id,
        };
        let provider = &scope.provider;
        let host = &scope.host;
        let repository = &scope.repository;
        let repository_id = &scope.repository_id;
        let cap = (MAX_FACTS + 1) as i64;
        let work_id = query.work_id.as_deref();
        let own_request_limit = MAX_OBSERVATIONS as i64;
        let usage_limit = if work_id.is_some() {
            MAX_OBSERVATIONS
        } else {
            MAX_FACTS
        };
        let usage_cap = (usage_limit + 1) as i64;
        let usage_rows = {
            let mut stmt=tx.prepare("SELECT u.request,u.work,COALESCE(u.occurred_at,u.received_at),t.owner FROM hub_work_model_usage u JOIN hub_work_items w ON w.id=u.work JOIN hub_agent_tokens t ON t.id=u.author_token WHERE w.provider=?1 AND w.host=?2 AND w.repository=?3 AND w.repository_id IS ?4 AND (?5 IS NULL OR u.work=?5) AND COALESCE(u.occurred_at,u.received_at)>=?6 AND COALESCE(u.occurred_at,u.received_at)<=?7 ORDER BY COALESCE(u.occurred_at,u.received_at) DESC,u.work DESC,u.observation_id DESC LIMIT ?8")?;
            stmt.query_map(
                params![
                    provider,
                    host,
                    repository,
                    repository_id,
                    work_id,
                    since,
                    until,
                    usage_cap
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut complete = usage_rows.len() <= usage_limit;
        let usage = usage_rows
            .into_iter()
            .take(usage_limit)
            .map(|(s, work, at, owner)| {
                Ok(ValueUsage {
                    owner,
                    work,
                    at,
                    request: json_value::<UsageRecord>(&s)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // Membership scans retained history only for this authorized Work's bounded in-window request identities.
        // The outer history has no time bound; relevant metadata cap hits still fail closed.
        let membership_rows = if work_id.is_some() {
            {
                let mut stmt = tx.prepare(VALUE_MEMBERSHIP_SQL)?;
                stmt.query_map(
                    params![
                        provider,
                        host,
                        repository,
                        repository_id,
                        work_id,
                        since,
                        until,
                        cap,
                        own_request_limit
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?
            }
        } else {
            Vec::new()
        };
        let request_membership_complete = membership_rows.len() <= MAX_FACTS;
        let mut request_membership: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (work, provider, request) in membership_rows.into_iter().take(MAX_FACTS) {
            request_membership
                .entry(identity(&[&provider, &request]))
                .or_default()
                .insert(work);
        }
        let key = repository_id.unwrap_or(-1);
        let observation_rows = {
            let mut stmt=tx.prepare("SELECT seq,payload,observed_at FROM hub_value_observations WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND (?5 IS NULL OR json_extract(payload,'$.work_id')=?5 OR (json_extract(payload,'$.kind')='issue' AND json_extract(payload,'$.state')='resolved' AND json_extract(payload,'$.identity') IN (SELECT json_extract(payload,'$.identity') FROM hub_value_observations WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND json_extract(payload,'$.work_id')=?5 AND json_extract(payload,'$.state')='unresolved'))) AND observed_at<=?6 ORDER BY seq DESC LIMIT ?7")?;
            stmt.query_map(
                params![provider, host, repository, key, work_id, until, cap],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };
        complete &= observation_rows.len() <= MAX_FACTS;
        let mut observations = observation_rows
            .into_iter()
            .take(MAX_FACTS)
            .map(|(sequence, s, at)| {
                Ok(StoredValueObservation {
                    sequence,
                    at,
                    observation: json_value::<ValueObservation>(&s)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        observations.sort_by_key(|o| o.sequence);
        let namespace = repository_namespace(repository, *repository_id);
        let token = (!who.token_id.is_empty()).then_some(who.token_id.as_str());
        let delivery_rows = {
            let mut stmt=tx.prepare("SELECT id,created_at,acknowledged,page,COALESCE(subscriber_token,'human') FROM hub_catchup_deliveries WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND created_at>=?5 AND created_at<=?6 AND owner=?7 AND (?8 IS NULL OR subscriber_token=?8) ORDER BY created_at DESC,id DESC LIMIT ?9")?;
            stmt.query_map(
                params![
                    provider,
                    host,
                    namespace,
                    key,
                    since,
                    until,
                    who.owner.id,
                    token,
                    cap
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };
        complete &= delivery_rows.len() <= MAX_FACTS;
        let deliveries = delivery_rows
            .into_iter()
            .take(MAX_FACTS)
            .map(|(id, at, ack, s, namespace)| {
                Ok(ValueDelivery {
                    token_namespace: identity(&[&namespace]),
                    id,
                    at,
                    acknowledged: ack != 0,
                    page: json_value::<CatchupPage>(&s)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let merge_rows = {
            let mut stmt=tx.prepare("SELECT id,observed_at,head_commit,merge_commit,source,pull_number FROM hub_catchup_merges WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND observed_at>=?5 AND observed_at<=?6 ORDER BY seq DESC LIMIT ?7")?;
            stmt.query_map(
                params![provider, host, namespace, key, since, until, cap],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };
        complete &= merge_rows.len() <= MAX_FACTS;
        let merges = merge_rows
            .into_iter()
            .take(MAX_FACTS)
            .map(
                |(id, at, head, merge_commit, source, pull_number)| ValueMerge {
                    id,
                    at,
                    head,
                    merge_commit,
                    source,
                    pull_number,
                },
            )
            .collect::<Vec<_>>();
        let handoff_rows = {
            let mut stmt = tx.prepare(
                "SELECT resp.id, resp.request, resp.target_work, resp.target_generation, \
                        r.proposed_work, resp.source_revision, resp.released_paths, \
                        resp.created_at, resp.pickup_state, resp.pickup_at \
                 FROM hub_coordination_responses resp \
                 JOIN hub_coordination_requests r ON r.id = resp.request \
                 WHERE r.provider=?1 AND r.host=?2 AND r.repository=?3 AND r.repository_id IS ?4 \
                   AND resp.source_revision IS NOT NULL \
                   AND (?5 IS NULL OR resp.target_work=?5 OR r.proposed_work=?5) \
                   AND (?5 IS NOT NULL OR COALESCE(resp.pickup_at, resp.created_at)>=?6) \
                   AND resp.created_at<=?7 \
                 ORDER BY COALESCE(resp.pickup_at, resp.created_at) DESC, resp.event_seq DESC \
                 LIMIT ?8",
            )?;
            stmt.query_map(
                params![
                    provider,
                    host,
                    repository,
                    repository_id,
                    work_id,
                    since,
                    until,
                    cap
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<i64>>(9)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let handoffs_complete = handoff_rows.len() <= MAX_FACTS;
        let handoffs = handoff_rows
            .into_iter()
            .take(MAX_FACTS)
            .map(
                |(
                    response_id,
                    request_id,
                    holder_work_id,
                    holder_generation,
                    waiter_work_id,
                    source_revision,
                    released_paths,
                    created_at,
                    pickup_state,
                    pickup_at,
                )| {
                    Ok(ValueHandoff {
                        response_id,
                        request_id,
                        holder_work_id,
                        holder_generation,
                        waiter_work_id,
                        source_revision,
                        released_paths: released_paths
                            .as_deref()
                            .map(json_value::<Vec<String>>)
                            .transpose()?
                            .unwrap_or_default(),
                        created_at,
                        pickup: crate::hub::coordination::ResponsePickup::stored(
                            pickup_state,
                            pickup_at,
                        )?,
                    })
                },
            )
            .collect::<Result<Vec<_>>>()?;
        let merge_heads = merges
            .iter()
            .map(|merge| merge.head.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let merge_heads = json_string(&merge_heads)?;
        // Only the eligible cohort and bounded source references need current metadata.
        // Unrelated finished history must not consume the Work metadata cap.
        let referenced_work_ids = observations
            .iter()
            .filter_map(|stored| stored.observation.work_id.clone())
            .chain(usage.iter().map(|usage| usage.work.clone()))
            .chain(deliveries.iter().flat_map(|delivery| {
                delivery
                    .page
                    .work_events
                    .iter()
                    .map(|event| event.work_id.clone())
            }))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let referenced_work_ids = json_string(&referenced_work_ids)?;
        let work_rows = {
            let mut stmt=tx.prepare("SELECT w.snapshot FROM hub_work_items w WHERE w.provider=?1 AND w.host=?2 AND w.repository=?3 AND w.repository_id IS ?4 AND ((?5 IS NOT NULL AND w.id=?5) OR (?5 IS NULL AND w.created_at<=?6 AND ((w.updated_at>=?8 AND w.updated_at<=?6) OR w.state<>'finished' OR w.id IN (SELECT value FROM json_each(?9)) OR EXISTS (SELECT 1 FROM json_each(w.snapshot,'$.current.source_refs') ref WHERE json_extract(ref.value,'$.kind')='commit' AND json_extract(ref.value,'$.oid') IN (SELECT value FROM json_each(?10)))))) ORDER BY w.updated_at DESC,w.id DESC LIMIT ?7")?;
            stmt.query_map(
                params![
                    provider,
                    host,
                    repository,
                    repository_id,
                    work_id,
                    until,
                    cap,
                    since,
                    referenced_work_ids,
                    merge_heads
                ],
                |r| Ok((r.get::<_, String>(0)?,)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };
        if work_id.is_some() && work_rows.is_empty() && !who.token_id.is_empty() {
            return Err(HubError::Invalid(
                "unknown Work in value metrics scope".into(),
            ));
        }
        complete &= work_rows.len() <= MAX_FACTS;
        let works = work_rows
            .into_iter()
            .take(MAX_FACTS)
            .map(|(s,)| json_value::<WorkItem>(&s))
            .collect::<Result<Vec<_>>>()?;
        let gap_rows = {
            let mut stmt=tx.prepare("SELECT g.rejected FROM hub_value_capture_gaps g JOIN hub_work_items w ON w.id=g.work WHERE w.provider=?1 AND w.host=?2 AND w.repository=?3 AND w.repository_id IS ?4")?;
            stmt.query_map(params![provider, host, repository, repository_id], |r| {
                Ok((r.get::<_, i64>(0)?,))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let cap_rejections = gap_rows.into_iter().filter(|(n,)| *n > 0).count();
        let pruning_rows = {
            let mut stmt=tx.prepare("SELECT first_pruned_at,last_pruned_at FROM hub_value_delivery_pruning WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4")?;
            stmt.query_map(params![provider, host, namespace, key], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let delivery_pruned_range = pruning_rows.into_iter().next();
        let capture_failures = capture_failed(&scope);
        let context_population = if token.is_some() {
            "calling repository token's structured catch-up deliveries"
        } else {
            "signed-in owner's own structured catch-up deliveries"
        }
        .into();
        let rows_scope = resolved_scope(&tx, &scope.host, &scope.repository, scope.repository_id)?;
        let (contested, contested_complete) = contested_facts(&tx, &rows_scope, since, until, now)?;
        let (duplicate_starts, duplicate_starts_complete) =
            duplicate_start_facts(&tx, &rows_scope, since, until, now)?;
        let (overhead, overhead_complete) = overhead_facts(&tx, &rows_scope, since, until, now)?;
        tx.commit()?;
        Ok(ValueFacts {
            scope,
            current_configuration,
            works,
            usage,
            deliveries,
            observations,
            merges,
            handoffs,
            handoffs_complete,
            capture_failures,
            delivery_retained_from: Some(now.saturating_sub(86400)),
            cap_rejections,
            complete,
            request_membership,
            request_membership_complete,
            delivery_pruned_range,
            context_population,
            contested,
            contested_complete,
            duplicate_starts,
            duplicate_starts_complete,
            overhead,
            overhead_complete,
        })
    }

    pub(super) fn value_observe(
        &self,
        token: &str,
        observation: &crate::hub::value_metrics::ValueObservation,
        now: i64,
    ) -> Result<()> {
        observation.validate()?;
        let payload = json_string(observation)?;
        let id = crate::hub::value_metrics::identity(&[&payload]);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let changed=tx.execute("INSERT OR IGNORE INTO hub_value_observations(provider,host,repository,repository_key,observation_id,payload,observed_at) SELECT ?1,?2,?3,?4,?5,?6,?7 WHERE (SELECT COUNT(*) FROM hub_value_observations WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4)<10000",params![who.owner.identity.provider,who.owner.identity.host,who.repository,who.repository_id.unwrap_or(-1),id,payload,now])?;
        if changed == 0 {
            let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM hub_value_observations WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND observation_id=?5)",params![who.owner.identity.provider,who.owner.identity.host,who.repository,who.repository_id.unwrap_or(-1),id],|r|r.get(0))?;
            if !exists {
                return Err(HubError::Unavailable(
                    "value observation capacity reached".into(),
                ));
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn hook_overhead(
        &self,
        token: &str,
        repository: &str,
        sample: &crate::hub::hook_overhead::Sample,
        now: i64,
    ) -> Result<()> {
        use crate::hub::hook_overhead::{MAX_ROWS_PER_TOKEN, RETAIN_SECONDS};
        let client = sample.client.unwrap_or_default();
        let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let scope = token_scope(&tx, token)?;
        let new: bool = tx.query_row(
            "INSERT INTO hub_hook_overhead (repository, token, session, agent, hub_calls,
                 injected_start, injected_refusal, injected_other, client_calls, client_ms_total,
                 client_ms_max, client_timeouts, client_failed_open, first_at, updated_at,
                 repository_scope)
             VALUES (?1, ?2, ?3, ?4, ?14, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?15)
             ON CONFLICT (token, session, agent) DO UPDATE SET
                 repository = excluded.repository,
                 repository_scope = excluded.repository_scope,
                 hub_calls = hub_calls + excluded.hub_calls,
                 injected_start = injected_start + excluded.injected_start,
                 injected_refusal = injected_refusal + excluded.injected_refusal,
                 injected_other = injected_other + excluded.injected_other,
                 client_calls = client_calls + excluded.client_calls,
                 client_ms_total = client_ms_total + excluded.client_ms_total,
                 client_ms_max = MAX(client_ms_max, excluded.client_ms_max),
                 client_timeouts = client_timeouts + excluded.client_timeouts,
                 client_failed_open = client_failed_open + excluded.client_failed_open,
                 updated_at = excluded.updated_at
             RETURNING first_at = updated_at",
            params![
                repository,
                token,
                sample.session,
                sample.agent,
                count(sample.injected_start),
                count(sample.injected_refusal),
                count(sample.injected_other),
                count(client.calls),
                count(client.ms_total),
                count(client.ms_max),
                count(client.timeouts),
                count(client.failed_open),
                now,
                count(sample.hub_calls),
                scope
            ],
            |row| row.get(0),
        )?;
        // A new row is the only write that can grow the table, so only it prunes.
        if new {
            tx.execute(
                "DELETE FROM hub_hook_overhead WHERE repository_scope = ?1 AND updated_at < ?2",
                params![scope, now - RETAIN_SECONDS],
            )?;
            tx.execute(
                "DELETE FROM hub_hook_overhead WHERE (token, session, agent) IN (
                     SELECT token, session, agent FROM hub_hook_overhead
                     WHERE token = ?1 ORDER BY updated_at DESC, session, agent
                     LIMIT -1 OFFSET ?2)",
                params![token, MAX_ROWS_PER_TOKEN],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn digest_contested_notices(
        &self,
        who: &Principal,
        since: i64,
        until: i64,
        limit: usize,
    ) -> Result<(Vec<ContestedNoticeRow>, bool)> {
        use crate::hub::refusal_outcomes::MAX_ROWS_PER_TOKEN;
        let conn = self.conn();
        let scope = resolved_scope(
            &conn,
            &who.owner.identity.host,
            &who.repository,
            who.repository_id,
        )?;
        let cap = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare(
            "SELECT c.observed_at,
                    eu.login,
                    c.path,
                    COALESCE(hu.login, wu.login),
                    COALESCE(hi.created_at, hw.created_at)
               FROM hub_contested_edits c
               JOIN hub_agent_tokens et ON et.id = c.token
               JOIN hub_users eu ON eu.id = et.owner
               LEFT JOIN hub_intents hi ON hi.id = c.hold
               LEFT JOIN hub_agent_tokens ht ON ht.id = hi.token
               LEFT JOIN hub_users hu ON hu.id = ht.owner
               LEFT JOIN hub_work_items hw ON hw.id = c.hold
               LEFT JOIN hub_users wu ON wu.id = hw.owner
              WHERE c.repository_scope = ?1
                AND c.kind = 'notice'
                AND c.observed_at >= ?2
                AND c.observed_at <= ?3
              ORDER BY c.observed_at DESC, c.token, c.session, c.path, c.hold
              LIMIT ?4",
        )?;
        let rows = stmt
            .query_map(params![scope, since, until, cap], |row| {
                Ok(ContestedNoticeRow {
                    observed_at: row.get(0)?,
                    editor_owner: row.get(1)?,
                    path: row.get(2)?,
                    holder_owner: row.get(3)?,
                    holder_started_at: row.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let pruned: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM hub_contested_edits WHERE repository_scope = ?1
                 GROUP BY token HAVING COUNT(*) >= ?2 AND MIN(observed_at) > ?3)",
            params![scope, MAX_ROWS_PER_TOKEN, since],
            |row| row.get(0),
        )?;
        Ok((rows, pruned))
    }

    pub(super) fn work_usage(
        &self,
        token: &str,
        usage: &UsageRecord,
        now: i64,
    ) -> Result<UsageReceipt> {
        usage.validate()?;
        let request = json_string(usage)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let item = scoped_work(&tx, &who, &usage.work_id, now)?
            .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
        if let Some((author,existing,received))=tx.query_row("SELECT author_token,request,received_at FROM hub_work_model_usage WHERE work=?1 AND observation_id=?2",params![usage.work_id,usage.observation_id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?))).optional()? {
            if author==token && existing==request { tx.commit()?; return Ok(UsageReceipt { work_id:usage.work_id.clone(),observation_id:usage.observation_id.clone(),received_at:received,replayed:true }); }
            return Err(HubError::Invalid("observation_id is already used by different usage".into()));
        }
        usage.validate_replay_window(now)?;
        let authorized = if item.state == WorkState::Finished {
            item.lead_token == token
                && item.lead_session == usage.session
                && item.generation == usage.generation
        } else {
            item.generation == usage.generation
                && tx
                    .query_row(
                        "SELECT 1 FROM hub_work_participants
                         WHERE work=?1 AND token=?2 AND session=?3 AND generation=?4",
                        params![usage.work_id, token, usage.session, usage.generation],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some()
        };
        if !authorized {
            return Err(HubError::Invalid(
                "usage author is not a current work participant".into(),
            ));
        }
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_work_model_usage WHERE work=?1",
            [&usage.work_id],
            |r| r.get(0),
        )?;
        if count >= MAX_OBSERVATIONS as i64 {
            tx.execute("INSERT INTO hub_value_capture_gaps(work,kind,rejected,updated_at) VALUES(?1,'usage_cap',1,?2) ON CONFLICT(work,kind) DO UPDATE SET rejected=MIN(rejected+1,1000000000),updated_at=excluded.updated_at",params![usage.work_id,now])?;
            tx.commit()?;
            return Err(HubError::Invalid(
                "work has reached the usage observation limit".into(),
            ));
        }
        let cost = usage.cost.as_ref();
        tx.execute("INSERT INTO hub_work_model_usage (work,observation_id,author_token,request,generation,session,phase,outcome,agent,model_provider,model,usage_basis,source_commit,input_tokens,output_tokens,cost_kind,cost_currency,cost_amount_micros,cost_basis,received_at,occurred_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",params![usage.work_id,usage.observation_id,token,request,usage.generation,usage.session,enum_name(&usage.phase)?,enum_name(&usage.outcome)?,usage.agent,usage.provider,usage.model,enum_name(&usage.usage_basis)?,usage.source_commit,usage.input_tokens,usage.output_tokens,cost.map(|c|enum_name(&c.kind)).transpose()?,cost.map(|c|c.currency.as_str()),cost.map(|c|c.amount_micros),cost.map(|c|c.basis.as_str()),now,usage.occurred_at])?;
        let delta = work_payload_row_bytes(request.len())?;
        adjust_work_payload_capacity(&tx, &who, delta, now)?;
        tx.commit()?;
        Ok(UsageReceipt {
            work_id: usage.work_id.clone(),
            observation_id: usage.observation_id.clone(),
            received_at: now,
            replayed: false,
        })
    }

    pub(super) fn work_usage_reports(
        &self,
        token: &str,
        id: &str,
        query: &UsageReportQuery,
        now: i64,
    ) -> Result<Option<UsageReportPage>> {
        query.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let Some(item) = scoped_work(&tx, &who, id, now)? else {
            tx.commit()?;
            return Ok(None);
        };
        let rows = tx
            .prepare(
                "SELECT request,received_at FROM hub_work_model_usage WHERE work=?1
                  ORDER BY received_at,observation_id LIMIT ?2 OFFSET ?3",
            )?
            .query_map(
                params![item.id, (query.limit + 1) as i64, query.after as i64],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        tx.commit()?;
        let items = rows
            .into_iter()
            .map(|(request, at)| Ok(UsageReport::stored(json_value(&request)?, at)))
            .collect::<Result<_>>()?;
        Ok(Some(UsageReportPage::of(item.id, query, items, now)))
    }

    pub(super) fn work_insight(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<WorkInsight>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let Some(item) = scoped_work(&tx, &who, id, now)? else {
            tx.commit()?;
            return Ok(None);
        };
        let insight =
            crate::hub::insights::project(sqlite_insight_input(&tx, item, now, MAX_OBSERVATIONS)?);
        tx.commit()?;
        Ok(Some(insight))
    }

    pub(super) fn work_insights(
        &self,
        token: &str,
        query: &InsightQuery,
        now: i64,
    ) -> Result<InsightPage> {
        let (since, until) = query.window(now)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let through = query.through.unwrap_or(tx.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM hub_events",
            [],
            |r| r.get(0),
        )?);
        let cursor = query
            .after
            .as_ref()
            .map(|v| InsightCursor::decode(v, since, until, through))
            .transpose()?;
        let (after_at, after_id) = cursor
            .as_ref()
            .map(|c| (Some(c.created_at), Some(c.id.as_str())))
            .unwrap_or((None, None));
        let snapshots = {
            let mut statement=tx.prepare("SELECT snapshot FROM hub_work_items WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4 AND created_at>=?5 AND created_at<=?6 AND (created_seq IS NULL OR created_seq<=0 OR created_seq<=?7) AND (?8 IS NULL OR created_at>?8 OR (created_at=?8 AND id>?9)) ORDER BY created_at,id LIMIT ?10")?;
            statement
                .query_map(
                    params![
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        who.repository,
                        who.repository_id,
                        since,
                        until,
                        through,
                        after_at,
                        after_id,
                        (query.limit + 1) as i64
                    ],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let complete = snapshots.len() <= query.limit;
        let mut items = Vec::new();
        for snapshot in snapshots.iter().take(query.limit) {
            let item: WorkItem = json_value(snapshot)?;
            items.push(crate::hub::insights::project(sqlite_insight_input(
                &tx, item, now, 20,
            )?));
        }
        let next_after = if complete {
            None
        } else {
            items.last().map(|i| {
                InsightCursor {
                    since,
                    until,
                    through,
                    created_at: i.created_at,
                    id: i.work_id.clone(),
                }
                .encode()
            })
        };
        tx.commit()?;
        Ok(InsightPage {
            version: 1,
            as_of: now,
            since,
            until,
            through,
            next_after,
            complete,
            items,
        })
    }
}
