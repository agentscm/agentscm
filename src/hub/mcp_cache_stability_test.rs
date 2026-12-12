use std::sync::Arc;

use serde_json::{Value, json};

use super::super::HubState;
use super::super::store::{self, ForgeIdentity, mint_bound_agent_token, unix_now};
use super::*;
use crate::backend::LocalBackend;

#[test]
fn initialize_and_tools_list_are_byte_identical_across_repeated_calls() {
    for (read_only, all_tools, hooked) in [
        (false, false, false),
        (false, false, true),
        (false, true, false),
        (true, false, false),
    ] {
        let first = serde_json::to_string(&initialize_for_mode(None, read_only, all_tools, hooked))
            .unwrap();
        let second =
            serde_json::to_string(&initialize_for_mode(None, read_only, all_tools, hooked))
                .unwrap();
        assert_eq!(first, second);
        let parsed: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(
            parsed.pointer("/capabilities/tools/listChanged"),
            Some(&Value::Bool(false)),
            "Hub initialize must advertise static tools (listChanged=false)"
        );
    }

    for (read_only, tool_set, skills, multi_repo) in [
        (false, ToolSet::Core, false, false),
        (false, ToolSet::Core, false, true),
        (false, ToolSet::Default, true, false),
        (false, ToolSet::Default, false, false),
        (false, ToolSet::All, true, true),
        (true, ToolSet::Default, true, false),
    ] {
        let first =
            serde_json::to_string(&tools_for(read_only, tool_set, skills, multi_repo)).unwrap();
        let second =
            serde_json::to_string(&tools_for(read_only, tool_set, skills, multi_repo)).unwrap();
        assert_eq!(first, second);
    }
}

#[tokio::test]
async fn http_mcp_initialize_and_tools_list_stay_byte_identical_across_mutating_hub_state() {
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
                user_id: 601,
            },
            "mcp-user",
        )
        .unwrap();
    let (_, token, _) = mint_bound_agent_token(
        &*store,
        &owner.id,
        "mcp-agent",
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
    let app = routes().with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let call_mcp = |endpoint: &str, body: Value| {
        let client = client.clone();
        let url = format!("{url}{endpoint}");
        let token = token.clone();
        async move {
            client
                .post(url)
                .bearer_auth(token)
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .body(body.to_string())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };

    let init_req = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}});
    let list_req = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});

    let init_before = call_mcp("/mcp?tools=core&hooks=1", init_req.clone()).await;
    let list_core_before = call_mcp("/mcp?tools=core&hooks=1", list_req.clone()).await;
    let list_default_before = call_mcp("/mcp", list_req.clone()).await;

    // Mutate Hub state via MCP agentscm_start.
    let start_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "agentscm_start",
            "arguments": {
                "task": "Mutate state between tools/list calls",
                "paths": ["src/lib.rs"],
                "session": "s-mcp-1"
            }
        }
    });
    let _ = call_mcp("/mcp?tools=core&hooks=1", start_req).await;
    let _ = unix_now();

    let init_after = call_mcp("/mcp?tools=core&hooks=1", init_req).await;
    let list_core_after = call_mcp("/mcp?tools=core&hooks=1", list_req.clone()).await;
    let list_default_after = call_mcp("/mcp", list_req).await;

    assert_eq!(
        init_before, init_after,
        "HTTP /mcp initialize must stay byte-identical"
    );
    assert_eq!(
        list_core_before, list_core_after,
        "HTTP /mcp?tools=core tools/list must stay byte-identical after Hub state mutation"
    );
    assert_eq!(
        list_default_before, list_default_after,
        "HTTP /mcp tools/list must stay byte-identical after Hub state mutation"
    );
}
