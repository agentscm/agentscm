//! The existing native executable's optional per-user resident lifecycle, plus the advisory
//! status records of on-demand daemons (`client_daemon`); no model.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use agentscm::lease::Lease;
use agentscm::{Error, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::quickstart::manifest::{acquire_lease, sha_hex};

pub(crate) const SCHEMA: u8 = 1;
const RECORD_LIMIT: u64 = 32 * 1024;
#[cfg(unix)]
const PRIVATE_FILE_RETRIES: usize = 5;
const START_WAIT: Duration = Duration::from_secs(10);
const CONTROL_WAIT: Duration = Duration::from_secs(10);
#[cfg(not(target_os = "linux"))]
const LABEL_PREFIX: &str = "dev.agentscm.client.";
#[cfg(not(target_os = "linux"))]
const HANDOFF_LABEL_PREFIX: &str = "dev.agentscm.client-update.";
#[cfg(not(target_os = "linux"))]
const LEGACY_LABEL_PREFIX: &str = "com.counterbranch.agentscm.client.";
#[cfg(any(target_os = "linux", test))]
const SYSTEMD_LABEL_PREFIX: &str = "agentscm-client-";
#[cfg(any(target_os = "linux", test))]
const SYSTEMD_HANDOFF_PREFIX: &str = "agentscm-client-update-";
#[cfg(any(target_os = "linux", test))]
const SYSTEMD_LEGACY_PREFIX: &str = "com.counterbranch.agentscm.client.";

/// Proxy and custom CA environment variables propagated into managed resident service definitions
/// so relay socket hashing and outbound TLS match terminal hooks behind corporate proxies.
const PROPAGATED_ENV_VARS: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
];
const MAX_ENV_VALUE_LEN: usize = 2048;

#[derive(Debug, Subcommand)]
pub enum AutoUpdateCommand {
    /// Enable automatic release checks and updates.
    On,
    /// Disable automatic release updates and persist the preference.
    Off,
}

#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    /// Enable and start this installed native engine's resident.
    Start {
        /// Hand off an active auto-updated resident without changing a stopped preference.
        #[arg(long, hide = true)]
        handoff: bool,
    },
    /// Stop the resident and keep it stopped across setup, updates and login.
    Stop,
    /// Print resident lifecycle and version coverage as JSON.
    Status,
    /// Enable or disable automatic release updates.
    AutoUpdate {
        #[command(subcommand)]
        command: AutoUpdateCommand,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StaleMcpProxy {
    pub(crate) pid: u32,
    pub(crate) session: Option<String>,
    pub(crate) running_version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Status {
    pub(crate) managed_startup_supported: bool,
    pub(crate) configured: bool,
    pub(crate) desired_running: Option<bool>,
    pub(crate) running: bool,
    pub(crate) invoked_version: std::borrow::Cow<'static, str>,
    pub(crate) installed_version: Option<String>,
    pub(crate) running_version: Option<String>,
    pub(crate) update_pending: bool,
    pub(crate) recovery_pending: bool,
    pub(crate) stale_mcp_proxies: Option<Vec<StaleMcpProxy>>,
    pub(crate) auto_update: Option<crate::client_update::State>,
    /// On-demand daemons that reported recently; empty means the next hook starts one.
    pub(crate) daemons: Vec<DaemonStatus>,
    /// `None` when the journal cannot be read (always on Windows).
    pub(crate) pending_journal_items: Option<usize>,
}

/// An on-demand daemon's own advisory record, rewritten while it runs and removed on exit.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DaemonRecord {
    pub(crate) schema: u8,
    pub(crate) pid: u32,
    pub(crate) version: String,
    pub(crate) started_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) sessions: usize,
    pub(crate) owns_journal: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DaemonStatus {
    pub(crate) pid: u32,
    pub(crate) version: String,
    pub(crate) uptime_secs: u64,
    pub(crate) connected_sessions: usize,
    pub(crate) owns_journal: bool,
}

/// A record older than this belongs to a daemon that did not exit cleanly.
const DAEMON_FRESH_SECS: i64 = 90;

#[cfg(test)]
#[path = "client_daemon_records_test.rs"]
mod daemon_records_test;

#[derive(Debug, Serialize)]
pub(crate) struct SetupOutcome {
    pub(crate) managed_startup_supported: bool,
    pub(crate) changed: bool,
    pub(crate) running: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: u8,
    generation: String,
    executable: PathBuf,
    executable_sha256: String,
    version: String,
    plist: PathBuf,
    plist_sha256: String,
    label: String,
    installed: bool,
    desired_running: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    schema: u8,
    previous: Option<Receipt>,
    candidate: Receipt,
    previous_loaded: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Running {
    schema: u8,
    generation: String,
    executable: PathBuf,
    version: String,
    pid: u32,
}

struct Paths {
    home: PathBuf,
    config: PathBuf,
    dir: PathBuf,
    plist: PathBuf,
    label: String,
    handoff_plist: PathBuf,
    handoff_label: String,
    legacy_plist: PathBuf,
    legacy_label: String,
}

impl Paths {
    fn new() -> Result<Self> {
        let config = crate::hub_cli::config_dir()?;
        let home = PathBuf::from(
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .ok_or_else(|| invalid("home directory is not set"))?,
        );
        if !normalized(&config) || !normalized(&home) {
            return Err(invalid("resident paths must be absolute and normalized"));
        }
        let suffix = &sha_hex(config.as_os_str().as_encoded_bytes())[..16];
        #[cfg(target_os = "linux")]
        let (service_dir, label, handoff_label, legacy_label, plist, handoff_plist, legacy_plist) = {
            let service_dir = config.join("systemd/user");
            let label = format!("{SYSTEMD_LABEL_PREFIX}{suffix}.service");
            let handoff_label = format!("{SYSTEMD_HANDOFF_PREFIX}{suffix}.service");
            let legacy_label = format!("{SYSTEMD_LEGACY_PREFIX}{suffix}.service");
            let plist = service_dir.join(&label);
            let handoff_plist = service_dir.join(&handoff_label);
            let legacy_plist = service_dir.join(&legacy_label);
            (
                service_dir,
                label,
                handoff_label,
                legacy_label,
                plist,
                handoff_plist,
                legacy_plist,
            )
        };
        #[cfg(not(target_os = "linux"))]
        let (service_dir, label, handoff_label, legacy_label, plist, handoff_plist, legacy_plist) = {
            let service_dir = home.join("Library/LaunchAgents");
            let label = format!("{LABEL_PREFIX}{suffix}");
            let handoff_label = format!("{HANDOFF_LABEL_PREFIX}{suffix}");
            let legacy_label = format!("{LEGACY_LABEL_PREFIX}{suffix}");
            let plist = service_dir.join(format!("{label}.plist"));
            let handoff_plist = service_dir.join(format!("{handoff_label}.plist"));
            let legacy_plist = service_dir.join(format!("{legacy_label}.plist"));
            (
                service_dir,
                label,
                handoff_label,
                legacy_label,
                plist,
                handoff_plist,
                legacy_plist,
            )
        };
        let _ = service_dir;
        Ok(Self {
            dir: config.join("agentscm/client-service"),
            plist,
            handoff_plist,
            legacy_plist,
            config,
            home,
            label,
            handoff_label,
            legacy_label,
        })
    }

    fn matches_current(&self, label: &str, plist: &Path) -> bool {
        label == self.label && plist == self.plist
    }

    fn matches_legacy(&self, label: &str, plist: &Path) -> bool {
        label == self.legacy_label && plist == self.legacy_plist
    }

    fn matches_identity(&self, label: &str, plist: &Path) -> bool {
        self.matches_current(label, plist) || self.matches_legacy(label, plist)
    }

    fn receipt(&self) -> PathBuf {
        self.dir.join("receipt.json")
    }
    fn pending(&self) -> PathBuf {
        self.dir.join("pending.json")
    }
    fn running(&self) -> PathBuf {
        self.dir.join("running.json")
    }
    fn lock(&self) -> PathBuf {
        self.dir.join("run.lock")
    }

    fn ensure(&self) -> Result<()> {
        directory(&self.config.join("agentscm"), false)?;
        directory(&self.dir, true)
    }
}

fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}

fn normalized(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
}

fn directory(path: &Path, private: bool) -> Result<()> {
    #[cfg(not(unix))]
    let _ = private;
    if !path.try_exists()? {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(path)?;
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(invalid(
            "resident directory is not an owned regular directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & if private { 0o077 } else { 0o022 } != 0
        {
            return Err(invalid("resident directory permissions or owner changed"));
        }
    }
    Ok(())
}

fn error_detail(error: &Error) -> String {
    match error {
        Error::Invalid(message) => message.clone(),
        other => other.to_string(),
    }
}

fn open_bounded_file(path: &Path, create: bool) -> Result<Option<(File, std::fs::Metadata)>> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(create)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > RECORD_LIMIT {
        return Err(invalid("resident record is not a bounded regular file"));
    }
    Ok(Some((file, metadata)))
}

#[cfg(unix)]
fn private_file(path: &Path, create: bool) -> Result<Option<File>> {
    use std::os::unix::fs::MetadataExt;
    for _ in 0..PRIVATE_FILE_RETRIES {
        let Some((file, metadata)) = open_bounded_file(path, create)? else {
            return Ok(None);
        };
        // SAFETY: geteuid has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() > 1
        {
            return Err(invalid("resident record permissions or ownership changed"));
        }
        // An atomic rename or unlink between open() and fstat() drops nlink to 0; reopen.
        if metadata.nlink() == 0 {
            continue;
        }
        return Ok(Some(file));
    }
    Err(invalid("resident record was replaced while reading"))
}

#[cfg(not(unix))]
fn private_file(path: &Path, create: bool) -> Result<Option<File>> {
    Ok(open_bounded_file(path, create)?.map(|(file, _)| file))
}

pub(crate) fn read<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    let Some(file) = private_file(path, false)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(RECORD_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(invalid("resident record exceeds its limit"));
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|_| {
        invalid(
            "resident record has an unknown schema or is corrupt; recovery evidence was retained",
        )
    })
}

fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_string(value)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(invalid("resident record exceeds its limit"));
    }
    crate::hub_cli::write_private(path, &bytes)
}

