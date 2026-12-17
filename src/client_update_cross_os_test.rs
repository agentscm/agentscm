use super::engine::*;
use super::*;
use crate::client_service::installed_copy_version_in;
use crate::quickstart::binary;
use crate::quickstart::manifest::sha_hex;
use ed25519_dalek::{Signer, SigningKey};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn test_signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn sign_sums(signing_key: &SigningKey, version: &str, sums: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(SIGNATURE_DOMAIN);
    payload.push(b'v');
    payload.extend_from_slice(version.as_bytes());
    payload.push(b'\n');
    payload.extend_from_slice(sums);
    let sig = signing_key.sign(&payload);
    format!("{}\n", agentscm::store::hex_encode(&sig.to_bytes())).into_bytes()
}

fn spawn_loopback_server(
    handler: impl Fn(&str) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync + 'static,
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop_bg = Arc::clone(&stop);
    let seen_bg = Arc::clone(&seen);
    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let mut buf = vec![0_u8; 8192];
            let read = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..read]).into_owned();
            seen_bg.lock().unwrap().push(req.clone());
            let path = req
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, headers, body) = handler(path);
            let mut raw = format!(
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str("\r\n");
            let _ = stream.write_all(raw.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    (format!("http://{addr}"), seen, stop)
}

#[test]
fn resolves_all_five_release_targets_and_asset_names() {
    let cases = [
        (
            "macos",
            "aarch64",
            "aarch64-apple-darwin",
            "agentscm-aarch64-apple-darwin",
        ),
        (
            "macos",
            "x86_64",
            "x86_64-apple-darwin",
            "agentscm-x86_64-apple-darwin",
        ),
        (
            "linux",
            "x86_64",
            "x86_64-unknown-linux-musl",
            "agentscm-x86_64-unknown-linux-musl",
        ),
        (
            "linux",
            "aarch64",
            "aarch64-unknown-linux-musl",
            "agentscm-aarch64-unknown-linux-musl",
        ),
        (
            "windows",
            "x86_64",
            "x86_64-pc-windows-msvc",
            "agentscm-x86_64-pc-windows-msvc.exe",
        ),
    ];
    for (os, arch, expected_target, expected_asset) in cases {
        let target = release_target_for(os, arch).expect(expected_target);
        assert_eq!(target, expected_target);
        assert_eq!(asset_name(target), expected_asset);
    }

    for (os, arch) in [
        ("windows", "aarch64"),
        ("windows", "x86"),
        ("freebsd", "x86_64"),
        ("linux", "riscv64"),
        ("macos", "arm"),
    ] {
        assert_eq!(release_target_for(os, arch), None, "{os}-{arch}");
    }

    assert_eq!(
        installed_file_name("0.15.0"),
        format!("agentscm-0.15.0{}", std::env::consts::EXE_SUFFIX)
    );
}

#[test]
fn managed_install_guard_accepts_bin_dir_and_rejects_external_paths() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bin_dir = binary::bin_dir(&home);
    std::fs::create_dir_all(&bin_dir).unwrap();

    let managed = bin_dir.join(installed_file_name("0.14.0"));
    std::fs::write(&managed, b"managed-bin").unwrap();
    assert!(is_managed_install_exe(&home, &managed));

    let homebrew = temp.path().join("opt/homebrew/bin/agentscm");
    std::fs::create_dir_all(homebrew.parent().unwrap()).unwrap();
    std::fs::write(&homebrew, b"brew-bin").unwrap();
    assert!(!is_managed_install_exe(&home, &homebrew));

    let source_build = temp.path().join("checkout/target/release/agentscm");
    std::fs::create_dir_all(source_build.parent().unwrap()).unwrap();
    std::fs::write(&source_build, b"source-bin").unwrap();
    assert!(!is_managed_install_exe(&home, &source_build));

    #[cfg(unix)]
    {
        let internal_link = bin_dir.join("agentscm");
        std::os::unix::fs::symlink(installed_file_name("0.14.0"), &internal_link).unwrap();
        assert!(is_managed_install_exe(&home, &internal_link));

        let external_link = bin_dir.join("agentscm-external");
        std::os::unix::fs::symlink(&homebrew, &external_link).unwrap();
        assert!(!is_managed_install_exe(&home, &external_link));
    }
}

