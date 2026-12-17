use std::path::PathBuf;

use super::*;
use crate::client_status::{
    BindingState, BindingStatus, ConnectionStatus, Coverage, CredentialKind, CredentialState,
    CredentialStatus, HubCheck,
};

fn scratch_dir() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::tempdir_in("/tmp").unwrap()
    }
    #[cfg(not(unix))]
    {
        tempfile::tempdir().unwrap()
    }
}

#[test]
fn address_is_user_wide_and_varies_with_version_commit_config_and_exe() {
    let scratch = scratch_dir();
    let cfg_a = scratch.path().join("cfg-a");
    let cfg_b = scratch.path().join("cfg-b");
    let exe_a = scratch.path().join("agentscm-a");
    let exe_b = scratch.path().join("agentscm-b");
    std::fs::create_dir_all(&cfg_a).unwrap();
    std::fs::create_dir_all(&cfg_b).unwrap();
    std::fs::write(&exe_a, b"binary-a").unwrap();
    std::fs::write(&exe_b, b"binary-b").unwrap();

    let addr_a1 = ControlAddress::for_config_and_exe(&cfg_a, &exe_a);
    let addr_a2 = ControlAddress::for_config_and_exe(&cfg_a, &exe_a);
    assert_eq!(addr_a1.slot(), addr_a2.slot());
    assert_eq!(addr_a1.key_path(), addr_a2.key_path());

    // Changing config_dir or exe changes the slot.
    let addr_cfg_b = ControlAddress::for_config_and_exe(&cfg_b, &exe_a);
    let addr_exe_b = ControlAddress::for_config_and_exe(&cfg_a, &exe_b);
    assert_ne!(addr_a1.slot(), addr_cfg_b.slot());
    assert_ne!(addr_a1.slot(), addr_exe_b.slot());

    // Changing version or BUILD_COMMIT changes the slot.
    let slot_v1 = build_slot("0.17.0", "commit-1", &cfg_a, &exe_a);
    let slot_v2 = build_slot("0.18.0", "commit-1", &cfg_a, &exe_a);
    let slot_c2 = build_slot("0.17.0", "commit-2", &cfg_a, &exe_a);
    assert_ne!(slot_v1, slot_v2);
    assert_ne!(slot_v1, slot_c2);
}

fn synthetic_connection_status(
    root: &str,
    repo: &str,
    hub: &str,
    health: Health,
) -> ConnectionStatus {
    ConnectionStatus {
        root: PathBuf::from(root),
        repository: repo.into(),
        hub: hub.into(),
        agents: vec!["codex".into()],
        binding: BindingStatus {
            state: BindingState::Current,
            generation: Some("gen-1".into()),
        },
        credential: CredentialStatus {
            kind: CredentialKind::Managed,
            state: CredentialState::Available,
            expires_at: Some(2_000_000_000),
        },
        hub_check: HubCheck::Skipped,
        health,
        coverage: Coverage::Verified,
        recent_participation: Vec::new(),
        capture_mode: None,
        capture_mismatch: None,
        helper_issues: Vec::new(),
    }
}

fn synthetic_service_status() -> crate::client_service::Status {
    crate::client_service::Status {
        managed_startup_supported: false,
        configured: true,
        desired_running: Some(true),
        running: true,
        invoked_version: std::borrow::Cow::Borrowed("0.17.0"),
        installed_version: Some("0.17.0".into()),
        running_version: Some("0.17.0".into()),
        update_pending: false,
        recovery_pending: false,
        stale_mcp_proxies: Some(Vec::new()),
        auto_update: None,
        daemons: Vec::new(),
        pending_journal_items: Some(0),
    }
}

