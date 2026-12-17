use tempfile::TempDir;

use super::*;

#[test]
fn records_and_formats_session_end_receipt_with_measured_and_estimated_labels() {
    let dir = TempDir::new().unwrap();
    assert_eq!(session_end_receipt(dir.path(), "sess-1"), None);

    record_event(dir.path(), "sess-1", SavingsKind::DiscoverySlice);
    record_event(dir.path(), "sess-1", SavingsKind::DiscoverySlice);
    record_event(dir.path(), "sess-1", SavingsKind::ThrashHalt);
    record_event(dir.path(), "other-sess", SavingsKind::AstAutoMerge);

    let receipt = session_end_receipt(dir.path(), "sess-1").expect("receipt present");
    assert_eq!(
        receipt,
        "AgentSCM session summary — Measured: 2 discovery slices, 1 thrash halt | Estimated: ~8,100 tokens avoided"
    );
    assert!(!receipt.contains('\n'));

    let other = session_end_receipt(dir.path(), "other-sess").expect("other receipt");
    assert_eq!(
        other,
        "AgentSCM session summary — Measured: 1 AST auto-merge | Estimated: ~12,000 tokens avoided"
    );
}

#[test]
fn ignores_invalid_session_ids_and_corrupt_lines_fail_open() {
    let dir = TempDir::new().unwrap();
    record_event(dir.path(), "", SavingsKind::DiscoverySlice);
    record_event(dir.path(), "bad\nsession", SavingsKind::DiscoverySlice);
    assert!(!dir.path().join(LEDGER_FILE).exists());

    let ledger = dir.path().join(LEDGER_FILE);
    fs::write(&ledger, "not-json\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).unwrap();
    }
    record_event(dir.path(), "sess-ok", SavingsKind::CompactVeto);
    let summary = summarize_session(dir.path(), "sess-ok");
    assert_eq!(summary.compact_vetoes, 1);
    assert_eq!(summary.est_tokens_saved, 8_000);
}

#[test]
fn summarizes_7d_30d_and_all_time_windows_with_distinct_sessions() {
    let dir = TempDir::new().unwrap();
    let now: u64 = 1_800_000_000;
    let within_7d = now - 3 * 86_400;
    let exact_7d = now - 7 * 86_400;
    let within_30d = now - 15 * 86_400;
    let exact_30d = now - 30 * 86_400;
    let older = now - 45 * 86_400;

    let events = [
        SavingsEvent {
            ts: within_7d,
            session: "s-recent".into(),
            kind: SavingsKind::DiscoverySlice,
            est_tokens_saved: SavingsKind::DiscoverySlice.default_est_tokens(),
        },
        SavingsEvent {
            ts: exact_7d,
            session: "s-recent".into(),
            kind: SavingsKind::ThrashHalt,
            est_tokens_saved: SavingsKind::ThrashHalt.default_est_tokens(),
        },
        SavingsEvent {
            ts: within_30d,
            session: "s-mid".into(),
            kind: SavingsKind::AstAutoMerge,
            est_tokens_saved: SavingsKind::AstAutoMerge.default_est_tokens(),
        },
        SavingsEvent {
            ts: exact_30d,
            session: "s-mid-2".into(),
            kind: SavingsKind::CompactVeto,
            est_tokens_saved: SavingsKind::CompactVeto.default_est_tokens(),
        },
        SavingsEvent {
            ts: older,
            session: "s-old".into(),
            kind: SavingsKind::McpCompact,
            est_tokens_saved: SavingsKind::McpCompact.default_est_tokens(),
        },
    ];
    let mut raw = String::new();
    for ev in &events {
        raw.push_str(&serde_json::to_string(ev).unwrap());
        raw.push('\n');
    }
    raw.push_str("{corrupt-json-line\n");
    let ledger = dir.path().join(LEDGER_FILE);
    fs::write(&ledger, raw).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let overview = summarize_windows(dir.path(), now);
    assert_eq!(overview.status, "partial");
    assert_eq!(overview.skipped_lines, 1);
    assert_eq!(overview.note.as_deref(), Some("1 corrupt line skipped"));
    assert_eq!(overview.sessions_7d, 1);
    assert_eq!(overview.last_7d.discovery_slices, 1);
    assert_eq!(overview.last_7d.thrash_halts, 1);
    assert_eq!(overview.last_7d.ast_auto_merges, 0);
    assert_eq!(overview.last_7d.est_tokens_saved, 1_800 + 4_500);

    assert_eq!(overview.sessions_30d, 3);
    assert_eq!(overview.last_30d.ast_auto_merges, 1);
    assert_eq!(overview.last_30d.compact_vetoes, 1);
    assert_eq!(overview.last_30d.mcp_compacts, 0);
    assert_eq!(
        overview.last_30d.est_tokens_saved,
        1_800 + 4_500 + 12_000 + 8_000
    );

    assert_eq!(overview.sessions_all_time, 4);
    assert_eq!(overview.all_time.mcp_compacts, 1);
    assert_eq!(
        overview.all_time.est_tokens_saved,
        1_800 + 4_500 + 12_000 + 8_000 + 2_400
    );

    // Serialization preserves all window fields for JSON CLI output.
    let json = serde_json::to_value(&overview).unwrap();
    assert_eq!(json["status"], "partial");
    assert_eq!(json["skipped_lines"], 1);
    assert_eq!(json["sessions_7d"], 1);
    assert_eq!(json["sessions_30d"], 3);
    assert_eq!(json["sessions_all_time"], 4);
    assert_eq!(json["all_time"]["est_tokens_saved"], 28_700);
}

