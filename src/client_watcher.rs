//! Bounded, non-blocking Git index/worktree dark-edit watcher for Sentinel.
//!
//! Periodically inspects connected repositories for dirty paths when no active AgentSCM
//! session covers that checkout. Never reads or emits file contents, never acquires Git
//! index locks (`GIT_OPTIONAL_LOCKS=0`), excludes `.gitignore`d files, `.env*`, and
//! secret-like paths, and fails open on any I/O or subprocess error.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentscm::hub::store::unix_now;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::client_config::Connection;
use crate::client_control::{UnmonitoredRepo, UnmonitoredSink};
use crate::client_session::{self, HostIdentity, HostObservation, SessionContext};

pub(crate) const SCAN_INTERVAL: Duration = Duration::from_secs(15);
pub(crate) const GIT_STATUS_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const MAX_GIT_OUTPUT_BYTES: usize = 256 * 1024;
pub(crate) const MAX_REPOS_PER_SCAN: usize = 64;
pub(crate) const MAX_DIRTY_PATHS_PER_REPO: usize = 32;
const MAX_PATH_CHARS: usize = 256;
const MAX_BRANCH_CHARS: usize = 128;
pub(crate) const ACTIVE_SESSION_STALE_SECS: i64 = 30 * 60;
const FUTURE_CLOCK_SKEW_SECS: i64 = 60;

/// Whether a repository-relative path must be withheld from dark-edit reporting.
pub(crate) fn is_excluded_path(path: &str) -> bool {
    if agentscm::secret_files::is_secret_path(path, false) {
        return true;
    }
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return true;
    }
    if trimmed
        .split(['/', '\\'])
        .any(|component| component.eq_ignore_ascii_case(".git"))
    {
        return true;
    }
    let name = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    name.starts_with(".env")
}

fn sanitize_text(text: &str, max_chars: usize) -> String {
    text.chars()
        .take(max_chars)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .into()
}

fn parse_branch_header(header: &str) -> Option<String> {
    let rest = header.strip_prefix("## ")?.trim();
    if rest.is_empty() || rest.starts_with("HEAD (no branch)") {
        return None;
    }
    let rest = rest
        .strip_prefix("No commits yet on ")
        .or_else(|| rest.strip_prefix("Initial commit on "))
        .unwrap_or(rest);
    let name = rest.split("...").next().unwrap_or(rest);
    let name = name.split(" [").next().unwrap_or(name);
    let clean = sanitize_text(name, MAX_BRANCH_CHARS);
    (!clean.is_empty()).then_some(clean)
}

/// Parses `git status --porcelain=v1 -z --branch` output into `(branch, dirty_paths)`.
/// When `truncated` is true, any trailing incomplete record after the last NUL is dropped.
pub(crate) fn parse_porcelain_z(bytes: &[u8], truncated: bool) -> (Option<String>, Vec<String>) {
    let slice = if truncated {
        match bytes.iter().rposition(|&b| b == 0) {
            Some(pos) => &bytes[..=pos],
            None => return (None, Vec::new()),
        }
    } else {
        bytes
    };
    let mut records = slice
        .split(|&b| b == 0)
        .filter(|r| !r.is_empty())
        .peekable();
    let branch = if let Some(first) = records.peek()
        && first.starts_with(b"## ")
    {
        let header = records.next().unwrap_or_default();
        parse_branch_header(&String::from_utf8_lossy(header))
    } else {
        None
    };

    let mut dirty_paths = Vec::new();
    while let Some(record) = records.next() {
        if record.len() < 4 || record[2] != b' ' {
            continue;
        }
        let x = record[0];
        let y = record[1];
        let has_old_path = matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C');
        let old_path = if has_old_path {
            // A truncated rename/copy record missing its old path must be dropped so
            // secret-path withholding on the source path can never be bypassed.
            let Some(old) = records.next() else {
                continue;
            };
            Some(old)
        } else {
            None
        };
        // Ignore `.gitignore`d entries defensively even though `--ignored=no` is passed.
        if x == b'!' && y == b'!' {
            continue;
        }
        let path_str = String::from_utf8_lossy(&record[3..]);
        if is_excluded_path(&path_str) {
            continue;
        }
        if let Some(old_bytes) = old_path {
            let old_str = String::from_utf8_lossy(old_bytes);
            if is_excluded_path(&old_str) {
                continue;
            }
            let clean_old = sanitize_text(&old_str, MAX_PATH_CHARS);
            if clean_old.is_empty() || is_excluded_path(&clean_old) {
                continue;
            }
        }
        let clean = sanitize_text(&path_str, MAX_PATH_CHARS);
        if clean.is_empty() || is_excluded_path(&clean) {
            continue;
        }
        if !dirty_paths.contains(&clean) {
            dirty_paths.push(clean);
            if dirty_paths.len() >= MAX_DIRTY_PATHS_PER_REPO {
                break;
            }
        }
    }
    (branch, dirty_paths)
}

