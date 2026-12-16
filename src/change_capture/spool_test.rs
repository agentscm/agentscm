use super::*;
use crate::change_record::{
    AgentHarnessV1, CaptureBatchV1, CapturedEventKindV1, CapturedEventV1, GapFactV1, GapReasonV1,
    SessionIdentityV1,
};

fn gap(n: usize) -> CaptureEnvelopeV1 {
    CaptureEnvelopeV1::EventBatch(CaptureBatchV1 {
        schema_version: crate::change_record::SCHEMA_VERSION_V1,
        operation_id: format!("cap:{n:064x}"),
        work_id: "wrk_spool".into(),
        generation: 1,
        session: SessionIdentityV1 {
            harness: AgentHarnessV1::ClaudeCode,
            adapter_version: "test".into(),
            session_id: "session_spool".into(),
            parent_session_id: None,
            capture_mode: CaptureModeV1::MetadataOnly,
        },
        events: vec![CapturedEventV1 {
            event_id: "gap:spool".into(),
            sequence: 1,
            observed_at: 100,
            kind: CapturedEventKindV1::Gap,
            tool: None,
            artifact: None,
            setup: None,
            gap: Some(GapFactV1 {
                first_missing: 1,
                last_missing: 1,
                reason: GapReasonV1::AdapterStartedLate,
            }),
            boundary: None,
            subagent: None,
        }],
    })
}

fn spool_with(n: usize) -> (tempfile::TempDir, LocalSpool) {
    let temp = tempfile::TempDir::new().unwrap();
    let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
    for i in 0..n {
        spool.append_priority(&gap(i)).unwrap();
    }
    (temp, spool)
}

fn rejected(spool: &LocalSpool) -> SpoolDeliveryStatusV1 {
    load_delivery_status_for_write(&spool.root)
}

#[test]
fn reject_removes_record_keeps_tombstone_and_survives_pruning() {
    let (_temp, spool) = spool_with(2);
    spool
        .record_delivery_failure(&gap(0), Some(422), "bad", 5)
        .unwrap();
    spool.reject(&gap(0), 422, "never valid", 10).unwrap();
    assert_eq!(spool.pending(10).unwrap(), vec![gap(1)]);
    assert_eq!(spool.delivery_page(10, 10).unwrap(), vec![gap(1)]);
    let status = rejected(&spool);
    assert!(status.failed_records.is_empty());
    assert_eq!(status.rejected_records.len(), 1);
    assert_eq!(status.rejected_records[0].attempts, 1);
    assert_eq!(status.rejected_records[0].status, Some(422));
    let inspected = inspect_spool(&spool.root).unwrap();
    assert_eq!(inspected.delivery.unwrap().rejected_records.len(), 1);
    // Later writes prune failed_records but must not drop tombstones.
    spool.compact_acknowledged(10).unwrap();
    spool
        .record_delivery_failure(&gap(1), None, "x", 20)
        .unwrap();
    assert_eq!(rejected(&spool).rejected_records.len(), 1);
}

#[test]
fn retry_backs_off_until_next_attempt_and_caps() {
    let (_temp, spool) = spool_with(1);
    let record = gap(0);
    assert_eq!(
        spool
            .record_delivery_retry(&record, 429, "slow", 100, None)
            .unwrap(),
        1
    );
    // The first refusal is retried on the next pass.
    assert_eq!(spool.delivery_page(10, 100).unwrap(), vec![record.clone()]);
    assert_eq!(
        spool
            .record_delivery_retry(&record, 429, "slow", 100, None)
            .unwrap(),
        2
    );
    assert!(spool.delivery_page(10, 159).unwrap().is_empty());
    assert_eq!(spool.delivery_page(10, 160).unwrap(), vec![record.clone()]);
    assert_eq!(
        spool
            .record_delivery_retry(&record, 429, "slow", 200, None)
            .unwrap(),
        3
    );
    assert_eq!(refusal_at(&spool, &record), 320);
    // retry_after larger than the backoff wins.
    spool
        .record_delivery_retry(&record, 429, "slow", 300, Some(500))
        .unwrap();
    assert_eq!(refusal_at(&spool, &record), 800);
    let mut attempts = 0;
    for _ in 0..10 {
        attempts = spool
            .record_delivery_retry(&record, 503, "down", 1000, None)
            .unwrap();
    }
    assert!(attempts > 7);
    assert_eq!(refusal_at(&spool, &record), 4600);
}

