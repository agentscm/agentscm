use super::*;

fn test_root(name: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!(r"C:\work\{name}"))
    } else {
        PathBuf::from(format!("/work/{name}"))
    }
}

fn test_context(session: &str, terminal: bool) -> SessionContext {
    SessionContext {
        session: session.into(),
        start_nonce: format!("nonce-{session}"),
        incarnation: Some(format!("inc-{session}")),
        agent: "codex".into(),
        hub: "https://hub".into(),
        repo: "o/r".into(),
        root: test_root("one"),
        protocol: 1,
        protocol_checked_at: 10,
        terminal,
        registered: true,
        qualification: None,
        exit_ineligible: false,
        revoked: false,
        exit_observed_at: None,
        explicit_end_requested: false,
        observed_at: 10,
        host: None,
        registration_host: None,
        credential_id: "token-id".into(),
        binding_id: "binding".into(),
    }
}

#[test]
fn cross_os_session_routes_and_contexts_round_trip_with_private_permissions() {
    let config = tempfile::tempdir().unwrap();
    let live = test_context("s-live", false);
    save_context(config.path(), &live).unwrap();
    assert_eq!(
        context(config.path(), &live.session, &live.hub, &live.repo).unwrap(),
        Some(live.clone())
    );
    assert_eq!(
        route_of(config.path(), &live.session, &live.hub, &live.repo).as_deref(),
        Some(live.root.as_path())
    );

    let host = Process {
        pid: 4242,
        started: "start-time".into(),
        name: "codex".into(),
    };
    let hosts_dir = directory(config.path());
    record_under(&hosts_dir, &host, &live.session).unwrap();
    assert_eq!(records(&hosts_dir).len(), 1);
    private_directory(&hosts_dir).unwrap();
    private_directory(&routes(config.path())).unwrap();

    let capture = CaptureAssociation {
        session: live.session.clone(),
        harness: agentscm::change_record::AgentHarnessV1::Codex,
        hub: live.hub.clone(),
        repo: live.repo.clone(),
        checkout: live.root.clone(),
        work_id: "wrk_1".into(),
        generation: 1,
        native_start_verified: false,
    };
    record_capture(config.path(), &capture).unwrap();
    assert_eq!(
        capture_associations(config.path(), &live.session),
        [capture]
    );
    private_directory(&capture_directory(config.path(), &live.session)).unwrap();

    let mut fresh = live.clone();
    fresh.start_nonce = "nonce-fresh".into();
    begin_context(config.path(), Some(&live.start_nonce), &fresh).unwrap();
    assert_eq!(
        context(config.path(), &live.session, &live.hub, &live.repo).unwrap(),
        Some(fresh)
    );

    let fence = cleanup_fence(config.path(), &live.session).unwrap();
    assert!(fence.complete());
    assert_eq!(fence.end_contexts().len(), 1);
}

#[test]
fn cross_os_records_locked_acquires_journal_lease_and_blocks_under_contention() {
    let config = tempfile::tempdir().unwrap();
    crate::client_journal::locked(config.path(), || Ok(())).unwrap();
    let lock_file = crate::client_journal::directory(config.path()).join("journal.lock");
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    let held = agentscm::lease::Lease::try_exclusive(options.open(&lock_file).unwrap()).unwrap();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    let holder = std::thread::spawn(move || {
        locked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        drop(held);
    });
    locked_rx.recv().unwrap();

    // records_locked uses client_journal::locked (~2s timeout), so holding the competing
    // lease across the call proves records_locked is not a no-op on any platform.
    let err = records_locked::<()>(config.path(), || {
        panic!("records_locked must not run while journal Lease is held")
    })
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);

    release_tx.send(()).unwrap();
    holder.join().unwrap();

    let root = test_root("locked");
    record_route(config.path(), "s-1", "https://hub", "o/r", &root).unwrap();
    assert_eq!(
        route_of(config.path(), "s-1", "https://hub", "o/r").as_deref(),
        Some(root.as_path())
    );
}

#[cfg(unix)]
#[test]
fn unix_private_file_and_directory_reject_permissive_modes_symlinks_and_hard_links() {
    use std::os::unix::fs::PermissionsExt;

    let config = tempfile::tempdir().unwrap();
    let root = test_root("unix-sec");
    record_route(config.path(), "s-1", "https://hub", "o/r", &root).unwrap();
    let routes_dir = routes(config.path());
    let route_file = routes_dir.join(route_tag("s-1", "https://hub", "o/r"));

    // Permissive file mode rejected.
    std::fs::set_permissions(&route_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(private_file(&route_file).is_err());
    assert_eq!(route_of(config.path(), "s-1", "https://hub", "o/r"), None);
    std::fs::set_permissions(&route_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(private_file(&route_file).is_ok());

    // Hard link rejected.
    let extra = routes_dir.join("extra.link");
    std::fs::hard_link(&route_file, &extra).unwrap();
    assert!(private_file(&route_file).is_err());
    std::fs::remove_file(&extra).unwrap();

    // Permissive directory mode rejected.
    std::fs::set_permissions(&routes_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(private_directory(&routes_dir).is_err());
    assert!(context(config.path(), "s-1", "https://hub", "o/r").is_err());
    std::fs::set_permissions(&routes_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Symlink in place of directory rejected.
    let outside = config.path().join("outside-routes");
    std::fs::rename(&routes_dir, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &routes_dir).unwrap();
    assert!(private_directory(&routes_dir).is_err());
    assert!(private_file(&route_file).is_err());

    // Symlink in place of file inside valid directory rejected.
    std::fs::remove_file(&routes_dir).unwrap();
    std::fs::rename(&outside, &routes_dir).unwrap();
    let target = config.path().join("outside-file");
    std::fs::write(&target, serde_json::json!({"session":"s-1"}).to_string()).unwrap();
    std::fs::remove_file(&route_file).unwrap();
    std::os::unix::fs::symlink(&target, &route_file).unwrap();
    assert!(private_file(&route_file).is_err());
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
fn windows_private_file_and_directory_reject_permissive_acls_junctions_and_hard_links() {
    let config = tempfile::tempdir().unwrap();
    let root = test_root("win-sec");
    record_route(config.path(), "s-1", "https://hub", "o/r", &root).unwrap();
    let routes_dir = routes(config.path());
    let route_file = routes_dir.join(route_tag("s-1", "https://hub", "o/r"));

    grant_sid(&route_file, "S-1-1-0", "R");
    assert!(private_file(&route_file).is_err());
    assert_eq!(route_of(config.path(), "s-1", "https://hub", "o/r"), None);
    assert!(
        std::process::Command::new("icacls")
            .arg(&route_file)
            .args(["/remove", "*S-1-1-0"])
            .status()
            .unwrap()
            .success()
    );
    assert!(private_file(&route_file).is_ok());

    let extra = routes_dir.join("extra.link");
    std::fs::hard_link(&route_file, &extra).unwrap();
    assert!(private_file(&route_file).is_err());
    std::fs::remove_file(&extra).unwrap();

    grant_sid(&routes_dir, "S-1-5-32-545", "R");
    assert!(private_directory(&routes_dir).is_err());
    assert!(
        std::process::Command::new("icacls")
            .arg(&routes_dir)
            .args(["/remove", "*S-1-5-32-545"])
            .status()
            .unwrap()
            .success()
    );

    let outside = config.path().join("outside-routes");
    std::fs::rename(&routes_dir, &outside).unwrap();
    assert!(
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&routes_dir)
            .arg(&outside)
            .status()
            .unwrap()
            .success()
    );
    assert!(private_directory(&routes_dir).is_err());
    assert!(private_file(&route_file).is_err());
}