struct GitOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

fn collect_bounded(mut stdout: std::process::ChildStdout) -> std::io::Result<GitOutput> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        let read = stdout.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let remaining = MAX_GIT_OUTPUT_BYTES.saturating_sub(bytes.len());
        bytes.extend_from_slice(&buffer[..read.min(remaining)]);
        if read > remaining {
            truncated = true;
        }
    }
    Ok(GitOutput { bytes, truncated })
}

/// Runs read-only `git status` on `root` with strict byte and wall-clock bounds.
/// Returns `None` on any error, symlinked root/gitdir, or timeout (fail open).
pub(crate) fn git_dirty_snapshot(
    root: &Path,
    timeout: Duration,
) -> Option<(Option<String>, Vec<String>)> {
    if !std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let dot_git = root.join(".git");
    if !std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_dir() || m.is_file()) {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.quotepath=false",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=normal",
        "--ignored=no",
        "--branch",
    ])
    .current_dir(root)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .env("LC_ALL", "C")
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_OPTIONAL_LOCKS", "0")
    .env("GIT_NO_LAZY_FETCH", "1")
    .env_remove("GIT_DIR")
    .env_remove("GIT_WORK_TREE")
    .env_remove("GIT_COMMON_DIR")
    .env_remove("GIT_INDEX_FILE");
    if let Some(parent) = root.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(collect_bounded(stdout));
    });
    let deadline = Instant::now() + timeout;
    let abandon = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let output = match receiver.recv_timeout(timeout) {
        Ok(Ok(output)) => output,
        Ok(Err(_)) | Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
            abandon(&mut child);
            return None;
        }
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(None) | Err(_) => {
                abandon(&mut child);
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    Some(parse_porcelain_z(&output.bytes, output.truncated))
}

fn is_fresh(observed_at: i64, now: i64) -> bool {
    observed_at > 0
        && observed_at <= now.saturating_add(FUTURE_CLOCK_SKEW_SECS)
        && now.saturating_sub(observed_at) <= ACTIVE_SESSION_STALE_SECS
}

fn session_covers_connection<'a>(
    context: &'a SessionContext,
    connection: &Connection,
    now: i64,
    observe_host: &impl Fn(&HostIdentity) -> HostObservation,
    host_cache: &mut HashMap<(u32, &'a str), HostObservation>,
) -> bool {
    if context.root != connection.root
        || context.hub != connection.hub
        || !context.repo.eq_ignore_ascii_case(&connection.repo)
    {
        return false;
    }
    if context.terminal
        || context.revoked
        || context.explicit_end_requested
        || context.exit_observed_at.is_some()
    {
        return false;
    }
    match context.host.as_ref().or(context.registration_host.as_ref()) {
        Some(host) => {
            let obs = *host_cache
                .entry((host.pid, host.started.as_str()))
                .or_insert_with(|| observe_host(host));
            match obs {
                HostObservation::Same => true,
                HostObservation::Exited => false,
                HostObservation::Unknown => is_fresh(context.observed_at, now),
            }
        }
        None => is_fresh(context.observed_at, now),
    }
}

/// Scans connected repositories and returns those with unmonitored dirty paths.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn scan_connections_with(
    connections: &[Connection],
    contexts: &[SessionContext],
    now: i64,
    timeout: Duration,
    observe_host: impl Fn(&HostIdentity) -> HostObservation,
) -> Vec<UnmonitoredRepo> {
    scan_connections_with_stop(
        connections,
        contexts,
        now,
        timeout,
        observe_host,
        &AtomicBool::new(false),
    )
}

pub(crate) fn scan_connections_with_stop(
    connections: &[Connection],
    contexts: &[SessionContext],
    now: i64,
    timeout: Duration,
    observe_host: impl Fn(&HostIdentity) -> HostObservation,
    stopped: &AtomicBool,
) -> Vec<UnmonitoredRepo> {
    let mut found = Vec::new();
    let mut host_cache: HashMap<(u32, &str), HostObservation> = HashMap::new();
    for connection in connections.iter().take(MAX_REPOS_PER_SCAN) {
        if stopped.load(Ordering::Acquire) {
            break;
        }
        if contexts.iter().any(|ctx| {
            session_covers_connection(ctx, connection, now, &observe_host, &mut host_cache)
        }) {
            continue;
        }
        let Some((branch, dirty_paths)) = git_dirty_snapshot(&connection.root, timeout) else {
            continue;
        };
        if dirty_paths.is_empty() {
            continue;
        }
        found.push(UnmonitoredRepo {
            root: connection.root.clone(),
            repository: connection.repo.clone(),
            branch,
            dirty_paths,
        });
    }
    found
}

