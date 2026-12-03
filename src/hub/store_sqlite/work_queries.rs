use super::*;

pub(super) fn project_claim(tx: &Transaction<'_>, item: &mut WorkItem, now: i64) -> Result<()> {
    if now < item.last_checkin_at {
        item.claim_status = ClaimStatus::Unknown;
        return Ok(());
    }
    let active = tx
        .query_row(
            "SELECT 1 FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
             WHERE t.id = ?1 AND t.revoked = 0 AND t.expires_at > ?2 AND u.disabled = 0 AND NOT EXISTS (
                 SELECT 1 FROM hub_repositories r JOIN hub_connections c ON c.id = r.connection
                 WHERE c.provider = u.provider AND r.host = u.host
                   AND r.repository_id = t.repository_id AND r.full_name <> t.repository
             )",
            params![item.lead_token, now],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    item.claim_status = claim_status(item.last_checkin_at, active, now);
    Ok(())
}

/// `project_claim` for many items with one token lookup.
pub(super) fn project_claims(tx: &Transaction<'_>, items: &mut [WorkItem], now: i64) -> Result<()> {
    let leads = items
        .iter()
        .map(|item| item.lead_token.as_str())
        .collect::<BTreeSet<_>>();
    let mut statement = tx.prepare(
        "SELECT t.id FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
         WHERE t.id IN (SELECT value FROM json_each(?1))
           AND t.revoked = 0 AND t.expires_at > ?2 AND u.disabled = 0",
    )?;
    let active = statement
        .query_map(params![json_string(&leads)?, now], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    for item in items {
        let valid = active.contains(&item.lead_token);
        item.claim_status = claim_status(item.last_checkin_at, valid, now);
    }
    Ok(())
}

/// Who stated the outcome of finished Work, from its latest terminal event. Unknown when that
/// event was compacted away.
fn terminal_provenance(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<work_transition::OutcomeProvenance> {
    let latest: Option<(String, String)> = tx
        .query_row(
            "SELECT kind, data FROM hub_events
             WHERE subject = ?1 AND kind IN ('work_checkpoint', 'work_transition')
               AND NOT (kind = 'work_transition'
                        AND json_extract(data, '$.transition') = 'prune_participants')
             ORDER BY seq DESC LIMIT 1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(latest.map_or(
        work_transition::OutcomeProvenance::Unknown,
        |(kind, data)| work_transition::provenance_from_event(&kind, &data),
    ))
}

pub(super) fn scoped_work(
    tx: &Transaction<'_>,
    who: &WorkWho,
    id: &str,
    now: i64,
) -> Result<Option<WorkItem>> {
    let snapshot: Option<String> = tx
        .query_row(
            "SELECT snapshot FROM hub_work_items
             WHERE id = ?1 AND provider = ?2 AND host = ?3 AND repository = ?4
               AND repository_id IS ?5",
            params![
                id,
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id
            ],
            |row| row.get(0),
        )
        .optional()?;
    snapshot
        .map(|snapshot| {
            let mut item: WorkItem = json_value(&snapshot)?;
            project_claim(tx, &mut item, now)?;
            Ok(item)
        })
        .transpose()
}

pub(super) fn relation_targets(tx: &Transaction<'_>, who: &WorkWho, ids: &[String]) -> Result<()> {
    for id in ids {
        if scoped_work(tx, who, id, 0)?.is_none() {
            return Err(HubError::Invalid(format!(
                "related work {id} is outside the repository or unknown"
            )));
        }
    }
    Ok(())
}

/// The operational rows of the repository's Work: `ids` when given, otherwise every Work that
/// holds a reservation, ordered by id and bounded to `MAX_OPERATIONAL_WORK`; true when more
/// matched.
fn operational_rows(
    tx: &Transaction<'_>,
    who: &WorkWho,
    ids: Option<&[String]>,
    now: i64,
) -> Result<(Vec<OperationalRow>, bool)> {
    let catchup_repository = repository_namespace(&who.repository, who.repository_id);
    let catchup_key = catchup_repository_key(who.repository_id);
    let settled = settled_work_sql("w", "w.state", "w.branch", "w.snapshot", [1, 2, 5, 6, 7]);
    let filter = if ids.is_some() {
        "w.id IN (SELECT value FROM json_each(?8))"
    } else {
        "w.reservation_basis IS NOT NULL"
    };
    let sql = format!(
        "SELECT w.snapshot, w.terminal_outcome, w.reservation_basis, {settled},
                w.reservation_renewed_at, w.reservation_expires_at,
                s.via, s.tool_activity_at IS NOT NULL, w.reservation_grace_at
         FROM hub_work_items w
         LEFT JOIN hub_sessions s ON s.token = w.lead_token AND s.session = w.lead_session
         WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3 AND w.repository_id IS ?4
           AND {filter} ORDER BY w.id LIMIT 101"
    );
    let mut found = Vec::new();
    {
        let mut statement = tx.prepare(&sql)?;
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![
            Box::new(who.owner.identity.provider.clone()),
            Box::new(who.owner.identity.host.clone()),
            Box::new(who.repository.clone()),
            Box::new(who.repository_id),
            Box::new(catchup_repository),
            Box::new(catchup_key),
            Box::new(AUTO_PAUSE_SUMMARY),
        ];
        if let Some(ids) = ids {
            values.push(Box::new(json_string(&ids)?));
        }
        let rows = statement.query_map(
            rusqlite::params_from_iter(values.iter().map(|value| value.as_ref())),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, bool>(3)?,
                    {
                        let grace_at = row.get::<_, Option<i64>>(8)?;
                        row.get::<_, Option<i64>>(4)?
                            .zip(row.get::<_, Option<i64>>(5)?)
                            .map(|(renewed_at, expires_at)| Lease {
                                renewed_at,
                                expires_at,
                                grace_at,
                            })
                    },
                    RenewalCoverage::of(
                        row.get::<_, Option<String>>(6)?.as_deref(),
                        row.get::<_, bool>(7)?,
                    ),
                ))
            },
        )?;
        for row in rows {
            found.push(row?);
        }
    }
    let more = found.len() > crate::hub::work_lifecycle::MAX_OPERATIONAL_WORK;
    found.truncate(crate::hub::work_lifecycle::MAX_OPERATIONAL_WORK);
    let mut items = found
        .iter()
        .map(|(snapshot, ..)| json_value::<WorkItem>(snapshot))
        .collect::<Result<Vec<_>>>()?;
    project_claims(tx, &mut items, now)?;
    let mut rows = Vec::new();
    for (item, (_, outcome, basis, hidden, lease, coverage)) in items.into_iter().zip(found) {
        let outcome = outcome
            .as_deref()
            .and_then(work_transition::TerminalOutcome::from_column)
            .filter(|_| item.state == WorkState::Finished);
        let outcome = match outcome {
            Some(outcome) => Some(OutcomeFact {
                outcome,
                provenance: terminal_provenance(tx, &item.id)?,
            }),
            None => None,
        };
        rows.push(OperationalRow {
            item,
            outcome,
            basis: basis
                .as_deref()
                .and_then(work_transition::ReservationBasis::from_column),
            hidden_by_merged_pr: hidden,
            lease,
            coverage,
        });
    }
    Ok((rows, more))
}

/// The start of the last complete forge pull-request read of the repository, if any.
fn forge_window_from(tx: &Transaction<'_>, who: &WorkWho) -> Result<Option<i64>> {
    let catchup_key = catchup_repository_key(who.repository_id);
    let forge_window: Option<(String, Option<i64>)> = tx
        .query_row(
            "SELECT state, window_from FROM hub_catchup_sources
             WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND source=?5",
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                repository_namespace(&who.repository, who.repository_id),
                catchup_key,
                source_name(CatchupMergeSource::ForgePull)
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let forge_window_from = match forge_window {
        Some((state, from))
            if parse_coverage(&state)?
                == crate::hub::catchup::CatchupCoverageState::ObservedOnly =>
        {
            from
        }
        _ => None,
    };
    Ok(forge_window_from)
}

/// The open coordination requests of the repository, by each Work they target or propose. Open
/// requests are bounded by admission, so one read serves a whole recovery page.
fn open_requests_by_work(
    tx: &Transaction<'_>,
    who: &WorkWho,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut statement = tx.prepare(
        "SELECT r.id, r.proposed_work, t.work FROM hub_coordination_requests r
         LEFT JOIN hub_coordination_targets t ON t.request = r.id
         WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3 AND r.repository_id IS ?4
           AND r.status IN ('pending', 'responded')",
    )?;
    let rows = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut by_work: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (request, proposed, target) in rows {
        for work in [proposed, target].into_iter().flatten() {
            by_work.entry(work).or_default().insert(request.clone());
        }
    }
    Ok(by_work)
}

/// When each participant of `id` joined and last changed.
fn participant_marks(tx: &Transaction<'_>, id: &str) -> Result<Vec<ParticipantMark>> {
    let mut statement = tx.prepare(
        "SELECT token, session, generation, updated_at FROM hub_work_participants WHERE work = ?1",
    )?;
    let marks = statement
        .query_map(params![id], |row| {
            Ok(ParticipantMark {
                token: row.get(0)?,
                session: row.get(1)?,
                generation: row.get(2)?,
                updated_at: row.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(marks)
}

/// The unfinished Work that depends on `id`; recovery applies its own smaller projection bound.
fn work_dependents(tx: &Transaction<'_>, id: &str) -> Result<Vec<String>> {
    work_dependencies::dependents(tx, id)
}

pub(super) fn reconciliation_evidence(
    tx: &Transaction<'_>,
    who: &WorkWho,
    view: &WorkDeclarationsView,
    now: i64,
) -> Result<declarations::ReconciliationEvidence> {
    let repository = repository_namespace(&who.repository, who.repository_id);

    let key = catchup_repository_key(who.repository_id);

    let (through,floor)=tx.query_row("SELECT next_merge_seq-1,merge_floor_seq FROM hub_catchup_repositories WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4",params![who.owner.identity.provider,who.owner.identity.host,repository,key],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.unwrap_or((0,0));

    let sources = {
        let mut st=tx.prepare("SELECT source,state,checked_at,unread_pages,deferred FROM hub_catchup_sources WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 ORDER BY source COLLATE BINARY LIMIT 3")?;

        st.query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                repository,
                key
            ],
            |r| {
                Ok(declarations::SourceEvidence {
                    source: r.get(0)?,
                    state: r.get(1)?,
                    checked_at_seconds: r.get(2)?,
                    unread_pages: r.get(3)?,
                    deferred: r.get(4)?,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?
    };

    let connected:Option<String>=tx.query_row("SELECT r.id FROM hub_repositories r JOIN hub_connections c ON c.id=r.connection WHERE c.provider=?1 AND r.host=?2 AND r.repository_id IS ?3",params![who.owner.identity.provider,who.owner.identity.host,who.repository_id],|r|r.get(0)).optional()?;

    let mut pulls = Vec::new();

    for target in declarations::ReconciliationEvidence::targets(view) {
        let merges = {
            let mut st=tx.prepare(&format!("SELECT {CATCHUP_MERGE_COLUMNS} FROM hub_catchup_merges WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4 AND pull_number=?5 ORDER BY merge_commit COLLATE BINARY LIMIT 17"))?;

            let rows = st.query_map(
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    repository,
                    key,
                    target.number
                ],
                sqlite_catchup_merge_row,
            )?;

            rows.map(|r| sqlite_catchup_merge(r?))
                .collect::<Result<Vec<_>>>()?
        };

        let observation = if let Some(repo) = &connected {
            tx.query_row("SELECT data,observed_at,deleted FROM hub_observations WHERE repository=?1 AND kind='pull_request' AND key=?2",params![repo,target.number.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?
        } else {
            None
        };

        pulls.push(declarations::pull_evidence(target, merges, observation));
    }

    let mut prerequisites = Vec::new();

    let ids: BTreeSet<_> = view.declarations.targets().into_iter().collect();

    for id in ids {
        let item = scoped_work(tx, who, &id, now)?;

        prerequisites.push(declarations::PrerequisiteVersion {
            work_id: id,
            updated_seq: item.map(|w| w.updated_seq),
        });
    }

    Ok(declarations::ReconciliationEvidence {
        provider: who.owner.identity.provider.clone(),
        host: who.owner.identity.host.clone(),
        repository_id: who.repository_id,
        merge_through: through,
        merge_floor: floor,
        sources,
        pulls,
        prerequisites,
    })
}

pub(super) fn reconciliation_read(
    tx: &Transaction<'_>,
    who: &WorkWho,
    item: &WorkItem,
    now: i64,
) -> Result<declarations::ReconciliationView> {
    let view = declaration_view(tx, item)?;

    let evidence = reconciliation_evidence(tx, who, &view, now)?;

    let retained: Option<String> = tx
        .query_row(
            "SELECT snapshot FROM hub_work_reconciliation_state WHERE work=?1",
            [&item.id],
            |r| r.get(0),
        )
        .optional()?;

    Ok(declarations::reconciliation_view(
        item,
        &view,
        &evidence,
        retained.as_deref().map(json_value).transpose()?,
    ))
}

pub(super) fn declaration_view(
    tx: &Transaction<'_>,
    item: &WorkItem,
) -> Result<WorkDeclarationsView> {
    let (snapshot, seq): (String, i64) = tx.query_row(
        "SELECT snapshot,event_seq FROM hub_work_declarations WHERE work=?1",
        [&item.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let link: Option<String> = tx
        .query_row(
            "SELECT snapshot FROM hub_work_pr_links WHERE work=?1",
            [&item.id],
            |r| r.get(0),
        )
        .optional()?;
    let compatibility = link
        .as_deref()
        .map(json_value::<WorkPrLink>)
        .transpose()?
        .map(|l| l.target);
    Ok(declarations::view(
        item,
        seq,
        json_value(&snapshot)?,
        compatibility,
    ))
}

pub(super) fn replace_relations(
    tx: &Transaction<'_>,
    who: &WorkWho,
    work: &str,
    depends_on: &[String],
    related: &[String],
) -> Result<()> {
    relation_targets(tx, who, depends_on)?;
    relation_targets(tx, who, related)?;
    if depends_on.iter().chain(related).any(|id| id == work) {
        return Err(HubError::Invalid("work cannot relate to itself".into()));
    }
    tx.execute("DELETE FROM hub_work_relations WHERE work = ?1", [work])?;
    for (kind, ids) in [("depends_on", depends_on), ("related", related)] {
        for id in ids {
            tx.execute(
                "INSERT INTO hub_work_relations (work, related, kind) VALUES (?1, ?2, ?3)",
                params![work, id, kind],
            )?;
        }
    }
    Ok(())
}

/// The active or blocked Work this session leads. Paused, handed-over and finished Work leave the
/// session free to lead another goal.
pub(super) fn unfinished_for_session(
    tx: &Transaction<'_>,
    who: &WorkWho,
    session: &str,
    now: i64,
) -> Result<Option<WorkItem>> {
    let mut statement = tx.prepare(
        "SELECT snapshot FROM hub_work_items
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND lead_token = ?5 AND lead_session = ?6 AND state IN ('active', 'blocked')
         ORDER BY id LIMIT 2",
    )?;
    let snapshots = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                who.token,
                session
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if snapshots.len() > 1 {
        return Err(HubError::Invalid(
            "session is lead for more than one active or blocked work item".into(),
        ));
    }
    snapshots
        .into_iter()
        .next()
        .map(|snapshot| {
            let mut item: WorkItem = json_value(&snapshot)?;
            project_claim(tx, &mut item, now)?;
            Ok(item)
        })
        .transpose()
}

/// The title of the unfinished Work this session leads that was updated last.
pub(super) fn lead_title(
    tx: &Transaction<'_>,
    token: &str,
    session: &str,
) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT title FROM hub_work_items
             WHERE lead_token = ?1 AND lead_session = ?2
               AND state IN ('active', 'paused', 'blocked')
             ORDER BY updated_at DESC, id LIMIT 1",
            params![token, session],
            |row| row.get(0),
        )
        .optional()?)
}

/// The paused Work this session leads that was updated last.
pub(super) fn paused_for_session(
    tx: &Transaction<'_>,
    who: &WorkWho,
    session: &str,
    now: i64,
) -> Result<Option<WorkItem>> {
    tx.query_row(
        "SELECT snapshot FROM hub_work_items
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND lead_token = ?5 AND lead_session = ?6 AND state = 'paused'
         ORDER BY updated_at DESC, id LIMIT 1",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id,
            who.token,
            session
        ],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|snapshot| {
        let mut item: WorkItem = json_value(&snapshot)?;
        project_claim(tx, &mut item, now)?;
        Ok(item)
    })
    .transpose()
}

fn current_capture_work_for_session(
    tx: &Transaction<'_>,
    who: &WorkWho,
    session: &str,
    work_id: Option<&str>,
    now: i64,
) -> Result<Option<WorkItem>> {
    // CROSS JOIN keeps SQLite's join order: the session's participant rows first.
    let mut statement = tx.prepare(
        "SELECT item.snapshot, item.state='active', participant.role='lead'
         FROM hub_work_participants participant
         CROSS JOIN hub_work_items item ON participant.work=item.id
         WHERE item.provider=?1 AND item.host=?2 AND item.repository=?3
           AND item.repository_id IS ?4 AND item.state IN ('active','paused','blocked')
           AND participant.token=?5 AND participant.session=?6
           AND participant.generation=item.generation
           AND (?7 IS NULL OR item.id=?7)
         ORDER BY item.state='active' DESC, participant.role='lead' DESC, item.id LIMIT 2",
    )?;
    let snapshots = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                who.token,
                session,
                work_id
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // An active Work outranks paused or blocked ones, and the session's lead role breaks ties.
    if let [
        (_, first_active, first_lead),
        (_, second_active, second_lead),
    ] = snapshots.as_slice()
        && (first_active, first_lead) == (second_active, second_lead)
    {
        return Err(HubError::Invalid(
            "session participates in more than one capturable work item".into(),
        ));
    }
    snapshots
        .into_iter()
        .next()
        .map(|(snapshot, _, _)| {
            let mut item: WorkItem = json_value(&snapshot)?;
            project_claim(tx, &mut item, now)?;
            Ok(item)
        })
        .transpose()
}

pub(super) fn resolve_work(
    tx: &Transaction<'_>,
    who: &WorkWho,
    start: &WorkStart,
    now: i64,
) -> Result<Option<WorkItem>> {
    if let Some(id) = &start.work_id {
        return scoped_work(tx, who, id, now);
    }
    let sql = if start.source.is_some() {
        "SELECT snapshot FROM hub_work_items
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND source_provider = ?5 AND source_host = ?6 AND source_repository = ?7
           AND source_issue = ?8"
    } else {
        "SELECT snapshot FROM hub_work_items
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND owner = ?5 AND request_key = ?6"
    };
    let snapshot: Option<String> = match &start.source {
        Some(source) => tx
            .query_row(
                sql,
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    source.provider,
                    source.host,
                    source.repository,
                    source.issue
                ],
                |row| row.get(0),
            )
            .optional()?,
        None => tx
            .query_row(
                sql,
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    who.owner.id,
                    start.request_key
                ],
                |row| row.get(0),
            )
            .optional()?,
    };
    snapshot
        .map(|snapshot| {
            let mut item: WorkItem = json_value(&snapshot)?;
            project_claim(tx, &mut item, now)?;
            Ok(item)
        })
        .transpose()
}

#[allow(clippy::too_many_arguments)]
fn briefing_page(
    tx: &Transaction<'_>,
    who: &WorkWho,
    delivery: Option<String>,
    subscriber: Option<String>,
    from: i64,
    through: i64,
    after: i64,
    work_after: Option<String>,
    work_done: bool,
    limit: usize,
    now: i64,
) -> Result<Briefing> {
    if after < from || after > through {
        return Err(HubError::Invalid(
            "briefing event cursor is outside its delivery".into(),
        ));
    }
    let (event_floor, snapshot_floor) = work_retention_floors(tx, who)?;
    if through < snapshot_floor {
        return Err(HubError::Invalid(
            "briefing watermark is older than retained work history".into(),
        ));
    }
    let mut items = Vec::new();
    let mut more_work = false;
    let mut bytes = 0_usize;
    if !work_done {
        let settled = settled_work_sql(
            "w",
            "v.state",
            "json_extract(v.snapshot,'$.branch')",
            "v.snapshot",
            [1, 2, 8, 9, 10],
        );
        let mut statement = tx.prepare(&format!(
            "SELECT v.snapshot FROM hub_work_items w JOIN hub_work_versions v ON v.work = w.id
             WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
               AND w.repository_id IS ?4 AND w.id > ?5 AND v.event_seq = (
                   SELECT MAX(v2.event_seq) FROM hub_work_versions v2
                   WHERE v2.work = w.id AND v2.event_seq <= ?6)
               AND v.state <> 'finished' AND (w.reservation_basis IS NOT NULL OR NOT {settled})
             ORDER BY w.id LIMIT ?7"
        ))?;
        let snapshots = statement
            .query_map(
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    work_after.as_deref().unwrap_or(""),
                    through,
                    (limit + 1) as i64,
                    repository_namespace(&who.repository, who.repository_id),
                    catchup_repository_key(who.repository_id),
                    AUTO_PAUSE_SUMMARY
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        more_work = snapshots.len() > limit;
        for snapshot in snapshots.into_iter().take(limit) {
            if !items.is_empty() && bytes.saturating_add(snapshot.len()) > MAX_BRIEFING_BYTES {
                more_work = true;
                break;
            }
            bytes = bytes.saturating_add(snapshot.len());
            let mut item: WorkItem = json_value(&snapshot)?;
            project_claim(tx, &mut item, now)?;
            items.push(item);
        }
    }
    let next_work_after = items
        .last()
        .map(|item| item.id.clone())
        .or_else(|| work_after.clone());
    let next_work_done = work_done || !more_work;

    let mut statement = tx.prepare(
        "SELECT e.seq, e.at, e.kind, e.subject, v.snapshot,
                CASE WHEN e.kind = 'work_transition'
                     THEN json_extract(e.data, '$.transition') END
         FROM hub_events e JOIN hub_work_versions v ON v.event_seq = e.seq
         JOIN hub_work_items w ON w.id = v.work
         WHERE e.seq > ?1 AND e.seq <= ?2 AND w.provider = ?3 AND w.host = ?4
           AND w.repository = ?5 AND w.repository_id IS ?6
         ORDER BY e.seq LIMIT ?7",
    )?;
    let rows = statement
        .query_map(
            params![
                after,
                through,
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                (limit + 1) as i64
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut more_events = rows.len() > limit;
    let mut events = Vec::new();
    for (seq, at, kind, work_id, snapshot, transition) in rows.into_iter().take(limit) {
        if !events.is_empty() && bytes.saturating_add(snapshot.len()) > MAX_BRIEFING_BYTES {
            more_events = true;
            break;
        }
        bytes = bytes.saturating_add(snapshot.len());
        let mut item: WorkItem = json_value(&snapshot)?;
        project_claim(tx, &mut item, now)?;
        events.push(WorkEvent {
            seq,
            at,
            kind,
            work_id,
            item,
            transition: transition
                .as_deref()
                .and_then(work_transition::WorkTransitionKind::from_stored),
        });
    }
    let next_after = if more_events {
        events.last().map_or(after, |event| event.seq)
    } else {
        through
    };
    let minimum: Option<i64> =
        tx.query_row("SELECT MIN(seq) FROM hub_events", [], |row| row.get(0))?;
    let retention_gap =
        from < event_floor || minimum.is_some_and(|minimum| from < minimum.saturating_sub(1));
    Ok(Briefing {
        planned_issues: planning_for(tx, who, now)?,
        subscriber,
        delivery,
        from,
        through,
        after,
        work_after,
        next_after,
        next_work_after,
        next_work_done,
        items,
        events,
        retention_gap,
        complete: next_after == through && next_work_done,
    })
}

impl SqliteStore {
    pub(super) fn work_operational(
        &self,
        reader: &WorkLifecycleReader<'_>,
        select: &OperationalSelect<'_>,
        now: i64,
    ) -> Result<OperationalOverviewV1> {
        let ids = select.ids()?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = match reader {
            WorkLifecycleReader::Token(token) => work_who(&tx, token, now)?,
            WorkLifecycleReader::Person {
                owner,
                repository,
                repository_id,
            } => work_transition::person_who(owner, repository, *repository_id),
        };
        let (rows, more) = operational_rows(&tx, &who, ids.as_deref(), now)?;
        let forge_window_from = forge_window_from(&tx, &who)?;
        tx.commit()?;
        Ok(operational_page(
            rows,
            forge_window_from,
            more,
            now,
            crate::hub::viewer::Viewer(&who.owner.id),
        ))
    }

    pub(super) fn work_recovery_read(
        &self,
        reader: &WorkLifecycleReader<'_>,
        read: &RecoveryRead,
        now: i64,
    ) -> Result<RecoveryFacts> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = match reader {
            WorkLifecycleReader::Token(token) => work_who(&tx, token, now)?,
            WorkLifecycleReader::Person {
                owner,
                repository,
                repository_id,
            } => {
                if owner.disabled {
                    return Err(HubError::Unauthorized);
                }
                work_transition::person_who(owner, repository, *repository_id)
            }
        };
        let (page, more) = match &read.work_id {
            Some(id) => (vec![id.clone()], false),
            None => {
                let mut statement = tx.prepare(
                    "SELECT id FROM hub_work_items
                     WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
                       AND (?8 OR owner = ?5) AND state <> 'finished' AND id > ?6
                     ORDER BY id LIMIT ?7",
                )?;
                let mut ids = statement
                    .query_map(
                        params![
                            who.owner.identity.provider,
                            who.owner.identity.host,
                            who.repository,
                            who.repository_id,
                            who.owner.id,
                            read.after.as_deref().unwrap_or(""),
                            i64::try_from(read.limit + 1).unwrap_or(i64::MAX),
                            read.all_owners
                        ],
                        |row| row.get::<_, String>(0),
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let more = ids.len() > read.limit;
                ids.truncate(read.limit);
                (ids, more)
            }
        };
        let (mut conflicts, mut conflicts_complete) = (Vec::new(), true);
        let (mut matches, mut matches_complete) = (Vec::new(), true);
        if !read.paths.is_empty() {
            match work_scope_overlaps(&tx, &who, &read.paths, None, now) {
                Ok(found) => conflicts = found,
                Err(HubError::WorkOverlapIncomplete) => conflicts_complete = false,
                Err(error) => return Err(error),
            }
            let mut statement = tx.prepare(
                "SELECT id, scope FROM hub_work_items
                 WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
                   AND owner = ?5 AND state <> 'finished'
                 ORDER BY id LIMIT 101",
            )?;
            let owned = statement
                .query_map(
                    params![
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        who.repository,
                        who.repository_id,
                        who.owner.id
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            matches_complete = owned.len() <= 100;
            for (id, scope) in owned.into_iter().take(100) {
                let scope: Vec<String> = json_value(&scope)?;
                if !scope_overlap_reasons(&read.paths, &scope).is_empty() {
                    matches.push(id);
                }
            }
            matches_complete &= matches.len() <= MAX_RECOVERY_LISTED;
            matches.truncate(MAX_RECOVERY_LISTED);
        }
        let mut ids: Vec<String> = page
            .iter()
            .chain(&matches)
            .cloned()
            .chain(
                conflicts
                    .iter()
                    .take(MAX_RECOVERY_LISTED)
                    .map(|overlap| overlap.item.id.clone()),
            )
            .collect();
        ids.sort();
        ids.dedup();
        let (rows, _) = operational_rows(&tx, &who, Some(&ids), now)?;
        let mut requests = open_requests_by_work(&tx, &who)?;
        let mut recovery = Vec::with_capacity(rows.len());
        for row in rows {
            let dependents = work_dependents(&tx, &row.item.id)?;
            let requests = requests
                .remove(&row.item.id)
                .unwrap_or_default()
                .into_iter()
                .take(MAX_RECOVERY_LISTED + 1)
                .collect();
            let marks = participant_marks(&tx, &row.item.id)?;
            recovery.push(RecoveryRow {
                row,
                requests,
                dependents,
                marks,
            });
        }
        let forge_window_from = forge_window_from(&tx, &who)?;
        tx.commit()?;
        Ok(RecoveryFacts {
            viewer: RecoveryViewer {
                owner: who.owner.id.clone(),
                token: who.token.clone(),
                read_only: who.read_only,
            },
            page,
            more,
            conflicts,
            conflicts_complete,
            matches,
            matches_complete,
            rows: recovery,
            forge_window_from,
        })
    }

    pub(super) fn work_get(&self, token: &str, id: &str, now: i64) -> Result<Option<WorkItem>> {
        self.work_get_scoped(&WorkLifecycleReader::Token(token), id, now)
    }

    pub(super) fn work_get_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<WorkItem>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = match reader {
            WorkLifecycleReader::Token(token) => work_who(&tx, token, now)?,
            WorkLifecycleReader::Person {
                owner,
                repository,
                repository_id,
            } => {
                if owner.disabled {
                    return Err(HubError::Unauthorized);
                }
                work_transition::person_who(owner, repository, *repository_id)
            }
        };
        let item = scoped_work(&tx, &who, id, now)?;
        tx.commit()?;
        Ok(item)
    }

    pub(super) fn work_reconciliation_get(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<declarations::ReconciliationView>> {
        self.work_reconciliation_get_scoped(&WorkLifecycleReader::Token(token), id, now)
    }

    pub(super) fn work_reconciliation_get_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<declarations::ReconciliationView>> {
        crate::hub::work::validate_id("work", id, "wrk")?;

        let mut conn = self.conn();

        let tx = conn.transaction()?;

        let who = match reader {
            WorkLifecycleReader::Token(token) => work_who(&tx, token, now)?,
            WorkLifecycleReader::Person {
                owner,
                repository,
                repository_id,
            } => {
                if owner.disabled {
                    return Err(HubError::Unauthorized);
                }
                work_transition::person_who(owner, repository, *repository_id)
            }
        };

        let Some(item) = scoped_work(&tx, &who, id, now)? else {
            return Ok(None);
        };

        let view = reconciliation_read(&tx, &who, &item, now)?;

        tx.commit()?;

        Ok(Some(view))
    }

    pub(super) fn work_declarations_get(
        &self,
        token: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<WorkDeclarationsView>> {
        crate::hub::work::validate_id("work", id, "wrk")?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let Some(item) = scoped_work(&tx, &who, id, now)? else {
            return Ok(None);
        };
        let view = declaration_view(&tx, &item)?;
        tx.commit()?;
        Ok(Some(view))
    }

    pub(super) fn work_pr_link_get(
        &self,
        token: &str,
        id: &str,
        query: &WorkPrLinkQuery,
        now: i64,
    ) -> Result<Option<WorkPrLinkView>> {
        query.validate()?;
        crate::hub::work::validate_id("work", id, "wrk")?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let repository_id = work_links::trusted_repository_id(&who)?;
        let Some(item) = scoped_work(&tx, &who, id, now)? else {
            return Ok(None);
        };
        let snapshot: Option<String> = tx
            .query_row(
                "SELECT snapshot FROM hub_work_pr_links WHERE work=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let link = snapshot
            .as_deref()
            .map(json_value::<WorkPrLink>)
            .transpose()?;
        let view = work_links::view(&item, repository_id, link, query);
        tx.commit()?;
        Ok(Some(view))
    }

    pub(super) fn work_pr_target_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<work_links::WorkPrLinkTarget>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = match reader {
            WorkLifecycleReader::Token(token) => work_who(&tx, token, now)?,
            WorkLifecycleReader::Person {
                owner,
                repository,
                repository_id,
            } => {
                if owner.disabled {
                    return Err(HubError::Unauthorized);
                }
                work_transition::person_who(owner, repository, *repository_id)
            }
        };
        if scoped_work(&tx, &who, id, now)?.is_none() {
            return Ok(None);
        }
        let snapshot: Option<String> = tx
            .query_row(
                "SELECT snapshot FROM hub_work_pr_links WHERE work=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let target = snapshot
            .as_deref()
            .map(json_value::<WorkPrLink>)
            .transpose()?
            .map(|link| link.target);
        tx.commit()?;
        Ok(target)
    }

    pub(super) fn work_declared_links_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        id: &str,
        now: i64,
    ) -> Result<Option<Vec<work_links::WorkPrLinkTarget>>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = match reader {
            WorkLifecycleReader::Token(token) => work_who(&tx, token, now)?,
            WorkLifecycleReader::Person {
                owner,
                repository,
                repository_id,
            } => {
                if owner.disabled {
                    return Err(HubError::Unauthorized);
                }
                work_transition::person_who(owner, repository, *repository_id)
            }
        };
        if scoped_work(&tx, &who, id, now)?.is_none() {
            return Ok(None);
        }
        let snapshot: Option<String> = tx
            .query_row(
                "SELECT snapshot FROM hub_work_declarations WHERE work=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let links = snapshot
            .as_deref()
            .map(json_value::<WorkDeclarations>)
            .transpose()?
            .map_or_else(Vec::new, |d| {
                d.links.into_iter().map(|l| l.target).collect()
            });
        tx.commit()?;
        Ok(Some(links))
    }

    pub(super) fn work_search(
        &self,
        token: &str,
        search: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<WorkSearchPage> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let after = cursor
            .map(crate::hub::work::parse_search_cursor)
            .transpose()?;
        // A cursor must name a work item of this scope at exactly that creation time.
        if let Some((created_at, id)) = &after {
            let known: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM hub_work_items WHERE id = ?5 AND created_at = ?6
                       AND provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4",
                    params![
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        who.repository,
                        who.repository_id,
                        id,
                        created_at
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            if known.is_none() {
                return Err(HubError::Invalid("unknown cursor".into()));
            }
        }
        let pattern = search.map(like_pattern);
        let number = search.and_then(search_number).map(|n| n.to_string());
        let mut statement = tx.prepare(
            // Another owner's generated `client-…` label, which can hold a host name, is neither
            // matched nor shown as stored.
            "SELECT w.id, w.title, w.state, w.lead_agent, u.login, w.branch, w.source_issue, w.updated_at, w.created_at,
                    COALESCE(lt.owner = ?10, 0)
             FROM hub_work_items w JOIN hub_users u ON u.id = w.owner
             LEFT JOIN hub_agent_tokens lt ON lt.id = w.lead_token
             WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3 AND w.repository_id IS ?4
               AND (?5 IS NULL OR (w.created_at, w.id) < (?5, ?6))
               AND (?7 IS NULL OR w.source_issue = ?8
                 OR lower(w.title) LIKE ?7 ESCAPE '\\' OR lower(w.branch) LIKE ?7 ESCAPE '\\'
                 OR ((lt.owner = ?10 OR w.lead_agent NOT LIKE 'client-%') AND lower(w.lead_agent) LIKE ?7 ESCAPE '\\') OR lower(u.login) LIKE ?7 ESCAPE '\\'
                 OR lower(w.id) LIKE ?7 ESCAPE '\\' OR lower(w.scope) LIKE ?7 ESCAPE '\\'
                 OR EXISTS (SELECT 1 FROM hub_work_decisions d
                   WHERE d.work = w.id AND lower(d.summary) LIKE ?7 ESCAPE '\\'))
             ORDER BY w.created_at DESC, w.id DESC LIMIT ?9",
        )?;
        let items = statement
            .query_map(
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    after.as_ref().map(|a| a.0),
                    after.as_ref().map(|a| a.1.as_str()),
                    pattern,
                    number,
                    limit as i64 + 1,
                    who.owner.id
                ],
                |row| {
                    Ok(WorkSearchItem {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        state: row.get(2)?,
                        lead_agent: crate::hub::viewer::shown_label(row.get(3)?, row.get(9)?),
                        owner: row.get(4)?,
                        branch: row.get(5)?,
                        source_issue: row.get(6)?,
                        updated_at: row.get(7)?,
                        created_at: row.get(8)?,
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        tx.commit()?;
        Ok(WorkSearchPage::of(items, limit))
    }

    pub(super) fn work_why(
        &self,
        token: &str,
        subject: &WhySubject,
        now: i64,
    ) -> Result<WhyAnswer> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let (provider, host) = (&who.owner.identity.provider, &who.owner.identity.host);
        let mut pulls = Vec::new();
        let more = (why::WHY_WORK + 1) as i64;
        let mut unscanned = false;
        // (Work id, pull request), newest Work first.
        let matches: Vec<(String, Option<i64>)> = match subject {
            WhySubject::Commit(commit) => {
                let mut statement = tx.prepare(
                    "SELECT pull_number, head_commit, merge_commit FROM hub_catchup_pull_commits
                     WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=?4
                       AND (merge_commit=?5 OR head_commit=?5)
                     ORDER BY pull_number DESC LIMIT ?6",
                )?;
                let rows = statement.query_map(
                    params![
                        provider,
                        host,
                        repository_namespace(&who.repository, who.repository_id),
                        catchup_repository_key(who.repository_id),
                        commit,
                        why::WHY_PULLS as i64
                    ],
                    |row| {
                        Ok(WhyPullRequest {
                            number: row.get(0)?,
                            head_commit: Some(row.get(1)?),
                            merge_commit: Some(row.get(2)?),
                        })
                    },
                )?;
                for pull in rows {
                    why::add_pull(&mut pulls, pull?);
                }
                drop(statement);
                let numbers = json_string(&pulls.iter().map(|p| p.number).collect::<Vec<_>>())?;
                let mut statement = tx.prepare(
                    "SELECT w.id, l.number, l.head_sha
                     FROM hub_work_pr_links l JOIN hub_work_items w ON w.id = l.work
                     WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                       AND w.repository_id IS ?4
                       AND (l.head_sha = ?5 OR l.number IN (SELECT value FROM json_each(?6)))
                     ORDER BY w.created_at DESC, w.id DESC LIMIT ?7",
                )?;
                let rows = statement
                    .query_map(
                        params![
                            provider,
                            host,
                            who.repository,
                            who.repository_id,
                            commit,
                            numbers,
                            more
                        ],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, i64>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        },
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows.into_iter()
                    .map(|(id, number, head)| {
                        if head == *commit {
                            why::add_pull(
                                &mut pulls,
                                WhyPullRequest {
                                    number,
                                    head_commit: Some(head),
                                    merge_commit: None,
                                },
                            );
                        }
                        (id, Some(number))
                    })
                    .collect()
            }
            WhySubject::Path(path) => {
                let entries = json_string(&why::covering_scope_entries(path))?;
                // Only the newest WHY_SCAN Work are scanned; older ones leave the answer cut.
                unscanned = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM hub_work_items
                     WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
                     ORDER BY created_at DESC, id DESC LIMIT 1 OFFSET ?5)",
                    params![
                        provider,
                        host,
                        who.repository,
                        who.repository_id,
                        why::WHY_SCAN as i64
                    ],
                    |row| row.get(0),
                )?;
                let mut statement = tx.prepare(
                    "SELECT w.id FROM (SELECT id, scope, created_at FROM hub_work_items
                         WHERE provider = ?1 AND host = ?2 AND repository = ?3
                           AND repository_id IS ?4
                         ORDER BY created_at DESC, id DESC LIMIT ?7) w
                     WHERE EXISTS (SELECT 1 FROM json_each(?5) c WHERE instr(w.scope, c.value) > 0)
                     ORDER BY w.created_at DESC, w.id DESC LIMIT ?6",
                )?;
                statement
                    .query_map(
                        params![
                            provider,
                            host,
                            who.repository,
                            who.repository_id,
                            entries,
                            more,
                            why::WHY_SCAN as i64
                        ],
                        |row| Ok((row.get::<_, String>(0)?, None)),
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            }
        };
        let relation = match subject {
            WhySubject::Commit(_) => WhyRelation::PullRequest,
            WhySubject::Path(_) => WhyRelation::Scope,
        };
        let mut work = Vec::new();
        for (id, pull_number) in matches {
            let Some(item) = scoped_work(&tx, &who, &id, now)? else {
                continue;
            };
            let decisions = tx
                .prepare(
                    "SELECT event_seq, checkpoint FROM hub_work_decisions WHERE work = ?1
                     ORDER BY event_seq DESC LIMIT ?2",
                )?
                .query_map(params![id, (why::WHY_DECISIONS + 1) as i64], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .map(|row| {
                    let (seq, checkpoint) = row?;
                    Ok((seq, json_value(&checkpoint)?))
                })
                .collect::<Result<Vec<_>>>()?;
            work.push(why::work(
                why::WhyWorkFacts {
                    item,
                    relation,
                    pull_number,
                    decisions,
                },
                crate::hub::viewer::Viewer(&who.owner.id),
            ));
        }
        tx.commit()?;
        Ok(why::answer(subject, pulls, work, unscanned))
    }

    pub(super) fn work_for_session(
        &self,
        token: &str,
        session: &str,
        now: i64,
    ) -> Result<Option<WorkItem>> {
        crate::hub::intent::text("session", session, 255)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let item = unfinished_for_session(&tx, &who, session, now)?;
        tx.commit()?;
        Ok(item)
    }

    pub(super) fn capture_work_for_session_at(
        &self,
        token: &str,
        session: &str,
        work_id: Option<&str>,
        now: i64,
    ) -> Result<Option<WorkItem>> {
        crate::hub::intent::text("session", session, 255)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let item = current_capture_work_for_session(&tx, &who, session, work_id, now)?;
        tx.commit()?;
        Ok(item)
    }

    pub(super) fn work_briefing(
        &self,
        token: &str,
        query: &BriefingQuery,
        now: i64,
    ) -> Result<Briefing> {
        query.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        let subscriber = query.subscriber.clone();
        let subscriber_key = subscriber.as_deref().unwrap_or("");
        let ack_cursor = tx
            .query_row(
                "SELECT cursor FROM hub_work_acks
                 WHERE owner = ?1 AND provider = ?2 AND host = ?3 AND repository = ?4
                   AND repository_id IS ?5 AND subscriber_token = ?6
                   AND subscriber_session = ?7",
                params![
                    who.owner.id,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    who.token,
                    subscriber_key
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0);
        if who.read_only {
            if query.delivery.is_some() {
                return Err(HubError::Invalid(
                    "read-only briefing does not accept a delivery".into(),
                ));
            }
            let after = query.after.unwrap_or(ack_cursor);
            if query.after.is_none() && (query.work_after.is_some() || query.work_done) {
                return Err(HubError::Invalid(
                    "first briefing page cannot have a work cursor".into(),
                ));
            }
            let through = match query.through {
                Some(through) => through,
                None => work_event_high_water(&tx, &who, after)?,
            };
            let page = briefing_page(
                &tx,
                &who,
                None,
                subscriber.clone(),
                after,
                through,
                after,
                query.work_after.clone(),
                query.work_done,
                query.limit,
                now,
            )?;
            tx.commit()?;
            return Ok(page);
        }
        if let Some(delivery) = &query.delivery {
            let row = tx
                .query_row(
                    "SELECT from_seq, through_seq, page_after, page_work_after, page_work_done,
                            next_after, next_work_after, next_work_done, page, complete
                     FROM hub_work_deliveries WHERE id = ?1 AND owner = ?2 AND provider = ?3
                       AND host = ?4 AND repository = ?5 AND repository_id IS ?6
                       AND subscriber_token = ?7 AND subscriber_session = ?8",
                    params![
                        delivery,
                        who.owner.id,
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        who.repository,
                        who.repository_id,
                        who.token,
                        subscriber_key
                    ],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, bool>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, bool>(7)?,
                            row.get::<_, String>(8)?,
                            row.get::<_, bool>(9)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(|| HubError::Invalid("unknown briefing delivery".into()))?;
            let (
                from,
                through,
                page_after,
                page_work_after,
                page_work_done,
                next_after,
                next_work_after,
                next_work_done,
                cached,
                complete,
            ) = row;
            if query.through != Some(through) || query.after.is_none() {
                return Err(HubError::Invalid(
                    "delivery requires its exact through and cursors".into(),
                ));
            }
            let after = query.after.unwrap_or_default();
            if after == page_after
                && query.work_after == page_work_after
                && query.work_done == page_work_done
            {
                let page = json_value(&cached)?;
                tx.commit()?;
                return Ok(page);
            }
            if complete
                || after != next_after
                || query.work_after != next_work_after
                || query.work_done != next_work_done
            {
                return Err(HubError::Invalid(
                    "briefing cursors must retry the previous page or continue exactly".into(),
                ));
            }
            let page = briefing_page(
                &tx,
                &who,
                Some(delivery.clone()),
                subscriber.clone(),
                from,
                through,
                after,
                query.work_after.clone(),
                query.work_done,
                query.limit,
                now,
            )?;
            let page_json = json_string(&page)?;
            check_work_delivery_page(&page_json)?;
            tx.execute(
                "UPDATE hub_work_deliveries SET page_after = ?2, page_work_after = ?3,
                     page_work_done = ?4, next_after = ?5, next_work_after = ?6,
                     next_work_done = ?7, page = ?8, complete = ?9, updated_at = ?10
                 WHERE id = ?1",
                params![
                    delivery,
                    page.after,
                    page.work_after,
                    query.work_done,
                    page.next_after,
                    page.next_work_after,
                    page.next_work_done,
                    page_json,
                    page.complete,
                    now
                ],
            )?;
            tx.commit()?;
            return Ok(page);
        }
        if query.through.is_some()
            || query.work_after.is_some()
            || query.work_done
            || query.after.is_some_and(|after| after != ack_cursor)
        {
            return Err(HubError::Invalid(
                "a new delivery starts at the acknowledged cursor without paging cursors".into(),
            ));
        }
        let released: i64 = tx.query_row(
            "SELECT COALESCE(SUM(CASE WHEN acknowledged = 0 THEN 4194304
                        ELSE length(CAST(page AS BLOB)) + 256 END), 0)
             FROM hub_work_deliveries WHERE updated_at < ?1
               AND provider = ?2 AND host = ?3 AND repository = ?4 AND repository_id IS ?5",
            params![
                now.saturating_sub(86_400),
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id
            ],
            |row| row.get(0),
        )?;
        tx.execute(
            "DELETE FROM hub_work_deliveries WHERE updated_at < ?1
               AND provider = ?2 AND host = ?3 AND repository = ?4 AND repository_id IS ?5",
            params![
                now.saturating_sub(86_400),
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id
            ],
        )?;
        let (owner_open, token_open): (i64, i64) = tx.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN subscriber_token = ?6 THEN 1 ELSE 0 END), 0)
             FROM hub_work_deliveries
             WHERE owner = ?1 AND provider = ?2 AND host = ?3 AND repository = ?4
               AND repository_id IS ?5 AND acknowledged = 0",
            params![
                who.owner.id,
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                who.token
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if owner_open >= 16 || token_open >= 8 {
            return Err(HubError::Invalid(
                "too many unacknowledged briefing deliveries".into(),
            ));
        }
        let through = work_event_high_water(&tx, &who, ack_cursor)?;
        let delivery = new_id("dlv")?;
        let page = briefing_page(
            &tx,
            &who,
            Some(delivery.clone()),
            subscriber.clone(),
            ack_cursor,
            through,
            ack_cursor,
            None,
            false,
            query.limit,
            now,
        )?;
        let page_json = json_string(&page)?;
        check_work_delivery_page(&page_json)?;
        tx.execute(
            "INSERT INTO hub_work_deliveries
                (id, owner, provider, host, repository, repository_id, subscriber_token,
                 subscriber_session,
                 from_seq, through_seq,
                 page_after, page_work_after, page_work_done, next_after, next_work_after,
                 next_work_done, page, complete, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?9, NULL, 0, ?11, ?12, ?13,
                     ?14, ?15, ?16, ?16)",
            params![
                delivery,
                who.owner.id,
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                who.token,
                subscriber_key,
                ack_cursor,
                through,
                page.next_after,
                page.next_work_after,
                page.next_work_done,
                page_json,
                page.complete,
                now
            ],
        )?;
        adjust_work_payload_capacity(
            &tx,
            &who,
            WORK_DELIVERY_RESERVATION_BYTES
                .checked_sub(released)
                .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?,
            now,
        )?;
        tx.commit()?;
        Ok(page)
    }

    pub(super) fn work_ack(&self, token: &str, ack: &BriefingAck, now: i64) -> Result<()> {
        ack.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let (through, page, acknowledged, subscriber_key) = tx
            .query_row(
                "SELECT through_seq, page, acknowledged, subscriber_session
                 FROM hub_work_deliveries
                 WHERE id = ?1 AND owner = ?2 AND provider = ?3 AND host = ?4
                   AND repository = ?5 AND repository_id IS ?6 AND subscriber_token = ?7
                   AND complete = 1",
                params![
                    ack.delivery,
                    who.owner.id,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    who.token
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| HubError::Invalid("delivery is unknown or incomplete".into()))?;
        let changed = tx.execute(
            "UPDATE hub_work_acks SET cursor = MAX(cursor, ?6), updated_at = ?7
             WHERE owner = ?1 AND provider = ?2 AND host = ?3 AND repository = ?4
               AND repository_id IS ?5 AND subscriber_token = ?8
               AND subscriber_session = ?9",
            params![
                who.owner.id,
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                through,
                now,
                who.token,
                subscriber_key
            ],
        )?;
        if changed == 0 {
            tx.execute(
                "INSERT INTO hub_work_acks
                    (owner, provider, host, repository, repository_id, cursor, updated_at,
                     subscriber_token, subscriber_session)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    who.owner.id,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    through,
                    now,
                    who.token,
                    subscriber_key
                ],
            )?;
        }
        tx.execute(
            "UPDATE hub_work_deliveries SET acknowledged = 1, updated_at = ?2 WHERE id = ?1",
            params![ack.delivery, now],
        )?;
        if !acknowledged {
            adjust_work_payload_capacity(
                &tx,
                &who,
                work_payload_row_bytes(page.len())?
                    .checked_sub(WORK_DELIVERY_RESERVATION_BYTES)
                    .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?,
                now,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn work_briefing_preview_for(
        &self,
        token: &str,
        subscriber: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<Briefing> {
        BriefingQuery {
            subscriber: subscriber.map(str::to_owned),
            limit,
            ..BriefingQuery::default()
        }
        .validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let subscriber_key = subscriber.unwrap_or("");
        let after = tx
            .query_row(
                "SELECT cursor FROM hub_work_acks
                 WHERE owner = ?1 AND provider = ?2 AND host = ?3 AND repository = ?4
                   AND repository_id IS ?5 AND subscriber_token = ?6
                   AND subscriber_session = ?7",
                params![
                    who.owner.id,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    who.token,
                    subscriber_key
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0);
        let through = work_event_high_water(&tx, &who, after)?;
        let page = briefing_page(
            &tx,
            &who,
            None,
            subscriber.map(str::to_owned),
            after,
            through,
            after,
            None,
            false,
            limit,
            now,
        )?;
        tx.commit()?;
        Ok(page)
    }

    pub(super) fn work_overview(
        &self,
        token: &str,
        query: &WorkOverviewQuery,
        now: i64,
    ) -> Result<WorkOverview> {
        self.overview_for(&WorkReader::Token(token), query, now)
    }

    pub(super) fn repository_work_overview(
        &self,
        owner: &User,
        repository: &str,
        repository_id: i64,
        query: &WorkOverviewQuery,
        now: i64,
    ) -> Result<WorkOverview> {
        let reader = WorkReader::Person {
            owner,
            repository,
            repository_id,
        };
        self.overview_for(&reader, query, now)
    }

    pub(super) fn work_scope_check_in_checkout(
        &self,
        token: &str,
        session: &str,
        scope: &[String],
        checkout_id: Option<&str>,
        now: i64,
    ) -> Result<WorkScopeCheck> {
        crate::hub::intent::text("session", session, 255)?;
        crate::hub::work::validate_checkout_id(checkout_id)?;
        let requested_scope = normalized_scope(scope)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        // CROSS JOIN keeps SQLite's join order: the session's participant rows first.
        let snapshots = {
            let mut statement = tx.prepare(
                "SELECT w.snapshot FROM hub_work_participants p
                 CROSS JOIN hub_work_items w ON p.work = w.id
                 WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                   AND w.repository_id IS ?4 AND w.state IN ('active','blocked')
                   AND p.token = ?5 AND p.session = ?6 AND p.generation = w.generation
                 ORDER BY w.id LIMIT 2",
            )?;
            statement
                .query_map(
                    params![
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        who.repository,
                        who.repository_id,
                        who.token,
                        session
                    ],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        if snapshots.len() > 1 {
            return Err(HubError::Invalid(
                "session participates in more than one unfinished work item".into(),
            ));
        }
        let eligible = !snapshots.is_empty();
        let fallback = if eligible {
            None
        } else {
            tx.query_row(
                "SELECT w.snapshot FROM hub_work_participants p
                 CROSS JOIN hub_work_items w ON p.work = w.id
                 WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                   AND w.repository_id IS ?4 AND p.token = ?5 AND p.session = ?6
                 ORDER BY w.updated_at DESC, w.id LIMIT 1",
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    who.token,
                    session
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        };
        let mut item = snapshots
            .into_iter()
            .next()
            .or(fallback)
            .map(|snapshot| json_value::<WorkItem>(&snapshot))
            .transpose()?;
        if let Some(item) = &mut item {
            project_claim(&tx, item, now)?;
        }
        if let Some(checkout) = checkout_id {
            let exclude = item
                .as_ref()
                .filter(|_| eligible)
                .map(|work| work.id.as_str());
            let fresh = super::work_leases::lease_clock_fresh(&tx, now)?;
            super::work_leases::check_checkout_available(&tx, &who, checkout, exclude, now, fresh)?;
        }
        let uncovered_scope = if eligible {
            item.as_ref().map_or_else(
                || requested_scope.clone(),
                |item| uncovered_scope(&item.scope, &requested_scope),
            )
        } else {
            requested_scope.clone()
        };
        tx.commit()?;
        Ok(WorkScopeCheck {
            item,
            requested_scope,
            uncovered_scope,
        })
    }

    pub(super) fn claim_merge_prompt(&self, work: &str, audience: &str, now: i64) -> Result<bool> {
        let conn = self.conn();
        let inserted = conn.execute(
            "INSERT INTO hub_work_merge_prompts (work, audience, delivered_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (work, audience) DO NOTHING",
            params![work, audience, now],
        )?;
        Ok(inserted == 1)
    }

    pub(super) fn unclaim_merge_prompt(&self, work: &str, audience: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM hub_work_merge_prompts WHERE work = ?1 AND audience = ?2",
            params![work, audience],
        )?;
        Ok(())
    }

    pub(super) fn repository_unreserved_merged_work(
        &self,
        owner: &User,
        repository: &str,
        repository_id: i64,
        limit: usize,
        now: i64,
    ) -> Result<Vec<WorkItem>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let catchup_repository = repository_namespace(repository, Some(repository_id));
        let catchup_key = catchup_repository_key(Some(repository_id));
        let settled = settled_work_sql("w", "w.state", "w.branch", "w.snapshot", [1, 2, 5, 6, 7]);
        let mut items = {
            let mut statement = tx.prepare(&format!(
                "SELECT w.snapshot FROM hub_work_items w
                 WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3 AND w.repository_id = ?4
                   AND w.state <> 'finished' AND w.reservation_basis IS NULL AND {settled}
                 ORDER BY w.id LIMIT ?8"
            ))?;
            statement
                .query_map(
                    params![
                        owner.identity.provider,
                        owner.identity.host,
                        repository,
                        repository_id,
                        catchup_repository,
                        catchup_key,
                        AUTO_PAUSE_SUMMARY,
                        i64::try_from(limit).unwrap_or(i64::MAX)
                    ],
                    |row| row.get::<_, String>(0),
                )?
                .map(|snapshot| json_value::<WorkItem>(&snapshot?))
                .collect::<Result<Vec<_>>>()?
        };
        project_claims(&tx, &mut items, now)?;
        tx.commit()?;
        Ok(items)
    }

    pub(super) fn session_led_work(&self, token: &str, session: &str) -> Result<Vec<WorkItem>> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT snapshot FROM hub_work_items
             WHERE lead_token = ?1 AND lead_session = ?2 AND state <> 'finished'
             ORDER BY id LIMIT 5",
        )?;
        statement
            .query_map(params![token, session], |row| row.get::<_, String>(0))?
            .map(|snapshot| json_value::<WorkItem>(&snapshot?))
            .collect()
    }

    pub(super) fn merge_prompt_claimed(&self, work: &str, audience: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM hub_work_merge_prompts WHERE work = ?1 AND audience = ?2)",
            params![work, audience],
            |row| row.get::<_, bool>(0),
        )?)
    }
}
