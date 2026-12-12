use std::collections::HashMap;
use std::process::Command;

use serde_json::Value;

use super::{
    CloudAgent, CloudEnv, CloudInitArgs, SnippetAgent, detect_cloud_env, discover_repos,
    render_hook_snippet, resolve_snippet_hub_from, resolve_token_from, run_init,
    valid_env_var_name,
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
    let cmd = parsed["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(cmd.contains("https://hub.example.com/v1/hub/hook/claude"));
    assert!(cmd.contains("Authorization: Bearer $AGENTSCM_CLOUD_TOKEN"));
    assert!(cmd.contains("x-agentscm-repo: acme/widgets"));
    assert!(cmd.contains("|| echo '{}'"));

    let codex = render_hook_snippet(
        "https://hub.example.com",
        SnippetAgent::Codex,
        "acme/widgets",
        "MY_TOKEN",
    );
    let parsed_codex: Value =
        serde_json::from_str(&codex).expect("codex snippet must be valid JSON");
    let codex_cmd = parsed_codex["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(codex_cmd.contains("https://hub.example.com/v1/hub/hook/codex"));
    assert!(codex_cmd.contains("Authorization: Bearer $MY_TOKEN"));

    let generic = render_hook_snippet(
        "https://hub.example.com",
        SnippetAgent::Generic,
        "acme/widgets",
        "AGENTSCM_CLOUD_TOKEN",
    );
    assert!(generic.starts_with("curl -fsS "));
    assert!(generic.contains("https://hub.example.com/v1/hub/hook/generic"));
    assert!(generic.contains("x-agentscm-repo: acme/widgets"));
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
    let ok = run_init(CloudInitArgs {
        hub: Some("https://hub.example.com".into()),
        token_env: Some(missing_var.into()),
        agent: CloudAgent::Auto,
        dir: Some(dir.path().to_path_buf()),
        require_token: false,
        print_http_hook: true,
        json: true,
    })
    .await;
    assert!(ok.is_ok(), "expected fail-open without token, got: {ok:?}");

    // Fail-hard when --require-token is set.
    let err = run_init(CloudInitArgs {
        hub: Some("https://hub.example.com".into()),
        token_env: Some(missing_var.into()),
        agent: CloudAgent::Auto,
        dir: Some(dir.path().to_path_buf()),
        require_token: true,
        print_http_hook: false,
        json: false,
    })
    .await;
    assert!(err.is_err(), "expected error with --require-token");
}