/// Performs one bounded fail-open scan using the user's saved connections and local sessions.
fn scan_once_with_stop(config_dir: &Path, stopped: &AtomicBool) -> Vec<UnmonitoredRepo> {
    if stopped.load(Ordering::Acquire) {
        return Vec::new();
    }
    let Ok(connections) = crate::client_config::load() else {
        return Vec::new();
    };
    if connections.is_empty() || stopped.load(Ordering::Acquire) {
        return Vec::new();
    }
    let Ok(scan) = client_session::contexts(config_dir) else {
        return Vec::new();
    };
    scan_connections_with_stop(
        &connections,
        &scan.contexts,
        unix_now(),
        GIT_STATUS_TIMEOUT,
        client_session::observe_host,
        stopped,
    )
}

struct WatcherGate {
    state: Mutex<(bool, u64)>,
    sink: UnmonitoredSink,
}

impl WatcherGate {
    fn new(sink: UnmonitoredSink) -> Self {
        Self {
            state: Mutex::new((true, 0)),
            sink,
        }
    }

    fn begin_scan(&self) -> Option<u64> {
        let guard = self.state.lock().ok()?;
        guard.0.then_some(guard.1)
    }

    fn finish_scan(&self, generation: u64, repos: Vec<UnmonitoredRepo>) {
        if let Ok(guard) = self.state.lock()
            && guard.0
            && guard.1 == generation
        {
            self.sink.update(repos);
        }
    }

    fn set_enabled(&self, enabled: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.0 = enabled;
            guard.1 = guard.1.wrapping_add(1);
            if !enabled {
                self.sink.update(Vec::new());
            }
        }
    }

    fn is_enabled(&self) -> bool {
        self.state.lock().map(|g| g.0).unwrap_or(false)
    }
}

/// Background resident task that refreshes Sentinel's unmonitored-activity state.
pub(crate) struct Watcher {
    gate: Arc<WatcherGate>,
    wake: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    stop: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Watcher {
    pub(crate) fn spawn(config_dir: PathBuf, sink: UnmonitoredSink) -> Self {
        Self::spawn_with_interval(config_dir, sink, SCAN_INTERVAL)
    }

    pub(crate) fn spawn_with_interval(
        config_dir: PathBuf,
        sink: UnmonitoredSink,
        interval: Duration,
    ) -> Self {
        let gate = Arc::new(WatcherGate::new(sink));
        let wake = Arc::new(Notify::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(Notify::new());
        let task = tokio::spawn(run_loop(
            config_dir,
            gate.clone(),
            wake.clone(),
            stopped.clone(),
            stop.clone(),
            interval,
        ));
        Self {
            gate,
            wake,
            stopped,
            stop,
            task,
        }
    }

    /// Enables or disables background dark-edit scanning. Disabling clears current entries.
    #[allow(dead_code)] // Used by tests and upcoming Sentinel controls (#546-S3/#546-S4).
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.gate.set_enabled(enabled);
        self.wake.notify_one();
    }

    #[allow(dead_code)]
    pub(crate) fn is_enabled(&self) -> bool {
        self.gate.is_enabled()
    }

    pub(crate) async fn stop(mut self) {
        self.stopped.store(true, Ordering::Release);
        self.stop.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut self.task).await;
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.stop.notify_one();
        self.task.abort();
    }
}

async fn run_loop(
    config_dir: PathBuf,
    gate: Arc<WatcherGate>,
    wake: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    stop: Arc<Notify>,
    interval: Duration,
) {
    loop {
        if stopped.load(Ordering::Acquire) {
            return;
        }
        if let Some(generation) = gate.begin_scan() {
            let dir = config_dir.clone();
            let stop_flag = stopped.clone();
            if let Ok(repos) =
                tokio::task::spawn_blocking(move || scan_once_with_stop(&dir, &stop_flag)).await
                && !stopped.load(Ordering::Acquire)
            {
                gate.finish_scan(generation, repos);
            }
        }
        if stopped.load(Ordering::Acquire) {
            return;
        }
        tokio::select! {
            biased;
            () = stop.notified() => return,
            () = wake.notified() => {},
            () = tokio::time::sleep(interval) => {},
        }
    }
}

#[cfg(test)]
#[path = "client_watcher_test.rs"]
mod tests;
