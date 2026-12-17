use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;
use crate::client_config::Connection;
use crate::client_session::{HostIdentity, HostObservation, SessionContext};

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Sentinel Test")
        .env("GIT_AUTHOR_EMAIL", "sentinel@example.test")
        .env("GIT_COMMITTER_NAME", "Sentinel Test")
        .env("GIT_COMMITTER_EMAIL", "sentinel@example.test")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .status()
        .expect("run git");
    assert!(
        status.success(),
        "git {:?} failed in {}",
        args,
        root.display()
    );
}

fn init_repo(dir: &Path, branch: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let root = dir.canonicalize().unwrap();
    git(&root, &["init", "--quiet", "-b", branch]);
    git(&root, &["config", "user.name", "Sentinel Test"]);
    git(&root, &["config", "user.email", "sentinel@example.test"]);
    std::fs::write(root.join("README.md"), "# initial\n").unwrap();
    git(&root, &["add", "README.md"]);
    git(&root, &["commit", "--quiet", "-m", "initial"]);
    root
}

fn synthetic_connection(root: PathBuf, repo: &str) -> Connection {
    Connection {
        root,
        origin_host: "github.com".into(),
        hub: "https://hub.example".into(),
        repo: repo.into(),
        token_file: PathBuf::from("/synthetic/token"),
        report_completion: false,
        owned_token_id: None,
        owned_token_expires_at: None,
        agents: vec!["codex".into()],
    }
}

fn synthetic_session(root: PathBuf, repo: &str, observed_at: i64) -> SessionContext {
    SessionContext {
        session: "sess-1".into(),
        start_nonce: "nonce-1".into(),
        incarnation: Some("inc-1".into()),
        agent: "codex".into(),
        hub: "https://hub.example".into(),
        repo: repo.into(),
        root,
        protocol: 1,
        protocol_checked_at: observed_at,
        terminal: false,
        registered: true,
        qualification: None,
        exit_ineligible: false,
        revoked: false,
        exit_observed_at: None,
        explicit_end_requested: false,
        observed_at,
        host: Some(HostIdentity {
            pid: 4242,
            started: "synthetic-host".into(),
        }),
        registration_host: None,
        credential_id: "cred-1".into(),
        binding_id: "bind-1".into(),
    }
}

#[test]
fn detects_dirty_tracked_staged_and_untracked_files_and_auto_clears_on_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = init_repo(&tmp.path().join("repo-a"), "feat/sentinel");
    let conn = synthetic_connection(root.clone(), "acme/widgets");

    // Clean repo produces no unmonitored activity.
    let clean = scan_connections_with(
        std::slice::from_ref(&conn),
        &[],
        1_000,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Exited,
    );
    assert!(clean.is_empty());

    // Modify tracked file, stage a new file, and create an untracked file.
    std::fs::write(root.join("README.md"), "# modified\n").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/staged.rs"), "pub fn a() {}\n").unwrap();
    git(&root, &["add", "src/staged.rs"]);
    std::fs::write(root.join("notes.txt"), "untracked\n").unwrap();

    let dirty = scan_connections_with(
        std::slice::from_ref(&conn),
        &[],
        1_000,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Exited,
    );
    assert_eq!(dirty.len(), 1);
    assert_eq!(dirty[0].root, root);
    assert_eq!(dirty[0].repository, "acme/widgets");
    assert_eq!(dirty[0].branch.as_deref(), Some("feat/sentinel"));
    assert!(dirty[0].dirty_paths.contains(&"README.md".to_owned()));
    assert!(dirty[0].dirty_paths.contains(&"src/staged.rs".to_owned()));
    assert!(dirty[0].dirty_paths.contains(&"notes.txt".to_owned()));

    // Committing all changes auto-clears the repo on the next scan.
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "--quiet", "-m", "commit all"]);
    let cleared = scan_connections_with(
        std::slice::from_ref(&conn),
        &[],
        1_010,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Exited,
    );
    assert!(cleared.is_empty());
}

