use super::super::store::{ForgeIdentity, User};
use super::super::work::{ClaimStatus, WorkSource, WorkState};
use super::super::work_issues::WorkIssueChoice;
use super::super::work_links::WorkPrLinkTarget;
use super::super::work_reconciliation::{
    DeclaredPrLink, PrerequisiteCondition, PrerequisiteRequirement,
};
use super::*;

const WORK_ID: &str = "wrk_00000000000000000000000000000001";
const PREREQ_ID: &str = "wrk_00000000000000000000000000000002";
const REPOSITORY_ID: i64 = 101;

fn sample_who(token: &str, read_only: bool) -> WorkWho {
    WorkWho {
        token: token.into(),
        repository: "acme/widgets".into(),
        repository_id: Some(REPOSITORY_ID),
        agent: "agent1".into(),
        read_only,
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

fn sample_item(generation: i64, updated_seq: i64) -> WorkItem {
    WorkItem {
        initial_issue_choice: WorkIssueChoice::default(),
        issue_link: None,
        id: WORK_ID.into(),
        repository: "acme/widgets".into(),
        owner: "usr_1".into(),
        owner_login: "alice".into(),
        source: WorkSource::Native {
            request_key: "req-1".into(),
        },
        title: "Declarations test".into(),
        description: None,
        state: WorkState::Active,
        claim_status: ClaimStatus::Active,
        last_checkin_at: 100,
        reported_at: None,
        generation,
        lead_token: "tok_lead".into(),
        lead_agent: "agent1".into(),
        lead_session: "lead".into(),
        participants: Vec::new(),
        scope: vec!["src/lib.rs".into()],
        finished_paths: Vec::new(),
        branch: None,
        branches: Vec::new(),
        worktree: None,
        checkout_id: None,
        checkouts: Vec::new(),
        next_action: None,
        current: None,
        blocker: None,
        depends_on: Vec::new(),
        related_work: Vec::new(),
        created_at: 100,
        updated_at: 100,
        created_seq: 1,
        updated_seq,
    }
}

fn target(number: i64, ch: &str) -> WorkPrLinkTarget {
    WorkPrLinkTarget {
        repository_id: REPOSITORY_ID,
        number,
        head_sha: ch.repeat(40),
    }
}

#[test]
fn prepare_decide_and_finish_normalize_and_compute_exact_deltas() {
    let who = sample_who("tok_lead", false);
    let item = sample_item(1, 5);
    let update = WorkDeclarationsUpdate {
        work_id: WORK_ID.into(),
        operation_id: "decl-1".into(),
        generation: 1,
        session: "lead".into(),
        expected_updated_seq: 5,
        declarations: WorkDeclarations {
            links: vec![
                DeclaredPrLink {
                    id: "second".into(),
                    target: target(22, "b"),
                },
                DeclaredPrLink {
                    id: "first".into(),
                    target: target(21, "a"),
                },
            ],
            prerequisites: vec![PrerequisiteCondition {
                id: "p1".into(),
                requirement: PrerequisiteRequirement::MergedPullRequest {
                    work_id: PREREQ_ID.into(),
                    target: target(20, "c"),
                },
            }],
        },
    };
    let prepared = prepare_declarations_request(&who, &update).unwrap();
    assert_eq!(prepared.repository_id, REPOSITORY_ID);
    assert_eq!(prepared.canonical.declarations.links[0].id, "first");
    assert_eq!(prepared.canonical.declarations.targets(), vec![PREREQ_ID]);

    // First write against declaration_seq == 0 succeeds even if old matches.
    let empty_old = serde_json::to_string(&WorkDeclarations::default()).unwrap();
    let mut write =
        decide_declarations_set(&who, item.clone(), &empty_old, 0, &prepared, 200).unwrap();
    assert_eq!(write.item.updated_at, 200);
    assert_eq!(write.event.kind, "work_pr_link");
    let event_data: serde_json::Value = serde_json::from_str(&write.event.data).unwrap();
    assert_eq!(event_data["operation"], "declarations_set");
    assert_eq!(event_data["repository_id"], REPOSITORY_ID);

    write.item.updated_seq = 6;
    let work_snapshot = serde_json::to_string(&write.item).unwrap();
    let prev_item_bytes =
        work_payload_row_bytes(serde_json::to_string(&item).unwrap().len()).unwrap();
    let (payload_delta, receipt) = write
        .finish(&update, &work_snapshot, prev_item_bytes)
        .unwrap();
    let expected_delta = work_transition_payload_bytes(&work_snapshot, &write.event).unwrap()
        - prev_item_bytes
        + work_payload_row_bytes(prepared.request.len()).unwrap()
        + work_payload_row_bytes(write.declared_snapshot.len()).unwrap()
        - work_payload_row_bytes(empty_old.len()).unwrap();
    assert_eq!(payload_delta, expected_delta);
    assert!(!receipt.replayed);
    assert_eq!(receipt.event_seq, 6);

    // Repeating the same normalized declarations when declaration_seq > 0 is refused.
    assert!(matches!(
        decide_declarations_set(&who, write.item, &write.declared_snapshot, 6, &prepared, 205),
        Err(HubError::Invalid(msg)) if msg == "declarations are unchanged"
    ));
}

#[test]
fn replay_and_decode_declarations_enforce_auth_and_collisions() {
    let who = sample_who("tok_lead", false);
    let committed = sample_item(1, 6);
    let update = WorkDeclarationsUpdate {
        work_id: WORK_ID.into(),
        operation_id: "decl-1".into(),
        generation: 1,
        session: "lead".into(),
        expected_updated_seq: 5,
        declarations: WorkDeclarations::default(),
    };
    let prepared = prepare_declarations_request(&who, &update).unwrap();
    let op = StoredWorkOp {
        request: prepared.request.clone(),
        committed_snapshot: serde_json::to_string(&committed).unwrap(),
        event_seq: 6,
    };

    let receipt =
        decide_declarations_replay(&who, WORK_ID, &op, &update, &prepared.request).unwrap();
    assert!(receipt.replayed);
    assert_eq!(receipt.generation, 1);
    assert_eq!(receipt.event_seq, 6);

    let colliding = StoredWorkOp {
        request: "{\"operation\":\"other\"}".into(),
        committed_snapshot: op.committed_snapshot.clone(),
        event_seq: 4,
    };
    assert!(matches!(
        decide_declarations_replay(&who, WORK_ID, &colliding, &update, &prepared.request),
        Err(HubError::Invalid(msg)) if msg == "operation_id was already used for another request"
    ));

    let ro = sample_who("tok_lead", true);
    assert!(matches!(
        decide_declarations_replay(&ro, WORK_ID, &op, &update, &prepared.request),
        Err(HubError::Unauthorized)
    ));

    assert!(matches!(
        decode_declarations("{bad"),
        Err(HubError::Unavailable(_))
    ));
}