fn receipt(paths: &Paths) -> Result<Option<Receipt>> {
    let saved: Option<Receipt> = read(&paths.receipt())?;
    if let Some(saved) = &saved {
        validate(paths, saved)?;
    }
    Ok(saved)
}

fn is_systemd_label(label: &str) -> bool {
    label.ends_with(".service")
}

fn valid_env(env: &BTreeMap<String, String>) -> bool {
    env.iter().all(|(key, value)| {
        PROPAGATED_ENV_VARS.contains(&key.as_str())
            && !value.is_empty()
            && value.len() <= MAX_ENV_VALUE_LEN
            && !value.chars().any(char::is_control)
    })
}

fn captured_proxy_env() -> BTreeMap<String, String> {
    captured_proxy_env_with(|key| std::env::var(key).ok())
}

fn captured_proxy_env_with(get: impl Fn(&str) -> Option<String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for &key in PROPAGATED_ENV_VARS {
        if let Some(value) = get(key)
            && !value.is_empty()
            && value.len() <= MAX_ENV_VALUE_LEN
            && !value.chars().any(char::is_control)
        {
            env.insert(key.to_owned(), value);
        }
    }
    env
}

fn validate(paths: &Paths, saved: &Receipt) -> Result<()> {
    if saved.schema != SCHEMA
        || !paths.matches_identity(&saved.label, &saved.plist)
        || !normalized(&saved.executable)
        || !hex(&saved.generation, 32)
        || !hex(&saved.executable_sha256, 64)
        || !hex(&saved.plist_sha256, 64)
        || saved.version.is_empty()
        || saved.version.len() > 128
        || saved.version.chars().any(char::is_control)
        || !valid_env(&saved.env)
        || sha_hex(plist(paths, saved).as_bytes()) != saved.plist_sha256
    {
        return Err(invalid(
            "resident receipt identity or schema changed; no service was altered",
        ));
    }
    Ok(())
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn executable_hash(path: &Path) -> Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > 128 * 1024 * 1024
    {
        return Err(invalid(
            "resident executable is not a bounded immutable regular file",
        ));
    }
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(agentscm::store::hex_encode(&hash.finalize()))
}

