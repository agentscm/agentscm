//! Ed25519-verified client self-update from signed GitHub Releases, plus ledger-only pruning.

use std::path::{Path, PathBuf};

use agentscm::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::quickstart::manifest::{
    Manifest, acquire_lease_in, acquire_lease_in_with_timeout_blocking,
};

/// Compiled-in 32-byte Ed25519 public key (lowercase hex) corresponding to `RELEASE_SIGNING_KEY`.
pub(crate) const RELEASE_PUBLIC_KEY_HEX: &str =
    "d4ce8533ca88d963cd0c74096c7a95ba1dbb14b1d06723f75af4b66f58b1f4e7";
const SCHEMA: u8 = 1;
const STATE_LIMIT_BYTES: u64 = 32 * 1024;
const LAST_ERROR_CHARS: usize = 256;
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
pub(crate) const RESIDENT_CHECK_INTERVAL_SECS: i64 = 6 * 60 * 60;
pub(crate) const CLI_CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;

#[derive(Debug, Default, clap::Args)]
pub struct UpdateArgs {
    /// Run a non-interactive background update check (used by detached auto-update).
    #[arg(long, hide = true)]
    pub(crate) background: bool,
    /// Refresh installed user-scope agent integrations for this binary and exit.
    #[arg(long, hide = true, conflicts_with_all = ["background", "complete_swap"])]
    pub(crate) refresh_only: bool,
    /// Retry swapping a verified staged release binary after a locked-executable update.
    #[arg(long, hide = true, conflicts_with_all = ["background", "refresh_only"])]
    pub(crate) complete_swap: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ManualAttention {
    pub(crate) agent: String,
    pub(crate) kind: String,
    pub(crate) summary: String,
    pub(crate) action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recorded_at: Option<i64>,
}

/// The client-service `auto-update.json` state; unknown fields (such as a retired
/// `last_attempt_at`) are ignored so older files still load.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub(crate) schema: u8,
    pub(crate) enabled: bool,
    pub(crate) last_checked_at: Option<i64>,
    pub(crate) last_result: Option<String>,
    pub(crate) last_error: Option<String>,
    pub(crate) latest_seen_version: Option<String>,
    pub(crate) managed_versions: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) managed_sha256: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) refreshed_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_hooks_sha256: Option<String>,
    #[serde(default)]
    pub(crate) manual_attention: Vec<ManualAttention>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            enabled: true,
            last_checked_at: None,
            last_result: None,
            last_error: None,
            latest_seen_version: None,
            managed_versions: Vec::new(),
            managed_sha256: std::collections::BTreeMap::new(),
            refreshed_version: None,
            codex_hooks_sha256: None,
            manual_attention: Vec::new(),
        }
    }
}

/// Canonical `MAJOR.MINOR.PATCH` stable version with no pre-release or build metadata.
/// Dev and commit builds (`+…`, `-dev`) are not, so they never auto-update.
pub(crate) fn parse_plain_stable_semver(version: &str) -> Option<semver::Version> {
    let parsed = semver::Version::parse(version).ok()?;
    (parsed.pre.is_empty() && parsed.build.is_empty() && parsed.to_string() == version)
        .then_some(parsed)
}

