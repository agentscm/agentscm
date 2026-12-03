use super::*;

pub(super) fn work_event(kind: &'static str, item: &WorkItem) -> Result<Event> {
    let mut event = Event::new(
        kind,
        &item.id,
        json!({"generation": item.generation, "owner": item.owner,
            "repository": item.repository, "state": state_name(item.state)}),
    )?;
    if kind == "work_started" {
        let mut data: serde_json::Value = json_value(&event.data)?;
        data["initial_issue_choice"] = json!(&item.initial_issue_choice);
        data["issue_choice_provenance"] = json!("caller_asserted");
        event.data = json_string(&data)?;
    }
    event.at = item.updated_at;
    Ok(event)
}

/// Keeps `item`'s current decision checkpoint for `why` and search, and at most the newest
/// [`why::MAX_WORK_DECISIONS`] of its Work.
pub(super) fn record_decision(tx: &Transaction<'_>, item: &WorkItem, seq: i64) -> Result<()> {
    let Some(decision) = &item.current else {
        return Ok(());
    };
    tx.execute(
        "INSERT INTO hub_work_decisions (work, event_seq, summary, checkpoint)
         VALUES (?1, ?2, ?3, ?4)",
        params![item.id, seq, decision.summary, json_string(decision)?],
    )?;
    tx.execute(
        "DELETE FROM hub_work_decisions WHERE work = ?1 AND event_seq <= (
             SELECT event_seq FROM hub_work_decisions WHERE work = ?1
             ORDER BY event_seq DESC LIMIT 1 OFFSET ?2)",
        params![item.id, why::MAX_WORK_DECISIONS],
    )?;
    Ok(())
}

/// Returns the stored snapshot so callers can size it without serializing the item again.
pub(super) fn save_work_version(tx: &Transaction<'_>, item: &WorkItem, seq: i64) -> Result<String> {
    let snapshot = json_string(item)?;
    tx.execute(
        "UPDATE hub_work_items SET lead_token = ?2, lead_agent = ?3, lead_session = ?4,
             generation = ?5, state = ?6, next_action = ?7, current_checkpoint = ?8,
             snapshot = ?9, updated_at = ?10, updated_seq = ?11, scope = ?12,
             branch = ?13, worktree = ?14, checkout_id = ?15 WHERE id = ?1",
        params![
            item.id,
            item.lead_token,
            item.lead_agent,
            item.lead_session,
            item.generation,
            state_name(item.state),
            item.next_action,
            item.current.as_ref().map(json_string).transpose()?,
            &snapshot,
            item.updated_at,
            seq,
            json_string(&item.scope)?,
            item.branch,
            item.worktree,
            item.checkout_id
        ],
    )?;
    tx.execute(
        "INSERT INTO hub_work_versions (work, event_seq, state, snapshot)
         VALUES (?1, ?2, ?3, ?4)",
        params![item.id, seq, state_name(item.state), snapshot],
    )?;
    Ok(snapshot)
}

