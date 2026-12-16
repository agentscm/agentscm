use serde_json::{Value, json};

use super::super::store::{self, ForgeIdentity, mint_bound_agent_token, unix_now};
use super::{
    CheckpointKind, WorkCheckpoint, WorkConflictKind, WorkRole, WorkStart, WorkState,
    work_takeover_event,
};

fn checkout_a() -> String {
    format!("checkout_{}", "a".repeat(64))
}

fn checkout_b() -> String {
    format!("checkout_{}", "b".repeat(64))
}

fn checkout_c() -> String {
    format!("checkout_{}", "c".repeat(64))
}

fn setup_store() -> (
    tempfile::TempDir,
    std::sync::Arc<dyn store::Store>,
    String,
    String,
    String,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let alice = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 901,
            },
            "alice",
        )
        .unwrap();
    let bob = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 902,
            },
            "bob",
        )
        .unwrap();
    let (tok_a1, _, _) = mint_bound_agent_token(
        &*store,
        &alice.id,
        "alice-wt1",
        "acme/widgets",
        101,
        86400,
        false,
    )
    .unwrap();
    let (tok_a2, _, _) = mint_bound_agent_token(
        &*store,
        &alice.id,
        "alice-wt2",
        "acme/widgets",
        101,
        86400,
        false,
    )
    .unwrap();
    let (tok_b, _, _) = mint_bound_agent_token(
        &*store,
        &bob.id,
        "bob-wt",
        "acme/widgets",
        101,
        86400,
        false,
    )
    .unwrap();
    (dir, store, tok_a1, tok_a2, tok_b)
}

