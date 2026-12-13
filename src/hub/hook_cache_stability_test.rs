use std::sync::Arc;

use serde_json::{Value, json};

use super::super::HubState;
use super::super::store::{
    self, ForgeIdentity, mint_bound_agent_token, seed_start_coordination_request, unix_now,
};
use super::super::work::{CheckpointKind, WorkCheckpoint, WorkOverviewQuery, WorkStart, WorkState};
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

#[tokio::test]
async fn silent_post_merge_and_post_pause_edits_auto_start_fresh_work_without_refusal() {
    let (_dir, state, url, tok_a, tok_b_id, _tok_b, client) = spawn_test_hub().await;

    // 1. Initial clean edit auto-starts Work 1.
    let (_, edit1) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/first",
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "alice-lifecycle-1",
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/first.rs"}
        }),
    )
    .await;
    assert_eq!(edit1, json!({}));

    let overview = state
        .store
        .work_overview(&tok_b_id, &WorkOverviewQuery::default(), unix_now())
        .unwrap();
    let work1 = overview
        .current
        .iter()
        .find(|item| item.lead_session == "alice-lifecycle-1")
        .expect("initial silent edit must create active Work")
        .clone();
    assert_eq!(work1.state, WorkState::Active);
    assert!(work1.scope.contains(&"src/first.rs".to_owned()));

    // 2. Finish Work 1 (simulating post-merge completion), then edit another file in the same
    //    session in silent mode: must auto-start fresh active Work and return {} (no EDIT_UNLINKED).
    let finish_cp = WorkCheckpoint {
        work_id: work1.id.clone(),
        operation_id: "op-finish-work1".to_owned(),
        generation: work1.generation,
        session: "alice-lifecycle-1".to_owned(),
        expected_updated_seq: Some(work1.updated_seq),
        kind: CheckpointKind::Finish,
        summary: "Merged first change".to_owned(),
        ..Default::default()
    };
    state
        .store
        .work_checkpoint(&work1.lead_token, &finish_cp, unix_now())
        .unwrap();

    let (_, edit_after_merge) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/second",
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "alice-lifecycle-1",
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/after_merge.rs"}
        }),
    )
    .await;
    assert_eq!(
        edit_after_merge,
        json!({}),
        "post-merge edit in silent mode must auto-start fresh Work without refusal: {edit_after_merge}"
    );

    let overview = state
        .store
        .work_overview(&tok_b_id, &WorkOverviewQuery::default(), unix_now())
        .unwrap();
    let work2 = overview
        .current
        .iter()
        .find(|item| {
            item.lead_session == "alice-lifecycle-1"
                && item.id != work1.id
                && item.state == WorkState::Active
        })
        .expect("post-merge edit must create a fresh active Work")
        .clone();
    assert!(work2.scope.contains(&"src/after_merge.rs".to_owned()));

    // 3. Pause Work 2, then edit another file in the same session in silent mode: must also
    //    auto-start fresh active Work cleanly and return {} (no EDIT_UNLINKED).
    let pause_cp = WorkCheckpoint {
        work_id: work2.id.clone(),
        operation_id: "op-pause-work2".to_owned(),
        generation: work2.generation,
        session: "alice-lifecycle-1".to_owned(),
        expected_updated_seq: Some(work2.updated_seq),
        kind: CheckpointKind::Pause,
        summary: "Paused before switching tasks".to_owned(),
        ..Default::default()
    };
    state
        .store
        .work_checkpoint(&work2.lead_token, &pause_cp, unix_now())
        .unwrap();

    let (_, edit_after_pause) = post_silent(
        &client,
        &url,
        &tok_a,
        "feat/third",
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "alice-lifecycle-1",
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/after_pause.rs"}
        }),
    )
    .await;
    assert_eq!(
        edit_after_pause,
        json!({}),
        "post-pause edit in silent mode must auto-start fresh Work without refusal: {edit_after_pause}"
    );

    let overview = state
        .store
        .work_overview(&tok_b_id, &WorkOverviewQuery::default(), unix_now())
        .unwrap();
    let work3 = overview
        .current
        .iter()
        .find(|item| {
            item.lead_session == "alice-lifecycle-1"
                && item.id != work1.id
                && item.id != work2.id
                && item.state == WorkState::Active
        })
        .expect("post-pause edit must create a fresh active Work");
    assert!(work3.scope.contains(&"src/after_pause.rs".to_owned()));
}

