use super::*;

fn test_program() -> &'static Path {
    #[cfg(windows)]
    {
        Path::new(r"C:\opt\agentscm.exe")
    }
    #[cfg(not(windows))]
    {
        Path::new("/opt/agentscm")
    }
}

#[test]
fn antigravity_edit_tools_cover_all_file_write_and_replace_tools() {
    let antigravity = agentscm::clients::find("antigravity")
        .unwrap()
        .hooks
        .unwrap();
    for tool in [
        "write_file",
        "edit_file",
        "write_to_file",
        "replace_file_content",
        "multi_replace_file_content",
    ] {
        assert!(
            antigravity.edit_tools.contains(&tool),
            "missing Antigravity edit tool {tool}"
        );
    }
}

#[test]
fn mcp_clients_are_unique_disjoint_and_mapped_by_agent() {
    for (index, client) in agentscm::clients::MCP_CLIENTS.iter().enumerate() {
        assert!(
            client
                .name
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-')),
            "{}",
            client.name
        );
        assert!(agentscm::clients::find(client.name).is_none());
        assert!(
            !agentscm::clients::MCP_CLIENTS[..index]
                .iter()
                .any(|other| other.name == client.name)
        );
        let agent = Agent::from_name(client.name).unwrap();
        assert!(!agent.is_hooked());
        assert!(agent.table().is_none());
        assert_eq!(agent.mcp_client().unwrap().name, client.name);
        assert_eq!(agent.label(), client.label);
    }
}

#[test]
fn active_skill_drops_stale_cursor_note_and_upgrades_previous_cursor_skill() {
    assert!(!SKILL.contains("Cursor reports just after an edit"));
    assert!(!HOOKED_SKILL.contains("Cursor reports just after an edit"));
    assert!(PREVIOUS_CURSOR_SKILL.contains("Cursor reports just after an edit"));
    assert!(generated_skill(&PREVIOUS_CURSOR_SKILL));
    assert!(generated_skill(&HOOKED_SKILL));
    assert!(generated_skill(&SKILL));
}

fn test_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success()
    );
    let root = std::fs::canonicalize(dir.path()).unwrap();
    (dir, root)
}

#[test]
fn hooked_harnesses_set_agentscm_mcp_hooks_env_and_use_slim_hooked_skill() {
    let (_dir, root) = test_repo();
    let program = test_program();
    for agent in [Agent::Cursor, Agent::Copilot, Agent::Gemini] {
        let edits = plan(agent, &root, program).unwrap();
        let skill = edits
            .iter()
            .find(|edit| edit.relative.ends_with("SKILL.md"))
            .unwrap();
        assert_eq!(skill.after, *HOOKED_SKILL, "{}", agent.name());
        for edit in &edits {
            if edit.relative.ends_with(".json")
                && let Ok(val) = serde_json::from_str::<Value>(&edit.after)
            {
                for key in ["mcpServers", "servers"] {
                    if let Some(server) = val[key].get("agentscm") {
                        assert_eq!(
                            server["env"]["AGENTSCM_MCP_HOOKS"],
                            "1",
                            "{} {}",
                            agent.name(),
                            edit.relative
                        );
                    }
                }
            }
        }
    }
    let codex = codex_mcp(&root, program).unwrap();
    assert!(
        codex.after.contains("AGENTSCM_MCP_HOOKS = \"1\""),
        "{}",
        codex.after
    );
    // Table-driven hooked harnesses (Droid, Antigravity, etc.) also set AGENTSCM_MCP_HOOKS=1.
    for agent in [Agent::Droid, Agent::Antigravity] {
        let table = agent.table().unwrap();
        let mut value = json!({});
        add_table_entries(&mut value, agent, table, Path::new(table.mcp_file), program).unwrap();
        assert_eq!(
            value[table.mcp_key]["agentscm"]["env"]["AGENTSCM_MCP_HOOKS"],
            "1",
            "{}",
            agent.name()
        );
    }
}

