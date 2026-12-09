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
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    request: &str,
    through: i64,
    now: i64,
) -> Result<Option<CoordinationRequest>> {
    let Some(row) = tx.query_opt(
        "SELECT r.requester_owner, r.requester_token, r.requester_agent,
                r.requester_session, u.login, v.proposed_work, r.source_provider,
                r.source_host, r.source_repository, r.source_issue, r.request_key,
                r.proposed_title, r.proposed_scope, v.status, r.created_at, v.updated_at,
                r.created_seq, v.event_seq
         FROM hub_coordination_requests r
         JOIN hub_users u ON u.id = r.requester_owner
         JOIN hub_coordination_versions v ON v.request = r.id
         WHERE r.id = $1 AND r.provider = $2 AND r.host = $3
           AND r.repository = $4 AND r.repository_id IS NOT DISTINCT FROM $5
           AND v.event_seq = (SELECT MAX(v2.event_seq) FROM hub_coordination_versions v2
                              WHERE v2.request = r.id AND v2.event_seq <= $6)",
        &[
            &request,
            &who.owner.identity.provider,
            &who.owner.identity.host,
            &who.repository,
            &who.repository_id,
            &through,
        ],
    )?
    else {
        return Ok(None);
    };
    let requester_owner: String = row.get(0);
    let requester_token: String = row.get(1);
    let requester_agent: String = row.get(2);
    let requester_session: String = row.get(3);
    let requester_login: String = row.get(4);
    let proposed_work: Option<String> = row.get(5);
    let source_provider: Option<String> = row.get(6);
    let source_host: Option<String> = row.get(7);
    let source_repository: Option<String> = row.get(8);
    let source_issue: Option<String> = row.get(9);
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
    for target in tx.query(
        "SELECT work, reasons, reasons_complete FROM hub_coordination_targets
         WHERE request = $1 ORDER BY work",
        &[&request],
    )? {
        let work: String = target.get(0);
        let reasons: String = target.get(1);
        let reasons_complete: bool = target.get(2);
        let item = scoped_work(tx, who, &work, now, false)?
            .ok_or_else(|| HubError::Unavailable("coordination target work is missing".into()))?;
        targets.push(CoordinationTarget {
            work_id: work,
            lead: coordination_lead(&item),
            generation: item.generation,
            reasons: json_value(&reasons)?,
            reasons_complete,
        });
    }
    let acknowledgements = tx
        .query(
            "SELECT target_work, token, agent, session, owner, login, generation, through_seq,
                acknowledged_at, event_seq
         FROM hub_coordination_acknowledgements a
         WHERE request = $1 AND event_seq <= $2
           AND event_seq = (SELECT MAX(a2.event_seq) FROM hub_coordination_acknowledgements a2
                            WHERE a2.request = a.request AND a2.target_work = a.target_work
                              AND a2.token = a.token AND a2.session = a.session
                              AND a2.generation = a.generation AND a2.event_seq <= $2)
         ORDER BY CASE WHEN
             (a.target_work='' AND a.token=$4 AND a.session=$5 AND a.generation=0)
             OR EXISTS (SELECT 1 FROM hub_coordination_targets t
                        JOIN hub_work_items w ON w.id=t.work
                        WHERE t.request=a.request AND t.work=a.target_work
                          AND w.lead_token=a.token AND w.lead_session=a.session
                          AND w.generation=a.generation)
             THEN 0 ELSE 1 END, event_seq DESC LIMIT $3",
            &[
                &request,
                &through,
                &(MAX_PROJECTED_COORDINATION_UPDATES + 1),
                &requester_token,
                &requester_session,
            ],
        )?
        .into_iter()
        .map(|row| {
            let target: String = row.get(0);
            CoordinationAcknowledgement {
                target_work_id: (!target.is_empty()).then_some(target),
                agent: CoordinationAgent {
                    token: row.get(1),
                    agent: row.get(2),
                    session: row.get(3),
                    owner: row.get(4),
                    login: row.get(5),
                },
                generation: row.get(6),
                through_seq: row.get(7),
                acknowledged_at: row.get(8),
                seq: row.get(9),
            }
        })
        .collect::<Vec<_>>();
    let acknowledgements_complete =
        acknowledgements.len() <= MAX_PROJECTED_COORDINATION_UPDATES as usize;
    let acknowledgements = acknowledgements
        .into_iter()
        .take(MAX_PROJECTED_COORDINATION_UPDATES as usize)
        .collect::<Vec<_>>();
    let response_rows = tx.query(
        "SELECT id, operation_id, target_work, token, agent, session, owner, login,
                target_generation, kind, note, created_at, event_seq, via, released_paths,
                source_revision, pickup_state, pickup_at
         FROM hub_coordination_responses WHERE request = $1 AND event_seq <= $2
         ORDER BY CASE WHEN EXISTS (
             SELECT 1 FROM hub_coordination_targets t JOIN hub_work_items w ON w.id=t.work
             WHERE t.request=hub_coordination_responses.request
               AND t.work=hub_coordination_responses.target_work
               AND w.lead_token=hub_coordination_responses.token
               AND w.lead_session=hub_coordination_responses.session
               AND w.generation=hub_coordination_responses.target_generation)
             THEN 0 ELSE 1 END, event_seq DESC LIMIT $3",
        &[
            &request,
            &through,
            &(MAX_PROJECTED_COORDINATION_UPDATES + 1),
        ],
    )?;
    let responses_complete = response_rows.len() <= MAX_PROJECTED_COORDINATION_UPDATES as usize;
    let mut responses = Vec::new();
    for row in response_rows
        .into_iter()
        .take(MAX_PROJECTED_COORDINATION_UPDATES as usize)
    {
        let kind: String = row.get(9);
        responses.push(CoordinationResponse {
            id: row.get(0),
            operation_id: row.get(1),
            target_work_id: row.get(2),
            responder: CoordinationAgent {
                token: row.get(3),
                agent: row.get(4),
                session: row.get(5),
                owner: row.get(6),
                login: row.get(7),
            },
            target_generation: row.get(8),
            kind: parse_response_kind(&kind)?,
            note: row.get(10),
            via: row.get(13),
            released_paths: row
                .get::<_, Option<String>>(14)
                .map(|paths| json_value(&paths))
                .transpose()?
                .unwrap_or_default(),
            source_revision: row.get(15),
            pickup: ResponsePickup::stored(row.get(16), row.get(17))?,
            created_at: row.get(11),
            seq: row.get(12),
        });
    }
    let stored_status: String = row.get(13);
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
            request_key: row.get(10),
            title: row.get(11),
            scope: json_value(&row.get::<_, String>(12))?,
        },
        targets,
        status,
        acknowledgements,
        acknowledgements_complete,
        responses,
        responses_complete,
        created_at: row.get(14),
        updated_at: row.get(15),
        created_seq: row.get(16),
        updated_seq: row.get(17),
        requester_unavailable,
        requested_paths: None,
        released_paths: Vec::new(),
        released_paths_complete: true,
    }))
}

