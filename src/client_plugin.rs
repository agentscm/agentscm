//! Reproducible local native-client packages. Installation and hook trust remain host-managed.
use std::path::{Path, PathBuf};

use agentscm::{Error, Result};
use clap::Args;
use serde_json::{Value, json};

#[derive(Debug, Args)]
pub struct PluginArgs {
    /// Local marketplace directory (default: a stable directory in user configuration).
    #[arg(long)]
    output: Option<PathBuf>,
    /// Install through the supported Codex CLI. Hook trust still requires the user.
    #[arg(long)]
    install: bool,
}

use crate::client_setup::HOOKED_SKILL;

pub(crate) static CLAUDE_SKILL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "---\nname: coordinate-edits\ndescription: Coordinate shared repository work and edits through AgentSCM when hooks flag an overlap, refusal, or handoff.\n---\n\n# AgentSCM coordination\n\n## Required rules\n\n{}\n\n## Details\n\nNative Claude Code hooks track session start, file claims, checkpoints, and finish automatically, so routine edits need no AgentSCM MCP tool calls.\n\nUse AgentSCM MCP tools only when a hook notice asks you to coordinate, resolve a handoff, check a shell write, or act on an AgentSCM Hub message. Follow the exact next step and arguments a hook notice or tool reply names.\n\nWhen a hook notice reports another agent holds a file you are editing, bring in their branch if they pushed changes, or patch only your own lines if their task text leaves your lines alone; otherwise coordinate or use `agentscm_handoff` / `agentscm_coordination_inbox` as the notice directs. Ask your user only for incompatible live goals, data loss, breaking main or a release, or security, billing, or public decisions.\n",
        agentscm::hub::agent_rules::markdown_of(&agentscm::hub::agent_rules::HOOKED_RULES)
    )
});

const CLAUDE_PLUGIN_ID: &str = "agentscm@agentscm-claude-client";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    Codex,
    Claude,
}

impl Engine {
    fn marketplace(self) -> &'static str {
        match self {
            Self::Codex => "agentscm-client",
            Self::Claude => "agentscm-claude-client",
        }
    }

    fn output_dir(self) -> &'static str {
        match self {
            Self::Codex => "codex-marketplace",
            Self::Claude => "claude-marketplace",
        }
    }
}

fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}

#[cfg(windows)]
fn shell_quote(value: &str) -> String {
    format!("\"{value}\"")
}

#[cfg(not(windows))]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn metadata() -> Value {
    json!({
        "displayName": "AgentSCM", "shortDescription": "Coordinate agent edits",
        "longDescription": "Check native file edits against the checkout's configured coordination Hub. Hooks require explicit host trust and fail open when unavailable.",
        "developerName": "DUVATL, Inc.", "category": "Developer tools",
        "capabilities": ["Lifecycle hooks", "Instructions"],
        "logo": "./assets/icon.png", "composerIcon": "./assets/icon.png",
        "defaultPrompt": "Check AgentSCM coordination before editing shared files."
    })
}

/// Seconds Codex gives the `PermissionRequest` hook; the hook is told the same.
const PERMISSION_LIMIT: u64 = 600;

fn feedback_hook(program: &str, client: &str) -> Value {
    json!({"type":"command", "timeout":3,
        "command":format!("{} --no-telemetry feedback start --client {client}", shell_quote(program))})
}

/// Seconds the installed workflow Stop hook may run: above `skill_cli::STOP_BUDGET`, so an
/// unreachable Hub allows the stop with a note before the client cuts the hook off.
pub(crate) const SKILL_STOP_LIMIT: u64 = 10;

/// The workflow Stop hook, as a group of its own so the coordination Stop hook keeps its place.
/// Its continuation counter lives in a per-user absolute folder, never inside a repository.
/// Without a user config folder there is nowhere safe to put it, so no hook is wired.
fn skill_stop_group(program: &str, agent: &str) -> Vec<Value> {
    let Ok(data_dir) = crate::client_config::skill_stop_dir() else {
        return Vec::new();
    };
    let Some(data_dir) = data_dir.to_str().filter(|dir| Path::new(dir).is_absolute()) else {
        return Vec::new();
    };
    vec![
        json!({"hooks":[{"type":"command", "timeout":SKILL_STOP_LIMIT,
        "command":format!("{} --no-telemetry --data-dir {} skill stop --agent {agent}",
            shell_quote(program), shell_quote(data_dir))}]}),
    ]
}

fn codex_package_files(program: &str) -> Vec<(&'static str, Vec<u8>)> {
    let command = format!(
        "{} --no-telemetry hook codex --client-connection",
        shell_quote(program)
    );
    let hook = |message: &str, timeout| {
        json!({"type":"command", "command":command,
        "timeout":timeout, "statusMessage":message})
    };
    // The waiter runs in the background (`async`) from session start and after every turn: it
    // waits at the Hub for a message to this chat and queues it into the chat with `codex
    // queue`, which starts a turn once the chat is idle. Only one waits per chat; it leaves on
    // its own before this timeout.
    let wait = json!({"type":"command",
        "command":format!("{} --no-telemetry hook-wait codex", shell_quote(program)),
        "timeout":crate::message_wait::MAX_LIFE.as_secs() + 300, "async":true});
    // SessionEnd tells this chat's waiter to leave; Codex allows it at most 3 seconds.
    let wait_end = json!({"type":"command",
        "command":format!("{} --no-telemetry hook-wait codex --end", shell_quote(program)),
        "timeout":3});
    let mut stop =
        vec![json!({"hooks":[hook("AgentSCM: note this chat's turn ended", 3), wait.clone()]})];
    stop.extend(skill_stop_group(program, "codex"));
    let hooks = json!({"hooks": {
        "SessionStart":[{"hooks":[hook("AgentSCM: connect this chat", 5), wait.clone()]},
            {"hooks":[feedback_hook(program, "codex")]}],
        // Every tool call keeps this chat's hold live; the Hub checks only the edits.
        "PreToolUse":[{"hooks":[hook("AgentSCM: coordinate this tool call", 5)]}],
        "PostToolUse":[{"hooks":[hook("AgentSCM: keep this chat's hold live", 3)]}],
        // Tell the Hub this chat waits for its person, and offer them the approval there. Codex
        // shows its own prompt only after this hook returns, so the hook waits only while
        // nobody is at the computer and ends half a minute inside this limit (Codex's default),
        // which its command states: a hook run by an older entry never holds the prompt.
        "PermissionRequest":[{"hooks":[{"type":"command",
            "command":format!("{command} --hold-limit {PERMISSION_LIMIT}"),
            "timeout":PERMISSION_LIMIT,
            "statusMessage":"AgentSCM: your Hub can answer; move the mouse to answer here"}]}],
        "Stop":stop,
        "SessionEnd":[{"hooks":[hook("AgentSCM: release file intents", 3), wait_end]}],
        // Only change capture uses these, for checkouts that capture.
        "UserPromptSubmit":[{"hooks":[hook("AgentSCM: note this prompt", 3)]}],
        "PostModelRequest":[{"hooks":[hook("AgentSCM: note this request's token use", 3)]}],
        "PreCompact":[{"hooks":[hook("AgentSCM: note this compaction", 3)]}],
        "SubagentStart":[{"hooks":[hook("AgentSCM: note this subagent", 3)]}],
        "SubagentStop":[{"hooks":[hook("AgentSCM: note this subagent's end", 3)]}]
    }});
    let common = json!({"name":"agentscm", "version":env!("CARGO_PKG_VERSION"),
        "description":"Coordination hooks for configured AgentSCM checkouts.",
        "author":{"name":"DUVATL, Inc."},
        "homepage":"https://github.com/agentscm/agentscm",
        "repository":"https://github.com/agentscm/agentscm"});
    // This compatibility format is understood by installed Codex desktop versions.
    // A full portable manifest can shadow the compatibility hook declaration there.
    let portable = json!({"name":"agentscm"});
    let mut compat = common;
    compat["hooks"] = json!("./hooks/hooks.json");
    compat["skills"] = json!("./skills/");
    compat["interface"] = metadata();
    let json_file = |path, value| {
        (
            path,
            serde_json::to_vec_pretty(&value).expect("static JSON"),
        )
    };
    vec![
        json_file(
            ".claude-plugin/marketplace.json",
            json!({"name":"agentscm-client",
            "owner":{"name":"DUVATL, Inc."},
            "plugins":[{"name":"agentscm", "source":"./agentscm", "category":"development"}]}),
        ),
        json_file("agentscm/plugin.json", portable),
        json_file("agentscm/.codex-plugin/plugin.json", compat),
        json_file("agentscm/hooks/hooks.json", hooks),
        (
            "agentscm/skills/coordinate-edits/SKILL.md",
            HOOKED_SKILL.as_bytes().to_vec(),
        ),
        (
            "agentscm/assets/icon.png",
            include_bytes!("assets/agentscm-icon.png").to_vec(),
        ),
    ]
}

