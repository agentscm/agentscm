use serde_json::json;

use super::session_subagents::{
    MAX_DOES_CHARS, MAX_ID_CHARS, MAX_TYPE_CHARS, SubagentAction, SubagentArgs, SubagentState,
    Subagents,
};
use super::store::{ForgeIdentity, Principal, User};

fn principal(token: &str, owner: &str) -> Principal {
    Principal {
        token_id: token.into(),
        name: format!("{token}-laptop"),
        repository: "acme/widgets".into(),
        repository_id: Some(7),
        expires_at: i64::MAX,
        read_only: false,
        owner: User {
            id: owner.into(),
            identity: ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 1,
            },
            login: owner.into(),
            name: None,
            disabled: false,
        },
    }
}

fn parse(value: serde_json::Value) -> SubagentArgs {
    serde_json::from_value(value).unwrap()
}

const T0: i64 = 200_000;

#[test]
fn mcp_subagent_lifecycle_start_update_wait_stop_and_complete_alias() {
    let roster = Subagents::default();
    let mine = principal("tok_a", "usr_me");

    let start = parse(json!({
        "action": "start",
        "session": "antigravity-orch-1",
        "subagent_id": "  worker-1  ",
        "kind": "  Codebase Researcher ",
        "does": "Inspect \"auth\" handlers"
    }))
    .validate()
    .unwrap();
    let report = roster
        .report_mcp(&mine, "antigravity-orch-1", &start, T0)
        .unwrap();
    assert!(report.found);
    assert_eq!(report.subagent_id, "worker-1");
    assert_eq!(report.state, "running");
    assert_eq!(report.started_at, Some(T0));
    assert_eq!(report.seen_at, Some(T0));
    assert_eq!(report.kind.as_deref(), Some("Codebase Researcher"));
    assert_eq!(report.does.as_deref(), Some("Inspect 'auth' handlers"));

    // Update to waiting without touching kind or does.
    let wait = parse(json!({
        "action": "update",
        "session": "antigravity-orch-1",
        "subagent_id": "worker-1",
        "waiting": true
    }))
    .validate()
    .unwrap();
    let report = roster
        .report_mcp(&mine, "antigravity-orch-1", &wait, T0 + 10)
        .unwrap();
    assert_eq!(report.state, "waiting");
    assert_eq!(report.started_at, Some(T0));
    assert_eq!(report.seen_at, Some(T0 + 10));
    assert_eq!(report.kind.as_deref(), Some("Codebase Researcher"));
    assert_eq!(report.does.as_deref(), Some("Inspect 'auth' handlers"));

    // Update description and resume running.
    let resume = parse(json!({
        "action": "update",
        "session": "antigravity-orch-1",
        "subagent_id": "worker-1",
        "does": "Write integration tests",
        "waiting": false
    }))
    .validate()
    .unwrap();
    let report = roster
        .report_mcp(&mine, "antigravity-orch-1", &resume, T0 + 20)
        .unwrap();
    assert_eq!(report.state, "running");
    assert_eq!(report.does.as_deref(), Some("Write integration tests"));

    // Stop via "complete" alias.
    let complete = parse(json!({
        "action": "complete",
        "session": "antigravity-orch-1",
        "subagent_id": "worker-1",
        "does": "Finished auth tests"
    }));
    assert_eq!(complete.action, SubagentAction::Stop);
    let report = roster
        .report_mcp(
            &mine,
            "antigravity-orch-1",
            &complete.validate().unwrap(),
            T0 + 30,
        )
        .unwrap();
    assert!(report.found);
    assert_eq!(report.state, "ended");
    assert_eq!(report.seen_at, Some(T0 + 30));
    assert_eq!(report.does.as_deref(), Some("Finished auth tests"));

    // Stopping an unknown subagent is idempotent and does not add a row.
    let unknown_stop = parse(json!({
        "action": "stop",
        "session": "antigravity-orch-1",
        "subagent_id": "never-started"
    }))
    .validate()
    .unwrap();
    let report = roster
        .report_mcp(&mine, "antigravity-orch-1", &unknown_stop, T0 + 40)
        .unwrap();
    assert!(!report.found);
    assert_eq!(report.state, "ended");
    assert!(report.started_at.is_none());

    let listed = roster
        .of("tok_a", "antigravity-orch-1", "usr_me", T0 + 40)
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, SubagentState::Ended);
}

