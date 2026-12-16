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
        "AgentSCM session summary — Measured: 2 discovery slices, 1 thrash halt | Estimated: ~3,300 tokens avoided"
    );
    assert!(!receipt.contains('\n'));

    let other = session_end_receipt(dir.path(), "other-sess").expect("other receipt");
    assert_eq!(
        other,
        "AgentSCM session summary — Measured: 1 AST auto-merge | Estimated: ~1,500 tokens avoided"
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
    assert_eq!(summary.est_tokens_saved, 4_000);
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

    fs::remove_file(dir.path().join(LEDGER_FILE)).unwrap();
    let loose = dir.path().join(LEDGER_FILE);
    fs::write(&loose, "").unwrap();
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o644)).unwrap();

    record_event(dir.path(), "sess-loose", SavingsKind::DiscoverySlice);
    assert!(fs::read_to_string(&loose).unwrap().is_empty());
    assert_eq!(session_end_receipt(dir.path(), "sess-loose"), None);
}
