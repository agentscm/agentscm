use super::*;
use crate::hub::change_record::{
    self, MAX_CHANGE_OPERATIONS_PER_WORK, SHARED_BODY_COLUMN_COUNT, SessionLifecycle,
    StoredChangeOp,
};
use crate::hub::store_sql::{self, SHARED_BODY_COLUMNS, SqlDialect};

fn shared_body_row(row: &postgres::Row) -> Result<SharedBodyRow> {
    Ok(SharedBodyRow {
        work: row.get(0),
        digest: row.get(1),
        size_bytes: row.get::<_, i64>(2) as u64,
        session_id: row.get(3),
        generation: row.get(4),
        event_id: row.get(5),
        sequence: row.get::<_, i64>(6) as u64,
        declared_token: row.get(7),
        declared_at: row.get(8),
        state: SharedBodyState::parse(&row.get::<_, String>(9))?,
        uploaded_at: row.get(10),
        expires_at: row.get(11),
        deleted_at: row.get(12),
        deleted_by: row.get(13),
        physical_deleted_at: row.get(14),
        author: row.get(15),
        delete_attempts: row.get(16),
    })
}

fn stored_change_op(
    tx: &mut postgres::Transaction<'_>,
    work_id: &str,
    operation_id: &str,
) -> Result<Option<StoredChangeOp>> {
    Ok(tx
        .query_opt(store_sql::CHANGE_OP_SELECT, &[&work_id, &operation_id])?
        .map(|row| StoredChangeOp {
            author_token: row.get(0),
            kind: row.get(1),
            request: row.get(2),
            response: row.get(3),
        }))
}

/// Records that an accepted event named a shared body for the human owning `token`. Each human's
/// declaration of a digest is its own row, and a later one must agree on size with the same
/// human's earlier one (never another's, which would leak that they declared it).
fn declare_shared_body(
    tx: &mut postgres::Transaction<'_>,
    batch: &CaptureBatchV1,
    token: &str,
    event: &CapturedEventV1,
    artifact: &ArtifactRefV1,
    now: i64,
) -> Result<()> {
    let size = artifact.size_bytes as i64;
    let sequence = event.sequence as i64;
    let declared = tx
        .query_opt(
            store_sql::CHANGE_SHARED_BODY_SIZE_SELECT,
            &[&batch.work_id, &artifact.digest, &token],
        )?
        .map(|row| row.get::<_, i64>(0));
    change_record::check_shared_body_size(declared, size)?;
    tx.execute(
        store_sql::CHANGE_SHARED_BODY_DECLARE,
        &[
            &batch.work_id,
            &artifact.digest,
            &size,
            &batch.session.session_id,
            &batch.generation,
            &event.event_id,
            &sequence,
            &token,
            &now,
        ],
    )?;
    tx.execute(
        store_sql::CHANGE_CONVERSATION_OCCURRENCE_INSERT,
        &[
            &batch.work_id,
            &batch.generation,
            &batch.session.session_id,
            &event.event_id,
            &sequence,
            &artifact.digest,
            &token,
        ],
    )?;
    Ok(())
}

