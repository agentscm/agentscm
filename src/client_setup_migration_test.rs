use std::path::{Path, PathBuf};

use serde_json::json;

use super::*;

fn init_repo(dir: &Path) -> PathBuf {
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let status = std::process::Command::new("git")
        .current_dir(&root)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::canonicalize(&root).unwrap()
}

#[test]
fn claude_preflight_refuses_remote_mcp_in_home_claude_json_and_leaves_it_intact() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let root = init_repo(temp.path());

    let claude_json = home.join(".claude.json");
    let original = json!({
        "mcpServers": {
            "agentscm": {
                "type": "http",
                "url": "https://hub.example.com/mcp"
            }
        }
    })
    .to_string();
    std::fs::write(&claude_json, &original).unwrap();

    let err = crate::client_plugin::check_existing_claude_mcp_in(&root, Some(&home))
        .unwrap_err()
        .to_string();
    assert!(err.contains(".claude.json"), "{err}");
    assert!(err.contains("claude mcp remove agentscm"), "{err}");
    assert_eq!(std::fs::read_to_string(&claude_json).unwrap(), original);
}

#[test]
fn claude_preflight_refuses_project_remote_mcp_in_home_claude_json() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let root = init_repo(temp.path());

    let claude_json = home.join(".claude.json");
    let root_key = root.to_string_lossy().into_owned();
    let original = json!({
        "projects": {
            root_key.clone(): {
                "mcpServers": {
                    "agentscm": {
                        "type": "http",
                        "url": "https://hub.example.com/mcp"
                    }
                }
            }
        }
    })
    .to_string();
    std::fs::write(&claude_json, &original).unwrap();

    let err = crate::client_plugin::check_existing_claude_mcp_in(&root, Some(&home))
        .unwrap_err()
        .to_string();
    assert!(err.contains(".claude.json"), "{err}");
    assert!(err.contains(&root_key), "{err}");
    assert!(err.contains("claude mcp remove agentscm"), "{err}");
    assert_eq!(std::fs::read_to_string(&claude_json).unwrap(), original);

    // Also when install_user passes home as root, <home>/.mcp.json is skipped while projects[<repo>] is caught
    std::fs::write(
        home.join(".mcp.json"),
        json!({"mcpServers": {"agentscm": {"url": "https://other.example.com/mcp"}}}).to_string(),
    )
    .unwrap();
    let user_err = crate::client_plugin::check_existing_claude_mcp_in(&home, Some(&home))
        .unwrap_err()
        .to_string();
    assert!(user_err.contains(".claude.json"), "{user_err}");
    assert!(user_err.contains(&root_key), "{user_err}");
}

#[test]
fn claude_preflight_refuses_remote_mcp_in_checkout_mcp_json() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let root = init_repo(temp.path());

    let mcp_json = root.join(".mcp.json");
    let original = json!({
        "mcpServers": {
            "agentscm": {
                "type": "http",
                "url": "https://hub.example.com/mcp"
            }
        }
    })
    .to_string();
    std::fs::write(&mcp_json, &original).unwrap();

    let err = crate::client_plugin::check_existing_claude_mcp_in(&root, Some(&home))
        .unwrap_err()
        .to_string();
    assert!(err.contains(".mcp.json"), "{err}");
    assert!(err.contains("remove only that entry"), "{err}");
    assert_eq!(std::fs::read_to_string(&mcp_json).unwrap(), original);
}

#[test]
fn user_scope_setup_refuses_checkout_remote_mcp_for_codex_cursor_and_vscode() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let codex_dir = home.join(".codex");
    let copilot_dir = home.join(".copilot");
    std::fs::create_dir_all(&home).unwrap();
    let root = init_repo(temp.path());

    // Codex: .codex/config.toml outside BEGIN..END
    std::fs::create_dir_all(root.join(".codex")).unwrap();
    std::fs::write(
        root.join(".codex/config.toml"),
        "[mcp_servers.agentscm]\nurl = \"https://hub.example.com/mcp\"\n",
    )
    .unwrap();
    let codex_err = check_other_hooks_in(
        Agent::Codex,
        &root,
        Scope::User,
        &home,
        &codex_dir,
        &copilot_dir,
    )
    .unwrap_err()
    .to_string();
    assert!(codex_err.contains(".codex/config.toml"), "{codex_err}");
    assert!(codex_err.contains("[mcp_servers.agentscm]"), "{codex_err}");

    // Cursor: .cursor/mcp.json
    std::fs::create_dir_all(root.join(".cursor")).unwrap();
    std::fs::write(
        root.join(".cursor/mcp.json"),
        json!({"mcpServers": {"agentscm": {"url": "https://hub.example.com/mcp"}}}).to_string(),
    )
    .unwrap();
    let cursor_err = check_other_hooks_in(
        Agent::Cursor,
        &root,
        Scope::User,
        &home,
        &codex_dir,
        &copilot_dir,
    )
    .unwrap_err()
    .to_string();
    assert!(cursor_err.contains(".cursor/mcp.json"), "{cursor_err}");
    assert!(
        cursor_err.contains("remove only that entry"),
        "{cursor_err}"
    );

    // VS Code / Copilot: .vscode/mcp.json
    std::fs::create_dir_all(root.join(".vscode")).unwrap();
    std::fs::write(
        root.join(".vscode/mcp.json"),
        json!({"servers": {"agentscm": {"url": "https://hub.example.com/mcp"}}}).to_string(),
    )
    .unwrap();
    let vscode_err = check_other_hooks_in(
        Agent::Copilot,
        &root,
        Scope::User,
        &home,
        &codex_dir,
        &copilot_dir,
    )
    .unwrap_err()
    .to_string();
    assert!(vscode_err.contains(".vscode/mcp.json"), "{vscode_err}");
    assert!(
        vscode_err.contains("remove only that entry"),
        "{vscode_err}"
    );
}