#[test]
fn owner_can_resume_own_paused_work_from_new_checkout_and_rebind() {
    let (_dir, store, tok_a1, tok_a2, tok_b) = setup_store();
    let now = unix_now();

    let started = store
        .work_start(
            &tok_a1,
            &WorkStart {
                request_key: Some("rk-paused-1".into()),
                title: "Ship feature".into(),
                session: "s-wt1".into(),
                role: WorkRole::Lead,
                scope: vec!["src/lib.rs".into()],
                checkout_id: Some(checkout_a()),
                ..serde_json::from_value(json!({"title": "Ship feature", "session": "s-wt1"}))
                    .unwrap()
            },
            now,
        )
        .unwrap();
    assert_eq!(
        started.item.checkout_id.as_deref(),
        Some(checkout_a().as_str())
    );

    // Live, non-stale Active Work refuses same-owner cross-checkout rebind (ClaimHeld).
    let live_attempt = store
        .work_start(
            &tok_a2,
            &WorkStart {
                work_id: Some(started.item.id.clone()),
                takeover_generation: Some(started.item.generation),
                title: "Ship feature".into(),
                session: "s-wt2".into(),
                role: WorkRole::Lead,
                scope: vec!["src/lib.rs".into()],
                checkout_id: Some(checkout_b()),
                ..serde_json::from_value(json!({"title": "Ship feature", "session": "s-wt2"}))
                    .unwrap()
            },
            now + 1,
        )
        .unwrap();
    assert!(!live_attempt.took_over);
    assert_eq!(
        live_attempt.conflict.as_ref().map(|c| c.kind),
        Some(WorkConflictKind::ClaimHeld)
    );

    // Pause Work while keeping its reservation (before old worktree is removed).
    let paused = store
        .work_checkpoint(
            &tok_a1,
            &WorkCheckpoint {
                work_id: started.item.id.clone(),
                operation_id: "pause-1".into(),
                generation: started.item.generation,
                session: "s-wt1".into(),
                expected_updated_seq: Some(started.item.updated_seq),
                kind: CheckpointKind::Pause,
                summary: "worktree removed".into(),
                next_action: Some("resume from new checkout".into()),
                checkout_id: Some(checkout_a()),
                ..Default::default()
            },
            now + 2,
        )
        .unwrap();
    assert_eq!(paused.item.state, WorkState::Paused);

    // Other owner (Bob) taking over Alice's non-stale paused Work is refused with ClaimHeld.
    let bob_res = store
        .work_start(
            &tok_b,
            &WorkStart {
                work_id: Some(paused.item.id.clone()),
                takeover_generation: Some(paused.item.generation),
                title: "Ship feature".into(),
                session: "s-bob".into(),
                role: WorkRole::Lead,
                scope: vec!["src/lib.rs".into()],
                checkout_id: Some(checkout_b()),
                ..serde_json::from_value(json!({"title": "Ship feature", "session": "s-bob"}))
                    .unwrap()
            },
            now + 3,
        )
        .unwrap();
    assert!(!bob_res.took_over);
    assert_eq!(
        bob_res.conflict.as_ref().map(|c| c.kind),
        Some(WorkConflictKind::ClaimHeld)
    );

    // Helper join from another checkout is STILL refused with actionable checkout text.
    let helper_err = store
        .work_start(
            &tok_a2,
            &WorkStart {
                work_id: Some(paused.item.id.clone()),
                title: "Ship feature".into(),
                session: "s-helper".into(),
                role: WorkRole::Helper,
                scope: vec!["src/lib.rs".into()],
                checkout_id: Some(checkout_b()),
                ..serde_json::from_value(json!({"title": "Ship feature", "session": "s-helper"}))
                    .unwrap()
            },
            now + 3,
        )
        .unwrap_err();
    let helper_msg = helper_err.to_string();
    assert!(
        helper_msg.contains(&checkout_a()) && helper_msg.contains("related_work"),
        "{helper_msg}"
    );

    // Rebinding onto a checkout already occupied by another live Work is refused without mutating.
    let _other = store
        .work_start(
            &tok_b,
            &WorkStart {
                request_key: Some("rk-occupied-c".into()),
                title: "Bob active work".into(),
                session: "s-bob-c".into(),
                role: WorkRole::Lead,
                scope: vec!["src/other.rs".into()],
                checkout_id: Some(checkout_c()),
                ..serde_json::from_value(json!({"title": "Bob active work", "session": "s-bob-c"}))
                    .unwrap()
            },
            now + 3,
        )
        .unwrap();
    let occupied_err = store
        .work_start(
            &tok_a2,
            &WorkStart {
                work_id: Some(paused.item.id.clone()),
                takeover_generation: Some(paused.item.generation),
                title: "Ship feature".into(),
                session: "s-wt-c".into(),
                role: WorkRole::Lead,
                scope: vec!["src/lib.rs".into()],
                checkout_id: Some(checkout_c()),
                ..serde_json::from_value(json!({"title": "Ship feature", "session": "s-wt-c"}))
                    .unwrap()
            },
            now + 4,
        )
        .unwrap_err();
    assert!(
        occupied_err.to_string().contains("checkout")
            || occupied_err.to_string().contains("occupied"),
        "expected occupied checkout refusal: {occupied_err}"
    );

    // Same owner (Alice) resumes from free checkout_b with takeover_generation -> succeeds & rebinds!
    let resumed = store
        .work_start(
            &tok_a2,
            &WorkStart {
                work_id: Some(paused.item.id.clone()),
                takeover_generation: Some(paused.item.generation),
                title: "Ship feature".into(),
                session: "s-wt2".into(),
                role: WorkRole::Lead,
                scope: vec!["src/lib.rs".into()],
                checkout_id: Some(checkout_b()),
                ..serde_json::from_value(json!({"title": "Ship feature", "session": "s-wt2"}))
                    .unwrap()
            },
            now + 5,
        )
        .unwrap();
    assert!(resumed.conflict.is_none(), "{:?}", resumed.conflict);
    assert!(resumed.took_over);
    assert_eq!(resumed.item.state, WorkState::Active);
    assert_eq!(
        resumed.item.checkout_id.as_deref(),
        Some(checkout_b().as_str())
    );
    assert_eq!(resumed.item.generation, paused.item.generation + 1);

    // Takeover event records previous_checkout_id -> checkout_id in history data.
    let takeover_ev = work_takeover_event(&resumed.item, Some(&checkout_a())).unwrap();
    let ev_data: Value = serde_json::from_str(&takeover_ev.data).unwrap();
    assert_eq!(ev_data["previous_checkout_id"], checkout_a());
    assert_eq!(ev_data["checkout_id"], checkout_b());

    // Subsequent checkpoint from checkout_b succeeds.
    let cp_ok = store
        .work_checkpoint(
            &tok_a2,
            &WorkCheckpoint {
                work_id: resumed.item.id.clone(),
                operation_id: "cp-new-wt".into(),
                generation: resumed.item.generation,
                session: "s-wt2".into(),
                expected_updated_seq: Some(resumed.item.updated_seq),
                summary: "Continued in new worktree".into(),
                scope: Some(vec!["src/lib.rs".into()]),
                checkout_id: Some(checkout_b()),
                ..Default::default()
            },
            now + 6,
        )
        .unwrap();
    assert_eq!(
        cp_ok.item.checkout_id.as_deref(),
        Some(checkout_b().as_str())
    );
}

