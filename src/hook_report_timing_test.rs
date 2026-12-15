use super::*;

fn records(dir: &Path) -> Vec<serde_json::Value> {
    let root = dir.join("hook-report");
    let session = std::fs::read_dir(root)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::read_dir(session)
        .unwrap()
        .map(|entry| {
            serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap()
        })
        .collect()
}

#[test]
fn a_settled_report_carries_pre_hub_and_total_ms_but_the_header_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let start = Instant::now() - Duration::from_millis(300);
    Pending::load(Some(dir.path()), "claude", Some("s1"))
        .since(start)
        .settle(Duration::from_millis(50), Sent::TimedOut);
    let record = &records(dir.path())[0];
    assert_eq!(record["ms_total"], 50);
    assert!(record["pre_hub_ms"].as_u64().unwrap() >= 300);
    assert!(record["total_ms"].as_u64().unwrap() >= record["pre_hub_ms"].as_u64().unwrap());
    // The next call still reads it, and its header holds only the report fields.
    let next = Pending::load(Some(dir.path()), "claude", Some("s1"));
    let header = next.header().unwrap();
    assert!(
        !header.contains("pre_hub_ms") && !header.contains("total_ms"),
        "{header}"
    );
}

#[test]
fn an_old_record_without_the_timing_fields_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    Pending::load(Some(dir.path()), "claude", Some("s1")).settle(Duration::ZERO, Sent::Answered);
    let session = std::fs::read_dir(dir.path().join("hook-report"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let old = r#"{"calls":1,"ms_total":50,"ms_max":50,"timeouts":1,"failed_open":0}"#;
    std::fs::write(session.join("0-old.json"), old).unwrap();
    let report: ClientReport = serde_json::from_str(
        &Pending::load(Some(dir.path()), "claude", Some("s1"))
            .header()
            .unwrap(),
    )
    .unwrap();
    assert_eq!((report.calls, report.timeouts), (2, 1));
}
