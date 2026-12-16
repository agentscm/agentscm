use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use super::*;

#[test]
fn detects_two_cycle_once_and_rearms_after_success() {
    let mut det = LoopDetector::new();
    assert_eq!(det.record_failure("diff_a", "err_a", 100), None);
    assert_eq!(det.record_failure("diff_b", "err_b", 101), None);

    // Returning to A after B completes the 2-cycle (A -> B -> A).
    let trigger = det.record_failure("diff_a", "err_a", 102);
    assert_eq!(
        trigger,
        Some(LoopTrigger::TwoCycle {
            diff_tree_hash: "diff_a".into(),
            error_signature: "err_a".into(),
        })
    );

    // Continuing to oscillate A <-> B must not spam a second halt for the same cycle episode.
    assert_eq!(det.record_failure("diff_b", "err_b", 103), None);
    assert_eq!(det.record_failure("diff_a", "err_a", 104), None);
    // Reset on clean success re-arms the detector.
    det.record_success(105);
    assert!(det.history().is_empty());
    assert_eq!(det.record_failure("diff_a", "err_a", 106), None);
    assert_eq!(det.record_failure("diff_b", "err_b", 107), None);
    assert!(matches!(
        det.record_failure("diff_a", "err_a", 108),
        Some(LoopTrigger::TwoCycle { .. })
    ));
}

#[test]
fn detects_three_consecutive_identical_errors_one_time_only() {
    let mut det = LoopDetector::new();
    // Different diffs producing the exact same failing error signature.
    assert_eq!(det.record_failure("diff_1", "sig_e0308", 10), None);
    assert_eq!(det.record_failure("diff_2", "sig_e0308", 11), None);

    let trigger = det.record_failure("diff_3", "sig_e0308", 12);
    assert_eq!(
        trigger,
        Some(LoopTrigger::ConsecutiveIdenticalError {
            error_signature: "sig_e0308".into(),
            count: 3,
        })
    );

    // 4th and 5th consecutive identical failures are suppressed (one-time advisory halt).
    assert_eq!(det.record_failure("diff_4", "sig_e0308", 13), None);
    assert_eq!(det.record_failure("diff_5", "sig_e0308", 14), None);

    // A success resets and allows a future episode to fire again.
    det.record_success(15);
    assert_eq!(det.record_failure("diff_6", "sig_e0308", 16), None);
    assert_eq!(det.record_failure("diff_7", "sig_e0308", 17), None);
    assert!(matches!(
        det.record_failure("diff_8", "sig_e0308", 18),
        Some(LoopTrigger::ConsecutiveIdenticalError { count: 3, .. })
    ));
}

#[test]
fn normalizes_ansi_and_timing_jitter_in_error_signatures() {
    let run1 = "\x1b[31merror[E0308]\x1b[0m: mismatched types at 0x7ffee123 in 142ms\ntest foo::bar ... FAILED";
    let run2 = "error[E0308]: mismatched types at 0xdeadbeef in 891ms\ntest foo::bar ... FAILED";
    let sig1 = normalize_error_signature(run1).expect("signature");
    let sig2 = normalize_error_signature(run2).expect("signature");
    assert_eq!(sig1, sig2);
    assert_eq!(sig1.len(), 32);
}

#[test]
fn failure_manifest_is_deterministic_and_within_600_tokens_on_huge_diff() {
    // Simulate a >15k-token working diff (like the 11,939-token median in #1155).
    let mut huge_diff = String::new();
    for i in 0..80 {
        huge_diff.push_str(&format!(
            "diff --git a/src/mod_{i:02}.rs b/src/mod_{i:02}.rs\n\
             --- a/src/mod_{i:02}.rs\n\
             +++ b/src/mod_{i:02}.rs\n\
             @@ -10,5 +10,9 @@ pub fn handle_request_{i:02}(ctx: &Context)\n\
             +pub fn compute_delta_{i:02}(x: i64) -> i64 {{\n\
             +    // filler commentary repeated to push raw diff well past 15,000 tokens\n\
             +    let value = x * 42 + {i};\n\
             +    value\n\
             +}}\n"
        ));
    }
    let mut huge_err = String::new();
    for i in 0..100 {
        huge_err.push_str(&format!(
            "error[E0308]: mismatched types in src/mod_{i:02}.rs:14: expected `u64`, found `i64`\n"
        ));
    }

    let trigger = LoopTrigger::ConsecutiveIdenticalError {
        error_signature: "abcdef1234567890abcdef1234567890".into(),
        count: 3,
    };
    let auth_edges = vec![
        "route:/v1/orders -> role:writer".to_owned(),
        "route:/v1/admin -> role:admin".to_owned(),
    ];
    let input = FailureManifestInput {
        trigger: &trigger,
        worktree: Path::new("/tmp/worktree-demo"),
        branch: Some("feat/demo"),
        head_short: Some("0a582c33"),
        diff_tree_hash: "1234567890abcdef1234567890abcdef",
        unified_diff: &huge_diff,
        diff_evidence: DiffEvidence::Complete,
        failing_output: &huge_err,
        auth_edges: &auth_edges,
    };

    let manifest_a = build_failure_manifest(&input);
    let manifest_b = build_failure_manifest(&input);
    assert_eq!(
        manifest_a, manifest_b,
        "manifest must be byte-deterministic"
    );
    assert!(
        estimate_tokens(&manifest_a) <= MAX_MANIFEST_TOKENS,
        "manifest exceeded 600 tokens: {} tokens\n{manifest_a}",
        estimate_tokens(&manifest_a)
    );
    assert!(manifest_a.len() <= MAX_MANIFEST_CHARS);
    assert!(manifest_a.contains("worktree-demo"));
    assert!(manifest_a.contains("error[E0308]"));
    assert!(manifest_a.contains("Affected symbols:"));
    assert!(manifest_a.contains("Hunk pointers:"));
    assert!(manifest_a.contains("src/mod_00.rs:10,5->10,9"));
}

