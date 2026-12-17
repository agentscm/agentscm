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
    let cursor = cap_marker(dir.path(), StopAgent::Cursor, "feat/x", "s1").unwrap();
    assert_ne!(claude, codex);
    assert_ne!(claude, cursor);
    assert_ne!(codex, cursor);
}

fn run_git_test(dir: &Path, args: &[&str]) {
    let out = Process::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_stale_base_repo(
    base_src: &str,
    feature_src: &str,
    main_src: &str,
    enable_gate: bool,
) -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let bare = root.path().join("origin.git");
    let work = root.path().join("work");
    let other = root.path().join("other");
    std::fs::create_dir_all(&bare).unwrap();
    run_git_test(&bare, &["init", "--bare", "-b", "main"]);
    run_git_test(
        root.path(),
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );
    std::fs::write(work.join("shared.rs"), base_src).unwrap();
    run_git_test(&work, &["add", "shared.rs"]);
    run_git_test(&work, &["commit", "-m", "initial"]);
    run_git_test(&work, &["push", "-u", "origin", "main"]);

    run_git_test(&work, &["checkout", "-b", "feat/work"]);
    std::fs::write(work.join("shared.rs"), feature_src).unwrap();
    run_git_test(&work, &["commit", "-am", "feature change"]);

    run_git_test(
        root.path(),
        &["clone", bare.to_str().unwrap(), other.to_str().unwrap()],
    );
    std::fs::write(other.join("shared.rs"), main_src).unwrap();
    run_git_test(&other, &["commit", "-am", "main advance"]);
    run_git_test(&other, &["push", "origin", "main"]);

    if !enable_gate {
        std::fs::create_dir_all(work.join(".agentscm")).unwrap();
        std::fs::write(work.join(".agentscm/no-stale-base-gate"), b"disabled\n").unwrap();
    }
    (root, work)
}

