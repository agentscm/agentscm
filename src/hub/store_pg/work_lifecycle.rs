use super::*;

/// `named` is false when the caller named no session and `start.session` was resolved for it.
fn start_in(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    start: &WorkStart,
    named: bool,
    now: i64,
) -> Result<WorkStartResult> {
    start_overlap_in(tx, who, start, named, &[], now)
}

pub(super) fn start_overlap_in(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    start: &WorkStart,
    named: bool,
    consents: &[crate::hub::work_overlap::WorkOverlapConsent],
    now: i64,
) -> Result<WorkStartResult> {
    if who.read_only {
        return Err(HubError::Unauthorized);
    }
    let scope = start.validate(who)?;
    if let Some(mut item) = resolve_work(tx, who, start, now)? {
        if start
            .issue_choice
            .as_ref()
            .is_some_and(|choice| *choice != item.initial_issue_choice)
        {
            return Err(HubError::Invalid(
                "initial issue choice differs; use the explicit issue link update".into(),
            ));
        }
        if start.role != WorkRole::Lead {
            let previous_item_bytes = stored_work_item_bytes(tx, &item.id)?;
            let participant_generation = tx
                .query_opt(
                    "SELECT generation FROM hub_work_participants
                     WHERE work=$1 AND token=$2 AND session=$3",
                    &[&item.id, &who.token, &start.session],
                )?
                .map(|row| row.get::<_, i64>(0));
            work_transition::check_other_owner_share(
                &item,
                &who.owner.id,
                &who.token,
                &start.session,
            )?;
            if let Some(existing) = item
                .participants
                .iter()
                .find(|p| p.token == who.token && p.session == start.session)
            {
                if existing.role == WorkRole::Lead {
                    return Err(HubError::Invalid(
                        "the lead role can only change through takeover".into(),
                    ));
                }
                if existing.role == start.role && participant_generation == Some(item.generation) {
                    return Ok(WorkStartResult {
                        holder_intents: None,
                        reclaimed: Vec::new(),
                        item,
                        created: false,
                        joined: false,
                        took_over: false,
                        conflict: None,
                        context: None,
                        coordination_request: None,
                        preflight: None,
                    });
                }
                item.participants
                    .retain(|p| p.token != who.token || p.session != start.session);
            } else if item.participants.len() >= 100 {
                return Err(HubError::Invalid(
                    "work has the maximum of 100 participants".into(),
                ));
            }
            if !scope.is_empty() {
                let elsewhere = tx
                    .query_opt(
                        "SELECT w.id FROM hub_work_items w
                         JOIN hub_work_items t ON t.id = $1
                         JOIN hub_work_participants p ON p.work = w.id
                         WHERE w.id <> t.id AND w.provider = t.provider AND w.host = t.host
                           AND w.repository = t.repository
                           AND w.repository_id IS NOT DISTINCT FROM t.repository_id
                           AND w.state IN ('active','blocked') AND w.reservation_basis IS NOT NULL
                           AND p.token = $2 AND p.session = $3 AND p.generation = w.generation
                         ORDER BY w.id LIMIT 1",
                        &[&item.id, &who.token, &start.session],
                    )?
                    .map(|row| row.get::<_, String>(0));
                let holds = work_holds_reservation(tx, &item.id)?;
                helper_join_editable(&item, holds, elsewhere.as_deref(), &scope)?;
            }
            item.participants.push(WorkParticipant {
                owner: who.owner.id.clone(),
                login: who.owner.login.clone(),
                token: who.token.clone(),
                agent: who.agent.clone(),
                session: start.session.clone(),
                role: start.role,
            });
            item.participants.sort_by(|a, b| {
                (&a.owner, &a.token, &a.session).cmp(&(&b.owner, &b.token, &b.session))
            });
            item.updated_at = now;
            let event = work_event("work_joined", &item)?;
            let seq = append(tx, &event)?;
            item.updated_seq = seq;
            tx.execute(
                "INSERT INTO hub_work_participants
                    (work, token, owner, agent, session, role, generation, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)
                 ON CONFLICT (work, token, session) DO UPDATE SET role = excluded.role,
                    agent = excluded.agent, generation = excluded.generation,
                    updated_at = excluded.updated_at",
                &[
                    &item.id,
                    &who.token,
                    &who.owner.id,
                    &who.agent,
                    &start.session,
                    &role_name(start.role),
                    &item.generation,
                    &now,
                ],
            )?;
            let snapshot = save_work_version(tx, &item, seq)?;
            let delta = work_transition_payload_bytes(&snapshot, &event)?
                .checked_sub(previous_item_bytes)
                .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
            adjust_work_payload_capacity(tx, who, delta, now)?;
            work_dependencies::changed(tx, who, &item, now)?;
            return Ok(WorkStartResult {
                holder_intents: None,
                reclaimed: Vec::new(),
                item,
                created: false,
                joined: true,
                took_over: false,
                conflict: None,
                context: None,
                coordination_request: None,
                preflight: None,
            });
        }
        if item.state == WorkState::Finished && start.takeover_generation.is_some() {
            return Err(HubError::Invalid(
                "finished work cannot be taken over; reopen it instead".into(),
            ));
        }
        if item.lead_token == who.token
            && item.lead_session == start.session
            && start.takeover_generation.is_none()
        {
            // A woken lead whose scope another Work took gets the answer the edit guard gives it.
            if !work_holds_reservation(tx, &item.id)?
                && let Some(refusal) = lapsed_hold_refusal(tx, who, &start.session, Some(&item.id))?
            {
                return Err(HubError::lease_lapsed(refusal));
            }
            // The description is set when the Work is created; a later start's is not compared, so a lead
            // resuming Work made before descriptions existed is not refused for adding one.
            if item.title != start.title
                || item.scope != scope
                || item.branch != start.branch
                || item.worktree != start.worktree
                || item.next_action != start.next_action
                || item.depends_on != start.depends_on
                || item.related_work != start.related_work
            {
                return Ok(WorkStartResult {
                    holder_intents: None,
                    reclaimed: Vec::new(),
                    conflict: Some(WorkStartConflict {
                        kind: WorkConflictKind::MetadataChanged,
                        current_generation: item.generation,
                        overlaps: Vec::new(),
                        operational: Vec::new(),
                    }),
                    item,
                    created: false,
                    joined: false,
                    took_over: false,
                    context: None,
                    coordination_request: None,
                    preflight: None,
                });
            }
            let mut overlaps = if work_holds_reservation(tx, &item.id)? {
                work_scope_overlaps(tx, who, &item.scope, Some(&item.id), now)?
            } else {
                Vec::new()
            };
            crate::hub::work_overlap::annotate(&mut overlaps, consents);
            if start.takeover_generation.is_some() {
                for overlap in &mut overlaps {
                    overlap.agreed_paths.clear();
                }
            }
            overlaps.retain(WorkScopeOverlap::unresolved);
            // The lead asking again for its own lapsed Work is a fresh admission. A call that named
            // no session is not the lead's own, so it cannot hold the scope again.
            let mut reclaimed = Vec::new();
            if overlaps.is_empty()
                && let Some((renewed, expired)) = lapsed_at(tx, &item.id, now)?
            {
                if !named {
                    return Err(HubError::lease_lapsed(lapsed_unheld_text(
                        &item.id,
                        item.generation,
                        renewed,
                        expired,
                        Unheld::UnnamedStart,
                    )));
                }
                let lapsed = lapsed_overlapping(tx, who, &item.scope, Some(&item.id), now)?;
                set_work_reservation(tx, &item.id, None, Some("admitted"), now)?;
                reclaimed = lapse_reservations(tx, who, &lapsed, &item.id, now)?;
            }
            let coordination_request = if overlaps.is_empty() {
                None
            } else {
                Some(create_coordination_request(
                    tx,
                    who,
                    &start.session,
                    CoordinationProposal {
                        work_id: Some(item.id.clone()),
                        source: None,
                        request_key: None,
                        title: item.title.clone(),
                        scope: item.scope.clone(),
                    },
                    &overlaps,
                    now,
                )?)
            };
            return Ok(WorkStartResult {
                holder_intents: None,
                reclaimed,
                item,
                created: false,
                joined: false,
                took_over: false,
                conflict: None,
                context: None,
                coordination_request,
                preflight: None,
            });
        }
        let held = work_holds_reservation(tx, &item.id)?;
        // A held reservation is open to takeover only once its lease lapsed: a revoked lead token
        // may still be carried to its successor (#337), and a stale progress report alone never
        // opens it. Work that holds nothing keeps the claim-age rule. Active Work this token
        // started without naming a session passes to the same token's first named session that
        // asks, so an unnamed start can be linked to the conversation whose hooks check its edits.
        let adopting_default = named
            && item.lead_token == who.token
            && item.lead_session == DEFAULT_SESSION
            && start.session != DEFAULT_SESSION
            && matches!(item.state, WorkState::Active | WorkState::Blocked);
        let open = adopting_default
            || if held {
                lease_lapsed(tx, &item.id, now)?
            } else {
                item.claim_status == ClaimStatus::Stale
            };
        let fenced = start.takeover_generation == Some(item.generation)
            || (adopting_default && start.takeover_generation.is_none());
        if !fenced {
            let kind = if start.takeover_generation.is_some() {
                WorkConflictKind::GenerationChanged
            } else if open {
                WorkConflictKind::StaleTakeoverRequired
            } else {
                WorkConflictKind::ClaimHeld
            };
            return Ok(WorkStartResult {
                holder_intents: None,
                reclaimed: Vec::new(),
                conflict: Some(WorkStartConflict {
                    kind,
                    current_generation: item.generation,
                    overlaps: Vec::new(),
                    operational: Vec::new(),
                }),
                item,
                created: false,
                joined: false,
                took_over: false,
                context: None,
                coordination_request: None,
                preflight: None,
            });
        }
        // Work that released its reservation can be resumed by any token of its owner, whatever
        // the state or claim age; the admission check below decides whether it may hold again.
        let released_by_owner = item.owner == who.owner.id && !held;
        let resuming_own_paused = (item.lead_token == who.token
            && item.state == WorkState::Paused
            && start.takeover_generation == Some(item.generation))
            || released_by_owner;
        if !resuming_own_paused && !open && item.state != WorkState::Handover {
            return Ok(WorkStartResult {
                holder_intents: None,
                reclaimed: Vec::new(),
                conflict: Some(WorkStartConflict {
                    kind: WorkConflictKind::ClaimHeld,
                    current_generation: item.generation,
                    overlaps: Vec::new(),
                    operational: Vec::new(),
                }),
                item,
                created: false,
                joined: false,
                took_over: false,
                context: None,
                coordination_request: None,
                preflight: None,
            });
        }
        // Work that holds no live reservation, released or lapsed, must win the scope again before
        // anyone leads it.
        let own_lapse = if held {
            lapsed_at(tx, &item.id, now)?
        } else {
            None
        };
        let mut lapsed = Vec::new();
        if !held || own_lapse.is_some() || start.takeover_generation.is_some() {
            lapsed = lapsed_overlapping(tx, who, &item.scope, Some(&item.id), now)?;
            let mut overlaps = work_scope_overlaps(tx, who, &item.scope, Some(&item.id), now)?;
            crate::hub::work_overlap::annotate(&mut overlaps, consents);
            if start.takeover_generation.is_some() {
                for overlap in &mut overlaps {
                    overlap.agreed_paths.clear();
                }
            }
            overlaps.retain(WorkScopeOverlap::unresolved);
            if let Some(first) = overlaps.first() {
                return Ok(WorkStartResult {
                    holder_intents: None,
                    reclaimed: Vec::new(),
                    conflict: Some(WorkStartConflict {
                        kind: WorkConflictKind::ScopeOverlap,
                        current_generation: first.item.generation,
                        overlaps,
                        operational: Vec::new(),
                    }),
                    item,
                    created: false,
                    joined: false,
                    took_over: false,
                    context: None,
                    coordination_request: None,
                    preflight: None,
                });
            }
        }
        // A session leads one active or blocked goal, so it pauses or ends that one first.
        if let Some(current) = unfinished_for_session(tx, who, &start.session, now)?
            && current.id != item.id
        {
            return Ok(WorkStartResult {
                holder_intents: None,
                reclaimed: Vec::new(),
                conflict: Some(WorkStartConflict {
                    kind: WorkConflictKind::SessionGoalChanged,
                    current_generation: current.generation,
                    overlaps: Vec::new(),
                    operational: Vec::new(),
                }),
                item: current,
                created: false,
                joined: false,
                took_over: false,
                context: None,
                coordination_request: None,
                preflight: None,
            });
        }
        // Its previous lead may have unpushed edits too, so another taker is told before it leads.
        let own_reclaimed = own_lapse
            .filter(|_| item.lead_token != who.token || item.lead_session != start.session)
            .map(|(_, expired)| reclaimed_hold(&item, expired));
        let previous_item_bytes = stored_work_item_bytes(tx, &item.id)?;
        let previous_lead_token = item.lead_token.clone();
        let previous_lead_session = item.lead_session.clone();
        let previous_lead_owner = item
            .participants
            .iter()
            .find(|participant| participant.role == WorkRole::Lead)
            .map(|participant| participant.owner.clone());
        for participant in &mut item.participants {
            if participant.role == WorkRole::Lead {
                participant.role = WorkRole::Helper;
            }
        }
        work_transition::check_other_owner_share(&item, &who.owner.id, &who.token, &start.session)?;
        if !item.participants.iter().any(|participant| {
            participant.token == who.token && participant.session == start.session
        }) && item.participants.len() >= 100
        {
            return Err(HubError::Invalid(
                "work has the maximum of 100 participants".into(),
            ));
        }
        item.participants.retain(|participant| {
            participant.token != who.token || participant.session != start.session
        });
        item.participants.push(WorkParticipant {
            owner: who.owner.id.clone(),
            login: who.owner.login.clone(),
            token: who.token.clone(),
            agent: who.agent.clone(),
            session: start.session.clone(),
            role: WorkRole::Lead,
        });
        item.lead_token = who.token.clone();
        item.lead_agent = who.agent.clone();
        item.lead_session = start.session.clone();
        // The lead's own self-report survives only the same owner's same session resuming.
        if previous_lead_session != start.session
            || previous_lead_owner.as_deref() != Some(who.owner.id.as_str())
        {
            item.finished_paths.clear();
        }
        item.generation += 1;
        item.state = WorkState::Active;
        item.claim_status = ClaimStatus::Active;
        item.last_checkin_at = now;
        item.reported_at = None;
        item.updated_at = now;
        let event = work_event("work_takeover", &item)?;
        let seq = append(tx, &event)?;
        item.updated_seq = seq;
        tx.execute(
            "UPDATE hub_work_participants SET role = 'helper', updated_at = $2
             WHERE work = $1 AND role = 'lead'",
            &[&item.id, &now],
        )?;
        tx.execute(
            "INSERT INTO hub_work_participants
                (work, token, owner, agent, session, role, generation, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 'lead', $6, $7, $7)
             ON CONFLICT (work, token, session) DO UPDATE SET role = 'lead',
                owner = excluded.owner, agent = excluded.agent, generation = excluded.generation,
                updated_at = excluded.updated_at",
            &[
                &item.id,
                &who.token,
                &who.owner.id,
                &who.agent,
                &start.session,
                &item.generation,
                &now,
            ],
        )?;
        let snapshot = save_work_version(tx, &item, seq)?;
        set_work_reservation(tx, &item.id, None, Some("admitted"), now)?;
        let mut reclaimed: Vec<ReclaimedHold> = own_reclaimed.into_iter().collect();
        reclaimed.extend(lapse_reservations(tx, who, &lapsed, &item.id, now)?);
        release_session_intent(tx, &previous_lead_token, &previous_lead_session, now)?;
        // Requests follow a new lead; the same lead resuming keeps them as they are.
        if previous_lead_token != who.token || previous_lead_session != start.session {
            retarget_coordination_requests(
                tx,
                who,
                &item.id,
                item.generation,
                &start.session,
                now,
            )?;
        }
        let delta = work_transition_payload_bytes(&snapshot, &event)?
            .checked_sub(previous_item_bytes)
            .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
        adjust_work_payload_capacity(tx, who, delta, now)?;
        work_dependencies::changed(tx, who, &item, now)?;
        return Ok(WorkStartResult {
            holder_intents: None,
            reclaimed,
            item,
            created: false,
            joined: false,
            took_over: true,
            conflict: None,
            context: None,
            coordination_request: None,
            preflight: None,
        });
    }
    if start.work_id.is_some() {
        return Err(HubError::Invalid("unknown work item".into()));
    }
    if let Some(item) = unfinished_for_session(tx, who, &start.session, now)? {
        return Ok(WorkStartResult {
            holder_intents: None,
            reclaimed: Vec::new(),
            conflict: Some(WorkStartConflict {
                kind: WorkConflictKind::SessionGoalChanged,
                current_generation: item.generation,
                overlaps: Vec::new(),
                operational: Vec::new(),
            }),
            item,
            created: false,
            joined: false,
            took_over: false,
            context: None,
            coordination_request: None,
            preflight: None,
        });
    }
    let lapsed = lapsed_overlapping(tx, who, &scope, None, now)?;
    let mut overlaps = work_scope_overlaps(tx, who, &scope, None, now)?;
    crate::hub::work_overlap::annotate(&mut overlaps, consents);
    if start.takeover_generation.is_some() {
        for overlap in &mut overlaps {
            overlap.agreed_paths.clear();
        }
    }
    overlaps.retain(WorkScopeOverlap::unresolved);
    if let Some(first) = overlaps.first() {
        let coordination_request = create_coordination_request(
            tx,
            who,
            &start.session,
            CoordinationProposal {
                work_id: None,
                source: start.source.clone(),
                request_key: start.request_key.clone(),
                title: start.title.clone(),
                scope: scope.clone(),
            },
            &overlaps,
            now,
        )?;
        return Ok(WorkStartResult {
            holder_intents: None,
            reclaimed: Vec::new(),
            item: first.item.clone(),
            created: false,
            joined: false,
            took_over: false,
            conflict: Some(WorkStartConflict {
                kind: WorkConflictKind::ScopeOverlap,
                current_generation: first.item.generation,
                overlaps,
                operational: Vec::new(),
            }),
            context: None,
            coordination_request: Some(coordination_request),
            preflight: None,
        });
    }
    relation_targets(tx, who, &start.depends_on)?;
    relation_targets(tx, who, &start.related_work)?;
    let id = new_id("wrk")?;
    let source = match (&start.source, &start.request_key) {
        (Some(source), None) => WorkSource::Forge {
            provider: source.provider.clone(),
            host: source.host.clone(),
            repository: source.repository.clone(),
            issue: source.issue.clone(),
        },
        (None, Some(request_key)) => WorkSource::Native {
            request_key: request_key.clone(),
        },
        _ => return Err(HubError::Invalid("invalid work resolver".into())),
    };
    let mut item = WorkItem {
        initial_issue_choice: start.issue_choice.clone().unwrap_or_default(),
        issue_link: start
            .issue_choice
            .as_ref()
            .and_then(|choice| choice.linked_issue())
            .cloned(),
        id: id.clone(),
        repository: who.repository.clone(),
        owner: who.owner.id.clone(),
        owner_login: who.owner.login.clone(),
        source,
        title: start.title.clone(),
        description: start.description.clone(),
        state: WorkState::Active,
        claim_status: ClaimStatus::Active,
        last_checkin_at: now,
        reported_at: None,
        generation: 1,
        lead_token: who.token.clone(),
        lead_agent: who.agent.clone(),
        lead_session: start.session.clone(),
        participants: vec![WorkParticipant {
            owner: who.owner.id.clone(),
            login: who.owner.login.clone(),
            token: who.token.clone(),
            agent: who.agent.clone(),
            session: start.session.clone(),
            role: WorkRole::Lead,
        }],
        scope,
        finished_paths: Vec::new(),
        branch: start.branch.clone(),
        branches: Vec::new(),
        worktree: start.worktree.clone(),
        next_action: start.next_action.clone(),
        current: None,
        blocker: None,
        depends_on: start.depends_on.clone(),
        related_work: start.related_work.clone(),
        created_at: now,
        updated_at: now,
        created_seq: 0,
        updated_seq: 0,
    };
    let event = work_event("work_started", &item)?;
    let seq = append(tx, &event)?;
    item.created_seq = seq;
    item.updated_seq = seq;
    let (source_provider, source_host, source_repository, source_issue, request_key) =
        match &item.source {
            WorkSource::Native { request_key } => (None, None, None, None, Some(request_key)),
            WorkSource::Forge {
                provider,
                host,
                repository,
                issue,
            } => (
                Some(provider),
                Some(host),
                Some(repository),
                Some(issue),
                None,
            ),
        };
    let scope_json = json_string(&item.scope)?;
    let snapshot = json_string(&item)?;
    tx.execute(
        "INSERT INTO hub_work_items
            (id, provider, host, repository, repository_id, owner, lead_token, lead_agent,
             lead_session, generation, source_provider, source_host, source_repository,
             source_issue, request_key, title, state, scope, branch, worktree, next_action,
             current_checkpoint, snapshot, created_at, updated_at, created_seq, updated_seq,
             reservation_basis, reservation_renewed_at, reservation_expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 1, $10, $11, $12, $13, $14,
                 $15, 'active', $16, $17, $18, $19, NULL, $20, $21, $21, $22, $22, 'admitted',
                 $21, $21::bigint + $23::bigint)",
        &[
            &item.id,
            &who.owner.identity.provider,
            &who.owner.identity.host,
            &who.repository,
            &who.repository_id,
            &who.owner.id,
            &who.token,
            &who.agent,
            &start.session,
            &source_provider,
            &source_host,
            &source_repository,
            &source_issue,
            &request_key,
            &item.title,
            &scope_json,
            &item.branch,
            &item.worktree,
            &item.next_action,
            &snapshot,
            &now,
            &seq,
            &LEASE_SECONDS,
        ],
    )?;
    tx.execute(
        "INSERT INTO hub_work_participants
            (work, token, owner, agent, session, role, generation, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, 'lead', 1, $6, $6)",
        &[
            &id,
            &who.token,
            &who.owner.id,
            &who.agent,
            &start.session,
            &now,
        ],
    )?;
    replace_relations(tx, who, &id, &item.depends_on, &item.related_work)?;
    let declarations_snapshot = json_string(&WorkDeclarations::legacy(&item))?;
    tx.execute(
        "INSERT INTO hub_work_declarations (work,snapshot,event_seq) VALUES ($1,$2,$3)",
        &[&id, &declarations_snapshot, &seq],
    )?;

    tx.execute(
        "INSERT INTO hub_work_versions (work, event_seq, state, snapshot)
         VALUES ($1, $2, 'active', $3)",
        &[&id, &seq, &snapshot],
    )?;
    adjust_work_payload_capacity(
        tx,
        who,
        work_transition_payload_bytes(&snapshot, &event)?
            + work_payload_row_bytes(declarations_snapshot.len())?,
        now,
    )?;
    work_dependencies::changed(tx, who, &item, now)?;
    let reclaimed = lapse_reservations(tx, who, &lapsed, &id, now)?;
    bind_coordination_request(tx, who, &start.session, &item, now)?;
    Ok(WorkStartResult {
        holder_intents: None,
        reclaimed,
        item,
        created: true,
        joined: false,
        took_over: false,
        conflict: None,
        context: None,
        coordination_request: None,
        preflight: None,
    })
}

