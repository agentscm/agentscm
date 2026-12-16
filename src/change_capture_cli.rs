//! CLI transport for caller-asserted local capture. Domain behavior lives in
//! `agentscm::change_capture`.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentscm::change_capture::claude_code::{self, CaptureRequest};
use agentscm::change_capture::{
    CaptureError, DeferredReasonV1, GitSourceRequest, LocalSpool, codex, native_hooks,
};
use agentscm::change_record::{AgentHarnessV1, CaptureEnvelopeV1, CaptureModeV1};
use agentscm::{Error, Result};
use serde_json::{Value, json};

use crate::change_capture_client::{self, SharingAnswer};

pub async fn legacy_capture_hook() -> ! {
    let capture = tokio::task::spawn_blocking(|| -> Result<i32> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(hook_claude())
    });
    let code = match tokio::time::timeout(Duration::from_millis(18_500), capture).await {
        Ok(Ok(Ok(code))) => code,
        _ => {
            eprintln!("AgentSCM local capture warning: the native hook could not finish in time");
            0
        }
    };
    let _ = std::io::Write::flush(&mut std::io::stdout());
    // Runtime shutdown otherwise waits for a capture task blocked on a spool lock.
    std::process::exit(code)
}

const DELIVERY_WORKER_BUDGET: Duration = Duration::from_secs(20);
const DELIVERY_WORKER_LIFE: Duration = Duration::from_secs(30);

pub async fn deliver_worker_command(root: &Path, remaining_attempts: Option<usize>) -> Result<i32> {
    let started = tokio::time::Instant::now();
    let (done, stopped) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("capture-delivery-deadline".into())
        .spawn(move || {
            if matches!(
                stopped.recv_timeout(DELIVERY_WORKER_LIFE.saturating_sub(started.elapsed())),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                // Only this disposable worker exits; durable spool writes recover normally.
                std::process::exit(0);
            }
        })?;
    let result = delivery_worker(root, remaining_attempts, started + DELIVERY_WORKER_BUDGET).await;
    let _ = done.send(());
    result.map(|()| 0)
}

fn delivery_worker_paths(root: &Path) -> Result<(PathBuf, PathBuf)> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let directory = crate::hub_cli::config_dir()?.join("agentscm/capture-delivery");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let metadata = fs::symlink_metadata(&directory)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(Error::Invalid(
            "capture delivery directory is not private".into(),
        ));
    }
    let key = agentscm::store::hex_encode(&Sha256::digest(root.as_os_str().as_encoded_bytes()));
    Ok((
        directory.join(format!("{key}.lock")),
        directory.join(format!("{key}.requested")),
    ))
}

fn delivery_worker_lock(path: &Path) -> Result<Option<File>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.permissions().mode() & 0o077 != 0 {
        return Err(Error::Invalid(
            "capture delivery lock is not private".into(),
        ));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn launch_delivery_worker(
    root: &Path,
    lock: &Path,
    remaining_attempts: Option<usize>,
) -> Result<()> {
    // The locked descriptor is handed to the worker, so the lock is never free in between and a
    // concurrent hook cannot start a second worker.
    let Some(probe) = delivery_worker_lock(lock)? else {
        return Ok(());
    };
    start_delivery_worker(root, remaining_attempts, probe)
}

/// Names the descriptor of the delivery lock the launching hook handed to the worker.
const LOCK_FD_ENV: &str = "AGENTSCM_DELIVERY_LOCK_FD";

/// The lock a launching hook handed down: the inherited descriptor, when it is `path`'s file.
fn inherited_lock(path: &Path) -> Option<File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    let fd: i32 = std::env::var(LOCK_FD_ENV)
        .ok()?
        .parse()
        .ok()
        .filter(|fd| *fd > 2)?;
    // SAFETY: the descriptor is only inspected until it is checked to be the lock file.
    let file = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
    let (held, named) = (file.metadata().ok()?, fs::metadata(path).ok()?);
    if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
        return None;
    }
    // Close-on-exec again, so a successor worker is not handed this one.
    // SAFETY: fcntl on a descriptor this process holds.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Some(std::mem::ManuallyDrop::into_inner(file))
}

// Test seam: a stand-in worker keeps the lock, as the child's would, instead of a process.
#[cfg(test)]
static TEST_WORKERS: std::sync::Mutex<Vec<(PathBuf, File)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn start_delivery_worker(root: &Path, _: Option<usize>, probe: File) -> Result<()> {
    TEST_WORKERS.lock().unwrap().push((root.to_owned(), probe));
    Ok(())
}

#[cfg(not(test))]
fn start_delivery_worker(
    root: &Path,
    remaining_attempts: Option<usize>,
    probe: File,
) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let mut worker = std::process::Command::new(std::env::current_exe()?);
    let fd = probe.as_raw_fd();
    worker.env(LOCK_FD_ENV, fd.to_string());
    // SAFETY: only async-signal-safe fcntl runs between fork and exec; the child alone loses
    // close-on-exec, so the held flock follows it and this process drops its copy afterwards.
    unsafe {
        worker.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    worker
        .args([
            "--no-telemetry",
            "change-capture",
            "deliver-worker",
            "--root",
        ])
        .arg(root);
    if let Some(remaining) = remaining_attempts {
        worker
            .arg("--remaining-attempts")
            .arg(remaining.to_string());
    }
    worker
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    spawn_delivery_worker(worker)?;
    drop(probe);
    Ok(())
}

fn spawn_delivery_worker(mut worker: std::process::Command) -> Result<u32> {
    let (started, result) = std::sync::mpsc::sync_channel(1);
    // Start the waiter first: failing to create it must not leave an unwatched child.
    std::thread::Builder::new()
        .name("capture-delivery-reaper".into())
        .spawn(move || match worker.spawn() {
            Ok(mut child) => {
                let _ = started.send(Ok(child.id()));
                // The worker's existing lifetime budget also bounds this waiter.
                let _ = child.wait();
            }
            Err(error) => {
                let _ = started.send(Err(error));
            }
        })?;
    Ok(result
        .recv()
        .map_err(|_| Error::Invalid("capture delivery worker did not start".into()))??)
}

fn schedule_delivery(root: &Path, outbox_empty: bool) -> Result<()> {
    let (lock, requested) = delivery_worker_paths(root)?;
    // Nothing to deliver and no wake left for a worker to consume: do not start one.
    if outbox_empty && !requested.try_exists()? {
        return Ok(());
    }
    // Atomic replacement cannot lose a wake to a worker unlinking its previous marker.
    crate::hub_cli::write_private(&requested, "")?;
    launch_delivery_worker(root, &lock, None)
}

async fn delivery_worker(
    root: &Path,
    remaining_attempts: Option<usize>,
    deadline: tokio::time::Instant,
) -> Result<()> {
    let root = crate::client_config::canonical_root(root)?;
    let (lock_path, requested) = delivery_worker_paths(&root)?;
    // ponytail: the launching hook hands its held lock down; where that is unavailable the
    // worker takes the lock itself and exits if another holds it.
    let lock = match inherited_lock(&lock_path) {
        Some(lock) => Some(lock),
        None => delivery_worker_lock(&lock_path)?,
    };
    let Some(lock) = lock else {
        return Ok(());
    };
    let result = drain_delivery(&root, &requested, deadline, remaining_attempts).await;
    drop(lock);
    // A hook that saw the lock held left this marker instead of spawning another process.
    let next = if requested.try_exists()? {
        launch_delivery_worker(&root, &lock_path, None)
    } else if let Ok(Some(remaining)) = &result {
        // Continuation is not a fresh wake: carry its decreasing allowance to the successor.
        launch_delivery_worker(&root, &lock_path, Some(*remaining))
    } else {
        Ok(())
    };
    let _ = result?;
    next
}

async fn drain_delivery(
    root: &Path,
    requested: &Path,
    deadline: tokio::time::Instant,
    remaining_attempts: Option<usize>,
) -> Result<Option<usize>> {
    let mut advanced = false;
    let mut attempted = std::collections::BTreeSet::new();
    // Consume only the wake that started this traversal. A hook arriving while it runs must
    // leave a fresh wake even when the cursor subsequently wraps through older refusals.
    let fresh = match fs::remove_file(requested) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let allowance = if fresh { None } else { remaining_attempts };
    let mut remaining = None;
    loop {
        // Re-read the binding, origin and token before every pass; hooks grant no upload authority.
        let Some((binding, spool, connection)) =
            (match change_capture_client::binding_for_payload(&json!({"cwd": root})) {
                Ok(bound) => bound,
                Err(error) => {
                    change_capture_client::record_worker_delivery_error(root, &error.to_string());
                    return Err(error);
                }
            })
        else {
            return Ok(None);
        };
        let remaining = match &mut remaining {
            Some(remaining) => remaining,
            empty @ None => {
                let usage = spool.usage().map_err(capture_error)?;
                empty.insert(
                    allowance
                        .unwrap_or(usage.records)
                        .min(usage.limits.max_records),
                )
            }
        };
        if *remaining == 0 {
            return Ok(None);
        }
        // The shared delivery cursor advances past refusals. Traverse until it wraps, so a
        // blocked page cannot hide healthy later records or make this worker retry forever.
        // The final fixed-size page may include an already attempted tail after wrapping.
        let page = spool
            .delivery_page(10, change_capture_client::delivery_now_seconds())
            .map_err(capture_error)?;
        let Some(first) = page.first() else {
            return Ok(None);
        };
        if attempted.contains(&delivery_identity(first)) {
            return Ok(None);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(advanced.then_some(*remaining));
        }
        let hub = match change_capture_client::CaptureHub::new(connection) {
            Ok(hub) => hub,
            Err(error) => {
                let _ = spool.record_delivery_error(
                    &error.to_string(),
                    change_capture_client::delivery_now_seconds(),
                );
                return Err(error);
            }
        };
        // Delivery already bounds a pass to five seconds. Stop between passes so its terminal
        // attempt count is known; the separate watchdog still bounds a stuck process.
        let report =
            change_capture_client::deliver_pending_with(&binding.root, &spool, &hub).await?;
        if report.delivered + report.rejected > 0
            && spool.usage().is_ok_and(|usage| usage.needs_upkeep())
        {
            let _ = spool.upkeep(change_capture_client::delivery_now_seconds());
        }
        let completed = report.delivered + report.blocked + report.rejected;
        if completed == 0 {
            return Ok(None);
        }
        advanced = true;
        *remaining = remaining.saturating_sub(completed);
        attempted.extend(page.iter().take(completed).map(delivery_identity));
    }
}

fn delivery_identity(envelope: &CaptureEnvelopeV1) -> (&'static str, String) {
    let (kind, identity) = match envelope {
        CaptureEnvelopeV1::EventBatch(value) => ("event", &value.operation_id),
        CaptureEnvelopeV1::ActionStart(value) => ("start", &value.operation_id),
        CaptureEnvelopeV1::ActionFinish(value) => ("finish", &value.operation_id),
        CaptureEnvelopeV1::Usage(value) => ("usage", &value.observation_id),
    };
    (kind, identity.clone())
}