#[test]
fn traffic_light_precedence_and_reasons_cover_protected_action_needed_and_unmonitored() {
    let healthy_conn = synthetic_connection_status(
        "/repo/a",
        "acme/a",
        "https://hub-a.example",
        Health::Authenticated,
    );
    let base_inputs = || StateInputs {
        now: 1_000,
        hub_checked: true,
        snapshot: Snapshot {
            version: 1,
            snapshot_at: 1_000,
            connections: vec![healthy_conn.clone()],
        },
        service: Some(synthetic_service_status()),
        service_error: None,
        manual_attention: Vec::new(),
        auto_update_error: None,
        unmonitored_activity: Vec::new(),
        snoozed_until: Some(1_600),
    };
    let wired_codex = |agent: Agent| HarnessObservation {
        installed: agent == Agent::Codex,
        user_scope_installed: agent == Agent::Codex,
        helper_issues: Vec::new(),
    };

    // Healthy connection + wired installed agent -> Protected.
    let protected = aggregate_sentinel_state(base_inputs(), wired_codex);
    assert_eq!(protected.traffic_light, TrafficLight::Protected);
    assert!(protected.action_reasons.is_empty());
    assert!(protected.snoozed);
    assert_eq!(protected.snoozed_until, Some(1_600));

    // Unwired installed agent -> ActionNeeded.
    let unwired = aggregate_sentinel_state(base_inputs(), |agent| HarnessObservation {
        installed: matches!(agent, Agent::Codex | Agent::Cursor),
        user_scope_installed: agent == Agent::Codex,
        helper_issues: Vec::new(),
    });
    assert_eq!(unwired.traffic_light, TrafficLight::ActionNeeded);
    assert!(
        unwired
            .action_reasons
            .contains(&"unwired_agent:cursor".to_owned())
    );

    // Expired snooze reports snoozed: false and omits snoozed_until.
    let mut expired_snooze = base_inputs();
    expired_snooze.snoozed_until = Some(999);
    let not_snoozed = aggregate_sentinel_state(expired_snooze, wired_codex);
    assert!(!not_snoozed.snoozed);
    assert_eq!(not_snoozed.snoozed_until, None);

    // Unmonitored activity wins over both Protected and ActionNeeded.
    let mut unmonitored = base_inputs();
    unmonitored.unmonitored_activity.push(UnmonitoredRepo {
        root: PathBuf::from("/repo/a"),
        repository: "acme/a".into(),
        branch: Some("main".into()),
        dirty_paths: vec!["src/lib.rs".into()],
    });
    let red = aggregate_sentinel_state(unmonitored, wired_codex);
    assert_eq!(red.traffic_light, TrafficLight::UnmonitoredActivity);

    // Backwards-compatible deserialization when `branch` is omitted.
    let legacy: UnmonitoredRepo = serde_json::from_value(serde_json::json!({
        "root": "/repo/a",
        "repository": "acme/a",
        "dirty_paths": ["src/lib.rs"]
    }))
    .unwrap();
    assert_eq!(legacy.branch, None);

    // Stale MCP proxy -> ActionNeeded.
    let mut stale = base_inputs();
    stale.service.as_mut().unwrap().stale_mcp_proxies =
        Some(vec![crate::client_service::StaleMcpProxy {
            pid: 42,
            session: Some("s1".into()),
            running_version: "0.16.0".into(),
        }]);
    let amber_stale = aggregate_sentinel_state(stale, wired_codex);
    assert_eq!(amber_stale.traffic_light, TrafficLight::ActionNeeded);
    assert!(
        amber_stale
            .action_reasons
            .contains(&"stale_mcp_proxies".to_owned())
    );
}