#[test]
fn missing_and_clean_ledgers_report_empty_and_ok_and_include_rotated_history() {
    let dir = TempDir::new().unwrap();
    let now: u64 = 1_800_000_000;

    // Missing ledger is cleanly "empty", not "unreadable".
    let empty = summarize_windows(dir.path(), now);
    assert_eq!(empty.status, "empty");
    assert_eq!(empty.skipped_lines, 0);
    assert!(empty.note.is_none());

    // Write a rotated ledger file (savings.jsonl.1) plus current savings.jsonl.
    let rotated = dir.path().join(ROTATED_LEDGER_FILE);
    let rot_event = SavingsEvent {
        ts: now - 2 * 86_400,
        session: "sess-rot".into(),
        kind: SavingsKind::AstAutoMerge,
        est_tokens_saved: SavingsKind::AstAutoMerge.default_est_tokens(),
    };
    fs::write(
        &rotated,
        format!("{}\n", serde_json::to_string(&rot_event).unwrap()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&rotated, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let current = dir.path().join(LEDGER_FILE);
    let cur_event = SavingsEvent {
        ts: now - 86_400,
        session: "sess-rot".into(),
        kind: SavingsKind::McpCompact,
        est_tokens_saved: SavingsKind::McpCompact.default_est_tokens(),
    };
    fs::write(
        &current,
        format!("{}\n", serde_json::to_string(&cur_event).unwrap()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&current, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let overview = summarize_windows(dir.path(), now);
    assert_eq!(overview.status, "ok");
    assert_eq!(overview.skipped_lines, 0);
    assert!(overview.note.is_none());
    assert_eq!(overview.sessions_7d, 1);
    assert_eq!(overview.last_7d.ast_auto_merges, 1);
    assert_eq!(overview.last_7d.mcp_compacts, 1);
    assert_eq!(overview.last_7d.est_tokens_saved, 12_000 + 2_400);

    // SessionEnd receipt also reads rotated + current and uses unified "0-tool MCP session" label.
    let receipt = session_end_receipt(dir.path(), "sess-rot").expect("receipt present");
    assert!(receipt.contains("1 AST auto-merge"), "receipt={receipt}");
    assert!(
        receipt.contains("1 0-tool MCP session"),
        "receipt={receipt}"
    );
}

#[cfg(unix)]
#[test]
fn refuses_symlinks_and_non_private_existing_ledger_files() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let dir = TempDir::new().unwrap();
    let target = dir.path().join("outside.jsonl");
    fs::write(&target, "").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&target, dir.path().join(LEDGER_FILE)).unwrap();

    record_event(dir.path(), "sess-sym", SavingsKind::DiscoverySlice);
    assert!(fs::read_to_string(&target).unwrap().is_empty());
    assert_eq!(session_end_receipt(dir.path(), "sess-sym"), None);

    let sym_overview = summarize_windows(dir.path(), 1_800_000_000);
    assert_eq!(sym_overview.status, "unreadable");
    assert!(
        sym_overview
            .note
            .as_deref()
            .is_some_and(|n| n.contains("symlink")),
        "note={:?}",
        sym_overview.note
    );

    fs::remove_file(dir.path().join(LEDGER_FILE)).unwrap();
    let loose = dir.path().join(LEDGER_FILE);
    fs::write(&loose, "").unwrap();
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o644)).unwrap();

    record_event(dir.path(), "sess-loose", SavingsKind::DiscoverySlice);
    assert!(fs::read_to_string(&loose).unwrap().is_empty());
    assert_eq!(session_end_receipt(dir.path(), "sess-loose"), None);

    let loose_overview = summarize_windows(dir.path(), 1_800_000_000);
    assert_eq!(loose_overview.status, "unreadable");
    assert!(
        loose_overview
            .note
            .as_deref()
            .is_some_and(|n| n.contains("private")),
        "note={:?}",
        loose_overview.note
    );

    // Unreadable rotated file with valid current ledger reports "partial".
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o600)).unwrap();
    record_event(dir.path(), "sess-ok", SavingsKind::DiscoverySlice);
    symlink(&target, dir.path().join(ROTATED_LEDGER_FILE)).unwrap();
    let partial_rot = summarize_windows(dir.path(), u64::MAX / 2);
    assert_eq!(partial_rot.status, "partial");
    assert_eq!(partial_rot.all_time.discovery_slices, 1);
    assert!(
        partial_rot
            .note
            .as_deref()
            .is_some_and(|n| n.contains("rotated ledger unreadable")),
        "note={:?}",
        partial_rot.note
    );
}
