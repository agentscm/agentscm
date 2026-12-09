use super::*;

pub(super) fn coordination_event(
    kind: &'static str,
    request: &str,
    now: i64,
    data: serde_json::Value,
) -> Result<Event> {
    let mut event = Event::new(kind, request, data)?;
    event.at = now;
    Ok(event)
}

pub(super) fn coordination_lead(item: &WorkItem) -> CoordinationAgent {
    let participant = item.participants.iter().find(|participant| {
        participant.token == item.lead_token && participant.session == item.lead_session
    });
    CoordinationAgent {
        token: item.lead_token.clone(),
        agent: item.lead_agent.clone(),
        session: item.lead_session.clone(),
        owner: participant.map_or_else(
            || item.owner.clone(),
            |participant| participant.owner.clone(),
        ),
        login: participant.map_or_else(
            || item.owner_login.clone(),
            |participant| participant.login.clone(),
        ),
    }
}

pub(super) fn coordination_request_at(
    tx: &Transaction<'_>,
    who: &WorkWho,
    request: &str,
    through: i64,
    now: i64,
) -> Result<Option<CoordinationRequest>> {
    let row = tx
        .query_row(
            "SELECT r.requester_owner, r.requester_token, r.requester_agent,
                    r.requester_session, u.login, v.proposed_work, r.source_provider,
                    r.source_host, r.source_repository, r.source_issue, r.request_key,
                    r.proposed_title, r.proposed_scope, v.status, r.created_at, v.updated_at,
                    r.created_seq, v.event_seq
             FROM hub_coordination_requests r
             JOIN hub_users u ON u.id = r.requester_owner
             JOIN hub_coordination_versions v ON v.request = r.id
             WHERE r.id = ?1 AND r.provider = ?2 AND r.host = ?3
               AND r.repository = ?4 AND r.repository_id IS ?5
               AND v.event_seq = (SELECT MAX(v2.event_seq) FROM hub_coordination_versions v2
                                  WHERE v2.request = r.id AND v2.event_seq <= ?6)",
            params![
                request,
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                through
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, i64>(14)?,
                    row.get::<_, i64>(15)?,
                    row.get::<_, i64>(16)?,
                    row.get::<_, i64>(17)?,
                ))
            },
        )
        .optional()?;
    let Some((
        requester_owner,
        requester_token,
        requester_agent,
        requester_session,
        requester_login,
        proposed_work,
        source_provider,
        source_host,
        source_repository,
        source_issue,
        request_key,
        proposed_title,
        proposed_scope,
        stored_status,
        created_at,
        updated_at,
        created_seq,
        updated_seq,
    )) = row
    else {
        return Ok(None);
    };
    let source = match (
        source_provider,
        source_host,
        source_repository,
        source_issue,
    ) {
        (Some(provider), Some(host), Some(repository), Some(issue)) => {
            Some(crate::hub::work::ForgeWorkRef {
                provider,
                host,
                repository,
                issue,
            })
        }
        (None, None, None, None) => None,
        _ => {
            return Err(HubError::Unavailable(
                "invalid coordination proposal source".into(),
            ));
        }
    };
    let mut targets = Vec::new();
    let mut statement = tx.prepare(
        "SELECT work, reasons, reasons_complete FROM hub_coordination_targets
         WHERE request = ?1 ORDER BY work",
    )?;
    let rows = statement
        .query_map([request], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (work, reasons, reasons_complete) in rows {
        let item = scoped_work(tx, who, &work, now)?
            .ok_or_else(|| HubError::Unavailable("coordination target work is missing".into()))?;
        targets.push(CoordinationTarget {
            work_id: work,
            lead: coordination_lead(&item),
            generation: item.generation,
            reasons: json_value(&reasons)?,
            reasons_complete,
        });
    }
    let mut acknowledgements = Vec::new();
    let mut statement = tx.prepare(
        "SELECT target_work, token, agent, session, owner, login, generation, through_seq,
                acknowledged_at, event_seq
         FROM hub_coordination_acknowledgements a
         WHERE request = ?1 AND event_seq <= ?2
           AND event_seq = (SELECT MAX(a2.event_seq) FROM hub_coordination_acknowledgements a2
                            WHERE a2.request = a.request AND a2.target_work = a.target_work
                              AND a2.token = a.token AND a2.session = a.session
                              AND a2.generation = a.generation AND a2.event_seq <= ?2)
         ORDER BY CASE WHEN
             (a.target_work = '' AND a.token = ?4 AND a.session = ?5 AND a.generation = 0)
             OR EXISTS (SELECT 1 FROM hub_coordination_targets t
                        JOIN hub_work_items w ON w.id = t.work
                        WHERE t.request = a.request AND t.work = a.target_work
                          AND w.lead_token = a.token AND w.lead_session = a.session
                          AND w.generation = a.generation)
             THEN 0 ELSE 1 END, event_seq DESC LIMIT ?3",
    )?;
    let rows = statement
        .query_map(
            params![
                request,
                through,
                MAX_PROJECTED_COORDINATION_UPDATES + 1,
                requester_token,
                requester_session
            ],
            |row| {
                Ok(CoordinationAcknowledgement {
                    target_work_id: match row.get::<_, String>(0)?.as_str() {
                        "" => None,
                        value => Some(value.to_owned()),
                    },
                    agent: CoordinationAgent {
                        token: row.get(1)?,
                        agent: row.get(2)?,
                        session: row.get(3)?,
                        owner: row.get(4)?,
                        login: row.get(5)?,
                    },
                    generation: row.get(6)?,
                    through_seq: row.get(7)?,
                    acknowledged_at: row.get(8)?,
                    seq: row.get(9)?,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let acknowledgements_complete = rows.len() <= MAX_PROJECTED_COORDINATION_UPDATES as usize;
    acknowledgements.extend(
        rows.into_iter()
            .take(MAX_PROJECTED_COORDINATION_UPDATES as usize),
    );
    let mut responses = Vec::new();
    let mut statement = tx.prepare(
        "SELECT id, operation_id, target_work, token, agent, session, owner, login,
                target_generation, kind, note, created_at, event_seq, via, released_paths,
                source_revision, pickup_state, pickup_at
         FROM hub_coordination_responses WHERE request = ?1 AND event_seq <= ?2
         ORDER BY CASE WHEN EXISTS (
             SELECT 1 FROM hub_coordination_targets t JOIN hub_work_items w ON w.id = t.work
             WHERE t.request = hub_coordination_responses.request
               AND t.work = hub_coordination_responses.target_work
               AND w.lead_token = hub_coordination_responses.token
               AND w.lead_session = hub_coordination_responses.session
               AND w.generation = hub_coordination_responses.target_generation)
             THEN 0 ELSE 1 END, event_seq DESC LIMIT ?3",
    )?;
    let rows = statement
        .query_map(
            params![request, through, MAX_PROJECTED_COORDINATION_UPDATES + 1],
            |row| {
                let kind: String = row.get(9)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, i64>(8)?,
                    kind,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, i64>(11)?,
                    row.get::<_, i64>(12)?,
                    row.get::<_, Option<String>>(13)?,
                    row.get::<_, Option<String>>(14)?,
                    row.get::<_, Option<String>>(15)?,
                    row.get::<_, Option<String>>(16)?,
                    row.get::<_, Option<i64>>(17)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let responses_complete = rows.len() <= MAX_PROJECTED_COORDINATION_UPDATES as usize;
    for (
        id,
        operation_id,
        target_work_id,
        token,
        agent,
        session,
        owner,
        login,
        target_generation,
        kind,
        note,
        at,
        seq,
        via,
        released_paths,
        source_revision,
        pickup_state,
        pickup_at,
    ) in rows
        .into_iter()
        .take(MAX_PROJECTED_COORDINATION_UPDATES as usize)
    {
        responses.push(CoordinationResponse {
            id,
            operation_id,
            target_work_id,
            responder: CoordinationAgent {
                token,
                agent,
                session,
                owner,
                login,
            },
            target_generation,
            kind: parse_response_kind(&kind)?,
            note,
            via,
            released_paths: released_paths
                .map(|paths| json_value(&paths))
                .transpose()?
                .unwrap_or_default(),
            source_revision,
            pickup: ResponsePickup::stored(pickup_state, pickup_at)?,
            created_at: at,
            seq,
        });
    }
    let status = parse_status(&stored_status)?;
    let requester_unavailable = !agent_can_act(tx, &requester_token, now)?;
    Ok(Some(CoordinationRequest {
        holder_intents: None,
        id: request.to_owned(),
        requester: CoordinationAgent {
            token: requester_token,
            agent: requester_agent,
            session: requester_session,
            owner: requester_owner,
            login: requester_login,
        },
        proposal: CoordinationProposal {
            work_id: proposed_work,
            source,
            request_key,
            title: proposed_title,
            scope: json_value(&proposed_scope)?,
        },
        targets,
        status,
        acknowledgements,
        acknowledgements_complete,
        responses,
        responses_complete,
        created_at,
        updated_at,
        created_seq,
        updated_seq,
        requester_unavailable,
        requested_paths: None,
        released_paths: Vec::new(),
        released_paths_complete: true,
    }))
}

fn coordination_all_targets_responded(tx: &Transaction<'_>, request: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM hub_coordination_targets t
             JOIN hub_work_items w ON w.id = t.work
             WHERE t.request = ?1 AND NOT EXISTS (
                 SELECT 1 FROM hub_coordination_responses r
                 WHERE r.request = t.request AND r.target_work = t.work
                   AND r.token = w.lead_token AND r.session = w.lead_session
                   AND r.target_generation = w.generation
             )
         )",
        [request],
        |row| row.get(0),
    )?)
}

fn coordination_was_initially_bound(tx: &Transaction<'_>, request: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT proposed_work IS NOT NULL FROM hub_coordination_versions
         WHERE request = ?1 ORDER BY event_seq LIMIT 1",
        [request],
        |row| row.get(0),
    )?)
}

pub(super) fn coordination_payload_bytes(parts: &[&str], event: &Event) -> Result<i64> {
    parts
        .iter()
        .try_fold(work_event_payload_bytes(event)?, |total, part| {
            total
                .checked_add(work_payload_row_bytes(part.len())?)
                .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))
        })
}

