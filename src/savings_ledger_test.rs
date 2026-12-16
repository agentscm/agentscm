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

    fs::write(dir.path().join(LEDGER_FILE), "not-json\n").unwrap();
    record_event(dir.path(), "sess-ok", SavingsKind::CompactVeto);
    let summary = summarize_session(dir.path(), "sess-ok");
    assert_eq!(summary.compact_vetoes, 1);
    assert_eq!(summary.est_tokens_saved, 4_000);
}
