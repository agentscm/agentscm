use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use super::*;

fn write_executable(dir: &Path, name: &str, body: &[u8]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let file = dir.join(name);
    std::fs::write(&file, body).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    file
}

#[test]
fn minimal_system_path_recognizes_launchd_defaults_only() {
    assert!(is_minimal_system_path(None));
    assert!(is_minimal_system_path(Some(OsStr::new(""))));
    assert!(is_minimal_system_path(Some(OsStr::new("/usr/bin:/bin"))));
    assert!(is_minimal_system_path(Some(OsStr::new(
        "/usr/bin:/bin:/usr/sbin:/sbin"
    ))));
    assert!(!is_minimal_system_path(Some(OsStr::new("/tmp/fake-bin"))));
    assert!(!is_minimal_system_path(Some(OsStr::new(
        "/tmp/fake-bin:/usr/bin:/bin"
    ))));
    assert!(!is_minimal_system_path(Some(OsStr::new(
        "/opt/homebrew/bin:/usr/bin:/bin"
    ))));
}

#[test]
fn resolve_cli_command_augments_minimal_path_and_prefers_newest_nvm_node() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let extra = temp.path().join("homebrew/bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();

    let nvm_old = home.join(".nvm/versions/node/v9.0.0/bin");
    let nvm_new = home.join(".nvm/versions/node/v22.9.0/bin");
    write_executable(&nvm_old, "codex", b"#!/bin/sh\n");
    let expected_codex = write_executable(&nvm_new, "codex", b"#!/bin/sh\n");
    let expected_claude = write_executable(&extra, "claude", b"#!/bin/sh\n");

    let (codex_bin, codex_path) = resolve_cli_command_with(
        "codex",
        Some(OsStr::new("/usr/bin:/bin")),
        Some(&home),
        std::slice::from_ref(&extra),
    );
    assert_eq!(codex_bin, expected_codex);
    let split: Vec<PathBuf> = std::env::split_paths(&codex_path.unwrap()).collect();
    assert_eq!(split[0], PathBuf::from("/usr/bin"));
    assert_eq!(split[1], PathBuf::from("/bin"));
    assert!(split.contains(&nvm_new));
    assert!(split.contains(&extra));

    let (claude_bin, claude_path) =
        resolve_cli_command_with("claude", None, Some(&home), std::slice::from_ref(&extra));
    assert_eq!(claude_bin, expected_claude);
    assert!(claude_path.is_some());
}

#[test]
fn resolve_cli_command_leaves_non_minimal_path_isolated_and_skips_writable_fallbacks() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let isolated_bin = temp.path().join("isolated-bin");
    let fallback_bin = home.join(".local/bin");
    let writable_bin = temp.path().join("world-writable");
    std::fs::create_dir_all(&isolated_bin).unwrap();
    std::fs::set_permissions(&isolated_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_executable(&fallback_bin, "codex", b"#!/bin/sh\n");
    write_executable(&writable_bin, "claude", b"#!/bin/sh\n");
    std::fs::set_permissions(&writable_bin, std::fs::Permissions::from_mode(0o777)).unwrap();

    // Non-minimal PATH (e.g. test harness isolation) never searches fallback directories.
    let non_minimal = std::env::join_paths([
        isolated_bin.as_path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .unwrap();
    let (resolved, augmented) = resolve_cli_command_with(
        "codex",
        Some(&non_minimal),
        Some(&home),
        std::slice::from_ref(&writable_bin),
    );
    assert_eq!(resolved, PathBuf::from("codex"));
    assert!(augmented.is_none());

    // Under minimal PATH, world-writable fallback directories (0o777) are rejected.
    let (claude_resolved, claude_augmented) = resolve_cli_command_with(
        "claude",
        Some(OsStr::new("/usr/bin:/bin")),
        None,
        std::slice::from_ref(&writable_bin),
    );
    assert_eq!(claude_resolved, PathBuf::from("claude"));
    assert!(claude_augmented.is_none());
}

#[test]
fn active_codex_hooks_sha256_reads_prepared_marketplace_and_rejects_symlinks_or_traversal() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    assert_eq!(active_codex_hooks_sha256_in(&config), None);

    let marketplace = config.join("agentscm/codex-marketplace");
    prepare(
        &marketplace,
        Path::new("/Users/example/.agentscm/bin/agentscm"),
    )
    .unwrap();
    let digest = active_codex_hooks_sha256_in(&config).expect("codex hooks sha256");
    assert_eq!(digest.len(), 64);

    let expected_files = package_files(Engine::Codex, "/Users/example/.agentscm/bin/agentscm");
    let (_, expected_hooks) = expected_files
        .iter()
        .find(|(name, _)| *name == "agentscm/hooks/hooks.json")
        .unwrap();
    assert_eq!(digest, crate::quickstart::manifest::sha_hex(expected_hooks));

    // Path traversal or non-lowercase-hex source in marketplace.json is rejected.
    let manifest_path = marketplace.join(".claude-plugin/marketplace.json");
    let original_manifest = std::fs::read(&manifest_path).unwrap();
    std::fs::write(
        &manifest_path,
        r#"{"plugins":[{"source":"./versions/../../../etc/passwd/agentscm"}]}"#,
    )
    .unwrap();
    assert_eq!(active_codex_hooks_sha256_in(&config), None);

    // Symlinked marketplace.json is rejected.
    std::fs::remove_file(&manifest_path).unwrap();
    let outside = temp.path().join("outside-marketplace.json");
    std::fs::write(&outside, &original_manifest).unwrap();
    std::os::unix::fs::symlink(&outside, &manifest_path).unwrap();
    assert_eq!(active_codex_hooks_sha256_in(&config), None);
}

#[test]
fn run_plugin_cli_with_times_out_and_reaps_hung_subprocess() {
    let temp = tempfile::tempdir().unwrap();
    let script = write_executable(temp.path(), "hang-cli", b"#!/bin/sh\nsleep 5\n");
    let command = std::process::Command::new(&script);
    let started = std::time::Instant::now();
    let err = run_plugin_cli_with(
        command,
        std::time::Duration::from_millis(50),
        "spawn failed",
        "plugin CLI failed",
    )
    .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}
