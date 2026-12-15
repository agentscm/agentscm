use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

fn argv(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn write_executable(path: &std::path::Path, contents: &str) {
    fs::write(path, contents).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

#[test]
fn local_validation_invocation_recognizes_global_flags_before_and_after_subcommand() {
    assert_eq!(
        local_validation_invocation(&argv(&[
            "agentscm",
            "local-validation",
            "run",
            "--repo",
            "."
        ])),
        Some(argv(&["local-validation", "run", "--repo", "."]))
    );
    assert_eq!(
        local_validation_invocation(&argv(&[
            "agentscm",
            "--no-telemetry",
            "--data-dir",
            "/tmp/d",
            "local-validation",
            "--help",
        ])),
        Some(argv(&["local-validation", "--help"]))
    );
    // Legacy placement of global flags after `local-validation` and subcommands (before `--`).
    assert_eq!(
        local_validation_invocation(&argv(&[
            "agentscm",
            "local-validation",
            "--no-telemetry",
            "run",
            "--data-dir",
            "/tmp/d",
            "--data-dir=/tmp/d2",
            "--repo",
            ".",
            "--",
            "--no-telemetry",
        ])),
        Some(argv(&[
            "local-validation",
            "run",
            "--repo",
            ".",
            "--",
            "--no-telemetry",
        ]))
    );
    // Dangling `--data-dir` is kept so the companion parser reports the missing value.
    assert_eq!(
        local_validation_invocation(&argv(&[
            "agentscm",
            "local-validation",
            "run",
            "--data-dir"
        ])),
        Some(argv(&["local-validation", "run", "--data-dir"]))
    );
    assert_eq!(
        local_validation_invocation(&argv(&[
            "agentscm",
            "--data-dir=/tmp/d",
            "help",
            "local-validation",
        ])),
        Some(argv(&["local-validation", "--help"]))
    );
    for non_match in [
        &["agentscm", "--version"][..],
        &["agentscm", "--help"],
        &["agentscm", "help", "--all"],
        &["agentscm", "hub", "whoami"],
        &["agentscm", "--data-dir"],
    ] {
        assert_eq!(local_validation_invocation(&argv(non_match)), None);
    }
}

#[test]
fn find_local_validation_binary_skips_symlinks_and_hard_links_to_self() {
    let tmp = tempfile::tempdir().unwrap();
    let sibling_dir = tmp.path().join("sibling");
    let home_dir = tmp.path().join("home");
    let home_bin = home_dir.join(".agentscm").join("bin");
    let path_dir = tmp.path().join("path");
    let rel_dir = tmp.path().join("rel");
    for dir in [&sibling_dir, &home_bin, &path_dir, &rel_dir] {
        fs::create_dir_all(dir).unwrap();
    }

    let fake_self = sibling_dir.join("agentscm");
    write_executable(&fake_self, "#!/bin/sh\nexit 0\n");

    // Relative PATH segments are ignored so CWD cannot hijack companion lookup.
    let rel_companion = rel_dir.join(LOCAL_VALIDATION_BIN);
    write_executable(&rel_companion, "#!/bin/sh\nexit 0\n");
    assert_eq!(
        find_local_validation_binary(
            Some(&fake_self),
            Some(&home_dir),
            Some(std::ffi::OsStr::new(".:relative/bin")),
        ),
        None
    );

    // Absolute PATH entry is found when neither sibling nor ~/.agentscm/bin exists.
    let path_companion = path_dir.join(LOCAL_VALIDATION_BIN);
    write_executable(&path_companion, "#!/bin/sh\nexit 0\n");
    let joined_path =
        std::env::join_paths([std::path::Path::new("."), path_dir.as_path()]).unwrap();
    assert_eq!(
        find_local_validation_binary(Some(&fake_self), Some(&home_dir), Some(&joined_path)),
        Some(path_companion)
    );

    // ~/.agentscm/bin beats PATH.
    let home_companion = home_bin.join(LOCAL_VALIDATION_BIN);
    write_executable(&home_companion, "#!/bin/sh\nexit 0\n");
    assert_eq!(
        find_local_validation_binary(Some(&fake_self), Some(&home_dir), Some(&joined_path)),
        Some(home_companion.clone())
    );

    // Non-executable files, symlinks to self, and hard links to self are all skipped.
    let sibling_companion = sibling_dir.join(LOCAL_VALIDATION_BIN);
    fs::write(&sibling_companion, "not executable").unwrap();
    assert_eq!(
        find_local_validation_binary(Some(&fake_self), Some(&home_dir), Some(&joined_path)),
        Some(home_companion.clone())
    );
    fs::remove_file(&sibling_companion).unwrap();
    std::os::unix::fs::symlink(&fake_self, &sibling_companion).unwrap();
    assert_eq!(
        find_local_validation_binary(Some(&fake_self), Some(&home_dir), Some(&joined_path)),
        Some(home_companion.clone())
    );
    fs::remove_file(&sibling_companion).unwrap();
    fs::hard_link(&fake_self, &sibling_companion).unwrap();
    assert_eq!(
        find_local_validation_binary(Some(&fake_self), Some(&home_dir), Some(&joined_path)),
        Some(home_companion)
    );
    fs::remove_file(&sibling_companion).unwrap();
    write_executable(&sibling_companion, "#!/bin/sh\nexit 0\n");
    assert_eq!(
        find_local_validation_binary(Some(&fake_self), Some(&home_dir), Some(&joined_path)),
        Some(sibling_companion)
    );
}
