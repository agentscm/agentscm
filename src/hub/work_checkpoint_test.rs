use super::super::store::{ForgeIdentity, User};
use super::super::work::{
    AUTO_PAUSE_SUMMARY, CheckpointKind, ClaimStatus, SourceRef, StoredWorkOp, WorkCheckpoint,
    WorkItem, WorkSource, WorkState, WorkWho, encode_json,
};
use super::super::work_issues::WorkIssueChoice;
use super::super::work_transition::{
    ActorVia, ReservationBasis, TerminalOutcome, WorkTransitionActor, WorkTransitionKind,
    WorkTransitionRequest,
};
use super::*;

fn sample_who() -> WorkWho {
    WorkWho {
        token: "tok_1".into(),
        repository: "acme/widgets".into(),
        repository_id: Some(101),
        agent: "claude".into(),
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

fn checkout_one() -> String {
    format!("checkout_{}", "a".repeat(64))
}

fn checkout_other() -> String {
    format!("checkout_{}", "b".repeat(64))
}

fn sample_item() -> WorkItem {
    WorkItem {
        id: "wrk_00000000000000000000000000000001".into(),
        repository: "acme/widgets".into(),
        owner: "usr_1".into(),
        owner_login: "alice".into(),
        title: "Consolidate stores".into(),
        description: None,
        source: WorkSource::Native {
            request_key: "req_1".into(),
        },
        issue_link: None,
        initial_issue_choice: WorkIssueChoice::NotProvided {},
        state: WorkState::Active,
        claim_status: ClaimStatus::Active,
        generation: 2,
        lead_token: "tok_1".into(),
        lead_agent: "claude".into(),
        lead_session: "sess_1".into(),
        participants: Vec::new(),
        scope: vec!["src/a.rs".into(), "src/b.rs".into()],
        finished_paths: Vec::new(),
        branch: Some("feat/one".into()),
        branches: vec!["feat/one".into()],
        worktree: None,
        checkout_id: Some(checkout_one()),
        checkouts: Vec::new(),
        current: None,
        blocker: None,
        next_action: None,
        depends_on: vec!["wrk_00000000000000000000000000000009".into()],
        related_work: Vec::new(),
        created_at: 10,
        created_seq: 1,
        updated_at: 20,
        last_checkin_at: 20,
        reported_at: None,
        updated_seq: 5,
    }
}

fn sample_checkpoint() -> WorkCheckpoint {
    WorkCheckpoint {
        work_id: "wrk_00000000000000000000000000000001".into(),
        operation_id: "op_chk_1".into(),
        generation: 2,
        session: "sess_1".into(),
        expected_updated_seq: Some(5),
        kind: CheckpointKind::Progress,
        summary: "Refactored core".into(),
        next_action: Some("Run tests".into()),
        scope: Some(vec!["src/a.rs".into()]),
        branch: None,
        branches: None,
        worktree: None,
        checkout_id: Some(checkout_one()),
        resolve_blocker: false,
        source_refs: Vec::new(),
        depends_on: vec![
            "wrk_00000000000000000000000000000009".into(),
            "wrk_00000000000000000000000000000002".into(),
        ],
        related_work: Vec::new(),
        finished_paths: None,
    }
}

#[test]
fn replay_checkpoint_verifies_request_lead_and_checkout_binding() {
    let item = sample_item();
    let checkpoint = sample_checkpoint();
    let request = prepare_request(&checkpoint).unwrap();
    let op = StoredWorkOp {
        request: request.clone(),
        committed_snapshot: encode_json(&item).unwrap(),
        event_seq: 11,
    };

    let replayed = replay_checkpoint(&op, item.clone(), "tok_1", &checkpoint, &request).unwrap();
    assert!(replayed.receipt.replayed);
    assert_eq!(replayed.receipt.event_seq, 11);
    assert_eq!(replayed.receipt.generation, 2);

    // Mismatched request payload is rejected.
    assert!(matches!(
        replay_checkpoint(&op, item.clone(), "tok_1", &checkpoint, "{}"),
        Err(HubError::Invalid(msg)) if msg == "checkpoint operation_id was already used for another request"
    ));

    // Another lead session cannot replay the receipt.
    assert!(matches!(
        replay_checkpoint(&op, item.clone(), "tok_other", &checkpoint, &request),
        Err(HubError::Invalid(msg)) if msg == "checkpoint operation belongs to another lead session"
    ));

    // A scope-bearing replay from a different checkout is refused.
    let mut foreign_checkout = checkpoint.clone();
    foreign_checkout.checkout_id = Some(checkout_other());
    let err =
        replay_checkpoint(&op, item.clone(), "tok_1", &foreign_checkout, &request).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("Target this Work's assigned Git checkout")
            && msg.contains(&checkout_one())
            && msg.contains("hand over or supersede")
            && msg.contains("related_work"),
        "unexpected error: {msg}"
    );

    // A Work with a registered second checkout replays from it, but not from an unregistered one.
    let mut two = item;
    two.set_checkouts(vec![checkout_one(), checkout_other()]);
    let op = StoredWorkOp {
        request: request.clone(),
        committed_snapshot: encode_json(&two).unwrap(),
        event_seq: 11,
    };
    replay_checkpoint(&op, two.clone(), "tok_1", &foreign_checkout, &request).unwrap();
    foreign_checkout.checkout_id = Some(format!("checkout_{}", "c".repeat(64)));
    assert!(replay_checkpoint(&op, two, "tok_1", &foreign_checkout, &request).is_err());
}

#[test]
fn state_lead_sequence_and_prior_version_checks_preserve_refusal_classes() {
    let who = sample_who();
    let mut item = sample_item();
    let mut cp = sample_checkpoint();

    assert!(!check_state_and_lead(&item, &who, "tok_1", &cp).unwrap());

    item.state = WorkState::Finished;
    assert!(matches!(
        check_state_and_lead(&item, &who, "tok_1", &cp),
        Err(HubError::Invalid(msg)) if msg == "finished work accepts no checkpoint; reopen it first"
    ));

    item.state = WorkState::Active;
    cp.generation = 1;
    assert!(matches!(
        check_state_and_lead(&item, &who, "tok_1", &cp),
        Err(HubError::Invalid(msg)) if msg.contains("generation is fenced")
    ));

    // Sequence conflict classification: clean conflict vs expired/missing receipt.
    assert!(matches!(
        sequence_conflict_error(5, 8, 3, false),
        HubError::WorkCheckpointSequenceConflict { current_seq: 8 }
    ));
    assert!(matches!(
        sequence_conflict_error(2, 8, 3, false),
        HubError::Invalid(msg) if msg.contains("expired or work changed")
    ));
    assert!(matches!(
        sequence_conflict_error(5, 8, 3, true),
        HubError::Invalid(msg) if msg.contains("expired or work changed")
    ));

    // Missing expected_updated_seq returns a structured Input error.
    let mut no_seq = sample_checkpoint();
    no_seq.expected_updated_seq = None;
    assert!(matches!(
        require_expected_seq(&no_seq, true, None, WorkState::Active),
        Err(HubError::Input(_))
    ));

    // PriorWorkVersion validation short-circuits on wrong work_id and missing versions.
    let mut with_refs = sample_checkpoint();
    with_refs.source_refs = vec![
        SourceRef::Work {
            work_id: "wrk_00000000000000000000000000000002".into(),
        },
        SourceRef::PriorWorkVersion {
            work_id: with_refs.work_id.clone(),
            event_seq: 4,
        },
    ];
    assert_eq!(
        referenced_work_ids(&with_refs),
        vec!["wrk_00000000000000000000000000000002"]
    );
    assert!(validate_prior_version_refs(&with_refs, |_, seq| Ok(seq == 4)).is_ok());
    assert!(matches!(
        validate_prior_version_refs(&with_refs, |_, _| Ok(false)),
        Err(HubError::Invalid(msg)) if msg == "prior work version is unavailable"
    ));
}

#[test]
fn apply_checkpoint_updates_state_tracks_added_legacy_and_dropped_scope() {
    let who = sample_who();
    let mut item = sample_item();
    let cp = sample_checkpoint();
    let applied = apply_checkpoint(
        &mut item,
        &who,
        "tok_1",
        &cp,
        Vec::new(),
        Some(vec!["src/a.rs".into()]),
        true,
        50,
    )
    .unwrap();
    assert_eq!(applied.event.kind, "work_checkpoint");
    assert_eq!(
        applied.added_legacy,
        vec!["wrk_00000000000000000000000000000002"]
    );
    assert_eq!(applied.dropped_scope, vec!["src/b.rs"]);
    assert_eq!(item.last_checkin_at, 50);
    assert_eq!(item.reported_at, None);

    // Auto-pause preserves the prior checkin timestamp in reported_at.
    let mut auto_pause = sample_checkpoint();
    auto_pause.kind = CheckpointKind::Pause;
    auto_pause.summary = AUTO_PAUSE_SUMMARY.into();
    apply_checkpoint(
        &mut item,
        &who,
        "tok_1",
        &auto_pause,
        Vec::new(),
        None,
        true,
        90,
    )
    .unwrap();
    assert_eq!(item.reported_at, Some(50));
}

#[test]
fn transition_actor_replay_and_prior_helpers_match_store_rules() {
    let who = sample_who();
    let mut disabled = who.owner.clone();
    disabled.disabled = true;
    let disabled_actor = WorkTransitionActor::Person {
        user: &disabled,
        repository: "acme/widgets",
        repository_id: 101,
        is_admin: false,
    };
    assert!(matches!(
        resolve_transition_actor(&disabled_actor, |_| unreachable!()),
        Err(HubError::Unauthorized)
    ));

    let agent_actor = WorkTransitionActor::Agent { token: "tok_1" };
    let (resolved, via) = resolve_transition_actor(&agent_actor, |_| Ok(sample_who())).unwrap();
    assert_eq!(resolved.token, "tok_1");
    assert_eq!(via, ActorVia::Agent);

    let item = sample_item();
    // Active Work drops a stray terminal_outcome column at the storage boundary.
    let prior = prior_from_columns(&item, Some("completed"), Some("retained"));
    assert_eq!(
        prior.lifecycle,
        crate::hub::work_lifecycle::WorkLifecycleState::Unfinished {
            state: crate::hub::work_lifecycle::UnfinishedState::Active,
            reservation: Some(ReservationBasis::Admitted),
        }
    );
    // Finished Work drops a stray reservation_basis column at the storage boundary.
    let mut finished = sample_item();
    finished.state = WorkState::Finished;
    let finished_prior = prior_from_columns(&finished, Some("completed"), Some("retained"));
    assert_eq!(
        finished_prior.lifecycle,
        crate::hub::work_lifecycle::WorkLifecycleState::Finished {
            outcome: Some(TerminalOutcome::Completed),
        }
    );

    let req = WorkTransitionRequest {
        work_id: item.id.clone(),
        operation_id: "op_tr_1".into(),
        generation: 2,
        expected_updated_seq: 5,
        transition: WorkTransitionKind::Release,
        reason: "done".into(),
        session: Some("sess_1".into()),
        superseded_by: None,
        participants: Vec::new(),
        paths: Vec::new(),
    };
    let op = StoredWorkOp {
        request: "env".into(),
        committed_snapshot: encode_json(&item).unwrap(),
        event_seq: 19,
    };
    let replayed = replay_transition(&op, item, &req, "env").unwrap();
    let receipt = replayed.receipt.unwrap();
    assert!(receipt.replayed);
    assert_eq!(receipt.generation, 2);
    assert_eq!(receipt.event_seq, 19);
}