#[test]
fn warm_ttl_guard_enforces_five_minute_prompt_cache_window() {
    let guard = WarmTtlGuard::default();
    assert_eq!(guard.ttl, Duration::from_secs(300));
    assert_eq!(guard.safety_margin, Duration::from_secs(30));

    // Inside warm window: 60s elapsed, 20s estimated check -> 210s remaining budget.
    assert_eq!(
        guard.check(Duration::from_secs(60), Duration::from_secs(20)),
        WarmTtlDecision::Allow {
            remaining_budget: Duration::from_secs(210),
        }
    );

    // Right below boundary: 269s elapsed, 0s estimated -> 1s remaining.
    assert_eq!(
        guard.check(Duration::from_secs(269), Duration::ZERO),
        WarmTtlDecision::Allow {
            remaining_budget: Duration::from_secs(1),
        }
    );

    // At boundary (270s) or when estimated check pushes over 270s -> Defer.
    assert_eq!(
        guard.check(Duration::from_secs(270), Duration::ZERO),
        WarmTtlDecision::Defer {
            elapsed: Duration::from_secs(270),
            ttl: Duration::from_secs(300),
        }
    );
    assert_eq!(
        guard.check(Duration::from_secs(250), Duration::from_secs(25)),
        WarmTtlDecision::Defer {
            elapsed: Duration::from_secs(250),
            ttl: Duration::from_secs(300),
        }
    );

    // Unix helper handles normal elapsed time and clock skew safely.
    assert!(matches!(
        guard.check_unix(1_000, 1_100, Duration::from_secs(5)),
        WarmTtlDecision::Allow { .. }
    ));
    assert!(matches!(
        guard.check_unix(1_000, 1_280, Duration::ZERO),
        WarmTtlDecision::Defer { .. }
    ));
    assert!(matches!(
        guard.check_unix(2_000, 1_900, Duration::ZERO),
        WarmTtlDecision::Allow { .. }
    ));
}