#[test]
fn only_refusals_count_toward_dropping() {
    let (_temp, spool) = spool_with(1);
    let record = gap(0);
    spool
        .record_delivery_failure(&record, Some(403), "forbidden", 100)
        .unwrap();
    spool
        .record_delivery_failure(&record, None, "timeout", 101)
        .unwrap();
    assert_eq!(
        spool
            .record_delivery_retry(&record, 400, "bad", 102, None)
            .unwrap(),
        1
    );
}

#[test]
fn refusals_past_the_display_list_still_back_off() {
    let total = MAX_DELIVERY_FAILURE_ENTRIES + 2;
    let (_temp, spool) = spool_with(total);
    let last = gap(total - 1);
    for round in 1..=2 {
        for i in 0..total {
            assert_eq!(
                spool
                    .record_delivery_retry(&gap(i), 400, "bad", 100, None)
                    .unwrap(),
                round
            );
        }
    }
    assert!(spool.delivery_page(10, 159).unwrap().is_empty());
    assert_eq!(refusal_at(&spool, &last), 160);
}

fn refusal_at(spool: &LocalSpool, record: &CaptureEnvelopeV1) -> i64 {
    let bytes = std::fs::read(spool.root.join("delivery-refusals-v1.json")).unwrap();
    let refusals: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    refusals[envelope_key(record)]["next_attempt_at"]
        .as_i64()
        .unwrap()
}

#[test]
fn rejected_tombstones_are_bounded() {
    let total = MAX_DELIVERY_FAILURE_ENTRIES + 3;
    let (_temp, spool) = spool_with(total);
    for i in 0..total {
        spool.reject(&gap(i), 400, "no", 10).unwrap();
    }
    let status = rejected(&spool);
    assert_eq!(status.rejected_records.len(), MAX_DELIVERY_FAILURE_ENTRIES);
    assert_eq!(status.rejected_records_omitted, 3);
    assert_eq!(
        status.rejected_records[0].envelope_key,
        envelope_key(&gap(3))
    );
}

#[test]
fn backing_off_records_do_not_crowd_due_records_out_of_the_page() {
    let (_temp, spool) = spool_with(2);
    for _ in 0..2 {
        spool
            .record_delivery_retry(&gap(0), 409, "busy", 100, None)
            .unwrap();
    }
    assert_eq!(spool.delivery_page(1, 101).unwrap(), vec![gap(1)]);
}

fn bounded_event(spool: &LocalSpool, index: usize) -> CaptureEnvelopeV1 {
    let CaptureEnvelopeV1::EventBatch(mut batch) = gap(index) else {
        unreachable!()
    };
    let event = &mut batch.events[0];
    event.event_id = format!("evt:{index}");
    event.sequence = spool
        .sequence_for(&batch.session.session_id, &event.event_id)
        .unwrap();
    event.kind = CapturedEventKindV1::AssistantMessage;
    event.gap = None;
    CaptureEnvelopeV1::EventBatch(batch)
}

fn age_envelope(spool: &LocalSpool, envelope: &CaptureEnvelopeV1, seconds: u64) {
    File::open(
        spool
            .root
            .join("outbox")
            .join(format!("{}.json", envelope_key(envelope))),
    )
    .unwrap()
    .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
    .unwrap();
}

