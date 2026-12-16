use super::*;
use serde_json::json;

fn sample_record(id: &str) -> Record {
    Record {
        id: id.into(),
        kind: Kind::Enqueue,
        phase: Phase::Prepared,
        payload: json!({"observed_at": 10}),
    }
}

#[test]
fn cross_os_put_inspect_admit_compare_and_remove_if() {
    let config = tempfile::tempdir().unwrap();
    assert!(inspect(config.path()).unwrap().records.is_empty());
    assert!(!config.path().join("agentscm").exists());

    let expected = sample_record("attempt-1");
    put(config.path(), &expected).unwrap();
    assert_eq!(
        inspect(config.path()).unwrap().records,
        std::slice::from_ref(&expected)
    );

    let journal = directory(config.path());
    let parent = journal.parent().unwrap();
    assert!(shared_directory_at(
        parent,
        &std::fs::symlink_metadata(parent).unwrap()
    ));
    assert!(private_path(
        &journal,
        &std::fs::symlink_metadata(&journal).unwrap(),
        true,
    ));
    for entry in std::fs::read_dir(&journal).unwrap() {
        let path = entry.unwrap().path();
        assert!(private_path(
            &path,
            &std::fs::symlink_metadata(&path).unwrap(),
            false,
        ));
    }

    assert!(admit_enqueue(config.path(), &expected).unwrap());
    assert!(!admit_enqueue(config.path(), &expected).unwrap());

    let second = sample_record("attempt-2");
    put(config.path(), &second).unwrap();
    let mut next = second.clone();
    next.phase = Phase::Admitted;
    next.payload = json!({"observed_at": 20});
    assert_eq!(
        compare_and_update(config.path(), &second, &next).unwrap(),
        next
    );
    update(
        config.path(),
        "attempt-2",
        Phase::Outcome,
        json!({"ok": true}),
    )
    .unwrap();
    let scanned = scan(config.path()).unwrap();
    assert_eq!(scanned.records.len(), 2);

    // remove_if only removes an exact matching record.
    remove_if(config.path(), &second).unwrap();
    assert_eq!(inspect(config.path()).unwrap().records.len(), 2);
    let updated = scanned
        .records
        .into_iter()
        .find(|r| r.id == "attempt-2")
        .unwrap();
    remove_if(config.path(), &updated).unwrap();
    assert_eq!(inspect(config.path()).unwrap().records.len(), 1);
}

#[test]
fn cross_os_lease_contention_holds_competing_lock_across_assertion() {
    let config = tempfile::tempdir().unwrap();
    locked(config.path(), || Ok(())).unwrap();
    let lock_path = directory(config.path()).join("journal.lock");
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder_path = lock_path.clone();
    let holder = std::thread::spawn(move || {
        let lease =
            agentscm::lease::Lease::try_exclusive(open(&holder_path, true).unwrap()).unwrap();
        locked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        drop(lease);
    });
    locked_rx.recv().unwrap();

    let err = locked_until::<()>(
        config.path(),
        Instant::now() + Duration::from_millis(80),
        || panic!("contended write must not run while Lease is held"),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert!(inspect(config.path()).unwrap().records.is_empty());

    release_tx.send(()).unwrap();
    holder.join().unwrap();

    put(config.path(), &sample_record("after-unlock")).unwrap();
    assert_eq!(inspect(config.path()).unwrap().records.len(), 1);
}

#[test]
fn cross_os_locked_waits_for_brief_competing_lease_release() {
    let config = tempfile::tempdir().unwrap();
    locked(config.path(), || Ok(())).unwrap();
    let lock_path = directory(config.path()).join("journal.lock");
    let lease = agentscm::lease::Lease::try_exclusive(open(&lock_path, true).unwrap()).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(lease);
        });
        put(config.path(), &sample_record("queued")).unwrap();
    });
    assert_eq!(
        inspect(config.path()).unwrap().records,
        [sample_record("queued")]
    );
}