fn init_temp_git_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-q"]);
    fs::write(
        dir.path().join("lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .expect("write");
    run(&["add", "lib.rs"]);
    run(&["commit", "-q", "-m", "init"]);
    dir
}

#[test]
fn hot_path_detection_and_worktree_hashing_meet_10ms_median_sla() {
    let repo = init_temp_git_repo();
    let mut det = LoopDetector::new();
    det.track_path("lib.rs", 1);

    let mut samples = Vec::with_capacity(50);
    for i in 0..50u64 {
        let err = format!("error[E0308]: mismatched types in lib.rs:2 (run {i})");
        let start = Instant::now();
        let sig = normalize_error_signature(&err).expect("sig");
        let hash = fast_worktree_state_hash(repo.path(), &["lib.rs".into()], DETECTOR_BUDGET);
        let _ = det.record_failure(hash, sig, i + 2);
        samples.push(start.elapsed());
    }
    samples.sort();
    // ponytail: gate on the median; the tail of 50 samples is one scheduling hiccup away on a
    // loaded test host (#1229). Measure a real p95 in a benchmark if it matters.
    let p50 = samples[samples.len() / 2];
    let p95 = samples[(samples.len() * 95) / 100];
    eprintln!("hot-path latency: p50={p50:?}, p95={p95:?}");
    assert!(
        p50 < Duration::from_millis(10),
        "hot-path median latency {p50:?} exceeded 10ms SLA"
    );

    fs::write(
        repo.path().join("lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
    )
    .expect("write");
    let (diff, ev) = read_git_diff_bounded(repo.path());
    assert_eq!(ev, DiffEvidence::Complete);
    assert!(diff.contains("lib.rs"));
}

#[test]
fn repeated_failures_without_intervening_edits_do_not_trigger() {
    let mut det = LoopDetector::new();
    for t in 1..=4 {
        assert_eq!(det.record_failure("same_diff", "same_err", t), None);
    }
    assert_eq!(det.history().len(), 1);

    // Alternating flaky errors A -> B -> A with unchanged diff and no edits must NOT trigger TwoCycle.
    let mut flaky = LoopDetector::new();
    assert_eq!(flaky.record_failure("same_diff", "err_a", 1), None);
    assert_eq!(flaky.record_failure("same_diff", "err_b", 2), None);
    assert_eq!(flaky.record_failure("same_diff", "err_a", 3), None);
}

#[test]
fn adversarial_high_entropy_manifest_and_ansi_split_secret_stay_safe_and_bounded() {
    let trigger = LoopTrigger::ConsecutiveIdenticalError {
        error_signature: "sig".into(),
        count: 3,
    };
    // Secret split by ANSI color code + high-entropy hex strings to stress BPE token bound.
    let ansi_secret = "ghp_\x1b[31m1234567890abcdefghijklmnopqrstuvwxyzABCD\x1b[0m";
    let mut noisy_err = format!("error: bearer {ansi_secret}\n");
    for i in 0..20 {
        noisy_err.push_str(&format!(
            "error[E0308]: hash_{i:02}_a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a\n"
        ));
    }
    let manifest = build_failure_manifest(&FailureManifestInput {
        trigger: &trigger,
        worktree: Path::new("/tmp/wt"),
        branch: Some("feat/ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD"),
        head_short: None,
        diff_tree_hash: "abcdef123456",
        unified_diff: "",
        diff_evidence: DiffEvidence::Truncated,
        failing_output: &noisy_err,
        auth_edges: &[],
    });
    assert!(
        !manifest.contains("ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD"),
        "ANSI-split or branch secret leaked: {manifest}"
    );
    assert!(manifest.contains("diff=truncated"));
    assert!(estimate_tokens(&manifest) <= MAX_MANIFEST_TOKENS);
    // Adversarial alternating letter/digit pairs (`a1a1...`) across 8 error lines must stay <= 600.
    let mut alt_err = String::new();
    for i in 0..8 {
        alt_err.push_str(&format!("error[E0308]: line_{i} {}\n", "a1".repeat(60)));
    }
    let alt_manifest = build_failure_manifest(&FailureManifestInput {
        trigger: &trigger,
        worktree: Path::new("/tmp/wt"),
        branch: Some("main"),
        head_short: None,
        diff_tree_hash: "abcdef123456",
        unified_diff: "",
        diff_evidence: DiffEvidence::Complete,
        failing_output: &alt_err,
        auth_edges: &[],
    });
    // Independent class-transition upper bound (every letter/digit/punct run <= 600).
    let mut transitions = 0usize;
    let mut prev_kind = 0u8;
    for ch in alt_manifest.chars() {
        let kind = if ch.is_whitespace() {
            0
        } else if ch.is_ascii_alphabetic() {
            1
        } else if ch.is_ascii_digit() {
            2
        } else {
            3
        };
        if kind != 0 && (kind == 3 || kind != prev_kind) {
            transitions += 1;
        }
        prev_kind = kind;
    }
    assert!(
        transitions <= MAX_MANIFEST_TOKENS,
        "adversarial manifest exceeded 600 class-transition tokens: {transitions}"
    );

    // Non-git directory returns DiffEvidence::Unavailable.
    let non_git = TempDir::new().expect("non-git");
    let (_, ev) = read_git_diff_bounded(non_git.path());
    assert_eq!(ev, DiffEvidence::Unavailable);
}

#[test]
fn observe_hook_end_to_end_fires_once_and_handles_empty_stderr() {
    let repo = init_temp_git_repo();
    let config = TempDir::new().expect("config");

    let edit_post = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-1",
        "tool_name": "Edit",
        "tool_input": { "file_path": "lib.rs" }
    });
    assert!(
        observe_hook(
            config.path(),
            "claude",
            "sess-1",
            repo.path(),
            &edit_post,
            &["lib.rs".into()]
        )
        .is_none()
    );

    // Empty stderr must fall back to populated stdout on failed PostToolUse.
    let post_fail = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-1",
        "tool_name": "Bash",
        "tool_input": { "command": "cargo test --locked" },
        "tool_response": {
            "exit_code": 1,
            "stderr": "   ",
            "stdout": "error[E0308]: mismatched types in lib.rs:2\ntest tests::adds ... FAILED"
        }
    });
    // Interleaved diagnostic command (`git status`) must NOT clear the failing test streak.
    let git_status_ok = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-1",
        "tool_name": "Bash",
        "tool_input": { "command": "git status -sb" },
        "tool_response": { "exit_code": 0, "stdout": "M lib.rs" }
    });
    for i in 1..=2 {
        fs::write(
            repo.path().join("lib.rs"),
            format!("pub fn add(a: i32, b: i32) -> i32 {{ a - b + {i} }}\n"),
        )
        .unwrap();
        assert!(
            observe_hook(
                config.path(),
                "claude",
                "sess-1",
                repo.path(),
                &post_fail,
                &[]
            )
            .is_none()
        );
        assert!(
            observe_hook(
                config.path(),
                "claude",
                "sess-1",
                repo.path(),
                &git_status_ok,
                &[]
            )
            .is_none()
        );
    }
    fs::write(
        repo.path().join("lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a - b + 3 }\n",
    )
    .unwrap();
    let manifest = observe_hook(
        config.path(),
        "claude",
        "sess-1",
        repo.path(),
        &post_fail,
        &[],
    )
    .expect("3rd consecutive failing edit must fire one-time advisory halt");
    assert!(estimate_tokens(&manifest) <= MAX_MANIFEST_TOKENS);
    assert!(manifest.contains("one-time advisory halt"));
    assert!(manifest.contains("error[E0308]"));

    // 4th failure suppressed (one-time halt).
    assert!(
        observe_hook(
            config.path(),
            "claude",
            "sess-1",
            repo.path(),
            &post_fail,
            &[]
        )
        .is_none()
    );

    // Matching clean shell command (`cargo test`) resets streak.
    let ok = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-1",
        "tool_name": "Bash",
        "tool_input": { "command": "cargo test --locked" },
        "tool_response": { "exit_code": 0, "stdout": "ok" }
    });
    assert!(observe_hook(config.path(), "claude", "sess-1", repo.path(), &ok, &[]).is_none());
}

