use serde_json::json;

use super::{is_silent_clean_observation, silent_hook_mode_with_env};
use crate::client_mcp::mcp_hooks_enabled_with_env;

#[test]
fn silent_clean_observation_accepts_complete_changed_sets_within_limit() {
    assert!(is_silent_clean_observation(&json!({
        "outcome": "changed",
        "paths": ["src/shell.rs"],
        "truncated": false
    })));
    assert!(!is_silent_clean_observation(&json!({
        "outcome": "changed",
        "paths": ["src/shell.rs"],
        "truncated": true
    })));
    assert!(!is_silent_clean_observation(&json!({
        "outcome": "unknown",
        "reason": "background"
    })));
    assert!(!is_silent_clean_observation(&json!({
        "outcome": "changed",
        "paths": [],
        "truncated": false
    })));
    let too_many: Vec<String> = (0..=agentscm::hub::session::MAX_SESSION_PATHS)
        .map(|i| format!("src/f{i}.rs"))
        .collect();
    assert!(!is_silent_clean_observation(&json!({
        "outcome": "changed",
        "paths": too_many,
        "truncated": false
    })));
}

#[test]
fn silent_hook_mode_defaults_on_for_all_unix_harnesses_and_respects_opt_out() {
    for agent in [
        "claude",
        "CLAUDE",
        "codex",
        "copilot",
        "droid",
        "antigravity",
        "gemini",
        "cursor",
        "qwen",
        "junie",
        "crush",
        "grok",
    ] {
        assert_eq!(
            silent_hook_mode_with_env(agent, None),
            cfg!(unix),
            "expected {agent} to default to cfg!(unix) silent mode when AGENTSCM_HOOK_MODE is unset"
        );
        assert_eq!(silent_hook_mode_with_env(agent, Some("")), cfg!(unix));
        assert_eq!(silent_hook_mode_with_env(agent, Some("   ")), cfg!(unix));

        for opt_out in [
            "verbose", "VERBOSE", "full", "legacy", "0", "false", "FALSE", "off", " off ",
        ] {
            assert!(
                !silent_hook_mode_with_env(agent, Some(opt_out)),
                "expected AGENTSCM_HOOK_MODE={opt_out:?} to disable silent mode for {agent}"
            );
        }

        for opt_in in ["silent", "SILENT", "1", "true", "TRUE", "on", " on "] {
            assert!(
                silent_hook_mode_with_env(agent, Some(opt_in)),
                "expected AGENTSCM_HOOK_MODE={opt_in:?} to enable silent mode for {agent}"
            );
        }
    }
}

#[test]
fn antigravity_unreadable_payload_emits_allow_decision() {
    let reply = super::unreadable_payload_output("antigravity");
    assert_eq!(reply["decision"], "allow");
    let claude = super::unreadable_payload_output("claude");
    assert!(claude.get("decision").is_none());
}

#[test]
fn mcp_hooks_env_defaults_off_and_respects_explicit_opt_in_and_opt_out() {
    assert!(!mcp_hooks_enabled_with_env(None));
    assert!(!mcp_hooks_enabled_with_env(Some("")));
    assert!(!mcp_hooks_enabled_with_env(Some("0")));
    assert!(!mcp_hooks_enabled_with_env(Some("false")));
    assert!(!mcp_hooks_enabled_with_env(Some("FALSE")));
    assert!(!mcp_hooks_enabled_with_env(Some("off")));
    assert!(mcp_hooks_enabled_with_env(Some("1")));
    assert!(mcp_hooks_enabled_with_env(Some("true")));
    assert!(mcp_hooks_enabled_with_env(Some("TRUE")));
    assert!(mcp_hooks_enabled_with_env(Some("on")));
}

#[cfg(unix)]
#[test]
fn session_start_attention_note_surfaces_manual_attention_for_all_agents() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path();
    let state_path = crate::client_update::state_path(config);
    std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let state = crate::client_update::State {
        manual_attention: vec![
            crate::client_update::ManualAttention {
                agent: "codex".into(),
                kind: "codex_hooks_changed".into(),
                summary: "Codex plugin hooks changed during automatic refresh.".into(),
                action: "In Codex, run `/hooks` once to review and trust the updated AgentSCM hooks, then restart Codex sessions.".into(),
                recorded_at: Some(100),
            },
            crate::client_update::ManualAttention {
                agent: "cursor".into(),
                kind: "refresh_failed".into(),
                summary: "permission denied".into(),
                action: "Run `agentscm client setup --agent cursor` in a terminal, then restart Cursor.".into(),
                recorded_at: Some(101),
            },
        ],
        ..Default::default()
    };
    crate::hub_cli::write_private(&state_path, &serde_json::to_string(&state).unwrap()).unwrap();

    let codex_note = super::session_start_attention_note("codex", config, Some(config))
        .expect("codex_hooks_changed must surface at SessionStart for codex");
    assert!(codex_note.contains("/hooks"), "{codex_note}");
    assert!(
        codex_note.contains("Codex plugin hooks changed"),
        "{codex_note}"
    );

    let cursor_note = super::session_start_attention_note("cursor", config, Some(config))
        .expect("refresh_failed must surface at SessionStart for non-claude agents");
    assert!(cursor_note.contains("permission denied"), "{cursor_note}");
    assert!(
        cursor_note.contains("agentscm client setup --agent cursor"),
        "{cursor_note}"
    );

    assert!(
        super::session_start_attention_note("gemini", config, Some(config)).is_none(),
        "unrelated agents must not receive another agent's manual_attention"
    );
}

