use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use tower_service::Service;

use crate::backend::LocalBackend;
use crate::hub::connection::NewConnection;
use crate::hub::mcp::agent_tools;
use crate::hub::store::{
    self, ForgeIdentity, NewAgentToken, agent_token_digest, repository_scope, unix_now,
};
use crate::hub::{HubState, router};

const REPO: &str = "acme/alpha";
const REPO_ID: i64 = 101;

struct CloudFixture {
    _dir: tempfile::TempDir,
    state: HubState,
    bearer: String,
}

impl CloudFixture {
    fn new(sharing_enabled: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.sqlite");
        let objects_dir = dir.path().join("objects");
        let store = store::open(&format!("sqlite://{}", db.display())).unwrap();
        let objects = Arc::new(LocalBackend::open(&objects_dir).unwrap());

        let user = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 42,
                },
                "alice",
            )
            .unwrap();

        let connection = store
            .insert_connection(
                &NewConnection {
                    id: format!("con_{}", "1".repeat(32)),
                    provider: "github".into(),
                    host: "github.com".into(),
                    kind: "embedded".into(),
                    app_id: None,
                    app_slug: None,
                    acts_as: Some("agentscm-bot".into()),
                },
                &user.id,
            )
            .unwrap();

        store
            .upsert_repository(&connection.id, "github.com", REPO_ID, REPO, None, None)
            .unwrap();

        let sharing_key = format!(
            "conversation_sharing:repo:{}",
            repository_scope("github.com", "", Some(REPO_ID))
        );
        store
            .set_setting(
                &sharing_key,
                if sharing_enabled { "on" } else { "off" },
                "admin",
            )
            .unwrap();

        let bearer = "a".repeat(64);
        store
            .insert_agent_token(&NewAgentToken {
                owner: user.id,
                name: "cloud-agent".into(),
                repository: REPO.into(),
                digest: agent_token_digest(&bearer).unwrap(),
                expires_at: unix_now() + 3600,
                repository_id: Some(REPO_ID),
                read_only: false,
            })
            .unwrap();

        let state = HubState::new(store, objects);
        Self {
            _dir: dir,
            state,
            bearer,
        }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let mut app = router(self.state.clone());
        let response = app.call(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    async fn mcp_call(&self, name: &str, arguments: Value) -> Value {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.bearer))
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": name,
                        "arguments": arguments,
                    }
                })
                .to_string(),
            ))
            .unwrap();
        let (status, body) = self.send(request).await;
        assert_eq!(status, StatusCode::OK, "mcp call {name} returned {body}");
        body["result"].clone()
    }

    async fn get_json(&self, path: &str) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.bearer))
            .body(Body::empty())
            .unwrap();
        self.send(request).await
    }
}