/// The 10ms hot-path SLA. `observe_hook` writes to disk, so under a parallel test suite its time
/// is the host's, not the code's (#1229): run on demand with
/// `cargo nextest run --run-ignored only -E 'test(observe_hook_hot_path_meets_10ms_p95_sla)'`.
#[test]
#[ignore = "latency benchmark; run on an idle host"]
fn observe_hook_hot_path_meets_10ms_p95_sla() {
    let repo = init_temp_git_repo();
    let config = TempDir::new().expect("config");
    // Warm the config dir and repo as a running session has, so the samples time the hot path.
    let warm = json!({"hook_event_name": "PostToolUseFailure", "session_id": "warm", "tool_name": "Bash", "error": "error[E0308]: warm"});
    let _ = observe_hook(config.path(), "claude", "warm", repo.path(), &warm, &[]);

    // 50 hot-path calls must satisfy p95 < 10ms.
    let mut samples = Vec::with_capacity(50);
    for i in 0..50 {
        let p = json!({
            "hook_event_name": "PostToolUseFailure",
            "session_id": format!("lat-{i}"),
            "tool_name": "Bash",
            "error": format!("error[E0308]: failure {i}")
        });
        let start = Instant::now();
        let _ = observe_hook(
            config.path(),
            "claude",
            &format!("lat-{i}"),
            repo.path(),
            &p,
            &[],
        );
        samples.push(start.elapsed());
    }
    samples.sort();
    let p95 = samples[(samples.len() * 95) / 100];
    assert!(
        p95 < Duration::from_millis(10),
        "observe_hook hot-path p95 {p95:?} exceeded 10ms SLA"
    );
}

#[test]
fn redacts_secrets_and_labels_incomplete_diff_evidence() {
    let trigger = LoopTrigger::ConsecutiveIdenticalError {
        error_signature: "sig".into(),
        count: 3,
    };
    let secret = "ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD";
    let manifest = build_failure_manifest(&FailureManifestInput {
        trigger: &trigger,
        worktree: Path::new("/tmp/wt"),
        branch: Some("main"),
        head_short: None,
        diff_tree_hash: "abcdef123456",
        unified_diff: &format!("+++ b/src/a.rs\n@@ -1,1 +1,1 @@ token={secret}\n"),
        diff_evidence: DiffEvidence::Unavailable,
        failing_output: &format!("error: auth failed with bearer {secret}"),
        auth_edges: &[],
    });
    assert!(
        !manifest.contains(secret),
        "secret leaked into manifest: {manifest}"
    );
    assert!(manifest.contains("diff=unavailable"));
    // Independent punctuation-heavy token check: every word + symbol must be <= 600.
    let independent_tokens = manifest
        .split(|c: char| c.is_whitespace())
        .filter(|s| !s.is_empty())
        .count();
    assert!(independent_tokens <= MAX_MANIFEST_TOKENS);
}

