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
    /// In-memory live-worktree lexical/BM25 discovery index cache (#1154).
    discovery: crate::discovery_slice::DiscoveryCache,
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
            discovery: crate::discovery_slice::DiscoveryCache::new(),
        })
    }

    /// Serve an in-memory live-worktree lexical/BM25 surgical discovery slice (`<50ms` p95,
    /// `<=400` tokens, user-turn suffix only).
    #[allow(dead_code)]
    pub(crate) fn discovery_slice(&self, worktree: &Path, prompt: &str) -> Option<String> {
        self.discovery
            .slice_for_prompt(worktree, prompt, crate::discovery_slice::SLICE_BUDGET)
    }

    /// Incrementally refresh a single edited path in the daemon's in-memory discovery cache.
    #[allow(dead_code)]
    pub(crate) fn invalidate_discovery_path(&self, worktree: &Path, rel_path: &str) {
        self.discovery.invalidate_path(worktree, rel_path);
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
    #[cfg(unix)]
    {
        let mut command = std::process::Command::new(exe);
        command
            .current_dir(&home)
            .args(["--no-telemetry", "client", "run", "--on-demand", hub])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let _ = command.spawn();
    }
    // `std::process::Command::spawn` on Windows passes `bInheritHandles = TRUE`, so a detached
    // daemon would inherit the hook's piped stdout/stderr and block the host until `IDLE` expires.
    #[cfg(windows)]
    spawn_detached_windows(&exe, &home, hub);
}

#[cfg(any(windows, test))]
fn windows_daemon_command_line(exe: &[u16], hub: &str) -> Option<Vec<u16>> {
    if exe.is_empty()
        || exe.contains(&0)
        || exe.contains(&(b'"' as u16))
        || exe.last() == Some(&(b'\\' as u16))
        || hub.is_empty()
        || hub
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\\' | '\0'))
    {
        return None;
    }
    let mut cmd = Vec::with_capacity(exe.len() + hub.len() + 64);
    cmd.push(b'"' as u16);
    cmd.extend_from_slice(exe);
    cmd.push(b'"' as u16);
    cmd.extend(" --no-telemetry client run --on-demand \"".encode_utf16());
    cmd.extend(hub.encode_utf16());
    cmd.push(b'"' as u16);
    cmd.push(0);
    Some(cmd)
}

#[cfg(any(windows, test))]
fn windows_cwd_wide(home: &[u16]) -> Option<Vec<u16>> {
    if home.is_empty() || home.contains(&0) {
        return None;
    }
    // `CreateProcessW` rejects verbatim `\\?\` paths in `lpCurrentDirectory`.
    const VERBATIM_UNC: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    // Stripping the prefix turns on Win32 normalization, so strip it only when that cannot change
    // the directory: otherwise skip the best-effort spawn (the hook still sends directly).
    let mut out = if let Some(unc) = home.strip_prefix(&VERBATIM_UNC) {
        let root = unc.strip_suffix(&[b'\\' as u16]).unwrap_or(unc);
        let mut parts = root.split(|&c| c == b'\\' as u16);
        let (server, share) = (parts.next(), parts.next());
        if server.is_none_or(<[u16]>::is_empty)
            || share.is_none_or(<[u16]>::is_empty)
            || !normalization_safe(unc)
        {
            return None;
        }
        let mut wide = Vec::with_capacity(2 + unc.len() + 1);
        wide.extend_from_slice(&[b'\\' as u16, b'\\' as u16]);
        wide.extend_from_slice(unc);
        wide
    } else if let Some(rest) = home.strip_prefix(&VERBATIM) {
        if rest.len() < 3
            || !u8::try_from(rest[0]).is_ok_and(|c| c.is_ascii_alphabetic())
            || rest[1] != b':' as u16
            || rest[2] != b'\\' as u16
            || !normalization_safe(&rest[3..])
        {
            return None;
        }
        rest.to_vec()
    } else {
        home.to_vec()
    };
    out.push(0);
    Some(out)
}