#[cfg(unix)]
#[test]
fn unix_rejects_permissive_modes_symlinks_and_hard_links() {
    use std::os::unix::fs::PermissionsExt;

    let config = tempfile::tempdir().unwrap();
    put(config.path(), &sample_record("unix")).unwrap();
    let journal = directory(config.path());
    let lock = journal.join("journal.lock");
    let record_path = path(config.path(), "unix").unwrap();

    // Hard link on record or lock file is rejected.
    let link = journal.join("extra.link");
    std::fs::hard_link(&record_path, &link).unwrap();
    assert!(read(&record_path).is_err());
    assert!(put(config.path(), &sample_record("unix")).is_err());
    let scan = inspect(config.path()).unwrap();
    assert!(scan.records.is_empty());
    assert_eq!(scan.stalled, 2);
    std::fs::remove_file(&link).unwrap();

    std::fs::hard_link(&lock, &link).unwrap();
    assert!(put(config.path(), &sample_record("unix-2")).is_err());
    std::fs::remove_file(&link).unwrap();

    // Permissive mode on lock file or record file is rejected.
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(put(config.path(), &sample_record("unix-2")).is_err());
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();

    std::fs::set_permissions(&record_path, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(read(&record_path).is_err());
    assert!(put(config.path(), &sample_record("unix")).is_err());
    let scan = inspect(config.path()).unwrap();
    assert!(scan.records.is_empty());
    assert_eq!(scan.stalled, 1);
    std::fs::set_permissions(&record_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Symlink in place of journal directory is rejected without touching target.
    let outside = config.path().join("outside-journal");
    std::fs::rename(&journal, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &journal).unwrap();
    assert!(inspect(config.path()).is_err());
    assert!(put(config.path(), &sample_record("unix-2")).is_err());
}

#[cfg(windows)]
fn grant_sid(target: &Path, sid: &str, perm: &str) {
    let status = std::process::Command::new("icacls")
        .arg(target)
        .arg("/grant")
        .arg(format!("*{sid}:{perm}"))
        .status()
        .unwrap();
    assert!(
        status.success(),
        "icacls grant failed on {}",
        target.display()
    );
}

#[cfg(windows)]
#[test]
fn windows_rejects_permissive_acls_junctions_and_hard_links() {
    let config = tempfile::tempdir().unwrap();
    put(config.path(), &sample_record("win")).unwrap();
    let journal = directory(config.path());
    let parent = journal.parent().unwrap();
    let lock = journal.join("journal.lock");
    let record_path = path(config.path(), "win").unwrap();

    // Read-only Everyone ACE on shared parent is allowed, while write ACE is rejected.
    grant_sid(parent, "S-1-1-0", "R");
    assert!(shared_directory_at(
        parent,
        &std::fs::symlink_metadata(parent).unwrap(),
    ));
    grant_sid(parent, "S-1-1-0", "W");
    assert!(inspect(config.path()).is_err());
    assert!(put(config.path(), &sample_record("win-2")).is_err());
    assert!(
        std::process::Command::new("icacls")
            .arg(parent)
            .args(["/remove", "*S-1-1-0"])
            .status()
            .unwrap()
            .success()
    );

    // Any read ACE for Everyone or Builtin Users on private journal/files is rejected.
    grant_sid(&record_path, "S-1-1-0", "R");
    assert!(read(&record_path).is_err());
    assert!(put(config.path(), &sample_record("win")).is_err());
    let scan = inspect(config.path()).unwrap();
    assert!(scan.records.is_empty());
    assert_eq!(scan.stalled, 1);
    assert!(
        std::process::Command::new("icacls")
            .arg(&record_path)
            .args(["/remove", "*S-1-1-0"])
            .status()
            .unwrap()
            .success()
    );

    grant_sid(&lock, "S-1-5-32-545", "R");
    assert!(put(config.path(), &sample_record("win-2")).is_err());
    assert!(
        std::process::Command::new("icacls")
            .arg(&lock)
            .args(["/remove", "*S-1-5-32-545"])
            .status()
            .unwrap()
            .success()
    );

    // Hard link on record is rejected.
    let link = journal.join("extra.link");
    std::fs::hard_link(&record_path, &link).unwrap();
    assert!(read(&record_path).is_err());
    assert!(put(config.path(), &sample_record("win")).is_err());
    let scan = inspect(config.path()).unwrap();
    assert!(scan.records.is_empty());
    assert_eq!(scan.stalled, 2);
    std::fs::remove_file(&link).unwrap();

    // NTFS directory junction in place of journal directory is rejected.
    let outside = config.path().join("outside-journal");
    std::fs::rename(&journal, &outside).unwrap();
    assert!(
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&journal)
            .arg(&outside)
            .status()
            .unwrap()
            .success()
    );
    assert!(inspect(config.path()).is_err());
    assert!(put(config.path(), &sample_record("win-2")).is_err());
}
