use super::*;

/// The announce of `intent` (validated into `keys`) inside the caller's transaction.
fn announce_in(
    tx: &Transaction<'_>,
    who: &Who,
    intent: &NewIntent,
    keys: &[String],
    (session, via): (Option<&str>, &[String]),
    waiting: &crate::hub::session_waiting::WaitingLeads,
    now: i64,
) -> Result<Announced> {
    let paths = display_all(keys);
    let paths_json = serde_json::json!(paths).to_string();
    let expires_at = now + intent.ttl_seconds;
    tx.execute(
        "DELETE FROM hub_intent_paths WHERE repository_scope = ?1 AND expires_at <= ?2",
        params![who.scope, now],
    )?;
    let existing = tx
        .query_row(
            "SELECT token, released_at IS NOT NULL, expires_at, task, branch, base, machine, paths
             FROM hub_intents WHERE id = ?1",
            [&intent.id],
            |row| {
                Ok(Existing {
                    token: row.get(0)?,
                    released: row.get(1)?,
                    expires_at: row.get(2)?,
                    task: row.get(3)?,
                    branch: row.get(4)?,
                    base: row.get(5)?,
                    machine: row.get(6)?,
                    paths: row.get(7)?,
                })
            },
        )
        .optional()?;
    let plan = plan(
        existing.as_ref(),
        &who.token,
        intent,
        &paths_json,
        expires_at,
        now,
    )?;
    match &plan {
        Plan::Unchanged => {}
        Plan::Renew => {
            tx.execute(
                "UPDATE hub_intents SET expires_at = ?2, updated_at = ?3 WHERE id = ?1",
                params![intent.id, expires_at, now],
            )?;
            tx.execute(
                "UPDATE hub_intent_paths SET expires_at = ?2 WHERE intent = ?1",
                params![intent.id, expires_at],
            )?;
            append(tx, &Event::intent_renewed(&intent.id, expires_at)?)?;
        }
        Plan::Write { announce, .. } => {
            tx.execute(
                "INSERT INTO hub_intents (id, repository, token, task, branch, base, machine,
                     paths, expires_at, created_at, updated_at, repository_scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11)
                 ON CONFLICT (id) DO UPDATE SET task = excluded.task,
                     branch = excluded.branch, base = excluded.base,
                     machine = excluded.machine, paths = excluded.paths,
                     expires_at = excluded.expires_at, updated_at = excluded.updated_at,
                     repository_scope = excluded.repository_scope",
                params![
                    intent.id,
                    who.repository,
                    who.token,
                    intent.task,
                    intent.branch,
                    intent.base,
                    intent.machine,
                    paths_json,
                    expires_at,
                    now,
                    who.scope
                ],
            )?;
            tx.execute(
                "DELETE FROM hub_intent_paths WHERE intent = ?1",
                [&intent.id],
            )?;
            tx.execute(
                "INSERT INTO hub_intent_paths (intent, repository, key, expires_at, repository_scope)
                 SELECT ?1, ?2, value, ?3, ?5 FROM json_each(?4)",
                params![
                    intent.id,
                    who.repository,
                    expires_at,
                    serde_json::json!(keys).to_string(),
                    who.scope
                ],
            )?;
            let event = if *announce {
                Event::intent_announced(who, intent, &paths, expires_at)?
            } else {
                Event::intent_paths_changed(&intent.id, &paths, expires_at)?
            };
            append(tx, &event)?;
        }
    }
    let mut found = holders(
        tx,
        who,
        session.unwrap_or_default(),
        &intent.id,
        keys,
        waiting,
        now,
    )?;
    found.extend(load_intents(tx, std::slice::from_ref(&intent.id))?);
    let mut announced = announced(&intent.id, keys, found)?;
    if let Some(session) = session {
        let work = work_who(tx, &who.token, now)?;
        for overlap in &mut announced.overlaps {
            let agreed =
                work_overlap::agreed_intent_paths(tx, &work, session, &overlap.intent, now)?;
            overlap.agreed_paths = overlap
                .your_paths
                .iter()
                .filter(|path| agreed.contains(path))
                .cloned()
                .collect();
        }
    }
    if let Plan::Write { previous, .. } = &plan {
        for event in notice_events(who, intent, (session, via), previous, &announced)? {
            append(tx, &event)?;
        }
    }
    Ok(announced)
}

/// Releases the token's own intent; true if it was not already released.
pub(super) fn release_in(
    tx: &Transaction<'_>,
    token: &str,
    intent: &str,
    now: i64,
) -> Result<bool> {
    let changed = tx.execute(
        "UPDATE hub_intents SET released_at = ?3, updated_at = ?3
         WHERE id = ?1 AND token = ?2 AND released_at IS NULL",
        params![intent, token, now],
    )?;
    if changed > 0 {
        tx.execute("DELETE FROM hub_intent_paths WHERE intent = ?1", [intent])?;
        lapse_unheld_asks(tx, intent, now)?;
        append(tx, &Event::intent_released(intent)?)?;
    }
    Ok(changed > 0)
}

/// Lapses the pending asks to the holder of `intent` for files that no live intent of that
/// holder covers now, so a requester is told at its next call. An expiry has no write path, so
/// `handoffs_in` still lapses those lazily.
fn lapse_unheld_asks(tx: &Transaction<'_>, intent: &str, now: i64) -> Result<()> {
    tx.execute(
        "UPDATE hub_handoffs SET state = 'lapsed', decided_at = ?2
         WHERE state = 'pending' AND created_at > ?3
           AND (holder_intent = ?1
                OR EXISTS (SELECT 1 FROM hub_sessions s
                           WHERE s.token = hub_handoffs.holder_token
                             AND s.session = hub_handoffs.holder_session AND s.intent = ?1))
           AND NOT EXISTS (
             SELECT 1 FROM hub_intent_paths p
             WHERE p.key = hub_handoffs.path AND p.expires_at > ?2
               AND (p.intent = hub_handoffs.holder_intent
                    OR p.intent = (SELECT s.intent FROM hub_sessions s
                                   WHERE s.token = hub_handoffs.holder_token
                                     AND s.session = hub_handoffs.holder_session)))",
        params![intent, now, cutoff(now)],
    )?;
    Ok(())
}

