use std::sync::Arc;

use serde_json::{Value, json};

use super::super::HubState;
use super::super::hook::{BRANCH_HEADER, HOOK_MODE_HEADER, routes as hook_routes};
use super::super::store::{self, ForgeIdentity, mint_bound_agent_token};
use super::*;
use crate::backend::LocalBackend;

const TURN_ONE_TOKEN_BUDGET: usize = 5_800;

fn estimated_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

#[test]
fn combined_turn_one_prefix_stays_under_token_budget() {
    let core_tools = tools_for(false, ToolSet::Core, false);
    let core_arr = core_tools.as_array().expect("core tools array");
    assert_eq!(core_arr.len(), CORE_TOOLS.len());
    assert!(
        core_arr.len() <= 14,
        "default tools/list exceeded 14 tools: {}",
        core_arr.len()
    );

    let all_tools = tools_for(false, ToolSet::All, false);
    let core_bytes = core_tools.to_string().len();
    let all_bytes = all_tools.to_string().len();
    assert!(
        core_bytes * 100 < all_bytes * 35,
        "core tools/list ({core_bytes} B) should cut full list ({all_bytes} B) by >65%"
    );

    let ro_core = tools_for(true, ToolSet::Core, false);
    assert_eq!(
        ro_core.as_array().expect("read-only core array").len(),
        CORE_READ_ONLY_TOOLS.len()
    );

    let core_tokens = estimated_tokens(core_bytes);
    assert!(
        core_tokens < TURN_ONE_TOKEN_BUDGET,
        "core tools/list exceeded {TURN_ONE_TOKEN_BUDGET} estimated tokens: {core_tokens} ({core_bytes} B)"
    );

    // Silent SessionStart injects 0 characters on the clean happy path.
    let silent_session_start_bytes = 0usize;

    // Hooked turn-1 prefix (core tools/list + silent SessionStart + hooked instructions) < 4,000 tokens.
    let hooked_init = initialize_for_mode(None, false, false, true);
    let hooked_instructions = hooked_init["instructions"]
        .as_str()
        .expect("instructions string");
    let hooked_total_bytes = core_bytes + silent_session_start_bytes + hooked_instructions.len();
    let hooked_total_tokens = estimated_tokens(hooked_total_bytes);
    assert!(
        hooked_total_tokens < TURN_ONE_TOKEN_BUDGET,
        "hooked turn-1 prefix exceeded {TURN_ONE_TOKEN_BUDGET} estimated tokens: \
         {hooked_total_tokens} tokens ({hooked_total_bytes} B = tools {core_bytes} B + instructions {} B)",
        hooked_instructions.len()
    );

    // Non-hooked fallback (core tools/list + full MCP-only instructions) stays tightly bounded.
    const NON_HOOKED_TOKEN_BUDGET: usize = 6_200;
    let fallback_init = initialize_for_mode(None, false, false, false);
    let fallback_instructions = fallback_init["instructions"]
        .as_str()
        .expect("instructions string");
    let fallback_total_bytes =
        core_bytes + silent_session_start_bytes + fallback_instructions.len();
    let fallback_total_tokens = estimated_tokens(fallback_total_bytes);
    assert!(
        fallback_total_tokens < NON_HOOKED_TOKEN_BUDGET,
        "non-hooked turn-1 prefix exceeded {NON_HOOKED_TOKEN_BUDGET} estimated tokens: \
         {fallback_total_tokens} tokens ({fallback_total_bytes} B = tools {core_bytes} B + instructions {} B)",
        fallback_instructions.len()
    );

    // Multi-repo tokens add an optional `repo` property to each core tool; hooked mode still fits.
    let multi_repo_bytes = tools_for(false, ToolSet::Core, true).to_string().len();
    let hooked_instructions = initialize_for_mode(None, false, false, true)["instructions"]
        .as_str()
        .expect("hooked instructions")
        .len();
    let multi_repo_tokens = estimated_tokens(multi_repo_bytes + hooked_instructions);
    assert!(
        multi_repo_tokens < TURN_ONE_TOKEN_BUDGET,
        "multi-repo hooked turn-1 prefix exceeded {TURN_ONE_TOKEN_BUDGET} tokens: {multi_repo_tokens}"
    );
}

#[tokio::test]
async fn default_mcp_lists_core_tools_and_keeps_non_core_tools_callable() {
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
                user_id: 701,
            },
            "prefix-user",
        )
        .unwrap();
    let (_, token, _) = mint_bound_agent_token(
        &*store,
        &owner.id,
        "prefix-agent",
        "acme/widgets",
        101,
        3600,
        false,
    )
    .unwrap();
    let token = token.expose().to_owned();
    let objects = Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap());
    let state = HubState::new(store, objects);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = routes().merge(hook_routes()).with_state(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let list_req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let init_req = json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}});

    let default_list_raw = client
        .post(format!("{url}/mcp"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(list_req.to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let explicit_core_raw = client
        .post(format!("{url}/mcp?tools=core"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(list_req.to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        default_list_raw, explicit_core_raw,
        "default /mcp and /mcp?tools=core must be byte-identical"
    );

    let init_raw = client
        .post(format!("{url}/mcp?hooks=1"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(init_req.to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let init_json: Value = serde_json::from_str(&init_raw).unwrap();

    let start_raw = client
        .post(format!("{url}/v1/hub/hook/claude?repo=acme/widgets"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .header(HOOK_MODE_HEADER, "silent")
        .header(BRANCH_HEADER, "feat/prefix-budget")
        .body(
            json!({
                "session_id": "sess-prefix-1",
                "cwd": "/repo",
                "hook_event_name": "SessionStart",
                "source": "startup"
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&start_raw).unwrap(),
        json!({})
    );

    let default_tools =
        serde_json::from_str::<Value>(&default_list_raw).unwrap()["result"]["tools"].to_string();
    let instructions = init_json["result"]["instructions"].as_str().unwrap();
    let total_tokens = estimated_tokens(default_tools.len() + instructions.len());
    assert!(
        total_tokens < TURN_ONE_TOKEN_BUDGET,
        "HTTP turn-1 prefix exceeded {TURN_ONE_TOKEN_BUDGET} tokens: {total_tokens}"
    );

    // Non-core tools remain callable by name on default /mcp.
    let non_core_raw = client
        .post(format!("{url}/mcp"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "agentscm_work_status", "arguments": {}}
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let non_core_call: Value = serde_json::from_str(&non_core_raw).unwrap();
    assert_eq!(non_core_call["result"]["isError"], false, "{non_core_call}");
}