#[test]
fn failure_mute_window_is_short_and_expires_after_ttl() {
    use std::time::Duration;

    assert!(
        super::FAILURE_MUTE_WINDOW <= Duration::from_secs(10 * 60),
        "failure mute window must not stay muted for 48h"
    );
    let dir = tempfile::tempdir().unwrap();
    assert!(super::first_note_within(
        dir.path(),
        "claude",
        "sess-1",
        Duration::from_secs(60)
    ));
    assert!(!super::first_note_within(
        dir.path(),
        "claude",
        "sess-1",
        Duration::from_secs(60)
    ));
    // Once the TTL elapses (Duration::ZERO), the note re-emits instead of staying muted forever.
    assert!(super::first_note_within(
        dir.path(),
        "claude",
        "sess-1",
        Duration::ZERO
    ));
}

#[test]
fn fail_open_emits_human_visible_system_message_for_supported_harnesses() {
    for agent in ["claude", "codex", "copilot", "gemini"] {
        let start = json!({"hook_event_name": "SessionStart", "session_id": "s1"});
        let reply = super::fail_open(agent, &start, Some("hub unreachable"));
        assert!(
            reply["systemMessage"]
                .as_str()
                .is_some_and(|msg| msg.contains("hub unreachable")),
            "{agent} must emit human-visible systemMessage on fail-open: {reply}"
        );
    }
}

#[test]
fn not_connected_cache_is_short_and_invalidates_immediately() {
    use std::time::Duration;

    assert!(
        crate::client_cli::computer::NOT_CONNECTED_FOR <= Duration::from_secs(5 * 60),
        "NOT_CONNECTED_FOR must be <= 5 minutes"
    );
    let dir = tempfile::tempdir().unwrap();
    let key = crate::client_cli::computer::not_connected_key(
        "https://hub.example",
        "dev-1",
        "github.com",
        "acme/widgets",
    );
    super::mark(dir.path(), &key);
    assert!(super::marked_within(
        dir.path(),
        &key,
        crate::client_cli::computer::NOT_CONNECTED_FOR
    ));
    crate::client_cli::computer::clear_not_connected_marker_in(
        dir.path(),
        "https://hub.example",
        "dev-1",
        "github.com",
        "acme/widgets",
    );
    assert!(!super::marked_within(
        dir.path(),
        &key,
        crate::client_cli::computer::NOT_CONNECTED_FOR
    ));
}

#[test]
fn cursor_and_copilot_read_only_tool_events_use_activity_throttle() {
    for tool in ["Read", "Grep", "Glob", "Shell"] {
        assert_eq!(
            super::activity_key(
                "cursor",
                &json!({"hook_event_name": "preToolUse", "conversation_id": "c1", "tool_name": tool})
            )
            .as_deref(),
            Some("activity\0cursor\0c1"),
            "Cursor read-only preToolUse({tool}) must be throttled"
        );
        assert_eq!(
            super::activity_key(
                "cursor",
                &json!({"hook_event_name": "postToolUse", "conversation_id": "c1", "tool_name": tool})
            )
            .as_deref(),
            Some("activity\0cursor\0c1"),
            "Cursor read-only postToolUse({tool}) must be throttled"
        );
    }
    // Cursor edits still hit the Hub on both preToolUse (check/refuse) and postToolUse (notes).
    for event in ["preToolUse", "postToolUse"] {
        assert_eq!(
            super::activity_key(
                "cursor",
                &json!({
                    "hook_event_name": event,
                    "conversation_id": "c1",
                    "tool_name": "Edit",
                    "tool_input": {"file_path": "/r/a.rs"}
                })
            ),
            None,
            "Cursor edit {event} must never be throttled"
        );
    }
    // Copilot lowercase hook_event_name events match the same read-only vs edit boundary.
    assert_eq!(
        super::activity_key(
            "copilot",
            &json!({"hook_event_name": "preToolUse", "session_id": "p1", "tool_name": "Read"})
        )
        .as_deref(),
        Some("activity\0copilot\0p1")
    );
    assert_eq!(
        super::activity_key(
            "copilot",
            &json!({
                "hook_event_name": "preToolUse",
                "session_id": "p1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "/r/a.rs"}
            })
        ),
        None
    );
    assert_eq!(
        super::activity_key(
            "copilot",
            &json!({
                "hook_event_name": "postToolUse",
                "session_id": "p1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "/r/a.rs"}
            })
        )
        .as_deref(),
        Some("activity\0copilot\0p1")
    );
    // Hybrid Copilot payload (hook_event_name + camelCase toolName/toolArgs) must still detect edits.
    assert_eq!(
        super::activity_key(
            "copilot",
            &json!({
                "hook_event_name": "preToolUse",
                "sessionId": "p1",
                "toolName": "edit",
                "toolArgs": {"path": "/r/a.rs"}
            })
        ),
        None
    );
}