pub(super) fn work_payload_bytes(
    tx: &Transaction<'_>,
    provider: &str,
    host: &str,
    repository: &str,
    repository_id: Option<i64>,
) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT COALESCE(SUM(bytes), 0) FROM (
             SELECT length(CAST(snapshot AS BLOB)) + 256 AS bytes FROM hub_work_items
              WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
             UNION ALL
             SELECT length(CAST(v.snapshot AS BLOB)) + 256 FROM hub_work_versions v
              JOIN hub_work_items w ON w.id = v.work
              WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                AND w.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(n.snapshot AS BLOB)) + 256 FROM hub_work_dependency_notices n JOIN hub_work_items w ON w.id=n.work
              WHERE w.provider=?1 AND w.host=?2 AND w.repository=?3 AND w.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(d.snapshot AS BLOB)) + 256 FROM hub_work_declarations d
              JOIN hub_work_items w ON w.id = d.work
              WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                AND w.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(d.snapshot AS BLOB)) + 256 FROM hub_work_reconciliation_state d
              JOIN hub_work_items w ON w.id = d.work
              WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                AND w.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(l.snapshot AS BLOB)) + 256 FROM hub_work_pr_links l
              JOIN hub_work_items w ON w.id = l.work
              WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                AND w.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(o.request AS BLOB)) + 256 FROM hub_work_checkpoint_ops o
              JOIN hub_work_items w ON w.id = o.work
              WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                AND w.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(u.request AS BLOB)) + 256 FROM hub_work_model_usage u
              JOIN hub_work_items w ON w.id = u.work
              WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                AND w.repository_id IS ?4
             UNION ALL
             SELECT CASE WHEN acknowledged = 0 THEN 4194304
                         ELSE length(CAST(page AS BLOB)) + 256 END
               FROM hub_work_deliveries
              WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
             UNION ALL
             SELECT length(CAST(e.data AS BLOB)) + length(CAST(e.kind AS BLOB))
                    + length(CAST(e.subject AS BLOB)) + 256
               FROM hub_events e JOIN hub_work_items w ON w.id = e.subject
              WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                AND w.repository_id IS ?4
                AND e.kind IN ('work_started', 'work_joined', 'work_takeover', 'work_checkpoint', 'work_pr_link', 'work_issue_link', 'work_transition', 'work_lead_credential', 'reservation_lapsed')
             UNION ALL
             SELECT length(CAST(r.proposed_scope AS BLOB))
                    + length(CAST(r.proposed_title AS BLOB)) + 256
               FROM hub_coordination_requests r
              WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3
                AND r.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(t.reasons AS BLOB)) + 256
               FROM hub_coordination_targets t
               JOIN hub_coordination_requests r ON r.id = t.request
              WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3
                AND r.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(COALESCE(s.note, '') AS BLOB)) + 256
               FROM hub_coordination_responses s
               JOIN hub_coordination_requests r ON r.id = s.request
              WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3
                AND r.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(c.payload AS BLOB)) + length(CAST(c.snapshot AS BLOB)) + 512
               FROM hub_work_overlap_consents c JOIN hub_coordination_requests r ON r.id=c.request
              WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3 AND r.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(o.payload AS BLOB)) + 256
               FROM hub_coordination_operations o
               JOIN hub_coordination_requests r ON r.id = o.request
              WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3
                AND r.repository_id IS ?4
             UNION ALL
             SELECT 256 FROM hub_coordination_acknowledgements a
               JOIN hub_coordination_requests r ON r.id = a.request
              WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3
                AND r.repository_id IS ?4
             UNION ALL
             SELECT 256 FROM hub_coordination_versions v
               JOIN hub_coordination_requests r ON r.id = v.request
              WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3
                AND r.repository_id IS ?4
             UNION ALL
             SELECT length(CAST(e.data AS BLOB)) + length(CAST(e.kind AS BLOB))
                    + length(CAST(e.subject AS BLOB)) + 256
               FROM hub_events e JOIN hub_coordination_requests r ON r.id = e.subject
              WHERE r.provider = ?1 AND r.host = ?2 AND r.repository = ?3
                AND r.repository_id IS ?4
         )",
        params![provider, host, repository, repository_id],
        |row| row.get(0),
    )?)
}

pub(super) fn work_event_payload_bytes(event: &Event) -> Result<i64> {
    work_payload_row_bytes(
        event
            .data
            .len()
            .saturating_add(event.kind.len())
            .saturating_add(event.subject.len()),
    )
}

pub(super) fn work_event_high_water(
    tx: &Transaction<'_>,
    who: &WorkWho,
    minimum: i64,
) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT MAX(value) FROM (
             SELECT COALESCE(MAX(seq),0) AS value FROM hub_events
             UNION ALL SELECT ?5
             UNION ALL SELECT event_floor_seq FROM hub_work_retention
               WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4
             UNION ALL SELECT snapshot_floor_seq FROM hub_work_retention
               WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4
             UNION ALL SELECT event_floor_seq FROM hub_coordination_retention
               WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4)",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id,
            minimum
        ],
        |row| row.get(0),
    )?)
}

pub(super) fn work_transition_payload_bytes(snapshot: &str, event: &Event) -> Result<i64> {
    let snapshot = work_payload_row_bytes(snapshot.len())?;
    let event = work_event_payload_bytes(event)?;
    snapshot
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(event))
        .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))
}

