use super::*;

const MAX_CHANGE_EVENTS_PER_SESSION: i64 = 100_000;
const MAX_CHANGE_ACTIONS_PER_WORK: i64 = 10_000;
const MAX_CHANGE_OPERATIONS_PER_WORK: i64 = 120_000;

const SHARED_BODY_COLUMNS: &str = "work,digest,size_bytes,session_id,generation,event_id,sequence,
    declared_token,declared_at,state,uploaded_at,expires_at,deleted_at,deleted_by,physical_deleted_at,
    author,delete_attempts";
/// Where a query that appends columns after `SHARED_BODY_COLUMNS` finds them.
const SHARED_BODY_COLUMN_COUNT: usize = 17;

fn shared_body_row(row: &rusqlite::Row<'_>) -> Result<SharedBodyRow> {
    Ok(SharedBodyRow {
        work: row.get(0)?,
        digest: row.get(1)?,
        size_bytes: row.get::<_, i64>(2)? as u64,
        session_id: row.get(3)?,
        generation: row.get(4)?,
        event_id: row.get(5)?,
        sequence: row.get::<_, i64>(6)? as u64,
        declared_token: row.get(7)?,
        declared_at: row.get(8)?,
        state: SharedBodyState::parse(&row.get::<_, String>(9)?)?,
        uploaded_at: row.get(10)?,
        expires_at: row.get(11)?,
        deleted_at: row.get(12)?,
        deleted_by: row.get(13)?,
        physical_deleted_at: row.get(14)?,
        author: row.get(15)?,
        delete_attempts: row.get(16)?,
    })
}

/// Records that an accepted event named a shared body for the human owning `token`. Each human's
/// declaration of a digest is its own row, and a later one must agree on size with the same
/// human's earlier one (never another's, which would leak that they declared it).
fn declare_shared_body(
    tx: &Transaction<'_>,
    batch: &CaptureBatchV1,
    token: &str,
    event: &CapturedEventV1,
    artifact: &ArtifactRefV1,
    now: i64,
) -> Result<()> {
    let size = artifact.size_bytes as i64;
    let declared: Option<i64> = tx
        .query_row(
            "SELECT size_bytes FROM hub_change_shared_bodies WHERE work=?1 AND digest=?2
               AND author=(SELECT owner FROM hub_agent_tokens WHERE id=?3)",
            params![batch.work_id, artifact.digest, token],
            |row| row.get(0),
        )
        .optional()?;
    if declared.is_some_and(|declared| declared != size) {
        return Err(HubError::Invalid(
            "shared body digest was already declared with a different size".into(),
        ));
    }
    tx.execute(
        "INSERT INTO hub_change_shared_bodies
         (work,digest,author,size_bytes,media,session_id,generation,event_id,sequence,
          declared_token,declared_at,state)
         VALUES (?1,?2,(SELECT owner FROM hub_agent_tokens WHERE id=?8),?3,'json',?4,?5,?6,?7,
                 ?8,?9,'declared')
         ON CONFLICT (work,digest,author) DO NOTHING",
        params![
            batch.work_id,
            artifact.digest,
            size,
            batch.session.session_id,
            batch.generation,
            event.event_id,
            event.sequence as i64,
            token,
            now
        ],
    )?;
    tx.execute(
        "INSERT INTO hub_change_conversation_occurrences
         (work,generation,session_id,event_id,sequence,digest,author)
         VALUES (?1,?2,?3,?4,?5,?6,(SELECT owner FROM hub_agent_tokens WHERE id=?7))",
        params![
            batch.work_id,
            batch.generation,
            batch.session.session_id,
            event.event_id,
            event.sequence as i64,
            artifact.digest,
            token
        ],
    )?;
    Ok(())
}