fn coordination_all_targets_responded(
    tx: &mut postgres::Transaction<'_>,
    request: &str,
) -> Result<bool> {
    Ok(tx
        .query_one(
            "SELECT NOT EXISTS (
                 SELECT 1 FROM hub_coordination_targets t
                 JOIN hub_work_items w ON w.id=t.work
                 WHERE t.request=$1 AND NOT EXISTS (
                     SELECT 1 FROM hub_coordination_responses r
                     WHERE r.request=t.request AND r.target_work=t.work
                       AND r.token=w.lead_token AND r.session=w.lead_session
                       AND r.target_generation=w.generation
                 )
             )",
            &[&request],
        )?
        .get(0))
}

fn coordination_was_initially_bound(
    tx: &mut postgres::Transaction<'_>,
    request: &str,
) -> Result<bool> {
    Ok(tx
        .query_one(
            "SELECT proposed_work IS NOT NULL FROM hub_coordination_versions
             WHERE request=$1 ORDER BY event_seq LIMIT 1",
            &[&request],
        )?
        .get(0))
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
    tx: &mut postgres::Transaction<'_>,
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
            &identity,
            &proposal.title,
            &target_ids,
            &proposal.scope,
        ))?
        .as_bytes(),
    );
    if let Some(row) = tx.query_opt(
        "SELECT id FROM hub_coordination_requests
         WHERE provider = $1 AND host = $2 AND repository = $3
           AND repository_id IS NOT DISTINCT FROM $4 AND fingerprint = $5
           AND status IN ('pending', 'responded')",
        &[
            &who.owner.identity.provider,
            &who.owner.identity.host,
            &who.repository,
            &who.repository_id,
            &fingerprint,
        ],
    )? {
        let id: String = row.get(0);
        return coordination_request_at(tx, who, &id, i64::MAX, now)?
            .ok_or_else(|| HubError::Unavailable("coordination request disappeared".into()));
    }
    let row = tx.query_one(
        "SELECT COUNT(*),
                    COUNT(*) FILTER (WHERE requester_owner = $5),
                    COUNT(*) FILTER (WHERE requester_token = $6)
             FROM hub_coordination_requests
         WHERE provider = $1 AND host = $2 AND repository = $3
           AND repository_id IS NOT DISTINCT FROM $4 AND status IN ('pending', 'responded')",
        &[
            &who.owner.identity.provider,
            &who.owner.identity.host,
            &who.repository,
            &who.repository_id,
            &who.owner.id,
            &who.token,
        ],
    )?;
    let active: i64 = row.get(0);
    let owner_active: i64 = row.get(1);
    let token_active: i64 = row.get(2);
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
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,
                 'pending',$19,$19,$20,$20)",
        &[
            &id,
            &who.owner.identity.provider,
            &who.owner.identity.host,
            &who.repository,
            &who.repository_id,
            &who.owner.id,
            &who.token,
            &who.agent,
            &requester_session,
            &proposal.work_id,
            &source_provider,
            &source_host,
            &source_repository,
            &source_issue,
            &proposal.request_key,
            &proposal.title,
            &scope,
            &fingerprint,
            &now,
            &seq,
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
             (request,work,original_generation,reasons,reasons_complete) VALUES ($1,$2,$3,$4,$5)",
            &[
                &id,
                &overlap.item.id,
                &overlap.item.generation,
                &reasons,
                &reasons_complete,
            ],
        )?;
        target_payloads.push(reasons);
    }
    tx.execute(
        "INSERT INTO hub_coordination_versions
            (request,event_seq,status,proposed_work,updated_at) VALUES ($1,$2,'pending',$3,$4)",
        &[&id, &seq, &proposal.work_id, &now],
    )?;
    let mut parts = vec![scope.as_str(), proposal.title.as_str()];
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
    tx: &mut postgres::Transaction<'_>,
    request: &str,
    status: CoordinationStatus,
    proposed_work: Option<&str>,
    now: i64,
    seq: i64,
) -> Result<()> {
    tx.execute(
        "UPDATE hub_coordination_requests SET status=$2, proposed_work=$3,
         source_provider=CASE WHEN $3::text IS NULL THEN source_provider ELSE NULL END,
         source_host=CASE WHEN $3::text IS NULL THEN source_host ELSE NULL END,
         source_repository=CASE WHEN $3::text IS NULL THEN source_repository ELSE NULL END,
         source_issue=CASE WHEN $3::text IS NULL THEN source_issue ELSE NULL END,
         request_key=CASE WHEN $3::text IS NULL THEN request_key ELSE NULL END,
         updated_at=$4, updated_seq=$5 WHERE id=$1",
        &[&request, &status_name(status), &proposed_work, &now, &seq],
    )?;
    tx.execute(
        "INSERT INTO hub_coordination_versions
         (request,event_seq,status,proposed_work,updated_at) VALUES ($1,$2,$3,$4,$5)",
        &[&request, &seq, &status_name(status), &proposed_work, &now],
    )?;
    Ok(())
}

