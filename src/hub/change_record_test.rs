use crate::change_record::{
    ActionFinishV1, ActionKindV1, ActionOutcomeV1, ActionStartV1, AssuranceBasisV1,
    CapturedEventKindV1, CapturedEventV1, CheckResultV1, CoverageV1, DriftV1, IngestReceiptV1,
    RecipeProvenanceV1, SourceBindingV1,
};

use super::super::store::{ForgeIdentity, User};
use super::super::work::WorkWho;
use super::*;

fn sample_who() -> WorkWho {
    WorkWho {
        token: "tok_1".into(),
        repository: "acme/widgets".into(),
        repository_id: Some(101),
        agent: "agent1".into(),
        read_only: false,
        owner: User {
            id: "usr_1".into(),
            identity: ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 1,
            },
            login: "alice".into(),
            name: None,
            disabled: false,
        },
    }
}

fn sample_event(
    sequence: u64,
    kind: CapturedEventKindV1,
    boundary: Option<&str>,
) -> CapturedEventV1 {
    CapturedEventV1 {
        event_id: format!("evt_{sequence}"),
        sequence,
        observed_at: 100 + sequence as i64,
        kind,
        boundary: boundary.map(str::to_owned),
        tool: None,
        gap: None,
        artifact: None,
        setup: None,
        subagent: None,
    }
}

fn sample_start(
    kind: ActionKindV1,
    provenance: RecipeProvenanceV1,
    started_at: i64,
) -> ActionStartV1 {
    ActionStartV1 {
        schema_version: 1,
        work_id: "wrk_00000000000000000000000000000001".into(),
        operation_id: "op_start".into(),
        action_id: "act_1".into(),
        generation: 1,
        session_id: "sess_1".into(),
        kind,
        source: SourceBindingV1::Git {
            repository: "acme/widgets".into(),
            worktree_id: "wt_1".into(),
            head: "a".repeat(40),
            tree: "b".repeat(40),
            base: "c".repeat(40),
            dirty: false,
            untracked_count: 0,
            omissions: Vec::new(),
            captured_snapshot: None,
            snapshot_coverage: CoverageV1::Complete,
        },
        recipe_provenance: provenance,
        recipe_digest: "d".repeat(64),
        setup_digest: "e".repeat(64),
        observation_scope_id: None,
        observed_order: 0,
        started_at,
    }
}

fn sample_finish(result: CheckResultV1, finished_at: i64) -> ActionFinishV1 {
    ActionFinishV1 {
        schema_version: 1,
        work_id: "wrk_00000000000000000000000000000001".into(),
        operation_id: "op_finish".into(),
        action_id: "act_1".into(),
        generation: 1,
        outcome: ActionOutcomeV1::Succeeded,
        result,
        assurance: AssuranceBasisV1::CallerAsserted,
        coverage: CoverageV1::Complete,
        drift: DriftV1::NoneObserved,
        output_artifacts: Vec::new(),
        finished_at,
    }
}

#[test]
fn session_lifecycle_ignores_compaction_restarts_and_requires_unique_boundaries() {
    let mut lc = SessionLifecycle::default();
    lc.record_event(&sample_event(1, CapturedEventKindV1::SessionStarted, None));
    assert!(!lc.lifecycle_valid());
    lc.record_event(&sample_event(
        2,
        CapturedEventKindV1::SessionStarted,
        Some("compact"),
    ));
    assert_eq!(lc.start_count, 1);
    assert_eq!(lc.start_sequence, Some(1));
    lc.record_event(&sample_event(3, CapturedEventKindV1::SessionEnded, None));
    assert!(lc.lifecycle_valid());

    // A second non-compact start invalidates the unique origin.
    lc.record_event(&sample_event(4, CapturedEventKindV1::SessionStarted, None));
    assert_eq!(lc.start_count, 2);
    assert_eq!(lc.start_sequence, None);
    assert!(!lc.lifecycle_valid());
}

