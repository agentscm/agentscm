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
fn silent_hook_mode_defaults_on_for_supported_unix_hosts_and_respects_overrides() {
    for agent in [
        "claude",
        "CLAUDE",
        "codex",
        "CODEX",
        "copilot",
        "COPILOT",
        "droid",
        "DROID",
        "antigravity",
        "ANTIGRAVITY",
    ] {
        assert_eq!(
            silent_hook_mode_with_env(agent, None),
            cfg!(unix),
            "expected default silent mode on Unix for {agent}"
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

    for agent in ["gemini", "cursor", "custom-agent"] {
        assert!(
            !silent_hook_mode_with_env(agent, None),
            "other agent {agent} must stay opt-in when AGENTSCM_HOOK_MODE is unset"
        );
        assert!(
            silent_hook_mode_with_env(agent, Some("silent")),
            "other agent {agent} must honor explicit AGENTSCM_HOOK_MODE=silent"
        );
        assert!(
            !silent_hook_mode_with_env(agent, Some("verbose")),
            "other agent {agent} must honor explicit AGENTSCM_HOOK_MODE=verbose"
        );
    }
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