fn claude_files_with_version(program: &str, version: &str) -> Vec<(&'static str, Vec<u8>)> {
    let command = format!(
        "{} --no-telemetry hook claude --client-connection",
        shell_quote(program)
    );
    let hook = |timeout| {
        json!({
            "type":"command", "command":command,
            "timeout":timeout
        })
    };
    // UserPromptSubmit fires only in the session the person types in, so requests reach it
    // there rather than a subagent. It runs on every prompt, hence the short timeout. Every tool
    // call keeps the session's hold live; the Hub checks only the edits. Notification, Stop and
    // PermissionRequest tell the Hub the session waits for its person. PermissionRequest also
    // offers its prompt to the Hub and waits, up to 12 hours since the person may be away, for
    // them to allow or deny it there; the prompt stays usable in the session meanwhile, and every
    // failure leaves it to the session.
    // The waiter runs in the background from session start and after every turn: it waits at
    // the Hub for a message to this session and wakes it with one (asyncRewake, exit 2), idle or
    // busy. Only one waits per session; it leaves on its own before this timeout.
    // Explicit async also backgrounds the waiter in single-shot print mode.
    let wait = json!({
        "type":"command",
        "command":format!("{} --no-telemetry hook-wait claude", shell_quote(program)),
        "timeout":crate::message_wait::MAX_LIFE.as_secs() + 300, "async":true, "asyncRewake":true
    });
    // SessionEnd tells this session's waiter to leave, as /clear keeps the same process.
    let wait_end = json!({
        "type":"command",
        "command":format!("{} --no-telemetry hook-wait claude --end", shell_quote(program)), "timeout":5
    });
    let mut stop = vec![json!({"hooks":[hook(3), wait.clone()]})];
    stop.extend(skill_stop_group(program, "claude"));
    let hooks = json!({"hooks": {
        "SessionStart":[{"hooks":[hook(5), wait.clone()]},
            {"hooks":[feedback_hook(program, "claude")]}],
        "UserPromptSubmit":[{"hooks":[hook(3)]}],
        "PreToolUse":[{"hooks":[hook(5)]}],
        "PostToolUse":[{"hooks":[hook(3)]}],
        "Notification":[{"hooks":[hook(3)]}],
        "PermissionRequest":[{"hooks":[hook(43_200)]}],
        "Stop":stop,
        "SessionEnd":[{"hooks":[hook(3), wait_end]}],
        // A failed shell call also ends its observation of the working tree (PostToolUseFailure).
        // Change capture alone uses the rest, for checkouts whose Hub shares agent conversations.
        "PostToolUseFailure":[{"hooks":[hook(3)]}],
        "MessageDisplay":[{"hooks":[hook(3)]}],
        "PreCompact":[{"hooks":[hook(3)]}],
        "SubagentStart":[{"hooks":[hook(3)]}],
        "SubagentStop":[{"hooks":[hook(3)]}]
    }});
    // Like the hooks, it inherits the agent's environment. The server's working directory is
    // not documented, so it takes the project directory, when Claude Code substitutes it.
    let mcp = json!({"mcpServers": {"agentscm": {
        "command":program,
        "args":["--no-telemetry", "client", "mcp", "--root", "${CLAUDE_PROJECT_DIR:-.}"],
        "env":{"AGENTSCM_MCP_HOOKS": "1"}
    }}});
    let manifest = json!({
        "name":"agentscm", "displayName":"AgentSCM", "version":version,
        "description":"Coordinate agent edits in checkouts connected to AgentSCM Hub.",
        "author":{"name":"DUVATL, Inc."},
        "homepage":"https://github.com/agentscm/agentscm",
        "repository":"https://github.com/agentscm/agentscm",
        "icon":"./assets/icon.png"
    });
    let json_file = |path, value| {
        (
            path,
            serde_json::to_vec_pretty(&value).expect("static JSON"),
        )
    };
    vec![
        json_file("agentscm/.claude-plugin/plugin.json", manifest),
        json_file("agentscm/hooks/hooks.json", hooks),
        json_file("agentscm/.mcp.json", mcp),
        (
            "agentscm/skills/coordinate-edits/SKILL.md",
            CLAUDE_SKILL.as_bytes().to_vec(),
        ),
        (
            "agentscm/assets/icon.png",
            include_bytes!("assets/agentscm-icon.png").to_vec(),
        ),
    ]
}

fn claude_package_files(program: &str) -> Vec<(&'static str, Vec<u8>)> {
    let seed = claude_files_with_version(program, env!("CARGO_PKG_VERSION"));
    let digest = files_digest(&seed);
    let base = env!("CARGO_PKG_VERSION");
    let version = if base.contains('+') {
        format!("{base}.agentscm.{}", &digest[..16])
    } else {
        format!("{base}+agentscm.{}", &digest[..16])
    };
    claude_files_with_version(program, &version)
}

fn package_files(engine: Engine, program: &str) -> Vec<(&'static str, Vec<u8>)> {
    match engine {
        Engine::Codex => codex_package_files(program),
        Engine::Claude => claude_package_files(program),
    }
}

const OWNERSHIP_FILE: &str = ".agentscm-client";
const OWNERSHIP: &str = "AgentSCM local marketplace format 1\n";

fn program_text(program: &Path) -> Result<&str> {
    let text = program
        .to_str()
        .ok_or_else(|| invalid("executable path is not UTF-8"))?;
    if !program.is_absolute() || text.chars().any(char::is_control) {
        return Err(invalid(
            "executable path must be absolute without control characters",
        ));
    }
    Ok(text)
}

fn files_digest(files: &[(&str, Vec<u8>)]) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for (name, bytes) in files {
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn changed_package() -> Error {
    invalid("local plugin differs from the generated package; inspect it before retrying setup")
}

fn check_tree(output: &Path, files: &[(&str, Vec<u8>)]) -> Result<()> {
    let mut pending = vec![output.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = path.symlink_metadata()?;
        if metadata.file_type().is_symlink() {
            return Err(changed_package());
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                let path = entry?.path();
                let relative = path.strip_prefix(output).map_err(|_| changed_package())?;
                if !files
                    .iter()
                    .any(|(name, _)| Path::new(name).starts_with(relative))
                {
                    return Err(changed_package());
                }
                pending.push(path);
            }
        } else if !metadata.is_file() {
            return Err(changed_package());
        }
    }
    for (name, expected) in files {
        if std::fs::read(output.join(name))? != *expected {
            return Err(changed_package());
        }
    }
    Ok(())
}

