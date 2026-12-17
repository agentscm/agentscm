use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::*;

fn git_repo(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    root.canonicalize().unwrap()
}

fn test_connection(root: &Path, repo: &str) -> Connection {
    Connection {
        root: root.canonicalize().unwrap(),
        origin_host: "example.test".into(),
        hub: "https://hub.example.test".into(),
        repo: repo.into(),
        token_file: std::env::temp_dir().join(format!("{}-token", repo.replace('/', "-"))),
        report_completion: false,
        owned_token_id: None,
        owned_token_expires_at: None,
        agents: Vec::new(),
    }
}

#[test]
fn generic_edit_paths_extracts_bounded_paths_and_rejects_invalid_inputs() {
    assert_eq!(edit_paths("generic", &json!({})).unwrap(), Vec::new());
    assert_eq!(
        edit_paths("generic", &json!({"event": "start", "paths": null})).unwrap(),
        Vec::new()
    );
    assert_eq!(
        edit_paths("generic", &json!({"event": "check", "paths": []})).unwrap(),
        Vec::new()
    );
    assert_eq!(
        edit_paths(
            "generic",
            &json!({"event": "check", "paths": ["src/a.rs", "src/b.rs"]})
        )
        .unwrap(),
        vec![
            EditPath {
                header: None,
                path: "src/a.rs".into(),
            },
            EditPath {
                header: None,
                path: "src/b.rs".into(),
            },
        ]
    );

    let max_len_path = "a".repeat(1024);
    assert_eq!(
        edit_paths("generic", &json!({"paths": [max_len_path]}))
            .unwrap()
            .len(),
        1
    );

    let max_count: Vec<String> = (0..MAX_EDIT_PATHS)
        .map(|i| format!("src/f{i}.rs"))
        .collect();
    assert_eq!(
        edit_paths("generic", &json!({"paths": max_count}))
            .unwrap()
            .len(),
        MAX_EDIT_PATHS
    );

    let too_many: Vec<String> = (0..=MAX_EDIT_PATHS)
        .map(|i| format!("src/f{i}.rs"))
        .collect();
    assert_eq!(
        edit_paths("generic", &json!({"paths": too_many})),
        Err("too many edit paths".into())
    );

    let oversized_path = "a".repeat(1025);
    for bad in [
        json!({"paths": "src/a.rs"}),
        json!({"paths": 42}),
        json!({"paths": {}}),
        json!({"paths": [123]}),
        json!({"paths": [null]}),
        json!({"paths": [""]}),
        json!({"paths": ["src/\na.rs"]}),
        json!({"paths": ["src/\0a.rs"]}),
        json!({"paths": [oversized_path]}),
    ] {
        assert_eq!(
            edit_paths("generic", &bad),
            Err("edit path not understood".into()),
            "{bad}"
        );
    }
}