fn check_receipt_executable(home: &Path, saved: &Receipt, drift_msg: &str) -> Result<bool> {
    let externally_managed = crate::client_update::install_channel_in(home, &saved.executable)
        == crate::client_update::InstallChannel::PackageManager;
    match executable_hash(&saved.executable) {
        Ok(actual) => {
            if !externally_managed && actual != saved.executable_sha256 {
                return Err(invalid(drift_msg));
            }
            Ok(true)
        }
        Err(Error::Io(err)) if externally_managed && err.kind() == std::io::ErrorKind::NotFound => {
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

fn check_files(paths: &Paths, saved: &Receipt) -> Result<()> {
    validate(paths, saved)?;
    check_receipt_executable(
        &paths.home,
        saved,
        "resident executable changed; recovery receipt was retained",
    )?;
    check_plist(saved)
}

fn check_plist(saved: &Receipt) -> Result<()> {
    let bytes = private_file(&saved.plist, false)?.ok_or_else(|| {
        invalid("resident service file is missing; recovery receipt was retained")
    })?;
    let mut text = String::new();
    bytes.take(RECORD_LIMIT + 1).read_to_string(&mut text)?;
    if sha_hex(text.as_bytes()) != saved.plist_sha256 {
        return Err(invalid(
            "resident service file changed; it was not replaced or removed",
        ));
    }
    Ok(())
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn plist_env_entries(paths: &Paths, env: &BTreeMap<String, String>) -> String {
    let mut out = format!(
        "<key>XDG_CONFIG_HOME</key><string>{}</string><key>HOME</key><string>{}</string>",
        xml(&paths.config.display().to_string()),
        xml(&paths.home.display().to_string()),
    );
    for (key, value) in env {
        out.push_str(&format!(
            "<key>{}</key><string>{}</string>",
            xml(key),
            xml(value)
        ));
    }
    out
}

fn systemd_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
}

fn systemd_env_lines(paths: &Paths, env: &BTreeMap<String, String>) -> String {
    let mut out = format!(
        "Environment=\"XDG_CONFIG_HOME={}\"\nEnvironment=\"HOME={}\"\n",
        systemd_escape(&paths.config.display().to_string()),
        systemd_escape(&paths.home.display().to_string()),
    );
    for (key, value) in env {
        out.push_str(&format!(
            "Environment=\"{}={}\"\n",
            systemd_escape(key),
            systemd_escape(value),
        ));
    }
    out
}

fn plist(paths: &Paths, saved: &Receipt) -> String {
    if is_systemd_label(&saved.label) {
        return format!(
            "[Unit]\nDescription=AgentSCM local client resident\n\n[Service]\nType=simple\nExecStart=\"{}\" --no-telemetry client run\n{}Restart=on-failure\nRestartSec=10\nStandardOutput=null\nStandardError=null\n\n[Install]\nWantedBy=default.target\n",
            systemd_escape(&saved.executable.display().to_string()),
            systemd_env_lines(paths, &saved.env),
        );
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>{}</string>\n<key>ProgramArguments</key><array><string>{}</string><string>--no-telemetry</string><string>client</string><string>run</string></array>\n<key>EnvironmentVariables</key><dict>{}</dict>\n<key>RunAtLoad</key><true/>\n<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n<key>ThrottleInterval</key><integer>10</integer>\n<key>ProcessType</key><string>Background</string>\n<key>StandardOutPath</key><string>/dev/null</string>\n<key>StandardErrorPath</key><string>/dev/null</string>\n</dict></plist>\n",
        xml(&saved.label),
        xml(&saved.executable.display().to_string()),
        plist_env_entries(paths, &saved.env),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn handoff_service_file(
    paths: &Paths,
    executable: &Path,
    env: &BTreeMap<String, String>,
) -> String {
    if is_systemd_label(&paths.handoff_label) {
        return format!(
            "[Unit]\nDescription=AgentSCM client resident update handoff\n\n[Service]\nType=oneshot\nExecStart=\"{}\" --no-telemetry client service start --handoff\n{}StandardOutput=null\nStandardError=null\n",
            systemd_escape(&executable.display().to_string()),
            systemd_env_lines(paths, env),
        );
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>{}</string>\n<key>ProgramArguments</key><array><string>{}</string><string>--no-telemetry</string><string>client</string><string>service</string><string>start</string><string>--handoff</string></array>\n<key>EnvironmentVariables</key><dict>{}</dict>\n<key>RunAtLoad</key><true/>\n<key>KeepAlive</key><false/>\n<key>ProcessType</key><string>Background</string>\n<key>StandardOutPath</key><string>/dev/null</string>\n<key>StandardErrorPath</key><string>/dev/null</string>\n</dict></plist>\n",
        xml(&paths.handoff_label),
        xml(&executable.display().to_string()),
        plist_env_entries(paths, env),
    )
}

fn remove_file_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn cleanup_handoff_agent(paths: &Paths) -> Result<()> {
    cleanup_handoff_agent_with(paths, &manager)
}

fn cleanup_handoff_agent_with(
    paths: &Paths,
    run_manager: &dyn Fn(&[&str]) -> Result<crate::quickstart::process::Output>,
) -> Result<()> {
    if paths.handoff_plist.symlink_metadata().is_ok() {
        let _ = private_file(&paths.handoff_plist, false)?
            .ok_or_else(|| invalid("resident handoff plist is missing"))?;
    }
    let expected_path = paths.handoff_plist.to_string_lossy();
    if is_systemd_label(&paths.handoff_label) {
        let output = run_manager(&[
            "--user",
            "show",
            "--property=LoadState,ActiveState,FragmentPath",
            &paths.handoff_label,
        ])?;
        if output.timed_out
            || output.truncated
            || output.incomplete
            || !output.stdout_valid_utf8
            || !output.success
        {
            return Err(invalid(
                "resident handoff service status is incomplete; no service was altered",
            ));
        }
        let prop = |key: &str| {
            output
                .stdout
                .lines()
                .find_map(|line| line.trim().strip_prefix(key))
        };
        let active = prop("LoadState=") != Some("not-found")
            && matches!(
                prop("ActiveState="),
                Some("active" | "activating" | "reloading")
            );
        if active {
            if prop("FragmentPath=") != Some(expected_path.as_ref()) {
                return Err(invalid(
                    "loaded handoff service identity differs; refusing to unload",
                ));
            }
            let _ = run_manager(&["--user", "stop", &paths.handoff_label])?;
        }
        if paths.handoff_plist.symlink_metadata().is_ok() {
            let _ = private_file(&paths.handoff_plist, false)?
                .ok_or_else(|| invalid("resident handoff plist is missing"))?;
            remove_file_if_present(&paths.handoff_plist)?;
            let _ = run_manager(&["--user", "daemon-reload"]);
        }
        return Ok(());
    }
    let output = run_manager(&["print", &target(&paths.handoff_label)?])?;
    if output.timed_out || output.truncated || output.incomplete || !output.stdout_valid_utf8 {
        return Err(invalid(
            "resident handoff service status is incomplete; no service was altered",
        ));
    }
    if output.success {
        let loaded_path = output
            .stdout
            .lines()
            .find_map(|line| line.trim().strip_prefix("path = "));
        if loaded_path != Some(expected_path.as_ref()) {
            return Err(invalid(
                "loaded handoff service identity differs; refusing to unload",
            ));
        }
        let _ = run_manager(&["bootout", &target(&paths.handoff_label)?])?;
    } else if output.code != Some(113)
        || !output.stderr.contains(&format!(
            "Could not find service \"{}\"",
            paths.handoff_label
        ))
    {
        return Err(invalid(
            "resident handoff service status is unknown; refusing to remove",
        ));
    }
    if paths.handoff_plist.symlink_metadata().is_ok() {
        let _ = private_file(&paths.handoff_plist, false)?
            .ok_or_else(|| invalid("resident handoff plist is missing"))?;
        remove_file_if_present(&paths.handoff_plist)?;
    }
    Ok(())
}

/// Schedule a detached one-shot service (LaunchAgent on macOS, systemd user unit on Linux) to run
/// `<new_executable> client service start --handoff`.
/// Only schedules when an installed, desired-running resident receipt is present and no handoff is pending.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn schedule_self_handoff(new_executable: &Path, expected_sha256: &str) -> Result<bool> {
    if !managed_startup_supported() {
        return Ok(false);
    }
    let paths = Paths::new()?;
    schedule_self_handoff_in(&paths, new_executable, expected_sha256, &manager)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn schedule_self_handoff(
    _new_executable: &Path,
    _expected_sha256: &str,
) -> Result<bool> {
    Ok(false)
}

#[cfg(any(target_os = "macos", target_os = "linux", all(test, unix)))]
fn schedule_self_handoff_in(
    paths: &Paths,
    new_executable: &Path,
    expected_sha256: &str,
    run_manager: &dyn Fn(&[&str]) -> Result<crate::quickstart::process::Output>,
) -> Result<bool> {
    let _lease = crate::quickstart::manifest::acquire_lease_in(&paths.config)?;
    if paths.pending().try_exists()? {
        return Err(invalid(
            "resident handoff already pending; skipping update handoff",
        ));
    }
    let Some(saved) = receipt(paths)? else {
        return Ok(false);
    };
    if !saved.installed || !saved.desired_running {
        return Ok(false);
    }
    let candidate = new_executable.canonicalize()?;
    if saved.executable == candidate {
        return Ok(false);
    }
    if executable_hash(&candidate)? != expected_sha256 {
        return Err(invalid(
            "updated resident executable checksum changed before handoff",
        ));
    }
    cleanup_handoff_agent_with(paths, run_manager)?;
    directory(
        paths
            .handoff_plist
            .parent()
            .ok_or_else(|| invalid("resident service parent missing"))?,
        false,
    )?;
    crate::hub_cli::write_private(
        &paths.handoff_plist,
        &handoff_service_file(paths, &candidate, &saved.env),
    )?;
    start_loaded_with(&paths.handoff_label, &paths.handoff_plist, run_manager)?;
    crate::client_update::record_result_locked(&paths.config, "handoff_scheduled", None);
    Ok(true)
}

/// Canonical executables referenced by active/pending resident records, plus whether a handoff is pending.
pub(crate) fn resident_protection() -> Result<(BTreeSet<PathBuf>, bool)> {
    let paths = Paths::new()?;
    let mut protected = BTreeSet::new();
    let pending_exists = paths.pending().try_exists()?;
    if let Some(saved) = receipt(&paths)? {
        protected.insert(saved.executable);
    }
    if let Some(run) = running(&paths)? {
        protected.insert(run.executable);
    }
    if pending_exists && let Some(pending) = read::<Pending>(&paths.pending())? {
        if let Some(prev) = pending.previous {
            protected.insert(prev.executable);
        }
        protected.insert(pending.candidate.executable);
    }
    Ok((protected, pending_exists))
}

/// Non-blocking check whether a local resident currently holds `run.lock`.
pub(crate) fn is_resident_running() -> bool {
    Paths::new()
        .and_then(|p| running(&p))
        .ok()
        .flatten()
        .is_some()
}

/// Returns the executable path recorded for the currently running resident (or its installed
/// receipt if stopped), so local IPC clients match the resident's `ControlAddress` slot even when
/// launched from an app bundle copy.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn active_resident_executable() -> Option<PathBuf> {
    let paths = Paths::new().ok()?;
    if let Ok(Some(run)) = running(&paths) {
        return Some(run.executable);
    }
    if let Ok(Some(saved)) = receipt(&paths) {
        return Some(saved.executable);
    }
    None
}

fn managed_startup_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        systemd_user_available()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
fn systemd_user_available() -> bool {
    crate::quickstart::process::run(
        Command::new("systemctl").args(["--user", "show-environment"]),
        Duration::from_secs(2),
    )
    .is_ok_and(|out| out.success && !out.timed_out)
}

fn manager(args: &[&str]) -> Result<crate::quickstart::process::Output> {
    let program = if args.first() == Some(&"--user") {
        "systemctl"
    } else {
        "launchctl"
    };
    crate::quickstart::process::run(Command::new(program).args(args), CONTROL_WAIT)
        .map_err(|_| invalid("resident service manager could not be run"))
}

fn target(label: &str) -> Result<String> {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        Ok(format!("gui/{}/{}", unsafe { libc::geteuid() }, label))
    }
    #[cfg(not(unix))]
    {
        let _ = label;
        Err(invalid(
            "managed resident startup is supported on macOS and Linux",
        ))
    }
}

fn loaded(label: &str, plist_path: &Path, allowed: &[&Receipt]) -> Result<bool> {
    loaded_with(label, plist_path, allowed, &manager)
}

fn systemd_exec_matches(exec_start: Option<&str>, executable: &Path) -> bool {
    let Some(raw) = exec_start else {
        return false;
    };
    let display = executable.display().to_string();
    raw.contains(&format!("path={display} "))
        || raw.contains(&format!("path={display};"))
        || raw == display
}

fn systemd_unit_state(
    label: &str,
    plist_path: &Path,
    allowed: &[&Receipt],
    run_manager: &dyn Fn(&[&str]) -> Result<crate::quickstart::process::Output>,
) -> Result<(bool, bool)> {
    let output = run_manager(&[
        "--user",
        "show",
        "--property=LoadState,ActiveState,UnitFileState,FragmentPath,ExecStart",
        label,
    ])?;
    if output.timed_out
        || output.truncated
        || output.incomplete
        || !output.stdout_valid_utf8
        || !output.success
    {
        return Err(invalid(
            "resident service manager status is incomplete; no service was altered",
        ));
    }
    let prop = |key: &str| {
        output
            .stdout
            .lines()
            .find_map(|line| line.trim().strip_prefix(key))
    };
    if prop("LoadState=") == Some("not-found") {
        return Ok((false, false));
    }
    let active = matches!(
        prop("ActiveState="),
        Some("active" | "activating" | "reloading")
    );
    let enabled = prop("UnitFileState=") == Some("enabled");
    if !active && !enabled {
        return Ok((false, false));
    }
    if prop("FragmentPath=") != Some(plist_path.to_string_lossy().as_ref())
        || !allowed.iter().any(|saved| {
            saved.label == label
                && saved.plist == plist_path
                && systemd_exec_matches(prop("ExecStart="), &saved.executable)
        })
    {
        return Err(invalid(
            "loaded resident identity differs from its receipt; no process was stopped",
        ));
    }
    Ok((active, enabled))
}

fn loaded_with(
    label: &str,
    plist_path: &Path,
    allowed: &[&Receipt],
    run_manager: &dyn Fn(&[&str]) -> Result<crate::quickstart::process::Output>,
) -> Result<bool> {
    if is_systemd_label(label) {
        let (active, _enabled) = systemd_unit_state(label, plist_path, allowed, run_manager)?;
        return Ok(active);
    }
    let output = run_manager(&["print", &target(label)?])?;
    if output.timed_out || output.truncated || output.incomplete || !output.stdout_valid_utf8 {
        return Err(invalid(
            "resident service manager status is incomplete; no service was altered",
        ));
    }
    if !output.success {
        if output.code == Some(113)
            && output
                .stderr
                .contains(&format!("Could not find service \"{label}\""))
        {
            return Ok(false);
        }
        return Err(invalid(
            "resident service manager status is unknown; recovery receipt was retained",
        ));
    }
    let line = |key: &str| {
        output
            .stdout
            .lines()
            .find_map(|line| line.trim().strip_prefix(key))
    };
    if line("path = ") != Some(plist_path.to_string_lossy().as_ref())
        || !allowed.iter().any(|saved| {
            saved.label == label
                && saved.plist == plist_path
                && line("program = ") == Some(saved.executable.to_string_lossy().as_ref())
        })
    {
        return Err(invalid(
            "loaded resident identity differs from its receipt; no process was stopped",
        ));
    }
    Ok(true)
}

fn refuse_unknown_loaded(label: &str, plist_path: &Path) -> Result<()> {
    if loaded(label, plist_path, &[])? {
        return Err(invalid(
            "loaded resident identity differs from its receipt; no process was stopped",
        ));
    }
    Ok(())
}

fn stop_loaded(label: &str, plist_path: &Path, allowed: &[&Receipt]) -> Result<()> {
    stop_loaded_with(label, plist_path, allowed, &manager)
}

fn stop_loaded_with(
    label: &str,
    plist_path: &Path,
    allowed: &[&Receipt],
    run_manager: &dyn Fn(&[&str]) -> Result<crate::quickstart::process::Output>,
) -> Result<()> {
    if is_systemd_label(label) {
        let (active, enabled) = systemd_unit_state(label, plist_path, allowed, run_manager)?;
        if active || enabled {
            let _ = run_manager(&["--user", "disable", "--now", label])?;
            let _ = run_manager(&["--user", "reset-failed", label]);
            let (still_active, still_enabled) =
                systemd_unit_state(label, plist_path, allowed, run_manager)?;
            if still_active || still_enabled {
                return Err(invalid(
                    "resident did not stop; recovery receipt was retained",
                ));
            }
        }
        return Ok(());
    }
    if loaded_with(label, plist_path, allowed, run_manager)? {
        let _ = run_manager(&["bootout", &target(label)?])?;
        if loaded_with(label, plist_path, allowed, run_manager)? {
            return Err(invalid(
                "resident did not stop; recovery receipt was retained",
            ));
        }
    }
    Ok(())
}

fn start_loaded(label: &str, plist_path: &Path) -> Result<()> {
    start_loaded_with(label, plist_path, &manager)
}

fn start_loaded_with(
    label: &str,
    plist_path: &Path,
    run_manager: &dyn Fn(&[&str]) -> Result<crate::quickstart::process::Output>,
) -> Result<()> {
    if is_systemd_label(label) {
        if !run_manager(&["--user", "daemon-reload"])?.success {
            return Err(invalid(
                "resident service reload failed; recovery receipt was retained",
            ));
        }
        let is_handoff = label.starts_with("agentscm-client-update-");
        let started = if is_handoff {
            run_manager(&["--user", "start", "--no-block", label])?
        } else {
            run_manager(&["--user", "enable", "--now", label])?
        };
        if !started.success {
            return Err(invalid(
                "resident startup failed; recovery receipt was retained",
            ));
        }
        return Ok(());
    }
    let domain = target(label)?
        .rsplit_once('/')
        .ok_or_else(|| invalid("bad resident service target"))?
        .0
        .to_owned();
    if !run_manager(&["bootstrap", &domain, &plist_path.display().to_string()])?.success {
        return Err(invalid(
            "resident startup failed; recovery receipt was retained",
        ));
    }
    Ok(())
}

fn new_generation() -> Result<String> {
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random)
        .map_err(|_| invalid("resident generation random source unavailable"))?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn running(paths: &Paths) -> Result<Option<Running>> {
    let Some(lock) = private_file(&paths.lock(), false)? else {
        return Ok(None);
    };
    match Lease::try_shared(lock) {
        Ok(_) => Ok(None),
        Err(TryLockError::WouldBlock) => {
            let Some(saved): Option<Running> = read(&paths.running())? else {
                return Ok(None);
            };
            if saved.schema != SCHEMA || saved.pid == 0 || !hex(&saved.generation, 32) {
                return Err(invalid("resident running record is unknown"));
            }
            Ok(Some(saved))
        }
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

async fn healthy(paths: &Paths, saved: &Receipt) -> Result<()> {
    let deadline = tokio::time::Instant::now() + START_WAIT;
    while tokio::time::Instant::now() < deadline {
        if running(paths)?.is_some_and(|run| {
            run.generation == saved.generation
                && run.executable == saved.executable
                && run.version == saved.version
        }) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(invalid(
        "resident did not report the candidate generation/version in time",
    ))
}

fn check_optional_plist_digest(path: &Path, expected_hashes: &[&str]) -> Result<bool> {
    let Some(file) = private_file(path, false)? else {
        return Ok(false);
    };
    let mut text = Vec::new();
    file.take(RECORD_LIMIT + 1).read_to_end(&mut text)?;
    let digest = sha_hex(&text);
    if !expected_hashes.iter().any(|expected| *expected == digest) {
        return Err(invalid(
            "resident handoff service file changed; evidence retained",
        ));
    }
    Ok(true)
}

/// Finish an interrupted handoff conservatively before another setup/stop/uninstall mutation.
async fn recover(paths: &Paths) -> Result<()> {
    recover_with(paths, &manager).await
}

async fn recover_with(
    paths: &Paths,
    run_manager: &dyn Fn(&[&str]) -> Result<crate::quickstart::process::Output>,
) -> Result<()> {
    let Some(pending) = read::<Pending>(&paths.pending())? else {
        return Ok(());
    };
    if pending.schema != SCHEMA {
        return Err(invalid(
            "resident handoff schema is unknown; evidence retained",
        ));
    }
    validate(paths, &pending.candidate)?;
    if let Some(previous) = &pending.previous {
        validate(paths, previous)?;
    }
    let current = receipt(paths)?;
    if current.as_ref() != Some(&pending.candidate) && current != pending.previous {
        return Err(invalid(
            "resident handoff receipt changed; recovery requires inspection",
        ));
    }
    let cross_identity = pending
        .previous
        .as_ref()
        .is_some_and(|old| old.plist != pending.candidate.plist);
    if cross_identity {
        let previous = pending
            .previous
            .as_ref()
            .ok_or_else(|| invalid("resident handoff previous receipt missing"))?;
        let candidate_exists = check_optional_plist_digest(
            &pending.candidate.plist,
            &[pending.candidate.plist_sha256.as_str()],
        )?;
        let previous_exists =
            check_optional_plist_digest(&previous.plist, &[previous.plist_sha256.as_str()])?;
        if previous.installed
            && !previous_exists
            && !(candidate_exists && current.as_ref() == Some(&pending.candidate))
        {
            return Err(invalid(
                "previous resident service file disappeared during handoff; evidence retained",
            ));
        }
    } else {
        let mut expected = vec![pending.candidate.plist_sha256.as_str()];
        if let Some(old) = &pending.previous {
            expected.push(old.plist_sha256.as_str());
        }
        let exists = check_optional_plist_digest(&pending.candidate.plist, &expected)?;
        if !exists && pending.previous.as_ref().is_some_and(|old| old.installed) {
            return Err(invalid(
                "previous resident service file disappeared during handoff; evidence retained",
            ));
        }
    }
    let mut allowed = vec![&pending.candidate];
    if let Some(previous) = &pending.previous {
        allowed.push(previous);
    }
    if pending.candidate.installed
        && executable_hash(&pending.candidate.executable)? != pending.candidate.executable_sha256
    {
        return Err(invalid(
            "resident executable changed during handoff; no process was stopped",
        ));
    }
    if let Some(previous) = &pending.previous
        && previous.installed
    {
        check_receipt_executable(
            &paths.home,
            previous,
            "resident executable changed during handoff; no process was stopped",
        )?;
    }
    if let Some(previous) = &pending.previous
        && previous.label != pending.candidate.label
    {
        stop_loaded_with(
            &pending.candidate.label,
            &pending.candidate.plist,
            &[&pending.candidate],
            run_manager,
        )?;
        stop_loaded_with(&previous.label, &previous.plist, &[previous], run_manager)?;
    } else {
        stop_loaded_with(
            &pending.candidate.label,
            &pending.candidate.plist,
            &allowed,
            run_manager,
        )?;
    }
    if let Some(previous) = &pending.previous {
        if previous.plist != pending.candidate.plist && pending.candidate.plist.try_exists()? {
            std::fs::remove_file(&pending.candidate.plist)?;
        }
        let previous_externally_managed =
            crate::client_update::install_channel_in(&paths.home, &previous.executable)
                == crate::client_update::InstallChannel::PackageManager;
        let previous_exact = previous.installed
            && executable_hash(&previous.executable).ok().as_deref()
                == Some(previous.executable_sha256.as_str());
        if previous.installed && !previous_exact && previous_externally_managed {
            if previous.plist.try_exists()? {
                std::fs::remove_file(&previous.plist)?;
            }
            let mut cleaned = previous.clone();
            cleaned.installed = false;
            write(&paths.receipt(), &cleaned)?;
        } else {
            if previous.installed {
                if !previous_exact {
                    return Err(invalid(
                        "previous resident executable changed; rollback evidence retained",
                    ));
                }
                crate::hub_cli::write_private(&previous.plist, &plist(paths, previous))?;
            } else if previous.plist.try_exists()? {
                std::fs::remove_file(&previous.plist)?;
            }
            write(&paths.receipt(), previous)?;
            if previous.installed && pending.previous_loaded && previous.desired_running {
                start_loaded_with(&previous.label, &previous.plist, run_manager)?;
                healthy(paths, previous).await?;
            }
        }
    } else {
        if pending.candidate.plist.try_exists()? {
            std::fs::remove_file(&pending.candidate.plist)?;
        }
        if paths.receipt().try_exists()? {
            std::fs::remove_file(paths.receipt())?;
        }
    }
    std::fs::remove_file(paths.pending())?;
    Ok(())
}

/// Called under quickstart's existing installer lease. Unsupported hosts keep foreground coverage.
pub(crate) async fn setup(program: &Path) -> Result<SetupOutcome> {
    if !managed_startup_supported() {
        return Ok(SetupOutcome {
            managed_startup_supported: false,
            changed: false,
            running: false,
        });
    }
    setup_inner(program, None, true).await
}

/// Existing stopped/recovery records also require an explicit installer handoff, never recreation.
pub(crate) fn has_receipt() -> Result<bool> {
    Ok(receipt(&Paths::new()?)?.is_some())
}

/// Standard system and app-bundle locations for an externally installed `agentscm` binary.
pub(crate) fn system_install_candidates(home: &Path) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        vec![
            PathBuf::from("/Applications/AgentSCM.app/Contents/MacOS/agentscm"),
            home.join("Applications/AgentSCM.app/Contents/MacOS/agentscm"),
            PathBuf::from("/opt/homebrew/bin/agentscm"),
            PathBuf::from("/usr/local/bin/agentscm"),
            PathBuf::from("/home/linuxbrew/.linuxbrew/bin/agentscm"),
            PathBuf::from("/usr/bin/agentscm"),
        ]
    }
    #[cfg(not(unix))]
    {
        let mut out = Vec::new();
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(key).filter(|v| !v.is_empty()) {
                out.push(PathBuf::from(root).join("AgentSCM").join("agentscm.exe"));
            }
        }
        out.push(
            home.join("AppData")
                .join("Local")
                .join("Programs")
                .join("AgentSCM")
                .join("agentscm.exe"),
        );
        out.push(
            home.join("AppData")
                .join("Local")
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join("agentscm.exe"),
        );
        out
    }
}

/// Resolve a canonical `current_exe` back to its stable app-bundle or system-PATH entry
/// (e.g. `/Applications/AgentSCM.app/Contents/MacOS/agentscm`, `/opt/homebrew/bin/agentscm`,
/// `/usr/local/bin/agentscm`) when one points to the same binary.
pub(crate) fn find_system_executable_for(
    home: &Path,
    current_exe: &Path,
    path_env: Option<&std::ffi::OsStr>,
    system_candidates: &[PathBuf],
) -> Option<PathBuf> {
    let canon_exe = current_exe.canonicalize().ok()?;
    for candidate in system_candidates {
        if candidate.canonicalize().ok().as_ref() == Some(&canon_exe)
            && crate::client_update::install_channel_in(home, candidate)
                == crate::client_update::InstallChannel::PackageManager
        {
            return Some(candidate.clone());
        }
    }
    let path_env = path_env?;
    let bin_dir_canon = crate::quickstart::binary::bin_dir(home).canonicalize().ok();
    let temp = std::env::temp_dir();
    let temp = temp.canonicalize().unwrap_or(temp);
    for dir in std::env::split_paths(path_env) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(crate::quickstart::binary::LINK);
        if crate::quickstart::binary::is_cache_path(&candidate, &temp) {
            continue;
        }
        if bin_dir_canon
            .as_ref()
            .is_some_and(|managed| candidate.parent() == Some(managed.as_path()))
        {
            continue;
        }
        if candidate.canonicalize().ok().as_ref() == Some(&canon_exe)
            && crate::client_update::install_channel_in(home, &candidate)
                == crate::client_update::InstallChannel::PackageManager
        {
            return Some(candidate);
        }
    }
    None
}

/// The marker selects the existing installer flow; it confers no new process or Hub authority.
pub(crate) fn auto_setup_requested() -> Result<bool> {
    let paths = Paths::new()?;
    let current_exe = std::env::current_exe()?;
    let verified_install = std::env::var("AGENTSCM_VERIFIED_INSTALL").ok();
    auto_setup_requested_for(&paths, &current_exe, verified_install.as_deref())
}

fn auto_setup_requested_for(
    paths: &Paths,
    current_exe: &Path,
    verified_install: Option<&str>,
) -> Result<bool> {
    let candidates = system_install_candidates(&paths.home);
    auto_setup_requested_with(
        paths,
        current_exe,
        verified_install,
        std::env::var_os("PATH").as_deref(),
        &candidates,
    )
}

fn auto_setup_requested_with(
    paths: &Paths,
    current_exe: &Path,
    verified_install: Option<&str>,
    path_env: Option<&std::ffi::OsStr>,
    system_candidates: &[PathBuf],
) -> Result<bool> {
    let existing = receipt(paths)?.is_some();
    let installer = verified_install == Some("1");
    if installer {
        let selected = crate::quickstart::binary::bin_dir(&paths.home).join(format!(
            "agentscm-{}{}",
            env!("AGENTSCM_INSTALL_VERSION"),
            std::env::consts::EXE_SUFFIX
        ));
        let canon_exe = current_exe.canonicalize().ok();
        let matches_managed = canon_exe.is_some() && selected.canonicalize().ok() == canon_exe;
        let matches_system = canon_exe.is_some()
            && (crate::client_update::install_channel_in(&paths.home, current_exe)
                == crate::client_update::InstallChannel::PackageManager
                || find_system_executable_for(
                    &paths.home,
                    current_exe,
                    path_env,
                    system_candidates,
                )
                .is_some());
        if !matches_managed && !matches_system {
            return Err(invalid(
                "installer invocation does not match its selected versioned native executable; no resident handoff was attempted",
            ));
        }
    }
    Ok(existing || installer)
}

/// Existing setup helpers may replace dev builds, but never an executable a receipt pins.
pub(crate) fn protects_executable(path: &Path) -> Result<bool> {
    Ok(receipt(&Paths::new()?)?.is_some_and(|saved| {
        saved.installed && path.canonicalize().ok().as_deref() == Some(saved.executable.as_path())
    }))
}

async fn apply_handoff(
    paths: &Paths,
    previous: Option<&Receipt>,
    candidate: &Receipt,
    previous_loaded: bool,
) -> Result<()> {
    directory(
        paths
            .plist
            .parent()
            .ok_or_else(|| invalid("resident service parent missing"))?,
        false,
    )?;
    let pending = Pending {
        schema: SCHEMA,
        previous: previous.cloned(),
        candidate: candidate.clone(),
        previous_loaded,
    };
    write(&paths.pending(), &pending)?;
    let install = async {
        if let Some(previous) = previous {
            stop_loaded(&previous.label, &previous.plist, &[previous])?;
        }
        crate::hub_cli::write_private(&paths.plist, &plist(paths, candidate))?;
        write(&paths.receipt(), candidate)?;
        if candidate.desired_running {
            start_loaded(&candidate.label, &candidate.plist)?;
            healthy(paths, candidate).await?;
        }
        if let Some(previous) = previous
            && previous.plist != candidate.plist
            && previous.plist.try_exists()?
        {
            std::fs::remove_file(&previous.plist)?;
        }
        Ok::<(), Error>(())
    }
    .await;
    if let Err(cause) = install {
        let cause = error_detail(&cause);
        return match recover(paths).await {
            Ok(()) => Err(Error::Invalid(format!(
                "{cause}; previous resident state restored"
            ))),
            Err(recovery) => Err(Error::Invalid(format!(
                "{cause}; resident rollback incomplete: {}",
                error_detail(&recovery)
            ))),
        };
    }
    std::fs::remove_file(paths.pending())?;
    Ok(())
}

fn resolve_resident_executable(home: &Path, program: &Path) -> Result<PathBuf> {
    let source = program.canonicalize()?;
    if crate::client_update::install_channel_in(home, &source)
        == crate::client_update::InstallChannel::PackageManager
    {
        return Ok(source);
    }
    let bin_dir = crate::quickstart::binary::bin_dir(home);
    let versioned = bin_dir.join(format!(
        "agentscm-{}{}",
        env!("AGENTSCM_INSTALL_VERSION"),
        std::env::consts::EXE_SUFFIX
    ));
    if versioned.try_exists()? && executable_hash(&versioned)? != executable_hash(&source)? {
        return Err(invalid(
            "the selected resident version already has different bytes; retain a distinct immutable version before setup",
        ));
    }
    crate::quickstart::binary::install(&bin_dir, &source, env!("AGENTSCM_INSTALL_VERSION"))
        .map_err(|why| {
            Error::Invalid(format!("could not retain the resident executable: {why}"))
        })?;
    Ok(versioned.canonicalize()?)
}

async fn setup_inner(
    program: &Path,
    desired: Option<bool>,
    clean_handoff: bool,
) -> Result<SetupOutcome> {
    let paths = Paths::new()?;
    paths.ensure()?;
    recover(&paths).await?;
    if clean_handoff {
        cleanup_handoff_agent(&paths)?;
    }
    let previous = receipt(&paths)?;
    if let Some(saved) = previous.as_ref().filter(|saved| !saved.installed)
        && saved.plist.try_exists()?
    {
        check_plist(saved)?;
        if loaded(&saved.label, &saved.plist, &[saved])? {
            return Err(invalid(
                "an uninstalled resident is still loaded; recovery evidence retained",
            ));
        }
        std::fs::remove_file(&saved.plist)?;
    }
    let was_loaded = if let Some(previous) = &previous {
        if previous.installed {
            check_files(&paths, previous)?;
        }
        if !paths.matches_current(&previous.label, &previous.plist) {
            if paths.plist.try_exists()? {
                return Err(invalid(
                    "an unrecorded resident service file exists; it was not replaced",
                ));
            }
            refuse_unknown_loaded(&paths.label, &paths.plist)?;
        }
        loaded(&previous.label, &previous.plist, &[previous])?
    } else {
        if paths.plist.try_exists()? || paths.legacy_plist.try_exists()? {
            return Err(invalid(
                "an unrecorded resident service file exists; it was not replaced",
            ));
        }
        // Even a missing plist cannot authorize replacing an unknown loaded service.
        refuse_unknown_loaded(&paths.legacy_label, &paths.legacy_plist)?;
        refuse_unknown_loaded(&paths.label, &paths.plist)?;
        false
    };
    if previous.as_ref().is_some_and(|saved| !saved.installed) && was_loaded {
        return Err(invalid(
            "an uninstalled resident is unexpectedly loaded; no service was altered",
        ));
    }
    if !was_loaded && running(&paths)?.is_some() {
        return Err(invalid(
            "a foreground resident is still running; stop it before changing managed startup",
        ));
    }
    let executable = resolve_resident_executable(&paths.home, program)?;
    let executable_sha256 = executable_hash(&executable)?;
    let env = captured_proxy_env();
    let desired_running =
        desired.unwrap_or_else(|| previous.as_ref().is_none_or(|saved| saved.desired_running));
    if let Some(previous) = &previous
        && paths.matches_current(&previous.label, &previous.plist)
        && previous.executable == executable
        && previous.executable_sha256 == executable_sha256
        && previous.env == env
        && previous.installed
        && previous.desired_running == desired_running
        && (was_loaded || !desired_running)
    {
        if desired_running {
            healthy(&paths, previous).await?;
        } else if was_loaded {
            stop_loaded(&previous.label, &previous.plist, &[previous])?;
        }
        return Ok(SetupOutcome {
            managed_startup_supported: true,
            changed: was_loaded && !desired_running,
            running: desired_running,
        });
    }
    let mut candidate = Receipt {
        schema: SCHEMA,
        generation: new_generation()?,
        executable,
        executable_sha256,
        version: env!("AGENTSCM_INSTALL_VERSION").into(),
        plist: paths.plist.clone(),
        plist_sha256: String::new(),
        label: paths.label.clone(),
        installed: true,
        desired_running,
        env,
    };
    candidate.plist_sha256 = sha_hex(plist(&paths, &candidate).as_bytes());
    apply_handoff(&paths, previous.as_ref(), &candidate, was_loaded).await?;
    Ok(SetupOutcome {
        managed_startup_supported: true,
        changed: true,
        running: desired_running,
    })
}

/// Extract and validate the `<version>` suffix from an `agentscm-<version>` binary path.
pub(crate) fn version_from_binary_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let version = name.strip_prefix("agentscm-")?;
    let version = version
        .strip_suffix(std::env::consts::EXE_SUFFIX)
        .unwrap_or(version);
    (!version.is_empty() && version.len() <= 128 && !version.chars().any(char::is_control))
        .then(|| version.to_owned())
}

/// Match a regular-file copy `bin_dir/<link_name>` (Windows layout) against `agentscm-<version>`
/// siblings by byte equality, breaking ties in favor of the highest version.
pub(crate) fn installed_copy_version_in(bin_dir: &Path, link_name: &str) -> Option<String> {
    let link = bin_dir.join(link_name);
    if !link
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_file())
    {
        return None;
    }
    let strip_exe = link_name.ends_with(".exe");
    let entries = std::fs::read_dir(bin_dir).ok()?;
    let mut matched: Vec<String> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !name.starts_with("agentscm-")
                || name == link_name
                || name.ends_with(".old")
                || name.contains(".tmp-")
                || !path
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.file_type().is_file())
            {
                return None;
            }
            let raw = version_from_binary_name(&path)?;
            let version = if strip_exe {
                raw.strip_suffix(".exe")
                    .filter(|trimmed| !trimmed.is_empty())
                    .unwrap_or(&raw)
                    .to_owned()
            } else {
                raw
            };
            crate::quickstart::binary::same_contents(&link, &path).then_some(version)
        })
        .collect();
    matched.sort_by(|a, b| {
        match (
            semver::Version::parse(a).ok(),
            semver::Version::parse(b).ok(),
        ) {
            (Some(va), Some(vb)) => va.cmp(&vb).then_with(|| a.cmp(b)),
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (None, None) => a.cmp(b),
        }
    });
    matched.pop()
}