#[test]
fn checkout_scope_setup_refuses_foreign_user_scope_remote_mcp() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let codex_dir = home.join(".codex");
    let copilot_dir = home.join(".copilot");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    let root = init_repo(temp.path());

    std::fs::write(
        codex_dir.join("config.toml"),
        "[mcp_servers.agentscm]\nurl = \"https://hub.example.com/mcp\"\n",
    )
    .unwrap();
    let codex_err = check_other_hooks_in(
        Agent::Codex,
        &root,
        Scope::Checkout,
        &home,
        &codex_dir,
        &copilot_dir,
    )
    .unwrap_err()
    .to_string();
    assert!(codex_err.contains("config.toml"), "{codex_err}");
    assert!(codex_err.contains("--checkout-only"), "{codex_err}");

    std::fs::write(
        home.join(".cursor/mcp.json"),
        json!({"mcpServers": {"agentscm": {"url": "https://hub.example.com/mcp"}}}).to_string(),
    )
    .unwrap();
    let cursor_err = check_other_hooks_in(
        Agent::Cursor,
        &root,
        Scope::Checkout,
        &home,
        &codex_dir,
        &copilot_dir,
    )
    .unwrap_err()
    .to_string();
    assert!(cursor_err.contains(".cursor/mcp.json"), "{cursor_err}");
    assert!(cursor_err.contains("--checkout-only"), "{cursor_err}");
}

