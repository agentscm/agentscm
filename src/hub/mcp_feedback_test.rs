use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use axum::extract::Request;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::IntoResponse;
use axum::{Json as AxumJson, Router};
use serde_json::{Value, json};

use super::super::HubState;
use super::super::agent_rules;
use super::super::store::{self, ForgeIdentity, mint_bound_agent_token};
use super::*;
use crate::backend::LocalBackend;

fn extract_agentscm_tools(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if text[i..].starts_with("agentscm_") {
            let start = i;
            i += "agentscm_".len();
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.insert(text[start..i].to_owned());
        } else {
            i += 1;
        }
    }
    out
}

fn listed_names(read_only: bool, tool_set: ToolSet) -> BTreeSet<String> {
    tools_for(read_only, tool_set, false)
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn instructions_only_reference_listed_tools() {
    let cases = [
        (false, ToolSet::Core, false),
        (false, ToolSet::Core, true),
        (false, ToolSet::All, false),
        (true, ToolSet::Core, false),
        (true, ToolSet::All, false),
    ];
    for (read_only, tool_set, hooked) in cases {
        let all_tools = tool_set == ToolSet::All;
        let instructions = agent_rules::mcp_instructions_for_mode(read_only, all_tools, hooked);
        let listed = listed_names(read_only, tool_set);
        let referenced = extract_agentscm_tools(&instructions);
        for name in referenced {
            assert!(
                listed.contains(&name),
                "instructions (read_only={read_only}, all_tools={all_tools}, hooked={hooked}) \
                 referenced `{name}`, which is hidden from tools/list"
            );
        }
    }

    let core_listed = listed_names(false, ToolSet::Core);
    for required in [
        "agentscm_start",
        "agentscm_work_checkpoint",
        "agentscm_done",
        "agentscm_work_transition",
        "agentscm_coordination_inbox",
        "agentscm_skill_list",
        "agentscm_skill_status",
        "agentscm_skill_evidence",
        "agentscm_feedback",
    ] {
        assert!(
            core_listed.contains(required),
            "missing {required} from CORE_TOOLS"
        );
    }

    let hooked = agent_rules::hooked_prose();
    assert!(hooked.contains("agentscm_work_checkpoint"));
    assert!(hooked.contains("agentscm_done"));
    assert!(!hooked.contains("checkpoints, and finish automatically"));
}

#[derive(Clone, Default)]
struct MockCollector {
    revision: String,
    stored: Arc<Mutex<Vec<Value>>>,
}

async fn mock_collector_handler(
    AxumState(collector): AxumState<MockCollector>,
    req: Request,
) -> impl IntoResponse {
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    if method == Method::GET && path == "/v1/agent-feedback/eligibility" {
        return (
            StatusCode::OK,
            AxumJson(json!({
                "enabled": true,
                "revision": collector.revision,
            })),
        );
    }
    if method == Method::POST && path == "/v1/agent-feedback" {
        let bytes = axum::body::to_bytes(req.into_body(), 16 * 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        collector.stored.lock().unwrap().push(body);
        return (StatusCode::ACCEPTED, AxumJson(json!({"accepted": true})));
    }
    (
        StatusCode::NOT_FOUND,
        AxumJson(json!({"error": "not found"})),
    )
}

#[tokio::test]
async fn fresh_session_feedback_auto_populates_context_and_reaches_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let owner = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 901,
            },
            "feedback-user",
        )
        .unwrap();
    let (_, token, _) = mint_bound_agent_token(
        &*store,
        &owner.id,
        "feedback-agent",
        "acme/widgets",
        101,
        3600,
        false,
    )
    .unwrap();
    let raw_token = token.expose().to_owned();
    let principal = store
        .authenticate(&store::agent_token_digest(&raw_token).unwrap(), unix_now())
        .unwrap()
        .expect("principal");
    let objects = Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap());
    let state = HubState::new(store, objects);

    // Start a loopback mock collector representing control-plane + store.
    let collector = MockCollector {
        revision: "11111111-1111-4111-8111-111111111111".into(),
        stored: Arc::new(Mutex::new(Vec::new())),
    };
    let collector_app = Router::new()
        .fallback(mock_collector_handler)
        .with_state(collector.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let collector_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, collector_app).await.unwrap() });

    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {raw_token}")).unwrap(),
    );
    headers.insert(CLIENT_NAME_HEADER, HeaderValue::from_static("claude"));

    // 1. Fresh session starts Work.
    let start_reply = call_inner(
        &state,
        &principal,
        &headers,
        false,
        false,
        Some(&json!({
            "name": "agentscm_start",
            "arguments": {
                "task": "Test feedback flow",
                "paths": ["src/lib.rs"],
                "session": "fresh-sess-1"
            }
        })),
    )
    .await
    .unwrap();
    assert_eq!(start_reply["isError"], false, "{start_reply}");
    let work_id = start_reply["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .expect("work id")
        .to_owned();

    // Active Work with 0 checkpoints is rejected.
    let uncheckpointed = submit_feedback_to(
        &state,
        &principal,
        &headers,
        FeedbackArgs {
            surface: "coordination".into(),
            friction: "none".into(),
            impact: "none".into(),
            experience: "as_expected".into(),
            observation: None,
            idea: None,
            work_id: None,
            session: Some("fresh-sess-1".into()),
            client: None,
        },
        Some(&collector_url),
        true,
    )
    .await;
    assert!(
        uncheckpointed.is_err(),
        "uncheckpointed active work must not qualify"
    );

    // 2. Checkpoint active Work (simulating silent-hook Progress checkpoint) -> feedback accepted!
    let cp_reply = call_inner(
        &state,
        &principal,
        &headers,
        false,
        false,
        Some(&json!({
            "name": "agentscm_work_checkpoint",
            "arguments": {
                "work_id": work_id,
                "session": "fresh-sess-1",
                "kind": "progress",
                "summary": "Edited src/lib.rs"
            }
        })),
    )
    .await
    .unwrap();
    assert_eq!(cp_reply["isError"], false, "{cp_reply}");

    // Device/OAuth credential (allow_bearer_forward=false) never forwards Authorization header.
    let device_refused = submit_feedback_to(
        &state,
        &principal,
        &headers,
        FeedbackArgs {
            surface: "coordination".into(),
            friction: "none".into(),
            impact: "none".into(),
            experience: "as_expected".into(),
            observation: None,
            idea: None,
            work_id: None,
            session: Some("fresh-sess-1".into()),
            client: None,
        },
        Some(&collector_url),
        false,
    )
    .await
    .unwrap();
    assert_eq!(device_refused["accepted"], false);
    assert_eq!(device_refused["reason"], "unsupported_auth");
    assert_eq!(collector.stored.lock().unwrap().len(), 0);

    let checkpointed_ok = submit_feedback_to(
        &state,
        &principal,
        &headers,
        FeedbackArgs {
            surface: "coordination".into(),
            friction: "none".into(),
            impact: "none".into(),
            experience: "helped".into(),
            observation: Some("Checkpoint flow worked cleanly.".into()),
            idea: None,
            work_id: None,
            session: None,
            client: None,
        },
        Some(&collector_url),
        true,
    )
    .await
    .unwrap();
    assert_eq!(checkpointed_ok["accepted"], true);
    assert_eq!(checkpointed_ok["work_id"], work_id);
    assert_eq!(checkpointed_ok["session"], "fresh-sess-1");

    // 3. Complete Work with agentscm_done -> reply prompts for agentscm_feedback.
    let done_reply = call_inner(
        &state,
        &principal,
        &headers,
        false,
        false,
        Some(&json!({
            "name": "agentscm_done",
            "arguments": {
                "outcome": "complete",
                "summary": "Finished feedback flow",
                "session": "fresh-sess-1"
            }
        })),
    )
    .await
    .unwrap();
    assert_eq!(done_reply["isError"], false, "{done_reply}");
    let done_text = done_reply["content"][0]["text"].as_str().unwrap();
    assert!(
        done_text.contains("agentscm_feedback"),
        "agentscm_done reply should prompt for agentscm_feedback: {done_text}"
    );

    // 4. Submit feedback after completion with work_id and session omitted -> auto-populated!
    let completed_ok = submit_feedback_to(
        &state,
        &principal,
        &headers,
        FeedbackArgs {
            surface: "completion".into(),
            friction: "none".into(),
            impact: "none".into(),
            experience: "as_expected".into(),
            observation: None,
            idea: None,
            work_id: None,
            session: None,
            client: None,
        },
        Some(&collector_url),
        true,
    )
    .await
    .unwrap();
    assert_eq!(completed_ok["accepted"], true);
    assert_eq!(completed_ok["work_id"], work_id);
    assert_eq!(completed_ok["session"], "fresh-sess-1");

    let stored = collector.stored.lock().unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0]["version"], 3);
    assert_eq!(stored[0]["client"], "claude");
    assert_eq!(stored[0]["work_id"], work_id);
    assert_eq!(stored[0]["session"], "fresh-sess-1");
    assert_eq!(stored[1]["surface"], "completion");
    assert_eq!(stored[1]["work_id"], work_id);
    assert_eq!(stored[1]["session"], "fresh-sess-1");
}