fn stage_dir(parent: &Path) -> Result<PathBuf> {
    let mut nonce = [0_u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| invalid("random source unavailable"))?;
    let suffix: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let path = parent.join(format!(".agentscm-stage-{suffix}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    }
    #[cfg(not(unix))]
    std::fs::DirBuilder::new().create(&path)?;
    Ok(path)
}

fn publish_files(output: &Path, files: &[(&str, Vec<u8>)]) -> Result<()> {
    if output.try_exists()? {
        return check_tree(output, files);
    }
    let parent = output
        .parent()
        .ok_or_else(|| invalid("bad plugin directory"))?;
    std::fs::create_dir_all(parent)?;
    let stage = stage_dir(parent)?;
    let result = (|| {
        for (relative, bytes) in files {
            let path = stage.join(relative);
            std::fs::create_dir_all(path.parent().expect("package parent"))?;
            std::fs::write(path, bytes)?;
        }
        match std::fs::rename(&stage, output) {
            Ok(()) => Ok(()),
            Err(_) if output.try_exists()? => check_tree(output, files),
            Err(error) => Err(error.into()),
        }
    })();
    // Only this invocation's exclusive random staging directory is removed.
    let _ = std::fs::remove_dir_all(&stage);
    result
}

fn marketplace(engine: Engine, source: &str) -> Value {
    json!({"name":engine.marketplace(), "owner":{"name":"DUVATL, Inc."},
        "plugins":[{"name":"agentscm", "source":source, "category":"development"}]})
}

fn source_for(digest: &str) -> String {
    format!("./versions/{digest}/agentscm")
}

fn verify_marketplace_for(engine: Engine, output: &Path) -> Result<()> {
    for directory in [
        output.to_path_buf(),
        output.join(".claude-plugin"),
        output.join("versions"),
    ] {
        let metadata = directory.symlink_metadata()?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(changed_package());
        }
    }
    if output
        .join(OWNERSHIP_FILE)
        .symlink_metadata()?
        .file_type()
        .is_symlink()
        || std::fs::read(output.join(OWNERSHIP_FILE))? != OWNERSHIP.as_bytes()
    {
        return Err(changed_package());
    }
    let path = output.join(".claude-plugin/marketplace.json");
    if path.symlink_metadata()?.file_type().is_symlink() {
        return Err(changed_package());
    }
    let bytes = std::fs::read(path)?;
    if bytes.len() > 16 * 1024 {
        return Err(changed_package());
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| changed_package())?;
    let source = value["plugins"][0]["source"]
        .as_str()
        .ok_or_else(changed_package)?;
    let digest = source
        .strip_prefix("./versions/")
        .and_then(|value| value.strip_suffix("/agentscm"))
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(changed_package)?;
    if value != marketplace(engine, source) {
        return Err(changed_package());
    }
    let version_root = output.join("versions").join(digest);
    let mut files = Vec::new();
    for (name, _) in package_files(engine, "/placeholder") {
        let path = version_root.join(name);
        let metadata = match path.symlink_metadata() {
            // An owned package from an older format (before a file was added) is replaced by
            // this invocation's version, not refused.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        if !metadata.is_file() || metadata.len() > 64 * 1024 {
            return Err(changed_package());
        }
        files.push((name, std::fs::read(path)?));
    }
    check_tree(&version_root, &files)?;
    if files_digest(&files) != digest {
        return Err(changed_package());
    }
    Ok(())
}

fn generate_for(engine: Engine, output: &Path, program: &Path) -> Result<()> {
    let files = package_files(engine, program_text(program)?);
    let digest = files_digest(&files);
    let parent = output
        .parent()
        .ok_or_else(|| invalid("bad plugin directory"))?;
    std::fs::create_dir_all(parent)?;
    let stage = stage_dir(parent)?;
    let result = (|| {
        publish_files(&stage.join("versions").join(&digest), &files)?;
        std::fs::create_dir(stage.join(".claude-plugin"))?;
        std::fs::write(
            stage.join(".claude-plugin/marketplace.json"),
            serde_json::to_vec_pretty(&marketplace(engine, &source_for(&digest)))?,
        )?;
        std::fs::write(stage.join(OWNERSHIP_FILE), OWNERSHIP)?;
        // The complete marketplace appears at its stable path only after every write succeeds.
        std::fs::rename(&stage, output)?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&stage);
    result
}

fn default_output(engine: Engine) -> Result<PathBuf> {
    Ok(crate::hub_cli::config_dir()?
        .join("agentscm")
        .join(engine.output_dir()))
}

fn prepare_for(engine: Engine, output: &Path, program: &Path) -> Result<()> {
    program_text(program)?;
    if !output.try_exists()? {
        match generate_for(engine, output, program) {
            Ok(()) => return Ok(()),
            // Another setup may have published the complete stable marketplace first.
            // Validate it below before adding this invocation's version.
            Err(_) if output.try_exists()? => {}
            Err(error) => return Err(error),
        }
    }
    verify_marketplace_for(engine, output)?;
    let files = package_files(engine, program_text(program)?);
    let digest = files_digest(&files);
    publish_files(&output.join("versions").join(&digest), &files)?;
    // Only this small pointer changes. Existing complete versions and installed caches survive.
    crate::hub_cli::write_private(
        &output.join(".claude-plugin/marketplace.json"),
        &serde_json::to_string_pretty(&marketplace(engine, &source_for(&digest)))?,
    )
}

#[cfg(all(test, unix))]
fn generate(output: &Path, program: &Path) -> Result<()> {
    generate_for(Engine::Codex, output, program)
}

fn prepare(output: &Path, program: &Path) -> Result<()> {
    prepare_for(Engine::Codex, output, program)
}

#[cfg(all(test, unix))]
fn verify_marketplace(output: &Path) -> Result<()> {
    verify_marketplace_for(Engine::Codex, output)
}

const SYSTEM_CLI_FALLBACK_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/Applications/Codex.app/Contents/Resources",
];

pub(crate) fn is_minimal_system_path(path_env: Option<&std::ffi::OsStr>) -> bool {
    let Some(raw) = path_env.filter(|raw| !raw.is_empty()) else {
        return true;
    };
    std::env::split_paths(raw).all(|entry| {
        matches!(
            entry.to_str(),
            Some("/usr/bin" | "/bin" | "/usr/sbin" | "/sbin")
        )
    })
}

#[cfg(unix)]
fn is_safe_fallback_dir(dir: &Path, euid: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if dir.as_os_str().as_encoded_bytes().contains(&b':') {
        return false;
    }
    let Ok(meta) = std::fs::metadata(dir) else {
        return false;
    };
    meta.is_dir()
        && (meta.uid() == 0 || meta.uid() == euid)
        && (meta.permissions().mode() & 0o022 == 0)
}

#[cfg(not(unix))]
fn is_safe_fallback_dir(dir: &Path) -> bool {
    std::fs::metadata(dir).is_ok_and(|meta| meta.is_dir())
}

#[cfg(unix)]
fn is_executable_candidate(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

#[cfg(not(unix))]
fn is_executable_candidate(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn collect_nvm_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) else {
        return Vec::new();
    };
    let mut versions: Vec<(Option<semver::Version>, String, PathBuf)> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let parsed = semver::Version::parse(name.strip_prefix('v').unwrap_or(&name)).ok();
            Some((parsed, name, entry.path().join("bin")))
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    versions
        .into_iter()
        .take(32)
        .map(|(_, _, path)| path)
        .collect()
}

pub(crate) fn resolve_cli_command_with(
    name: &str,
    path_env: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
    extra_dirs: &[PathBuf],
) -> (PathBuf, Option<std::ffi::OsString>) {
    let bare_name = !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && Path::new(name).components().nth(1).is_none();
    if !bare_name {
        return (PathBuf::from(name), None);
    }

    let base_dirs: Vec<PathBuf> = path_env
        .filter(|raw| !raw.is_empty())
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();
    let minimal = is_minimal_system_path(path_env);
    let mut safe_fallbacks = Vec::new();
    if minimal {
        let mut candidates = Vec::new();
        if let Some(home) = home.filter(|home| home.is_absolute()) {
            for rel in [
                ".local/bin",
                ".claude/local",
                ".npm-global/bin",
                ".volta/bin",
                ".asdf/shims",
                ".mise/shims",
                ".local/share/mise/shims",
                ".bun/bin",
            ] {
                candidates.push(home.join(rel));
            }
            candidates.extend(collect_nvm_bin_dirs(home));
        }
        candidates.extend(extra_dirs.iter().cloned());
        #[cfg(unix)]
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        for dir in candidates {
            #[cfg(unix)]
            let safe = is_safe_fallback_dir(&dir, euid);
            #[cfg(not(unix))]
            let safe = is_safe_fallback_dir(&dir);
            if !base_dirs.contains(&dir) && !safe_fallbacks.contains(&dir) && safe {
                safe_fallbacks.push(dir);
            }
        }
    }

    let candidate_names: Vec<String> = if cfg!(windows) {
        if Path::new(name).extension().is_some() {
            vec![name.to_owned()]
        } else {
            [".exe", ".cmd", ".bat"]
                .iter()
                .map(|ext| format!("{name}{ext}"))
                .collect()
        }
    } else {
        vec![name.to_owned()]
    };
    let resolved = base_dirs
        .iter()
        .chain(safe_fallbacks.iter())
        .flat_map(|dir| candidate_names.iter().map(move |file| dir.join(file)))
        .find(|candidate| is_executable_candidate(candidate))
        .unwrap_or_else(|| PathBuf::from(name));

    let augmented_path = if minimal && !safe_fallbacks.is_empty() {
        Some(
            std::env::join_paths(base_dirs.iter().chain(safe_fallbacks.iter())).unwrap_or_default(),
        )
    } else {
        None
    };

    (resolved, augmented_path)
}

fn cli_command(name: &str) -> std::process::Command {
    let path_env = std::env::var_os("PATH");
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let extra: Vec<PathBuf> = SYSTEM_CLI_FALLBACK_DIRS.iter().map(PathBuf::from).collect();
    let (program, augmented_path) =
        resolve_cli_command_with(name, path_env.as_deref(), home.as_deref(), &extra);
    let mut command = std::process::Command::new(program);
    if let Some(path) = augmented_path {
        command.env("PATH", path);
    }
    command
}

fn open_no_symlink(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    {
        let meta = path.symlink_metadata()?;
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlink",
            ));
        }
    }
    options.open(path)
}

fn read_bounded_no_symlink(base: &Path, parts: &[&str], max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read;

    let mut cursor = base.to_path_buf();
    let (last, parents) = parts.split_last()?;
    for part in parents {
        cursor.push(part);
        let meta = cursor.symlink_metadata().ok()?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return None;
        }
    }
    cursor.push(last);
    let meta = cursor.symlink_metadata().ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > max_bytes as u64 {
        return None;
    }
    let file = open_no_symlink(&cursor).ok()?;
    let file_meta = file.metadata().ok()?;
    if !file_meta.is_file() || file_meta.len() > max_bytes as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    Some(bytes)
}

/// Reads a file from the active plugin directory inside `config/agentscm/<market>` without
/// following symlinks on any path component from `config` down.
fn read_marketplace_file(
    config: &Path,
    market: &str,
    file_parts: &[&str],
    require_versioned: bool,
    max_bytes: usize,
) -> Option<(PathBuf, Vec<u8>)> {
    let marketplace_bytes = read_bounded_no_symlink(
        config,
        &["agentscm", market, ".claude-plugin", "marketplace.json"],
        16 * 1024,
    )?;
    let value: Value = serde_json::from_slice(&marketplace_bytes).ok()?;
    let rel = value["plugins"][0]["source"].as_str()?.strip_prefix("./")?;
    let mut parts = vec!["agentscm", market];
    if rel == "agentscm" && !require_versioned {
        parts.push("agentscm");
    } else {
        let digest = rel
            .strip_prefix("versions/")
            .and_then(|rest| rest.strip_suffix("/agentscm"))
            .filter(|d| {
                d.len() == 64
                    && d.bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            })?;
        parts.extend(["versions", digest, "agentscm"]);
    }
    parts.extend_from_slice(file_parts);
    let bytes = read_bounded_no_symlink(config, &parts, max_bytes)?;
    let full_path = parts
        .iter()
        .fold(config.to_path_buf(), |p, part| p.join(part));
    Some((full_path, bytes))
}

fn is_older_version(installed: &str) -> Option<bool> {
    let installed = semver::Version::parse(installed).ok()?;
    let running = semver::Version::parse(env!("CARGO_PKG_VERSION")).ok()?;
    Some(installed.cmp_precedence(&running).is_lt())
}

/// True when the Codex plugin bundle under `config` is strictly older than the running binary.
pub(crate) fn codex_plugin_is_older_in(config: &Path) -> Option<bool> {
    let (_, bytes) = read_marketplace_file(
        config,
        "codex-marketplace",
        &[".codex-plugin", "plugin.json"],
        false,
        64 * 1024,
    )?;
    is_older_version(serde_json::from_slice::<Value>(&bytes).ok()?["version"].as_str()?)
}