pub(super) fn stored_work_item_bytes(tx: &Transaction<'_>, id: &str) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT length(CAST(snapshot AS BLOB)) + 256 FROM hub_work_items WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?)
}

/// Same owner, same session, new token or agent label. Generation, session, role,
/// last check-in and claim status stay. Coordination requests stay with this lead.
pub(super) fn carry_lead_credential(
    tx: &Transaction<'_>,
    who: &WorkWho,
    item: &mut WorkItem,
    now: i64,
) -> Result<()> {
    let previous_item_bytes = stored_work_item_bytes(tx, &item.id)?;
    let carried = apply_carry(
        item,
        &who.token,
        &who.agent,
        &who.owner.id,
        &who.owner.login,
    );
    let session = item.lead_session.clone();
    if carried.previous_token != who.token {
        tx.execute(
            "DELETE FROM hub_work_participants
             WHERE work = ?1 AND token = ?2 AND session = ?3",
            params![item.id, who.token, session],
        )?;
        tx.execute(
            "UPDATE hub_coordination_acknowledgements SET token = ?1, agent = ?2
             WHERE token = ?3 AND session = ?4 AND target_work = ''
               AND request IN (SELECT id FROM hub_coordination_requests
                   WHERE requester_token = ?3 AND requester_session = ?4
                     AND requester_owner = ?5 AND status IN ('pending', 'responded'))",
            params![
                who.token,
                who.agent,
                carried.previous_token,
                session,
                who.owner.id
            ],
        )?;
        tx.execute(
            "UPDATE hub_coordination_requests SET requester_token = ?1, requester_agent = ?2
             WHERE requester_token = ?3 AND requester_session = ?4 AND requester_owner = ?5
               AND status IN ('pending', 'responded')",
            params![
                who.token,
                who.agent,
                carried.previous_token,
                session,
                who.owner.id
            ],
        )?;
        let updated = tx.execute(
            "UPDATE hub_work_participants SET token = ?2, agent = ?3, updated_at = ?4
             WHERE work = ?1 AND token = ?5 AND session = ?6 AND role = 'lead'",
            params![
                item.id,
                who.token,
                who.agent,
                now,
                carried.previous_token,
                session
            ],
        )?;
        if updated == 0 {
            tx.execute(
                "INSERT INTO hub_work_participants
                    (work, token, owner, agent, session, role, generation, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'lead', ?6, ?7, ?7)",
                params![
                    item.id,
                    who.token,
                    who.owner.id,
                    who.agent,
                    session,
                    item.generation,
                    now
                ],
            )?;
        }
    } else {
        let updated = tx.execute(
            "UPDATE hub_work_participants SET agent = ?2, updated_at = ?3
             WHERE work = ?1 AND token = ?4 AND session = ?5 AND role = 'lead'",
            params![item.id, who.agent, now, who.token, session],
        )?;
        if updated == 0 {
            tx.execute(
                "INSERT INTO hub_work_participants
                    (work, token, owner, agent, session, role, generation, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'lead', ?6, ?7, ?7)",
                params![
                    item.id,
                    who.token,
                    who.owner.id,
                    who.agent,
                    session,
                    item.generation,
                    now
                ],
            )?;
        }
    }
    item.updated_at = now;
    let mut event = Event::new(
        KIND,
        &item.id,
        json!({
            "generation": item.generation,
            "owner": item.owner,
            "repository": item.repository,
            "state": state_name(item.state),
            "session": item.lead_session,
            "previous_agent": carried.previous_agent,
            "agent": item.lead_agent,
        }),
    )?;
    event.at = now;
    let seq = append(tx, &event)?;
    item.updated_seq = seq;
    let snapshot = save_work_version(tx, item, seq)?;
    let delta = work_transition_payload_bytes(&snapshot, &event)?
        .checked_sub(previous_item_bytes)
        .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
    adjust_work_payload_capacity(tx, who, delta, now)?;
    work_dependencies::changed(tx, who, item, now)?;
    Ok(())
}