#[test]
fn fast_worktree_hash_ignores_outside_checkout_paths() {
    let repo = init_temp_git_repo();
    let outside = TempDir::new().expect("outside");
    let outside_file = outside.path().join("secret.txt");
    fs::write(&outside_file, "v1").unwrap();

    let h1 = fast_worktree_state_hash(
        repo.path(),
        &[outside_file.to_string_lossy().into_owned()],
        DETECTOR_BUDGET,
    );
    fs::write(&outside_file, "v2-changed").unwrap();
    let h2 = fast_worktree_state_hash(
        repo.path(),
        &[outside_file.to_string_lossy().into_owned()],
        DETECTOR_BUDGET,
    );
    assert_eq!(h1, h2, "outside-checkout file must not be read or hashed");
}

#[test]
fn cpu_contract_probe_checks_symbols_forbidden_patterns_and_delimiters_under_budget() {
    let files = vec![(
        "src/lib.rs".to_owned(),
        "pub fn handle<'a>(input: &'a str) -> bool {\n    let ok = input == \"hi\";\n    ok\n}\n"
            .to_owned(),
    )];
    let contract = PromptContract {
        required_symbols: vec!["handle".into()],
        forbidden_patterns: vec!["todo!()".into()],
        check_balanced_delimiters: true,
    };
    let ok = run_cpu_contract_probe(&files, &contract, CPU_PROBE_BUDGET);
    assert!(ok.passed, "{ok:?}");
    assert!(!ok.timed_out);
    assert!(ok.elapsed_ms < 120);

    let broken_files = vec![(
        "src/bad.rs".to_owned(),
        "pub fn other() {\n    todo!();\n".to_owned(),
    )];
    let bad = run_cpu_contract_probe(&broken_files, &contract, CPU_PROBE_BUDGET);
    assert!(!bad.passed);
    assert_eq!(bad.missing_symbols, vec!["handle"]);
    assert_eq!(bad.forbidden_hits.len(), 1);
    assert_eq!(bad.syntax_errors.len(), 1);
    assert!(bad.syntax_errors[0].contains("unclosed `{`"));

    // Deterministic budget expiry fails open without emitting missing_symbols.
    let timed_out = run_cpu_contract_probe(&broken_files, &contract, Duration::ZERO);
    assert!(timed_out.passed);
    assert!(timed_out.timed_out);
    assert!(timed_out.missing_symbols.is_empty());
}

#[test]
fn cpu_mutation_spot_check_is_opt_in_bounded_and_integrates_with_600_token_manifest() {
    let files = vec![(
        "src/auth.rs".to_owned(),
        "pub fn allow(role: &str, active: bool) -> bool {\n    if role == \"admin\" && active {\n        return true;\n    }\n    false\n}\n"
            .to_owned(),
    )];
    // Off by default when max_mutants == 0.
    assert!(run_cpu_mutation_spot_check(&files, 0, CPU_PROBE_BUDGET).is_empty());

    let mutants = run_cpu_mutation_spot_check(&files, 16, CPU_PROBE_BUDGET);
    assert!(!mutants.is_empty());
    assert!(mutants.len() <= MAX_SPOT_CHECK_MUTANTS);
    assert!(mutants.iter().any(|m| m.rule == "eq_to_ne"));

    let probe = CpuProbeReport {
        passed: false,
        missing_symbols: vec!["verify_token".into()],
        forbidden_hits: vec![],
        syntax_errors: vec![],
        elapsed_ms: 1,
        timed_out: false,
    };
    let base_manifest = "x".repeat(MAX_MANIFEST_CHARS - 20);
    let combined = attach_probe_to_manifest(&base_manifest, &probe, &mutants);
    assert!(combined.len() <= MAX_MANIFEST_CHARS);
    assert!(estimate_tokens(&combined) <= MAX_MANIFEST_TOKENS);

    let short = attach_probe_to_manifest("Failure manifest:", &probe, &mutants);
    assert!(short.contains("CPU probe:"));
    assert!(short.contains("missing=[verify_token]"));
    assert!(short.contains("spot_mutants="));
    assert!(combined.contains("CPU probe:"));
}

fn post_edit(file: &str) -> serde_json::Value {
    json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-probe",
        "tool_name": "Edit",
        "tool_input": { "file_path": file }
    })
}

fn post_test_fail(output: &str) -> serde_json::Value {
    json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-probe",
        "tool_name": "Bash",
        "tool_input": { "command": "cargo test --locked" },
        "tool_response": { "exit_code": 1, "stderr": output }
    })
}