/// Releases the session's intent and deletes its row. False when it had none.
/// `owner`'s records of which session started which, as (session, started by).
fn session_starts_in(conn: &Connection, owner: &str) -> Result<Vec<(String, String)>> {
    let mut statement = conn.prepare(
        "SELECT session, started_by FROM hub_session_starts WHERE owner = ?1
         ORDER BY created_at DESC, session",
    )?;
    let starts = statement
        .query_map([owner], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(starts)
}

pub(super) fn end_session_in(
    tx: &Transaction<'_>,
    token: &str,
    name: &str,
    now: i64,
) -> Result<bool> {
    let Some(row) = session_row(tx, token, name)? else {
        return Ok(false);
    };
    if let Some(intent) = &row.intent {
        release_in(tx, token, intent, now)?;
    }
    tx.execute(
        "DELETE FROM hub_sessions WHERE token = ?1 AND session = ?2",
        params![token, name],
    )?;
    append(tx, &Event::session_ended(token, name)?)?;
    Ok(true)
}

/// The named session; else the token's only kept hook session when it is recent; else the default
/// when the token keeps no hook session. Any other omission is ambiguous and refused, so a call
/// never lands on a guessed session.
pub(super) fn session_name(
    tx: &Transaction<'_>,
    token: &str,
    requested: Option<&str>,
    now: i64,
) -> Result<String> {
    if let Some(name) = requested {
        if name == DEFAULT_SESSION {
            return Ok(name.to_owned());
        }
        if let Some(canonical) = tx
            .query_row(
                "SELECT canonical_session FROM hub_session_aliases
                 WHERE token=?1 AND observed_session=?2",
                params![token, name],
                |row| row.get(0),
            )
            .optional()?
        {
            return Ok(canonical);
        }
        return Ok(name.to_owned());
    }
    let mut statement = tx.prepare(
        "SELECT session, updated_at > ?2 FROM hub_sessions
         WHERE token = ?1 AND updated_at >= ?3 AND via LIKE '%\"hook:%' LIMIT 2",
    )?;
    let kept = statement
        .query_map(
            params![
                token,
                now - SESSION_TTL_SECONDS,
                now - STALE_SESSION_SECONDS
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    match kept.as_slice() {
        [] => Ok(DEFAULT_SESSION.to_owned()),
        [(only, true)] => Ok(only.clone()),
        _ => Err(HubError::session_required()),
    }
}

/// The session a hook's native session ID stands for. The first new native session after an
/// unnamed start adopts that `default` Work (an alias); every later one is its own session, so
/// one adoption never refuses the token's other conversations.
fn alias_hook_session(
    tx: &Transaction<'_>,
    token: &str,
    observed: &str,
    now: i64,
) -> Result<String> {
    if observed == DEFAULT_SESSION {
        return Ok(observed.to_owned());
    }
    if let Some(canonical) = tx
        .query_row(
            "SELECT canonical_session FROM hub_session_aliases
             WHERE token=?1 AND observed_session=?2",
            params![token, observed],
            |row| row.get(0),
        )
        .optional()?
    {
        return Ok(canonical);
    }
    if session_row(tx, token, observed)?.is_some() {
        return Ok(observed.to_owned());
    }
    if tx
        .query_row(
            "SELECT 1 FROM hub_session_aliases
             WHERE token=?1 AND canonical_session=?2",
            params![token, DEFAULT_SESSION],
            |_| Ok(()),
        )
        .optional()?
        .is_some()
    {
        // Another conversation already adopted the unnamed Work; this one is its own session.
        return Ok(observed.to_owned());
    }
    let eligible = tx
        .query_row(
            // Only unfinished Work is worth adopting; finished Work binds nobody.
            "SELECT 1 WHERE EXISTS (
                 SELECT 1 FROM hub_work_participants p
                 JOIN hub_work_items w ON w.id = p.work
                 WHERE p.token=?1 AND p.session=?2 AND w.state <> 'finished')",
            params![token, DEFAULT_SESSION],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !eligible {
        return Ok(observed.to_owned());
    }
    let changed = tx.execute(
        "INSERT OR IGNORE INTO hub_session_aliases
            (token,observed_session,canonical_session,created_at) VALUES (?1,?2,?3,?4)",
        params![token, observed, DEFAULT_SESSION, now],
    )?;
    if changed == 0 {
        // A concurrent first touch adopted it first.
        return Ok(observed.to_owned());
    }
    Ok(DEFAULT_SESSION.to_owned())
}

fn session_row(tx: &Transaction<'_>, token: &str, session: &str) -> Result<Option<Row>> {
    Ok(tx
        .query_row(
            "SELECT intent, task, via, notice_cursor, denied, deny_times, unchecked, touched
             FROM hub_sessions WHERE token = ?1 AND session = ?2",
            params![token, session],
            |row| {
                Ok(Row {
                    intent: row.get(0)?,
                    task: row.get(1)?,
                    via: row.get(2)?,
                    cursor: row.get(3)?,
                    denied: row.get(4)?,
                    deny_times: row.get(5)?,
                    unchecked: row.get(6)?,
                    touched: row.get(7)?,
                })
            },
        )
        .optional()?)
}

/// Recheck managed assignments in the same write transaction as the touch, and return the Work
/// the session holds its files through: its one eligible assignment while that hold is live.
/// Sessions never linked to durable work hold their files through a session intent.
fn guard_managed_touch(
    tx: &Transaction<'_>,
    who: &Who,
    name: &str,
    keys: &[String],
    now: i64,
) -> Result<Option<WorkItem>> {
    let work = work_who(tx, &who.token, now)?;
    // The state and generation columns are rewritten with every snapshot, so SQL can filter them.
    // Two rows are enough: more than one eligible assignment is already ambiguous.
    let snapshots = {
        let mut statement = tx.prepare(
            "SELECT w.snapshot FROM hub_work_items w
             JOIN hub_work_participants p ON p.work=w.id
             WHERE w.provider=?1 AND w.host=?2 AND w.repository=?3
               AND w.repository_id IS ?4 AND w.state IN ('active','blocked')
               AND w.reservation_basis IS NOT NULL
               AND p.token=?5 AND p.session=?6 AND p.generation=w.generation
             ORDER BY w.id LIMIT 2",
        )?;
        statement
            .query_map(
                params![
                    work.owner.identity.provider,
                    work.owner.identity.host,
                    work.repository,
                    work.repository_id,
                    work.token,
                    name
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    if snapshots.is_empty() {
        let joined = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM hub_work_items w
             JOIN hub_work_participants p ON p.work=w.id
             WHERE w.provider=?1 AND w.host=?2 AND w.repository=?3
               AND w.repository_id IS ?4 AND p.token=?5 AND p.session=?6)",
            params![
                work.owner.identity.provider,
                work.owner.identity.host,
                work.repository,
                work.repository_id,
                work.token,
                name
            ],
            |row| row.get::<_, bool>(0),
        )?;
        if !joined || keys.is_empty() {
            return Ok(None);
        }
    }
    let mut eligible = snapshots
        .iter()
        .map(|snapshot| json_value::<WorkItem>(snapshot))
        .collect::<Result<Vec<_>>>()?;
    if keys.is_empty() {
        // A heartbeat refuses nothing; a lapsed or ambiguous hold holds nothing.
        return Ok(match eligible.len() {
            1 if lapsed_at(tx, &eligible[0].id, now)?.is_none() => eligible.pop(),
            _ => None,
        });
    }
    if eligible.len() != 1 || !uncovered_scope(&eligible[0].scope, keys).is_empty() {
        if let Some(refusal) = lapsed_hold_refusal(tx, &work, name, None)? {
            return Err(HubError::lease_lapsed(refusal));
        }
        return Err(HubError::Invalid("These files are not covered by a current unfinished assignment. Start or explicitly rejoin the work, or checkpoint the scope before editing.".into()));
    }
    // A lapsed lease no longer holds the scope. If nobody else holds any of these files, the
    // session end cut it short and the session only went quiet, so its own edit takes the hold
    // back; otherwise it needs fresh admission first.
    if let Some((renewed, expired)) = lapsed_at(tx, &eligible[0].id, now)? {
        let taken = work_holds_on(tx, &work, keys, false, now)?
            .iter()
            .any(|other| other.id != eligible[0].id);
        if !taken && revive_lease(tx, &eligible[0].id, now)? {
            return Ok(eligible.pop());
        }
        return Err(HubError::lease_lapsed(lapsed_unheld_text(
            &eligible[0].id,
            eligible[0].generation,
            renewed,
            expired,
            Unheld::Edit,
        )));
    }
    Ok(eligible.pop())
}

/// the session's behalf, or answered without text) tells and consumes nothing.
/// `named` is false when the caller named no session and `call.session` is the one the Hub
/// resolved for it: such a touch renews no lease and carries no lead credential.
fn touch_in(
    tx: &Transaction<'_>,
    who: &Who,
    call: &Checked,
    named: bool,
    waiting: &crate::hub::session_waiting::WaitingLeads,
    now: i64,
) -> Result<Touched> {
    let token = who.token.as_str();
    tx.execute(
        "DELETE FROM hub_sessions WHERE token = ?1 AND updated_at < ?2",
        params![token, now - STALE_SESSION_SECONDS],
    )?;
    let mut name = session_name(tx, token, call.session.as_deref(), now)?;
    if call.via.starts_with("hook:")
        && let Some(observed) = call.session.as_deref()
        && name == observed
    {
        name = alias_hook_session(tx, token, observed, now)?;
    }
    let work_hold = guard_managed_touch(tx, who, &name, &call.keys, now)?;
    let mut row = session_row(tx, token, &name)?;
    if row.is_none() && name != DEFAULT_SESSION && call.via.starts_with("hook:") {
        // An agent that called agentscm_start before its first hook keeps that session.
        let adopted = tx.execute(
            "UPDATE hub_sessions SET session = ?3
             WHERE token = ?1 AND session = ?4 AND via = '[\"mcp\"]' AND updated_at > ?2",
            params![token, now - SESSION_TTL_SECONDS, name, DEFAULT_SESSION],
        )?;
        if adopted > 0 {
            // Requests to and from the session follow it.
            for column in ["holder", "requester"] {
                tx.execute(
                    &format!(
                        "UPDATE hub_handoffs SET {column}_session = ?2
                         WHERE {column}_token = ?1 AND {column}_session = ?3"
                    ),
                    params![token, name, DEFAULT_SESSION],
                )?;
            }
            row = session_row(tx, token, &name)?;
        }
    }
    // The row's task goes with the row (a session end, a prune); the Work it leads keeps its title.
    let led;
    let call = if call.task.is_none() && row.as_ref().is_none_or(|row| row.task.is_none()) {
        led = Checked {
            task: lead_title(tx, token, &name)?,
            ..call.clone()
        };
        &led
    } else {
        call
    };
    // A session with Work holds its files through that Work, so an intent it held before it
    // joined (or before #353) is released at once.
    if work_hold.is_some()
        && let Some(intent) = row.as_ref().and_then(|row| row.intent.as_deref())
    {
        release_in(tx, token, intent, now)?;
    }
    let (current, lapsed) = match (
        &work_hold,
        row.as_ref().and_then(|row| row.intent.as_deref()),
    ) {
        (Some(item), _) => (Some(work_held(item, row.as_ref())?), None),
        (None, Some(id)) => tx
            .query_row(
                "SELECT released_at IS NOT NULL, expires_at, created_at, paths FROM hub_intents
                 WHERE id = ?1",
                [id],
                |found| {
                    Ok((
                        found.get::<_, bool>(0)?,
                        found.get::<_, i64>(1)?,
                        found.get::<_, i64>(2)?,
                        found.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
            .map(|(released, expires, created, paths)| {
                let cause = expiry_cause(released, expires, created, now);
                held(id, released, expires, created, now, &paths)
                    .map(|held| (held, cause.map(|cause| (id.to_owned(), cause))))
            })
            .transpose()?
            .unwrap_or((None, None)),
        (None, None) => (None, None),
    };
    let step = plan_touch(row.as_ref(), current.as_ref(), call, now)?;
    let own = current.as_ref().map_or("", |held| held.id.as_str());
    let mut agreement_rechecks = Vec::new();
    let mut guarded = guard(
        (token, &who.owner.id),
        row.as_ref(),
        current.as_ref(),
        step,
        call,
        now,
        |keys| {
            let mut intents = holders(tx, who, &name, own, keys, waiting, now)?;
            let work = work_who(tx, token, now)?;
            for intent in &mut intents {
                let agreed = work_overlap::agreed_intent_paths(tx, &work, &name, intent, now)?;
                agreement_rechecks.extend(keys.iter().filter(|key| agreed.contains(key)).cloned());
                intent.paths.retain(|path| !agreed.contains(path));
            }
            Ok(intents)
        },
    )?;
    // Agreed edits must revalidate consent on their next call, even while this intent holds the file.
    if !agreement_rechecks.is_empty() && !guarded.refused() {
        let mut unchecked: Vec<String> = json_value(&guarded.unchecked_json)?;
        unchecked.extend(agreement_rechecks);
        unchecked.sort();
        unchecked.dedup();
        guarded.unchecked_json = json_string(&unchecked)?;
    }
    let step = &guarded.step;
    let cursor = row.as_ref().map_or(0, |row| row.cursor);
    // A refused call reports nothing else, so the notices wait for the next one.
    let notices = match &current {
        Some(held) if call.report && !guarded.refused() => {
            let mut statement = tx.prepare(
                "SELECT seq, id, at, kind, subject, data FROM hub_events
                 WHERE seq > ?1 AND subject = ?2 AND kind IN ('intent_notice', 'pr_notice')
                 ORDER BY seq LIMIT ?3",
            )?;
            statement
                .query_map(params![cursor, held.id, NOTICES_PER_TOUCH as i64], |row| {
                    Ok(HubEvent {
                        seq: row.get(0)?,
                        id: row.get(1)?,
                        at: row.get(2)?,
                        kind: row.get(3)?,
                        subject: row.get(4)?,
                        data: row.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
        }
        _ => Vec::new(),
    };
    let announced = match (&step.new, &work_hold) {
        (Some(new), Some(item)) => {
            let previous: BTreeSet<String> =
                current.iter().flat_map(|held| held.keys.clone()).collect();
            Some(announce_work(
                tx,
                who,
                item,
                new,
                &step.keys,
                (&name, &step.via),
                &previous,
                waiting,
                now,
            )?)
        }
        (Some(new), None) => {
            let announced = announce_in(
                tx,
                who,
                new,
                &step.keys,
                (Some(&name), &step.via),
                waiting,
                now,
            )?;
            // Every touch is a sign of life, also when the hold cap leaves the expiry as it was.
            tx.execute(
                "UPDATE hub_intents SET updated_at = ?2 WHERE id = ?1",
                params![new.id, now],
            )?;
            Some(announced)
        }
        (None, _) => None,
    };
    let (intent_column, touched_column) = match (&step.new, &work_hold) {
        (Some(new), Some(_)) => (None, json_string(&new.paths)?),
        (Some(new), None) => (Some(new.id.as_str()), "[]".to_owned()),
        (None, _) => (None, "[]".to_owned()),
    };
    // Not told behind a refusal, which reports nothing else.
    let handoffs = if call.report && !guarded.refused() {
        handoffs_in(tx, token, &name, now)?
    } else {
        Vec::new()
    };
    let cursor = notices.last().map_or(cursor, |event| event.seq);
    tx.execute(
        "INSERT INTO hub_sessions (token, session, intent, task, via, notice_cursor,
             created_at, updated_at, denied, deny_times, unchecked, touched)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (token, session) DO UPDATE SET intent = excluded.intent,
             task = excluded.task, via = excluded.via,
             notice_cursor = excluded.notice_cursor, updated_at = excluded.updated_at,
             denied = excluded.denied, deny_times = excluded.deny_times,
             unchecked = excluded.unchecked, touched = excluded.touched",
        params![
            token,
            name,
            intent_column,
            step.task,
            serde_json::json!(step.via).to_string(),
            cursor,
            now,
            guarded.denied_json,
            guarded.times_json,
            guarded.unchecked_json,
            touched_column
        ],
    )?;
    if row.is_none() {
        append(tx, &Event::session_started(token, &name, &step.via)?)?;
    } else if step.gained {
        append(tx, &Event::session_connected(token, &name, &step.via)?)?;
    }
    if let Some((intent, cause)) = &lapsed {
        append(tx, &Event::hold_expired(token, &name, intent, cause)?)?;
    }
    for event in guarded.events(token, &name)? {
        append(tx, &event)?;
    }
    let requested = auto_ask(tx, who, &name, &guarded.denied_keys(), waiting, now);
    let lead_notes = identified_lead_notes(tx, token, call, named, &name, now)?;
    // After the carry above, so a session whose token changed renews in the same touch. Only a
    // named call renews: an unnamed one resolves to whichever session the token used last.
    if named {
        renew_leases(tx, token, &name, now)?;
    }
    let edited: &[String] = if call.via.starts_with("hook:") && !guarded.refused() {
        &call.keys
    } else {
        &[]
    };
    let refused = guarded.refused_holds();
    let touched = guarded.touched(
        token, &name, announced, notices, handoffs, requested, lead_notes,
    );
    contested_in(tx, who, &name, edited, &refused, &touched.overlaps, now)?;
    Ok(touched)
}

/// Files a handoff request from the session for `key`, if the limits and the holders allow.
#[allow(clippy::too_many_arguments)]
fn ask_in(
    tx: &Transaction<'_>,
    who: &Who,
    name: &str,
    row: &Row,
    key: &str,
    note: Option<&str>,
    (auto, via): (bool, Via),
    waiting: &crate::hub::session_waiting::WaitingLeads,
    now: i64,
) -> Result<Asked> {
    let token = who.token.as_str();
    let mut ids = BTreeSet::new();
    collect(
        tx,
        "SELECT DISTINCT intent FROM hub_intent_paths
         WHERE repository_scope = ?1 AND key = ?2 AND expires_at > ?3",
        params![who.scope, key, now],
        &mut ids,
    )?;
    let mut holders = current_intents(tx, load_intents(tx, &ids.into_iter().collect::<Vec<_>>())?)?;
    // Work that names the file holds it; Work that covers it only by a folder reserves it.
    let mut own = row.intent.clone();
    let work = work_who(tx, token, now)?;
    for item in work_holds_on(tx, &work, &[key.to_owned()], false, now)? {
        if !item.scope.iter().any(|entry| entry == key) {
            continue;
        }
        if eligible_on(tx, &item.id, token, name)? {
            own = Some(item.id.clone());
        }
        let hold = work_hold(tx, &item, &item.scope, now, waiting)?;
        if auto && hold.is_stale_work_hold() {
            continue;
        }
        holders.push(hold);
    }
    let open = tx
        .prepare_cached(
            "SELECT path, holder_intent FROM hub_handoffs
             WHERE requester_token = ?1 AND requester_session = ?2 AND state = 'pending'
               AND created_at > ?3",
        )?
        .query_map(params![token, name, cutoff(now)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let asked: Vec<String> = open
        .iter()
        .filter(|(asked, _)| asked == key)
        .map(|(_, intent)| intent.clone())
        .collect();
    let queued = tx
        .prepare_cached(
            "SELECT holder_intent FROM hub_handoffs
             WHERE repository_scope = ?1 AND path = ?2 AND state = 'pending' AND created_at > ?3",
        )?
        .query_map(params![who.scope, key, cutoff(now)], |row| row.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    let verdict = judge(
        holders,
        (token, &row.via),
        own.as_deref(),
        (&asked, open.len(), &queued),
    );
    // A request the session made itself counts as asking; the Hub's own ask after a refusal
    // does not, until the holder grants it.
    if !auto && matches!(verdict, Verdict::Request(_) | Verdict::AlreadyAsked(_)) {
        contested_settle(tx, token, name, key, false, now)?;
    }
    let holder = match verdict {
        Verdict::Yours => return Ok(Asked::Yours),
        Verdict::NotHeld => return unheld(tx, token, name, key, now),
        Verdict::AlreadyAsked(holder) => return Ok(Asked::AlreadyAsked { holder }),
        Verdict::TooMany => return Ok(Asked::TooMany),
        Verdict::Request(holder) => holder,
    };
    let holder_session: Option<String> = if is_work_hold(&holder.id) {
        holder.session.clone()
    } else {
        tx.query_row(
            "SELECT session FROM hub_sessions WHERE intent = ?1",
            [&holder.id],
            |row| row.get(0),
        )
        .optional()?
    };
    let Some(holder_session) = holder_session else {
        return unheld(tx, token, name, key, now);
    };
    tx.execute(
        "DELETE FROM hub_handoffs WHERE repository_scope = ?1 AND created_at < ?2",
        params![who.scope, now - STALE_SESSION_SECONDS],
    )?;
    let id = new_id("hof")?;
    tx.execute(
        "INSERT INTO hub_handoffs (id, repository, path, requester_token, requester_session,
             holder_token, holder_session, holder_intent, note, state, created_at, asked_via_hub,
             repository_scope)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', ?10, ?11, ?12)",
        params![
            id,
            who.repository,
            key,
            token,
            name,
            holder.token,
            holder_session,
            holder.id,
            note,
            now,
            via.hub(),
            who.scope
        ],
    )?;
    let event = Event::handoff_request(token, &id, name, key, note, &holder, (auto, via))?;
    append(tx, &event)?;
    Ok(Asked::Requested { holder })
}

/// Whether the token's session is a current participant of `work`'s held reservation, so it may
/// edit under it: such Work is not a hold against that session.
fn eligible_on(tx: &Transaction<'_>, work: &str, token: &str, name: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM hub_work_items w
         JOIN hub_work_participants p ON p.work = w.id
         WHERE w.id = ?1 AND w.state IN ('active','blocked')
           AND w.reservation_basis IS NOT NULL
           AND p.token = ?2 AND p.session = ?3 AND p.generation = w.generation)",
        params![work, token, name],
        |row| row.get::<_, bool>(0),
    )?)
}

/// Leaves out the intents of sessions that hold their files through Work now: such an intent
/// predates the session's Work and is released at its next touch, and the Work holds the files.
fn current_intents(conn: &Connection, intents: Vec<Intent>) -> Result<Vec<Intent>> {
    let mut kept = Vec::with_capacity(intents.len());
    for intent in intents {
        let superseded = match intent.session.as_deref() {
            Some(session) => holds_through_work(conn, &intent.token, session)?,
            None => false,
        };
        if !superseded {
            kept.push(intent);
        }
    }
    Ok(kept)
}

/// Whether the session currently holds its files through some Work.
fn holds_through_work(tx: &Connection, token: &str, name: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM hub_work_items w
         JOIN hub_work_participants p ON p.work = w.id
         WHERE w.state IN ('active','blocked') AND w.reservation_basis IS NOT NULL
           AND p.token = ?1 AND p.session = ?2 AND p.generation = w.generation)",
        params![token, name],
        |row| row.get::<_, bool>(0),
    )?)
}

/// `work` while its lead is this token's session and its reservation still holds.
fn held_by_work(
    tx: &Transaction<'_>,
    work: &str,
    token: &str,
    session: &str,
    now: i64,
) -> Result<Option<WorkItem>> {
    let snapshot: Option<String> = tx
        .query_row(
            "SELECT snapshot FROM hub_work_items
             WHERE id = ?1 AND lead_token = ?2 AND lead_session = ?3
               AND reservation_basis IS NOT NULL",
            params![work, token, session],
            |row| row.get(0),
        )
        .optional()?;
    let Some(snapshot) = snapshot else {
        return Ok(None);
    };
    if lapsed_at(tx, work, now)?.is_some() {
        return Ok(None);
    }
    Ok(Some(json_value(&snapshot)?))
}

/// A Work hold in the shape refusals, asks and notices read: the Work's id, its lead and that
/// lead session's connection modes, its title as the task and `scope` as its paths.
fn work_hold(
    tx: &Connection,
    item: &WorkItem,
    scope: &[String],
    now: i64,
    waiting: &crate::hub::session_waiting::WaitingLeads,
) -> Result<Intent> {
    let (expires_at, owner): (Option<i64>, User) = tx.query_row(
        "SELECT w.reservation_expires_at, u.id, u.provider, u.host, u.forge_user_id, u.login
         FROM hub_work_items w JOIN hub_users u ON u.id = ?2 WHERE w.id = ?1",
        params![item.id, item.owner],
        |row| {
            Ok((
                row.get(0)?,
                User {
                    id: row.get(1)?,
                    identity: ForgeIdentity {
                        provider: row.get(2)?,
                        host: row.get(3)?,
                        user_id: row.get(4)?,
                    },
                    login: row.get(5)?,
                    name: None,
                    disabled: false,
                },
            ))
        },
    )?;
    let session: Option<(String, i64, i64)> = tx
        .query_row(
            "SELECT via, created_at, updated_at FROM hub_sessions WHERE token = ?1 AND session = ?2",
            params![item.lead_token, item.lead_session],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let lead_valid = work_queries::lead_token_valid(tx, &item.lead_token, now)?;
    let projected = crate::hub::work::claim_status(item.last_checkin_at, lead_valid, now);
    let session_live = lead_valid
        && session
            .as_ref()
            .is_some_and(|(_, _, updated_at)| *updated_at >= now - SESSION_TTL_SECONDS);
    let effective = crate::hub::work::effective_claim_status(
        projected,
        session_live,
        waiting.contains(&item.owner, &item.lead_token, &item.lead_session),
    );
    let session = session.map(|(via, created_at, _)| (via, created_at));
    crate::hub::intent::work_hold_intent(item, scope, expires_at, owner, session, effective)
}

/// The held reservations of working Work (active or blocked) in one repository, as holds, at
/// most `limit`, for the readers of who holds what. Rows are filtered in SQL, so a busy host
/// never pushes a repository's holds out; a scope read keeps only rows that resolve to it.
fn live_work_holds(
    conn: &Connection,
    within: HoldsIn<'_>,
    now: i64,
    limit: usize,
) -> Result<Vec<Intent>> {
    const HELD: &str = "reservation_basis IS NOT NULL AND reservation_expires_at > ?1
        AND state IN ('active', 'blocked')";
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let read = |sql: &str, args: &[&dyn ToSql]| -> Result<Vec<(String, String, Option<i64>)>> {
        let mut statement = conn.prepare(sql)?;
        Ok(statement
            .query_map(args, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    };
    let (rows, scope) = match within {
        HoldsIn::Repository(who) => (
            read(
                &format!(
                    "SELECT snapshot, repository, repository_id FROM hub_work_items
                     WHERE {HELD} AND provider = ?2 AND host = ?3 AND repository = ?4
                       AND repository_id IS ?5 ORDER BY id LIMIT ?6"
                ),
                params![
                    now,
                    who.owner.identity.provider,
                    who.owner.identity.host,
                    who.repository,
                    who.repository_id,
                    limit
                ],
            )?,
            None,
        ),
        HoldsIn::Scope(scope) => {
            let (host, name) = scope.split_once('/').unwrap_or((scope, ""));
            let rows = match name
                .strip_prefix("@repo-id:")
                .and_then(|id| id.parse::<i64>().ok())
            {
                // Work recorded under the name the forge's id belongs to resolves to the id too.
                Some(id) => read(
                    &format!(
                        "SELECT snapshot, repository, repository_id FROM hub_work_items
                         WHERE {HELD} AND host = ?2 AND (repository_id = ?3
                           OR (repository_id IS NULL AND lower(repository) IN (
                               SELECT lower(full_name) FROM hub_repositories
                               WHERE host = ?2 AND repository_id = ?3)))
                         ORDER BY id LIMIT ?4"
                    ),
                    params![now, host, id, limit],
                )?,
                None => read(
                    &format!(
                        "SELECT snapshot, repository, repository_id FROM hub_work_items
                         WHERE {HELD} AND host = ?2 AND repository_id IS NULL
                           AND lower(repository) = lower(?3) ORDER BY id LIMIT ?4"
                    ),
                    params![now, host, name, limit],
                )?,
            };
            (rows, Some((host, scope)))
        }
    };
    let mut holds = Vec::new();
    for (snapshot, repository, id) in rows {
        if let Some((host, scope)) = scope
            && resolved_scope(conn, host, &repository, id)? != scope
        {
            continue;
        }
        let item: WorkItem = json_value(&snapshot)?;
        holds.push(work_hold(
            conn,
            &item,
            &item.scope,
            now,
            &crate::hub::session_waiting::WaitingLeads::default(),
        )?);
    }
    Ok(holds)
}

/// The working Work (active or blocked) whose live reservation names or covers any of the files
/// `keys`, at most `MAX_LIVE_INTENTS`: the Work holds an edit or an ask meets. It reads only the
/// Work that overlaps, so a repository with many reservations never makes a touch fail.
fn work_holds_on(
    tx: &Transaction<'_>,
    who: &WorkWho,
    keys: &[String],
    include_paused_retained: bool,
    now: i64,
) -> Result<Vec<WorkItem>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let state_filter = if include_paused_retained {
        "(w.state IN ('active', 'blocked') OR (w.state = 'paused' AND w.reservation_basis = 'retained'))"
    } else {
        "w.state IN ('active', 'blocked')"
    };
    let mut statement = tx.prepare(&format!(
        "SELECT DISTINCT w.id, w.snapshot FROM hub_work_items w, json_each(w.scope) j,
             json_each(?5) k
         WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3 AND w.repository_id IS ?4
           AND w.reservation_basis IS NOT NULL AND w.reservation_expires_at > ?6
           AND {state_filter}
           AND (j.value = k.value
                OR (substr(j.value, -1) = '/' AND substr(k.value, 1, length(j.value)) = j.value))
         ORDER BY w.id LIMIT ?7"
    ))?;
    let snapshots = statement
        .query_map(
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                json_string(&keys)?,
                now,
                crate::hub::intent::MAX_LIVE_INTENTS as i64
            ],
            |row| row.get::<_, String>(1),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    snapshots
        .iter()
        .map(|snapshot| json_value(snapshot))
        .collect()
}

/// The holds of others on any of `keys`, oldest first by id: live session intents, and the held
/// reservations of Work the session is not eligible on. `own` (an intent or Work id) is left out.
fn holders(
    tx: &Transaction<'_>,
    who: &Who,
    name: &str,
    own: &str,
    keys: &[String],
    waiting: &crate::hub::session_waiting::WaitingLeads,
    now: i64,
) -> Result<Vec<Intent>> {
    let ids: Vec<String> = probe(tx, who, own, keys, now)?.into_iter().collect();
    let mut found = current_intents(tx, load_intents(tx, &ids)?)?;
    let work = work_who(tx, &who.token, now)?;
    for item in work_holds_on(tx, &work, keys, true, now)? {
        if item.id == own || eligible_on(tx, &item.id, &who.token, name)? {
            continue;
        }
        let hold = work_hold(tx, &item, &item.scope, now, waiting)?;
        // Fresh paused+retained holds remain handled by `waiter_overlap`; stale ones pass through
        // with the one-time stale note.
        if item.state == WorkState::Paused && !hold.is_stale_work_hold() {
            continue;
        }
        found.push(hold);
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(found)
}

/// The announce of a session that holds its files through `item`: nothing is written but the
/// notices to the holders its newly touched `keys` overlap, with `previous` the keys it had.
#[allow(clippy::too_many_arguments)]
fn announce_work(
    tx: &Transaction<'_>,
    who: &Who,
    item: &WorkItem,
    new: &NewIntent,
    keys: &[String],
    (session, via): (&str, &[String]),
    previous: &BTreeSet<String>,
    waiting: &crate::hub::session_waiting::WaitingLeads,
    now: i64,
) -> Result<Announced> {
    let mut found = holders(tx, who, session, &item.id, keys, waiting, now)?;
    found.push(work_hold(tx, item, &item.scope, now, waiting)?);
    let mut announced = announced(&item.id, keys, found)?;
    let work = work_who(tx, &who.token, now)?;
    for overlap in &mut announced.overlaps {
        let agreed = work_overlap::agreed_intent_paths(tx, &work, session, &overlap.intent, now)?;
        overlap.agreed_paths = overlap
            .your_paths
            .iter()
            .filter(|path| agreed.contains(path))
            .cloned()
            .collect();
    }
    for event in notice_events(who, new, (Some(session), via), previous, &announced)? {
        append(tx, &event)?;
    }
    Ok(announced)
}

/// What an ask says of a file no session holds: another live Work's reservation still refuses a
/// start or an edit that needs it, as `agentscm_start` and the edit hook say, so it is not free.
fn unheld(tx: &Transaction<'_>, token: &str, name: &str, key: &str, now: i64) -> Result<Asked> {
    let work = work_who(tx, token, now)?;
    for o in work_scope_overlaps(tx, &work, &[key.to_owned()], None, now)? {
        // A session eligible on the Work may edit under it, so it is not reserved against it.
        let eligible = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM hub_work_items w
             JOIN hub_work_participants p ON p.work = w.id
             WHERE w.id = ?1 AND w.state IN ('active','blocked')
               AND w.reservation_basis IS NOT NULL
               AND p.token = ?2 AND p.session = ?3 AND p.generation = w.generation)",
            params![o.item.id, token, name],
            |row| row.get::<_, bool>(0),
        )?;
        if !eligible {
            return Ok(Asked::Reserved {
                lead: coordination_lead(&o.item),
                work_id: o.item.id,
            });
        }
    }
    Ok(Asked::NotHeld)
}

/// A refused call asks the holder of each contested file to hand it over, as `agentscm_ask`
/// would. Best effort: a failure is logged and rolled back to its savepoint, and the touch and
/// its refusal stand. Returns the files a request was filed for.
fn auto_ask(
    tx: &Transaction<'_>,
    who: &Who,
    name: &str,
    keys: &[String],
    waiting: &crate::hub::session_waiting::WaitingLeads,
    now: i64,
) -> Vec<(String, Intent)> {
    let mut requested = Vec::new();
    for key in keys.iter().take(MAX_OPEN) {
        let ask = || -> Result<Asked> {
            tx.execute_batch("SAVEPOINT auto_ask")?;
            let row = session_row(tx, &who.token, name)?
                .ok_or_else(|| HubError::Invalid("unknown session".into()))?;
            let note = clean_note(row.task.as_deref());
            let asked = ask_in(
                tx,
                who,
                name,
                &row,
                key,
                note.as_deref(),
                (true, Via::Agent),
                waiting,
                now,
            )?;
            tx.execute_batch("RELEASE auto_ask")?;
            Ok(asked)
        };
        match ask() {
            Ok(Asked::Requested { holder }) => requested.push((key.clone(), holder)),
            Ok(_) => {}
            Err(error) => {
                crate::hub::error_envelope::log_internal(&error);
                let _ = tx.execute_batch("ROLLBACK TO auto_ask; RELEASE auto_ask");
            }
        }
    }
    requested
}

/// The session's open requests and unseen answers, marked told.
fn handoffs_in(
    tx: &Transaction<'_>,
    token: &str,
    session: &str,
    now: i64,
) -> Result<Vec<HandoffNote>> {
    let requests = tx
        .prepare_cached(
            "SELECT h.id, h.path, h.note, t.name, u.login, h.asked_via_hub,
                    h.requester_token, h.requester_session, rs.via
             FROM hub_handoffs h JOIN hub_agent_tokens t ON t.id = h.requester_token
             JOIN hub_users u ON u.id = t.owner
             LEFT JOIN hub_sessions rs
               ON rs.token = h.requester_token AND rs.session = h.requester_session
             WHERE h.holder_token = ?1 AND h.holder_session = ?2 AND h.state = 'pending'
               AND h.holder_told = 0 AND h.created_at > ?3
             ORDER BY h.created_at, h.id LIMIT ?4",
        )?
        .query_map(params![token, session, cutoff(now), PER_TOUCH], |row| {
            Ok((
                row.get::<_, String>(0)?,
                HandoffNote {
                    kind: "request",
                    path: row.get(1)?,
                    note: row.get(2)?,
                    reason: None,
                    agent: row.get(3)?,
                    login: row.get(4)?,
                    session: session.to_owned(),
                    other: SessionRef::stored(
                        &row.get::<_, String>(6)?,
                        &row.get::<_, String>(7)?,
                        row.get::<_, Option<String>>(8)?.as_deref(),
                    ),
                    via: Via::stored(row.get(5)?, false),
                    branch: None,
                    base: None,
                },
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // A request whose holder let go of the file is moot: lapse it so the requester is told once.
    tx.execute(
        "UPDATE hub_handoffs SET state = 'lapsed', decided_at = ?4
         WHERE requester_token = ?1 AND requester_session = ?2 AND state = 'pending'
           AND created_at > ?3
           AND NOT EXISTS (
             SELECT 1 FROM hub_intent_paths p
             WHERE p.key = hub_handoffs.path AND p.expires_at > ?4
               AND (p.intent = hub_handoffs.holder_intent
                    OR p.intent = (SELECT s.intent FROM hub_sessions s
                                   WHERE s.token = hub_handoffs.holder_token
                                     AND s.session = hub_handoffs.holder_session)))
           AND NOT EXISTS (
             SELECT 1 FROM hub_work_items w, json_each(w.scope) j
             WHERE w.id = hub_handoffs.holder_intent AND w.reservation_basis IS NOT NULL
               AND w.state IN ('active', 'blocked')
               AND w.reservation_expires_at > ?4 AND j.value = hub_handoffs.path)",
        params![token, session, cutoff(now), now],
    )?;
    let answers = tx
        .prepare_cached(
            "SELECT h.id, h.state, h.path, t.name, u.login, h.reply, h.answered_via_hub,
                    h.answered_via_slack, h.holder_token, h.holder_session, hs.via,
                    EXISTS (SELECT 1 FROM hub_intent_paths p
                            WHERE (p.key = h.path
                                   OR (substr(p.key, -1) = '/'
                                       AND substr(h.path, 1, length(p.key)) = p.key))
                              AND p.repository_scope = h.repository_scope
                              AND p.expires_at > ?4
                              AND p.intent IS NOT (SELECT s.intent FROM hub_sessions s
                                                   WHERE s.token = h.requester_token
                                                     AND s.session = h.requester_session))
                    OR EXISTS (SELECT 1 FROM hub_work_items w, json_each(w.scope) j
                               WHERE w.reservation_basis IS NOT NULL
                                 AND w.state IN ('active', 'blocked')
                                 AND w.reservation_expires_at > ?4
                                 AND (j.value = h.path
                                      OR (substr(j.value, -1) = '/'
                                          AND substr(h.path, 1, length(j.value)) = j.value))
                                 AND w.repository = h.repository
                                 AND substr(h.repository_scope, 1, length(w.host) + 1) = w.host || '/'
                                 AND NOT EXISTS (SELECT 1 FROM hub_work_participants q
                                                 WHERE q.work = w.id
                                                   AND q.token = h.requester_token
                                                   AND q.session = h.requester_session)),
                    COALESCE(hi.branch, hw.branch),
                    hi.base
             FROM hub_handoffs h JOIN hub_agent_tokens t ON t.id = h.holder_token
             JOIN hub_users u ON u.id = t.owner
             LEFT JOIN hub_sessions hs
               ON hs.token = h.holder_token AND hs.session = h.holder_session
             LEFT JOIN hub_intents hi ON hi.id = h.holder_intent
             LEFT JOIN hub_work_items hw ON hw.id = h.holder_intent
             WHERE h.requester_token = ?1 AND h.requester_session = ?2
               AND h.state IN ('granted', 'declined', 'lapsed') AND h.requester_told = 0
             ORDER BY h.decided_at, h.id LIMIT ?3",
        )?
        .query_map(params![token, session, PER_TOUCH, now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                HandoffNote {
                    kind: answer_kind(&row.get::<_, String>(1)?, row.get(11)?),
                    path: row.get(2)?,
                    note: None,
                    reason: row.get(5)?,
                    agent: row.get(3)?,
                    login: row.get(4)?,
                    session: session.to_owned(),
                    other: SessionRef::stored(
                        &row.get::<_, String>(8)?,
                        &row.get::<_, String>(9)?,
                        row.get::<_, Option<String>>(10)?.as_deref(),
                    ),
                    via: Via::stored(row.get(6)?, row.get(7)?),
                    branch: row.get(12)?,
                    base: row.get(13)?,
                },
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (id, _) in &requests {
        tx.execute(
            "UPDATE hub_handoffs SET holder_told = 1 WHERE id = ?1",
            [id],
        )?;
    }
    for (id, _) in &answers {
        tx.execute(
            "UPDATE hub_handoffs SET requester_told = 1 WHERE id = ?1",
            [id],
        )?;
    }
    Ok(requests
        .into_iter()
        .chain(answers)
        .map(|(_, note)| note)
        .collect())
}

/// Ends a request without an answer. `told` is true when the requester is gone, so no receipt
/// is owed.
fn lapse(tx: &Transaction<'_>, request: &str, now: i64, told: bool) -> Result<()> {
    tx.execute(
        "UPDATE hub_handoffs SET state = 'lapsed', decided_at = ?2, requester_told = ?3
         WHERE id = ?1",
        params![request, now, told],
    )?;
    Ok(())
}

impl SqliteStore {
    pub(super) fn touch_session_named_with_transport(
        &self,
        token: &str,
        call: &SessionCall,
        named: bool,
        incarnation: Option<&str>,
        waiting: Option<&crate::hub::session_waiting::WaitingLeads>,
        now: i64,
    ) -> Result<Touched> {
        let call = check(call)?;
        let default_waiting = crate::hub::session_waiting::WaitingLeads::default();
        let waiting = waiting.unwrap_or(&default_waiting);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let native_session = session_name(&tx, token, call.session.as_deref(), now)?;
        session_lifecycle::check(&tx, token, &native_session, incarnation, now)?;
        let who = active_token(&tx, token, now)?;
        let touched = touch_in(&tx, &who, &call, named, waiting, now)?;
        tx.commit()?;
        Ok(touched)
    }

    pub(super) fn session_activity_with_transport(
        &self,
        token: &str,
        call: &SessionCall,
        phase: CallPhase,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<Option<String>> {
        let call = check(call)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let native_session = session_name(&tx, token, call.session.as_deref(), now)?;
        session_lifecycle::check(&tx, token, &native_session, incarnation, now)?;
        let who = active_token(&tx, token, now)?;
        let touched = touch_in(
            &tx,
            &who,
            &call,
            call.session.is_some(),
            &crate::hub::session_waiting::WaitingLeads::default(),
            now,
        )?;
        let mut lapsed = None;
        if call.session.is_some() {
            session_tool_call(&tx, token, &touched.session, phase, now)?;
            lapsed = lapse_notice(&tx, token, &touched.session, now).unwrap_or_else(|error| {
                // Advice only: the touch's renewal must not depend on it.
                eprintln!("hub: lapse notice not read: {error}");
                None
            });
        }
        tx.commit()?;
        Ok(lapsed)
    }

    pub(super) fn end_session(&self, token: &str, session: Option<&str>, now: i64) -> Result<bool> {
        if let Some(session) = session {
            check_name(session)?;
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        active_token(&tx, token, now)?;
        let name = session_name(&tx, token, session, now)?;
        let ended = end_session_in(&tx, token, &name, now)?;
        tx.commit()?;
        Ok(ended)
    }

    pub(super) fn end_session_pausing_with_transport(
        &self,
        token: &str,
        session: Option<&str>,
        via: &str,
        incarnation: Option<&str>,
        now: i64,
    ) -> Result<SessionEnd> {
        if let Some(session) = session {
            check_name(session)?;
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let native_session = session_name(&tx, token, session, now)?;
        session_lifecycle::check(&tx, token, &native_session, incarnation, now)?;
        active_token(&tx, token, now)?;
        let name = session_name(&tx, token, session, now)?;
        let (who, work) = match work_who(&tx, token, now) {
            Ok(who) => {
                let work = unfinished_for_session(&tx, &who, &name, now)?;
                (Some(who), work)
            }
            // A token that can no longer act on Work cannot pause it; its session still ends.
            Err(HubError::Unauthorized) => (None, None),
            Err(error) => return Err(error),
        };
        // The Work is paused before the session ends, as in the PostgreSQL store, which locks
        // Work before intents.
        let paused = match &work {
            Some(item) if item.state == WorkState::Active => {
                // A hook's end may be only the gap between two turns of one session. Work whose
                // hold is live goes on as it is, its lease cut to a short one from this call: a
                // session that comes back renews it and loses nothing, one that never does frees
                // its files soon, and no Work event is written per turn.
                let between_turns = via.starts_with("hook:")
                    && work_reservation_basis(&tx, &item.id)?.is_some()
                    && !lease_lapsed(&tx, &item.id, now)?;
                if between_turns {
                    shorten_leases(&tx, token, &name, now)?;
                } else {
                    let paused = work_checkpoint_in(
                        &tx,
                        token,
                        &WorkCheckpoint::auto_pause(item, via),
                        now,
                    )?
                    .item;
                    // A session that stopped holds nothing: the paused Work keeps its record and
                    // scope, and its lead starts again to resume. A deliberate `retained` hold stays.
                    if let Some(who) = &who
                        && work_reservation_basis(&tx, &item.id)?
                            != Some(work_transition::ReservationBasis::Retained)
                    {
                        set_work_reservation(&tx, &item.id, None, None, now)?;
                        // The same cleanup as a release, sized without a quota check.
                        let cause = work_transition::ReleaseCause::session_end(&who.owner.id);
                        let cleanup = release_work_holds(&tx, &paused, &cause, now)?;
                        record_work_payload_delta(&tx, who, cleanup, now)?;
                    }
                }
                !between_turns
            }
            _ => false,
        };
        let ended = end_session_in(&tx, token, &name, now)?;
        tx.commit()?;
        Ok(SessionEnd {
            ended,
            work,
            paused,
        })
    }

    pub(super) fn ask_handoff_with_transport(
        &self,
        token: &str,
        session: Option<&str>,
        path: &str,
        note: Option<&str>,
        (via, incarnation): (Via, Option<&str>),
        now: i64,
    ) -> Result<Asked> {
        let key = file_key(path)?;
        if let Some(session) = session {
            check_name(session)?;
        }
        let note = clean_note(note);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if via == Via::Agent {
            let native = session_name(&tx, token, session, now)?;
            session_lifecycle::check(&tx, token, &native, incarnation, now)?;
        }
        let who = active_token(&tx, token, now)?;
        let name = session_name(&tx, token, session, now)?;
        let Some(row) = session_row(&tx, token, &name)? else {
            return Err(HubError::Invalid("unknown session".into()));
        };
        let asked = ask_in(
            &tx,
            &who,
            &name,
            &row,
            &key,
            note.as_deref(),
            (false, via),
            &crate::hub::session_waiting::WaitingLeads::default(),
            now,
        )?;
        tx.commit()?;
        Ok(asked)
    }

    pub(super) fn answer_handoff_with_transport(
        &self,
        token: &str,
        session: Option<&str>,
        path: &str,
        (accept, reason): (bool, Option<&str>),
        (via, incarnation): (Via, Option<&str>),
        now: i64,
    ) -> Result<Answered> {
        let key = file_key(path)?;
        if let Some(session) = session {
            check_name(session)?;
        }
        let reason = clean_note(reason).filter(|_| !accept);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if via == Via::Agent {
            let native = session_name(&tx, token, session, now)?;
            session_lifecycle::check(&tx, token, &native, incarnation, now)?;
        }
        let who = active_token(&tx, token, now)?;
        let name = session_name(&tx, token, session, now)?;
        let found = tx
            .query_row(
                "SELECT h.id, h.requester_token, h.requester_session, h.holder_session,
                        t.name, u.login, rs.via, h.holder_intent
                 FROM hub_handoffs h JOIN hub_agent_tokens t ON t.id = h.requester_token
                 JOIN hub_users u ON u.id = t.owner
                 LEFT JOIN hub_sessions rs
                   ON rs.token = h.requester_token AND rs.session = h.requester_session
                 WHERE h.repository_scope = ?1 AND h.path = ?2 AND h.holder_token = ?3
                   AND h.state = 'pending' AND h.created_at > ?4
                   AND h.holder_session = ?5
                 ORDER BY CASE WHEN ?6 AND h.requester_token = h.holder_token THEN 1 ELSE 0 END,
                          h.created_at, h.id LIMIT 1",
                params![
                    who.scope,
                    key,
                    token,
                    cutoff(now),
                    name,
                    matches!(via, Via::Slack)
                ],
                |row| {
                    let (requester_token, requester_session): (String, String) =
                        (row.get(1)?, row.get(2)?);
                    Ok(Request {
                        id: row.get(0)?,
                        requester: SessionRef::stored(
                            &requester_token,
                            &requester_session,
                            row.get::<_, Option<String>>(6)?.as_deref(),
                        ),
                        requester_token,
                        requester_session,
                        holder_session: row.get(3)?,
                        holder_hold: row.get(7)?,
                        agent: row.get(4)?,
                        login: row.get(5)?,
                    })
                },
            )
            .optional()?;
        let Some(request) = found else {
            return Ok(Answered::NoRequest);
        };
        let requester = (request.agent.clone(), request.login.clone());
        let session = request.requester.clone();
        let held_work = if is_work_hold(&request.holder_hold) {
            held_by_work(
                &tx,
                &request.holder_hold,
                token,
                &request.holder_session,
                now,
            )?
        } else {
            None
        };
        // The holder session's intent now: a hold cap may have renewed it since the request.
        let holder_intent = session_row(&tx, token, &request.holder_session)?
            .and_then(|row| row.intent)
            .unwrap_or_default();
        let current = if let Some(item) = &held_work {
            Some(Held {
                id: item.id.clone(),
                keys: item.scope.clone(),
                created_at: item.created_at,
            })
        } else {
            tx.query_row(
                "SELECT released_at IS NOT NULL, expires_at, created_at, paths FROM hub_intents
                 WHERE id = ?1",
                [&holder_intent],
                |row| {
                    Ok((
                        row.get::<_, bool>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
            .map(|(released, expires, created, paths)| {
                held(&holder_intent, released, expires, created, now, &paths)
            })
            .transpose()?
            .flatten()
        };
        // A request for a file its holder let go of is moot.
        let Some(current) = current.filter(|held| still_holds(held, &key)) else {
            lapse(&tx, &request.id, now, false)?;
            tx.commit()?;
            return Ok(Answered::NotHeld);
        };
        if accept {
            let requester_who = match active_token(&tx, &request.requester_token, now) {
                Ok(requester) => requester,
                // The requester's token is gone: nobody to hand the file to.
                Err(HubError::Unauthorized) => {
                    lapse(&tx, &request.id, now, true)?;
                    tx.commit()?;
                    return Ok(Answered::NoRequest);
                }
                Err(error) => return Err(error),
            };
            // The requester's session ended: nobody to hand the file to.
            let Some(requester_row) =
                session_row(&tx, &request.requester_token, &request.requester_session)?
            else {
                lapse(&tx, &request.id, now, true)?;
                tx.commit()?;
                return Ok(Answered::NoRequest);
            };
            contested_settle(
                &tx,
                &request.requester_token,
                &request.requester_session,
                &key,
                true,
                now,
            )?;
            let left = remaining(&current, &key);
            if let Some(item) = &held_work {
                // The Work lets go of the file the way its lead would, so its version, events
                // and requests stay in step.
                work_transition_in(
                    &tx,
                    &WorkTransitionActor::Agent { token },
                    &grant_release(item, &request.holder_session, &key, left.is_empty())?,
                    now,
                )?;
            } else if left.is_empty() {
                release_in(&tx, token, &current.id, now)?;
            } else {
                tx.execute(
                    "UPDATE hub_intents SET paths = ?2, updated_at = ?3 WHERE id = ?1",
                    params![current.id, serde_json::json!(left).to_string(), now],
                )?;
                tx.execute(
                    "DELETE FROM hub_intent_paths WHERE intent = ?1 AND key = ?2",
                    params![current.id, key],
                )?;
            }
            // A requester with Work adds the file to its scope itself; one without holds it now.
            if !holds_through_work(&tx, &request.requester_token, &request.requester_session)? {
                let call = grant_call(&request.requester_session, &key, Some(&requester_row.via));
                touch_in(
                    &tx,
                    &requester_who,
                    &check(&call)?,
                    true,
                    &crate::hub::session_waiting::WaitingLeads::default(),
                    now,
                )?;
            }
        }
        tx.execute(
            "UPDATE hub_handoffs SET state = ?2, decided_at = ?3, reply = ?4, answered_via_hub = ?5,
                 answered_via_slack = ?6
             WHERE id = ?1",
            params![
                request.id,
                if accept { "granted" } else { "declined" },
                now,
                reason,
                via.hub(),
                via.slack()
            ],
        )?;
        let kind = if accept {
            "handoff_grant"
        } else {
            "handoff_decline"
        };
        let event = Event::handoff_answer(
            kind,
            token,
            &request.holder_session,
            &key,
            &request,
            reason.as_deref(),
            via,
        )?;
        append(&tx, &event)?;
        tx.commit()?;
        Ok(if accept {
            Answered::Granted { requester, session }
        } else {
            Answered::Declined { requester, session }
        })
    }

    pub(super) fn handoffs_of_owner(
        &self,
        owner: &str,
        scope: &str,
        now: i64,
        limit: usize,
    ) -> Result<Vec<HandoffView>> {
        let conn = self.conn();
        let mut statement = conn.prepare_cached(
            "SELECT h.id, h.path, h.state, h.note, h.reply, h.created_at, h.decided_at,
                    h.holder_told, h.requester_told, h.asked_via_hub, h.answered_via_hub,
                    h.requester_token, h.requester_session, rt.name, rt.owner, ru.login,
                    h.holder_token, h.holder_session, ht.name, ht.owner, hu.login,
                    h.answered_via_slack, rs.via, hs.via
             FROM hub_handoffs h
             JOIN hub_agent_tokens rt ON rt.id = h.requester_token
             JOIN hub_users ru ON ru.id = rt.owner
             JOIN hub_agent_tokens ht ON ht.id = h.holder_token
             JOIN hub_users hu ON hu.id = ht.owner
             LEFT JOIN hub_sessions rs
               ON rs.token = h.requester_token AND rs.session = h.requester_session
             LEFT JOIN hub_sessions hs
               ON hs.token = h.holder_token AND hs.session = h.holder_session
             WHERE h.repository_scope = ?1 AND (rt.owner = ?2 OR ht.owner = ?2)
             ORDER BY h.created_at DESC, h.id LIMIT ?3",
        )?;
        let rows = statement
            .query_map(
                params![scope, owner, i64::try_from(limit).unwrap_or(i64::MAX)],
                |row| {
                    let (created_at, state) = (row.get::<_, i64>(5)?, row.get::<_, String>(2)?);
                    Ok(HandoffView {
                        id: row.get(0)?,
                        path: row.get(1)?,
                        state: view_state(&state, created_at, now),
                        note: row.get(3)?,
                        reply: row.get(4)?,
                        created_at,
                        decided_at: row.get(6)?,
                        holder_told: row.get(7)?,
                        requester_told: row.get(8)?,
                        asked_via_hub: row.get(9)?,
                        answered_via_hub: row.get(10)?,
                        answered_via_slack: row.get(21)?,
                        requester: HandoffParty::stored(
                            (
                                row.get(11)?,
                                row.get(12)?,
                                row.get::<_, Option<String>>(22)?,
                            ),
                            (row.get(13)?, row.get(14)?, row.get(15)?),
                        ),
                        holder: HandoffParty::stored(
                            (
                                row.get(16)?,
                                row.get(17)?,
                                row.get::<_, Option<String>>(23)?,
                            ),
                            (row.get(18)?, row.get(19)?, row.get(20)?),
                        ),
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(super) fn live_intents(&self, scope: &str, now: i64, limit: usize) -> Result<Vec<Intent>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "{INTENT_SELECT} WHERE i.repository_scope = ?1 AND i.released_at IS NULL
             AND i.expires_at > ?2 ORDER BY i.id LIMIT ?3"
        ))?;
        let rows = statement
            .query_map(params![scope, now, limit as i64], intent_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut holds = current_intents(&conn, finish(rows)?)?;
        holds.extend(live_work_holds(&conn, HoldsIn::Scope(scope), now, limit)?);
        holds.truncate(limit);
        Ok(holds)
    }

    pub(super) fn live_intents_scoped(
        &self,
        who: &Principal,
        now: i64,
        limit: usize,
    ) -> Result<Vec<Intent>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "{INTENT_SELECT} WHERE {TOKEN_SCOPE} AND i.released_at IS NULL AND i.expires_at > ?5
             ORDER BY i.id LIMIT ?6"
        ))?;
        let rows = statement
            .query_map(
                params![
                    who.repository,
                    who.repository_id,
                    who.owner.identity.host,
                    who.owner.identity.provider,
                    now,
                    limit as i64
                ],
                intent_row,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut holds = current_intents(&conn, finish(rows)?)?;
        holds.extend(live_work_holds(
            &conn,
            HoldsIn::Repository(who),
            now,
            limit,
        )?);
        holds.truncate(limit);
        Ok(holds)
    }

    pub(super) fn sessions_with(
        &self,
        who: &Principal,
        now: i64,
        limit: usize,
        also: &[String],
    ) -> Result<Vec<SessionView>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "SELECT s.token, t.name, u.login, s.intent, s.task, s.via, s.created_at, s.updated_at,
                    s.session, t.owner, p.started_by
             FROM hub_sessions s JOIN hub_agent_tokens t ON t.id = s.token
             JOIN hub_users u ON u.id = t.owner
             LEFT JOIN hub_session_starts p ON p.owner = t.owner AND p.session = s.session
             WHERE {TOKEN_SCOPE} AND t.revoked = 0 AND t.expires_at > ?5 AND u.disabled = 0
               AND (s.updated_at >= ?6 OR (t.owner = ?8
                    AND s.session IN (SELECT value FROM json_each(?9))))
             ORDER BY s.updated_at DESC, s.token, s.session LIMIT ?7"
        ))?;
        let sessions = statement
            .query_map(
                params![
                    who.repository,
                    who.repository_id,
                    who.owner.identity.host,
                    who.owner.identity.provider,
                    now,
                    now - SESSION_TTL_SECONDS,
                    limit as i64,
                    who.owner.id,
                    serde_json::json!(also).to_string()
                ],
                |row| {
                    let (token, session): (String, String) = (row.get(0)?, row.get(8)?);
                    let (owner, started_by): (String, Option<String>) = (row.get(9)?, row.get(10)?);
                    Ok(SessionView {
                        key: session_key(&token, &session),
                        name: owner_session(&owner, &session),
                        started_by: started_by.and_then(|by| owner_session(&owner, &by)),
                        session,
                        token,
                        agent: row.get(1)?,
                        owner: row.get(2)?,
                        owner_id: owner,
                        intent: row.get(3)?,
                        task: row.get(4)?,
                        via: row.get(5)?,
                        created_at: row.get(6)?,
                        updated_at: row.get(7)?,
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(sessions)
    }

    pub(super) fn session_started_by(
        &self,
        owner: &str,
        session: &str,
        started_by: &str,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM hub_session_starts WHERE owner = ?1 AND created_at < ?2",
            params![owner, now - SESSION_START_RETAIN_SECONDS],
        )?;
        check_session_start(owner, &session_starts_in(&tx, owner)?, session, started_by)?;
        let known: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM hub_sessions s JOIN hub_agent_tokens t ON t.id = s.token
                            WHERE t.owner = ?1 AND s.session = ?2)
                 OR EXISTS (SELECT 1 FROM hub_work_items w
                            JOIN hub_agent_tokens t ON t.id = w.lead_token
                            WHERE t.owner = ?1 AND w.lead_session = ?2)",
            params![owner, started_by],
            |row| row.get(0),
        )?;
        if !known {
            return Err(HubError::Invalid(
                "started_by is not a session of yours that this Hub knows".into(),
            ));
        }
        tx.execute(
            "INSERT INTO hub_session_starts (owner, session, started_by, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (owner, session) DO UPDATE SET started_by = excluded.started_by,
                 created_at = excluded.created_at",
            params![owner, session, started_by, now],
        )?;
        tx.execute(
            "DELETE FROM hub_session_starts WHERE owner = ?1 AND session NOT IN (
                 SELECT session FROM hub_session_starts WHERE owner = ?1
                 ORDER BY created_at DESC, session LIMIT ?2)",
            params![owner, SESSION_STARTS_MAX],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn session_starts(&self, owner: &str) -> Result<Vec<(String, String)>> {
        session_starts_in(&self.conn(), owner)
    }

    pub(super) fn owner_lead_sessions(&self, owner: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT DISTINCT w.lead_session FROM hub_work_items w
             JOIN hub_agent_tokens t ON t.id = w.lead_token
             WHERE t.owner = ?1 AND w.state IN ('active', 'blocked', 'paused')
             ORDER BY w.lead_session",
        )?;
        let sessions = statement
            .query_map([owner], |row| row.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(sessions)
    }

    pub(super) fn session_name_for(
        &self,
        token: &str,
        session: Option<&str>,
        now: i64,
    ) -> Result<String> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        work_who(&tx, token, now)?;
        let name = session_name(&tx, token, session, now)?;
        tx.commit()?;
        Ok(name)
    }

    pub(super) fn default_session_bound(&self, token: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM hub_session_aliases
             WHERE token=?1 AND canonical_session=?2)",
            params![token, DEFAULT_SESSION],
            |row| row.get(0),
        )?)
    }
}