#[test]
fn generic_routes_multi_root_paths_and_sanitizes_fields() {
    assert!(generic_route("generic"));
    let dir = tempfile::tempdir().unwrap();
    let repo_a = git_repo(dir.path(), "repo-a");
    let repo_b = git_repo(dir.path(), "repo-b");
    let connections = [
        test_connection(&repo_a, "acme/alpha"),
        test_connection(&repo_b, "acme/beta"),
    ];

    // Relative paths resolve against `cwd` and strip `cwd` and private fields.
    let rel_payload = json!({
        "event": "check",
        "agent": "vscode",
        "session": "ide-session-1",
        "cwd": repo_a,
        "paths": ["src/a.rs", "src/b.rs"],
        "content": "PRIVATE_FILE_BODY",
        "secret": "do-not-send"
    });
    let routed = route_client_with("generic", &rel_payload, &connections).unwrap();
    assert_eq!(routed.endpoint_agent, "generic");
    assert_eq!(routed.connection.repo, "acme/alpha");
    assert_eq!(routed.checkout, repo_a);
    assert_eq!(
        routed.payload,
        json!({
            "agent": "vscode",
            "event": "check",
            "session": "ide-session-1",
            "paths": ["src/a.rs", "src/b.rs"]
        })
    );
    let sent = routed.payload.to_string();
    assert!(!sent.contains(&repo_a.to_string_lossy().into_owned()));
    assert!(!sent.contains("PRIVATE_FILE_BODY"));
    assert!(!sent.contains("do-not-send"));

    // Multi-root workspace: absolute path in repo_b resolves cleanly without `cwd`.
    let abs_in_b = repo_b.join("lib").join("mod.rs");
    let multi_root_payload = json!({
        "event": "check",
        "agent": "windsurf",
        "workspace_roots": [&repo_a, &repo_b],
        "paths": [abs_in_b]
    });
    let routed_b = route_client_with("generic", &multi_root_payload, &connections).unwrap();
    assert_eq!(routed_b.endpoint_agent, "generic");
    assert_eq!(routed_b.connection.repo, "acme/beta");
    assert_eq!(
        routed_b.payload,
        json!({
            "agent": "windsurf",
            "event": "check",
            "paths": ["lib/mod.rs"]
        })
    );

    // Cross-repository path lists are rejected.
    let cross_repo = json!({
        "event": "check",
        "paths": [repo_a.join("a.rs"), repo_b.join("b.rs")]
    });
    assert_eq!(
        route_client_with("generic", &cross_repo, &connections)
            .unwrap_err()
            .as_str(),
        "edit crosses configured repositories"
    );

    // Unregistered nested Git checkouts cannot inherit parent credentials.
    let nested = git_repo(&repo_a, "nested-unregistered");
    let nested_edit = json!({
        "event": "check",
        "cwd": repo_a,
        "paths": [nested.join("src/secret.rs")]
    });
    assert_eq!(
        route_client_with("generic", &nested_edit, &connections)
            .unwrap_err()
            .as_str(),
        "edit path belongs to another Git checkout"
    );

    // Relative path ambiguous across two workspace roots without `cwd` is rejected.
    let ambiguous = json!({
        "event": "check",
        "workspace_roots": [&repo_a, &repo_b],
        "paths": ["src/shared.rs"]
    });
    assert_eq!(
        route_client_with("generic", &ambiguous, &connections)
            .unwrap_err()
            .as_str(),
        "repository route is ambiguous"
    );
}

#[test]
fn generic_sanitized_client_validates_events_agents_and_redacts_secrets() {
    for bad in [json!({}), json!({"event": "bogus"}), json!({"event": 123})] {
        assert_eq!(
            sanitized_client("generic", &bad, &[]),
            Err("hook event not recognised".into())
        );
    }

    let normalized_agent = sanitized_client(
        "generic",
        &json!({
            "event": "start",
            "agent": "My IDE",
            "session": "",
            "task": "Fix GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789 auth"
        }),
        &[],
    )
    .unwrap();
    assert_eq!(normalized_agent["agent"], "generic");
    assert_eq!(normalized_agent["event"], "start");
    assert!(normalized_agent.get("session").is_none());
    let task = normalized_agent["task"].as_str().unwrap();
    assert!(!task.contains("ghp_abc"), "{task}");
    assert!(task.contains("Fix "), "{task}");

    let waiting = sanitized_client(
        "generic",
        &json!({
            "event": "waiting",
            "agent": "cline",
            "reason": "permission",
            "asks": "Allow GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789 deploy?",
            "extra": "dropped"
        }),
        &[],
    )
    .unwrap();
    assert_eq!(waiting["agent"], "cline");
    assert_eq!(waiting["event"], "waiting");
    assert_eq!(waiting["reason"], "permission");
    assert!(waiting.get("extra").is_none());
    assert!(!waiting["asks"].as_str().unwrap().contains("ghp_abc"));

    let activity = sanitized_client(
        "generic",
        &json!({"event": "activity", "phase": "start"}),
        &[],
    )
    .unwrap();
    assert_eq!(
        activity,
        json!({"agent": "generic", "event": "activity", "phase": "start"})
    );
}