/// Returns `(source_file, program_path)` wired in the active Codex plugin bundle under `config`.
pub(crate) fn codex_plugin_wired_program(config: &Path) -> Option<(PathBuf, PathBuf)> {
    let (path, bytes) = read_marketplace_file(
        config,
        "codex-marketplace",
        &["hooks", "hooks.json"],
        false,
        64 * 1024,
    )?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let cmd = value["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str()?;
    let prog = crate::client_setup::shell_unquote_first(cmd)?;
    Some((path, PathBuf::from(prog)))
}

/// Reads a regular, non-symlink file up to `max_bytes`; returns `Ok(None)` when missing.
fn read_regular_no_symlink(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    let file = match open_no_symlink(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() || file.metadata()?.len() > max_bytes {
        return Err(invalid(&format!(
            "{} is not a bounded regular file; inspect it before continuing",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    (bytes.len() as u64 <= max_bytes)
        .then_some(Some(bytes))
        .ok_or_else(|| {
            invalid(&format!(
                "{} exceeds the maximum inspected size; inspect it before continuing",
                path.display()
            ))
        })
}

/// Returns `(source_file, program_path)` wired in the installed Claude Code plugin bundle.
pub(crate) fn claude_plugin_wired_program_in(
    claude_dir: &Path,
    config: Option<&Path>,
) -> Result<Option<(PathBuf, PathBuf)>> {
    const MAX_MCP_BYTES: u64 = 64 * 1024;
    if let Some(entry) = read_claude_installed_entry(claude_dir)
        && let Some(install_path) = entry["installPath"].as_str()
    {
        let mcp_path = PathBuf::from(install_path).join(".mcp.json");
        let Some(mcp_bytes) = read_regular_no_symlink(&mcp_path, MAX_MCP_BYTES)? else {
            return Err(invalid(&format!(
                "Claude Code plugin cache at {} is missing; run `agentscm client setup --agent claude` to repair it",
                mcp_path.display()
            )));
        };
        let mcp: Value = serde_json::from_slice(&mcp_bytes).map_err(|_| {
            invalid(&format!(
                "{} is not valid JSON; run `agentscm client setup --agent claude` to repair it",
                mcp_path.display()
            ))
        })?;
        return Ok(mcp["mcpServers"]["agentscm"]["command"]
            .as_str()
            .map(|c| (mcp_path, PathBuf::from(c))));
    }
    let Some((path, bytes)) = config.and_then(|c| {
        read_marketplace_file(
            c,
            "claude-marketplace",
            &[".mcp.json"],
            false,
            MAX_MCP_BYTES as usize,
        )
    }) else {
        return Ok(None);
    };
    let Ok(mcp) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    Ok(mcp["mcpServers"]["agentscm"]["command"]
        .as_str()
        .map(|c| (path, PathBuf::from(c))))
}

pub(crate) fn active_codex_hooks_sha256_in(config: &Path) -> Option<String> {
    let (_, hooks_bytes) = read_marketplace_file(
        config,
        "codex-marketplace",
        &["hooks", "hooks.json"],
        true,
        64 * 1024,
    )?;
    Some(crate::quickstart::manifest::sha_hex(&hooks_bytes))
}

const PLUGIN_CLI_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn run_plugin_cli_with(
    mut command: std::process::Command,
    timeout: std::time::Duration,
    spawn_failure: &str,
    cli_failure: &str,
) -> Result<crate::quickstart::process::Output> {
    let output = crate::quickstart::process::run_io(&mut command, timeout)
        .map_err(|_| invalid(spawn_failure))?;
    if output.timed_out || output.truncated || output.incomplete || !output.stdout_valid_utf8 {
        return Err(invalid(&format!(
            "{cli_failure}: {}",
            crate::quickstart::process::diagnostic(&output)
        )));
    }
    Ok(output)
}

fn check_installed_plugins() -> Result<()> {
    let mut command = cli_command("codex");
    command.args(["plugin", "list", "--json"]);
    let listed = run_plugin_cli_with(
        command,
        PLUGIN_CLI_TIMEOUT,
        "could not run codex; install Codex CLI and rerun client setup",
        "could not inspect installed Codex plugins; resolve the CLI error and rerun client setup",
    )?;
    if !listed.success {
        return Err(invalid(
            "could not inspect installed Codex plugins; resolve the CLI error and rerun client setup",
        ));
    }
    let listed: Value = serde_json::from_str(&listed.stdout)
        .map_err(|_| invalid("Codex returned an unsupported plugin list"))?;
    if another_agentscm_plugin(&listed)? {
        return Err(invalid(
            "another AgentSCM Codex plugin is enabled; remove the old AgentSCM plugin through Codex before rerunning setup to avoid duplicate hooks",
        ));
    }
    Ok(())
}

/// `announce` shows the Codex CLI's errors; `cli_output` its progress too, for a standalone run.
fn install(path: &Path, announce: bool, cli_output: bool) -> Result<()> {
    check_installed_plugins()?;
    for args in [
        vec![
            "plugin",
            "marketplace",
            "add",
            path.to_str()
                .ok_or_else(|| invalid("plugin path is not UTF-8"))?,
        ],
        vec!["plugin", "add", "agentscm@agentscm-client"],
    ] {
        let mut command = cli_command("codex");
        command.args(args);
        let output = run_plugin_cli_with(
            command,
            PLUGIN_CLI_TIMEOUT,
            "could not run codex; install Codex CLI and rerun client setup",
            "Codex plugin installation failed; resolve the CLI error and rerun setup. Use client check to inspect any saved checkout binding",
        )?;
        // In setup AgentSCM says what was installed; the CLI's own output is only worth its errors.
        if cli_output && !output.stdout.is_empty() {
            println!("{}", output.stdout);
        }
        if announce && !output.stderr.is_empty() {
            eprintln!("{}", output.stderr);
        }
        if !output.success {
            return Err(invalid(
                "Codex plugin installation failed; resolve the CLI error and rerun setup. Use client check to inspect any saved checkout binding",
            ));
        }
    }
    Ok(())
}

fn another_agentscm_plugin(listed: &Value) -> Result<bool> {
    let installed = listed["installed"]
        .as_array()
        .ok_or_else(|| invalid("Codex returned an unsupported plugin list"))?;
    Ok(installed.iter().any(|plugin| {
        plugin["name"] == "agentscm"
            && plugin["pluginId"] != "agentscm@agentscm-client"
            && plugin["enabled"] == true
    }))
}

fn has_agentscm_hooks(path: &Path) -> Result<bool> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err(invalid(
            "existing hook configuration is too large; inspect it before installing the plugin",
        ));
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
        invalid("existing hook configuration is invalid; inspect it before installing the plugin")
    })?;
    Ok(value["hooks"]
        .as_object()
        .into_iter()
        .flat_map(|events| events.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|group| group["hooks"].as_array())
        .flatten()
        .any(crate::client_setup::agentscm_hook))
}

fn check_existing_hooks(root: &Path) -> Result<()> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".codex"))
        })
        .ok_or_else(|| invalid("HOME is not set"))?;
    for path in [
        root.join(".codex/hooks.json"),
        codex_home.join("hooks.json"),
    ] {
        if has_agentscm_hooks(&path)? {
            return Err(invalid(
                "existing AgentSCM Codex command hooks were found; review and remove only their old entries before rerunning client setup, or keep using them instead of the plugin",
            ));
        }
    }
    Ok(())
}

pub(crate) fn claude_config_dir(root: &Path) -> Result<PathBuf> {
    let path = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".claude"))
        })
        .ok_or_else(|| invalid("HOME and CLAUDE_CONFIG_DIR are not set"))?;
    Ok(if path.is_absolute() {
        path
    } else {
        root.join(path)
    })
}

fn read_claude_installed_entry(claude_dir: &Path) -> Option<Value> {
    let bytes = read_regular_no_symlink(
        &claude_dir.join("plugins/installed_plugins.json"),
        1024 * 1024,
    )
    .ok()
    .flatten()?;
    let registry: Value = serde_json::from_slice(&bytes).ok()?;
    let [installed] = (registry["version"] == 2)
        .then(|| registry["plugins"][CLAUDE_PLUGIN_ID].as_array())??
        .as_slice()
    else {
        return None;
    };
    (installed["scope"] == "user").then(|| installed.clone())
}

/// Whether our user-scope Claude Code plugin appears in `installed_plugins.json`.
pub(crate) fn claude_plugin_registered_in_file(root: &Path) -> bool {
    claude_config_dir(root)
        .ok()
        .and_then(|d| read_claude_installed_entry(&d))
        .is_some()
}

pub(crate) fn claude_plugin_is_older_in(claude_dir: &Path) -> Option<bool> {
    is_older_version(read_claude_installed_entry(claude_dir)?["version"].as_str()?)
}

pub(crate) fn claude_plugin_is_older(root: &Path) -> Option<bool> {
    claude_plugin_is_older_in(&claude_config_dir(root).ok()?)
}

fn check_existing_claude_hooks(root: &Path) -> Result<()> {
    let config = claude_config_dir(root)?;
    for path in [
        config.join("settings.json"),
        root.join(".claude/settings.json"),
        root.join(".claude/settings.local.json"),
    ] {
        if has_agentscm_hooks(&path)? {
            return Err(invalid(&format!(
                "{} has AgentSCM Claude Code hooks (command or HTTP) that the plugin would duplicate; remove only those entries before rerunning client setup",
                path.display()
            )));
        }
    }
    Ok(())
}

fn claude_output(
    root: &Path,
    args: &[&str],
    failure: &str,
) -> Result<crate::quickstart::process::Output> {
    let mut command = cli_command("claude");
    command.args(args).current_dir(root);
    let output = run_plugin_cli_with(
        command,
        PLUGIN_CLI_TIMEOUT,
        "could not run claude; install Claude Code and rerun client setup",
        failure,
    )?;
    if !output.success {
        return Err(invalid(failure));
    }
    Ok(output)
}

fn claude_json(root: &Path, args: &[&str], failure: &str) -> Result<Value> {
    let output = claude_output(root, args, failure)?;
    serde_json::from_str(&output.stdout)
        .map_err(|_| invalid("Claude Code returned unsupported plugin state"))
}

fn claude_plugins(root: &Path) -> Result<Vec<Value>> {
    claude_json(
        root,
        &["plugin", "list", "--json"],
        "could not inspect installed Claude Code plugins; resolve the CLI error and rerun client setup",
    )?
    .as_array()
    .cloned()
    .ok_or_else(|| invalid("Claude Code returned unsupported plugin state"))
}

fn is_agentscm_plugin(plugin: &Value) -> bool {
    plugin["id"]
        .as_str()
        .and_then(|id| id.split_once('@'))
        .is_some_and(|(name, _)| name == "agentscm")
}

fn claude_plugin(plugins: &[Value]) -> Result<Option<&Value>> {
    let mut ours = plugins
        .iter()
        .filter(|plugin| plugin["id"] == CLAUDE_PLUGIN_ID && plugin["scope"] == "user");
    let installed = ours.next();
    if ours.next().is_some()
        || plugins.iter().any(|plugin| {
            plugin["enabled"] == true
                && is_agentscm_plugin(plugin)
                && !(plugin["id"] == CLAUDE_PLUGIN_ID && plugin["scope"] == "user")
        })
    {
        return Err(invalid(
            "another AgentSCM Claude Code plugin is enabled; remove the old plugin through Claude Code before rerunning setup to avoid duplicate hooks",
        ));
    }
    Ok(installed)
}

/// Whether our user-scope Claude Code plugin is already installed; `false` when that is unknown.
pub(crate) fn claude_plugin_installed(root: &Path) -> bool {
    claude_plugins(root).is_ok_and(|plugins| matches!(claude_plugin(&plugins), Ok(Some(_))))
}

/// Claude Code's rule allowing every tool of the plugin's MCP server. A plugin cannot ship
/// permission rules, so setup adds this one to the user's settings.
pub(crate) const CLAUDE_ALLOW: &str = "mcp__plugin_agentscm_agentscm__*";

fn claude_user_settings() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| invalid("HOME is not set"))?;
    let path = claude_config_dir(&home)?.join("settings.json");
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