/// The body of a work transition, run in the caller's transaction. The caller commits.
pub(super) fn work_transition_in(
    tx: &mut postgres::Transaction<'_>,
    actor: &WorkTransitionActor<'_>,
    request: &WorkTransitionRequest,
    now: i64,
) -> Result<WorkTransitionResult> {
    let who = match actor {
        WorkTransitionActor::Agent { token } => work_who(tx, token, now)?,
        WorkTransitionActor::Person {
            user,
            repository,
            repository_id,
            ..
        }
        | WorkTransitionActor::Policy {
            owner: user,
            repository,
            repository_id,
        } => {
            if user.disabled {
                return Err(HubError::Unauthorized);
            }
            work_transition::person_who(user, repository, *repository_id)
        }
    };
    if who.read_only {
        return Err(HubError::Unauthorized);
    }
    let via = match actor {
        WorkTransitionActor::Agent { .. } => work_transition::ActorVia::Agent,
        WorkTransitionActor::Person { .. } => work_transition::ActorVia::Person,
        WorkTransitionActor::Policy { .. } => work_transition::ActorVia::Policy,
    };
    lock_work_capacity(tx, &who)?;
    let scope = resolved_scope(
        tx,
        &who.owner.identity.host,
        &who.repository,
        who.repository_id,
    )?;
    lock_repository(tx, &scope)?;
    let mut item = scoped_work(tx, &who, &request.work_id, now, true)?
        .ok_or_else(|| HubError::Invalid("unknown work item".into()))?;
    let envelope = request.envelope(via, &who.owner.id)?;
    if let Some(row) = tx.query_opt(
        "SELECT o.request, v.snapshot, o.event_seq FROM hub_work_checkpoint_ops o
                 JOIN hub_work_versions v ON v.work = o.work AND v.event_seq = o.event_seq
                 WHERE o.work = $1 AND o.operation_id = $2",
        &[&item.id, &request.operation_id],
    )? {
        let previous: String = row.get(0);
        if previous != envelope {
            return Err(HubError::Invalid(
                "operation_id was already used for another request".into(),
            ));
        }
        let snapshot: String = row.get(1);
        let committed: WorkItem = json_value(&snapshot)?;
        let event_seq: i64 = row.get(2);
        return Ok(WorkTransitionResult {
            holder_intents: None,
            reclaimed: Vec::new(),
            item,
            receipt: Some(CheckpointReceipt {
                work_id: request.work_id.clone(),
                operation_id: request.operation_id.clone(),
                generation: committed.generation,
                event_seq,
                replayed: true,
            }),
            conflict: None,
        });
    }
    let acting = work_transition::classify(&item, &who, actor, request.session.as_deref())?
        .ok_or(HubError::Unauthorized)?;
    if matches!(actor, WorkTransitionActor::Policy { .. })
                && request.transition == work_transition::WorkTransitionKind::Complete
                && tx.execute(
                    "INSERT INTO hub_work_merge_prompts (work, audience, delivered_at) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                    &[&item.id, &crate::hub::merged_holds::HUB_COMPLETE, &now],
                )? == 0
            {
                return Err(HubError::invalid_or_changed("The Hub already completed this Work once.".into()));
            }
    let columns_row = tx.query_one(
        "SELECT terminal_outcome, reservation_basis FROM hub_work_items WHERE id = $1",
        &[&item.id],
    )?;
    let outcome_column: Option<String> = columns_row.get(0);
    let basis_column: Option<String> = columns_row.get(1);
    let held = basis_column.is_some();
    let only_joins_since = item.updated_seq != request.expected_updated_seq
                && !request.transition.needs_exact_seq()
                && tx
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM hub_events WHERE subject = $1 AND seq = $2 AND seq < $3)
                            AND NOT EXISTS(SELECT 1 FROM hub_events WHERE subject = $1
                                AND seq > $2 AND seq <= $3 AND kind <> 'work_joined')
                    AND $2 >= COALESCE((SELECT MAX(r.event_floor_seq) FROM hub_work_retention r
                        JOIN hub_work_items w ON w.id = $1 AND r.provider = w.provider
                        AND r.host = w.host AND r.repository = w.repository
                        AND r.repository_id IS NOT DISTINCT FROM w.repository_id), 0)",
                        &[&item.id, &request.expected_updated_seq, &item.updated_seq],
                    )?
                    .get::<_, bool>(0);
    work_transition::check(&item, held, &acting, request, only_joins_since)?;
    if request.transition == work_transition::WorkTransitionKind::Retain
        && let Some((renewed, expired)) = lapsed_at(tx, &item.id, now)?
    {
        return Err(HubError::lease_lapsed(lapsed_unheld_text(
            &item.id,
            item.generation,
            renewed,
            expired,
            Unheld::Retain,
        )));
    }
    if let Some(by) = &request.superseded_by {
        relation_targets(tx, &who, std::slice::from_ref(by))?;
    }
    let mut lapsed = Vec::new();
    if request.transition == work_transition::WorkTransitionKind::Reopen {
        // Reopening is a fresh admission whatever the client checked beforehand.
        lapsed = lapsed_overlapping(tx, &who, &item.scope, Some(&item.id), now)?;
        let overlaps = work_scope_overlaps(tx, &who, &item.scope, Some(&item.id), now)?;
        if let Some(first) = overlaps.first() {
            let conflict = WorkStartConflict {
                kind: WorkConflictKind::ScopeOverlap,
                current_generation: first.item.generation,
                overlaps,
                operational: Vec::new(),
            };
            return Ok(WorkTransitionResult {
                holder_intents: None,
                reclaimed: Vec::new(),
                item,
                receipt: None,
                conflict: Some(conflict),
            });
        }
    }
    let prior = work_transition::Prior {
        state: item.state,
        basis: basis_column
            .as_deref()
            .and_then(work_transition::ReservationBasis::from_column),
        outcome: outcome_column
            .as_deref()
            .and_then(work_transition::TerminalOutcome::from_column),
        generation: item.generation,
        lead_token: item.lead_token.clone(),
        lead_agent: item.lead_agent.clone(),
        lead_session: item.lead_session.clone(),
    };
    let previous_item_bytes = stored_work_item_bytes(tx, &item.id)?;
    let previous_scope = item.scope.clone();
    let columns = work_transition::apply(&mut item, request, &acting, &prior, now)?;
    let event = work_transition::event(&item, request, &acting, &prior, &columns)?;
    let seq = append(tx, &event)?;
    item.updated_seq = seq;
    let snapshot = save_work_version(tx, &item, seq)?;
    // A prune or a partial release changes neither the outcome nor the reservation, so its
    // lease is not reset.
    if !matches!(
        request.transition,
        work_transition::WorkTransitionKind::PruneParticipants
            | work_transition::WorkTransitionKind::ReleasePaths
    ) {
        set_work_reservation(
            tx,
            &item.id,
            columns
                .outcome
                .map(work_transition::TerminalOutcome::column),
            columns.basis.map(work_transition::ReservationBasis::column),
            now,
        )?;
    }
    let reclaimed = lapse_reservations(tx, &who, &lapsed, &item.id, now)?;
    if request.superseded_by.is_some() {
        replace_relations(tx, &who, &item.id, &item.depends_on, &item.related_work)?;
    }
    for removed in &columns.removed {
        tx.execute(
            "DELETE FROM hub_work_participants WHERE work = $1 AND token = $2 AND session = $3",
            &[&item.id, &removed.token, &removed.session],
        )?;
        // The intent a pruned session holds for this Work goes with it, unless the
        // session is still eligible on other Work.
        if !session_eligible_elsewhere(tx, &item.id, &removed.token, &removed.session)? {
            release_session_intent(tx, &removed.token, &removed.session, now)?;
        }
    }
    if request.transition == work_transition::WorkTransitionKind::Reopen {
        tx.execute(
            "UPDATE hub_work_participants SET role = 'helper', updated_at = $2
                     WHERE work = $1 AND role = 'lead'",
            &[&item.id, &now],
        )?;
        tx.execute(
                    "INSERT INTO hub_work_participants
                        (work, token, owner, agent, session, role, generation, created_at, updated_at)
                     VALUES ($1, $2, $3, $4, $5, 'lead', $6, $7, $7)
                     ON CONFLICT (work, token, session) DO UPDATE SET role = 'lead',
                        owner = excluded.owner, agent = excluded.agent,
                        generation = excluded.generation, updated_at = excluded.updated_at",
                    &[
                        &item.id,
                        &item.lead_token,
                        &acting.user_id,
                        &item.lead_agent,
                        &item.lead_session,
                        &item.generation,
                        &now,
                    ],
                )?;
    }
    if request.transition == work_transition::WorkTransitionKind::Reopen
        && prior.lead_changed(&item)
    {
        // Open requests followed the old lead; they go back to waiting for the new one.
        retarget_coordination_requests(
            tx,
            &who,
            &item.id,
            item.generation,
            &item.lead_session,
            now,
        )?;
    }
    tx.execute(
        "INSERT INTO hub_work_checkpoint_ops (work, operation_id, request, event_seq)
                 VALUES ($1, $2, $3, $4)",
        &[&item.id, &request.operation_id, &envelope, &seq],
    )?;
    let mut delta = work_transition_payload_bytes(&snapshot, &event)?
        .checked_sub(previous_item_bytes)
        .and_then(|bytes| bytes.checked_add(work_payload_row_bytes(envelope.len()).ok()?))
        .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
    if work_transition::releases_claims(request.transition) {
        let cause = work_transition::ReleaseCause::transition(request, &acting);
        delta = delta
            .checked_add(release_work_holds(
                tx,
                &item,
                &cause,
                prior.basis.is_some(),
                now,
            )?)
            .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
        record_work_payload_delta(tx, &who, delta, now)?;
    } else if request.transition == work_transition::WorkTransitionKind::ReleasePaths {
        let cause = work_transition::ReleaseCause::transition(request, &acting);
        delta = delta
            .checked_add(release_path_holds(
                tx,
                &item,
                &previous_scope,
                &request.released_keys()?,
                &cause,
                now,
            )?)
            .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
        // Cleanup of claims: its size is recorded without a quota check, as for a release.
        record_work_payload_delta(tx, &who, delta, now)?;
    } else {
        adjust_work_payload_capacity(tx, &who, delta, now)?;
    }
    work_dependencies::changed(tx, &who, &item, now)?;
    Ok(WorkTransitionResult {
        holder_intents: None,
        reclaimed,
        receipt: Some(CheckpointReceipt {
            work_id: item.id.clone(),
            operation_id: request.operation_id.clone(),
            generation: item.generation,
            event_seq: seq,
            replayed: false,
        }),
        item,
        conflict: None,
    })
}