#[test]
fn owner_can_resume_own_stale_active_work_from_new_checkout() {
    let (_dir, store, tok_a1, tok_a2, tok_b) = setup_store();
    let now = unix_now();

    let started = store
        .work_start(
            &tok_a1,
            &WorkStart {
                request_key: Some("rk-stale-1".into()),
                title: "Stale work".into(),
                session: "s-old".into(),
                role: WorkRole::Lead,
                scope: vec!["src/stale.rs".into()],
                checkout_id: Some(checkout_a()),
                ..serde_json::from_value(json!({"title": "Stale work", "session": "s-old"}))
                    .unwrap()
            },
            now,
        )
        .unwrap();

    // Advance clock past claim staleness window (2 hours).
    let stale_now = now + 7200;

    // Other owner (Bob) still cannot take over across checkouts even when stale.
    let bob_err = store
        .work_start(
            &tok_b,
            &WorkStart {
                work_id: Some(started.item.id.clone()),
                takeover_generation: Some(started.item.generation),
                title: "Stale work".into(),
                session: "s-bob".into(),
                role: WorkRole::Lead,
                scope: vec!["src/stale.rs".into()],
                checkout_id: Some(checkout_b()),
                ..serde_json::from_value(json!({"title": "Stale work", "session": "s-bob"}))
                    .unwrap()
            },
            stale_now,
        )
        .unwrap_err();
    let bob_msg = bob_err.to_string();
    assert!(
        bob_msg.contains(&checkout_a()) && bob_msg.contains("related_work"),
        "expected actionable checkout refusal for other owner on stale Work: {bob_msg}"
    );

    // Same owner (Alice) succeeds and rebinds checkout_id to checkout_b.
    let resumed = store
        .work_start(
            &tok_a2,
            &WorkStart {
                work_id: Some(started.item.id.clone()),
                takeover_generation: Some(started.item.generation),
                title: "Stale work".into(),
                session: "s-new".into(),
                role: WorkRole::Lead,
                scope: vec!["src/stale.rs".into()],
                checkout_id: Some(checkout_b()),
                ..serde_json::from_value(json!({"title": "Stale work", "session": "s-new"}))
                    .unwrap()
            },
            stale_now,
        )
        .unwrap();
    assert!(resumed.conflict.is_none(), "{:?}", resumed.conflict);
    assert!(resumed.took_over);
    assert_eq!(
        resumed.item.checkout_id.as_deref(),
        Some(checkout_b().as_str())
    );
}

fn start_lead(
    store: &dyn store::Store,
    token: &str,
    session: &str,
    path: &str,
    checkout: String,
    now: i64,
) -> Result<super::WorkStartResult, crate::hub::HubError> {
    store.work_start(
        token,
        &WorkStart {
            request_key: Some(format!("rk-{session}")),
            title: format!("Work {session}"),
            session: session.into(),
            role: WorkRole::Lead,
            scope: vec![path.into()],
            checkout_id: Some(checkout),
            ..serde_json::from_value(json!({"title": "t", "session": session})).unwrap()
        },
        now,
    )
}

fn scoped_checkpoint(
    store: &dyn store::Store,
    token: &str,
    item: &super::WorkItem,
    session: &str,
    checkout: String,
    now: i64,
) -> Result<super::WorkItem, crate::hub::HubError> {
    store
        .work_checkpoint(
            token,
            &WorkCheckpoint {
                work_id: item.id.clone(),
                operation_id: format!("op-{now}"),
                generation: item.generation,
                session: session.into(),
                expected_updated_seq: Some(item.updated_seq),
                summary: "scoped".into(),
                scope: Some(item.scope.clone()),
                checkout_id: Some(checkout),
                ..Default::default()
            },
            now,
        )
        .map(|result| result.item)
}

fn assert_occupied(error: &crate::hub::HubError) {
    assert_eq!(
        crate::hub::error_envelope::from_hub_error(error).code,
        "work_checkout_occupied"
    );
}

