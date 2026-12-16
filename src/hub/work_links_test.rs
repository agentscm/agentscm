use super::super::store::{ForgeIdentity, User};
use super::super::work::{
    ClaimStatus, StoredWorkOp, WorkItem, WorkSource, WorkState, WorkWho, work_payload_row_bytes,
    work_transition_payload_bytes,
};
use super::super::work_issues::WorkIssueChoice;
use super::super::work_reconciliation::{DeclaredPrLink, WorkDeclarations};
use super::{
    HubError, PrLinkDecision, WorkPrHeadStatus, WorkPrLink, WorkPrLinkTarget, WorkPrLinkUpdate,
    WorkPrSnapshotStatus, decide_pr_link_set, decode_declared_links, decode_pr_link,
    decode_pr_target, request_envelope,
};

const WORK_ID: &str = "wrk_00000000000000000000000000000001";
const REPO: &str = "acme/widgets";
const REPOSITORY_ID: i64 = 101;

fn sample_who(token: &str, repository_id: Option<i64>, read_only: bool) -> WorkWho {
    WorkWho {
        token: token.into(),
        repository: REPO.into(),
        repository_id,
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
        repository: REPO.into(),
        owner: "usr_1".into(),
        owner_login: "alice".into(),
        source: WorkSource::Native {
            request_key: "req-1".into(),
        },
        title: "Work link test".into(),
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
        branch: Some("feat/work-links".into()),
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

fn sample_target(number: i64, ch: &str) -> WorkPrLinkTarget {
    WorkPrLinkTarget {
        repository_id: REPOSITORY_ID,
        number,
        head_sha: ch.repeat(40),
    }
}

fn sample_update(
    operation_id: &str,
    generation: i64,
    expected_updated_seq: i64,
    link: Option<WorkPrLinkTarget>,
) -> WorkPrLinkUpdate {
    WorkPrLinkUpdate {
        work_id: WORK_ID.into(),
        operation_id: operation_id.into(),
        generation,
        session: "lead".into(),
        expected_updated_seq,
        link,
    }
}

#[test]
fn removal_requires_explicit_null_link() {
    let mut value = serde_json::json!({
        "work_id": WORK_ID,
        "operation_id": "remove", "generation": 1, "session": "lead",
        "expected_updated_seq": 1
    });
    assert!(serde_json::from_value::<WorkPrLinkUpdate>(value.clone()).is_err());
    value["link"] = serde_json::Value::Null;
    assert!(
        serde_json::from_value::<WorkPrLinkUpdate>(value)
            .unwrap()
            .link
            .is_none()
    );
}

#[test]
fn decode_helpers_handle_missing_valid_and_corrupt_snapshots() {
    assert_eq!(decode_pr_link(None).unwrap(), None);
    assert_eq!(decode_pr_target(None).unwrap(), None);
    assert!(decode_declared_links(None).unwrap().is_empty());

    let target = sample_target(42, "a");
    let link = WorkPrLink {
        target: target.clone(),
        author: "usr_1".into(),
        token: "tok_lead".into(),
        agent: "agent1".into(),
        session: "lead".into(),
        generation: 1,
        linked_at: 100,
        event_seq: 7,
    };
    let link_json = serde_json::to_string(&link).unwrap();
    assert_eq!(decode_pr_link(Some(&link_json)).unwrap(), Some(link));
    assert_eq!(
        decode_pr_target(Some(&link_json)).unwrap(),
        Some(target.clone())
    );

    let declarations = WorkDeclarations {
        links: vec![DeclaredPrLink {
            id: "primary".into(),
            target: target.clone(),
        }],
        prerequisites: Vec::new(),
    };
    let decl_json = serde_json::to_string(&declarations).unwrap();
    assert_eq!(
        decode_declared_links(Some(&decl_json)).unwrap(),
        vec![target]
    );

    assert!(matches!(
        decode_pr_link(Some("{not json")),
        Err(HubError::Unavailable(_))
    ));
    assert!(matches!(
        decode_pr_target(Some("{not json")),
        Err(HubError::Unavailable(_))
    ));
    assert!(matches!(
        decode_declared_links(Some("{not json")),
        Err(HubError::Unavailable(_))
    ));
}

#[test]
fn request_envelope_is_canonical_and_scoped_to_work_pr_link() {
    let update = sample_update("op-1", 1, 5, Some(sample_target(12, "a")));
    let envelope = request_envelope(&update).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&envelope).unwrap();
    assert_eq!(parsed["operation"], "work_pr_link");
    assert_eq!(
        serde_json::from_value::<WorkPrLinkUpdate>(parsed["update"].clone()).unwrap(),
        update
    );
}

#[test]
fn decide_and_finish_cover_set_replace_and_remove_with_exact_deltas() {
    let who = sample_who("tok_lead", Some(REPOSITORY_ID), false);
    let item = sample_item(1, 5);
    let first_target = sample_target(12, "a");
    let set_update = sample_update("op-set", 1, 5, Some(first_target.clone()));
    let set_req = request_envelope(&set_update).unwrap();

    // 1. Set initial link (None -> Some)
    let PrLinkDecision::Apply(mut write) =
        decide_pr_link_set(&who, item.clone(), None, None, &set_update, &set_req, 200).unwrap()
    else {
        panic!("expected Apply");
    };
    assert_eq!(write.item.updated_at, 200);
    assert_eq!(write.event.kind, "work_pr_link");
    assert_eq!(write.event.subject, WORK_ID);
    assert_eq!(write.event.at, 200);
    let event_data: serde_json::Value = serde_json::from_str(&write.event.data).unwrap();
    assert_eq!(event_data["operation"], "pr_link_set");
    assert_eq!(event_data["repository_id"], REPOSITORY_ID);

    write.item.updated_seq = 6;
    let work_snapshot = serde_json::to_string(&write.item).unwrap();
    let prev_item_bytes =
        work_payload_row_bytes(serde_json::to_string(&item).unwrap().len()).unwrap();
    let commit = write
        .finish(&who, &set_update, &work_snapshot, prev_item_bytes, 200)
        .unwrap();
    let upsert = commit.upsert.as_ref().expect("set must produce upsert");
    assert_eq!(upsert.number, 12);
    assert_eq!(upsert.head_sha, "a".repeat(40));
    assert!(!commit.result.receipt.replayed);
    assert_eq!(commit.result.receipt.event_seq, 6);
    assert_eq!(commit.result.view.updated_seq, 6);
    assert_eq!(
        commit.result.view.snapshot_status,
        WorkPrSnapshotStatus::NotCompared
    );
    assert_eq!(
        commit.result.view.head_status,
        WorkPrHeadStatus::NotCompared
    );
    assert_eq!(
        commit.result.view.link.as_ref().map(|l| &l.target),
        Some(&first_target)
    );
    let expected_delta = work_transition_payload_bytes(&work_snapshot, &write.event).unwrap()
        - prev_item_bytes
        + work_payload_row_bytes(set_req.len()).unwrap()
        + work_payload_row_bytes(upsert.snapshot.len()).unwrap();
    assert_eq!(commit.payload_delta, expected_delta);

    // 2. Replace existing link (Some(first) -> Some(second))
    let old_link_snapshot = upsert.snapshot.clone();
    let second_target = sample_target(13, "b");
    let replace_update = sample_update("op-replace", 1, 6, Some(second_target.clone()));
    let replace_req = request_envelope(&replace_update).unwrap();
    let PrLinkDecision::Apply(mut replace_write) = decide_pr_link_set(
        &who,
        write.item.clone(),
        Some(&old_link_snapshot),
        None,
        &replace_update,
        &replace_req,
        210,
    )
    .unwrap() else {
        panic!("expected Apply");
    };
    replace_write.item.updated_seq = 7;
    let replace_snapshot = serde_json::to_string(&replace_write.item).unwrap();
    let replace_prev_bytes = work_payload_row_bytes(work_snapshot.len()).unwrap();
    let replace_commit = replace_write
        .finish(
            &who,
            &replace_update,
            &replace_snapshot,
            replace_prev_bytes,
            210,
        )
        .unwrap();
    let replaced = replace_commit.upsert.as_ref().unwrap();
    assert_eq!(replaced.number, 13);
    let expected_replace_delta =
        work_transition_payload_bytes(&replace_snapshot, &replace_write.event).unwrap()
            - replace_prev_bytes
            + work_payload_row_bytes(replace_req.len()).unwrap()
            + work_payload_row_bytes(replaced.snapshot.len()).unwrap()
            - work_payload_row_bytes(old_link_snapshot.len()).unwrap();
    assert_eq!(replace_commit.payload_delta, expected_replace_delta);

    // 3. Remove link (Some(second) -> None)
    let remove_update = sample_update("op-remove", 1, 7, None);
    let remove_req = request_envelope(&remove_update).unwrap();
    let PrLinkDecision::Apply(mut remove_write) = decide_pr_link_set(
        &who,
        replace_write.item.clone(),
        Some(&replaced.snapshot),
        None,
        &remove_update,
        &remove_req,
        220,
    )
    .unwrap() else {
        panic!("expected Apply");
    };
    let remove_data: serde_json::Value = serde_json::from_str(&remove_write.event.data).unwrap();
    assert_eq!(remove_data["operation"], "pr_link_remove");
    remove_write.item.updated_seq = 8;
    let remove_snapshot = serde_json::to_string(&remove_write.item).unwrap();
    let remove_prev_bytes = work_payload_row_bytes(replace_snapshot.len()).unwrap();
    let remove_commit = remove_write
        .finish(
            &who,
            &remove_update,
            &remove_snapshot,
            remove_prev_bytes,
            220,
        )
        .unwrap();
    assert!(remove_commit.upsert.is_none());
    assert!(remove_commit.result.view.link.is_none());
    let expected_remove_delta =
        work_transition_payload_bytes(&remove_snapshot, &remove_write.event).unwrap()
            - remove_prev_bytes
            + work_payload_row_bytes(remove_req.len()).unwrap()
            - work_payload_row_bytes(replaced.snapshot.len()).unwrap();
    assert_eq!(remove_commit.payload_delta, expected_remove_delta);
}

#[test]
fn decide_replays_exact_operation_even_after_takeover_and_later_changes() {
    let original_lead = sample_who("tok_lead", Some(REPOSITORY_ID), false);
    let committed_item = sample_item(1, 6);
    let mut current_item = sample_item(2, 9);
    current_item.lead_token = "tok_successor".into();
    current_item.lead_session = "successor".into();

    let update = sample_update("op-1", 1, 5, Some(sample_target(12, "a")));
    let req = request_envelope(&update).unwrap();
    let op = StoredWorkOp {
        request: req.clone(),
        committed_snapshot: serde_json::to_string(&committed_item).unwrap(),
        event_seq: 6,
    };
    let current_link = WorkPrLink {
        target: sample_target(99, "f"),
        author: "usr_2".into(),
        token: "tok_successor".into(),
        agent: "agent2".into(),
        session: "successor".into(),
        generation: 2,
        linked_at: 300,
        event_seq: 9,
    };
    let current_link_json = serde_json::to_string(&current_link).unwrap();

    let PrLinkDecision::Replay(replayed) = decide_pr_link_set(
        &original_lead,
        current_item,
        Some(&current_link_json),
        Some(&op),
        &update,
        &req,
        350,
    )
    .unwrap() else {
        panic!("expected Replay");
    };
    assert!(replayed.receipt.replayed);
    assert_eq!(replayed.receipt.generation, 1);
    assert_eq!(replayed.receipt.event_seq, 6);
    assert_eq!(replayed.view.generation, 2);
    assert_eq!(replayed.view.updated_seq, 9);
    assert_eq!(replayed.view.link, Some(current_link));
}

#[test]
fn decide_refuses_collisions_fences_noops_and_unauthorized_callers() {
    let lead = sample_who("tok_lead", Some(REPOSITORY_ID), false);
    let item = sample_item(1, 5);
    let target = sample_target(12, "a");
    let update = sample_update("op-1", 1, 5, Some(target.clone()));
    let req = request_envelope(&update).unwrap();

    // Operation ID collision with different request payload.
    let colliding = StoredWorkOp {
        request: "{\"operation\":\"different\"}".into(),
        committed_snapshot: serde_json::to_string(&item).unwrap(),
        event_seq: 4,
    };
    assert!(matches!(
        decide_pr_link_set(&lead, item.clone(), None, Some(&colliding), &update, &req, 200),
        Err(HubError::Invalid(msg)) if msg == "operation_id was already used for another request"
    ));

    // Read-only caller is Unauthorized.
    let ro = sample_who("tok_lead", Some(REPOSITORY_ID), true);
    assert!(matches!(
        decide_pr_link_set(&ro, item.clone(), None, None, &update, &req, 200),
        Err(HubError::Unauthorized)
    ));

    // Missing trusted repository_id.
    let untrusted = sample_who("tok_lead", None, false);
    assert!(matches!(
        decide_pr_link_set(&untrusted, item.clone(), None, None, &update, &req, 200),
        Err(HubError::Invalid(msg)) if msg.contains("trusted stable repository ID")
    ));

    // Mismatched link repository_id.
    let mut wrong_repo = update.clone();
    wrong_repo.link.as_mut().unwrap().repository_id = REPOSITORY_ID + 1;
    let wrong_repo_req = request_envelope(&wrong_repo).unwrap();
    assert!(matches!(
        decide_pr_link_set(&lead, item.clone(), None, None, &wrong_repo, &wrong_repo_req, 200),
        Err(HubError::Invalid(msg)) if msg.contains("outside the authorized Work repository")
    ));

    // Wrong generation.
    let wrong_gen = sample_update("op-gen", 2, 5, Some(target.clone()));
    let wrong_gen_req = request_envelope(&wrong_gen).unwrap();
    assert!(matches!(
        decide_pr_link_set(&lead, item.clone(), None, None, &wrong_gen, &wrong_gen_req, 200),
        Err(HubError::Invalid(msg)) if msg == "PR link generation is fenced"
    ));

    // Wrong lead token or session.
    let other_lead = sample_who("tok_other", Some(REPOSITORY_ID), false);
    assert!(matches!(
        decide_pr_link_set(&other_lead, item.clone(), None, None, &update, &req, 200),
        Err(HubError::Invalid(msg)) if msg.contains("current Work owner and lead session")
    ));
    let mut wrong_session = update.clone();
    wrong_session.session = "other".into();
    let wrong_session_req = request_envelope(&wrong_session).unwrap();
    assert!(matches!(
        decide_pr_link_set(&lead, item.clone(), None, None, &wrong_session, &wrong_session_req, 200),
        Err(HubError::Invalid(msg)) if msg.contains("current Work owner and lead session")
    ));

    // Stale expected_updated_seq.
    let stale = sample_update("op-stale", 1, 4, Some(target.clone()));
    let stale_req = request_envelope(&stale).unwrap();
    assert!(matches!(
        decide_pr_link_set(&lead, item.clone(), None, None, &stale, &stale_req, 200),
        Err(HubError::Invalid(msg)) if msg == "PR link receipt expired or Work changed"
    ));

    // Unchanged None -> None.
    let remove_none = sample_update("op-noop-none", 1, 5, None);
    let remove_none_req = request_envelope(&remove_none).unwrap();
    assert!(matches!(
        decide_pr_link_set(&lead, item.clone(), None, None, &remove_none, &remove_none_req, 200),
        Err(HubError::Invalid(msg)) if msg == "PR relationship is unchanged"
    ));

    // Unchanged Some(target) -> Some(target).
    let existing = serde_json::to_string(&WorkPrLink {
        target,
        author: "usr_1".into(),
        token: "tok_lead".into(),
        agent: "agent1".into(),
        session: "lead".into(),
        generation: 1,
        linked_at: 100,
        event_seq: 5,
    })
    .unwrap();
    assert!(matches!(
        decide_pr_link_set(&lead, item.clone(), Some(&existing), None, &update, &req, 200),
        Err(HubError::Invalid(msg)) if msg == "PR relationship is unchanged"
    ));

    // Corrupt stored link JSON.
    assert!(matches!(
        decide_pr_link_set(&lead, item.clone(), Some("{bad"), None, &update, &req, 200),
        Err(HubError::Unavailable(_))
    ));

    // Corrupt stored committed_snapshot JSON on replay.
    let corrupt_op = StoredWorkOp {
        request: req.clone(),
        committed_snapshot: "{bad".into(),
        event_seq: 5,
    };
    assert!(matches!(
        decide_pr_link_set(&lead, item, None, Some(&corrupt_op), &update, &req, 200),
        Err(HubError::Unavailable(_))
    ));
}