/// Frees only the released paths of a partial release: from every participant session's intent
/// and from the participants' tokens' session-less intents, then records the
/// `coordination_target_released` event of each open request that targets the Work and asks for
/// a released path. Returns the payload bytes the request events add.
fn release_path_holds(
    tx: &mut postgres::Transaction<'_>,
    item: &WorkItem,
    previous: &[String],
    released: &[String],
    cause: &work_transition::ReleaseCause,
    now: i64,
) -> Result<i64> {
    trim_session_intents(tx, item, previous, now)?;
    let mut tokens: Vec<String> = work_transition::claim_sessions(item)
        .into_iter()
        .map(|(token, _)| token)
        .collect();
    tokens.dedup();
    for token in tokens {
        let intents = tx.query(
            "SELECT i.id FROM hub_intents i
             WHERE i.token = $1 AND i.released_at IS NULL AND i.expires_at > $2
               AND NOT EXISTS (SELECT 1 FROM hub_sessions s WHERE s.intent = i.id)
             ORDER BY i.id",
            &[&token, &now],
        )?;
        for row in intents {
            let intent: String = row.get(0);
            trim_intent(tx, item, &token, &intent, previous, now)?;
        }
    }
    note_released_requests(tx, item, released, cause, now)
}

/// Records the `coordination_target_released` event of each open request that targets the Work
/// and asks for a released path. Returns the payload bytes the events add.
fn note_released_requests(
    tx: &mut postgres::Transaction<'_>,
    item: &WorkItem,
    released: &[String],
    cause: &work_transition::ReleaseCause,
    now: i64,
) -> Result<i64> {
    let open = tx.query(
        "SELECT r.id, r.status, r.proposed_work, r.proposed_scope
         FROM hub_coordination_requests r
         WHERE r.status IN ('pending', 'responded')
           AND EXISTS (SELECT 1 FROM hub_coordination_targets t
                       WHERE t.request = r.id AND t.work = $1)
         ORDER BY r.id",
        &[&item.id],
    )?;
    let mut delta = 0i64;
    for row in open {
        let id: String = row.get(0);
        let status: String = row.get(1);
        let proposed_work: Option<String> = row.get(2);
        let proposed: Vec<String> = json_value(&row.get::<_, String>(3))?;
        if scope_overlap_reasons(released, &proposed).is_empty() {
            continue;
        }
        let event = work_transition::released_target_event(&id, item, cause)?;
        let seq = append(tx, &event)?;
        save_coordination_version(
            tx,
            &id,
            parse_status(&status)?,
            proposed_work.as_deref(),
            now,
            seq,
        )?;
        delta = delta
            .checked_add(coordination_payload_bytes(&[""], &event)?)
            .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
    }
    Ok(delta)
}

