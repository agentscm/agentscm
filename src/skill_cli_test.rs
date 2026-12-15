use super::*;

#[test]
fn paused_or_stopped_work_state_matches_exact_branch_and_respects_active_work() {
    let paused = [json!({
        "items": [
            {"id": "wrk_1", "branch": "feat/x", "state": "paused", "updated_at": 100, "created_at": 90}
        ]
    })];
    assert_eq!(
        paused_or_stopped_work_state(&paused, "feat/x"),
        Some("paused")
    );
    assert_eq!(paused_or_stopped_work_state(&paused, "feat/x-2"), None);

    for state in ["paused", "finished", "handover"] {
        let pages = [json!({
            "items": [{"id": "wrk_1", "branch": "feat/x", "state": state, "updated_at": 10, "created_at": 10}]
        })];
        assert_eq!(paused_or_stopped_work_state(&pages, "feat/x"), Some(state));
    }

    for state in ["active", "blocked"] {
        let pages = [json!({
            "items": [{"id": "wrk_1", "branch": "feat/x", "state": state, "updated_at": 10, "created_at": 10}]
        })];
        assert_eq!(paused_or_stopped_work_state(&pages, "feat/x"), None);
    }

    // Sibling branch paused does not release this branch.
    let sibling = [json!({
        "items": [{"id": "wrk_1", "branch": "feat/x-other", "state": "paused", "updated_at": 10, "created_at": 10}]
    })];
    assert_eq!(paused_or_stopped_work_state(&sibling, "feat/x"), None);

    // An active Work on a later page overrides an older paused/finished Work.
    let multi_page = [
        json!({
            "items": [{"id": "wrk_1", "branch": "feat/x", "state": "paused", "updated_at": 200, "created_at": 100}]
        }),
        json!({
            "items": [{"id": "wrk_2", "branch": "feat/x", "state": "active", "updated_at": 150, "created_at": 150}]
        }),
    ];
    assert_eq!(paused_or_stopped_work_state(&multi_page, "feat/x"), None);

    // Latest updated_at wins among non-active items.
    let resumed_blocked = [json!({
        "items": [
            {"id": "wrk_1", "branch": "feat/x", "state": "paused", "updated_at": 100, "created_at": 90},
            {"id": "wrk_2", "branch": "feat/x", "state": "blocked", "updated_at": 200, "created_at": 150}
        ]
    })];
    assert_eq!(
        paused_or_stopped_work_state(&resumed_blocked, "feat/x"),
        None
    );

    assert_eq!(paused_or_stopped_work_state(&[json!({})], "feat/x"), None);
    assert_eq!(
        paused_or_stopped_work_state(&[json!({"items": []})], "feat/x"),
        None
    );
}

#[test]
fn with_release_hint_bounds_length_while_keeping_hint() {
    let short = with_release_hint("Fix findings.");
    assert!(short.starts_with("Fix findings."));
    assert!(short.contains("agentscm skill stop --release"));
    assert!(short.contains("pause"));

    let huge = "x".repeat(MAX_REASON * 2);
    let bounded = with_release_hint(&huge);
    assert!(bounded.chars().count() <= MAX_REASON);
    assert!(bounded.ends_with(RELEASE_HINT));
}

#[test]
fn head_markers_match_exact_head_handle_multibyte_reasons_and_reject_corrupt_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("marker.json");
    let head = "a".repeat(40);
    let other = "b".repeat(40);

    assert!(!marker_matches_head(&path, &head));
    let unicode_reason = "é".repeat(3000);
    write_head_marker(&path, &head, Some(&unicode_reason)).unwrap();
    assert!(
        std::fs::metadata(&path).unwrap().len() <= MAX_MARKER_BYTES,
        "serialized marker must fit within MAX_MARKER_BYTES"
    );
    assert!(marker_matches_head(&path, &head));

    // Heavily JSON-escaped input (quotes and control chars) must also stay within MAX_MARKER_BYTES.
    let escaped_reason = format!("{}{}", "\"".repeat(3000), "\u{0001}".repeat(3000));
    write_head_marker(&path, &head, Some(&escaped_reason)).unwrap();
    assert!(
        std::fs::metadata(&path).unwrap().len() <= MAX_MARKER_BYTES,
        "escaped marker must fit within MAX_MARKER_BYTES"
    );
    assert!(marker_matches_head(&path, &head));
    assert!(!marker_matches_head(&path, &other));

    // Wrong version or malformed JSON never matches.
    std::fs::write(
        &path,
        br#"{"version":2,"head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
    )
    .unwrap();
    assert!(!marker_matches_head(&path, &head));
    std::fs::write(&path, b"not json").unwrap();
    assert!(!marker_matches_head(&path, &head));
    std::fs::write(&path, " ".repeat((MAX_MARKER_BYTES + 10) as usize)).unwrap();
    assert!(!marker_matches_head(&path, &head));
}

#[test]
fn cap_marker_requires_nonempty_session_and_separates_agents() {
    let dir = tempfile::tempdir().unwrap();
    assert!(cap_marker(dir.path(), StopAgent::Claude, "feat/x", "").is_none());
    let claude = cap_marker(dir.path(), StopAgent::Claude, "feat/x", "s1").unwrap();
    let codex = cap_marker(dir.path(), StopAgent::Codex, "feat/x", "s1").unwrap();
    assert_ne!(claude, codex);
}
