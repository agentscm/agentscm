use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::StatusCode;
use axum::response::Json;
use axum::routing::get;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{
    CloudAgent, CloudEnv, CloudInitArgs, ProbedToken, SnippetAgent, detect_cloud_env,
    discover_repos, probe_token, render_hook_snippet, resolve_snippet_hub_from, resolve_token_from,
    run_init_with, valid_env_var_name,
};

#[test]
fn detects_cloud_environments_and_default_agents() {
    let dir = tempfile::tempdir().unwrap();
    let empty_env = |_: &str| None;

    let mut map = HashMap::from([("CLAUDE_CODE_REMOTE", "1")]);
    assert_eq!(
        detect_cloud_env(|k| map.get(k).map(|v| (*v).to_owned()), Some(dir.path())),
        (CloudEnv::ClaudeCodeRemote, CloudAgent::Claude)
    );

    map.clear();
    map.insert("CODEX_CLOUD", "true");
    assert_eq!(
        detect_cloud_env(|k| map.get(k).map(|v| (*v).to_owned()), Some(dir.path())),
        (CloudEnv::CodexCloud, CloudAgent::Codex)
    );

    map.clear();
    map.insert("CODESPACES", "true");
    assert_eq!(
        detect_cloud_env(|k| map.get(k).map(|v| (*v).to_owned()), Some(dir.path())),
        (CloudEnv::Codespaces, CloudAgent::Mcp)
    );

    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    assert_eq!(
        detect_cloud_env(|k| map.get(k).map(|v| (*v).to_owned()), Some(dir.path())),
        (CloudEnv::Codespaces, CloudAgent::Claude)
    );
    assert_eq!(
        detect_cloud_env(empty_env, Some(dir.path())),
        (CloudEnv::Generic, CloudAgent::Claude)
    );

    std::fs::create_dir_all(dir.path().join(".gemini/jetski")).unwrap();
    assert_eq!(
        detect_cloud_env(empty_env, Some(dir.path())),
        (CloudEnv::Antigravity, CloudAgent::Antigravity)
    );
}

#[test]
fn resolves_token_env_precedence_and_validates_name() {
    assert!(valid_env_var_name("AGENTSCM_CLOUD_TOKEN"));
    assert!(valid_env_var_name("_MY_TOKEN_2"));
    assert!(!valid_env_var_name(""));
    assert!(!valid_env_var_name("123BAD"));
    assert!(!valid_env_var_name("BAD-NAME"));
    assert!(!valid_env_var_name("BAD$NAME"));

    let both = HashMap::from([
        ("AGENTSCM_CLOUD_TOKEN", "  cloud-secret  "),
        ("AGENTSCM_TOKEN", "fallback-secret"),
    ]);
    let (checked, found) =
        resolve_token_from(None, |k| both.get(k).map(|v| (*v).to_owned())).unwrap();
    assert_eq!(checked, vec!["AGENTSCM_CLOUD_TOKEN", "AGENTSCM_TOKEN"]);
    assert_eq!(
        found,
        Some(("AGENTSCM_CLOUD_TOKEN".into(), "cloud-secret".into()))
    );

    let fallback = HashMap::from([
        ("AGENTSCM_CLOUD_TOKEN", "   "),
        ("AGENTSCM_TOKEN", "fallback-secret"),
    ]);
    let (_, found) =
        resolve_token_from(None, |k| fallback.get(k).map(|v| (*v).to_owned())).unwrap();
    assert_eq!(
        found,
        Some(("AGENTSCM_TOKEN".into(), "fallback-secret".into()))
    );

    let custom = HashMap::from([("CUSTOM_TOKEN", "custom-secret")]);
    let (checked, found) = resolve_token_from(Some("CUSTOM_TOKEN"), |k| {
        custom.get(k).map(|v| (*v).to_owned())
    })
    .unwrap();
    assert_eq!(checked, vec!["CUSTOM_TOKEN"]);
    assert_eq!(found, Some(("CUSTOM_TOKEN".into(), "custom-secret".into())));

    assert!(resolve_token_from(Some("BAD-VAR"), |_| None).is_err());
}

fn init_git_repo(path: &std::path::Path) {
    std::fs::create_dir_all(path).unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(path)
        .status()
        .unwrap();
    assert!(status.success(), "git init failed in {}", path.display());
}