impl PgStore {
    pub(super) fn change_ingest(
        &self,
        token: &str,
        batch: &CaptureBatchV1,
        now: i64,
    ) -> Result<IngestReceiptV1> {
        batch.validate()?;
        let request = json_string(batch)?;
        let identity = json_string(&batch.session)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            // Refusals and replays are answered from an unlocked read, so a stale or duplicate
            // sender never queues on the Work row. An accepted request is checked again under
            // the lock.
            let mut mcp_terminal_lead = false;
            for lock in [false, true] {
                let item = scoped_work(&mut tx, &who, &batch.work_id, now, lock)?
                    .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
                if let Some(op) = stored_change_op(&mut tx, &batch.work_id, &batch.operation_id)? {
                    let receipt = change_record::replay_ingest_op(&op, token, &request)?;
                    tx.commit()?;
                    return Ok(receipt);
                }
                mcp_terminal_lead =
                    change_record::allows_mcp_terminal_turn_summary(&item, token, batch);
                if (!item.state.accepts_capture() && !mcp_terminal_lead)
                    || item.generation != batch.generation
                {
                    return Err(HubError::Invalid(
                        "capture work is no longer current".into(),
                    ));
                }
            }
            if !mcp_terminal_lead
                && tx
                    .query_opt(
                        store_sql::WORK_PARTICIPANT_EXISTS,
                        &[
                            &batch.work_id,
                            &token,
                            &batch.session.session_id,
                            &batch.generation,
                        ],
                    )?
                    .is_none()
            {
                return Err(HubError::Invalid(
                    "capture session is not a current work participant".into(),
                ));
            }
            // Retained lifecycle counters, updated from this batch alone so ingest is O(batch).
            let mut lifecycle = if let Some(row) = tx.query_opt(
                &store_sql::change_session_select(SqlDialect::Postgres),
                &[&batch.work_id, &batch.generation, &batch.session.session_id],
            )? {
                if row.get::<_, String>(0) != identity {
                    return Err(HubError::Invalid(
                        "capture session identity or generation changed".into(),
                    ));
                }
                SessionLifecycle {
                    retained_events: row.get(1),
                    retained_watermark: row.get(2),
                    start_count: row.get(3),
                    start_sequence: row.get(4),
                    end_count: row.get(5),
                    end_sequence: row.get(6),
                }
            } else {
                let first = batch.events[0].observed_at;
                tx.execute(
                    &store_sql::change_session_insert(SqlDialect::Postgres),
                    &[
                        &batch.work_id,
                        &batch.session.session_id,
                        &batch.generation,
                        &identity,
                        &first,
                        &now,
                    ],
                )?;
                SessionLifecycle::default()
            };
            let mut accepted = 0_usize;
            let mut duplicate = 0_usize;
            let mut new_event_bytes = 0_i64;
            let mut gap_count = 0_usize;
            let mut last_observed = 0_i64;
            for event in &batch.events {
                let encoded = json_string(event)?;
                if let Some(row) = tx.query_opt(
                    store_sql::CHANGE_EVENT_BY_ID_SELECT,
                    &[
                        &batch.work_id,
                        &batch.generation,
                        &batch.session.session_id,
                        &event.event_id,
                    ],
                )? {
                    let stored_seq: i64 = row.get(0);
                    let stored_event: String = row.get(1);
                    change_record::check_existing_event(
                        stored_seq,
                        &stored_event,
                        event,
                        &encoded,
                    )?;
                    duplicate += 1;
                    continue;
                }
                let sequence = event.sequence as i64;
                if tx
                    .query_opt(
                        store_sql::CHANGE_EVENT_BY_SEQ_EXISTS,
                        &[
                            &batch.work_id,
                            &batch.generation,
                            &batch.session.session_id,
                            &sequence,
                        ],
                    )?
                    .is_some()
                {
                    return Err(HubError::Invalid(
                        "capture sequence is already used by another event".into(),
                    ));
                }
                tx.execute(
                    store_sql::CHANGE_EVENT_INSERT,
                    &[
                        &batch.work_id,
                        &batch.generation,
                        &batch.session.session_id,
                        &event.event_id,
                        &sequence,
                        &encoded,
                        &event.observed_at,
                    ],
                )?;
                if let Some(artifact) = event
                    .artifact
                    .as_ref()
                    .filter(|artifact| artifact.retention == RetentionClassV1::SharedApproved)
                {
                    declare_shared_body(&mut tx, batch, token, event, artifact, now)?;
                }
                accepted += 1;
                new_event_bytes = new_event_bytes
                    .checked_add(work_payload_row_bytes(encoded.len())?)
                    .ok_or_else(|| HubError::Invalid("change capture size is too large".into()))?;
                gap_count += usize::from(event.gap.is_some());
                last_observed = last_observed.max(event.observed_at);
                lifecycle.record_event(event);
            }
            let gaps_i64 = gap_count as i64;
            let started = lifecycle.start_sequence.is_some();
            let ended = lifecycle.end_sequence.is_some();
            let valid = lifecycle.lifecycle_valid();
            tx.execute(
                &store_sql::change_session_update(SqlDialect::Postgres),
                &[
                    &batch.work_id,
                    &batch.generation,
                    &batch.session.session_id,
                    &lifecycle.retained_watermark,
                    &lifecycle.retained_events,
                    &gaps_i64,
                    &started,
                    &ended,
                    &lifecycle.start_sequence,
                    &lifecycle.end_sequence,
                    &valid,
                    &last_observed,
                    &now,
                    &lifecycle.start_count,
                    &lifecycle.end_count,
                ],
            )?;
            let retained_operations: i64 = tx
                .query_one(
                    &store_sql::change_operations_count(SqlDialect::Postgres),
                    &[&batch.work_id],
                )?
                .get(0);
            change_record::check_ingest_capacity(
                &who,
                lifecycle.retained_events,
                retained_operations,
            )?;
            let capture_bytes =
                change_record::ingest_capture_bytes(request.len(), new_event_bytes)?;
            adjust_work_payload_capacity(&mut tx, &who, capture_bytes, now)?;
            let receipt = IngestReceiptV1 {
                work_id: batch.work_id.clone(),
                operation_id: batch.operation_id.clone(),
                accepted,
                duplicate,
                watermark: lifecycle.retained_watermark as u64,
                replayed: false,
            };
            let receipt_json = json_string(&receipt)?;
            tx.execute(
                store_sql::CHANGE_OP_INSERT,
                &[
                    &batch.work_id,
                    &batch.operation_id,
                    &token,
                    &"event_batch",
                    &request,
                    &receipt_json,
                    &now,
                ],
            )?;
            tx.commit()?;
            Ok(receipt)
        })
    }

    pub(super) fn shared_body_lookup(
        &self,
        token: &str,
        work_id: &str,
        digest: &str,
        now: i64,
    ) -> Result<Option<SharedBodyAccess>> {
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            let who = work_who(&mut tx, token, now)?;
            if scoped_work(&mut tx, &who, work_id, now, false)?.is_none() {
                return Ok(None);
            }
            let rows = tx
                .query(store_sql::CHANGE_SHARED_BODY_LOOKUP, &[&work_id, &digest])?
                .iter()
                .map(shared_body_row)
                .collect::<Result<Vec<_>>>()?;
            Ok(Some(SharedBodyAccess {
                rows,
                caller: who.owner.id,
            }))
        })
    }

    pub(super) fn shared_bodies_own(
        &self,
        token: &str,
        work_id: &str,
        digests: &[String],
        now: i64,
    ) -> Result<Option<Vec<SharedBodyRow>>> {
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            let who = work_who(&mut tx, token, now)?;
            if scoped_work(&mut tx, &who, work_id, now, false)?.is_none() {
                return Ok(None);
            }
            let rows = tx
                .query(
                    &format!(
                        "SELECT {SHARED_BODY_COLUMNS} FROM hub_change_shared_bodies
                         WHERE work=$1 AND author=$2 AND digest = ANY($3)"
                    ),
                    &[&work_id, &who.owner.id, &digests],
                )?
                .iter()
                .map(shared_body_row)
                .collect::<Result<Vec<_>>>()?;
            Ok(Some(rows))
        })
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
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            let who = work_who(&mut tx, token, now)?;
            if scoped_work(&mut tx, &who, work_id, now, false)?.is_none() {
                return Ok(None);
            }
            let opt_out_prefix = (audience == ConversationAudience::Sharing
                && who.repository_id.is_some())
            .then_some(crate::hub::conversation_sharing::OPT_OUT_KEY_PREFIX);
            let opt_out_scope = who.repository_id.map(|id| {
                crate::hub::store::repository_scope(&who.owner.identity.host, "", Some(id))
            });
            let rows = tx.query(
                "WITH page AS (
                         SELECT o.work,b.digest,b.size_bytes,o.session_id,o.generation,o.event_id,o.sequence,
                    b.declared_token,b.declared_at,b.state,b.uploaded_at,b.expires_at,b.deleted_at,
                    b.deleted_by,b.physical_deleted_at,b.author,b.delete_attempts FROM hub_change_conversation_occurrences o
                 JOIN hub_change_shared_bodies b ON b.work=o.work AND b.digest=o.digest AND b.author=o.author
                         WHERE o.work=$1 AND ($2::text IS NULL
                           OR (o.session_id COLLATE \"C\",o.generation,o.sequence,o.digest COLLATE \"C\")
                              > ($2::text COLLATE \"C\",$10::bigint,$3::bigint,$4::text COLLATE \"C\"))
                   AND (o.event_id NOT LIKE 'evt:history:%' OR NOT EXISTS (
                       SELECT 1 FROM hub_change_conversation_occurrences earlier
                       WHERE earlier.work=o.work AND earlier.session_id=o.session_id
                         AND earlier.event_id=o.event_id AND earlier.author=o.author
                         AND earlier.digest=o.digest AND earlier.generation<o.generation))
                           AND ($6::boolean OR b.author=$7 OR ($8::text IS NOT NULL AND NOT EXISTS (
                                SELECT 1 FROM hub_settings o
                                 WHERE o.key = $8::text || b.author || ':' || $9::text
                                   AND o.value <> '0')))
                         ORDER BY o.session_id COLLATE \"C\",o.generation,o.sequence,o.digest COLLATE \"C\" LIMIT $5)
                     SELECT page.*, e.event, e.observed_at, s.identity FROM page
                     JOIN hub_change_events e ON e.work=page.work AND e.generation=page.generation
                       AND e.session_id=page.session_id AND e.event_id=page.event_id
             JOIN hub_change_sessions s ON s.work=page.work AND s.generation=page.generation
               AND s.session_id=page.session_id
                     ORDER BY page.session_id COLLATE \"C\",page.generation,page.sequence,page.digest COLLATE \"C\"",
                &[
                    &work_id,
                    &after.as_ref().map(|after| after.0.as_str()),
                    &after.as_ref().map(|after| after.2 as i64),
                    &after.as_ref().map(|after| after.3.as_str()),
                    &(MAX_CONVERSATION_PAGE_ENTRIES as i64 + 1),
                    &(audience == ConversationAudience::Everyone),
                    &who.owner.id,
                    // Set only for readers of a sharing repository: an author who opted out is
                    // left out, with what they shared before.
                    &opt_out_prefix,
                    &opt_out_scope,
                    &after.as_ref().map(|after| after.1),
                ],
            )?;
            let entries = rows
                .iter()
                .map(|row| {
                    shared_body_row(row)?.conversation_entry(
                        &row.get::<_, String>(SHARED_BODY_COLUMN_COUNT),
                        &row.get::<_, String>(SHARED_BODY_COLUMN_COUNT + 2),
                        row.get::<_, i64>(SHARED_BODY_COLUMN_COUNT + 1),
                        now,
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Some(entries))
        })
    }

    pub(super) fn shared_body_mark_available(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        now: i64,
        retention_seconds: i64,
    ) -> Result<Option<SharedBodyState>> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let expires = now.saturating_add(retention_seconds);
            tx.execute(
                store_sql::CHANGE_SHARED_BODY_MARK_AVAILABLE,
                &[&work_id, &digest, &author, &now, &expires],
            )?;
            let state = tx
                .query_opt(
                    store_sql::CHANGE_SHARED_BODY_STATE_SELECT,
                    &[&work_id, &digest, &author],
                )?
                .map(|row| SharedBodyState::parse(&row.get::<_, String>(0)))
                .transpose()?;
            tx.commit()?;
            Ok(state)
        })
    }

    pub(super) fn shared_body_tombstone(
        &self,
        work_id: &str,
        digest: &str,
        author: Option<&str>,
        actor: &str,
        now: i64,
    ) -> Result<Vec<SharedBodyRow>> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            tx.execute(
                &store_sql::change_shared_body_tombstone_update(SqlDialect::Postgres),
                &[&work_id, &digest, &author, &now, &actor],
            )?;
            let rows = tx
                .query(
                    &store_sql::change_shared_body_tombstone_select(SqlDialect::Postgres),
                    &[&work_id, &digest, &author],
                )?
                .iter()
                .map(shared_body_row)
                .collect::<Result<Vec<_>>>()?;
            tx.commit()?;
            Ok(rows)
        })
    }

    pub(super) fn shared_bodies_expire(
        &self,
        now: i64,
        limit: usize,
        retention_seconds: i64,
    ) -> Result<Vec<SharedBodyRow>> {
        self.run(false, |client| {
            let limit = limit as i64;
            client
                .query(
                    &format!(
                        // MATERIALIZED: a semi-join over the subquery could ignore its LIMIT.
                        "WITH due AS MATERIALIZED (
                             SELECT work AS w,digest AS d,author AS a FROM hub_change_shared_bodies
                             WHERE (state='available' AND expires_at<=$1)
                                OR (state='declared' AND COALESCE(expires_at,declared_at+$3)<=$1)
                             ORDER BY COALESCE(expires_at,declared_at+$3),work,digest,author LIMIT $2
                             FOR UPDATE SKIP LOCKED)
                         UPDATE hub_change_shared_bodies b SET state='expired',
                             expires_at=COALESCE(b.expires_at,b.declared_at+$3)
                         FROM due WHERE b.work=due.w AND b.digest=due.d AND b.author=due.a
                         RETURNING {SHARED_BODY_COLUMNS}"
                    ),
                    &[&now, &limit, &retention_seconds],
                )?
                .iter()
                .map(shared_body_row)
                .collect()
        })
    }

    pub(super) fn shared_body_demote_available(
        &self,
        work_id: &str,
        digest: &str,
        author: Option<&str>,
    ) -> Result<usize> {
        self.run(false, |client| {
            Ok(client.execute(
                &store_sql::change_shared_body_demote_available(SqlDialect::Postgres),
                &[&work_id, &digest, &author],
            )? as usize)
        })
    }

    pub(super) fn shared_bodies_pending_physical_delete(
        &self,
        now: i64,
        limit: usize,
    ) -> Result<Vec<SharedBodyRow>> {
        self.run(true, |client| {
            let limit = limit as i64;
            client
                .query(
                    store_sql::CHANGE_SHARED_BODY_PENDING_DELETE,
                    &[&now, &limit],
                )?
                .iter()
                .map(shared_body_row)
                .collect()
        })
    }

    pub(super) fn shared_body_object_in_use(&self, work_id: &str, digest: &str) -> Result<bool> {
        self.run(true, |client| {
            Ok(client
                .query_one(
                    store_sql::CHANGE_SHARED_BODY_OBJECT_IN_USE,
                    &[&work_id, &digest],
                )?
                .get(0))
        })
    }

    pub(super) fn shared_body_mark_physically_deleted(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        now: i64,
    ) -> Result<()> {
        self.run(false, |client| {
            client.execute(
                store_sql::CHANGE_SHARED_BODY_MARK_PHYSICALLY_DELETED,
                &[&work_id, &digest, &author, &now],
            )?;
            Ok(())
        })
    }

    pub(super) fn shared_body_delete_failed(
        &self,
        work_id: &str,
        digest: &str,
        author: &str,
        retry_at: i64,
    ) -> Result<()> {
        self.run(false, |client| {
            client.execute(
                store_sql::CHANGE_SHARED_BODY_DELETE_FAILED,
                &[&work_id, &digest, &author, &retry_at],
            )?;
            Ok(())
        })
    }

    pub(super) fn change_action_start(
        &self,
        token: &str,
        start: &ActionStartV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        let request = change_record::validate_action_start(start, now)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            // Refusals and replays are answered from an unlocked read, so a stale or duplicate
            // sender never queues on the Work row. An accepted request is checked again under
            // the lock.
            for lock in [false, true] {
                let item = scoped_work(&mut tx, &who, &start.work_id, now, lock)?
                    .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
                if let Some(op) = stored_change_op(&mut tx, &start.work_id, &start.operation_id)? {
                    let receipt =
                        change_record::replay_action_op(&op, token, "action_start", &request)?;
                    tx.commit()?;
                    return Ok(receipt);
                }
                change_record::check_action_start_scope(&who, &item, start)?;
            }
            if tx
                .query_opt(
                    store_sql::WORK_PARTICIPANT_EXISTS,
                    &[&start.work_id, &token, &start.session_id, &start.generation],
                )?
                .is_none()
            {
                return Err(HubError::Invalid(
                    "action session is not a current work participant".into(),
                ));
            }
            if tx
                .query_opt(
                    "SELECT 1 FROM hub_change_actions WHERE work=$1 AND action_id=$2",
                    &[&start.work_id, &start.action_id],
                )?
                .is_some()
            {
                return Err(HubError::Invalid("action_id is already used".into()));
            }
            let action_count: i64 = tx
                .query_one(
                    &store_sql::change_actions_count(SqlDialect::Postgres),
                    &[&start.work_id],
                )?
                .get(0);
            let operation_count: i64 = tx
                .query_one(
                    &store_sql::change_operations_count(SqlDialect::Postgres),
                    &[&start.work_id],
                )?
                .get(0);
            change_record::check_action_start_capacity(&who, action_count, operation_count)?;
            let capture_bytes = change_record::action_capture_bytes(request.len())?;
            adjust_work_payload_capacity(&mut tx, &who, capture_bytes, now)?;
            let received_order: i64 = tx
                .query_one(store_sql::CHANGE_ACTION_NEXT_ORDER, &[&start.work_id])?
                .get(0);
            let source_id = start.source.stable_id()?;
            let source_kind = enum_name(&start.source.kind())?;
            tx.execute(
                store_sql::CHANGE_ACTION_INSERT,
                &[
                    &start.work_id,
                    &start.action_id,
                    &start.generation,
                    &start.session_id,
                    &token,
                    &source_id,
                    &source_kind,
                    &request,
                    &start.started_at,
                    &now,
                    &received_order,
                ],
            )?;
            let receipt = ActionMutationReceiptV1 {
                work_id: start.work_id.clone(),
                operation_id: start.operation_id.clone(),
                action_id: start.action_id.clone(),
                replayed: false,
            };
            let receipt_json = json_string(&receipt)?;
            tx.execute(
                store_sql::CHANGE_OP_INSERT,
                &[
                    &start.work_id,
                    &start.operation_id,
                    &token,
                    &"action_start",
                    &request,
                    &receipt_json,
                    &now,
                ],
            )?;
            tx.commit()?;
            Ok(receipt)
        })
    }

    pub(super) fn change_action_finish(
        &self,
        token: &str,
        finish: &ActionFinishV1,
        now: i64,
    ) -> Result<ActionMutationReceiptV1> {
        let request = change_record::validate_action_finish(finish, now)?;
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let who = work_who(&mut tx, token, now)?;
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            // Refusals and replays are answered from an unlocked read, so a stale or duplicate
            // sender never queues on the Work row. An accepted request is checked again under
            // the lock.
            for lock in [false, true] {
                let item = scoped_work(&mut tx, &who, &finish.work_id, now, lock)?
                    .ok_or_else(|| HubError::Invalid("unknown work".into()))?;
                if let Some(op) = stored_change_op(&mut tx, &finish.work_id, &finish.operation_id)?
                {
                    let receipt =
                        change_record::replay_action_op(&op, token, "action_finish", &request)?;
                    tx.commit()?;
                    return Ok(receipt);
                }
                if !item.state.accepts_capture() || item.generation != finish.generation {
                    return Err(HubError::Invalid("action work is no longer current".into()));
                }
            }
            let row = tx
                .query_opt(
                    &store_sql::change_action_select_for_finish(SqlDialect::Postgres),
                    &[&finish.work_id, &finish.action_id],
                )?
                .ok_or_else(|| HubError::Invalid("unknown action".into()))?;
            let author: String = row.get(0);
            let generation: i64 = row.get(1);
            let started_at: i64 = row.get(2);
            let already: Option<String> = row.get(3);
            let start_request: String = row.get(4);
            change_record::check_action_finish_state(
                token,
                finish,
                &author,
                generation,
                started_at,
                already.is_some(),
                &start_request,
            )?;
            let operation_count: i64 = tx
                .query_one(
                    &store_sql::change_operations_count(SqlDialect::Postgres),
                    &[&finish.work_id],
                )?
                .get(0);
            if operation_count >= MAX_CHANGE_OPERATIONS_PER_WORK {
                return Err(who.capacity(CapacityLimit::ChangeRecords));
            }
            let capture_bytes = change_record::action_capture_bytes(request.len())?;
            adjust_work_payload_capacity(&mut tx, &who, capture_bytes, now)?;
            tx.execute(
                store_sql::CHANGE_ACTION_FINISH_UPDATE,
                &[
                    &finish.work_id,
                    &finish.action_id,
                    &request,
                    &finish.finished_at,
                    &now,
                ],
            )?;
            let receipt = ActionMutationReceiptV1 {
                work_id: finish.work_id.clone(),
                operation_id: finish.operation_id.clone(),
                action_id: finish.action_id.clone(),
                replayed: false,
            };
            let receipt_json = json_string(&receipt)?;
            tx.execute(
                store_sql::CHANGE_OP_INSERT,
                &[
                    &finish.work_id,
                    &finish.operation_id,
                    &token,
                    &"action_finish",
                    &request,
                    &receipt_json,
                    &now,
                ],
            )?;
            tx.commit()?;
            Ok(receipt)
        })
    }

    pub(super) fn change_record(
        &self,
        token: &str,
        work_id: &str,
        now: i64,
    ) -> Result<Option<ChangeRecordSummaryV1>> {
        self.run(true, |client| {
            let mut tx = client
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            let who = work_who(&mut tx, token, now)?;
            let Some(item) = scoped_work(&mut tx, &who, work_id, now, false)? else {
                tx.commit()?;
                return Ok(None);
            };
            let row = tx.query_one(
                &store_sql::change_record_session_stats(SqlDialect::Postgres),
                &[&work_id, &item.generation],
            )?;
            let count: i64 = row.get(0);
            let gaps: i64 = row.get(1);
            let complete: i64 = row.get(2);
            let setup_observations: i64 = tx
                .query_one(
                    &store_sql::change_record_setup_count(SqlDialect::Postgres),
                    &[&work_id, &item.generation],
                )?
                .get(0);
            let setup_rows = tx.query(
                &store_sql::change_record_setups(SqlDialect::Postgres),
                &[
                    &work_id,
                    &item.generation,
                    &(MAX_PROJECTED_SESSION_SETUPS as i64),
                ],
            )?;
            let setups_omitted = setup_rows
                .first()
                .map_or(0, |r| r.get::<_, i64>(5) as u64)
                .saturating_sub(setup_rows.len() as u64);
            let setups = setup_rows
                .iter()
                .map(|r| SessionSetupV1 {
                    session_id: r.get(0),
                    parent_session_id: r.get(1),
                    model: r.get(2),
                    permission_mode: r.get(3),
                    effort: r.get(4),
                })
                .collect();
            let usage_observations: i64 = tx
                .query_one(
                    &store_sql::change_record_usage_count(SqlDialect::Postgres),
                    &[&work_id, &item.generation],
                )?
                .get(0);
            let action = tx
                .query_opt(
                    &store_sql::change_record_latest_action(SqlDialect::Postgres),
                    &[&work_id, &item.generation],
                )?
                .map(|r| {
                    let start: String = r.get(0);
                    let finish: Option<String> = r.get(1);
                    change_record::decode_stored_action(
                        &start,
                        finish.as_deref(),
                        r.get(2),
                        r.get(3),
                    )
                })
                .transpose()?;
            let decision = tx
                .query_opt(
                    &store_sql::change_record_latest_decision(SqlDialect::Postgres),
                    &[&work_id],
                )?
                .map(|r| {
                    let snapshot: String = r.get(1);
                    change_record::decode_stored_decision(r.get(0), &snapshot)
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
        })
    }
}
