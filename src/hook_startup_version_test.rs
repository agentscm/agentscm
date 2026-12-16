use std::time::Duration;

use serde_json::json;

use super::*;

#[test]
fn session_start_limit_stays_well_inside_host_five_second_timeout() {
    assert!(SESSION_START_LIMIT <= Duration::from_millis(3500));
}

#[test]
fn copilot_camel_case_and_eventless_session_start_carry_fail_open_note() {
    let camel = json!({"hook_event_name": "sessionStart", "sessionId": "s1"});
    let camel_reply = context_reply(
        "copilot",
        &camel,
        "AgentSCM: hub http://127.0.0.1:9 unreachable",
    );
    assert_eq!(
        camel_reply,
        json!({"additionalContext": "AgentSCM: hub http://127.0.0.1:9 unreachable"})
    );

    let eventless = json!({"source": "startup", "sessionId": "s2"});
    let eventless_reply = context_reply("copilot", &eventless, "AgentSCM: note");
    assert_eq!(
        eventless_reply,
        json!({"additionalContext": "AgentSCM: note"})
    );

    let combined = with_note(
        json!({"additionalContext": "Hub line"}),
        "copilot",
        &eventless,
        "Client warning",
    );
    assert_eq!(
        combined,
        json!({"additionalContext": "Client warning\n\nHub line"})
    );
}

#[test]
fn hub_unreachable_note_includes_hub_url_and_sanitizes_unparsed_urls() {
    let failure = HookFailure::hub_unreachable("https://hub.example.test:8443/v1?x=1", "timed out");
    let reply = fail_open(
        "claude",
        &json!({"hook_event_name": "SessionStart", "session_id": "s1"}),
        Some(&failure.text),
    );
    let context = reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        context.contains("hub https://hub.example.test:8443 unreachable (timed out)"),
        "expected Hub origin and cause in: {context}"
    );
    assert!(
        !context.contains("?x=1"),
        "query must be stripped: {context}"
    );

    assert!(hub_origin("not a url").is_none());
    let fallback = HookFailure::hub_unreachable("not a url /secret/path", "timed out");
    assert_eq!(fallback.text, "hub unreachable (timed out)");

    let err = agentscm::hub::HubError::Unavailable("forge request could not connect".into());
    assert_eq!(hub_send_cause(&err), "could not connect");
}

#[test]
fn hook_request_sends_cli_version_header() {
    let req = HookRequest {
        native: None,
        agent: "claude".into(),
        repo: Some("acme/widgets".into()),
        token: "synthetic-token".into(),
        root: None,
        checkout_id: None,
        client: None,
        auth_status: false,
        pickup: false,
        silent_mode: false,
        branch: None,
        report_completion: false,
        report: None,
        cli_version: Some("0.8.0".into()),
        body: b"{}".to_vec(),
    }
    .request(&reqwest::Client::new(), "https://hub.example.test")
    .unwrap()
    .build()
    .unwrap();
    assert_eq!(
        req.headers()[agentscm::hub::onboarding::CLI_VERSION_HEADER],
        "0.8.0"
    );
}

#[test]
fn outdated_client_warning_compares_semver_and_names_agentscm_update() {
    assert!(crate::hub_cli::outdated_client_warning(env!("CARGO_PKG_VERSION")).is_none());
    assert!(crate::hub_cli::outdated_client_warning("0.0.1").is_none());
    let warning = crate::hub_cli::outdated_client_warning("999.0.0").unwrap();
    assert!(warning.contains("older than Hub 999.0.0"), "{warning}");
    assert!(warning.contains("agentscm update"), "{warning}");
}

#[test]
fn user_prompt_submit_emits_context_for_claude_codex_copilot_and_skips_cursor() {
    let slice = "Live worktree discovery slice (suffix-only, <=400 tok):\n- src/a.rs:1 fn f()";
    for agent in ["claude", "codex", "copilot"] {
        let reply = context_reply(
            agent,
            &json!({"hook_event_name": "UserPromptSubmit"}),
            slice,
        );
        assert_eq!(
            reply,
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "UserPromptSubmit",
                    "additionalContext": slice
                }
            }),
            "{agent}"
        );
    }
    assert_eq!(
        context_reply(
            "copilot",
            &json!({"hook_event_name": "userPromptSubmitted"}),
            slice
        ),
        json!({"additionalContext": slice})
    );
    assert_eq!(
        context_reply(
            "cursor",
            &json!({"hook_event_name": "beforeSubmitPrompt"}),
            slice
        ),
        json!({})
    );
}