/// Releases the token's live intents that no session holds and that cover part of `scope`.
/// A plain intent announce has no session, so only the path overlap ties it to the Work.
fn release_sessionless_intents(
    tx: &mut postgres::Transaction<'_>,
    work: &str,
    token: &str,
    scope: &[String],
    now: i64,
) -> Result<()> {
    // Paths another Work of the token covers while one of its sessions is eligible there are not
    // this Work's to free.
    let elsewhere = other_eligible_scopes(tx, work, token)?;
    let intents = tx.query(
        "SELECT i.id FROM hub_intents i
         WHERE i.token = $1 AND i.released_at IS NULL AND i.expires_at > $2
           AND NOT EXISTS (SELECT 1 FROM hub_sessions s WHERE s.intent = i.id)
         ORDER BY i.id",
        &[&token, &now],
    )?;
    for row in intents {
        let intent: String = row.get(0);
        let keys = tx
            .query(
                "SELECT key FROM hub_intent_paths WHERE intent = $1 ORDER BY key",
                &[&intent],
            )?
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>();
        let ours = elsewhere.iter().fold(keys, |keys, other| {
            crate::hub::work::uncovered_scope(other, &keys)
        });
        if !scope_overlap_reasons(scope, &ours).is_empty() {
            release_in(tx, token, &intent, now)?;
        }
    }
    Ok(())
}

/// Frees what Work that was released or ended held: the live intent of every participant
/// session, the session-less intents of those tokens that cover its scope, and the targeting of
/// open coordination requests, which keep their status. Works with revoked tokens. Returns the
/// payload bytes the request events add; the caller records them without a quota check.
pub(super) fn release_work_holds(
    tx: &mut postgres::Transaction<'_>,
    item: &WorkItem,
    cause: &work_transition::ReleaseCause,
    held: bool,
    now: i64,
) -> Result<i64> {
    let sessions = work_transition::claim_sessions(item);
    for (token, session) in &sessions {
        // A session that is currently eligible on other Work keeps the intent it holds there.
        if !session_eligible_elsewhere(tx, &item.id, token, session)? {
            release_session_intent(tx, token, session, now)?;
        }
    }
    if held {
        let mut tokens: Vec<&str> = sessions.iter().map(|(token, _)| token.as_str()).collect();
        tokens.sort_unstable();
        tokens.dedup();
        for token in tokens {
            release_sessionless_intents(tx, &item.id, token, &item.scope, now)?;
        }
    }
    // Requests that target the Work or propose it stay open: a response stays a response and
    // nothing resolves.
    let open = tx.query(
        "SELECT r.id, r.status, r.proposed_work FROM hub_coordination_requests r
         WHERE r.status IN ('pending', 'responded')
           AND (r.proposed_work = $1
                OR EXISTS (SELECT 1 FROM hub_coordination_targets t
                           WHERE t.request = r.id AND t.work = $1))
         ORDER BY r.id",
        &[&item.id],
    )?;
    let mut delta = 0i64;
    for row in open {
        let id: String = row.get(0);
        let status: String = row.get(1);
        let proposed_work: Option<String> = row.get(2);
        let released = work_transition::released_target_event(&id, item, cause)?;
        let released_seq = append(tx, &released)?;
        save_coordination_version(
            tx,
            &id,
            parse_status(&status)?,
            proposed_work.as_deref(),
            now,
            released_seq,
        )?;
        delta = delta
            .checked_add(coordination_payload_bytes(&[""], &released)?)
            .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
    }
    Ok(delta)
}

