use serde_json::{Value, json};

use super::TOOLS_CHANGED;
use super::tests::{proxied, saved, servers};

#[tokio::test]
async fn suppresses_redundant_list_changed_when_hub_tools_match_local_fallback() {
    let hub_tools = agentscm::hub::mcp::agent_tools();
    let listed = json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": hub_tools}}).to_string();
    let (hub, _requests) = servers(&[
        (503, "application/json", "{\"error\":\"unavailable\"}"),
        (200, "application/json", &listed),
    ]);
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    let output = proxied(
        input,
        &saved(hub, "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;
    let replies: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replies.len(),
        2,
        "identical Hub tools/list must not emit redundant list_changed: {output}"
    );
    assert_eq!(replies[0]["result"]["tools"], replies[1]["result"]["tools"]);
}

#[tokio::test]
async fn emits_list_changed_when_hub_tools_differ_from_local_fallback() {
    let different_tools = agentscm::hub::mcp::core_agent_tools();
    let listed =
        json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": different_tools}}).to_string();
    let (hub, _requests) = servers(&[
        (503, "application/json", "{\"error\":\"unavailable\"}"),
        (200, "application/json", &listed),
    ]);
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    let output = proxied(
        input,
        &saved(hub, "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;
    let replies: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replies.len(),
        3,
        "changed Hub tools/list must still emit list_changed: {output}"
    );
    assert_eq!(replies[2], *TOOLS_CHANGED);
}
