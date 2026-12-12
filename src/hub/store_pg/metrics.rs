use super::*;
use crate::hub::insights::TokenColumns;

/// SQL for "every branch of this Work merged, one of them after its last check-in".
/// See the SQLite twin: `item` aliases `hub_work_items`, `state`, `branch` and `snapshot` are the
/// expressions to judge, and `p` are the numbered placeholders for provider, host, catch-up
/// repository namespace, repository key and the auto-pause summary.
pub(super) fn settled_work_sql(
    item: &str,
    state: &str,
    branch: &str,
    snapshot: &str,
    p: [usize; 5],
) -> String {
    let [provider, host, repository, key, auto_pause] = p;
    // Extra branches (2+ only; `branch` is their first) must each have merged since the Work began.
    let extra =
        format!("jsonb_array_elements_text(COALESCE({snapshot}::jsonb->'branches','[]'::jsonb))");
    format!(
        "({branch} IS NOT NULL AND {state} NOT IN ('finished','blocked')
          AND {snapshot}::jsonb #>> '{{blocker}}' IS NULL
          AND NOT EXISTS (SELECT 1 FROM {extra} AS x(b)
            WHERE NOT EXISTS (SELECT 1 FROM hub_catchup_branch_merges e
              WHERE e.provider=${provider} AND e.host=${host} AND e.repository=${repository}
                AND e.repository_key=${key} AND e.branch=x.b AND e.is_base=0
                AND e.merged_at >= {item}.created_at))
          AND EXISTS (SELECT 1 FROM hub_catchup_branch_merges m
            WHERE m.provider=${provider} AND m.host=${host} AND m.repository=${repository}
              AND m.repository_key=${key} AND m.is_base=0
              AND (m.branch={branch} OR m.branch IN (SELECT {extra}))
              AND m.merged_at >= CASE WHEN {state}='paused'
                    AND {snapshot}::jsonb #>> '{{current,summary}}'=${auto_pause}::text
                  THEN COALESCE(({snapshot}::jsonb #>> '{{reported_at}}')::bigint, {item}.created_at)
                  ELSE ({snapshot}::jsonb #>> '{{last_checkin_at}}')::bigint END))"
    )
}

fn pg_usage_summary(
    tx: &mut postgres::Transaction<'_>,
    work: &str,
    group_limit: usize,
) -> Result<UsageSummary> {
    // The cache counts have no column of their own: they are read from the stored report, where
    // an absent count and a null are both unknown, so neither is summed or counted as known.
    let r=tx.query_one("SELECT COUNT(*)::bigint,SUM(input_tokens)::bigint,SUM(output_tokens)::bigint,COUNT(input_tokens)::bigint,COUNT(output_tokens)::bigint,COUNT(*) FILTER (WHERE cost_amount_micros IS NULL)::bigint,COUNT(*) FILTER (WHERE outcome='failed')::bigint,SUM((request::jsonb->>'cache_read_input_tokens')::bigint)::bigint,SUM((request::jsonb->>'cache_creation_input_tokens')::bigint)::bigint,SUM((request::jsonb->>'cache_creation_5m_input_tokens')::bigint)::bigint,SUM((request::jsonb->>'cache_creation_1h_input_tokens')::bigint)::bigint,COUNT(request::jsonb->>'cache_read_input_tokens')::bigint,COUNT(request::jsonb->>'cache_creation_input_tokens')::bigint,COUNT(request::jsonb->>'cache_creation_5m_input_tokens')::bigint,COUNT(request::jsonb->>'cache_creation_1h_input_tokens')::bigint FROM hub_work_model_usage WHERE work=$1 AND COALESCE(request::jsonb->>'measurement_scope','request')<>'session_cumulative'",&[&work])?;
    let summary = UsageSummary::from_columns(
        r.get(0),
        TokenColumns {
            sums: [r.get(1), r.get(2), r.get(7), r.get(8), r.get(9), r.get(10)],
            known: [
                r.get(3),
                r.get(4),
                r.get(11),
                r.get(12),
                r.get(13),
                r.get(14),
            ],
        },
        r.get(5),
        r.get(6),
    );
    let mut token_groups = Vec::new();
    for r in tx.query("SELECT agent,model_provider,model,usage_basis,COUNT(*)::bigint,SUM(input_tokens)::bigint,SUM(output_tokens)::bigint,COUNT(input_tokens)::bigint,COUNT(output_tokens)::bigint,SUM((request::jsonb->>'cache_read_input_tokens')::bigint)::bigint,SUM((request::jsonb->>'cache_creation_input_tokens')::bigint)::bigint,SUM((request::jsonb->>'cache_creation_5m_input_tokens')::bigint)::bigint,SUM((request::jsonb->>'cache_creation_1h_input_tokens')::bigint)::bigint,COUNT(request::jsonb->>'cache_read_input_tokens')::bigint,COUNT(request::jsonb->>'cache_creation_input_tokens')::bigint,COUNT(request::jsonb->>'cache_creation_5m_input_tokens')::bigint,COUNT(request::jsonb->>'cache_creation_1h_input_tokens')::bigint FROM hub_work_model_usage WHERE work=$1 AND COALESCE(request::jsonb->>'measurement_scope','request')<>'session_cumulative' GROUP BY agent,model_provider,model,usage_basis ORDER BY agent COLLATE \"C\",model_provider COLLATE \"C\",model COLLATE \"C\",usage_basis COLLATE \"C\" LIMIT $2",&[&work,&((group_limit+1)as i64)])? {
        let basis: String = r.get(3);
        token_groups.push(TokenGroup::from_columns(
            r.get(0),
            r.get(1),
            r.get(2),
            &basis,
            r.get(4),
            TokenColumns {
                sums: [r.get(5), r.get(6), r.get(9), r.get(10), r.get(11), r.get(12)],
                known: [r.get(7), r.get(8), r.get(13), r.get(14), r.get(15), r.get(16)],
            },
        )?);
    }
    let mut cost_groups = Vec::new();
    for r in tx.query("SELECT cost_kind,cost_currency,cost_basis,usage_basis,agent,model_provider,model,SUM(cost_amount_micros)::bigint,COUNT(*)::bigint FROM hub_work_model_usage WHERE work=$1 AND cost_amount_micros IS NOT NULL AND COALESCE(request::jsonb->>'measurement_scope','request')<>'session_cumulative' GROUP BY cost_kind,cost_currency,cost_basis,usage_basis,agent,model_provider,model ORDER BY agent COLLATE \"C\",model_provider COLLATE \"C\",model COLLATE \"C\",usage_basis COLLATE \"C\",cost_kind COLLATE \"C\",cost_currency COLLATE \"C\",cost_basis COLLATE \"C\" LIMIT $2",&[&work,&((group_limit+1)as i64)])? {
        cost_groups.push(CostGroup::from_columns((
            r.get(0),
            r.get(1),
            r.get(2),
            r.get(3),
            r.get(4),
            r.get(5),
            r.get(6),
            r.get(7),
            r.get(8),
        ))?);
    }
    Ok(summary.with_groups(token_groups, cost_groups, group_limit))
}

fn pg_insight_input(
    tx: &mut postgres::Transaction<'_>,
    mut item: WorkItem,
    now: i64,
    group_limit: usize,
) -> Result<InsightInput> {
    let rows=tx.query("WITH history AS MATERIALIZED (SELECT event_seq,snapshot::jsonb AS doc FROM hub_work_versions WHERE work=$1 ORDER BY event_seq LIMIT 257) SELECT event_seq,(doc->>'updated_at')::bigint,doc->>'state',(doc->>'generation')::bigint,(doc->>'last_checkin_at')::bigint,COALESCE(doc#>'{current,source_refs}','[]'::jsonb)::text FROM history ORDER BY event_seq",&[&item.id])?;
    let mut history = Vec::with_capacity(rows.len().min(MAX_HISTORY));
    for r in rows.iter().take(MAX_HISTORY) {
        let state: String = r.get(2);
        history.push(HistoryPoint {
            seq: r.get(0),
            at: r.get(1),
            state: serde_json::from_str(&format!("\"{state}\""))
                .map_err(|e| HubError::Unavailable(e.to_string()))?,
            generation: r.get(3),
            last_checkin_at: r.get(4),
        });
    }
    let floors=tx.query_opt("SELECT event_floor_seq,snapshot_floor_seq FROM hub_work_retention WHERE provider=(SELECT provider FROM hub_work_items WHERE id=$1) AND host=(SELECT host FROM hub_work_items WHERE id=$1) AND repository=(SELECT repository FROM hub_work_items WHERE id=$1) AND repository_id IS NOT DISTINCT FROM (SELECT repository_id FROM hub_work_items WHERE id=$1)",&[&item.id])?.map(|r|(r.get::<_,i64>(0),r.get::<_,i64>(1))).unwrap_or((0,0));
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
    'history_commits: for row in rows.iter().take(MAX_HISTORY) {
        let refs: String = row.get(5);
        for source in json_value::<Vec<SourceRef>>(&refs)? {
            if let SourceRef::Commit { oid, .. } = source
                && crate::hub::insights::valid_oid(&oid)
                && seen_commits.insert(oid.clone())
            {
                checkpoint_commits.push(oid);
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
    for r in tx.query("SELECT source_commit FROM hub_work_model_usage WHERE work=$1 AND source_commit IS NOT NULL GROUP BY source_commit ORDER BY MIN(received_at),source_commit LIMIT 17",&[&item.id])? { let oid:String=r.get(0); if !commits.contains(&oid){commits.push(oid);} }
    let commits_truncated = checkpoint_overflow || commits.len() > MAX_PUBLICATIONS;
    commits.truncate(MAX_PUBLICATIONS);
    let scope = tx.query_one(
        "SELECT provider,host,repository_id FROM hub_work_items WHERE id=$1",
        &[&item.id],
    )?;
    let provider: String = scope.get(0);
    let host: String = scope.get(1);
    let repository_id: Option<i64> = scope.get(2);
    let mut publications = Vec::new();
    let mut publications_complete = !commits_truncated;
    if let Some(repository_id) = repository_id {
        let connected=tx.query_opt("SELECT r.id FROM hub_repositories r JOIN hub_connections c ON c.id=r.connection WHERE r.host=$1 AND r.repository_id=$2 AND c.provider=$3",&[&host,&repository_id,&provider])?.map(|r|r.get::<_,String>(0)).unwrap_or_default();
        for commit in &commits {
            let remaining = MAX_PUBLICATIONS.saturating_sub(publications.len());
            if remaining == 0 {
                publications_complete = false;
                break;
            }
            let found=tx.query("SELECT p.id,p.branch_state,p.pr_number,p.merge_commit,p.updated_at FROM hub_publications p JOIN hub_agent_tokens t ON t.id=p.token JOIN hub_users u ON u.id=t.owner WHERE p.commit_sha=$1 AND p.repository=t.repository AND t.repository_id=$2 AND u.provider=$3 AND u.host=$4 ORDER BY p.updated_at,p.id LIMIT $5",&[commit,&repository_id,&provider,&host,&((remaining+1)as i64)])?;
            if found.len() > remaining {
                publications_complete = false;
            }
            for row in found.into_iter().take(remaining) {
                let pr_number: Option<i64> = row.get(2);
                if pr_number.is_some() && connected.is_empty() {
                    publications_complete = false;
                }
                let mut checks = if let Some(number) = pr_number.filter(|_| !connected.is_empty()) {
                    tx.query("SELECT head_sha,state,phase,binding_digest,updated_at FROM hub_forge_checks WHERE repository=$1 AND number=$2 AND head_sha=$3 ORDER BY context LIMIT 17",&[&connected,&number,commit])?.into_iter().map(|r|RecordedCheck{head_sha:r.get(0),state:r.get(1),phase:r.get(2),binding_digest:r.get(3),observed_at:r.get(4)}).collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                if checks.len() > 16 {
                    publications_complete = false;
                    checks.truncate(16);
                }
                publications.push(PublicationEvidence {
                    publication_id: row.get(0),
                    commit: commit.clone(),
                    branch_state: row.get(1),
                    pr_number,
                    merge_commit: row.get(3),
                    observed_at: row.get(4),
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
    } else {
        publications_complete = false;
    }
    project_claim(tx, &mut item, now)?;
    let outcome_column: Option<String> = tx
        .query_one(
            "SELECT terminal_outcome FROM hub_work_items WHERE id = $1",
            &[&item.id],
        )?
        .get(0);
    let lifecycle = WorkLifecycleState::from_outcome_column(item.state, outcome_column.as_deref());
    Ok(InsightInput {
        usage: pg_usage_summary(tx, &item.id, group_limit)?,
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
    tx: &mut postgres::Transaction<'_>,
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
        wrote |= tx.execute(
            "INSERT INTO hub_contested_edits
                 (repository, token, session, path, hold, kind, outcome, observed_at,
                  resolved_at, repository_scope)
             VALUES ($1, $2, $3, $4, $5, 'notice', 'proceeded', $6, $6, $7)
             ON CONFLICT DO NOTHING",
            &[
                &who.repository,
                &token,
                &session,
                &key,
                &hold,
                &now,
                &who.scope,
            ],
        )? > 0;
    }
    if wrote {
        tx.execute(
            "DELETE FROM hub_contested_edits WHERE repository_scope = $1 AND observed_at < $2",
            &[&who.scope, &(now - RETAIN_SECONDS)],
        )?;
        tx.execute(
            "DELETE FROM hub_contested_edits WHERE (token, session, path, hold, kind) IN (
                 SELECT token, session, path, hold, kind FROM hub_contested_edits
                 WHERE token = $1 ORDER BY observed_at DESC, session, path, hold, kind
                 OFFSET $2)",
            &[&token, &MAX_ROWS_PER_TOKEN],
        )?;
    }
    Ok(())
}

/// The session asked for a file it was refused (`granted` false), or its holder granted it
/// (`granted` true). Matches the file under any hold, so a hold renewed past its cap under a new
/// id still settles the refusal. Only a grant hands the file off; an ask may still be declined.
pub(super) fn contested_settle(
    tx: &mut postgres::Transaction<'_>,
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
    tx.execute(
        "UPDATE hub_contested_edits SET outcome = $4, resolved_at = $5
         WHERE token = $1 AND session = $2 AND path = $3 AND kind = 'refusal'
           AND outcome IN ('pending', $6)",
        &[&token, &session, &key, &outcome, &now, &from],
    )?;
    Ok(())
}

/// The window's contested-edit rows with each hold as it stands now, and whether all are there.
fn contested_facts(
    tx: &mut postgres::Transaction<'_>,
    scope: &str,
    since: i64,
    until: i64,
    now: i64,
) -> Result<(Vec<crate::hub::refusal_outcomes::Observed>, bool)> {
    use crate::hub::refusal_outcomes::{MAX_READ, MAX_ROWS_PER_TOKEN, complete, observed};
    let rows = tx
        .query(
            "SELECT c.kind, c.outcome, c.observed_at,
                 EXISTS (SELECT 1 FROM hub_intent_paths p JOIN hub_intents i ON i.id = p.intent
                     WHERE p.key = c.path AND p.expires_at > $4 AND i.token =
                         (SELECT h.token FROM hub_intents h WHERE h.id = c.hold)
                       AND i.id NOT IN (SELECT s.intent FROM hub_sessions s
                         WHERE s.token = c.token AND s.session = c.session
                           AND s.intent IS NOT NULL)),
                 EXISTS (SELECT 1 FROM hub_intents i WHERE i.id = c.hold)
             FROM hub_contested_edits c
             WHERE c.repository_scope = $1 AND c.observed_at >= $2 AND c.observed_at <= $3
             ORDER BY c.observed_at, c.token, c.session, c.path, c.hold, c.kind LIMIT $5",
            &[&scope, &since, &until, &now, &(MAX_READ as i64 + 1)],
        )?
        .iter()
        .map(|r| {
            observed(
                &r.get::<_, String>(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
            )
        })
        .collect::<Vec<_>>();
    // A token at its cap pruned rows only if its oldest kept row is newer than the window start.
    let pruned: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM hub_contested_edits WHERE repository_scope = $1
                 GROUP BY token HAVING COUNT(*) >= $2 AND MIN(observed_at) > $3)",
            &[&scope, &MAX_ROWS_PER_TOKEN, &since],
        )?
        .get(0);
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
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    start: &WorkStart,
    seen: &crate::hub::duplicate_starts::Seen,
    answer: serde_json::Value,
    now: i64,
) -> Result<()> {
    use crate::hub::duplicate_starts::{MAX_ROWS_PER_TOKEN, RETAIN_SECONDS, event};
    let scope = token_scope(tx, &who.token)?;
    let inserted = tx.execute(
        "INSERT INTO hub_duplicate_starts (repository, token, session, owner, holder_work,
             holder_owner, observed_at, repository_scope)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING",
        &[
            &who.repository,
            &who.token,
            &start.session,
            &who.owner.id,
            &seen.holder_work,
            &seen.holder_owner,
            &now,
            &scope,
        ],
    )?;
    if inserted == 0 {
        return Ok(());
    }
    append(tx, &event(&who.token, seen, answer, now)?)?;
    tx.execute(
        "DELETE FROM hub_duplicate_starts WHERE repository_scope = $1 AND observed_at < $2",
        &[&scope, &(now - RETAIN_SECONDS)],
    )?;
    tx.execute(
        "DELETE FROM hub_duplicate_starts WHERE (token, session, holder_work) IN (
             SELECT token, session, holder_work FROM hub_duplicate_starts
             WHERE token = $1 ORDER BY observed_at DESC, session, holder_work
             OFFSET $2)",
        &[&who.token, &MAX_ROWS_PER_TOKEN],
    )?;
    Ok(())
}

/// The window's duplicate-start rows, each settled as it stands now, and whether all are there.
/// The asking person proceeded when, within the window, they joined or led the holder's Work,
/// created Work of their own linked to the issue, or drew a contested-edit row on a holder's file.
fn duplicate_start_facts(
    tx: &mut postgres::Transaction<'_>,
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
        .query(
            "SELECT d.observed_at, w.id IS NOT NULL,
                 EXISTS (SELECT 1 FROM hub_work_participants p
                     WHERE p.work = d.holder_work AND p.owner = d.owner
                       AND p.updated_at >= d.observed_at AND p.created_at <= d.observed_at + $4)
                 OR EXISTS (SELECT 1 FROM hub_work_items o
                     WHERE o.provider = w.provider AND o.host = w.host
                       AND o.repository = w.repository
                       AND o.repository_id IS NOT DISTINCT FROM w.repository_id
                       AND o.owner = d.owner
                       AND o.created_at BETWEEN d.observed_at AND d.observed_at + $4
                       AND lower(w.source_repository) = lower(w.repository)
                       AND (o.snapshot::jsonb #>> '{issue_link,repository_id}')
                           = w.repository_id::text
                       AND (o.snapshot::jsonb #>> '{issue_link,number}') = w.source_issue)
                 OR EXISTS (SELECT 1 FROM hub_contested_edits c
                     JOIN hub_agent_tokens t ON t.id = c.token
                     JOIN hub_intents i ON i.id = c.hold
                     WHERE t.owner = d.owner AND c.repository_scope = d.repository_scope
                       AND i.token = w.lead_token
                       AND c.observed_at BETWEEN d.observed_at AND d.observed_at + $4)
             FROM hub_duplicate_starts d LEFT JOIN hub_work_items w ON w.id = d.holder_work
             WHERE d.repository_scope = $1 AND d.observed_at >= $2 AND d.observed_at <= $3
             ORDER BY d.observed_at, d.token, d.session, d.holder_work LIMIT $5",
            &[
                &scope,
                &since,
                &until,
                &WINDOW_SECONDS,
                &(MAX_READ as i64 + 1),
            ],
        )?
        .iter()
        .map(|r| outcome(r.get(0), r.get(1), r.get(2), now))
        .collect::<Vec<_>>();
    // A token at its cap pruned rows only if its oldest kept row is newer than the window start.
    let pruned: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM hub_duplicate_starts WHERE repository_scope = $1
                 GROUP BY token HAVING COUNT(*) >= $2 AND MIN(observed_at) > $3)",
            &[&scope, &MAX_ROWS_PER_TOKEN, &since],
        )?
        .get(0);
    let complete = complete(rows.len(), since, now, pruned);
    Ok((rows.into_iter().take(MAX_READ).collect(), complete))
}

/// The hook overhead rows of sessions active in the window, and whether all are there.
fn overhead_facts(
    tx: &mut postgres::Transaction<'_>,
    scope: &str,
    since: i64,
    until: i64,
    now: i64,
) -> Result<(Vec<crate::hub::hook_overhead::SessionOverhead>, bool)> {
    use crate::hub::hook_overhead::{MAX_READ, MAX_ROWS_PER_TOKEN, SessionOverhead, complete};
    let count = |n: i64| u64::try_from(n).unwrap_or_default();
    let rows = tx
        .query(
            "SELECT session, agent, hub_calls, injected_start, injected_refusal, injected_other,
                 client_calls, client_ms_total, client_ms_max, client_timeouts,
                 client_failed_open, first_at, updated_at
             FROM hub_hook_overhead
             WHERE repository_scope = $1 AND updated_at >= $2 AND first_at <= $3
             ORDER BY updated_at DESC, token, session, agent LIMIT $4",
            &[&scope, &since, &until, &(MAX_READ as i64 + 1)],
        )?
        .iter()
        .map(|r| SessionOverhead {
            session: r.get(0),
            agent: r.get(1),
            hub_calls: count(r.get(2)),
            injected_start: count(r.get(3)),
            injected_refusal: count(r.get(4)),
            injected_other: count(r.get(5)),
            client_calls: count(r.get(6)),
            client_ms_total: count(r.get(7)),
            client_ms_max: count(r.get(8)),
            client_timeouts: count(r.get(9)),
            client_failed_open: count(r.get(10)),
            first_at: r.get(11),
            updated_at: r.get(12),
        })
        .collect::<Vec<_>>();
    // A token at its cap pruned rows only if its oldest kept row is newer than the window start.
    let pruned: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM hub_hook_overhead WHERE repository_scope = $1
                 GROUP BY token HAVING COUNT(*) >= $2 AND MIN(updated_at) > $3)",
            &[&scope, &MAX_ROWS_PER_TOKEN, &since],
        )?
        .get(0);
    // Calls this process dropped, or has not written yet, are missing from the rows.
    let complete = complete(rows.len(), since, now, pruned)
        && crate::hub::hook_overhead::all_written(scope, since, until);
    Ok((rows.into_iter().take(MAX_READ).collect(), complete))
}

impl PgStore {
    pub(super) fn record_refusal(&self, refusal: &Refusal) -> Result<()> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            tx.execute(
                "INSERT INTO hub_sign_in_refusals
                     (provider, host, forge_user_id, login, reason, via, at, count)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 1)
                 ON CONFLICT (provider, host, forge_user_id, reason) DO UPDATE SET
                     login = excluded.login, via = excluded.via, at = excluded.at,
                     count = hub_sign_in_refusals.count + 1",
                &[
                    &refusal.provider,
                    &refusal.host,
                    &refusal.forge_user_id,
                    &refusal.login,
                    &refusal.reason,
                    &refusal.via,
                    &refusal.at,
                ],
            )?;
            tx.execute(
                "DELETE FROM hub_sign_in_refusals WHERE at <= $1",
                &[&(refusal.at - REFUSAL_SECONDS)],
            )?;
            tx.execute(
                "DELETE FROM hub_sign_in_refusals WHERE (provider, host, forge_user_id, reason) NOT IN
                     (SELECT provider, host, forge_user_id, reason FROM hub_sign_in_refusals
                      ORDER BY at DESC, provider, host, forge_user_id, reason LIMIT $1)",
                &[&MAX_REFUSALS],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub(super) fn refusals(&self, now: i64) -> Result<Vec<Refusal>> {
        self.run(true, |client| {
            let rows = client.query(
                "SELECT provider, host, forge_user_id, login, reason, via, at, count
                 FROM hub_sign_in_refusals WHERE at > $1
                 ORDER BY at DESC, provider, host, forge_user_id, reason LIMIT $2",
                &[&(now - REFUSAL_SECONDS), &MAX_REFUSALS],
            )?;
            Ok(rows
                .iter()
                .map(|row| Refusal {
                    provider: row.get(0),
                    host: row.get(1),
                    forge_user_id: row.get(2),
                    login: row.get(3),
                    reason: row.get(4),
                    via: row.get(5),
                    at: row.get(6),
                    count: row.get(7),
                })
                .collect())
        })
    }

    pub(super) fn record_capacity_refusal(&self, refusal: &CapacityRefusal) -> Result<()> {
        let r = &refusal.repository;
        let key = r.repository_id.unwrap_or(-1);
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            tx.execute(
                "INSERT INTO hub_capacity_refusals
                     (provider, host, repository, repository_key, limit_kind, at, count)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (provider, host, repository, repository_key, limit_kind) DO UPDATE SET
                     at = GREATEST(hub_capacity_refusals.at, excluded.at),
                     count = hub_capacity_refusals.count + excluded.count",
                &[
                    &r.provider,
                    &r.host,
                    &r.repository,
                    &key,
                    &refusal.limit.as_str(),
                    &refusal.at,
                    &refusal.count,
                ],
            )?;
            tx.execute(
                "DELETE FROM hub_capacity_refusals WHERE at <= $1",
                &[&(refusal.at - capacity::RETAIN_SECONDS)],
            )?;
            tx.execute(
                "DELETE FROM hub_capacity_refusals
                 WHERE (provider, host, repository, repository_key, limit_kind) NOT IN
                     (SELECT provider, host, repository, repository_key, limit_kind
                      FROM hub_capacity_refusals
                      ORDER BY at DESC, provider, host, repository, repository_key, limit_kind
                      LIMIT $1)",
                &[&capacity::MAX_REFUSALS],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub(super) fn capacity_refusals(&self, now: i64) -> Result<Vec<CapacityRefusal>> {
        self.run(true, |client| {
            let rows = client.query(
                "SELECT provider, host, repository, repository_key, limit_kind, at, count
                 FROM hub_capacity_refusals WHERE at > $1
                 ORDER BY at DESC, provider, host, repository, repository_key, limit_kind
                 LIMIT $2",
                &[&(now - capacity::RETAIN_SECONDS), &capacity::MAX_REFUSALS],
            )?;
            // A limit this binary does not know (a newer Hub wrote it) is left out.
            Ok(rows
                .iter()
                .filter_map(|row| {
                    Some(CapacityRefusal {
                        limit: CapacityLimit::parse(row.get::<_, &str>(4))?,
                        repository: CapacityRepository {
                            provider: row.get(0),
                            host: row.get(1),
                            repository: row.get(2),
                            repository_id: Some(row.get::<_, i64>(3)).filter(|id| *id >= 0),
                        },
                        at: row.get(5),
                        count: row.get(6),
                    })
                })
                .collect())
        })
    }

    pub(super) fn repository_usage(&self, now: i64) -> Result<Vec<RepositoryUsage>> {
        self.run(true, |client| {
            let rows = client.query(
                "SELECT r.full_name, r.host, r.connection,
                        COUNT(DISTINCT CASE WHEN u.host = r.host THEN t.device_id END),
                        COUNT(CASE WHEN u.host = r.host THEN t.id END), r.id
                 FROM hub_repositories r
                 LEFT JOIN hub_agent_tokens t ON t.repository = r.full_name
                     AND NOT t.revoked AND t.expires_at > $1 AND NOT t.read_only
                 LEFT JOIN hub_users u ON u.id = t.owner
                 GROUP BY r.id, r.full_name, r.host, r.connection
                 ORDER BY r.full_name, r.host LIMIT $2",
                &[&now, &LIST_LIMIT],
            )?;
            Ok(rows
                .iter()
                .map(|row| RepositoryUsage {
                    full_name: row.get(0),
                    host: row.get(1),
                    connection: row.get(2),
                    devices: row.get(3),
                    agent_tokens: row.get(4),
                    id: row.get(5),
                })
                .collect())
        })
    }

    pub(super) fn value_scope(
        &self,
        token: &str,
        now: i64,
    ) -> Result<crate::hub::value_metrics::ValueScope> {
        let who = self.run(false, |client| {
            let mut tx = client.transaction()?;
            work_who(&mut tx, token, now)
        })?;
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
        let who = self.run(false, |client| {
            let mut tx = client.transaction()?;
            work_who(&mut tx, token, now)
        })?;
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
        self.run(false,|client|{let mut tx=client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).start()?;
        if !who.token_id.is_empty(){let live=work_who(&mut tx,&who.token_id,now)?;if live.repository!=who.repository || live.repository_id!=who.repository_id || live.owner.id!=who.owner.id{return Err(HubError::Unauthorized);}}
        let adoption_scope=resolved_scope(&mut tx,&who.owner.identity.host,&who.repository,who.repository_id)?;
        let lock:Option<String>=tx.query_opt("SELECT lock_json FROM hub_skill_adoptions WHERE repository_scope=$1",&[&adoption_scope])?.map(|r|r.get(0));
        let current_configuration=configuration(lock.as_deref());
        let scope=ValueScope{provider:who.owner.identity.provider.clone(),host:who.owner.identity.host.clone(),repository:who.repository.clone(),repository_id:who.repository_id};
        let provider=&scope.provider;let host=&scope.host;let repository=&scope.repository;let repository_id=&scope.repository_id;
        let cap=(MAX_FACTS+1) as i64;let work_id=query.work_id.as_deref();
        let own_request_limit=MAX_OBSERVATIONS as i64;let usage_limit=if work_id.is_some(){MAX_OBSERVATIONS}else{MAX_FACTS};let usage_cap=(usage_limit+1) as i64;
        let usage_rows=tx.query("SELECT u.request,u.work,COALESCE(u.occurred_at,u.received_at),t.owner FROM hub_work_model_usage u JOIN hub_work_items w ON w.id=u.work JOIN hub_agent_tokens t ON t.id=u.author_token WHERE w.provider=$1 AND w.host=$2 AND w.repository=$3 AND w.repository_id IS NOT DISTINCT FROM $4 AND ($5::text IS NULL OR u.work=$5) AND COALESCE(u.occurred_at,u.received_at)>=$6 AND COALESCE(u.occurred_at,u.received_at)<=$7 ORDER BY COALESCE(u.occurred_at,u.received_at) DESC,u.work DESC,u.observation_id DESC LIMIT $8",&[&provider,&host,&repository,&repository_id,&work_id,&since,&until,&usage_cap])?.iter().map(|r|(r.get::<_,String>(0),r.get::<_,String>(1),r.get::<_,i64>(2),r.get::<_,String>(3))).collect::<Vec<_>>();
        let mut complete=usage_rows.len()<=usage_limit;
        let usage=usage_rows.into_iter().take(usage_limit).map(|(s,work,at,owner)|Ok(ValueUsage{owner,work,at,request:json_value::<UsageRecord>(&s)?})).collect::<Result<Vec<_>>>()?;
        // Membership scans retained history only for this authorized Work's bounded in-window request identities.
        // The outer history has no time bound; relevant metadata cap hits still fail closed.
        let membership_rows=if work_id.is_some(){tx.query("SELECT u.work,u.model_provider,u.request::jsonb->>'provider_request_id' FROM hub_work_model_usage u JOIN hub_work_items w ON w.id=u.work WHERE w.provider=$1 AND w.host=$2 AND w.repository=$3 AND w.repository_id IS NOT DISTINCT FROM $4 AND (u.model_provider,u.request::jsonb->>'provider_request_id') IN (SELECT own.model_provider,own.request::jsonb->>'provider_request_id' FROM hub_work_model_usage own JOIN hub_work_items subject ON subject.id=own.work WHERE subject.provider=$1 AND subject.host=$2 AND subject.repository=$3 AND subject.repository_id IS NOT DISTINCT FROM $4 AND own.work=$5 AND COALESCE(own.occurred_at,own.received_at)>=$6 AND COALESCE(own.occurred_at,own.received_at)<=$7 AND own.request::jsonb->>'measurement_scope'='request' AND own.request::jsonb->>'provider_request_id' IS NOT NULL ORDER BY COALESCE(own.occurred_at,own.received_at) DESC,own.observation_id DESC LIMIT $9) LIMIT $8",&[&provider,&host,&repository,&repository_id,&work_id,&since,&until,&cap,&own_request_limit])?.iter().map(|r|(r.get::<_,String>(0),r.get::<_,String>(1),r.get::<_,String>(2))).collect::<Vec<_>>()}else{Vec::new()};
        let request_membership_complete=membership_rows.len()<=MAX_FACTS;
        let mut request_membership:BTreeMap<String,BTreeSet<String>>=BTreeMap::new();
        for (work,provider,request) in membership_rows.into_iter().take(MAX_FACTS){request_membership.entry(identity(&[&provider,&request])).or_default().insert(work);}
        let key=repository_id.unwrap_or(-1);
        let observation_rows=tx.query("SELECT seq,payload,observed_at FROM hub_value_observations WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_key=$4 AND ($5::text IS NULL OR payload::jsonb->>'work_id'=$5 OR (payload::jsonb->>'kind'='issue' AND payload::jsonb->>'state'='resolved' AND payload::jsonb->>'identity' IN (SELECT payload::jsonb->>'identity' FROM hub_value_observations WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_key=$4 AND payload::jsonb->>'work_id'=$5 AND payload::jsonb->>'state'='unresolved'))) AND observed_at<=$6 ORDER BY seq DESC LIMIT $7",&[&provider,&host,&repository,&key,&work_id,&until,&cap])?.iter().map(|r|(r.get::<_,i64>(0),r.get::<_,String>(1),r.get::<_,i64>(2))).collect::<Vec<_>>();
        complete &= observation_rows.len()<=MAX_FACTS;
        let mut observations=observation_rows.into_iter().take(MAX_FACTS).map(|(sequence,s,at)|Ok(StoredValueObservation{sequence,at,observation:json_value::<ValueObservation>(&s)?})).collect::<Result<Vec<_>>>()?;
        observations.sort_by_key(|o|o.sequence);
        let namespace=repository_namespace(repository,*repository_id);
        let token=(!who.token_id.is_empty()).then_some(who.token_id.as_str());
        let delivery_rows=tx.query("SELECT id,created_at,acknowledged,page,COALESCE(subscriber_token,'human') FROM hub_catchup_deliveries WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_key=$4 AND created_at>=$5 AND created_at<=$6 AND owner=$7 AND ($8::text IS NULL OR subscriber_token=$8) ORDER BY created_at DESC,id DESC LIMIT $9",&[&provider,&host,&namespace,&key,&since,&until,&who.owner.id,&token,&cap])?.iter().map(|r|(r.get::<_,String>(0),r.get::<_,i64>(1),r.get::<_,bool>(2),r.get::<_,String>(3),r.get::<_,String>(4))).collect::<Vec<_>>();
        complete &= delivery_rows.len()<=MAX_FACTS;
        let deliveries=delivery_rows.into_iter().take(MAX_FACTS).map(|(id,at,ack,s,namespace)|Ok(ValueDelivery{token_namespace:identity(&[&namespace]),id,at,acknowledged:ack,page:json_value::<CatchupPage>(&s)?})).collect::<Result<Vec<_>>>()?;
        let merge_rows=tx.query("SELECT id,observed_at,head_commit,merge_commit,source,pull_number FROM hub_catchup_merges WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_key=$4 AND observed_at>=$5 AND observed_at<=$6 ORDER BY seq DESC LIMIT $7",&[&provider,&host,&namespace,&key,&since,&until,&cap])?.iter().map(|r|(r.get::<_,String>(0),r.get::<_,i64>(1),r.get::<_,String>(2),r.get::<_,String>(3),r.get::<_,String>(4),r.get::<_,i64>(5))).collect::<Vec<_>>();
        complete &= merge_rows.len()<=MAX_FACTS;
        let merges=merge_rows.into_iter().take(MAX_FACTS).map(|(id,at,head,merge_commit,source,pull_number)|ValueMerge{id,at,head,merge_commit,source,pull_number}).collect::<Vec<_>>();
        let handoff_rows=tx.query("SELECT resp.id,resp.request,resp.target_work,resp.target_generation,r.proposed_work,resp.source_revision,resp.released_paths,resp.created_at,resp.pickup_state,resp.pickup_at FROM hub_coordination_responses resp JOIN hub_coordination_requests r ON r.id=resp.request WHERE r.provider=$1 AND r.host=$2 AND r.repository=$3 AND r.repository_id IS NOT DISTINCT FROM $4 AND resp.source_revision IS NOT NULL AND ($5::text IS NULL OR resp.target_work=$5 OR r.proposed_work=$5) AND ($5::text IS NOT NULL OR COALESCE(resp.pickup_at,resp.created_at)>=$6) AND resp.created_at<=$7 ORDER BY COALESCE(resp.pickup_at,resp.created_at) DESC,resp.event_seq DESC LIMIT $8",&[&provider,&host,&repository,&repository_id,&work_id,&since,&until,&cap])?.iter().map(|r|(r.get::<_,String>(0),r.get::<_,String>(1),r.get::<_,String>(2),r.get::<_,i64>(3),r.get::<_,Option<String>>(4),r.get::<_,String>(5),r.get::<_,Option<String>>(6),r.get::<_,i64>(7),r.get::<_,Option<String>>(8),r.get::<_,Option<i64>>(9))).collect::<Vec<_>>();
        let handoffs_complete=handoff_rows.len()<=MAX_FACTS;
        let handoffs=handoff_rows.into_iter().take(MAX_FACTS).map(|(response_id,request_id,holder_work_id,holder_generation,waiter_work_id,source_revision,released_paths,created_at,pickup_state,pickup_at)|Ok(ValueHandoff{response_id,request_id,holder_work_id,holder_generation,waiter_work_id,source_revision,released_paths:released_paths.as_deref().map(json_value::<Vec<String>>).transpose()?.unwrap_or_default(),created_at,pickup:crate::hub::coordination::ResponsePickup::stored(pickup_state,pickup_at)?})).collect::<Result<Vec<_>>>()?;
        let merge_heads=merges.iter().map(|merge|merge.head.clone()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        // Only the eligible cohort and bounded source references need current metadata.
        // Unrelated finished history must not consume the Work metadata cap.
        let referenced_work_ids=observations.iter().filter_map(|stored|stored.observation.work_id.clone())
            .chain(usage.iter().map(|usage|usage.work.clone()))
            .chain(deliveries.iter().flat_map(|delivery|delivery.page.work_events.iter().map(|event|event.work_id.clone())))
            .collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        let work_rows=tx.query("SELECT w.snapshot FROM hub_work_items w WHERE w.provider=$1 AND w.host=$2 AND w.repository=$3 AND w.repository_id IS NOT DISTINCT FROM $4 AND (($5::text IS NOT NULL AND w.id=$5) OR ($5::text IS NULL AND w.created_at<=$6 AND ((w.updated_at>=$8 AND w.updated_at<=$6) OR w.state<>'finished' OR w.id=ANY($9::text[]) OR EXISTS (SELECT 1 FROM jsonb_array_elements(COALESCE(w.snapshot::jsonb->'current'->'source_refs','[]'::jsonb)) ref WHERE ref->>'kind'='commit' AND ref->>'oid'=ANY($10::text[]))))) ORDER BY w.updated_at DESC,w.id DESC LIMIT $7",&[&provider,&host,&repository,&repository_id,&work_id,&until,&cap,&since,&referenced_work_ids,&merge_heads])?.iter().map(|r|(r.get::<_,String>(0),)).collect::<Vec<_>>();
        if work_id.is_some() && work_rows.is_empty() && !who.token_id.is_empty(){return Err(HubError::Invalid("unknown Work in value metrics scope".into()));}
        complete &= work_rows.len()<=MAX_FACTS;
        let works=work_rows.into_iter().take(MAX_FACTS).map(|(s,)|json_value::<WorkItem>(&s)).collect::<Result<Vec<_>>>()?;
        let gap_rows=tx.query("SELECT g.rejected FROM hub_value_capture_gaps g JOIN hub_work_items w ON w.id=g.work WHERE w.provider=$1 AND w.host=$2 AND w.repository=$3 AND w.repository_id IS NOT DISTINCT FROM $4",&[&provider,&host,&repository,&repository_id])?.iter().map(|r|(r.get::<_,i64>(0),)).collect::<Vec<_>>();
        let cap_rejections=gap_rows.into_iter().filter(|(n,)|*n>0).count();
        let pruning_rows=tx.query("SELECT first_pruned_at,last_pruned_at FROM hub_value_delivery_pruning WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_key=$4",&[&provider,&host,&namespace,&key])?.iter().map(|r|(r.get::<_,i64>(0),r.get::<_,i64>(1))).collect::<Vec<_>>();
        let delivery_pruned_range=pruning_rows.into_iter().next();
        let capture_failures=capture_failed(&scope);
        let context_population=if token.is_some(){"calling repository token's structured catch-up deliveries"}else{"signed-in owner's own structured catch-up deliveries"}.into();
        let rows_scope=resolved_scope(&mut tx,&scope.host,&scope.repository,scope.repository_id)?;
        let (contested,contested_complete)=contested_facts(&mut tx,&rows_scope,since,until,now)?;
        let (duplicate_starts,duplicate_starts_complete)=duplicate_start_facts(&mut tx,&rows_scope,since,until,now)?;
        let (overhead,overhead_complete)=overhead_facts(&mut tx,&rows_scope,since,until,now)?;
        tx.commit()?;
        Ok(ValueFacts{scope,current_configuration,works,usage,deliveries,observations,merges,handoffs,handoffs_complete,capture_failures,delivery_retained_from:Some(now.saturating_sub(86400)),cap_rejections,complete,request_membership,request_membership_complete,delivery_pruned_range,context_population,contested,contested_complete,duplicate_starts,duplicate_starts_complete,overhead,overhead_complete})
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
        self.run(true, |client| { let mut tx=client.transaction()?; let who=work_who(&mut tx,token,now)?;
        if who.read_only {return Err(HubError::Unauthorized);}
        lock_work_repository_shared(&mut tx,&who.owner.identity.provider,&who.owner.identity.host,&who.repository,who.repository_id)?;
        tx.execute("SELECT pg_advisory_xact_lock(hashtextextended($1,0))",&[&format!("value-observations:{}:{}:{}:{}",who.owner.identity.provider,who.owner.identity.host,who.repository,who.repository_id.unwrap_or(-1))])?;
        let changed=tx.execute("INSERT INTO hub_value_observations(provider,host,repository,repository_key,observation_id,payload,observed_at) SELECT $1,$2,$3,$4,$5,$6,$7 WHERE (SELECT COUNT(*) FROM hub_value_observations WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_key=$4)<10000 ON CONFLICT DO NOTHING",&[&who.owner.identity.provider,&who.owner.identity.host,&who.repository,&who.repository_id.unwrap_or(-1),&id,&payload,&now])?;
        if changed==0 {let exists:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM hub_value_observations WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_key=$4 AND observation_id=$5)",&[&who.owner.identity.provider,&who.owner.identity.host,&who.repository,&who.repository_id.unwrap_or(-1),&id])?.get(0);if !exists{return Err(HubError::Unavailable("value observation capacity reached".into()));}}
        tx.commit()?; Ok(()) })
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
        let values = [
            count(sample.injected_start),
            count(sample.injected_refusal),
            count(sample.injected_other),
            count(client.calls),
            count(client.ms_total),
            count(client.ms_max),
            count(client.timeouts),
            count(client.failed_open),
            count(sample.hub_calls),
        ];
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let scope = token_scope(&mut tx, token)?;
            let new: bool = tx
                .query_one(
                    "INSERT INTO hub_hook_overhead AS o (repository, token, session, agent,
                         hub_calls, injected_start, injected_refusal, injected_other,
                         client_calls, client_ms_total, client_ms_max, client_timeouts,
                         client_failed_open, first_at, updated_at, repository_scope)
                     VALUES ($1, $2, $3, $4, $14, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13,
                         $15)
                     ON CONFLICT (token, session, agent) DO UPDATE SET
                         repository = excluded.repository,
                         repository_scope = excluded.repository_scope,
                         hub_calls = o.hub_calls + excluded.hub_calls,
                         injected_start = o.injected_start + excluded.injected_start,
                         injected_refusal = o.injected_refusal + excluded.injected_refusal,
                         injected_other = o.injected_other + excluded.injected_other,
                         client_calls = o.client_calls + excluded.client_calls,
                         client_ms_total = o.client_ms_total + excluded.client_ms_total,
                         client_ms_max = GREATEST(o.client_ms_max, excluded.client_ms_max),
                         client_timeouts = o.client_timeouts + excluded.client_timeouts,
                         client_failed_open = o.client_failed_open + excluded.client_failed_open,
                         updated_at = excluded.updated_at
                     RETURNING o.first_at = o.updated_at",
                    &[
                        &repository,
                        &token,
                        &sample.session,
                        &sample.agent,
                        &values[0],
                        &values[1],
                        &values[2],
                        &values[3],
                        &values[4],
                        &values[5],
                        &values[6],
                        &values[7],
                        &now,
                        &values[8],
                        &scope,
                    ],
                )?
                .get(0);
            // A new row is the only write that can grow the table, so only it prunes.
            if new {
                tx.execute(
                    "DELETE FROM hub_hook_overhead WHERE repository_scope = $1 AND updated_at < $2",
                    &[&scope, &(now - RETAIN_SECONDS)],
                )?;
                tx.execute(
                    "DELETE FROM hub_hook_overhead WHERE (token, session, agent) IN (
                         SELECT token, session, agent FROM hub_hook_overhead
                         WHERE token = $1 ORDER BY updated_at DESC, session, agent
                         OFFSET $2)",
                    &[&token, &MAX_ROWS_PER_TOKEN],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub(super) fn digest_contested_notices(
        &self,
        who: &Principal,
        since: i64,
        until: i64,
        limit: usize,
    ) -> Result<(Vec<ContestedNoticeRow>, bool)> {
        use crate::hub::refusal_outcomes::MAX_ROWS_PER_TOKEN;
        let cap = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        self.run(true, |client| {
            let mut tx = client.transaction()?;
            let scope = resolved_scope(
                &mut tx,
                &who.owner.identity.host,
                &who.repository,
                who.repository_id,
            )?;
            let rows = tx
                .query(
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
                      WHERE c.repository_scope = $1
                        AND c.kind = 'notice'
                        AND c.observed_at >= $2
                        AND c.observed_at <= $3
                      ORDER BY c.observed_at DESC, c.token, c.session, c.path, c.hold
                      LIMIT $4",
                    &[&scope, &since, &until, &cap],
                )?
                .into_iter()
                .map(|row| ContestedNoticeRow {
                    observed_at: row.get(0),
                    editor_owner: row.get(1),
                    path: row.get(2),
                    holder_owner: row.get(3),
                    holder_started_at: row.get(4),
                })
                .collect();
            let pruned: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM hub_contested_edits WHERE repository_scope = $1
                         GROUP BY token HAVING COUNT(*) >= $2 AND MIN(observed_at) > $3)",
                    &[&scope, &MAX_ROWS_PER_TOKEN, &since],
                )?
                .get(0);
            tx.commit()?;
            Ok((rows, pruned))
        })
    }

    pub(super) fn work_usage(
        &self,
        token: &str,
        usage: &UsageRecord,
        now: i64,
    ) -> Result<UsageReceipt> {
        usage.validate()?;
        let request = json_string(usage)?;
        self.run(false,|client|{let mut tx=client.transaction()?;let who=work_who(&mut tx,token,now)?;if who.read_only{return Err(HubError::Unauthorized);} lock_work_capacity(&mut tx,&who)?;
            let item=scoped_work(&mut tx,&who,&usage.work_id,now,true)?.ok_or_else(||HubError::Invalid("unknown work".into()))?;
            if let Some(r)=tx.query_opt("SELECT author_token,request,received_at FROM hub_work_model_usage WHERE work=$1 AND observation_id=$2",&[&usage.work_id,&usage.observation_id])? {let author:String=r.get(0);let existing:String=r.get(1);let received:i64=r.get(2);if author==token&&existing==request{tx.commit()?;return Ok(UsageReceipt{work_id:usage.work_id.clone(),observation_id:usage.observation_id.clone(),received_at:received,replayed:true});}return Err(HubError::Invalid("observation_id is already used by different usage".into()));}
            usage.validate_replay_window(now)?;
            let authorized=if item.state==WorkState::Finished{item.lead_token==token&&item.lead_session==usage.session&&item.generation==usage.generation}else{item.generation==usage.generation&&tx.query_opt("SELECT 1 FROM hub_work_participants WHERE work=$1 AND token=$2 AND session=$3 AND generation=$4",&[&usage.work_id,&token,&usage.session,&usage.generation])?.is_some()};if !authorized{return Err(HubError::Invalid("usage author is not a current work participant".into()));}
            let count:i64=tx.query_one("SELECT COUNT(*)::bigint FROM hub_work_model_usage WHERE work=$1",&[&usage.work_id])?.get(0);if count>=MAX_OBSERVATIONS as i64{
                tx.execute("INSERT INTO hub_value_capture_gaps(work,kind,rejected,updated_at) VALUES($1,'usage_cap',1,$2) ON CONFLICT(work,kind) DO UPDATE SET rejected=LEAST(hub_value_capture_gaps.rejected+1,1000000000),updated_at=excluded.updated_at",&[&usage.work_id,&now])?;
                tx.commit()?;
                return Err(HubError::Invalid("work has reached the usage observation limit".into()));}
            let phase=enum_name(&usage.phase)?;let outcome=enum_name(&usage.outcome)?;let basis=enum_name(&usage.usage_basis)?;let cost_kind=usage.cost.as_ref().map(|c|enum_name(&c.kind)).transpose()?;let currency=usage.cost.as_ref().map(|c|c.currency.as_str());let amount=usage.cost.as_ref().map(|c|c.amount_micros);let cost_basis=usage.cost.as_ref().map(|c|c.basis.as_str());
            tx.execute("INSERT INTO hub_work_model_usage (work,observation_id,author_token,request,generation,session,phase,outcome,agent,model_provider,model,usage_basis,source_commit,input_tokens,output_tokens,cost_kind,cost_currency,cost_amount_micros,cost_basis,received_at,occurred_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21)",&[&usage.work_id,&usage.observation_id,&token,&request,&usage.generation,&usage.session,&phase,&outcome,&usage.agent,&usage.provider,&usage.model,&basis,&usage.source_commit,&usage.input_tokens,&usage.output_tokens,&cost_kind,&currency,&amount,&cost_basis,&now,&usage.occurred_at])?;
            adjust_work_payload_capacity(&mut tx,&who,work_payload_row_bytes(request.len())?,now)?;tx.commit()?;Ok(UsageReceipt{work_id:usage.work_id.clone(),observation_id:usage.observation_id.clone(),received_at:now,replayed:false})})
    }

    pub(super) fn work_usage_reports(
        &self,
        token: &str,
        id: &str,
        query: &UsageReportQuery,
        now: i64,
    ) -> Result<Option<UsageReportPage>> {
        query.validate()?;
        self.run(true, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            let Some(item) = scoped_work(&mut tx, &who, id, now, false)? else {
                tx.commit()?;
                return Ok(None);
            };
            let rows = tx.query(
                "SELECT request,received_at FROM hub_work_model_usage WHERE work=$1
                  ORDER BY received_at,observation_id COLLATE \"C\" LIMIT $2 OFFSET $3",
                &[&item.id, &((query.limit + 1) as i64), &(query.after as i64)],
            )?;
            tx.commit()?;
            let items = rows
                .iter()
                .map(|r| {
                    let request: String = r.get(0);
                    Ok(UsageReport::stored(json_value(&request)?, r.get(1)))
                })
                .collect::<Result<_>>()?;
            Ok(Some(UsageReportPage::of(item.id, query, items, now)))
        })
    }

    pub(super) fn work_insight(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<WorkInsight>> {
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            let who = work_who(&mut tx, token, now)?;
            let Some(item) = scoped_work(&mut tx, &who, id, now, false)? else {
                tx.commit()?;
                return Ok(None);
            };
            let insight = crate::hub::insights::project(pg_insight_input(
                &mut tx,
                item,
                now,
                MAX_OBSERVATIONS,
            )?);
            tx.commit()?;
            Ok(Some(insight))
        })
    }

    pub(super) fn work_insights(
        &self,
        token: &str,
        query: &InsightQuery,
        now: i64,
    ) -> Result<InsightPage> {
        let (since, until) = query.window(now)?;
        self.run(true, |client| {
            let mut tx=client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).start()?;
            let who=work_who(&mut tx,token,now)?;
            let through=query.through.unwrap_or(tx.query_one("SELECT COALESCE(MAX(seq),0)::bigint FROM hub_events",&[])?.get(0));
            let cursor=query.after.as_ref().map(|v|InsightCursor::decode(v,since,until,through)).transpose()?;
            let after_at=cursor.as_ref().map(|c|c.created_at); let after_id=cursor.as_ref().map(|c|c.id.as_str());
            let rows=tx.query("SELECT snapshot FROM hub_work_items WHERE provider=$1 AND host=$2 AND repository=$3 AND repository_id IS NOT DISTINCT FROM $4 AND created_at>=$5 AND created_at<=$6 AND (created_seq IS NULL OR created_seq<=0 OR created_seq<=$7) AND ($8::bigint IS NULL OR created_at>$8 OR (created_at=$8 AND id>$9)) ORDER BY created_at,id LIMIT $10",&[&who.owner.identity.provider,&who.owner.identity.host,&who.repository,&who.repository_id,&since,&until,&through,&after_at,&after_id,&((query.limit+1)as i64)])?;
            let complete=rows.len()<=query.limit; let mut items=Vec::new();
            for r in rows.iter().take(query.limit) { let snapshot:String=r.get(0); let item:WorkItem=json_value(&snapshot)?; items.push(crate::hub::insights::project(pg_insight_input(&mut tx,item,now,20)?)); }
            let next_after=if complete{None}else{items.last().map(|i|InsightCursor{since,until,through,created_at:i.created_at,id:i.work_id.clone()}.encode())};
            tx.commit()?; Ok(InsightPage{version:1,as_of:now,since,until,through,next_after,complete,items})
        })
    }
}
