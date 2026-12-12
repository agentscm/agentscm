use serde_json::json;
use tempfile::TempDir;

use super::advice;
use super::compact::Detail;
use super::mcp::{
    NARRATIVE_GUIDANCE, WorkCheckpointArgs, compact_checkpoint_text, resolve_checkpoint, try_args,
};
use super::store::{self, ForgeIdentity, Store, mint_agent_token, unix_now};
use super::work::{WorkStart, WorkState};

const REPO: &str = "acme/widgets";

fn test_store() -> (TempDir, std::sync::Arc<dyn Store>, String) {
    let dir = TempDir::new().unwrap();
    let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
    let store = store::open(&url).unwrap();
    let owner = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 42,
            },
            "alice",
        )
        .unwrap();
    let (token_id, _secret) = mint_agent_token(&*store, &owner.id, "agent-1", REPO, 3600).unwrap();
    (dir, store, token_id)
}

fn work_start(request_key: &str, title: &str, session: &str, scope: &[&str]) -> WorkStart {
    serde_json::from_value(json!({
        "request_key": request_key,
        "title": title,
        "session": session,
        "role": "lead",
        "scope": scope
    }))
    .unwrap()
}

#[test]
fn one_step_checkpoint_resolves_defaults_and_preserves_explicit_fences() {
    let (_dir, store, token) = test_store();
    let now = unix_now();
    let started = store
        .work_start(
            &token,
            &work_start(
                "compact-cp-1",
                "Compact checkpoint test",
                "sess-1",
                &["src/lib.rs"],
            ),
            now,
        )
        .unwrap();
    let initial_seq = started.item.updated_seq;
    let work_id = started.item.id.clone();

    // 1-step checkpoint omitting work_id, operation_id, generation, and expected_updated_seq.
    let raw = json!({
        "session": "sess-1",
        "kind": "progress",
        "summary": "Implemented 1-step checkpoint defaults"
    });
    let args: WorkCheckpointArgs = try_args(Some(&raw)).unwrap();
    let (cp, detail) = resolve_checkpoint(&*store, &token, args, None, now).unwrap();
    assert_eq!(detail, Detail::Compact);
    assert_eq!(cp.work_id, work_id);
    assert!(
        cp.operation_id.starts_with("op_") && cp.operation_id.len() > 3,
        "unexpected operation_id: {}",
        cp.operation_id
    );
    assert_eq!(cp.generation, started.item.generation);
    assert_eq!(cp.expected_updated_seq, Some(initial_seq));

    let first = store
        .work_checkpoint_with_transport(&token, &cp, None, now)
        .unwrap();
    assert_eq!(first.item.id, work_id);
    assert!(first.item.updated_seq > initial_seq);
    assert!(!first.receipt.replayed);

    // Compact text is concise compared to full JSON serialization.
    let compact_text = compact_checkpoint_text(&first);
    let full_json = serde_json::to_string(&first).unwrap();
    assert!(compact_text.contains(&work_id), "{compact_text}");
    assert!(
        compact_text.len() * 3 < full_json.len(),
        "compact ({}) should be much smaller than full ({})",
        compact_text.len(),
        full_json.len()
    );

    // A second 1-step checkpoint auto-generates a distinct operation_id and uses updated_seq.
    let raw2 = json!({
        "session": "sess-1",
        "kind": "progress",
        "summary": "Second 1-step checkpoint"
    });
    let args2: WorkCheckpointArgs = try_args(Some(&raw2)).unwrap();
    let (cp2, _) = resolve_checkpoint(&*store, &token, args2, None, now).unwrap();
    assert_ne!(cp2.operation_id, cp.operation_id);
    assert_eq!(cp2.expected_updated_seq, Some(first.item.updated_seq));
    let second = store
        .work_checkpoint_with_transport(&token, &cp2, None, now)
        .unwrap();
    assert!(second.item.updated_seq > first.item.updated_seq);

    // Explicit wrong expected_updated_seq MUST still fail optimistic concurrency check.
    let stale_raw = json!({
        "work_id": work_id,
        "operation_id": "explicit-stale-op",
        "generation": started.item.generation,
        "expected_updated_seq": initial_seq,
        "session": "sess-1",
        "kind": "progress",
        "summary": "Should be rejected by stale fence"
    });
    let stale_args: WorkCheckpointArgs = try_args(Some(&stale_raw)).unwrap();
    let (stale_cp, _) = resolve_checkpoint(&*store, &token, stale_args, None, now).unwrap();
    assert_eq!(stale_cp.expected_updated_seq, Some(initial_seq));
    assert!(
        store
            .work_checkpoint_with_transport(&token, &stale_cp, None, now)
            .is_err(),
        "explicit stale expected_updated_seq must still fail"
    );

    // Explicit wrong generation MUST still fail.
    let bad_gen_raw = json!({
        "work_id": work_id,
        "operation_id": "explicit-bad-gen",
        "generation": 99,
        "expected_updated_seq": second.item.updated_seq,
        "session": "sess-1",
        "kind": "progress",
        "summary": "Should be rejected by generation fence"
    });
    let bad_gen_args: WorkCheckpointArgs = try_args(Some(&bad_gen_raw)).unwrap();
    let (bad_gen_cp, _) = resolve_checkpoint(&*store, &token, bad_gen_args, None, now).unwrap();
    assert!(
        store
            .work_checkpoint_with_transport(&token, &bad_gen_cp, None, now)
            .is_err(),
        "explicit wrong generation must still fail"
    );
}