#[test]
fn observe_hook_attaches_cpu_probe_syntax_error_on_two_cycle_and_repeat_failures() {
    // (1) 3 consecutive identical failures on an edited file with unbalanced delimiters.
    let repo = init_temp_git_repo();
    let config = TempDir::new().expect("config");
    let edit = post_edit("lib.rs");
    let fail = post_test_fail("error: unexpected closing delimiter in lib.rs:1");
    assert!(
        observe_hook(
            config.path(),
            "claude",
            "s-repeat",
            repo.path(),
            &edit,
            &["lib.rs".into()]
        )
        .is_none()
    );

    for body in [
        "pub fn add(a: i32) { missing_1 (\n",
        "pub fn add(a: i32) { missing_2 (\n",
    ] {
        fs::write(repo.path().join("lib.rs"), body).unwrap();
        assert!(
            observe_hook(config.path(), "claude", "s-repeat", repo.path(), &fail, &[]).is_none()
        );
    }
    fs::write(
        repo.path().join("lib.rs"),
        "pub fn add(a: i32) { missing_val (\n",
    )
    .unwrap();
    let manifest = observe_hook(config.path(), "claude", "s-repeat", repo.path(), &fail, &[])
        .expect("3rd consecutive failure must emit manifest with CPU probe");
    assert!(manifest.contains("CPU probe:"));
    assert!(
        manifest.contains("syntax=[lib.rs:1: unclosed `(`]"),
        "{manifest}"
    );
    assert!(manifest.len() <= MAX_MANIFEST_CHARS);
    assert!(estimate_tokens(&manifest) <= MAX_MANIFEST_TOKENS);

    let probed = run_and_attach_cpu_probe(repo.path(), &["lib.rs".into()], "", "Failure manifest:");
    assert!(probed.contains("CPU probe: syntax=[lib.rs:1: unclosed `(`]"));

    // (2) 2-cycle oscillation (A -> B -> A) also runs and attaches the CPU probe.
    let repo2 = init_temp_git_repo();
    let config2 = TempDir::new().expect("config2");
    assert!(
        observe_hook(
            config2.path(),
            "claude",
            "s-cycle",
            repo2.path(),
            &edit,
            &["lib.rs".into()]
        )
        .is_none()
    );
    let state_a = "pub fn add(a: i32) { missing_val (\n";
    let state_b = "pub fn add(a: i32) -> i32 { other_val }\n";
    let fail_a = post_test_fail("error: unclosed delimiter in lib.rs:1");
    let fail_b = post_test_fail("error[E0425]: cannot find value `other_val`");

    fs::write(repo2.path().join("lib.rs"), state_a).unwrap();
    assert!(
        observe_hook(
            config2.path(),
            "claude",
            "s-cycle",
            repo2.path(),
            &fail_a,
            &[]
        )
        .is_none()
    );
    fs::write(repo2.path().join("lib.rs"), state_b).unwrap();
    assert!(
        observe_hook(
            config2.path(),
            "claude",
            "s-cycle",
            repo2.path(),
            &fail_b,
            &[]
        )
        .is_none()
    );
    fs::write(repo2.path().join("lib.rs"), state_a).unwrap();
    let cycle_manifest = observe_hook(
        config2.path(),
        "claude",
        "s-cycle",
        repo2.path(),
        &fail_a,
        &[],
    )
    .expect("2-cycle must emit manifest with CPU probe");
    assert!(cycle_manifest.contains("2-cycle state oscillation"));
    assert!(
        cycle_manifest.contains("CPU probe: syntax=[lib.rs:1: unclosed `(`]"),
        "{cycle_manifest}"
    );
    assert!(cycle_manifest.len() <= MAX_MANIFEST_CHARS);
    assert!(estimate_tokens(&cycle_manifest) <= MAX_MANIFEST_TOKENS);
}