/// Read the currently linked or copied release/dev version under `<home>/.agentscm/bin/agentscm`.
pub(crate) fn installed_version_in(home: &Path) -> Option<String> {
    let bin_dir = crate::quickstart::binary::bin_dir(home);
    std::fs::read_link(bin_dir.join(crate::quickstart::binary::LINK))
        .ok()
        .and_then(|target| version_from_binary_name(&target))
        .or_else(|| installed_copy_version_in(&bin_dir, crate::quickstart::binary::LINK))
}

/// Write (`Some`) or remove (`None`) one daemon's record; `id` names its Hub binding.
pub(crate) fn record_daemon(id: &str, record: Option<&DaemonRecord>) -> Result<()> {
    let paths = Paths::new()?;
    let path = paths.dir.join(format!("daemon-{id}.json"));
    match record {
        Some(record) => {
            paths.ensure()?;
            write(&path, record)
        }
        None => match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        },
    }
}

/// Claim the right to spawn the daemon for `id` (none within `gap`), creating the private
/// client-service directory the daemon writes to; false when another spawn holds the claim.
pub(crate) fn claim_spawn(id: &str, gap: Duration) -> bool {
    Paths::new().is_ok_and(|paths| paths.ensure().is_ok() && claim_spawn_in(&paths.dir, id, gap))
}