#[test]
fn mcp_only_harnesses_render_target_schemas_and_round_trip_removal() {
    let program = test_program();
    let program_str = program.to_str().unwrap();
    for (agent, expected_key, is_opencode) in [
        (Agent::Windsurf, "mcpServers", false),
        (Agent::Cline, "mcpServers", false),
        (Agent::Roo, "mcpServers", false),
        (Agent::Opencode, "mcp", true),
        (Agent::Amp, "amp.mcpServers", false),
        (Agent::Orca, "mcpServers", false),
        (Agent::T3code, "mcpServers", false),
    ] {
        let client = agent.mcp_client().unwrap();
        let mut value = json!({"unrelated": true});
        add_mcp_client_entry(&mut value, agent, client, program).unwrap();
        let entry = &value[expected_key]["agentscm"];
        assert!(
            entry.is_object(),
            "{} missing {}",
            agent.name(),
            expected_key
        );
        if is_opencode {
            assert_eq!(entry["type"], "local");
            assert_eq!(entry["enabled"], true);
            assert_eq!(entry["command"][0], program_str);
            assert!(entry["environment"]["XDG_CONFIG_HOME"].is_string());
            assert!(entry["environment"].get("AGENTSCM_MCP_HOOKS").is_none());
        } else {
            assert_eq!(entry["command"], program_str);
            assert_eq!(entry["args"], user_mcp_args(agent));
            assert!(entry["env"].get("AGENTSCM_MCP_HOOKS").is_none());
        }
        // Round-trip removal takes out only `agentscm` and preserves unrelated keys.
        let rendered = serde_json::to_string_pretty(&value).unwrap();
        let form = user_form(agent, Path::new(client.mcp_file));
        let cleaned = without_ours(&rendered, &user_mcp_args(agent), form).unwrap();
        assert_eq!(cleaned, json!({"unrelated": true}), "{}", agent.name());
    }
}

#[test]
fn mcp_json_snippet_for_emits_exact_schema_key_per_target() {
    let args = json!(["--no-telemetry", "client", "mcp"]);
    let program = test_program();
    let program_str = program.to_str().unwrap();
    let opencode: Value = serde_json::from_str(
        &mcp_json_snippet_for(
            "mcp",
            agentscm::clients::McpFormat::OpenCode,
            None,
            &args,
            program,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(opencode["mcp"]["agentscm"]["type"], "local");
    assert_eq!(
        opencode["mcp"]["agentscm"]["command"],
        json!([program_str, "--no-telemetry", "client", "mcp"])
    );
    let amp: Value = serde_json::from_str(
        &mcp_json_snippet_for(
            "amp.mcpServers",
            agentscm::clients::McpFormat::Standard,
            None,
            &args,
            program,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(amp["amp.mcpServers"]["agentscm"]["command"], program_str);
}

#[test]
fn double_quoted_windows_commands_are_parsed_and_recognized() {
    let program = test_program();
    let program_str = program.to_str().unwrap();
    let double_quoted = format!("\"{program_str}\" --no-telemetry hook cursor --client-connection");
    assert_eq!(
        shell_unquote_first(&double_quoted).as_deref(),
        Some(program_str)
    );
    assert!(own_command(&json!({"command": double_quoted})));
    assert!(!own_command(
        &json!({"command": "\"\" --no-telemetry hook cursor --client-connection"})
    ));
}

#[test]
fn cline_and_roo_resolve_vscode_global_storage_when_cli_dir_is_absent() {
    let home = tempfile::tempdir().unwrap();
    let cline_storage = home
        .path()
        .join(".config/Code/User/globalStorage/saoudrizwan.claude-dev");
    let roo_storage = home
        .path()
        .join(".config/Code/User/globalStorage/rooveterinaryinc.roo-cline");
    std::fs::create_dir_all(&cline_storage).unwrap();
    std::fs::create_dir_all(&roo_storage).unwrap();
    let none = |_: &str| None;
    let cline_path = mcp_client_mcp_path(Agent::Cline.mcp_client().unwrap(), home.path(), none);
    assert_eq!(
        cline_path,
        cline_storage.join("settings/cline_mcp_settings.json")
    );
    let roo_path = mcp_client_mcp_path(Agent::Roo.mcp_client().unwrap(), home.path(), none);
    assert_eq!(roo_path, roo_storage.join("settings/mcp_settings.json"));
}
