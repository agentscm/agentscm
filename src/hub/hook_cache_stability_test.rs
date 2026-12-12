use std::sync::Arc;

use serde_json::{Value, json};

use super::super::HubState;
use super::super::store::{
    self, ForgeIdentity, mint_bound_agent_token, seed_start_coordination_request, unix_now,
};
use super::super::work::WorkStart;
use super::{BRANCH_HEADER, HOOK_MODE_HEADER, routes};
use crate::backend::LocalBackend;

async fn spawn_test_hub() -> (
    tempfile::TempDir,
    HubState,
    String,
    String,
    String,
    String,
    reqwest::Client,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let owner_a = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 501,
            },
            "alice",
        )
        .unwrap();
    let owner_b = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 502,
            },
            "bob",
        )
        .unwrap();
    let (_, tok_a, _) = mint_bound_agent_token(
        &*store,
        &owner_a.id,
        "alice-agent",
        "acme/widgets",
        101,
        3600,
        false,
    )
    .unwrap();
    let (tok_b_id, tok_b, _) = mint_bound_agent_token(
        &*store,
        &owner_b.id,
        "bob-agent",
        "acme/widgets",
        101,
        3600,
        false,
    )
    .unwrap();
    let objects = Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap());
    let state = HubState::new(store, objects);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = routes().with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    (
        dir,
        state,
        url,
        tok_a.expose().to_owned(),
        tok_b_id,
        tok_b.expose().to_owned(),
        client,
    )
}

async fn post_silent(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    branch: &str,
    body: Value,
) -> (String, Value) {
    let raw = client
        .post(format!("{url}/v1/hub/hook/claude?repo=acme/widgets"))
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header(HOOK_MODE_HEADER, "silent")
        .header(BRANCH_HEADER, branch)
        .body(body.to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    (raw, parsed)
}

#[tokio::test]
async fn silent_session_start_is_byte_stable_with_overlaps_and_open_coordination_requests() {
    let (_dir, state, url, tok_a, tok_b_id, tok_b, client) = spawn_test_hub().await;

    // 1. Clean SessionStart for Alice.
    let (raw_before, json_before) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/alice",
        json!({"hook_event_name": "SessionStart", "session_id": "alice-s1"}),
    )
    .await;
    assert_eq!(json_before, json!({}));

    // 2. Create TWO overlapping active Works on src/shared.rs (Bob + Alice) so overview.overlaps
    //    is non-empty, AND seed an open coordination request targeting Alice's session.
    let (_, bob_edit) = post_silent(
        &client,
        &url,
        &tok_b,
        "feat/bob",
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "bob-s1",
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/shared.rs"}
        }),
    )
    .await;
    assert_eq!(bob_edit, json!({}));

    let (_, alice_edit) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/alice",
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "alice-s1",
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/shared.rs"}
        }),
    )
    .await;
    assert!(
        alice_edit
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .is_some_and(|ctx| ctx.contains("src/shared.rs")),
        "overlap notice must appear at PreToolUse turn tail: {alice_edit}"
    );

    let overview = state
        .store
        .work_overview(&tok_b_id, &Default::default(), unix_now())
        .unwrap();
    assert!(
        !overview.overlaps.is_empty(),
        "test must seed a real live overlap so SessionStart stability is genuinely exercised"
    );

    let coord_start: WorkStart = serde_json::from_value(json!({
        "request_key": "cache-stab-coord-1",
        "title": "Bob follow-up overlapping scope",
        "session": "bob-s2",
        "scope": ["src/shared.rs"],
        "branch": "feat/bob-2"
    }))
    .unwrap();
    let req = seed_start_coordination_request(&*state.store, &tok_b_id, &coord_start, unix_now())
        .unwrap();

    // 3. Silent SessionStart MUST still return byte-identical {} despite live overlaps AND an
    //    open coordination request targeting Alice's session.
    let (raw_after, json_after) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/alice",
        json!({"hook_event_name": "SessionStart", "session_id": "alice-s1"}),
    )
    .await;
    assert_eq!(
        raw_before, raw_after,
        "silent SessionStart must stay byte-identical with overlaps & open coordination requests"
    );
    assert_eq!(json_after, json!({}));

    // 4. Turn-tail UserPromptSubmit delivers the open coordination request without systemMessage.
    let (_, prompt) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/alice",
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "alice-s1",
            "prompt": "continue"
        }),
    )
    .await;
    assert!(prompt.get("systemMessage").is_none());
    assert!(
        prompt
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .is_some_and(|ctx| ctx.contains(&req.id)),
        "open coordination request must be delivered at turn tail: {prompt}"
    );
}

#[tokio::test]
async fn silent_shell_observed_edits_stay_silent_when_clean_and_warn_on_overlap_or_unknown() {
    let (_dir, state, url, tok_a, _tok_b_id, tok_b, client) = spawn_test_hub().await;

    // 1. Clean shell-observed edit in silent mode auto-starts Work and stays silent ({}).
    let (_, clean_shell) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/alice-shell",
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "alice-shell-1",
            "tool_name": "Bash",
            "tool_input": {"command": "echo hi > src/shell.rs"},
            "observed": {
                "outcome": "changed",
                "paths": ["src/shell.rs"],
                "truncated": false
            }
        }),
    )
    .await;
    assert_eq!(
        clean_shell,
        json!({}),
        "clean shell-observed edit in silent mode must return {{}}, got: {clean_shell}"
    );
    let overview = state
        .store
        .work_overview(
            &_tok_b_id,
            &super::super::work::WorkOverviewQuery::default(),
            unix_now(),
        )
        .unwrap();
    assert!(
        overview.current.iter().any(|item| {
            item.branch.as_deref() == Some("feat/alice-shell")
                && item.scope.iter().any(|p| p == "src/shell.rs")
        }),
        "clean silent shell edit must auto-start Work covering src/shell.rs: {:?}",
        overview.current
    );

    // 2. Peer B editing the same file via shell receives an advisory overlap notice.
    let (_, peer_shell) = post_silent(
        &client,
        &url,
        &tok_b,
        "feat/bob-shell",
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "bob-shell-1",
            "tool_name": "Bash",
            "tool_input": {"command": "echo yo > src/shell.rs"},
            "observed": {
                "outcome": "changed",
                "paths": ["src/shell.rs"],
                "truncated": false
            }
        }),
    )
    .await;
    assert!(
        peer_shell
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .is_some_and(|ctx| ctx.contains("src/shell.rs")),
        "peer-overlapping shell edit must still emit overlap advisory: {peer_shell}"
    );

    // 3. Truncated shell observation in silent mode still surfaces incomplete observation notice.
    let (_, truncated_shell) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/alice-shell",
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "alice-shell-1",
            "tool_name": "Bash",
            "tool_input": {"command": "touch many"},
            "observed": {
                "outcome": "changed",
                "paths": ["src/other.rs"],
                "truncated": true
            }
        }),
    )
    .await;
    assert!(
        truncated_shell
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .is_some_and(|ctx| ctx.contains("and more")),
        "truncated shell observation must not be silenced: {truncated_shell}"
    );

    // 4. Unknown shell observation in silent mode still surfaces the unknown warning.
    let (_, unknown_shell) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/alice-shell",
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "alice-shell-1",
            "tool_name": "Bash",
            "tool_input": {"command": "sleep 1 &"},
            "observed": {
                "outcome": "unknown",
                "reason": "background"
            }
        }),
    )
    .await;
    assert!(
        unknown_shell
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .is_some_and(|ctx| ctx.contains("cannot observe")),
        "unknown shell observation must still emit warning in silent mode: {unknown_shell}"
    );
}