fn claim_spawn_in(dir: &Path, id: &str, gap: Duration) -> bool {
    let marker = dir.join(format!("spawn-{id}"));
    if std::fs::metadata(&marker)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < gap))
    {
        return false;
    }
    write(&marker, &()).is_ok()
}

/// Remove records of daemons that did not exit cleanly and spawn markers older than `gap`;
/// their ids change with each binary, Hub and proxy setting, so they would otherwise pile up.
pub(crate) fn prune_daemon_records(gap: Duration) {
    if let Ok(paths) = Paths::new() {
        prune_daemon_records_in(&paths.dir, agentscm::hub::store::unix_now(), gap);
    }
}

fn prune_daemon_records_in(dir: &Path, now: i64, gap: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let stale = if name.starts_with("daemon-") && name.ends_with(".json") {
            read::<DaemonRecord>(&path)
                .ok()
                .flatten()
                .is_none_or(|saved| now - saved.updated_at > DAEMON_FRESH_SECS)
        } else if name.starts_with("spawn-") {
            std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= gap))
        } else {
            false
        };
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn daemons(paths: &Paths, now: i64) -> Vec<DaemonStatus> {
    let Ok(entries) = std::fs::read_dir(&paths.dir) else {
        return Vec::new();
    };
    let mut daemons: Vec<DaemonStatus> = entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_str()?;
            if !name.starts_with("daemon-") || !name.ends_with(".json") {
                return None;
            }
            let saved: DaemonRecord = read(&path).ok()??;
            (saved.schema == SCHEMA && now - saved.updated_at <= DAEMON_FRESH_SECS).then(|| {
                DaemonStatus {
                    pid: saved.pid,
                    version: saved.version,
                    uptime_secs: u64::try_from(now - saved.started_at).unwrap_or(0),
                    connected_sessions: saved.sessions,
                    owns_journal: saved.owns_journal,
                }
            })
        })
        .collect();
    daemons.sort_by_key(|daemon| daemon.pid);
    daemons
}

