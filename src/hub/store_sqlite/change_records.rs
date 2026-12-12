use super::*;
use crate::hub::change_record::{
    self, MAX_CHANGE_OPERATIONS_PER_WORK, SHARED_BODY_COLUMN_COUNT, SessionLifecycle,
    StoredChangeOp,
};
use crate::hub::store_sql::{self, SHARED_BODY_COLUMNS, SqlDialect};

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

fn stored_change_op(
    tx: &Transaction<'_>,
    work_id: &str,
    operation_id: &str,
) -> Result<Option<StoredChangeOp>> {
    Ok(tx
        .query_row(
            &store_sql::sqlite(store_sql::CHANGE_OP_SELECT),
            params![work_id, operation_id],
            |row| {
                Ok(StoredChangeOp {
                    author_token: row.get(0)?,
                    kind: row.get(1)?,
                    request: row.get(2)?,
                    response: row.get(3)?,
                })
            },
        )
        .optional()?)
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
            &store_sql::sqlite(store_sql::CHANGE_SHARED_BODY_SIZE_SELECT),
            params![batch.work_id, artifact.digest, token],
            |row| row.get(0),
        )
        .optional()?;
    change_record::check_shared_body_size(declared, size)?;
    tx.execute(
        &store_sql::sqlite(store_sql::CHANGE_SHARED_BODY_DECLARE),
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
        &store_sql::sqlite(store_sql::CHANGE_CONVERSATION_OCCURRENCE_INSERT),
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
        if let Some(op) = stored_change_op(&tx, &batch.work_id, &batch.operation_id)? {
            let receipt = change_record::replay_ingest_op(&op, token, &request)?;
            tx.commit()?;
            return Ok(receipt);
        }
        let mcp_terminal_lead =
            change_record::allows_mcp_terminal_turn_summary(&item, token, batch);
        if (!item.state.accepts_capture() && !mcp_terminal_lead)
            || item.generation != batch.generation
        {
            return Err(HubError::Invalid(
                "capture work is no longer current".into(),
            ));
        }
        if !mcp_terminal_lead {
            let participant = tx
                .query_row(
                    &store_sql::sqlite(store_sql::WORK_PARTICIPANT_EXISTS),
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
        }
        let existing = tx
            .query_row(
                &store_sql::change_session_select(SqlDialect::Sqlite),
                params![batch.work_id, batch.generation, batch.session.session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        SessionLifecycle {
                            retained_events: row.get(1)?,
                            retained_watermark: row.get(2)?,
                            start_count: row.get(3)?,
                            start_sequence: row.get(4)?,
                            end_count: row.get(5)?,
                            end_sequence: row.get(6)?,
                        },
                    ))
                },
            )
            .optional()?;
        // Retained lifecycle counters, updated from this batch alone so ingest is O(batch).
        let mut lifecycle = if let Some((retained_identity, retained)) = existing {
            if retained_identity != identity {
                return Err(HubError::Invalid(
                    "capture session identity or generation changed".into(),
                ));
            }
            retained
        } else {
            let first = batch.events[0].observed_at;
            tx.execute(
                &store_sql::change_session_insert(SqlDialect::Sqlite),
                params![
                    batch.work_id,
                    batch.session.session_id,
                    batch.generation,
                    identity,
                    first,
                    now
                ],
            )?;
            SessionLifecycle::default()
        };
        let mut accepted = 0_usize;
        let mut duplicate = 0_usize;
        let mut new_event_bytes = 0_i64;
        let mut gap_count = 0_usize;
        let mut last_observed = 0_i64;
        let by_id_sql = store_sql::sqlite(store_sql::CHANGE_EVENT_BY_ID_SELECT);
        let by_seq_sql = store_sql::sqlite(store_sql::CHANGE_EVENT_BY_SEQ_EXISTS);
        let insert_sql = store_sql::sqlite(store_sql::CHANGE_EVENT_INSERT);
        for event in &batch.events {
            let encoded = json_string(event)?;
            if let Some((sequence, retained)) = tx
                .query_row(
                    &by_id_sql,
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
                change_record::check_existing_event(sequence, &retained, event, &encoded)?;
                duplicate += 1;
                continue;
            }
            if tx
                .query_row(
                    &by_seq_sql,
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
                &insert_sql,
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
            last_observed = last_observed.max(event.observed_at);
            lifecycle.record_event(event);
        }
        tx.execute(
            &store_sql::change_session_update(SqlDialect::Sqlite),
            params![
                batch.work_id,
                batch.generation,
                batch.session.session_id,
                lifecycle.retained_watermark,
                lifecycle.retained_events,
                gap_count as i64,
                lifecycle.start_sequence.is_some(),
                lifecycle.end_sequence.is_some(),
                lifecycle.start_sequence,
                lifecycle.end_sequence,
                lifecycle.lifecycle_valid(),
                last_observed,
                now,
                lifecycle.start_count,
                lifecycle.end_count
            ],
        )?;
        let retained_operations: i64 = tx.query_row(
            &store_sql::change_operations_count(SqlDialect::Sqlite),
            [batch.work_id.as_str()],
            |row| row.get(0),
        )?;
        change_record::check_ingest_capacity(&who, lifecycle.retained_events, retained_operations)?;
        let capture_bytes = change_record::ingest_capture_bytes(request.len(), new_event_bytes)?;
        adjust_work_payload_capacity(&tx, &who, capture_bytes, now)?;
        let receipt = IngestReceiptV1 {
            work_id: batch.work_id.clone(),
            operation_id: batch.operation_id.clone(),
            accepted,
            duplicate,
            watermark: lifecycle.retained_watermark as u64,
            replayed: false,
        };
        tx.execute(
            &store_sql::sqlite(store_sql::CHANGE_OP_INSERT),
            params![
                batch.work_id,
                batch.operation_id,
                token,
                "event_batch",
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
            .prepare(&store_sql::sqlite(store_sql::CHANGE_SHARED_BODY_LOOKUP))?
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
        let expires = now.saturating_add(retention_seconds);
        tx.execute(
            &store_sql::sqlite(store_sql::CHANGE_SHARED_BODY_MARK_AVAILABLE),
            params![work_id, digest, author, now, expires],
        )?;
        let state = tx
            .query_row(
                &store_sql::sqlite(store_sql::CHANGE_SHARED_BODY_STATE_SELECT),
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
            &store_sql::change_shared_body_tombstone_update(SqlDialect::Sqlite),
            params![work_id, digest, author, now, actor],
        )?;
        let rows = tx
            .prepare(&store_sql::change_shared_body_tombstone_select(
                SqlDialect::Sqlite,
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
            &store_sql::change_shared_body_demote_available(SqlDialect::Sqlite),
            params![work_id, digest, author],
        )?)
    }

    pub(super) fn shared_bodies_pending_physical_delete(
        &self,
        now: i64,
        limit: usize,
    ) -> Result<Vec<SharedBodyRow>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&store_sql::sqlite(
            store_sql::CHANGE_SHARED_BODY_PENDING_DELETE,
        ))?;
        statement
            .query_map(params![now, limit as i64], |row| Ok(shared_body_row(row)))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .collect()
    }

    pub(super) fn shared_body_object_in_use(&self, work_id: &str, digest: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            &store_sql::sqlite(store_sql::CHANGE_SHARED_BODY_OBJECT_IN_USE),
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
            &store_sql::sqlite(store_sql::CHANGE_SHARED_BODY_MARK_PHYSICALLY_DELETED),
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
            &store_sql::sqlite(store_sql::CHANGE_SHARED_BODY_DELETE_FAILED),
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
        let request = change_record::validate_action_start(start, now)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let item = scoped_work(&tx, &who, &start.work_id, now)?
            .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
        if let Some(op) = stored_change_op(&tx, &start.work_id, &start.operation_id)? {
            let receipt = change_record::replay_action_op(&op, token, "action_start", &request)?;
            tx.commit()?;
            return Ok(receipt);
        }
        change_record::check_action_start_scope(&who, &item, start)?;
        if tx
            .query_row(
                &store_sql::sqlite(store_sql::WORK_PARTICIPANT_EXISTS),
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
            &store_sql::change_actions_count(SqlDialect::Sqlite),
            [start.work_id.as_str()],
            |row| row.get(0),
        )?;
        let operation_count: i64 = tx.query_row(
            &store_sql::change_operations_count(SqlDialect::Sqlite),
            [start.work_id.as_str()],
            |row| row.get(0),
        )?;
        change_record::check_action_start_capacity(&who, action_count, operation_count)?;
        adjust_work_payload_capacity(
            &tx,
            &who,
            change_record::action_capture_bytes(request.len())?,
            now,
        )?;
        let received_order: i64 = tx.query_row(
            &store_sql::sqlite(store_sql::CHANGE_ACTION_NEXT_ORDER),
            [start.work_id.as_str()],
            |row| row.get(0),
        )?;
        let source_id = start.source.stable_id()?;
        tx.execute(
            &store_sql::sqlite(store_sql::CHANGE_ACTION_INSERT),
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
        tx.execute(
            &store_sql::sqlite(store_sql::CHANGE_OP_INSERT),
            params![
                start.work_id,
                start.operation_id,
                token,
                "action_start",
                request,
                json_string(&receipt)?,
                now
            ],
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(super) fn change_action_finish(
        &self,
        token: &str,
        finish: &ActionFinishV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        let request = change_record::validate_action_finish(finish, now)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let who = work_who(&tx, token, now)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        let item = scoped_work(&tx, &who, &finish.work_id, now)?
            .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
        if let Some(op) = stored_change_op(&tx, &finish.work_id, &finish.operation_id)? {
            let receipt = change_record::replay_action_op(&op, token, "action_finish", &request)?;
            tx.commit()?;
            return Ok(receipt);
        }
        if !item.state.accepts_capture() || item.generation != finish.generation {
            return Err(HubError::Invalid("action work is no longer current".into()));
        }
        let (author, generation, started_at, already, start_request): (
            String,
            i64,
            i64,
            Option<String>,
            String,
        ) = tx
            .query_row(
                &store_sql::change_action_select_for_finish(SqlDialect::Sqlite),
                params![finish.work_id, finish.action_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
            .ok_or_else(|| HubError::Invalid("unknown action".into()))?;
        change_record::check_action_finish_state(
            token,
            finish,
            &author,
            generation,
            started_at,
            already.is_some(),
            &start_request,
        )?;
        let operation_count: i64 = tx.query_row(
            &store_sql::change_operations_count(SqlDialect::Sqlite),
            [finish.work_id.as_str()],
            |row| row.get(0),
        )?;
        if operation_count >= MAX_CHANGE_OPERATIONS_PER_WORK {
            return Err(who.capacity(CapacityLimit::ChangeRecords));
        }
        adjust_work_payload_capacity(
            &tx,
            &who,
            change_record::action_capture_bytes(request.len())?,
            now,
        )?;
        tx.execute(
            &store_sql::sqlite(store_sql::CHANGE_ACTION_FINISH_UPDATE),
            params![
                finish.work_id,
                finish.action_id,
                request,
                finish.finished_at,
                now
            ],
        )?;
        let receipt = ActionMutationReceiptV1 {
            work_id: finish.work_id.clone(),
            operation_id: finish.operation_id.clone(),
            action_id: finish.action_id.clone(),
            replayed: false,
        };
        tx.execute(
            &store_sql::sqlite(store_sql::CHANGE_OP_INSERT),
            params![
                finish.work_id,
                finish.operation_id,
                token,
                "action_finish",
                request,
                json_string(&receipt)?,
                now
            ],
        )?;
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
            &store_sql::change_record_session_stats(SqlDialect::Sqlite),
            params![work_id, item.generation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let setup_observations: i64 = tx.query_row(
            &store_sql::change_record_setup_count(SqlDialect::Sqlite),
            params![work_id, item.generation],
            |row| row.get(0),
        )?;
        let (setups, setups_omitted) = {
            let mut statement = tx.prepare(&store_sql::change_record_setups(SqlDialect::Sqlite))?;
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
            &store_sql::change_record_usage_count(SqlDialect::Sqlite),
            params![work_id, item.generation],
            |row| row.get(0),
        )?;
        let action = tx
            .query_row(
                &store_sql::change_record_latest_action(SqlDialect::Sqlite),
                params![work_id, item.generation],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
            .map(|(start, finish, source_id, author_token)| {
                change_record::decode_stored_action(
                    &start,
                    finish.as_deref(),
                    source_id,
                    author_token,
                )
            })
            .transpose()?;
        let decision = tx
            .query_row(
                &store_sql::change_record_latest_decision(SqlDialect::Sqlite),
                [work_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .map(|(event_seq, snapshot)| {
                change_record::decode_stored_decision(event_seq, &snapshot)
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
