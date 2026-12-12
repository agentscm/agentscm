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