#[tokio::test]
async fn silent_parallel_pre_tool_use_edits_preserve_both_files_in_work_scope() {
    let (_dir, state, url, tok_a, tok_b_id, _tok_b, client) = spawn_test_hub().await;

    // 1. Fresh-start parallel PreToolUse edits on two different files in the same session.
    let ((_, reply_a), (_, reply_b)) = tokio::join!(
        post_silent(
            &client,
            &url,
            &tok_a,
            "feat/parallel",
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "alice-parallel-1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/par_a.rs"}
            }),
        ),
        post_silent(
            &client,
            &url,
            &tok_a,
            "feat/parallel",
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "alice-parallel-1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/par_b.rs"}
            }),
        ),
    );
    assert_eq!(reply_a, json!({}));
    assert_eq!(reply_b, json!({}));

    let overview = state
        .store
        .work_overview(&tok_b_id, &WorkOverviewQuery::default(), unix_now())
        .unwrap();
    let work = overview
        .current
        .iter()
        .find(|item| item.lead_session == "alice-parallel-1" && item.state == WorkState::Active)
        .expect("parallel fresh edits must create active Work");
    assert!(
        work.scope.contains(&"src/par_a.rs".to_owned())
            && work.scope.contains(&"src/par_b.rs".to_owned()),
        "parallel fresh edits must preserve both files in Work.scope: {:?}",
        work.scope
    );

    // 2. Widening-existing-Work parallel PreToolUse edits on two additional files.
    let ((_, reply_c), (_, reply_d)) = tokio::join!(
        post_silent(
            &client,
            &url,
            &tok_a,
            "feat/parallel",
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "alice-parallel-1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/par_c.rs"}
            }),
        ),
        post_silent(
            &client,
            &url,
            &tok_a,
            "feat/parallel",
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "alice-parallel-1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/par_d.rs"}
            }),
        ),
    );
    assert_eq!(reply_c, json!({}));
    assert_eq!(reply_d, json!({}));

    let overview = state
        .store
        .work_overview(&tok_b_id, &WorkOverviewQuery::default(), unix_now())
        .unwrap();
    let work = overview
        .current
        .iter()
        .find(|item| item.lead_session == "alice-parallel-1" && item.state == WorkState::Active)
        .expect("active Work must remain after parallel widening");
    for expected in [
        "src/par_a.rs",
        "src/par_b.rs",
        "src/par_c.rs",
        "src/par_d.rs",
    ] {
        assert!(
            work.scope.iter().any(|p| p == expected),
            "parallel widening dropped {expected} from Work.scope: {:?}",
            work.scope
        );
    }
}

#[tokio::test]
async fn start_includes_hub_version_when_cli_version_header_is_sent() {
    let (_dir, _state, url, tok_a, _tok_b_id, _tok_b, client) = spawn_test_hub().await;
    let raw = client
        .post(format!("{url}/v1/hub/hook/claude?repo=acme/widgets"))
        .bearer_auth(&tok_a)
        .header("content-type", "application/json")
        .header(HOOK_MODE_HEADER, "silent")
        .header(BRANCH_HEADER, "feat/cli-ver")
        .header(super::super::onboarding::CLI_VERSION_HEADER, "0.8.0")
        .body(json!({"hook_event_name": "SessionStart", "session_id": "cli-ver-s1"}).to_string())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let reply: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        reply,
        json!({"agentscm_hub_version": env!("CARGO_PKG_VERSION")})
    );
}