#[test]
fn generic_reply_allowlists_fields_and_merges_local_notes() {
    assert_eq!(
        generic_reply(json!({"status": "fyi", "text": "overlap warning", "extra": "drop"})),
        json!({"status": "fyi", "text": "overlap warning"})
    );
    assert_eq!(
        generic_reply(json!({"status": "stop", "text": "occupied"})),
        json!({"status": "stop", "text": "occupied"})
    );
    assert_eq!(
        generic_reply(json!({"status": "bogus", "text": "x"})),
        json!({"status": "unknown", "text": "x"})
    );

    let clean = json!({"status": "clean", "text": ""});
    assert_eq!(
        with_note(clean.clone(), "generic", &json!({}), "AgentSCM: conflict"),
        json!({"status": "fyi", "text": "AgentSCM: conflict"})
    );
    assert_eq!(
        with_local_note(clean, "generic", &json!({}), "AgentSCM: local"),
        json!({"status": "fyi", "text": "AgentSCM: local"})
    );
    let fyi = json!({"status": "fyi", "text": "peer hold"});
    assert_eq!(
        with_local_note(fyi, "generic", &json!({}), "local"),
        json!({"status": "fyi", "text": "peer hold\n\nlocal"})
    );

    // Fail-open outputs stay `{}`.
    assert_eq!(
        unknown_output("generic", &json!({"event": "check"}), "no token"),
        json!({})
    );
    assert_eq!(
        with_local_note(json!({}), "generic", &json!({}), "local"),
        json!({})
    );

    let long_text = "x".repeat(agentscm::hub::hook::CONTEXT_LIMIT + 50);
    let bounded = within_context_limit(json!({"status": "fyi", "text": long_text}));
    assert!(
        bounded["text"].as_str().unwrap().encode_utf16().count()
            <= agentscm::hub::hook::CONTEXT_LIMIT
    );
}

#[test]
fn silent_hook_mode_defaults_off_for_generic_and_respects_overrides() {
    for agent in ["generic", "GENERIC"] {
        assert!(!silent_hook_mode_with_env(agent, None));
        assert!(!silent_hook_mode_with_env(agent, Some("")));
        assert!(!silent_hook_mode_with_env(agent, Some("   ")));
        assert!(!silent_hook_mode_with_env(agent, Some("verbose")));
        assert!(!silent_hook_mode_with_env(agent, Some("0")));
        assert!(silent_hook_mode_with_env(agent, Some("silent")));
        assert!(silent_hook_mode_with_env(agent, Some("1")));
    }
}

