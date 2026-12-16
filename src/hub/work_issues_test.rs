use super::super::store::{ForgeIdentity, User};
use super::super::work::{ClaimStatus, WorkSource, WorkState};
use super::*;

const WORK_ID: &str = "wrk_00000000000000000000000000000001";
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

fn sample_issue(number: i64) -> IssueIdentity {
    IssueIdentity {
        provider: "github".into(),
        host: "github.com".into(),
        repository_id: REPOSITORY_ID,
        number,
    }
}

fn sample_item(generation: i64, updated_seq: i64, issue_link: Option<IssueIdentity>) -> WorkItem {
    WorkItem {
        initial_issue_choice: WorkIssueChoice::default(),
        issue_link,
        id: WORK_ID.into(),
        repository: "acme/widgets".into(),
        owner: "usr_1".into(),
        owner_login: "alice".into(),
        source: WorkSource::Native {
            request_key: "req-1".into(),
        },
        title: "Issue link test".into(),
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

fn sample_update(
    operation_id: &str,
    generation: i64,
    expected_updated_seq: i64,
    link: Option<IssueIdentity>,
) -> WorkIssueLinkUpdate {
    WorkIssueLinkUpdate {
        work_id: WORK_ID.into(),
        operation_id: operation_id.into(),
        generation,
        session: "lead".into(),
        expected_updated_seq,
        link,
    }
}

#[test]
fn removal_requires_explicit_null_and_choices_are_strict() {
    let mut value = serde_json::json!({"work_id":WORK_ID, "operation_id":"remove", "generation":1, "session":"lead", "expected_updated_seq":1});
    assert!(serde_json::from_value::<WorkIssueLinkUpdate>(value.clone()).is_err());
    value["link"] = serde_json::Value::Null;
    assert!(
        serde_json::from_value::<WorkIssueLinkUpdate>(value)
            .unwrap()
            .link
            .is_none()
    );
    assert!(
        serde_json::from_value::<WorkIssueChoice>(serde_json::json!({"kind":"none_applies"}))
            .is_err()
    );
    assert!(
        serde_json::from_value::<WorkIssueChoice>(
            serde_json::json!({"kind":"not_provided","extra":true})
        )
        .is_err()
    );
}

#[test]
fn decide_and_finish_cover_set_remove_and_exact_deltas() {
    let who = sample_who("tok_lead", false);
    let item = sample_item(1, 5, None);
    let issue = sample_issue(42);
    let set_update = sample_update("op-set", 1, 5, Some(issue.clone()));
    let set_req = request_envelope(&set_update).unwrap();

    let IssueLinkDecision::Apply(mut write) =
        decide_issue_link_set(&who, item.clone(), None, &set_update, &set_req, 200).unwrap()
    else {
        panic!("expected Apply");
    };
    assert_eq!(write.item.issue_link, Some(issue.clone()));
    assert_eq!(write.item.updated_at, 200);
    assert_eq!(write.event.kind, "work_issue_link");
    let data: serde_json::Value = serde_json::from_str(&write.event.data).unwrap();
    assert_eq!(data["operation"], "issue_link_set");
    assert_eq!(data["provenance"], "caller_asserted");

    write.item.updated_seq = 6;
    let snapshot = serde_json::to_string(&write.item).unwrap();
    let prev_bytes = work_payload_row_bytes(serde_json::to_string(&item).unwrap().len()).unwrap();
    let expected_delta = work_transition_payload_bytes(&snapshot, &write.event).unwrap()
        - prev_bytes
        + work_payload_row_bytes(set_req.len()).unwrap();
    let (payload_delta, result) = write.finish(&set_update, &snapshot, prev_bytes).unwrap();
    assert_eq!(payload_delta, expected_delta);
    assert!(!result.receipt.replayed);
    assert_eq!(result.receipt.event_seq, 6);
    assert_eq!(result.item.issue_link, Some(issue));

    // Remove link (Some -> None)
    let remove_update = sample_update("op-remove", 1, 6, None);
    let remove_req = request_envelope(&remove_update).unwrap();
    let IssueLinkDecision::Apply(mut rm_write) =
        decide_issue_link_set(&who, result.item, None, &remove_update, &remove_req, 210).unwrap()
    else {
        panic!("expected Apply");
    };
    let rm_data: serde_json::Value = serde_json::from_str(&rm_write.event.data).unwrap();
    assert_eq!(rm_data["operation"], "issue_link_remove");
    rm_write.item.updated_seq = 7;
    let rm_snap = serde_json::to_string(&rm_write.item).unwrap();
    let (_, rm_result) = rm_write
        .finish(&remove_update, &rm_snap, prev_bytes)
        .unwrap();
    assert_eq!(rm_result.item.issue_link, None);
}

#[test]
fn decide_replays_after_takeover_and_refuses_invalid_states() {
    let who = sample_who("tok_lead", false);
    let committed = sample_item(1, 6, Some(sample_issue(42)));
    let mut current = sample_item(2, 9, None);
    current.lead_token = "tok_next".into();
    current.lead_session = "next".into();
    let update = sample_update("op-1", 1, 5, Some(sample_issue(42)));
    let req = request_envelope(&update).unwrap();
    let op = StoredWorkOp {
        request: req.clone(),
        committed_snapshot: serde_json::to_string(&committed).unwrap(),
        event_seq: 6,
    };

    let IssueLinkDecision::Replay(replayed) =
        decide_issue_link_set(&who, current, Some(&op), &update, &req, 300).unwrap()
    else {
        panic!("expected Replay");
    };
    assert!(replayed.receipt.replayed);
    assert_eq!(replayed.receipt.generation, 1);
    assert_eq!(replayed.receipt.event_seq, 6);
    assert_eq!(replayed.item.generation, 2);

    // Collision
    let colliding = StoredWorkOp {
        request: "{\"operation\":\"other\"}".into(),
        committed_snapshot: serde_json::to_string(&committed).unwrap(),
        event_seq: 4,
    };
    assert!(matches!(
        decide_issue_link_set(&who, committed.clone(), Some(&colliding), &update, &req, 300),
        Err(HubError::Invalid(msg)) if msg == "operation_id was already used for another request"
    ));

    // Non-native work refused
    let mut forge_item = sample_item(1, 5, None);
    forge_item.source = WorkSource::Forge {
        provider: "github".into(),
        host: "github.com".into(),
        repository: "acme/widgets".into(),
        issue: "7".into(),
    };
    assert!(matches!(
        decide_issue_link_set(&who, forge_item, None, &update, &req, 300),
        Err(HubError::Invalid(msg)) if msg == "issue link updates apply only to native Work"
    ));

    // Read-only refused
    let ro = sample_who("tok_lead", true);
    assert!(matches!(
        decide_issue_link_set(&ro, sample_item(1, 5, None), None, &update, &req, 300),
        Err(HubError::Unauthorized)
    ));

    // Stale seq & unchanged link refused
    let stale = sample_update("op-stale", 1, 4, Some(sample_issue(42)));
    let stale_req = request_envelope(&stale).unwrap();
    assert!(matches!(
        decide_issue_link_set(&who, sample_item(1, 5, None), None, &stale, &stale_req, 300),
        Err(HubError::Invalid(msg)) if msg == "issue link receipt expired or Work changed"
    ));
    let same = sample_update("op-same", 1, 5, Some(sample_issue(42)));
    let same_req = request_envelope(&same).unwrap();
    assert!(matches!(
        decide_issue_link_set(&who, sample_item(1, 5, Some(sample_issue(42))), None, &same, &same_req, 300),
        Err(HubError::Invalid(msg)) if msg == "issue relationship is unchanged"
    ));
}
