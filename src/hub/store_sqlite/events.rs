use super::*;

pub(super) fn append(tx: &Transaction<'_>, event: &Event) -> Result<i64> {
    tx.prepare_cached(
        "INSERT INTO hub_events (id, at, kind, subject, data) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        event.id,
        event.at,
        event.kind,
        event.subject,
        event.data
    ])?;
    Ok(tx.last_insert_rowid())
}

impl SqliteStore {
    pub(super) fn notices_after(
        &self,
        token: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<HubEvent>> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT seq, id, at, kind, subject, data FROM hub_events
             WHERE seq > ?2 AND kind IN ('intent_notice', 'pr_notice')
               AND (subject IN (SELECT id FROM hub_intents WHERE token = ?1)
                    OR subject IN (SELECT id FROM hub_work_items WHERE lead_token = ?1))
             ORDER BY seq LIMIT ?3",
        )?;
        let events = statement
            .query_map(params![token, after, event_limit(limit)], |row| {
                Ok(HubEvent {
                    seq: row.get(0)?,
                    id: row.get(1)?,
                    at: row.get(2)?,
                    kind: row.get(3)?,
                    subject: row.get(4)?,
                    data: row.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(events)
    }

    pub(super) fn repository_events(
        &self,
        who: &Principal,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<ActivityEvent>> {
        let conn = self.conn();
        // Driven from the subject index: the scope's token and intent ids, not every event.
        let mut statement = conn.prepare(&format!(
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
             AND (?6 IS NULL OR e.seq < ?6)
             ORDER BY e.seq DESC LIMIT ?5"
        ))?;
        let events = statement
            .query_map(
                params![
                    who.repository,
                    who.repository_id,
                    who.owner.identity.host,
                    who.owner.identity.provider,
                    event_limit(limit),
                    before
                ],
                |row| {
                    Ok(ActivityEvent {
                        event: HubEvent {
                            seq: row.get(0)?,
                            id: row.get(1)?,
                            at: row.get(2)?,
                            kind: row.get(3)?,
                            subject: row.get(4)?,
                            data: row.get(5)?,
                        },
                        token: row.get(6)?,
                        agent: row.get(7)?,
                        owner: row.get(8)?,
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(events)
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
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for event in &events {
            append(&tx, event)?;
        }
        Ok(tx.commit()?)
    }

    pub(super) fn latest_event_seq(&self) -> Result<i64> {
        Ok(self
            .conn()
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM hub_events", [], |row| {
                row.get(0)
            })?)
    }

    pub(super) fn events_after(&self, seq: i64, limit: usize) -> Result<Vec<HubEvent>> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT seq, id, at, kind, subject, data FROM hub_events
             WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        )?;
        let events = statement
            .query_map(params![seq, event_limit(limit)], |row| {
                Ok(HubEvent {
                    seq: row.get(0)?,
                    id: row.get(1)?,
                    at: row.get(2)?,
                    kind: row.get(3)?,
                    subject: row.get(4)?,
                    data: row.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(events)
    }
}
