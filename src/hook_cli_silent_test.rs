use serde_json::json;

use super::is_silent_clean_observation;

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