async fn hook_claude() -> Result<i32> {
    const MAX_HOOK_BYTES: u64 = 1024 * 1024;
    let mut input = Vec::new();
    if std::io::stdin()
        .take(MAX_HOOK_BYTES + 1)
        .read_to_end(&mut input)
        .is_err()
        || input.len() as u64 > MAX_HOOK_BYTES
    {
        eprintln!("AgentSCM local capture warning: native hook input was unavailable");
        return Ok(0);
    }
    let payload: serde_json::Value = match serde_json::from_slice(&input) {
        Ok(payload) => payload,
        Err(_) => {
            eprintln!("AgentSCM local capture warning: native hook input was invalid");
            return Ok(0);
        }
    };
    if crate::client_session::hook_agent("claude", &payload).await != Some("claude") {
        eprintln!(
            "AgentSCM local capture skipped: inherited hook belongs to another or unknown host"
        );
        return Ok(0);
    }
    let (binding, spool, connection) = match change_capture_client::binding_for_payload(&payload) {
        Ok(Some(bound)) => bound,
        Ok(None) => return Ok(0),
        Err(_) => {
            eprintln!("AgentSCM local capture warning: configured checkout binding is unavailable");
            return Ok(0);
        }
    };
    // The plugin hook captures for a binding that follows the Hub.
    if binding.follows_hub {
        return Ok(0);
    }
    let hub = change_capture_client::CaptureHub::new(connection).ok();
    if let Some(context) = capture_native(
        AgentHarnessV1::ClaudeCode,
        &input,
        &payload,
        &binding,
        &spool,
        hub.as_ref(),
        NativeCapture::default(),
    )
    .await
    {
        println!("{}", session_start_output(context)?);
    }
    Ok(0)
}

fn codex_history_root() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
        .map(|home| home.join("sessions"))
}

fn history_root(harness: AgentHarnessV1, checkout: &std::path::Path) -> Option<PathBuf> {
    match harness {
        AgentHarnessV1::Codex => codex_history_root(),
        AgentHarnessV1::ClaudeCode => crate::client_plugin::claude_config_dir(checkout)
            .ok()
            .map(|root| root.join("projects")),
        AgentHarnessV1::Cursor
        | AgentHarnessV1::Copilot
        | AgentHarnessV1::GeminiCli
        | AgentHarnessV1::Mcp => None,
    }
}

fn find_history(root: &std::path::Path, session: &str, harness: AgentHarnessV1) -> Option<PathBuf> {
    match harness {
        AgentHarnessV1::Codex => codex::find_rollout(root, session).ok().flatten(),
        AgentHarnessV1::ClaudeCode => claude_code::find_transcript(root, session).ok().flatten(),
        AgentHarnessV1::Cursor
        | AgentHarnessV1::Copilot
        | AgentHarnessV1::GeminiCli
        | AgentHarnessV1::Mcp => None,
    }
}

fn contained_history(path: &std::path::Path, root: &std::path::Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
        && root
            .canonicalize()
            .ok()
            .zip(path.canonicalize().ok())
            .is_some_and(|(root, path)| path.starts_with(root))
}

/// A caller-supplied session is only a candidate; its own native tool receipt proves the start.
/// Callers select a non-symlink source under the harness's configured history root first.
async fn native_start_proven(
    config: &std::path::Path,
    association: &crate::client_session::CaptureAssociation,
    path: &std::path::Path,
    deadline: tokio::time::Instant,
) -> bool {
    if !matches!(
        association.harness,
        AgentHarnessV1::ClaudeCode | AgentHarnessV1::Codex
    ) {
        return false;
    }
    use sha2::{Digest, Sha256};
    let scope = format!("{:?}\0{}", association.harness, association.session);
    let proofs = config.join("agentscm").join("native-start-proofs");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    if builder.create(&proofs).is_err()
        || !fs::symlink_metadata(&proofs)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
    {
        return false;
    }
    let directory = proofs.join(agentscm::store::hex_encode(&Sha256::digest(
        scope.as_bytes(),
    )));
    let Ok(spool) = LocalSpool::open(directory) else {
        return false;
    };
    let request = CaptureRequest {
        operation_prefix: "native-start-proof".into(),
        work_id: association.work_id.clone(),
        generation: association.generation,
        observed_session_id: association.session.clone(),
        canonical_session_id: association.session.clone(),
        parent_session_id: None,
        capture_mode: CaptureModeV1::MetadataOnly,
        live_capture_mode: CaptureModeV1::MetadataOnly,
        harness: association.harness,
    };
    loop {
        let read = tokio::task::spawn_blocking({
            let (path, request, repo, spool) = (
                path.to_path_buf(),
                request.clone(),
                association.repo.clone(),
                spool.clone(),
            );
            move || match request.harness {
                AgentHarnessV1::Codex => {
                    codex::verify_history_start(&path, &request, &repo, &spool)
                }
                AgentHarnessV1::ClaudeCode => {
                    claude_code::verify_history_start(&path, &request, &repo, &spool)
                }
                AgentHarnessV1::Cursor
                | AgentHarnessV1::Copilot
                | AgentHarnessV1::GeminiCli
                | AgentHarnessV1::Mcp => Err(CaptureError::Invalid(
                    "this harness has no native history reader".into(),
                )),
            }
        });
        match tokio::time::timeout_at(deadline, read).await {
            Ok(Ok(Ok(report))) if report.authorized => {
                if !association.native_start_verified {
                    let mut verified = association.clone();
                    verified.native_start_verified = true;
                    if crate::client_session::record_capture(config, &verified).is_err() {
                        return false;
                    }
                }
                return true;
            }
            Ok(Ok(Ok(report)))
                if !report.complete
                    && report.records > 0
                    && tokio::time::Instant::now() < deadline => {}
            // Another proof of this start advanced the cursor first: re-read it.
            Ok(Ok(Err(CaptureError::Conflict(_)))) if tokio::time::Instant::now() < deadline => {}
            _ => return false,
        }
    }
}