/// A checkpoint inside the caller's transaction, which the caller commits. A refusal for
/// coordination has written its request, so the caller commits that one too.
pub(super) fn work_checkpoint_in(
    tx: &mut postgres::Transaction<'_>,
    token: &str,
    checkpoint: &WorkCheckpoint,
    now: i64,
) -> Result<WorkCheckpointResult> {
    checkpoint_overlap_in(tx, token, checkpoint, &[], now)
}

pub(super) fn checkpoint_overlap_in(
    tx: &mut postgres::Transaction<'_>,
    token: &str,
    checkpoint: &WorkCheckpoint,
    consents: &[crate::hub::work_overlap::WorkOverlapConsent],
    now: i64,
) -> Result<WorkCheckpointResult> {
    checkpoint.validate()?;
    let request = if consents.is_empty() {
        json_string(checkpoint)?
    } else {
        let mut ids: Vec<_> = consents.iter().map(|c| c.id.as_str()).collect();
        ids.sort();
        json_string(&json!({"checkpoint":checkpoint,"consent_ids":ids}))?
    };
    let who = work_who(tx, token, now)?;
    if who.read_only {
        return Err(HubError::Unauthorized);
    }
    lock_work_capacity(tx, &who)?;
    if checkpoint.kind == crate::hub::work::CheckpointKind::Finish {
        let scope = resolved_scope(
            tx,
            &who.owner.identity.host,
            &who.repository,
            who.repository_id,
        )?;
        lock_repository(tx, &scope)?;
    }
    let mut item = scoped_work(tx, &who, &checkpoint.work_id, now, true)?
        .ok_or_else(|| HubError::Invalid("unknown work item".into()))?;
    if let Some(row) = tx.query_opt(
        "SELECT o.request, v.snapshot, o.event_seq FROM hub_work_checkpoint_ops o
         JOIN hub_work_versions v ON v.work = o.work AND v.event_seq = o.event_seq
         WHERE o.work = $1 AND o.operation_id = $2",
        &[&checkpoint.work_id, &checkpoint.operation_id],
    )? {
        let previous: String = row.get(0);
        if previous != request {
            return Err(HubError::Invalid(
                "checkpoint operation_id was already used for another request".into(),
            ));
        }
        let snapshot: String = row.get(1);
        let committed: WorkItem = json_value(&snapshot)?;
        if committed.lead_token != token
            || committed.lead_session != checkpoint.session
            || committed.generation != checkpoint.generation
        {
            return Err(HubError::Invalid(
                "checkpoint operation belongs to another lead session".into(),
            ));
        }
        let event_seq: i64 = row.get(2);
        return Ok(WorkCheckpointResult {
            reclaimed: Vec::new(),
            item,
            receipt: CheckpointReceipt {
                work_id: checkpoint.work_id.clone(),
                operation_id: checkpoint.operation_id.clone(),
                generation: committed.generation,
                event_seq,
                replayed: true,
            },
        });
    }
    if item.state == WorkState::Finished {
        return Err(HubError::Invalid(
            "finished work accepts no checkpoint; reopen it first".into(),
        ));
    }
    if item.generation != checkpoint.generation {
        return Err(HubError::Invalid(format!(
            "checkpoint generation is fenced; current generation is {}",
            item.generation
        )));
    }
    let carry = match lead_access(&item, &who.owner.id, token, &who.agent, &checkpoint.session) {
        LeadAccess::Current => false,
        LeadAccess::Carry => true,
        LeadAccess::Refuse { message } => return Err(HubError::lead_session_mismatch(message)),
    };
    let prior_basis = work_reservation_basis(tx, &item.id)?;
    let held = prior_basis.is_some();
    if !held {
        // Reporting work on Work that holds nothing would flip it to active with nothing held.
        work_transition::needs_resume(checkpoint.kind)?;
    }
    let expected = checkpoint.expected_updated_seq.ok_or_else(|| {
        HubError::Input(
            crate::hub::error_envelope::InputProblem::new(
                "expected_updated_seq",
                crate::hub::error_envelope::FieldProblem::Missing,
                "Send the Work's current updated_seq as expected_updated_seq for a new checkpoint.",
            )
            .into_iter()
            .collect(),
        )
    })?;
    if expected != item.updated_seq {
        // See SQLite parity: receipt absence is definitive only when
        // neither removed events nor a retained baseline can hide it.
        let event_floor: i64 = tx
            .query_one(
                "SELECT COALESCE(MAX(event_floor_seq),0) FROM hub_work_retention
             WHERE provider=$1 AND host=$2 AND repository=$3
               AND repository_id IS NOT DISTINCT FROM $4",
                &[
                    &who.owner.identity.provider,
                    &who.owner.identity.host,
                    &item.repository,
                    &who.repository_id,
                ],
            )?
            .get(0);
        let missing_receipt: bool = tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM hub_work_versions v
             JOIN hub_events e ON e.seq=v.event_seq
             WHERE v.work=$1 AND v.event_seq>$2 AND e.kind='work_checkpoint'
             AND NOT EXISTS(SELECT 1 FROM hub_work_checkpoint_ops o
                 WHERE o.work=v.work AND o.event_seq=v.event_seq))",
                &[&item.id, &expected],
            )?
            .get(0);
        if expected >= event_floor && !missing_receipt {
            return Err(HubError::WorkCheckpointSequenceConflict {
                current_seq: item.updated_seq,
            });
        }
        return Err(HubError::Invalid(format!(
            "checkpoint receipt expired or work changed; current updated_seq is {}",
            item.updated_seq
        )));
    }
    for source in &checkpoint.source_refs {
        if let SourceRef::PriorWorkVersion { work_id, event_seq } = source {
            if work_id != &checkpoint.work_id {
                return Err(HubError::Invalid(
                    "prior work version must reference the checkpoint work".into(),
                ));
            }
            let retained = tx
                .query_opt(
                    "SELECT 1 FROM hub_work_versions
                     WHERE work = $1 AND event_seq = $2 AND event_seq <= $3",
                    &[work_id, event_seq, &item.updated_seq],
                )?
                .is_some();
            if !retained {
                return Err(HubError::Invalid(
                    "prior work version is unavailable".into(),
                ));
            }
        }
    }
    let finished = checkpoint.finished_after(
        &item.finished_paths,
        checkpoint
            .normalized_scope()?
            .as_ref()
            .unwrap_or(&item.scope),
    )?;
    let mut lapsed = Vec::new();
    if let Some(scope) = checkpoint.normalized_scope()? {
        // Work without a reservation claims nothing, so its scope change has nothing to check.
        let mut overlaps = if held {
            lapsed = lapsed_overlapping(tx, &who, &scope, Some(&item.id), now)?;
            work_scope_overlaps(tx, &who, &scope, Some(&item.id), now)?
        } else {
            Vec::new()
        };
        crate::hub::work_overlap::annotate(&mut overlaps, consents);
        overlaps.retain(WorkScopeOverlap::unresolved);
        if !overlaps.is_empty() {
            let request = create_coordination_request(
                tx,
                &who,
                &checkpoint.session,
                CoordinationProposal {
                    work_id: Some(item.id.clone()),
                    source: None,
                    request_key: None,
                    title: item.title.clone(),
                    scope,
                },
                &overlaps,
                now,
            )?;
            return Err(HubError::WorkCoordinationRequired {
                overlaps,
                request: Box::new(request),
            });
        }
    }
    if carry {
        // The sequence check above used the seq from before this bump.
        // A refused checkpoint returns before this point and writes nothing.
        carry_lead_credential(tx, &who, &mut item, now)?;
    }
    // After a carry the lead token is the caller's, so the renewal follows the credential.
    renew_leases(tx, token, &checkpoint.session, now)?;
    let previous_item_bytes = stored_work_item_bytes(tx, &item.id)?;
    let referenced = checkpoint
        .source_refs
        .iter()
        .filter_map(|source| match source {
            SourceRef::Work { work_id } => Some(work_id.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    relation_targets(tx, &who, &referenced)?;
    replace_relations(
        tx,
        &who,
        &item.id,
        &checkpoint.depends_on,
        &checkpoint.related_work,
    )?;
    item.state = checkpoint.state();
    item.claim_status = ClaimStatus::Active;
    item.reported_at = if checkpoint.kind == crate::hub::work::CheckpointKind::Pause
        && checkpoint.summary == AUTO_PAUSE_SUMMARY
    {
        item.reported_at.or(Some(item.last_checkin_at))
    } else {
        None
    };
    item.last_checkin_at = now;
    item.next_action = checkpoint.next_action.clone();
    let previous_scope = item.scope.clone();
    if let Some(scope) = checkpoint.normalized_scope()? {
        item.scope = scope;
    }
    item.finished_paths = finished;
    checkpoint.apply_branches(&mut item);
    if checkpoint.worktree.is_some() {
        item.worktree = checkpoint.worktree.clone();
    }
    let current = Checkpoint {
        kind: checkpoint.kind,
        summary: checkpoint.summary.clone(),
        next_action: checkpoint.next_action.clone(),
        source_refs: checkpoint.source_refs.clone(),
        at: now,
        token: token.to_owned(),
        agent: who.agent.clone(),
        session: checkpoint.session.clone(),
        generation: checkpoint.generation,
    };
    if checkpoint.kind == crate::hub::work::CheckpointKind::Blocker {
        item.blocker = Some(current.clone());
    } else if checkpoint.resolve_blocker {
        item.blocker = None;
    }
    item.current = Some(current);
    let added_legacy: Vec<String> = checkpoint
        .depends_on
        .iter()
        .filter(|id| !item.depends_on.contains(id))
        .cloned()
        .collect();
    item.depends_on = checkpoint.depends_on.clone();
    item.related_work = checkpoint.related_work.clone();
    item.updated_at = now;
    let event = work_event("work_checkpoint", &item)?;
    let seq = append(tx, &event)?;
    item.updated_seq = seq;
    if matches!(
        checkpoint.kind,
        crate::hub::work::CheckpointKind::Progress
            | crate::hub::work::CheckpointKind::Decision
            | crate::hub::work::CheckpointKind::Blocker
    ) {
        work_dependencies::add_legacy(tx, &who, &item, &added_legacy, seq, now)?;
    }
    let snapshot = save_work_version(tx, &item, seq)?;
    if checkpoint.kind == crate::hub::work::CheckpointKind::Decision {
        record_decision(tx, &item, seq)?;
    }
    match checkpoint.kind {
        crate::hub::work::CheckpointKind::Finish => {
            set_work_reservation(tx, &item.id, Some("completed"), None, now)?;
        }
        crate::hub::work::CheckpointKind::Pause | crate::hub::work::CheckpointKind::Handover => {
            if let Some(basis) = work_transition::basis_after_pause(prior_basis) {
                // A pause reports on a live lease; it never revives a lapsed one.
                if lease_lapsed(tx, &item.id, now)? {
                    set_work_basis(tx, &item.id, basis.column())?;
                } else {
                    set_work_reservation(tx, &item.id, None, Some(basis.column()), now)?;
                }
            }
        }
        _ => {}
    }
    let reclaimed = if checkpoint.kind != crate::hub::work::CheckpointKind::Finish {
        lapse_reservations(tx, &who, &lapsed, &item.id, now)?
    } else {
        Vec::new()
    };
    tx.execute(
        "INSERT INTO hub_work_checkpoint_ops
            (work, operation_id, request, event_seq)
         VALUES ($1, $2, $3, $4)",
        &[&item.id, &checkpoint.operation_id, &request, &seq],
    )?;
    let request_bytes = work_payload_row_bytes(request.len())?;
    let delta = work_transition_payload_bytes(&snapshot, &event)?
        .checked_sub(previous_item_bytes)
        .and_then(|bytes| bytes.checked_add(request_bytes))
        .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
    adjust_work_payload_capacity(tx, &who, delta, now)?;
    work_dependencies::changed(tx, &who, &item, now)?;
    if held
        && checkpoint.kind != crate::hub::work::CheckpointKind::Finish
        && item.scope != previous_scope
    {
        trim_session_intents(tx, &item, &previous_scope, now)?;
        // A requester is told which of the files it asked for the narrowing dropped.
        let dropped: Vec<String> = previous_scope
            .iter()
            .filter(|key| !item.scope.contains(key))
            .cloned()
            .collect();
        if !dropped.is_empty() {
            let cause = work_transition::ReleaseCause::narrowing(&who.owner.id, &dropped);
            let noted = note_released_requests(tx, &item, &dropped, &cause, now)?;
            record_work_payload_delta(tx, &who, noted, now)?;
        }
    }
    if checkpoint.kind == crate::hub::work::CheckpointKind::Finish {
        // The same cleanup as a terminal transition. It follows the quota check above and
        // records its own size without one, so a finish is never refused for the cleanup.
        let cause = work_transition::ReleaseCause::finish_checkpoint(&who.owner.id);
        let cleanup = release_work_holds(tx, &item, &cause, held, now)?;
        record_work_payload_delta(tx, &who, cleanup, now)?;
    }
    Ok(WorkCheckpointResult {
        reclaimed,
        item,
        receipt: CheckpointReceipt {
            work_id: checkpoint.work_id.clone(),
            operation_id: checkpoint.operation_id.clone(),
            generation: checkpoint.generation,
            event_seq: seq,
            replayed: false,
        },
    })
}

impl PgStore {
    pub(super) fn work_start_named_with_transport(
        &self,
        token: &str,
        start: &WorkStart,
        named: bool,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkStartResult> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session = session_name(&mut tx, token, Some(start.session.as_str()), now)?;
            session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            let who = work_who(&mut tx, token, now)?;
            lock_work_capacity(&mut tx, &who)?;
            if start.preflight.is_some() {
                pg_try_backfill_catchup_publications(&mut tx, &who, now)?;
            }
            let resolver = match (&start.work_id, &start.source, &start.request_key) {
                (Some(id), None, None) => vec!["work", id],
                (None, Some(source), None) => vec![
                    "forge",
                    &source.provider,
                    &source.host,
                    &source.repository,
                    &source.issue,
                ],
                (None, None, Some(key)) => vec!["native", &who.owner.id, key],
                _ => vec!["invalid"],
            };
            let lock = json_string(&(
                &who.owner.identity.provider,
                &who.owner.identity.host,
                who.repository_id,
                &who.repository,
                resolver,
            ))?;
            tx.execute(
                "SELECT pg_advisory_xact_lock($1, hashtext($2))",
                &[&0x6167_6577_i32, &lock],
            )?;
            let scope = resolved_scope(
                &mut tx,
                &who.owner.identity.host,
                &who.repository,
                who.repository_id,
            )?;
            lock_repository(&mut tx, &scope)?;
            let scope = start.validate(&who)?;
            let preflight = preflight::evaluate(&mut tx, &who, start, &scope, now)?;
            let seen =
                crate::hub::duplicate_starts::seen(&who, start, preflight.subject_match.as_ref());
            if crate::hub::work_preflight::coordinates_active_scope_overlap(start, &preflight) {
                let mut result = start_in(&mut tx, &who, start, named, now)?;
                crate::hub::work_preflight::require_overlap_coordination(&result, &preflight)?;
                pickup_in(&mut tx, &who, start, &result, now)?;
                result.preflight = Some(preflight);
                tx.commit()?;
                return Ok(result);
            }
            if let Err(error) = require_clear_preflight(&who, start, &preflight) {
                if let Some(seen) = &seen {
                    let answer = json!("work_preflight_required");
                    duplicate_start_in(&mut tx, &who, start, seen, answer, now)?;
                    // Commit the observation (and the catch-up backfill above, as
                    // work_preflight does); start_in has not run.
                    tx.commit()?;
                }
                return Err(error);
            }
            let mut result = start_in(&mut tx, &who, start, named, now)?;
            if let Some(seen) = &seen
                && let Some(conflict) = &result.conflict
                && !result.took_over
            {
                duplicate_start_in(&mut tx, &who, start, seen, json!(conflict.kind), now)?;
            }
            pickup_in(&mut tx, &who, start, &result, now)?;
            result.preflight = Some(preflight);
            tx.commit()?;
            Ok(result)
        })
    }

    pub(super) fn work_start_auto_with_transport(
        &self,
        token: &str,
        start: &WorkStart,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkStartResult> {
        if start.work_id.is_some() || start.source.is_some() || start.request_key.is_some() {
            return Err(HubError::Invalid(
                "automatic start does not accept a work resolver".into(),
            ));
        }
        if start.role != WorkRole::Lead || start.takeover_generation.is_some() {
            return Err(HubError::Invalid(
                "automatic start requires a new lead without takeover".into(),
            ));
        }
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session = session_name(&mut tx, token, Some(start.session.as_str()), now)?;
            session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            lock_work_capacity(&mut tx, &who)?;
            if start.preflight.is_some() {
                pg_try_backfill_catchup_publications(&mut tx, &who, now)?;
            }
            let mut planned = start.clone();
            planned.request_key = Some("automatic-session-start".into());
            let planned_scope = planned.validate(&who)?;
            let lock = json_string(&(token, &start.session))?;
            tx.execute(
                "SELECT pg_advisory_xact_lock($1, hashtext($2))",
                &[&0x6167_6577_i32, &lock],
            )?;
            let scope = resolved_scope(
                &mut tx,
                &who.owner.identity.host,
                &who.repository,
                who.repository_id,
            )?;
            lock_repository(&mut tx, &scope)?;
            // A task-only start's identity is its session, so it finds a paused goal too.
            let current = match unfinished_for_session(&mut tx, &who, &start.session, now)? {
                Some(item) => Some(item),
                None => paused_for_session(&mut tx, &who, &start.session, now)?,
            };
            if let Some(item) = current {
                let mut inspected = planned.clone();
                inspected.work_id = Some(item.id.clone());
                inspected.request_key = None;
                let preflight =
                    preflight::evaluate(&mut tx, &who, &inspected, &planned_scope, now)?;
                require_clear_preflight(&who, start, &preflight)?;
                let changed = start
                    .issue_choice
                    .as_ref()
                    .is_some_and(|choice| *choice != item.initial_issue_choice)
                    || item.title != start.title
                    || item.scope != planned_scope
                    || item.branch != start.branch
                    || item.worktree != start.worktree
                    || item.next_action != start.next_action
                    || item.depends_on != start.depends_on
                    || item.related_work != start.related_work;
                let conflict = changed.then_some(WorkStartConflict {
                    kind: WorkConflictKind::SessionGoalChanged,
                    current_generation: item.generation,
                    overlaps: Vec::new(),
                    operational: Vec::new(),
                });
                let result = WorkStartResult {
                    holder_intents: None,
                    reclaimed: Vec::new(),
                    item,
                    created: false,
                    joined: false,
                    took_over: false,
                    conflict,
                    context: None,
                    coordination_request: None,
                    preflight: Some(preflight),
                };
                tx.commit()?;
                return Ok(result);
            }
            let mut created = start.clone();
            created.request_key = Some(new_id("req")?);
            let preflight = preflight::evaluate(&mut tx, &who, &created, &planned_scope, now)?;
            require_clear_preflight(&who, start, &preflight)?;
            let mut result = start_in(&mut tx, &who, &created, true, now)?;
            result.preflight = Some(preflight);
            tx.commit()?;
            Ok(result)
        })
    }

    pub(super) fn work_checkpoint_with_transport(
        &self,
        token: &str,
        checkpoint: &WorkCheckpoint,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkCheckpointResult> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session =
                session_name(&mut tx, token, Some(checkpoint.session.as_str()), now)?;
            session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            match work_checkpoint_in(&mut tx, token, checkpoint, now) {
                Ok(result) => {
                    tx.commit()?;
                    Ok(result)
                }
                // The coordination request the refusal carries is kept.
                Err(error @ HubError::WorkCoordinationRequired { .. }) => {
                    tx.commit()?;
                    Err(error)
                }
                Err(error) => Err(error),
            }
        })
    }

    pub(super) fn work_transition_with_guard(
        &self,
        actor: &WorkTransitionActor<'_>,
        request: &WorkTransitionRequest,
        guard: Option<(&str, Option<&str>, Option<&str>)>,
        now: i64,
    ) -> Result<WorkTransitionResult> {
        request.validate()?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            if let Some((token, session, incarnation)) = guard {
                let native_session = session_name(&mut tx, token, session, now)?;
                session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            }
            let result = work_transition_in(&mut tx, actor, request, now)?;
            tx.commit()?;
            Ok(result)
        })
    }

    pub(super) fn work_reconciliation_apply(
        &self,
        token: &str,
        update: &declarations::ReconciliationApply,
        now: i64,
    ) -> Result<declarations::ReconciliationResult> {
        update.validate()?;
        self.run(false, |client| {
            let mut tx = client.build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead).start()?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            lock_work_capacity(&mut tx, &who)?;
            let request = json_string(&json!({"operation": "work_reconciliation", "update": update}))?;
            let mut item = scoped_work(&mut tx, &who, &update.work_id, now, true)?
                .ok_or_else(|| HubError::Invalid("unknown work item".into()))?;
            let sql = "SELECT o.request,v.snapshot,o.event_seq FROM hub_work_checkpoint_ops o
                JOIN hub_work_versions v ON v.work=o.work AND v.event_seq=o.event_seq
                WHERE o.work=$1 AND o.operation_id=$2";
            if let Some(row) = tx.query_opt(sql, &[&item.id, &update.operation_id])? {
                let previous: String = row.get(0);
                let snapshot: String = row.get(1);
                let seq: i64 = row.get(2);
                if previous != request {
                    return Err(HubError::Invalid("operation_id was already used for another request".into()));
                }
                let committed: WorkItem = json_value(&snapshot)?;
                update.authorize(&who, &committed)?;
                let view = reconciliation_read(&mut tx, &who, &item, now)?;
                tx.commit()?;
                return Ok(declarations::ReconciliationResult {
                    view,
                    receipt: CheckpointReceipt {
                        work_id: item.id,
                        operation_id: update.operation_id.clone(),
                        generation: committed.generation,
                        event_seq: seq,
                        replayed: true,
                    },
                });
            }
            update.authorize(&who, &item)?;
            let declared = declaration_view(&mut tx, &item)?;
            if item.updated_seq != update.expected_updated_seq || declared.declaration_seq != update.declaration_seq {
                return Err(HubError::Invalid("Work or declarations changed; reread before reconciliation".into()));
            }
            let evidence = reconciliation_evidence(&mut tx, &who, &declared, now)?;
            let basis: Option<String> = tx.query_one(
                "SELECT reservation_basis FROM hub_work_items WHERE id=$1", &[&item.id],
            )?.get(0);
            let old: Option<String> = tx.query_opt(
                "SELECT snapshot FROM hub_work_reconciliation_state WHERE work=$1", &[&item.id],
            )?.map(|row| row.get(0));
            let prior_bytes = stored_work_item_bytes(&mut tx, &item.id)?;
            let mut evaluated = declarations::evaluate(&item, &declared, evidence, basis.as_deref());
            let mut event = Event::new("work_pr_link", &item.id, json!({
                "operation": "reconciliation_applied",
                "generation": item.generation,
                "owner": item.owner,
                "repository": item.repository,
                "evidence_digest": evaluated.evidence_digest,
                "reassessments": evaluated.reassessments,
                "conditions": evaluated.conditions,
                "reservation_disposition": evaluated.reservation_disposition,
            }))?;
            event.at = now;
            let seq = append(&mut tx, &event)?;
            item.updated_seq = seq;
            item.updated_at = now;
            evaluated.work_seq = seq;
            let snapshot = json_string(&evaluated)?;
            if snapshot.len() > 131072 {
                return Err(HubError::Invalid("reconciliation evidence exceeds bounded snapshot capacity".into()));
            }
            let work_snapshot = save_work_version(&mut tx, &item, seq)?;
            tx.execute(
                "INSERT INTO hub_work_reconciliation_state(work,snapshot) VALUES ($1,$2)
                 ON CONFLICT(work) DO UPDATE SET snapshot=excluded.snapshot", &[&item.id, &snapshot],
            )?;
            tx.execute(
                "INSERT INTO hub_work_checkpoint_ops(work,operation_id,request,event_seq) VALUES ($1,$2,$3,$4)",
                &[&item.id, &update.operation_id, &request, &seq],
            )?;
            let old_bytes = old.as_ref().map_or(Ok(0), |value| work_payload_row_bytes(value.len()))?;
            let delta = work_transition_payload_bytes(&work_snapshot, &event)?
                .checked_sub(prior_bytes)
                .and_then(|value| value.checked_add(work_payload_row_bytes(request.len()).ok()?))
                .and_then(|value| value.checked_add(work_payload_row_bytes(snapshot.len()).ok()?))
                .and_then(|value| value.checked_sub(old_bytes))
                .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
            adjust_work_payload_capacity(&mut tx, &who, delta, now)?;
            work_dependencies::changed(&mut tx, &who, &item, now)?;
            let view = reconciliation_read(&mut tx, &who, &item, now)?;
            tx.commit()?;
            Ok(declarations::ReconciliationResult {
                view,
                receipt: CheckpointReceipt {
                    work_id: item.id,
                    operation_id: update.operation_id.clone(),
                    generation: update.generation,
                    event_seq: seq,
                    replayed: false,
                },
            })
        })
    }

    pub(super) fn work_declarations_set_with_transport(
        &self,
        token: &str,
        update: &WorkDeclarationsUpdate,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<WorkDeclarationsResult> {
        update.validate()?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let native_session = session_name(&mut tx, token, Some(update.session.as_str()), now)?;
            session_lifecycle::check(&mut tx, token, &native_session, incarnation, now)?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            lock_work_capacity(&mut tx, &who)?;
            let repository_id = work_links::trusted_repository_id(&who)?;
            let normalized = update
                .declarations
                .normalized(repository_id, &update.work_id)?;
            let mut canonical = update.clone();
            canonical.declarations = normalized;
            let request = json_string(&json!({
                "operation": "work_declarations", "update": canonical
            }))?;
            let mut item = scoped_work(&mut tx, &who, &update.work_id, now, true)?
                .ok_or_else(|| HubError::Invalid("unknown work item".into()))?;
            if let Some(row) = tx.query_opt(
                "SELECT o.request,v.snapshot,o.event_seq FROM hub_work_checkpoint_ops o
                 JOIN hub_work_versions v ON v.work=o.work AND v.event_seq=o.event_seq
                 WHERE o.work=$1 AND o.operation_id=$2",
                &[&item.id, &update.operation_id],
            )? {
                let previous: String = row.get(0);
                let snapshot: String = row.get(1);
                let seq: i64 = row.get(2);
                if previous != request {
                    return Err(HubError::Invalid(
                        "operation_id was already used for another request".into(),
                    ));
                }
                let committed: WorkItem = json_value(&snapshot)?;
                update.authorize(&who, &committed)?;
                let view = declaration_view(&mut tx, &item)?;
                tx.commit()?;
                return Ok(WorkDeclarationsResult {
                    view,
                    receipt: CheckpointReceipt {
                        work_id: item.id,
                        operation_id: update.operation_id.clone(),
                        generation: committed.generation,
                        event_seq: seq,
                        replayed: true,
                    },
                });
            }
            update.authorize(&who, &item)?;
            update.check_current(&item)?;
            relation_targets(&mut tx, &who, &canonical.declarations.targets())?;
            let previous = tx.query_one(
                "SELECT snapshot,event_seq FROM hub_work_declarations WHERE work=$1",
                &[&item.id],
            )?;
            let old: String = previous.get(0);
            let declaration_seq: i64 = previous.get(1);
            let old_declarations: WorkDeclarations = json_value(&old)?;
            if declaration_seq > 0 && old_declarations == canonical.declarations {
                return Err(HubError::Invalid("declarations are unchanged".into()));
            }
            let previous_item_bytes = stored_work_item_bytes(&mut tx, &item.id)?;
            item.updated_at = now;
            let mut event = Event::new(
                "work_pr_link",
                &item.id,
                json!({
                    "operation": "declarations_set", "generation": item.generation,
                    "owner": item.owner, "repository": item.repository,
                    "repository_id": repository_id, "declarations": canonical.declarations,
                    "author": who.owner.id, "agent": who.agent, "session": update.session
                }),
            )?;
            event.at = now;
            let seq = append(&mut tx, &event)?;
            item.updated_seq = seq;
            let snapshot = save_work_version(&mut tx, &item, seq)?;
            let declared = json_string(&canonical.declarations)?;
            tx.execute(
                "UPDATE hub_work_declarations SET snapshot=$2,event_seq=$3 WHERE work=$1",
                &[&item.id, &declared, &seq],
            )?;
            tx.execute(
                "INSERT INTO hub_work_checkpoint_ops (work,operation_id,request,event_seq)
                 VALUES ($1,$2,$3,$4)",
                &[&item.id, &update.operation_id, &request, &seq],
            )?;
            let delta = work_transition_payload_bytes(&snapshot, &event)?
                .checked_sub(previous_item_bytes)
                .and_then(|v| v.checked_add(work_payload_row_bytes(request.len()).ok()?))
                .and_then(|v| v.checked_add(work_payload_row_bytes(declared.len()).ok()?))
                .and_then(|v| v.checked_sub(work_payload_row_bytes(old.len()).ok()?))
                .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
            adjust_work_payload_capacity(&mut tx, &who, delta, now)?;
            work_dependencies::changed(&mut tx, &who, &item, now)?;
            let view = declaration_view(&mut tx, &item)?;
            tx.commit()?;
            Ok(WorkDeclarationsResult {
                view,
                receipt: CheckpointReceipt {
                    work_id: item.id,
                    operation_id: update.operation_id.clone(),
                    generation: update.generation,
                    event_seq: seq,
                    replayed: false,
                },
            })
        })
    }

    pub(super) fn work_issue_link_set(
        &self,
        token: &str,
        update: &crate::hub::work_issues::WorkIssueLinkUpdate,
        now: i64,
    ) -> Result<WorkCheckpointResult> {
        update.validate()?;
        let request = json_string(&json!({"operation": "work_issue_link", "update": update}))?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only { return Err(HubError::Unauthorized); }
            lock_work_capacity(&mut tx, &who)?;
            let mut item = scoped_work(&mut tx, &who, &update.work_id, now, true)?
                .ok_or_else(|| HubError::Invalid("unknown work item".into()))?;
            if let Some(row) = tx.query_opt(
                "SELECT o.request,v.snapshot,o.event_seq FROM hub_work_checkpoint_ops o
                 JOIN hub_work_versions v ON v.work=o.work AND v.event_seq=o.event_seq
                 WHERE o.work=$1 AND o.operation_id=$2", &[&item.id, &update.operation_id],
            )? {
                let previous: String = row.get(0);
                let committed_snapshot: String = row.get(1);
                let event_seq: i64 = row.get(2);
                if previous != request { return Err(HubError::Invalid("operation_id was already used for another request".into())); }
                let committed: WorkItem = json_value(&committed_snapshot)?;
                update.authorize(&who, &committed)?;
                tx.commit()?;
                return Ok(WorkCheckpointResult {
                    item,
                    receipt: CheckpointReceipt { work_id: update.work_id.clone(), operation_id: update.operation_id.clone(), generation: committed.generation, event_seq, replayed: true },
                    reclaimed: Vec::new(),
                });
            }
            update.authorize(&who, &item)?;
            if item.updated_seq != update.expected_updated_seq { return Err(HubError::Invalid("issue link receipt expired or Work changed".into())); }
            if item.issue_link == update.link { return Err(HubError::Invalid("issue relationship is unchanged".into())); }
            let previous_item_bytes = stored_work_item_bytes(&mut tx, &item.id)?;
            item.issue_link = update.link.clone();
            item.updated_at = now;
            let mut event = Event::new("work_issue_link", &item.id, json!({
                "operation": if update.link.is_some() { "issue_link_set" } else { "issue_link_remove" },
                "generation": item.generation, "owner": item.owner, "repository": item.repository,
                "repository_id": who.repository_id, "issue_link": update.link,
                "author": who.owner.id, "token": who.token, "agent": who.agent, "session": update.session,
                "provenance": "caller_asserted"
            }))?;
            event.at = now;
            let seq = append(&mut tx, &event)?;
            item.updated_seq = seq;
            let snapshot = save_work_version(&mut tx, &item, seq)?;
            tx.execute("INSERT INTO hub_work_checkpoint_ops (work,operation_id,request,event_seq) VALUES ($1,$2,$3,$4)", &[&item.id, &update.operation_id, &request, &seq])?;
            let delta = work_transition_payload_bytes(&snapshot, &event)?
                .checked_sub(previous_item_bytes)
                .and_then(|v| v.checked_add(work_payload_row_bytes(request.len()).ok()?))
                .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
            adjust_work_payload_capacity(&mut tx, &who, delta, now)?;
            work_dependencies::changed(&mut tx, &who, &item, now)?;
            tx.commit()?;
            Ok(WorkCheckpointResult {
                item,
                receipt: CheckpointReceipt { work_id: update.work_id.clone(), operation_id: update.operation_id.clone(), generation: update.generation, event_seq: seq, replayed: false },
                reclaimed: Vec::new(),
            })
        })
    }

    pub(super) fn work_pr_link_set(
        &self,
        token: &str,
        update: &WorkPrLinkUpdate,
        now: i64,
    ) -> Result<WorkPrLinkResult> {
        update.validate()?;
        let request = json_string(&json!({"operation": "work_pr_link", "update": update}))?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            lock_work_capacity(&mut tx, &who)?;
            let mut item = scoped_work(&mut tx, &who, &update.work_id, now, true)?
                .ok_or_else(|| HubError::Invalid("unknown work item".into()))?;
            let old_link: Option<String> = tx
                .query_opt(
                    "SELECT snapshot FROM hub_work_pr_links WHERE work=$1",
                    &[&item.id],
                )?
                .map(|row| row.get(0));
            if let Some(row) = tx.query_opt(
                "SELECT o.request,v.snapshot,o.event_seq FROM hub_work_checkpoint_ops o
                 JOIN hub_work_versions v ON v.work=o.work AND v.event_seq=o.event_seq
                 WHERE o.work=$1 AND o.operation_id=$2",
                &[&item.id, &update.operation_id],
            )? {
                let previous: String = row.get(0);
                let committed_snapshot: String = row.get(1);
                let event_seq: i64 = row.get(2);
                if previous != request {
                    return Err(HubError::Invalid(
                        "operation_id was already used for another request".into(),
                    ));
                }
                // An exact retry belongs to the committing lead, even after a takeover.
                let committed: WorkItem = json_value(&committed_snapshot)?;
                let repository_id = update.authorize(&who, &committed)?;
                let link = old_link
                    .as_deref()
                    .map(json_value::<WorkPrLink>)
                    .transpose()?;
                let view =
                    work_links::view(&item, repository_id, link, &WorkPrLinkQuery::default());
                tx.commit()?;
                return Ok(WorkPrLinkResult {
                    view,
                    receipt: CheckpointReceipt {
                        work_id: item.id,
                        operation_id: update.operation_id.clone(),
                        generation: committed.generation,
                        event_seq,
                        replayed: true,
                    },
                });
            }
            let repository_id = update.authorize(&who, &item)?;
            if item.updated_seq != update.expected_updated_seq {
                return Err(HubError::Invalid(
                    "PR link receipt expired or Work changed".into(),
                ));
            }
            let previous_link = old_link
                .as_deref()
                .map(json_value::<WorkPrLink>)
                .transpose()?;
            if previous_link.as_ref().map(|link| &link.target) == update.link.as_ref() {
                return Err(HubError::Invalid("PR relationship is unchanged".into()));
            }
            let previous_item_bytes = stored_work_item_bytes(&mut tx, &item.id)?;
            item.updated_at = now;
            let event = work_links::mutation_event(&item, &who, update, now)?;
            let seq = append(&mut tx, &event)?;
            item.updated_seq = seq;
            let snapshot = save_work_version(&mut tx, &item, seq)?;
            let link = work_links::asserted_link(&who, update, seq, now);
            let new_link = link.as_ref().map(json_string).transpose()?;
            if let (Some(snapshot), Some(link)) = (&new_link, &link) {
                tx.execute(
                    "INSERT INTO hub_work_pr_links (work,snapshot,number,head_sha)
                            VALUES ($1,$2,$3,$4)
                            ON CONFLICT(work) DO UPDATE SET snapshot=excluded.snapshot,
                            number=excluded.number,head_sha=excluded.head_sha",
                    &[
                        &item.id,
                        snapshot,
                        &link.target.number,
                        &link.target.head_sha,
                    ],
                )?;
            } else {
                tx.execute("DELETE FROM hub_work_pr_links WHERE work=$1", &[&item.id])?;
            }
            tx.execute(
                "INSERT INTO hub_work_checkpoint_ops (work,operation_id,request,event_seq)
                        VALUES ($1,$2,$3,$4)",
                &[&item.id, &update.operation_id, &request, &seq],
            )?;
            let old_bytes = old_link
                .as_ref()
                .map(|s| work_payload_row_bytes(s.len()))
                .transpose()?
                .unwrap_or(0);
            let new_bytes = new_link
                .as_ref()
                .map(|s| work_payload_row_bytes(s.len()))
                .transpose()?
                .unwrap_or(0);
            let delta = work_transition_payload_bytes(&snapshot, &event)?
                .checked_sub(previous_item_bytes)
                .and_then(|v| v.checked_add(work_payload_row_bytes(request.len()).ok()?))
                .and_then(|v| v.checked_add(new_bytes))
                .and_then(|v| v.checked_sub(old_bytes))
                .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
            adjust_work_payload_capacity(&mut tx, &who, delta, now)?;
            work_dependencies::changed(&mut tx, &who, &item, now)?;
            let view = work_links::view(&item, repository_id, link, &WorkPrLinkQuery::default());
            tx.commit()?;
            Ok(WorkPrLinkResult {
                view,
                receipt: CheckpointReceipt {
                    work_id: item.id,
                    operation_id: update.operation_id.clone(),
                    generation: update.generation,
                    event_seq: seq,
                    replayed: false,
                },
            })
        })
    }

    pub(super) fn work_repair_repository(
        &self,
        repair: &crate::hub::work::WorkRepositoryRename,
        now: i64,
    ) -> Result<crate::hub::work::WorkRepositoryRenameResult> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let result = repository_rename::repair(&mut tx, repair, now)?;
            if repair.apply {
                tx.commit()?;
            }
            Ok(result)
        })
    }
}