#[test]
fn excludes_gitignored_env_and_secret_paths_completely() {
    let tmp = tempfile::tempdir().unwrap();
    let root = init_repo(&tmp.path().join("repo-secrets"), "main");
    std::fs::write(root.join(".gitignore"), "ignored.log\nbuild/\n").unwrap();
    git(&root, &["add", ".gitignore"]);
    git(&root, &["commit", "--quiet", "-m", "add gitignore"]);

    // Create ignored files and various secret-like files only.
    std::fs::write(root.join("ignored.log"), "noise").unwrap();
    std::fs::create_dir_all(root.join("build")).unwrap();
    std::fs::write(root.join("build/out.o"), "bin").unwrap();
    std::fs::write(root.join(".env"), "SECRET=1").unwrap();
    std::fs::write(root.join(".env.local"), "SECRET=2").unwrap();
    std::fs::write(root.join(".env.example"), "SECRET=example").unwrap();
    std::fs::write(root.join(".env-prod"), "SECRET=3").unwrap();
    std::fs::write(root.join("server.pem"), "pem").unwrap();
    std::fs::write(root.join("tls.key"), "key").unwrap();
    std::fs::write(root.join("secrets.json"), "{}").unwrap();
    std::fs::write(root.join("credentials.json"), "{}").unwrap();
    std::fs::write(root.join("id_ed25519"), "ssh").unwrap();

    let conn = synthetic_connection(root.clone(), "acme/secrets");
    let only_excluded = scan_connections_with(
        std::slice::from_ref(&conn),
        &[],
        1_000,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Exited,
    );
    assert!(
        only_excluded.is_empty(),
        "only ignored/secret files should not trigger unmonitored activity: {only_excluded:?}"
    );

    // Adding one ordinary dirty file reports only that file, never the secrets.
    std::fs::write(root.join("lib.rs"), "pub fn ok() {}\n").unwrap();
    let mixed = scan_connections_with(
        std::slice::from_ref(&conn),
        &[],
        1_000,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Exited,
    );
    assert_eq!(mixed.len(), 1);
    assert_eq!(mixed[0].dirty_paths, vec!["lib.rs".to_owned()]);
}

#[test]
fn handles_git_renames_and_withholds_secret_renames() {
    let tmp = tempfile::tempdir().unwrap();
    let root = init_repo(&tmp.path().join("repo-rename"), "main");
    std::fs::write(root.join("old.txt"), "hello\n").unwrap();
    std::fs::write(root.join("cert.pem"), "cert\n").unwrap();
    git(&root, &["add", "old.txt", "cert.pem"]);
    git(&root, &["commit", "--quiet", "-m", "add files"]);

    // Rename normal file and secret file.
    git(&root, &["mv", "old.txt", "new name.txt"]);
    git(&root, &["mv", "cert.pem", "renamed.txt"]);

    let conn = synthetic_connection(root, "acme/rename");
    let found = scan_connections_with(
        std::slice::from_ref(&conn),
        &[],
        1_000,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Exited,
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].dirty_paths, vec!["new name.txt".to_owned()]);
}

