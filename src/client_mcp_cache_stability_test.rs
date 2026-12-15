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
    let different_tools = agentscm::hub::mcp::all_agent_tools();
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

#[test]
fn dormant_unconnected_serves_zero_tools_and_static_capabilities() {
    let init = super::local_result(
        &json!({"method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        super::NOT_CONNECTED,
        true,
    )
    .unwrap();
    assert_eq!(init["capabilities"]["tools"]["listChanged"], false);

    let list =
        super::local_result(&json!({"method": "tools/list"}), super::NOT_CONNECTED, true).unwrap();
    assert_eq!(list["tools"], json!([]));
}

#[test]
fn compaction_veto_warns_when_remaining_turns_do_not_amortize_cold_write() {
    // 100k cached prefix compacted to 40k with only 2 turns left:
    // warm = 2 * 100k * 0.10 = 20k; compacted = 40k * 1.25 + 1 * 40k * 0.10 = 54k -> veto.
    let warning = super::compaction_veto_advisory(100_000, 40_000, 2);
    assert!(
        warning.is_some(),
        "expected compaction veto advisory when cold write exceeds remaining warm reads"
    );
    assert!(warning.unwrap().contains("defer mid-session compaction"));

    // 100k cached prefix compacted to 20k with 20 turns left:
    // warm = 20 * 100k * 0.10 = 200k; compacted = 20k * 1.25 + 19 * 20k * 0.10 = 63k -> allow.
    assert!(super::compaction_veto_advisory(100_000, 20_000, 20).is_none());
    assert!(super::compaction_veto_advisory(0, 20_000, 5).is_none());
}