#[tokio::test]
async fn env_opt_out_skips_auto_checks_while_force_bypasses_disabled_and_interval() {
    use std::sync::atomic::Ordering;

    assert!(env_disabled_from(Some("1")));
    for allowed in [None, Some(""), Some("0"), Some("true"), Some("false")] {
        assert!(!env_disabled_from(allowed), "{allowed:?}");
    }

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    ensure_bin_dir(&bin_dir).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let managed_exe = bin_dir.join(installed_file_name("0.13.0"));
    std::fs::write(&managed_exe, b"v0.13.0").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(installed_file_name("0.13.0"), bin_dir.join(binary::LINK)).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&managed_exe, bin_dir.join(binary::LINK)).unwrap();

    let outside_exe = temp.path().join("outside-agentscm");
    std::fs::write(&outside_exe, b"outside").unwrap();

    let key = test_signing_key(55);
    let target = "x86_64-unknown-linux-musl";
    let asset = asset_name(target);
    let new_bytes = b"verified-0.14.0".to_vec();
    let digest = sha_hex(&new_bytes);
    let sums = format!("{digest}  {asset}\n").into_bytes();
    let sig = sign_sums(&key, "0.14.0", &sums);

    let asset_for_srv = asset.clone();
    let bytes_for_srv = new_bytes.clone();
    let (base, seen, stop) = spawn_loopback_server(move |path| match path {
        "/releases/latest" => (
            302,
            vec![("Location".into(), "/releases/tag/v0.14.0".into())],
            Vec::new(),
        ),
        "/releases/download/v0.14.0/SHA256SUMS" => (200, Vec::new(), sums.clone()),
        "/releases/download/v0.14.0/SHA256SUMS.sig" => (200, Vec::new(), sig.clone()),
        p if p == format!("/releases/download/v0.14.0/{asset_for_srv}") => {
            (200, Vec::new(), bytes_for_srv.clone())
        }
        _ => (404, Vec::new(), Vec::new()),
    });

    let source = Source {
        base_url: &base,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some(target),
        allow_http_loopback: true,
    };
    let now = 1_800_000_000;

    // Unmanaged executable is skipped even when forced.
    let unmanaged = check_and_install_with_options(
        &home,
        &config,
        &source,
        now,
        &BTreeSet::new(),
        false,
        CheckOptions {
            force: true,
            interval_secs: CLI_CHECK_INTERVAL_SECS,
            current_exe: Some(&outside_exe),
            env_disabled: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(unmanaged, CheckOutcome::SkippedUnmanagedInstall);
    assert!(seen.lock().unwrap().is_empty());

    // AGENTSCM_NO_AUTO_UPDATE=1 skips automatic checks without network I/O.
    let env_skipped = check_and_install_with_options(
        &home,
        &config,
        &source,
        now,
        &BTreeSet::new(),
        false,
        CheckOptions {
            force: false,
            interval_secs: CLI_CHECK_INTERVAL_SECS,
            current_exe: Some(&managed_exe),
            env_disabled: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(env_skipped, CheckOutcome::Disabled);
    assert!(seen.lock().unwrap().is_empty());

    // Persist disabled state AND a fresh last_checked_at timestamp; force: true bypasses all three.
    save_state(
        &config,
        &State {
            enabled: false,
            last_checked_at: Some(now - 5),
            ..State::default()
        },
    )
    .unwrap();

    let forced = check_and_install_with_options(
        &home,
        &config,
        &source,
        now,
        &BTreeSet::new(),
        false,
        CheckOptions {
            force: true,
            interval_secs: CLI_CHECK_INTERVAL_SECS,
            current_exe: Some(&managed_exe),
            env_disabled: true,
        },
    )
    .await
    .unwrap();
    match forced {
        CheckOutcome::Updated {
            version, sha256, ..
        } => {
            assert_eq!(version, "0.14.0");
            assert_eq!(sha256, digest);
        }
        other => panic!("expected forced Updated, got {other:?}"),
    }
    assert_eq!(
        std::fs::read(bin_dir.join(binary::LINK)).unwrap(),
        new_bytes
    );
    // Persistent enabled=false preference is preserved after an explicit forced update.
    assert!(!load_state(&config).unwrap().enabled);

    stop.store(true, Ordering::Relaxed);
}

#[test]
fn windows_copy_version_detection_link_ahead_and_locked_exe_swap_behave_safely() {
    assert!(is_locked_exe_error(&std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "denied"
    )));
    for code in [5, 32, 33] {
        assert!(
            is_locked_exe_error(&std::io::Error::from_raw_os_error(code)),
            "code {code}"
        );
    }
    assert!(!is_locked_exe_error(&std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "missing"
    )));

    let temp = tempfile::tempdir().unwrap();
    let bin_dir = temp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let latest = semver::Version::parse("0.14.0").unwrap();

    // Missing agentscm.exe -> not ahead, no copy version.
    assert_eq!(installed_copy_version_in(&bin_dir, "agentscm.exe"), None);
    assert!(!install_copy_is_ahead_in(&bin_dir, "agentscm.exe", &latest).unwrap());

    // Directory at agentscm.exe -> error.
    std::fs::create_dir(bin_dir.join("agentscm.exe")).unwrap();
    assert!(install_copy_is_ahead_in(&bin_dir, "agentscm.exe", &latest).is_err());
    assert!(swap_install_copy_in(&bin_dir, "agentscm.exe", "agentscm-0.14.0.exe").is_err());
    std::fs::remove_dir(bin_dir.join("agentscm.exe")).unwrap();

    // Unknown hand-placed agentscm.exe -> None version, treated as link_ahead.
    std::fs::write(bin_dir.join("agentscm.exe"), b"hand-placed-custom").unwrap();
    std::fs::write(bin_dir.join("agentscm-0.13.0.exe"), b"v0.13.0").unwrap();
    // Ignore .old and .tmp- siblings even with identical bytes.
    std::fs::write(
        bin_dir.join("agentscm-previous.exe.old"),
        b"hand-placed-custom",
    )
    .unwrap();
    std::fs::write(
        bin_dir.join("agentscm-0.13.0.exe.tmp-99"),
        b"hand-placed-custom",
    )
    .unwrap();
    assert_eq!(installed_copy_version_in(&bin_dir, "agentscm.exe"), None);
    assert!(install_copy_is_ahead_in(&bin_dir, "agentscm.exe", &latest).unwrap());

    // +dev copy -> link_ahead.
    std::fs::write(bin_dir.join("agentscm-0.13.0+dev.exe"), b"dev-bytes").unwrap();
    std::fs::write(bin_dir.join("agentscm.exe"), b"dev-bytes").unwrap();
    assert_eq!(
        installed_copy_version_in(&bin_dir, "agentscm.exe").as_deref(),
        Some("0.13.0+dev")
    );
    assert!(install_copy_is_ahead_in(&bin_dir, "agentscm.exe", &latest).unwrap());

    // Newer SemVer copy -> link_ahead.
    std::fs::write(bin_dir.join("agentscm-0.15.0.exe"), b"v0.15.0").unwrap();
    std::fs::write(bin_dir.join("agentscm.exe"), b"v0.15.0").unwrap();
    assert_eq!(
        installed_copy_version_in(&bin_dir, "agentscm.exe").as_deref(),
        Some("0.15.0")
    );
    assert!(install_copy_is_ahead_in(&bin_dir, "agentscm.exe", &latest).unwrap());

    // Older SemVer copy -> not ahead.
    std::fs::write(bin_dir.join("agentscm.exe"), b"v0.13.0").unwrap();
    assert_eq!(
        installed_copy_version_in(&bin_dir, "agentscm.exe").as_deref(),
        Some("0.13.0")
    );
    assert!(!install_copy_is_ahead_in(&bin_dir, "agentscm.exe", &latest).unwrap());

    // Tie-break identical bytes in favor of highest SemVer.
    std::fs::write(bin_dir.join("agentscm-0.13.1.exe"), b"v0.13.0").unwrap();
    assert_eq!(
        installed_copy_version_in(&bin_dir, "agentscm.exe").as_deref(),
        Some("0.13.1")
    );

    // 1. Direct replace succeeds.
    let swap_dir = temp.path().join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("agentscm.exe"), b"old-0.13.0").unwrap();
    std::fs::write(swap_dir.join("agentscm-0.14.0.exe"), b"new-0.14.0").unwrap();
    assert!(swap_install_copy_in(&swap_dir, "agentscm.exe", "agentscm-0.14.0.exe").unwrap());
    assert_eq!(
        std::fs::read(swap_dir.join("agentscm.exe")).unwrap(),
        b"new-0.14.0"
    );

    // 2. Rename-aside via .old when direct overwrite of running agentscm.exe is denied.
    std::fs::write(swap_dir.join("agentscm.exe"), b"old-0.13.0").unwrap();
    let mut attempts = 0usize;
    let swapped_aside = swap_install_copy_with(
        &swap_dir,
        "agentscm.exe",
        "agentscm-0.14.0.exe",
        |from, to| {
            attempts += 1;
            if attempts == 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "running target cannot be overwritten directly",
                ));
            }
            std::fs::rename(from, to)
        },
    )
    .unwrap();
    assert!(swapped_aside);
    assert_eq!(attempts, 3);
    assert_eq!(
        std::fs::read(swap_dir.join("agentscm.exe")).unwrap(),
        b"new-0.14.0"
    );

    // 3. Primary .old aside is locked by an earlier session -> falls back to unique aside name.
    std::fs::write(swap_dir.join("agentscm.exe"), b"old-0.13.0").unwrap();
    let expected_primary_aside = previous_aside_name();
    let mut primary_busy_attempts = 0usize;
    let mut saw_unique_aside = false;
    let swapped_unique_aside = swap_install_copy_with(
        &swap_dir,
        "agentscm.exe",
        "agentscm-0.14.0.exe",
        |from, to| {
            primary_busy_attempts += 1;
            if primary_busy_attempts == 1
                && to.file_name().and_then(|n| n.to_str()) == Some("agentscm.exe")
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "running target cannot be overwritten directly",
                ));
            }
            let dest = to.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if dest == expected_primary_aside {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "primary .old aside still held open",
                ));
            }
            if from.file_name().and_then(|n| n.to_str()) == Some("agentscm.exe")
                && is_previous_aside_name(dest)
                && dest != expected_primary_aside
            {
                saw_unique_aside = true;
            }
            std::fs::rename(from, to)
        },
    )
    .unwrap();
    assert!(swapped_unique_aside);
    assert!(saw_unique_aside);
    assert_eq!(primary_busy_attempts, 4);
    assert_eq!(
        std::fs::read(swap_dir.join("agentscm.exe")).unwrap(),
        b"new-0.14.0"
    );

    // 4. Fully locked executable (both direct replace and rename-aside denied) -> Ok(false),
    // retains agentscm-0.14.0.exe, keeps previous agentscm.exe, and leaves zero temp files.
    std::fs::write(swap_dir.join("agentscm.exe"), b"locked-0.13.0").unwrap();
    let locked_result = swap_install_copy_with(
        &swap_dir,
        "agentscm.exe",
        "agentscm-0.14.0.exe",
        |_from, _to| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "executable locked",
            ))
        },
    )
    .unwrap();
    assert!(!locked_result);
    assert_eq!(
        std::fs::read(swap_dir.join("agentscm.exe")).unwrap(),
        b"locked-0.13.0"
    );
    assert_eq!(
        std::fs::read(swap_dir.join("agentscm-0.14.0.exe")).unwrap(),
        b"new-0.14.0"
    );
    let mut remaining: Vec<String> = std::fs::read_dir(&swap_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    remaining.sort();
    assert_eq!(remaining, vec!["agentscm-0.14.0.exe", "agentscm.exe"]);
}

