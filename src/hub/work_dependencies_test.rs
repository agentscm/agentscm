use std::collections::BTreeMap;

use super::super::work::{
    ClaimStatus, WorkItem, WorkSource, WorkState, work_event_payload_bytes, work_payload_row_bytes,
};
use super::super::work_issues::WorkIssueChoice;
use super::super::work_links::WorkPrLinkTarget;
use super::super::work_reconciliation::{
    ConditionState, PrerequisiteCondition, PrerequisiteRequirement, PrerequisiteVersion,
    PullEvidence, ReconciliationEvidence, WorkDeclarations, WorkDeclarationsView,
};
use super::*;

const WORK_A: &str = "wrk_0000000000000000000000000000000a";
const WORK_B: &str = "wrk_0000000000000000000000000000000b";
const WORK_C: &str = "wrk_0000000000000000000000000000000c";

fn sample_item(id: &str, state: WorkState, generation: i64, updated_seq: i64) -> WorkItem {
    WorkItem {
        initial_issue_choice: WorkIssueChoice::default(),
        issue_link: None,
        id: id.into(),
        repository: "acme/widgets".into(),
        owner: "usr_1".into(),
        owner_login: "alice".into(),
        source: WorkSource::Native {
            request_key: format!("req-{id}"),
        },
        title: format!("Work {id}"),
        description: None,
        state,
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

fn empty_evidence(
    prerequisites: Vec<PrerequisiteVersion>,
    pulls: Vec<PullEvidence>,
) -> ReconciliationEvidence {
    ReconciliationEvidence {
        provider: "github".into(),
        host: "github.com".into(),
        repository_id: Some(101),
        merge_through: 10,
        merge_floor: 0,
        sources: Vec::new(),
        pulls,
        prerequisites,
    }
}

fn declared_view(
    work_id: &str,
    generation: i64,
    declaration_seq: i64,
    prerequisites: Vec<PrerequisiteCondition>,
) -> WorkDeclarationsView {
    WorkDeclarationsView {
        schema_version: 2,
        work_id: work_id.into(),
        generation,
        updated_seq: declaration_seq,
        declaration_seq,
        compatibility_link: None,
        declarations: WorkDeclarations {
            links: Vec::new(),
            prerequisites,
        },
    }
}

#[test]
fn project_and_legacy_start_declarations_preserve_admitted_seq_and_versions() {
    let start_view = legacy_start_declarations(&[WORK_B.into(), WORK_C.into()]);
    assert_eq!(start_view.declarations.prerequisites.len(), 2);
    assert_eq!(
        start_view.declarations.prerequisites[0].id,
        format!("legacy-{WORK_B}")
    );

    let evidence = empty_evidence(
        vec![PrerequisiteVersion {
            work_id: WORK_B.into(),
            updated_seq: Some(42),
        }],
        Vec::new(),
    );
    let unadmitted = project(&start_view, &evidence, false, 500);
    assert_eq!(unadmitted.declaration_seq, None);
    assert_eq!(unadmitted.observed_at, 500);
    assert_eq!(unadmitted.conditions[0].prerequisite_updated_seq, Some(42));
    assert_eq!(unadmitted.conditions[1].prerequisite_updated_seq, None);
    assert_eq!(
        unadmitted.conditions[0].disposition.state,
        ConditionState::Unknown
    );

    let admitted = project(
        &declared_view(WORK_A, 1, 7, start_view.declarations.prerequisites),
        &evidence,
        true,
        501,
    );
    assert_eq!(admitted.declaration_seq, Some(7));
}

#[test]
fn plan_refresh_skips_empty_untracked_work_and_inherits_previous_fanout() {
    let empty = declared_view(WORK_A, 1, 5, Vec::new());
    assert!(plan_refresh(&empty, None, None).unwrap().is_none());
    assert!(plan_refresh(&empty, None, Some(true)).unwrap().is_none());

    // Fanout incomplete forces a notice even with no prerequisites.
    let incomplete = plan_refresh(&empty, None, Some(false))
        .unwrap()
        .expect("incomplete fanout must produce a plan");
    assert!(!incomplete.fanout_complete);

    // Existing record with incomplete fanout inherits false when caller passes None.
    let prior = DependencyNoticeRecord {
        work_id: WORK_A.into(),
        generation: 1,
        declaration_seq: 5,
        semantic_version: 0,
        semantic_fingerprint: "fp".into(),
        evidence_digest: "dig".into(),
        conditions: Vec::new(),
        notification_fanout_complete: false,
        prerequisites: Vec::new(),
        transitions: Vec::new(),
        recipients: vec![WORK_A.into()],
    };
    let prior_json = serde_json::to_string(&prior).unwrap();
    let inherited = plan_refresh(&empty, Some(&prior_json), None)
        .unwrap()
        .expect("existing notice must produce plan");
    assert!(!inherited.fanout_complete);

    assert!(matches!(
        plan_refresh(&empty, Some("{bad"), None),
        Err(HubError::Unavailable(_))
    ));
}

#[test]
fn decide_refresh_emits_transitions_increments_semantic_version_and_suppresses_polling_noops() {
    let target_pr = WorkPrLinkTarget {
        repository_id: 101,
        number: 55,
        head_sha: "a".repeat(40),
    };
    let declared = declared_view(
        WORK_A,
        1,
        5,
        vec![PrerequisiteCondition {
            id: "pr-cond".into(),
            requirement: PrerequisiteRequirement::MergedPullRequest {
                work_id: WORK_B.into(),
                target: target_pr.clone(),
            },
        }],
    );
    let item = sample_item(WORK_A, WorkState::Active, 1, 5);
    let prereq_active = sample_item(WORK_B, WorkState::Active, 1, 3);
    let mut prereqs = BTreeMap::from([(WORK_B.to_owned(), Some(prereq_active))]);
    let evidence = empty_evidence(
        vec![PrerequisiteVersion {
            work_id: WORK_B.into(),
            updated_seq: Some(3),
        }],
        Vec::new(),
    );

    // 1. Initial write produces semantic_version 0 and exact payload delta.
    let plan1 = plan_refresh(&declared, None, Some(true)).unwrap().unwrap();
    let write1 = decide_refresh(&item, &declared, None, &plan1, &prereqs, &evidence, 200)
        .unwrap()
        .expect("first refresh must write");
    let rec1: DependencyNoticeRecord = serde_json::from_str(&write1.snapshot).unwrap();
    assert_eq!(rec1.semantic_version, 0);
    assert_eq!(rec1.recipients, vec![WORK_A, WORK_B]);
    assert!(rec1.transitions.is_empty());
    assert_eq!(write1.event.kind, "work_pr_link");
    assert_eq!(write1.event.subject, WORK_A);
    assert_eq!(write1.event.at, 200);
    let expected_delta1 = work_payload_row_bytes(write1.snapshot.len()).unwrap()
        + work_event_payload_bytes(&write1.event).unwrap();
    assert_eq!(write1.payload_delta, expected_delta1);

    // 2. Polling-only evidence change with same semantic fingerprint and versions is a no-op.
    let mut polled_evidence = evidence.clone();
    polled_evidence.merge_through = 99;
    let plan2 = plan_refresh(&declared, Some(&write1.snapshot), None)
        .unwrap()
        .unwrap();
    assert!(
        decide_refresh(
            &item,
            &declared,
            Some(&write1.snapshot),
            &plan2,
            &prereqs,
            &polled_evidence,
            210,
        )
        .unwrap()
        .is_none()
    );

    // 3. Handover + closed_unmerged PR transitions bump semantic_version to 1 and subtract old row bytes.
    prereqs.insert(
        WORK_B.to_owned(),
        Some(sample_item(WORK_B, WorkState::Handover, 2, 8)),
    );
    let closed_evidence = empty_evidence(
        vec![PrerequisiteVersion {
            work_id: WORK_B.into(),
            updated_seq: Some(8),
        }],
        vec![PullEvidence {
            target: target_pr.clone(),
            merges: Vec::new(),
            observed_at_ms: Some(220_000),
            observed_state: "closed_unmerged".into(),
            observed_head: Some(target_pr.head_sha.clone()),
            observed_merge_sha: None,
        }],
    );
    let write3 = decide_refresh(
        &item,
        &declared,
        Some(&write1.snapshot),
        &plan2,
        &prereqs,
        &closed_evidence,
        220,
    )
    .unwrap()
    .expect("semantic transition must write");
    let rec3: DependencyNoticeRecord = serde_json::from_str(&write3.snapshot).unwrap();
    assert_eq!(rec3.semantic_version, 1);
    assert_eq!(rec3.transitions.len(), 2);
    assert!(matches!(
        &rec3.transitions[0],
        DependencyTransition::WorkHandover { work_id, generation: 2, updated_seq: 8, .. }
            if work_id == WORK_B
    ));
    assert!(matches!(
        &rec3.transitions[1],
        DependencyTransition::PullRequestClosed { number: 55, .. }
    ));
    let expected_delta3 = work_payload_row_bytes(write3.snapshot.len()).unwrap()
        - work_payload_row_bytes(write1.snapshot.len()).unwrap()
        + work_event_payload_bytes(&write3.event).unwrap();
    assert_eq!(write3.payload_delta, expected_delta3);
}

#[test]
fn decide_add_legacy_dedups_sorts_enforces_bound_and_computes_delta() {
    let base = WorkDeclarations {
        links: Vec::new(),
        prerequisites: vec![PrerequisiteCondition {
            id: format!("legacy-{WORK_B}"),
            requirement: PrerequisiteRequirement::LegacyWork {
                work_id: WORK_B.into(),
            },
        }],
    };
    assert!(decide_add_legacy(&base, &[]).unwrap().is_none());
    assert!(
        decide_add_legacy(&base, &[WORK_B.into()])
            .unwrap()
            .is_none()
    );

    let added = decide_add_legacy(&base, &[WORK_A.into(), WORK_B.into()])
        .unwrap()
        .expect("new legacy edge must produce write");
    let parsed: WorkDeclarations = serde_json::from_str(&added.snapshot).unwrap();
    assert_eq!(parsed.prerequisites.len(), 2);
    assert_eq!(parsed.prerequisites[0].id, format!("legacy-{WORK_A}"));
    assert_eq!(parsed.prerequisites[1].id, format!("legacy-{WORK_B}"));
    let old_json = serde_json::to_string(&base).unwrap();
    assert_eq!(
        added.payload_delta,
        work_payload_row_bytes(added.snapshot.len()).unwrap()
            - work_payload_row_bytes(old_json.len()).unwrap()
    );

    let too_many: Vec<String> = (0..101).map(|i| format!("wrk_{i:032x}")).collect();
    assert!(matches!(
        decide_add_legacy(&WorkDeclarations::default(), &too_many),
        Err(HubError::Invalid(msg)) if msg == "too many durable prerequisite conditions"
    ));
}

#[test]
fn notice_page_builder_enforces_byte_budget_and_cursor_semantics() {
    let record = DependencyNoticeRecord {
        work_id: WORK_A.into(),
        generation: 1,
        declaration_seq: 5,
        semantic_version: 0,
        semantic_fingerprint: "fp".into(),
        evidence_digest: "dig".into(),
        conditions: Vec::new(),
        notification_fanout_complete: true,
        prerequisites: Vec::new(),
        transitions: Vec::new(),
        recipients: vec![WORK_A.into()],
    };
    let rec_json = serde_json::to_string(&record).unwrap();
    let proj = WorkDependencyProjection {
        declaration_seq: Some(5),
        conditions: Vec::new(),
        evidence_digest: "dig".into(),
        observed_at: 100,
    };

    // Complete page advances next_after to through.
    let mut b = NoticePageBuilder::new(20, 0, false, true);
    assert!(b.try_push(10, &rec_json, proj.clone()).unwrap());
    let page = b.finish();
    assert!(page.complete);
    assert_eq!(page.next_after, 20);
    assert_eq!(page.notices.len(), 1);
    assert!(delivery_should_advance(0, &page));
    assert!(delivery_visible(page).is_some());

    // Incomplete page (has_more_rows) stops next_after at last included notice sequence.
    let mut b2 = NoticePageBuilder::new(20, 0, true, false);
    assert!(b2.try_push(10, &rec_json, proj.clone()).unwrap());
    let page2 = b2.finish();
    assert!(!page2.complete);
    assert_eq!(page2.next_after, 10);
    assert!(!page2.coverage_complete);

    // Oversized notice triggers byte budget break and marks page incomplete.
    let mut huge_proj = proj;
    huge_proj.evidence_digest = "x".repeat(MAX_DEPENDENCY_PAGE_BYTES + 1);
    let mut b3 = NoticePageBuilder::new(20, 5, false, true);
    assert!(!b3.try_push(10, &rec_json, huge_proj).unwrap());
    let page3 = b3.finish();
    assert!(!page3.complete);
    assert_eq!(page3.next_after, 5);
    assert!(page3.notices.is_empty());
    assert!(!delivery_should_advance(5, &page3));
    assert!(delivery_visible(page3).is_none());

    // Helper checks.
    assert!(enforce_capacity(WorkState::Active));
    assert!(enforce_capacity(WorkState::Blocked));
    assert!(!enforce_capacity(WorkState::Finished));
    assert_eq!(owner_notices_query().limit, 100);
    assert_eq!(delivery_query("s1", 7).limit, 3);
}