pub(super) fn create_coordination_request(
    tx: &Transaction<'_>,
    who: &WorkWho,
    requester_session: &str,
    proposal: CoordinationProposal,
    overlaps: &[WorkScopeOverlap],
    now: i64,
) -> Result<CoordinationRequest> {
    let mut target_ids = overlaps
        .iter()
        .map(|overlap| overlap.item.id.clone())
        .collect::<Vec<_>>();
    target_ids.sort();
    target_ids.dedup();
    let identity = if let Some(work) = &proposal.work_id {
        json_string(&("work", work))?
    } else if let Some(source) = &proposal.source {
        json_string(&("source", source))?
    } else if let Some(key) = &proposal.request_key
        && !crate::hub::coordination::is_automatic_request_key(key)
    {
        json_string(&("request", key))?
    } else {
        json_string(&("automatic", &proposal.title))?
    };
    let fingerprint = lower_hex_of(
        json_string(&(
            (&who.token, requester_session),
            overlaps
                .first()
                .map(|overlap| overlap.item.repository.as_str()),
            &identity,
            &proposal.title,
            &proposal.scope,
            &target_ids,
        ))?
        .as_bytes(),
    );
    let existing: Option<String> = tx
        .query_row(
            "SELECT id FROM hub_coordination_requests
             WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
               AND fingerprint = ?5 AND status IN ('pending', 'responded')",
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                fingerprint
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        return coordination_request_at(tx, who, &existing, i64::MAX, now)?
            .ok_or_else(|| HubError::Unavailable("coordination request disappeared".into()));
    }
    let (active, owner_active, token_active): (i64, i64, i64) = tx.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN requester_owner = ?5 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN requester_token = ?6 THEN 1 ELSE 0 END), 0)
         FROM hub_coordination_requests
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND status IN ('pending', 'responded')",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id,
            who.owner.id,
            who.token
        ],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if active >= MAX_ACTIVE_COORDINATION_REQUESTS
        || owner_active >= MAX_ACTIVE_COORDINATION_REQUESTS_PER_OWNER
        || token_active >= MAX_ACTIVE_COORDINATION_REQUESTS_PER_TOKEN
    {
        return Err(who.capacity(CapacityLimit::CoordinationRequests));
    }
    let id = new_id("crq")?;
    // Automatic requests are built from work scopes that are already in their
    // canonical storage form (directory entries end in `/`). Re-normalizing
    // that internal form would reject a valid scope expansion such as `ui/**`.
    let scope = json_string(&proposal.scope)?;
    let targets = json_string(&target_ids)?;
    let event = coordination_event(
        "coordination_requested",
        &id,
        now,
        json!({"requester": who.token, "session": requester_session,
            "proposal": &proposal, "targets": &target_ids}),
    )?;
    let seq = append(tx, &event)?;
    let (source_provider, source_host, source_repository, source_issue) = proposal
        .source
        .as_ref()
        .map_or((None, None, None, None), |source| {
            (
                Some(source.provider.as_str()),
                Some(source.host.as_str()),
                Some(source.repository.as_str()),
                Some(source.issue.as_str()),
            )
        });
    tx.execute(
        "INSERT INTO hub_coordination_requests
            (id, provider, host, repository, repository_id, requester_owner, requester_token,
             requester_agent, requester_session, proposed_work, source_provider, source_host,
             source_repository, source_issue, request_key, proposed_title, proposed_scope,
             fingerprint, status, created_at, updated_at, created_seq, updated_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                 ?15, ?16, ?17, ?18, 'pending', ?19, ?19, ?20, ?20)",
        params![
            id,
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id,
            who.owner.id,
            who.token,
            who.agent,
            requester_session,
            proposal.work_id,
            source_provider,
            source_host,
            source_repository,
            source_issue,
            proposal.request_key,
            proposal.title,
            scope,
            fingerprint,
            now,
            seq
        ],
    )?;
    let mut target_payloads = Vec::new();
    for overlap in overlaps {
        let reasons_complete = overlap.reasons.len() <= MAX_COORDINATION_REASONS_PER_TARGET;
        let reasons = json_string(
            &overlap
                .reasons
                .iter()
                .take(MAX_COORDINATION_REASONS_PER_TARGET)
                .cloned()
                .collect::<Vec<_>>(),
        )?;
        tx.execute(
            "INSERT INTO hub_coordination_targets
                (request, work, original_generation, reasons, reasons_complete)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id,
                overlap.item.id,
                overlap.item.generation,
                reasons,
                reasons_complete
            ],
        )?;
        target_payloads.push(reasons);
    }
    tx.execute(
        "INSERT INTO hub_coordination_versions
            (request, event_seq, status, proposed_work, updated_at)
         VALUES (?1, ?2, 'pending', ?3, ?4)",
        params![id, seq, proposal.work_id, now],
    )?;
    let mut parts = vec![scope.as_str(), targets.as_str(), proposal.title.as_str()];
    parts.extend(target_payloads.iter().map(String::as_str));
    adjust_work_payload_capacity(tx, who, coordination_payload_bytes(&parts, &event)?, now)?;
    coordination_request_at(tx, who, &id, seq, now)?
        .ok_or_else(|| HubError::Unavailable("coordination request was not stored".into()))
}