/// Read-only lifecycle status; an unknown/corrupt record is never silently replaced.
pub(crate) fn status() -> Result<Status> {
    let paths = Paths::new()?;
    let saved = receipt(&paths)?;
    let running = running(&paths)?;
    let installed_version = installed_version_in(&paths.home);
    let stale_mcp_proxies = installed_version.as_deref().and_then(|installed| {
        crate::client_session::stale_mcp_proxies(&paths.home, &paths.config, installed)
    });
    Ok(Status {
        managed_startup_supported: managed_startup_supported(),
        configured: saved.as_ref().is_some_and(|saved| saved.installed),
        desired_running: saved.as_ref().map(|saved| saved.desired_running),
        running: running.is_some(),
        invoked_version: std::borrow::Cow::Borrowed(env!("AGENTSCM_INSTALL_VERSION")),
        update_pending: running.as_ref().is_some_and(|run| {
            installed_version
                .as_ref()
                .is_some_and(|installed| run.version != *installed)
        }),
        installed_version,
        running_version: running.map(|run| run.version),
        recovery_pending: paths.pending().try_exists()?,
        stale_mcp_proxies,
        auto_update: crate::client_update::load_state(&paths.config).ok(),
        daemons: daemons(&paths, agentscm::hub::store::unix_now()),
        pending_journal_items: crate::client_daemon::pending_journal(&paths.config),
    })
}

fn record_handoff_finish(config: &Path, finish: &Result<Option<SetupOutcome>>) {
    match finish {
        Ok(Some(outcome)) if outcome.changed && outcome.running => {
            crate::client_update::record_result_locked(config, "handoff_complete", None);
        }
        Ok(_) => {
            crate::client_update::record_result_locked(config, "handoff_skipped", None);
        }
        Err(err) => {
            let detail = error_detail(err);
            let label = if detail.contains("previous resident state restored") {
                "handoff_rolled_back"
            } else {
                "handoff_failed"
            };
            crate::client_update::record_result_locked(config, label, Some(&detail));
        }
    }
}

pub(crate) async fn run(command: ServiceCommand) -> Result<()> {
    match command {
        ServiceCommand::Status => {
            println!("{}", serde_json::to_string(&status()?)?);
            return Ok(());
        }
        ServiceCommand::AutoUpdate { command } => {
            let paths = Paths::new()?;
            let enabled = matches!(command, AutoUpdateCommand::On);
            let view = crate::client_update::set_enabled(&paths.config, enabled)?;
            println!("{}", serde_json::to_string(&view)?);
            return Ok(());
        }
        _ => {}
    }
    if !managed_startup_supported() {
        return Err(invalid(
            "managed resident startup is supported on macOS (launchd) and Linux (systemd --user); on Unix run `agentscm client run` in the foreground",
        ));
    }
    let _installer = if matches!(command, ServiceCommand::Start { handoff: true }) {
        crate::quickstart::manifest::acquire_lease_with_timeout(START_WAIT).await?
    } else {
        acquire_lease()?
    };
    match command {
        ServiceCommand::Start { handoff } => {
            if handoff {
                let paths = Paths::new()?;
                let finish: Result<Option<SetupOutcome>> = async {
                    recover(&paths).await?;
                    let Some(saved) = receipt(&paths)? else {
                        return Ok(None);
                    };
                    if !saved.installed || !saved.desired_running {
                        return Ok(None);
                    }
                    let outcome = setup_inner(&std::env::current_exe()?, None, false).await?;
                    Ok(Some(outcome))
                }
                .await;
                if paths.handoff_plist.symlink_metadata().is_ok()
                    && private_file(&paths.handoff_plist, false)
                        .ok()
                        .flatten()
                        .is_some()
                {
                    let _ = remove_file_if_present(&paths.handoff_plist);
                }
                record_handoff_finish(&paths.config, &finish);
                finish?;
            } else {
                setup_inner(&std::env::current_exe()?, Some(true), true).await?;
            }
        }
        ServiceCommand::Stop => {
            let paths = Paths::new()?;
            recover(&paths).await?;
            if let Some(mut saved) = receipt(&paths)? {
                if saved.installed {
                    check_files(&paths, &saved)?;
                }
                // Best effort: the handoff re-checks desired_running, so it must not block recording a stop.
                let _ = cleanup_handoff_agent(&paths);
                if saved.installed && paths.matches_legacy(&saved.label, &saved.plist) {
                    if paths.plist.try_exists()? {
                        return Err(invalid(
                            "an unrecorded resident service file exists; it was not replaced",
                        ));
                    }
                    refuse_unknown_loaded(&paths.label, &paths.plist)?;
                    // Desired state precedes stopping so a restart/login cannot undo an explicit stop.
                    saved.desired_running = false;
                    write(&paths.receipt(), &saved)?;
                    let mut candidate = Receipt {
                        schema: SCHEMA,
                        generation: new_generation()?,
                        executable: saved.executable.clone(),
                        executable_sha256: saved.executable_sha256.clone(),
                        version: saved.version.clone(),
                        plist: paths.plist.clone(),
                        plist_sha256: String::new(),
                        label: paths.label.clone(),
                        installed: true,
                        desired_running: false,
                        env: saved.env.clone(),
                    };
                    candidate.plist_sha256 = sha_hex(plist(&paths, &candidate).as_bytes());
                    apply_handoff(&paths, Some(&saved), &candidate, false).await?;
                } else {
                    // Desired state precedes stopping so a restart/login cannot undo an explicit stop.
                    saved.desired_running = false;
                    write(&paths.receipt(), &saved)?;
                    stop_loaded(&saved.label, &saved.plist, &[&saved])?;
                }
            } else if paths.handoff_plist.symlink_metadata().is_ok() {
                cleanup_handoff_agent(&paths)?;
            }
        }
        ServiceCommand::Status | ServiceCommand::AutoUpdate { .. } => unreachable!(),
    }
    println!("{}", serde_json::to_string(&status()?)?);
    Ok(())
}

