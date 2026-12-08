use super::super::coordination::{PickupState, ResponsePickup};
use super::*;

#[test]
fn handoff_pickups_keep_claim_and_observation_distinct_and_advance_assessment() {
    let rev = "a".repeat(40);
    let holder_id = format!("wrk_{}", "1".repeat(32));
    let waiter_id = format!("wrk_{}", "2".repeat(32));
    let other_id = format!("wrk_{}", "3".repeat(32));
    let mut f = tests::facts();
    f.handoffs.push(ValueHandoff {
        response_id: "crs_1".into(),
        request_id: "crq_1".into(),
        holder_work_id: holder_id.clone(),
        holder_generation: 2,
        waiter_work_id: Some(waiter_id.clone()),
        source_revision: rev.clone(),
        released_paths: vec!["src/cart.rs".into()],
        created_at: 100,
        pickup: None,
    });
    let q_holder = ValueMetricsQuery {
        work_id: Some(holder_id.clone()),
        since: Some(0),
        until: Some(200),
        ..Default::default()
    };
    let q_waiter = ValueMetricsQuery {
        work_id: Some(waiter_id.clone()),
        since: Some(0),
        until: Some(200),
        ..Default::default()
    };
    let claimed = project(vec![f.clone()], &q_holder, 200).unwrap();
    assert_eq!(claimed.linked_handoffs.len(), 1);
    assert_eq!(claimed.linked_handoffs[0].source_revision, rev);
    assert_eq!(
        claimed.linked_handoffs[0].claim_basis,
        "coordination_reply_claim"
    );
    assert_eq!(claimed.linked_handoffs[0].claim_assurance, "self_reported");
    assert_eq!(claimed.linked_handoffs[0].pickup, None);
    let ev = claimed
        .evidence
        .iter()
        .find(|e| e.kind == "handoff_pickup")
        .unwrap();
    assert_eq!(ev.state, "unobserved");
    assert_eq!(ev.basis, "coordination_reply_claim");
    assert_eq!(ev.assurance, "self_reported");
    assert_eq!(ev.source.as_deref(), Some(rev.as_str()));

    // Work-scoped query still links a pre-pickup handoff created before waiter Work start (`since`).
    let after_reply = project(
        vec![f.clone()],
        &ValueMetricsQuery {
            work_id: Some(waiter_id.clone()),
            since: Some(105),
            until: Some(200),
            ..Default::default()
        },
        200,
    )
    .unwrap();
    assert_eq!(after_reply.linked_handoffs.len(), 1);
    assert_eq!(after_reply.linked_handoffs[0].pickup, None);

    // Waiter hook client reports missing_object, then observed.
    f.handoffs[0].pickup = Some(ResponsePickup {
        state: PickupState::MissingObject,
        at: 110,
    });
    let missing = project(vec![f.clone()], &q_waiter, 200).unwrap();
    assert_ne!(claimed.assessment_id, missing.assessment_id);
    let missing_pickup = missing.linked_handoffs[0].pickup.as_ref().unwrap();
    assert_eq!(missing_pickup.state, PickupState::MissingObject);
    assert_eq!(missing_pickup.basis, "hook_client_git_check");
    assert_eq!(missing_pickup.assurance, "client_observed");

    // A historical query ending before pickup_at masks the future observation.
    let before_pickup = project(
        vec![f.clone()],
        &ValueMetricsQuery {
            work_id: Some(waiter_id),
            since: Some(0),
            until: Some(105),
            ..Default::default()
        },
        200,
    )
    .unwrap();
    assert_eq!(before_pickup.linked_handoffs[0].pickup, None);

    f.handoffs[0].pickup = Some(ResponsePickup {
        state: PickupState::Observed,
        at: 120,
    });
    let observed = project(vec![f.clone()], &q_waiter, 200).unwrap();
    assert_ne!(missing.assessment_id, observed.assessment_id);
    let observed_pickup = observed.linked_handoffs[0].pickup.as_ref().unwrap();
    assert_eq!(observed_pickup.state, PickupState::Observed);
    assert_eq!(observed_pickup.observed_at, 120);
    let ev = observed
        .evidence
        .iter()
        .find(|e| e.kind == "handoff_pickup")
        .unwrap();
    assert_eq!(ev.state, "observed");
    assert_eq!(ev.basis, "hook_client_git_check");
    assert_eq!(ev.assurance, "client_observed");

    // Unrelated Work does not see the handoff.
    let other = project(
        vec![f.clone()],
        &ValueMetricsQuery {
            work_id: Some(other_id),
            since: Some(0),
            until: Some(200),
            ..Default::default()
        },
        200,
    )
    .unwrap();
    assert!(other.linked_handoffs.is_empty());

    // Bounded read limit marks coverage incomplete with only the handoff gap (not unrelated totals).
    f.handoffs_complete = false;
    let partial = project(vec![f.clone()], &q_holder, 200).unwrap();
    assert!(!partial.coverage.complete);
    assert!(
        partial
            .coverage
            .gaps
            .iter()
            .any(|g| g.contains("handoff pickup links are partial"))
    );
    assert!(
        !partial
            .coverage
            .gaps
            .iter()
            .any(|g| g.contains("totals and allocation coverage are incomplete"))
    );

    // Truncating >20 linked_handoffs records an explicit coverage gap.
    let mut many = tests::facts();
    for i in 0..22 {
        many.handoffs.push(ValueHandoff {
            response_id: format!("crs_{i:02}"),
            request_id: "crq_many".into(),
            holder_work_id: holder_id.clone(),
            holder_generation: 1,
            waiter_work_id: None,
            source_revision: rev.clone(),
            released_paths: vec![],
            created_at: 100 + i,
            pickup: None,
        });
    }
    let truncated = project(vec![many], &q_holder, 200).unwrap();
    assert_eq!(truncated.linked_handoffs.len(), 20);
    assert!(
        truncated
            .coverage
            .gaps
            .iter()
            .any(|g| g.contains("linked_handoffs shows the 20 newest"))
    );
}
