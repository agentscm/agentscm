use serde_json::{Value, json};

use super::append_version_warning_to_initialize;
use super::tests::{proxied, saved, servers};

#[tokio::test]
async fn mcp_forward_sends_cli_version_header_and_warns_when_client_older_than_hub() {
    let init_reply = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {"listChanged": true}},
            "serverInfo": {"name": "agentscm", "version": "999.0.0"},
            "instructions": "Base instructions."
        }
    })
    .to_string();
    let (hub, requests) = servers(&[(200, "application/json", &init_reply)]);
    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n";
    let output = proxied(
        input,
        &saved(hub, "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;
    let reply: Value = serde_json::from_str(output.lines().next().unwrap()).unwrap();
    let instructions = reply["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("older than Hub 999.0.0"),
        "expected outdated-client warning in: {instructions}"
    );
    assert!(
        instructions.contains("agentscm update"),
        "expected agentscm update command in: {instructions}"
    );
    let captured = requests.recv().unwrap();
    assert!(
        captured.to_ascii_lowercase().contains(&format!(
            "x-agentscm-cli-version: {}",
            env!("CARGO_PKG_VERSION")
        )),
        "expected X-Agentscm-Cli-Version header in: {captured}"
    );
}

#[tokio::test]
async fn mcp_initialize_on_http_error_names_hub_url_and_status() {
    let (hub, _requests) = servers(&[(503, "application/json", "{\"error\":\"unavailable\"}")]);
    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n";
    let output = proxied(
        input,
        &saved(hub.clone(), "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;
    let reply: Value = serde_json::from_str(output.lines().next().unwrap()).unwrap();
    let instructions = reply["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains(&format!("Hub at {hub} returned HTTP 503")),
        "expected Hub URL and HTTP 503 cause in: {instructions}"
    );
}

#[test]
fn initialize_does_not_warn_when_client_matches_or_exceeds_hub() {
    let mut same = json!({
        "serverInfo": {"name": "agentscm", "version": env!("CARGO_PKG_VERSION")},
        "instructions": "Base."
    });
    append_version_warning_to_initialize(&mut same);
    assert_eq!(same["instructions"], "Base.");

    let mut older_hub = json!({
        "serverInfo": {"name": "agentscm", "version": "0.0.1"},
        "instructions": "Base."
    });
    append_version_warning_to_initialize(&mut older_hub);
    assert_eq!(older_hub["instructions"], "Base.");
}

#[tokio::test]
async fn mcp_426_client_upgrade_required_keeps_local_discovery_and_surfaces_update_command() {
    use agentscm::hub::agent_rules;
    use agentscm::hub::error_envelope::{ErrorCode, ErrorEnvelope};

    let mut envelope = ErrorEnvelope::new(ErrorCode::ClientUpgradeRequired);
    envelope.message = "This AgentSCM client is older than the minimum version (999.0.0) this Hub allows; run `agentscm update` and restart your agent session.".into();
    let refusal = serde_json::to_string(&envelope).unwrap();
    let (hub, requests) = servers(&[
        (426, "application/json", &refusal),
        (426, "application/json", &refusal),
        (426, "application/json", &refusal),
        (426, "application/json", &refusal),
    ]);
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"agentscm_status\",\"arguments\":{}}}\n",
    );
    let output = proxied(
        input,
        &saved(hub.clone(), "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;

    for _ in 0..4 {
        assert!(requests.recv().is_ok());
    }

    let lines: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // Notification without `id` emits no JSON-RPC response on 426.
    assert_eq!(lines.len(), 3, "{output}");

    assert_eq!(lines[0]["id"], 1);
    let instructions = lines[0]["result"]["instructions"].as_str().unwrap();
    assert!(instructions.starts_with(&agent_rules::prose()));
    assert!(instructions.contains(&hub), "{instructions}");
    assert!(instructions.contains("999.0.0"), "{instructions}");
    assert!(instructions.contains("agentscm update"), "{instructions}");
    for (host, budget) in agent_rules::MCP_INSTRUCTION_BUDGETS {
        let units = instructions.encode_utf16().count();
        assert!(units <= budget, "{host}: {units}/{budget} UTF-16 units");
    }

    assert_eq!(lines[1]["id"], 2);
    let tools = lines[1]["result"]["tools"].as_array().unwrap();
    assert!(!tools.is_empty(), "expected local tools list on 426");

    assert_eq!(lines[2]["id"], 3);
    assert_eq!(lines[2]["error"]["code"], -32000);
    let err_msg = lines[2]["error"]["message"].as_str().unwrap();
    assert!(err_msg.contains("999.0.0"), "{err_msg}");
    assert!(err_msg.contains("agentscm update"), "{err_msg}");
    assert_eq!(
        lines[2]["error"]["data"]["error"],
        "client_upgrade_required"
    );
    assert_eq!(
        lines[2]["error"]["data"]["recovery"]["command"],
        "agentscm update"
    );

    // Even an oversized custom 426 message stays within MCP_INSTRUCTION_BUDGETS and names `agentscm update`.
    let long_body = json!({
        "error": "client_upgrade_required",
        "message": "x".repeat(2_000)
    })
    .to_string();
    let (long_hub, _long_requests) = servers(&[(426, "application/json", &long_body)]);
    let long_out = proxied(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
        &saved(long_hub, "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;
    let long_reply: Value = serde_json::from_str(long_out.lines().next().unwrap()).unwrap();
    let long_instructions = long_reply["result"]["instructions"].as_str().unwrap();
    assert!(
        long_instructions.contains("agentscm update"),
        "{long_instructions}"
    );
    for (host, budget) in agent_rules::MCP_INSTRUCTION_BUDGETS {
        let units = long_instructions.encode_utf16().count();
        assert!(units <= budget, "{host}: {units}/{budget} UTF-16 units");
    }
}