/// Caller holds quickstart's lease; retain the stopped preference and all journal/data records.
pub(crate) async fn uninstall() -> Result<()> {
    if !managed_startup_supported() {
        if let Ok(config) = crate::hub_cli::config_dir() {
            crate::client_update::clear_managed_versions_locked(&config)?;
        }
        return Ok(());
    }
    let paths = Paths::new()?;
    uninstall_with(&paths, &manager).await
}

async fn uninstall_with(
    paths: &Paths,
    run_manager: &dyn Fn(&[&str]) -> Result<crate::quickstart::process::Output>,
) -> Result<()> {
    recover(paths).await?;
    let Some(mut saved) = receipt(paths)? else {
        if paths.handoff_plist.symlink_metadata().is_ok() {
            cleanup_handoff_agent_with(paths, run_manager)?;
        }
        crate::client_update::clear_managed_versions_locked(&paths.config)?;
        return Ok(());
    };
    if !saved.installed {
        if saved.plist.try_exists()? {
            check_plist(&saved)?;
            if loaded_with(&saved.label, &saved.plist, &[&saved], run_manager)? {
                return Err(invalid(
                    "an uninstalled resident is still loaded; recovery evidence retained",
                ));
            }
            std::fs::remove_file(&saved.plist)?;
        }
        if paths.handoff_plist.symlink_metadata().is_ok() {
            cleanup_handoff_agent_with(paths, run_manager)?;
        }
        crate::client_update::clear_managed_versions_locked(&paths.config)?;
        return Ok(());
    }
    check_files(paths, &saved)?;
    let _ = cleanup_handoff_agent_with(paths, run_manager); // best effort, see Stop
    saved.desired_running = false;
    write(&paths.receipt(), &saved)?;
    stop_loaded_with(&saved.label, &saved.plist, &[&saved], run_manager)?;
    saved.installed = false;
    write(&paths.receipt(), &saved)?;
    std::fs::remove_file(&saved.plist)?;
    crate::client_update::clear_managed_versions_locked(&paths.config)?;
    // The sidecar remains as an explicit stopped choice, independent of legacy manifest writers.
    Ok(())
}

pub(crate) struct RunGuard {
    paths: Paths,
    generation: String,
    configured: bool,
    _lease: Lease,
}

impl RunGuard {
    /// A stale/disabled generation may not continue remote work after an update or stop.
    pub(crate) fn is_current(&self) -> Result<bool> {
        Ok(match receipt(&self.paths)? {
            Some(saved) => saved.desired_running && saved.generation == self.generation,
            None => !self.configured,
        })
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if read::<Running>(&self.paths.running())
            .ok()
            .flatten()
            .is_some_and(|saved| {
                saved.generation == self.generation && saved.pid == std::process::id()
            })
        {
            let _ = std::fs::remove_file(self.paths.running());
        }
    }
}

/// The explicit `client run` entry holds this guard for its whole deterministic loop.
pub(crate) fn begin_run() -> Result<Option<RunGuard>> {
    if !cfg!(unix) {
        return Err(invalid(
            "the resident needs a Unix host; Windows retains next-call delivery",
        ));
    }
    begin_run_at(Paths::new()?, &std::env::current_exe()?)
}