#[test]
fn one_step_checkpoint_errors_clearly_when_no_active_work_exists() {
    let (_dir, store, token) = test_store();
    let now = unix_now();

    // No Work at all for session.
    let raw = json!({
        "session": "empty-sess",
        "kind": "progress",
        "summary": "No work started"
    });
    let args: WorkCheckpointArgs = try_args(Some(&raw)).unwrap();
    let err = resolve_checkpoint(&*store, &token, args, None, now)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no active Work"), "{err}");

    // Start then pause Work: omitting work_id should mention the paused work id.
    let started = store
        .work_start(
            &token,
            &work_start(
                "paused-only",
                "Paused task",
                "pause-sess",
                &["src/paused.rs"],
            ),
            now,
        )
        .unwrap();
    let pause_raw = json!({
        "session": "pause-sess",
        "kind": "pause",
        "summary": "Pausing for review"
    });
    let pause_args: WorkCheckpointArgs = try_args(Some(&pause_raw)).unwrap();
    let (pause_cp, _) = resolve_checkpoint(&*store, &token, pause_args, None, now).unwrap();
    let paused = store
        .work_checkpoint_with_transport(&token, &pause_cp, None, now)
        .unwrap();
    assert_eq!(paused.item.state, WorkState::Paused);

    let after_raw = json!({
        "session": "pause-sess",
        "kind": "progress",
        "summary": "After pause without work_id"
    });
    let after_args: WorkCheckpointArgs = try_args(Some(&after_raw)).unwrap();
    let err = resolve_checkpoint(&*store, &token, after_args, None, now)
        .unwrap_err()
        .to_string();
    assert!(err.contains(&started.item.id), "{err}");
}

#[test]
fn status_pulls_filtered_only_lists_overlapping_prs_unless_full_or_no_paths() {
    let prs = vec![
        json!({"number": 101, "title": "Fix billing", "author": {"login": "alice"}, "their_paths": ["src/billing/tax.rs"]}),
        json!({"number": 102, "title": "Update README", "author": {"login": "bob"}, "their_paths": ["README.md"]}),
        json!({"number": 103, "title": "Tweak CI", "author": {"login": "carol"}, "their_paths": [".github/workflows/ci.yml"]}),
    ];
    let held = vec!["src/billing/**".to_owned()];

    // Compact with active paths: only overlapping PR #101 is listed, other 2 summarized.
    let compact = advice::pulls_filtered(&prs, &held, false);
    assert!(compact.contains("PR #101"), "{compact}");
    assert!(!compact.contains("PR #102"), "{compact}");
    assert!(!compact.contains("PR #103"), "{compact}");
    assert!(
        compact.contains("2 other open pull requests do not overlap your paths"),
        "{compact}"
    );
    assert!(compact.contains("detail: full"), "{compact}");

    // Compact when NO PRs overlap: 1-line count only.
    let unrelated = vec!["src/other.rs".to_owned()];
    let none_overlap = advice::pulls_filtered(&prs, &unrelated, false);
    assert!(!none_overlap.contains("PR #101"), "{none_overlap}");
    assert!(
        none_overlap.contains("3 other open pull requests do not overlap your paths"),
        "{none_overlap}"
    );

    // detail: full lists all PRs regardless of active paths.
    let full = advice::pulls_filtered(&prs, &held, true);
    assert!(full.contains("PR #101"), "{full}");
    assert!(full.contains("PR #102"), "{full}");
    assert!(full.contains("PR #103"), "{full}");

    // No active paths: lists all PRs even in compact mode.
    let no_paths = advice::pulls_filtered(&prs, &[], false);
    assert!(no_paths.contains("PR #101"), "{no_paths}");
    assert!(no_paths.contains("PR #102"), "{no_paths}");
    assert!(no_paths.contains("PR #103"), "{no_paths}");
}

#[test]
fn narrative_guidance_is_compact_and_preserves_required_phrases() {
    assert!(
        NARRATIVE_GUIDANCE.len() < 300,
        "NARRATIVE_GUIDANCE grew to {} chars",
        NARRATIVE_GUIDANCE.len()
    );
    for phrase in [
        "Produce or reuse the return-to-work briefing now",
        "agentscm_briefing_pending",
        "agentscm_briefing_prepare",
        "agentscm_briefing_submit",
    ] {
        assert!(
            NARRATIVE_GUIDANCE.contains(phrase),
            "missing required phrase: {phrase}"
        );
    }
}