/// Whether Win32 normalization leaves these `\`-separated components unchanged: no `/` (a
/// literal in verbatim paths), no empty, `.` or `..` component, and none ending in `.` or a
/// space (normalization trims those). One trailing `\` is allowed.
#[cfg(any(windows, test))]
fn normalization_safe(path: &[u16]) -> bool {
    let path = path.strip_suffix(&[b'\\' as u16]).unwrap_or(path);
    !path.contains(&(b'/' as u16))
        && (path.is_empty()
            || path.split(|&c| c == b'\\' as u16).all(|part| {
                !part.is_empty()
                    && part != [b'.' as u16]
                    && part != [b'.' as u16, b'.' as u16]
                    && !matches!(part.last(), Some(&c) if c == b'.' as u16 || c == b' ' as u16)
            }))
}

#[cfg(windows)]
fn spawn_detached_windows(exe: &Path, home: &Path, hub: &str) {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: *mut c_void,
        h_std_output: *mut c_void,
        h_std_error: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: *mut c_void,
        h_thread: *mut c_void,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateProcessW(
            lp_application_name: *const u16,
            lp_command_line: *mut u16,
            lp_process_attributes: *const c_void,
            lp_thread_attributes: *const c_void,
            b_inherit_handles: i32,
            dw_creation_flags: u32,
            lp_environment: *const c_void,
            lp_current_directory: *const u16,
            lp_startup_info: *const StartupInfoW,
            lp_process_information: *mut ProcessInformation,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetFullPathNameW(
            lp_file_name: *const u16,
            n_buffer_length: u32,
            lp_buffer: *mut u16,
            lp_file_part: *mut *mut u16,
        ) -> u32;
    }

    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    let exe_wide: Vec<u16> = exe.as_os_str().encode_wide().collect();
    let Some(cmd_template) = windows_daemon_command_line(&exe_wide, hub) else {
        return;
    };
    let mut app = exe_wide;
    app.push(0);
    let home_wide: Vec<u16> = home.as_os_str().encode_wide().collect();
    let Some(cwd) = windows_cwd_wide(&home_wide) else {
        return;
    };
    // A stripped verbatim prefix must still resolve to the same directory (as std checks).
    if cwd[..cwd.len() - 1] != home_wide[..] {
        let mut full = vec![0u16; cwd.len() + 1];
        // SAFETY: `cwd` is NUL-terminated and `full` has `full.len()` writable u16s.
        let written = unsafe {
            GetFullPathNameW(
                cwd.as_ptr(),
                u32::try_from(full.len()).unwrap_or(0),
                full.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        if usize::try_from(written).ok() != Some(cwd.len() - 1) || full[..cwd.len()] != cwd[..] {
            return;
        }
    }
    let mut startup: StartupInfoW = unsafe { std::mem::zeroed() };
    startup.cb = u32::try_from(size_of::<StartupInfoW>()).unwrap_or(0);
    // DETACHED_PROCESS (no console), first with CREATE_BREAKAWAY_FROM_JOB so a host's
    // kill-on-close job cannot end it; a job that forbids breakaway refuses that, so retry.
    for flags in [0x0100_0008, 0x0000_0008] {
        let mut cmd = cmd_template.clone();
        let mut info: ProcessInformation = unsafe { std::mem::zeroed() };
        // SAFETY: `app`, `cmd`, and `cwd` are NUL-terminated UTF-16 buffers alive for the call,
        // `b_inherit_handles` is FALSE (0) so no caller pipe or file handle leaks into the
        // detached daemon, and returned process/thread handles are closed immediately on success.
        let ok = unsafe {
            CreateProcessW(
                app.as_ptr(),
                cmd.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                flags | CREATE_UNICODE_ENVIRONMENT,
                ptr::null(),
                cwd.as_ptr(),
                &startup,
                &mut info,
            )
        };
        if ok != 0 {
            unsafe {
                CloseHandle(info.h_process);
                CloseHandle(info.h_thread);
            }
            break;
        }
    }
}

#[cfg(test)]
#[path = "client_daemon_test.rs"]
mod tests;