fn stop_payload(cwd: &Path, session_id: &str, stop_hook_active: bool) -> Vec<u8> {
    json!({
        "hook_event_name": "Stop",
        "session_id": session_id,
        "cwd": cwd,
        "stop_hook_active": stop_hook_active,
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn stop_auto_merges_additive_rust_conflict_when_stale_base_gate_enabled() {
    let base = "use std::fmt;\n\nfn base() -> i32 {\n    0\n}\n";
    let feature = "use std::collections::BTreeSet;\nuse std::fmt;\n\nfn base() -> i32 {\n    0\n}\n\nfn from_feature() -> i32 {\n    1\n}\n";
    let main_src = "use std::fmt;\nuse std::path::PathBuf;\n\nfn base() -> i32 {\n    0\n}\n\nfn from_main() -> i32 {\n    2\n}\n";

    // With .agentscm/no-stale-base-gate opt-out, stop returns {} without touching the branch or ledger.
    let (_r_off, work_off) = setup_stale_base_repo(base, feature, main_src, false);
    let data_off = tempfile::tempdir().unwrap();
    let cfg_off = tempfile::tempdir().unwrap();
    let payload_off = stop_payload(&work_off, "sess-off", false);
    let out_off = stop_in(
        data_off.path(),
        Some(cfg_off.path()),
        StopAgent::Claude,
        &payload_off[..],
    )
    .await;
    assert_eq!(out_off, json!({}));
    assert!(
        !std::fs::read_to_string(work_off.join("shared.rs"))
            .unwrap()
            .contains("from_main")
    );
    assert_eq!(
        agentscm_client::savings_ledger::summarize_session(cfg_off.path(), "sess-off")
            .ast_auto_merges,
        0
    );

    // By default (no opt-out marker), stop auto-merges cleanly at 0 LLM tokens
    // and records an AstAutoMerge savings event.
    let (_r_on, work_on) = setup_stale_base_repo(base, feature, main_src, true);
    let data_on = tempfile::tempdir().unwrap();
    let cfg_on = tempfile::tempdir().unwrap();
    let payload_on = stop_payload(&work_on, "sess-ast", false);
    let out_on = stop_in(
        data_on.path(),
        Some(cfg_on.path()),
        StopAgent::Claude,
        &payload_on[..],
    )
    .await;
    assert_eq!(out_on, json!({}));

    let merged = std::fs::read_to_string(work_on.join("shared.rs")).unwrap();
    assert!(merged.contains("use std::collections::BTreeSet;"));
    assert!(merged.contains("use std::path::PathBuf;"));
    assert!(merged.contains("fn from_feature() -> i32"));
    assert!(merged.contains("fn from_main() -> i32"));
    assert!(!merged.contains("<<<<<<<"));

    let summary = agentscm_client::savings_ledger::summarize_session(cfg_on.path(), "sess-ast");
    assert_eq!(summary.ast_auto_merges, 1);
    assert_eq!(summary.est_tokens_saved, 12_000);
}

#[tokio::test]
async fn stop_blocks_same_symbol_conflict_and_releases_after_max_refusals() {
    let base = "fn value() -> i32 { 1 }\n";
    let feature = "fn value() -> i32 { 2 }\n";
    let main_src = "fn value() -> i32 { 3 }\n";
    let (_root, work) = setup_stale_base_repo(base, feature, main_src, true);
    let data_dir = tempfile::tempdir().unwrap();

    // First refusal: blocks with imperative line naming shared.rs and merge command.
    let p1 = stop_payload(&work, "sess-block", false);
    let out1 = stop(data_dir.path(), StopAgent::Claude, &p1[..]).await;
    assert_eq!(out1["decision"], json!("block"));
    let reason1 = out1["reason"].as_str().unwrap_or("");
    assert!(reason1.contains("shared.rs"), "reason1={reason1}");
    assert!(
        reason1.contains("git fetch origin main && git merge origin/main"),
        "reason1={reason1}"
    );
    assert!(!work.join(".git/MERGE_HEAD").exists());

    // Second refusal on the same HEAD: still blocks (MAX_STALE_BASE_REFUSALS = 2).
    let p2 = stop_payload(&work, "sess-block", true);
    let out2 = stop(data_dir.path(), StopAgent::Claude, &p2[..]).await;
    assert_eq!(out2["decision"], json!("block"));

    // Third attempt on the exact same HEAD: cap reached -> releases cleanly ({}).
    let p3 = stop_payload(&work, "sess-block", true);
    let out3 = stop(data_dir.path(), StopAgent::Claude, &p3[..]).await;
    assert_eq!(out3, json!({}));

    // Advancing HEAD resets the per-HEAD refusal cap so a new commit is checked fresh.
    std::fs::write(work.join("shared.rs"), "fn value() -> i32 { 4 }\n").unwrap();
    run_git_test(&work, &["commit", "-am", "another feature edit"]);
    let p4 = stop_payload(&work, "sess-block", false);
    let out4 = stop(data_dir.path(), StopAgent::Claude, &p4[..]).await;
    assert_eq!(out4["decision"], json!("block"));
}

fn cursor_stop_payload(root: &Path, conversation_id: &str, loop_count: u64) -> Vec<u8> {
    json!({
        "hook_event_name": "stop",
        "conversation_id": conversation_id,
        "workspace_roots": [root],
        "loop_count": loop_count,
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn cursor_stop_emits_followup_message_on_conflict_and_empty_json_after_ast_merge() {
    // Same-symbol conflict -> Cursor receives {"followup_message": ...} with no Claude fields.
    let (_r_c, work_c) = setup_stale_base_repo(
        "fn value() -> i32 { 1 }\n",
        "fn value() -> i32 { 2 }\n",
        "fn value() -> i32 { 3 }\n",
        true,
    );
    let data_c = tempfile::tempdir().unwrap();
    let p_conflict = cursor_stop_payload(&work_c, "conv-1", 0);
    let out_conflict = stop(data_c.path(), StopAgent::Cursor, &p_conflict[..]).await;
    assert!(out_conflict.get("decision").is_none());
    assert!(out_conflict.get("continue").is_none());
    let msg = out_conflict["followup_message"].as_str().unwrap_or("");
    assert!(msg.contains("shared.rs"), "followup_message={msg}");
    assert!(
        msg.contains("git fetch origin main && git merge origin/main"),
        "followup_message={msg}"
    );

    // Additive non-overlapping conflict -> 0-token AST auto-merge runs and returns {}.
    let (_r_m, work_m) = setup_stale_base_repo(
        "use std::fmt;\n\nfn base() -> i32 {\n    0\n}\n",
        "use std::collections::BTreeSet;\nuse std::fmt;\n\nfn base() -> i32 {\n    0\n}\n\nfn from_feature() -> i32 {\n    1\n}\n",
        "use std::fmt;\nuse std::path::PathBuf;\n\nfn base() -> i32 {\n    0\n}\n\nfn from_main() -> i32 {\n    2\n}\n",
        true,
    );
    let data_m = tempfile::tempdir().unwrap();
    let p_merge = cursor_stop_payload(&work_m, "conv-2", 0);
    let out_merge = stop(data_m.path(), StopAgent::Cursor, &p_merge[..]).await;
    assert_eq!(out_merge, json!({}));
    let merged = std::fs::read_to_string(work_m.join("shared.rs")).unwrap();
    assert!(merged.contains("fn from_feature() -> i32"));
    assert!(merged.contains("fn from_main() -> i32"));
}

#[tokio::test]
async fn cursor_stop_respects_eight_attempt_cap_and_persists_cap_marker() {
    let (_root, work) = setup_stale_base_repo(
        "fn value() -> i32 { 1 }\n",
        "fn value() -> i32 { 2 }\n",
        "fn value() -> i32 { 3 }\n",
        true,
    );
    let head = git(&work, &["rev-parse", "HEAD"]).unwrap();
    let data_dir = tempfile::tempdir().unwrap();
    let marker_dir = tempfile::tempdir().unwrap();
    TEST_MARKER_DIR
        .scope(marker_dir.path().to_path_buf(), async {
            for round in 0..agent_stop::MAX_STOP_ROUNDS {
                let payload = cursor_stop_payload(&work, "conv-cap", u64::from(round));
                let Prepared::Run(guard) = agent_stop::prepare(
                    data_dir.path(),
                    StopAgent::Cursor,
                    Some(&work),
                    "feat/work",
                    &payload[..],
                )
                .unwrap() else {
                    panic!("expected Run at round {round}");
                };
                let res = json!({"failures": [], "next_action": "fix"});
                let out = guard.finish(&res, "fix", MAX_REASON).unwrap();
                assert!(
                    out.get("followup_message").is_some(),
                    "round {round}: {out}"
                );
            }
            let at_cap =
                cursor_stop_payload(&work, "conv-cap", u64::from(agent_stop::MAX_STOP_ROUNDS));
            let out_cap = stop(data_dir.path(), StopAgent::Cursor, &at_cap[..]).await;
            assert_eq!(out_cap, json!({}));
            let marker = cap_marker(&work, StopAgent::Cursor, "feat/work", "conv-cap").unwrap();
            assert!(marker_matches_head(&marker, &head));

            // Next user turn (loop_count: 0) on the same HEAD stays released via cap_marker.
            let next_turn = cursor_stop_payload(&work, "conv-cap", 0);
            let out_next = stop(data_dir.path(), StopAgent::Cursor, &next_turn[..]).await;
            assert_eq!(out_next, json!({}));
        })
        .await;
}

#[test]
fn cursor_stop_input_decodes_lowercase_stop_and_claude_still_requires_bool() {
    let cursor = StopInput::read(
        &br#"{"hook_event_name":"stop","conversation_id":"c-1","workspace_roots":["/tmp/w1"],"loop_count":2}"#[..],
    )
    .unwrap();
    assert_eq!(cursor.session_id.as_deref(), Some("c-1"));
    assert_eq!(cursor.cwd.as_deref(), Some(Path::new("/tmp/w1")));
    assert!(cursor.stop_hook_active);

    let cursor_zero = StopInput::read(
        &br#"{"hook_event_name":"stop","conversation_id":"c-2","cwd":"/tmp/w2","workspace_roots":["/tmp/ignored"],"loop_count":0}"#[..],
    )
    .unwrap();
    assert_eq!(cursor_zero.cwd.as_deref(), Some(Path::new("/tmp/w2")));
    assert!(!cursor_zero.stop_hook_active);

    assert!(
        StopInput::read(&br#"{"hook_event_name":"stop","conversation_id":"c-3"}"#[..]).is_err()
    );
    assert!(
        StopInput::read(
            &br#"{"hook_event_name":"stop","conversation_id":"c-3","loop_count":"1"}"#[..]
        )
        .is_err()
    );
    assert!(
        StopInput::read(&br#"{"hook_event_name":"Stop","conversation_id":"c-1"}"#[..]).is_err()
    );
}
