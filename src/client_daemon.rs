//! The on-demand per-user daemon (`client run --on-demand <hub>`), on Unix and Windows.
//!
//! Hooks spawn it detached when no relay answers. It hosts the same-user hook relay for one
//! Hub binding, exits after `IDLE` without hooks, and drains then exits once its binary, version
//! or binding changes so the next hook starts the new one. Hooks always keep direct HTTPS.
use std::path::Path;
use std::time::{Duration, Instant};

use agentscm::hook_relay::{Activity, Address, Relay};
use agentscm::{Error, Result};

pub(crate) const IDLE: Duration = Duration::from_secs(10 * 60);
pub(crate) const TICK: Duration = Duration::from_secs(2);
/// A standby (MCP or another daemon owns the socket) leaves after this.
const STANDBY: Duration = Duration::from_secs(10);
const STATUS_EVERY: Duration = Duration::from_secs(30);
/// One spawn per binding per this gap, so a burst of hooks starts one daemon.
const SPAWN_GAP: Duration = Duration::from_secs(10);

/// `pending` counts the journal this daemon owns (`Some(0)` when it owns none); `None` means
/// unreadable, so the daemon stays rather than abandon retained reports.
pub(crate) fn idle_exit(owner: bool, idle_for: Duration, pending: Option<usize>) -> bool {
    (!owner && idle_for >= STANDBY) || (idle_for >= IDLE && pending == Some(0))
}

/// Exit once the binding or binary this daemon serves is no longer what hooks would reach.
pub(crate) fn superseded(key: &str, current: Option<&str>, installed: Option<&str>) -> bool {
    current != Some(key)
        || installed.is_some_and(|installed| installed != env!("AGENTSCM_INSTALL_VERSION"))
}

pub(crate) struct Daemon {
    config: std::path::PathBuf,
    hub: String,
    address: Address,
    relay: Relay,
    activity: std::sync::Arc<Activity>,
    started_at: i64,
    written: Option<(Instant, usize, bool)>,
    /// The installed version and the bin directory's mtime when read. Reading it compares
    /// binaries on Windows, so it is reread only when that directory changes (an update writes
    /// into it) or every `STATUS_EVERY`.
    installed: Option<(Instant, Option<std::time::SystemTime>, Option<String>)>,
}

impl Daemon {
    pub(crate) fn start(config: &Path, hub: &str) -> Result<Self> {
        let address = Address::new(config, hub)
            .map_err(|_| Error::Invalid("the daemon's Hub binding is unavailable".into()))?;
        crate::client_service::prune_daemon_records(SPAWN_GAP);
        let relay = Relay::spawn(address.clone());
        Ok(Self {
            config: config.to_owned(),
            hub: hub.to_owned(),
            activity: relay.activity(),
            address,
            relay,
            started_at: agentscm::hub::store::unix_now(),
            written: None,
            installed: None,
        })
    }

    /// Whether this daemon owns the relay socket (a standby only waits to leave).
    pub(crate) fn owner(&self) -> bool {
        self.activity.owner()
    }

    fn id(&self) -> String {
        self.address.key()[..16].to_owned()
    }

    /// One tick: refresh status and say whether to stop.
    pub(crate) fn tick(&mut self, pending: Option<usize>, owns_journal: bool) -> bool {
        let current = Address::new(&self.config, &self.hub).ok();
        let home = crate::client_update::home_dir();
        let changed = home.as_ref().and_then(|home| {
            std::fs::metadata(crate::quickstart::binary::bin_dir(home))
                .and_then(|metadata| metadata.modified())
                .ok()
        });
        if self
            .installed
            .as_ref()
            .is_none_or(|(at, seen, _)| at.elapsed() >= STATUS_EVERY || *seen != changed)
        {
            let installed = home
                .as_ref()
                .and_then(|home| crate::client_service::installed_version_in(home));
            self.installed = Some((Instant::now(), changed, installed));
        }
        let installed = self
            .installed
            .as_ref()
            .and_then(|(_, _, version)| version.as_deref());
        if !self.config.exists()
            || superseded(
                self.address.key(),
                current.as_ref().map(Address::key),
                installed,
            )
        {
            return true;
        }
        let sessions = self.activity.sessions(IDLE);
        // Only the socket owner reports: a standby shares its id and would hide it.
        if self.activity.owner()
            && self.written.is_none_or(|(at, seen, owned)| {
                at.elapsed() >= STATUS_EVERY || seen != sessions || owned != owns_journal
            })
        {
            let record = crate::client_service::DaemonRecord {
                schema: crate::client_service::SCHEMA,
                pid: std::process::id(),
                version: env!("AGENTSCM_INSTALL_VERSION").into(),
                started_at: self.started_at,
                updated_at: agentscm::hub::store::unix_now(),
                sessions,
                owns_journal,
            };
            // ponytail: status is advisory; a failed write only hides this daemon from status.
            let _ = crate::client_service::record_daemon(&self.id(), Some(&record));
            self.written = Some((Instant::now(), sessions, owns_journal));
        }
        idle_exit(self.activity.owner(), self.activity.idle_for(), pending)
    }

    pub(crate) async fn stop(self) {
        let id = self.id();
        // Written only while owner; an accept failure may since have cleared ownership.
        let written = self.written.is_some();
        self.relay.drain().await;
        if written {
            let _ = crate::client_service::record_daemon(&id, None);
        }
    }
}

/// Reports a retry can still deliver; `None` when the journal cannot be read. Stalled
/// (unreadable) records are excluded: no retry clears them, so they must not pin the daemon.
pub(crate) fn pending_journal(config: &Path) -> Option<usize> {
    if !cfg!(unix) {
        return None; // Windows keeps no journal.
    }
    let journal = crate::client_journal::inspect(config).ok()?;
    Some(
        journal
            .records
            .iter()
            .filter(|record| !record.payload["disposition"].is_string())
            .count(),
    )
}

/// Spawn the daemon detached, best effort, only from the managed install: a development or
/// test binary never leaves a daemon behind. The caller still sends this hook directly.
pub(crate) fn spawn(address: &Address, hub: &str) {
    let (Some(home), Ok(exe)) = (crate::client_update::home_dir(), std::env::current_exe()) else {
        return;
    };
    if !crate::client_update::is_managed_install_exe(&home, &exe) {
        return;
    }
    let key = address.key();
    // Throttle first: the version read below compares binaries on Windows.
    if !crate::client_service::claim_spawn(&key[..16], SPAWN_GAP) {
        return;
    }
    // A daemon from a binary that is no longer the installed one exits on its first tick.
    let installed = crate::client_service::installed_version_in(&home);
    if superseded(key, Some(key), installed.as_deref()) {
        return;
    }
    let mut command = std::process::Command::new(exe);
    command
        // Windows locks a process's cwd: never pin the hook's checkout or the config tree.
        .current_dir(&home)
        .args(["--no-telemetry", "client", "run", "--on-demand", hub])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(unix)]
    let _ = command.spawn();
    // DETACHED_PROCESS (no console), first with CREATE_BREAKAWAY_FROM_JOB so a host's
    // kill-on-close job cannot end it; a job that forbids breakaway refuses that, so retry.
    #[cfg(windows)]
    for flags in [0x0100_0008, 0x0000_0008] {
        std::os::windows::process::CommandExt::creation_flags(&mut command, flags);
        if command.spawn().is_ok() {
            break;
        }
    }
}

#[cfg(test)]
#[path = "client_daemon_test.rs"]
mod tests;
