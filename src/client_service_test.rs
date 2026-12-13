use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

#[test]
fn concurrent_atomic_replace_and_unlink_never_reports_permission_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("running.json");
    let make_record = |pid: u32| Running {
        schema: SCHEMA,
        generation: "a".repeat(32),
        executable: PathBuf::from("/opt/agentscm-0.15.0"),
        version: "0.15.0".into(),
        pid,
    };
    write(&path, &make_record(1)).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let writer_stop = Arc::clone(&stop);
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        let mut pid = 2_u32;
        while !writer_stop.load(Ordering::Relaxed) {
            write(&writer_path, &make_record(pid)).unwrap();
            if pid.is_multiple_of(5) {
                let _ = std::fs::remove_file(&writer_path);
            }
            pid = pid.wrapping_add(1).max(2);
        }
    });

    for _ in 0..1000 {
        match read::<Running>(&path) {
            Ok(Some(record)) => assert_eq!(record.schema, SCHEMA),
            Ok(None) => {}
            Err(error) => {
                let text = error.to_string();
                assert!(
                    text.contains("replaced while reading"),
                    "unexpected error during concurrent replace/unlink: {text}"
                );
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

#[test]
fn hardlinked_record_is_still_rejected_as_permissions_or_ownership_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("running.json");
    let link = dir.path().join("running.hardlink");
    write(
        &path,
        &Running {
            schema: SCHEMA,
            generation: "b".repeat(32),
            executable: PathBuf::from("/opt/agentscm-0.15.0"),
            version: "0.15.0".into(),
            pid: 42,
        },
    )
    .unwrap();
    std::fs::hard_link(&path, &link).unwrap();

    let Err(err) = read::<Running>(&path) else {
        panic!("expected hardlinked record to be rejected");
    };
    assert!(
        err.to_string()
            .contains("resident record permissions or ownership changed"),
        "{err}"
    );
}

#[test]
fn error_detail_avoids_double_invalid_prefix() {
    let inner = invalid("resident record permissions or ownership changed");
    let wrapped = Error::Invalid(format!(
        "{}; previous resident state restored",
        error_detail(&inner)
    ));
    assert_eq!(
        wrapped.to_string(),
        "invalid: resident record permissions or ownership changed; previous resident state restored"
    );
}

fn fake_output(
    success: bool,
    code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> crate::quickstart::process::Output {
    crate::quickstart::process::Output {
        success,
        code,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
        timed_out: false,
        truncated: false,
        incomplete: false,
        stdout_valid_utf8: true,
    }
}

fn handoff_paths_fixture(
    desired_running: bool,
    installed: bool,
) -> (tempfile::TempDir, Paths, PathBuf, Receipt) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    let launch_agents = home.join("Library/LaunchAgents");
    let label = "dev.agentscm.client.handofftest".to_owned();
    let legacy_label = "com.counterbranch.agentscm.client.handofftest".to_owned();
    let handoff_label = "dev.agentscm.client-update.handofftest".to_owned();
    let paths = Paths {
        dir: config.join("agentscm/client-service"),
        plist: launch_agents.join(format!("{label}.plist")),
        handoff_plist: launch_agents.join(format!("{handoff_label}.plist")),
        legacy_plist: launch_agents.join(format!("{legacy_label}.plist")),
        home,
        config,
        label,
        handoff_label,
        legacy_label,
    };
    paths.ensure().unwrap();
    directory(paths.plist.parent().unwrap(), false).unwrap();
    let old_exe = root.path().join("agentscm-0.13.0");
    std::fs::write(&old_exe, b"old-resident-binary").unwrap();
    let old_exe = old_exe.canonicalize().unwrap();
    let mut saved = Receipt {
        schema: SCHEMA,
        generation: "a".repeat(32),
        executable: old_exe.clone(),
        executable_sha256: executable_hash(&old_exe).unwrap(),
        version: "0.13.0".into(),
        plist: paths.plist.clone(),
        plist_sha256: String::new(),
        label: paths.label.clone(),
        installed,
        desired_running,
    };
    saved.plist_sha256 = sha_hex(plist(&paths, &saved).as_bytes());
    if installed {
        crate::hub_cli::write_private(&paths.plist, &plist(&paths, &saved)).unwrap();
    }
    write(&paths.receipt(), &saved).unwrap();
    (root, paths, old_exe, saved)
}

#[test]
fn schedule_self_handoff_and_cleanup_handoff_agent_cover_launchctl_seams() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    let (root, paths, old_exe, saved) = handoff_paths_fixture(true, true);
    let new_exe = root.path().join("agentscm-0.14.0");
    std::fs::write(&new_exe, b"new-resident-binary").unwrap();
    let new_sha = executable_hash(&new_exe).unwrap();

    // Unchanged executable is skipped without calling launchctl.
    let same_sha = executable_hash(&old_exe).unwrap();
    assert!(
        !schedule_self_handoff_in(&paths, &old_exe, &same_sha, &|_| {
            panic!("run_manager must not be called when executable is unchanged")
        })
        .unwrap()
    );

    // Checksum mismatch is rejected.
    let bad_err = schedule_self_handoff_in(&paths, &new_exe, &"0".repeat(64), &|_| {
        panic!("run_manager must not be called on checksum mismatch")
    })
    .unwrap_err();
    assert!(
        bad_err.to_string().contains("checksum changed"),
        "{bad_err}"
    );

    // Existing pending.json refuses to schedule a handoff.
    let pending = Pending {
        schema: SCHEMA,
        previous: Some(saved.clone()),
        candidate: saved.clone(),
        previous_loaded: true,
    };
    write(&paths.pending(), &pending).unwrap();
    let pending_err = schedule_self_handoff_in(&paths, &new_exe, &new_sha, &|_| {
        panic!("run_manager must not be called when pending.json exists")
    })
    .unwrap_err();
    assert!(
        pending_err.to_string().contains("already pending"),
        "{pending_err}"
    );
    std::fs::remove_file(paths.pending()).unwrap();

    // Stopped preference (`desired_running == false`) skips scheduling.
    let (_stopped_root, stopped_paths, _, _) = handoff_paths_fixture(false, true);
    assert!(
        !schedule_self_handoff_in(&stopped_paths, &new_exe, &new_sha, &|_| {
            panic!("run_manager must not be called when stopped")
        })
        .unwrap()
    );

    // Scheduling writes 0o600 handoff plist, runs `print` (113 not loaded) then `bootstrap gui/<uid>`,
    // and records `"handoff_scheduled"` atomically under the quickstart lease.
    let calls: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
    let handoff_target = target(&paths.handoff_label).unwrap();
    let expected_domain = handoff_target.rsplit_once('/').unwrap().0.to_owned();
    let not_found_msg = format!("Could not find service \"{}\"", paths.handoff_label);
    let scheduled = schedule_self_handoff_in(&paths, &new_exe, &new_sha, &|args| {
        calls
            .lock()
            .unwrap()
            .push(args.iter().map(|s| (*s).to_owned()).collect());
        match args[0] {
            "print" => Ok(fake_output(false, Some(113), "", &not_found_msg)),
            "bootstrap" => Ok(fake_output(true, Some(0), "", "")),
            other => panic!("unexpected launchctl subcommand: {other}"),
        }
    })
    .unwrap();
    assert!(scheduled);
    assert!(paths.handoff_plist.exists());
    let mode = std::fs::metadata(&paths.handoff_plist)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            vec!["print".to_owned(), handoff_target.clone()],
            vec![
                "bootstrap".to_owned(),
                expected_domain,
                paths.handoff_plist.display().to_string(),
            ],
        ]
    );
    let update_state = crate::client_update::load_state(&paths.config).unwrap();
    assert_eq!(
        update_state.last_result.as_deref(),
        Some("handoff_scheduled")
    );

    // cleanup_handoff_agent_with refuses to unload when `path =` mismatches, retaining the plist.
    let mismatch_err = cleanup_handoff_agent_with(&paths, &|args| match args[0] {
        "print" => Ok(fake_output(
            true,
            Some(0),
            "{\n\tpath = /other/foreign.plist\n}\n",
            "",
        )),
        other => panic!("must not unload mismatched service: {other}"),
    })
    .unwrap_err();
    assert!(
        mismatch_err.to_string().contains("identity differs"),
        "{mismatch_err}"
    );
    assert!(paths.handoff_plist.exists());

    // cleanup_handoff_agent_with runs `bootout` and removes the plist when `path =` matches.
    let bootout_calls: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
    let matching_print = format!("{{\n\tpath = {}\n}}\n", paths.handoff_plist.display());
    cleanup_handoff_agent_with(&paths, &|args| {
        bootout_calls
            .lock()
            .unwrap()
            .push(args.iter().map(|s| (*s).to_owned()).collect());
        match args[0] {
            "print" => Ok(fake_output(true, Some(0), &matching_print, "")),
            "bootout" => Ok(fake_output(true, Some(0), "", "")),
            other => panic!("unexpected command: {other}"),
        }
    })
    .unwrap();
    assert!(!paths.handoff_plist.exists());
    assert_eq!(
        bootout_calls.lock().unwrap().clone(),
        vec![
            vec!["print".to_owned(), handoff_target.clone()],
            vec!["bootout".to_owned(), handoff_target],
        ]
    );

    // cleanup_handoff_agent_with succeeds on 113 not-loaded and removes a leftover plist.
    crate::hub_cli::write_private(
        &paths.handoff_plist,
        &handoff_plist_xml(&paths, &new_exe.canonicalize().unwrap()),
    )
    .unwrap();
    cleanup_handoff_agent_with(&paths, &|args| {
        assert_eq!(args[0], "print");
        Ok(fake_output(false, Some(113), "", &not_found_msg))
    })
    .unwrap();
    assert!(!paths.handoff_plist.exists());
}

