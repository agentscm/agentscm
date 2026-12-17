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

#[test]
fn hooked_connected_without_pinned_skills_serves_zero_tools_and_compact_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let mut tools = agentscm::hub::mcp::agent_tools();
    assert_eq!(tools.as_array().unwrap().len(), 14);
    super::apply_hooked_tools(&mut tools, dir.path(), true, None);
    assert_eq!(tools, json!([]));

    let mut init = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {"tools": {"listChanged": true}},
        "serverInfo": {"name": "agentscm", "version": "0.17.0"},
        "instructions": agentscm::hub::agent_rules::mcp_instructions(false, false),
    });
    super::apply_hooked_initialize(&mut init, dir.path(), true, None);
    assert_eq!(init["capabilities"]["tools"]["listChanged"], false);
    let instr = init["instructions"].as_str().unwrap();
    assert!(instr.len() < 350, "compact instructions too large: {instr}");
    assert!(!instr.contains("agentscm_start"));
    assert!(!instr.contains("agentscm_done"));

    // Explicit AGENTSCM_MCP_TOOLS=core/all or unhooked mode keeps full tools untouched.
    for (hooked, env) in [(false, None), (true, Some("core")), (true, Some("all"))] {
        let mut kept = agentscm::hub::mcp::agent_tools();
        super::apply_hooked_tools(&mut kept, dir.path(), hooked, env);
        assert_eq!(kept.as_array().unwrap().len(), 14);
    }
}

#[test]
fn hooked_connected_with_pinned_skills_keeps_only_skill_gate_tools() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path()
            .join(agentscm::skill_workflow::supported::LOCK_PATH),
        include_bytes!("../agentscm-skills.lock.json"),
    )
    .unwrap();
    let mut tools = agentscm::hub::mcp::agent_tools();
    super::apply_hooked_tools(&mut tools, dir.path(), true, None);
    let mut names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "agentscm_skill_evidence",
            "agentscm_skill_list",
            "agentscm_skill_status",
        ]
    );

    let mut init = json!({
        "capabilities": {"tools": {"listChanged": true}},
        "instructions": "verbose",
    });
    super::apply_hooked_initialize(&mut init, dir.path(), true, None);
    assert_eq!(init["capabilities"]["tools"]["listChanged"], false);
    let instr = init["instructions"].as_str().unwrap();
    assert!(instr.contains("agentscm_skill_status"));
    assert!(instr.contains("agentscm_skill_evidence"));

    // An empty skills lockfile serves zero tools.
    let empty_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        empty_dir
            .path()
            .join(agentscm::skill_workflow::supported::LOCK_PATH),
        r#"{"version":1,"skills":[]}"#,
    )
    .unwrap();
    let mut empty_tools = agentscm::hub::mcp::agent_tools();
    super::apply_hooked_tools(&mut empty_tools, empty_dir.path(), true, None);
    assert_eq!(empty_tools, json!([]));
}

#[test]
fn hooked_connected_preserves_read_only_token_tools_and_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let mut ro_tools = json!([
        {"name": "agentscm_work_status"},
        {"name": "agentscm_work_overview"},
        {"name": "agentscm_work_preflight"},
    ]);
    super::apply_hooked_tools(&mut ro_tools, dir.path(), true, None);
    assert_eq!(ro_tools.as_array().unwrap().len(), 3);

    let mut ro_init = json!({
        "capabilities": {"tools": {"listChanged": false}},
        "instructions": "Read-only AgentSCM access. Stay read-only.",
    });
    super::apply_hooked_initialize(&mut ro_init, dir.path(), true, None);
    assert_eq!(
        ro_init["instructions"],
        "Read-only AgentSCM access. Stay read-only."
    );
}