fn begin_run_at(paths: Paths, program: &Path) -> Result<Option<RunGuard>> {
    paths.ensure()?;
    let saved = receipt(&paths)?;
    if saved.as_ref().is_some_and(|saved| !saved.desired_running) {
        return Ok(None);
    }
    let executable = program.canonicalize()?;
    if let Some(saved) = &saved
        && saved.executable != executable
    {
        return Err(invalid(
            "resident executable differs from the installed generation; run setup to finish the handoff",
        ));
    }
    if let Some(saved) = &saved
        && saved.installed
    {
        check_files(&paths, saved)?;
    }
    let lock =
        private_file(&paths.lock(), true)?.ok_or_else(|| invalid("resident lock unavailable"))?;
    let lease = Lease::try_exclusive(lock).map_err(|error| match error {
        TryLockError::WouldBlock => {
            invalid("another resident already owns this computer's journal")
        }
        TryLockError::Error(error) => error.into(),
    })?;
    let generation = saved.as_ref().map_or_else(
        || {
            sha_hex(
                format!(
                    "{}:{}",
                    std::process::id(),
                    agentscm::hub::store::unix_now()
                )
                .as_bytes(),
            )[..32]
                .to_owned()
        },
        |saved| saved.generation.clone(),
    );
    write(
        &paths.running(),
        &Running {
            schema: SCHEMA,
            generation: generation.clone(),
            executable,
            version: env!("AGENTSCM_INSTALL_VERSION").into(),
            pid: std::process::id(),
        },
    )?;
    Ok(Some(RunGuard {
        paths,
        generation,
        configured: saved.is_some(),
        _lease: lease,
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Fixture {
        _root: tempfile::TempDir,
        paths: Paths,
        executable: PathBuf,
        saved: Receipt,
    }

    impl Fixture {
        fn new(desired_running: bool) -> Self {
            Self::with_legacy(desired_running, false)
        }

        fn with_legacy(desired_running: bool, legacy: bool) -> Self {
            let root = tempfile::tempdir().unwrap();
            let config = root.path().join("config");
            let label = "dev.agentscm.client.fixture".to_owned();
            let legacy_label = "com.counterbranch.agentscm.client.fixture".to_owned();
            let launch_agents = root.path().join("Library/LaunchAgents");
            let paths = Paths {
                home: root.path().to_owned(),
                dir: config.join("agentscm/client-service"),
                plist: launch_agents.join(format!("{label}.plist")),
                label,
                handoff_plist: launch_agents.join("dev.agentscm.client-update.fixture.plist"),
                handoff_label: "dev.agentscm.client-update.fixture".to_owned(),
                legacy_plist: launch_agents.join(format!("{legacy_label}.plist")),
                legacy_label,
                config,
            };
            paths.ensure().unwrap();
            directory(paths.plist.parent().unwrap(), false).unwrap();
            let executable = root.path().join("native-fixture");
            std::fs::write(&executable, b"synthetic native artifact").unwrap();
            let executable = executable.canonicalize().unwrap();
            let active_label = if legacy {
                paths.legacy_label.clone()
            } else {
                paths.label.clone()
            };
            let active_plist = if legacy {
                paths.legacy_plist.clone()
            } else {
                paths.plist.clone()
            };
            let mut saved = Receipt {
                schema: SCHEMA,
                generation: "a".repeat(32),
                executable: executable.clone(),
                executable_sha256: executable_hash(&executable).unwrap(),
                version: "fixture-old".into(),
                plist: active_plist.clone(),
                plist_sha256: String::new(),
                label: active_label,
                installed: true,
                desired_running,
                env: BTreeMap::new(),
            };
            saved.plist_sha256 = sha_hex(plist(&paths, &saved).as_bytes());
            crate::hub_cli::write_private(&active_plist, &plist(&paths, &saved)).unwrap();
            write(&paths.receipt(), &saved).unwrap();
            Self {
                _root: root,
                paths,
                executable,
                saved,
            }
        }
    }

    #[test]
    fn stopped_preference_prevents_launch_without_touching_its_receipt() {
        let fixture = Fixture::new(false);
        let before = std::fs::read(fixture.paths.receipt()).unwrap();
        let receipt = fixture.paths.receipt();
        assert!(
            begin_run_at(fixture.paths, &fixture.executable)
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read(receipt).unwrap(), before);
    }

    #[test]
    fn resident_lock_is_exclusive_and_stopped_or_replaced_generation_ends_eligibility() {
        let fixture = Fixture::new(true);
        let guard = begin_run_at(fixture.paths, &fixture.executable)
            .unwrap()
            .unwrap();
        assert!(guard.is_current().unwrap());
        assert!(matches!(
            Lease::try_exclusive(private_file(&guard.paths.lock(), false).unwrap().unwrap()),
            Err(TryLockError::WouldBlock)
        ));
        let mut saved = fixture.saved;
        saved.desired_running = false;
        write(&guard.paths.receipt(), &saved).unwrap();
        assert!(!guard.is_current().unwrap());
        saved.desired_running = true;
        saved.generation = "b".repeat(32);
        write(&guard.paths.receipt(), &saved).unwrap();
        assert!(!guard.is_current().unwrap());
        let record = guard.paths.running();
        drop(guard);
        assert!(!record.exists());
    }

    #[test]
    fn executable_and_service_file_drift_are_refused_without_deleting_receipts() {
        let fixture = Fixture::new(true);
        std::fs::write(&fixture.executable, b"changed").unwrap();
        assert!(check_files(&fixture.paths, &fixture.saved).is_err());
        assert!(fixture.paths.receipt().exists());
        crate::hub_cli::write_private(&fixture.paths.plist, "changed service").unwrap();
        assert!(check_plist(&fixture.saved).is_err());
        assert!(fixture.paths.plist.exists());
    }

    #[test]
    fn legacy_receipt_and_plist_validate_while_mixed_identities_are_refused() {
        let fixture = Fixture::with_legacy(true, true);
        assert_eq!(
            receipt(&fixture.paths).unwrap(),
            Some(fixture.saved.clone())
        );
        check_files(&fixture.paths, &fixture.saved).unwrap();
        assert!(fixture.paths.legacy_plist.exists());
        assert!(!fixture.paths.plist.exists());

        // Legacy receipt with drifted legacy plist is refused.
        crate::hub_cli::write_private(&fixture.paths.legacy_plist, "tampered").unwrap();
        assert!(check_files(&fixture.paths, &fixture.saved).is_err());

        // Mixed pair (legacy label + current plist) is refused even with a matching plist digest.
        let mut mixed = fixture.saved.clone();
        mixed.plist = fixture.paths.plist.clone();
        mixed.plist_sha256 = sha_hex(plist(&fixture.paths, &mixed).as_bytes());
        assert!(validate(&fixture.paths, &mixed).is_err());

        // Reverse mixed pair (current label + legacy plist) is also refused.
        let mut reverse_mixed = fixture.saved.clone();
        reverse_mixed.label = fixture.paths.label.clone();
        reverse_mixed.plist_sha256 = sha_hex(plist(&fixture.paths, &reverse_mixed).as_bytes());
        assert!(validate(&fixture.paths, &reverse_mixed).is_err());
    }

    #[test]
    fn paths_new_uses_dev_agentscm_prefix_and_recognizes_legacy_prefix() {
        crate::client_config::in_isolated_config_home(|_| {
            let paths = Paths::new().unwrap();
            #[cfg(target_os = "linux")]
            {
                assert!(paths.label.starts_with(SYSTEMD_LABEL_PREFIX));
                assert!(paths.label.ends_with(".service"));
                assert!(paths.legacy_label.starts_with(SYSTEMD_LEGACY_PREFIX));
                assert!(paths.legacy_label.ends_with(".service"));
                assert_eq!(
                    paths.label.strip_prefix(SYSTEMD_LABEL_PREFIX),
                    paths.legacy_label.strip_prefix(SYSTEMD_LEGACY_PREFIX)
                );
                assert!(paths.plist.ends_with(&paths.label));
                assert!(paths.legacy_plist.ends_with(&paths.legacy_label));
            }
            #[cfg(not(target_os = "linux"))]
            {
                assert!(paths.label.starts_with("dev.agentscm.client."));
                assert!(
                    paths
                        .legacy_label
                        .starts_with("com.counterbranch.agentscm.client.")
                );
                assert_eq!(
                    paths.label.strip_prefix("dev.agentscm.client."),
                    paths
                        .legacy_label
                        .strip_prefix("com.counterbranch.agentscm.client.")
                );
                assert!(paths.plist.ends_with(format!("{}.plist", paths.label)));
                assert!(
                    paths
                        .legacy_plist
                        .ends_with(format!("{}.plist", paths.legacy_label))
                );
            }
        });
    }

    #[test]
    fn begin_run_honors_legacy_receipt_and_stopped_preference() {
        let stopped = Fixture::with_legacy(false, true);
        assert!(
            begin_run_at(stopped.paths, &stopped.executable)
                .unwrap()
                .is_none()
        );
        let running = Fixture::with_legacy(true, true);
        let guard = begin_run_at(running.paths, &running.executable)
            .unwrap()
            .unwrap();
        assert!(guard.is_current().unwrap());
    }

    #[test]
    fn cross_identity_handoff_plist_checks_enforce_digests_and_missing_previous_rules() {
        let fixture = Fixture::with_legacy(false, true);
        let mut candidate = fixture.saved.clone();
        candidate.generation = "b".repeat(32);
        candidate.label = fixture.paths.label.clone();
        candidate.plist = fixture.paths.plist.clone();
        candidate.plist_sha256 = sha_hex(plist(&fixture.paths, &candidate).as_bytes());

        // Valid legacy plist on disk, candidate not yet written -> ok.
        assert!(
            !check_optional_plist_digest(&candidate.plist, &[candidate.plist_sha256.as_str()],)
                .unwrap()
        );
        assert!(
            check_optional_plist_digest(
                &fixture.saved.plist,
                &[fixture.saved.plist_sha256.as_str()],
            )
            .unwrap()
        );

        // Candidate plist tampered -> error.
        crate::hub_cli::write_private(&candidate.plist, "tampered candidate").unwrap();
        assert!(
            check_optional_plist_digest(&candidate.plist, &[candidate.plist_sha256.as_str()],)
                .is_err()
        );

        // Candidate plist valid -> ok.
        crate::hub_cli::write_private(&candidate.plist, &plist(&fixture.paths, &candidate))
            .unwrap();
        assert!(
            check_optional_plist_digest(&candidate.plist, &[candidate.plist_sha256.as_str()],)
                .unwrap()
        );
    }

    #[test]
    fn unknown_schema_and_symlinked_or_nonprivate_records_are_preserved_and_refused() {
        let fixture = Fixture::new(false);
        let mut value = serde_json::to_value(&fixture.saved).unwrap();
        value["schema"] = serde_json::json!(2);
        write(&fixture.paths.receipt(), &value).unwrap();
        assert!(receipt(&fixture.paths).is_err());
        assert!(fixture.paths.receipt().exists());
        std::fs::remove_file(fixture.paths.receipt()).unwrap();
        symlink(&fixture.executable, fixture.paths.receipt()).unwrap();
        assert!(receipt(&fixture.paths).is_err());
        assert_eq!(
            std::fs::read(&fixture.executable).unwrap(),
            b"synthetic native artifact"
        );
        std::fs::remove_file(fixture.paths.receipt()).unwrap();
        write(&fixture.paths.receipt(), &fixture.saved).unwrap();
        std::fs::set_permissions(
            fixture.paths.receipt(),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(receipt(&fixture.paths).is_err());
    }

    #[test]
    fn plist_pins_only_native_mode_and_exact_config_without_a_listener_or_secret() {
        let fixture = Fixture::new(true);
        let body = plist(&fixture.paths, &fixture.saved);
        assert!(body.contains("<string>client</string><string>run</string>"));
        assert!(body.contains("<key>SuccessfulExit</key><false/>"));
        assert!(body.contains("<key>XDG_CONFIG_HOME</key>"));
        for forbidden in [
            "--front-door",
            "--resume",
            "token",
            "hub</string>",
            "socket",
            "AWS_",
            "PATH</key>",
        ] {
            assert!(!body.contains(forbidden), "{forbidden}");
        }
    }

    #[test]
    fn ordinary_binary_setup_cannot_overwrite_a_dev_executable_pinned_by_a_receipt() {
        crate::client_config::in_isolated_config_home(|config| {
            let paths = Paths::new().unwrap();
            paths.ensure().unwrap();
            let bin = config.join("test-bin");
            directory(&bin, true).unwrap();
            let version = "0.0.0+fixture";
            let executable = bin.join(format!("agentscm-{version}"));
            std::fs::write(&executable, b"previous resident").unwrap();
            let executable = executable.canonicalize().unwrap();
            let mut saved = Receipt {
                schema: SCHEMA,
                generation: "c".repeat(32),
                executable: executable.clone(),
                executable_sha256: executable_hash(&executable).unwrap(),
                version: version.into(),
                plist: paths.plist.clone(),
                plist_sha256: String::new(),
                label: paths.label.clone(),
                installed: true,
                desired_running: false,
                env: BTreeMap::new(),
            };
            saved.plist_sha256 = sha_hex(plist(&paths, &saved).as_bytes());
            write(&paths.receipt(), &saved).unwrap();
            let replacement = config.join("replacement");
            std::fs::write(&replacement, b"different resident").unwrap();
            assert!(crate::quickstart::binary::install(&bin, &replacement, version).is_err());
            assert_eq!(std::fs::read(executable).unwrap(), b"previous resident");
        });
    }

    #[test]
    fn handoff_plist_xml_uses_run_at_load_without_keep_alive() {
        let fixture = Fixture::new(true);
        let body = handoff_service_file(&fixture.paths, &fixture.executable, &BTreeMap::new());
        assert!(body.contains(&format!(
            "<key>Label</key><string>{}</string>",
            xml(&fixture.paths.handoff_label)
        )));
        assert!(body.contains("<string>client</string><string>service</string><string>start</string><string>--handoff</string>"));
        assert!(body.contains("<key>RunAtLoad</key><true/>"));
        assert!(body.contains("<key>KeepAlive</key><false/>"));
        assert!(!body.contains("<key>SuccessfulExit</key>"));
        for forbidden in [
            "--front-door",
            "--resume",
            "token",
            "hub</string>",
            "socket",
        ] {
            assert!(!body.contains(forbidden), "{forbidden}");
        }
    }
}

#[cfg(all(test, unix))]
#[path = "client_service_test.rs"]
mod race_tests;