#[test]
fn observe_hook_probes_unified_diff_only_edits_and_skips_outside_and_oversized_files() {
    // (1) File edited only via shell/unified_diff while `tracked` holds a different clean file.
    let repo = init_temp_git_repo();
    fs::write(
        repo.path().join("extra.rs"),
        "pub fn extra() -> i32 { 1 }\n",
    )
    .unwrap();
    let add_ok = Command::new("git")
        .args(["add", "extra.rs"])
        .current_dir(repo.path())
        .status()
        .expect("git add");
    assert!(add_ok.success());
    let commit_ok = Command::new("git")
        .args(["commit", "-q", "-m", "add extra"])
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .current_dir(repo.path())
        .status()
        .expect("git commit");
    assert!(commit_ok.success());

    // Outside-worktree file with broken syntax must never be read by the probe.
    let outside = TempDir::new().expect("outside");
    let outside_file = outside.path().join("escape.rs");
    fs::write(&outside_file, "pub fn escape( {\n").unwrap();

    let config = TempDir::new().expect("config");
    let tracked = vec![
        "lib.rs".to_owned(),
        outside_file.to_string_lossy().into_owned(),
    ];
    assert!(
        observe_hook(
            config.path(),
            "claude",
            "s-diff",
            repo.path(),
            &post_edit("lib.rs"),
            &tracked
        )
        .is_none()
    );

    // Edit `extra.rs` directly without an Edit hook so only `unified_diff` sees it.
    fs::write(repo.path().join("extra.rs"), "pub fn extra( {\n").unwrap();
    let fail = post_test_fail("error[E0308]: mismatched types in extra.rs:1");
    for i in 1..=3 {
        fs::write(
            repo.path().join("lib.rs"),
            format!("pub fn add(a: i32, b: i32) -> i32 {{ a + b + {i} }}\n"),
        )
        .unwrap();
        let res = observe_hook(config.path(), "claude", "s-diff", repo.path(), &fail, &[]);
        if i < 3 {
            assert!(res.is_none());
        } else {
            let manifest = res.expect("3rd failure must fire manifest");
            assert!(
                manifest.contains("CPU probe: syntax=[extra.rs:1: unclosed `{`]"),
                "{manifest}"
            );
            assert!(
                !manifest.contains("escape.rs"),
                "outside-worktree file must never be probed: {manifest}"
            );
            assert!(manifest.len() <= MAX_MANIFEST_CHARS);
            assert!(estimate_tokens(&manifest) <= MAX_MANIFEST_TOKENS);
        }
    }

    // (2) >64 KiB file is skipped cleanly without panicking or emitting false positives.
    let repo_big = init_temp_git_repo();
    let config_big = TempDir::new().expect("config_big");
    assert!(
        observe_hook(
            config_big.path(),
            "claude",
            "s-big",
            repo_big.path(),
            &post_edit("lib.rs"),
            &["lib.rs".into(), "small.rs".into()]
        )
        .is_none()
    );
    let pad = "// filler\n".repeat(7_000);
    for i in 1..=3 {
        fs::write(
            repo_big.path().join("lib.rs"),
            format!("{pad}pub fn big_{i}( {{\n"),
        )
        .unwrap();
        fs::write(
            repo_big.path().join("small.rs"),
            format!("pub fn small() -> i32 {{ {i} }}\n"),
        )
        .unwrap();
        let res = observe_hook(
            config_big.path(),
            "claude",
            "s-big",
            repo_big.path(),
            &fail,
            &[],
        );
        if i < 3 {
            assert!(res.is_none());
        } else {
            let manifest = res.expect("3rd failure must fire manifest");
            assert!(
                !manifest.contains("CPU probe:"),
                ">64 KiB file must be skipped cleanly: {manifest}"
            );
        }
    }

    // (3) Partial file coverage sets `complete = false` and clears `missing_symbols`.
    let canon_big = fs::canonicalize(repo_big.path()).unwrap();
    let (collected, complete) = collect_probe_files(
        repo_big.path(),
        &canon_big,
        &["lib.rs".into(), "missing.rs".into()],
        "",
        Instant::now() + CPU_PROBE_BUDGET,
    );
    assert!(collected.is_empty());
    assert!(!complete);

    // (4) Secrets in probe reports are redacted before reaching the manifest.
    let secret = "ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD";
    let secret_probe = CpuProbeReport {
        passed: false,
        missing_symbols: vec![],
        forbidden_hits: vec![format!("lib.rs:1: forbidden `{secret}`")],
        syntax_errors: vec![],
        elapsed_ms: 1,
        timed_out: false,
    };
    let redacted = attach_probe_to_manifest("Failure manifest:", &secret_probe, &[]);
    assert!(!redacted.contains(secret));
}

#[test]
fn observe_hook_clean_balanced_and_non_c_files_emit_no_cpu_probe_noise() {
    let repo = init_temp_git_repo();
    let config = TempDir::new().expect("config");
    fs::write(repo.path().join("README.md"), "1) item\n:)\n").unwrap();
    fs::write(repo.path().join("script.py"), "'foo (bar'\n# (comment\n").unwrap();
    let tracked = vec!["lib.rs".into(), "README.md".into(), "script.py".into()];
    assert!(
        observe_hook(
            config.path(),
            "claude",
            "s-clean",
            repo.path(),
            &post_edit("lib.rs"),
            &tracked
        )
        .is_none()
    );

    let fail = post_test_fail("error[E0308]: mismatched types in lib.rs:1");
    for i in 1..=3 {
        fs::write(
            repo.path().join("lib.rs"),
            format!("pub fn add(a: i32, b: i32) -> i32 {{ a + b + {i} }}\n"),
        )
        .unwrap();
        let res = observe_hook(config.path(), "claude", "s-clean", repo.path(), &fail, &[]);
        if i < 3 {
            assert!(res.is_none());
        } else {
            let manifest = res.expect("3rd failure must fire manifest");
            assert!(manifest.contains("one-time advisory halt"));
            assert!(
                !manifest.contains("CPU probe:"),
                "clean/non-C files must emit no CPU probe noise: {manifest}"
            );
            assert!(manifest.len() <= MAX_MANIFEST_CHARS);
            assert!(estimate_tokens(&manifest) <= MAX_MANIFEST_TOKENS);
        }
    }
}