#[cfg(unix)]
mod unix_tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    use super::*;

    fn find_git() -> PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("git"))
            .find(|path| path.is_file())
            .expect("git binary on PATH")
    }

    fn in_hermetic_sentinel_env(body: impl FnOnce(&Path, &Path)) {
        const CHILD: &str = "AGENTSCM_TEST_SENTINEL_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let home = root.join("home");
            let config = root.join("config");
            body(&home, &config);
            return;
        }
        let name = std::any::type_name_of_val(&body)
            .trim_end_matches("::{{closure}}")
            .split_once("::")
            .map(|(_, test)| test.to_owned())
            .expect("test path");
        let root = scratch_dir();
        let home = root.path().join("home");
        let config = root.path().join("config");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        symlink(find_git(), bin.join("git")).unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--test-threads=1", "--nocapture"])
            .env_clear()
            .env(CHILD, root.path())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("COPILOT_HOME", home.join(".copilot"))
            .env("PATH", &bin)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{name} failed in hermetic env:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn block_on<F: std::future::Future<Output = ()>>(fut: F) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut);
    }

    fn init_repo(parent: &Path, name: &str) -> PathBuf {
        let root = parent.join(name);
        std::fs::create_dir_all(&root).unwrap();
        for args in [
            vec!["init", "--quiet"],
            vec![
                "remote",
                "add",
                "origin",
                &format!("https://github.com/acme/{name}.git"),
            ],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        root.canonicalize().unwrap()
    }

    fn spawn_fake_hub(
        repo: &str,
        status_code: Arc<std::sync::atomic::AtomicU16>,
        stop: Arc<AtomicBool>,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let repo = repo.to_owned();
        let handle = std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let mut buf = [0_u8; 4096];
                let read = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..read]);
                let code = status_code.load(Ordering::Relaxed);
                let expiry = agentscm::hub::store::unix_now() + 3600;
                let (status, body) = if req.starts_with("GET /v1/hub/health ") {
                    (
                        200,
                        serde_json::json!({"version": "0.17.0", "commit": "0123456789abcdef"}),
                    )
                } else if req.starts_with("GET /v1/hub/onboarding") {
                    (200, serde_json::json!([]))
                } else if code == 200 {
                    (
                        200,
                        serde_json::json!({
                            "token": {"repository": repo, "read_only": false, "expires_at": expiry},
                            "owner": {"provider": "github", "host": "github.com", "login": "synthetic"}
                        }),
                    )
                } else {
                    (code, serde_json::json!({}))
                };
                let body = body.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Synthetic\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (addr, handle)
    }

    #[test]
    fn unix_socket_roundtrip_ping_snooze_auto_update_and_popup_hook() {
        in_hermetic_sentinel_env(|_home, config| {
            block_on(async {
                let sock_dir = config.join("sock");
                let addr = ControlAddress::for_config(config)
                    .unwrap()
                    .with_socket_dir(sock_dir.clone());
                let server = Server::bind(addr.clone()).await.unwrap().unwrap();
                let sock_path = sock_dir.join(format!("{}.sock", &addr.slot()[..32]));
                assert_eq!(
                    std::fs::symlink_metadata(&sock_dir)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
                assert_eq!(
                    std::fs::symlink_metadata(&sock_path)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
                assert_eq!(
                    std::fs::symlink_metadata(addr.key_path())
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );

                let pong = request(&addr, &Request::Ping).await.unwrap();
                match pong {
                    Response::Pong { version, pid, .. } => {
                        assert_eq!(version, env!("CARGO_PKG_VERSION"));
                        assert_eq!(pid, std::process::id());
                    }
                    other => panic!("unexpected ping reply: {other:?}"),
                }

                let off = request(&addr, &Request::SetAutoUpdate { enabled: false })
                    .await
                    .unwrap();
                assert!(matches!(off, Response::AutoUpdate { enabled: false }));
                assert!(!crate::client_update::load_state(config).unwrap().enabled);

                let on = request(&addr, &Request::SetAutoUpdate { enabled: true })
                    .await
                    .unwrap();
                assert!(matches!(on, Response::AutoUpdate { enabled: true }));
                assert!(crate::client_update::load_state(config).unwrap().enabled);

                let snoozed = request(&addr, &Request::Snooze { minutes: 15 })
                    .await
                    .unwrap();
                let until = match snoozed {
                    Response::Snoozed { snoozed_until } => snoozed_until.unwrap(),
                    other => panic!("unexpected snooze reply: {other:?}"),
                };
                assert!(until > agentscm::hub::store::unix_now());

                let state = match request(&addr, &Request::GetSentinelState { check_hub: false })
                    .await
                    .unwrap()
                {
                    Response::SentinelState(s) => s,
                    other => panic!("unexpected state reply: {other:?}"),
                };
                assert!(state.snoozed);
                assert_eq!(state.snoozed_until, Some(until));

                let cleared = request(&addr, &Request::Snooze { minutes: 0 })
                    .await
                    .unwrap();
                assert!(matches!(
                    cleared,
                    Response::Snoozed {
                        snoozed_until: None
                    }
                ));

                let invalid_snooze = request(&addr, &Request::Snooze { minutes: 1441 })
                    .await
                    .unwrap();
                assert!(matches!(invalid_snooze, Response::Error { .. }));

                let notify = server.popup_notify();
                let waiter = notify.notified();
                let popup = request(&addr, &Request::PopupMenu).await.unwrap();
                assert!(matches!(
                    popup,
                    Response::PopupMenu {
                        accepted: true,
                        pending_count: 1
                    }
                ));
                assert_eq!(server.popup_count(), 1);
                tokio::time::timeout(Duration::from_secs(1), waiter)
                    .await
                    .unwrap();

                server.stop().await;
                assert!(!sock_path.exists());
                assert!(!addr.key_path().exists());
            });
        });
    }

    #[test]
    fn wrong_key_auth_rejection_and_acl_checks() {
        in_hermetic_sentinel_env(|_home, config| {
            block_on(async {
                let sock_dir = config.join("sock");
                let addr = ControlAddress::for_config(config)
                    .unwrap()
                    .with_socket_dir(sock_dir.clone());
                let server = Server::bind(addr.clone()).await.unwrap().unwrap();
                let real_key = std::fs::read(addr.key_path()).unwrap();
                assert_eq!(real_key.len(), KEY_BYTES);

                // Second bind while owner holds lock returns Ok(None) and preserves real key.
                assert!(Server::bind(addr.clone()).await.unwrap().is_none());
                assert_eq!(std::fs::read(addr.key_path()).unwrap(), real_key);

                // Sending a wrong 64-byte key gets disconnected without any response frame.
                let sock_path = sock_dir.join(format!("{}.sock", &addr.slot()[..32]));
                let mut stream = UnixStream::connect(&sock_path).await.unwrap();
                let wrong_key = [b'0'; KEY_BYTES];
                assert_ne!(&wrong_key[..], real_key.as_slice());
                stream.write_all(&wrong_key).await.unwrap();
                let req =
                    serde_json::to_vec(&Request::GetSentinelState { check_hub: false }).unwrap();
                let _ = write_frame(&mut stream, &req, REQUEST_LIMIT).await;
                let _ = stream.flush().await;
                let mut buf = [0_u8; 64];
                match stream.read(&mut buf).await {
                    Ok(read) => {
                        assert_eq!(read, 0, "wrong key must close connection with zero bytes");
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                        ) => {}
                    Err(e) => panic!("unexpected read error on wrong-key rejection: {e}"),
                }

                // Non-private key file permissions (0644) are refused client-side.
                std::fs::set_permissions(addr.key_path(), std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                assert!(request(&addr, &Request::Ping).await.is_err());

                // Symlinked key file is refused client-side.
                let symlink_target = config.join("other.key");
                std::fs::write(&symlink_target, &real_key).unwrap();
                std::fs::remove_file(addr.key_path()).unwrap();
                symlink(&symlink_target, addr.key_path()).unwrap();
                assert!(request(&addr, &Request::Ping).await.is_err());

                // Restore real key and verify Ping succeeds again before stopping.
                std::fs::remove_file(addr.key_path()).unwrap();
                crate::hub_cli::write_private(
                    addr.key_path(),
                    std::str::from_utf8(&real_key).unwrap(),
                )
                .unwrap();
                assert!(matches!(
                    request(&addr, &Request::Ping).await.unwrap(),
                    Response::Pong { .. }
                ));

                server.stop().await;
            });
        });
    }

    #[test]
    fn zero_connection_pre_onboarding_state_returns_action_needed() {
        in_hermetic_sentinel_env(|home, config| {
            block_on(async {
                let addr = ControlAddress::for_config(config)
                    .unwrap()
                    .with_socket_dir(config.join("sock"));
                let server = Server::bind(addr.clone()).await.unwrap().unwrap();

                let Response::SentinelState(state) =
                    request(&addr, &Request::GetSentinelState { check_hub: false })
                        .await
                        .unwrap()
                else {
                    panic!("expected SentinelState");
                };
                assert_eq!(state.connection_count, 0);
                assert!(state.snapshot.connections.is_empty());
                assert_eq!(state.traffic_light, TrafficLight::ActionNeeded);
                assert!(
                    state
                        .action_reasons
                        .contains(&"no_connected_repositories".to_owned())
                );
                assert!(state.harnesses.is_empty());

                // Installing an unwired editor surfaces it in harnesses + action_reasons.
                std::fs::create_dir_all(home.join(".cursor")).unwrap();
                let Response::SentinelState(with_cursor) =
                    request(&addr, &Request::GetSentinelState { check_hub: false })
                        .await
                        .unwrap()
                else {
                    panic!("expected SentinelState");
                };
                assert_eq!(with_cursor.traffic_light, TrafficLight::ActionNeeded);
                let cursor = with_cursor
                    .harnesses
                    .iter()
                    .find(|h| h.agent == "cursor")
                    .expect("cursor harness detected");
                assert!(cursor.installed);
                assert!(!cursor.wired);
                assert!(!cursor.user_scope_installed);
                assert!(
                    with_cursor
                        .action_reasons
                        .contains(&"unwired_agent:cursor".to_owned())
                );

                server.stop().await;
            });
        });
    }

    #[test]
    fn multi_connection_aggregation_and_zero_token_leak() {
        in_hermetic_sentinel_env(|home, config| {
            let repo_dir = scratch_dir();
            let root_one = init_repo(repo_dir.path(), "one");
            let root_two = init_repo(repo_dir.path(), "two");

            let secret_one = "secret-token-hub-one-never-leak";
            let secret_two = "secret-token-hub-two-never-leak";
            let token_file_one = config.join("agentscm/tokens/token-one-secret-path");
            let token_file_two = config.join("agentscm/tokens/token-two-secret-path");
            crate::hub_cli::write_private(&token_file_one, secret_one).unwrap();
            crate::hub_cli::write_private(&token_file_two, secret_two).unwrap();

            // Wire Codex in user scope with an executable helper binary so Protected passes.
            let helper = home.join(".agentscm/bin/agentscm");
            std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
            std::fs::write(&helper, b"#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let codex_cfg = home.join(".codex/config.toml");
            std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
            std::fs::write(
                &codex_cfg,
                format!(
                    "# agentscm:client-begin\n[mcp_servers.agentscm]\ncommand = \"{}\"\nargs = [\"--no-telemetry\", \"client\", \"mcp\"]\n# agentscm:client-end\n",
                    helper.display()
                ),
            )
            .unwrap();

            let stop = Arc::new(AtomicBool::new(false));
            let status_one = Arc::new(std::sync::atomic::AtomicU16::new(200));
            let status_two = Arc::new(std::sync::atomic::AtomicU16::new(200));
            let (addr_one, h1) = spawn_fake_hub("acme/one", status_one, stop.clone());
            let (addr_two, h2) = spawn_fake_hub("acme/two", status_two.clone(), stop.clone());

            let connections = serde_json::json!({
                "version": 1,
                "connections": [
                    {
                        "root": root_one,
                        "origin_host": "github.com",
                        "hub": format!("http://{addr_one}"),
                        "repo": "acme/one",
                        "token_file": token_file_one,
                        "agents": ["codex"]
                    },
                    {
                        "root": root_two,
                        "origin_host": "github.com",
                        "hub": format!("http://{addr_two}"),
                        "repo": "acme/two",
                        "token_file": token_file_two,
                        "agents": ["codex"]
                    }
                ]
            });
            crate::hub_cli::write_private(
                &config.join("agentscm/connections.json"),
                &connections.to_string(),
            )
            .unwrap();

            block_on(async {
                let addr = ControlAddress::for_config(config)
                    .unwrap()
                    .with_socket_dir(config.join("sock"));
                let server = Server::bind(addr.clone()).await.unwrap().unwrap();
                let ipc_key = std::fs::read_to_string(addr.key_path()).unwrap();

                let resp = request(&addr, &Request::GetSentinelState { check_hub: true })
                    .await
                    .unwrap();
                let serialized = serde_json::to_string(&resp).unwrap();
                for forbidden in [
                    secret_one,
                    secret_two,
                    "token-one-secret-path",
                    "token-two-secret-path",
                    ipc_key.as_str(),
                ] {
                    assert!(!serialized.contains(forbidden), "leaked {forbidden}");
                }
                let Response::SentinelState(state) = resp else {
                    panic!("expected SentinelState");
                };
                assert_eq!(state.connection_count, 2);
                assert_eq!(state.traffic_light, TrafficLight::Protected, "{state:?}");
                let codex = state
                    .harnesses
                    .iter()
                    .find(|h| h.agent == "codex")
                    .expect("codex harness");
                assert!(codex.wired);
                assert!(codex.user_scope_installed);
                assert!(codex.helper_issues.is_empty());

                // Break Hub 2 auth, remove helper binary, and record manual_attention -> ActionNeeded.
                status_two.store(401, Ordering::Relaxed);
                std::fs::remove_file(&helper).unwrap();
                let au_state = serde_json::json!({
                    "schema": 1,
                    "enabled": true,
                    "last_checked_at": null,
                    "last_result": null,
                    "last_error": null,
                    "latest_seen_version": null,
                    "managed_versions": [],
                    "refreshed_version": null,
                    "manual_attention": [{
                        "agent": "codex",
                        "kind": "codex_hooks_changed",
                        "summary": "Codex plugin hooks changed.",
                        "action": "Run /hooks",
                        "recorded_at": 1_800_000_000
                    }]
                });
                crate::hub_cli::write_private(
                    &crate::client_update::state_path(config),
                    &au_state.to_string(),
                )
                .unwrap();

                let Response::SentinelState(degraded) =
                    request(&addr, &Request::GetSentinelState { check_hub: true })
                        .await
                        .unwrap()
                else {
                    panic!("expected SentinelState");
                };
                assert_eq!(degraded.traffic_light, TrafficLight::ActionNeeded);
                assert_eq!(degraded.manual_attention.len(), 1);
                assert_eq!(degraded.manual_attention[0].kind, "codex_hooks_changed");
                let degraded_codex = degraded
                    .harnesses
                    .iter()
                    .find(|h| h.agent == "codex")
                    .unwrap();
                assert!(!degraded_codex.helper_issues.is_empty());
                assert!(
                    degraded
                        .snapshot
                        .connections
                        .iter()
                        .any(|c| c.repository == "acme/one" && c.health == Health::Authenticated)
                );
                assert!(
                    degraded
                        .snapshot
                        .connections
                        .iter()
                        .any(|c| c.repository == "acme/two" && c.health == Health::Revoked)
                );

                server.stop().await;
            });

            stop.store(true, Ordering::Relaxed);
            h1.join().unwrap();
            h2.join().unwrap();
        });
    }

    #[test]
    fn connect_uri_ipc_enforces_trust_confirmation_known_session_and_rejects_bad_uri() {
        in_hermetic_sentinel_env(|_home, config| {
            let agentscm_dir = config.join("agentscm");
            std::fs::create_dir_all(&agentscm_dir).unwrap();
            std::fs::write(
                agentscm_dir.join("hub-sessions.json"),
                serde_json::json!({
                    "version": 2,
                    "default_hub": "https://saved-hub.example",
                    "sessions": [
                        {"hub": "https://saved-hub.example", "session": "secret-should-not-leak"}
                    ]
                })
                .to_string(),
            )
            .unwrap();

            block_on(async {
                let addr = ControlAddress::for_config(config)
                    .unwrap()
                    .with_socket_dir(config.join("sock"));
                let server = Server::bind(addr.clone()).await.unwrap().unwrap();

                // 1. First-party origin -> auto-trusted Ready.
                let Response::ConnectUri(first_party) = request(
                    &addr,
                    &Request::ConnectUri {
                        uri: "agentscm://connect?hub=https://app.agentscm.ai".into(),
                        confirmed: false,
                    },
                )
                .await
                .unwrap() else {
                    panic!("expected ConnectUri response");
                };
                assert_eq!(first_party.origin, "https://app.agentscm.ai");
                assert_eq!(
                    first_party.trust,
                    crate::client_uri::OriginTrust::TrustedFirstParty
                );
                assert_eq!(
                    first_party.status,
                    crate::client_uri::ConnectUriStatus::Ready
                );

                // 2. Known saved session origin -> auto-trusted Ready.
                let Response::ConnectUri(known) = request(
                    &addr,
                    &Request::ConnectUri {
                        uri: "agentscm://connect?hub=https://saved-hub.example".into(),
                        confirmed: false,
                    },
                )
                .await
                .unwrap() else {
                    panic!("expected ConnectUri response");
                };
                assert_eq!(
                    known.trust,
                    crate::client_uri::OriginTrust::TrustedKnownSession
                );
                assert_eq!(known.status, crate::client_uri::ConnectUriStatus::Ready);

                // 3. Unknown third-party origin without confirm -> ConfirmationRequired.
                let Response::ConnectUri(unconfirmed) = request(
                    &addr,
                    &Request::ConnectUri {
                        uri: "agentscm://connect?hub=https://third-party.example".into(),
                        confirmed: false,
                    },
                )
                .await
                .unwrap() else {
                    panic!("expected ConnectUri response");
                };
                assert_eq!(
                    unconfirmed.trust,
                    crate::client_uri::OriginTrust::RequiresConfirmation
                );
                assert_eq!(
                    unconfirmed.status,
                    crate::client_uri::ConnectUriStatus::ConfirmationRequired
                );

                // 4. Unknown third-party origin with confirm -> Ready.
                let Response::ConnectUri(confirmed) = request(
                    &addr,
                    &Request::ConnectUri {
                        uri: "agentscm://connect?hub=https://third-party.example".into(),
                        confirmed: true,
                    },
                )
                .await
                .unwrap() else {
                    panic!("expected ConnectUri response");
                };
                assert_eq!(
                    confirmed.trust,
                    crate::client_uri::OriginTrust::RequiresConfirmation
                );
                assert_eq!(confirmed.status, crate::client_uri::ConnectUriStatus::Ready);

                // 5. Malicious URI with raw token param -> Response::Error without echoing secret.
                let Response::Error { message } = request(
                    &addr,
                    &Request::ConnectUri {
                        uri: "agentscm://connect?hub=https://app.agentscm.ai&token=leak_me_123"
                            .into(),
                        confirmed: false,
                    },
                )
                .await
                .unwrap() else {
                    panic!("expected Error response");
                };
                assert!(!message.contains("leak_me_123"));

                server.stop().await;
            });
        });
    }
}