#[cfg(unix)]
fn init_real_git_repo(dir: &Path, branch: &str) -> PathBuf {
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    for args in [
        &["init", "--quiet"][..],
        &["checkout", "-b", branch],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(&root)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    root.canonicalize().unwrap()
}

#[cfg(unix)]
fn write_isolated_connection(config_home: &Path, root: &Path, hub: &str, token: &str) {
    use std::os::unix::fs::PermissionsExt;
    let agentscm_dir = config_home.join("agentscm");
    std::fs::create_dir_all(&agentscm_dir).unwrap();
    let token_file = config_home.join("client.token");
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let saved = json!({
        "version": 1,
        "connections": [{
            "root": root,
            "origin_host": "github.com",
            "hub": hub,
            "repo": "acme/widgets",
            "token_file": token_file
        }]
    });
    std::fs::write(agentscm_dir.join("connections.json"), saved.to_string()).unwrap();
}

#[cfg(unix)]
#[test]
fn generic_client_connection_routes_via_relay_warns_on_overlap_and_never_auto_claims() {
    crate::client_config::in_isolated_config_home(|config_home| {
        use agentscm::backend::LocalBackend;
        use agentscm::hub::store::{self, ForgeIdentity, mint_bound_agent_token, unix_now};
        use agentscm::hub::work::{WorkOverviewQuery, WorkRole, WorkStart};
        use agentscm::hub::{HubState, router};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let repo_dir = tempfile::tempdir().unwrap();
            let root = init_real_git_repo(repo_dir.path(), "feat/ide-save");

            let store = store::open(&format!(
                "sqlite://{}",
                repo_dir.path().join("hub.sqlite").display()
            ))
            .unwrap();
            let user = store
                .upsert_user(
                    &ForgeIdentity {
                        provider: "github".into(),
                        host: "github.com".into(),
                        user_id: 42,
                    },
                    "human",
                )
                .unwrap();
            let peer = store
                .upsert_user(
                    &ForgeIdentity {
                        provider: "github".into(),
                        host: "github.com".into(),
                        user_id: 43,
                    },
                    "peer",
                )
                .unwrap();
            let (ide_token_id, ide_secret, _) = mint_bound_agent_token(
                &*store,
                &user.id,
                "generic",
                "acme/widgets",
                101,
                3600,
                false,
            )
            .unwrap();
            let (peer_token_id, _, _) = mint_bound_agent_token(
                &*store,
                &peer.id,
                "claude",
                "acme/widgets",
                101,
                3600,
                false,
            )
            .unwrap();

            // Peer agent holds src/shared.rs via active Work.
            store
                .work_start(
                    &peer_token_id,
                    &WorkStart {
                        issue_choice: None,
                        work_id: None,
                        source: None,
                        request_key: Some("peer-work-1".into()),
                        title: "Edit shared module".into(),
                        description: None,
                        session: "peer-sess-1".into(),
                        role: WorkRole::Lead,
                        scope: vec!["src/shared.rs".into()],
                        branch: Some("feat/peer".into()),
                        worktree: None,
                        checkout_id: None,
                        next_action: None,
                        depends_on: Vec::new(),
                        related_work: Vec::new(),
                        takeover_generation: None,
                        preflight: None,
                    },
                    unix_now(),
                )
                .unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let hub_url = format!("http://{}", listener.local_addr().unwrap());
            let app = router(HubState::new(
                store.clone(),
                Arc::new(LocalBackend::open(repo_dir.path().join("objects")).unwrap()),
            ));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            write_isolated_connection(config_home, &root, &hub_url, ide_secret.expose());

            // Spawn hook_relay and wait until it owns the socket so try_forward uses it.
            let address = Address::new(config_home, &hub_url).unwrap();
            let relay = hook_relay::Relay::spawn(address);
            let activity = relay.activity();
            let wait_until = Instant::now() + Duration::from_secs(2);
            while !activity.owner() && Instant::now() < wait_until {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(activity.owner(), "hook_relay did not bind in time");

            let run_check = |paths: Value| {
                let payload = json!({
                    "event": "check",
                    "agent": "vscode",
                    "cwd": root,
                    "paths": paths
                });
                let body = serde_json::to_vec(&payload).unwrap();
                let flags = RouteFlags {
                    client_connection: true,
                    destination_args: false,
                    no_auto_claim: true,
                };
                async move {
                    answer(
                        "generic",
                        (None, None),
                        flags,
                        None,
                        Ok(None),
                        Instant::now(),
                        (body, payload),
                        Arc::new(Value::Null),
                    )
                    .await
                }
            };

            // 1. Overlapping save returns {"status": "fyi", "text": "..."} with peer warning.
            let overlap_reply = run_check(json!([root.join("src/shared.rs")])).await;
            assert_eq!(overlap_reply["status"], "fyi", "{overlap_reply}");
            let text = overlap_reply["text"].as_str().unwrap_or_default();
            assert!(text.contains("src/shared.rs"), "{overlap_reply}");
            assert!(text.contains("Edit shared module"), "{overlap_reply}");

            // 2. Unheld human save returns {"status": "clean", "text": ""} and creates ZERO Work holds.
            let clean_reply = run_check(json!([root.join("src/human_only.rs")])).await;
            assert_eq!(
                clean_reply,
                json!({"status": "clean", "text": ""}),
                "{clean_reply}"
            );

            // Confirm no silent_auto_claim created Work for the generic token.
            let overview = store
                .work_overview(&ide_token_id, &WorkOverviewQuery::default(), unix_now())
                .unwrap();
            assert!(
                overview
                    .current
                    .iter()
                    .all(|item| item.lead_token != ide_token_id),
                "generic human save must never auto-claim Work: {:?}",
                overview.current
            );

            // Confirm announce_reading still announced the edited path for peer visibility.
            let intents = store
                .live_intents(
                    &store::repository_scope("github.com", "acme/widgets", Some(101)),
                    unix_now(),
                    10,
                )
                .unwrap();
            assert!(
                intents
                    .iter()
                    .any(|intent| intent.via.contains(&"hook:vscode".to_owned())
                        && intent.paths.contains(&"src/human_only.rs".to_owned())),
                "expected announce_reading intent for human save: {intents:?}"
            );

            // Confirm the hook_relay served our generic calls (idle_for reset recently).
            assert!(activity.idle_for() < Duration::from_secs(2));

            relay.drain().await;
            server.abort();
        });
    });
}