#[test]
fn pending_updated_locked_bypasses_24h_throttle_and_completes_local_swap() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    ensure_bin_dir(&bin_dir).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let v13 = bin_dir.join(installed_file_name("0.13.0"));
    let v14 = bin_dir.join(installed_file_name("0.14.0"));
    std::fs::write(&v13, b"v0.13.0-bytes").unwrap();
    std::fs::write(&v14, b"v0.14.0-staged-bytes").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(installed_file_name("0.13.0"), bin_dir.join(binary::LINK)).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&v13, bin_dir.join(binary::LINK)).unwrap();

    let v14_sha = crate::client_service::executable_hash(&v14).unwrap();
    let now = 1_800_000_000;
    let mut managed_sha256 = std::collections::BTreeMap::new();
    managed_sha256.insert("0.14.0".into(), v14_sha);
    save_state(
        &config,
        &State {
            enabled: true,
            last_checked_at: Some(now - 5),
            last_result: Some("updated_locked".into()),
            latest_seen_version: Some("0.14.0".into()),
            managed_versions: vec!["0.14.0".into()],
            managed_sha256,
            refreshed_version: Some("0.13.0".into()),
            ..State::default()
        },
    )
    .unwrap();

    // Immediately returns CompleteLockedSwap pointing at the staged 0.14.0 binary (not v13 link),
    // bypassing the 24h last_checked_at cooldown.
    assert_eq!(
        plan_background_maintenance(&home, &config, &v13, "0.13.0", now, false, false),
        BackgroundAction::CompleteLockedSwap(v14.clone())
    );
    // Respects env_off, state.enabled = false, and active resident.
    assert_eq!(
        plan_background_maintenance(&home, &config, &v13, "0.13.0", now, true, false),
        BackgroundAction::None
    );
    assert_eq!(
        plan_background_maintenance(&home, &config, &v13, "0.13.0", now, false, true),
        BackgroundAction::None
    );

    // Executing complete_pending_locked_swap_in swaps agentscm(.exe) to 0.14.0 and updates state.
    assert!(complete_pending_locked_swap_in(&home, &config).unwrap());
    assert_eq!(
        crate::client_service::installed_version_in(&home).as_deref(),
        Some("0.14.0")
    );
    let updated_state = load_state(&config).unwrap();
    assert_eq!(updated_state.last_result.as_deref(), Some("updated"));
    assert_eq!(updated_state.last_checked_at, Some(now - 5));

    // Once swapped, subsequent maintenance respects the remaining 24h interval.
    assert_eq!(
        plan_background_maintenance(&home, &config, &v13, "0.13.0", now, false, false),
        BackgroundAction::None
    );

    // Tampered/mismatched staged binary hash never schedules CompleteLockedSwap.
    let mut bad_sha = std::collections::BTreeMap::new();
    bad_sha.insert("0.14.0".into(), "0".repeat(64));
    #[cfg(unix)]
    {
        std::fs::remove_file(bin_dir.join(binary::LINK)).unwrap();
        std::os::unix::fs::symlink(installed_file_name("0.13.0"), bin_dir.join(binary::LINK))
            .unwrap();
    }
    #[cfg(not(unix))]
    std::fs::copy(&v13, bin_dir.join(binary::LINK)).unwrap();
    save_state(
        &config,
        &State {
            enabled: true,
            last_checked_at: Some(now - 5),
            last_result: Some("updated_locked".into()),
            latest_seen_version: Some("0.14.0".into()),
            managed_versions: vec!["0.14.0".into()],
            managed_sha256: bad_sha,
            refreshed_version: Some("0.13.0".into()),
            ..State::default()
        },
    )
    .unwrap();
    assert_eq!(
        plan_background_maintenance(&home, &config, &v13, "0.13.0", now, false, false),
        BackgroundAction::None
    );

    // Prune cleans up leftover agentscm-previous*.old files across PID-suffixed fallbacks too.
    assert!(is_previous_aside_name("agentscm-previous-42-0.exe.old"));
    let stale_old = bin_dir.join("agentscm-previous-999-0.exe.old");
    std::fs::write(&stale_old, b"stale-old").unwrap();
    let _ = prune_managed_binaries_with_live_scan(&home, &config, &BTreeSet::new(), false, |_| {
        Some(BTreeSet::new())
    })
    .unwrap();
    assert!(!stale_old.exists());
}

