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