#[cfg(unix)]
#[test]
fn generic_forwarded_request_omits_silent_header_and_sends_branch_and_sanitized_body() {
    crate::client_config::in_isolated_config_home(|config_home| {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub_url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                let n = stream.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let content_len: usize = head
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while buf.len() < head_end + content_len {
                let n = stream.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = buf[head_end..head_end + content_len].to_vec();
            let _ = tx.send((head, body));
            let resp = r#"{"status":"fyi","text":"overlap noted","extra":"drop"}"#;
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            );
            let _ = stream.write_all(raw.as_bytes());
        });

        let repo_dir = tempfile::tempdir().unwrap();
        let root = init_real_git_repo(repo_dir.path(), "feat/generic-branch");
        write_isolated_connection(config_home, &root, &hub_url, "synthetic-secret");

        let payload = json!({
            "event": "check",
            "agent": "vscode",
            "cwd": root,
            "paths": [root.join("src/file.rs")],
            "content": "PRIVATE_CONTENT"
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let reply = rt.block_on(answer(
            "generic",
            (None, None),
            RouteFlags {
                client_connection: true,
                destination_args: false,
                no_auto_claim: true,
            },
            None,
            Ok(None),
            Instant::now(),
            (serde_json::to_vec(&payload).unwrap(), payload),
            Arc::new(Value::Null),
        ));
        assert_eq!(reply, json!({"status": "fyi", "text": "overlap noted"}));

        let (head, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let lower_head = head.to_ascii_lowercase();
        assert!(
            lower_head.starts_with("post /v1/hub/hook/generic?repo=acme%2fwidgets "),
            "{head}"
        );
        assert!(
            !lower_head.contains("x-agentscm-hook-mode:"),
            "silent header must not be sent for generic IDE hooks: {head}"
        );
        assert!(
            lower_head.contains("x-agentscm-branch: feat/generic-branch"),
            "branch header expected: {head}"
        );
        let sent_json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            sent_json,
            json!({"agent": "vscode", "event": "check", "paths": ["src/file.rs"]})
        );
        let _ = server.join();
    });
}

#[test]
#[ignore = "subprocess helper for generic_cli_fail_open_always_exits_zero"]
fn generic_run_unparsed_child() {
    let args: Vec<String> = std::env::var("AGENTSCM_GENERIC_TEST_ARGS")
        .unwrap()
        .split('\n')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(run_unparsed(args));
}