#[test]
fn delimiter_probe_handles_raw_strings_escapes_comments_and_skips_non_c_extensions() {
    let contract = PromptContract {
        required_symbols: vec![],
        forbidden_patterns: vec![],
        check_balanced_delimiters: true,
    };
    let valid_files = vec![
        (
            "README.md".to_owned(),
            "1) item\n:)\n[unclosed\n".to_owned(),
        ),
        ("NOTES.MD".to_owned(), "2) another (unclosed\n".to_owned()),
        (
            "run.sh".to_owned(),
            "case \"$1\" in\n  a) echo hi ;;\nesac\n".to_owned(),
        ),
        (
            "init.zsh".to_owned(),
            "case x in foo) bar ;; esac\n".to_owned(),
        ),
        (
            "app.py".to_owned(),
            "# (comment\ns = 'foo (bar'\n".to_owned(),
        ),
        ("Makefile".to_owned(), "all:\n\techo (unclosed\n".to_owned()),
        ("config.yml".to_owned(), "note: ':)'\n".to_owned()),
        ("query.sql".to_owned(), "SELECT '('\n".to_owned()),
        (
            "view.tsx".to_owned(),
            "export const X = () => <p>1) :)</p>;\n".to_owned(),
        ),
        (
            "src/ok.rs".to_owned(),
            r####"
// line comment ( [ {
/* block comment ( */
/* multi-line
   /* nested Rust comment ( */
   still in comment )
*/
pub fn raw<'a, 'b>(s: &'a str) -> &'b str {
    let _a = r"unbalanced (";
    let _b = r#"unbalanced ( in "raw" "#;
    let _c = r##"nested "# ("##;
    let _d = br#"bytes ("#;
    let _e = cr#"cstr ("#;
    let r#type = (1 + 2);
    let _chars = ['\"', '(', '\\', '\'', '\n', '\x7f', '\u{1F600}', '🦀'];
    let _byte_ch = [b'(', b'\''];
    let _ml = "multi \
    ( line";
    let _ = r#type;
    s
}
"####
                .to_owned(),
        ),
        (
            "main.go".to_owned(),
            "package main\n/* /* ( */\nfunc f() string { return `raw (` }\n".to_owned(),
        ),
        (
            "UPPER.RS".to_owned(),
            "fn ok() { let _ = '\"'; let _ = r#\"(\"#; }\n".to_owned(),
        ),
        (
            "query.cpp".to_owned(),
            "const char* q = R\"(SELECT \" )\";\n".to_owned(),
        ),
        (
            "View.swift".to_owned(),
            "let s = #\"hello \" ( \"#\n".to_owned(),
        ),
        (
            "Query.kt".to_owned(),
            "val q = \"\"\"SELECT \" (\"\"\"\n".to_owned(),
        ),
        (
            "Query.cs".to_owned(),
            "var q = @\"SELECT \"\" (\";\n".to_owned(),
        ),
        (
            "macro.c".to_owned(),
            "int f() {\n    // continued comment \\\n    unbalanced ) \"\n    return 0;\n}\n"
                .to_owned(),
        ),
    ];
    let ok = run_cpu_contract_probe(&valid_files, &contract, CPU_PROBE_BUDGET);
    assert!(ok.passed, "expected zero false positives: {ok:?}");
    assert!(ok.syntax_errors.is_empty(), "{ok:?}");

    let broken = vec![
        (
            "src/real_err.rs".to_owned(),
            "fn f() {\n    let _ = r#\"(\"#;\n    let _ = '\"';\n    let x = (\n}\n".to_owned(),
        ),
        ("src/bad.RS".to_owned(), "fn g() { ) }\n".to_owned()),
    ];
    let bad = run_cpu_contract_probe(&broken, &contract, CPU_PROBE_BUDGET);
    assert!(!bad.passed);
    assert_eq!(bad.syntax_errors.len(), 2);
    assert!(bad.syntax_errors[0].contains("unexpected closing `}`"));
    assert!(bad.syntax_errors[1].contains("unexpected closing `)`"));
}