#[tokio::test]
async fn acquire_lease_in_with_timeout_retries_until_released_and_times_out_when_held() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();

    // Brief contention (~250ms) succeeds within a 2s timeout.
    let held = crate::quickstart::manifest::acquire_lease_in(&config).unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        drop(held);
    });
    let acquired =
        crate::quickstart::manifest::acquire_lease_in_with_timeout(&config, Duration::from_secs(2))
            .await
            .unwrap();
    releaser.join().unwrap();

    // Contention held past a short timeout (~150ms) fails with the busy message.
    let err = crate::quickstart::manifest::acquire_lease_in_with_timeout(
        &config,
        Duration::from_millis(150),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid: another agentscm quickstart or uninstall is running; wait for it to finish, then retry"
    );
    drop(acquired);
}

#[test]
fn record_handoff_finish_records_complete_skipped_rolled_back_and_failed() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();

    record_handoff_finish(
        &config,
        &Ok(Some(SetupOutcome {
            managed_startup_supported: true,
            changed: true,
            running: true,
        })),
    );
    let view = crate::client_update::load_state(&config).unwrap();
    assert_eq!(view.last_result.as_deref(), Some("handoff_complete"));
    assert_eq!(view.last_error, None);

    record_handoff_finish(&config, &Ok(None));
    let view = crate::client_update::load_state(&config).unwrap();
    assert_eq!(view.last_result.as_deref(), Some("handoff_skipped"));
    assert_eq!(view.last_error, None);

    let rolled_back: Result<Option<SetupOutcome>> = Err(invalid(
        "resident did not report the candidate generation/version in time; previous resident state restored",
    ));
    record_handoff_finish(&config, &rolled_back);
    let view = crate::client_update::load_state(&config).unwrap();
    assert_eq!(view.last_result.as_deref(), Some("handoff_rolled_back"));
    assert!(
        view.last_error
            .as_deref()
            .is_some_and(|e| e.contains("previous resident state restored"))
    );

    let failed: Result<Option<SetupOutcome>> = Err(invalid(
        "resident startup failed; resident rollback incomplete: boom",
    ));
    record_handoff_finish(&config, &failed);
    let view = crate::client_update::load_state(&config).unwrap();
    assert_eq!(view.last_result.as_deref(), Some("handoff_failed"));
    assert!(
        view.last_error
            .as_deref()
            .is_some_and(|e| e.contains("resident rollback incomplete"))
    );
}

