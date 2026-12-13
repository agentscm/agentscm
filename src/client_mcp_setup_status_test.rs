use std::path::Path;

use serde_json::{Value, json};

use super::append_setup_attention_to_reply;
use crate::client_update::{ManualAttention, State, load_state, state_path};

fn write_state(config: &Path, state: &State) {
    let contents = format!("{}\n", serde_json::to_string_pretty(state).unwrap());
    crate::hub_cli::write_private(&state_path(config), &contents).unwrap();
}

fn setup_call(agent: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "agentscm_setup_status",
            "arguments": { "agent": agent }
        }
    })
}

#[test]
fn empty_manual_attention_leaves_setup_status_reply_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    let original = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "isError": false,
            "content": [{"type": "text", "text": "{\"agent\":\"claude\",\"native_verified\":true}"}]
        }
    });
    let mut reply = original.clone();
    append_setup_attention_to_reply(&mut reply, &setup_call("claude"), &config);
    assert_eq!(reply, original);

    write_state(&config, &State::default());
    append_setup_attention_to_reply(&mut reply, &setup_call("claude"), &config);
    assert_eq!(reply, original);
}

#[test]
fn codex_hooks_changed_surfaces_until_native_verified_then_clears() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    write_state(
        &config,
        &State {
            manual_attention: vec![
                ManualAttention {
                    agent: "claude".into(),
                    kind: "refresh_failed".into(),
                    summary: "claude CLI missing".into(),
                    action: "Run `agentscm client setup --agent claude` in a terminal, then restart Claude Code.".into(),
                    recorded_at: Some(2_000),
                },
                ManualAttention {
                    agent: "codex".into(),
                    kind: "codex_hooks_changed".into(),
                    summary: "Codex plugin hooks changed during automatic refresh.".into(),
                    action: "In Codex, run `/hooks` once to review and trust the updated AgentSCM hooks, then restart Codex sessions.".into(),
                    recorded_at: Some(2_000),
                },
            ],
            ..State::default()
        },
    );

    // When native_verified is false, codex_hooks_changed remains and is ordered first for requested agent "codex",
    // while content[0]["text"] stays strict JSON untouched.
    let raw_json =
        "{\"agent\":\"codex\",\"mcp_verified\":true,\"native_verified\":false,\"expires_at\":2900}";
    let mut unverified = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "isError": false,
            "content": [{"type": "text", "text": raw_json}]
        }
    });
    append_setup_attention_to_reply(&mut unverified, &setup_call("codex"), &config);
    assert_eq!(
        unverified["result"]["content"][0]["text"].as_str(),
        Some(raw_json)
    );
    let note = unverified["result"]["content"][1]["text"].as_str().unwrap();
    assert!(note.starts_with(
        "AgentSCM local integration refresh needs manual attention:\n- codex (codex_hooks_changed):"
    ));
    assert!(note.contains("\n- claude (refresh_failed): claude CLI missing"));
    assert_eq!(load_state(&config).unwrap().manual_attention.len(), 2);

    // A stale native_verified observation recorded before the refresh (`expires_at - TTL < recorded_at`)
    // must NOT clear codex_hooks_changed prematurely.
    let stale_verified_json = format!(
        "{{\"agent\":\"codex\",\"mcp_verified\":true,\"native_verified\":true,\"expires_at\":{}}}",
        2_000 + agentscm::hub::onboarding::TTL - 10
    );
    let mut stale_verified = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "isError": false,
            "content": [{"type": "text", "text": stale_verified_json}]
        }
    });
    append_setup_attention_to_reply(&mut stale_verified, &setup_call("codex"), &config);
    assert!(
        stale_verified["result"]["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("codex_hooks_changed")
    );
    assert_eq!(load_state(&config).unwrap().manual_attention.len(), 2);

    // Once Codex reports native_verified: true at or after recorded_at (`expires_at - TTL >= recorded_at`),
    // codex_hooks_changed clears automatically while claude's item remains.
    let verified_json = format!(
        "{{\"agent\":\"codex\",\"mcp_verified\":true,\"native_verified\":true,\"expires_at\":{}}}",
        2_000 + agentscm::hub::onboarding::TTL
    );
    let mut verified = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "result": {
            "isError": false,
            "content": [{"type": "text", "text": verified_json}]
        }
    });
    append_setup_attention_to_reply(&mut verified, &setup_call("codex"), &config);
    assert_eq!(
        verified["result"]["content"][0]["text"].as_str(),
        Some(verified_json.as_str())
    );
    let remaining_note = verified["result"]["content"][1]["text"].as_str().unwrap();
    assert!(!remaining_note.contains("codex_hooks_changed"));
    assert!(remaining_note.contains("- claude (refresh_failed):"));
    let saved = load_state(&config).unwrap();
    assert_eq!(saved.manual_attention.len(), 1);
    assert_eq!(saved.manual_attention[0].agent, "claude");
}

#[test]
fn refresh_failed_surfaces_even_when_setup_status_reply_is_error() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    write_state(
        &config,
        &State {
            manual_attention: vec![ManualAttention {
                agent: "claude".into(),
                kind: "refresh_failed".into(),
                summary: "could not run claude".into(),
                action: "Run `agentscm client setup --agent claude` in a terminal, then restart Claude Code.".into(),
                recorded_at: Some(2_000),
            }],
            ..State::default()
        },
    );

    let mut error_reply = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "result": {
            "isError": true,
            "content": [{"type": "text", "text": "Hub is unreachable"}]
        }
    });
    append_setup_attention_to_reply(&mut error_reply, &setup_call("claude"), &config);
    assert_eq!(
        error_reply["result"]["content"][0]["text"].as_str(),
        Some("Hub is unreachable")
    );
    let note = error_reply["result"]["content"][1]["text"]
        .as_str()
        .unwrap();
    assert!(note.contains("- claude (refresh_failed): could not run claude"));
}