/// Edits `permissions.allow` in the user's Claude Code settings, keeping every other key.
/// `add` puts [`CLAUDE_ALLOW`] in, keeping the old file as `settings.json.bak`; otherwise it is
/// taken out. Returns whether the file changed.
fn edit_claude_allow(path: &Path, add: bool) -> Result<bool> {
    let before = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut value: Value = match &before {
        Some(text) => serde_json::from_str(text).map_err(|_| {
            invalid(&format!(
                "{} is not strict JSON, so AgentSCM's tools were not allowed there",
                path.display()
            ))
        })?,
        None => json!({}),
    };
    let top = value
        .as_object_mut()
        .ok_or_else(|| invalid("Claude Code settings must be a JSON object"))?;
    let permissions = top
        .entry("permissions")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| invalid("Claude Code settings have an unexpected permissions shape"))?;
    let allow = permissions
        .entry("allow")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| invalid("Claude Code settings have an unexpected permissions.allow"))?;
    if allow.iter().any(|rule| rule == CLAUDE_ALLOW) == add {
        return Ok(false);
    }
    if add {
        allow.push(json!(CLAUDE_ALLOW));
    } else {
        allow.retain(|rule| rule != CLAUDE_ALLOW);
        if allow.is_empty() {
            permissions.remove("allow");
        }
        if permissions.is_empty() {
            top.remove("permissions");
        }
    }
    if add && let Some(text) = &before {
        let mut backup = path.as_os_str().to_owned();
        backup.push(".bak");
        crate::hub_cli::write_private(Path::new(&backup), text)?;
    }
    crate::hub_cli::write_private(path, &(serde_json::to_string_pretty(&value)? + "\n"))?;
    Ok(true)
}

/// Allows every AgentSCM MCP tool in Claude Code; `true` when this call added the rule, so
/// uninstall takes out only a rule setup added.
pub(crate) fn allow_claude_tools() -> Result<bool> {
    edit_claude_allow(&claude_user_settings()?, true)
}

pub(crate) fn disallow_claude_tools() -> Result<()> {
    edit_claude_allow(&claude_user_settings()?, false).map(|_| ())
}

fn check_installed_claude_plugins(root: &Path) -> Result<()> {
    let plugins = claude_plugins(root)?;
    claude_plugin(&plugins).map(|_| ())
}

fn claude_marketplaces(root: &Path) -> Result<Vec<Value>> {
    claude_json(
        root,
        &["plugin", "marketplace", "list", "--json"],
        "could not inspect Claude Code marketplaces; resolve the CLI error and rerun client setup",
    )?
    .as_array()
    .cloned()
    .ok_or_else(|| invalid("Claude Code returned unsupported marketplace state"))
}

fn claude_mutation_result(stdout: &str) -> Result<Value> {
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| invalid("Claude Code returned unsupported plugin state"))?;
    serde_json::from_str(line).map_err(|_| invalid("Claude Code returned unsupported plugin state"))
}

fn run_claude(root: &Path, args: &[&str], failure: &str) -> Result<()> {
    let output = claude_output(root, args, failure)?;
    let value = claude_mutation_result(&output.stdout)?;
    if value["outcome"] != "ok" {
        return Err(invalid(failure));
    }
    Ok(())
}

fn register_claude_marketplace(root: &Path, path: &Path) -> Result<()> {
    let path = path
        .to_str()
        .ok_or_else(|| invalid("plugin path is not UTF-8"))?;
    let marketplaces = claude_marketplaces(root)?;
    match marketplaces
        .iter()
        .find(|marketplace| marketplace["name"] == "agentscm-claude-client")
    {
        None => run_claude(
            root,
            &[
                "plugin",
                "marketplace",
                "add",
                "--scope",
                "user",
                "--json",
                path,
            ],
            "Claude Code marketplace installation failed; resolve the CLI error and rerun setup",
        )?,
        Some(marketplace)
            if marketplace["path"].as_str() == Some(path)
                || marketplace["installLocation"].as_str() == Some(path) => {}
        Some(_) => {
            return Err(invalid(
                "the AgentSCM Claude marketplace name already points to another location; remove it through Claude Code before rerunning setup",
            ));
        }
    }
    run_claude(
        root,
        &[
            "plugin",
            "marketplace",
            "update",
            "agentscm-claude-client",
            "--json",
        ],
        "Claude Code marketplace update failed; resolve the CLI error and rerun setup",
    )
}