#[test]
fn replay_helpers_mark_replayed_and_reject_mismatches() {
    let receipt = IngestReceiptV1 {
        work_id: "wrk_1".into(),
        operation_id: "op_1".into(),
        accepted: 2,
        duplicate: 0,
        watermark: 2,
        replayed: false,
    };
    let op = StoredChangeOp {
        author_token: "tok_1".into(),
        kind: "event_batch".into(),
        request: "req".into(),
        response: serde_json::to_string(&receipt).unwrap(),
    };
    let replayed = replay_ingest_op(&op, "tok_1", "req").unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.accepted, 2);
    assert!(replay_ingest_op(&op, "tok_other", "req").is_err());
    assert!(replay_ingest_op(&op, "tok_1", "other").is_err());

    let act_receipt = ActionMutationReceiptV1 {
        work_id: "wrk_1".into(),
        operation_id: "op_2".into(),
        action_id: "act_1".into(),
        replayed: false,
    };
    let act_op = StoredChangeOp {
        author_token: "tok_1".into(),
        kind: "action_start".into(),
        request: "req2".into(),
        response: serde_json::to_string(&act_receipt).unwrap(),
    };
    assert!(
        replay_action_op(&act_op, "tok_1", "action_start", "req2")
            .unwrap()
            .replayed
    );
    assert!(replay_action_op(&act_op, "tok_1", "action_finish", "req2").is_err());
}

#[test]
fn action_validation_and_finish_checks_enforce_assurance_and_recipe_rules() {
    let exec_start = sample_start(
        ActionKindV1::Execution,
        RecipeProvenanceV1::ObservedNativeInput,
        100,
    );
    let exec_json = validate_action_start(&exec_start, 100).unwrap();
    assert!(
        validate_action_start(
            &sample_start(
                ActionKindV1::Execution,
                RecipeProvenanceV1::ObservedNativeInput,
                500
            ),
            100
        )
        .is_err()
    );

    let passed_finish = sample_finish(CheckResultV1::Passed, 110);
    assert!(validate_action_finish(&passed_finish, 110).is_ok());
    assert!(matches!(
        check_action_finish_state("tok_1", &passed_finish, "tok_1", 1, 100, false, &exec_json),
        Err(HubError::Invalid(msg)) if msg == "execution actions cannot assert verification results"
    ));

    let unverified_verify = sample_start(
        ActionKindV1::Verification,
        RecipeProvenanceV1::ObservedNativeInput,
        100,
    );
    let unverified_json = serde_json::to_string(&unverified_verify).unwrap();
    assert!(matches!(
        check_action_finish_state("tok_1", &passed_finish, "tok_1", 1, 100, false, &unverified_json),
        Err(HubError::Invalid(msg)) if msg == "verification result requires an exact configured recipe"
    ));

    let exact_verify = sample_start(
        ActionKindV1::Verification,
        RecipeProvenanceV1::ConfiguredExactMatch,
        100,
    );
    let exact_json = serde_json::to_string(&exact_verify).unwrap();
    assert!(
        check_action_finish_state("tok_1", &passed_finish, "tok_1", 1, 100, false, &exact_json)
            .is_ok()
    );
    assert!(matches!(
        check_action_finish_state("tok_1", &passed_finish, "tok_1", 1, 100, true, &exact_json),
        Err(HubError::Invalid(msg)) if msg == "action is already finished"
    ));
    assert!(matches!(
        check_action_finish_state(
            "tok_1",
            &sample_finish(CheckResultV1::Passed, 90),
            "tok_1",
            1,
            100,
            false,
            &exact_json
        ),
        Err(HubError::Invalid(msg)) if msg == "action finish precedes its start"
    ));

    // Capacity and shared body size checks.
    let who = sample_who();
    assert!(check_ingest_capacity(&who, MAX_CHANGE_EVENTS_PER_SESSION, 0).is_ok());
    assert!(check_ingest_capacity(&who, MAX_CHANGE_EVENTS_PER_SESSION + 1, 0).is_err());
    assert!(check_action_start_capacity(&who, MAX_CHANGE_ACTIONS_PER_WORK, 0).is_err());
    assert!(check_shared_body_size(Some(10), 10).is_ok());
    assert!(check_shared_body_size(Some(10), 11).is_err());
    assert_eq!(
        action_capture_bytes(10).unwrap(),
        work_payload_row_bytes(10).unwrap() * 2
    );
}