#[tokio::test]
async fn update_check_lock_prevents_concurrent_double_checks() {
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let held = try_acquire_check_lease(&config, None)
        .unwrap()
        .expect("first check lease acquires");
    assert!(
        try_acquire_check_lease(&config, None).unwrap().is_none(),
        "second non-blocking lease attempt must report busy"
    );

    let key = test_signing_key(66);
    let (base, seen, stop) = spawn_loopback_server(|path| match path {
        "/releases/latest" => (
            302,
            vec![("Location".into(), "/releases/tag/v0.13.0".into())],
            Vec::new(),
        ),
        _ => (404, Vec::new(), Vec::new()),
    });
    let source = Source {
        base_url: &base,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some("x86_64-unknown-linux-musl"),
        allow_http_loopback: true,
    };

    // Non-forced check immediately returns CheckInProgress without network I/O.
    let busy_outcome = check_and_install_with_options(
        &home,
        &config,
        &source,
        1_800_000_000,
        &BTreeSet::new(),
        false,
        CheckOptions {
            force: false,
            interval_secs: CLI_CHECK_INTERVAL_SECS,
            current_exe: None,
            env_disabled: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(busy_outcome, CheckOutcome::CheckInProgress);
    assert!(seen.lock().unwrap().is_empty());

    // Once released, the next check acquires update-check.lock and proceeds.
    drop(held);
    let after_release = check_and_install_with_options(
        &home,
        &config,
        &source,
        1_800_000_000,
        &BTreeSet::new(),
        false,
        CheckOptions {
            force: false,
            interval_secs: CLI_CHECK_INTERVAL_SECS,
            current_exe: None,
            env_disabled: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        after_release,
        CheckOutcome::UpToDate {
            version: "0.13.0".into()
        }
    );
    assert!(!seen.lock().unwrap().is_empty());

    stop.store(true, Ordering::Relaxed);
}

#[test]
fn plan_background_maintenance_respects_guards_throttling_and_first_run_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    ensure_bin_dir(&bin_dir).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let managed_exe = bin_dir.join(installed_file_name("0.13.0"));
    std::fs::write(&managed_exe, b"v0.13.0").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(installed_file_name("0.13.0"), bin_dir.join(binary::LINK)).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&managed_exe, bin_dir.join(binary::LINK)).unwrap();

    let unmanaged_exe = temp.path().join("usr-local-bin-agentscm");
    std::fs::write(&unmanaged_exe, b"unmanaged").unwrap();
    let now = 1_800_000_000;

    // +dev / pre-release builds and unmanaged paths always return None.
    assert_eq!(
        plan_background_maintenance(
            &home,
            &config,
            &managed_exe,
            "0.13.0+dev",
            now,
            false,
            false
        ),
        BackgroundAction::None
    );
    assert_eq!(
        plan_background_maintenance(
            &home,
            &config,
            &managed_exe,
            "0.13.0-rc.1",
            now,
            false,
            false
        ),
        BackgroundAction::None
    );
    assert_eq!(
        plan_background_maintenance(&home, &config, &unmanaged_exe, "0.13.0", now, false, false),
        BackgroundAction::None
    );

    // Active macOS resident skips both CLI background update and refresh.
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, false, true),
        BackgroundAction::None
    );

    // Default state (never checked) triggers UpdateAndRefresh.
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, false, false),
        BackgroundAction::UpdateAndRefresh
    );

    // Mark current version refreshed so we isolate 24h update throttling across all platforms.
    save_state(
        &config,
        &State {
            enabled: true,
            last_checked_at: Some(now - CLI_CHECK_INTERVAL_SECS + 1),
            refreshed_version: Some("0.13.0".into()),
            ..State::default()
        },
    )
    .unwrap();
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, false, false),
        BackgroundAction::None
    );

    // Exactly at 24h boundary -> UpdateAndRefresh.
    save_state(
        &config,
        &State {
            enabled: true,
            last_checked_at: Some(now - CLI_CHECK_INTERVAL_SECS),
            refreshed_version: Some("0.13.0".into()),
            ..State::default()
        },
    )
    .unwrap();
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, false, false),
        BackgroundAction::UpdateAndRefresh
    );

    // env_off == true skips update even when 24h elapsed.
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, true, false),
        BackgroundAction::None
    );

    // state.enabled == false skips update even when 24h elapsed.
    save_state(
        &config,
        &State {
            enabled: false,
            last_checked_at: None,
            refreshed_version: Some("0.13.0".into()),
            ..State::default()
        },
    )
    .unwrap();
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, false, false),
        BackgroundAction::None
    );

    // First-run integration refresh triggers RefreshOnly even when 24h interval has not
    // elapsed, env_off == true, or state.enabled == false, as long as link points to current_exe.
    save_state(
        &config,
        &State {
            enabled: true,
            last_checked_at: Some(now - 30),
            refreshed_version: Some("0.12.0".into()),
            ..State::default()
        },
    )
    .unwrap();
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, false, false),
        BackgroundAction::RefreshOnly
    );
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, true, false),
        BackgroundAction::RefreshOnly
    );

    save_state(
        &config,
        &State {
            enabled: false,
            last_checked_at: None,
            refreshed_version: None,
            ..State::default()
        },
    )
    .unwrap();
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, false, false),
        BackgroundAction::RefreshOnly
    );

    // If resident_active is true, even unrefreshed versions return None.
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, false, true),
        BackgroundAction::None
    );

    // If ~/.agentscm/bin/agentscm(.exe) points to a newer binary than current_exe, an older
    // still-running binary does not trigger RefreshOnly for itself.
    let newer_exe = bin_dir.join(installed_file_name("0.14.0"));
    std::fs::write(&newer_exe, b"v0.14.0").unwrap();
    std::fs::remove_file(bin_dir.join(binary::LINK)).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(installed_file_name("0.14.0"), bin_dir.join(binary::LINK)).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&newer_exe, bin_dir.join(binary::LINK)).unwrap();
    assert_eq!(
        plan_background_maintenance(&home, &config, &managed_exe, "0.13.0", now, true, false),
        BackgroundAction::None
    );
    assert_eq!(
        plan_background_maintenance(&home, &config, &newer_exe, "0.14.0", now, true, false),
        BackgroundAction::RefreshOnly
    );
}