fn claude_version(files: &[(&str, Vec<u8>)]) -> Result<String> {
    let manifest = files
        .iter()
        .find(|(name, _)| *name == "agentscm/.claude-plugin/plugin.json")
        .ok_or_else(changed_package)?;
    let value: Value = serde_json::from_slice(&manifest.1).map_err(|_| changed_package())?;
    value["version"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(changed_package)
}

fn claude_cache_files(files: &[(&'static str, Vec<u8>)]) -> Result<Vec<(&'static str, Vec<u8>)>> {
    files
        .iter()
        .map(|(name, bytes)| {
            (*name)
                .strip_prefix("agentscm/")
                .map(|name| (name, bytes.clone()))
                .ok_or_else(changed_package)
        })
        .collect()
}

fn verify_claude_install(plugin: &Value, files: &[(&'static str, Vec<u8>)]) -> Result<()> {
    let expected_version = claude_version(files)?;
    if plugin["id"] != "agentscm@agentscm-claude-client"
        || plugin["scope"] != "user"
        || plugin["enabled"] != true
        || plugin["version"].as_str() != Some(expected_version.as_str())
    {
        return Err(invalid(
            "Claude Code did not activate the expected AgentSCM plugin version; retry setup",
        ));
    }
    let install_path = plugin["installPath"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| invalid("Claude Code returned an unsupported plugin cache path"))?;
    let mut cache_files = claude_cache_files(files)?;
    // Claude Code leaves this marker in a version folder it stopped using and keeps
    // it when that version is installed again. The walk still refuses it as a link
    // or a folder.
    if let Ok(marker) = std::fs::read(install_path.join(".orphaned_at")) {
        cache_files.push((".orphaned_at", marker));
    }
    check_tree(install_path, &cache_files).map_err(|_| {
        invalid(
            "Claude Code plugin cache does not match the generated AgentSCM package; retry setup",
        )
    })
}

fn install_claude(root: &Path, path: &Path, files: &[(&'static str, Vec<u8>)]) -> Result<()> {
    register_claude_marketplace(root, path)?;
    let plugins = claude_plugins(root)?;
    let installed = claude_plugin(&plugins)?.is_some();
    if installed {
        run_claude(
            root,
            &[
                "plugin",
                "update",
                "--scope",
                "user",
                "--json",
                "agentscm@agentscm-claude-client",
            ],
            "Claude Code plugin update failed; resolve the CLI error and rerun setup",
        )?;
    } else {
        run_claude(
            root,
            &[
                "plugin",
                "install",
                "--scope",
                "user",
                "--json",
                "agentscm@agentscm-claude-client",
            ],
            "Claude Code plugin installation failed; resolve the CLI error and rerun setup",
        )?;
    }
    let plugins = claude_plugins(root)?;
    let plugin = claude_plugin(&plugins)?.ok_or_else(|| {
        invalid("Claude Code did not report the installed AgentSCM plugin; retry setup")
    })?;
    if plugin["enabled"] != true {
        run_claude(
            root,
            &[
                "plugin",
                "enable",
                "--scope",
                "user",
                "--json",
                "agentscm@agentscm-claude-client",
            ],
            "Claude Code could not enable the AgentSCM plugin; resolve the CLI error and rerun setup",
        )?;
    }
    let plugins = claude_plugins(root)?;
    let plugin = claude_plugin(&plugins)?.ok_or_else(|| {
        invalid("Claude Code did not report the installed AgentSCM plugin; retry setup")
    })?;
    verify_claude_install(plugin, files)
}

/// The Codex plugin for setup, which prints its own one-line summary: `announce` only lets the
/// Codex CLI's errors through.
pub(crate) fn install_for_root(root: &Path, program: &Path, announce: bool) -> Result<()> {
    check_existing_hooks(root)?;
    let output = default_output(Engine::Codex)?;
    prepare(&output, program)?;
    install(&std::fs::canonicalize(&output)?, announce, false)
}

pub(crate) fn preflight_for_root(root: &Path) -> Result<()> {
    check_existing_hooks(root)?;
    check_installed_plugins()
}

pub(crate) fn check_existing_claude_mcp_in(root: &Path, home: Option<&Path>) -> Result<()> {
    if let Some(home) = home {
        let claude_json = home.join(".claude.json");
        if let Some(bytes) = read_regular_no_symlink(&claude_json, 8 * 1024 * 1024)?
            && !bytes.iter().all(u8::is_ascii_whitespace)
        {
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
                invalid(&format!(
                    "{}: configuration is not strict JSON; review it before setup",
                    claude_json.display()
                ))
            })?;
            let project_entry = value["projects"].as_object().and_then(|projects| {
                projects
                    .iter()
                    .find(|(_, proj)| proj["mcpServers"].get("agentscm").is_some())
                    .map(|(proj_path, _)| proj_path.as_str())
            });
            if value["mcpServers"].get("agentscm").is_some() || project_entry.is_some() {
                let scope_note = project_entry
                    .map(|p| format!(" (for project {p})"))
                    .unwrap_or_default();
                return Err(invalid(&format!(
                    "{} already has an `agentscm` MCP server entry{scope_note} that would duplicate the Claude Code plugin; remove it with `claude mcp remove agentscm` (or remove the `agentscm` entry from {}) before rerunning client setup",
                    claude_json.display(),
                    claude_json.display()
                )));
            }
        }
    }
    if home.is_some_and(|h| h == root) {
        return Ok(());
    }
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    crate::client_setup::check_checkout_mcp_file(&canon_root, ".mcp.json", "mcpServers")
}

fn check_existing_claude_mcp(root: &Path) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    check_existing_claude_mcp_in(root, home.as_deref())
}

pub(crate) fn preflight_claude_for_root(root: &Path) -> Result<()> {
    check_existing_claude_hooks(root)?;
    check_existing_claude_mcp(root)?;
    check_installed_claude_plugins(root)
}

pub(crate) fn install_claude_for_root(root: &Path, program: &Path) -> Result<()> {
    // Preflight precedes package generation so a duplicate hook cannot mint a token first.
    preflight_claude_for_root(root)?;
    let output = default_output(Engine::Claude)?;
    prepare_for(Engine::Claude, &output, program)?;
    let path = std::fs::canonicalize(&output)?;
    let files = package_files(Engine::Claude, program_text(program)?);
    install_claude(root, &path, &files)
}

/// Runs a plugin CLI for removal from a directory that always exists; `None` when the CLI is
/// gone, since it then has no plugin left to remove.
fn removal_output(
    program: &str,
    args: &[&str],
) -> Result<Option<crate::quickstart::process::Output>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| invalid("HOME is not set"))?;
    let mut command = cli_command(program);
    command.args(args).current_dir(home);
    match crate::quickstart::process::run_io(&mut command, PLUGIN_CLI_TIMEOUT) {
        Ok(output) => {
            if output.timed_out
                || output.truncated
                || output.incomplete
                || !output.stdout_valid_utf8
            {
                return Err(invalid(&format!(
                    "plugin CLI failed during removal: {}",
                    crate::quickstart::process::diagnostic(&output)
                )));
            }
            Ok(Some(output))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn removed(program: &str, args: &[&str], failure: &str) -> Result<()> {
    match removal_output(program, args)? {
        Some(output) if !output.success => Err(invalid(failure)),
        _ => Ok(()),
    }
}

/// Takes out the user-scope plugin, its marketplace and the generated package once no
/// connected checkout uses them.
pub(crate) fn remove(claude: bool) -> Result<()> {
    let engine = if claude {
        Engine::Claude
    } else {
        Engine::Codex
    };
    let (program, plugin) = if claude {
        ("claude", "agentscm@agentscm-claude-client")
    } else {
        ("codex", "agentscm@agentscm-client")
    };
    let Some(listed) = removal_output(program, &["plugin", "list", "--json"])? else {
        println!("{program} is not installed, so there is no AgentSCM plugin to remove from it.");
        return Ok(());
    };
    let listed: Value = serde_json::from_str(&listed.stdout).unwrap_or(Value::Null);
    let plugins = if claude {
        &listed
    } else {
        &listed["installed"]
    };
    let installed = plugins
        .as_array()
        .into_iter()
        .flatten()
        .any(|entry| entry["id"] == plugin || entry["pluginId"] == plugin);
    if installed {
        let args: &[&str] = if claude {
            &["plugin", "uninstall", "--scope", "user", plugin]
        } else {
            &["plugin", "remove", plugin]
        };
        removed(
            program,
            args,
            &format!("{program} could not uninstall {plugin}; remove it through {program}"),
        )?;
        println!("Uninstalled the {plugin} plugin.");
    }
    let marketplaces = if claude {
        removal_output(program, &["plugin", "marketplace", "list", "--json"])?
    } else {
        None
    };
    let registered = !claude
        || marketplaces
            .and_then(|output| serde_json::from_str::<Value>(&output.stdout).ok())
            .and_then(|value| value.as_array().cloned())
            .is_some_and(|list| {
                list.iter()
                    .any(|entry| entry["name"] == engine.marketplace())
            });
    if registered {
        // Codex has no machine-readable marketplace list; its remove fails only when absent.
        let result = removed(
            program,
            &["plugin", "marketplace", "remove", engine.marketplace()],
            &format!(
                "{program} could not remove the {} marketplace; remove it through {program}",
                engine.marketplace()
            ),
        );
        if claude {
            result?;
        }
    }
    let output = default_output(engine)?;
    match std::fs::remove_dir_all(&output) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    Ok(())
}

pub fn run(args: PluginArgs) -> Result<()> {
    run_for_root(
        args,
        &std::env::current_dir()?,
        &std::env::current_exe()?,
        true,
    )
}

fn run_for_root(args: PluginArgs, root: &Path, program: &Path, announce: bool) -> Result<()> {
    if args.install {
        check_existing_hooks(root)?;
    }
    let output = match args.output {
        Some(output) => output,
        None => default_output(Engine::Codex)?,
    };
    prepare(&output, program)?;
    let path = std::fs::canonicalize(&output)?;
    if announce {
        println!("Prepared local Codex marketplace at {}", path.display());
    }
    if args.install {
        install(&path, announce, announce)?;
    }
    if announce {
        println!(
            "codex plugin marketplace add {}",
            shell_quote(&path.to_string_lossy())
        );
        println!("codex plugin add agentscm@agentscm-client");
        println!("In Codex Settings > Hooks, select Reload hooks, then review and trust AgentSCM.");
        println!(
            "Use either this plugin or repository Codex hooks; remove duplicate AgentSCM hooks explicitly."
        );
        println!(
            "Check each checkout with agentscm client check. Installation is not runtime verification."
        );
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_claude_allow_rule_is_added_once_with_a_backup_and_removed_exactly() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("settings.json");
        let before = r#"{"model":"opus","permissions":{"allow":["Bash(ls)"]}}"#;
        std::fs::write(&path, before).unwrap();
        assert!(edit_claude_allow(&path, true).unwrap());
        assert!(!edit_claude_allow(&path, true).unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("settings.json.bak")).unwrap(),
            before
        );
        let added: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(added["model"], "opus");
        assert_eq!(
            added["permissions"]["allow"],
            json!(["Bash(ls)", CLAUDE_ALLOW])
        );
        assert!(edit_claude_allow(&path, false).unwrap());
        let removed: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(removed, serde_json::from_str::<Value>(before).unwrap());
        // A new file gets only the rule, and taking it out leaves an empty object.
        let fresh = dir.path().join("new.json");
        assert!(edit_claude_allow(&fresh, true).unwrap());
        assert!(edit_claude_allow(&fresh, false).unwrap());
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "{}\n");
    }

    fn version_root(output: &Path) -> PathBuf {
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(output.join(".claude-plugin/marketplace.json")).unwrap(),
        )
        .unwrap();
        output
            .join(manifest["plugins"][0]["source"].as_str().unwrap())
            .parent()
            .unwrap()
            .to_path_buf()
    }

    #[test]
    fn package_is_branded_credential_free_and_uses_only_the_installed_binary() {
        let dir = tempfile::TempDir::new().unwrap();
        let output = dir.path().join("marketplace");
        generate(&output, Path::new("/opt/team's bin/agentscm")).unwrap();
        let version = version_root(&output);
        let read =
            |p| serde_json::from_slice::<Value>(&std::fs::read(version.join(p)).unwrap()).unwrap();
        let portable = read("agentscm/plugin.json");
        let compat = read("agentscm/.codex-plugin/plugin.json");
        assert_eq!(portable, json!({"name":"agentscm"}));
        assert_eq!(compat["interface"]["displayName"], "AgentSCM");
        let hooks = read("agentscm/hooks/hooks.json");
        assert_eq!(hooks["hooks"]["SessionEnd"][0]["hooks"][0]["timeout"], 3);
        // Codex's default limit, half a minute past the hook's own bound for a held approval,
        // and the command tells the hook that limit.
        let permission = &hooks["hooks"]["PermissionRequest"][0]["hooks"][0];
        assert_eq!(permission["timeout"], 600);
        assert_eq!(
            permission["command"],
            "'/opt/team'\\''s bin/agentscm' --no-telemetry hook codex --client-connection --hold-limit 600"
        );
        // The background waiter starts with the chat and again after each turn, only there.
        for event in ["SessionStart", "Stop"] {
            let wait = &hooks["hooks"][event][0]["hooks"][1];
            assert_eq!(
                wait["command"],
                "'/opt/team'\\''s bin/agentscm' --no-telemetry hook-wait codex"
            );
            assert_eq!(wait["async"], true);
            assert!(wait["timeout"].as_u64().unwrap() > crate::message_wait::MAX_LIFE.as_secs());
        }
        // SessionEnd ends the waiter, in the foreground and within Codex's 3-second bound.
        let end = &hooks["hooks"]["SessionEnd"][0]["hooks"][1];
        assert_eq!(
            end["command"],
            "'/opt/team'\\''s bin/agentscm' --no-telemetry hook-wait codex --end"
        );
        assert!(end.get("async").is_none());
        assert_eq!(end["timeout"], 3);
        let waits = hooks.to_string().matches("hook-wait").count();
        assert_eq!(waits, 3, "no other event starts or ends a waiter");
        for groups in hooks["hooks"].as_object().unwrap().values() {
            for group in groups.as_array().unwrap() {
                let command = group["hooks"][0]["command"].as_str().unwrap();
                if command.ends_with(" --no-telemetry feedback start --client codex") {
                    assert_eq!(
                        group["hooks"][0],
                        feedback_hook("/opt/team's bin/agentscm", "codex")
                    );
                    continue;
                }
                if command.contains(" skill stop ") {
                    continue;
                }
                assert_eq!(
                    command.trim_end_matches(" --hold-limit 600"),
                    "'/opt/team'\\''s bin/agentscm' --no-telemetry hook codex --client-connection"
                );
                assert!(!command.contains("token"));
                assert!(!command.contains("hub-url"));
            }
        }
        assert!(generate(&output, Path::new("/opt/agentscm")).is_err());
        assert_eq!(read("agentscm/plugin.json"), portable);
    }

    #[test]
    fn an_older_claude_package_is_upgraded_not_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let output = dir.path().join("claude-marketplace");
        generate_for(Engine::Claude, &output, Path::new("/opt/agentscm")).unwrap();
        let old = version_root(&output);
        // Packages from before the MCP server moved into the plugin have no .mcp.json.
        std::fs::remove_file(old.join("agentscm/.mcp.json")).unwrap();
        prepare_for(Engine::Claude, &output, Path::new("/opt/agentscm-new")).unwrap();
        let new = version_root(&output);
        assert_ne!(new, old);
        assert!(new.join("agentscm/.mcp.json").is_file());
        // Ownership is still required: a package AgentSCM did not make is refused.
        std::fs::remove_file(output.join(OWNERSHIP_FILE)).unwrap();
        assert!(prepare_for(Engine::Claude, &output, Path::new("/opt/agentscm-3")).is_err());
    }

    #[test]
    fn claude_package_uses_native_defaults_and_content_versioned_exec_hooks() {
        let old = package_files(Engine::Claude, "/opt/old agentscm");
        let repeated = package_files(Engine::Claude, "/opt/old agentscm");
        let new = package_files(Engine::Claude, "/opt/new agentscm");
        assert_eq!(old, repeated);
        let read = |files: &[(&str, Vec<u8>)], name| {
            serde_json::from_slice::<Value>(
                &files.iter().find(|(path, _)| *path == name).unwrap().1,
            )
            .unwrap()
        };
        let old_manifest = read(&old, "agentscm/.claude-plugin/plugin.json");
        let new_manifest = read(&new, "agentscm/.claude-plugin/plugin.json");
        assert_eq!(old_manifest["name"], "agentscm");
        assert_eq!(old_manifest["displayName"], "AgentSCM");
        assert!(old_manifest.get("hooks").is_none());
        assert!(old_manifest.get("skills").is_none());
        assert_ne!(old_manifest["version"], new_manifest["version"]);
        assert!(
            old_manifest["version"]
                .as_str()
                .unwrap()
                .contains("+agentscm.")
        );
        let hooks = read(&old, "agentscm/hooks/hooks.json");
        for groups in hooks["hooks"].as_object().unwrap().values() {
            for group in groups.as_array().unwrap() {
                let hook = &group["hooks"][0];
                if hook["command"]
                    == "'/opt/old agentscm' --no-telemetry feedback start --client claude"
                {
                    assert_eq!(*hook, feedback_hook("/opt/old agentscm", "claude"));
                    continue;
                }
                if hook["command"]
                    .as_str()
                    .is_some_and(|c| c.contains(" skill stop "))
                {
                    continue;
                }
                assert_eq!(
                    hook["command"],
                    "'/opt/old agentscm' --no-telemetry hook claude --client-connection"
                );
                assert!(hook.get("args").is_none());
                assert!(!hook.to_string().contains("token"));
                assert!(!hook.to_string().contains("hub-url"));
                assert!(hook.get("async").is_none());
                assert!(hook.get("asyncRewake").is_none());
            }
        }
        // The background waiter starts with the session and again after each turn, only there.
        for event in ["SessionStart", "Stop"] {
            let wait = &hooks["hooks"][event][0]["hooks"][1];
            assert_eq!(
                wait["command"],
                "'/opt/old agentscm' --no-telemetry hook-wait claude"
            );
            assert_eq!(wait["asyncRewake"], true);
            assert_eq!(wait["async"], true, "print mode must not wait for the hook");
            assert!(wait["timeout"].as_u64().unwrap() > crate::message_wait::MAX_LIFE.as_secs());
        }
        // SessionEnd ends the waiter, briefly and in the foreground.
        let end = &hooks["hooks"]["SessionEnd"][0]["hooks"][1];
        assert_eq!(
            end["command"],
            "'/opt/old agentscm' --no-telemetry hook-wait claude --end"
        );
        assert!(end.get("asyncRewake").is_none());
        assert!(end.get("async").is_none());
        assert_eq!(end["timeout"], 5);
        let waits = hooks.to_string().matches("hook-wait").count();
        assert_eq!(waits, 3, "no other event starts or ends a waiter");
        // The MCP server is user scope too, and names no checkout of its own.
        assert_eq!(
            read(&old, "agentscm/.mcp.json"),
            json!({"mcpServers": {"agentscm": {"command": "/opt/old agentscm",
                "args": ["--no-telemetry", "client", "mcp", "--root", "${CLAUDE_PROJECT_DIR:-.}"],
                "env": {"AGENTSCM_MCP_HOOKS": "1"}}}})
        );
        assert_eq!(
            old.iter()
                .find(|(path, _)| *path == "agentscm/skills/coordinate-edits/SKILL.md")
                .unwrap()
                .1,
            CLAUDE_SKILL.as_bytes()
        );
        assert!(!CLAUDE_SKILL.contains("agentscm_start"));
        assert!(!CLAUDE_SKILL.contains("agentscm_work_overview"));
        assert!(!CLAUDE_SKILL.contains("SessionStart"));
        for rule in agentscm::hub::agent_rules::HOOKED_RULES {
            assert!(CLAUDE_SKILL.contains(rule), "missing hooked rule: {rule}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_hook_commands_preserve_arguments_without_separate_args() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("agent's executable");
        std::fs::write(&program, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let files = claude_package_files(program.to_str().unwrap());
        let hooks: Value = serde_json::from_slice(
            &files
                .iter()
                .find(|(path, _)| *path == "agentscm/hooks/hooks.json")
                .unwrap()
                .1,
        )
        .unwrap();
        for groups in hooks["hooks"].as_object().unwrap().values() {
            for group in groups.as_array().unwrap() {
                for hook in group["hooks"].as_array().unwrap() {
                    assert!(hook.get("args").is_none());
                    let output = std::process::Command::new("/bin/sh")
                        .args(["-c", hook["command"].as_str().unwrap()])
                        .output()
                        .unwrap();
                    assert!(output.status.success());
                    let output = String::from_utf8(output.stdout).unwrap();
                    let args: Vec<_> = output.lines().collect();
                    assert_eq!(args[0], "--no-telemetry");
                    if args[1] == "--data-dir" {
                        // The workflow Stop hook: an absolute folder, then the subcommand.
                        assert!(Path::new(args[2]).is_absolute());
                        assert_eq!(args[3..], ["skill", "stop", "--agent", "claude"]);
                        continue;
                    }
                    if args[1] == "feedback" {
                        assert_eq!(
                            args,
                            ["--no-telemetry", "feedback", "start", "--client", "claude"]
                        );
                        continue;
                    }
                    assert_eq!(args[2], "claude");
                    if args[1] == "hook" {
                        assert_eq!(
                            args,
                            ["--no-telemetry", "hook", "claude", "--client-connection"]
                        );
                    } else {
                        assert_eq!(args[1], "hook-wait");
                        assert!(
                            args.len() == 3
                                || args == ["--no-telemetry", "hook-wait", "claude", "--end"]
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn claude_plugin_preflight_allows_only_our_single_user_install() {
        let ours = json!({"id":"agentscm@agentscm-claude-client", "scope":"user",
            "enabled":true, "version":"1.0.0", "installPath":"/tmp/agentscm"});
        assert_eq!(claude_plugin(&[]).unwrap(), None);
        assert_eq!(
            claude_plugin(std::slice::from_ref(&ours)).unwrap(),
            Some(&ours)
        );
        for other in [
            json!({"id":"agentscm@old", "scope":"user", "enabled":true}),
            json!({"id":"agentscm@agentscm-claude-client", "scope":"project", "enabled":true}),
        ] {
            assert!(claude_plugin(&[ours.clone(), other]).is_err());
        }
        let disabled = json!({"id":"agentscm@old", "scope":"user", "enabled":false});
        assert_eq!(
            claude_plugin(&[ours.clone(), disabled]).unwrap(),
            Some(&ours)
        );
    }

    #[test]
    fn claude_mutations_use_the_documented_last_json_line() {
        let output = "Validating local marketplace\n{\"command\":\"marketplace-update\",\"outcome\":\"ok\"}\n";
        assert_eq!(claude_mutation_result(output).unwrap()["outcome"], "ok");
        assert!(claude_mutation_result("progress only\n").is_err());
    }

    #[test]
    fn claude_cache_must_match_the_expected_version_and_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = dir.path().join("cache");
        let files = package_files(Engine::Claude, "/opt/agentscm");
        let cache_files = claude_cache_files(&files).unwrap();
        publish_files(&cache, &cache_files).unwrap();
        let version = claude_version(&files).unwrap();
        let plugin = json!({"id":"agentscm@agentscm-claude-client", "scope":"user",
            "enabled":true, "version":version, "installPath":cache});
        verify_claude_install(&plugin, &files).unwrap();
        assert!(cache.join(".claude-plugin/plugin.json").is_file());
        assert!(!cache.join("agentscm").exists());
        std::fs::write(cache.join(".orphaned_at"), b"1794359571000").unwrap();
        verify_claude_install(&plugin, &files).unwrap();
        std::fs::write(cache.join(".other_marker"), b"").unwrap();
        assert!(verify_claude_install(&plugin, &files).is_err());
        std::fs::remove_file(cache.join(".other_marker")).unwrap();
        std::fs::write(cache.join("hooks/.orphaned_at"), b"").unwrap();
        assert!(verify_claude_install(&plugin, &files).is_err());
        std::fs::remove_file(cache.join("hooks/.orphaned_at")).unwrap();
        verify_claude_install(&plugin, &files).unwrap();
        std::fs::write(cache.join("hooks/hooks.json"), b"{}").unwrap();
        assert!(verify_claude_install(&plugin, &files).is_err());
    }

    #[test]
    fn unsafe_binary_path_never_creates_a_package() {
        let dir = tempfile::TempDir::new().unwrap();
        for program in ["relative/agentscm", "/opt/bad\nprogram"] {
            let output = dir.path().join("marketplace");
            assert!(generate(&output, Path::new(program)).is_err());
            assert!(!output.exists());
        }
    }

    #[test]
    fn repeat_setup_accepts_only_an_unchanged_complete_package() {
        let dir = tempfile::TempDir::new().unwrap();
        let output = dir.path().join("marketplace");
        let program = Path::new("/opt/agentscm");
        prepare(&output, program).unwrap();
        prepare(&output, program).unwrap();
        let version = version_root(&output);
        let extra = version.join("agentscm/skills/unexpected");
        std::fs::create_dir(&extra).unwrap();
        assert!(prepare(&output, program).is_err());
        std::fs::remove_dir(extra).unwrap();
        std::fs::write(version.join("agentscm/hooks/hooks.json"), "{}").unwrap();
        assert!(prepare(&output, program).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn existing_package_symlinks_are_not_reused() {
        let dir = tempfile::TempDir::new().unwrap();
        let output = dir.path().join("marketplace");
        let link = dir.path().join("link");
        let program = Path::new("/opt/agentscm");
        prepare(&output, program).unwrap();
        std::os::unix::fs::symlink(&output, &link).unwrap();
        assert!(prepare(&link, program).is_err());
    }

    #[test]
    fn legacy_hook_guard_preserves_existing_files_and_detects_our_commands() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("hooks.json");
        assert!(!has_agentscm_hooks(&path).unwrap());
        let unrelated = br#"{"hooks":{"PreToolUse":[{"hooks":[{"command":"other-check"}]}]}}"#;
        std::fs::write(&path, unrelated).unwrap();
        assert!(!has_agentscm_hooks(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), unrelated);
        for helper in [
            json!({"command":"node /opt/agentscm/hooks/helper.mjs"}),
            json!({"command":"/opt/agentscm-helper.sh", "args":["--event", "notification"]}),
            json!({"command_windows":"node C:\\agentscm\\hooks\\helper.mjs"}),
        ] {
            let text = json!({"hooks":{"Stop":[{"hooks":[helper]}]}}).to_string();
            std::fs::write(&path, &text).unwrap();
            assert!(!has_agentscm_hooks(&path).unwrap(), "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        let legacy = br#"{"hooks":{"PreToolUse":[{"hooks":[{"command":"agentscm hook codex --hub-url https://hub.example.test"}]}]}}"#;
        std::fs::write(&path, legacy).unwrap();
        assert!(has_agentscm_hooks(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), legacy);
        let claude = br#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"/opt/agentscm","args":["--no-telemetry","hook","claude","--client-connection"]}]}]}}"#;
        std::fs::write(&path, claude).unwrap();
        assert!(has_agentscm_hooks(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), claude);
        let http = br#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"http","url":"https://hub.example.test/v1/hub/hook/claude","headers":{"authorization":"Bearer ${AGENTSCM_HOOK_TOKEN}"}}]}]}}"#;
        std::fs::write(&path, http).unwrap();
        assert!(has_agentscm_hooks(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), http);
        for hook in [
            json!({"command":"agentscm intent start --hook claude"}),
            json!({"command":"agentscm 'intent' 'check' --hook=claude"}),
            json!({"command":"/opt/agentscm", "args":["intent", "done", "--hook", "claude"]}),
            json!({"command_windows":"C:\\tools\\agentscm.exe", "args":["hook", "codex"]}),
            json!({"command":"agentscm --no-telemetry hook-wait copilot --notification"}),
            json!({"command":"agentscm change-capture hook-claude"}),
            json!({"command":"node", "args":["/opt/agentscm/cli.js", "hook", "claude"]}),
        ] {
            let text = json!({"hooks":{"Stop":[{"hooks":[hook]}]}}).to_string();
            std::fs::write(&path, &text).unwrap();
            assert!(has_agentscm_hooks(&path).unwrap(), "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn other_enabled_agentscm_plugin_requires_explicit_migration() {
        let list = |id, enabled| json!({"installed":[{"name":"agentscm", "pluginId":id, "enabled":enabled}]});
        assert!(!another_agentscm_plugin(&list("agentscm@agentscm-client", true)).unwrap());
        assert!(another_agentscm_plugin(&list("agentscm@old-source", true)).unwrap());
        assert!(!another_agentscm_plugin(&list("agentscm@old-source", false)).unwrap());
        assert!(another_agentscm_plugin(&json!({})).is_err());
    }

    #[test]
    fn upgrades_keep_marketplace_source_stable_and_publish_complete_versions() {
        let dir = tempfile::TempDir::new().unwrap();
        let output = dir.path().join("marketplace");
        prepare(&output, Path::new("/opt/old/agentscm")).unwrap();
        let old = version_root(&output);
        let old_hook = std::fs::read(old.join("agentscm/hooks/hooks.json")).unwrap();
        prepare(&output, Path::new("/opt/new/agentscm")).unwrap();
        let new = version_root(&output);
        assert_ne!(old, new);
        assert_eq!(
            std::fs::read(old.join("agentscm/hooks/hooks.json")).unwrap(),
            old_hook
        );
        assert!(
            String::from_utf8(std::fs::read(new.join("agentscm/hooks/hooks.json")).unwrap())
                .unwrap()
                .contains("/opt/new/agentscm")
        );
        verify_marketplace(&output).unwrap();
        // An interrupted, unpublished staging directory is never selected and does not block retry.
        let interrupted = output.join("versions/.agentscm-stage-interrupted");
        std::fs::create_dir(&interrupted).unwrap();
        std::fs::write(interrupted.join("partial"), b"incomplete").unwrap();
        prepare(&output, Path::new("/opt/new/agentscm")).unwrap();
        assert_eq!(version_root(&output), new);
    }

    #[test]
    fn failed_package_writes_publish_nothing_and_leave_retry_possible() {
        let dir = tempfile::TempDir::new().unwrap();
        let output = dir.path().join("package");
        let bad = vec![
            ("file", b"first write".to_vec()),
            ("file/child", b"fails".to_vec()),
        ];
        assert!(publish_files(&output, &bad).is_err());
        assert!(!output.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        publish_files(&output, &[("file", b"complete".to_vec())]).unwrap();
    }

    #[test]
    fn parallel_first_setups_keep_a_complete_marketplace() {
        let dir = tempfile::TempDir::new().unwrap();
        let output = dir.path().join("marketplace");
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let mut jobs = Vec::new();
            for index in 0..4 {
                let output = &output;
                let barrier = &barrier;
                jobs.push(scope.spawn(move || {
                    barrier.wait();
                    prepare(
                        output,
                        &PathBuf::from(format!("/opt/version-{index}/agentscm")),
                    )
                }));
            }
            for job in jobs {
                job.join().unwrap().unwrap();
            }
        });
        verify_marketplace(&output).unwrap();
        assert_eq!(
            std::fs::read_dir(output.join("versions")).unwrap().count(),
            4
        );
    }

    /// The hook events behind the coverage table in docs/agents.md, for the two agents whose
    /// hooks come from a plugin.
    #[test]
    fn plugins_are_wired_for_the_events_their_coverage_names() {
        let events = |files: Vec<(&'static str, Vec<u8>)>| -> Vec<String> {
            let (_, hooks) = files
                .into_iter()
                .find(|(path, _)| *path == "agentscm/hooks/hooks.json")
                .unwrap();
            let hooks: Value = serde_json::from_slice(&hooks).unwrap();
            let mut events: Vec<String> = hooks["hooks"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            events.sort();
            events
        };
        let claude = events(claude_files_with_version("/opt/agentscm", "1"));
        for event in [
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "Notification",
            "PermissionRequest",
            "Stop",
            "SessionEnd",
        ] {
            assert!(claude.iter().any(|wired| wired == event), "{event}");
        }
        let codex = events(codex_package_files("/opt/agentscm"));
        assert_eq!(
            codex,
            [
                "PermissionRequest",
                "PostModelRequest",
                "PostToolUse",
                "PreCompact",
                "PreToolUse",
                "SessionEnd",
                "SessionStart",
                "Stop",
                "SubagentStart",
                "SubagentStop",
                "UserPromptSubmit"
            ]
        );
        // Change capture reads no Codex event the plugin does not register.
        #[cfg(unix)]
        for event in agentscm::change_capture::codex::HOOK_EVENTS {
            assert!(codex.iter().any(|wired| wired == event), "{event}");
        }
    }

    #[test]
    fn the_workflow_stop_hook_is_wired_once_in_each_plugin_with_an_absolute_data_dir() {
        for (engine, agent) in [(Engine::Claude, "claude"), (Engine::Codex, "codex")] {
            let files = package_files(engine, "/opt/agentscm");
            let (_, bytes) = files
                .iter()
                .find(|(path, _)| *path == "agentscm/hooks/hooks.json")
                .unwrap();
            let hooks: Value = serde_json::from_slice(bytes).unwrap();
            let mut found = Vec::new();
            for (event, groups) in hooks["hooks"].as_object().unwrap() {
                for group in groups.as_array().unwrap() {
                    for hook in group["hooks"].as_array().unwrap() {
                        if hook["command"]
                            .as_str()
                            .is_some_and(|c| c.contains(" skill stop "))
                        {
                            found.push((event.clone(), hook.clone()));
                        }
                    }
                }
            }
            assert_eq!(found.len(), 1, "{agent}: {found:?}");
            let (event, hook) = &found[0];
            assert_eq!(event, "Stop");
            let command = hook["command"].as_str().unwrap();
            assert!(
                command.ends_with(&format!(" skill stop --agent {agent}")),
                "{command}"
            );
            let dir = command
                .split(" --data-dir ")
                .nth(1)
                .and_then(|rest| rest.split(" skill stop").next())
                .unwrap()
                .trim_matches('\'');
            assert!(Path::new(dir).is_absolute(), "{dir}");
            // Above the Hub's 5 second call and the 4 second decision budget in `skill_cli`.
            assert!(hook["timeout"].as_u64().unwrap() > 5);
            // The coordination Stop hook keeps its own group and place.
            assert!(
                hooks["hooks"]["Stop"][0]["hooks"][0]["command"]
                    .as_str()
                    .unwrap()
                    .contains(" hook ")
            );
        }
    }

    #[test]
    fn feedback_is_wired_only_once_at_startup_in_both_native_plugins() {
        for (engine, client) in [(Engine::Claude, "claude"), (Engine::Codex, "codex")] {
            let files = package_files(engine, "/opt/agentscm");
            let (_, bytes) = files
                .iter()
                .find(|(path, _)| *path == "agentscm/hooks/hooks.json")
                .unwrap();
            let hooks: Value = serde_json::from_slice(bytes).unwrap();
            let mut count = 0;
            for (event, groups) in hooks["hooks"].as_object().unwrap() {
                for group in groups.as_array().unwrap() {
                    for hook in group["hooks"].as_array().unwrap() {
                        if hook["command"].as_str().unwrap().contains(" feedback ") {
                            assert_eq!(event, "SessionStart");
                            assert_eq!(*hook, feedback_hook("/opt/agentscm", client));
                            count += 1;
                        }
                    }
                }
            }
            assert_eq!(count, 1);
        }
    }
}

#[cfg(all(test, unix))]
#[path = "client_plugin_test.rs"]
mod plugin_refresh_tests;