pub(super) fn bind_coordination_request(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    session: &str,
    item: &WorkItem,
    now: i64,
) -> Result<()> {
    let mut row = match &item.source {
        WorkSource::Native { request_key } => tx.query_opt(
            "SELECT id FROM hub_coordination_requests
             WHERE provider=$1 AND host=$2 AND repository=$3
               AND repository_id IS NOT DISTINCT FROM $4 AND requester_token=$5
               AND requester_session=$6 AND proposed_work IS NULL
               AND status IN ('pending','responded') AND request_key=$7
             ORDER BY created_seq DESC LIMIT 1",
            &[
                &who.owner.identity.provider,
                &who.owner.identity.host,
                &who.repository,
                &who.repository_id,
                &who.token,
                &session,
                &request_key,
            ],
        )?,
        WorkSource::Forge {
            provider,
            host,
            repository,
            issue,
        } => tx.query_opt(
            "SELECT id FROM hub_coordination_requests
             WHERE provider=$1 AND host=$2 AND repository=$3
               AND repository_id IS NOT DISTINCT FROM $4 AND requester_token=$5
               AND requester_session=$6 AND proposed_work IS NULL
               AND status IN ('pending','responded') AND source_provider=$7
               AND source_host=$8 AND source_repository=$9 AND source_issue=$10
             ORDER BY created_seq DESC LIMIT 1",
            &[
                &who.owner.identity.provider,
                &who.owner.identity.host,
                &who.repository,
                &who.repository_id,
                &who.token,
                &session,
                &provider,
                &host,
                &repository,
                &issue,
            ],
        )?,
    };
    if row.is_none()
        && matches!(&item.source, WorkSource::Native { request_key }
            if crate::hub::coordination::is_automatic_request_key(request_key))
    {
        row = tx
            .query(
                "SELECT id,proposed_scope FROM hub_coordination_requests
             WHERE provider=$1 AND host=$2 AND repository=$3
               AND repository_id IS NOT DISTINCT FROM $4 AND requester_token=$5
               AND requester_session=$6 AND proposed_work IS NULL
               AND status IN ('pending','responded') AND proposed_title=$7
             ORDER BY created_seq DESC",
                &[
                    &who.owner.identity.provider,
                    &who.owner.identity.host,
                    &who.repository,
                    &who.repository_id,
                    &who.token,
                    &session,
                    &item.title,
                ],
            )?
            .into_iter()
            .find_map(|candidate| {
                let scope: String = candidate.get(1);
                json_value::<Vec<String>>(&scope)
                    .ok()
                    .filter(|proposal_scope| {
                        uncovered_scope(proposal_scope, &item.scope).is_empty()
                    })
                    .map(|_| candidate)
            });
    }
    let Some(row) = row else {
        return Ok(());
    };
    let request: String = row.get(0);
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
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    work: &str,
    generation: i64,
    lead_session: &str,
    now: i64,
) -> Result<()> {
    let rows = tx.query(
        "SELECT r.id,r.proposed_work FROM hub_coordination_requests r
         JOIN hub_coordination_targets t ON t.request=r.id
         WHERE t.work=$1 AND r.status IN ('pending','responded')
         ORDER BY r.id LIMIT 101",
        &[&work],
    )?;
    if rows.len() > MAX_ACTIVE_COORDINATION_REQUESTS as usize {
        return Err(who.capacity(CapacityLimit::CoordinationRequests));
    }
    for row in rows {
        let request: String = row.get(0);
        let proposed_work: Option<String> = row.get(1);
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
    tx: &mut postgres::Transaction<'_>,
    request: &str,
    operation: &str,
    kind: &str,
    payload: &str,
) -> Result<bool> {
    match tx.query_opt(
        "SELECT kind,payload FROM hub_coordination_operations
         WHERE request=$1 AND operation_id=$2",
        &[&request, &operation],
    )? {
        None => Ok(false),
        Some(row) if row.get::<_, String>(0) == kind && row.get::<_, String>(1) == payload => {
            Ok(true)
        }
        Some(_) => Err(HubError::Invalid(
            "coordination operation_id was already used for another request".into(),
        )),
    }
}

fn coordination_page(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    session: Option<&str>,
    cursor: (i64, Option<i64>, bool),
    limit: usize,
    now: i64,
) -> Result<CoordinationInbox> {
    let (after, requested_through, pending_only) = cursor;
    let retention_floor: i64 = tx
        .query_opt(
            "SELECT event_floor_seq FROM hub_coordination_retention
             WHERE provider=$1 AND host=$2 AND repository=$3
               AND repository_id IS NOT DISTINCT FROM $4",
            &[
                &who.owner.identity.provider,
                &who.owner.identity.host,
                &who.repository,
                &who.repository_id,
            ],
        )?
        .map_or(0, |row| row.get(0));
    let through = match requested_through {
        Some(through) => through,
        None => tx
            .query_one("SELECT COALESCE(MAX(seq),0) FROM hub_events", &[])?
            .get::<_, i64>(0)
            .max(retention_floor)
            .max(after),
    };
    let status = if pending_only {
        "AND v.status IN ('pending', 'responded')"
    } else {
        ""
    };
    let rows = if let Some(session) = session {
        tx.query(
            &format!(
                "SELECT r.id,v.event_seq FROM hub_coordination_requests r
             JOIN hub_coordination_versions v ON v.request=r.id
             WHERE r.provider=$1 AND r.host=$2 AND r.repository=$3
               AND r.repository_id IS NOT DISTINCT FROM $4 AND v.event_seq>$5 AND v.event_seq<=$6
               AND v.event_seq=(SELECT MAX(v2.event_seq) FROM hub_coordination_versions v2
                                WHERE v2.request=r.id AND v2.event_seq<=$6)
               {status}
               AND (r.requester_token=$7 AND r.requester_session=$8 OR EXISTS (
                    SELECT 1 FROM hub_coordination_targets t JOIN hub_work_items w ON w.id=t.work
                    WHERE t.request=r.id AND w.lead_token=$7 AND w.lead_session=$8))
             ORDER BY v.event_seq,r.id LIMIT $9"
            ),
            &[
                &who.owner.identity.provider,
                &who.owner.identity.host,
                &who.repository,
                &who.repository_id,
                &after,
                &through,
                &who.token,
                &session,
                &i64::try_from(limit + 1).unwrap_or(i64::MAX),
            ],
        )?
    } else {
        tx.query(
            &format!(
                "SELECT r.id,v.event_seq FROM hub_coordination_requests r
             JOIN hub_coordination_versions v ON v.request=r.id
             WHERE r.provider=$1 AND r.host=$2 AND r.repository=$3
               AND r.repository_id IS NOT DISTINCT FROM $4 AND v.event_seq>$5 AND v.event_seq<=$6
               AND v.event_seq=(SELECT MAX(v2.event_seq) FROM hub_coordination_versions v2
                                WHERE v2.request=r.id AND v2.event_seq<=$6)
               {status}
             ORDER BY v.event_seq,r.id LIMIT $7"
            ),
            &[
                &who.owner.identity.provider,
                &who.owner.identity.host,
                &who.repository,
                &who.repository_id,
                &after,
                &through,
                &i64::try_from(limit + 1).unwrap_or(i64::MAX),
            ],
        )?
    };
    let mut complete = rows.len() <= limit;
    let rows = rows.into_iter().take(limit).collect::<Vec<_>>();
    let mut next_after = after;
    let mut requests = Vec::new();
    let mut bytes = 0_usize;
    for row in rows {
        let id: String = row.get(0);
        let seq: i64 = row.get(1);
        let mut request = coordination_request_at(tx, who, &id, through, now)?
            .ok_or_else(|| HubError::Unavailable("coordination page changed during read".into()))?;
        if request.requester.token == who.token
            && Some(request.requester.session.as_str()) == session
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
/// own inbox asks, and a failed read (rolled back to its savepoint, so the transaction survives)
/// says unknown rather than failing the page.
fn requested_paths_hold(
    tx: &mut postgres::Transaction<'_>,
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
    let mut read = || -> Result<(bool, Vec<String>, bool)> {
        tx.batch_execute("SAVEPOINT requested_paths")?;
        let scope = &request.proposal.scope;
        let mut released = Vec::new();
        let mut complete = scope.len() <= MAX_RELEASED_PATHS;
        let held = scope_held(tx, who, request, scope, now)?;
        if held && scope.len() <= MAX_RELEASED_PATHS {
            let events: Vec<String> = tx
                .query(
                    "SELECT data FROM hub_events
                     WHERE subject = $1 AND kind = 'coordination_target_released'
                     ORDER BY seq DESC LIMIT $2",
                    &[&request.id, &(MAX_RELEASE_EVENTS + 1)],
                )?
                .iter()
                .map(|row| row.get(0))
                .collect();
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
        tx.batch_execute("RELEASE requested_paths")?;
        Ok((held, released, complete))
    };
    Some(match read() {
        Ok((true, released, complete)) => (RequestedPathsHold::Held, released, complete),
        Ok((false, ..)) => (RequestedPathsHold::Released, Vec::new(), true),
        Err(_) => {
            let _ = tx.batch_execute("ROLLBACK TO requested_paths; RELEASE requested_paths");
            (RequestedPathsHold::Unknown, Vec::new(), true)
        }
    })
}

fn scope_held(
    tx: &mut postgres::Transaction<'_>,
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
    let mut held = held_work;
    if !held {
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
        let live = "SELECT 1 FROM hub_intent_paths p JOIN hub_intents i ON i.id=p.intent
             WHERE p.repository_scope=$1 AND i.token<>$2 AND p.expires_at>$3";
        if !points.is_empty() {
            held = tx
                .query_opt(
                    &format!("{live} AND p.key = ANY($4) LIMIT 1"),
                    &[&rows, &who.token, &now, &points],
                )?
                .is_some();
        }
        for (start, end) in &ranges {
            if held {
                break;
            }
            held = tx
                .query_opt(
                    &format!("{live} AND p.key >= $4 AND p.key < $5 LIMIT 1"),
                    &[&rows, &who.token, &now, start, end],
                )?
                .is_some();
        }
    }
    Ok(held)
}

impl PgStore {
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
        self.run(true, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            let page = coordination_page(
                &mut tx,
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
        })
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
        self.run(true, |client| {
            let mut tx = client.transaction()?;
            let who = match reader {
                WorkLifecycleReader::Token(token) => work_who(&mut tx, token, now)?,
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
                &mut tx,
                &who,
                None,
                (query.after.unwrap_or(0), query.through, query.active_only),
                query.limit,
                now,
            )?;
            tx.commit()?;
            Ok(page)
        })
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
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session = session_name(&mut tx, token, Some(ack.session.as_str()), now)?;
            session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            lock_work_capacity(&mut tx, &who)?;
            let request =
                coordination_request_at(&mut tx, &who, &ack.request_id, i64::MAX, now)?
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
            if request.acknowledgements.iter().any(|receipt| {
                receipt.target_work_id.as_deref().unwrap_or("") == target
                    && receipt.agent.token == who.token
                    && receipt.agent.session == ack.session
                    && receipt.generation == generation
                    && receipt.through_seq >= ack.expected_updated_seq
            }) {
                tx.commit()?;
                return Ok(request);
            }
            if request.updated_seq != ack.expected_updated_seq {
                return Err(HubError::Invalid(format!(
                    "coordination request changed; current updated_seq is {}",
                    request.updated_seq
                )));
            }
            let updates: i64 = tx
                .query_one(
                    "SELECT COUNT(*) FROM hub_coordination_acknowledgements WHERE request=$1",
                    &[&request.id],
                )?
                .get(0);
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
            let seq = append(&mut tx, &event)?;
            tx.execute(
                "INSERT INTO hub_coordination_acknowledgements
                 (request,target_work,token,agent,session,owner,login,generation,through_seq,
                  acknowledged_at,event_seq) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
                &[
                    &request.id,
                    &target,
                    &who.token,
                    &who.agent,
                    &ack.session,
                    &who.owner.id,
                    &who.owner.login,
                    &generation,
                    &seq,
                    &now,
                    &seq,
                ],
            )?;
            save_coordination_version(
                &mut tx,
                &request.id,
                request.status,
                request.proposal.work_id.as_deref(),
                now,
                seq,
            )?;
            let receipt = json_string(&(target, &who.token, &ack.session, generation, seq))?;
            adjust_work_payload_capacity(
                &mut tx,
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
            notices::resolve_source(&mut tx, &source, token, &ack.session, now)?;
            let updated = coordination_request_at(&mut tx, &who, &ack.request_id, i64::MAX, now)?
                .ok_or_else(|| {
                HubError::Unavailable("coordination request disappeared".into())
            })?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// See the SQLite store: what the requester's hook client saw of a handed-off commit.
    pub(super) fn coordination_pickup(
        &self,
        token: &str,
        ack: &CoordinationAck,
        pickup: &PickupReport,
        now: i64,
    ) -> Result<CoordinationRequest> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session = session_name(&mut tx, token, Some(ack.session.as_str()), now)?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            let request =
                coordination_request_at(&mut tx, &who, &ack.request_id, i64::MAX, now)?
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
                        && response.source_revision.as_deref()
                            == Some(pickup.source_revision.as_str())
                })
                .ok_or_else(|| {
                    HubError::Invalid("no reply of this request named that commit".into())
                })?;
            if !pickup_changes(response.pickup.as_ref(), pickup.state) {
                tx.commit()?;
                return Ok(request);
            }
            tx.execute(
                "UPDATE hub_coordination_responses SET pickup_state=$1, pickup_at=$2 WHERE id=$3",
                &[&pickup.state.as_str(), &now, &pickup.response_id],
            )?;
            let updated = coordination_request_at(&mut tx, &who, &ack.request_id, i64::MAX, now)?
                .ok_or_else(|| {
                HubError::Unavailable("coordination request disappeared".into())
            })?;
            tx.commit()?;
            Ok(updated)
        })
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
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session = session_name(&mut tx, token, Some(reply.session.as_str()), now)?;
            session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            lock_work_capacity(&mut tx, &who)?;
            let request = coordination_request_at(&mut tx, &who, &reply.request_id, i64::MAX, now)?
                .ok_or_else(|| HubError::Invalid("unknown coordination request".into()))?;
            let target =
                coordination_target_for(&request, &reply.target_work_id, &who, &native_session)
                    .ok_or(HubError::Unauthorized)?;
            if coordination_operation_replay(
                &mut tx,
                &request.id,
                &reply.operation_id,
                "reply",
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
            if request.updated_seq != reply.expected_updated_seq {
                return Err(HubError::Invalid(format!(
                    "coordination request changed; current updated_seq is {}",
                    request.updated_seq
                )));
            }
            if reply.kind == CoordinationResponseKind::Join
                && let Some(work) = scoped_work(&mut tx, &who, &target.work_id, now, false)?
            {
                join_uncovered(reply.kind, &work.scope, &request.proposal.scope)?;
            }
            let updates: i64 = tx
                .query_one(
                    "SELECT COUNT(*) FROM hub_coordination_responses WHERE request=$1",
                    &[&request.id],
                )?
                .get(0);
            if updates >= MAX_COORDINATION_UPDATES {
                return Err(who.capacity(CapacityLimit::CoordinationUpdates));
            }
            let response_id = new_id("crs")?;
            // A full release moves the Work's generation; the reply answers the generation it leaves.
            let mut response_generation = target.generation;
            if let Some(branch) = &reply.branch {
                let mut work = scoped_work(&mut tx, &who, &target.work_id, now, false)?
                    .ok_or_else(|| HubError::Unavailable("target work is missing".into()))?;
                if work.branch.as_deref() != Some(branch.as_str()) {
                    work.set_primary_branch(branch);
                    work.updated_at = now;
                    work.updated_seq = append(&mut tx, &work_event("work_checkpoint", &work)?)?;
                    save_work_version(&mut tx, &work, work.updated_seq)?;
                }
            }
            let released: Vec<String> = if reply.release_paths.is_empty() {
                Vec::new()
            } else {
                // No row lock here: the transition takes the repository lock before the row,
                // and its exact updated_seq fence refuses a Work that changed in between.
                let work = scoped_work(&mut tx, &who, &target.work_id, now, false)?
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
                            .query_one(
                                "SELECT repository_id FROM hub_work_items WHERE id = $1",
                                &[&work.id],
                            )?
                            .get::<_, Option<i64>>(0)
                            .ok_or(HubError::Unauthorized)?,
                    };
                    WorkTransitionActor::Person {
                        user: &who.owner,
                        repository: &who.repository,
                        repository_id,
                        is_admin: false,
                    }
                };
                response_generation = work_transition_in(&mut tx, &actor, &release, now)
                    .map_err(|error| {
                        // The replier passed no updated_seq: the Work changed after the unlocked read.
                        match error {
                            HubError::Invalid(message)
                                if message.starts_with("transition receipt expired") =>
                            {
                                HubError::Invalid(
                                    "the target Work changed while replying; send the reply again"
                                        .into(),
                                )
                            }
                            other => other,
                        }
                    })?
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
            let seq = append(&mut tx, &event)?;
            tx.execute(
                "INSERT INTO hub_coordination_responses
                 (id,request,operation_id,target_work,token,agent,session,owner,login,
                  target_generation,kind,note,created_at,event_seq,via,released_paths,
                  source_revision)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)",
                &[
                    &response_id,
                    &request.id,
                    &reply.operation_id,
                    &target.work_id,
                    &who.token,
                    &who.agent,
                    &reply.session,
                    &who.owner.id,
                    &who.owner.login,
                    &response_generation,
                    &response_kind_name(reply.kind),
                    &reply.note,
                    &now,
                    &seq,
                    &reply.via.tag(),
                    &released_paths,
                    &reply.source_revision,
                ],
            )?;
            tx.execute(
                "INSERT INTO hub_coordination_operations
                 (request,operation_id,kind,payload,event_seq) VALUES ($1,$2,'reply',$3,$4)",
                &[&request.id, &reply.operation_id, &payload, &seq],
            )?;
            let all_responded = coordination_all_targets_responded(&mut tx, &request.id)?;
            let status = if all_responded {
                CoordinationStatus::Responded
            } else {
                CoordinationStatus::Pending
            };
            save_coordination_version(
                &mut tx,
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
                &mut tx,
                &who,
                coordination_payload_bytes(&[&payload, &response, ""], &event)?,
                now,
            )?;
            let source = crate::hub::agent_messages::coordination_source(&request, target)?;
            notices::resolve_source(&mut tx, &source, token, &reply.session, now)?;
            let updated = coordination_request_at(&mut tx, &who, &reply.request_id, i64::MAX, now)?
                .ok_or_else(|| HubError::Unavailable("coordination request disappeared".into()))?;
            tx.commit()?;
            Ok(updated)
        })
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
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session = session_name(&mut tx, token, Some(resolve.session.as_str()), now)?;
            session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            lock_work_capacity(&mut tx, &who)?;
            let request =
                coordination_request_at(&mut tx, &who, &resolve.request_id, i64::MAX, now)?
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
                &mut tx,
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
                let item = scoped_work(&mut tx, &who, work, now, true)?
                    .ok_or_else(|| HubError::Unavailable("proposed work item is missing".into()))?;
                if item.state == WorkState::Finished || !work_holds_reservation(&mut tx, &item.id)?
                {
                    Vec::new()
                } else if coordination_was_initially_bound(&mut tx, &request.id)? {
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
                &mut tx,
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
                let participating = tx
                    .query_opt(
                        "SELECT 1 FROM hub_work_participants
                     WHERE work=$1 AND token=$2 AND session=$3 AND generation=$4",
                        &[
                            &overlap.item.id,
                            &request.requester.token,
                            &request.requester.session,
                            &overlap.item.generation,
                        ],
                    )?
                    .is_some();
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
                    &mut tx,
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
            let seq = append(&mut tx, &event)?;
            tx.execute(
                "INSERT INTO hub_coordination_operations
                 (request,operation_id,kind,payload,event_seq) VALUES ($1,$2,'resolve',$3,$4)",
                &[&request.id, &resolve.operation_id, &payload, &seq],
            )?;
            save_coordination_version(
                &mut tx,
                &request.id,
                CoordinationStatus::Resolved,
                request.proposal.work_id.as_deref(),
                now,
                seq,
            )?;
            adjust_work_payload_capacity(
                &mut tx,
                &who,
                coordination_payload_bytes(&[&payload, ""], &event)?,
                now,
            )?;
            let updated =
                coordination_request_at(&mut tx, &who, &resolve.request_id, i64::MAX, now)?
                    .ok_or_else(|| {
                        HubError::Unavailable("coordination request disappeared".into())
                    })?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub(super) fn coordination_withdraw_with_transport(
        &self,
        token: &str,
        withdraw: &CoordinationWithdraw,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<CoordinationRequest> {
        withdraw.validate()?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session =
                session_name(&mut tx, token, Some(withdraw.session.as_str()), now)?;
            session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            lock_work_capacity(&mut tx, &who)?;
            let request =
                coordination_request_at(&mut tx, &who, &withdraw.request_id, i64::MAX, now)?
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
                &mut tx,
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
            let seq = append(&mut tx, &event)?;
            tx.execute(
                "INSERT INTO hub_coordination_operations
                 (request,operation_id,kind,payload,event_seq) VALUES ($1,$2,'withdraw',$3,$4)",
                &[&request.id, &withdraw.operation_id, &payload, &seq],
            )?;
            save_coordination_version(
                &mut tx,
                &request.id,
                CoordinationStatus::Withdrawn,
                request.proposal.work_id.as_deref(),
                now,
                seq,
            )?;
            adjust_work_payload_capacity(
                &mut tx,
                &who,
                coordination_payload_bytes(&[&payload, ""], &event)?,
                now,
            )?;
            let updated =
                coordination_request_at(&mut tx, &who, &withdraw.request_id, i64::MAX, now)?
                    .ok_or_else(|| {
                        HubError::Unavailable("coordination request disappeared".into())
                    })?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub(crate) fn seed_start_coordination_request(
        &self,
        token: &str,
        start: &WorkStart,
        now: i64,
    ) -> Result<CoordinationRequest> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            lock_work_capacity(&mut tx, &who)?;
            let scope = start.validate(&who)?;
            let existing = resolve_work(&mut tx, &who, start, now)?;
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
            let overlaps =
                work_scope_overlaps(&mut tx, &who, &proposal.scope, exclude.as_deref(), now)?;
            let request = create_coordination_request(
                &mut tx,
                &who,
                &start.session,
                proposal,
                &overlaps,
                now,
            )?;
            tx.commit()?;
            Ok(request)
        })
    }

    pub(crate) fn seed_checkpoint_coordination_request(
        &self,
        token: &str,
        checkpoint: &WorkCheckpoint,
        now: i64,
    ) -> Result<CoordinationRequest> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            lock_work_capacity(&mut tx, &who)?;
            let item = scoped_work(&mut tx, &who, &checkpoint.work_id, now, true)?
                .ok_or_else(|| HubError::Invalid("unknown work item".into()))?;
            let scope = checkpoint
                .normalized_scope()?
                .unwrap_or_else(|| item.scope.clone());
            let overlaps = work_scope_overlaps(&mut tx, &who, &scope, Some(&item.id), now)?;
            let proposal = CoordinationProposal {
                work_id: Some(item.id),
                source: None,
                request_key: None,
                title: item.title,
                scope,
            };
            let request = create_coordination_request(
                &mut tx,
                &who,
                &checkpoint.session,
                proposal,
                &overlaps,
                now,
            )?;
            tx.commit()?;
            Ok(request)
        })
    }
}
