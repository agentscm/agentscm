//! Platform-agnostic Menu Bar CLI bridge, view-model, and IPC client.
//! Talks only to local `client_control` IPC; never reads or holds Hub tokens.
#![allow(dead_code)]

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
use std::time::Duration;

use agentscm::{Error, Result};
use clap::Args;

use crate::client_control::{
    self, ControlAddress, HarnessHealth, Request, Response, SentinelState, TrafficLight,
};

const DEFAULT_HUB_URL: &str = "https://app.agentscm.ai";
const MAX_UNMONITORED_DISPLAY: usize = 8;
const MAX_OPEN_URL_LEN: usize = 4096;

#[derive(Debug, Default, Args)]
pub struct TrayArgs {
    /// Run in the foreground (kept for compatibility with login items and app launchers).
    #[arg(long)]
    pub foreground: bool,
    /// Legacy launcher flag, accepted for compatibility.
    #[arg(long, hide = true)]
    pub panel: bool,
    /// If a Sentinel is already running, pop open its menu and exit; otherwise launch and pop open.
    #[arg(long)]
    pub reopen: bool,
    /// Print sanitized SentinelState JSON to stdout and exit (used by native Control Center UI).
    #[arg(long, hide = true)]
    pub status_json: bool,
    /// Probe remote Hub reachability when used with --status-json.
    #[arg(long, hide = true)]
    pub check_hub: bool,
    /// Set or clear Sentinel snooze minutes (0 clears) and exit.
    #[arg(long, hide = true)]
    pub snooze: Option<u32>,
    /// Enable or disable background auto-update and exit.
    #[arg(long, hide = true)]
    pub set_auto_update: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayBadge {
    Protected,
    ActionNeeded,
    UnmonitoredActivity,
    Snoozed,
    Starting,
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MenuAction {
    StartService,
    Refresh,
    FixSetupHarnesses,
    CopyText(String),
    Snooze { minutes: u32 },
    SetAutoUpdate { enabled: bool },
    OpenHub { url: String },
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MenuEntry {
    Header {
        title: String,
        subtitle: Option<String>,
    },
    Label(String),
    Action {
        title: String,
        action: MenuAction,
        checked: bool,
    },
    Separator,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuModel {
    pub(crate) badge: TrayBadge,
    pub(crate) tooltip: String,
    pub(crate) entries: Vec<MenuEntry>,
}

#[derive(Clone, Debug)]
pub(crate) enum TraySnapshot {
    Starting,
    Offline(String),
    Connected(Box<SentinelState>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReopenOutcome {
    SignaledRunning {
        tray_notified: bool,
        pending_count: u64,
    },
    LaunchAndPopup,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UriRoute {
    PopupMenu,
    ForwardCli(String),
    Ignored,
}

/// Exclusive per-config-dir lock proving a Sentinel menu bar instance is active.
pub(crate) struct TrayLock {
    _file: File,
}

pub(crate) fn tray_lock_path(config_dir: &Path) -> PathBuf {
    config_dir.join("agentscm/client-service/tray.lock")
}

pub(crate) fn tray_socket_path(config_dir: &Path) -> PathBuf {
    config_dir.join("agentscm/client-service/tray.sock")
}

/// Resolves the `ControlAddress` for `config_dir`, preferring `resident_exe` (from the active
/// resident's running/receipt record) over `fallback_exe` (`current_exe()`).
pub(crate) fn resolve_control_address_with(
    config_dir: &Path,
    resident_exe: Option<&Path>,
    fallback_exe: &Path,
) -> ControlAddress {
    let exe = resident_exe.unwrap_or(fallback_exe);
    ControlAddress::for_config_and_exe(config_dir, exe)
}

pub(crate) fn resolve_control_address(config_dir: &Path) -> Result<ControlAddress> {
    let fallback = std::env::current_exe()?;
    let resident = crate::client_service::active_resident_executable();
    Ok(resolve_control_address_with(
        config_dir,
        resident.as_deref(),
        &fallback,
    ))
}

fn ensure_private_parent(path: &Path) -> Result<()> {
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(Error::Invalid("sentinel tray directory is invalid".into()));
        }
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(Error::Invalid(
                "sentinel tray directory owner mismatch".into(),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

pub(crate) fn try_acquire_tray_lock(path: &Path) -> Result<Option<TrayLock>> {
    ensure_private_parent(path)?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = opts.open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(TrayLock { _file: file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(Error::Io(err)),
    }
}

/// Authenticated user-scoped Unix socket owned by the running Menu Bar Sentinel process to receive
/// `--reopen` popup notifications without signals or PID reuse races.
#[cfg(unix)]
pub(crate) struct TrayPopupListener {
    _lock: TrayLock,
    socket_path: PathBuf,
    stop: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl TrayPopupListener {
    pub(crate) fn bind(
        lock_path: &Path,
        socket_path: &Path,
        runtime: &tokio::runtime::Handle,
        on_popup: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Option<Self>> {
        let Some(lock) = try_acquire_tray_lock(lock_path)? else {
            return Ok(None);
        };
        ensure_private_parent(socket_path)?;
        if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
            if meta.file_type().is_symlink() {
                return Err(Error::Invalid(
                    "sentinel tray socket path is a symlink".into(),
                ));
            }
            let _ = std::fs::remove_file(socket_path);
        }
        let std_listener = std::os::unix::net::UnixListener::bind(socket_path)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
        }
        std_listener.set_nonblocking(true)?;
        let _guard = runtime.enter();
        let listener = tokio::net::UnixListener::from_std(std_listener)?;
        let stop = Arc::new(tokio::sync::Notify::new());
        let stopped = stop.clone();
        let task = runtime.spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // SAFETY: geteuid has no preconditions.
            let expected_uid = unsafe { libc::geteuid() };
            loop {
                let accepted = tokio::select! {
                    () = stopped.notified() => return,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    continue;
                };
                let cb = on_popup.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(2), async {
                        let cred = stream.peer_cred()?;
                        if cred.uid() != expected_uid {
                            return Ok::<(), std::io::Error>(());
                        }
                        let mut buf = [0_u8; 64];
                        let n = stream.read(&mut buf).await?;
                        if std::str::from_utf8(&buf[..n]).is_ok_and(|s| s.trim() == "popup") {
                            cb();
                            let _ = stream.write_all(b"ok\n").await;
                            let _ = stream.flush().await;
                        }
                        Ok(())
                    })
                    .await;
                });
            }
        });
        Ok(Some(Self {
            _lock: lock,
            socket_path: socket_path.to_path_buf(),
            stop,
            task,
        }))
    }
}

#[cfg(unix)]
impl Drop for TrayPopupListener {
    fn drop(&mut self) {
        self.stop.notify_one();
        self.task.abort();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(unix)]
async fn send_tray_popup(socket_path: &Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Ok(meta) = std::fs::symlink_metadata(socket_path) else {
        return false;
    };
    // SAFETY: geteuid has no preconditions.
    let expected_uid = unsafe { libc::geteuid() };
    if !meta.file_type().is_socket() || meta.uid() != expected_uid || meta.mode() & 0o077 != 0 {
        return false;
    }
    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(socket_path).await?;
        let cred = stream.peer_cred()?;
        if cred.uid() != expected_uid {
            return Ok::<bool, std::io::Error>(false);
        }
        stream.write_all(b"popup\n").await?;
        stream.flush().await?;
        let mut reply = [0_u8; 16];
        let n = stream.read(&mut reply).await?;
        Ok(std::str::from_utf8(&reply[..n]).is_ok_and(|s| s.trim() == "ok"))
    };
    tokio::time::timeout(Duration::from_secs(2), exchange)
        .await
        .ok()
        .and_then(|res| res.ok())
        .unwrap_or(false)
}

#[cfg(not(unix))]
async fn send_tray_popup(_socket_path: &Path) -> bool {
    false
}

/// Handles `--reopen`: if another Sentinel holds `lock_path`, notifies it over its authenticated
/// tray socket AND sends `Request::PopupMenu` over `client_control` IPC; otherwise tells the caller
/// to launch and pop on startup.
pub(crate) async fn handle_reopen(
    address: &ControlAddress,
    lock_path: &Path,
    socket_path: &Path,
) -> Result<ReopenOutcome> {
    if let Some(_lock) = try_acquire_tray_lock(lock_path)? {
        // Drop the probe lock immediately so the newly launched tray can acquire it and unlink
        // any stale socket file.
        return Ok(ReopenOutcome::LaunchAndPopup);
    }
    let tray_notified = send_tray_popup(socket_path).await;
    let pending_count = match client_control::request(address, &Request::PopupMenu).await {
        Ok(Response::PopupMenu { pending_count, .. }) => pending_count,
        Ok(_) | Err(_) => 0,
    };
    Ok(ReopenOutcome::SignaledRunning {
        tray_notified,
        pending_count,
    })
}

/// Validates and classifies an incoming `agentscm://` URL from macOS `application:openURLs:`.
/// Only `reopen`/`popup`/`menu` (handled locally) and `connect` (forwarded to `client connect-uri`)
/// are accepted; whitespace and control characters are rejected.
pub(crate) fn route_open_url(raw: &str) -> UriRoute {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_OPEN_URL_LEN
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return UriRoute::Ignored;
    }
    let Some(rest) = trimmed.strip_prefix("agentscm://").or_else(|| {
        let prefix = trimmed.get(..11)?;
        prefix
            .eq_ignore_ascii_case("agentscm://")
            .then(|| &trimmed[11..])
    }) else {
        return UriRoute::Ignored;
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match host.as_str() {
        "reopen" | "popup" | "menu" => UriRoute::PopupMenu,
        "connect" => UriRoute::ForwardCli(trimmed.to_owned()),
        _ => UriRoute::Ignored,
    }
}

/// Validates a Hub URL with `forge_http::check_base_url` (`https://` or loopback IP `http://`,
/// no credentials, query, fragment, whitespace, or control chars).
pub(crate) fn validate_hub_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    agentscm::hub::forge_http::check_base_url(trimmed).ok()
}

/// Picks the first validated Hub URL from connected repositories, falling back to
/// `https://app.agentscm.ai`.
pub(crate) fn primary_hub_url(state: Option<&SentinelState>) -> String {
    if let Some(st) = state {
        for conn in &st.snapshot.connections {
            if let Some(valid) = validate_hub_url(&conn.hub) {
                return valid;
            }
        }
    }
    DEFAULT_HUB_URL.to_owned()
}

fn auto_update_enabled(state: &SentinelState) -> bool {
    state
        .service
        .as_ref()
        .and_then(|s| s.auto_update.as_ref())
        .is_none_or(|au| au.enabled)
}

fn needs_codex_hooks_copy(state: &SentinelState) -> bool {
    let mentions_hooks = |agent: &str, summary: &str, action: &str| {
        agent.eq_ignore_ascii_case("codex")
            || summary.contains("/hooks")
            || action.contains("/hooks")
    };
    state
        .manual_attention
        .iter()
        .any(|m| mentions_hooks(&m.agent, &m.summary, &m.action))
        || state.harnesses.iter().any(|h| {
            h.manual_attention
                .iter()
                .any(|m| mentions_hooks(&m.agent, &m.summary, &m.action))
        })
}

fn format_harness_line(h: &HarnessHealth) -> String {
    if let Some(attn) = h.manual_attention.first() {
        let detail = if h.agent.eq_ignore_ascii_case("codex")
            && (attn.summary.contains("/hooks") || attn.action.contains("/hooks"))
        {
            "Run /hooks once".to_owned()
        } else if !attn.summary.trim().is_empty() {
            attn.summary.trim().to_owned()
        } else {
            "Action needed".to_owned()
        };
        format!("{}: {detail} ⚠", h.label)
    } else if !h.wired || !h.helper_issues.is_empty() {
        format!("{}: Action needed ⚠", h.label)
    } else {
        format!("{}: Ready ✓", h.label)
    }
}

fn connection_summary(count: usize) -> String {
    match count {
        0 => "No repos connected".into(),
        1 => "1 repo connected".into(),
        n => format!("{n} repos connected"),
    }
}

fn snooze_remaining_label(state: &SentinelState, now_unix: i64) -> Option<String> {
    if !state.snoozed {
        return None;
    }
    let mins = state
        .snoozed_until
        .map(|until| ((until - now_unix).max(0) + 59) / 60)
        .filter(|&m| m > 0);
    Some(match mins {
        Some(m) => format!("Snoozed ({m}m left)"),
        None => "Snoozed".into(),
    })
}

/// Builds the platform-agnostic `MenuModel` from the latest `TraySnapshot`.
pub(crate) fn build_menu_model(snapshot: &TraySnapshot, now_unix: i64) -> MenuModel {
    match snapshot {
        TraySnapshot::Starting => MenuModel {
            badge: TrayBadge::Starting,
            tooltip: "AgentSCM Sentinel — Starting service…".into(),
            entries: vec![
                MenuEntry::Header {
                    title: "Starting AgentSCM service…".into(),
                    subtitle: Some("Connecting to local Sentinel IPC".into()),
                },
                MenuEntry::Separator,
                MenuEntry::Action {
                    title: "Refresh Status".into(),
                    action: MenuAction::Refresh,
                    checked: false,
                },
                MenuEntry::Action {
                    title: "Open Hub in Browser".into(),
                    action: MenuAction::OpenHub {
                        url: DEFAULT_HUB_URL.into(),
                    },
                    checked: false,
                },
                MenuEntry::Separator,
                MenuEntry::Action {
                    title: "Quit Sentinel".into(),
                    action: MenuAction::Quit,
                    checked: false,
                },
            ],
        },
        TraySnapshot::Offline(reason) => MenuModel {
            badge: TrayBadge::Offline,
            tooltip: "AgentSCM Sentinel — Service offline".into(),
            entries: vec![
                MenuEntry::Header {
                    title: "Service Offline".into(),
                    subtitle: Some(if reason.trim().is_empty() {
                        "Local resident service is not running".into()
                    } else {
                        reason.trim().to_owned()
                    }),
                },
                MenuEntry::Separator,
                MenuEntry::Action {
                    title: "Start Service / Connect".into(),
                    action: MenuAction::StartService,
                    checked: false,
                },
                MenuEntry::Action {
                    title: "Fix / Setup Harnesses".into(),
                    action: MenuAction::FixSetupHarnesses,
                    checked: false,
                },
                MenuEntry::Action {
                    title: "Open Hub in Browser".into(),
                    action: MenuAction::OpenHub {
                        url: DEFAULT_HUB_URL.into(),
                    },
                    checked: false,
                },
                MenuEntry::Separator,
                MenuEntry::Action {
                    title: "Quit Sentinel".into(),
                    action: MenuAction::Quit,
                    checked: false,
                },
            ],
        },
        TraySnapshot::Connected(state) => build_connected_menu(state, now_unix),
    }
}

fn build_connected_menu(state: &SentinelState, now_unix: i64) -> MenuModel {
    let (status_title, raw_badge) = match state.traffic_light {
        TrafficLight::Protected => ("Protected", TrayBadge::Protected),
        TrafficLight::ActionNeeded => ("Action Needed", TrayBadge::ActionNeeded),
        TrafficLight::UnmonitoredActivity => {
            ("Unmonitored Activity", TrayBadge::UnmonitoredActivity)
        }
    };
    let badge = if state.snoozed {
        TrayBadge::Snoozed
    } else {
        raw_badge
    };

    let mut subtitle_parts = vec![connection_summary(state.connection_count)];
    if let Some(snooze_text) = snooze_remaining_label(state, now_unix) {
        subtitle_parts.push(snooze_text);
    }
    let subtitle = subtitle_parts.join(" · ");
    let tooltip = format!("AgentSCM Sentinel — {status_title} ({subtitle})");

    let mut entries = Vec::new();
    entries.push(MenuEntry::Header {
        title: status_title.into(),
        subtitle: Some(subtitle),
    });

    // Live per-harness setup checklist.
    entries.push(MenuEntry::Separator);
    if state.harnesses.is_empty() {
        entries.push(MenuEntry::Label("No coding harnesses detected".into()));
    } else {
        for harness in &state.harnesses {
            entries.push(MenuEntry::Label(format_harness_line(harness)));
        }
    }

    // Unmonitored activity section (if non-empty).
    if !state.unmonitored_activity.is_empty() {
        entries.push(MenuEntry::Separator);
        entries.push(MenuEntry::Label(format!(
            "Unmonitored Activity ({})",
            state.unmonitored_activity.len()
        )));
        for repo in state
            .unmonitored_activity
            .iter()
            .take(MAX_UNMONITORED_DISPLAY)
        {
            let count = repo.dirty_paths.len();
            let noun = if count == 1 { "file" } else { "files" };
            entries.push(MenuEntry::Label(format!(
                "  {} — {} dirty {}",
                repo.repository, count, noun
            )));
        }
        if state.unmonitored_activity.len() > MAX_UNMONITORED_DISPLAY {
            entries.push(MenuEntry::Label(format!(
                "  +{} more",
                state.unmonitored_activity.len() - MAX_UNMONITORED_DISPLAY
            )));
        }
    }

    // Quick controls.
    entries.push(MenuEntry::Separator);
    entries.push(MenuEntry::Action {
        title: "Fix / Setup Harnesses".into(),
        action: MenuAction::FixSetupHarnesses,
        checked: false,
    });
    if needs_codex_hooks_copy(state) {
        entries.push(MenuEntry::Action {
            title: "Copy /hooks".into(),
            action: MenuAction::CopyText("/hooks".into()),
            checked: false,
        });
    }
    if state.snoozed {
        entries.push(MenuEntry::Action {
            title: "Resume".into(),
            action: MenuAction::Snooze { minutes: 0 },
            checked: false,
        });
    } else {
        entries.push(MenuEntry::Action {
            title: "Snooze 30m".into(),
            action: MenuAction::Snooze { minutes: 30 },
            checked: false,
        });
    }

    let au_on = auto_update_enabled(state);
    entries.push(MenuEntry::Action {
        title: if au_on {
            "Auto-Update: On".into()
        } else {
            "Auto-Update: Off".into()
        },
        action: MenuAction::SetAutoUpdate { enabled: !au_on },
        checked: au_on,
    });

    entries.push(MenuEntry::Action {
        title: "Open Hub in Browser".into(),
        action: MenuAction::OpenHub {
            url: primary_hub_url(Some(state)),
        },
        checked: false,
    });

    entries.push(MenuEntry::Separator);
    entries.push(MenuEntry::Action {
        title: "Quit Sentinel".into(),
        action: MenuAction::Quit,
        checked: false,
    });

    MenuModel {
        badge,
        tooltip,
        entries,
    }
}

pub(crate) async fn fetch_snapshot(config_dir: &Path, check_hub: bool) -> TraySnapshot {
    if let Ok(address) = resolve_control_address(config_dir)
        && let Ok(Response::SentinelState(state)) =
            client_control::request(&address, &Request::GetSentinelState { check_hub }).await
    {
        return TraySnapshot::Connected(state);
    }
    match client_control::collect_local_state(config_dir, check_hub).await {
        Ok(state) => TraySnapshot::Connected(Box::new(state)),
        Err(err) => TraySnapshot::Offline(err.to_string()),
    }
}

pub(crate) async fn ensure_service_and_fetch(config_dir: &Path) -> TraySnapshot {
    let initial = fetch_snapshot(config_dir, false).await;
    if matches!(
        &initial,
        TraySnapshot::Connected(state)
            if state.service.as_ref().is_some_and(|s| s.running)
    ) {
        return initial;
    }
    if let Err(err) =
        crate::client_service::run(crate::client_service::ServiceCommand::Start { handoff: false })
            .await
    {
        return TraySnapshot::Offline(err.to_string());
    }
    // Give the newly started resident a brief moment to write its running record and bind IPC.
    for delay_ms in [150_u64, 300, 500, 800] {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        let next = fetch_snapshot(config_dir, false).await;
        if matches!(
            &next,
            TraySnapshot::Connected(state)
                if state.service.as_ref().is_some_and(|s| s.running)
        ) {
            return next;
        }
    }
    fetch_snapshot(config_dir, false).await
}

fn spawn_and_reap(mut cmd: std::process::Command) {
    if let Ok(mut child) = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

pub(crate) fn forward_cli_uri(url: &str) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["client", "connect-uri", "--", url]);
    spawn_and_reap(cmd);
}

pub(crate) fn launch_fix_setup_harnesses() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut refresh = std::process::Command::new(&exe);
    refresh.args(["update", "--refresh-only"]);
    spawn_and_reap(refresh);

    if std::env::consts::OS == "macos" {
        // Open Terminal for guided quickstart/setup without shell-interpolating `exe`.
        let mut osa = std::process::Command::new("osascript");
        osa.args([
            "-e",
            "on run argv",
            "-e",
            "tell application \"Terminal\"",
            "-e",
            "activate",
            "-e",
            "do script (quoted form of item 1 of argv) & \" quickstart\"",
            "-e",
            "end tell",
            "-e",
            "end run",
            "--",
        ])
        .arg(&exe);
        spawn_and_reap(osa);
    }
}

pub async fn run(args: TrayArgs) -> Result<()> {
    if let Some(minutes) = args.snooze {
        let config_dir = crate::hub_cli::config_dir()?;
        if let Ok(address) = resolve_control_address(&config_dir) {
            match client_control::request(&address, &Request::Snooze { minutes }).await {
                Ok(Response::Snoozed { .. }) => return Ok(()),
                Ok(Response::Error { message }) => return Err(Error::Invalid(message)),
                Ok(_) | Err(_) => {}
            }
        }
        client_control::set_local_snooze(&config_dir, minutes)?;
        return Ok(());
    }
    if let Some(enabled) = args.set_auto_update {
        let config_dir = crate::hub_cli::config_dir()?;
        if let Ok(address) = resolve_control_address(&config_dir) {
            match client_control::request(&address, &Request::SetAutoUpdate { enabled }).await {
                Ok(Response::AutoUpdate { .. }) => return Ok(()),
                Ok(Response::Error { message }) => return Err(Error::Invalid(message)),
                Ok(_) | Err(_) => {}
            }
        }
        crate::client_update::set_enabled(&config_dir, enabled)?;
        return Ok(());
    }
    if args.status_json {
        let config_dir = crate::hub_cli::config_dir()?;
        let snap = fetch_snapshot(&config_dir, args.check_hub).await;
        match snap {
            TraySnapshot::Connected(state) => {
                println!("{}", serde_json::to_string(&state)?);
                return Ok(());
            }
            TraySnapshot::Offline(message) => {
                println!(
                    "{}",
                    serde_json::json!({ "offline": true, "message": message })
                );
                return Ok(());
            }
            TraySnapshot::Starting => {
                println!("{}", serde_json::json!({ "starting": true }));
                return Ok(());
            }
        }
    }

    let _ = (args.foreground, args.panel);
    if std::env::consts::OS != "macos" {
        println!(
            "Menu Bar app is currently supported on macOS; Windows/Linux support is tracked in #546."
        );
        return Ok(());
    }

    // Launch or focus the native macOS AgentSCM.app bundle so CLI `agentscm tray`
    // never spawns a second conflicting menu bar icon.
    let mut cmd = std::process::Command::new("/usr/bin/open");
    cmd.args(["-b", "dev.agentscm.sentinel"]);
    if args.reopen {
        cmd.args(["--args", "--reopen"]);
    }
    if cmd.status().is_ok_and(|s| s.success()) {
        return Ok(());
    }
    for app_path in ["/Applications/AgentSCM.app"] {
        if Path::new(app_path).exists() {
            let mut fallback = std::process::Command::new("/usr/bin/open");
            fallback.arg(app_path);
            if args.reopen {
                fallback.args(["--args", "--reopen"]);
            }
            if fallback.status().is_ok_and(|s| s.success()) {
                return Ok(());
            }
        }
    }
    Err(Error::Invalid(
        "AgentSCM.app is not installed. Package it with engine/tools/build-macos-app.sh or install from releases.".into(),
    ))
}

#[cfg(test)]
#[path = "client_tray_test.rs"]
mod tests;