#[test]
fn record_pressure_compacts_accepted_then_evicts_oldest_and_rotates_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let limits = SpoolLimits {
        max_records: 48,
        ..SpoolLimits::default()
    };
    let spool = LocalSpool::open_with_limits(temp.path().join("spool"), limits).unwrap();
    let old = bounded_event(&spool, 0);
    spool.append(&old).unwrap();
    age_envelope(&spool, &old, 10);
    spool.advance_delivery_cursor(&old).unwrap();
    spool
        .record_delivery_retry(&old, 409, "attempted", 20, None)
        .unwrap();
    let accepted = bounded_event(&spool, 1);
    spool.append(&accepted).unwrap();
    spool.acknowledge(&accepted).unwrap();
    for index in 2..160 {
        let envelope = bounded_event(&spool, index);
        spool.append(&envelope).unwrap();
        age_envelope(&spool, &envelope, index as u64 + 20);
        let usage = spool.usage().unwrap();
        assert!(usage.records <= limits.max_records && usage.bytes <= limits.max_total_bytes);
    }
    assert_eq!(spool.append(&accepted).unwrap(), AppendOutcome::Duplicate);
    let pending = spool.pending(100).unwrap();
    assert!(!pending.contains(&old));
    assert_eq!(pending.iter().filter(|record| {
        matches!(record, CaptureEnvelopeV1::EventBatch(batch) if batch.operation_id.starts_with(RETENTION_GAP_PREFIX))
    }).count(), 1);
    assert_eq!(spool.delivery_page(10, 21).unwrap(), pending[..10]);
    let status = rejected(&spool);
    assert_eq!(status.last_attempt_at, Some(20));
    assert!(
        status
            .rejected_records
            .iter()
            .all(|tombstone| tombstone.status.is_none())
    );
    assert!(status.rejected_records_omitted > 0);
    assert!(status.failed_records.is_empty());
    assert!(load_delivery_refusals(&spool.root, limits).is_empty());
    assert!(
        inspect_spool(&spool.root)
            .unwrap()
            .issues
            .iter()
            .any(|issue| issue.contains("evicted locally"))
    );
}