fn sanitize_error(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(LAST_ERROR_CHARS)
        .collect();
    cleaned.trim().to_owned()
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

pub(crate) fn state_path(config: &Path) -> PathBuf {
    config.join("agentscm/client-service/auto-update.json")
}

pub(crate) fn load_state(config: &Path) -> Result<State> {
    let state: State = crate::client_service::read(&state_path(config))?.unwrap_or_default();
    if state.schema != SCHEMA {
        return Err(invalid("auto-update state schema is unknown"));
    }
    Ok(state)
}

fn save_state(config: &Path, state: &State) -> Result<()> {
    let contents = format!("{}\n", serde_json::to_string_pretty(state)?);
    if contents.len() as u64 > STATE_LIMIT_BYTES {
        return Err(invalid("auto-update state exceeds its limit"));
    }
    crate::hub_cli::write_private(&state_path(config), &contents)
}

/// Loads, changes and saves the state under the quickstart lease.
fn update_state<T>(config: &Path, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    let _lease = acquire_lease_in(config)?;
    let mut state = load_state(config)?;
    let value = change(&mut state)?;
    save_state(config, &state)?;
    Ok(value)
}

pub(crate) fn set_enabled(config: &Path, enabled: bool) -> Result<State> {
    update_state(config, |state| {
        state.enabled = enabled;
        if !enabled {
            state.last_result = Some("disabled".into());
            state.last_error = None;
        } else if state.last_result.as_deref() == Some("disabled") {
            state.last_result = None;
        }
        Ok(state.clone())
    })
}

pub(crate) fn record_result_locked(config: &Path, result: &str, error: Option<&str>) {
    let Ok(mut state) = load_state(config) else {
        return;
    };
    state.last_result = Some(result.to_owned());
    state.last_error = error.map(sanitize_error);
    let _ = save_state(config, &state);
}

pub(crate) fn clear_managed_versions_locked(config: &Path) -> Result<()> {
    if !state_path(config).try_exists()? {
        return Ok(());
    }
    let mut state = load_state(config)?;
    if !state.managed_versions.is_empty()
        || !state.managed_sha256.is_empty()
        || state.refreshed_version.is_some()
        || state.codex_hooks_sha256.is_some()
        || !state.manual_attention.is_empty()
    {
        state.managed_versions.clear();
        state.managed_sha256.clear();
        state.refreshed_version = None;
        state.codex_hooks_sha256 = None;
        state.manual_attention.clear();
        save_state(config, &state)?;
    }
    Ok(())
}

fn active_codex_hooks_sha256(config: &Path) -> Option<String> {
    crate::client_plugin::active_codex_hooks_sha256_in(config)
}

fn apply_clear_agent_attention(state: &mut State, config: &Path, agent: &str) -> bool {
    let before_len = state.manual_attention.len();
    state.manual_attention.retain(|item| item.agent != agent);
    let mut changed = state.manual_attention.len() != before_len;
    if agent == "codex"
        && let Some(hooks_sha) = active_codex_hooks_sha256(config)
        && state.codex_hooks_sha256.as_deref() != Some(hooks_sha.as_str())
    {
        state.codex_hooks_sha256 = Some(hooks_sha);
        changed = true;
    }
    changed
}

pub(crate) fn clear_agent_attention_locked(config: &Path, agent: &str) {
    if !state_path(config).try_exists().unwrap_or(false) {
        return;
    }
    let Ok(mut state) = load_state(config) else {
        return;
    };
    if apply_clear_agent_attention(&mut state, config, agent) {
        let _ = save_state(config, &state);
    }
}

pub(crate) fn clear_agent_attention(config: &Path, agent: &str) {
    if !state_path(config).try_exists().unwrap_or(false) {
        return;
    }
    let Ok(_lease) = acquire_lease_in(config) else {
        return;
    };
    clear_agent_attention_locked(config, agent);
}

pub(crate) fn clear_codex_hooks_changed_if_verified(config: &Path, observed_at: i64) {
    let matches = |item: &ManualAttention| {
        item.agent == "codex"
            && item.kind == "codex_hooks_changed"
            && item.recorded_at.is_none_or(|at| observed_at >= at)
    };
    let Ok(initial) = load_state(config) else {
        return;
    };
    if !initial.manual_attention.iter().any(matches) {
        return;
    }
    let Ok(_lease) = acquire_lease_in(config) else {
        return;
    };
    let Ok(mut state) = load_state(config) else {
        return;
    };
    let before_len = state.manual_attention.len();
    state.manual_attention.retain(|item| !matches(item));
    if state.manual_attention.len() != before_len {
        let _ = save_state(config, &state);
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"].into_iter().find_map(|key| {
        std::env::var_os(key)
            .filter(|val| !val.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallChannel {
    /// Self-managed binary under `~/.agentscm/bin`.
    Managed,
    /// Externally managed package-manager or native-installer binary
    /// (Homebrew, `.pkg`, `.dmg`/`.app`, Linux system package, `.msi`/`winget`).
    PackageManager,
    /// Unmanaged binary (source checkout, cache, temp dir, custom path).
    Unmanaged,
}

fn normalize_slash_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    raw.strip_prefix("//?/").unwrap_or(&raw).to_owned()
}

fn is_agentscm_binary_name(norm_slash_path: &str) -> bool {
    norm_slash_path.rsplit('/').next().is_some_and(|name| {
        let lower = name.to_ascii_lowercase();
        lower == "agentscm" || lower == "agentscm.exe"
    })
}

fn strip_windows_drive_prefix(lower_path: &str) -> Option<&str> {
    let bytes = lower_path.as_bytes();
    (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/')
        .then(|| &lower_path[3..])
}

fn is_package_manager_path_raw(home: &Path, path: &Path) -> bool {
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return false;
    }
    let norm = normalize_slash_path(path);
    if norm.split('/').any(|part| part == "..") || !is_agentscm_binary_name(&norm) {
        return false;
    }
    if matches!(
        norm.as_str(),
        "/Applications/AgentSCM.app/Contents/MacOS/agentscm"
            | "/opt/homebrew/bin/agentscm"
            | "/usr/local/bin/agentscm"
            | "/home/linuxbrew/.linuxbrew/bin/agentscm"
            | "/usr/bin/agentscm"
    ) || norm.starts_with("/opt/homebrew/Cellar/agentscm/")
        || norm.starts_with("/usr/local/Cellar/agentscm/")
        || norm.starts_with("/home/linuxbrew/.linuxbrew/Cellar/agentscm/")
    {
        return true;
    }
    let lower = norm.to_ascii_lowercase();
    if let Some(rest) = strip_windows_drive_prefix(&lower)
        && matches!(
            rest,
            "program files/agentscm/agentscm.exe" | "program files (x86)/agentscm/agentscm.exe"
        )
    {
        return true;
    }
    let canon_home = home.canonicalize().ok();
    for base in std::iter::once(home).chain(canon_home.as_deref()) {
        let user_app =
            normalize_slash_path(&base.join("Applications/AgentSCM.app/Contents/MacOS/agentscm"));
        if norm == user_app {
            return true;
        }
        let base_lower = normalize_slash_path(base).to_ascii_lowercase();
        let base_trimmed = base_lower.trim_end_matches('/');
        if lower == format!("{base_trimmed}/appdata/local/programs/agentscm/agentscm.exe")
            || lower == format!("{base_trimmed}/appdata/local/microsoft/winget/links/agentscm.exe")
            || lower.starts_with(&format!(
                "{base_trimmed}/appdata/local/microsoft/winget/packages/"
            ))
        {
            return true;
        }
    }
    false
}

pub(crate) fn install_channel_in(home: &Path, exe: &Path) -> InstallChannel {
    if is_managed_install_exe(home, exe) {
        return InstallChannel::Managed;
    }
    let effective = match exe.canonicalize() {
        Ok(canon) => canon,
        Err(_) => {
            if exe
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                return InstallChannel::Unmanaged;
            }
            exe.to_path_buf()
        }
    };
    if is_package_manager_path_raw(home, &effective) {
        InstallChannel::PackageManager
    } else {
        InstallChannel::Unmanaged
    }
}

pub(crate) fn is_managed_install_exe(home: &Path, exe: &Path) -> bool {
    let (Ok(canon_dir), Ok(canon_exe)) = (
        crate::quickstart::binary::bin_dir(home).canonicalize(),
        exe.canonicalize(),
    ) else {
        return false;
    };
    canon_exe.parent() == Some(canon_dir.as_path())
}

pub(crate) fn env_disabled_from(val: Option<&str>) -> bool {
    val == Some("1")
}

pub(crate) fn env_disabled() -> bool {
    env_disabled_from(std::env::var("AGENTSCM_NO_AUTO_UPDATE").ok().as_deref())
}

fn read_manifest_if_present(config: &Path) -> Result<Option<Manifest>> {
    use std::io::Read;

    const MANIFEST_LIMIT: u64 = 256 * 1024;
    let path = config.join("agentscm/quickstart.json");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MANIFEST_LIMIT {
        return Err(invalid(
            "quickstart manifest is not a bounded regular file; skipping prune",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MANIFEST_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MANIFEST_LIMIT {
        return Err(invalid(
            "quickstart manifest exceeds size limit; skipping prune",
        ));
    }
    let manifest = serde_json::from_slice::<Manifest>(&bytes)
        .map_err(|_| invalid("quickstart manifest is corrupt; skipping prune"))?;
    Ok(Some(manifest))
}

pub(crate) fn refresh_integrations_with(
    home: &Path,
    config: &Path,
    program: &Path,
    current_version: &str,
    mut installer: impl FnMut(crate::client_setup::Agent, &Path) -> Result<()>,
) -> Result<bool> {
    use crate::client_setup::Agent;
    use clap::ValueEnum;

    if load_state(config)?.refreshed_version.as_deref() == Some(current_version) {
        return Ok(false);
    }
    let _lease =
        acquire_lease_in_with_timeout_blocking(config, std::time::Duration::from_secs(10))?;
    let mut state = load_state(config)?;
    if state.refreshed_version.as_deref() == Some(current_version) {
        return Ok(false);
    }
    let manifest = read_manifest_if_present(config)?;
    let agents: Vec<Agent> = <Agent as ValueEnum>::value_variants()
        .iter()
        .copied()
        .filter(|agent| {
            manifest
                .as_ref()
                .is_some_and(|m| m.agents.iter().any(|name| name == agent.name()))
                || crate::client_setup::user_scope_installed(*agent, home)
                || (*agent == Agent::Claude
                    && crate::client_plugin::claude_plugin_registered_in_file(home))
        })
        .collect();
    let has_codex = agents.contains(&Agent::Codex);
    state
        .manual_attention
        .retain(|item| has_codex && item.agent == "codex" && item.kind == "codex_hooks_changed");
    let now = agentscm::hub::store::unix_now();
    let mut all_succeeded = true;
    for agent in agents {
        let before_hooks = if agent == Agent::Codex {
            let before = state
                .codex_hooks_sha256
                .clone()
                .or_else(|| crate::client_plugin::active_codex_hooks_sha256_in(config));
            if state.codex_hooks_sha256.is_none() {
                state.codex_hooks_sha256 = before.clone();
            }
            before
        } else {
            None
        };
        match installer(agent, program) {
            Ok(()) => {
                if agent == Agent::Codex {
                    let after_hooks = crate::client_plugin::active_codex_hooks_sha256_in(config);
                    if let Some(after) = &after_hooks {
                        state.codex_hooks_sha256 = Some(after.clone());
                    }
                    if let (Some(before), Some(after)) =
                        (before_hooks.as_deref(), after_hooks.as_deref())
                        && before != after
                        && !state
                            .manual_attention
                            .iter()
                            .any(|item| item.agent == "codex" && item.kind == "codex_hooks_changed")
                    {
                        state.manual_attention.push(ManualAttention {
                            agent: "codex".into(),
                            kind: "codex_hooks_changed".into(),
                            summary: "Codex plugin hooks changed during automatic refresh."
                                .into(),
                            action: "In Codex, run `/hooks` once to review and trust the updated AgentSCM hooks, then restart Codex sessions.".into(),
                            recorded_at: Some(now),
                        });
                    }
                }
            }
            Err(err) => {
                all_succeeded = false;
                state.manual_attention.push(ManualAttention {
                    agent: agent.name().to_owned(),
                    kind: "refresh_failed".into(),
                    summary: sanitize_error(&err.to_string()),
                    action: format!(
                        "Run `agentscm client setup --agent {}` in a terminal, then restart {}.",
                        agent.name(),
                        agent.label()
                    ),
                    recorded_at: Some(now),
                });
            }
        }
    }
    if all_succeeded {
        state.refreshed_version = Some(current_version.to_owned());
    }
    save_state(config, &state)?;
    Ok(true)
}

pub(crate) fn refresh_program_for(home: &Path, current_exe: &Path) -> Option<PathBuf> {
    match install_channel_in(home, current_exe) {
        InstallChannel::Managed => link_points_to_exe(home, current_exe).then(|| {
            crate::quickstart::binary::bin_dir(home).join(crate::quickstart::binary::LINK)
        }),
        InstallChannel::PackageManager => {
            if !current_exe.try_exists().unwrap_or(false) {
                return None;
            }
            let candidates = crate::client_service::system_install_candidates(home);
            Some(
                crate::client_service::find_system_executable_for(
                    home,
                    current_exe,
                    std::env::var_os("PATH").as_deref(),
                    &candidates,
                )
                .unwrap_or_else(|| current_exe.to_path_buf()),
            )
        }
        InstallChannel::Unmanaged => None,
    }
}

pub(crate) fn refresh_integrations() -> Result<bool> {
    if parse_plain_stable_semver(env!("AGENTSCM_INSTALL_VERSION")).is_none() {
        return Ok(false);
    }
    let Some(home) = home_dir() else {
        return Ok(false);
    };
    let config = crate::hub_cli::config_dir()?;
    let Ok(current_exe) = std::env::current_exe() else {
        return Ok(false);
    };
    let Some(program) = refresh_program_for(&home, &current_exe) else {
        return Ok(false);
    };
    refresh_integrations_with(
        &home,
        &config,
        &program,
        env!("AGENTSCM_INSTALL_VERSION"),
        crate::client_setup::install_user,
    )
}

pub(crate) fn refresh_integrations_settled() -> bool {
    refresh_integrations().is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackgroundAction {
    None,
    CompleteLockedSwap(PathBuf),
    UpdateAndRefresh,
    RefreshOnly,
}

fn link_points_to_exe(home: &Path, current_exe: &Path) -> bool {
    let link = crate::quickstart::binary::bin_dir(home).join(crate::quickstart::binary::LINK);
    match (link.canonicalize(), current_exe.canonicalize()) {
        (Ok(canon_link), Ok(canon_exe)) if canon_link == canon_exe => true,
        #[cfg(not(unix))]
        (Ok(canon_link), Ok(canon_exe)) => {
            is_managed_install_exe(home, &canon_exe)
                && crate::quickstart::binary::same_contents(&canon_link, &canon_exe)
        }
        _ => false,
    }
}

pub(crate) fn pending_locked_swap_executable(
    home: &Path,
    state: &State,
) -> Option<(String, PathBuf)> {
    if state.last_result.as_deref() != Some("updated_locked") {
        return None;
    }
    let version = state.latest_seen_version.as_ref()?;
    let target_semver = parse_plain_stable_semver(version)?;
    if !state.managed_versions.contains(version) {
        return None;
    }
    let expected_sha = state.managed_sha256.get(version)?;
    if engine::install_link_is_ahead_or_at(home, &target_semver) {
        return None;
    }
    let staged =
        crate::quickstart::binary::bin_dir(home).join(engine::installed_file_name(version));
    if !staged
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_file())
    {
        return None;
    }
    let actual_sha = crate::client_service::executable_hash(&staged).ok()?;
    (actual_sha == *expected_sha).then(|| (version.clone(), staged))
}

pub(crate) fn complete_pending_locked_swap_in(home: &Path, config: &Path) -> Result<bool> {
    let initial = load_state(config)?;
    if pending_locked_swap_executable(home, &initial).is_none() {
        return Ok(false);
    }
    update_state(config, |state| {
        let Some((version, _)) = pending_locked_swap_executable(home, state) else {
            return Ok(false);
        };
        let swapped = engine::swap_install_link(
            &crate::quickstart::binary::bin_dir(home),
            &engine::installed_file_name(&version),
        )?;
        if swapped {
            state.last_result = Some("updated".into());
            state.last_error = None;
        }
        Ok(swapped)
    })
}

pub(crate) fn plan_background_maintenance(
    home: &Path,
    config: &Path,
    current_exe: &Path,
    current_version: &str,
    now: i64,
    env_off: bool,
    resident_active: bool,
) -> BackgroundAction {
    if parse_plain_stable_semver(current_version).is_none() || resident_active {
        return BackgroundAction::None;
    }
    let channel = install_channel_in(home, current_exe);
    if channel == InstallChannel::Unmanaged {
        return BackgroundAction::None;
    }
    let state = load_state(config).unwrap_or_default();
    let need_refresh = state.refreshed_version.as_deref() != Some(current_version)
        && refresh_program_for(home, current_exe).is_some();
    if channel == InstallChannel::PackageManager {
        return if need_refresh {
            BackgroundAction::RefreshOnly
        } else {
            BackgroundAction::None
        };
    }
    if !env_off
        && state.enabled
        && let Some((_, staged_exe)) = pending_locked_swap_executable(home, &state)
    {
        return BackgroundAction::CompleteLockedSwap(staged_exe);
    }
    let interval_elapsed = !state
        .last_checked_at
        .is_some_and(|last| last <= now && now.saturating_sub(last) < CLI_CHECK_INTERVAL_SECS);
    let need_update = !env_off && state.enabled && interval_elapsed;
    if need_update {
        BackgroundAction::UpdateAndRefresh
    } else if need_refresh {
        BackgroundAction::RefreshOnly
    } else {
        BackgroundAction::None
    }
}

pub(crate) fn maybe_spawn_background_maintenance() {
    use std::process::{Command, Stdio};

    let (Some(home), Ok(config), Ok(exe)) = (
        home_dir(),
        crate::hub_cli::config_dir(),
        std::env::current_exe(),
    ) else {
        return;
    };
    let now = agentscm::hub::store::unix_now();
    let env_off = env_disabled();
    let resident_active = cfg!(any(target_os = "macos", target_os = "linux"))
        && crate::client_service::is_resident_running();
    let (spawn_exe, flag) = match plan_background_maintenance(
        &home,
        &config,
        &exe,
        env!("AGENTSCM_INSTALL_VERSION"),
        now,
        env_off,
        resident_active,
    ) {
        BackgroundAction::None => return,
        BackgroundAction::CompleteLockedSwap(staged_exe) => (staged_exe, "--complete-swap"),
        BackgroundAction::UpdateAndRefresh => (exe, "--background"),
        BackgroundAction::RefreshOnly => (exe, "--refresh-only"),
    };
    let mut cmd = Command::new(spawn_exe);
    cmd.args(["--no-telemetry", "update", flag])
        .env_remove("AGENTSCM_VERIFIED_INSTALL")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x08000000);
    let _ = cmd.spawn();
}

pub(crate) fn installed_newer_version_in(
    home: &Path,
    running_exe: &Path,
    running_version: &str,
) -> Option<String> {
    if parse_plain_stable_semver(running_version).is_none()
        || !is_managed_install_exe(home, running_exe)
    {
        return None;
    }
    let installed = crate::client_service::installed_version_in(home)?;
    let _ = parse_plain_stable_semver(&installed)?;
    crate::client_session::is_older_version(running_version, &installed).then_some(installed)
}

mod engine {
    use std::collections::BTreeSet;
    use std::fs::{OpenOptions, TryLockError};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use agentscm::lease::Lease;
    use agentscm::{Error, Result};
    use ed25519_dalek::{Signature, VerifyingKey};
    use sha2::{Digest, Sha256};

    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    use super::*;
    use crate::quickstart::binary;
    use crate::quickstart::manifest::acquire_lease_in;

    pub(super) const RELEASE_BASE_URL: &str = "https://github.com/agentscm/agentscm";
    pub(super) const SIGNATURE_DOMAIN: &[u8] = b"agentscm.release-sha256sums/v1\n";
    pub(super) const SUMS_MAX_BYTES: usize = 64 * 1024;
    const SIG_MAX_BYTES: usize = 1024;
    // Matches client_service::executable_hash, which refuses larger binaries at handoff.
    const BINARY_MAX_BYTES: usize = 128 * 1024 * 1024;
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
    const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
    const FORCE_CHECK_LEASE_WAIT: Duration = Duration::from_secs(15);
    const RETAIN_MANAGED_COUNT: usize = 2;
    // Bare client identifier only: never include version, OS, architecture, install ID or telemetry.
    const USER_AGENT: &str = "agentscm";

    #[derive(Clone)]
    pub(crate) struct Source<'a> {
        pub(crate) base_url: &'a str,
        pub(crate) verifying_key: VerifyingKey,
        pub(crate) current_version: &'a str,
        pub(crate) target: Option<&'static str>,
        pub(crate) allow_http_loopback: bool,
    }

    #[derive(Clone, Copy)]
    pub(crate) struct CheckOptions<'a> {
        pub(crate) force: bool,
        pub(crate) interval_secs: i64,
        pub(crate) current_exe: Option<&'a Path>,
        pub(crate) env_disabled: bool,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum CheckOutcome {
        SkippedDevBuild,
        SkippedUnmanagedInstall,
        Disabled,
        IntervalNotElapsed,
        CheckInProgress,
        UnsupportedPlatform,
        UpToDate {
            version: String,
        },
        Updated {
            version: String,
            executable: PathBuf,
            sha256: String,
        },
        UpdatedLocked {
            version: String,
            executable: PathBuf,
            sha256: String,
        },
    }

    pub(crate) fn decode_lower_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
        if text.len() != N * 2 {
            return None;
        }
        let mut out = [0_u8; N];
        for (dst, chunk) in out.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
            let hi = match chunk[0] {
                b'0'..=b'9' => chunk[0] - b'0',
                b'a'..=b'f' => chunk[0] - b'a' + 10,
                _ => return None,
            };
            let lo = match chunk[1] {
                b'0'..=b'9' => chunk[1] - b'0',
                b'a'..=b'f' => chunk[1] - b'a' + 10,
                _ => return None,
            };
            *dst = (hi << 4) | lo;
        }
        Some(out)
    }

    pub(crate) fn compiled_verifying_key() -> Result<VerifyingKey> {
        parse_verifying_key_hex(RELEASE_PUBLIC_KEY_HEX)
    }

    pub(crate) fn parse_verifying_key_hex(hex: &str) -> Result<VerifyingKey> {
        let bytes = decode_lower_hex::<32>(hex)
            .ok_or_else(|| invalid("auto-update verifying key hex is invalid"))?;
        let key = VerifyingKey::from_bytes(&bytes)
            .map_err(|_| invalid("auto-update verifying key bytes are invalid"))?;
        if key.is_weak() {
            return Err(invalid("auto-update verifying key is weak"));
        }
        Ok(key)
    }

    pub(crate) fn release_target_for(os: &str, arch: &str) -> Option<&'static str> {
        match (os, arch) {
            ("macos", "aarch64") => Some("aarch64-apple-darwin"),
            ("macos", "x86_64") => Some("x86_64-apple-darwin"),
            ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
            ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
            ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
            _ => None,
        }
    }

    pub(crate) fn release_target() -> Option<&'static str> {
        release_target_for(std::env::consts::OS, std::env::consts::ARCH)
    }

    pub(crate) fn asset_name(target: &str) -> String {
        if target.ends_with("-windows-msvc") {
            format!("agentscm-{target}.exe")
        } else {
            format!("agentscm-{target}")
        }
    }

    pub(crate) fn installed_file_name(version: &str) -> String {
        format!("agentscm-{version}{}", std::env::consts::EXE_SUFFIX)
    }

    pub(crate) fn is_locked_exe_error(err: &std::io::Error) -> bool {
        err.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(err.raw_os_error(), Some(5 | 32 | 33))
    }

    pub(crate) fn check_lock_path(config: &Path) -> PathBuf {
        config.join("agentscm/client-service/update-check.lock")
    }

    fn try_acquire_check_lease_once(config: &Path) -> Result<Option<Lease>> {
        let lock = check_lock_path(config);
        let dir = lock
            .parent()
            .ok_or_else(|| invalid("update-check lock has no parent directory"))?;
        crate::quickstart::private_dir(dir)?;
        let dir_meta = std::fs::symlink_metadata(dir)?;
        if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
            return Err(invalid(
                "update-check lock directory is not a regular directory",
            ));
        }
        if let Ok(metadata) = lock.symlink_metadata()
            && (!metadata.is_file() || metadata.file_type().is_symlink())
        {
            return Err(invalid(format!(
                "{} is not a regular update-check lock file; refusing to follow it",
                lock.display()
            )));
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(&lock).map_err(|error| {
            invalid(format!(
                "cannot open update-check lock {}: {error}",
                lock.display()
            ))
        })?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(invalid(format!(
                "{} is not a regular update-check lock file",
                lock.display()
            )));
        }
        #[cfg(unix)]
        {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|error| {
                    invalid(format!(
                        "cannot make update-check lock {} private: {error}",
                        lock.display()
                    ))
                })?;
        }
        match Lease::try_exclusive(file) {
            Ok(lease) => Ok(Some(lease)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => {
                Err(invalid(format!("cannot lock {}: {error}", lock.display())))
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn try_acquire_check_lease(
        config: &Path,
        wait: Option<Duration>,
    ) -> Result<Option<Lease>> {
        let deadline = wait.map(|d| std::time::Instant::now() + d);
        loop {
            if let Some(lease) = try_acquire_check_lease_once(config)? {
                return Ok(Some(lease));
            }
            let Some(deadline) = deadline else {
                return Ok(None);
            };
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    async fn try_acquire_check_lease_async(
        config: &Path,
        wait: Option<Duration>,
    ) -> Result<Option<Lease>> {
        let deadline = wait.map(|d| tokio::time::Instant::now() + d);
        loop {
            if let Some(lease) = try_acquire_check_lease_once(config)? {
                return Ok(Some(lease));
            }
            let Some(deadline) = deadline else {
                return Ok(None);
            };
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(crate) fn verify_sha256sums_signature(
        verifying_key: &VerifyingKey,
        version: &str,
        sums_bytes: &[u8],
        sig_bytes: &[u8],
    ) -> Result<()> {
        if parse_plain_stable_semver(version).is_none() {
            return Err(invalid("release version is not a plain stable SemVer"));
        }
        if sums_bytes.is_empty() || sums_bytes.len() > SUMS_MAX_BYTES {
            return Err(invalid("release SHA256SUMS size is outside allowed bounds"));
        }
        let sig_text = std::str::from_utf8(sig_bytes)
            .map_err(|_| invalid("release SHA256SUMS.sig is not valid UTF-8"))?;
        let sig_hex = sig_text.strip_suffix('\n').unwrap_or(sig_text);
        let raw_sig = decode_lower_hex::<64>(sig_hex).ok_or_else(|| {
            invalid("release SHA256SUMS.sig is not a 128-char lowercase hex signature")
        })?;
        let signature = Signature::from_bytes(&raw_sig);
        let mut payload =
            Vec::with_capacity(SIGNATURE_DOMAIN.len() + 2 + version.len() + sums_bytes.len());
        payload.extend_from_slice(SIGNATURE_DOMAIN);
        payload.push(b'v');
        payload.extend_from_slice(version.as_bytes());
        payload.push(b'\n');
        payload.extend_from_slice(sums_bytes);
        verifying_key
            .verify_strict(&payload, &signature)
            .map_err(|_| invalid("release SHA256SUMS Ed25519 signature verification failed"))
    }

    pub(crate) fn parse_sha256sums(sums_text: &str, asset: &str) -> Result<String> {
        if sums_text.contains('\r') {
            return Err(invalid("SHA256SUMS contains invalid line endings"));
        }
        let trimmed = sums_text.strip_suffix('\n').unwrap_or(sums_text);
        if trimmed.is_empty() {
            return Err(invalid("SHA256SUMS is empty"));
        }
        let mut matched = None;
        let mut count = 0usize;
        for line in trimmed.split('\n') {
            let Some((digest, file)) = line.split_once("  ") else {
                return Err(invalid("SHA256SUMS has a malformed line"));
            };
            if decode_lower_hex::<32>(digest).is_none() || !is_valid_sums_asset_name(file) {
                return Err(invalid("SHA256SUMS has a malformed line"));
            }
            if file == asset {
                count += 1;
                if count == 1 {
                    matched = Some(digest.to_owned());
                }
            }
        }
        if count != 1 {
            return Err(invalid(format!(
                "SHA256SUMS must list {asset} exactly once"
            )));
        }
        matched.ok_or_else(|| invalid(format!("SHA256SUMS does not list {asset}")))
    }

    fn is_valid_sums_asset_name(name: &str) -> bool {
        let Some(rest) = name.strip_prefix("agentscm-") else {
            return false;
        };
        let core = rest.strip_suffix(".exe").unwrap_or(rest);
        !core.is_empty()
            && core
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    }

    /// Follows at most 5 redirects, HTTPS only (tests may use plain HTTP), without a Referer.
    fn http_client(timeout: Duration, allow_http_loopback: bool) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .https_only(!allow_http_loopback)
            .redirect(reqwest::redirect::Policy::limited(5))
            .referer(false)
            .connect_timeout(Duration::from_secs(5))
            .timeout(timeout)
            .build()
            .map_err(|_| invalid("could not build auto-update HTTP client"))
    }

    fn request_failed(error: reqwest::Error) -> Error {
        invalid(format!("release request failed: {}", error.without_url()))
    }

    /// Follows `/releases/latest` and reads the version from the final `/releases/tag/v…` URL,
    /// which must stay on the base URL's scheme and host.
    pub(crate) async fn fetch_latest_stable_version(
        client: &reqwest::Client,
        base_url: &str,
    ) -> Result<String> {
        let base = reqwest::Url::parse(base_url.trim_end_matches('/'))
            .map_err(|_| invalid("invalid release base URL"))?;
        let latest = format!("{}/releases/latest", base.as_str().trim_end_matches('/'));
        let response = client.get(latest).send().await.map_err(request_failed)?;
        let resolved = response.url();
        if resolved.scheme() != base.scheme() || resolved.host_str() != base.host_str() {
            return Err(invalid(
                "auto-update release redirect changed host unexpectedly",
            ));
        }
        let tag = resolved
            .path()
            .strip_prefix(base.path().trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix("/releases/tag/v"))
            .ok_or_else(|| invalid("latest release URL did not point to /releases/tag/v"))?;
        if parse_plain_stable_semver(tag).is_none() {
            return Err(invalid("latest release tag is not a plain stable SemVer"));
        }
        Ok(tag.to_owned())
    }

    async fn get_ok(
        client: &reqwest::Client,
        url: &str,
        max_bytes: usize,
    ) -> Result<reqwest::Response> {
        let response = client.get(url).send().await.map_err(request_failed)?;
        if !response.status().is_success() {
            return Err(invalid(format!(
                "release request failed with HTTP {}",
                response.status().as_u16()
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
        {
            return Err(invalid("release download exceeded byte cap"));
        }
        Ok(response)
    }

    async fn fetch_bytes_bounded(
        client: &reqwest::Client,
        url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let mut response = get_ok(client, url, max_bytes).await?;
        let mut buf = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(request_failed)? {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                return Err(invalid("release metadata exceeded byte cap"));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    /// Streams the binary into a private temp file in `dir`, removed on drop unless persisted.
    async fn download_to_temp_verified(
        client: &reqwest::Client,
        url: &str,
        dir: &Path,
        expected_sha256: &str,
    ) -> Result<tempfile::NamedTempFile> {
        let mut response = get_ok(client, url, BINARY_MAX_BYTES).await?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        let mut hasher = Sha256::new();
        let mut total = 0usize;
        while let Some(chunk) = response.chunk().await.map_err(request_failed)? {
            total = total
                .checked_add(chunk.len())
                .filter(|&len| len <= BINARY_MAX_BYTES)
                .ok_or_else(|| invalid("release binary exceeded maximum size"))?;
            hasher.update(&chunk);
            file.write_all(&chunk)?;
        }
        file.as_file().sync_all()?;
        if agentscm::store::hex_encode(&hasher.finalize()) != expected_sha256 {
            return Err(invalid("downloaded release binary SHA-256 mismatch"));
        }
        #[cfg(unix)]
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
        Ok(file)
    }

    #[cfg(unix)]
    pub(super) fn ensure_bin_dir(dir: &Path) -> Result<()> {
        if !dir.try_exists()? {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let metadata = std::fs::symlink_metadata(dir)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(invalid("install bin directory is not a regular directory"));
        }
        // SAFETY: geteuid has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(invalid(
                "install bin directory owner differs from current user",
            ));
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[cfg(not(unix))]
    pub(super) fn ensure_bin_dir(dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let metadata = std::fs::symlink_metadata(dir)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(invalid("install bin directory is not a regular directory"));
        }
        Ok(())
    }

    fn check_link_threshold(
        home: &Path,
        latest_semver: &semver::Version,
        include_equal: bool,
    ) -> Result<bool> {
        #[cfg(unix)]
        let exceeds = |version: &str| {
            parse_plain_stable_semver(version).is_none_or(|linked| {
                if include_equal {
                    linked >= *latest_semver
                } else {
                    linked > *latest_semver
                }
            })
        };
        #[cfg(unix)]
        {
            let bin_dir = binary::bin_dir(home);
            let link = bin_dir.join(binary::LINK);
            match std::fs::symlink_metadata(&link) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e.into()),
                Ok(meta) if !meta.file_type().is_symlink() => {
                    return Err(invalid(format!(
                        "{} exists and is not a symlink; refusing to replace",
                        link.display()
                    )));
                }
                Ok(_) => {}
            }
            let Ok(target) = std::fs::read_link(&link) else {
                return Ok(true);
            };
            let stays_in_bin_dir = if target.is_absolute() {
                target.parent() == Some(bin_dir.as_path())
            } else {
                target.components().count() == 1
                    && matches!(
                        target.components().next(),
                        Some(std::path::Component::Normal(_))
                    )
            };
            if !stays_in_bin_dir {
                return Ok(true);
            }
            let Some(version) = crate::client_service::version_from_binary_name(&target) else {
                return Ok(true);
            };
            Ok(exceeds(&version))
        }
        #[cfg(not(unix))]
        {
            install_copy_threshold_in(
                &binary::bin_dir(home),
                binary::LINK,
                latest_semver,
                include_equal,
            )
        }
    }

    #[cfg(any(not(unix), test))]
    pub(crate) fn install_copy_is_ahead_in(
        bin_dir: &Path,
        link_name: &str,
        latest_semver: &semver::Version,
    ) -> Result<bool> {
        install_copy_threshold_in(bin_dir, link_name, latest_semver, false)
    }

    #[cfg(any(not(unix), test))]
    fn install_copy_threshold_in(
        bin_dir: &Path,
        link_name: &str,
        latest_semver: &semver::Version,
        include_equal: bool,
    ) -> Result<bool> {
        let exceeds = |version: &str| {
            parse_plain_stable_semver(version).is_none_or(|linked| {
                if include_equal {
                    linked >= *latest_semver
                } else {
                    linked > *latest_semver
                }
            })
        };
        let link = bin_dir.join(link_name);
        let meta = match std::fs::symlink_metadata(&link) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
            Ok(meta) => meta,
        };
        if meta.is_dir() {
            return Err(invalid(format!(
                "{} exists and is a directory; refusing to replace",
                link.display()
            )));
        }
        if meta.file_type().is_symlink() {
            let Ok(target) = std::fs::read_link(&link) else {
                return Ok(true);
            };
            let stays_in_bin_dir = if target.is_absolute() {
                target.parent() == Some(bin_dir)
            } else {
                target.components().count() == 1
                    && matches!(
                        target.components().next(),
                        Some(std::path::Component::Normal(_))
                    )
            };
            if !stays_in_bin_dir {
                return Ok(true);
            }
            let Some(raw) = crate::client_service::version_from_binary_name(&target) else {
                return Ok(true);
            };
            let version = if link_name.ends_with(".exe") {
                raw.strip_suffix(".exe")
                    .filter(|trimmed| !trimmed.is_empty())
                    .unwrap_or(&raw)
                    .to_owned()
            } else {
                raw
            };
            return Ok(exceeds(&version));
        }
        if !meta.file_type().is_file() {
            return Err(invalid(format!(
                "{} exists and is not a regular file; refusing to replace",
                link.display()
            )));
        }
        let Some(version) = crate::client_service::installed_copy_version_in(bin_dir, link_name)
        else {
            return Ok(true);
        };
        Ok(exceeds(&version))
    }

    pub(crate) fn install_link_is_ahead(
        home: &Path,
        latest_semver: &semver::Version,
    ) -> Result<bool> {
        check_link_threshold(home, latest_semver, false)
    }

    pub(super) fn install_link_is_ahead_or_at(
        home: &Path,
        target_semver: &semver::Version,
    ) -> bool {
        check_link_threshold(home, target_semver, true).unwrap_or(true)
    }

    #[cfg(any(not(unix), test))]
    pub(crate) fn swap_install_copy_in(
        dir: &Path,
        link_name: &str,
        versioned_name: &str,
    ) -> Result<bool> {
        swap_install_copy_with(dir, link_name, versioned_name, |from, to| {
            std::fs::rename(from, to)
        })
    }

    #[cfg(any(not(unix), test))]
    pub(crate) fn swap_install_copy_with(
        dir: &Path,
        link_name: &str,
        versioned_name: &str,
        mut rename_fn: impl FnMut(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<bool> {
        let link = dir.join(link_name);
        let versioned = dir.join(versioned_name);
        if link
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_dir())
        {
            return Err(invalid(format!(
                "{} exists and is a directory; refusing to replace",
                link.display()
            )));
        }
        if binary::same_contents(&link, &versioned) {
            return Ok(true);
        }
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        let mut src = std::fs::File::open(&versioned)?;
        std::io::copy(&mut src, temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        #[cfg(unix)]
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
        let temp_path = temp.into_temp_path();
        let sync_dir_if_unix = || -> Result<()> {
            #[cfg(unix)]
            std::fs::File::open(dir)?.sync_all()?;
            Ok(())
        };
        let warn_locked = || {
            eprintln!(
                "agentscm: could not replace {} (in use?); it keeps the previous version",
                link.display()
            );
        };
        match rename_fn(&temp_path, &link) {
            Ok(()) => {
                let _ = temp_path.keep();
                sync_dir_if_unix()?;
                Ok(true)
            }
            Err(err) if is_locked_exe_error(&err) && link.exists() => {
                let primary_aside = dir.join(previous_aside_name());
                let primary_busy = matches!(
                    std::fs::remove_file(&primary_aside),
                    Err(ref remove_err) if remove_err.kind() != std::io::ErrorKind::NotFound
                ) || primary_aside.symlink_metadata().is_ok();
                let unique_aside = next_unique_aside_path(dir);
                let aside = if primary_busy {
                    match rename_fn(&link, &unique_aside) {
                        Ok(()) => Some(unique_aside),
                        Err(aside_err) if is_locked_exe_error(&aside_err) => None,
                        Err(aside_err) => return Err(aside_err.into()),
                    }
                } else {
                    match rename_fn(&link, &primary_aside) {
                        Ok(()) => Some(primary_aside),
                        Err(aside_err) if is_locked_exe_error(&aside_err) => {
                            match rename_fn(&link, &unique_aside) {
                                Ok(()) => Some(unique_aside),
                                Err(unique_err) if is_locked_exe_error(&unique_err) => None,
                                Err(unique_err) => return Err(unique_err.into()),
                            }
                        }
                        Err(aside_err) => return Err(aside_err.into()),
                    }
                };
                let Some(aside) = aside else {
                    warn_locked();
                    return Ok(false);
                };
                match rename_fn(&temp_path, &link) {
                    Ok(()) => {
                        let _ = temp_path.keep();
                        let _ = std::fs::remove_file(&aside);
                        sync_dir_if_unix()?;
                        Ok(true)
                    }
                    Err(err2) => {
                        let _ = rename_fn(&aside, &link);
                        if is_locked_exe_error(&err2) {
                            warn_locked();
                            Ok(false)
                        } else {
                            Err(err2.into())
                        }
                    }
                }
            }
            Err(err) if is_locked_exe_error(&err) => {
                warn_locked();
                Ok(false)
            }
            Err(err) => Err(err.into()),
        }
    }

    #[cfg(unix)]
    pub(super) fn swap_install_link(dir: &Path, versioned_name: &str) -> Result<bool> {
        let link = dir.join(binary::LINK);
        if link
            .symlink_metadata()
            .is_ok_and(|meta| !meta.file_type().is_symlink())
        {
            return Err(invalid(format!(
                "{} exists and is not a symlink; refusing to replace",
                link.display()
            )));
        }
        if std::fs::read_link(&link).ok().as_deref() == Some(Path::new(versioned_name)) {
            return Ok(true);
        }
        tempfile::Builder::new()
            .make_in(dir, |temp| std::os::unix::fs::symlink(versioned_name, temp))?
            .persist(&link)
            .map_err(|error| error.error)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(true)
    }

    #[cfg(not(unix))]
    pub(super) fn swap_install_link(dir: &Path, versioned_name: &str) -> Result<bool> {
        swap_install_copy_in(dir, binary::LINK, versioned_name)
    }

    fn record_check(state: &mut State, now: i64, result: &str, error: Option<&str>) {
        state.last_checked_at = Some(now);
        state.last_result = Some(result.to_owned());
        state.last_error = error.map(sanitize_error);
    }

    fn add_protected(set: &mut BTreeSet<PathBuf>, path: &Path) {
        set.insert(path.to_path_buf());
        if let Ok(canon) = path.canonicalize() {
            set.insert(canon);
        }
    }

    pub(crate) fn previous_aside_name() -> String {
        format!("agentscm-previous{}.old", std::env::consts::EXE_SUFFIX)
    }

    #[cfg(any(not(unix), test))]
    fn unique_previous_aside_name(attempt: u32) -> String {
        format!(
            "agentscm-previous-{}-{attempt}{}.old",
            std::process::id(),
            std::env::consts::EXE_SUFFIX
        )
    }

    #[cfg(any(not(unix), test))]
    fn next_unique_aside_path(dir: &Path) -> PathBuf {
        for attempt in 0..16u32 {
            let candidate = dir.join(unique_previous_aside_name(attempt));
            if candidate.symlink_metadata().is_err() {
                return candidate;
            }
        }
        dir.join(unique_previous_aside_name(16))
    }

    pub(crate) fn is_previous_aside_name(name: &str) -> bool {
        name.starts_with("agentscm-previous") && name.ends_with(".old")
    }

    fn collect_protected_paths(
        home: &Path,
        config: &Path,
        extra: &BTreeSet<PathBuf>,
    ) -> Result<BTreeSet<PathBuf>> {
        let mut protected = BTreeSet::new();
        for path in extra {
            add_protected(&mut protected, path);
        }
        if let Ok(exe) = std::env::current_exe() {
            add_protected(&mut protected, &exe);
        }
        let bin_dir = binary::bin_dir(home);
        let link = bin_dir.join(binary::LINK);
        add_protected(&mut protected, &link);
        if let Ok(target) = std::fs::read_link(&link) {
            add_protected(&mut protected, &bin_dir.join(target));
        }
        if let Some(installed_ver) = crate::client_service::installed_version_in(home) {
            add_protected(
                &mut protected,
                &bin_dir.join(installed_file_name(&installed_ver)),
            );
        }
        add_protected(&mut protected, &bin_dir.join(previous_aside_name()));
        if let Some(manifest) = read_manifest_if_present(config)?
            && let Some(native_hub) = manifest.native_hub
        {
            add_protected(&mut protected, &native_hub.executable);
        }
        Ok(protected)
    }

    /// Remove only older binaries recorded in `auto-update.json`'s own `managed_versions` ledger,
    /// retaining at least the 2 newest existing managed versions plus every protected executable.
    /// Protected paths are compared in canonical form, and every candidate is a regular file
    /// directly in the canonical bin directory (a plain SemVer name has no separator).
    pub(crate) fn prune_managed_binaries_with(
        home: &Path,
        config: &Path,
        extra_protected: &BTreeSet<PathBuf>,
        pending_exists: bool,
    ) -> Result<Vec<String>> {
        prune_managed_binaries_with_live_scan(
            home,
            config,
            extra_protected,
            pending_exists,
            crate::client_session::live_mcp_proxy_executables,
        )
    }

    pub(crate) fn prune_managed_binaries_with_live_scan(
        home: &Path,
        config: &Path,
        extra_protected: &BTreeSet<PathBuf>,
        pending_exists: bool,
        live_proxies: impl FnOnce(&Path) -> Option<BTreeSet<PathBuf>>,
    ) -> Result<Vec<String>> {
        if pending_exists {
            return Ok(Vec::new());
        }
        let _lease = acquire_lease_in(config)?;
        let Ok(canon_dir) = binary::bin_dir(home).canonicalize() else {
            return Ok(Vec::new());
        };
        let current_canon = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.canonicalize().ok());
        if let Ok(entries) = std::fs::read_dir(&canon_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if is_previous_aside_name(name)
                    && path
                        .symlink_metadata()
                        .is_ok_and(|meta| meta.file_type().is_file())
                    && !extra_protected.contains(&path)
                    && current_canon.as_ref() != path.canonicalize().ok().as_ref()
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        let mut state = load_state(config)?;
        if state.managed_versions.is_empty() {
            return Ok(Vec::new());
        }
        let mut protected = collect_protected_paths(home, config, extra_protected)?;
        let Some(live_paths) = live_proxies(home) else {
            return Err(invalid("process table is unavailable; skipping prune"));
        };
        for path in &live_paths {
            add_protected(&mut protected, path);
        }

        let mut existing: Vec<(semver::Version, String, PathBuf)> = Vec::new();
        for version in &state.managed_versions {
            let Some(parsed) = parse_plain_stable_semver(version) else {
                continue;
            };
            let candidate = canon_dir.join(installed_file_name(version));
            if candidate
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_file())
            {
                existing.push((parsed, version.clone(), candidate));
            }
        }
        existing.sort_by(|a, b| b.0.cmp(&a.0));
        existing.dedup_by(|a, b| a.1 == b.1);

        let mut kept_versions = Vec::new();
        let mut removed_versions = Vec::new();
        for (idx, (_, version, candidate)) in existing.into_iter().enumerate() {
            if idx < RETAIN_MANAGED_COUNT || protected.contains(&candidate) {
                kept_versions.push(version);
                continue;
            }
            if let Some(expected_sha) = state.managed_sha256.get(&version)
                && crate::client_service::executable_hash(&candidate)
                    .ok()
                    .as_deref()
                    != Some(expected_sha.as_str())
            {
                continue;
            }
            match std::fs::remove_file(&candidate) {
                Ok(()) => removed_versions.push(version),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if is_locked_exe_error(&error) => kept_versions.push(version),
                Err(error) => return Err(error.into()),
            }
        }
        // Store oldest-to-newest order deterministically.
        kept_versions.reverse();
        let old_sha = state.managed_sha256.clone();
        state
            .managed_sha256
            .retain(|v, _| kept_versions.contains(v));
        if state.managed_versions != kept_versions || state.managed_sha256 != old_sha {
            state.managed_versions = kept_versions;
            save_state(config, &state)?;
        }
        Ok(removed_versions)
    }

    #[cfg(test)]
    pub(crate) async fn check_and_install_with(
        home: &Path,
        config: &Path,
        source: &Source<'_>,
        now: i64,
        extra_protected: &BTreeSet<PathBuf>,
        pending_exists: bool,
    ) -> Result<CheckOutcome> {
        check_and_install_with_options(
            home,
            config,
            source,
            now,
            extra_protected,
            pending_exists,
            CheckOptions {
                force: false,
                interval_secs: RESIDENT_CHECK_INTERVAL_SECS,
                current_exe: None,
                env_disabled: false,
            },
        )
        .await
    }

    pub(crate) async fn check_and_install_with_options(
        home: &Path,
        config: &Path,
        source: &Source<'_>,
        now: i64,
        extra_protected: &BTreeSet<PathBuf>,
        pending_exists: bool,
        opts: CheckOptions<'_>,
    ) -> Result<CheckOutcome> {
        let Some(current_semver) = parse_plain_stable_semver(source.current_version) else {
            return Ok(CheckOutcome::SkippedDevBuild);
        };
        if let Some(exe) = opts.current_exe
            && !is_managed_install_exe(home, exe)
        {
            return Ok(CheckOutcome::SkippedUnmanagedInstall);
        }
        let Some(target) = source.target else {
            return Ok(CheckOutcome::UnsupportedPlatform);
        };
        if !opts.force {
            if opts.env_disabled {
                return Ok(CheckOutcome::Disabled);
            }
            let initial = load_state(config)?;
            if !initial.enabled {
                return Ok(CheckOutcome::Disabled);
            }
            if initial
                .last_checked_at
                .is_some_and(|last| last <= now && now.saturating_sub(last) < opts.interval_secs)
            {
                return Ok(CheckOutcome::IntervalNotElapsed);
            }
        }
        let lease_wait = opts.force.then_some(FORCE_CHECK_LEASE_WAIT);
        let Some(_check_lease) = try_acquire_check_lease_async(config, lease_wait).await? else {
            return if opts.force {
                Err(invalid(
                    "another agentscm update check is already running; wait for it to finish, then retry",
                ))
            } else {
                Ok(CheckOutcome::CheckInProgress)
            };
        };
        if !opts.force {
            let state = load_state(config)?;
            if !state.enabled {
                return Ok(CheckOutcome::Disabled);
            }
            if state
                .last_checked_at
                .is_some_and(|last| last <= now && now.saturating_sub(last) < opts.interval_secs)
            {
                return Ok(CheckOutcome::IntervalNotElapsed);
            }
        }

        enum InstallStep {
            LinkAhead,
            Installed { swapped: bool },
        }

        let outcome: Result<CheckOutcome> = async {
            let meta_client = http_client(REQUEST_TIMEOUT, source.allow_http_loopback)?;
            let latest_version = fetch_latest_stable_version(&meta_client, source.base_url).await?;
            let latest_semver = parse_plain_stable_semver(&latest_version)
                .ok_or_else(|| invalid("latest version is not plain stable SemVer"))?;
            // The install link can lead the caller (install without handoff, rolled-back
            // handoff, a hand-linked dev build). Never move it backwards or off a non-stable build.
            let link_ahead = install_link_is_ahead(home, &latest_semver)?;
            if latest_semver <= current_semver || link_ahead {
                let result = if link_ahead {
                    "link_ahead"
                } else {
                    "up_to_date"
                };
                update_state(config, |state| {
                    record_check(state, now, result, None);
                    state.latest_seen_version = Some(latest_version.clone());
                    Ok(())
                })?;
                return Ok(CheckOutcome::UpToDate {
                    version: latest_version,
                });
            }

            let tag_base = format!(
                "{}/releases/download/v{latest_version}",
                source.base_url.trim_end_matches('/')
            );
            let sums_bytes = fetch_bytes_bounded(
                &meta_client,
                &format!("{tag_base}/SHA256SUMS"),
                SUMS_MAX_BYTES,
            )
            .await?;
            let sig_bytes = fetch_bytes_bounded(
                &meta_client,
                &format!("{tag_base}/SHA256SUMS.sig"),
                SIG_MAX_BYTES,
            )
            .await?;
            verify_sha256sums_signature(
                &source.verifying_key,
                &latest_version,
                &sums_bytes,
                &sig_bytes,
            )?;
            let sums_text = std::str::from_utf8(&sums_bytes)
                .map_err(|_| invalid("SHA256SUMS is not valid UTF-8"))?;
            let asset = asset_name(target);
            let expected_sha256 = parse_sha256sums(sums_text, &asset)?;

            let bin_dir = binary::bin_dir(home);
            ensure_bin_dir(&bin_dir)?;
            let name = installed_file_name(&latest_version);
            let versioned = bin_dir.join(&name);
            // A binary already at the versioned path (e.g. from install.sh) is reused only when it
            // matches the signed digest, and is never claimed in managed_versions.
            let staged = if versioned.symlink_metadata().is_ok() {
                if crate::client_service::executable_hash(&versioned)? != expected_sha256 {
                    return Err(invalid(format!(
                        "{} already exists with a different checksum; refusing to overwrite",
                        versioned.display()
                    )));
                }
                None
            } else {
                let client = http_client(DOWNLOAD_TIMEOUT, source.allow_http_loopback)?;
                let url = format!("{tag_base}/{asset}");
                Some(download_to_temp_verified(&client, &url, &bin_dir, &expected_sha256).await?)
            };
            let step = update_state(config, |state| {
                if !opts.force && !state.enabled {
                    return Err(invalid("auto-update disabled while installing"));
                }
                if install_link_is_ahead(home, &latest_semver)? {
                    record_check(state, now, "link_ahead", None);
                    state.latest_seen_version = Some(latest_version.clone());
                    return Ok(InstallStep::LinkAhead);
                }
                if let Some(staged) = staged {
                    if versioned.symlink_metadata().is_ok() {
                        if crate::client_service::executable_hash(&versioned)? != expected_sha256 {
                            return Err(invalid(format!(
                                "{} already exists with a different checksum; refusing to overwrite",
                                versioned.display()
                            )));
                        }
                    } else {
                        staged
                            .persist_noclobber(&versioned)
                            .map_err(|error| error.error)?;
                        if !state.managed_versions.contains(&latest_version) {
                            state.managed_versions.push(latest_version.clone());
                        }
                        state
                            .managed_sha256
                            .insert(latest_version.clone(), expected_sha256.clone());
                    }
                } else if crate::client_service::executable_hash(&versioned)? != expected_sha256 {
                    return Err(invalid(format!(
                        "{} already exists with a different checksum; refusing to overwrite",
                        versioned.display()
                    )));
                }
                let swapped = swap_install_link(&bin_dir, &name)?;
                record_check(
                    state,
                    now,
                    if swapped { "updated" } else { "updated_locked" },
                    None,
                );
                state.latest_seen_version = Some(latest_version.clone());
                Ok(InstallStep::Installed { swapped })
            })?;
            let InstallStep::Installed { swapped } = step else {
                return Ok(CheckOutcome::UpToDate {
                    version: latest_version,
                });
            };
            let _ = prune_managed_binaries_with(home, config, extra_protected, pending_exists);
            let executable = versioned.canonicalize()?;
            if swapped {
                Ok(CheckOutcome::Updated {
                    version: latest_version,
                    executable,
                    sha256: expected_sha256,
                })
            } else {
                Ok(CheckOutcome::UpdatedLocked {
                    version: latest_version,
                    executable,
                    sha256: expected_sha256,
                })
            }
        }
        .await;
        if let Err(error) = &outcome {
            let _ = update_state(config, |state| {
                record_check(state, now, "error", Some(&error.to_string()));
                Ok(())
            });
        }
        outcome
    }

    pub(crate) fn production_source() -> Result<Source<'static>> {
        Ok(Source {
            base_url: RELEASE_BASE_URL,
            verifying_key: compiled_verifying_key()?,
            current_version: env!("AGENTSCM_INSTALL_VERSION"),
            target: release_target(),
            allow_http_loopback: false,
        })
    }

    pub(crate) fn record_result_in(config: &Path, result: &str, error: Option<&str>) {
        let _ = update_state(config, |state| {
            state.last_result = Some(result.to_owned());
            state.last_error = error.map(sanitize_error);
            Ok(())
        });
    }
}

pub(crate) fn try_prune_when_settled() -> bool {
    let Some(home) = home_dir() else {
        return true;
    };
    let Ok((protected, pending_exists)) = crate::client_service::resident_protection() else {
        return false;
    };
    if pending_exists {
        return false;
    }
    let Ok(config) = crate::hub_cli::config_dir() else {
        return true;
    };
    match engine::prune_managed_binaries_with(&home, &config, &protected, false) {
        Ok(_) => true,
        Err(err)
            if err
                .to_string()
                .contains("another agentscm quickstart or uninstall is running") =>
        {
            false
        }
        Err(_) => true,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) async fn maybe_check_and_update() {
    if env_disabled() {
        return;
    }
    let Ok(source) = engine::production_source() else {
        return;
    };
    if parse_plain_stable_semver(source.current_version).is_none() {
        return;
    }
    let Some(home) = home_dir() else {
        return;
    };
    let Ok(config) = crate::hub_cli::config_dir() else {
        return;
    };
    let Ok((protected, pending_exists)) = crate::client_service::resident_protection() else {
        return;
    };
    let current_exe = std::env::current_exe().ok();
    let opts = engine::CheckOptions {
        force: false,
        interval_secs: RESIDENT_CHECK_INTERVAL_SECS,
        current_exe: current_exe.as_deref(),
        env_disabled: false,
    };
    if let Ok(engine::CheckOutcome::Updated {
        executable, sha256, ..
    }) = engine::check_and_install_with_options(
        &home,
        &config,
        &source,
        agentscm::hub::store::unix_now(),
        &protected,
        pending_exists,
        opts,
    )
    .await
    {
        match crate::client_service::schedule_self_handoff(&executable, &sha256) {
            Ok(true) | Ok(false) => {}
            Err(err) => engine::record_result_in(&config, "handoff_failed", Some(&err.to_string())),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) async fn maybe_check_and_update() {}

fn update_summary(
    status: &str,
    previous_version: &str,
    version: &str,
    link_swapped: bool,
    integrations_refreshed: bool,
    resident_handoff_scheduled: bool,
) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "status": status,
        "previous_version": previous_version,
        "version": version,
        "link_swapped": link_swapped,
        "integrations_refreshed": integrations_refreshed,
        "resident_handoff_scheduled": resident_handoff_scheduled,
    })
}

pub(crate) async fn run_update(force: bool) -> Result<serde_json::Value> {
    let current = env!("AGENTSCM_INSTALL_VERSION");
    if parse_plain_stable_semver(current).is_none() {
        if force {
            return Err(invalid(
                "this build is not a stable release build (development and commit builds do not self-update)",
            ));
        }
        return Ok(update_summary(
            "skipped_dev_build",
            current,
            current,
            false,
            false,
            false,
        ));
    }
    let Some(home) = home_dir() else {
        if force {
            return Err(invalid(
                "this agentscm executable is not installed under ~/.agentscm/bin; update it via the package manager or installer you used",
            ));
        }
        return Ok(update_summary(
            "skipped_unmanaged_install",
            current,
            current,
            false,
            false,
            false,
        ));
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(_) if force => {
            return Err(invalid(
                "this agentscm executable is not installed under ~/.agentscm/bin; update it via the package manager or installer you used",
            ));
        }
        Err(_) => {
            return Ok(update_summary(
                "skipped_unmanaged_install",
                current,
                current,
                false,
                false,
                false,
            ));
        }
    };
    if !is_managed_install_exe(&home, &exe) {
        if force {
            return Err(invalid(
                "this agentscm executable is not installed under ~/.agentscm/bin; update it via the package manager or installer you used",
            ));
        }
        return Ok(update_summary(
            "skipped_unmanaged_install",
            current,
            current,
            false,
            false,
            false,
        ));
    }
    if engine::release_target().is_none() {
        if force {
            return Err(invalid("auto-update is not supported on this platform"));
        }
        return Ok(update_summary(
            "unsupported_platform",
            current,
            current,
            false,
            false,
            false,
        ));
    }
    let config = crate::hub_cli::config_dir()?;
    let (protected, pending_exists) = crate::client_service::resident_protection()?;
    let source = engine::production_source()?;
    let opts = engine::CheckOptions {
        force,
        interval_secs: CLI_CHECK_INTERVAL_SECS,
        current_exe: Some(&exe),
        env_disabled: if force { false } else { env_disabled() },
    };
    let outcome = engine::check_and_install_with_options(
        &home,
        &config,
        &source,
        agentscm::hub::store::unix_now(),
        &protected,
        pending_exists,
        opts,
    )
    .await?;

    match outcome {
        engine::CheckOutcome::Updated {
            version,
            executable,
            sha256,
        } => {
            let refreshed = {
                let before_refreshed = load_state(&config).ok().and_then(|s| s.refreshed_version);
                let exe_for_refresh = executable.clone();
                let config_for_refresh = config.clone();
                let ver_for_refresh = version.clone();
                tokio::task::spawn_blocking(move || {
                    let mut cmd = std::process::Command::new(&exe_for_refresh);
                    cmd.args(["--no-telemetry", "update", "--refresh-only"])
                        .env_remove("AGENTSCM_VERIFIED_INSTALL");
                    let ok = crate::quickstart::process::run(
                        &mut cmd,
                        std::time::Duration::from_secs(60),
                    )
                    .is_ok_and(|out| out.success && !out.timed_out);
                    ok && before_refreshed.as_deref() != Some(ver_for_refresh.as_str())
                        && load_state(&config_for_refresh)
                            .ok()
                            .and_then(|s| s.refreshed_version)
                            .as_deref()
                            == Some(ver_for_refresh.as_str())
                })
                .await
                .unwrap_or(false)
            };

            let handoff = match crate::client_service::schedule_self_handoff(&executable, &sha256) {
                Ok(scheduled) => scheduled,
                Err(err) => {
                    engine::record_result_in(&config, "handoff_failed", Some(&err.to_string()));
                    return Err(err);
                }
            };
            Ok(update_summary(
                "updated", current, &version, true, refreshed, handoff,
            ))
        }
        engine::CheckOutcome::UpdatedLocked { version, .. } => Ok(update_summary(
            "updated_locked",
            current,
            &version,
            false,
            false,
            false,
        )),
        engine::CheckOutcome::UpToDate { version } => {
            let refreshed = matches!(
                tokio::task::spawn_blocking(refresh_integrations).await,
                Ok(Ok(true))
            );

            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let handoff = if crate::client_service::is_resident_running()
                && let Ok(svc_status) = crate::client_service::status()
                && svc_status.running
                && let (Some(installed_ver), Some(running_ver)) = (
                    crate::client_service::installed_version_in(&home),
                    svc_status.running_version,
                )
                && installed_ver != running_ver
                && parse_plain_stable_semver(&installed_ver).is_some_and(|inst_sv| {
                    semver::Version::parse(&running_ver)
                        .ok()
                        .is_none_or(|run_sv| inst_sv >= run_sv)
                }) {
                let candidate = crate::quickstart::binary::bin_dir(&home)
                    .join(engine::installed_file_name(&installed_ver));
                if candidate
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.file_type().is_file())
                    && let Ok(actual_sha) = crate::client_service::executable_hash(&candidate)
                {
                    let state = load_state(&config).unwrap_or_default();
                    let hash_matches = state
                        .managed_sha256
                        .get(&installed_ver)
                        .is_none_or(|expected| expected == &actual_sha);
                    if hash_matches {
                        match crate::client_service::schedule_self_handoff(&candidate, &actual_sha)
                        {
                            Ok(scheduled) => scheduled,
                            Err(err) => {
                                engine::record_result_in(
                                    &config,
                                    "handoff_failed",
                                    Some(&err.to_string()),
                                );
                                return Err(err);
                            }
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let handoff = false;

            Ok(update_summary(
                "up_to_date",
                current,
                &version,
                false,
                refreshed,
                handoff,
            ))
        }
        other => {
            let status = match other {
                engine::CheckOutcome::SkippedDevBuild => "skipped_dev_build",
                engine::CheckOutcome::SkippedUnmanagedInstall => "skipped_unmanaged_install",
                engine::CheckOutcome::Disabled => "disabled",
                engine::CheckOutcome::IntervalNotElapsed => "interval_not_elapsed",
                engine::CheckOutcome::CheckInProgress => "check_in_progress",
                engine::CheckOutcome::UnsupportedPlatform => "unsupported_platform",
                engine::CheckOutcome::Updated { .. }
                | engine::CheckOutcome::UpdatedLocked { .. }
                | engine::CheckOutcome::UpToDate { .. } => unreachable!(),
            };
            Ok(update_summary(
                status, current, current, false, false, false,
            ))
        }
    }
}

pub(crate) async fn run_cli(args: UpdateArgs) -> Result<()> {
    if args.refresh_only {
        let _ = tokio::task::spawn_blocking(refresh_integrations).await;
        return Ok(());
    }
    if args.complete_swap {
        let resident_active = cfg!(any(target_os = "macos", target_os = "linux"))
            && crate::client_service::is_resident_running();
        if !env_disabled() && !resident_active {
            if let (Some(home), Ok(config)) = (home_dir(), crate::hub_cli::config_dir())
                && matches!(complete_pending_locked_swap_in(&home, &config), Ok(true))
            {
                let _ = try_prune_when_settled();
                let _ = tokio::task::spawn_blocking(refresh_integrations).await;
            }
            let _ = run_update(false).await;
        }
        return Ok(());
    }
    if args.background {
        let _ = tokio::task::spawn_blocking(refresh_integrations).await;
        let resident_active = cfg!(any(target_os = "macos", target_os = "linux"))
            && crate::client_service::is_resident_running();
        if !env_disabled() && !resident_active {
            if let (Some(home), Ok(config)) = (home_dir(), crate::hub_cli::config_dir())
                && matches!(complete_pending_locked_swap_in(&home, &config), Ok(true))
            {
                let _ = try_prune_when_settled();
            }
            let _ = run_update(false).await;
        }
        return Ok(());
    }
    let out = run_update(true).await?;
    println!("{out}");
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "client_update_test.rs"]
mod tests;

#[cfg(test)]
#[path = "client_update_cross_os_test.rs"]
mod cross_os_tests;