#[test]
fn active_session_suppresses_matching_repo_only_and_ended_sessions_do_not() {
    let tmp = tempfile::tempdir().unwrap();
    let root_a = init_repo(&tmp.path().join("repo-a"), "main");
    let root_b = init_repo(&tmp.path().join("repo-b"), "main");
    std::fs::write(root_a.join("a.rs"), "dirty a\n").unwrap();
    std::fs::write(root_b.join("b.rs"), "dirty b\n").unwrap();

    let conn_a = synthetic_connection(root_a.clone(), "acme/a");
    let conn_b = synthetic_connection(root_b.clone(), "acme/b");
    let conns = vec![conn_a.clone(), conn_b.clone()];
    let now = 5_000;

    // Live session on repo A suppresses repo A but not repo B.
    let live_a = synthetic_session(root_a.clone(), "acme/a", now - 60);
    let found = scan_connections_with(
        &conns,
        std::slice::from_ref(&live_a),
        now,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Same,
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].repository, "acme/b");

    // Exited host no longer suppresses repo A.
    let after_exit = scan_connections_with(
        &conns,
        std::slice::from_ref(&live_a),
        now,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Exited,
    );
    assert_eq!(after_exit.len(), 2);

    // Terminal, revoked, and explicit-end sessions do not suppress even if host is Same.
    let mut terminal_a = live_a.clone();
    terminal_a.terminal = true;
    let mut revoked_a = live_a.clone();
    revoked_a.revoked = true;
    let mut ending_a = live_a.clone();
    ending_a.explicit_end_requested = true;
    let mut exit_obs_a = live_a.clone();
    exit_obs_a.exit_observed_at = Some(now - 5);
    for inactive in [terminal_a, revoked_a, ending_a, exit_obs_a] {
        let res = scan_connections_with(
            std::slice::from_ref(&conn_a),
            &[inactive],
            now,
            GIT_STATUS_TIMEOUT,
            |_| HostObservation::Same,
        );
        assert_eq!(res.len(), 1, "inactive session must not suppress repo A");
    }

    // Unknown host observation falls back to freshness window.
    let fresh_unknown = scan_connections_with(
        std::slice::from_ref(&conn_a),
        std::slice::from_ref(&live_a),
        now,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Unknown,
    );
    assert!(fresh_unknown.is_empty());

    let stale_a = synthetic_session(root_a, "acme/a", now - ACTIVE_SESSION_STALE_SECS - 10);
    let stale_unknown = scan_connections_with(
        std::slice::from_ref(&conn_a),
        &[stale_a],
        now,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Unknown,
    );
    assert_eq!(stale_unknown.len(), 1);
}

#[test]
fn bounds_dirty_paths_handles_detached_head_and_fails_open_on_missing_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = init_repo(&tmp.path().join("repo-many"), "main");
    // Detach HEAD.
    git(&root, &["checkout", "--quiet", "--detach", "HEAD"]);
    for i in 0..(MAX_DIRTY_PATHS_PER_REPO + 15) {
        std::fs::write(root.join(format!("file_{i:03}.txt")), "x\n").unwrap();
    }

    let missing = tmp.path().join("does-not-exist");
    let not_git = tmp.path().join("plain-dir");
    std::fs::create_dir_all(&not_git).unwrap();

    let conns = vec![
        synthetic_connection(missing, "acme/missing"),
        synthetic_connection(not_git, "acme/plain"),
        synthetic_connection(root.clone(), "acme/many"),
    ];
    let found = scan_connections_with(&conns, &[], 1_000, GIT_STATUS_TIMEOUT, |_| {
        HostObservation::Exited
    });
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].repository, "acme/many");
    assert_eq!(found[0].branch, None);
    assert_eq!(found[0].dirty_paths.len(), MAX_DIRTY_PATHS_PER_REPO);

    // Truncated porcelain output drops any partial trailing entry safely.
    let raw = b"## main\0 M a.rs\0 M b.rs\0 M trun";
    let (branch, paths) = parse_porcelain_z(raw, true);
    assert_eq!(branch.as_deref(), Some("main"));
    assert_eq!(paths, vec!["a.rs".to_owned(), "b.rs".to_owned()]);
}

#[test]
fn drops_truncated_rename_and_excludes_case_variant_git_and_control_char_secrets() {
    // Truncated rename/copy missing its NUL-separated old_path must be dropped.
    let truncated_rename = b"## main\0 M ok.rs\0R  innocent.txt\0.env";
    let (_, paths) = parse_porcelain_z(truncated_rename, true);
    assert_eq!(paths, vec!["ok.rs".to_owned()]);

    let missing_old = b"## main\0C  copied.txt\0";
    let (_, paths) = parse_porcelain_z(missing_old, false);
    assert!(paths.is_empty());

    // Case-insensitive `.GIT` components and control-char-prefixed secret names are excluded.
    let obfuscated = b"## main\0 M .GIT/config\0 M sub/.Git/HEAD\0 M \x01.env\0 M real.rs\0";
    let (_, paths) = parse_porcelain_z(obfuscated, false);
    assert_eq!(paths, vec!["real.rs".to_owned()]);
}

