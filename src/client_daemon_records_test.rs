use super::*;

#[test]
fn spawn_claims_are_throttled_per_binding() {
    let dir = tempfile::tempdir().unwrap();
    let gap = Duration::from_secs(60);
    assert!(claim_spawn_in(dir.path(), "aaaa", gap));
    assert!(
        !claim_spawn_in(dir.path(), "aaaa", gap),
        "a second hook within the gap does not spawn"
    );
    assert!(claim_spawn_in(dir.path(), "bbbb", gap));
    assert!(claim_spawn_in(dir.path(), "aaaa", Duration::ZERO));
}

#[test]
fn prune_removes_only_stale_daemon_records_and_old_spawn_markers() {
    let dir = tempfile::tempdir().unwrap();
    let record = |updated_at| DaemonRecord {
        schema: SCHEMA,
        pid: 1,
        version: "synthetic".into(),
        started_at: 0,
        updated_at,
        sessions: 0,
        owns_journal: false,
    };
    let now = 1_000;
    write(&dir.path().join("daemon-fresh.json"), &record(now - 10)).unwrap();
    write(&dir.path().join("daemon-stale.json"), &record(now - 1_000)).unwrap();
    std::fs::write(dir.path().join("daemon-corrupt.json"), b"{").unwrap();
    for keep in [
        "receipt.json",
        "running.json",
        "run.lock",
        "auto-update.json",
    ] {
        std::fs::write(dir.path().join(keep), b"{}").unwrap();
    }
    std::fs::write(dir.path().join("spawn-old"), b"").unwrap();
    prune_daemon_records_in(dir.path(), now, Duration::from_secs(3600));
    assert!(
        dir.path().join("spawn-old").exists(),
        "a recent marker stays"
    );
    prune_daemon_records_in(dir.path(), now, Duration::ZERO);
    let mut left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "auto-update.json",
            "daemon-fresh.json",
            "receipt.json",
            "run.lock",
            "running.json"
        ]
    );
}
