use super::*;

/// Whether the Work item currently holds its declared scope against other Work.
pub(super) fn work_holds_reservation(tx: &Transaction<'_>, id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT reservation_basis IS NOT NULL FROM hub_work_items WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?)
}

/// The stored reservation basis, None when the Work holds nothing.
pub(super) fn work_reservation_basis(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<work_transition::ReservationBasis>> {
    let basis: Option<String> = tx.query_row(
        "SELECT reservation_basis FROM hub_work_items WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?;
    Ok(basis
        .as_deref()
        .and_then(work_transition::ReservationBasis::from_column))
}

/// Overwrites the reservation columns, which the Work snapshot does not carry.
pub(super) fn set_work_reservation(
    tx: &Transaction<'_>,
    id: &str,
    outcome: Option<&str>,
    basis: Option<&str>,
    now: i64,
) -> Result<()> {
    // A basis starts its lease now; clearing the basis clears the lease.
    tx.execute(
        "UPDATE hub_work_items SET terminal_outcome = ?2, reservation_basis = ?3,
             reservation_renewed_at = ?4, reservation_expires_at = ?5,
             reservation_grace_at = NULL WHERE id = ?1",
        params![
            id,
            outcome,
            basis,
            basis.map(|_| now),
            basis.map(|basis| now + lease_seconds(basis))
        ],
    )?;
    Ok(())
}

pub(super) fn work_scope_overlaps(
    tx: &Transaction<'_>,
    who: &WorkWho,
    scope: &[String],
    exclude: Option<&str>,
    now: i64,
) -> Result<Vec<WorkScopeOverlap>> {
    if scope.is_empty() {
        return Ok(Vec::new());
    }
    // A lapsed lease blocks nobody, unless the clock is stale and its lapse is not yet known.
    let stale = !lease_clock_fresh(tx, now)?;
    // Check the indexed reservation scope, retaining that exact evidence even if a stored
    // snapshot differs. Only overlapping snapshots need decoding.
    let mut statement = tx.prepare(
        "SELECT id, scope FROM hub_work_items
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND reservation_basis IS NOT NULL AND (?5 IS NULL OR id <> ?5)
           AND (reservation_expires_at > ?6 OR ?7)
         ORDER BY COALESCE(created_seq, 0), id LIMIT 101",
    )?;
    let scopes = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                exclude,
                now,
                stale
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if scopes.len() > 100 {
        return Err(HubError::WorkOverlapIncomplete);
    }
    let mut found = Vec::new();
    for (id, their_scope) in scopes {
        let their_scope = json_value::<Vec<String>>(&their_scope)?;
        let reasons = scope_overlap_reasons(scope, &their_scope);
        if !reasons.is_empty() {
            let snapshot: String = tx.query_row(
                "SELECT snapshot FROM hub_work_items WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )?;
            let mut item: WorkItem = json_value(&snapshot)?;
            project_claim(tx, &mut item, now)?;
            found.push(WorkScopeOverlap {
                agreed_paths: Vec::new(),
                item,
                your_scope: scope.to_vec(),
                their_scope,
                reasons,
            });
        }
    }
    if let Some(id) = exclude {
        work_overlap::annotate_existing(tx, who, id, scope, &mut found, now)?;
    }
    Ok(found)
}

/// Whether the Hub observed its own clock within the last lease. After a longer gap (a restart, or
/// the clock jumping forward) nothing lapses until `observe_lease_clock` has granted grace.
pub(super) fn lease_clock_fresh(tx: &Transaction<'_>, now: i64) -> Result<bool> {
    let observed: i64 = tx.query_row(
        "SELECT observed_at FROM hub_lease_clock WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(now - observed <= LEASE_SECONDS)
}

/// The Hub's clock heartbeat. After a gap longer than a lease since the last observation, every
/// reservation that was live then gets one lease of grace instead of lapsing. A backward jump only
/// moves the observation back.
pub(super) fn observe_lease_clock(tx: &Transaction<'_>, now: i64) -> Result<()> {
    let observed: i64 = tx.query_row(
        "SELECT observed_at FROM hub_lease_clock WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    if now - observed > LEASE_SECONDS {
        tx.execute(
            "UPDATE hub_work_items SET reservation_expires_at = ?2, reservation_grace_at = ?3
             WHERE reservation_basis IS NOT NULL AND reservation_expires_at > ?1
               AND reservation_expires_at < ?2",
            params![observed, now + LEASE_SECONDS, now],
        )?;
    }
    tx.execute(
        "UPDATE hub_lease_clock SET observed_at = ?1 WHERE id = 1",
        [now],
    )?;
    Ok(())
}

/// Renews the live leases of the active or blocked Work this lead session holds, at most once a
/// minute. Paused or handed-over Work lapses on its own clock, and a lapsed lease stays lapsed:
/// only a new admission holds the scope again.
pub(super) fn renew_leases(
    tx: &Transaction<'_>,
    token: &str,
    session: &str,
    now: i64,
) -> Result<()> {
    tx.execute(
        "UPDATE hub_work_items SET reservation_renewed_at = ?3,
             reservation_expires_at = MAX(reservation_expires_at, ?3 + ?4),
             reservation_grace_at = NULL
         WHERE lead_token = ?1 AND lead_session = ?2
           AND state <> 'finished' AND state IN ('active', 'blocked')
           AND reservation_basis IS NOT NULL AND reservation_expires_at > ?3
           AND reservation_renewed_at <= ?3 - ?5",
        params![token, session, now, LEASE_SECONDS, RENEW_INTERVAL_SECONDS],
    )?;
    Ok(())
}

/// Cuts the live lease of the active Work this lead session holds to `SESSION_END_LEASE_SECONDS`
/// from `now`, as a hook's session end does; a deliberate `retained` hold keeps its own expiry, and
/// the session's next call renews the full lease as always.
pub(super) fn shorten_leases(
    tx: &Transaction<'_>,
    token: &str,
    session: &str,
    now: i64,
) -> Result<()> {
    tx.execute(
        "UPDATE hub_work_items SET reservation_expires_at = MIN(reservation_expires_at, ?3 + ?4)
         WHERE lead_token = ?1 AND lead_session = ?2 AND state = 'active'
           AND reservation_basis IS NOT NULL AND reservation_basis <> 'retained'
           AND reservation_expires_at > ?3",
        params![token, session, now, SESSION_END_LEASE_SECONDS],
    )?;
    Ok(())
}

/// Takes back the hold of Work whose lease a session end cut short and that lapsed with nobody
/// else admitted over it, and says whether it did. Such a lease expires before a full period
/// after its last renewal; one that ran its full period stays lapsed until a new admission.
pub(super) fn revive_lease(tx: &Transaction<'_>, id: &str, now: i64) -> Result<bool> {
    Ok(tx.execute(
        "UPDATE hub_work_items SET reservation_renewed_at = ?2, reservation_expires_at = ?2 + ?3,
             reservation_grace_at = NULL
         WHERE id = ?1 AND reservation_basis IS NOT NULL
           AND reservation_expires_at < reservation_renewed_at + ?3",
        params![id, now, LEASE_SECONDS],
    )? > 0)
}

/// Records a tool call the session's hook reported: when tool activity was last seen and, for a
/// shell call, how many are still running. While one runs, the session's live leases last up to
/// `IN_FLIGHT_CAP_SECONDS`; when the last one ends they fall back to the idle lease. A count older
/// than the cap is stale, its end lost, so a call that crashed holds at most the cap.
pub(super) fn session_tool_call(
    tx: &Transaction<'_>,
    token: &str,
    session: &str,
    phase: CallPhase,
    now: i64,
) -> Result<()> {
    let stale = now - IN_FLIGHT_CAP_SECONDS;
    match phase {
        CallPhase::Tick => {
            tx.execute(
                "UPDATE hub_sessions SET tool_activity_at = ?3 WHERE token = ?1 AND session = ?2",
                params![token, session, now],
            )?;
        }
        CallPhase::Start => {
            // A count still open since before the cap is stale: its ends were lost, so it restarts.
            let opened: i64 = tx
                .query_row(
                    "UPDATE hub_sessions SET tool_activity_at = ?3,
                         open_calls = CASE WHEN open_calls = 0 OR open_call_at IS NULL
                                                OR open_call_at < ?4 THEN 1
                                           ELSE open_calls + 1 END,
                         open_call_at = CASE WHEN open_calls = 0 OR open_call_at IS NULL
                                                  OR open_call_at < ?4 THEN ?3
                                             ELSE open_call_at END
                     WHERE token = ?1 AND session = ?2 RETURNING open_call_at",
                    params![token, session, now, stale],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(now);
            tx.execute(
                "UPDATE hub_work_items SET reservation_renewed_at = ?3,
                     reservation_expires_at = MAX(reservation_expires_at, ?4 + ?5),
                     reservation_grace_at = NULL
                 WHERE lead_token = ?1 AND lead_session = ?2
                   AND state <> 'finished' AND state IN ('active', 'blocked')
                   AND reservation_basis IS NOT NULL AND reservation_expires_at > ?3",
                params![token, session, now, opened, IN_FLIGHT_CAP_SECONDS],
            )?;
        }
        CallPhase::End => {
            let open: Option<i64> = tx
                .query_row(
                    "UPDATE hub_sessions SET tool_activity_at = ?3,
                         open_calls = CASE WHEN open_call_at IS NULL OR open_call_at < ?4 THEN 0
                                           ELSE MAX(open_calls - 1, 0) END
                     WHERE token = ?1 AND session = ?2 RETURNING open_calls",
                    params![token, session, now, stale],
                    |row| row.get(0),
                )
                .optional()?;
            if open.unwrap_or(0) == 0 {
                // Back to the idle lease. A retain keeps its own longer expiry.
                tx.execute(
                    "UPDATE hub_work_items SET reservation_expires_at = ?3 + ?4
                     WHERE lead_token = ?1 AND lead_session = ?2
                       AND state <> 'finished' AND state IN ('active', 'blocked')
                       AND reservation_basis IS NOT NULL AND reservation_basis <> 'retained'
                       AND reservation_expires_at > ?3 + ?4",
                    params![token, session, now, LEASE_SECONDS],
                )?;
            }
        }
    }
    Ok(())
}

/// The refusal of an edit by a lead session whose hold lapsed, when its latest Work change is that
/// lapse: when it lapsed, who holds the scope now and how to resume. None otherwise.
pub(super) fn lapsed_hold_refusal(
    tx: &Transaction<'_>,
    work: &WorkWho,
    session: &str,
    only: Option<&str>,
) -> Result<Option<String>> {
    let found: Option<(String, i64, String)> = tx
        .query_row(
            "SELECT w.id, w.generation, e.data FROM hub_work_items w
             JOIN hub_events e ON e.seq = w.updated_seq AND e.kind = 'reservation_lapsed'
             WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3 AND w.repository_id IS ?4
               AND w.lead_token = ?5 AND w.lead_session = ?6 AND (?7 IS NULL OR w.id = ?7)
             ORDER BY e.seq DESC LIMIT 1",
            params![
                work.owner.identity.provider,
                work.owner.identity.host,
                work.repository,
                work.repository_id,
                work.token,
                session,
                only
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((id, generation, data)) = found else {
        return Ok(None);
    };
    let data: serde_json::Value = json_value(&data)?;
    let holder = data["admitted_by"].as_str().unwrap_or_default();
    let agent: Option<String> = tx
        .query_row(
            "SELECT lead_agent FROM hub_work_items WHERE id = ?1",
            [holder],
            |row| row.get(0),
        )
        .optional()?;
    Ok(Some(lapsed_refusal_text(
        &id,
        generation,
        &data,
        holder,
        agent.as_deref(),
    )))
}

/// The `LEASE_LAPSED` text the next edit of this lead session would meet: its scope taken
/// after the lapse, or its active or blocked Work's lease lapsed with the scope still free.
pub(super) fn lapse_notice(
    tx: &Transaction<'_>,
    token: &str,
    session: &str,
    now: i64,
) -> Result<Option<String>> {
    let who = match work_who(tx, token, now) {
        Ok(who) => who,
        Err(HubError::Unauthorized) => return Ok(None),
        Err(error) => return Err(error),
    };
    // Current Work first: a lapse whose scope was taken leaves active Work paused (blocked Work
    // stays blocked), and a lead that has since moved on is told only of the Work it leads now.
    if let Some(item) = unfinished_for_session(tx, &who, session, now)? {
        if let Some((renewed, expired)) = lapsed_at(tx, &item.id, now)? {
            return Ok(Some(lapsed_unheld_text(
                &item.id,
                item.generation,
                renewed,
                expired,
                Unheld::Edit,
            )));
        }
        return lapsed_hold_refusal(tx, &who, session, Some(&item.id));
    }
    lapsed_hold_refusal(tx, &who, session, None)
}

/// When this Work's lease was last renewed and when it lapsed, if it did and the clock is fresh.
pub(super) fn lapsed_at(tx: &Transaction<'_>, id: &str, now: i64) -> Result<Option<(i64, i64)>> {
    if !lease_lapsed(tx, id, now)? {
        return Ok(None);
    }
    Ok(Some(tx.query_row(
        "SELECT reservation_renewed_at, reservation_expires_at FROM hub_work_items WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?))
}

/// Changes the basis and keeps the lease as it is, so a lapsed one stays lapsed.
pub(super) fn set_work_basis(tx: &Transaction<'_>, id: &str, basis: &str) -> Result<()> {
    tx.execute(
        "UPDATE hub_work_items SET reservation_basis = ?2 WHERE id = ?1",
        params![id, basis],
    )?;
    Ok(())
}

/// Whether this Work's reservation lease has lapsed. A stale clock knows of no lapse.
pub(super) fn lease_lapsed(tx: &Transaction<'_>, id: &str, now: i64) -> Result<bool> {
    let lapsed: bool = tx.query_row(
        "SELECT reservation_basis IS NOT NULL AND reservation_expires_at <= ?2
         FROM hub_work_items WHERE id = ?1",
        params![id, now],
        |row| row.get(0),
    )?;
    Ok(lapsed && lease_clock_fresh(tx, now)?)
}

/// Indexed lookup shared by atomic writer admission and the pre-edit check for an
/// unadmitted session still targeting an occupied checkout.
pub(super) fn check_checkout_available(
    tx: &Transaction<'_>,
    who: &WorkWho,
    checkout: &str,
    exclude: Option<&str>,
    now: i64,
    fresh: bool,
) -> Result<()> {
    let occupied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM hub_work_items
             WHERE provider=?1 AND host=?2 AND repository=?3 AND repository_id IS ?4
               AND reservation_basis IS NOT NULL AND (?5 IS NULL OR id <> ?5)
               AND (reservation_expires_at > ?6 OR NOT ?7) AND scope <> '[]'
               AND checkout_id = ?8)",
        params![
            who.owner.identity.provider,
            who.owner.identity.host,
            who.repository,
            who.repository_id,
            exclude,
            now,
            fresh,
            checkout
        ],
        |row| row.get(0),
    )?;
    if occupied {
        return Err(HubError::reviewed(
            crate::hub::error_envelope::ErrorCode::WorkCheckoutOccupied,
        ));
    }
    Ok(())
}

/// The lapsed reservations whose scope overlaps `scope`. An admission that succeeds clears them
/// with `lapse_reservations` in its own transaction.
pub(super) fn lapsed_overlapping(
    tx: &Transaction<'_>,
    who: &WorkWho,
    scope: &[String],
    exclude: Option<&str>,
    checkout_id: Option<&str>,
    now: i64,
) -> Result<Vec<String>> {
    if scope.is_empty() {
        return Ok(Vec::new());
    }
    let fresh = lease_clock_fresh(tx, now)?;
    if let Some(checkout) = checkout_id {
        check_checkout_available(tx, who, checkout, exclude, now, fresh)?;
    }
    if !fresh {
        return Ok(Vec::new());
    }
    // Every lapsed row is read, page by page in id order, so none that overlaps is left unfenced.
    let mut statement = tx.prepare(
        "SELECT id, scope, checkout_id FROM hub_work_items
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id IS ?4
           AND reservation_basis IS NOT NULL AND (?5 IS NULL OR id <> ?5)
           AND reservation_expires_at <= ?6 AND id > ?7
         ORDER BY id LIMIT 100",
    )?;
    let mut lapsed = Vec::new();
    let mut after = String::new();
    loop {
        let rows = statement
            .query_map(
                params![
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    exclude,
                    now,
                    after
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let full = rows.len() == 100;
        for (id, their_scope, their_checkout) in rows {
            if (checkout_id.is_some()
                && their_checkout.as_deref() == checkout_id
                && their_scope != "[]")
                || !scope_overlap_reasons(scope, &json_value::<Vec<String>>(&their_scope)?)
                    .is_empty()
            {
                lapsed.push(id.clone());
            }
            after = id;
        }
        if !full {
            return Ok(lapsed);
        }
    }
}

/// Clears each lapsed reservation in `ids` for the admission of the Work `admitted`. The basis is
/// cleared, the generation advances so the old lead is fenced, `active` becomes `paused` as on a
/// release, the participants' intents are released, and a `reservation_lapsed` event records what
/// the Hub saw. Compaction never deletes that event.
pub(super) fn lapse_reservations(
    tx: &Transaction<'_>,
    who: &WorkWho,
    ids: &[String],
    admitted: &str,
    now: i64,
) -> Result<Vec<ReclaimedHold>> {
    let mut reclaimed = Vec::with_capacity(ids.len());
    for id in ids {
        let (snapshot, basis, renewed_at, expires_at): (String, String, i64, i64) = tx.query_row(
            "SELECT snapshot, reservation_basis, reservation_renewed_at, reservation_expires_at
             FROM hub_work_items WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let mut item: WorkItem = json_value(&snapshot)?;
        let seen: Option<String> = tx
            .query_row(
                "SELECT touched FROM hub_sessions WHERE token = ?1 AND session = ?2",
                params![item.lead_token, item.lead_session],
                |row| row.get(0),
            )
            .optional()?;
        let seen_paths: Vec<String> = seen
            .as_deref()
            .map(json_value)
            .transpose()?
            .unwrap_or_default();
        let previous_item_bytes = stored_work_item_bytes(tx, &item.id)?;
        item.generation += 1;
        if item.state == WorkState::Active {
            item.state = WorkState::Paused;
        }
        item.updated_at = now;
        let mut event = Event::new(
            "reservation_lapsed",
            &item.id,
            json!({"generation": item.generation, "owner": item.owner,
                "repository": item.repository, "state": state_name(item.state), "basis": basis,
                "lead": {"agent": item.lead_agent, "session": item.lead_session},
                "renewed_at": renewed_at, "expires_at": expires_at, "branch": item.branch,
                "scope": item.scope, "seen_paths": seen_paths, "push_state": "unknown",
                "admitted_by": admitted}),
        )?;
        event.at = now;
        let seq = append(tx, &event)?;
        item.updated_seq = seq;
        let snapshot = save_work_version(tx, &item, seq)?;
        set_work_reservation(tx, &item.id, None, None, now)?;
        let released = release_work_holds(tx, &item, &work_transition::ReleaseCause::lapse(), now)?;
        let delta = work_transition_payload_bytes(&snapshot, &event)?
            .checked_sub(previous_item_bytes)
            .and_then(|bytes| bytes.checked_add(released))
            .ok_or_else(|| HubError::Invalid("work payload size is too large".into()))?;
        record_work_payload_delta(tx, who, delta, now)?;
        work_dependencies::changed(tx, who, &item, now)?;
        reclaimed.push(reclaimed_hold(&item, expires_at));
    }
    Ok(reclaimed)
}

impl SqliteStore {
    pub(super) fn observe_lease_clock(&self, now: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        observe_lease_clock(&tx, now)?;
        tx.commit()?;
        Ok(())
    }
}