impl SqliteStore {
    pub(super) fn change_ingest(
        &self,
        token: &str,
        batch: &CaptureBatchV1,
        now: i64,
    ) -> Result<IngestReceiptV1> {
        batch.validate()?;
        let request = json_string(batch)?;
        let identity = json_string(&batch.session)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let item = scoped_work(&tx, &who, &batch.work_id, now)?
            .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
        if let Some((author, kind, retained, response)) = tx
            .query_row(
                "SELECT author_token,kind,request,response FROM hub_change_operations
                 WHERE work=?1 AND operation_id=?2",
                params![batch.work_id, batch.operation_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
        {
            if author == token && kind == "event_batch" && retained == request {
                let mut receipt: IngestReceiptV1 = json_value(&response)?;
                receipt.replayed = true;
                tx.commit()?;
                return Ok(receipt);
            }
            return Err(HubError::Invalid(
                "operation_id is already used by a different capture request".into(),
            ));
        }
        if !item.state.accepts_capture() || item.generation != batch.generation {
            return Err(HubError::Invalid(
                "capture work is no longer current".into(),
            ));
        }
        let participant = tx
            .query_row(
                "SELECT 1 FROM hub_work_participants
                 WHERE work=?1 AND token=?2 AND session=?3 AND generation=?4",
                params![
                    batch.work_id,
                    token,
                    batch.session.session_id,
                    batch.generation
                ],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !participant {
            return Err(HubError::Invalid(
                "capture session is not a current work participant".into(),
            ));
        }
        let existing = tx
            .query_row(
                "SELECT identity,event_count,watermark,start_count,start_sequence,end_count,
                        end_sequence
                 FROM hub_change_sessions
                 WHERE work=?1 AND generation=?2 AND session_id=?3",
                params![batch.work_id, batch.generation, batch.session.session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        (
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, Option<i64>>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, Option<i64>>(6)?,
                        ),
                    ))
                },
            )
            .optional()?;
        // Retained lifecycle counters, updated from this batch alone so ingest is O(batch).
        let (
            mut retained_events,
            mut retained_watermark,
            mut start_count,
            mut start_sequence,
            mut end_count,
            mut end_sequence,
        ) = (0_i64, 0_i64, 0_i64, None, 0_i64, None);
        if let Some((retained_identity, lifecycle)) = existing {
            if retained_identity != identity {
                return Err(HubError::Invalid(
                    "capture session identity or generation changed".into(),
                ));
            }
            (
                retained_events,
                retained_watermark,
                start_count,
                start_sequence,
                end_count,
                end_sequence,
            ) = lifecycle;
        } else {
            let first = batch.events[0].observed_at;
            tx.execute(
                "INSERT INTO hub_change_sessions
                 (work,session_id,generation,identity,watermark,event_count,gap_count,started,ended,
                  start_sequence,end_sequence,lifecycle_valid,first_observed_at,last_observed_at,updated_at)
                 VALUES (?1,?2,?3,?4,0,0,0,0,0,NULL,NULL,0,?5,?5,?6)",
                params![
                    batch.work_id,
                    batch.session.session_id,
                    batch.generation,
                    identity,
                    first,
                    now
                ],
            )?;
        }
        let mut accepted = 0_usize;
        let mut duplicate = 0_usize;
        let mut new_event_bytes = 0_i64;
        let mut watermark = 0_u64;
        let mut gap_count = 0_usize;
        let mut last_observed = 0_i64;
        for event in &batch.events {
            let encoded = json_string(event)?;
            if let Some((sequence, retained)) = tx
                .query_row(
                    "SELECT sequence,event FROM hub_change_events
                     WHERE work=?1 AND generation=?2 AND session_id=?3 AND event_id=?4",
                    params![
                        batch.work_id,
                        batch.generation,
                        batch.session.session_id,
                        event.event_id
                    ],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?
            {
                if sequence == event.sequence as i64 && retained == encoded {
                    duplicate += 1;
                    watermark = watermark.max(event.sequence);
                    continue;
                }
                return Err(HubError::Invalid(
                    "event_id is already used by different capture data".into(),
                ));
            }
            if tx
                .query_row(
                    "SELECT 1 FROM hub_change_events
                     WHERE work=?1 AND generation=?2 AND session_id=?3 AND sequence=?4",
                    params![
                        batch.work_id,
                        batch.generation,
                        batch.session.session_id,
                        event.sequence as i64
                    ],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
            {
                return Err(HubError::Invalid(
                    "capture sequence is already used by another event".into(),
                ));
            }
            tx.execute(
                "INSERT INTO hub_change_events
                 (work,generation,session_id,event_id,sequence,event,observed_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    batch.work_id,
                    batch.generation,
                    batch.session.session_id,
                    event.event_id,
                    event.sequence as i64,
                    encoded,
                    event.observed_at
                ],
            )?;
            if let Some(artifact) = event
                .artifact
                .as_ref()
                .filter(|artifact| artifact.retention == RetentionClassV1::SharedApproved)
            {
                declare_shared_body(&tx, batch, token, event, artifact, now)?;
            }
            accepted += 1;
            new_event_bytes = new_event_bytes
                .checked_add(work_payload_row_bytes(encoded.len())?)
                .ok_or_else(|| HubError::Invalid("change capture size is too large".into()))?;
            gap_count += usize::from(event.gap.is_some());
            watermark = watermark.max(event.sequence);
            last_observed = last_observed.max(event.observed_at);
            let sequence = event.sequence as i64;
            retained_events += 1;
            retained_watermark = retained_watermark.max(sequence);
            // A compaction restart continues the same session, not a second origin. A boundary
            // sequence is kept only while exactly one such event is retained.
            if event.kind == CapturedEventKindV1::SessionStarted
                && event.boundary.as_deref() != Some("compact")
            {
                start_count += 1;
                start_sequence = (start_count == 1).then_some(sequence);
            }
            if event.kind == CapturedEventKindV1::SessionEnded {
                end_count += 1;
                end_sequence = (end_count == 1).then_some(sequence);
            }
        }
        let lifecycle_valid = start_sequence == Some(1)
            && end_sequence == Some(retained_watermark)
            && retained_watermark > 1;
        tx.execute(
            "UPDATE hub_change_sessions SET
                 watermark=?4, event_count=?5,
                 gap_count=gap_count+?6, started=?7, ended=?8,
                 start_sequence=?9,end_sequence=?10,lifecycle_valid=?11,
                 last_observed_at=max(last_observed_at,?12), updated_at=?13,
                 start_count=?14, end_count=?15
             WHERE work=?1 AND generation=?2 AND session_id=?3",
            params![
                batch.work_id,
                batch.generation,
                batch.session.session_id,
                retained_watermark,
                retained_events,
                gap_count as i64,
                start_sequence.is_some(),
                end_sequence.is_some(),
                start_sequence,
                end_sequence,
                lifecycle_valid,
                last_observed,
                now,
                start_count,
                end_count
            ],
        )?;
        let retained_operations: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_change_operations WHERE work=?1",
            [batch.work_id.as_str()],
            |row| row.get(0),
        )?;
        if retained_events > MAX_CHANGE_EVENTS_PER_SESSION
            || retained_operations >= MAX_CHANGE_OPERATIONS_PER_WORK
        {
            return Err(who.capacity(CapacityLimit::ChangeRecords));
        }
        let capture_bytes = work_payload_row_bytes(request.len())?
            .checked_add(new_event_bytes)
            .ok_or_else(|| HubError::Invalid("change capture size is too large".into()))?;
        adjust_work_payload_capacity(&tx, &who, capture_bytes, now)?;
        let receipt = IngestReceiptV1 {
            work_id: batch.work_id.clone(),
            operation_id: batch.operation_id.clone(),
            accepted,
            duplicate,
            watermark: retained_watermark as u64,
            replayed: false,
        };
        tx.execute(
            "INSERT INTO hub_change_operations
             (work,operation_id,author_token,kind,request,response,received_at)
             VALUES (?1,?2,?3,'event_batch',?4,?5,?6)",
            params![
                batch.work_id,
                batch.operation_id,
                token,
                request,
                json_string(&receipt)?,
                now
            ],
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(super) fn shared_body_lookup(
        &self,
        token: &str,
        work_id: &str,
        digest: &str,
        now: i64,
    ) -> Result<Option<SharedBodyAccess>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        if scoped_work(&tx, &who, work_id, now)?.is_none() {
            return Ok(None);
        }
        let rows = tx
            .prepare(&format!(
                "SELECT {SHARED_BODY_COLUMNS} FROM hub_change_shared_bodies
                 WHERE work=?1 AND digest=?2 ORDER BY declared_at,author"
            ))?
            .query_map(params![work_id, digest], |row| Ok(shared_body_row(row)))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(SharedBodyAccess {
            rows,
            caller: who.owner.id,
        }))
    }

    pub(super) fn shared_bodies_own(
        &self,
        token: &str,
        work_id: &str,
        digests: &[String],
        now: i64,
    ) -> Result<Option<Vec<SharedBodyRow>>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        if scoped_work(&tx, &who, work_id, now)?.is_none() {
            return Ok(None);
        }
        let mut statement = tx.prepare(&format!(
            "SELECT {SHARED_BODY_COLUMNS} FROM hub_change_shared_bodies
             WHERE work=?1 AND digest=?2 AND author=?3"
        ))?;
        let mut rows = Vec::new();
        for digest in digests {
            if let Some(row) = statement
                .query_row(params![work_id, digest, who.owner.id], |row| {
                    Ok(shared_body_row(row))
                })
                .optional()?
            {
                rows.push(row?);
            }
        }
        drop(statement);
        Ok(Some(rows))
    }

    pub(super) fn shared_conversation_page(
        &self,
        token: &str,
        work_id: &str,
        cursor: Option<&str>,
        audience: ConversationAudience,
        now: i64,
    ) -> Result<Option<Vec<ConversationEntryV1>>> {
        let after = cursor.map(parse_conversation_cursor).transpose()?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        if scoped_work(&tx, &who, work_id, now)?.is_none() {
            return Ok(None);
        }
        let opt_out_prefix = (audience == ConversationAudience::Sharing
            && who.repository_id.is_some())
        .then_some(crate::hub::conversation_sharing::OPT_OUT_KEY_PREFIX);
        let opt_out_scope = who
            .repository_id
            .map(|id| crate::hub::store::repository_scope(&who.owner.identity.host, "", Some(id)));
        let mut statement = tx.prepare(
            "WITH page AS (
                 SELECT o.work,b.digest,b.size_bytes,o.session_id,o.generation,o.event_id,o.sequence,
                    b.declared_token,b.declared_at,b.state,b.uploaded_at,b.expires_at,b.deleted_at,
                    b.deleted_by,b.physical_deleted_at,b.author,b.delete_attempts FROM hub_change_conversation_occurrences o
                 JOIN hub_change_shared_bodies b ON b.work=o.work AND b.digest=o.digest AND b.author=o.author
                 WHERE o.work=?1 AND (?2 IS NULL OR (o.session_id,o.generation,o.sequence,o.digest) > (?2,?10,?3,?4))
                   AND (o.event_id NOT LIKE 'evt:history:%' OR NOT EXISTS (
                       SELECT 1 FROM hub_change_conversation_occurrences earlier
                       WHERE earlier.work=o.work AND earlier.session_id=o.session_id
                         AND earlier.event_id=o.event_id AND earlier.author=o.author
                         AND earlier.digest=o.digest AND earlier.generation<o.generation))
                   AND (?6 OR b.author=?7 OR (?8 IS NOT NULL AND NOT EXISTS (
                        SELECT 1 FROM hub_settings o
                         WHERE o.key = ?8 || b.author || ':' || ?9 AND o.value <> '0')))
                 ORDER BY o.session_id,o.generation,o.sequence,o.digest LIMIT ?5)
             SELECT page.*, e.event, e.observed_at, s.identity FROM page
             JOIN hub_change_events e ON e.work=page.work AND e.generation=page.generation
               AND e.session_id=page.session_id AND e.event_id=page.event_id
             JOIN hub_change_sessions s ON s.work=page.work AND s.generation=page.generation
               AND s.session_id=page.session_id
             ORDER BY page.session_id,page.generation,page.sequence,page.digest"
        )?;
        let entries = statement
            .query_map(
                params![
                    work_id,
                    after.as_ref().map(|after| after.0.as_str()),
                    after.as_ref().map(|after| after.2 as i64),
                    after.as_ref().map(|after| after.3.as_str()),
                    MAX_CONVERSATION_PAGE_ENTRIES as i64 + 1,
                    audience == ConversationAudience::Everyone,
                    who.owner.id,
                    // Set only for readers of a sharing repository: an author who opted out is
                    // left out, with what they shared before.
                    opt_out_prefix,
                    opt_out_scope,
                    after.as_ref().map(|after| after.1)
                ],
                |row| {
                    Ok((
                        shared_body_row(row),
                        row.get::<_, String>(SHARED_BODY_COLUMN_COUNT)?,
                        row.get::<_, i64>(SHARED_BODY_COLUMN_COUNT + 1)?,
                        row.get::<_, String>(SHARED_BODY_COLUMN_COUNT + 2)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(|(body, event, observed_at, session)| {
                body?.conversation_entry(&event, &session, observed_at, now)
            })
            .collect::<Result<Vec<_>>>()?;
        drop(statement);
        Ok(Some(entries))
    }

    pub(super) fn shared_body_mark_available(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        now: i64,
        retention_seconds: i64,
    ) -> Result<Option<SharedBodyState>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE hub_change_shared_bodies
             SET state='available', uploaded_at=?4, expires_at=?4+?5
             WHERE work=?1 AND digest=?2 AND author=?3 AND state='declared'",
            params![work_id, digest, author, now, retention_seconds],
        )?;
        let state = tx
            .query_row(
                "SELECT state FROM hub_change_shared_bodies
                 WHERE work=?1 AND digest=?2 AND author=?3",
                params![work_id, digest, author],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|state| SharedBodyState::parse(&state))
            .transpose()?;
        tx.commit()?;
        Ok(state)
    }

    pub(super) fn shared_body_tombstone(
        &self,
        work_id: &str,
        digest: &str,
        author: Option<&str>,
        actor: &str,
        now: i64,
    ) -> Result<Vec<SharedBodyRow>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE hub_change_shared_bodies
             SET state='deleted', deleted_at=?4, deleted_by=?5
             WHERE work=?1 AND digest=?2 AND (?3 IS NULL OR author=?3) AND state<>'deleted'",
            params![work_id, digest, author, now, actor],
        )?;
        let rows = tx
            .prepare(&format!(
                "SELECT {SHARED_BODY_COLUMNS} FROM hub_change_shared_bodies
                 WHERE work=?1 AND digest=?2 AND (?3 IS NULL OR author=?3) ORDER BY author"
            ))?
            .query_map(params![work_id, digest, author], |row| {
                Ok(shared_body_row(row))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(rows)
    }

    pub(super) fn shared_bodies_expire(
        &self,
        now: i64,
        limit: usize,
        retention_seconds: i64,
    ) -> Result<Vec<SharedBodyRow>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = {
            let mut statement = tx.prepare(&format!(
                "UPDATE hub_change_shared_bodies SET state='expired',
                     expires_at=COALESCE(expires_at,declared_at+?3)
                 WHERE (work,digest,author) IN (
                     SELECT work,digest,author FROM hub_change_shared_bodies
                     WHERE (state='available' AND expires_at<=?1)
                        OR (state='declared' AND COALESCE(expires_at,declared_at+?3)<=?1)
                     ORDER BY COALESCE(expires_at,declared_at+?3),work,digest,author LIMIT ?2)
                 RETURNING {SHARED_BODY_COLUMNS}"
            ))?;
            statement
                .query_map(params![now, limit as i64, retention_seconds], |row| {
                    Ok(shared_body_row(row))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
                .into_iter()
                .collect::<Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(rows)
    }

    pub(super) fn shared_body_demote_available(
        &self,
        work_id: &str,
        digest: &str,
        author: Option<&str>,
    ) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE hub_change_shared_bodies SET state='declared'
             WHERE work=?1 AND digest=?2 AND (?3 IS NULL OR author=?3) AND state='available'",
            params![work_id, digest, author],
        )?)
    }

    pub(super) fn shared_bodies_pending_physical_delete(
        &self,
        now: i64,
        limit: usize,
    ) -> Result<Vec<SharedBodyRow>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "SELECT {SHARED_BODY_COLUMNS} FROM hub_change_shared_bodies
             WHERE state IN ('expired','deleted') AND physical_deleted_at IS NULL
               AND (next_delete_at IS NULL OR next_delete_at<=?1)
             ORDER BY COALESCE(deleted_at,expires_at),work,digest,author LIMIT ?2"
        ))?;
        statement
            .query_map(params![now, limit as i64], |row| Ok(shared_body_row(row)))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .collect()
    }

    pub(super) fn shared_body_object_in_use(&self, work_id: &str, digest: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM hub_change_shared_bodies
                 WHERE work=?1 AND digest=?2 AND state='available')",
            params![work_id, digest],
            |row| row.get(0),
        )?)
    }

    pub(super) fn shared_body_mark_physically_deleted(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        now: i64,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE hub_change_shared_bodies SET physical_deleted_at=?4, next_delete_at=NULL
             WHERE work=?1 AND digest=?2 AND author=?3 AND state IN ('expired','deleted')
               AND physical_deleted_at IS NULL",
            params![work_id, digest, author, now],
        )?;
        Ok(())
    }

    pub(super) fn shared_body_delete_failed(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        retry_at: i64,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE hub_change_shared_bodies
             SET physical_deleted_at=NULL, delete_attempts=delete_attempts+1, next_delete_at=?4
             WHERE work=?1 AND digest=?2 AND author=?3 AND state IN ('expired','deleted')",
            params![work_id, digest, author, retry_at],
        )?;
        Ok(())
    }

    pub(super) fn change_action_start(
        &self,
        token: &str,
        start: &ActionStartV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        start.validate()?;
        let request = json_string(start)?;
        if start.started_at > now.saturating_add(300) {
            return Err(HubError::Invalid(
                "action start time is too far in the future".into(),
            ));
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let item = scoped_work(&tx, &who, &start.work_id, now)?
            .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
        if let Some((author, kind, retained, response)) = tx
            .query_row(
                "SELECT author_token,kind,request,response FROM hub_change_operations
                 WHERE work=?1 AND operation_id=?2",
                params![start.work_id, start.operation_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
        {
            if author == token && kind == "action_start" && retained == request {
                let mut receipt: ActionMutationReceiptV1 = json_value(&response)?;
                receipt.replayed = true;
                tx.commit()?;
                return Ok(receipt);
            }
            return Err(HubError::Invalid(
                "operation_id is already used by a different action request".into(),
            ));
        }
        if !item.state.accepts_capture() || item.generation != start.generation {
            return Err(HubError::Invalid("action work is no longer current".into()));
        }
        if start.source.repository() != who.repository {
            return Err(HubError::Invalid(
                "action source belongs to another repository".into(),
            ));
        }
        if tx
            .query_row(
                "SELECT 1 FROM hub_work_participants
                 WHERE work=?1 AND token=?2 AND session=?3 AND generation=?4",
                params![start.work_id, token, start.session_id, start.generation],
                |_| Ok(()),
            )
            .optional()?
            .is_none()
        {
            return Err(HubError::Invalid(
                "action session is not a current work participant".into(),
            ));
        }
        let action_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_change_actions WHERE work=?1",
            [start.work_id.as_str()],
            |row| row.get(0),
        )?;
        let operation_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_change_operations WHERE work=?1",
            [start.work_id.as_str()],
            |row| row.get(0),
        )?;
        if action_count >= MAX_CHANGE_ACTIONS_PER_WORK
            || operation_count >= MAX_CHANGE_OPERATIONS_PER_WORK
        {
            return Err(who.capacity(CapacityLimit::ChangeRecords));
        }
        adjust_work_payload_capacity(
            &tx,
            &who,
            work_payload_row_bytes(request.len())?
                .checked_mul(2)
                .ok_or_else(|| HubError::Invalid("change capture size is too large".into()))?,
            now,
        )?;
        let received_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(received_order),0)+1 FROM hub_change_actions WHERE work=?1",
            [start.work_id.as_str()],
            |row| row.get(0),
        )?;
        let source_id = start.source.stable_id()?;
        tx.execute(
            "INSERT INTO hub_change_actions
             (work,action_id,generation,session_id,author_token,source_id,source_kind,start_request,
              started_at,received_at,received_order,updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?10)",
            params![
                start.work_id,
                start.action_id,
                start.generation,
                start.session_id,
                token,
                source_id,
                enum_name(&start.source.kind())?,
                request,
                start.started_at,
                now,
                received_order
            ],
        )
        .map_err(|error| match error {
            rusqlite::Error::SqliteFailure(ref failure, _)
                if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                HubError::Invalid("action_id is already used".into())
            }
            error => error.into(),
        })?;
        let receipt = ActionMutationReceiptV1 {
            work_id: start.work_id.clone(),
            operation_id: start.operation_id.clone(),
            action_id: start.action_id.clone(),
            replayed: false,
        };
        tx.execute("INSERT INTO hub_change_operations (work,operation_id,author_token,kind,request,response,received_at) VALUES (?1,?2,?3,'action_start',?4,?5,?6)",params![start.work_id,start.operation_id,token,request,json_string(&receipt)?,now])?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(super) fn change_action_finish(
        &self,
        token: &str,
        finish: &ActionFinishV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        finish.validate()?;
        if finish.assurance != crate::change_record::AssuranceBasisV1::CallerAsserted {
            return Err(HubError::Invalid(
                "agent capture can only record caller_asserted assurance".into(),
            ));
        }
        let request = json_string(finish)?;
        if finish.finished_at > now.saturating_add(300) {
            return Err(HubError::Invalid(
                "action finish time is too far in the future".into(),
            ));
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let item = scoped_work(&tx, &who, &finish.work_id, now)?
            .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
        if let Some((author,kind,retained,response))=tx.query_row("SELECT author_token,kind,request,response FROM hub_change_operations WHERE work=?1 AND operation_id=?2",params![finish.work_id,finish.operation_id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))).optional()? {
            if author==token&&kind=="action_finish"&&retained==request { let mut receipt:ActionMutationReceiptV1=json_value(&response)?;receipt.replayed=true;tx.commit()?;return Ok(receipt); }
            return Err(HubError::Invalid("operation_id is already used by a different action request".into()));
        }
        if !item.state.accepts_capture() || item.generation != finish.generation {
            return Err(HubError::Invalid("action work is no longer current".into()));
        }
        let (author,generation,started_at,already,start_request):(String,i64,i64,Option<String>,String)=tx.query_row("SELECT author_token,generation,started_at,finish_request,start_request FROM hub_change_actions WHERE work=?1 AND action_id=?2",params![finish.work_id,finish.action_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?.ok_or_else(||HubError::Invalid("unknown action".into()))?;
        if author != token || generation != finish.generation {
            return Err(HubError::Invalid(
                "action finish author or generation changed".into(),
            ));
        }
        let retained_start: ActionStartV1 = json_value(&start_request)?;
        if retained_start.kind == crate::change_record::ActionKindV1::Execution
            && finish.result != crate::change_record::CheckResultV1::Unknown
        {
            return Err(HubError::Invalid(
                "execution actions cannot assert verification results".into(),
            ));
        }
        if retained_start.kind == crate::change_record::ActionKindV1::Verification
            && retained_start.recipe_provenance
                != crate::change_record::RecipeProvenanceV1::ConfiguredExactMatch
            && matches!(
                finish.result,
                crate::change_record::CheckResultV1::Passed
                    | crate::change_record::CheckResultV1::Failed
            )
        {
            return Err(HubError::Invalid(
                "verification result requires an exact configured recipe".into(),
            ));
        }
        if already.is_some() {
            return Err(HubError::Invalid("action is already finished".into()));
        }
        if finish.finished_at < started_at {
            return Err(HubError::Invalid("action finish precedes its start".into()));
        }
        let operation_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_change_operations WHERE work=?1",
            [finish.work_id.as_str()],
            |row| row.get(0),
        )?;
        if operation_count >= MAX_CHANGE_OPERATIONS_PER_WORK {
            return Err(who.capacity(CapacityLimit::ChangeRecords));
        }
        adjust_work_payload_capacity(
            &tx,
            &who,
            work_payload_row_bytes(request.len())?
                .checked_mul(2)
                .ok_or_else(|| HubError::Invalid("change capture size is too large".into()))?,
            now,
        )?;
        tx.execute("UPDATE hub_change_actions SET finish_request=?3,finished_at=?4,updated_at=?5 WHERE work=?1 AND action_id=?2",params![finish.work_id,finish.action_id,request,finish.finished_at,now])?;
        let receipt = ActionMutationReceiptV1 {
            work_id: finish.work_id.clone(),
            operation_id: finish.operation_id.clone(),
            action_id: finish.action_id.clone(),
            replayed: false,
        };
        tx.execute("INSERT INTO hub_change_operations (work,operation_id,author_token,kind,request,response,received_at) VALUES (?1,?2,?3,'action_finish',?4,?5,?6)",params![finish.work_id,finish.operation_id,token,request,json_string(&receipt)?,now])?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(super) fn change_record(
        &self,
        token: &str,
        work_id: &str,
        now: i64,
    ) -> Result<Option<ChangeRecordSummaryV1>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = work_who(&tx, token, now)?;
        let Some(item) = scoped_work(&tx, &who, work_id, now)? else {
            tx.commit()?;
            return Ok(None);
        };
        let (count, gaps, complete): (i64, i64, i64) = tx.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(gap_count + CASE WHEN watermark > event_count THEN watermark-event_count ELSE 0 END),0),
                    COALESCE(SUM(CASE WHEN lifecycle_valid=1 AND start_sequence=1
                        AND end_sequence=watermark THEN 1 ELSE 0 END),0)
             FROM hub_change_sessions WHERE work=?1 AND generation=?2",
            params![work_id, item.generation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let setup_observations: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_change_events
             WHERE work=?1 AND generation=?2 AND json_type(event,'$.setup') IS NOT NULL",
            params![work_id, item.generation],
            |row| row.get(0),
        )?;
        let (setups, setups_omitted) = {
            let mut statement = tx.prepare(
                "WITH latest AS (
                    SELECT session_id,
                           json_extract(event,'$.setup.model') AS model,
                           json_extract(event,'$.setup.permission_mode') AS permission_mode,
                           json_extract(event,'$.setup.effort') AS effort,
                           ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY sequence DESC) AS rank
                    FROM hub_change_events
                    WHERE work=?1 AND generation=?2 AND json_type(event,'$.setup') IS NOT NULL
                ), picked AS (
                    SELECT latest.*, COUNT(*) OVER () AS total FROM latest WHERE rank=1
                )
                SELECT picked.session_id, json_extract(s.identity,'$.parent_session_id'),
                       picked.model, picked.permission_mode, picked.effort, picked.total
                FROM picked JOIN hub_change_sessions s
                  ON s.work=?1 AND s.generation=?2 AND s.session_id=picked.session_id
                ORDER BY picked.session_id LIMIT ?3",
            )?;
            let mut total = 0_i64;
            let setups = statement
                .query_map(
                    params![
                        work_id,
                        item.generation,
                        MAX_PROJECTED_SESSION_SETUPS as i64
                    ],
                    |row| {
                        total = row.get(5)?;
                        Ok(SessionSetupV1 {
                            session_id: row.get(0)?,
                            parent_session_id: row.get(1)?,
                            model: row.get(2)?,
                            permission_mode: row.get(3)?,
                            effort: row.get(4)?,
                        })
                    },
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let omitted = (total as u64).saturating_sub(setups.len() as u64);
            (setups, omitted)
        };
        let usage_observations: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_work_model_usage WHERE work=?1 AND generation=?2",
            params![work_id, item.generation],
            |row| row.get(0),
        )?;
        let action=tx.query_row("WITH scoped AS (
                SELECT a.*,
                    COALESCE(CAST(json_extract(a.start_request,'$.observed_order') AS INTEGER),0) AS observed_order,
                    json_extract(a.start_request,'$.observation_scope_id') AS observation_scope_id,
                    COALESCE(json_extract(a.start_request,'$.observation_scope_id'),a.action_id) AS scope_key
                FROM hub_change_actions a WHERE a.work=?1 AND a.generation=?2
            ), scope_state AS (
                SELECT scoped.*,
                    MIN(CASE WHEN observation_scope_id IS NOT NULL AND observed_order>0 THEN 1 ELSE 0 END)
                        OVER (PARTITION BY scope_key,session_id) AS all_ordered
                FROM scoped
            ), ranked AS (
                SELECT scope_state.*,
                    ROW_NUMBER() OVER (PARTITION BY scope_key,session_id ORDER BY
                        CASE WHEN all_ordered=1 THEN observed_order ELSE received_order END DESC,
                        received_order DESC) AS scope_rank
                FROM scope_state
            )
            SELECT start_request,finish_request,source_id,author_token FROM ranked
            WHERE scope_rank=1 ORDER BY received_order DESC LIMIT 1",params![work_id,item.generation],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))).optional()?.map(|(start,finish,source_id,author_token)| -> Result<StoredActionV1> {Ok(StoredActionV1{start:json_value(&start)?,finish:finish.map(|value|json_value(&value)).transpose()?,source_id,author_token})}).transpose()?;
        let decision = tx
            .query_row(
                "SELECT event_seq,snapshot FROM hub_work_versions
                 WHERE work=?1 AND json_extract(snapshot,'$.current.kind')='decision'
                 ORDER BY event_seq DESC LIMIT 1",
                [work_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .map(|(event_seq, snapshot)| -> Result<StoredDecisionV1> {
                let retained: WorkItem = json_value(&snapshot)?;
                Ok(StoredDecisionV1 {
                    event_seq,
                    checkpoint: retained.current.ok_or_else(|| {
                        HubError::Unavailable("retained decision checkpoint is missing".into())
                    })?,
                })
            })
            .transpose()?;
        let summary = project_change_record(
            &item,
            SessionStatsV1 {
                count: count as usize,
                gap_count: gaps as usize,
                complete_count: complete as usize,
                setup_observation_count: setup_observations as usize,
                usage_observation_count: usage_observations as usize,
                setups,
                setups_omitted,
            },
            action,
            decision,
            now,
            crate::hub::viewer::Viewer(&who.owner.id),
        );
        tx.commit()?;
        Ok(Some(summary))
    }
}
