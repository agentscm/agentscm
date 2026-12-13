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