#[test]
fn byte_pressure_reclaims_both_kinds_of_unreferenced_conversation_body() {
    for retention in [
        RetentionClassV1::WorkLocal,
        RetentionClassV1::SharedApproved,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let limits = SpoolLimits {
            max_records: 64,
            max_total_bytes: 64 * 1024,
            max_artifact_bytes: 12 * 1024,
        };
        let spool = LocalSpool::open_with_limits(temp.path().join("spool"), limits).unwrap();
        let mut first = None;
        for index in 0..95 {
            let bytes = format!(r#"{{"prompt":"{index}:{}"}}"#, "x".repeat(8_000));
            let body = spool
                .retain_artifact(bytes.as_bytes(), ArtifactMediaV1::Json, retention)
                .unwrap();
            first.get_or_insert_with(|| body.clone());
            let CaptureEnvelopeV1::EventBatch(mut batch) = bounded_event(&spool, index) else {
                unreachable!()
            };
            batch.session.capture_mode = if retention == RetentionClassV1::SharedApproved {
                CaptureModeV1::SharedConversation
            } else {
                CaptureModeV1::LocalConversation
            };
            batch.events[0].artifact = Some(body.clone());
            spool.append(&CaptureEnvelopeV1::EventBatch(batch)).unwrap();
            assert_eq!(spool.read_artifact(&body).unwrap(), bytes.as_bytes());
            let usage = spool.usage().unwrap();
            assert!(usage.records <= limits.max_records && usage.bytes <= limits.max_total_bytes);
        }
        assert!(spool.read_artifact(&first.unwrap()).is_err());
        let (_, ledger) = spool.load_body_ledger().unwrap();
        assert!(
            ledger
                .shared
                .iter()
                .all(|digest| spool.root.join("artifacts").join(digest).exists())
        );
    }
}

/// Appends an event naming a fresh 8 KB conversation body and returns both.
fn append_with_body(
    spool: &LocalSpool,
    index: usize,
    retention: RetentionClassV1,
) -> (CaptureEnvelopeV1, ArtifactRefV1) {
    let bytes = format!(r#"{{"prompt":"{index}:{}"}}"#, "x".repeat(8_000));
    let body = spool
        .retain_artifact(bytes.as_bytes(), ArtifactMediaV1::Json, retention)
        .unwrap();
    let CaptureEnvelopeV1::EventBatch(mut batch) = bounded_event(spool, index) else {
        unreachable!()
    };
    batch.session.capture_mode = if retention == RetentionClassV1::SharedApproved {
        CaptureModeV1::SharedConversation
    } else {
        CaptureModeV1::LocalConversation
    };
    batch.events[0].artifact = Some(body.clone());
    let envelope = CaptureEnvelopeV1::EventBatch(batch);
    spool.append(&envelope).unwrap();
    (envelope, body)
}

fn body_limits() -> SpoolLimits {
    SpoolLimits {
        max_records: 64,
        max_total_bytes: 64 * 1024,
        max_artifact_bytes: 12 * 1024,
    }
}

#[test]
fn body_pressure_evicts_only_the_oldest_envelopes_with_their_bodies() {
    let temp = tempfile::tempdir().unwrap();
    let spool = LocalSpool::open_with_limits(temp.path().join("spool"), body_limits()).unwrap();
    let appended: Vec<_> = (0..40)
        .map(|index| append_with_body(&spool, index, RetentionClassV1::WorkLocal))
        .collect();
    let pending = spool.pending(100).unwrap();
    let kept: Vec<_> = appended
        .iter()
        .filter(|(envelope, _)| pending.contains(envelope))
        .collect();
    // About six 8 KB bodies fit in 64 KB. Evicting an envelope frees its body, so the spool keeps
    // that many instead of draining the outbox while orphaned bodies hold the space.
    assert!(kept.len() >= 4, "kept {} envelopes", kept.len());
    assert_eq!(
        kept,
        appended[appended.len() - kept.len()..]
            .iter()
            .collect::<Vec<_>>(),
        "only the oldest envelopes are evicted"
    );
    for (_, body) in &kept {
        assert!(spool.read_artifact(body).is_ok());
    }
    assert_eq!(spool.evicted_records(), appended.len() - kept.len());
    let referenced = kept.len();
    let stored = regular_file_names(&spool.root.join("artifacts"), 100)
        .unwrap()
        .len();
    assert_eq!(stored, referenced, "an evicted envelope leaves no body");
}

#[test]
fn unreferenced_bodies_make_room_before_any_envelope_is_evicted() {
    for retention in [
        RetentionClassV1::WorkLocal,
        RetentionClassV1::SharedApproved,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let spool = LocalSpool::open_with_limits(temp.path().join("spool"), body_limits()).unwrap();
        let appended: Vec<_> = (0..3)
            .map(|index| append_with_body(&spool, index, retention))
            .collect();
        let mut orphans = Vec::new();
        for index in 0..10 {
            let bytes = format!(r#"{{"orphan":"{index}:{}"}}"#, "y".repeat(8_000));
            orphans.push(
                spool
                    .retain_artifact(bytes.as_bytes(), ArtifactMediaV1::Json, retention)
                    .unwrap(),
            );
            let usage = spool.usage().unwrap();
            assert!(usage.bytes <= body_limits().max_total_bytes);
        }
        assert!(
            orphans
                .iter()
                .any(|body| spool.read_artifact(body).is_err())
        );
        assert!(spool.read_artifact(orphans.last().unwrap()).is_ok());
        let pending = spool.pending(100).unwrap();
        for (envelope, body) in &appended {
            assert!(pending.contains(envelope), "{retention:?} envelope evicted");
            assert!(spool.read_artifact(body).is_ok());
        }
        assert_eq!(spool.evicted_records(), 0);
    }
}

#[test]
fn compaction_cycles_past_receipt_bound_with_recent_replay_intact() {
    let temp = tempfile::tempdir().unwrap();
    let limits = SpoolLimits {
        max_records: 16,
        max_total_bytes: 64 * 1024,
        max_artifact_bytes: 4096,
    };
    let spool = LocalSpool::open_with_limits(temp.path().join("spool"), limits).unwrap();
    let count = limits.max_records * 16 + 24;
    for index in 0..count {
        let record = gap(index);
        spool.append(&record).unwrap();
        spool.acknowledge(&record).unwrap();
        assert_eq!(spool.compact_acknowledged(1).unwrap().envelopes, 1);
    }
    assert_eq!(
        spool.append(&gap(count - 1)).unwrap(),
        AppendOutcome::Duplicate
    );
    assert_eq!(spool.append(&gap(0)).unwrap(), AppendOutcome::Stored);
    assert!(spool.usage().unwrap().bytes <= limits.max_total_bytes);
}

#[test]
fn sequence_allocation_keeps_the_high_water_when_the_replay_log_rolls_over() {
    let temp = tempfile::tempdir().unwrap();
    let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
    let session = "long-session";
    let path = spool.session_log_path(session);
    let log: Vec<_> = (1..=MAX_SEQUENCE_EVENTS)
        .map(|index| (sha256(format!("event:{index}").as_bytes()), index as u64))
        .collect();
    rewrite_sequence_log(&path, &log).unwrap();
    let last = MAX_SEQUENCE_EVENTS as u64;
    assert_eq!(spool.sequence_for(session, "fresh").unwrap(), last + 1);
    assert_eq!(
        spool
            .sequence_for(session, &format!("event:{last}"))
            .unwrap(),
        last
    );
    assert_eq!(spool.sequence_for(session, "fresh").unwrap(), last + 1);
    assert_eq!(spool.sequence_for(session, "event:1").unwrap(), last + 2);
}

pub(super) fn ordered_start(operation_id: &str) -> ActionStartV1 {
    ActionStartV1 {
        schema_version: crate::change_record::SCHEMA_VERSION_V1,
        operation_id: operation_id.into(),
        work_id: "wrk_quota".into(),
        generation: 1,
        session_id: "session_quota".into(),
        action_id: format!("act:{operation_id}"),
        source: SourceBindingV1::Native {
            repository: "example/repository".into(),
            revision: "1".repeat(64),
            change_id: "change_quota".into(),
            context_digest: "2".repeat(64),
            source_generation: 1,
        },
        kind: ActionKindV1::Execution,
        recipe_provenance: crate::change_record::RecipeProvenanceV1::ObservedNativeInput,
        recipe_digest: "3".repeat(64),
        setup_digest: "4".repeat(64),
        started_at: 1,
        observed_order: 0,
        observation_scope_id: None,
    }
}

fn finish_for(start: &ActionStartV1) -> CaptureEnvelopeV1 {
    use crate::change_record::{ActionOutcomeV1, AssuranceBasisV1, CheckResultV1, DriftV1};
    CaptureEnvelopeV1::ActionFinish(ActionFinishV1 {
        schema_version: start.schema_version,
        operation_id: format!("finish:{}", start.operation_id),
        work_id: start.work_id.clone(),
        generation: start.generation,
        action_id: start.action_id.clone(),
        outcome: ActionOutcomeV1::Succeeded,
        result: CheckResultV1::Unknown,
        assurance: AssuranceBasisV1::CallerAsserted,
        coverage: CoverageV1::Partial,
        finished_at: start.started_at + 1,
        drift: DriftV1::NoneObserved,
        output_artifacts: Vec::new(),
    })
}

#[test]
fn eviction_removes_a_complete_action_and_keeps_both_kinds_of_incomplete_pair() {
    let temp = tempfile::tempdir().unwrap();
    let limits = SpoolLimits {
        max_records: 48,
        ..SpoolLimits::default()
    };
    let spool = LocalSpool::open_with_limits(temp.path().join("spool"), limits).unwrap();
    let (_, active) = spool
        .append_action_start_ordered(ordered_start("active"))
        .unwrap();
    let active_start = CaptureEnvelopeV1::ActionStart(active.clone());
    age_envelope(&spool, &active_start, 1);

    let (_, delivered) = spool
        .append_action_start_ordered(ordered_start("delivered"))
        .unwrap();
    let preserved_finish = finish_for(&delivered);
    spool
        .acknowledge(&CaptureEnvelopeV1::ActionStart(delivered))
        .unwrap();
    spool.append(&preserved_finish).unwrap();
    age_envelope(&spool, &preserved_finish, 2);

    let (_, complete) = spool
        .append_action_start_ordered(ordered_start("complete"))
        .unwrap();
    let complete_finish = finish_for(&complete);
    let complete_start = CaptureEnvelopeV1::ActionStart(complete.clone());
    spool.append(&complete_finish).unwrap();
    age_envelope(&spool, &complete_start, 3);
    spool.advance_delivery_cursor(&complete_start).unwrap();

    for index in 0..60 {
        spool.append(&bounded_event(&spool, index)).unwrap();
    }
    let pending = spool.pending(100).unwrap();
    assert!(pending.contains(&active_start) && pending.contains(&preserved_finish));
    assert!(!pending.contains(&complete_start) && !pending.contains(&complete_finish));
    for record in [&complete_start, &complete_finish] {
        assert!(key_was_evicted(spool.root(), &envelope_key(record)));
    }
    assert!(
        !load_observed_order_state(&spool.root.join("order-v1.json"), limits.max_total_bytes)
            .unwrap()
            .orders
            .contains_key(&complete.operation_id)
    );
    let active_finish = finish_for(&active);
    spool.append(&active_finish).unwrap();
    assert!(spool.pending(100).unwrap().contains(&active_finish));
    assert!(!spool.delivery_page(10, 0).unwrap().is_empty());
}

#[test]
fn reopening_finishes_an_interrupted_action_pair_eviction() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("spool");
    let spool = LocalSpool::open(&root).unwrap();
    let (_, start) = spool
        .append_action_start_ordered(ordered_start("interrupted"))
        .unwrap();
    let finish = finish_for(&start);
    spool.append(&finish).unwrap();
    let operation = start.operation_id.clone();
    let start = CaptureEnvelopeV1::ActionStart(start);
    let keys = vec![envelope_key(&start), envelope_key(&finish)];
    let eviction = RetentionEviction {
        keys: keys.clone(),
        previous_gap: None,
        gap: None,
        start_operation: Some(operation),
        observations: Vec::new(),
        at: 1,
    };
    atomic_write(
        &root.join(RETENTION_EVICTION),
        &serde_json::to_vec(&eviction).unwrap(),
    )
    .unwrap();
    fs::remove_file(root.join("outbox").join(format!("{}.json", keys[0]))).unwrap();
    drop(spool);

    let reopened = LocalSpool::open(&root).unwrap();
    assert!(reopened.pending(10).unwrap().is_empty());
    assert!(keys.iter().all(|key| key_was_evicted(&root, key)));
    assert!(!root.join(RETENTION_EVICTION).exists());
}

#[test]
fn local_body_evicted_before_its_append_is_reported_as_a_retention_limit() {
    let temp = tempfile::tempdir().unwrap();
    let limits = SpoolLimits {
        max_records: 48,
        max_total_bytes: 8192,
        max_artifact_bytes: 4096,
    };
    let spool = LocalSpool::open_with_limits(temp.path().join("spool"), limits).unwrap();
    let body = spool
        .retain_artifact(
            &[b'a'; 3500],
            ArtifactMediaV1::Text,
            RetentionClassV1::WorkLocal,
        )
        .unwrap();
    spool
        .retain_artifact(
            &[b'b'; 3500],
            ArtifactMediaV1::Text,
            RetentionClassV1::WorkLocal,
        )
        .unwrap();
    let CaptureEnvelopeV1::EventBatch(mut batch) = bounded_event(&spool, 0) else {
        unreachable!()
    };
    batch.session.capture_mode = CaptureModeV1::LocalConversation;
    batch.events[0].artifact = Some(body);
    assert!(matches!(
        spool.append(&CaptureEnvelopeV1::EventBatch(batch)),
        Err(CaptureError::Limit(_))
    ));
    assert!(spool.pending(10).unwrap().is_empty());
}