#[tokio::test]
async fn uninstall_clears_managed_versions_while_preserving_opt_out_preference() {
    let seed_opted_out_ledger = |config: &Path| {
        let _ = crate::client_update::set_enabled(config, false).unwrap();
        let state_file = crate::client_update::state_path(config);
        let mut state = crate::client_update::load_state(config).unwrap();
        state.managed_versions = vec!["0.13.0".into(), "0.14.0".into()];
        state.managed_sha256.insert("0.13.0".into(), "a".repeat(64));
        state.managed_sha256.insert("0.14.0".into(), "b".repeat(64));
        state.refreshed_version = Some("0.14.0".into());
        state.codex_hooks_sha256 = Some("c".repeat(64));
        state
            .manual_attention
            .push(crate::client_update::ManualAttention {
                agent: "codex".into(),
                kind: "codex_hooks_changed".into(),
                summary: "hooks changed".into(),
                action: "run /hooks".into(),
                recorded_at: Some(1_800_000_000),
            });
        let raw = format!("{}\n", serde_json::to_string_pretty(&state).unwrap());
        crate::hub_cli::write_private(&state_file, &raw).unwrap();
    };

    // 1. No-receipt fixture clears managed_versions, managed_sha256, and refresh/attention state
    //    while preserving enabled: false.
    let (no_receipt_root, no_receipt_paths, _, _) = handoff_paths_fixture(false, false);
    std::fs::remove_file(no_receipt_paths.receipt()).unwrap();
    seed_opted_out_ledger(&no_receipt_paths.config);
    uninstall_with(&no_receipt_paths, &|_| {
        panic!("run_manager must not be called when no receipt or handoff plist exists")
    })
    .await
    .unwrap();
    let cleared = crate::client_update::load_state(&no_receipt_paths.config).unwrap();
    assert!(!cleared.enabled);
    assert!(cleared.managed_versions.is_empty());
    assert!(cleared.managed_sha256.is_empty());
    assert!(cleared.refreshed_version.is_none());
    assert!(cleared.codex_hooks_sha256.is_none());
    assert!(cleared.manual_attention.is_empty());
    drop(no_receipt_root);

    // 2. `!saved.installed` fixture: failed verification retains ledger, clean uninstall clears it.
    let (_uninstalled_root, uninstalled_paths, _, saved) = handoff_paths_fixture(false, false);
    crate::hub_cli::write_private(&uninstalled_paths.plist, &plist(&uninstalled_paths, &saved))
        .unwrap();
    seed_opted_out_ledger(&uninstalled_paths.config);
    let loaded_stdout = format!(
        "{{\n\tpath = {}\n\tprogram = {}\n}}\n",
        saved.plist.display(),
        saved.executable.display()
    );
    let err = uninstall_with(&uninstalled_paths, &|args| {
        assert_eq!(args[0], "print");
        Ok(fake_output(true, Some(0), &loaded_stdout, ""))
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("still loaded"), "{err}");
    let retained = crate::client_update::load_state(&uninstalled_paths.config).unwrap();
    assert_eq!(retained.managed_versions.len(), 2);
    assert_eq!(retained.managed_sha256.len(), 2);
    assert_eq!(retained.refreshed_version.as_deref(), Some("0.14.0"));
    assert_eq!(retained.manual_attention.len(), 1);

    let not_found_msg = format!("Could not find service \"{}\"", saved.label);
    uninstall_with(&uninstalled_paths, &|args| {
        assert_eq!(args[0], "print");
        Ok(fake_output(false, Some(113), "", &not_found_msg))
    })
    .await
    .unwrap();
    assert!(!uninstalled_paths.plist.exists());
    let after = crate::client_update::load_state(&uninstalled_paths.config).unwrap();
    assert!(!after.enabled);
    assert!(after.managed_versions.is_empty());
    assert!(after.managed_sha256.is_empty());
    assert!(after.refreshed_version.is_none());
    assert!(after.codex_hooks_sha256.is_none());
    assert!(after.manual_attention.is_empty());
}