pub(super) fn coordination_is_requester(
    request: &CoordinationRequest,
    who: &WorkWho,
    session: &str,
) -> bool {
    request.requester.token == who.token && request.requester.session == session
}

fn coordination_target_for<'a>(
    request: &'a CoordinationRequest,
    work: &str,
    who: &WorkWho,
    session: &str,
) -> Option<&'a CoordinationTarget> {
    request.targets.iter().find(|target| {
        target.work_id == work && target.lead.token == who.token && target.lead.session == session
    })
}

pub(super) fn save_coordination_version(
    tx: &Transaction<'_>,
    request: &str,
    status: CoordinationStatus,
    proposed_work: Option<&str>,
    now: i64,
    seq: i64,
) -> Result<()> {
    tx.execute(
        "UPDATE hub_coordination_requests
         SET status = ?2, proposed_work = ?3,
             source_provider = CASE WHEN ?3 IS NULL THEN source_provider ELSE NULL END,
             source_host = CASE WHEN ?3 IS NULL THEN source_host ELSE NULL END,
             source_repository = CASE WHEN ?3 IS NULL THEN source_repository ELSE NULL END,
             source_issue = CASE WHEN ?3 IS NULL THEN source_issue ELSE NULL END,
             request_key = CASE WHEN ?3 IS NULL THEN request_key ELSE NULL END,
             updated_at = ?4, updated_seq = ?5 WHERE id = ?1",
        params![request, status_name(status), proposed_work, now, seq],
    )?;
    tx.execute(
        "INSERT INTO hub_coordination_versions
            (request, event_seq, status, proposed_work, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![request, seq, status_name(status), proposed_work, now],
    )?;
    Ok(())
}

pub(super) fn bind_coordination_request(
    tx: &Transaction<'_>,
    who: &WorkWho,
    session: &str,
    item: &WorkItem,
    now: i64,
) -> Result<()> {
    let source_match = match &item.source {
        WorkSource::Native { request_key } => (
            "r.request_key = ?6",
            Some(request_key.as_str()),
            None,
            None,
            None,
            None,
        ),
        WorkSource::Forge {
            provider,
            host,
            repository,
            issue,
        } => (
            "r.source_provider = ?7 AND r.source_host = ?8 AND r.source_repository = ?9 AND r.source_issue = ?10",
            None,
            Some(provider.as_str()),
            Some(host.as_str()),
            Some(repository.as_str()),
            Some(issue.as_str()),
        ),
    };
    let sql = format!(
        "SELECT r.id FROM hub_coordination_requests r
         WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3 AND r.repository_id IS ?4
           AND r.requester_token = ?5 AND r.requester_session = ?11
           AND r.proposed_work IS NULL AND r.status IN ('pending', 'responded')
           AND ({}) ORDER BY r.created_seq DESC LIMIT 1",
        source_match.0
    );
    let mut request: Option<String> = tx
        .query_row(
            &sql,
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                who.token,
                source_match.1,
                source_match.2,
                source_match.3,
                source_match.4,
                source_match.5,
                session
            ],
            |row| row.get(0),
        )
        .optional()?;
    if request.is_none()
        && matches!(&item.source, WorkSource::Native { request_key }
            if crate::hub::coordination::is_automatic_request_key(request_key))
    {
        let mut statement = tx.prepare(
            "SELECT id, proposed_scope FROM hub_coordination_requests
             WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
               AND requester_token = ?5 AND requester_session = ?6 AND proposed_work IS NULL
               AND status IN ('pending', 'responded') AND proposed_title = ?7
             ORDER BY created_seq DESC",
        )?;
        let candidates = statement
            .query_map(
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    who.token,
                    session,
                    item.title
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        request = candidates.into_iter().find_map(|(id, scope)| {
            json_value::<Vec<String>>(&scope)
                .ok()
                .filter(|proposal_scope| uncovered_scope(proposal_scope, &item.scope).is_empty())
                .map(|_| id)
        });
    }
    let Some(request) = request else {
        return Ok(());
    };
    let event = coordination_event(
        "coordination_bound",
        &request,
        now,
        json!({"work_id": item.id}),
    )?;
    let seq = append(tx, &event)?;
    save_coordination_version(
        tx,
        &request,
        CoordinationStatus::Pending,
        Some(&item.id),
        now,
        seq,
    )?;
    adjust_work_payload_capacity(
        tx,
        who,
        coordination_payload_bytes(&[&item.id], &event)?,
        now,
    )
}

pub(super) fn retarget_coordination_requests(
    tx: &Transaction<'_>,
    who: &WorkWho,
    work: &str,
    generation: i64,
    lead_session: &str,
    now: i64,
) -> Result<()> {
    let mut statement = tx.prepare(
        "SELECT r.id, r.proposed_work FROM hub_coordination_requests r
         JOIN hub_coordination_targets t ON t.request = r.id
         WHERE t.work = ?1 AND r.status IN ('pending', 'responded')
         ORDER BY r.id LIMIT 101",
    )?;
    let rows = statement
        .query_map([work], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if rows.len() > MAX_ACTIVE_COORDINATION_REQUESTS as usize {
        return Err(who.capacity(CapacityLimit::CoordinationRequests));
    }
    for (request, proposed_work) in rows {
        let event = coordination_event(
            "coordination_retargeted",
            &request,
            now,
            json!({"work_id": work, "lead_token": who.token,
                "lead_session": lead_session, "generation": generation}),
        )?;
        let seq = append(tx, &event)?;
        save_coordination_version(
            tx,
            &request,
            CoordinationStatus::Pending,
            proposed_work.as_deref(),
            now,
            seq,
        )?;
        adjust_work_payload_capacity(tx, who, coordination_payload_bytes(&[work], &event)?, now)?;
    }
    Ok(())
}

fn coordination_operation_replay(
    tx: &Transaction<'_>,
    request: &str,
    operation: &str,
    kind: &str,
    payload: &str,
) -> Result<bool> {
    let previous = tx
        .query_row(
            "SELECT kind, payload FROM hub_coordination_operations
             WHERE request = ?1 AND operation_id = ?2",
            params![request, operation],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    match previous {
        None => Ok(false),
        Some((previous_kind, previous_payload))
            if previous_kind == kind && previous_payload == payload =>
        {
            Ok(true)
        }
        Some(_) => Err(HubError::Invalid(
            "coordination operation_id was already used for another request".into(),
        )),
    }
}

fn coordination_page(
    tx: &Transaction<'_>,
    who: &WorkWho,
    session: Option<&str>,
    cursor: (i64, Option<i64>, bool),
    limit: usize,
    now: i64,
) -> Result<CoordinationInbox> {
    let (after, requested_through, pending_only) = cursor;
    let retention_floor: i64 = tx
        .query_row(
            "SELECT event_floor_seq FROM hub_coordination_retention
             WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4",
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id
            ],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let through = requested_through.unwrap_or(
        tx.query_row("SELECT COALESCE(MAX(seq), 0) FROM hub_events", [], |row| {
            row.get::<_, i64>(0)
        })?
        .max(retention_floor)
        .max(after),
    );
    let addressed = if session.is_some() {
        "AND (r.requester_token = ?7 AND r.requester_session = ?8
              OR EXISTS (SELECT 1 FROM hub_coordination_targets t
                         JOIN hub_work_items w ON w.id = t.work
                         WHERE t.request = r.id AND w.lead_token = ?7 AND w.lead_session = ?8))"
    } else {
        ""
    };
    let status = if pending_only {
        "AND v.status IN ('pending', 'responded')"
    } else {
        ""
    };
    let sql = format!(
        "SELECT r.id, v.event_seq FROM hub_coordination_requests r
         JOIN hub_coordination_versions v ON v.request = r.id
         WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3 AND r.repository_id IS ?4
           AND v.event_seq > ?5 AND v.event_seq <= ?6
           AND v.event_seq = (SELECT MAX(v2.event_seq) FROM hub_coordination_versions v2
                              WHERE v2.request = r.id AND v2.event_seq <= ?6)
           {status}
           {addressed}
         ORDER BY v.event_seq, r.id LIMIT ?9"
    );
    let session_name = session;
    let session = session.unwrap_or("");
    let mut statement = tx.prepare(&sql)?;
    let rows = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                after,
                through,
                who.token,
                session,
                i64::try_from(limit + 1).unwrap_or(i64::MAX)
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut complete = rows.len() <= limit;
    let rows = rows.into_iter().take(limit).collect::<Vec<_>>();
    let mut next_after = after;
    let mut requests = Vec::new();
    let mut bytes = 0_usize;
    for (id, seq) in rows {
        let mut request = coordination_request_at(tx, who, &id, through, now)?
            .ok_or_else(|| HubError::Unavailable("coordination page changed during read".into()))?;
        if request.requester.token == who.token
            && Some(request.requester.session.as_str()) == session_name
            && let Some((hold, released, released_complete)) =
                requested_paths_hold(tx, who, &request, now)
        {
            request.requested_paths = Some(hold);
            request.released_paths = released;
            request.released_paths_complete = released_complete;
        }
        let request_bytes = json_string(&request)?.len();
        if !requests.is_empty() && bytes.saturating_add(request_bytes) > MAX_BRIEFING_BYTES {
            complete = false;
            break;
        }
        if request_bytes > MAX_BRIEFING_BYTES {
            return Err(HubError::Unavailable(
                "one coordination request exceeds the page byte limit".into(),
            ));
        }
        bytes = bytes.saturating_add(request_bytes);
        next_after = seq;
        requests.push(request);
    }
    Ok(CoordinationInbox {
        holder_intents: None,
        merged_pulls: Default::default(),
        from: after,
        through,
        next_after,
        requests,
        complete,
        retention_gap: after < retention_floor,
    })
}

/// Whether the paths an open request asks for are still held by another lead's reservation or
/// another token's live intent, and while some are, which of them are not. Only the requester's
/// own inbox asks, and a failed read says unknown rather than failing the page.
fn requested_paths_hold(
    tx: &Transaction<'_>,
    who: &WorkWho,
    request: &CoordinationRequest,
    now: i64,
) -> Option<(RequestedPathsHold, Vec<String>, bool)> {
    if !matches!(
        request.status,
        CoordinationStatus::Pending | CoordinationStatus::Responded
    ) {
        return None;
    }
    let read = || -> Result<(bool, Vec<String>, bool)> {
        let scope = &request.proposal.scope;
        if !scope_held(tx, who, request, scope, now)? {
            return Ok((false, Vec::new(), true));
        }
        let mut released = Vec::new();
        let mut complete = scope.len() <= MAX_RELEASED_PATHS;
        if scope.len() <= MAX_RELEASED_PATHS {
            let events = {
                let mut statement = tx.prepare(
                    "SELECT data FROM hub_events
                     WHERE subject = ?1 AND kind = 'coordination_target_released'
                     ORDER BY seq DESC LIMIT ?2",
                )?;
                statement
                    .query_map(params![request.id, MAX_RELEASE_EVENTS + 1], |row| {
                        row.get::<_, String>(0)
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            // Past the bound the history is incomplete, so no path is reported released.
            let mut candidates = if events.len() as i64 > MAX_RELEASE_EVENTS {
                complete = false;
                Vec::new()
            } else {
                crate::hub::coordination::held_candidates(scope, &events)
            };
            if candidates.len() > MAX_RELEASED_PATHS {
                complete = false;
                candidates.truncate(MAX_RELEASED_PATHS);
            }
            for spec in candidates {
                if !scope_held(tx, who, request, std::slice::from_ref(&spec), now)? {
                    released.push(crate::hub::coordination::display_spec(&spec));
                }
            }
            released.sort();
        }
        Ok((true, released, complete))
    };
    Some(match read() {
        Ok((true, released, complete)) => (RequestedPathsHold::Held, released, complete),
        Ok((false, ..)) => (RequestedPathsHold::Released, Vec::new(), true),
        Err(_) => (RequestedPathsHold::Unknown, Vec::new(), true),
    })
}

fn scope_held(
    tx: &Transaction<'_>,
    who: &WorkWho,
    request: &CoordinationRequest,
    scope: &[String],
    now: i64,
) -> Result<bool> {
    let held_work = work_scope_overlaps(tx, who, scope, None, now)?
        .iter()
        .any(|overlap| {
            request.proposal.work_id.as_deref() != Some(overlap.item.id.as_str())
                && overlap.item.lead_token != who.token
        });
    if held_work {
        return Ok(true);
    }
    let keys = scope
        .iter()
        .map(|spec| crate::hub::intent::spec_key(spec).unwrap_or_else(|_| spec.clone()))
        .collect::<Vec<_>>();
    let (points, ranges) = probe_set(&keys);
    let rows = resolved_scope(
        tx,
        &who.owner.identity.host,
        &who.repository,
        who.repository_id,
    )?;
    let live = "SELECT 1 FROM hub_intent_paths p JOIN hub_intents i ON i.id = p.intent
         WHERE p.repository_scope = ?1 AND i.token <> ?2 AND p.expires_at > ?3";
    if !points.is_empty()
        && tx.query_row(
            &format!("SELECT EXISTS ({live} AND p.key IN (SELECT value FROM json_each(?4)))"),
            params![rows, who.token, now, json!(points).to_string()],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(true);
    }
    for (start, end) in ranges {
        if tx.query_row(
            &format!("SELECT EXISTS ({live} AND p.key >= ?4 AND p.key < ?5)"),
            params![rows, who.token, now, start, end],
            |row| row.get::<_, bool>(0),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl SqliteStore {
    pub(super) fn coordination_inbox(
        &self,
        token: &str,
        query: &CoordinationInboxQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        query.validate()?;
        let session = query
            .session
            .as_deref()
            .ok_or_else(|| HubError::Invalid("coordination inbox requires a session".into()))?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let page = coordination_page(
            &tx,
            &who,
            Some(session),
            (
                query.after.unwrap_or(0),
                query.through,
                query.after.is_none(),
            ),
            query.limit,
            now,
        )?;
        tx.commit()?;
        Ok(page)
    }

    pub(super) fn coordination_list(
        &self,
        token: &str,
        query: &CoordinationListQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        self.coordination_list_scoped(&WorkLifecycleReader::Token(token), query, now)
    }

    pub(super) fn coordination_list_scoped(
        &self,
        reader: &WorkLifecycleReader<'_>,
        query: &CoordinationListQuery,
        now: i64,
    ) -> Result<CoordinationInbox> {
        query.validate()?;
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
        let page = coordination_page(
            &tx,
            &who,
            None,
            (query.after.unwrap_or(0), query.through, query.active_only),
            query.limit,
            now,
        )?;
        tx.commit()?;
        Ok(page)
    }

    pub(super) fn coordination_ack_with_transport(
        &self,
        token: &str,
        ack: &CoordinationAck,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        ack.validate()?;
        if let Some(pickup) = &ack.pickup {
            return self.coordination_pickup(token, ack, pickup, now);
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let native_session = session_name(&tx, token, Some(ack.session.as_str()), now)?;
        session_lifecycle::check(&tx, token, &native_session, incarnation, now)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let request = coordination_request_at(&tx, &who, &ack.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Invalid("unknown coordination request".into()))?;
        let ack = &ack.with_led_target(&request, &who.token, &native_session);
        let (target, generation) = match &ack.target_work_id {
            None if coordination_is_requester(&request, &who, &native_session) => ("", 0),
            Some(work) => {
                let target = coordination_target_for(&request, work, &who, &native_session)
                    .ok_or(HubError::Unauthorized)?;
                (target.work_id.as_str(), target.generation)
            }
            None => return Err(HubError::Unauthorized),
        };
        let already = request.acknowledgements.iter().any(|receipt| {
            receipt.target_work_id.as_deref().unwrap_or("") == target
                && receipt.agent.token == who.token
                && receipt.agent.session == ack.session
                && receipt.generation == generation
                && receipt.through_seq >= ack.expected_updated_seq
        });
        if already {
            tx.commit()?;
            return Ok(request);
        }
        if request.updated_seq != ack.expected_updated_seq {
            return Err(HubError::Invalid(format!(
                "coordination request changed; current updated_seq is {}",
                request.updated_seq
            )));
        }
        let updates: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_coordination_acknowledgements WHERE request = ?1",
            [&request.id],
            |row| row.get(0),
        )?;
        if updates >= MAX_COORDINATION_UPDATES {
            return Err(who.capacity(CapacityLimit::CoordinationUpdates));
        }
        let event = coordination_event(
            "coordination_acknowledged",
            &request.id,
            now,
            json!({"target_work_id": ack.target_work_id, "token": who.token,
                "session": ack.session, "generation": generation,
                "through_seq": request.updated_seq}),
        )?;
        let seq = append(&tx, &event)?;
        tx.execute(
            "INSERT INTO hub_coordination_acknowledgements
                (request, target_work, token, agent, session, owner, login, generation,
                 through_seq, acknowledged_at, event_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                request.id,
                target,
                who.token,
                who.agent,
                ack.session,
                who.owner.id,
                who.owner.login,
                generation,
                seq,
                now,
                seq
            ],
        )?;
        save_coordination_version(
            &tx,
            &request.id,
            request.status,
            request.proposal.work_id.as_deref(),
            now,
            seq,
        )?;
        let receipt = json_string(&(target, &who.token, &ack.session, generation, seq))?;
        adjust_work_payload_capacity(
            &tx,
            &who,
            coordination_payload_bytes(&[&receipt, ""], &event)?,
            now,
        )?;
        let source = match &ack.target_work_id {
            Some(work) => crate::hub::agent_messages::coordination_source(
                &request,
                request
                    .targets
                    .iter()
                    .find(|target| &target.work_id == work)
                    .ok_or(HubError::Unauthorized)?,
            )?,
            None => crate::hub::agent_messages::coordination_reply_source(&request)?,
        };
        notices::resolve_source(&tx, &source, token, &ack.session, now)?;
        let updated = coordination_request_at(&tx, &who, &ack.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Unavailable("coordination request disappeared".into()))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Keeps what the requester's hook client saw of a handed-off commit on the response that
    /// named it. `Observed` is final and a repeat of the same state keeps its first time, so a
    /// retry or a late stale report changes nothing.
    pub(super) fn coordination_pickup(
        &self,
        token: &str,
        ack: &CoordinationAck,
        pickup: &PickupReport,
        now: i64,
    ) -> Result<CoordinationRequest> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let native_session = session_name(&tx, token, Some(ack.session.as_str()), now)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let request = coordination_request_at(&tx, &who, &ack.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Invalid("unknown coordination request".into()))?;
        if !coordination_is_requester(&request, &who, &native_session) {
            return Err(HubError::Unauthorized);
        }
        if matches!(
            request.status,
            CoordinationStatus::Resolved | CoordinationStatus::Withdrawn
        ) {
            return Err(HubError::Invalid("coordination request is closed".into()));
        }
        let response = request
            .responses
            .iter()
            .find(|response| {
                response.id == pickup.response_id
                    && response.source_revision.as_deref() == Some(pickup.source_revision.as_str())
            })
            .ok_or_else(|| {
                HubError::Invalid("no reply of this request named that commit".into())
            })?;
        if !pickup_changes(response.pickup.as_ref(), pickup.state) {
            tx.commit()?;
            return Ok(request);
        }
        tx.execute(
            "UPDATE hub_coordination_responses SET pickup_state = ?1, pickup_at = ?2 WHERE id = ?3",
            params![pickup.state.as_str(), now, pickup.response_id],
        )?;
        let updated = coordination_request_at(&tx, &who, &ack.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Unavailable("coordination request disappeared".into()))?;
        tx.commit()?;
        Ok(updated)
    }

    pub(super) fn coordination_reply_with_transport(
        &self,
        token: &str,
        reply: &CoordinationReply,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        reply.validate()?;
        let payload = json_string(reply)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let native_session = session_name(&tx, token, Some(reply.session.as_str()), now)?;
        session_lifecycle::check(&tx, token, &native_session, incarnation, now)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let request = coordination_request_at(&tx, &who, &reply.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Invalid("unknown coordination request".into()))?;
        let target =
            coordination_target_for(&request, &reply.target_work_id, &who, &native_session)
                .ok_or(HubError::Unauthorized)?;
        if coordination_operation_replay(&tx, &request.id, &reply.operation_id, "reply", &payload)?
        {
            tx.commit()?;
            return Ok(request);
        }
        if !matches!(
            request.status,
            CoordinationStatus::Pending | CoordinationStatus::Responded
        ) {
            return Err(HubError::Invalid("coordination request is closed".into()));
        }
        if request.updated_seq != reply.expected_updated_seq {
            return Err(HubError::Invalid(format!(
                "coordination request changed; current updated_seq is {}",
                request.updated_seq
            )));
        }
        if reply.kind == CoordinationResponseKind::Join
            && let Some(work) = scoped_work(&tx, &who, &target.work_id, now)?
        {
            join_uncovered(reply.kind, &work.scope, &request.proposal.scope)?;
        }
        let updates: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_coordination_responses WHERE request = ?1",
            [&request.id],
            |row| row.get(0),
        )?;
        if updates >= MAX_COORDINATION_UPDATES {
            return Err(who.capacity(CapacityLimit::CoordinationUpdates));
        }
        let response_id = new_id("crs")?;
        // A full release moves the Work's generation; the reply answers the generation it leaves.
        let mut response_generation = target.generation;
        if let Some(branch) = &reply.branch {
            let mut work = scoped_work(&tx, &who, &target.work_id, now)?
                .ok_or_else(|| HubError::Unavailable("target work is missing".into()))?;
            if work.branch.as_deref() != Some(branch.as_str()) {
                work.set_primary_branch(branch);
                work.updated_at = now;
                work.updated_seq = append(&tx, &work_event("work_checkpoint", &work)?)?;
                save_work_version(&tx, &work, work.updated_seq)?;
            }
        }
        let released: Vec<String> = if reply.release_paths.is_empty() {
            Vec::new()
        } else {
            let work = scoped_work(&tx, &who, &target.work_id, now)?
                .ok_or_else(|| HubError::Unavailable("target work is missing".into()))?;
            let release = reply.release(
                &request.proposal.scope,
                &work,
                target.generation,
                &response_id,
                &native_session,
            )?;
            release.validate()?;
            // The person who owns the lead answered through the Hub: record them, not the agent.
            let actor = if reply.via == Via::Agent {
                WorkTransitionActor::Agent { token }
            } else {
                let repository_id = match who.repository_id {
                    Some(id) => id,
                    None => tx
                        .query_row(
                            "SELECT repository_id FROM hub_work_items WHERE id = ?1",
                            [&work.id],
                            |row| row.get::<_, Option<i64>>(0),
                        )?
                        .ok_or(HubError::Unauthorized)?,
                };
                WorkTransitionActor::Person {
                    user: &who.owner,
                    repository: &who.repository,
                    repository_id,
                    is_admin: false,
                }
            };
            response_generation = work_transition_in(&tx, &actor, &release, now)?
                .item
                .generation;
            crate::hub::intent::display_all(&crate::hub::work::normalized_scope(
                &reply.release_paths,
            )?)
        };
        let released_paths = (!released.is_empty())
            .then(|| json_string(&released))
            .transpose()?;
        let event = coordination_event(
            "coordination_responded",
            &request.id,
            now,
            with_via(
                with_released(
                    json!({"response_id": response_id, "target_work_id": target.work_id,
                    "kind": response_kind_name(reply.kind), "token": who.token,
                    "session": reply.session, "generation": response_generation}),
                    &released,
                ),
                reply.via.tag(),
            ),
        )?;
        let seq = append(&tx, &event)?;
        tx.execute(
            "INSERT INTO hub_coordination_responses
                (id, request, operation_id, target_work, token, agent, session, owner, login,
                 target_generation, kind, note, created_at, event_seq, via, released_paths,
                 source_revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                response_id,
                request.id,
                reply.operation_id,
                target.work_id,
                who.token,
                who.agent,
                reply.session,
                who.owner.id,
                who.owner.login,
                response_generation,
                response_kind_name(reply.kind),
                reply.note,
                now,
                seq,
                reply.via.tag(),
                released_paths,
                reply.source_revision
            ],
        )?;
        tx.execute(
            "INSERT INTO hub_coordination_operations
                (request, operation_id, kind, payload, event_seq)
             VALUES (?1, ?2, 'reply', ?3, ?4)",
            params![request.id, reply.operation_id, payload, seq],
        )?;
        let all_responded = coordination_all_targets_responded(&tx, &request.id)?;
        let status = if all_responded {
            CoordinationStatus::Responded
        } else {
            CoordinationStatus::Pending
        };
        save_coordination_version(
            &tx,
            &request.id,
            status,
            request.proposal.work_id.as_deref(),
            now,
            seq,
        )?;
        let response = json_string(&(
            &response_id,
            &reply.operation_id,
            &target.work_id,
            response_kind_name(reply.kind),
            &reply.note,
        ))?;
        adjust_work_payload_capacity(
            &tx,
            &who,
            coordination_payload_bytes(&[&payload, &response, ""], &event)?,
            now,
        )?;
        let source = crate::hub::agent_messages::coordination_source(&request, target)?;
        notices::resolve_source(&tx, &source, token, &reply.session, now)?;
        let updated = coordination_request_at(&tx, &who, &reply.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Unavailable("coordination request disappeared".into()))?;
        tx.commit()?;
        Ok(updated)
    }

    pub(super) fn coordination_resolve_with_transport(
        &self,
        token: &str,
        resolve: &CoordinationResolve,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        resolve.validate()?;
        let payload = json_string(resolve)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let native_session = session_name(&tx, token, Some(resolve.session.as_str()), now)?;
        session_lifecycle::check(&tx, token, &native_session, incarnation, now)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let request = coordination_request_at(&tx, &who, &resolve.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Invalid("unknown coordination request".into()))?;
        let authorized = coordination_is_requester(&request, &who, &native_session)
            || request.targets.iter().any(|target| {
                target.lead.token == who.token && target.lead.session == native_session
            });
        if !authorized {
            return Err(HubError::invalid_or_changed(
                crate::hub::coordination::RESOLVE_NOT_PARTY.into(),
            ));
        }
        if coordination_operation_replay(
            &tx,
            &request.id,
            &resolve.operation_id,
            "resolve",
            &payload,
        )? {
            tx.commit()?;
            return Ok(request);
        }
        if !matches!(
            request.status,
            CoordinationStatus::Pending | CoordinationStatus::Responded
        ) {
            return Err(HubError::Invalid("coordination request is closed".into()));
        }
        if request.updated_seq != resolve.expected_updated_seq {
            return Err(HubError::Invalid(format!(
                "coordination request changed; current updated_seq is {}",
                request.updated_seq
            )));
        }
        let proposal_scope = if let Some(work) = &request.proposal.work_id {
            let item = scoped_work(&tx, &who, work, now)?
                .ok_or_else(|| HubError::Unavailable("proposed work item is missing".into()))?;
            if item.state == WorkState::Finished || !work_holds_reservation(&tx, &item.id)? {
                Vec::new()
            } else if coordination_was_initially_bound(&tx, &request.id)? {
                if item.scope != request.proposal.scope {
                    return Err(HubError::Invalid(
                        "queued coordination proposal scope has not been applied".into(),
                    ));
                }
                request.proposal.scope.clone()
            } else {
                item.scope
            }
        } else {
            request.proposal.scope.clone()
        };
        let mut unresolved = work_scope_overlaps(
            &tx,
            &who,
            &proposal_scope,
            request.proposal.work_id.as_deref(),
            now,
        )?;
        let mut needs_coordination = Vec::new();
        for overlap in unresolved.drain(..) {
            if !overlap.unresolved() {
                continue;
            }
            let participating = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM hub_work_participants
                 WHERE work = ?1 AND token = ?2 AND session = ?3 AND generation = ?4)",
                params![
                    overlap.item.id,
                    request.requester.token,
                    request.requester.session,
                    overlap.item.generation
                ],
                |row| row.get::<_, bool>(0),
            )?;
            if !participating {
                needs_coordination.push(overlap);
            }
        }
        if !needs_coordination.is_empty() {
            let requester_who = WorkWho {
                token: request.requester.token.clone(),
                repository: who.repository.clone(),
                repository_id: who.repository_id,
                agent: request.requester.agent.clone(),
                read_only: false,
                owner: User {
                    id: request.requester.owner.clone(),
                    identity: who.owner.identity.clone(),
                    login: request.requester.login.clone(),
                    name: None,
                    disabled: false,
                },
            };
            let refreshed = create_coordination_request(
                &tx,
                &requester_who,
                &request.requester.session,
                request.proposal.clone(),
                &needs_coordination,
                now,
            )?;
            tx.commit()?;
            return Err(HubError::WorkCoordinationRequired {
                overlaps: needs_coordination,
                request: Box::new(refreshed),
            });
        }
        let event = coordination_event(
            "coordination_resolved",
            &request.id,
            now,
            json!({"by": who.token, "session": resolve.session}),
        )?;
        let seq = append(&tx, &event)?;
        tx.execute(
            "INSERT INTO hub_coordination_operations
                (request, operation_id, kind, payload, event_seq)
             VALUES (?1, ?2, 'resolve', ?3, ?4)",
            params![request.id, resolve.operation_id, payload, seq],
        )?;
        save_coordination_version(
            &tx,
            &request.id,
            CoordinationStatus::Resolved,
            request.proposal.work_id.as_deref(),
            now,
            seq,
        )?;
        adjust_work_payload_capacity(
            &tx,
            &who,
            coordination_payload_bytes(&[&payload, ""], &event)?,
            now,
        )?;
        let updated = coordination_request_at(&tx, &who, &resolve.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Unavailable("coordination request disappeared".into()))?;
        tx.commit()?;
        Ok(updated)
    }

    pub(super) fn coordination_withdraw_with_transport(
        &self,
        token: &str,
        withdraw: &CoordinationWithdraw,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        withdraw.validate()?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let native_session = session_name(&tx, token, Some(withdraw.session.as_str()), now)?;
        session_lifecycle::check(&tx, token, &native_session, incarnation, now)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let request = coordination_request_at(&tx, &who, &withdraw.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Invalid("unknown coordination request".into()))?;
        let requester = coordination_is_requester(&request, &who, &native_session);
        let leads = |target: &CoordinationTarget| {
            target.lead.token == who.token && target.lead.session == native_session
        };
        let cleanup =
            !requester && request.requester_unavailable && request.targets.iter().any(leads);
        // A person closes a request only as the lead cleaning up one whose requester is gone.
        if !cleanup && (!requester || withdraw.via_hub) {
            return Err(HubError::Unauthorized);
        }
        let reason = if cleanup {
            "requester_unavailable"
        } else {
            "requester_withdrawn"
        };
        let payload = json_string(&(withdraw, reason))?;
        if coordination_operation_replay(
            &tx,
            &request.id,
            &withdraw.operation_id,
            "withdraw",
            &payload,
        )? {
            tx.commit()?;
            return Ok(request);
        }
        if !matches!(
            request.status,
            CoordinationStatus::Pending | CoordinationStatus::Responded
        ) {
            return Err(HubError::Invalid("coordination request is closed".into()));
        }
        if request.updated_seq != withdraw.expected_updated_seq {
            return Err(HubError::Invalid(format!(
                "coordination request changed; current updated_seq is {}",
                request.updated_seq
            )));
        }
        if let Some(fence) = &withdraw.target
            && !request.targets.iter().any(|target| {
                leads(target)
                    && target.work_id == fence.work_id
                    && target.generation == fence.generation
            })
        {
            return Err(HubError::Invalid(
                "coordination target changed; reload to see its current generation".into(),
            ));
        }
        let event = coordination_event(
            "coordination_withdrawn",
            &request.id,
            now,
            with_via(
                json!({"by": who.token, "session": withdraw.session, "reason": reason}),
                withdraw.via_hub.then_some("hub"),
            ),
        )?;
        let seq = append(&tx, &event)?;
        tx.execute(
            "INSERT INTO hub_coordination_operations
                (request, operation_id, kind, payload, event_seq)
             VALUES (?1, ?2, 'withdraw', ?3, ?4)",
            params![request.id, withdraw.operation_id, payload, seq],
        )?;
        save_coordination_version(
            &tx,
            &request.id,
            CoordinationStatus::Withdrawn,
            request.proposal.work_id.as_deref(),
            now,
            seq,
        )?;
        adjust_work_payload_capacity(
            &tx,
            &who,
            coordination_payload_bytes(&[&payload, ""], &event)?,
            now,
        )?;
        let updated = coordination_request_at(&tx, &who, &withdraw.request_id, i64::MAX, now)?
            .ok_or_else(|| HubError::Unavailable("coordination request disappeared".into()))?;
        tx.commit()?;
        Ok(updated)
    }

    pub(crate) fn seed_start_coordination_request(
        &self,
        token: &str,
        start: &WorkStart,
        now: i64,
    ) -> Result<CoordinationRequest> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        let scope = start.validate(&who)?;
        let existing = resolve_work(&tx, &who, start, now)?;
        let (proposal, exclude) = match existing {
            Some(item) => (
                CoordinationProposal {
                    work_id: Some(item.id.clone()),
                    source: None,
                    request_key: None,
                    title: item.title,
                    scope: item.scope,
                },
                Some(item.id),
            ),
            None => (
                CoordinationProposal {
                    work_id: None,
                    source: start.source.clone(),
                    request_key: start.request_key.clone(),
                    title: start.title.clone(),
                    scope,
                },
                None,
            ),
        };
        let overlaps = work_scope_overlaps(&tx, &who, &proposal.scope, exclude.as_deref(), now)?;
        let request =
            create_coordination_request(&tx, &who, &start.session, proposal, &overlaps, now)?;
        tx.commit()?;
        Ok(request)
    }

    pub(crate) fn seed_checkpoint_coordination_request(
        &self,
        token: &str,
        checkpoint: &WorkCheckpoint,
        now: i64,
    ) -> Result<CoordinationRequest> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        let item = scoped_work(&tx, &who, &checkpoint.work_id, now)?
            .ok_or_else(|| HubError::Invalid("unknown work item".into()))?;
        let scope = checkpoint
            .normalized_scope()?
            .unwrap_or_else(|| item.scope.clone());
        let overlaps = work_scope_overlaps(&tx, &who, &scope, Some(&item.id), now)?;
        let proposal = CoordinationProposal {
            work_id: Some(item.id),
            source: None,
            request_key: None,
            title: item.title,
            scope,
        };
        let request =
            create_coordination_request(&tx, &who, &checkpoint.session, proposal, &overlaps, now)?;
        tx.commit()?;
        Ok(request)
    }
}