#[test]
fn tool_schemas_expose_optional_usage_and_turn_summary() {
    let tools = agent_tools();
    let list = tools.as_array().expect("agent_tools array");
    for tool_name in ["agentscm_work_checkpoint", "agentscm_done"] {
        let tool = list
            .iter()
            .find(|t| t["name"] == tool_name)
            .unwrap_or_else(|| panic!("missing tool {tool_name}"));
        let props = tool["inputSchema"]["properties"]
            .as_object()
            .expect("properties object");
        assert!(props.contains_key("usage"), "{tool_name} missing usage");
        assert!(
            props.contains_key("turn_summary"),
            "{tool_name} missing turn_summary"
        );
        let required = tool["inputSchema"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(!required.iter().any(|r| r == "usage"));
        assert!(!required.iter().any(|r| r == "turn_summary"));
    }
}

#[tokio::test]
async fn checkpoint_and_done_report_usage_and_turn_summaries_to_metrics_and_conversation() {
    let fixture = CloudFixture::new(true);

    let started = fixture
        .mcp_call(
            "agentscm_start",
            json!({
                "task": "Cloud MCP reporting",
                "paths": ["src/lib.rs"],
                "session": "cloud-sess-1"
            }),
        )
        .await;
    assert_eq!(started["isError"], false, "start failed: {started}");
    let work_id = started["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .expect("work_id")
        .to_owned();
    let generation = started["structuredContent"]["work"]["item"]["generation"]
        .as_i64()
        .expect("generation");
    let updated_seq = started["structuredContent"]["work"]["item"]["updated_seq"]
        .as_i64()
        .expect("updated_seq");

    // First checkpoint with full usage (including cache tokens and cost) + turn_summary.
    let cp1_args = json!({
        "work_id": work_id,
        "generation": generation,
        "expected_updated_seq": updated_seq,
        "session": "cloud-sess-1",
        "operation_id": "op-cp-1",
        "kind": "progress",
        "summary": "Implemented usage reporting",
        "usage": {
            "provider": "anthropic",
            "model": "claude-sonnet-5-5",
            "input_tokens": 1200,
            "output_tokens": 450,
            "cache_read_input_tokens": 300,
            "cache_creation_input_tokens": 100,
            "cost": {
                "kind": "reported_charge",
                "currency": "USD",
                "amount_micros": 7500,
                "basis": "provider-usage"
            }
        },
        "turn_summary": "Added inline usage and turn summary reporting to MCP checkpoint."
    });
    let cp1 = fixture
        .mcp_call("agentscm_work_checkpoint", cp1_args.clone())
        .await;
    assert_eq!(cp1["isError"], false, "cp1 failed: {cp1}");

    // Idempotent retry of cp1 with the exact same operation_id must not double-count.
    let cp1_retry = fixture.mcp_call("agentscm_work_checkpoint", cp1_args).await;
    assert_eq!(cp1_retry["isError"], false, "cp1_retry failed: {cp1_retry}");

    // Complete via agentscm_done with partial usage (no cache tokens, no cost) + final turn_summary.
    let finished = fixture
        .mcp_call(
            "agentscm_done",
            json!({
                "session": "cloud-sess-1",
                "outcome": "complete",
                "summary": "Completed cloud reporting task",
                "usage": {
                    "provider": "anthropic",
                    "model": "claude-sonnet-5-5",
                    "input_tokens": 800,
                    "output_tokens": 250
                },
                "turn_summary": "Verified metrics aggregation and closed the task."
            }),
        )
        .await;
    assert_eq!(finished["isError"], false, "done failed: {finished}");

    // Verify work insight (used by hub-ui cost.tsx).
    let (status, insight) = fixture
        .get_json(&format!("/v1/hub/standup/work/{work_id}/insights"))
        .await;
    assert_eq!(status, StatusCode::OK, "insight failed: {insight}");
    assert_eq!(insight["usage"]["observations"], 2);
    assert_eq!(insight["usage"]["input_tokens"], 2000);
    assert_eq!(insight["usage"]["output_tokens"], 700);
    assert_eq!(insight["usage"]["cache_read_input_tokens"], 300);
    assert_eq!(insight["usage"]["cache_creation_input_tokens"], 100);
    assert_eq!(insight["usage"]["cost_groups"][0]["amount_micros"], 7500);

    // Verify value-metrics (additive request totals).
    let metrics = fixture
        .mcp_call("agentscm_value_metrics", json!({ "work_id": work_id }))
        .await;
    assert_eq!(metrics["isError"], false, "value_metrics failed: {metrics}");
    let resources = &metrics["structuredContent"]["resources"];
    assert_eq!(resources["input_tokens"], "2000");
    assert_eq!(resources["output_tokens"], "700");
    assert_eq!(resources["unallocated_usage_records"], 0);
    assert_eq!(resources["groups"][0]["requests"], 2);
    assert_eq!(resources["groups"][0]["cache_read_input_tokens"], "300");
    assert_eq!(resources["costs"][0]["amount_micros"], "7500");

    // Verify shared conversation listing + bodies (used by hub-ui story.tsx).
    let conv_path = format!("/v1/hub/repos/acme%2Falpha/change-records/{work_id}/conversation");
    let (status, conv) = fixture.get_json(&conv_path).await;
    assert_eq!(status, StatusCode::OK, "conversation failed: {conv}");
    let entries = conv["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 2, "expected 2 turn summaries: {conv}");
    assert_eq!(entries[0]["kind"], "assistant_message");
    assert_eq!(entries[0]["availability"], "shared");
    assert_eq!(entries[0]["harness"], "mcp");
    assert_eq!(entries[1]["kind"], "assistant_message");
    assert_eq!(entries[1]["availability"], "shared");

    let mut texts = Vec::new();
    for entry in entries {
        let digest = entry["digest"].as_str().expect("digest");
        let (b_status, body) = fixture.get_json(&format!("{conv_path}/{digest}")).await;
        assert_eq!(b_status, StatusCode::OK, "body read failed: {body}");
        texts.push(body["content"].as_str().expect("content").to_owned());
    }
    assert_eq!(
        texts,
        vec![
            "Added inline usage and turn summary reporting to MCP checkpoint.",
            "Verified metrics aggregation and closed the task.",
        ]
    );
}

#[tokio::test]
async fn sharing_off_skips_turn_summary_body_while_still_recording_usage() {
    let fixture = CloudFixture::new(false);

    let started = fixture
        .mcp_call(
            "agentscm_start",
            json!({
                "task": "Private repo cloud task",
                "paths": ["src/main.rs"],
                "session": "cloud-sess-2"
            }),
        )
        .await;
    let work_id = started["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .expect("work_id")
        .to_owned();

    let cp = fixture
        .mcp_call(
            "agentscm_work_checkpoint",
            json!({
                "session": "cloud-sess-2",
                "kind": "progress",
                "summary": "Checkpoint with sharing off",
                "usage": {
                    "model": "gpt-6.1-sol",
                    "input_tokens": 500,
                    "output_tokens": 125
                },
                "turn_summary": "Should not be stored when conversation sharing is off."
            }),
        )
        .await;
    assert_eq!(cp["isError"], false, "checkpoint failed: {cp}");

    let (status, insight) = fixture
        .get_json(&format!("/v1/hub/standup/work/{work_id}/insights"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(insight["usage"]["input_tokens"], 500);
    assert_eq!(insight["usage"]["output_tokens"], 125);

    let conv_path = format!("/v1/hub/repos/acme%2Falpha/change-records/{work_id}/conversation");
    let (status, conv) = fixture.get_json(&conv_path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(conv["entries"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn invalid_usage_and_turn_summary_are_rejected_before_mutating_work() {
    let fixture = CloudFixture::new(true);

    let started = fixture
        .mcp_call(
            "agentscm_start",
            json!({
                "task": "Validation test",
                "paths": ["src/lib.rs"],
                "session": "cloud-sess-3"
            }),
        )
        .await;
    let work_id = started["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .expect("work_id")
        .to_owned();

    // Negative token count on checkpoint -> error, work untouched.
    let bad_cp = fixture
        .mcp_call(
            "agentscm_work_checkpoint",
            json!({
                "session": "cloud-sess-3",
                "kind": "progress",
                "summary": "Should fail",
                "usage": { "input_tokens": -1 }
            }),
        )
        .await;
    assert_eq!(bad_cp["isError"], true, "expected error: {bad_cp}");

    // Empty turn_summary on checkpoint -> error.
    let empty_turn = fixture
        .mcp_call(
            "agentscm_work_checkpoint",
            json!({
                "session": "cloud-sess-3",
                "kind": "progress",
                "summary": "Should fail",
                "turn_summary": "   \n\t  "
            }),
        )
        .await;
    assert_eq!(empty_turn["isError"], true, "expected error: {empty_turn}");

    // Invalid cost currency on done -> error, work stays active.
    let bad_done = fixture
        .mcp_call(
            "agentscm_done",
            json!({
                "session": "cloud-sess-3",
                "outcome": "complete",
                "usage": {
                    "cost": {
                        "kind": "reported_charge",
                        "currency": "usd",
                        "amount_micros": 100,
                        "basis": "test"
                    }
                }
            }),
        )
        .await;
    assert_eq!(bad_done["isError"], true, "expected error: {bad_done}");

    // Work item is still at updated_seq 1 and still active.
    let (status, insight) = fixture
        .get_json(&format!("/v1/hub/standup/work/{work_id}/insights"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(insight["usage"]["observations"], 0);
}

#[tokio::test]
async fn rejected_finish_or_handover_checkpoint_writes_no_turn_summary_and_does_not_block_valid() {
    let fixture = CloudFixture::new(true);

    let started = fixture
        .mcp_call(
            "agentscm_start",
            json!({
                "task": "Rejected terminal checkpoint test",
                "paths": ["src/lib.rs"],
                "session": "cloud-sess-4"
            }),
        )
        .await;
    assert_eq!(started["isError"], false, "start failed: {started}");
    let work_id = started["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .expect("work_id")
        .to_owned();
    let generation = started["structuredContent"]["work"]["item"]["generation"]
        .as_i64()
        .expect("generation");
    let updated_seq = started["structuredContent"]["work"]["item"]["updated_seq"]
        .as_i64()
        .expect("updated_seq");

    // 1. Non-leader finish checkpoint with turn_summary is rejected and must write nothing.
    let non_leader = fixture
        .mcp_call(
            "agentscm_work_checkpoint",
            json!({
                "work_id": work_id,
                "generation": generation,
                "expected_updated_seq": updated_seq,
                "session": "other-session",
                "operation_id": "op-reject-non-leader",
                "kind": "finish",
                "summary": "Unauthorized finish",
                "turn_summary": "Must never be persisted for a rejected non-leader finish."
            }),
        )
        .await;
    assert_eq!(
        non_leader["isError"], true,
        "expected non-leader error: {non_leader}"
    );

    // 2. Stale-fence handover checkpoint with turn_summary is rejected and must write nothing.
    let stale_fence = fixture
        .mcp_call(
            "agentscm_work_checkpoint",
            json!({
                "work_id": work_id,
                "generation": generation,
                "expected_updated_seq": updated_seq + 99,
                "session": "cloud-sess-4",
                "operation_id": "op-reject-stale-fence",
                "kind": "handover",
                "summary": "Stale handover",
                "turn_summary": "Must never be persisted for a stale-fence handover."
            }),
        )
        .await;
    assert_eq!(
        stale_fence["isError"], true,
        "expected stale-fence error: {stale_fence}"
    );

    // Verify no conversation entries were written by either rejected checkpoint.
    let conv_path = format!("/v1/hub/repos/acme%2Falpha/change-records/{work_id}/conversation");
    let (status, conv) = fixture.get_json(&conv_path).await;
    assert_eq!(status, StatusCode::OK, "conversation failed: {conv}");
    assert_eq!(
        conv["entries"].as_array().unwrap().len(),
        0,
        "rejected checkpoints must write no conversation entries: {conv}"
    );

    // 3. Valid lead finish checkpoint now succeeds and publishes its turn_summary post-commit.
    let valid_finish = fixture
        .mcp_call(
            "agentscm_work_checkpoint",
            json!({
                "work_id": work_id,
                "generation": generation,
                "expected_updated_seq": updated_seq,
                "session": "cloud-sess-4",
                "operation_id": "op-valid-finish",
                "kind": "finish",
                "summary": "Completed cleanly",
                "turn_summary": "Final valid finish summary."
            }),
        )
        .await;
    assert_eq!(
        valid_finish["isError"], false,
        "valid finish failed: {valid_finish}"
    );

    let (status, conv) = fixture.get_json(&conv_path).await;
    assert_eq!(status, StatusCode::OK, "conversation failed: {conv}");
    let entries = conv["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1, "expected 1 turn summary: {conv}");
    let digest = entries[0]["digest"].as_str().expect("digest");
    let (b_status, body) = fixture.get_json(&format!("{conv_path}/{digest}")).await;
    assert_eq!(b_status, StatusCode::OK, "body read failed: {body}");
    assert_eq!(body["content"], "Final valid finish summary.");

    // 4. Valid lead handover checkpoint on a new work item also publishes post-commit.
    let started2 = fixture
        .mcp_call(
            "agentscm_start",
            json!({
                "task": "Valid handover checkpoint test",
                "paths": ["src/other.rs"],
                "session": "cloud-sess-4b"
            }),
        )
        .await;
    assert_eq!(started2["isError"], false, "start2 failed: {started2}");
    let work_id2 = started2["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .expect("work_id2")
        .to_owned();
    let gen2 = started2["structuredContent"]["work"]["item"]["generation"]
        .as_i64()
        .expect("gen2");
    let seq2 = started2["structuredContent"]["work"]["item"]["updated_seq"]
        .as_i64()
        .expect("seq2");

    let valid_handover = fixture
        .mcp_call(
            "agentscm_work_checkpoint",
            json!({
                "work_id": work_id2,
                "generation": gen2,
                "expected_updated_seq": seq2,
                "session": "cloud-sess-4b",
                "operation_id": "op-valid-handover",
                "kind": "handover",
                "summary": "Handing over",
                "next_action": "Review and merge",
                "turn_summary": "Handover turn summary."
            }),
        )
        .await;
    assert_eq!(
        valid_handover["isError"], false,
        "valid handover failed: {valid_handover}"
    );
    let conv_path2 = format!("/v1/hub/repos/acme%2Falpha/change-records/{work_id2}/conversation");
    let (status, conv2) = fixture.get_json(&conv_path2).await;
    assert_eq!(status, StatusCode::OK, "conversation2 failed: {conv2}");
    let entries2 = conv2["entries"].as_array().expect("entries2 array");
    assert_eq!(
        entries2.len(),
        1,
        "expected 1 handover turn summary: {conv2}"
    );
    let digest2 = entries2[0]["digest"].as_str().expect("digest2");
    let (b_status, body2) = fixture.get_json(&format!("{conv_path2}/{digest2}")).await;
    assert_eq!(b_status, StatusCode::OK, "body2 read failed: {body2}");
    assert_eq!(body2["content"], "Handover turn summary.");
}

#[tokio::test]
async fn turn_summary_replay_succeeds_across_wall_clock_advance() {
    use crate::hub::change_record_http::{McpTurnSummary, publish_mcp_turn_summary};

    let fixture = CloudFixture::new(true);
    let started = fixture
        .mcp_call(
            "agentscm_start",
            json!({
                "task": "Replay determinism test",
                "paths": ["src/lib.rs"],
                "session": "cloud-sess-5"
            }),
        )
        .await;
    assert_eq!(started["isError"], false, "start failed: {started}");
    let item = &started["structuredContent"]["work"]["item"];
    let work_id = item["id"].as_str().expect("work_id").to_owned();
    let generation = item["generation"].as_i64().expect("generation");
    let updated_seq = item["updated_seq"].as_i64().expect("updated_seq");
    let last_checkin_at = item["last_checkin_at"].as_i64().expect("last_checkin_at");

    let t0 = unix_now();
    let principal = fixture
        .state
        .store
        .authenticate(&agent_token_digest(&fixture.bearer).unwrap(), t0)
        .unwrap()
        .expect("principal");

    let first = McpTurnSummary {
        work_id: &work_id,
        generation,
        session_id: "cloud-sess-5",
        operation_id: "op-replay-clock",
        sequence: (updated_seq as u64).saturating_mul(2),
        observed_at: last_checkin_at,
        summary: "Idempotent turn summary across wall-clock advance.",
        now: t0,
    };
    assert!(publish_mcp_turn_summary(&fixture.state, &principal, &first).unwrap());

    // Retry 5 seconds later with a distinct wall-clock `now` but the same deterministic `observed_at`.
    let retry = McpTurnSummary {
        now: t0 + 5,
        ..first
    };
    assert!(publish_mcp_turn_summary(&fixture.state, &principal, &retry).unwrap());

    let conv_path = format!("/v1/hub/repos/acme%2Falpha/change-records/{work_id}/conversation");
    let (status, conv) = fixture.get_json(&conv_path).await;
    assert_eq!(status, StatusCode::OK, "conversation failed: {conv}");
    let entries = conv["entries"].as_array().expect("entries array");
    assert_eq!(
        entries.len(),
        1,
        "replay must not duplicate entries: {conv}"
    );
}