/// The MCP lifetime observes visible history even when the host emits no tool hook.
pub(crate) async fn watch_session(config: PathBuf, session: String) {
    let mut source = None;
    let mut questions = None;
    let mut warned = false;
    let mut observed = None;
    let mut retry_at = tokio::time::Instant::now();
    loop {
        let associations = crate::client_session::capture_associations(&config, &session);
        let Some(first) = associations.first() else {
            return;
        };
        let harness = first.harness;
        // shortcut: one process loads one checkout's known values; key them by checkout if an
        // MCP process ever watches sessions in different checkouts.
        agentscm::known_secrets::set_root(&first.checkout);
        let Some(root) = history_root(harness, &first.checkout) else {
            return;
        };
        let now = tokio::time::Instant::now();
        if source.is_none() && now >= retry_at {
            let native = session.clone();
            source = tokio::task::spawn_blocking(move || find_history(&root, &native, harness))
                .await
                .ok()
                .flatten();
        }
        let stamp = source
            .as_ref()
            .and_then(|path| fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok().map(|modified| (meta.len(), modified)));
        let state = (stamp, associations.clone());
        // Unchanged history still retries delivery and permission changes, without polling every Hub each tick.
        if now >= retry_at || observed.as_ref() != Some(&state) {
            observed = Some(state);
            retry_at = now + Duration::from_secs(30);
            if let Ok(connections) = crate::client_config::load() {
                let mut proven = Vec::new();
                for association in associations
                    .iter()
                    .filter(|association| association.harness == harness)
                {
                    let verified = match &source {
                        Some(path) => {
                            native_start_proven(
                                &config,
                                association,
                                path,
                                tokio::time::Instant::now() + Duration::from_secs(2),
                            )
                            .await
                        }
                        None => false,
                    };
                    if verified || association.native_start_verified {
                        proven.push((association, verified));
                    }
                }
                let question_report = if harness == AgentHarnessV1::Codex
                    && proven.iter().any(|(_, verified)| *verified)
                {
                    if let Some(path) = source.clone() {
                        let (native, mut cursor) = (session.clone(), questions.take());
                        let (report, cursor) = tokio::task::spawn_blocking(move || {
                            let started = std::time::Instant::now();
                            let report = loop {
                                let report =
                                    codex::poll_questions(&path, &native, &mut cursor).ok();
                                if report
                                    .as_ref()
                                    .is_none_or(|report| report.complete || report.records == 0)
                                    || started.elapsed() >= Duration::from_secs(2)
                                {
                                    break report;
                                }
                            };
                            (report, cursor)
                        })
                        .await
                        .unwrap_or((None, None));
                        questions = cursor;
                        if report.as_ref().is_some_and(|report| !report.complete) {
                            retry_at = now;
                        }
                        report
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut sent_questions = std::collections::HashSet::new();
                for (association, source_verified) in proven {
                    let Some((connection, _)) = crate::client_config::connection_for_checkout(
                        &connections,
                        &association.checkout,
                    )
                    .filter(|(connection, _)| {
                        connection.hub == association.hub
                            && connection.repo.eq_ignore_ascii_case(&association.repo)
                            && crate::client_config::is_current_in(
                                connection,
                                &association.checkout,
                            )
                    }) else {
                        continue;
                    };
                    if harness == AgentHarnessV1::Codex
                        && sent_questions.insert((connection.hub.clone(), connection.repo.clone()))
                        && crate::hook_cli::forward_questions(
                            connection,
                            &session,
                            question_report
                                .as_ref()
                                .filter(|report| {
                                    source_verified && report.complete && report.reliable
                                })
                                .map(|report| &report.snapshot),
                        )
                        .await
                        .is_err()
                        && !warned
                    {
                        eprintln!(
                            "AgentSCM: pending native questions could not be delivered; retrying"
                        );
                        warned = true;
                    }
                    if !source_verified {
                        continue;
                    }
                    let payload = json!({"hook_event_name":"NativeHistory", "session_id": session,
                        "transcript_path":source});
                    let input = payload.to_string().into_bytes();
                    plugin_capture_for_work(
                        harness,
                        &input,
                        &payload,
                        association.checkout.clone(),
                        connection.clone(),
                        tokio::time::Instant::now() + Duration::from_secs(5),
                        Some(association),
                    )
                    .await;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The harness whose hook events capture records for the hook client's `agent`, when `payload`
/// is one of them.
pub(crate) fn captured_harness(
    agent: &str,
    payload: &Value,
    event_hint: Option<&str>,
) -> Option<AgentHarnessV1> {
    let event = payload
        .get("hook_event_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    match agent {
        "claude" if change_capture_client::is_claude_capture_event(event) => {
            Some(AgentHarnessV1::ClaudeCode)
        }
        "codex" if codex::HOOK_EVENTS.contains(&event) => Some(AgentHarnessV1::Codex),
        "cursor" | "copilot" | "gemini" => native_hooks::normalize(agent, payload, event_hint)
            .ok()
            .flatten()
            .filter(|hook| !hook.events.is_empty())
            .map(|hook| hook.harness),
        _ => None,
    }
}

/// Capture from the AgentSCM plugin hook for `checkout`, a connected checkout or a linked
/// worktree of one, while its repository's Hub setting shares agent conversations. Creates the
/// checkout's binding at session start when the Hub shares and there is none, so a new worktree
/// needs no setup. Returns context for the session (the one-time notice, recipe guidance).
pub(crate) async fn plugin_capture(
    harness: AgentHarnessV1,
    input: &[u8],
    payload: &Value,
    checkout: PathBuf,
    connection: crate::client_config::Connection,
    deadline: tokio::time::Instant,
) -> (
    Option<String>,
    Option<agentscm::change_record::CaptureTargetV1>,
) {
    let mut target = None;
    let context = plugin_capture_inner(
        harness,
        input,
        payload,
        checkout,
        connection,
        NativeCapture {
            deadline: Some(deadline),
            association: None,
            resolved_target: Some(&mut target),
        },
    )
    .await;
    (context, target)
}

pub(crate) async fn plugin_capture_for_work(
    harness: AgentHarnessV1,
    input: &[u8],
    payload: &Value,
    checkout: PathBuf,
    connection: crate::client_config::Connection,
    deadline: tokio::time::Instant,
    association: Option<&crate::client_session::CaptureAssociation>,
) -> Option<String> {
    plugin_capture_inner(
        harness,
        input,
        payload,
        checkout,
        connection,
        NativeCapture {
            deadline: Some(deadline),
            association,
            resolved_target: None,
        },
    )
    .await
}

async fn plugin_capture_inner(
    harness: AgentHarnessV1,
    input: &[u8],
    payload: &Value,
    checkout: PathBuf,
    connection: crate::client_config::Connection,
    options: NativeCapture<'_>,
) -> Option<String> {
    let deadline = options.deadline?;
    let association = options.association;
    let hub = change_capture_client::CaptureHub::new(connection.clone()).ok()?;
    let session_start =
        payload.get("hook_event_name").and_then(Value::as_str) == Some("SessionStart");
    // Only a session start creates a binding, so a session keeps the mode it started under.
    let answer = if session_start || association.is_some() {
        tokio::time::timeout_at(deadline, change_capture_client::hub_sharing(&hub))
            .await
            .unwrap_or(SharingAnswer::NoAnswer)
    } else {
        SharingAnswer::NoAnswer
    };
    let create = answer.sharing().is_some_and(|answer| answer.sharing);
    let explicit = association.is_some();
    let found = tokio::task::spawn_blocking({
        let (checkout, connection) = (checkout.clone(), connection.clone());
        move || {
            let followed = change_capture_client::followed_binding(&checkout, &connection, create);
            // A binding with hooks of its own has them for Claude Code only. The other native
            // clients use their installed plugin hook while retaining the binding's mode.
            if (harness != AgentHarnessV1::ClaudeCode || explicit) && matches!(followed, Ok(None)) {
                let own = change_capture_client::binding_for_payload(&json!({"cwd": checkout}))
                    .ok()
                    .flatten()
                    .filter(|(binding, ..)| !binding.follows_hub);
                if let Some((binding, spool, _)) = own {
                    return Ok(Some((binding, spool)));
                }
            }
            followed
        }
    })
    .await
    .ok()?;
    let (binding, spool) = match found {
        Ok(Some(found)) => found,
        // The repository shares, yet this checkout's binding keeps it out: say so, with the fix.
        Ok(None) if create => {
            return change_capture_client::idle_binding_reason(&checkout, &connection);
        }
        Ok(None) if session_start && answer == SharingAnswer::NoAnswer => {
            return change_capture_client::unknown_sharing(&checkout);
        }
        Ok(None) if session_start => {
            return change_capture_client::unconfigured_sharing(&connection.repo, answer);
        }
        Ok(None) => return None,
        Err(_) => {
            eprintln!(
                "AgentSCM local capture warning: the checkout's capture binding is unavailable"
            );
            return None;
        }
    };
    capture_native(
        harness,
        input,
        payload,
        &binding,
        &spool,
        Some(&hub),
        options,
    )
    .await
}

/// Records one native hook event for `binding` and schedules pending delivery. Fails open: every
/// problem is a warning. Returns the session-start context, if any. Past `deadline` a Hub call is
/// given up: an unresolved target leaves a sanitized deferred fact, and retained records are
/// offered to the separate delivery worker.
#[derive(Default)]
struct NativeCapture<'a> {
    deadline: Option<tokio::time::Instant>,
    association: Option<&'a crate::client_session::CaptureAssociation>,
    resolved_target: Option<&'a mut Option<agentscm::change_record::CaptureTargetV1>>,
}

async fn capture_native(
    harness: AgentHarnessV1,
    input: &[u8],
    payload: &Value,
    binding: &change_capture_client::CaptureBinding,
    spool: &LocalSpool,
    hub: Option<&change_capture_client::CaptureHub>,
    options: NativeCapture<'_>,
) -> Option<String> {
    agentscm::known_secrets::set_root(&binding.root);
    // A hook without its own deadline keeps the host's (20 seconds for the capture hook).
    let deadline = options
        .deadline
        .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(18));
    let session_id = match payload
        .get("session_id")
        .and_then(serde_json::Value::as_str)
    {
        Some(session_id) => session_id.to_owned(),
        None => {
            eprintln!("AgentSCM local capture warning: native session identity is missing");
            return None;
        }
    };
    let source = GitSourceRequest {
        repository: binding.repository.clone(),
        worktree_id: binding.worktree_id.clone(),
        repository_path: binding.root.clone(),
        base_ref: binding.base_ref.clone(),
    };
    let actions = claude_code::ActionCaptureConfig {
        source,
        setup_digest: binding.setup_digest.clone(),
        rules: binding.action_rules.clone(),
        managed_invocations: match change_capture_client::managed_recipe_invocations(binding) {
            Ok(invocations) => invocations,
            Err(_) => {
                eprintln!(
                    "AgentSCM local capture warning: configured recipe identities are unavailable"
                );
                return None;
            }
        },
    };
    let deliver = || async { schedule_delivery(&binding.root, !spool.has_pending()) };
    // Upkeep runs beside the Hub lookups, and this event is written only after it, so a spool
    // that filled with what the Hub has accepted makes room first; a separate process delivers
    // pending records afterwards. Session start and turn end tidy from 80% of a limit;
    // any other event only a full spool, so a spool that stays past 80% does not cost every
    // tool hook a pass.
    let tidy = matches!(
        payload.get("hook_event_name").and_then(Value::as_str),
        Some("SessionStart" | "Stop")
    );
    let upkeep = tokio::task::spawn_blocking({
        let spool = spool.clone();
        move || (tidy || spool.usage().is_ok_and(|usage| usage.is_full())) && maintain(&spool)
    });
    let (target, sharing) = match hub {
        Some(hub) => tokio::time::timeout_at(deadline, async {
            tokio::join!(
                change_capture_client::resolve_work_target_with(
                    binding,
                    hub,
                    &session_id,
                    options
                        .association
                        .map(|association| association.work_id.as_str())
                ),
                change_capture_client::hub_sharing(hub)
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                Err(Error::Invalid(
                    "capture target lookup ran out of time".into(),
                )),
                SharingAnswer::NoAnswer,
            )
        }),
        None => (
            Err(Error::Invalid("capture Hub client unavailable".into())),
            SharingAnswer::NoAnswer,
        ),
    };
    let live_mode = change_capture_client::mode_under_hub(binding, sharing.sharing());
    let event = payload.get("hook_event_name").and_then(Value::as_str);
    let session_start = event == Some("SessionStart");
    let claude = harness == AgentHarnessV1::ClaudeCode;
    let codex_harness = harness == AgentHarnessV1::Codex;
    // A Codex model request is token usage, not an event of the session.
    let model_request = codex_harness && event == Some("PostModelRequest");
    if session_start {
        sweep_session_files();
    }
    let full = upkeep
        .await
        .unwrap_or_else(|_| spool.usage().is_ok_and(|usage| usage.is_full()));
    let start_lines = |mode: CaptureModeV1| {
        change_capture_client::session_start_lines(mode, binding, sharing, full)
    };
    let target = match target {
        Ok(Some(target))
            if options.association.is_none_or(|association| {
                association.work_id == target.work_id && association.generation == target.generation
            }) =>
        {
            target
        }
        Ok(Some(_)) => return None,
        // Usage belongs to Work: without a target it is not kept and leaves no deferred fact.
        _ if model_request || event == Some("NativeHistory") => {
            let _ = deliver().await;
            return None;
        }
        Ok(None) => {
            // A session's opening prompt comes before it claims Work. With sharing on, keep the
            // prompt locally so it reaches the Work this session claims next.
            if live_mode == CaptureModeV1::SharedConversation
                && payload.get("hook_event_name").and_then(Value::as_str)
                    == Some("UserPromptSubmit")
            {
                hold_prompt(&session_file(binding, &session_id), input);
            }
            let retained = claude_code::deferred_native_hook(
                input,
                harness,
                DeferredReasonV1::NoCurrentAuthorizedWork,
                &actions,
                spool,
            );
            let _ = deliver().await;
            if retained.is_err() {
                eprintln!(
                    "AgentSCM local capture warning: native session has no current authorized work and its sanitized deferred fact could not be retained"
                );
            } else {
                eprintln!(
                    "AgentSCM local capture warning: native session has no current authorized work; a sanitized fact remains unassociated"
                );
            }
            return session_start.then(|| start_lines(live_mode).join("\n\n"));
        }
        Err(_) => {
            let retained = claude_code::deferred_native_hook(
                input,
                harness,
                DeferredReasonV1::TargetLookupUnavailable,
                &actions,
                spool,
            );
            let _ = deliver().await;
            if retained.is_err() {
                eprintln!(
                    "AgentSCM local capture warning: current authorized work and sanitized deferred retention are unavailable"
                );
            } else {
                eprintln!(
                    "AgentSCM local capture warning: current authorized work could not be resolved; a sanitized fact remains unassociated"
                );
            }
            return session_start.then(|| start_lines(live_mode).join("\n\n"));
        }
    };
    if let Some(resolved) = options.resolved_target {
        *resolved = Some(target.clone());
    }
    let live_parent = payload
        .get("parent_session_id")
        .and_then(serde_json::Value::as_str);
    let pin = if options.association.is_some() {
        spool.pin_associated_session_identity(
            &session_id,
            &target.session_id,
            &target.work_id,
            target.generation,
            live_parent,
            live_mode,
        )
    } else {
        spool.pin_session_identity(
            &session_id,
            &target.session_id,
            &target.work_id,
            target.generation,
            live_parent,
            live_mode,
        )
    };
    let (parent_session_id, capture_mode) = pin
        .unwrap_or_else(|_| {
            eprintln!(
                "AgentSCM local capture warning: pinned session identity is unavailable; using the live binding"
            );
            // An error never starts sharing.
            let mode = match live_mode {
                CaptureModeV1::SharedConversation => CaptureModeV1::LocalConversation,
                mode => mode,
            };
            (live_parent.map(str::to_owned), mode)
        });
    let request = CaptureRequest {
        operation_prefix: "hook".into(),
        work_id: target.work_id,
        generation: target.generation,
        observed_session_id: session_id.clone(),
        canonical_session_id: target.session_id,
        parent_session_id,
        capture_mode,
        live_capture_mode: live_mode,
        harness,
    };
    let source_root = binding
        .claude_history_root
        .clone()
        .filter(|_| claude)
        .or_else(|| history_root(harness, &binding.root));
    let failed_before = match claude_code::history_failed(&request, spool) {
        Ok(failed) => failed,
        Err(_) => return None,
    };
    let mut proof_available = false;
    let rollout = if let Some(root) = source_root {
        let path = match payload.get("transcript_path").and_then(Value::as_str) {
            Some(path) => {
                let path = PathBuf::from(path);
                contained_history(&path, &root).then_some(path)
            }
            None => find_history(&root, &session_id, harness),
        };
        let association = options.association.cloned().unwrap_or_else(|| {
            crate::client_session::CaptureAssociation {
                session: session_id.clone(),
                harness,
                hub: binding.hub.clone(),
                repo: binding.repository.clone(),
                checkout: binding.root.clone(),
                work_id: request.work_id.clone(),
                generation: request.generation,
                native_start_verified: false,
            }
        });
        let path = match (path, crate::hub_cli::config_dir()) {
            (Some(path), Ok(config))
                if native_start_proven(&config, &association, &path, deadline).await =>
            {
                Some(path)
            }
            _ => None,
        };
        proof_available = path.is_some();
        match path {
            Some(path) if !failed_before => {
                let mut captured = false;
                loop {
                    let read = tokio::task::spawn_blocking({
                        let (path, request, spool) = (path.clone(), request.clone(), spool.clone());
                        move || match harness {
                            AgentHarnessV1::ClaudeCode => {
                                claude_code::capture_transcript(&path, &request, &spool)
                            }
                            AgentHarnessV1::Codex => {
                                codex::capture_rollout(&path, &request, &spool)
                            }
                            AgentHarnessV1::Cursor
                            | AgentHarnessV1::Copilot
                            | AgentHarnessV1::GeminiCli
                            | AgentHarnessV1::Mcp => Err(CaptureError::Invalid(
                                "this harness has no native history reader".into(),
                            )),
                        }
                    });
                    match tokio::time::timeout_at(deadline, read).await {
                        Ok(Ok(Ok(report))) => {
                            captured = true;
                            if report.complete
                                || report.records == 0
                                || tokio::time::Instant::now() >= deadline
                            {
                                break;
                            }
                        }
                        Ok(Ok(Err(_))) => {
                            eprintln!(
                                "AgentSCM local capture warning: native visible history could not be retained"
                            );
                            break;
                        }
                        _ => {
                            // The bounded reader may still finish; do not duplicate its messages through hooks.
                            captured = true;
                            break;
                        }
                    }
                }
                captured
            }
            _ => false,
        }
    } else {
        false
    };
    if options.association.is_some_and(|association| {
        !(proof_available || failed_before && association.native_start_verified)
    }) {
        // Missing or timed-out proof is temporary uncertainty, not a terminal source error.
        return None;
    }
    // A failing page may already have captured this prompt; only later hooks use fallback.
    let failed_now = !failed_before && claude_code::history_failed(&request, spool).unwrap_or(true);
    if event == Some("NativeHistory") {
        let _ = deliver().await;
        return None;
    }
    if model_request {
        let usage = payload
            .as_object()
            .and_then(|payload| codex::usage_from_hook(payload, &request));
        if let Some(usage) = usage
            && spool.append(&CaptureEnvelopeV1::Usage(usage)).is_err()
        {
            eprintln!("AgentSCM local capture warning: a model request's usage was not retained");
        }
        let _ = deliver().await;
        return None;
    }
    if options.association.is_some() {
        let lifecycle = matches!(event, Some("SessionStart" | "SessionEnd"));
        if !failed_now && (failed_before || lifecycle) {
            if codex_harness
                && event == Some("Stop")
                && let Some(reply) = payload.as_object().and_then(codex::last_message_hook)
                && claude_code::capture_associated_hook(&reply, &request, spool).is_err()
            {
                eprintln!("AgentSCM local capture warning: associated turn reply was not retained");
            }
            if claude_code::capture_associated_hook(input, &request, spool).is_err() {
                eprintln!(
                    "AgentSCM local capture warning: associated native context was not retained"
                );
            }
        }
        let _ = deliver().await;
        return None;
    }
    // Prompts held before the claim come first, and only into a shared conversation.
    let held = take_held_prompts(&session_file(binding, &session_id));
    if capture_mode == CaptureModeV1::SharedConversation && !rollout && !failed_now {
        for prompt in held {
            if claude_code::capture_native_hook(&prompt, &request, &actions, spool).is_err() {
                eprintln!(
                    "AgentSCM local capture warning: a prompt held before the claim was not retained"
                );
            }
        }
    }
    if codex_harness
        && !rollout
        && !failed_now
        && event == Some("Stop")
        && let Some(reply) = payload.as_object().and_then(codex::last_message_hook)
        && claude_code::capture_native_hook(&reply, &request, &actions, spool).is_err()
    {
        // Codex names a turn's last reply only when the turn ends; it comes before that end.
        eprintln!("AgentSCM local capture warning: the turn's last reply was not retained");
    }
    let native = if (rollout || failed_now)
        && matches!(event, Some("UserPromptSubmit" | "MessageDisplay"))
    {
        Ok(claude_code::NativeHookReport {
            event: claude_code::HookCaptureOutcome::Ignored,
            action: claude_code::NativeActionOutcome::NotApplicable,
            warnings: Vec::new(),
        })
    } else if !matches!(harness, AgentHarnessV1::ClaudeCode | AgentHarnessV1::Codex)
        && matches!(
            event,
            Some("PreToolUse" | "PostToolUse" | "PostToolUseFailure")
        )
        && payload.get("tool_use_id").and_then(Value::as_str).is_none()
    {
        // These hosts can report tool observations without a tool-call identity. Preserve the
        // observations, but do not manufacture a phase pair or source-bound action receipt.
        claude_code::capture_hook(input, &request, spool).map(|event| {
            claude_code::NativeHookReport {
                event,
                action: claude_code::NativeActionOutcome::NotApplicable,
                warnings: Vec::new(),
            }
        })
    } else {
        claude_code::capture_native_hook(input, &request, &actions, spool)
    };
    match native {
        Ok(report) => {
            for warning in report.warnings {
                eprintln!("AgentSCM local capture warning: {warning}");
            }
        }
        // The kind only: a message can name local paths.
        Err(error) => eprintln!(
            "AgentSCM local capture warning: native event was not retained: {}",
            match error {
                CaptureError::Invalid(_) => "an input or setting is invalid",
                CaptureError::Conflict(_) => "it conflicts with a retained capture",
                CaptureError::Limit(_) => "a capture bound was reached",
                CaptureError::NotFound(_) => "a retained record is missing",
                CaptureError::Io(_) => "a local file could not be read or written",
                CaptureError::Json(_) => "JSON could not be parsed",
            }
        ),
    }
    // A captured Claude Code session reports its token counts and model names by default: a
    // binding with no history root of its own uses Claude Code's projects folder. Either way the
    // reader takes only this session's own file under that root.
    let history_root = claude
        .then(|| {
            binding.claude_history_root.clone().or_else(|| {
                crate::client_plugin::claude_config_dir(&binding.root)
                    .ok()
                    .map(|config| config.join("projects"))
            })
        })
        .flatten();
    if let (Some(history_root), Some(transcript_path)) = (
        history_root.as_deref(),
        payload
            .get("transcript_path")
            .and_then(Value::as_str)
            .map(std::path::Path::new),
    ) {
        let history_from_start = payload.get("hook_event_name").and_then(Value::as_str)
            == Some("SessionStart")
            && payload.get("source").and_then(Value::as_str) == Some("startup");
        if claude_code::capture_provider_usage(
            transcript_path,
            history_root,
            &request,
            history_from_start,
            spool,
        )
        .is_err()
        {
            eprintln!(
                "AgentSCM local capture warning: provider usage remains unknown because the bound session history could not be read"
            );
        }
    }
    if deliver().await.is_err() {
        eprintln!("AgentSCM local capture warning: retained records remain pending delivery");
    }
    if payload.get("hook_event_name").and_then(Value::as_str) != Some("SessionStart") {
        return None;
    }
    let mut context = start_lines(capture_mode);
    if capture_mode == CaptureModeV1::SharedConversation
        && let (Some(answer), Some(hub)) = (sharing.sharing(), hub)
        && answer.sharing
        && !answer.notified
    {
        context.push(sharing_notice(&binding.repository));
        // Best effort: a reply cut off after this point loses a notice recorded as shown.
        if !matches!(
            tokio::time::timeout_at(deadline, change_capture_client::mark_sharing_notified(hub))
                .await,
            Ok(Ok(()))
        ) {
            eprintln!(
                "AgentSCM local capture warning: the sharing notice was not recorded as shown"
            );
        }
    }
    // The recipe runner takes its session from Claude Code, so only Claude Code is told of it.
    if claude {
        match change_capture_client::session_start_context(binding) {
            Ok(Some(additional_context)) => context.push(additional_context),
            Ok(None) => {}
            Err(_) => eprintln!(
                "AgentSCM local capture warning: configured recipe guidance is unavailable"
            ),
        }
    }
    (!context.is_empty()).then(|| context.join("\n\n"))
}

/// Prompts a session may hold before it claims Work, the size of each, and how long they keep.
const HELD_PROMPTS: usize = 8;
const HELD_PROMPT_BYTES: usize = 64 * 1024;
const HELD_PROMPT_SECONDS: u64 = 24 * 60 * 60;

/// A private held-prompt file per checkout and session; its name reveals neither.
fn session_file(
    binding: &change_capture_client::CaptureBinding,
    session_id: &str,
) -> Option<PathBuf> {
    use sha2::Digest;
    let key = sha2::Sha256::digest(format!("{}\0{session_id}", binding.root.display()));
    let name: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(
        crate::hub_cli::config_dir()
            .ok()?
            .join("agentscm")
            .join("capture-sessions")
            .join(name),
    )
}

/// Session files untouched this long are removed at a session start.
const SESSION_FILE_SECONDS: u64 = 7 * 24 * 60 * 60;

fn sweep_session_files() {
    let Some(directory) = crate::hub_cli::config_dir()
        .ok()
        .map(|dir| dir.join("agentscm").join("capture-sessions"))
    else {
        return;
    };
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age.as_secs() >= SESSION_FILE_SECONDS);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Runs `change` holding the session file's lock: separate hook processes of one session may
/// update it at once. Without the lock the change still runs (fail open).
fn locked<T>(path: &std::path::Path, change: impl FnOnce() -> T) -> T {
    let lock = path.with_extension("lock");
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&lock).ok();
    let held = file.as_ref().is_some_and(|file| file.lock().is_ok());
    let result = change();
    if held {
        let _ = file.as_ref().map(File::unlock);
    }
    result
}

/// Keeps the first prompts only: the opening prompt matters most, and the bound keeps a session
/// that never claims from growing the file.
fn hold_prompt(path: &Option<PathBuf>, input: &[u8]) {
    let (Some(path), Ok(text)) = (path, std::str::from_utf8(input)) else {
        return;
    };
    if input.len() > HELD_PROMPT_BYTES {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    locked(path, || {
        let mut held = read_held(path);
        if held.len() >= HELD_PROMPTS {
            return;
        }
        held.push(text.to_owned());
        if let Ok(text) = serde_json::to_string(&held) {
            let _ = crate::hub_cli::write_private(path, &text);
        }
    });
}

fn read_held(path: &std::path::Path) -> Vec<String> {
    let fresh = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age.as_secs() < HELD_PROMPT_SECONDS);
    if !fresh {
        let _ = fs::remove_file(path);
        return Vec::new();
    }
    fs::read(path)
        .ok()
        .filter(|bytes| bytes.len() <= HELD_PROMPTS * HELD_PROMPT_BYTES * 2)
        .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
        .unwrap_or_default()
}

/// The held prompts, removed from disk whatever happens to them next.
fn take_held_prompts(path: &Option<PathBuf>) -> Vec<Vec<u8>> {
    let Some(path) = path else {
        return Vec::new();
    };
    locked(path, || {
        let held = read_held(path);
        let _ = fs::remove_file(path);
        held.into_iter().map(String::into_bytes).collect()
    })
}

/// Upkeep (`LocalSpool::upkeep`) that fails open. Answers whether the spool is still full, where
/// capture records only gaps; when upkeep fails, whether it is full as it stands.
fn maintain(spool: &LocalSpool) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    spool.upkeep(now).unwrap_or_else(|_| {
        eprintln!("AgentSCM local capture warning: the capture store could not be tidied");
        spool.usage().is_ok_and(|usage| usage.is_full())
    })
}

/// Told once per person and repository, in the agent's session context.
fn sharing_notice(repository: &str) -> String {
    format!(
        "AgentSCM: agent conversations in {repository} are shared with its Hub. This session's prompts, replies, tool input and tool results are uploaded after best-effort secret redaction, and people who can read {repository} on the Hub can read them. Tell the person this once. To stop sharing their own sessions in this repository, they run `agentscm change-capture opt-out` in this checkout."
    )
}

fn session_start_output(additional_context: String) -> Result<String> {
    serde_json::to_string(&json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": additional_context,
        }
    }))
    .map_err(Into::into)
}