#[test]
fn install_channel_classifies_managed_package_manager_and_unmanaged_paths() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bin_dir = binary::bin_dir(&home);
    std::fs::create_dir_all(&bin_dir).unwrap();

    let managed = bin_dir.join(installed_file_name("0.15.0"));
    std::fs::write(&managed, b"managed").unwrap();
    assert_eq!(install_channel_in(&home, &managed), InstallChannel::Managed);

    // User-home macOS .app bundle and Windows per-user installer paths on disk.
    let user_app = home.join("Applications/AgentSCM.app/Contents/MacOS/agentscm");
    std::fs::create_dir_all(user_app.parent().unwrap()).unwrap();
    std::fs::write(&user_app, b"app-bundle").unwrap();
    assert_eq!(
        install_channel_in(&home, &user_app),
        InstallChannel::PackageManager
    );

    let win_user_msi = home.join("AppData/Local/Programs/AgentSCM/agentscm.exe");
    std::fs::create_dir_all(win_user_msi.parent().unwrap()).unwrap();
    std::fs::write(&win_user_msi, b"win-msi").unwrap();
    assert_eq!(
        install_channel_in(&home, &win_user_msi),
        InstallChannel::PackageManager
    );

    let win_winget_pkg = home.join(
        "AppData/Local/Microsoft/WinGet/Packages/AgentSCM.AgentSCM_8wekyb3d8bbwe/agentscm.exe",
    );
    std::fs::create_dir_all(win_winget_pkg.parent().unwrap()).unwrap();
    std::fs::write(&win_winget_pkg, b"winget").unwrap();
    assert_eq!(
        install_channel_in(&home, &win_winget_pkg),
        InstallChannel::PackageManager
    );

    // System package-manager / native-installer paths across macOS, Linux, and Windows.
    for pkg_path in [
        "/Applications/AgentSCM.app/Contents/MacOS/agentscm",
        "/opt/homebrew/bin/agentscm",
        "/opt/homebrew/Cellar/agentscm/0.15.0/bin/agentscm",
        "/usr/local/bin/agentscm",
        "/usr/local/Cellar/agentscm/0.15.0/bin/agentscm",
        "/home/linuxbrew/.linuxbrew/bin/agentscm",
        "/home/linuxbrew/.linuxbrew/Cellar/agentscm/0.15.0/bin/agentscm",
        "/usr/bin/agentscm",
        r"C:\Program Files\AgentSCM\agentscm.exe",
        r"C:\Program Files (x86)\AgentSCM\agentscm.exe",
        r"\\?\C:\Program Files\AgentSCM\agentscm.exe",
    ] {
        assert_eq!(
            install_channel_in(&home, Path::new(pkg_path)),
            InstallChannel::PackageManager,
            "{pkg_path}"
        );
    }

    // Source builds, arbitrary paths, and wrong binary names stay Unmanaged.
    let source_build = temp.path().join("checkout/target/release/agentscm");
    std::fs::create_dir_all(source_build.parent().unwrap()).unwrap();
    std::fs::write(&source_build, b"source").unwrap();
    assert_eq!(
        install_channel_in(&home, &source_build),
        InstallChannel::Unmanaged
    );
    assert_eq!(
        install_channel_in(&home, Path::new("/opt/homebrew/bin/other-tool")),
        InstallChannel::Unmanaged
    );
    // ParentDir (`..`) traversal inside a package-manager prefix is always rejected.
    for traversal in [
        "/opt/homebrew/Cellar/agentscm/../../tmp/agentscm",
        "/usr/local/Cellar/agentscm/../evil/agentscm",
        r"C:\Program Files\AgentSCM\..\..\Temp\agentscm.exe",
    ] {
        assert_eq!(
            install_channel_in(&home, Path::new(traversal)),
            InstallChannel::Unmanaged,
            "{traversal}"
        );
    }

    // A symlink inside ~/Applications/AgentSCM.app pointing outside or dangling must not spoof PackageManager.
    #[cfg(unix)]
    {
        std::fs::remove_file(&user_app).unwrap();
        std::os::unix::fs::symlink(&source_build, &user_app).unwrap();
        assert_eq!(
            install_channel_in(&home, &user_app),
            InstallChannel::Unmanaged
        );
        std::fs::remove_file(&user_app).unwrap();
        std::os::unix::fs::symlink(temp.path().join("does-not-exist"), &user_app).unwrap();
        assert_eq!(
            install_channel_in(&home, &user_app),
            InstallChannel::Unmanaged
        );
    }
}