fn carry_identified_leads(
    tx: &Transaction<'_>,
    who: &WorkWho,
    session: &str,
    now: i64,
) -> Result<Vec<String>> {
    let mut statement = tx.prepare(
        "SELECT snapshot FROM hub_work_items
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND owner = ?5 AND lead_session = ?6
           AND state IN ('active', 'blocked', 'paused', 'handover')
           AND (lead_token <> ?7 OR lead_agent <> ?8)
         ORDER BY id",
    )?;
    let snapshots = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                who.owner.id,
                session,
                who.token,
                who.agent
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut notes = Vec::new();
    for snapshot in snapshots {
        let mut item: WorkItem = json_value(&snapshot)?;
        if !matches!(
            lead_access(&item, &who.owner.id, &who.token, &who.agent, session),
            LeadAccess::Carry
        ) {
            continue;
        }
        let note = carry_notice(&item);
        carry_lead_credential(tx, who, &mut item, now)?;
        notes.push(note);
    }
    Ok(notes)
}

pub(super) fn identified_lead_notes(
    tx: &Transaction<'_>,
    token: &str,
    call: &Checked,
    named: bool,
    session: &str,
    now: i64,
) -> Result<Vec<String>> {
    if !named && !call.via.starts_with("hook:") {
        return Ok(Vec::new());
    }
    let who = match work_who(tx, token, now) {
        Ok(who) if !who.read_only => who,
        Ok(_) => return Ok(Vec::new()),
        Err(HubError::Unauthorized) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    carry_identified_leads(tx, &who, session, now)
}

pub(super) fn adjust_work_payload_capacity(
    tx: &Transaction<'_>,
    who: &WorkWho,
    delta: i64,
    now: i64,
) -> Result<()> {
    charge_work_payload(tx, who, delta, now, true)
}

/// Cleanup such as a release records its size even at quota, so the accounting stays exact.
pub(super) fn record_work_payload_delta(
    tx: &Transaction<'_>,
    who: &WorkWho,
    delta: i64,
    now: i64,
) -> Result<()> {
    charge_work_payload(tx, who, delta, now, false)
}

pub(super) fn charge_work_payload(
    tx: &Transaction<'_>,
    who: &WorkWho,
    delta: i64,
    now: i64,
    enforce: bool,
) -> Result<()> {
    let used: Option<i64> = tx
        .query_row(
            "SELECT charged_bytes FROM hub_work_usage
             WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4",
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id
            ],
            |row| row.get(0),
        )
        .optional()?;
    let used = used.unwrap_or(0);
    if enforce {
        check_work_payload_capacity(used, delta, WORK_PAYLOAD_CAPACITY_BYTES)
            .map_err(|_| who.capacity(CapacityLimit::WorkStorage))?;
    }
    let charged = used
        .checked_add(delta)
        .filter(|charged| *charged >= 0)
        .ok_or_else(|| HubError::Unavailable("work payload accounting is inconsistent".into()))?;
    let changed = tx.execute(
        "UPDATE hub_work_usage SET charged_bytes = ?5, updated_at = ?6
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id,
            charged,
            now
        ],
    )?;
    if changed == 0 {
        tx.execute(
            "INSERT INTO hub_work_usage
                (provider, host, repository, repository_id, charged_bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                charged,
                now
            ],
        )?;
    }
    Ok(())
}