pub fn capture_error(error: agentscm::change_capture::CaptureError) -> Error {
    Error::Invalid(format!("local capture: {error}"))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn delivery_worker_returns_before_exit_and_reaps_child() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let (input, release) = UnixStream::pair().unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read -r line"])
            .stdin(Stdio::from(OwnedFd::from(input)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let pid = super::spawn_delivery_worker(command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut released = false;
        let mut release = Some(release);
        loop {
            // SAFETY: writable siginfo_t; WNOWAIT observes only this child's status without
            // reaping it or signalling a PID that the OS might subsequently reuse.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == -1 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                assert!(released, "the worker must remain alive until released");
                assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
                break;
            }
            assert_eq!(result, 0);
            if !released {
                assert_eq!(
                    info.si_signo, 0,
                    "worker exited before its input was released"
                );
                drop(release.take());
                released = true;
            }
            assert!(Instant::now() < deadline, "exited worker was not reaped");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn delivery_worker_reports_spawn_failure() {
        let directory = tempfile::tempdir().unwrap();
        let command = std::process::Command::new(directory.path().join("missing-worker"));
        assert!(matches!(
            super::spawn_delivery_worker(command),
            Err(agentscm::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn delivery_lock_coalesces_wakes_and_rejects_unsafe_files() {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};

        crate::client_config::in_isolated_config_home(|config| {
            let root = config.join("repo");
            let (path, requested) = delivery_worker_paths(&root).unwrap();
            let lock = delivery_worker_lock(&path).unwrap().unwrap();
            assert!(delivery_worker_lock(&path).unwrap().is_none());
            schedule_delivery(&root, false).unwrap();
            schedule_delivery(&root, false).unwrap();
            assert!(requested.exists());
            // Removing a previous request and replacing it while the worker holds the lock
            // leaves the fresh request visible after release.
            fs::remove_file(&requested).unwrap();
            schedule_delivery(&root, false).unwrap();
            drop(lock);
            assert!(requested.exists());
            assert!(delivery_worker_lock(&path).unwrap().is_some());

            let alias = path.with_extension("alias");
            fs::hard_link(&path, &alias).unwrap();
            assert!(delivery_worker_lock(&path).is_err());
            fs::remove_file(&alias).unwrap();
            symlink(&path, &alias).unwrap();
            assert!(delivery_worker_lock(&alias).is_err());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(delivery_worker_lock(&path).is_err());
        });
    }

    fn delivery_fixture(
        config: &Path,
        status: u16,
        slow_after_page: bool,
    ) -> (std::path::PathBuf, LocalSpool) {
        let (root, spool, _) =
            delivery_fixture_reply(config, status, slow_after_page, move |_| status);
        (root, spool)
    }

    fn delivery_fixture_reply(
        config: &Path,
        label: u16,
        slow_after_page: bool,
        reply: impl Fn(&Value) -> u16 + Send + 'static,
    ) -> (
        std::path::PathBuf,
        LocalSpool,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use super::*;
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = config.join(format!("repo-{label}"));
        fs::create_dir(&root).unwrap();
        for args in [
            vec!["init", "--quiet"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .current_dir(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let root = root.canonicalize().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let received = std::sync::Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut headers = Vec::new();
                let mut byte = [0; 1];
                while !headers.ends_with(b"\r\n\r\n") && matches!(stream.read(&mut byte), Ok(1)) {
                    headers.push(byte[0]);
                }
                let length = String::from_utf8_lossy(&headers)
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<u64>().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = Vec::new();
                (&mut stream).take(length).read_to_end(&mut body).unwrap();
                let status = reply(&serde_json::from_slice(&body).unwrap());
                let count = received.fetch_add(1, Ordering::Relaxed);
                if slow_after_page && count >= 10 {
                    std::thread::sleep(Duration::from_millis(200));
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
            }
        });
        let token = config.join("token");
        crate::hub_cli::write_private(&token, "synthetic-token").unwrap();
        let spool = LocalSpool::open(config.join(format!("spool-{label}"))).unwrap();
        let mut saved = binding(&root);
        saved.spool = spool.root().to_owned();
        saved.spool_identity = Some(spool.identity());
        saved.hub = url.clone();
        saved.spool_limits = agentscm::change_capture::SpoolLimits::default();
        saved.action_rules = serde_json::from_value(json!([{
            "native_tool":"Bash", "kind":"execution", "coverage":"partial",
            "result_source":"unverified", "recipe_digest":null
        }]))
        .unwrap();
        crate::hub_cli::write_private(
            &config.join("agentscm/change-capture.json"),
            &json!({"version":5,"bindings":[saved]}).to_string(),
        )
        .unwrap();
        crate::hub_cli::write_private(&config.join("agentscm/connections.json"), &json!({"version":1,"connections":[{
            "root":root,"origin_host":"github.com","hub":url,"repo":"acme/widgets","token_file":token
        }]}).to_string()).unwrap();
        (root, spool, requests)
    }

    #[test]
    fn delivery_deadline_includes_setup_and_reserves_last_pass_and_handoff_time() {
        use super::*;
        use std::sync::atomic::Ordering;
        assert!(
            DELIVERY_WORKER_BUDGET + change_capture_client::DELIVERY_DEADLINE
                < DELIVERY_WORKER_LIFE
        );
        crate::client_config::in_isolated_config_home(|config| {
            let (root, spool, requests) = delivery_fixture_reply(config, 200, false, |_| 200);
            spool.append(&batch(1)).unwrap();
            let (_, requested) = delivery_worker_paths(&root).unwrap();
            crate::hub_cli::write_private(&requested, "").unwrap();
            // Setup has already spent the budget; the drain must not start a fresh clock.
            let started = tokio::time::Instant::now() - DELIVERY_WORKER_BUDGET;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(drain_delivery(
                    &root,
                    &requested,
                    started + DELIVERY_WORKER_BUDGET,
                    None,
                ))
                .unwrap();
            assert_eq!(requests.load(Ordering::Relaxed), 0);
            assert_eq!(spool.pending(100).unwrap(), vec![batch(1)]);
        });
    }

    #[test]
    fn delivery_progress_schedules_a_successor_at_its_budget() {
        use super::*;
        crate::client_config::in_isolated_config_home(|config| {
            let (root, spool) = delivery_fixture(config, 200, true);
            for n in 0..30 {
                spool.append(&batch(n)).unwrap();
            }
            let (_, requested) = delivery_worker_paths(&root).unwrap();
            crate::hub_cli::write_private(&requested, "").unwrap();
            let remaining = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(drain_delivery(
                    &root,
                    &requested,
                    tokio::time::Instant::now() + Duration::from_secs(1),
                    None,
                ))
                .unwrap();
            assert!(
                remaining.is_some(),
                "terminal progress must keep a large backlog draining"
            );
            assert!(
                !requested.exists(),
                "a continuation must not create a fresh native wake"
            );
            let pending = spool.pending(100).unwrap().len();
            assert!(pending > 0 && pending < 30, "pending: {pending}");
        });
    }

    #[test]
    fn delivery_refusal_or_error_retains_records_without_self_chaining() {
        use super::*;
        crate::client_config::in_isolated_config_home(|config| {
            for status in [401, 403, 409, 500] {
                let (root, spool) = delivery_fixture(config, status, false);
                let envelope = batch(1);
                spool.append(&envelope).unwrap();
                let (_, requested) = delivery_worker_paths(&root).unwrap();
                crate::hub_cli::write_private(&requested, "").unwrap();
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(drain_delivery(
                        &root,
                        &requested,
                        tokio::time::Instant::now() + Duration::from_secs(30),
                        None,
                    ));
                // 401/403 are credential faults and stop the pass; 409 backs the record off.
                assert_eq!(result.is_ok(), status == 409);
                assert!(!requested.exists());
                assert_eq!(spool.pending(100).unwrap(), vec![envelope]);
            }
        });
    }

    #[test]
    fn delivery_traverses_blocked_pages_before_healthy_records_and_stops_at_cursor_wrap() {
        use super::*;
        use std::sync::atomic::Ordering;
        crate::client_config::in_isolated_config_home(|config| {
            for blocked in [15, 25] {
                let (root, spool, requests) =
                    delivery_fixture_reply(config, blocked, false, move |body| {
                        let number: u16 = body["operation_id"]
                            .as_str()
                            .unwrap()
                            .strip_prefix("op:")
                            .unwrap()
                            .parse()
                            .unwrap();
                        if number < blocked { 409 } else { 200 }
                    });
                for n in 0..25 {
                    let mut envelope = batch(n);
                    let CaptureEnvelopeV1::EventBatch(batch) = &mut envelope else {
                        unreachable!()
                    };
                    batch.operation_id = format!("op:{n:03}");
                    batch.events[0].sequence = n as u64 + 1;
                    spool.append(&envelope).unwrap();
                }
                let (_, requested) = delivery_worker_paths(&root).unwrap();
                crate::hub_cli::write_private(&requested, "").unwrap();
                let remaining = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(drain_delivery(
                        &root,
                        &requested,
                        tokio::time::Instant::now() + Duration::from_secs(30),
                        None,
                    ))
                    .unwrap();
                assert_eq!(remaining, None);
                assert_eq!(spool.pending(100).unwrap().len(), usize::from(blocked));
                assert!(
                    !requested.exists(),
                    "blocked leftovers must not schedule a successor"
                );
                // A final ten-record page can wrap into five refused records already tried; a
                // first refusal is retried without delay.
                assert_eq!(requests.load(Ordering::Relaxed), 30);
            }
        });
    }

    #[test]
    fn delivery_preserves_a_new_wake_when_refused_records_wrap() {
        use super::*;
        crate::client_config::in_isolated_config_home(|config| {
            let requested = config.join("wake-during-pass");
            let fresh = requested.clone();
            let (root, spool, _) = delivery_fixture_reply(config, 409, false, move |_| {
                crate::hub_cli::write_private(&fresh, "").unwrap();
                409
            });
            spool.append(&batch(1)).unwrap();
            crate::hub_cli::write_private(&requested, "").unwrap();
            let remaining = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(drain_delivery(
                    &root,
                    &requested,
                    tokio::time::Instant::now() + Duration::from_secs(30),
                    None,
                ))
                .unwrap();
            assert_eq!(remaining, None);
            assert!(
                requested.exists(),
                "a wake arriving during traversal must survive cursor wrap"
            );
        });
    }

    #[test]
    fn delivery_continuations_cross_a_slow_refused_prefix_with_a_finite_attempt_allowance() {
        use super::*;
        use std::sync::atomic::Ordering;
        crate::client_config::in_isolated_config_home(|config| {
            for blocked in [20, 25] {
                let (root, spool, requests) =
                    delivery_fixture_reply(config, blocked, false, move |body| {
                        // One page exceeds the injected worker budget without timing out any request.
                        std::thread::sleep(Duration::from_millis(150));
                        let number: u16 = body["operation_id"]
                            .as_str()
                            .unwrap()
                            .strip_prefix("op:")
                            .unwrap()
                            .parse()
                            .unwrap();
                        if number < blocked { 409 } else { 200 }
                    });
                for n in 0..25 {
                    let mut envelope = batch(n);
                    let CaptureEnvelopeV1::EventBatch(batch) = &mut envelope else {
                        unreachable!()
                    };
                    batch.operation_id = format!("op:{n:03}");
                    batch.events[0].sequence = n as u64 + 1;
                    spool.append(&envelope).unwrap();
                }
                let (_, requested) = delivery_worker_paths(&root).unwrap();
                crate::hub_cli::write_private(&requested, "").unwrap();
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let initial = spool.usage().unwrap().records;
                let mut remaining = None;
                let mut workers = 0;
                loop {
                    let previous = remaining.unwrap_or(initial);
                    remaining = runtime
                        .block_on(drain_delivery(
                            &root,
                            &requested,
                            tokio::time::Instant::now() + Duration::from_millis(1200),
                            remaining,
                        ))
                        .unwrap();
                    workers += 1;
                    assert!(
                        !requested.exists(),
                        "continuation must carry its allowance, not a fresh wake"
                    );
                    if workers == 1 {
                        assert!(
                            remaining.is_some(),
                            "a fully refused first page must still reach the tail"
                        );
                        assert_eq!(spool.pending(100).unwrap().len(), 25);
                    }
                    match remaining {
                        Some(next) => assert!(next < previous),
                        None => break,
                    }
                    assert!(workers < 4, "an all-refused traversal must finish");
                }
                assert_eq!(spool.pending(100).unwrap().len(), usize::from(blocked));
                assert!(requests.load(Ordering::Relaxed) <= initial + 9);
            }
        });
    }

    #[test]
    fn a_fresh_delivery_wake_replenishes_an_inherited_continuation_allowance() {
        use super::*;
        crate::client_config::in_isolated_config_home(|config| {
            let (root, spool) = delivery_fixture(config, 200, false);
            for n in 0..25 {
                spool.append(&batch(n)).unwrap();
            }
            let (_, requested) = delivery_worker_paths(&root).unwrap();
            // A native hook wins the race after a predecessor chose its continuation argument.
            crate::hub_cli::write_private(&requested, "").unwrap();
            let remaining = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(drain_delivery(
                    &root,
                    &requested,
                    tokio::time::Instant::now() + Duration::from_secs(30),
                    Some(1),
                ))
                .unwrap();
            assert_eq!(remaining, None);
            assert!(spool.pending(100).unwrap().is_empty());
            assert!(!requested.exists());
        });
    }

    #[tokio::test]
    async fn native_start_proof_does_not_trust_a_candidates_claimed_chat() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.jsonl");
        let association = crate::client_session::CaptureAssociation {
            session: "11111111-1111-4111-8111-111111111111".into(),
            harness: AgentHarnessV1::Codex,
            hub: "https://hub.example".into(),
            repo: "acme/widgets".into(),
            checkout: temp.path().to_path_buf(),
            work_id: format!("wrk_{}", "1".repeat(32)),
            generation: 1,
            native_start_verified: false,
        };
        crate::client_session::record_capture(temp.path(), &association).unwrap();
        let header = json!({"type":"session_meta", "ordinal":0,
            "payload":{"id":association.session,"subagent_history_start_ordinal":0}});
        fs::write(&source, format!("{header}\n")).unwrap();
        let deadline = || tokio::time::Instant::now() + Duration::from_secs(5);
        let proofs = temp.path().join("agentscm").join("native-start-proofs");
        assert!(!proofs.exists());
        assert!(!native_start_proven(temp.path(), &association, &source, deadline()).await);
        let proof = fs::read_dir(&proofs)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let state = fs::read_dir(proof.join("sessions"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let state: Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
        assert!(
            state["history_starts"]
                .as_object()
                .unwrap()
                .values()
                .all(|cursor| cursor["authorized"] == false)
        );
        assert!(
            !crate::client_session::capture_associations(temp.path(), &association.session)[0]
                .native_start_verified
        );
        let start = json!({"type":"event_msg", "ordinal":1,
            "payload":{"type":"item_completed", "thread_id":association.session,
                "item":{"type":"McpToolCall","id":"start-1","server":"agentscm","tool":"agentscm_start",
                    "status":"completed","arguments":{"session":association.session},
                    "result":{"isError":false,"structuredContent":{"claim_acquired":true,
                        "work":{"item":{"id":association.work_id,"generation":1,"repository":association.repo}}}}}}});
        use std::io::Write;
        writeln!(
            fs::OpenOptions::new().append(true).open(&source).unwrap(),
            "{start}"
        )
        .unwrap();
        assert!(native_start_proven(temp.path(), &association, &source, deadline()).await);
        assert!(
            crate::client_session::capture_associations(temp.path(), &association.session)[0]
                .native_start_verified
        );
        let other = crate::client_session::CaptureAssociation {
            generation: 2,
            ..association
        };
        assert!(!native_start_proven(temp.path(), &other, &source, deadline()).await);
    }

    use super::session_start_output;

    #[test]
    fn history_paths_stay_in_the_configured_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("history");
        std::fs::create_dir(&root).unwrap();
        let good = root.join("session.jsonl");
        let outside = dir.path().join("outside.jsonl");
        std::fs::write(&good, "{}\n").unwrap();
        std::fs::write(&outside, "{}\n").unwrap();
        assert!(super::contained_history(&good, &root));
        assert!(!super::contained_history(&outside, &root));
        assert!(!super::contained_history(&root, &root));
        let link = root.join("link.jsonl");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert!(!super::contained_history(&link, &root));
    }

    #[test]
    fn associated_proof_uncertainty_retries_and_new_failure_does_not_replay_current_reply() {
        use super::{CaptureRequest, claude_code};
        crate::client_config::in_isolated_config_home(|config| {
            let spool = LocalSpool::open_with_limits(config.join("spool"), SMALL).unwrap();
            let (hub, url) = loopback(config, true);
            let history = config.join("history");
            std::fs::create_dir(&history).unwrap();
            let transcript = history.join("session_fixture.jsonl");
            let bound = CaptureBinding {
                hub: url.clone(),
                capture_mode: CaptureModeV1::LocalConversation,
                claude_history_root: Some(history),
                ..binding(config)
            };
            let association = crate::client_session::CaptureAssociation {
                session: "session_fixture".into(),
                harness: AgentHarnessV1::ClaudeCode,
                hub: url,
                repo: "acme/widgets".into(),
                checkout: config.to_path_buf(),
                work_id: "wrk_11111111111111111111111111111111".into(),
                generation: 1,
                native_start_verified: true,
            };
            let request = CaptureRequest {
                operation_prefix: "fixture".into(),
                work_id: association.work_id.clone(),
                generation: 1,
                observed_session_id: association.session.clone(),
                canonical_session_id: association.session.clone(),
                parent_session_id: None,
                capture_mode: CaptureModeV1::LocalConversation,
                live_capture_mode: CaptureModeV1::LocalConversation,
                harness: AgentHarnessV1::ClaudeCode,
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let send = |event: &str, extra: Value, expired: bool| {
                let mut payload = json!({"hook_event_name":event,"session_id":"session_fixture",
                    "transcript_path":transcript});
                payload
                    .as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                let input = payload.to_string();
                runtime.block_on(super::capture_native(
                    AgentHarnessV1::ClaudeCode,
                    input.as_bytes(),
                    &payload,
                    &bound,
                    &spool,
                    Some(&hub),
                    super::NativeCapture {
                        deadline: Some(
                            tokio::time::Instant::now()
                                + if expired {
                                    std::time::Duration::ZERO
                                } else {
                                    std::time::Duration::from_secs(5)
                                },
                        ),
                        association: Some(&association),
                        resolved_target: None,
                    },
                ));
            };
            // A temporarily missing source is not evidence of permanent failure.
            send("NativeHistory", json!({}), false);
            assert!(!claude_code::history_failed(&request, &spool).unwrap());
            let line = |kind: &str, session: &str, id: &str, content: Value| {
                json!({"type":kind,"sessionId":session,"uuid":id,
                    "timestamp":"2026-11-01T10:00:01Z","message":{"content":content}})
                .to_string()
                    + "\n"
            };
            let result = json!({"isError":false,"structuredContent":{"claim_acquired":true,
                "work":{"item":{"id":association.work_id,"generation":1,"repository":association.repo}}}});
            let valid = line(
                "assistant",
                "session_fixture",
                "start",
                json!([{"type":"tool_use",
                "id":"start-call","name":"mcp__plugin_agentscm_agentscm__agentscm_start",
                "input":{"session":"session_fixture"}}]),
            ) + &line(
                "user",
                "session_fixture",
                "result",
                json!([{"type":"tool_result",
                    "tool_use_id":"start-call","content":[{"type":"text","text":result.to_string()}]}]),
            ) + &line(
                "assistant",
                "session_fixture",
                "known",
                json!([{"type":"text","text":"known reply"}]),
            );
            std::fs::write(&transcript, &valid).unwrap();
            send("NativeHistory", json!({}), true);
            assert!(!claude_code::history_failed(&request, &spool).unwrap());
            assert!(runtime.block_on(super::native_start_proven(
                config,
                &association,
                &transcript,
                tokio::time::Instant::now() + std::time::Duration::from_secs(5)
            )));
            std::fs::write(
                &transcript,
                valid
                    + &line(
                        "assistant",
                        "foreign-native",
                        "foreign",
                        json!([{"type":"text","text":"foreign reply"}]),
                    ),
            )
            .unwrap();
            send(
                "MessageDisplay",
                json!({"message_id":"triggering-reply","delta":"known reply","index":0,"final":true}),
                false,
            );
            assert!(claude_code::history_failed(&request, &spool).unwrap());
            let count = || {
                spool
                    .pending(100)
                    .unwrap()
                    .into_iter()
                    .flat_map(|envelope| match envelope {
                        CaptureEnvelopeV1::EventBatch(batch) => batch.events,
                        _ => vec![],
                    })
                    .filter(|event| event.kind == CapturedEventKindV1::AssistantMessage)
                    .count()
            };
            assert_eq!(count(), 1);
            send(
                "MessageDisplay",
                json!({"message_id":"future-reply","delta":"later live reply","index":0,"final":true}),
                false,
            );
            assert_eq!(count(), 2);
            assert!(
                std::fs::read_dir(spool.root().join("associations"))
                    .unwrap()
                    .next()
                    .is_none()
            );
        });
    }

    #[test]
    fn failed_claude_history_stop_never_replays_source_and_live_replies_continue() {
        crate::client_config::in_isolated_config_home(|config| {
            use std::io::Write;
            let spool = LocalSpool::open_with_limits(config.join("spool"), SMALL).unwrap();
            let (hub, url) = loopback(config, true);
            let history = config.join("history");
            std::fs::create_dir(&history).unwrap();
            let transcript = history.join("session_fixture.jsonl");
            let bound = CaptureBinding {
                hub: url,
                capture_mode: CaptureModeV1::LocalConversation,
                claude_history_root: Some(history),
                ..binding(config)
            };
            let line = |kind: &str, session: &str, id: &str, content: Value| {
                json!({"type":kind,"sessionId":session,"uuid":id,
                    "timestamp":"2026-11-01T10:00:01Z","message":{"content":content}})
                .to_string()
                    + "\n"
            };
            let result = json!({"isError":false,"structuredContent":{"claim_acquired":true,
                "work":{"item":{"id":"wrk_11111111111111111111111111111111",
                    "generation":1,"repository":"acme/widgets"}}}});
            std::fs::write(&transcript,
                line("assistant", "session_fixture", "start", json!([{"type":"tool_use",
                    "id":"start-call","name":"mcp__plugin_agentscm_agentscm__agentscm_start",
                    "input":{"session":"session_fixture"}}]))
                + &line("user", "session_fixture", "result", json!([{"type":"tool_result",
                    "tool_use_id":"start-call","content":[{"type":"text","text":result.to_string()}]}]))
                + &line("assistant", "session_fixture", "known", json!([{"type":"text",
                    "text":"KNOWN_VISIBLE_REPLY_261"}]))
            ).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let send = |event: &str, extra: Value| {
                let mut payload = json!({"hook_event_name":event,"session_id":"session_fixture",
                    "transcript_path":transcript});
                payload
                    .as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                let input = payload.to_string();
                runtime.block_on(super::capture_native(
                    AgentHarnessV1::ClaudeCode,
                    input.as_bytes(),
                    &payload,
                    &bound,
                    &spool,
                    Some(&hub),
                    super::NativeCapture::default(),
                ));
            };
            send("NativeHistory", json!({}));
            let assistant_count = || {
                spool
                    .pending(100)
                    .unwrap()
                    .into_iter()
                    .flat_map(|envelope| match envelope {
                        CaptureEnvelopeV1::EventBatch(batch) => batch.events,
                        _ => vec![],
                    })
                    .filter(|event| event.kind == CapturedEventKindV1::AssistantMessage)
                    .count()
            };
            assert_eq!(assistant_count(), 1);
            writeln!(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&transcript)
                    .unwrap(),
                "{}",
                line(
                    "assistant",
                    "foreign-native",
                    "foreign",
                    json!([{"type":"text",
                    "text":"FOREIGN_REPLY_MUST_NOT_BE_RETAINED_262"}])
                )
                .trim_end()
            )
            .unwrap();
            send("Stop", json!({}));
            send("Stop", json!({}));
            assert_eq!(assistant_count(), 1);
            send(
                "MessageDisplay",
                json!({"message_id":"live-after-failure","delta":"LIVE_REPLY_263",
                "index":0,"final":true}),
            );
            assert_eq!(assistant_count(), 2);
            for entry in std::fs::read_dir(spool.root().join("artifacts")).unwrap() {
                let bytes = std::fs::read(entry.unwrap().path()).unwrap();
                assert!(
                    !bytes
                        .windows(b"FOREIGN_REPLY_MUST_NOT_BE_RETAINED_262".len())
                        .any(|window| window == b"FOREIGN_REPLY_MUST_NOT_BE_RETAINED_262")
                );
            }
        });
    }

    #[test]
    fn held_prompts_keep_the_first_few_and_are_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = Some(dir.path().join("held").join("session"));
        for n in 0..super::HELD_PROMPTS + 2 {
            super::hold_prompt(&path, format!("{{\"prompt\":\"{n}\"}}").as_bytes());
        }
        super::hold_prompt(&path, &vec![b'x'; super::HELD_PROMPT_BYTES + 1]);
        let taken = super::take_held_prompts(&path);
        assert_eq!(taken.len(), super::HELD_PROMPTS);
        assert_eq!(taken[0], br#"{"prompt":"0"}"#);
        assert!(super::take_held_prompts(&path).is_empty());
    }
    use agentscm::change_capture::{DeferredHookV1, DeferredReasonV1, LocalSpool, SpoolLimits};
    use agentscm::change_record::{
        AgentHarnessV1, CaptureBatchV1, CaptureEnvelopeV1, CaptureModeV1, CapturedEventKindV1,
        CapturedEventV1, GapReasonV1, SCHEMA_VERSION_V1, SessionIdentityV1,
    };
    use serde_json::{Value, json};
    use std::path::Path;

    use crate::change_capture_client::{CaptureBinding, CaptureHub};

    #[test]
    fn session_start_output_uses_the_native_hook_contract() {
        let output = session_start_output(
            "Run exactly: '/opt/agentscm' change-capture run-recipe --id 'unit-test'".into(),
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(
            value["hookSpecificOutput"]["additionalContext"],
            "Run exactly: '/opt/agentscm' change-capture run-recipe --id 'unit-test'"
        );
        assert_eq!(value["hookSpecificOutput"].as_object().unwrap().len(), 2);
    }

    const SMALL: SpoolLimits = SpoolLimits {
        max_records: 64,
        max_total_bytes: 64 * 1024 * 1024,
        max_artifact_bytes: 1024 * 1024,
    };

    /// A metadata-only binding of `root` that has hooks of its own.
    fn binding(root: &Path) -> CaptureBinding {
        CaptureBinding {
            enabled: true,
            root: root.into(),
            spool: root.join("spool"),
            spool_identity: None,
            repository: "acme/widgets".into(),
            hub: "http://127.0.0.1:9".into(),
            worktree_id: "checkout_test".into(),
            base_ref: "origin/main".into(),
            setup_digest: "a".repeat(64),
            capture_mode: CaptureModeV1::MetadataOnly,
            claude_history_root: None,
            claude_settings: None,
            action_rules: Vec::new(),
            configured_recipes: Vec::new(),
            spool_limits: SMALL,
            follows_hub: false,
        }
    }

    fn batch(n: usize) -> CaptureEnvelopeV1 {
        CaptureEnvelopeV1::EventBatch(CaptureBatchV1 {
            schema_version: SCHEMA_VERSION_V1,
            operation_id: format!("op:{n}"),
            work_id: "wrk_fixture".into(),
            generation: 1,
            session: SessionIdentityV1 {
                harness: AgentHarnessV1::ClaudeCode,
                adapter_version: "1.0.0".into(),
                session_id: "session_fixture".into(),
                parent_session_id: None,
                capture_mode: CaptureModeV1::MetadataOnly,
            },
            events: vec![CapturedEventV1 {
                event_id: format!("event:{n}"),
                sequence: 1,
                observed_at: 1,
                kind: CapturedEventKindV1::SessionEnded,
                tool: None,
                artifact: None,
                setup: None,
                gap: None,
                boundary: None,
                subagent: None,
            }],
        })
    }

    /// A small spool at `root/spool`, filled until it refuses facts; `accepted` acknowledges each.
    fn filled_spool(root: &Path, accepted: bool) -> LocalSpool {
        let spool = LocalSpool::open_with_limits(root.join("spool"), SMALL).unwrap();
        fill(&spool, accepted);
        spool
    }

    fn fill(spool: &LocalSpool, accepted: bool) {
        for n in 0..100 {
            let envelope = batch(n);
            if spool.append(&envelope).is_err() {
                break;
            }
            if accepted {
                spool.acknowledge(&envelope).unwrap();
            }
        }
        assert!(spool.usage().unwrap().is_full());
    }

    /// Runs the capture hook for `event` as Claude Code sends it, and returns its context.
    fn hook(
        binding: &CaptureBinding,
        spool: &LocalSpool,
        event: &str,
        hub: Option<&CaptureHub>,
    ) -> Option<String> {
        let payload = serde_json::json!({
            "session_id": "session_fixture", "hook_event_name": event, "cwd": binding.root
        });
        let input = payload.to_string();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(super::capture_native(
                AgentHarnessV1::ClaudeCode,
                input.as_bytes(),
                &payload,
                binding,
                spool,
                hub,
                super::NativeCapture::default(),
            ))
    }

    #[test]
    fn a_turn_end_compacts_what_the_hub_accepted_so_the_store_keeps_working() {
        crate::client_config::in_isolated_config_home(|config| {
            let spool = filled_spool(config, true);
            let before = spool.usage().unwrap();
            assert_eq!(hook(&binding(config), &spool, "Stop", None), None);
            let after = spool.usage().unwrap();
            assert!(
                after.records < before.records && !after.is_full(),
                "{before:?} -> {after:?}"
            );
        });
    }

    #[test]
    fn a_full_store_and_an_unknown_hub_answer_are_said_at_session_start() {
        crate::client_config::in_isolated_config_home(|config| {
            let spool = filled_spool(config, false);
            let context = hook(&binding(config), &spool, "SessionStart", None).unwrap();
            assert!(context.contains("local capture store is full"), "{context}");
            assert!(
                context.contains("is unknown, because the Hub did not answer in time"),
                "{context}"
            );
            assert!(!context.contains("does not share"), "{context}");
        });
    }

    /// A loopback Hub that says the repository shares and, with `target`, that the session's
    /// current Work is `TARGET_WORK`; it answers 404 to everything else.
    fn sharing_hub(target: bool) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") && matches!(stream.read(&mut byte), Ok(1)) {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head);
                let (status, body) = if head
                    .starts_with("GET /v1/hub/repos/acme%2Fwidgets/conversation-sharing ")
                {
                    (
                        200,
                        r#"{"sharing":true,"notified":true,"enabled":true,"opted_out":false,"consented":true}"#,
                    )
                } else if target
                    && head.starts_with("GET /v1/hub/repos/acme%2Fwidgets/change-records/current?")
                {
                    (
                        200,
                        r#"{"version":1,"work_id":"wrk_11111111111111111111111111111111","generation":1,"session_id":"session_fixture"}"#,
                    )
                } else {
                    (404, "{}")
                };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        url
    }

    /// A client for the loopback Hub (`sharing_hub`), with a token under `config`, and its URL,
    /// which a binding names to have its Work looked up there.
    fn loopback(config: &Path, target: bool) -> (CaptureHub, String) {
        use std::os::unix::fs::PermissionsExt;
        let token = config.join("token");
        std::fs::write(&token, "synthetic-token").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let url = sharing_hub(target);
        let hub = CaptureHub::new(crate::client_config::Connection {
            root: config.into(),
            origin_host: "github.com".into(),
            hub: url.clone(),
            repo: "acme/widgets".into(),
            token_file: token,
            report_completion: false,
            owned_token_id: None,
            owned_token_expires_at: None,
            agents: Vec::new(),
        })
        .unwrap();
        (hub, url)
    }

    #[test]
    fn a_checkout_set_to_metadata_only_says_it_caps_a_sharing_repository_and_the_fix() {
        crate::client_config::in_isolated_config_home(|config| {
            let (hub, _) = loopback(config, false);
            let spool = LocalSpool::open_with_limits(config.join("spool"), SMALL).unwrap();
            let context = hook(&binding(config), &spool, "SessionStart", Some(&hub)).unwrap();
            assert!(
                context.contains("acme/widgets shares agent conversations, but this checkout's local setting is to record metadata only"),
                "{context}"
            );
            assert!(
                context.contains("change-capture set-mode --root")
                    && context.contains("--mode shared-conversation"),
                "{context}"
            );
        });
    }

    #[test]
    fn a_store_full_of_accepted_records_makes_room_and_records_the_next_event() {
        crate::client_config::in_isolated_config_home(|config| {
            records_the_next_event_in_a_full_store(config, "Stop", CapturedEventKindV1::TurnEnded);
        });
    }

    #[test]
    fn a_tool_or_prompt_hook_also_makes_room_in_a_full_store() {
        crate::client_config::in_isolated_config_home(|config| {
            records_the_next_event_in_a_full_store(
                config,
                "UserPromptSubmit",
                CapturedEventKindV1::UserPrompt,
            );
        });
    }

    /// A store filled to its limit with accepted records and holding unattached facts two days
    /// old: the hook for `event` makes room before it writes, so its event is recorded and not a
    /// gap, and the old facts are gone.
    fn records_the_next_event_in_a_full_store(
        config: &Path,
        hook_event: &str,
        kind: CapturedEventKindV1,
    ) {
        let spool = LocalSpool::open_with_limits(config.join("spool"), SMALL).unwrap();
        // Facts from before a session had Work, two days old: nothing reads them again.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        for n in 1..=3_u64 {
            spool
                .retain_deferred(&DeferredHookV1 {
                    occurrence_id: format!("evt:{n}"),
                    reserved_sequence: Some(n),
                    session_id: "session_before_work".into(),
                    hook_event_name: "SessionStart".into(),
                    observed_at: now - 2 * 24 * 60 * 60,
                    reason: DeferredReasonV1::NoCurrentAuthorizedWork,
                    input_digest: format!("{n:064x}"),
                    event_kind: Some(CapturedEventKindV1::SessionStarted),
                    tool_kind: None,
                    source: None,
                    recipe_digest: None,
                    action_kind: None,
                })
                .unwrap();
        }
        fill(&spool, true);
        let (hub, url) = loopback(config, true);
        let bound = CaptureBinding {
            hub: url,
            ..binding(config)
        };

        assert_eq!(hook(&bound, &spool, hook_event, Some(&hub)), None);
        let events: Vec<CapturedEventV1> = spool
            .pending(100)
            .unwrap()
            .into_iter()
            .flat_map(|envelope| match envelope {
                CaptureEnvelopeV1::EventBatch(batch) => batch.events,
                _ => Vec::new(),
            })
            .collect();
        assert!(events.iter().any(|event| event.kind == kind), "{events:?}");
        assert!(
            events
                .iter()
                .all(|event| event.gap.as_ref().is_none_or(|gap| !matches!(
                    gap.reason,
                    GapReasonV1::LocalRetentionExpired | GapReasonV1::CaptureInterrupted
                ))),
            "{events:?}"
        );
        assert!(spool.deferred(100).unwrap().is_empty());
    }

    #[test]
    fn a_full_store_never_says_sharing_is_on_at_session_start() {
        crate::client_config::in_isolated_config_home(|config| {
            let spool = filled_spool(config, false);
            let (hub, url) = loopback(config, false);
            let shared = CaptureBinding {
                hub: url,
                capture_mode: CaptureModeV1::SharedConversation,
                ..binding(config)
            };
            let context = hook(&shared, &spool, "SessionStart", Some(&hub)).unwrap();
            assert!(context.contains("local capture store is full"), "{context}");
            assert!(
                context.contains("agentscm change-capture unconfigure --root"),
                "{context}"
            );
            assert!(!context.contains("sharing is on"), "{context}");
        });
    }

    /// Runs the capture hook for a Codex `payload` of the fixture session.
    fn codex_hook(binding: &CaptureBinding, spool: &LocalSpool, hub: &CaptureHub, payload: Value) {
        let input = payload.to_string();
        let context = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(super::capture_native(
                AgentHarnessV1::Codex,
                input.as_bytes(),
                &payload,
                binding,
                spool,
                Some(hub),
                super::NativeCapture::default(),
            ));
        assert_eq!(context, None);
    }

    #[test]
    fn additional_native_harnesses_keep_unpaired_tool_facts_and_model_without_history_or_usage() {
        use super::{NativeCapture, capture_native, find_history, history_root, native_hooks};
        crate::client_config::in_isolated_config_home(|config| {
            let (hub, url) = loopback(config, true);
            let history = history_under(&config.join("unrelated-history"));
            let bound = CaptureBinding {
                hub: url,
                capture_mode: CaptureModeV1::LocalConversation,
                claude_history_root: Some(config.join("unrelated-history")),
                ..binding(config)
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            for (agent, hint, payload, kind) in [
                (
                    "cursor",
                    None,
                    json!({"hook_event_name":"postToolUse","conversation_id":"session_fixture",
                    "tool_name":"Shell","tool_output":"visible output","transcript_path":history}),
                    CapturedEventKindV1::ToolFinished,
                ),
                (
                    "copilot",
                    Some("postToolUse"),
                    json!({"sessionId":"session_fixture","toolName":"bash",
                    "toolResult":{"resultType":"success","textResultForLlm":"visible output"},"transcriptPath":history}),
                    CapturedEventKindV1::ToolFinished,
                ),
                (
                    "gemini",
                    None,
                    json!({"hook_event_name":"AfterTool","session_id":"session_fixture",
                    "tool_name":"run_shell_command","tool_response":{"output":"visible output"},"transcript_path":history}),
                    CapturedEventKindV1::ToolFinished,
                ),
                (
                    "gemini",
                    None,
                    json!({"hook_event_name":"BeforeModel","session_id":"session_fixture",
                    "llm_request":{"model":"gemini-example","messages":["excluded-context"]},
                    "llm_response":{"usageMetadata":{"totalTokenCount":42}},"transcript_path":history}),
                    CapturedEventKindV1::SetupObserved,
                ),
            ] {
                let hook = native_hooks::normalize(agent, &payload, hint)
                    .unwrap()
                    .unwrap();
                assert!(history_root(hook.harness, config).is_none());
                assert!(find_history(config, "session_fixture", hook.harness).is_none());
                let directory = tempfile::tempdir_in(config).unwrap();
                let spool =
                    LocalSpool::open_with_limits(directory.path().join("spool"), SMALL).unwrap();
                for event in hook.events {
                    runtime.block_on(capture_native(
                        hook.harness,
                        &serde_json::to_vec(&event).unwrap(),
                        &event,
                        &bound,
                        &spool,
                        Some(&hub),
                        NativeCapture::default(),
                    ));
                }
                let pending = spool.pending(100).unwrap();
                let mut found = false;
                for envelope in pending {
                    envelope.validate().unwrap();
                    let CaptureEnvelopeV1::EventBatch(batch) = envelope else {
                        panic!(
                            "unpaired observations must produce neither usage nor action receipts"
                        );
                    };
                    assert_eq!(batch.session.harness, hook.harness);
                    for event in batch.events {
                        if event.kind != kind {
                            continue;
                        }
                        found = true;
                        if kind == CapturedEventKindV1::ToolFinished {
                            assert!(event.tool.as_ref().unwrap().request_id.is_none());
                            let body = spool
                                .read_artifact(event.artifact.as_ref().unwrap())
                                .unwrap();
                            assert!(String::from_utf8(body).unwrap().contains("visible output"));
                        } else {
                            assert_eq!(
                                event.setup.unwrap().model.as_deref(),
                                Some("gemini-example")
                            );
                            assert!(event.artifact.is_none());
                        }
                    }
                }
                assert!(found, "missing normalized {agent} observation");
            }
        });
    }

    fn codex_model_request() -> Value {
        json!({
            "session_id": "session_fixture", "hook_event_name": "PostModelRequest",
            "turn_id": "turn_1", "model": "model-fixture", "status": "completed",
            "token_usage": {
                "input_tokens": 1200, "cached_input_tokens": 1000, "output_tokens": 80,
                "reasoning_output_tokens": 30, "total_tokens": 1280,
            },
        })
    }

    #[test]
    fn codex_records_request_usage_and_a_turns_last_reply_for_the_sessions_work() {
        crate::client_config::in_isolated_config_home(|config| {
            let spool = LocalSpool::open_with_limits(config.join("spool"), SMALL).unwrap();
            let (hub, url) = loopback(config, true);
            let bound = CaptureBinding {
                hub: url,
                ..binding(config)
            };
            codex_hook(&bound, &spool, &hub, codex_model_request());
            codex_hook(
                &bound,
                &spool,
                &hub,
                json!({
                    "session_id": "session_fixture", "hook_event_name": "Stop",
                    "turn_id": "turn_1", "last_assistant_message": "Done.",
                }),
            );
            let pending = spool.pending(100).unwrap();
            let usage: Vec<_> = pending
                .iter()
                .filter_map(|envelope| match envelope {
                    CaptureEnvelopeV1::Usage(usage) => Some(usage),
                    _ => None,
                })
                .collect();
            assert_eq!(usage.len(), 1, "{pending:?}");
            assert_eq!(usage[0].work_id, "wrk_11111111111111111111111111111111");
            assert_eq!(
                (usage[0].input_tokens, usage[0].cache_read_input_tokens),
                (Some(200), Some(1000))
            );
            // The model request is usage only; the reply comes before the end of its turn.
            let kinds: Vec<_> = pending
                .iter()
                .filter_map(|envelope| match envelope {
                    CaptureEnvelopeV1::EventBatch(batch) => Some(batch),
                    _ => None,
                })
                .inspect(|batch| assert_eq!(batch.session.harness, AgentHarnessV1::Codex))
                .flat_map(|batch| batch.events.iter())
                .filter(|event| event.gap.is_none())
                .map(|event| event.kind)
                .collect();
            assert_eq!(
                kinds,
                [
                    CapturedEventKindV1::AssistantMessage,
                    CapturedEventKindV1::TurnEnded
                ]
            );
        });
    }

    #[test]
    fn a_codex_model_request_without_work_keeps_nothing() {
        crate::client_config::in_isolated_config_home(|config| {
            let spool = LocalSpool::open_with_limits(config.join("spool"), SMALL).unwrap();
            let (hub, url) = loopback(config, false);
            let bound = CaptureBinding {
                hub: url,
                ..binding(config)
            };
            codex_hook(&bound, &spool, &hub, codex_model_request());
            assert!(spool.pending(100).unwrap().is_empty());
            assert!(spool.deferred(100).unwrap().is_empty());
        });
    }

    /// The fixture session's Claude Code history file in a project folder under `root`, holding
    /// one request's usage.
    fn history_under(root: &Path) -> std::path::PathBuf {
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join("session_fixture.jsonl");
        let line = json!({
            "type": "assistant", "sessionId": "session_fixture", "uuid": "a1",
            "timestamp": "2026-11-01T10:00:00Z", "requestId": "req_1",
            "message": {"model": "model-fixture", "usage": {
                "input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 100,
            }},
        });
        std::fs::write(&path, format!("{line}\n")).unwrap();
        path
    }

    /// Starts the fixture Claude Code session with `transcript` as its history file, in a new
    /// store, and counts the usage reports capture wrote.
    fn usage_at_start(binding: &CaptureBinding, hub: &CaptureHub, transcript: &Path) -> usize {
        let name = format!(
            "spool-{}",
            std::fs::read_dir(&binding.root).unwrap().count()
        );
        let spool = LocalSpool::open_with_limits(binding.root.join(name), SMALL).unwrap();
        let payload = json!({
            "session_id": "session_fixture", "hook_event_name": "SessionStart",
            "source": "startup", "cwd": binding.root, "transcript_path": transcript,
        });
        let input = payload.to_string();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(super::capture_native(
                AgentHarnessV1::ClaudeCode,
                input.as_bytes(),
                &payload,
                binding,
                &spool,
                Some(hub),
                super::NativeCapture::default(),
            ));
        let pending = spool.pending(100).unwrap();
        pending
            .iter()
            .filter(|envelope| matches!(envelope, CaptureEnvelopeV1::Usage(_)))
            .count()
    }

    #[test]
    fn claude_usage_is_read_by_default_and_only_from_the_sessions_own_history() {
        crate::client_config::in_isolated_config_home(|config| {
            let (hub, url) = loopback(config, true);
            let bound = |history_root: Option<&str>| CaptureBinding {
                hub: url.clone(),
                claude_history_root: history_root.map(|root| config.join(root)),
                ..binding(config)
            };
            // No history root is set: Claude Code's own projects folder is read.
            let default = history_under(&config.join("claude/projects"));
            assert_eq!(usage_at_start(&bound(None), &hub, &default), 1);
            // A history file anywhere else is not.
            let elsewhere = history_under(&config.join("elsewhere"));
            assert_eq!(usage_at_start(&bound(None), &hub, &elsewhere), 0);
            // A binding's own history root replaces the default.
            assert_eq!(
                usage_at_start(&bound(Some("elsewhere")), &hub, &elsewhere),
                1
            );
            assert_eq!(usage_at_start(&bound(Some("elsewhere")), &hub, &default), 0);
        });
    }
}

#[cfg(test)]
#[path = "change_capture_cli_test.rs"]
mod delivery_upkeep_tests;