#[test]
fn lead_registers_a_second_checkout_and_other_owners_see_it_occupied() {
    let (_dir, store, tok_a1, _tok_a2, tok_b) = setup_store();
    let now = unix_now();
    let started = start_lead(&*store, &tok_a1, "s-wt1", "src/lib.rs", checkout_a(), now).unwrap();

    let added = scoped_checkpoint(
        &*store,
        &tok_a1,
        &started.item,
        "s-wt1",
        checkout_b(),
        now + 1,
    )
    .unwrap();
    assert_eq!(added.checkout_list(), [checkout_a(), checkout_b()]);
    assert_eq!(added.checkout_id.as_deref(), Some(checkout_a().as_str()));
    let from_a =
        scoped_checkpoint(&*store, &tok_a1, &added, "s-wt1", checkout_a(), now + 2).unwrap();
    let from_b =
        scoped_checkpoint(&*store, &tok_a1, &from_a, "s-wt1", checkout_b(), now + 3).unwrap();
    assert_eq!(from_b.checkout_list(), [checkout_a(), checkout_b()]);

    // The second checkout is occupied for another owner until the lead's Work ends.
    let refused = start_lead(
        &*store,
        &tok_b,
        "s-bob",
        "src/other.rs",
        checkout_b(),
        now + 4,
    );
    assert_occupied(&refused.unwrap_err());
    store
        .work_checkpoint(
            &tok_a1,
            &WorkCheckpoint {
                work_id: from_b.id.clone(),
                operation_id: "finish".into(),
                generation: from_b.generation,
                session: "s-wt1".into(),
                expected_updated_seq: Some(from_b.updated_seq),
                kind: CheckpointKind::Finish,
                summary: "done".into(),
                ..Default::default()
            },
            now + 5,
        )
        .unwrap();
    start_lead(
        &*store,
        &tok_b,
        "s-bob2",
        "src/other.rs",
        checkout_b(),
        now + 6,
    )
    .unwrap();
}

#[test]
fn second_checkout_registration_refuses_an_occupied_checkout_and_unregistered_helpers() {
    let (_dir, store, tok_a1, tok_a2, tok_b) = setup_store();
    let now = unix_now();
    let started = start_lead(&*store, &tok_a1, "s-wt1", "src/lib.rs", checkout_a(), now).unwrap();
    start_lead(&*store, &tok_b, "s-bob", "src/other.rs", checkout_c(), now).unwrap();

    let occupied = scoped_checkpoint(
        &*store,
        &tok_a1,
        &started.item,
        "s-wt1",
        checkout_c(),
        now + 1,
    );
    assert_occupied(&occupied.unwrap_err());
    let unchanged = scoped_checkpoint(
        &*store,
        &tok_a1,
        &started.item,
        "s-wt1",
        checkout_a(),
        now + 2,
    )
    .unwrap();
    assert_eq!(unchanged.checkout_list(), [checkout_a()]);

    // A helper cannot use a checkout the lead did not register.
    let helper = store.work_start(
        &tok_a2,
        &WorkStart {
            work_id: Some(started.item.id.clone()),
            title: "Work s-wt1".into(),
            session: "s-helper".into(),
            role: WorkRole::Helper,
            scope: vec!["src/lib.rs".into()],
            checkout_id: Some(checkout_b()),
            ..serde_json::from_value(json!({"title": "t", "session": "s-helper"})).unwrap()
        },
        now + 3,
    );
    assert!(helper.unwrap_err().to_string().contains(&checkout_a()));
}