#[test]
fn generic_cli_fail_open_always_exits_zero_when_unconfigured_or_hub_unreachable() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let run_child = |home: &Path, args: &[&str], stdin_body: &[u8], extra_env: &[(&str, &str)]| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "hook_cli::generic_test::generic_run_unparsed_child",
            "--ignored",
            "--nocapture",
        ])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home)
        .env("AGENTSCM_GENERIC_TEST_ARGS", args.join("\n"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(stdin_body).unwrap();
        child.wait_with_output().unwrap()
    };

    // 1. No connections.json configured -> exits 0 with valid JSON `{}`.
    let home_unconfigured = tempfile::tempdir().unwrap();
    let repo_unconfigured = git_repo(home_unconfigured.path(), "unconfigured");
    let payload = json!({
        "event": "check",
        "agent": "vscode",
        "cwd": repo_unconfigured,
        "paths": ["src/a.rs"]
    });
    let out = run_child(
        home_unconfigured.path(),
        &["generic", "--client-connection"],
        payload.to_string().as_bytes(),
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last_line = stdout.lines().last().unwrap_or("");
    assert_eq!(serde_json::from_str::<Value>(last_line).unwrap(), json!({}));

    // 2. Unreachable Hub with a configured connection -> exits 0 fail-open with `{}`.
    #[cfg(unix)]
    {
        let home_offline = tempfile::tempdir().unwrap();
        let repo_offline = init_real_git_repo(home_offline.path(), "main");
        write_isolated_connection(
            home_offline.path(),
            &repo_offline,
            "http://127.0.0.1:9",
            "synthetic-secret",
        );
        let offline_payload = json!({
            "event": "check",
            "agent": "vscode",
            "cwd": repo_offline,
            "paths": [repo_offline.join("src/a.rs")]
        });
        let out = run_child(
            home_offline.path(),
            &["generic", "--client-connection", "--no-auto-claim"],
            offline_payload.to_string().as_bytes(),
            &[("AGENTSCM_HOOK_MODE", "silent")],
        );
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let last_line = stdout.lines().last().unwrap_or("");
        assert_eq!(serde_json::from_str::<Value>(last_line).unwrap(), json!({}));
    }

    // 3. Invalid flag combination (--client-connection + --hub-url) -> exits 0 fail-open with `{}`.
    let out = run_child(
        home_unconfigured.path(),
        &[
            "generic",
            "--client-connection",
            "--hub-url",
            "https://hub.example.test",
        ],
        b"{}",
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last_line = stdout.lines().last().unwrap_or("");
    assert_eq!(serde_json::from_str::<Value>(last_line).unwrap(), json!({}));
}

#[test]
fn gemini_before_agent_note_uses_additional_context_without_mutating_system_message() {
    let payload = json!({
        "hook_event_name": "BeforeAgent",
        "session_id": "gemini-1",
        "prompt": "Where is reconcile_invoice_delta defined?"
    });
    let from_empty = with_local_note(json!({}), "gemini", &payload, "slice body");
    assert_eq!(
        from_empty,
        json!({
            "hookSpecificOutput": {
                "hookEventName": "BeforeAgent",
                "additionalContext": "slice body"
            }
        })
    );

    // Even if a reply already carries systemMessage, BeforeAgent must leave it untouched.
    let existing = json!({"systemMessage": "static warning"});
    let updated = with_local_note(existing, "gemini", &payload, "slice body");
    assert_eq!(updated["systemMessage"], "static warning");
    assert_eq!(
        updated["hookSpecificOutput"],
        json!({
            "hookEventName": "BeforeAgent",
            "additionalContext": "slice body"
        })
    );
}

#[test]
fn cursor_pre_compact_advisory_respects_ceiling_and_amortization_boundaries() {
    // Below 85% ceiling -> emits modeled advisory.
    for payload in [
        json!({
            "hook_event_name": "preCompact",
            "context_usage_percent": 45.0,
            "context_tokens": 90_000,
            "context_window_size": 200_000
        }),
        json!({
            "hook_event_name": "preCompact",
            "context_usage_percent": 84.9,
            "context_window_size": 200_000
        }),
        json!({
            "hook_event_name": "preCompact",
            "context_tokens": 80_000,
            "context_window_size": 200_000
        }),
    ] {
        let advisory = observe_cursor_pre_compact(&payload)
            .expect("below-ceiling Cursor preCompact must emit advisory");
        assert!(advisory.contains("defer mid-session compaction"));
        assert!(advisory.contains("modeled"));
        let reply = with_cursor_user_message(json!({}), &advisory);
        assert_eq!(reply["user_message"], advisory);
        assert!(reply.get("additional_context").is_none());
        assert!(reply.get("systemMessage").is_none());
    }

    // At/above 85% ceiling, long amortizing horizon, or missing/invalid telemetry -> None.
    for payload in [
        json!({
            "hook_event_name": "preCompact",
            "context_usage_percent": 85.0,
            "context_window_size": 200_000
        }),
        json!({
            "hook_event_name": "preCompact",
            "context_usage_percent": 92.5,
            "context_window_size": 200_000
        }),
        json!({
            "hook_event_name": "preCompact",
            "context_tokens": 170_000,
            "context_window_size": 200_000
        }),
        json!({
            "hook_event_name": "preCompact",
            "context_tokens": 100_000,
            "context_window_size": 200_000,
            "post_compaction_tokens": 20_000,
            "remaining_turns": 20
        }),
        json!({"hook_event_name": "preCompact", "conversation_id": "bare"}),
        json!({"hook_event_name": "preCompact", "context_usage_percent": 0.0}),
        json!({"hook_event_name": "preCompact", "context_usage_percent": -5.0}),
    ] {
        assert!(
            observe_cursor_pre_compact(&payload).is_none(),
            "expected Cursor preCompact allowed / fail-open for {payload}"
        );
    }
}
