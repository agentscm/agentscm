use super::{
    CommandLog, FALLBACK_TAIL_LINES, MAX_EXCERPT_LINES, MAX_LINE_CHARS, format_run_output,
};
use crate::local_validation::{CommandResult, StopReason};

fn result(id: &str, exit_code: Option<i32>) -> CommandResult {
    CommandResult {
        id: id.into(),
        argv: vec!["cargo".into(), "test".into()],
        exit_code,
        stop: StopReason::Exited,
        duration_ms: 42,
        stdout_sha256: "0".repeat(64),
        stderr_sha256: "0".repeat(64),
        truncated: false,
        incomplete: false,
    }
}

#[test]
fn all_passing_run_omits_passing_stdout_and_keeps_log_pointer() {
    let r1 = result("fmt", Some(0));
    let r2 = result("test", Some(0));
    let passing_stdout = (0..200)
        .map(|i| format!("test suite::case_{i} ... ok\n"))
        .collect::<String>();
    let logs = [
        CommandLog {
            result: &r1,
            stdout: b"",
            stderr: b"",
            stdout_path: "/state/abc.cmd1.stdout",
            stderr_path: "/state/abc.cmd1.stderr",
        },
        CommandLog {
            result: &r2,
            stdout: passing_stdout.as_bytes(),
            stderr: b"",
            stdout_path: "/state/abc.cmd2.stdout",
            stderr_path: "/state/abc.cmd2.stderr",
        },
    ];
    let compact = format_run_output(&logs, true, false);
    assert_eq!(compact.lines().count(), 1, "expected 1 line: {compact}");
    assert!(compact.contains("PASS (2/2 passed, 0 failed)"));
    assert!(compact.contains("/state/abc.cmd2.stdout"));
    assert!(!compact.contains("case_0"));
    assert!(!compact.contains("case_199"));
}

#[test]
fn structured_failure_omits_passing_lines_and_preserves_failure_and_log_path() {
    let r = result("test", Some(101));
    let mut stdout = String::new();
    for i in 0..100 {
        stdout.push_str(&format!("PASS [0.01s] pkg::ok_test_{i}\n"));
        stdout.push_str(&format!("test unit::ok_{i} ... ok\n"));
    }
    stdout.push_str("test unit::broken ... FAILED\n");
    stdout.push_str("thread 'unit::broken' panicked at src/lib.rs:42:9:\n");
    stdout.push_str("assertion `left == right` failed\n");
    stdout.push_str("  left: 1\n");
    stdout.push_str(" right: 2\n");
    stdout.push_str("test result: FAILED. 100 passed; 1 failed\n");

    let logs = [CommandLog {
        result: &r,
        stdout: stdout.as_bytes(),
        stderr: b"error[E0308]: mismatched types\n",
        stdout_path: "/state/deadbeef.cmd1.stdout",
        stderr_path: "/state/deadbeef.cmd1.stderr",
    }];
    let compact = format_run_output(&logs, false, false);
    assert!(compact.contains("FAIL (0/1 passed, 1 failed: test)"));
    assert!(compact.contains("/state/deadbeef.cmd1.stdout"));
    assert!(compact.contains("/state/deadbeef.cmd1.stderr"));
    assert!(compact.contains("test unit::broken ... FAILED"));
    assert!(compact.contains("panicked at src/lib.rs:42:9"));
    assert!(compact.contains("assertion `left == right` failed"));
    assert!(compact.contains("error[E0308]: mismatched types"));
    assert!(!compact.contains("ok_test_0"));
    assert!(!compact.contains("unit::ok_99"));
    assert!(compact.lines().count() <= MAX_EXCERPT_LINES + 2);
}

#[test]
fn raw_log_fallback_emits_bounded_tail_and_truncates_long_lines() {
    let r = result("script", Some(1));
    let mut raw = (1..=79)
        .map(|i| format!("custom runner line {i}\n"))
        .collect::<String>();
    raw.push_str(&format!("custom runner line 80 {}\n", "x".repeat(900)));
    let logs = [CommandLog {
        result: &r,
        stdout: raw.as_bytes(),
        stderr: b"",
        stdout_path: "/state/raw.cmd1.stdout",
        stderr_path: "/state/raw.cmd1.stderr",
    }];
    let compact = format_run_output(&logs, false, false);
    assert!(compact.contains("FAIL (0/1 passed, 1 failed: script)"));
    assert!(compact.contains("/state/raw.cmd1.stdout"));
    assert!(!compact.contains("custom runner line 1\n"));
    assert!(compact.contains("custom runner line 80"));
    assert_eq!(compact.lines().count(), 1 + FALLBACK_TAIL_LINES);
    for line in compact.lines().skip(1) {
        assert!(
            line.chars().count() <= MAX_LINE_CHARS + 4,
            "excerpt line not bounded: {}",
            line.chars().count()
        );
    }
}

#[test]
fn truncated_incomplete_and_shortfall_runs_always_report_fail() {
    let mut truncated = result("clippy", Some(0));
    truncated.truncated = true;
    let mut incomplete = result("test", Some(0));
    incomplete.incomplete = true;
    let logs = [
        CommandLog {
            result: &truncated,
            stdout: b"error: truncated output\n",
            stderr: b"",
            stdout_path: "/state/t.cmd1.stdout",
            stderr_path: "/state/t.cmd1.stderr",
        },
        CommandLog {
            result: &incomplete,
            stdout: b"error: incomplete stream\n",
            stderr: b"",
            stdout_path: "/state/t.cmd2.stdout",
            stderr_path: "/state/t.cmd2.stderr",
        },
    ];
    let compact = format_run_output(&logs, false, false);
    assert!(compact.contains("FAIL (0/2 passed, 2 failed: clippy)"));
    assert!(compact.contains("--- clippy (logs: /state/t.cmd1.stdout"));
    assert!(compact.contains("--- test (logs: /state/t.cmd2.stdout"));

    // All commands exited 0, but overall attestation failed (e.g., dirty tree / missing service).
    let ok = result("fmt", Some(0));
    let shortfall = format_run_output(
        &[CommandLog {
            result: &ok,
            stdout: b"",
            stderr: b"",
            stdout_path: "/state/s.cmd1.stdout",
            stderr_path: "/state/s.cmd1.stderr",
        }],
        false,
        false,
    );
    assert!(
        shortfall.contains("local-validation: FAIL (1/1 passed, 0 failed [attestation shortfall])")
    );
}

#[test]
fn verbose_mode_returns_full_unpruned_output() {
    let r = result("test", Some(0));
    let stdout = "test unit::alpha ... ok\ntest unit::beta ... ok\n";
    let stderr = "Compiling agentscm v0.15.0\n";
    let logs = [CommandLog {
        result: &r,
        stdout: stdout.as_bytes(),
        stderr: stderr.as_bytes(),
        stdout_path: "/state/v.cmd1.stdout",
        stderr_path: "/state/v.cmd1.stderr",
    }];
    let verbose = format_run_output(&logs, true, true);
    assert!(verbose.contains("test unit::alpha ... ok"));
    assert!(verbose.contains("test unit::beta ... ok"));
    assert!(verbose.contains("Compiling agentscm v0.15.0"));
}