#[test]
fn mcp_subagent_validates_and_bounds_inputs() {
    let roster = Subagents::default();
    let mine = principal("tok_a", "usr_me");

    // Empty, control-char, or oversized subagent_id rejected.
    for bad_id in [
        "",
        "   ",
        "bad\nid",
        "bad\0id",
        &"x".repeat(MAX_ID_CHARS + 1),
    ] {
        let args = parse(json!({
            "action": "start",
            "session": "s1",
            "subagent_id": bad_id,
            "kind": "Worker"
        }));
        assert!(args.validate().is_err(), "expected error for {bad_id:?}");
    }

    // Start without kind or blank kind rejected.
    for kind in [json!(null), json!("   ")] {
        let args = parse(json!({
            "action": "start",
            "session": "s1",
            "subagent_id": "a1",
            "kind": kind
        }));
        assert!(args.validate().is_err());
    }

    // Raw oversized kind or does rejected.
    assert!(
        parse(json!({
            "action": "start",
            "session": "s1",
            "subagent_id": "a1",
            "kind": "k".repeat(600)
        }))
        .validate()
        .is_err()
    );
    assert!(
        parse(json!({
            "action": "start",
            "session": "s1",
            "subagent_id": "a1",
            "kind": "Worker",
            "does": "d".repeat(1200)
        }))
        .validate()
        .is_err()
    );

    // Update of unknown subagent without kind rejected; with kind upserts.
    let missing = parse(json!({
        "action": "update",
        "session": "s1",
        "subagent_id": "a1",
        "does": "Working"
    }))
    .validate()
    .unwrap();
    assert!(roster.report_mcp(&mine, "s1", &missing, T0).is_err());

    let upsert = parse(json!({
        "action": "update",
        "session": "s1",
        "subagent_id": "a1",
        "kind": "k".repeat(MAX_TYPE_CHARS + 20),
        "does": "d".repeat(MAX_DOES_CHARS + 40)
    }))
    .validate()
    .unwrap();
    let report = roster.report_mcp(&mine, "s1", &upsert, T0).unwrap();
    assert!(report.found);
    assert_eq!(
        report.kind.as_deref(),
        Some(format!("{}…", "k".repeat(MAX_TYPE_CHARS)).as_str())
    );
    assert_eq!(
        report.does.as_deref(),
        Some(format!("{}…", "d".repeat(MAX_DOES_CHARS)).as_str())
    );
}

#[test]
fn mcp_subagent_scopes_by_token_and_hides_text_from_other_owners() {
    let roster = Subagents::default();
    let alice = principal("tok_alice", "usr_alice");
    let bob = principal("tok_bob", "usr_bob");

    let start = parse(json!({
        "action": "start",
        "session": "shared-name",
        "subagent_id": "sub-1",
        "kind": "Planner",
        "does": "Private plan"
    }))
    .validate()
    .unwrap();
    roster
        .report_mcp(&alice, "shared-name", &start, T0)
        .unwrap();

    // Bob's token with the same session name has its own isolated roster.
    assert!(
        roster
            .of("tok_bob", "shared-name", "usr_bob", T0)
            .unwrap()
            .is_empty()
    );
    let bob_stop = parse(json!({
        "action": "stop",
        "session": "shared-name",
        "subagent_id": "sub-1"
    }))
    .validate()
    .unwrap();
    let bob_report = roster
        .report_mcp(&bob, "shared-name", &bob_stop, T0 + 5)
        .unwrap();
    assert!(!bob_report.found);

    // Alice's subagent is still running, and Bob cannot read its kind or does.
    let alice_view = roster
        .of("tok_alice", "shared-name", "usr_alice", T0 + 5)
        .unwrap();
    assert_eq!(alice_view[0].state, SubagentState::Running);
    assert_eq!(alice_view[0].kind.as_deref(), Some("Planner"));
    assert_eq!(alice_view[0].does.as_deref(), Some("Private plan"));

    let bob_view = roster
        .of("tok_alice", "shared-name", "usr_bob", T0 + 5)
        .unwrap();
    assert_eq!(bob_view[0].state, SubagentState::Running);
    assert!(bob_view[0].kind.is_none());
    assert!(bob_view[0].does.is_none());
}
