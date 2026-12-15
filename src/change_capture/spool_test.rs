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
