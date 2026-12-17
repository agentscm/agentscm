use serde_json::json;
use tempfile::TempDir;

use super::evaluate_pre_compact_in;

#[test]
fn pre_compact_passive_advisory_uses_host_schema_without_claiming_measured_veto() {
    let config = TempDir::new().unwrap();
    let payload = json!({
        "hook_event_name": "PreCompact",
        "session_id": "sess-advisory-1",
        "cached_prefix_tokens": 100_000,
        "post_compaction_tokens": 40_000,
        "remaining_turns": 2,
    });

    // Claude gets systemMessage; passive advisory must NOT record CompactVeto.
    let claude = evaluate_pre_compact_in("claude", "PreCompact", &payload, Some(config.path()))
        .expect("compaction advisory must fire for claude");
    let msg = claude["systemMessage"]
        .as_str()
        .expect("systemMessage present for claude");
    assert!(msg.contains("defer mid-session compaction"), "msg={msg}");

    // Copilot uses additionalContext (not systemMessage).
    let copilot = evaluate_pre_compact_in("copilot", "PreCompact", &payload, Some(config.path()))
        .expect("compaction advisory must fire for copilot");
    let copilot_msg = copilot["additionalContext"]
        .as_str()
        .expect("additionalContext present for copilot");
    assert!(
        copilot_msg.contains("defer mid-session compaction"),
        "copilot_msg={copilot_msg}"
    );
    assert!(copilot.get("systemMessage").is_none());

    // Cursor preCompact does not support additional_context; fails open cleanly.
    let cursor = evaluate_pre_compact_in("cursor", "preCompact", &payload, Some(config.path()));
    assert!(
        cursor.is_none(),
        "cursor preCompact must fail open without emitting unsupported fields"
    );

    let summary = crate::savings_ledger::summarize_session(config.path(), "sess-advisory-1");
    assert_eq!(summary.compact_vetoes, 0);
    assert_eq!(summary.est_tokens_saved, 0);
}

#[test]
fn pre_compact_records_veto_only_when_host_confirms_compaction_blocked() {
    let config = TempDir::new().unwrap();
    let payload = json!({
        "hook_event_name": "PreCompact",
        "session_id": "sess-compact-blocked",
        "cached_prefix_tokens": 100_000,
        "post_compaction_tokens": 40_000,
        "remaining_turns": 2,
        "compaction_blocked": true,
    });

    let reply = evaluate_pre_compact_in("claude", "PreCompact", &payload, Some(config.path()))
        .expect("compaction advisory must fire");
    assert!(
        reply["systemMessage"]
            .as_str()
            .unwrap()
            .contains("defer mid-session compaction")
    );

    let summary = crate::savings_ledger::summarize_session(config.path(), "sess-compact-blocked");
    assert_eq!(summary.compact_vetoes, 1);
    assert_eq!(summary.est_tokens_saved, 8_000);
}

#[test]
fn pre_compact_fails_open_without_recording_when_below_threshold_or_missing_fields() {
    let config = TempDir::new().unwrap();

    // Long remaining horizon amortizes cold write -> no veto, nothing recorded.
    let amortizes = json!({
        "hook_event_name": "PreCompact",
        "session_id": "sess-allow",
        "cached_prefix_tokens": 100_000,
        "post_compaction_tokens": 20_000,
        "remaining_turns": 20,
    });
    assert!(
        evaluate_pre_compact_in("claude", "PreCompact", &amortizes, Some(config.path())).is_none()
    );

    // Payload without token fields -> fail open silently, nothing recorded.
    let bare = json!({
        "hook_event_name": "PreCompress",
        "session_id": "sess-bare",
    });
    assert!(evaluate_pre_compact_in("gemini", "PreCompress", &bare, Some(config.path())).is_none());

    // Non-compact event with token fields -> ignored.
    let other = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "sess-other",
        "cached_prefix_tokens": 100_000,
        "post_compaction_tokens": 40_000,
        "remaining_turns": 2,
    });
    assert!(evaluate_pre_compact_in("claude", "PreToolUse", &other, Some(config.path())).is_none());

    assert_eq!(
        crate::savings_ledger::summarize_windows(config.path(), u64::MAX / 2)
            .all_time
            .total_events(),
        0
    );
}