#[test]
fn discovers_single_and_nested_git_repositories() {
    let workspace = tempfile::tempdir().unwrap();
    let repo_a = workspace.path().join("repo-a");
    let repo_b = workspace.path().join("org/repo-b");
    let skipped = workspace.path().join("node_modules/ignored-repo");
    init_git_repo(&repo_a);
    init_git_repo(&repo_b);
    init_git_repo(&skipped);

    // Scanning the workspace root finds depth-1 and depth-2 repos, skipping node_modules.
    let discovered = discover_repos(workspace.path()).unwrap();
    let want_a = repo_a.canonicalize().unwrap();
    let want_b = repo_b.canonicalize().unwrap();
    let mut expected = vec![want_a.clone(), want_b];
    expected.sort();
    assert_eq!(discovered, expected);

    // Scanning inside a single repo returns just that repo.
    let single = discover_repos(&repo_a).unwrap();
    assert_eq!(single, vec![want_a]);

    // Non-existent path errors cleanly.
    assert!(discover_repos(&workspace.path().join("does-not-exist")).is_err());
}

#[test]
fn renders_zero_binary_http_hook_snippets() {
    let claude = render_hook_snippet(
        "https://hub.example.com/",
        SnippetAgent::Claude,
        "acme/widgets",
        "AGENTSCM_CLOUD_TOKEN",
    );
    let parsed: Value = serde_json::from_str(&claude).expect("claude snippet must be valid JSON");
    assert!(parsed["hooks"]["SessionStart"].is_array());
    assert!(parsed["hooks"]["PreToolUse"].is_array());
    assert!(parsed["hooks"]["PostToolUse"].is_array());
    assert!(parsed["hooks"]["UserPromptSubmit"].is_array());
    assert!(parsed["hooks"]["Stop"].is_array());
    assert!(parsed["hooks"]["SessionEnd"].is_array());
    let cmd = parsed["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(cmd.contains("https://hub.example.com/v1/hub/hook/claude"));
    assert!(cmd.contains("Authorization: Bearer $AGENTSCM_CLOUD_TOKEN"));
    assert!(cmd.contains("x-agentscm-repo: acme/widgets"));
    assert!(cmd.contains("X-AgentSCM-Hook-Mode: silent"));
    assert!(cmd.contains("|| echo '{}'"));

    let codex = render_hook_snippet(
        "https://hub.example.com",
        SnippetAgent::Codex,
        "acme/widgets",
        "MY_TOKEN",
    );
    let parsed_codex: Value =
        serde_json::from_str(&codex).expect("codex snippet must be valid JSON");
    assert!(parsed_codex["hooks"]["SessionEnd"].is_array());
    let codex_cmd = parsed_codex["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(codex_cmd.contains("https://hub.example.com/v1/hub/hook/codex"));
    assert!(codex_cmd.contains("Authorization: Bearer $MY_TOKEN"));
    assert!(codex_cmd.contains("X-AgentSCM-Hook-Mode: silent"));

    let generic = render_hook_snippet(
        "https://hub.example.com",
        SnippetAgent::Generic,
        "acme/widgets",
        "AGENTSCM_CLOUD_TOKEN",
    );
    assert!(generic.starts_with("curl -fsS "));
    assert!(generic.contains("https://hub.example.com/v1/hub/hook/generic"));
    assert!(generic.contains("x-agentscm-repo: acme/widgets"));
    assert!(generic.contains("X-AgentSCM-Hook-Mode: silent"));
}

#[test]
fn resolves_and_validates_snippet_hub_url() {
    let empty = |_: &str| None;
    assert_eq!(
        resolve_snippet_hub_from(None, empty).unwrap(),
        "https://hub.example.com"
    );
    assert_eq!(
        resolve_snippet_hub_from(Some("https://hub.acme.dev/"), empty).unwrap(),
        "https://hub.acme.dev"
    );
    let env_hub = |k: &str| (k == "AGENTSCM_HUB").then(|| "https://env-hub.acme.dev/".to_owned());
    assert_eq!(
        resolve_snippet_hub_from(None, env_hub).unwrap(),
        "https://env-hub.acme.dev"
    );
    assert!(resolve_snippet_hub_from(Some("not a url"), empty).is_err());
    let bad_env = |k: &str| (k == "AGENTSCM_HUB").then(|| "not a url".to_owned());
    assert!(resolve_snippet_hub_from(None, bad_env).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_init_fails_open_without_token_and_fails_hard_with_require_token() {
    let dir = tempfile::tempdir().unwrap();
    let missing_var = "AGENTSCM_TEST_UNSET_CLOUD_TOKEN_930";

    // Fail-open by default (exits cleanly with Ok(())).
    let ok = run_init_with(
        CloudInitArgs {
            hub: Some("https://hub.example.com".into()),
            token_env: Some(missing_var.into()),
            agent: CloudAgent::Auto,
            dir: Some(dir.path().to_path_buf()),
            require_token: false,
            print_http_hook: true,
            json: true,
        },
        |_| None,
    )
    .await;
    assert!(ok.is_ok(), "expected fail-open without token, got: {ok:?}");

    // Fail-hard when --require-token is set.
    let err = run_init_with(
        CloudInitArgs {
            hub: Some("https://hub.example.com".into()),
            token_env: Some(missing_var.into()),
            agent: CloudAgent::Auto,
            dir: Some(dir.path().to_path_buf()),
            require_token: true,
            print_http_hook: false,
            json: false,
        },
        |_| None,
    )
    .await;
    assert!(err.is_err(), "expected error with --require-token");
}

async fn spawn_mock_hub(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_token_classifies_device_single_repo_older_hub_read_only_and_errors() {
    let device_hub = spawn_mock_hub(Router::new().route(
        "/v1/hub/device",
        get(|| async { (StatusCode::OK, Json(json!({"device": {"id": "dev_1"}}))) }),
    ))
    .await;
    assert_eq!(
        probe_token(&device_hub, "secret").await.unwrap(),
        ProbedToken::DeviceCredential
    );

    // Both 401 and 404 (older Hub without computer sign-in) fall through to /v1/hub/whoami.
    for device_status in [StatusCode::UNAUTHORIZED, StatusCode::NOT_FOUND] {
        let agent_hub = spawn_mock_hub(
            Router::new()
                .route(
                    "/v1/hub/device",
                    get(move || async move {
                        (device_status, Json(json!({"error": "not_found_or_unauth"})))
                    }),
                )
                .route(
                    "/v1/hub/whoami",
                    get(|| async {
                        (
                            StatusCode::OK,
                            Json(json!({"token": {"repository": "acme/widgets", "read_only": false}})),
                        )
                    }),
                ),
        )
        .await;
        assert_eq!(
            probe_token(&agent_hub, "secret").await.unwrap(),
            ProbedToken::SingleRepoAgentToken {
                repository: "acme/widgets".into()
            }
        );
    }

    // Read-only token is rejected cleanly.
    let read_only_hub = spawn_mock_hub(
        Router::new()
            .route(
                "/v1/hub/device",
                get(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "unauthorized"})),
                    )
                }),
            )
            .route(
                "/v1/hub/whoami",
                get(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({"token": {"repository": "acme/widgets", "read_only": true}})),
                    )
                }),
            ),
    )
    .await;
    assert!(matches!(
        probe_token(&read_only_hub, "secret").await.unwrap(),
        ProbedToken::Rejected(msg) if msg.contains("read-only")
    ));

    // Malformed repository in whoami reply fails validation.
    let bad_repo_hub = spawn_mock_hub(
        Router::new()
            .route(
                "/v1/hub/device",
                get(|| async { (StatusCode::UNAUTHORIZED, Json(json!({}))) }),
            )
            .route(
                "/v1/hub/whoami",
                get(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({"token": {"repository": "not a repo\n", "read_only": false}})),
                    )
                }),
            ),
    )
    .await;
    assert!(probe_token(&bad_repo_hub, "secret").await.is_err());

    // 401/403 returns Rejected with sanitized message; 503 returns Err (Unavailable), not Rejected.
    let rejected_hub = spawn_mock_hub(
        Router::new()
            .route(
                "/v1/hub/device",
                get(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"message": "sign in"})),
                    )
                }),
            )
            .route(
                "/v1/hub/whoami",
                get(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"message": "token\x1b[31m expired\nnow"})),
                    )
                }),
            ),
    )
    .await;
    let ProbedToken::Rejected(sanitized) = probe_token(&rejected_hub, "secret").await.unwrap()
    else {
        panic!("expected Rejected");
    };
    assert!(!sanitized.contains('\x1b') && !sanitized.contains('\n'));
    assert!(sanitized.contains("expired"));

    let outage_hub = spawn_mock_hub(Router::new().route(
        "/v1/hub/device",
        get(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"message": "hub restarting"})),
            )
        }),
    ))
    .await;
    assert!(
        probe_token(&outage_hub, "secret").await.is_err(),
        "5xx outage must return Err, not ProbedToken::Rejected"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_init_fails_fast_and_returns_error_on_rejected_token() {
    let workspace = tempfile::tempdir().unwrap();
    for name in ["repo-a", "repo-b", "repo-c"] {
        let path = workspace.path().join(name);
        init_git_repo(&path);
        let status = Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                &format!("https://github.com/acme/{name}.git"),
            ])
            .current_dir(&path)
            .status()
            .unwrap();
        assert!(status.success());
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_device = Arc::clone(&hits);
    let hits_whoami = Arc::clone(&hits);
    let hub = spawn_mock_hub(
        Router::new()
            .route(
                "/v1/hub/device",
                get(move || {
                    let hits = Arc::clone(&hits_device);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"message": "sign in required"})),
                        )
                    }
                }),
            )
            .route(
                "/v1/hub/whoami",
                get(move || {
                    let hits = Arc::clone(&hits_whoami);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"message": "credential rejected"})),
                        )
                    }
                }),
            ),
    )
    .await;

    let result = run_init_with(
        CloudInitArgs {
            hub: Some(hub),
            token_env: Some("AGENTSCM_CLOUD_TOKEN".into()),
            agent: CloudAgent::Auto,
            dir: Some(workspace.path().to_path_buf()),
            require_token: false,
            print_http_hook: false,
            json: true,
        },
        |k| (k == "AGENTSCM_CLOUD_TOKEN").then(|| "expired-synthetic-token".into()),
    )
    .await;

    assert!(result.is_err(), "expected non-zero error on rejected token");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "expected fail-fast after 1 device probe + 1 whoami probe across 3 repos"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_init_reports_single_repo_scope_mismatch_and_exits_error() {
    let workspace = tempfile::tempdir().unwrap();
    let repo_b = workspace.path().join("repo-b");
    init_git_repo(&repo_b);
    let status = Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo-b.git",
        ])
        .current_dir(&repo_b)
        .status()
        .unwrap();
    assert!(status.success());

    let hub = spawn_mock_hub(
        Router::new()
            .route(
                "/v1/hub/device",
                get(|| async { (StatusCode::UNAUTHORIZED, Json(json!({}))) }),
            )
            .route(
                "/v1/hub/whoami",
                get(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({"token": {"repository": "acme/repo-a", "read_only": false}})),
                    )
                }),
            ),
    )
    .await;

    let result = run_init_with(
        CloudInitArgs {
            hub: Some(hub),
            token_env: Some("AGENTSCM_CLOUD_TOKEN".into()),
            agent: CloudAgent::Auto,
            dir: Some(workspace.path().to_path_buf()),
            require_token: false,
            print_http_hook: false,
            json: true,
        },
        |k| (k == "AGENTSCM_CLOUD_TOKEN").then(|| "single-repo-synthetic-token".into()),
    )
    .await;
    assert!(
        result.is_err(),
        "expected non-zero error when single-repo token matches 0 discovered repos"
    );
}

#[cfg(unix)]
#[test]
fn wire_agent_mcp_returns_snippet_and_surfaces_errors() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    init_git_repo(&repo);

    let ok = super::wire_agent(CloudAgent::Mcp, Some(&repo));
    assert_eq!(
        ok.wired,
        Some(true),
        "expected mcp wiring to succeed: {:?}",
        ok.note
    );
    assert!(ok.note.is_none());
    let snippet = ok
        .mcp_snippet
        .expect("expected generated MCP snippet when agent == mcp");
    assert!(
        snippet.contains("mcp"),
        "expected MCP snippet content, got: {snippet}"
    );

    // Wiring against a file path (not a directory) fails and surfaces a note instead of claiming wired.
    let blocker = dir.path().join("not-a-dir");
    std::fs::write(&blocker, "file").unwrap();
    let failed = super::wire_agent(CloudAgent::Mcp, Some(&blocker));
    assert_eq!(failed.wired, Some(false));
    assert!(failed.note.is_some());
    assert!(failed.mcp_snippet.is_none());
}