#[test]
fn memoizes_host_observation_and_honors_stop_flag() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = tempfile::tempdir().unwrap();
    let root_a = init_repo(&tmp.path().join("memo-a"), "main");
    let root_b = init_repo(&tmp.path().join("memo-b"), "main");
    std::fs::write(root_a.join("a.rs"), "dirty\n").unwrap();
    std::fs::write(root_b.join("b.rs"), "dirty\n").unwrap();

    let conn_a = synthetic_connection(root_a.clone(), "acme/a");
    let conn_b = synthetic_connection(root_b.clone(), "acme/b");
    let now = 5_000;
    let sess_a = synthetic_session(root_a, "acme/a", now - 10);
    let sess_b = synthetic_session(root_b, "acme/b", now - 10);

    // Both sessions share the same HostIdentity (pid 4242, "synthetic-host");
    // observe_host should be called only once across both repos.
    let calls = AtomicUsize::new(0);
    let found = scan_connections_with(
        &[conn_a.clone(), conn_b.clone()],
        &[sess_a, sess_b],
        now,
        GIT_STATUS_TIMEOUT,
        |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            HostObservation::Same
        },
    );
    assert!(found.is_empty());
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Pre-stopped scan returns immediately without reporting dirty repos.
    let stopped = AtomicBool::new(true);
    let aborted = scan_connections_with_stop(
        &[conn_a, conn_b],
        &[],
        now,
        GIT_STATUS_TIMEOUT,
        |_| HostObservation::Exited,
        &stopped,
    );
    assert!(aborted.is_empty());
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_repo_root_and_symlinked_git_dir() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let real_repo = init_repo(&tmp.path().join("real-repo"), "main");
    std::fs::write(real_repo.join("dirty.rs"), "dirty\n").unwrap();

    // Symlinked repo root must fail open (return None).
    let link_root = tmp.path().join("link-repo");
    symlink(&real_repo, &link_root).unwrap();
    assert!(git_dirty_snapshot(&link_root, GIT_STATUS_TIMEOUT).is_none());

    // Real directory with symlinked `.git` must fail open (return None).
    let spoofed = tmp.path().join("spoofed-repo");
    std::fs::create_dir_all(&spoofed).unwrap();
    symlink(real_repo.join(".git"), spoofed.join(".git")).unwrap();
    std::fs::write(spoofed.join("dirty.rs"), "dirty\n").unwrap();
    assert!(git_dirty_snapshot(&spoofed, GIT_STATUS_TIMEOUT).is_none());

    // Sanity check: the real repo itself is still scanned normally.
    let real_snap = git_dirty_snapshot(&real_repo, GIT_STATUS_TIMEOUT).expect("real repo scans");
    assert_eq!(real_snap.1, vec!["dirty.rs".to_owned()]);
}

