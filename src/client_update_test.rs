use super::engine::*;
use super::*;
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

fn spawn_test_server(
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
fn compiled_verifying_key_parses_and_skips_dev_or_commit_versions() {
    assert!(compiled_verifying_key().is_ok());
    assert!(parse_plain_stable_semver("0.13.0").is_some());
    for dev in [
        "0.13.0+abc123def456",
        "0.13.0+dev",
        "0.13.0-dev",
        "0.13.0-alpha.1",
        "0.13",
    ] {
        assert!(parse_plain_stable_semver(dev).is_none(), "{dev}");
    }
}

#[test]
fn verifies_domain_separated_ed25519_signatures_and_rejects_tampering() {
    let key = test_signing_key(7);
    let vk = key.verifying_key();
    let sums = format!(
        "{}  agentscm-aarch64-apple-darwin\n",
        sha_hex(b"release-binary")
    );
    let sig = sign_sums(&key, "0.14.0", sums.as_bytes());
    verify_sha256sums_signature(&vk, "0.14.0", sums.as_bytes(), &sig).unwrap();

    // Version replay across tags is rejected.
    assert!(verify_sha256sums_signature(&vk, "0.14.1", sums.as_bytes(), &sig).is_err());

    // Tampered sums are rejected.
    let altered = sums.replacen("aarch64", "x86_64", 1);
    assert_ne!(altered, sums);
    assert!(verify_sha256sums_signature(&vk, "0.14.0", altered.as_bytes(), &sig).is_err());

    // Wrong key is rejected.
    let other_vk = test_signing_key(8).verifying_key();
    assert!(verify_sha256sums_signature(&other_vk, "0.14.0", sums.as_bytes(), &sig).is_err());

    // Malformed signature hex is rejected.
    assert!(verify_sha256sums_signature(&vk, "0.14.0", sums.as_bytes(), b"bad\n").is_err());
}

#[test]
fn strict_sha256sums_grammar_rejects_malformed_or_duplicate_lines() {
    let digest = sha_hex(b"hello");
    let valid = format!(
        "{digest}  agentscm-aarch64-apple-darwin\n{digest}  agentscm-x86_64-pc-windows-msvc.exe\n"
    );
    assert_eq!(
        parse_sha256sums(&valid, "agentscm-aarch64-apple-darwin").unwrap(),
        digest
    );
    assert_eq!(
        parse_sha256sums(&valid, "agentscm-x86_64-pc-windows-msvc.exe").unwrap(),
        digest
    );

    for bad in [
        "",
        "\n",
        &format!("{}  agentscm-aarch64-apple-darwin\n", digest.to_uppercase()),
        &format!("{digest} agentscm-aarch64-apple-darwin\n"),
        &format!("{digest}  ../agentscm-aarch64-apple-darwin\n"),
        &format!("{digest}  other-binary\n"),
        &format!("{digest}  agentscm-aarch64-apple-darwin\n\n"),
        &format!("{digest}  agentscm-aarch64-apple-darwin\r\n"),
        &format!(
            "{digest}  agentscm-aarch64-apple-darwin\n{digest}  agentscm-aarch64-apple-darwin\n"
        ),
    ] {
        assert!(
            parse_sha256sums(bad, "agentscm-aarch64-apple-darwin").is_err(),
            "accepted invalid SHA256SUMS: {bad:?}"
        );
    }
    assert!(parse_sha256sums(&valid, "agentscm-x86_64-unknown-linux-musl").is_err());
}

#[tokio::test]
async fn updates_verified_release_via_redirects_with_bare_user_agent_and_rejects_tampered() {
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let key = test_signing_key(42);
    let binary_bytes = b"#!/bin/sh\necho synthetic-0.14.0\n".to_vec();
    let asset = asset_name("aarch64-apple-darwin");
    let digest = sha_hex(&binary_bytes);
    let sums = format!("{digest}  {asset}\n").into_bytes();
    let sig = sign_sums(&key, "0.14.0", &sums);

    let asset_cloned = asset.clone();
    let binary_cloned = binary_bytes.clone();
    let sums_cloned = sums.clone();
    let sig_cloned = sig.clone();
    let (base, seen, stop) = spawn_test_server(move |path| match path {
        "/releases/latest" => (
            302,
            vec![("Location".into(), "/releases/tag/v0.14.0".into())],
            Vec::new(),
        ),
        "/releases/download/v0.14.0/SHA256SUMS" => (200, Vec::new(), sums_cloned.clone()),
        "/releases/download/v0.14.0/SHA256SUMS.sig" => (200, Vec::new(), sig_cloned.clone()),
        p if p == format!("/releases/download/v0.14.0/{asset_cloned}") => (
            302,
            vec![("Location".into(), "/cdn/asset-bin".into())],
            Vec::new(),
        ),
        "/cdn/asset-bin" => (200, Vec::new(), binary_cloned.clone()),
        _ => (404, Vec::new(), Vec::new()),
    });

    let source = Source {
        base_url: &base,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some("aarch64-apple-darwin"),
        allow_http_loopback: true,
    };
    let outcome = check_and_install_with(
        &home,
        &config,
        &source,
        1_800_000_000,
        &BTreeSet::new(),
        false,
    )
    .await
    .unwrap();

    match outcome {
        CheckOutcome::Updated {
            version,
            executable,
            sha256,
        } => {
            assert_eq!(version, "0.14.0");
            assert_eq!(sha256, digest);
            assert_eq!(std::fs::read(&executable).unwrap(), binary_bytes);
        }
        other => panic!("expected Updated, got {other:?}"),
    }

    let bin_dir = binary::bin_dir(&home);
    assert_eq!(
        std::fs::read(bin_dir.join(binary::LINK)).unwrap(),
        binary_bytes
    );
    let view = load_state(&config).unwrap();
    assert!(view.enabled);
    assert_eq!(view.latest_seen_version.as_deref(), Some("0.14.0"));
    assert_eq!(view.managed_versions, vec!["0.14.0"]);
    assert_eq!(view.last_result.as_deref(), Some("updated"));

    // Verify zero OS/version/telemetry headers on every HTTP request.
    let requests = seen.lock().unwrap().clone();
    assert!(!requests.is_empty());
    for req in &requests {
        assert!(
            req.lines()
                .any(|line| line.eq_ignore_ascii_case("user-agent: agentscm")),
            "expected bare User-Agent header in:\n{req}"
        );
        for header in req.lines().skip(1) {
            assert!(!header.contains("0.13.0"), "{req}");
            assert!(!header.contains("aarch64"), "{req}");
        }
    }

    // Subsequent call within 6h skips network.
    let count_before = seen.lock().unwrap().len();
    let again = check_and_install_with(
        &home,
        &config,
        &source,
        1_800_000_100,
        &BTreeSet::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(again, CheckOutcome::IntervalNotElapsed);
    assert_eq!(seen.lock().unwrap().len(), count_before);

    stop.store(true, Ordering::Relaxed);
}

#[tokio::test]
async fn bad_checksum_cleans_up_temp_files_without_swapping_symlink() {
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(bin_dir.join(installed_file_name("0.13.0")), b"old").unwrap();
    std::os::unix::fs::symlink(installed_file_name("0.13.0"), bin_dir.join(binary::LINK)).unwrap();

    let key = test_signing_key(9);
    let asset = asset_name("aarch64-apple-darwin");
    let sums = format!("{}  {asset}\n", sha_hex(b"expected-bytes")).into_bytes();
    let sig = sign_sums(&key, "0.14.0", &sums);
    let (base, _seen, stop) = spawn_test_server(move |path| match path {
        "/releases/latest" => (
            302,
            vec![("Location".into(), "/releases/tag/v0.14.0".into())],
            Vec::new(),
        ),
        "/releases/download/v0.14.0/SHA256SUMS" => (200, Vec::new(), sums.clone()),
        "/releases/download/v0.14.0/SHA256SUMS.sig" => (200, Vec::new(), sig.clone()),
        p if p == format!("/releases/download/v0.14.0/{asset}") => {
            (200, Vec::new(), b"WRONG-BYTES".to_vec())
        }
        _ => (404, Vec::new(), Vec::new()),
    });

    let source = Source {
        base_url: &base,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some("aarch64-apple-darwin"),
        allow_http_loopback: true,
    };
    let err = check_and_install_with(
        &home,
        &config,
        &source,
        1_800_000_000,
        &BTreeSet::new(),
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    assert!(!bin_dir.join(installed_file_name("0.14.0")).exists());
    assert_eq!(std::fs::read(bin_dir.join(binary::LINK)).unwrap(), b"old");
    // No lingering temp download files.
    let mut left: Vec<_> = std::fs::read_dir(&bin_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        vec![binary::LINK.to_owned(), installed_file_name("0.13.0")]
    );

    let view = load_state(&config).unwrap();
    assert_eq!(view.last_result.as_deref(), Some("error"));
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn ledger_only_pruning_keeps_two_newest_protected_and_unmanaged_binaries() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    ensure_bin_dir(&bin_dir).unwrap();
    for name in [
        installed_file_name("0.9.5"),
        installed_file_name("0.10.0"),
        installed_file_name("0.11.0"),
        installed_file_name("0.12.0"),
        installed_file_name("0.13.0"),
        installed_file_name("0.14.0"),
        installed_file_name("0.9.0"),
        installed_file_name("0.14.0+deadbeef1234"),
        "custom-tool".to_owned(),
    ] {
        std::fs::write(bin_dir.join(name), b"bin").unwrap();
    }
    std::os::unix::fs::symlink(installed_file_name("0.14.0"), bin_dir.join(binary::LINK)).unwrap();

    // Protect 0.9.5 via quickstart.json native_hub.executable.
    std::fs::create_dir_all(config.join("agentscm")).unwrap();
    let native_hub_exe = bin_dir.join(installed_file_name("0.9.5"));
    let manifest = serde_json::json!({
        "native_hub": {
            "label": "dev.agentscm.fixture",
            "plist": home.join("Library/LaunchAgents/dev.agentscm.fixture.plist"),
            "config_dir": config.join("agentscm-hub"),
            "data_dir": config.join("agentscm-hub-data"),
            "executable": native_hub_exe,
            "executable_sha256": sha_hex(b"bin"),
            "plist_sha256": "0".repeat(64),
            "port": 7332,
            "project": "fixture"
        }
    });
    std::fs::write(
        config.join("agentscm/quickstart.json"),
        manifest.to_string(),
    )
    .unwrap();

    let state = State {
        schema: SCHEMA,
        enabled: true,
        managed_versions: vec![
            "0.9.5".into(),
            "0.10.0".into(),
            "0.11.0".into(),
            "0.12.0".into(),
            "0.13.0".into(),
            "0.14.0".into(),
        ],
        ..State::default()
    };
    save_state(&config, &state).unwrap();

    let mut protected = BTreeSet::new();
    protected.insert(bin_dir.join(installed_file_name("0.11.0")));

    // While a client_service handoff pending.json exists, pruning skips.
    assert!(
        prune_managed_binaries_with(&home, &config, &protected, true)
            .unwrap()
            .is_empty()
    );
    assert!(bin_dir.join(installed_file_name("0.10.0")).exists());

    let mut removed = prune_managed_binaries_with(&home, &config, &protected, false).unwrap();
    removed.sort();
    assert_eq!(removed, vec!["0.10.0", "0.12.0"]);

    // Retained: current + previous (0.14.0, 0.13.0), protected (0.11.0, native_hub 0.9.5), manual (0.9.0, custom-tool), dev build.
    for retained in [
        installed_file_name("0.9.5"),
        installed_file_name("0.11.0"),
        installed_file_name("0.13.0"),
        installed_file_name("0.14.0"),
        installed_file_name("0.9.0"),
        installed_file_name("0.14.0+deadbeef1234"),
        "custom-tool".to_owned(),
    ] {
        assert!(bin_dir.join(&retained).exists(), "missing {retained}");
    }
    assert!(!bin_dir.join(installed_file_name("0.10.0")).exists());
    assert!(!bin_dir.join(installed_file_name("0.12.0")).exists());

    let updated = load_state(&config).unwrap();
    assert_eq!(
        updated.managed_versions,
        vec!["0.9.5", "0.11.0", "0.13.0", "0.14.0"]
    );
}

#[test]
fn opt_out_preference_persists_with_private_permissions() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    save_state(
        &config,
        &State {
            managed_versions: vec!["0.13.0".into()],
            ..State::default()
        },
    )
    .unwrap();
    let disabled = set_enabled(&config, false).unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.managed_versions, vec!["0.13.0"]);
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(state_path(&config))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let reenabled = set_enabled(&config, true).unwrap();
    assert!(reenabled.enabled);
    assert_eq!(reenabled.managed_versions, vec!["0.13.0"]);
}

#[test]
fn node_release_signer_matches_rust_verifier() {
    let temp = tempfile::tempdir().unwrap();
    let sums_path = temp.path().join("SHA256SUMS");
    let sig_path = temp.path().join("SHA256SUMS.sig");
    let pub_rs_path = temp.path().join("client_update.rs");
    let sums = format!("{}  agentscm-aarch64-apple-darwin\n", sha_hex(b"sample"));
    std::fs::write(&sums_path, &sums).unwrap();

    // Generate an ephemeral PKCS#8 Ed25519 key in Node, sign SHA256SUMS with sign-release-sums.js,
    // and verify the signature directly with Rust's verify_sha256sums_signature.
    let engine_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let script_path = engine_dir.join(".github/sign-release-sums.js");
    let output = std::process::Command::new("node")
        .args([
            "-e",
            r#"const fs=require("node:fs"),c=require("node:crypto"),cp=require("node:child_process");
            const {publicKey,privateKey}=c.generateKeyPairSync("ed25519");
            const pubHex=publicKey.export({type:"spki",format:"der"}).subarray(-32).toString("hex");
            fs.writeFileSync(process.argv[2], `pub(crate) const RELEASE_PUBLIC_KEY_HEX: &str =\n    "${pubHex}";\n`);
            const pem=privateKey.export({type:"pkcs8",format:"pem"});
            cp.execFileSync("node",[process.argv[1],"--sums",process.argv[3],"--out",process.argv[4],"--pub-source",process.argv[2]],{
              env:{...process.env,VERSION:"0.14.2",RELEASE_SIGNING_KEY:pem},stdio:"inherit"
            });
            process.stdout.write(pubHex);"#,
            script_path.to_str().unwrap(),
            pub_rs_path.to_str().unwrap(),
            sums_path.to_str().unwrap(),
            sig_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pub_hex = String::from_utf8(output.stdout).unwrap();
    let vk = parse_verifying_key_hex(pub_hex.trim()).unwrap();
    let sig_bytes = std::fs::read(&sig_path).unwrap();
    verify_sha256sums_signature(&vk, "0.14.2", sums.as_bytes(), &sig_bytes).unwrap();

    // Confirm sign-release-sums.js locates the formatted RELEASE_PUBLIC_KEY_HEX in real client_update.rs.
    let engine_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let real_update_rs = engine_dir.join("src/client_update.rs");
    let check_real = std::process::Command::new("node")
        .args([
            script_path.to_str().unwrap(),
            "--sums",
            sums_path.to_str().unwrap(),
            "--out",
            sig_path.to_str().unwrap(),
            "--pub-source",
            real_update_rs.to_str().unwrap(),
        ])
        .env("VERSION", "0.14.2")
        .env(
            "RELEASE_SIGNING_KEY",
            "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n-----END PRIVATE KEY-----\n",
        )
        .output()
        .unwrap();
    assert!(!check_real.status.success());
    let stderr = String::from_utf8_lossy(&check_real.stderr);
    assert!(
        stderr.contains(RELEASE_PUBLIC_KEY_HEX),
        "sign-release-sums.js did not match real client_update.rs key constant: {stderr}"
    );
}

#[test]
fn production_source_and_error_recording_stay_hardened() {
    let src = production_source().unwrap();
    assert_eq!(src.base_url, RELEASE_BASE_URL);
    assert!(!src.allow_http_loopback);
    assert_eq!(
        src.target,
        release_target_for(std::env::consts::OS, std::env::consts::ARCH)
    );

    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    record_result_in(&config, "handoff_failed", Some("line1\nline2\tcontrol"));
    let view = load_state(&config).unwrap();
    assert_eq!(view.last_result.as_deref(), Some("handoff_failed"));
    assert_eq!(view.last_error.as_deref(), Some("line1 line2 control"));
}

#[tokio::test]
async fn pre_existing_verified_binary_reuses_without_downloading_or_adding_to_ledger() {
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    ensure_bin_dir(&bin_dir).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let manual_bytes = b"#!/bin/sh\necho manual-0.14.0\n".to_vec();
    std::fs::write(bin_dir.join(installed_file_name("0.14.0")), &manual_bytes).unwrap();
    let key = test_signing_key(12);
    let asset = asset_name("aarch64-apple-darwin");
    let digest = sha_hex(&manual_bytes);
    let sums = format!("{digest}  {asset}\n").into_bytes();
    let sig = sign_sums(&key, "0.14.0", &sums);

    let (base, seen, stop) = spawn_test_server(move |path| match path {
        "/releases/latest" => (
            302,
            vec![("Location".into(), "/releases/tag/v0.14.0".into())],
            Vec::new(),
        ),
        "/releases/download/v0.14.0/SHA256SUMS" => (200, Vec::new(), sums.clone()),
        "/releases/download/v0.14.0/SHA256SUMS.sig" => (200, Vec::new(), sig.clone()),
        _ => (
            500,
            Vec::new(),
            b"binary route must not be fetched".to_vec(),
        ),
    });

    let source = Source {
        base_url: &base,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some("aarch64-apple-darwin"),
        allow_http_loopback: true,
    };
    let outcome = check_and_install_with(
        &home,
        &config,
        &source,
        1_800_000_000,
        &BTreeSet::new(),
        false,
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, CheckOutcome::Updated { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read(bin_dir.join(binary::LINK)).unwrap(),
        manual_bytes
    );
    assert!(
        load_state(&config).unwrap().managed_versions.is_empty(),
        "pre-existing unmanaged binary must stay outside managed_versions ledger"
    );
    let reqs = seen.lock().unwrap();
    assert!(!reqs.iter().any(|r| r.contains(&asset)), "{reqs:?}");
    stop.store(true, Ordering::Relaxed);
}

#[tokio::test]
async fn never_moves_the_install_link_backwards_or_off_a_dev_build() {
    use std::sync::atomic::Ordering;

    for linked in ["0.15.0", "0.15.0-dev+abc123"] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let config = temp.path().join("config");
        let bin_dir = binary::bin_dir(&home);
        ensure_bin_dir(&bin_dir).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(bin_dir.join(installed_file_name(linked)), b"linked").unwrap();
        std::os::unix::fs::symlink(installed_file_name(linked), bin_dir.join(binary::LINK))
            .unwrap();

        let key = test_signing_key(13);
        let (base, seen, stop) = spawn_test_server(|path| match path {
            "/releases/latest" => (
                302,
                vec![("Location".into(), "/releases/tag/v0.14.0".into())],
                Vec::new(),
            ),
            _ => (500, Vec::new(), b"must not be fetched".to_vec()),
        });
        let source = Source {
            base_url: &base,
            verifying_key: key.verifying_key(),
            current_version: "0.13.0",
            target: Some("aarch64-apple-darwin"),
            allow_http_loopback: true,
        };
        let outcome = check_and_install_with(
            &home,
            &config,
            &source,
            1_800_000_000,
            &BTreeSet::new(),
            false,
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, CheckOutcome::UpToDate { .. }),
            "{linked}: {outcome:?}"
        );
        assert_eq!(
            std::fs::read_link(bin_dir.join(binary::LINK)).unwrap(),
            Path::new(&installed_file_name(linked))
        );
        assert_eq!(
            load_state(&config).unwrap().last_result.as_deref(),
            Some("link_ahead")
        );
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("SHA256SUMS")),
            "{linked}"
        );
        stop.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn rejects_oversized_sums_and_bad_signature_before_touching_disk() {
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let key = test_signing_key(21);
    let oversized_sums = vec![b'a'; SUMS_MAX_BYTES + 16];
    let (base1, _seen1, stop1) = spawn_test_server(move |path| match path {
        "/releases/latest" => (
            302,
            vec![("Location".into(), "/releases/tag/v0.14.0".into())],
            Vec::new(),
        ),
        "/releases/download/v0.14.0/SHA256SUMS" => (200, Vec::new(), oversized_sums.clone()),
        _ => (404, Vec::new(), Vec::new()),
    });
    let source1 = Source {
        base_url: &base1,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some("aarch64-apple-darwin"),
        allow_http_loopback: true,
    };
    let err1 = check_and_install_with(
        &home,
        &config,
        &source1,
        1_800_000_000,
        &BTreeSet::new(),
        false,
    )
    .await
    .unwrap_err();
    assert!(err1.to_string().contains("byte cap"), "{err1}");
    stop1.store(true, Ordering::Relaxed);

    let asset = asset_name("aarch64-apple-darwin");
    let sums = format!("{}  {asset}\n", sha_hex(b"good")).into_bytes();
    let bad_sig = sign_sums(&test_signing_key(99), "0.14.0", &sums);
    let (base2, _seen2, stop2) = spawn_test_server(move |path| match path {
        "/releases/latest" => (
            302,
            vec![("Location".into(), "/releases/tag/v0.14.0".into())],
            Vec::new(),
        ),
        "/releases/download/v0.14.0/SHA256SUMS" => (200, Vec::new(), sums.clone()),
        "/releases/download/v0.14.0/SHA256SUMS.sig" => (200, Vec::new(), bad_sig.clone()),
        _ => (404, Vec::new(), Vec::new()),
    });
    let source2 = Source {
        base_url: &base2,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some("aarch64-apple-darwin"),
        allow_http_loopback: true,
    };
    let err2 = check_and_install_with(
        &home,
        &config,
        &source2,
        1_800_030_000,
        &BTreeSet::new(),
        false,
    )
    .await
    .unwrap_err();
    assert!(
        err2.to_string().contains("signature verification"),
        "{err2}"
    );
    assert!(!binary::bin_dir(&home).exists());
    stop2.store(true, Ordering::Relaxed);
}

#[test]
fn corrupt_quickstart_manifest_blocks_pruning_conservatively() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    ensure_bin_dir(&bin_dir).unwrap();
    std::fs::create_dir_all(config.join("agentscm")).unwrap();
    std::fs::write(config.join("agentscm/quickstart.json"), "{not json").unwrap();
    for v in ["0.11.0", "0.12.0", "0.13.0"] {
        std::fs::write(bin_dir.join(installed_file_name(v)), b"bin").unwrap();
    }
    save_state(
        &config,
        &State {
            managed_versions: vec!["0.11.0".into(), "0.12.0".into(), "0.13.0".into()],
            ..State::default()
        },
    )
    .unwrap();
    let err = prune_managed_binaries_with(&home, &config, &BTreeSet::new(), false).unwrap_err();
    assert!(err.to_string().contains("corrupt"), "{err}");
    assert!(bin_dir.join(installed_file_name("0.11.0")).exists());
}

#[tokio::test]
async fn non_versioned_or_external_install_links_are_treated_as_link_ahead() {
    use std::sync::atomic::Ordering;

    for target_link in [
        "target/release/agentscm",
        "../dev/agentscm-0.13.0",
        "dangling-custom-binary",
        "/custom/agentscm-0.13.0",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let config = temp.path().join("config");
        let bin_dir = binary::bin_dir(&home);
        ensure_bin_dir(&bin_dir).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::os::unix::fs::symlink(target_link, bin_dir.join(binary::LINK)).unwrap();

        let key = test_signing_key(31);
        let (base, seen, stop) = spawn_test_server(|path| match path {
            "/releases/latest" => (
                302,
                vec![("Location".into(), "/releases/tag/v0.14.0".into())],
                Vec::new(),
            ),
            _ => (500, Vec::new(), b"must not fetch SHA256SUMS".to_vec()),
        });
        let source = Source {
            base_url: &base,
            verifying_key: key.verifying_key(),
            current_version: "0.13.0",
            target: Some("aarch64-apple-darwin"),
            allow_http_loopback: true,
        };
        let outcome = check_and_install_with(
            &home,
            &config,
            &source,
            1_800_000_000,
            &BTreeSet::new(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            CheckOutcome::UpToDate {
                version: "0.14.0".into()
            },
            "{target_link}"
        );
        assert_eq!(
            std::fs::read_link(bin_dir.join(binary::LINK)).unwrap(),
            Path::new(target_link),
            "{target_link}"
        );
        assert_eq!(
            load_state(&config).unwrap().last_result.as_deref(),
            Some("link_ahead"),
            "{target_link}"
        );
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("SHA256SUMS")),
            "{target_link}"
        );
        stop.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn rechecks_install_link_under_lease_before_persisting_download_or_swapping_link() {
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    ensure_bin_dir(&bin_dir).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(bin_dir.join(installed_file_name("0.13.0")), b"v0.13.0").unwrap();
    std::os::unix::fs::symlink(installed_file_name("0.13.0"), bin_dir.join(binary::LINK)).unwrap();

    let key = test_signing_key(32);
    let binary_bytes = b"#!/bin/sh\necho v0.14.0\n".to_vec();
    let asset = asset_name("aarch64-apple-darwin");
    let digest = sha_hex(&binary_bytes);
    let sums = format!("{digest}  {asset}\n").into_bytes();
    let sig = sign_sums(&key, "0.14.0", &sums);

    let bin_dir_for_server = bin_dir.clone();
    let asset_cloned = asset.clone();
    let (base, _seen, stop) = spawn_test_server(move |path| match path {
        "/releases/latest" => (
            302,
            vec![("Location".into(), "/releases/tag/v0.14.0".into())],
            Vec::new(),
        ),
        "/releases/download/v0.14.0/SHA256SUMS" => (200, Vec::new(), sums.clone()),
        "/releases/download/v0.14.0/SHA256SUMS.sig" => (200, Vec::new(), sig.clone()),
        p if p == format!("/releases/download/v0.14.0/{asset_cloned}") => {
            // Simulate concurrent user/dev re-linking bin/agentscm mid-download.
            let link = bin_dir_for_server.join(binary::LINK);
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink("target/release/agentscm", &link).unwrap();
            (200, Vec::new(), binary_bytes.clone())
        }
        _ => (404, Vec::new(), Vec::new()),
    });

    let source = Source {
        base_url: &base,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some("aarch64-apple-darwin"),
        allow_http_loopback: true,
    };
    let outcome = check_and_install_with(
        &home,
        &config,
        &source,
        1_800_000_000,
        &BTreeSet::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        CheckOutcome::UpToDate {
            version: "0.14.0".into()
        }
    );
    assert_eq!(
        std::fs::read_link(bin_dir.join(binary::LINK)).unwrap(),
        Path::new("target/release/agentscm")
    );
    assert!(!bin_dir.join(installed_file_name("0.14.0")).exists());
    let mut entries: Vec<_> = std::fs::read_dir(&bin_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![binary::LINK.to_owned(), installed_file_name("0.13.0")]
    );
    let view = load_state(&config).unwrap();
    assert_eq!(view.last_result.as_deref(), Some("link_ahead"));
    assert!(view.managed_versions.is_empty());
    assert!(view.managed_sha256.is_empty());
    stop.store(true, Ordering::Relaxed);
}

#[tokio::test]
async fn https_only_mode_rejects_plain_http_before_connecting() {
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let key = test_signing_key(33);
    let (base, seen, stop) = spawn_test_server(|_| (200, Vec::new(), Vec::new()));
    let source = Source {
        base_url: &base,
        verifying_key: key.verifying_key(),
        current_version: "0.13.0",
        target: Some("aarch64-apple-darwin"),
        allow_http_loopback: false,
    };
    let err = check_and_install_with(
        &home,
        &config,
        &source,
        1_800_000_000,
        &BTreeSet::new(),
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("release request failed"), "{err}");
    assert!(seen.lock().unwrap().is_empty());
    let view = load_state(&config).unwrap();
    assert_eq!(view.last_result.as_deref(), Some("error"));
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn prune_protects_live_mcp_proxies_fails_closed_without_table_and_preserves_modified_binaries() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let bin_dir = binary::bin_dir(&home);
    ensure_bin_dir(&bin_dir).unwrap();
    std::fs::create_dir_all(&config).unwrap();

    let mut managed_sha256 = std::collections::BTreeMap::new();
    for v in ["0.10.0", "0.11.0", "0.12.0", "0.13.0", "0.14.0"] {
        let bytes = format!("binary-{v}");
        managed_sha256.insert(v.to_owned(), sha_hex(bytes.as_bytes()));
        std::fs::write(bin_dir.join(installed_file_name(v)), bytes.as_bytes()).unwrap();
    }
    // User modifies 0.10.0 on disk after install -> digest disagrees with managed_sha256.
    std::fs::write(bin_dir.join(installed_file_name("0.10.0")), b"user-edited").unwrap();
    std::os::unix::fs::symlink(installed_file_name("0.14.0"), bin_dir.join(binary::LINK)).unwrap();

    save_state(
        &config,
        &State {
            managed_versions: vec![
                "0.10.0".into(),
                "0.11.0".into(),
                "0.12.0".into(),
                "0.13.0".into(),
                "0.14.0".into(),
            ],
            managed_sha256,
            ..State::default()
        },
    )
    .unwrap();

    // Unavailable process table -> conservative error without deleting anything.
    let err =
        prune_managed_binaries_with_live_scan(&home, &config, &BTreeSet::new(), false, |_| None)
            .unwrap_err();
    assert!(
        err.to_string().contains("process table is unavailable"),
        "{err}"
    );
    assert!(bin_dir.join(installed_file_name("0.12.0")).exists());

    // Live `client mcp` proxy running 0.11.0 -> 0.11.0 is preserved, 0.12.0 is deleted,
    // and modified 0.10.0 is left untouched on disk while dropped from the ledger.
    let live_exe = bin_dir.join(installed_file_name("0.11.0"));
    let removed =
        prune_managed_binaries_with_live_scan(&home, &config, &BTreeSet::new(), false, |_| {
            Some(BTreeSet::from([live_exe]))
        })
        .unwrap();
    assert_eq!(removed, vec!["0.12.0"]);
    assert!(!bin_dir.join(installed_file_name("0.12.0")).exists());
    assert!(bin_dir.join(installed_file_name("0.11.0")).exists());
    assert_eq!(
        std::fs::read(bin_dir.join(installed_file_name("0.10.0"))).unwrap(),
        b"user-edited"
    );

    let updated = load_state(&config).unwrap();
    assert_eq!(updated.managed_versions, vec!["0.11.0", "0.13.0", "0.14.0"]);
    assert_eq!(
        updated.managed_sha256.keys().cloned().collect::<Vec<_>>(),
        vec![
            "0.11.0".to_owned(),
            "0.13.0".to_owned(),
            "0.14.0".to_owned()
        ]
    );
}

fn in_isolated_user_env(body: impl FnOnce(&Path, &Path)) {
    const CHILD: &str = "AGENTSCM_TEST_REFRESH_ENV_CHILD";
    if let Some(base) = std::env::var_os(CHILD) {
        let base = Path::new(&base);
        body(&base.join("home"), &base.join("config"));
        return;
    }
    let name = std::any::type_name_of_val(&body)
        .trim_end_matches("::{{closure}}")
        .split_once("::")
        .map(|(_, test)| test.to_owned())
        .expect("test path");
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    let isolated_bin = dir.path().join("bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&isolated_bin).unwrap();
    let path_var = std::env::join_paths([
        isolated_bin.as_path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name.as_str(), "--exact", "--test-threads=1", "--nocapture"])
        .env(CHILD, dir.path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("CODEX_HOME", home.join(".codex"))
        .env("COPILOT_HOME", home.join(".copilot"))
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("PATH", path_var)
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{name} failed in isolated user env:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_fake_codex_marketplace(config: &Path, digest: &str, hooks_json: &[u8]) {
    let market_root = config.join("agentscm/codex-marketplace");
    let hooks_dir = market_root
        .join("versions")
        .join(digest)
        .join("agentscm/hooks");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    std::fs::write(hooks_dir.join("hooks.json"), hooks_json).unwrap();
    std::fs::create_dir_all(market_root.join(".claude-plugin")).unwrap();
    let manifest = serde_json::json!({
        "plugins": [{
            "name": "agentscm",
            "source": format!("./versions/{digest}/agentscm")
        }]
    });
    std::fs::write(
        market_root.join(".claude-plugin/marketplace.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[test]
fn refresh_integrations_unions_manifest_and_user_scope_passes_link_and_is_idempotent() {
    in_isolated_user_env(|home, config| {
        let link = binary::bin_dir(home).join(binary::LINK);
        std::fs::create_dir_all(config.join("agentscm")).unwrap();
        std::fs::write(
            config.join("agentscm/quickstart.json"),
            r#"{"agents":["claude"]}"#,
        )
        .unwrap();

        // Install Cursor user-scope config outside quickstart.json so union picks up both Claude + Cursor.
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        std::fs::write(
            home.join(".cursor/mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "agentscm": {
                        "type": "stdio",
                        "command": link,
                        "args": ["--no-telemetry", "client", "mcp", "--root", "${workspaceFolder}"]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut seen = Vec::new();
        let ran = refresh_integrations_with(home, config, &link, "0.15.0", |agent, program| {
            seen.push((agent.name().to_owned(), program.to_path_buf()));
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert_eq!(
            seen,
            vec![
                ("claude".to_owned(), link.clone()),
                ("cursor".to_owned(), link.clone())
            ]
        );
        assert_eq!(
            load_state(config).unwrap().refreshed_version.as_deref(),
            Some("0.15.0")
        );

        // Calling again with the same version is a lock-free no-op.
        let mut called_again = false;
        let second = refresh_integrations_with(home, config, &link, "0.15.0", |_, _| {
            called_again = true;
            Ok(())
        })
        .unwrap();
        assert!(!second);
        assert!(!called_again);
    });
}

#[test]
fn refresh_integrations_tracks_codex_hooks_digest_preserves_across_versions_and_isolates_errors() {
    in_isolated_user_env(|home, config| {
        let link = binary::bin_dir(home).join(binary::LINK);
        std::fs::create_dir_all(config.join("agentscm")).unwrap();
        std::fs::write(
            config.join("agentscm/quickstart.json"),
            r#"{"agents":["claude","codex"]}"#,
        )
        .unwrap();

        let d1 = "1".repeat(64);
        let d2 = "2".repeat(64);
        let hooks_v1 = br#"{"hooks":{"SessionStart":[]}}"#;
        let hooks_v2 = br#"{"hooks":{"SessionStart":[],"PreToolUse":[]}}"#;
        write_fake_codex_marketplace(config, &d1, hooks_v1);

        // Version 0.15.0: Claude fails, Codex succeeds and mutates hooks.json from v1 -> v2.
        let ran =
            refresh_integrations_with(home, config, &link, "0.15.0", |agent, _| match agent {
                crate::client_setup::Agent::Claude => {
                    Err(Error::Invalid("claude CLI failed\nretry".into()))
                }
                crate::client_setup::Agent::Codex => {
                    write_fake_codex_marketplace(config, &d2, hooks_v2);
                    Ok(())
                }
                _ => Ok(()),
            })
            .unwrap();
        assert!(ran);

        let state = load_state(config).unwrap();
        assert_eq!(
            state.refreshed_version, None,
            "refreshed_version must not advance while any detected agent refresh failed"
        );
        assert_eq!(
            state.codex_hooks_sha256.as_deref(),
            Some(sha_hex(hooks_v2).as_str())
        );
        assert_eq!(state.manual_attention.len(), 2);
        assert!(state.manual_attention.iter().any(|item| {
            item.agent == "claude"
                && item.kind == "refresh_failed"
                && item.summary.contains("claude CLI failed retry")
                && item.action.contains("agentscm client setup --agent claude")
        }));
        assert!(state.manual_attention.iter().any(|item| {
            item.agent == "codex"
                && item.kind == "codex_hooks_changed"
                && item.action.contains("/hooks")
        }));

        // Retrying the SAME version 0.15.0 runs again because refreshed_version was not advanced;
        // once all agents succeed, refreshed_version advances to 0.15.0, stale refresh_failed is
        // cleared, and unacknowledged codex_hooks_changed is preserved!
        let ran_retry =
            refresh_integrations_with(home, config, &link, "0.15.0", |_, _| Ok(())).unwrap();
        assert!(ran_retry);
        let next_state = load_state(config).unwrap();
        assert_eq!(next_state.refreshed_version.as_deref(), Some("0.15.0"));
        assert_eq!(next_state.manual_attention.len(), 1);
        assert_eq!(next_state.manual_attention[0].agent, "codex");
        assert_eq!(next_state.manual_attention[0].kind, "codex_hooks_changed");
        // Now that all agents succeeded on 0.15.0, a subsequent call for 0.15.0 is a no-op.
        let ran_again =
            refresh_integrations_with(home, config, &link, "0.15.0", |_, _| Ok(())).unwrap();
        assert!(!ran_again);

        // Calling clear_codex_hooks_changed_if_verified removes codex_hooks_changed once observed_at >= recorded_at.
        let recorded = next_state.manual_attention[0].recorded_at.unwrap();
        clear_codex_hooks_changed_if_verified(config, recorded - 1);
        assert_eq!(load_state(config).unwrap().manual_attention.len(), 1);
        clear_codex_hooks_changed_if_verified(config, recorded);
        assert!(load_state(config).unwrap().manual_attention.is_empty());
    });
}

#[test]
fn refresh_integrations_waits_for_quickstart_lock_discovers_claude_registry_and_keeps_codex_baseline_on_error()
 {
    in_isolated_user_env(|home, config| {
        let link = binary::bin_dir(home).join(binary::LINK);

        // No quickstart.json agents and claude CLI missing on PATH: installed_plugins.json still discovers Claude.
        let plugins_dir = home.join(".claude/plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("installed_plugins.json"),
            serde_json::json!({
                "version": 2,
                "plugins": {
                    "agentscm@agentscm-claude-client": [{"scope": "user", "version": "0.12.0"}]
                }
            })
            .to_string(),
        )
        .unwrap();

        // Also seed Codex via quickstart.json + marketplace v1 hooks.json.
        std::fs::create_dir_all(config.join("agentscm")).unwrap();
        std::fs::write(
            config.join("agentscm/quickstart.json"),
            r#"{"agents":["codex"]}"#,
        )
        .unwrap();
        let d1 = "1".repeat(64);
        let d2 = "2".repeat(64);
        let hooks_v1 = br#"{"hooks":{"SessionStart":[]}}"#;
        let hooks_v2 = br#"{"hooks":{"SessionStart":[],"PreToolUse":[]}}"#;
        write_fake_codex_marketplace(config, &d1, hooks_v1);

        // Hold quickstart.lock for 250ms while refresh_integrations_with runs -> waits & succeeds,
        // AND Codex mutates marketplace to v2 before failing `codex plugin add`: v1 baseline survives!
        let lease = acquire_lease_in(config).unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(lease);
        });
        let mut seen_agents = Vec::new();
        let ran = refresh_integrations_with(home, config, &link, "0.15.0", |agent, _| {
            seen_agents.push(agent.name().to_owned());
            if agent == crate::client_setup::Agent::Codex {
                write_fake_codex_marketplace(config, &d2, hooks_v2);
                return Err(Error::Invalid("codex plugin add failed".into()));
            }
            Ok(())
        })
        .unwrap();
        holder.join().unwrap();
        assert!(ran);
        assert_eq!(seen_agents, vec!["claude".to_owned(), "codex".to_owned()]);

        let after_failure = load_state(config).unwrap();
        assert_eq!(
            after_failure.codex_hooks_sha256.as_deref(),
            Some(sha_hex(hooks_v1).as_str()),
            "pre-failure v1 baseline must survive partial prepare()+CLI error"
        );
        assert!(
            after_failure
                .manual_attention
                .iter()
                .any(|item| { item.agent == "codex" && item.kind == "refresh_failed" })
        );

        // On the next release where Codex CLI succeeds (marketplace still has v2), baseline v1 != v2
        // triggers codex_hooks_changed!
        let ran_next =
            refresh_integrations_with(home, config, &link, "0.15.1", |_, _| Ok(())).unwrap();
        assert!(ran_next);
        let recovered = load_state(config).unwrap();
        assert_eq!(
            recovered.codex_hooks_sha256.as_deref(),
            Some(sha_hex(hooks_v2).as_str())
        );
        assert!(
            recovered
                .manual_attention
                .iter()
                .any(|item| { item.agent == "codex" && item.kind == "codex_hooks_changed" })
        );
    });
}