#[test]
fn package_manager_installs_plan_refresh_only_and_refresh_without_touching_managed_bin() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let app_exe = home.join("Applications/AgentSCM.app/Contents/MacOS/agentscm");
    std::fs::create_dir_all(app_exe.parent().unwrap()).unwrap();
    std::fs::write(&app_exe, b"app-v0.16.0").unwrap();

    let win_exe = home.join("AppData/Local/Programs/AgentSCM/agentscm.exe");
    std::fs::create_dir_all(win_exe.parent().unwrap()).unwrap();
    std::fs::write(&win_exe, b"win-v0.16.0").unwrap();

    let now = 1_800_000_000;

    // Never checked before, no ~/.agentscm/bin -> RefreshOnly (never UpdateAndRefresh!).
    for exe in [&app_exe, &win_exe] {
        assert_eq!(
            plan_background_maintenance(&home, &config, exe, "0.16.0", now, false, false),
            BackgroundAction::RefreshOnly
        );
        // RefreshOnly still triggers even when auto-update is disabled via env or state.
        assert_eq!(
            plan_background_maintenance(&home, &config, exe, "0.16.0", now, true, false),
            BackgroundAction::RefreshOnly
        );
        // Active resident or dev version still skips background CLI maintenance.
        assert_eq!(
            plan_background_maintenance(&home, &config, exe, "0.16.0", now, false, true),
            BackgroundAction::None
        );
        assert_eq!(
            plan_background_maintenance(&home, &config, exe, "0.16.0+dev", now, false, false),
            BackgroundAction::None
        );
    }

    // Even if auto-update is disabled in state, RefreshOnly still runs once per upgraded version.
    save_state(
        &config,
        &State {
            enabled: false,
            last_checked_at: None,
            refreshed_version: Some("0.15.0".into()),
            ..State::default()
        },
    )
    .unwrap();
    assert_eq!(
        plan_background_maintenance(&home, &config, &app_exe, "0.16.0", now, false, false),
        BackgroundAction::RefreshOnly
    );

    // Refreshing integrations uses the .app program path directly and never creates ~/.agentscm/bin.
    let program = refresh_program_for(&home, &app_exe).expect("app bundle program");
    assert_eq!(
        program.canonicalize().unwrap(),
        app_exe.canonicalize().unwrap()
    );
    std::fs::create_dir_all(config.join("agentscm")).unwrap();
    std::fs::write(
        config.join("agentscm/quickstart.json"),
        r#"{"agents":["claude"]}"#,
    )
    .unwrap();
    let mut refreshed_agents = Vec::new();
    let ran = refresh_integrations_with(&home, &config, &program, "0.16.0", |agent, prog| {
        refreshed_agents.push((agent.name().to_owned(), prog.to_path_buf()));
        Ok(())
    })
    .unwrap();
    assert!(ran);
    assert!(
        refreshed_agents
            .iter()
            .any(|(agent, prog)| agent == "claude" && prog == &program)
    );
    assert!(refreshed_agents.iter().all(|(_, prog)| prog == &program));
    assert_eq!(
        load_state(&config).unwrap().refreshed_version.as_deref(),
        Some("0.16.0")
    );
    assert!(!binary::bin_dir(&home).exists());

    // Once refreshed_version == 0.16.0, subsequent maintenance returns None.
    assert_eq!(
        plan_background_maintenance(&home, &config, &app_exe, "0.16.0", now, false, false),
        BackgroundAction::None
    );
}

