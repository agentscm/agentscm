use std::collections::BTreeMap;

use serde_json::json;

use super::actionable_status::{self, MAX_STATUS_WORK, StatusAction, StatusState, waiting_actions};
use crate::hub::onboarding::Observations;
use crate::hub::session_waiting::{GRACE_SECONDS, WaitReason};
use crate::hub::store::{
    self, ForgeIdentity, Principal, Store, agent_token_digest, mint_bound_agent_token, unix_now,
};
use crate::hub::work::{CLAIM_STALE_SECONDS, ClaimStatus, WorkOverviewQuery, WorkStart};

pub(super) fn test_waits(
    store: &dyn Store,
    observations: &Observations,
    who: &Principal,
    at: i64,
) -> Vec<StatusAction> {
    let status = actionable_status::read(store, observations, who, at).unwrap();
    assert!(!status.actions.iter().any(|a| a.kind == "session_waiting"));
    let query = WorkOverviewQuery {
        recent_since: None,
        limit: MAX_STATUS_WORK,
        after: None,
    };
    let items: BTreeMap<_, _> = store
        .work_overview(&who.token_id, &query, at)
        .unwrap()
        .current
        .into_iter()
        .map(|i| (i.id.clone(), i))
        .collect();
    waiting_actions(store, observations, who, &items, at)
        .unwrap()
        .0
}

#[test]
fn status_read_and_read_person_omit_session_waiting_and_unavailable_limits() {
    let dir = tempfile::tempdir().unwrap();
    let store = store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let now = unix_now();
    let user = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 1413,
            },
            "viewer",
        )
        .unwrap();
    let (_, secret, _) = mint_bound_agent_token(
        &*store,
        &user.id,
        "laptop",
        "acme/widgets",
        101,
        3600,
        false,
    )
    .unwrap();
    let viewer = store
        .authenticate(&agent_token_digest(secret.expose()).unwrap(), now)
        .unwrap()
        .unwrap();
    let request: WorkStart = serde_json::from_value(json!({
        "request_key": "hitl-off", "title": "Check waits", "session": "lead-s",
        "scope": ["src/lib.rs"]
    }))
    .unwrap();
    let work = store
        .work_start(&viewer.token_id, &request, now)
        .unwrap()
        .item;

    let observations = Observations::default();
    for (session, reason) in [
        ("lead-s", WaitReason::Permission),
        ("other-s", WaitReason::Question),
        ("idle-s", WaitReason::Idle),
    ] {
        observations
            .waiting()
            .record(
                &viewer,
                session,
                session,
                "claude",
                reason,
                None,
                Some("Proceed?"),
                now - GRACE_SECONDS,
            )
            .unwrap();
    }
    let later = now + CLAIM_STALE_SECONDS + 60;
    let before_token = actionable_status::read(&*store, &observations, &viewer, later).unwrap();
    let before_person =
        actionable_status::read_person(&*store, &observations, &user, "acme/widgets", 101, later)
            .unwrap();

    observations
        .waiting()
        .questions_unavailable(&*store, &viewer, "missing", "missing", now)
        .unwrap();

    let token_status = actionable_status::read(&*store, &observations, &viewer, later).unwrap();
    let person_status =
        actionable_status::read_person(&*store, &observations, &user, "acme/widgets", 101, later)
            .unwrap();

    for (before, status) in [(before_token, token_status), (before_person, person_status)] {
        assert_eq!(status.complete, before.complete);
        assert_eq!(status.limits, before.limits);
        assert_eq!(status.digest, before.digest);
        assert_eq!(status.counts.needs_you, 0);
        assert!(
            status
                .actions
                .iter()
                .all(|action| action.kind != "session_waiting")
        );
        assert!(
            !status
                .limits
                .iter()
                .any(|limit| limit == "session_waiting_unavailable")
        );
        let row = status
            .work
            .iter()
            .find(|row| row.work_id == work.id)
            .unwrap();
        assert_eq!(row.state, StatusState::ReassessmentNeeded);
        assert_eq!(row.freshness, ClaimStatus::Stale);
        assert!(!row.limits.iter().any(|limit| limit == "lead_wait_unknown"));
    }
}