#[test]
fn helper_diagnostics_flags_missing_and_non_executable_helper_binaries() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    let root = init_repo(temp.path());

    let missing_bin = temp.path().join("bin/missing-agentscm");
    let cursor_mcp = home.join(".cursor/mcp.json");
    std::fs::write(
        &cursor_mcp,
        json!({
            "mcpServers": {
                "agentscm": {
                    "command": missing_bin,
                    "args": ["--no-telemetry", "client", "mcp"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let issues = helper_diagnostics_in(
        Agent::Cursor,
        &root,
        [Some(&home), Some(&config), None, None, None],
    );
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(
        issues[0].contains("does not exist on disk"),
        "{}",
        issues[0]
    );
    assert!(issues[0].contains("missing-agentscm"), "{}", issues[0]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(missing_bin.parent().unwrap()).unwrap();
        std::fs::write(&missing_bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&missing_bin, std::fs::Permissions::from_mode(0o644)).unwrap();

        let non_exec = helper_diagnostics_in(
            Agent::Cursor,
            &root,
            [Some(&home), Some(&config), None, None, None],
        );
        assert_eq!(non_exec.len(), 1, "{non_exec:?}");
        assert!(
            non_exec[0].contains("not an executable file"),
            "{}",
            non_exec[0]
        );

        std::fs::set_permissions(&missing_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            helper_diagnostics_in(
                Agent::Cursor,
                &root,
                [Some(&home), Some(&config), None, None, None],
            )
            .is_empty()
        );
    }

    // Copilot respects custom COPILOT_HOME
    let copilot_dir = temp.path().join("custom-copilot");
    std::fs::create_dir_all(&copilot_dir).unwrap();
    std::fs::write(
        copilot_dir.join("mcp-config.json"),
        json!({"mcpServers": {"agentscm": {"command": "/nonexistent/copilot-agentscm"}}})
            .to_string(),
    )
    .unwrap();
    let copilot_issues = helper_diagnostics_in(
        Agent::Copilot,
        &root,
        [Some(&home), Some(&config), None, None, Some(&copilot_dir)],
    );
    assert_eq!(copilot_issues.len(), 1, "{copilot_issues:?}");
    assert!(
        copilot_issues[0].contains("/nonexistent/copilot-agentscm"),
        "{}",
        copilot_issues[0]
    );

    // Grok table agent uses .grok/config.toml
    std::fs::create_dir_all(home.join(".grok")).unwrap();
    std::fs::write(
        home.join(".grok/config.toml"),
        "[mcp_servers.agentscm]\ncommand = \"/nonexistent/grok-agentscm\"\n",
    )
    .unwrap();
    let grok_issues = helper_diagnostics_in(
        Agent::Grok,
        &root,
        [Some(&home), Some(&config), None, None, None],
    );
    assert_eq!(grok_issues.len(), 1, "{grok_issues:?}");
    assert!(
        grok_issues[0].contains("/nonexistent/grok-agentscm"),
        "{}",
        grok_issues[0]
    );
}

#[test]
fn helper_diagnostics_and_plugin_helpers_detect_stale_and_missing_claude_and_codex_bundles() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("config");
    let claude_dir = home.join(".claude");
    let codex_dir = home.join(".codex");
    std::fs::create_dir_all(claude_dir.join("plugins")).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    let root = init_repo(temp.path());

    // Stale Claude plugin in installed_plugins.json with missing wired helper
    let install_path = temp.path().join("claude-cache");
    std::fs::create_dir_all(&install_path).unwrap();
    std::fs::write(
        install_path.join(".mcp.json"),
        json!({"mcpServers": {"agentscm": {"command": "/nonexistent/agentscm"}}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        claude_dir.join("plugins/installed_plugins.json"),
        json!({
            "version": 2,
            "plugins": {
                "agentscm@agentscm-claude-client": [{
                    "scope": "user",
                    "version": "0.1.0",
                    "installPath": install_path
                }]
            }
        })
        .to_string(),
    )
    .unwrap();

    let claude_issues = helper_diagnostics_in(
        Agent::Claude,
        &root,
        [
            Some(&home),
            Some(&config),
            Some(&claude_dir),
            Some(&codex_dir),
            None,
        ],
    );
    assert!(
        claude_issues
            .iter()
            .any(|i| i.contains("does not exist on disk")),
        "{claude_issues:?}"
    );
    assert!(
        claude_issues
            .iter()
            .any(|i| i.contains("Claude Code plugin bundle is older")),
        "{claude_issues:?}"
    );

    // Deleted <installPath>/.mcp.json should surface missing cache rather than falling back
    std::fs::remove_file(install_path.join(".mcp.json")).unwrap();
    let missing_cache = helper_diagnostics_in(
        Agent::Claude,
        &root,
        [
            Some(&home),
            Some(&config),
            Some(&claude_dir),
            Some(&codex_dir),
            None,
        ],
    );
    assert!(
        missing_cache
            .iter()
            .any(|i| i.contains("plugin cache") && i.contains("is missing")),
        "{missing_cache:?}"
    );

    // Stale Codex plugin bundle in codex-marketplace
    let codex_market = config.join("agentscm/codex-marketplace");
    std::fs::create_dir_all(codex_market.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(codex_market.join("agentscm/.codex-plugin")).unwrap();
    std::fs::create_dir_all(codex_market.join("agentscm/hooks")).unwrap();
    std::fs::write(
        codex_market.join(".claude-plugin/marketplace.json"),
        json!({"plugins": [{"name": "agentscm", "source": "./agentscm"}]}).to_string(),
    )
    .unwrap();
    std::fs::write(
        codex_market.join("agentscm/.codex-plugin/plugin.json"),
        json!({"name": "agentscm", "version": "0.1.0"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        codex_market.join("agentscm/hooks/hooks.json"),
        json!({"hooks": {"SessionStart": [{"hooks": [{"command": "'/nonexistent/codex-agentscm' --no-telemetry hook codex"}]}]}}).to_string(),
    )
    .unwrap();

    assert_eq!(
        crate::client_plugin::codex_plugin_is_older_in(&config),
        Some(true)
    );
    let codex_issues = helper_diagnostics_in(
        Agent::Codex,
        &root,
        [
            Some(&home),
            Some(&config),
            Some(&claude_dir),
            Some(&codex_dir),
            None,
        ],
    );
    assert!(
        codex_issues
            .iter()
            .any(|i| i.contains("Codex plugin bundle is older")),
        "{codex_issues:?}"
    );
    assert!(
        codex_issues
            .iter()
            .any(|i| i.contains("/nonexistent/codex-agentscm")),
        "{codex_issues:?}"
    );
}

#[test]
fn shell_unquote_first_handles_quoted_paths_with_spaces_and_quotes() {
    assert_eq!(
        shell_unquote_first("'/opt/my agentscm/bin/agentscm' --no-telemetry hook codex").as_deref(),
        Some("/opt/my agentscm/bin/agentscm")
    );
    assert_eq!(
        shell_unquote_first("'/opt/it'\\''s/agentscm' --no-telemetry").as_deref(),
        Some("/opt/it's/agentscm")
    );
    assert_eq!(
        shell_unquote_first("/usr/local/bin/agentscm --no-telemetry").as_deref(),
        Some("/usr/local/bin/agentscm")
    );
}
