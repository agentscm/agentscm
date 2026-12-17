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

fn tool_names(tools: &serde_json::Value) -> Vec<&str> {
    let mut names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    names
}

fn pinned_skills_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path()
            .join(agentscm::skill_workflow::supported::LOCK_PATH),
        include_bytes!("../agentscm-skills.lock.json"),
    )
    .unwrap();
    dir
}

#[test]
fn dormant_tools_list_records_mcp_compact_once_across_repeated_calls() {
    let config = tempfile::tempdir().unwrap();
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    let mut reader = std::io::Cursor::new(input.as_bytes());
    let mut out = Vec::new();
    let mut prompted = false;
    let mut update_notice = super::UpdateNoticeState::default();
    let mut recorded_mcp_compact = false;

    let waited = super::unconnected_in(
        &mut reader,
        &mut out,
        || Err::<(), String>(super::NOT_CONNECTED.to_owned()),
        std::time::Duration::from_millis(5),
        |_| Ok(false),
        &mut prompted,
        &mut update_notice,
        None,
        &mut recorded_mcp_compact,
        Some(config.path()),
        Some(&[]),
    )
    .unwrap();
    assert!(waited.is_none());
    assert!(recorded_mcp_compact);

    let replies: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["result"]["tools"], json!([]));
    assert_eq!(replies[1]["result"]["tools"], json!([]));

    let overview = crate::savings_ledger::summarize_windows(config.path(), u64::MAX / 2);
    assert_eq!(overview.all_time.mcp_compacts, 1);
    assert_eq!(overview.all_time.est_tokens_saved, 2_400);
    assert_eq!(overview.sessions_all_time, 1);
}

#[test]
fn dormant_tools_list_attributes_mcp_compact_to_recorded_host_session() {
    use crate::client_session::{self, Process};

    let config = tempfile::tempdir().unwrap();
    let host = Process {
        pid: 4242,
        started: "Mon Nov  9 09:00:01 2026".into(),
        name: "claude".into(),
    };
    client_session::record_under(
        &client_session::directory(config.path()),
        &host,
        "native-42",
    )
    .unwrap();

    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n";
    let mut reader = std::io::Cursor::new(input.as_bytes());
    let mut out = Vec::new();
    let mut prompted = false;
    let mut update_notice = super::UpdateNoticeState::default();
    let mut recorded_mcp_compact = false;

    super::unconnected_in(
        &mut reader,
        &mut out,
        || Err::<(), String>(super::NOT_CONNECTED.to_owned()),
        std::time::Duration::from_millis(5),
        |_| Ok(false),
        &mut prompted,
        &mut update_notice,
        None,
        &mut recorded_mcp_compact,
        Some(config.path()),
        Some(std::slice::from_ref(&host)),
    )
    .unwrap();

    // SessionEnd receipt for the host session includes the McpCompact event.
    let receipt = crate::savings_ledger::session_end_receipt(config.path(), "native-42")
        .expect("host session receipt must include McpCompact");
    assert!(
        receipt.contains("1 0-tool MCP session"),
        "receipt={receipt}"
    );

    // Another event in the same host session does not double-count sessions in summarize_windows.
    crate::savings_ledger::record_event(
        config.path(),
        "native-42",
        crate::savings_ledger::SavingsKind::DiscoverySlice,
    );
    let overview = crate::savings_ledger::summarize_windows(config.path(), u64::MAX / 2);
    assert_eq!(overview.sessions_all_time, 1);
    assert_eq!(overview.all_time.mcp_compacts, 1);
    assert_eq!(overview.all_time.discovery_slices, 1);
}

#[test]
fn hooked_connected_without_pinned_skills_serves_only_tools_its_rules_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut tools = agentscm::hub::mcp::agent_tools();
    assert_eq!(tools.as_array().unwrap().len(), 14);
    let full_bytes = tools.to_string().len();
    super::apply_hooked_tools(&mut tools, dir.path(), true, None);
    assert_eq!(
        tool_names(&tools),
        [
            "agentscm_done",
            "agentscm_hub_message",
            "agentscm_start",
            "agentscm_work_checkpoint",
            "agentscm_work_transition",
        ]
    );
    // #1365's point was a smaller per-turn schema; the hooked list must stay well under the core one.
    assert!(tools.to_string().len() * 3 < full_bytes * 2);

    let mut init = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {"tools": {"listChanged": true}},
        "serverInfo": {"name": "agentscm", "version": "0.17.0"},
        "instructions": agentscm::hub::agent_rules::mcp_instructions(false, false),
    });
    super::apply_hooked_initialize(&mut init, dir.path(), true, None);
    assert_eq!(init["capabilities"]["tools"]["listChanged"], false);
    let instr = init["instructions"].as_str().unwrap();
    assert!(instr.len() < 450, "compact instructions too large: {instr}");
    // A hooked agent can only call what is listed (#1373): every tool its instructions, hooked
    // rules or pinned-skill instructions name must be in the list it is served.
    let skills_dir = pinned_skills_dir();
    let mut skills_init = json!({"instructions": "verbose"});
    super::apply_hooked_initialize(&mut skills_init, skills_dir.path(), true, None);
    let mut skills_tools = agentscm::hub::mcp::agent_tools();
    super::apply_hooked_tools(&mut skills_tools, skills_dir.path(), true, None);
    let rules = agentscm::hub::agent_rules::hooked_prose();
    for (text, listed) in [
        (instr, &tools),
        (rules.as_str(), &tools),
        (skills_init["instructions"].as_str().unwrap(), &skills_tools),
    ] {
        let listed = tool_names(listed);
        for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            assert!(
                !word.starts_with("agentscm_") || listed.contains(&word),
                "{word} is named but not listed: {text}"
            );
        }
    }

    // Explicit AGENTSCM_MCP_TOOLS=core/all or unhooked mode keeps full tools untouched.
    for (hooked, env) in [(false, None), (true, Some("core")), (true, Some("all"))] {
        let mut kept = agentscm::hub::mcp::agent_tools();
        super::apply_hooked_tools(&mut kept, dir.path(), hooked, env);
        assert_eq!(kept.as_array().unwrap().len(), 14);
    }
}

#[test]
fn hooked_connected_with_pinned_skills_adds_the_skill_gate_tools() {
    let dir = pinned_skills_dir();
    let mut tools = agentscm::hub::mcp::agent_tools();
    super::apply_hooked_tools(&mut tools, dir.path(), true, None);
    assert_eq!(
        tool_names(&tools),
        [
            "agentscm_done",
            "agentscm_hub_message",
            "agentscm_skill_evidence",
            "agentscm_skill_list",
            "agentscm_skill_status",
            "agentscm_start",
            "agentscm_work_checkpoint",
            "agentscm_work_transition",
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

    // An empty skills lockfile adds no skill tools.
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
    assert_eq!(tool_names(&empty_tools).len(), 5);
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
