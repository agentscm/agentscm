use super::*;
use crate::client_setup::Agent;
use std::ffi::OsString;

#[test]
fn vscode_copilot_is_detected_from_extensions_and_global_storage() {
    let home = |name: &str| (name == "HOME").then(|| OsString::from("/home/me"));
    // Extension prefix under ~/.vscode/extensions.
    let via_ext = installed_agents_with(
        &|_| false,
        &|_| false,
        &|dir, prefix| {
            dir == Path::new("/home/me/.vscode/extensions") && prefix == "github.copilot-"
        },
        &home,
    );
    assert_eq!(via_ext, [Agent::Copilot]);

    // Linux globalStorage for github.copilot-chat.
    let via_linux_storage = installed_agents_with(
        &|_| false,
        &|path| path == Path::new("/home/me/.config/Code/User/globalStorage/github.copilot-chat"),
        &|_, _| false,
        &home,
    );
    assert_eq!(via_linux_storage, [Agent::Copilot]);

    // Windows APPDATA + USERPROFILE globalStorage for github.copilot.
    let win_env = |name: &str| match name {
        "USERPROFILE" => Some(OsString::from("C:\\Users\\me")),
        "APPDATA" => Some(OsString::from("C:\\Users\\me\\AppData\\Roaming")),
        _ => None,
    };
    let via_win_storage = installed_agents_with(
        &|_| false,
        &|path| {
            path == Path::new("C:\\Users\\me\\AppData\\Roaming")
                .join("Code")
                .join("User/globalStorage")
                .join("github.copilot")
        },
        &|_, _| false,
        &win_env,
    );
    assert_eq!(via_win_storage, [Agent::Copilot]);
}

#[test]
fn claude_and_codex_config_files_detect_safely_without_bare_dir_false_positives() {
    let home = |name: &str| (name == "HOME").then(|| OsString::from("/home/me"));
    // Bare ~/.claude or ~/.codex without concrete config files does not trigger detection.
    let bare = installed_agents(
        &|_| false,
        &|path| [Path::new("/home/me/.claude"), Path::new("/home/me/.codex")].contains(&path),
        &home,
    );
    assert!(bare.is_empty(), "{bare:?}");

    // Concrete Claude and Codex config files trigger detection even when CLI isn't on PATH.
    let concrete = installed_agents(
        &|_| false,
        &|path| {
            [
                Path::new("/home/me/.claude/settings.json"),
                Path::new("/home/me/.codex/config.toml"),
            ]
            .contains(&path)
        },
        &home,
    );
    assert_eq!(concrete, [Agent::Claude, Agent::Codex]);
}

#[test]
fn new_mcp_harnesses_are_auto_detected_by_cli_folder_and_vscode_storage() {
    let home = |name: &str| (name == "HOME").then(|| OsString::from("/home/me"));
    for (program, expected) in [
        ("windsurf", Agent::Windsurf),
        ("devin", Agent::Windsurf),
        ("cline", Agent::Cline),
        ("roo", Agent::Roo),
        ("opencode", Agent::Opencode),
        ("amp", Agent::Amp),
        ("orca", Agent::Orca),
        ("t3", Agent::T3code),
        ("t3code", Agent::T3code),
    ] {
        assert_eq!(
            installed_agents(&|name| name == program, &|_| false, &home),
            [expected],
            "program {program}"
        );
    }
    // Legacy Windsurf folder, VS Code Cline/Roo globalStorage, and XDG/custom env folders.
    let found = installed_agents(
        &|_| false,
        &|path| {
            [
                Path::new("/home/me/.codeium/windsurf"),
                Path::new("/home/me/.config/Code/User/globalStorage/saoudrizwan.claude-dev"),
                Path::new("/home/me/.config/Code/User/globalStorage/rooveterinaryinc.roo-cline"),
                Path::new("/home/me/.config/opencode"),
                Path::new("/home/me/.config/amp"),
                Path::new("/home/me/.orca"),
                Path::new("/home/me/.t3"),
            ]
            .contains(&path)
        },
        &home,
    );
    assert_eq!(
        found,
        [
            Agent::Windsurf,
            Agent::Cline,
            Agent::Roo,
            Agent::Opencode,
            Agent::Amp,
            Agent::Orca,
            Agent::T3code,
        ]
    );
}