#[derive(clap::Parser)]
struct ClientHarness {
    #[command(subcommand)]
    command: crate::ClientCommand,
}

#[test]
fn triggers_background_maintenance_excludes_hooks_installers_and_internal_workers() {
    use clap::Parser;

    std::thread::Builder::new()
        .stack_size(4 * 1024 * 1024)
        .spawn(|| {
            let triggers = |args: &[&str]| {
                let parsed = ClientHarness::try_parse_from(args)
                    .unwrap_or_else(|err| panic!("failed to parse {args:?}: {err}"));
                crate::triggers_background_maintenance(&parsed.command)
            };

            for excluded in [
                &["agentscm", "hook", "claude", "--client-connection"][..],
                &["agentscm", "hook-wait", "claude"],
                &["agentscm", "update"],
                &["agentscm", "update", "--background"],
                &["agentscm", "update", "--refresh-only"],
                &["agentscm", "update", "--complete-swap"],
                &["agentscm", "quickstart"],
                &["agentscm", "uninstall"],
                &["agentscm", "intent"],
                &["agentscm", "tray"],
                &["agentscm", "package-native", "bundle.tar.gz"],
                &["agentscm", "client", "service", "status"],
                &["agentscm", "client", "service", "auto-update", "off"],
                &["agentscm", "client", "remove"],
                &["agentscm", "client", "run"],
                &["agentscm", "client", "renew"],
                &["agentscm", "client", "auto-connect"],
                &["agentscm", "cloud", "init"],
                &["agentscm", "telemetry", "send"],
                &["agentscm", "telemetry", "off"],
            ] {
                assert!(!triggers(excluded), "expected false for {excluded:?}");
            }

            #[cfg(unix)]
            for unix_excluded in [
                &["agentscm", "feedback"][..],
                &["agentscm", "client", "setup", "--agent", "claude"],
                &["agentscm", "client-plugin"],
                &["agentscm", "client-plugin", "--install"],
            ] {
                assert!(
                    !triggers(unix_excluded),
                    "expected false for {unix_excluded:?}"
                );
            }

            for included in [
                &["agentscm", "client", "mcp"][..],
                &["agentscm", "client", "status"],
                &["agentscm", "client", "list"],
                &["agentscm", "client", "check"],
                &["agentscm", "cloud", "hook-snippet"],
                &["agentscm", "work", "status"],
                &["agentscm", "why", "HEAD"],
                &["agentscm", "telemetry", "status"],
                &["agentscm", "telemetry", "on"],
            ] {
                assert!(triggers(included), "expected true for {included:?}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