#[cfg(unix)]
#[test]
fn background_watcher_updates_control_server_auto_clears_and_respects_toggle() {
    use serde_json::json;
    use std::time::Duration;

    crate::client_config::in_isolated_config_home(|config| {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let root = init_repo(&tmp.path().join("watched"), "main");
        let token_file = config.join("synthetic-token");
        crate::hub_cli::write_private(&token_file, "synthetic-token").unwrap();
        let conn = Connection {
            root: root.clone(),
            origin_host: "github.com".into(),
            hub: "https://hub.example".into(),
            repo: "acme/watched".into(),
            token_file,
            report_completion: false,
            owned_token_id: None,
            owned_token_expires_at: None,
            agents: vec![],
        };
        crate::hub_cli::write_private(
            &config.join("agentscm/connections.json"),
            &json!({"version": 1, "connections": [conn]}).to_string(),
        )
        .unwrap();

        std::fs::write(root.join("dark.rs"), "unmonitored\n").unwrap();

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let exe = tmp.path().join("agentscm-bin");
                std::fs::write(&exe, b"bin").unwrap();
                let addr = crate::client_control::ControlAddress::for_config_and_exe(config, &exe)
                    .with_socket_dir(tmp.path().join("sock"));
                let server = crate::client_control::Server::bind(addr.clone())
                    .await
                    .unwrap()
                    .expect("control server bound");
                let notify = server.unmonitored_notify();
                let wait_initial = notify.notified();
                tokio::pin!(wait_initial);
                wait_initial.as_mut().enable();

                let watcher = Watcher::spawn_with_interval(
                    config.to_path_buf(),
                    server.unmonitored_sink(),
                    Duration::from_millis(50),
                );

                // Wait for the initial scan to populate ControlState and notify listeners.
                let notified = tokio::time::timeout(Duration::from_secs(3), wait_initial).await;
                assert!(notified.is_ok(), "expected unmonitored_notify to fire");

                let reply = crate::client_control::request(
                    &addr,
                    &crate::client_control::Request::GetSentinelState { check_hub: false },
                )
                .await
                .unwrap();
                let crate::client_control::Response::SentinelState(state) = reply else {
                    panic!("expected SentinelState response");
                };
                assert_eq!(
                    state.traffic_light,
                    crate::client_control::TrafficLight::UnmonitoredActivity
                );
                assert_eq!(state.unmonitored_activity.len(), 1);
                assert_eq!(state.unmonitored_activity[0].dirty_paths, vec!["dark.rs"]);

                // Disabling the watcher clears unmonitored activity immediately.
                watcher.set_enabled(false);
                assert!(!watcher.is_enabled());
                let reply = crate::client_control::request(
                    &addr,
                    &crate::client_control::Request::GetSentinelState { check_hub: false },
                )
                .await
                .unwrap();
                let crate::client_control::Response::SentinelState(state) = reply else {
                    panic!("expected SentinelState response");
                };
                assert!(state.unmonitored_activity.is_empty());

                // Re-enabling rescans and restores unmonitored activity.
                let wait_restored = notify.notified();
                tokio::pin!(wait_restored);
                wait_restored.as_mut().enable();
                watcher.set_enabled(true);
                let restored = tokio::time::timeout(Duration::from_secs(3), wait_restored).await;
                assert!(restored.is_ok(), "expected re-enable to trigger scan");

                // Committing the dirty file causes the watcher to auto-clear it.
                let wait_cleared = notify.notified();
                tokio::pin!(wait_cleared);
                wait_cleared.as_mut().enable();
                git(&root, &["add", "dark.rs"]);
                git(&root, &["commit", "--quiet", "-m", "commit dark edit"]);
                let cleared = tokio::time::timeout(Duration::from_secs(3), wait_cleared).await;
                assert!(cleared.is_ok(), "expected commit to auto-clear and notify");
                let reply = crate::client_control::request(
                    &addr,
                    &crate::client_control::Request::GetSentinelState { check_hub: false },
                )
                .await
                .unwrap();
                let crate::client_control::Response::SentinelState(state) = reply else {
                    panic!("expected SentinelState response");
                };
                assert!(state.unmonitored_activity.is_empty());

                watcher.stop().await;
                server.stop().await;
            });
    });
}

#[cfg(unix)]
#[test]
fn watcher_gate_drops_stale_in_flight_scan_after_disable() {
    crate::client_config::in_isolated_config_home(|config| {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let exe = tmp.path().join("agentscm-bin");
        std::fs::write(&exe, b"bin").unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let addr = crate::client_control::ControlAddress::for_config_and_exe(config, &exe)
                    .with_socket_dir(tmp.path().join("sock"));
                let server = crate::client_control::Server::bind(addr.clone())
                    .await
                    .unwrap()
                    .expect("control server bound");
                let gate = WatcherGate::new(server.unmonitored_sink());
                let stale_gen = gate.begin_scan().expect("enabled initially");

                // Simulate disable (and even rapid re-enable) while the old scan is in flight.
                gate.set_enabled(false);
                gate.set_enabled(true);

                // Finishing the stale scan must NOT repopulate unmonitored_activity.
                gate.finish_scan(
                    stale_gen,
                    vec![UnmonitoredRepo {
                        root: PathBuf::from("/repo/stale"),
                        repository: "acme/stale".into(),
                        branch: Some("main".into()),
                        dirty_paths: vec!["stale.rs".into()],
                    }],
                );

                let reply = crate::client_control::request(
                    &addr,
                    &crate::client_control::Request::GetSentinelState { check_hub: false },
                )
                .await
                .unwrap();
                let crate::client_control::Response::SentinelState(state) = reply else {
                    panic!("expected SentinelState response");
                };
                assert!(state.unmonitored_activity.is_empty());
                server.stop().await;
            });
    });
}
