use serde_json::json;

use super::advice::{agent_name, session_kind};
use super::agent_messages::{initialized_client_name, note_initialize, note_initialize_session};
use super::session::{SessionCall, check, mcp_via};
use super::store::unix_now;

fn call(via: &str) -> SessionCall {
    SessionCall {
        session: Some("sess-1".into()),
        via: via.into(),
        task: Some("work".into()),
        paths: vec!["src/lib.rs".into()],
        deny: false,
        report: true,
    }
}

#[test]
fn mcp_via_normalizes_known_and_custom_client_info_names() {
    assert_eq!(mcp_via(None), "mcp");
    assert_eq!(mcp_via(Some("")), "mcp");
    assert_eq!(mcp_via(Some("   ")), "mcp");
    assert_eq!(mcp_via(Some("bad\nname")), "mcp");
    assert_eq!(mcp_via(Some("antigravity")), "mcp:antigravity");
    assert_eq!(mcp_via(Some("Google Antigravity")), "mcp:antigravity");
    assert_eq!(mcp_via(Some("antigravity-cloud")), "mcp:antigravity");
    assert_eq!(mcp_via(Some("agy")), "mcp:antigravity");
    assert_eq!(mcp_via(Some("jetski")), "mcp:antigravity");
    assert_eq!(mcp_via(Some("Claude Code")), "mcp:claude");
    assert_eq!(mcp_via(Some("gemini-cli")), "mcp:gemini");
    assert_eq!(mcp_via(Some("github-copilot")), "mcp:copilot");
    assert_eq!(mcp_via(Some("Windsurf")), "mcp:windsurf");
    assert_eq!(mcp_via(Some("OpenCode")), "mcp:opencode");
    // Whole-word matching: "Android Studio" must not match Factory Droid.
    assert_eq!(mcp_via(Some("Android Studio")), "mcp:android-studio");
    let long = "a".repeat(60);
    assert_eq!(mcp_via(Some(&long)), format!("mcp:{}", "a".repeat(32)));
}

#[test]
fn session_check_accepts_mcp_with_agent_kind_and_rejects_malformed() {
    assert!(check(&call("mcp")).is_ok());
    assert!(check(&call("mcp:antigravity")).is_ok());
    assert!(check(&call("hook:claude")).is_ok());
    assert!(check(&call("mcp:")).is_err());
    assert!(check(&call("mcp:Antigravity")).is_err());
    assert!(check(&call("mcp:bad name")).is_err());
    assert!(check(&call(&format!("mcp:{}", "a".repeat(33)))).is_err());
}

#[test]
fn session_kind_prefers_hook_adapter_and_falls_back_to_mcp_client_info() {
    assert_eq!(session_kind(&["mcp".into()]), None);
    assert_eq!(
        session_kind(&["mcp:antigravity".into()]),
        Some("Antigravity".into())
    );
    assert_eq!(
        session_kind(&["mcp:windsurf".into()]),
        Some("Windsurf".into())
    );
    assert_eq!(
        session_kind(&["hook:claude".into(), "mcp:antigravity".into()]),
        Some("Claude Code".into())
    );
    assert_eq!(agent_name("Antigravity"), "Antigravity");
    assert_eq!(agent_name("Qwen"), "Qwen Code");
    assert_eq!(agent_name("Junie"), "Junie CLI");
    assert_eq!(agent_name("windsurf"), "Windsurf");
    assert_eq!(agent_name("roocode"), "Roo Code");
    assert_eq!(agent_name("roo-code"), "Roo Code");
}

#[test]
fn initialized_client_name_resolves_session_and_token_fallbacks() {
    let now = unix_now();
    note_initialize_session(
        "owner_1",
        "mcp_sess_antigravity",
        Some(&json!({"clientInfo": {"name": "antigravity", "version": "1.0"}})),
    );
    assert_eq!(
        initialized_client_name(
            "owner_1",
            "tok_unrelated",
            None,
            Some("mcp_sess_antigravity"),
            now
        ),
        Some("antigravity".into())
    );
    assert_eq!(
        initialized_client_name(
            "owner_1",
            "tok_unrelated",
            None,
            Some("mcp_sess_antigravity"),
            now + 24 * 60 * 60 + 1
        ),
        None
    );

    note_initialize(
        "tok_mcp_fallback",
        Some("inst_b"),
        Some(&json!({"clientInfo": {"name": "windsurf"}})),
    );
    assert_eq!(
        initialized_client_name("owner_1", "tok_mcp_fallback", Some("inst_b"), None, now),
        Some("windsurf".into())
    );
}

#[test]
fn initialized_client_name_isolates_owners_and_skips_empty() {
    let now = unix_now();
    note_initialize_session(
        "owner_a",
        "shared_mcp_sess",
        Some(&json!({"clientInfo": {"name": "antigravity"}})),
    );
    note_initialize_session(
        "owner_b",
        "shared_mcp_sess",
        Some(&json!({"clientInfo": {"name": "windsurf"}})),
    );
    assert_eq!(
        initialized_client_name("owner_a", "tok_a", None, Some("shared_mcp_sess"), now),
        Some("antigravity".into())
    );
    assert_eq!(
        initialized_client_name("owner_b", "tok_b", None, Some("shared_mcp_sess"), now),
        Some("windsurf".into())
    );
    assert_eq!(
        initialized_client_name("owner_c", "tok_c", None, Some("shared_mcp_sess"), now),
        None
    );

    // Empty or missing clientInfo.name must not insert or overwrite an existing entry.
    note_initialize_session(
        "owner_a",
        "shared_mcp_sess",
        Some(&json!({"clientInfo": {"name": "   "}})),
    );
    note_initialize_session("owner_a", "shared_mcp_sess", Some(&json!({})));
    assert_eq!(
        initialized_client_name("owner_a", "tok_a", None, Some("shared_mcp_sess"), now),
        Some("antigravity".into())
    );
    note_initialize_session(
        "owner_empty",
        "empty_mcp_sess",
        Some(&json!({"clientInfo": {"name": ""}})),
    );
    assert_eq!(
        initialized_client_name("owner_empty", "tok_e", None, Some("empty_mcp_sess"), now),
        None
    );
}
