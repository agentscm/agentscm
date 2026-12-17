//! User-scoped authenticated local IPC and aggregated Sentinel health state.
//! Keyed per `(version, BUILD_COMMIT, config_dir, exe)` so 0..N Hubs share one listener
//! without ever exposing Hub tokens or credential paths over IPC.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscm::{Error, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;

use crate::client_setup::Agent;
use crate::client_status::{BindingState, Health, Snapshot};
use crate::client_update::ManualAttention;

const REQUEST_LIMIT: usize = 64 * 1024;
const KEY_BYTES: usize = 64;

fn unavailable() -> io::Error {
    io::Error::other("sentinel control IPC unavailable")
}

fn require(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(unavailable()) }
}

fn sanitize(text: &str) -> String {
    text.chars()
        .take(256)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .into()
}

pub(crate) fn build_slot(version: &str, commit: &str, config_dir: &Path, exe: &Path) -> String {
    let cfg = crate::client_config::resolved(config_dir).unwrap_or_else(|| config_dir.into());
    let bin = crate::client_config::resolved(exe).unwrap_or_else(|| exe.into());
    let mut h = Sha256::new();
    for p in [
        b"agentscm-client-control-v1".as_slice(),
        version.as_bytes(),
        commit.as_bytes(),
        cfg.as_os_str().as_encoded_bytes(),
        bin.as_os_str().as_encoded_bytes(),
    ] {
        h.update((p.len() as u64).to_be_bytes());
        h.update(p);
    }
    if let Ok(m) = std::fs::metadata(&bin) {
        let ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        h.update([1_u8]);
        h.update(m.len().to_be_bytes());
        h.update(ns.to_be_bytes());
    }
    agentscm::store::hex_encode(&h.finalize())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ControlAddress {
    slot: String,
    config_dir: PathBuf,
    key_path: PathBuf,
    #[cfg(unix)]
    directory: PathBuf,
}

impl ControlAddress {
    pub(crate) fn for_config(config_dir: &Path) -> Result<Self> {
        Ok(Self::for_config_and_exe(
            config_dir,
            &std::env::current_exe()?,
        ))
    }

    pub(crate) fn for_config_and_exe(config_dir: &Path, exe: &Path) -> Self {
        let slot = build_slot(
            env!("CARGO_PKG_VERSION"),
            agentscm::BUILD_COMMIT,
            config_dir,
            exe,
        );
        let key_path = config_dir
            .join("agentscm/client-service")
            .join(format!("control-{}.key", &slot[..32]));
        Self {
            slot,
            config_dir: config_dir.to_path_buf(),
            key_path,
            #[cfg(unix)]
            directory: transport::directory(),
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_socket_dir(mut self, directory: PathBuf) -> Self {
        self.directory = directory;
        self
    }

    #[allow(dead_code)] // Used by tests and #546-S3/#546-S4.
    pub(crate) fn slot(&self) -> &str {
        &self.slot
    }

    #[allow(dead_code)] // Used by tests to verify 0600 key ACL enforcement.
    pub(crate) fn key_path(&self) -> &Path {
        &self.key_path
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TrafficLight {
    Protected,
    ActionNeeded,
    UnmonitoredActivity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HarnessHealth {
    pub(crate) agent: String,
    pub(crate) label: String,
    pub(crate) installed: bool,
    pub(crate) user_scope_installed: bool,
    pub(crate) configured_in_connections: bool,
    pub(crate) wired: bool,
    pub(crate) helper_issues: Vec<String>,
    pub(crate) manual_attention: Vec<ManualAttention>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnmonitoredRepo {
    pub(crate) root: PathBuf,
    pub(crate) repository: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) branch: Option<String>,
    pub(crate) dirty_paths: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SentinelState {
    pub(crate) version: u8,
    pub(crate) generated_at: i64,
    pub(crate) traffic_light: TrafficLight,
    pub(crate) hub_checked: bool,
    pub(crate) connection_count: usize,
    pub(crate) snapshot: Snapshot,
    pub(crate) service: Option<crate::client_service::Status>,
    pub(crate) service_error: Option<String>,
    pub(crate) harnesses: Vec<HarnessHealth>,
    pub(crate) manual_attention: Vec<ManualAttention>,
    pub(crate) action_reasons: Vec<String>,
    pub(crate) unmonitored_activity: Vec<UnmonitoredRepo>,
    pub(crate) snoozed_until: Option<i64>,
    pub(crate) snoozed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Ping,
    GetSentinelState {
        #[serde(default)]
        check_hub: bool,
    },
    SetAutoUpdate {
        enabled: bool,
    },
    Snooze {
        minutes: u32,
    },
    PopupMenu,
    ConnectUri {
        uri: String,
        #[serde(default)]
        confirmed: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Response {
    Pong {
        version: String,
        commit: String,
        pid: u32,
    },
    SentinelState(Box<SentinelState>),
    AutoUpdate {
        enabled: bool,
    },
    Snoozed {
        snoozed_until: Option<i64>,
    },
    PopupMenu {
        accepted: bool,
        pending_count: u64,
    },
    ConnectUri(crate::client_uri::ConnectUriOutcome),
    Error {
        message: String,
    },
}

struct ControlState {
    config_dir: PathBuf,
    popup_notify: Arc<Notify>,
    popup_count: AtomicU64,
    unmonitored_notify: Arc<Notify>,
    runtime: Mutex<(Option<i64>, Vec<UnmonitoredRepo>)>,
}

impl ControlState {
    fn new(config_dir: PathBuf) -> Self {
        let snooze = read_private(&state_path(&config_dir), 64)
            .ok()
            .flatten()
            .and_then(|b| std::str::from_utf8(&b).ok()?.trim().parse::<i64>().ok())
            .filter(|ts| *ts > 0);
        Self {
            config_dir,
            popup_notify: Arc::new(Notify::new()),
            popup_count: AtomicU64::new(0),
            unmonitored_notify: Arc::new(Notify::new()),
            runtime: Mutex::new((snooze, Vec::new())),
        }
    }
}

/// Cloneable handle for updating unmonitored-activity state from background watchers.
#[derive(Clone)]
pub(crate) struct UnmonitoredSink {
    state: Arc<ControlState>,
}

impl UnmonitoredSink {
    /// Replaces the current unmonitored repository list, returning `true` when it changed.
    pub(crate) fn update(&self, repos: Vec<UnmonitoredRepo>) -> bool {
        let changed = self
            .state
            .runtime
            .lock()
            .map(|mut g| {
                if g.1 == repos {
                    false
                } else {
                    g.1 = repos;
                    true
                }
            })
            .unwrap_or(false);
        if changed {
            self.state.unmonitored_notify.notify_waiters();
        }
        changed
    }
}

fn state_path(config_dir: &Path) -> PathBuf {
    config_dir.join("agentscm/client-service/sentinel-state.json")
}

fn write_private_checked(config_dir: &Path, path: &Path, body: &str) -> Result<()> {
    let dir = config_dir.join("agentscm/client-service");
    if let Ok(m) = std::fs::symlink_metadata(&dir) {
        if !m.is_dir() || m.file_type().is_symlink() {
            return Err(Error::Invalid("sentinel control dir invalid".into()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if m.uid() != transport::owner() || m.mode() & 0o077 != 0 {
                return Err(Error::Invalid("sentinel control dir ACL unsafe".into()));
            }
        }
    }
    crate::hub_cli::write_private(path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn read_private(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    require(
        !path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink()),
    )?;
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let m = file.metadata()?;
    require(m.is_file() && m.len() <= limit)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        require(m.uid() == transport::owner() && m.mode() & 0o777 == 0o600 && m.nlink() == 1)?;
    }
    let mut buf = Vec::new();
    file.take(limit + 1).read_to_end(&mut buf)?;
    (buf.len() as u64 <= limit)
        .then_some(Some(buf))
        .ok_or_else(unavailable)
}

fn read_key_file(path: &Path) -> io::Result<[u8; KEY_BYTES]> {
    let raw = read_private(path, KEY_BYTES as u64)?.ok_or_else(unavailable)?;
    let key: [u8; KEY_BYTES] = raw.try_into().map_err(|_| unavailable())?;
    key.iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        .then_some(key)
        .ok_or_else(unavailable)
}

fn has_dir_entry_prefix(dir: &Path, prefix: &str) -> bool {
    std::fs::read_dir(dir).ok().is_some_and(|entries| {
        entries.take(512).flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.to_ascii_lowercase().starts_with(prefix))
        })
    })
}

pub(crate) struct HarnessObservation {
    pub(crate) installed: bool,
    pub(crate) user_scope_installed: bool,
    pub(crate) helper_issues: Vec<String>,
}

pub(crate) struct StateInputs {
    pub(crate) now: i64,
    pub(crate) hub_checked: bool,
    pub(crate) snapshot: Snapshot,
    pub(crate) service: Option<crate::client_service::Status>,
    pub(crate) service_error: Option<String>,
    pub(crate) manual_attention: Vec<ManualAttention>,
    pub(crate) auto_update_error: Option<String>,
    pub(crate) unmonitored_activity: Vec<UnmonitoredRepo>,
    pub(crate) snoozed_until: Option<i64>,
}

pub(crate) fn aggregate_sentinel_state(
    inputs: StateInputs,
    observe_agent: impl Fn(Agent) -> HarnessObservation,
) -> SentinelState {
    let cfg: BTreeSet<&str> = inputs
        .snapshot
        .connections
        .iter()
        .flat_map(|c| c.agents.iter().map(String::as_str))
        .collect();
    let mut harnesses = Vec::new();
    let mut reasons = BTreeSet::new();
    for &agent in Agent::value_variants() {
        let obs = observe_agent(agent);
        let in_conn = cfg.contains(agent.name());
        let attn: Vec<_> = inputs
            .manual_attention
            .iter()
            .filter(|i| i.agent == agent.name())
            .cloned()
            .collect();
        if !obs.installed && !in_conn && attn.is_empty() {
            continue;
        }
        let wired = obs.user_scope_installed || in_conn;
        if obs.installed && !wired {
            reasons.insert(format!("unwired_agent:{}", agent.name()));
        }
        if !obs.helper_issues.is_empty() {
            reasons.insert(format!("helper_issues:{}", agent.name()));
        }
        if !attn.is_empty() {
            reasons.insert(format!("manual_attention:{}", agent.name()));
        }
        harnesses.push(HarnessHealth {
            agent: agent.name().into(),
            label: agent.label().into(),
            installed: obs.installed,
            user_scope_installed: obs.user_scope_installed,
            configured_in_connections: in_conn,
            wired,
            helper_issues: obs.helper_issues,
            manual_attention: attn,
        });
    }
    for c in &inputs.snapshot.connections {
        if !matches!(c.binding.state, BindingState::Current) {
            reasons.insert("binding_mismatch".into());
        }
        if matches!(
            c.health,
            Health::NoUsableToken
                | Health::Expired
                | Health::Revoked
                | Health::RenewalFailed { .. }
                | Health::Unreachable
        ) {
            reasons.insert("connection_unhealthy".into());
        }
        if c.capture_mismatch.is_some() {
            reasons.insert("capture_mismatch".into());
        }
        if !c.helper_issues.is_empty() {
            reasons.insert("helper_diagnostics".into());
        }
    }
    for (cond, r) in [
        (
            inputs
                .manual_attention
                .iter()
                .any(|i| Agent::from_name(&i.agent).is_none()),
            "manual_attention",
        ),
        (
            inputs.snapshot.connections.is_empty(),
            "no_connected_repositories",
        ),
        (
            inputs.service_error.is_some() || inputs.service.is_none(),
            "service_status_unavailable",
        ),
        (
            inputs.service.as_ref().is_some_and(|s| s.recovery_pending),
            "resident_recovery_pending",
        ),
        (
            inputs
                .service
                .as_ref()
                .is_some_and(|s| s.stale_mcp_proxies.as_ref().is_some_and(|p| !p.is_empty())),
            "stale_mcp_proxies",
        ),
        (
            inputs.auto_update_error.is_some(),
            "auto_update_state_unavailable",
        ),
    ] {
        if cond {
            reasons.insert(r.into());
        }
    }
    let snoozed_until = inputs.snoozed_until.filter(|u| *u > inputs.now);
    let traffic_light = if !inputs.unmonitored_activity.is_empty() {
        TrafficLight::UnmonitoredActivity
    } else if !reasons.is_empty() {
        TrafficLight::ActionNeeded
    } else {
        TrafficLight::Protected
    };
    SentinelState {
        version: 1,
        generated_at: inputs.now,
        traffic_light,
        hub_checked: inputs.hub_checked,
        connection_count: inputs.snapshot.connections.len(),
        snapshot: inputs.snapshot,
        service: inputs.service,
        service_error: inputs.service_error,
        harnesses,
        manual_attention: inputs.manual_attention,
        action_reasons: reasons.into_iter().collect(),
        unmonitored_activity: inputs.unmonitored_activity,
        snoozed_until,
        snoozed: snoozed_until.is_some(),
    }
}

pub(crate) fn set_local_snooze(config_dir: &Path, minutes: u32) -> Result<Option<i64>> {
    if minutes > 1440 {
        return Err(Error::Invalid(
            "snooze duration must be at most 1440 minutes".into(),
        ));
    }
    let until = (minutes > 0).then(|| agentscm::hub::store::unix_now() + i64::from(minutes) * 60);
    let val = until.unwrap_or(0).to_string();
    write_private_checked(config_dir, &state_path(config_dir), &val)?;
    Ok(until)
}

pub(crate) async fn collect_local_state(
    config_dir: &Path,
    check_hub: bool,
) -> Result<SentinelState> {
    let state = ControlState::new(config_dir.to_path_buf());
    collect_sentinel_state(&state, check_hub).await
}

async fn collect_sentinel_state(state: &ControlState, check_hub: bool) -> Result<SentinelState> {
    let snapshot = crate::client_status::snapshot_for(check_hub, None).await?;
    let (snoozed_until, unmonitored_activity) = state
        .runtime
        .lock()
        .map(|g| (g.0, g.1.clone()))
        .unwrap_or_default();
    let config_dir = state.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let (service, service_error) = match crate::client_service::status() {
            Ok(s) => (Some(s), None),
            Err(e) => (None, Some(sanitize(&e.to_string()))),
        };
        let (manual_attention, auto_update_error) =
            match crate::client_update::load_state(&config_dir) {
                Ok(au) => (au.manual_attention, None),
                Err(e) => (Vec::new(), Some(sanitize(&e.to_string()))),
            };
        let installed = crate::quickstart::detect::installed_agents_with(
            &|n| crate::quickstart::detect::which(n).is_some(),
            &|p| p.exists(),
            &has_dir_entry_prefix,
            &|n| std::env::var_os(n),
        );
        let fallback = crate::client_update::home_dir().unwrap_or(config_dir);
        let roots: Vec<PathBuf> = if snapshot.connections.is_empty() {
            vec![fallback]
        } else {
            snapshot
                .connections
                .iter()
                .map(|c| c.root.clone())
                .collect()
        };
        aggregate_sentinel_state(
            StateInputs {
                now: agentscm::hub::store::unix_now(),
                hub_checked: check_hub,
                snapshot,
                service,
                service_error,
                manual_attention,
                auto_update_error,
                unmonitored_activity,
                snoozed_until,
            },
            |agent| {
                let mut helper_issues = Vec::new();
                for root in &roots {
                    for issue in crate::client_setup::helper_diagnostics(agent, root) {
                        if !helper_issues.contains(&issue) {
                            helper_issues.push(issue);
                        }
                    }
                }
                let wired = roots.iter().any(|r| match agent {
                    Agent::Claude => crate::client_plugin::claude_plugin_registered_in_file(r),
                    _ => crate::client_setup::user_scope_installed(agent, r),
                });
                HarnessObservation {
                    installed: installed.contains(&agent),
                    user_scope_installed: wired,
                    helper_issues,
                }
            },
        )
    })
    .await
    .map_err(|_| Error::Invalid("sentinel state worker failed".into()))
}

async fn read_frame(r: &mut (impl AsyncRead + Unpin), limit: usize) -> io::Result<Vec<u8>> {
    let len = r.read_u32().await? as usize;
    require(len <= limit)?;
    let mut bytes = vec![0; len];
    r.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn write_frame(
    w: &mut (impl AsyncWrite + Unpin),
    body: &[u8],
    limit: usize,
) -> io::Result<()> {
    let len = (body.len() <= limit)
        .then(|| u32::try_from(body.len()).ok())
        .flatten();
    w.write_u32(len.ok_or_else(unavailable)?).await?;
    w.write_all(body).await
}

async fn dispatch_request(
    state: &ControlState,
    req: Request,
) -> std::result::Result<Response, String> {
    match req {
        Request::Ping => Ok(Response::Pong {
            version: env!("CARGO_PKG_VERSION").into(),
            commit: agentscm::BUILD_COMMIT.into(),
            pid: std::process::id(),
        }),
        Request::GetSentinelState { check_hub } => collect_sentinel_state(state, check_hub)
            .await
            .map(|s| Response::SentinelState(Box::new(s)))
            .map_err(|e| sanitize(&e.to_string())),
        Request::SetAutoUpdate { enabled } => {
            let dir = state.config_dir.clone();
            let res = tokio::task::spawn_blocking(move || {
                crate::client_update::set_enabled(&dir, enabled)
            })
            .await
            .map_err(|_| "auto-update toggle failed".to_owned())?
            .map_err(|e| sanitize(&e.to_string()))?;
            Ok(Response::AutoUpdate {
                enabled: res.enabled,
            })
        }
        Request::Snooze { minutes } => {
            if minutes > 1440 {
                return Err("snooze duration must be at most 1440 minutes".into());
            }
            let until =
                (minutes > 0).then(|| agentscm::hub::store::unix_now() + i64::from(minutes) * 60);
            let dir = state.config_dir.clone();
            let val = until.unwrap_or(0).to_string();
            tokio::task::spawn_blocking(move || {
                write_private_checked(&dir, &state_path(&dir), &val)
            })
            .await
            .map_err(|_| "could not persist snooze state".to_owned())?
            .map_err(|e| sanitize(&e.to_string()))?;
            if let Ok(mut g) = state.runtime.lock() {
                g.0 = until;
            }
            Ok(Response::Snoozed {
                snoozed_until: until,
            })
        }
        Request::PopupMenu => {
            let pending_count = state.popup_count.fetch_add(1, Ordering::Relaxed) + 1;
            state.popup_notify.notify_waiters();
            Ok(Response::PopupMenu {
                accepted: true,
                pending_count,
            })
        }
        Request::ConnectUri { uri, confirmed } => {
            let dir = state.config_dir.clone();
            tokio::task::spawn_blocking(move || {
                crate::client_uri::evaluate_connect_uri(&uri, &dir, confirmed)
            })
            .await
            .map_err(|_| "connect URI evaluation failed".to_owned())?
            .map(Response::ConnectUri)
            .map_err(|e| sanitize(&e.to_string()))
        }
    }
}

async fn serve_connection(
    mut stream: transport::ServerStream,
    expected: [u8; KEY_BYTES],
    state: Arc<ControlState>,
) {
    let exchange = async {
        let mut presented = [0_u8; KEY_BYTES];
        stream.read_exact(&mut presented).await?;
        require(
            presented
                .iter()
                .zip(expected.iter())
                .fold(0_u8, |a, (x, y)| a | (x ^ y))
                == 0,
        )?;
        let body = read_frame(&mut stream, REQUEST_LIMIT).await?;
        let response = match serde_json::from_slice::<Request>(&body) {
            Ok(req) => dispatch_request(&state, req)
                .await
                .unwrap_or_else(|m| Response::Error { message: m }),
            Err(_) => Response::Error {
                message: "invalid sentinel control request".into(),
            },
        };
        write_frame(
            &mut stream,
            &serde_json::to_vec(&response).map_err(|_| unavailable())?,
            2 * 1024 * 1024,
        )
        .await?;
        let _ = stream.flush().await;
        Ok::<(), io::Error>(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(20), exchange).await;
}

/// Authenticated user-scoped local IPC server hosted by the resident (`client run`).
pub(crate) struct Server {
    state: Arc<ControlState>,
    stop: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Server {
    #[allow(dead_code)] // Used by tests and upcoming Tray shell (#546-S4).
    pub(crate) async fn bind(address: ControlAddress) -> Result<Option<Self>> {
        let Some((listener, key)) = transport::Listener::bind(&address).map_err(Error::Io)? else {
            return Ok(None);
        };
        let state = Arc::new(ControlState::new(address.config_dir.clone()));
        let stop = Arc::new(Notify::new());
        let task = tokio::spawn(run_accept_loop(listener, key, state.clone(), stop.clone()));
        Ok(Some(Self { state, stop, task }))
    }

    pub(crate) fn spawn(config_dir: &Path) -> Option<Self> {
        let address = ControlAddress::for_config(config_dir).ok()?;
        let state = Arc::new(ControlState::new(address.config_dir.clone()));
        let stop = Arc::new(Notify::new());
        let (shared, stopped) = (state.clone(), stop.clone());
        let task = tokio::spawn(async move {
            for ms in [50_u64, 100, 200, 400, 500, 500, 500, 500] {
                match transport::Listener::bind(&address) {
                    Ok(Some((l, k))) => return run_accept_loop(l, k, shared, stopped).await,
                    Ok(None) => {
                        tokio::select! { () = stopped.notified() => return, () = tokio::time::sleep(Duration::from_millis(ms)) => {} }
                    }
                    Err(e) => {
                        eprintln!("agentscm: sentinel control IPC bind failed: {e}");
                        return;
                    }
                }
            }
        });
        Some(Self { state, stop, task })
    }

    #[allow(dead_code)]
    pub(crate) fn popup_notify(&self) -> Arc<Notify> {
        self.state.popup_notify.clone()
    }
    #[allow(dead_code)]
    pub(crate) fn popup_count(&self) -> u64 {
        self.state.popup_count.load(Ordering::Relaxed)
    }
    pub(crate) fn unmonitored_sink(&self) -> UnmonitoredSink {
        UnmonitoredSink {
            state: self.state.clone(),
        }
    }
    #[allow(dead_code)] // Used by tests and upcoming Tray shell (#546-S4).
    pub(crate) fn unmonitored_notify(&self) -> Arc<Notify> {
        self.state.unmonitored_notify.clone()
    }
    #[allow(dead_code)]
    pub(crate) fn set_unmonitored_activity(&self, repos: Vec<UnmonitoredRepo>) {
        self.unmonitored_sink().update(repos);
    }

    pub(crate) async fn stop(mut self) {
        self.stop.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut self.task).await;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.notify_one();
        self.task.abort();
    }
}

async fn run_accept_loop(
    mut listener: transport::Listener,
    key: [u8; KEY_BYTES],
    state: Arc<ControlState>,
    stop: Arc<Notify>,
) {
    let limit = Arc::new(Semaphore::new(16));
    loop {
        let permit = tokio::select! { () = stop.notified() => return, p = limit.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return } };
        let stream = tokio::select! { () = stop.notified() => return, s = listener.accept() => s };
        match stream {
            Ok(s) => {
                let st = state.clone();
                tokio::spawn(async move {
                    let _p = permit;
                    serve_connection(s, key, st).await;
                });
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await
            }
            Err(_) => return,
        }
    }
}

#[allow(dead_code)] // Used by tests and upcoming CLI/Tray clients (#546-S3/#546-S4).
pub(crate) async fn request(address: &ControlAddress, req: &Request) -> Result<Response> {
    let key = read_key_file(&address.key_path).map_err(|_| Error::Io(unavailable()))?;
    let payload = serde_json::to_vec(req)?;
    if payload.len() > REQUEST_LIMIT {
        return Err(Error::Invalid(
            "sentinel control request exceeds size limit".into(),
        ));
    }
    let timeout = || Error::Io(io::Error::from(io::ErrorKind::TimedOut));
    let mut stream = tokio::time::timeout(Duration::from_secs(2), transport::connect(address))
        .await
        .map_err(|_| timeout())?
        .map_err(Error::Io)?;
    let reply = tokio::time::timeout(Duration::from_secs(20), async {
        stream.write_all(&key).await?;
        write_frame(&mut stream, &payload, REQUEST_LIMIT).await?;
        stream.flush().await?;
        read_frame(&mut stream, 2 * 1024 * 1024).await
    })
    .await
    .map_err(|_| timeout())?
    .map_err(Error::Io)?;
    Ok(serde_json::from_slice(&reply)?)
}

fn generate_hex_key() -> io::Result<[u8; KEY_BYTES]> {
    let mut raw = [0_u8; 32];
    getrandom::fill(&mut raw).map_err(|_| unavailable())?;
    agentscm::store::hex_encode(&raw)
        .as_bytes()
        .try_into()
        .map_err(|_| unavailable())
}

#[cfg(unix)]
mod transport {
    use std::fs::{Metadata, OpenOptions};
    use std::io;
    use std::os::unix::fs::{
        DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
    };
    use std::path::{Path, PathBuf};

    use agentscm::lease::Lease;
    use tokio::net::{UnixListener, UnixStream};

    use super::{
        ControlAddress, KEY_BYTES, read_key_file, require, unavailable, write_private_checked,
    };

    pub(super) type ServerStream = UnixStream;

    pub(super) fn owner() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    pub(super) fn directory() -> PathBuf {
        Path::new("/tmp").join(format!("agentscm-control-{}", owner()))
    }

    fn private(m: &Metadata, mode: u32) -> bool {
        m.uid() == owner() && m.mode() & 0o777 == mode
    }

    fn socket_path(address: &ControlAddress) -> io::Result<PathBuf> {
        let m = std::fs::symlink_metadata(&address.directory)?;
        require(m.is_dir() && private(&m, 0o700))?;
        Ok(address
            .directory
            .join(format!("{}.sock", &address.slot[..32])))
    }

    #[allow(dead_code)] // Used by client_control::request().
    pub(super) async fn connect(address: &ControlAddress) -> io::Result<UnixStream> {
        let path = socket_path(address)?;
        let m = std::fs::symlink_metadata(&path)?;
        require(m.file_type().is_socket() && private(&m, 0o600) && m.nlink() == 1)?;
        let stream = UnixStream::connect(path).await?;
        require(stream.peer_cred()?.uid() == owner())?;
        Ok(stream)
    }

    pub(super) struct Listener {
        listener: UnixListener,
        path: PathBuf,
        identity: (u64, u64),
        key: [u8; KEY_BYTES],
        key_path: PathBuf,
        _lease: Lease,
    }

    impl Listener {
        pub(super) fn bind(
            address: &ControlAddress,
        ) -> io::Result<Option<(Self, [u8; KEY_BYTES])>> {
            match std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&address.directory)
            {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            let path = socket_path(address)?;
            let lock_path = path.with_extension("lock");
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(&lock_path)?;
            let meta = lock.metadata()?;
            require(meta.is_file() && private(&meta, 0o600) && meta.nlink() == 1)?;
            let lease = match Lease::try_exclusive(lock) {
                Ok(l) => l,
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(e) => return Err(io::Error::from(e)),
            };
            require(
                std::fs::symlink_metadata(&lock_path)
                    .is_ok_and(|c| (c.dev(), c.ino()) == (meta.dev(), meta.ino())),
            )?;
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.file_type().is_socket() && m.uid() == owner() && m.nlink() == 1 => {
                    std::fs::remove_file(&path)?
                }
                Ok(_) => return Err(unavailable()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let listener = UnixListener::bind(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            let meta = std::fs::symlink_metadata(&path)?;
            let key = super::generate_hex_key()?;
            let key_text = std::str::from_utf8(&key).map_err(|_| unavailable())?;
            write_private_checked(&address.config_dir, &address.key_path, key_text)
                .map_err(|_| unavailable())?;
            Ok(Some((
                Self {
                    listener,
                    path,
                    identity: (meta.dev(), meta.ino()),
                    key,
                    key_path: address.key_path.clone(),
                    _lease: lease,
                },
                key,
            )))
        }

        pub(super) async fn accept(&mut self) -> io::Result<ServerStream> {
            loop {
                let (stream, _) = self.listener.accept().await?;
                if stream.peer_cred().is_ok_and(|c| c.uid() == owner()) {
                    return Ok(stream);
                }
            }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            if std::fs::symlink_metadata(&self.path)
                .is_ok_and(|m| (m.dev(), m.ino()) == self.identity)
            {
                let _ = std::fs::remove_file(&self.path);
            }
            if read_key_file(&self.key_path).ok().as_ref() == Some(&self.key) {
                let _ = std::fs::remove_file(&self.key_path);
            }
        }
    }
}

#[cfg(windows)]
mod transport {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::PathBuf;
    use std::ptr;

    use sha2::{Digest, Sha256};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    use super::{
        ControlAddress, KEY_BYTES, read_key_file, require, unavailable, write_private_checked,
    };

    pub(super) type ServerStream = NamedPipeServer;

    #[repr(C)]
    struct TokenUser {
        sid: *mut c_void,
        attrs: u32,
    }
    #[repr(C)]
    struct SecAttr {
        len: u32,
        sd: *mut c_void,
        inherit: i32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
        fn GetNamedPipeServerProcessId(pipe: *mut c_void, pid: *mut u32) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(proc_: *mut c_void, access: u32, tok: *mut *mut c_void) -> i32;
        fn GetTokenInformation(
            tok: *mut c_void,
            cls: u32,
            info: *mut c_void,
            len: u32,
            out: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            rev: u32,
            sd: *mut *mut c_void,
            sz: *mut u32,
        ) -> i32;
    }

    fn user(process: *mut c_void) -> io::Result<String> {
        // SAFETY: valid process handle/pseudo-handle and valid Win32 out-pointers.
        unsafe {
            let mut tok = ptr::null_mut();
            require(OpenProcessToken(process, 0x0008, &mut tok) != 0)?;
            let tok = OwnedHandle::from_raw_handle(tok);
            let mut bytes = 0;
            GetTokenInformation(tok.as_raw_handle(), 1, ptr::null_mut(), 0, &mut bytes);
            require(bytes >= size_of::<TokenUser>() as u32 && bytes <= 64 * 1024)?;
            let mut buf = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
            require(
                GetTokenInformation(
                    tok.as_raw_handle(),
                    1,
                    buf.as_mut_ptr().cast(),
                    bytes,
                    &mut bytes,
                ) != 0,
            )?;
            let mut text = ptr::null_mut();
            require(
                ConvertSidToStringSidW((*buf.as_ptr().cast::<TokenUser>()).sid, &mut text) != 0,
            )?;
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            let res = String::from_utf16(std::slice::from_raw_parts(text, len))
                .map_err(|_| unavailable());
            LocalFree(text.cast());
            res
        }
    }

    fn current_user() -> io::Result<String> {
        // SAFETY: GetCurrentProcess returns current process pseudo-handle.
        user(unsafe { GetCurrentProcess() })
    }

    fn pipe_name(address: &ControlAddress, owner: &str) -> String {
        format!(
            r"\\.\pipe\agentscm-control-{}",
            agentscm::store::hex_encode(&Sha256::digest(format!("{}\0{owner}", address.slot)))
        )
    }

    #[allow(dead_code)] // Used by client_control::request() on Windows.
    pub(super) async fn connect(address: &ControlAddress) -> io::Result<NamedPipeClient> {
        let owner = current_user()?;
        let stream = ClientOptions::new().open(pipe_name(address, &owner))?;
        // SAFETY: `stream` is a live named-pipe client handle and `OpenProcess` returns a query handle.
        unsafe {
            let mut pid = 0;
            require(GetNamedPipeServerProcessId(stream.as_raw_handle(), &mut pid) != 0)?;
            let proc_ = OpenProcess(0x1000, 0, pid);
            require(!proc_.is_null())?;
            let proc_ = OwnedHandle::from_raw_handle(proc_);
            require(user(proc_.as_raw_handle())? == owner)?;
        }
        Ok(stream)
    }

    fn pipe(name: &str, owner: &str, first: bool) -> io::Result<NamedPipeServer> {
        let descriptor: Vec<u16> = format!("D:P(A;;GA;;;{owner})\0").encode_utf16().collect();
        // SAFETY: NUL-terminated SDDL and attributes outlive pipe creation.
        unsafe {
            let mut sd = ptr::null_mut();
            require(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    descriptor.as_ptr(),
                    1,
                    &mut sd,
                    ptr::null_mut(),
                ) != 0,
            )?;
            let mut sa = SecAttr {
                len: size_of::<SecAttr>() as u32,
                sd,
                inherit: 0,
            };
            let res = ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&mut sa as *mut SecAttr).cast());
            LocalFree(sd);
            res
        }
    }

    pub(super) struct Listener {
        pipe: NamedPipeServer,
        name: String,
        owner: String,
        key: [u8; KEY_BYTES],
        key_path: PathBuf,
    }

    impl Listener {
        pub(super) fn bind(
            address: &ControlAddress,
        ) -> io::Result<Option<(Self, [u8; KEY_BYTES])>> {
            let owner = current_user()?;
            let name = pipe_name(address, &owner);
            let server = match pipe(&name, &owner, true) {
                Ok(s) => s,
                Err(e) if e.raw_os_error() == Some(5) => return Ok(None),
                Err(e) => return Err(e),
            };
            let key = super::generate_hex_key()?;
            let key_text = std::str::from_utf8(&key).map_err(|_| unavailable())?;
            write_private_checked(&address.config_dir, &address.key_path, key_text)
                .map_err(|_| unavailable())?;
            Ok(Some((
                Self {
                    pipe: server,
                    name,
                    owner,
                    key,
                    key_path: address.key_path.clone(),
                },
                key,
            )))
        }

        pub(super) async fn accept(&mut self) -> io::Result<ServerStream> {
            self.pipe.connect().await?;
            let next = pipe(&self.name, &self.owner, false)?;
            Ok(std::mem::replace(&mut self.pipe, next))
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            if read_key_file(&self.key_path).ok().as_ref() == Some(&self.key) {
                let _ = std::fs::remove_file(&self.key_path);
            }
        }
    }
}

#[cfg(test)]
#[path = "client_control_test.rs"]
mod tests;