#[test]
fn takeover_from_a_new_checkout_resets_the_registered_list() {
    let (_dir, store, tok_a1, tok_a2, _tok_b) = setup_store();
    let now = unix_now();
    let started = start_lead(&*store, &tok_a1, "s-wt1", "src/lib.rs", checkout_a(), now).unwrap();
    let added = scoped_checkpoint(
        &*store,
        &tok_a1,
        &started.item,
        "s-wt1",
        checkout_b(),
        now + 1,
    )
    .unwrap();
    let paused = store
        .work_checkpoint(
            &tok_a1,
            &WorkCheckpoint {
                work_id: added.id.clone(),
                operation_id: "pause".into(),
                generation: added.generation,
                session: "s-wt1".into(),
                expected_updated_seq: Some(added.updated_seq),
                kind: CheckpointKind::Pause,
                summary: "pause".into(),
                next_action: Some("resume".into()),
                ..Default::default()
            },
            now + 2,
        )
        .unwrap();
    let resumed = store
        .work_start(
            &tok_a2,
            &WorkStart {
                work_id: Some(added.id.clone()),
                takeover_generation: Some(paused.item.generation),
                title: "Work s-wt1".into(),
                session: "s-wt2".into(),
                role: WorkRole::Lead,
                scope: vec!["src/lib.rs".into()],
                checkout_id: Some(checkout_c()),
                ..serde_json::from_value(json!({"title": "t", "session": "s-wt2"})).unwrap()
            },
            now + 3,
        )
        .unwrap();
    assert!(resumed.took_over, "{:?}", resumed.conflict);
    assert_eq!(resumed.item.checkout_list(), [checkout_c()]);
    assert!(resumed.item.checkouts.is_empty());
}

fn lead_checkpoint(
    store: &dyn store::Store,
    token: &str,
    item: &super::WorkItem,
    kind: CheckpointKind,
    scope: Option<Vec<String>>,
    checkout: Option<String>,
    now: i64,
) -> Result<super::WorkItem, crate::hub::HubError> {
    store
        .work_checkpoint(
            token,
            &WorkCheckpoint {
                work_id: item.id.clone(),
                operation_id: format!("op-{kind:?}-{now}"),
                generation: item.generation,
                session: "s-wt1".into(),
                expected_updated_seq: Some(item.updated_seq),
                kind,
                summary: "checkpoint".into(),
                next_action: Some("resume".into()),
                scope,
                checkout_id: checkout,
                ..Default::default()
            },
            now,
        )
        .map(|result| result.item)
}

#[test]
fn resume_is_refused_while_another_work_holds_a_registered_checkout() {
    let (_dir, store, tok_a1, tok_a2, tok_b) = setup_store();
    let now = unix_now();
    let started = start_lead(&*store, &tok_a1, "s-wt1", "src/lib.rs", checkout_a(), now).unwrap();
    let added = scoped_checkpoint(
        &*store,
        &tok_a1,
        &started.item,
        "s-wt1",
        checkout_b(),
        now + 1,
    )
    .unwrap();
    // Ending the session pauses the Work and releases its checkouts, so another owner takes
    // the second one.
    store
        .end_session_pausing(&tok_a1, Some("s-wt1"), "mcp", now + 2)
        .unwrap();
    start_lead(
        &*store,
        &tok_b,
        "s-bob",
        "src/other.rs",
        checkout_b(),
        now + 3,
    )
    .unwrap();

    // Resuming from the still-registered primary would keep the taken checkout too.
    let resumed = store.work_start(
        &tok_a2,
        &WorkStart {
            work_id: Some(added.id.clone()),
            takeover_generation: Some(added.generation),
            title: "Work s-wt1".into(),
            session: "s-wt2".into(),
            role: WorkRole::Lead,
            scope: vec!["src/lib.rs".into()],
            checkout_id: Some(checkout_a()),
            ..serde_json::from_value(json!({"title": "t", "session": "s-wt2"})).unwrap()
        },
        now + 4,
    );
    assert_occupied(&resumed.unwrap_err());
}

#[test]
fn scoped_finish_from_an_unregistered_checkout_adds_nothing() {
    let (_dir, store, tok_a1, _tok_a2, tok_b) = setup_store();
    let now = unix_now();
    let started = start_lead(&*store, &tok_a1, "s-wt1", "src/lib.rs", checkout_a(), now).unwrap();
    start_lead(&*store, &tok_b, "s-bob", "src/other.rs", checkout_c(), now).unwrap();

    let refused = lead_checkpoint(
        &*store,
        &tok_a1,
        &started.item,
        CheckpointKind::Finish,
        Some(started.item.scope.clone()),
        Some(checkout_c()),
        now + 1,
    )
    .unwrap_err();
    assert!(refused.to_string().contains(&checkout_a()), "{refused}");
    let still = scoped_checkpoint(
        &*store,
        &tok_a1,
        &started.item,
        "s-wt1",
        checkout_a(),
        now + 2,
    )
    .unwrap();
    assert_eq!(still.checkout_list(), [checkout_a()]);
}