pub(super) fn work_retention_floors(tx: &Transaction<'_>, who: &WorkWho) -> Result<(i64, i64)> {
    Ok(tx
        .query_row(
            "SELECT event_floor_seq, snapshot_floor_seq FROM hub_work_retention
             WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4",
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or((0, 0)))
}

impl SqliteStore {
    pub(super) fn work_compact(
        &self,
        scope: &WorkRepositoryScope,
        before: i64,
        apply: bool,
        now: i64,
    ) -> Result<WorkCompaction> {
        scope.validate()?;
        if before < 0 || before > now.saturating_sub(86_400) {
            return Err(HubError::Invalid(
                "work compaction cutoff must be at least 24 hours old".into(),
            ));
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let catchup_repository = repository_namespace(&scope.repository, scope.repository_id);
        let (current_merge_floor, merge_highwater): (i64, i64) = tx
            .query_row(
                "SELECT merge_floor_seq,next_merge_seq-1 FROM hub_catchup_repositories
             WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=ifnull(?4,-1)",
                params![
                    scope.provider,
                    scope.host,
                    catchup_repository,
                    scope.repository_id
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        let first_retained: i64 = tx.query_row(
            "SELECT COALESCE(MIN(seq),?5+1) FROM hub_catchup_merges
             WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=ifnull(?4,-1)
               AND observed_at>=?6",
            params![
                scope.provider,
                scope.host,
                catchup_repository,
                scope.repository_id,
                merge_highwater,
                before
            ],
            |row| row.get(0),
        )?;
        let merge_retention_floor = (first_retained - 1)
            .max(current_merge_floor)
            .min(merge_highwater);
        let merge_observations: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_catchup_merges WHERE provider=?1 AND host=?2
             AND repository=?3 AND repository_key=ifnull(?4,-1) AND seq>?5 AND seq<=?6",
            params![
                scope.provider,
                scope.host,
                catchup_repository,
                scope.repository_id,
                current_merge_floor,
                merge_retention_floor
            ],
            |row| row.get(0),
        )?;
        let operations: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_work_checkpoint_ops o
             JOIN hub_work_items w ON w.id = o.work
             JOIN hub_events e ON e.seq = o.event_seq
             WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
               AND w.repository_id IS ?4 AND e.at < ?5",
            params![
                scope.provider,
                scope.host,
                scope.repository,
                scope.repository_id,
                before
            ],
            |row| row.get(0),
        )?;
        let versions: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_work_versions v
             JOIN hub_work_items w ON w.id = v.work
             JOIN hub_events e ON e.seq = v.event_seq
             WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
               AND w.repository_id IS ?4 AND e.at < ?5
               AND v.event_seq <> (SELECT MAX(v2.event_seq) FROM hub_work_versions v2
                   JOIN hub_events e2 ON e2.seq = v2.event_seq
                   WHERE v2.work = v.work AND e2.at < ?5)",
            params![
                scope.provider,
                scope.host,
                scope.repository,
                scope.repository_id,
                before
            ],
            |row| row.get(0),
        )?;
        let candidate_snapshot_floor: Option<i64> = tx.query_row(
            "SELECT MAX(baseline) FROM (
                 SELECT v.work, MAX(v.event_seq) AS baseline, COUNT(*) AS versions
                 FROM hub_work_versions v JOIN hub_work_items w ON w.id = v.work
                 JOIN hub_events e ON e.seq = v.event_seq
                 WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                   AND w.repository_id IS ?4 AND e.at < ?5
                 GROUP BY v.work HAVING COUNT(*) > 1
             )",
            params![
                scope.provider,
                scope.host,
                scope.repository,
                scope.repository_id,
                before
            ],
            |row| row.get(0),
        )?;
        let (current_event_floor, current_snapshot_floor): (i64, i64) = tx
            .query_row(
                "SELECT event_floor_seq, snapshot_floor_seq FROM hub_work_retention
                 WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        let retention_floor = candidate_snapshot_floor.map_or(current_snapshot_floor, |floor| {
            floor.max(current_snapshot_floor)
        });
        let current_coordination_floor: i64 = tx
            .query_row(
                "SELECT event_floor_seq FROM hub_coordination_retention
                 WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id
                ],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let compacted_coordination = {
            let mut statement = tx.prepare(
                "SELECT r.id, (
                     SELECT MAX(e.seq) FROM hub_events e WHERE e.subject=r.id AND e.kind IN (
                       'coordination_requested','coordination_bound','coordination_retargeted',
                       'coordination_acknowledged','coordination_responded',
                       'coordination_resolved','coordination_withdrawn','coordination_target_released'))
                 FROM hub_coordination_requests r
                 WHERE r.provider=?1 AND r.host=?2 AND r.repository=?3 AND r.repository_id IS ?4
                   AND NOT EXISTS (SELECT 1 FROM hub_work_overlap_consents c
                       JOIN hub_work_items t ON t.id=c.target_work
                       JOIN hub_work_items a ON a.id=c.accepted_work
                       WHERE c.request=r.id AND r.status='resolved'
                         AND t.reservation_basis IS NOT NULL AND a.reservation_basis IS NOT NULL
                         AND t.reservation_expires_at>?6 AND a.reservation_expires_at>?6
                         AND t.overlap_epoch=json_extract(c.snapshot,'$.target.epoch') AND a.overlap_epoch=json_extract(c.snapshot,'$.accepted.epoch')
                         AND NOT EXISTS (SELECT 1 FROM hub_coordination_responses q WHERE q.request=r.id
                             AND q.target_work=c.target_work AND q.kind='decline' AND q.event_seq>json_extract(c.snapshot,'$.event_seq')))
                   AND r.status IN ('resolved','withdrawn') AND r.updated_at < ?5
                   AND EXISTS (SELECT 1 FROM hub_events e WHERE e.subject=r.id AND e.kind IN (
                       'coordination_requested','coordination_bound','coordination_retargeted',
                       'coordination_acknowledged','coordination_responded',
                       'coordination_resolved','coordination_withdrawn','coordination_target_released'))
                   AND NOT EXISTS (SELECT 1 FROM hub_events e WHERE e.subject=r.id
                       AND e.kind IN ('coordination_requested','coordination_bound',
                         'coordination_retargeted','coordination_acknowledged',
                         'coordination_responded','coordination_resolved',
                         'coordination_withdrawn','coordination_target_released') AND e.at >= ?5)",
            )?;
            statement
                .query_map(
                    params![
                        scope.provider,
                        scope.host,
                        scope.repository,
                        scope.repository_id,
                        before,
                        now
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let coordination_floor = compacted_coordination
            .iter()
            .map(|(_, floor)| *floor)
            .max()
            .unwrap_or(0)
            .max(current_coordination_floor);
        if apply {
            if merge_retention_floor > current_merge_floor {
                tx.execute("UPDATE hub_catchup_repositories SET merge_floor_seq=?5,updated_at=?6
                    WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=ifnull(?4,-1)",
                    params![scope.provider,scope.host,catchup_repository,scope.repository_id,
                        merge_retention_floor,now])?;
                tx.execute(
                    "DELETE FROM hub_catchup_merges WHERE provider=?1 AND host=?2
                    AND repository=?3 AND repository_key=ifnull(?4,-1) AND seq<=?5",
                    params![
                        scope.provider,
                        scope.host,
                        catchup_repository,
                        scope.repository_id,
                        merge_retention_floor
                    ],
                )?;
            }
            // The copy of which pull request a commit belongs to is bounded like the merge
            // observations it comes from: the lowest pull request numbers go first.
            tx.execute(
                "DELETE FROM hub_catchup_pull_commits
                 WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=ifnull(?4,-1)
                   AND pull_number <= (SELECT pull_number FROM hub_catchup_pull_commits
                       WHERE provider=?1 AND host=?2 AND repository=?3
                         AND repository_key=ifnull(?4,-1)
                       ORDER BY pull_number DESC LIMIT 1 OFFSET ?5)",
                params![
                    scope.provider,
                    scope.host,
                    catchup_repository,
                    scope.repository_id,
                    MAX_CATCHUP_MERGE_ROWS
                ],
            )?;
            tx.execute(
                "DELETE FROM hub_work_deliveries
                 WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
                   AND updated_at < ?5",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id,
                    now.saturating_sub(86_400)
                ],
            )?;
            tx.execute(
                "DELETE FROM hub_work_checkpoint_ops WHERE rowid IN (
                     SELECT o.rowid FROM hub_work_checkpoint_ops o
                     JOIN hub_work_items w ON w.id = o.work
                     JOIN hub_events e ON e.seq = o.event_seq
                     WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                       AND w.repository_id IS ?4 AND e.at < ?5
                 )",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id,
                    before
                ],
            )?;
            tx.execute(
                "DELETE FROM hub_work_versions WHERE rowid IN (
                     SELECT v.rowid FROM hub_work_versions v
                     JOIN hub_work_items w ON w.id = v.work
                     JOIN hub_events e ON e.seq = v.event_seq
                     WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                       AND w.repository_id IS ?4 AND e.at < ?5
                       AND v.event_seq <> (SELECT MAX(v2.event_seq) FROM hub_work_versions v2
                           JOIN hub_events e2 ON e2.seq = v2.event_seq
                           WHERE v2.work = v.work AND e2.at < ?5)
                 )",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id,
                    before
                ],
            )?;
            let removed_event_floor: Option<i64> = tx.query_row(
                "SELECT MAX(e.seq) FROM hub_events e
                 JOIN hub_work_items w ON w.id = e.subject
                 WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                   AND w.repository_id IS ?4 AND e.at < ?5
                   AND e.kind IN ('work_started', 'work_joined', 'work_takeover', 'work_checkpoint', 'work_pr_link', 'work_issue_link', 'work_transition', 'work_lead_credential')
                   AND NOT EXISTS (SELECT 1 FROM hub_work_versions v WHERE v.event_seq = e.seq)
                   AND NOT EXISTS (SELECT 1 FROM hub_work_checkpoint_ops o WHERE o.event_seq = e.seq)",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id,
                    before
                ],
                |row| row.get(0),
            )?;
            tx.execute(
                "DELETE FROM hub_events WHERE seq IN (
                     SELECT e.seq FROM hub_events e
                     JOIN hub_work_items w ON w.id = e.subject
                     WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                       AND w.repository_id IS ?4 AND e.at < ?5
                       AND e.kind IN ('work_started', 'work_joined', 'work_takeover', 'work_checkpoint', 'work_pr_link', 'work_issue_link', 'work_transition', 'work_lead_credential')
                       AND NOT EXISTS (SELECT 1 FROM hub_work_versions v WHERE v.event_seq = e.seq)
                       AND NOT EXISTS (SELECT 1 FROM hub_work_checkpoint_ops o WHERE o.event_seq = e.seq)
                 )",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id,
                    before
                ],
            )?;
            let event_floor = removed_event_floor
                .map_or(current_event_floor, |floor| floor.max(current_event_floor));
            if candidate_snapshot_floor.is_some() || removed_event_floor.is_some() {
                let changed = tx.execute(
                    "UPDATE hub_work_retention
                     SET event_floor_seq = MAX(event_floor_seq, ?5),
                         snapshot_floor_seq = MAX(snapshot_floor_seq, ?6), updated_at = ?7
                     WHERE provider = ?1 AND host = ?2 AND repository = ?3
                       AND repository_id IS ?4",
                    params![
                        scope.provider,
                        scope.host,
                        scope.repository,
                        scope.repository_id,
                        event_floor,
                        retention_floor,
                        now
                    ],
                )?;
                if changed == 0 {
                    tx.execute(
                        "INSERT INTO hub_work_retention
                            (provider, host, repository, repository_id, event_floor_seq,
                             snapshot_floor_seq, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            scope.provider,
                            scope.host,
                            scope.repository,
                            scope.repository_id,
                            event_floor,
                            retention_floor,
                            now
                        ],
                    )?;
                }
            }
            for (request, _) in &compacted_coordination {
                tx.execute(
                    "DELETE FROM hub_coordination_operations WHERE request=?1",
                    [request],
                )?;
                tx.execute(
                    "DELETE FROM hub_coordination_acknowledgements WHERE request=?1",
                    [request],
                )?;
                tx.execute(
                    "DELETE FROM hub_coordination_responses WHERE request=?1",
                    [request],
                )?;
                tx.execute(
                    "DELETE FROM hub_coordination_versions WHERE request=?1",
                    [request],
                )?;
                tx.execute(
                    "DELETE FROM hub_coordination_targets WHERE request=?1",
                    [request],
                )?;
                tx.execute(
                    "DELETE FROM hub_coordination_requests WHERE id=?1",
                    [request],
                )?;
                tx.execute(
                    "DELETE FROM hub_events WHERE subject=?1 AND kind IN (
                       'coordination_requested','coordination_bound','coordination_retargeted',
                       'coordination_acknowledged','coordination_responded',
                       'coordination_resolved','coordination_withdrawn','coordination_target_released') AND at < ?2",
                    params![request, before],
                )?;
            }
            if coordination_floor > current_coordination_floor {
                let changed = tx.execute(
                    "UPDATE hub_coordination_retention
                     SET event_floor_seq=MAX(event_floor_seq,?5), updated_at=?6
                     WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4",
                    params![
                        scope.provider,
                        scope.host,
                        scope.repository,
                        scope.repository_id,
                        coordination_floor,
                        now
                    ],
                )?;
                if changed == 0 {
                    tx.execute(
                        "INSERT INTO hub_coordination_retention
                            (provider,host,repository,repository_id,event_floor_seq,updated_at)
                         VALUES (?1,?2,?3,?4,?5,?6)",
                        params![
                            scope.provider,
                            scope.host,
                            scope.repository,
                            scope.repository_id,
                            coordination_floor,
                            now
                        ],
                    )?;
                }
            }
            // An open delivery pages the live tables, so one with unread records below a raised
            // floor would skip them; end it, and the agent's next read reports the gap. One that
            // already read past the floor keeps paging, even if its window started below it.
            let (event_cut, merge_cut) = delivery_cuts(
                [
                    current_event_floor,
                    current_snapshot_floor,
                    current_coordination_floor,
                ],
                [event_floor, retention_floor, coordination_floor],
                current_merge_floor,
                merge_retention_floor,
            );
            tx.execute(
                "DELETE FROM hub_work_deliveries
                 WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
                   AND acknowledged = 0 AND (next_work_done = 0 OR next_after < through_seq)
                   AND next_after < ?5",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id,
                    event_cut
                ],
            )?;
            tx.execute(
                "DELETE FROM hub_catchup_deliveries
                 WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_key=ifnull(?4,-1)
                   AND acknowledged=0
                   AND ((next_event_after<event_through AND next_event_after<?5)
                     OR (next_merge_after<merge_through AND next_merge_after<?6))",
                params![
                    scope.provider,
                    scope.host,
                    catchup_repository,
                    scope.repository_id,
                    event_cut,
                    merge_cut
                ],
            )?;
            let charged = work_payload_bytes(
                &tx,
                &scope.provider,
                &scope.host,
                &scope.repository,
                scope.repository_id,
            )?;
            let changed = tx.execute(
                "UPDATE hub_work_usage SET charged_bytes = ?5, updated_at = ?6
                 WHERE provider = ?1 AND host = ?2 AND repository = ?3
                   AND repository_id IS ?4",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id,
                    charged,
                    now
                ],
            )?;
            if changed == 0 {
                tx.execute(
                    "INSERT INTO hub_work_usage
                        (provider, host, repository, repository_id, charged_bytes, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        scope.provider,
                        scope.host,
                        scope.repository,
                        scope.repository_id,
                        charged,
                        now
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(WorkCompaction {
            scope: scope.clone(),
            before,
            applied: apply,
            deleted_operations: operations as u64,
            deleted_versions: versions as u64,
            retention_floor,
            deleted_coordination_requests: compacted_coordination.len() as u64,
            coordination_retention_floor: coordination_floor,
            deleted_merge_observations: merge_observations as u64,
            merge_retention_floor,
        })
    }

    pub(super) fn work_compaction_scopes(&self) -> Result<Vec<WorkRepositoryScope>> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT provider, host, repository, repository_id FROM hub_work_items
             UNION SELECT provider, host, repository, repository_id FROM hub_coordination_requests
             ORDER BY 1, 2, 3, 4",
        )?;
        let scopes = statement
            .query_map([], |row| {
                Ok(WorkRepositoryScope {
                    provider: row.get(0)?,
                    host: row.get(1)?,
                    repository: row.get(2)?,
                    repository_id: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(scopes)
    }

    pub(super) fn work_payload_used(&self, scope: &WorkRepositoryScope) -> Result<i64> {
        Ok(self
            .conn()
            .query_row(
                "SELECT charged_bytes FROM hub_work_usage
                 WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4",
                params![
                    scope.provider,
                    scope.host,
                    scope.repository,
                    scope.repository_id
                ],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }
}
