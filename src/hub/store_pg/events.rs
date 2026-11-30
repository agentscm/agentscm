use super::*;

pub(super) fn append(tx: &mut postgres::Transaction<'_>, event: &Event) -> Result<i64> {
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&EVENT_LOCK])?;
    let row = tx.query_one(
        "INSERT INTO hub_events (id, at, kind, subject, data) VALUES ($1, $2, $3, $4, $5)
         RETURNING seq",
        &[
            &event.id,
            &event.at,
            &event.kind,
            &event.subject,
            &event.data,
        ],
    )?;
    Ok(row.get(0))
}

/// Appends `events` in order with one statement, so a wide fan-out is one round trip.
pub(super) fn append_all(tx: &mut postgres::Transaction<'_>, events: &[Event]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&EVENT_LOCK])?;
    let column = |field: fn(&Event) -> &str| events.iter().map(field).collect::<Vec<_>>();
    let ats: Vec<i64> = events.iter().map(|event| event.at).collect();
    tx.execute(
        "INSERT INTO hub_events (id, at, kind, subject, data)
         SELECT id, at, kind, subject, data
         FROM UNNEST($1::text[], $2::bigint[], $3::text[], $4::text[], $5::text[])
             WITH ORDINALITY AS e (id, at, kind, subject, data, n)
         ORDER BY n",
        &[
            &column(|event| &event.id),
            &ats,
            &column(|event| event.kind),
            &column(|event| &event.subject),
            &column(|event| &event.data),
        ],
    )?;
    Ok(())
}

impl PgStore {
    pub(super) fn notices_after(
        &self,
        token: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<HubEvent>> {
        self.run(true, |client| {
            let rows = client.query(
                "SELECT seq, id, at, kind, subject, data FROM hub_events
                 WHERE seq > $2 AND kind IN ('intent_notice', 'pr_notice')
                   AND (subject IN (SELECT id FROM hub_intents WHERE token = $1)
                    OR subject IN (SELECT id FROM hub_work_items WHERE lead_token = $1))
                 ORDER BY seq LIMIT $3",
                &[&token, &after, &event_limit(limit)],
            )?;
            Ok(rows
                .iter()
                .map(|row| HubEvent {
                    seq: row.get(0),
                    id: row.get(1),
                    at: row.get(2),
                    kind: row.get(3),
                    subject: row.get(4),
                    data: row.get(5),
                })
                .collect())
        })
    }

    pub(super) fn repository_events(
        &self,
        who: &Principal,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<ActivityEvent>> {
        self.run(true, |client| {
            // Driven from the subject index: the scope's token and intent ids, not every event.
            let rows = client.query(
                &format!(
                    "SELECT e.seq, e.id, e.at, e.kind, e.subject, e.data, t.id, t.name, u.login
                     FROM hub_events e LEFT JOIN hub_intents i ON i.id = e.subject
                     JOIN hub_agent_tokens t ON t.id = COALESCE(i.token, e.subject)
                     JOIN hub_users u ON u.id = t.owner
                     WHERE e.kind IN ({ACTIVITY_KINDS}) AND e.subject IN (
                         SELECT t.id FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
                         WHERE {TOKEN_SCOPE}
                         UNION ALL
                         SELECT i.id FROM hub_intents i JOIN hub_agent_tokens t ON t.id = i.token
                         JOIN hub_users u ON u.id = t.owner WHERE {TOKEN_SCOPE})
                     AND ($6::bigint IS NULL OR e.seq < $6::bigint)
                     ORDER BY e.seq DESC LIMIT $5"
                ),
                &[
                    &who.repository,
                    &who.repository_id,
                    &who.owner.identity.host,
                    &who.owner.identity.provider,
                    &event_limit(limit),
                    &before,
                ],
            )?;
            Ok(rows
                .iter()
                .map(|row| ActivityEvent {
                    event: HubEvent {
                        seq: row.get(0),
                        id: row.get(1),
                        at: row.get(2),
                        kind: row.get(3),
                        subject: row.get(4),
                        data: row.get(5),
                    },
                    token: row.get(6),
                    agent: row.get(7),
                    owner: row.get(8),
                })
                .collect())
        })
    }

    pub(super) fn append_notices(
        &self,
        kind: &'static str,
        notices: &[(String, String)],
    ) -> Result<()> {
        let events = notices
            .iter()
            .map(|(subject, data)| Event::notice(kind, subject, data))
            .collect::<Result<Vec<_>>>()?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            append_all(&mut tx, &events)?;
            Ok(tx.commit()?)
        })
    }

    pub(super) fn latest_event_seq(&self) -> Result<i64> {
        self.run(true, |client| {
            Ok(client
                .query_one("SELECT COALESCE(MAX(seq), 0) FROM hub_events", &[])?
                .get(0))
        })
    }

    pub(super) fn events_after(&self, seq: i64, limit: usize) -> Result<Vec<HubEvent>> {
        self.run(true, |client| {
            let rows = client.query(
                "SELECT seq, id, at, kind, subject, data FROM hub_events
                 WHERE seq > $1 ORDER BY seq LIMIT $2",
                &[&seq, &event_limit(limit)],
            )?;
            Ok(rows
                .iter()
                .map(|row| HubEvent {
                    seq: row.get(0),
                    id: row.get(1),
                    at: row.get(2),
                    kind: row.get(3),
                    subject: row.get(4),
                    data: row.get(5),
                })
                .collect())
        })
    }
}
