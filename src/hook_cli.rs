//! `agentscm hook <agent>`: the client for command-hook agents. See docs/agents.md.
//!
//! Advisory by construction: whatever goes wrong, the process prints valid JSON for that agent
//! and exits 0, because some agents treat a non-zero exit or invalid JSON as "block the action".
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agentscm::clients::{CommandHooks, Event, Note, Refusal};
use agentscm::hook_relay::{self, Address, HookRequest, REPLY_BYTES, STDIN_BYTES};
use agentscm::hub::forge_http::{self, check_base_url, send};
use clap::Args;
use serde_json::{Value, json};

use crate::hub_cli::config_dir;
use crate::intent_cli::{HubFile, parse_hub_file, repo_root, token_for, valid_repo};
use crate::{client_config, client_config::Connection};

mod permission;
#[cfg(unix)]
mod shell_observation;

/// Under the shortest timeout an installer gives a hook (3 seconds), so the hook's own "could
/// not check" reply is printed before the host stops it.
const LIMIT: Duration = Duration::from_millis(2500);
/// Session start hooks are given 5 seconds, which leaves room to connect a checkout first
/// while still failing open inside the host kill limit.
const SESSION_START_LIMIT: Duration = Duration::from_millis(3500);
/// The watchdog's hard deadlines, from arming: past these the hook answers "coordination
/// unknown" itself, whatever the main thread or the runtime is blocked on.
const WATCHDOG_LIMIT: Duration = Duration::from_millis(2800);
const WATCHDOG_SESSION_START_LIMIT: Duration = Duration::from_millis(4500);
/// What work after the Hub's reply leaves of the deadline for the reply to be printed.
const AFTER_REPLY_HEADROOM: Duration = Duration::from_millis(150);
/// How long a session start waits for auto-connect before going on without it.
const AUTO_CONNECT_WAIT: Duration = Duration::from_millis(2500);
/// A failed auto-connect or renewal is not retried for this long.
const RETRY_EVERY: Duration = Duration::from_secs(5 * 60);

struct HookFailure {
    text: String,
    code: String,
    token_marker: Option<String>,
}

impl HookFailure {
    fn remote(envelope: agentscm::hub::error_envelope::ErrorEnvelope, token: &str) -> Self {
        Self::from_envelope(envelope).with_token(token)
    }

    fn from_envelope(envelope: agentscm::hub::error_envelope::ErrorEnvelope) -> Self {
        Self {
            text: envelope.render(),
            code: envelope.code,
            token_marker: None,
        }
    }

    fn with_token(mut self, token: &str) -> Self {
        use sha2::{Digest, Sha256};
        self.token_marker = Some(agentscm::store::hex_encode(&Sha256::digest(token)));
        self
    }

    fn hub_unreachable(url: &str, cause: &str) -> Self {
        let text = match hub_origin(url) {
            Some(origin) => format!("hub {origin} unreachable ({cause})"),
            None => format!("hub unreachable ({cause})"),
        };
        Self {
            text,
            code: agentscm::hub::error_envelope::ErrorCode::HubUnreachable
                .as_str()
                .into(),
            token_marker: None,
        }
    }

    /// The Hub was asked and did not answer in time: how long the hook waited, and how much of
    /// its budget local checks had used before the request left.
    fn request_timeout(url: &str, started: Instant, sent: Instant) -> Self {
        let waited = sent.elapsed().as_millis();
        let local = sent.saturating_duration_since(started).as_millis();
        let origin = hub_origin(url).map_or_else(|| "hub".to_owned(), |o| format!("hub {o}"));
        Self::timeout(format!(
            "{origin} did not answer within {waited} ms ({local} ms went to local checks first)"
        ))
    }

    /// The hook's budget ran out before the Hub was asked: nothing is known about the Hub.
    fn local_timeout(started: Instant) -> Self {
        Self::timeout(format!(
            "local checks took the hook's {} ms before the Hub was asked",
            started.elapsed().as_millis()
        ))
    }

    fn timeout(text: String) -> Self {
        Self {
            text,
            code: agentscm::hub::error_envelope::ErrorCode::RequestTimeout
                .as_str()
                .into(),
            token_marker: None,
        }
    }

    fn note_key(&self, session: &str) -> String {
        format!(
            "{}\0{session}\0{}",
            self.token_marker.as_deref().unwrap_or("local"),
            self.code
        )
    }
}

impl From<String> for HookFailure {
    fn from(text: String) -> Self {
        use agentscm::hub::error_envelope::ErrorCode;
        let code = match text.as_str() {
            "hub unreachable" => ErrorCode::HubUnreachable,
            "bad reply" => ErrorCode::InvalidResponse,
            "no token" | "no token for this hub; set AGENTSCM_HUB_TOKEN" => ErrorCode::Unauthorized,
            _ => ErrorCode::InvalidRequest,
        };
        Self {
            text,
            code: code.as_str().into(),
            token_marker: None,
        }
    }
}

impl From<&str> for HookFailure {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

#[derive(Debug, Args)]
pub struct HookArgs {
    /// Agent name, followed by explicit --hub-url/--repo routing or local
    /// --client-connection routing. The modes cannot be combined.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

pub async fn run(args: HookArgs) {
    run_unparsed(args.args).await
}

/// A host that dropped a hook's argv must not turn CLI usage (exit 2) into a tool refusal.
pub fn missing_arguments_reply() -> Option<Value> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return None;
    }
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    if std::thread::Builder::new()
        .name("agentscm-hook-input".into())
        .spawn(move || {
            let hook = read_stdin()
                .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
                .filter(|payload| {
                    let named = payload["hook_event_name"].as_str().is_some_and(|event| {
                        !event.is_empty()
                            && event.len() <= 64
                            && event.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    });
                    let copilot_tool = payload["sessionId"].as_str().is_some()
                        && payload["toolName"].as_str().is_some()
                        && payload.get("toolArgs").is_some();
                    (named || copilot_tool) && session_of(payload).is_some()
                })
                .map(|payload| {
                    // Older Claude Code plugins used a separate args field that some
                    // hosts dropped. Give those sessions the same setup remedy.
                    if cfg!(unix)
                        && payload["hook_event_name"] == "SessionStart"
                        && std::env::var_os("CLAUDE_PROJECT_DIR").is_some_and(|dir| !dir.is_empty())
                    {
                        json!({"systemMessage": "AgentSCM: Claude Code did not pass the hook arguments. Run `agentscm client setup --agent claude`, then restart Claude Code."})
                    } else {
                        json!({})
                    }
                });
            let _ = send.send(hook);
        })
        .is_err()
    {
        return None;
    }
    receive
        .recv_timeout(Duration::from_millis(200))
        .ok()
        .flatten()
}

/// A thread that answers for a hook whose main thread is stuck. `hook` and `coordinate` run on
/// the main thread, so sync file work there ignores `tokio::time::timeout`; this thread does not.
struct Watchdog {
    agent: String,
    armed_at: Instant,
    limits: (Duration, Duration),
    state: std::sync::Mutex<WatchState>,
    /// Whoever sets this writes the one reply line; the other never writes.
    replied: std::sync::atomic::AtomicBool,
}

struct WatchState {
    deadline: Instant,
    armed: bool,
    payload: Value,
}

static WATCHDOG: std::sync::OnceLock<std::sync::Arc<Watchdog>> = std::sync::OnceLock::new();

impl Watchdog {
    /// `reply` gets the fail-open reply when the deadline passes; production prints it and exits.
    fn spawn(
        agent: &str,
        limits: (Duration, Duration),
        reply: impl Fn(Value) + Clone + Send + 'static,
    ) -> std::sync::Arc<Self> {
        let armed_at = Instant::now();
        let dog = std::sync::Arc::new(Self {
            agent: agent.to_owned(),
            armed_at,
            limits,
            state: std::sync::Mutex::new(WatchState {
                deadline: armed_at + limits.0,
                armed: true,
                payload: Value::Null,
            }),
            replied: std::sync::atomic::AtomicBool::new(false),
        });
        let watcher = dog.clone();
        let on_expiry = reply.clone();
        let spawned = std::thread::Builder::new()
            .name("agentscm-hook-watchdog".into())
            .spawn(move || {
                loop {
                    // The expiry check and the claim share the lock `disarm` takes, so a hold
                    // never begins after the watchdog has decided to answer.
                    let payload = {
                        let state = watcher.state.lock().unwrap_or_else(|e| e.into_inner());
                        if !state.armed {
                            return;
                        }
                        let left = state.deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            if !watcher.claim() {
                                return;
                            }
                            Some(state.payload.clone())
                        } else {
                            drop(state);
                            std::thread::sleep(left.min(Duration::from_millis(20)));
                            None
                        }
                    };
                    if let Some(payload) = payload {
                        on_expiry(watchdog_reply(&watcher.agent, &payload));
                        return;
                    }
                }
            });
        if let Err(error) = spawned {
            // No thread to enforce the deadline: answer now. A fail-open reply cannot block the
            // host, and a stuck hook without a watchdog could. Stdin is unread, so the reply
            // cannot be event-specific.
            eprintln!("AgentSCM: hook watchdog unavailable ({error}); answering fail-open now");
            if dog.claim() {
                reply(watchdog_reply(agent, &Value::Null));
            }
        }
        dog
    }

    /// True once for the caller that may write the reply.
    fn claim(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.replied
            .compare_exchange(false, true, SeqCst, SeqCst)
            .is_ok()
    }

    /// The payload is parsed: a session start gets the longer deadline.
    fn observe(&self, payload: &Value) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if is_session_start(&self.agent, payload) {
            state.deadline = self.armed_at + self.limits.1;
        }
        state.payload = payload.clone();
    }

    /// The hook may now hold legitimately long (a permission answer); the watchdog never fires.
    /// False when it already claimed the reply: the caller must not hold, the process is exiting.
    fn disarm(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.replied.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        state.armed = false;
        true
    }

    fn armed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).armed
    }
}

/// Reads no file, so it cannot block. `payload` is the normalized one, so the event resolves as
/// it does on the normal path.
fn watchdog_reply(agent: &str, payload: &Value) -> Value {
    let reply = context_reply(
        agent,
        payload,
        "AgentSCM: coordination unknown (the hook ran out of time); this action was not checked.",
    );
    let decided = table(agent).is_some_and(|table| {
        table.refusal == Refusal::DecisionRequired
            && table_event(table, payload) == Some(Event::PreTool)
    });
    if decided { with_decision(reply) } else { reply }
}

fn watchdog_observe(payload: &Value) {
    if let Some(dog) = WATCHDOG.get() {
        dog.observe(payload);
    }
}

/// Whether this process is a hook still inside its deadline, so a route check may be shared.
fn watchdog_armed() -> bool {
    WATCHDOG.get().is_some_and(|dog| dog.armed())
}

/// False when the watchdog is already answering: park instead of holding.
fn watchdog_disarm() -> bool {
    WATCHDOG.get().is_none_or(|dog| dog.disarm())
}

/// Starts the deadline clock; `main` calls it before building the runtime. Later calls do nothing.
pub fn arm_watchdog(args: &[String]) {
    WATCHDOG.get_or_init(|| {
        Watchdog::spawn(
            &parse_args(args).0,
            (WATCHDOG_LIMIT, WATCHDOG_SESSION_START_LIMIT),
            |reply| print_and_exit(&reply),
        )
    });
}

#[derive(Clone, Copy)]
struct RouteFlags {
    client_connection: bool,
    destination_args: bool,
    no_auto_claim: bool,
}

/// Never returns: prints the agent's reply and exits 0.
pub async fn run_unparsed(args: Vec<String>) -> ! {
    crate::client_session::memoize_for_hook();
    arm_watchdog(&args);
    let (agent, flag_url, repo) = parse_args(&args);
    let flags = RouteFlags {
        client_connection: args.iter().any(|arg| arg == "--client-connection"),
        destination_args: args.iter().any(|arg| {
            ["--hub-url", "--repo"].iter().any(|flag| {
                arg == *flag
                    || arg
                        .strip_prefix(*flag)
                        .is_some_and(|rest| rest.starts_with('='))
            })
        }),
        no_auto_claim: args.iter().any(|arg| arg == "--no-auto-claim"),
    };
    let reply = hook(
        &agent,
        flag_url,
        repo,
        flags,
        hold_limit(&args),
        hook_event_hint(&args),
    )
    .await;
    // The watchdog is writing its reply and exiting; never print a second line.
    if WATCHDOG.get().is_some_and(|dog| !dog.claim()) {
        loop {
            std::thread::park();
        }
    }
    print_and_exit(&reply)
}

fn print_and_exit(reply: &Value) -> ! {
    let mut out = std::io::stdout();
    // Ignore write errors (a closed pipe must not panic or change the exit code).
    let _ = writeln!(out, "{reply}");
    let _ = out.flush();
    std::process::exit(0)
}

/// The agent name (first argument that is not a flag), `--hub-url` and `--repo` (kept only when
/// it is a valid `owner/name`). Unknown flags are ignored.
fn parse_args(args: &[String]) -> (String, Option<String>, Option<String>) {
    let mut agent = None;
    let mut url = None;
    let mut repo = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--hub-url" {
            url = rest.next().cloned();
        } else if let Some(value) = arg.strip_prefix("--hub-url=") {
            url = Some(value.to_owned());
        } else if arg == "--repo" {
            repo = rest.next().cloned();
        } else if let Some(value) = arg.strip_prefix("--repo=") {
            repo = Some(value.to_owned());
        } else if arg == "--hook-event" {
            // The configured native event is not a positional agent name.
            let _ = rest.next();
        } else if !arg.starts_with('-') && agent.is_none() {
            agent = Some(arg.clone());
        }
    }
    (
        agent.unwrap_or_default(),
        url,
        repo.filter(|r| valid_repo(r)),
    )
}

/// `--hold-limit SECS`: the host's limit for this hook, which the plugin entry states beside the
/// timeout it gives the hook. An entry written before it has none, so its hook never holds.
fn hold_limit(args: &[String]) -> Option<Duration> {
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let value = match arg.strip_prefix("--hold-limit") {
            Some("") => rest.next().map(String::as_str),
            Some(value) => value.strip_prefix('='),
            None => continue,
        };
        return value?.parse().ok().map(Duration::from_secs);
    }
    None
}

/// A configured event hint for hosts whose native payload omits it. Ambiguous or malformed
/// hints disable capture; they never change the native payload used by coordination.
fn hook_event_hint(args: &[String]) -> std::result::Result<Option<String>, ()> {
    let mut found = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let value = match arg.strip_prefix("--hook-event") {
            Some("") => rest.next().map(String::as_str),
            Some(value) if value.starts_with('=') => value.strip_prefix('='),
            _ => continue,
        }
        .ok_or(())?;
        if found.is_some()
            || value.is_empty()
            || value.len() > 64
            || !value.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            return Err(());
        }
        found = Some(value.to_owned());
    }
    Ok(found)
}

async fn hook(
    agent: &str,
    flag_url: Option<String>,
    repo: Option<String>,
    flags: RouteFlags,
    hold_limit: Option<Duration>,
    event_hint: std::result::Result<Option<String>, ()>,
) -> Value {
    // grok also runs Claude Code's and Cursor's hook files, and sets this for every hook it runs;
    // its own hooks report the session.
    if matches!(agent, "claude" | "cursor") && std::env::var_os("GROK_HOOK_EVENT").is_some() {
        return json!({});
    }
    let table = table(agent);
    let started = Instant::now();
    let read = tokio::time::timeout(LIMIT, tokio::task::spawn_blocking(read_stdin)).await;
    let Ok(Ok(Some(body))) = read else {
        return unreadable_payload_output(agent);
    };
    let mut payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let capture_payload = std::sync::Arc::new(payload.clone());
    // Recover start-only session identities before fencing an end, without an intervening await.
    if let Some(table) = table {
        prepare_table_payload(table, &mut payload);
    }
    watchdog_observe(&payload);
    // Known secret values load from the agent's checkout, not wherever the host started the hook.
    agentscm::known_secrets::set_root(&cwd_of(&payload));
    let decided = table.is_some_and(|table| {
        let event = table_event(table, &payload);
        table.refusal == Refusal::DecisionRequired
            && (event == Some(Event::PreTool)
                || (event.is_none()
                    && (!payload.is_object()
                        || payload.get("tool_name").is_some()
                        || payload.get("toolCall").is_some())))
    });
    let reply = answer(
        agent,
        (flag_url, repo),
        flags,
        hold_limit,
        event_hint,
        started,
        (body, payload),
        capture_payload,
    )
    .await;
    if decided { with_decision(reply) } else { reply }
}

/// Fail-open output when hook stdin timed out or could not be read. Agents whose tool hook must
/// always emit a decision receive `{"decision": "allow"}` so an unreadable payload never fails closed.
pub(crate) fn unreadable_payload_output(agent: &str) -> Value {
    let reply = unknown_output(agent, &Value::Null, "payload unreadable");
    if table(agent).is_some_and(|table| table.refusal == Refusal::DecisionRequired) {
        with_decision(reply)
    } else {
        reply
    }
}

/// An agent whose tool hook must always decide gets `allow` where AgentSCM refused nothing:
/// the call goes on to the agent's next hook or its own permission policy.
fn with_decision(mut reply: Value) -> Value {
    if let Some(top) = reply.as_object_mut() {
        top.entry("decision").or_insert_with(|| json!("allow"));
    }
    reply
}

#[cfg(unix)]
pub(crate) fn session_start_attention_note(
    agent: &str,
    root: &Path,
    config: Option<&Path>,
) -> Option<String> {
    if let Some(config) = config
        && let Ok(state) = crate::client_update::load_state(config)
        && let Some(attn) = state
            .manual_attention
            .iter()
            .find(|item| item.agent.eq_ignore_ascii_case(agent))
    {
        return Some(if attn.kind == "codex_hooks_changed" {
            format!("AgentSCM: {} {}", attn.summary, attn.action)
        } else if agent.eq_ignore_ascii_case("claude") {
            format!(
                "AgentSCM: automatic Claude Code plugin refresh failed ({}). {}",
                attn.summary, attn.action
            )
        } else {
            format!(
                "AgentSCM: automatic {} integration refresh failed ({}). {}",
                attn.agent, attn.summary, attn.action
            )
        });
    }
    if agent.eq_ignore_ascii_case("claude")
        && crate::client_plugin::claude_plugin_is_older(root) == Some(true)
    {
        Some("AgentSCM: the installed Claude Code plugin is older than this binary. Run `agentscm client setup --agent claude`, then restart Claude Code. This version also holds an agent to the steps of the workflow a repository adopted.".into())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
async fn answer(
    agent: &str,
    (flag_url, repo): (Option<String>, Option<String>),
    flags: RouteFlags,
    hold_limit: Option<Duration>,
    event_hint: std::result::Result<Option<String>, ()>,
    started: Instant,
    (body, mut payload): (Vec<u8>, Value),
    capture_payload: std::sync::Arc<Value>,
) -> Value {
    let RouteFlags {
        client_connection,
        destination_args,
        ..
    } = flags;
    #[cfg(not(unix))]
    let _ = (capture_payload, destination_args);
    let end_cleanup = if matches!(
        payload["hook_event_name"].as_str(),
        Some("SessionEnd" | "sessionEnd")
    ) && let (Some(session), Ok(config)) = (session_of(&payload), config_dir())
    {
        let at = agentscm::hub::store::unix_now();
        crate::client_session::cleanup_fence(&config, session)
            .ok()
            .map(|fence| (config, fence, at))
    } else {
        None
    };
    let configured = agent;
    let Some(agent) = crate::client_session::hook_agent(configured, &payload).await else {
        eprintln!(
            "AgentSCM: coordination unknown (inherited hook host is ambiguous or unsupported)"
        );
        return json!({});
    };
    #[cfg(unix)]
    if configured == "claude" && agent == "cursor" && client_connection && !destination_args {
        let root = payload["workspace_roots"][0]
            .as_str()
            .filter(|root| !root.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| cwd_of(&payload));
        let event = payload["hook_event_name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if tokio::time::timeout(
            Duration::from_millis(200),
            tokio::task::spawn_blocking(move || {
                crate::client_setup::cursor_hook_registered(&root, &event)
            }),
        )
        .await
        .is_ok_and(|result| result.is_ok_and(|found| found))
        {
            return json!({});
        }
    }
    // Cursor names a reply apart from the end of its turn: the reply waits here for that end.
    // Keep its original full reply for capture before this coordination-only tail is updated.
    let cursor_reply = if agent == "cursor"
        && client_connection
        && let Ok(config) = config_dir()
    {
        keep_reply(&config, &mut payload)
    } else {
        false
    };
    let payload = std::sync::Arc::new(payload);
    let end_contexts = matches!(
        payload["hook_event_name"].as_str(),
        Some("SessionEnd" | "sessionEnd")
    )
    .then(|| {
        end_cleanup
            .as_ref()
            .map(|(_, fence, _)| (fence.end_contexts().to_vec(), fence.complete()))
            .unwrap_or_default()
    });
    let session_start = is_session_start(agent, &payload);
    if client_connection
        && let Some((config, fence, at)) = &end_cleanup
        && remember_session_end_in(config, agent, &payload, fence, *at).is_err()
    {
        eprintln!("AgentSCM: terminal observation could not be retained; coordination is unknown.");
    }
    // Capture and host recording finish before the host's hook timeout.
    let budget = started
        + if session_start {
            CAPTURE_SESSION_START_BUDGET
        } else {
            CAPTURE_BUDGET
        };
    #[cfg(unix)]
    let attention_check = (client_connection && session_start && !destination_args).then(|| {
        let root = cwd_of(&payload);
        let config = config_dir().ok();
        let agent = agent.to_owned();
        tokio::task::spawn_blocking(move || {
            session_start_attention_note(&agent, &root, config.as_deref())
        })
    });
    let host_session = host_session(agent, &payload, budget);
    #[cfg(unix)]
    let wants_capture = client_connection
        && event_hint.as_ref().is_ok_and(|hint| {
            crate::change_capture_cli::captured_harness(agent, &capture_payload, hint.as_deref())
                .is_some()
        });
    // Change capture is built for Unix only. Elsewhere the hook coordinates and captures nothing.
    #[cfg(not(unix))]
    let wants_capture = false;
    #[cfg(unix)]
    let spawn_capture = || {
        let (agent, body, payload, hint) = (
            agent.to_owned(),
            body.clone(),
            std::sync::Arc::clone(&capture_payload),
            event_hint.as_ref().ok().and_then(|hint| hint.clone()),
        );
        // Spool locks and source reads must not occupy the workers driving the hook deadline.
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?
                .block_on(capture(agent, body, payload, budget, hint))
        })
    };
    // Never called: nothing wants capture where it is not built.
    #[cfg(not(unix))]
    let spawn_capture = || tokio::spawn(std::future::ready(None::<String>));
    // At session start coordination may connect the checkout first, so capture follows it there
    // and runs beside it otherwise.
    let early = (wants_capture && !session_start).then(spawn_capture);
    // Events only capture needs never reach the Hub's hook.
    let hook_event = payload["hook_event_name"]
        .as_str()
        .or_else(|| event_hint.as_ref().ok().and_then(|hint| hint.as_deref()))
        .unwrap_or("");
    let reply = if cursor_reply {
        json!({})
    } else if let Some(veto) = evaluate_pre_compact(agent, hook_event, &payload) {
        veto
    } else if client_connection
        && capture_only(agent, hook_event)
        && !observes_shell(agent, &payload)
        // Native failure events also close delegated calls, without shell observation.
        && !(matches!(agent, "claude" | "codex" | "copilot")
            && payload["hook_event_name"] == "PostToolUseFailure"
            && agentscm::hub::hook::is_in_flight_tool(
                payload["tool_name"].as_str().unwrap_or(""),
            ))
    {
        fail_open(agent, &payload, None)
    } else {
        coordinate(
            agent,
            flag_url,
            repo,
            flags,
            body.clone(),
            std::sync::Arc::clone(&payload),
            end_contexts,
            started,
        )
        .await
    };
    let capture = early.or_else(|| (wants_capture && session_start).then(spawn_capture));
    let reply = match capture {
        Some(capture) => {
            let remaining = budget.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, capture).await {
                Ok(Ok(Some(context))) => {
                    within_context_limit(with_note(reply, agent, &payload, &context))
                }
                _ => reply,
            }
        }
        None => reply,
    };
    // User-turn suffix-only live-worktree discovery slice (#1154): never mutates systemMessage
    // or static system prefixes, preserving 0.1x prompt-cache reads.
    let reply = if !refuses(&reply)
        && agent == "cursor"
        && matches!(
            payload["hook_event_name"].as_str(),
            Some("beforeSubmitPrompt" | "sessionStart" | "postToolUse" | "sessionEnd")
        )
        && let (Ok(config), Some(session)) = (config_dir(), session_of(&payload))
    {
        use crate::discovery_slice::{observe_cursor_hook, shared_cache};
        use crate::savings_ledger::{SavingsKind, record_event};
        let root = repo_root(&cwd_of(&payload)).unwrap_or_else(|| cwd_of(&payload));
        if let Some(slice) = observe_cursor_hook(shared_cache(), &config, session, &root, &payload)
        {
            record_event(&config, session, SavingsKind::DiscoverySlice);
            within_context_limit(with_local_note(reply, agent, &payload, &slice))
        } else {
            reply
        }
    } else if !refuses(&reply)
        && agent != "cursor"
        && agent != "copilot"
        && payload["hook_event_name"]
            .as_str()
            .is_some_and(crate::discovery_slice::is_user_prompt_event)
    {
        let root = repo_root(&cwd_of(&payload)).unwrap_or_else(|| cwd_of(&payload));
        match crate::discovery_slice::observe_prompt_hook(
            crate::discovery_slice::shared_cache(),
            &root,
            &payload,
        ) {
            Some(slice) => {
                if let (Ok(config), Some(session)) = (config_dir(), session_of(&payload)) {
                    crate::savings_ledger::record_event(
                        &config,
                        session,
                        crate::savings_ledger::SavingsKind::DiscoverySlice,
                    );
                }
                within_context_limit(with_local_note(reply, agent, &payload, &slice))
            }
            None => reply,
        }
    } else {
        reply
    };
    // Cursor `preCompact` is observational-only and supplies real context utilization fields;
    // emit its documented `user_message` advisory below the ceiling without recording a veto.
    let reply = if !refuses(&reply)
        && agent == "cursor"
        && payload["hook_event_name"] == "preCompact"
        && let Some(advisory) = observe_cursor_pre_compact(&payload)
    {
        with_cursor_user_message(reply, &advisory)
    } else {
        reply
    };
    let reply = if !refuses(&reply)
        && let (Ok(config), Some(session)) = (config_dir(), session_of(&payload))
    {
        let root = repo_root(&cwd_of(&payload)).unwrap_or_else(|| cwd_of(&payload));
        let edited: Vec<String> = edit_paths(agent, &payload)
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.path)
            .collect();
        match crate::thrash_breaker::observe_hook(&config, agent, session, &root, &payload, &edited)
        {
            Some(manifest) => {
                crate::savings_ledger::record_event(
                    &config,
                    session,
                    crate::savings_ledger::SavingsKind::ThrashHalt,
                );
                let updated = if matches!(agent, "claude" | "codex")
                    && payload["hook_event_name"]
                        .as_str()
                        .is_some_and(|e| e.starts_with("PostToolUse"))
                {
                    with_post_context(reply, agent, &payload, &manifest)
                } else {
                    with_local_note(reply, agent, &payload, &manifest)
                };
                within_context_limit(updated)
            }
            None => reply,
        }
    } else {
        reply
    };
    let reply = match (client_connection && !refuses(&reply))
        .then(|| fetch_ctx(agent, &payload, budget))
    {
        Some(f) => match f.await {
            Some((true, c)) => within_context_limit(with_post_context(reply, agent, &payload, &c)),
            Some((false, c)) => within_context_limit(with_local_note(reply, agent, &payload, &c)),
            None => reply,
        },
        None => reply,
    };
    #[cfg(unix)]
    let reply = {
        let mut reply = reply;
        if let Some(check) = attention_check
            && let Ok(Ok(Some(note))) = tokio::time::timeout_at(budget.into(), check).await
        {
            if matches!(agent, "claude" | "codex" | "copilot" | "gemini") {
                if let Some(fields) = reply.as_object_mut() {
                    let message = match fields.get("systemMessage").and_then(Value::as_str) {
                        Some(existing) if !existing.is_empty() => format!("{note}\n\n{existing}"),
                        _ => note,
                    };
                    let fitted = agentscm::hub::hook::fit_context(
                        &message,
                        agentscm::hub::hook::CONTEXT_LIMIT,
                    );
                    fields.insert("systemMessage".into(), json!(fitted));
                }
            } else {
                reply = within_context_limit(with_local_note(reply, agent, &payload, &note));
            }
        }
        reply
    };
    if matches!(
        payload["hook_event_name"].as_str(),
        Some("SessionEnd" | "sessionEnd")
    ) && let (Ok(config), Some(session)) = (config_dir(), session_of(&payload))
        && let Some(receipt) = crate::savings_ledger::session_end_receipt(&config, session)
    {
        eprintln!("{receipt}");
    }
    // The record is written beside the Hub call; the process must not exit before it is.
    if let Some(recording) = host_session {
        let remaining = budget.saturating_duration_since(Instant::now());
        let _ = tokio::time::timeout(remaining, recording).await;
    }
    #[cfg(unix)]
    let reply = if client_connection
        && session_start
        && !destination_args
        && Instant::now() < budget
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Some(installed) = crate::client_service::installed_version_in(&home)
        && let Ok(config) = config_dir()
    {
        let installed_for_scan = installed.clone();
        let scan = tokio::task::spawn_blocking(move || {
            crate::client_session::stale_mcp_proxies(&home, &config, &installed_for_scan)
        });
        match tokio::time::timeout_at(budget.into(), scan).await {
            Ok(Ok(Some(stale))) => {
                match stale_mcp_context_note(&installed, &stale, session_of(&payload)) {
                    Some(note) => {
                        within_context_limit(with_local_note(reply, agent, &payload, &note))
                    }
                    None => reply,
                }
            }
            _ => reply,
        }
    } else {
        reply
    };
    let reply = if session_start {
        append_repo_constraints(reply, agent, &payload, &cwd_of(&payload))
    } else {
        reply
    };
    if let Some((config, fence, _)) = end_cleanup {
        let _ = crate::client_session::forget(&config, &fence);
    }
    // The prompt is on screen and stays usable: offer it to the Hub and wait for the person's
    // decision there. Any failure returns `reply`, which carries no decision.
    if permission::applies(agent, client_connection, &payload) {
        if !watchdog_disarm() {
            // The watchdog is writing its reply and exiting; never hold or print a second line.
            loop {
                std::thread::park();
            }
        }
        return permission::await_answer(agent, &payload, started, reply, hold_limit).await;
    }
    reply
}

/// Change capture for one call of the plugin's hook, run beside coordination: context for the
/// session, when capture has some.
#[cfg(unix)]
async fn capture(
    agent: String,
    body: Vec<u8>,
    payload: std::sync::Arc<Value>,
    budget: Instant,
    event_hint: Option<String>,
) -> Option<String> {
    if matches!(agent.as_str(), "cursor" | "copilot" | "gemini") {
        let hook = agentscm::change_capture::native_hooks::normalize(
            &agent,
            &payload,
            event_hint.as_deref(),
        )
        .ok()
        .flatten()?;
        let connections = client_config::load().ok()?;
        let (connection, checkout, _) =
            select_client_checkout(&agent, &payload, &connections).ok()?;
        if !is_current_in_once(&connection, &checkout) {
            return None;
        }
        let mut context = None;
        for event in hook.events {
            let input = serde_json::to_vec(&event).ok()?;
            let (captured, _) = crate::change_capture_cli::plugin_capture(
                hook.harness,
                &input,
                &event,
                checkout.clone(),
                connection.clone(),
                budget.into(),
            )
            .await;
            if context.is_none() {
                context = captured;
            }
        }
        // These hosts have no vetted retrospective reader or source-authenticated fanout.
        return context;
    }
    let harness = crate::change_capture_cli::captured_harness(&agent, &payload, None)?;
    let routed = route_client(&agent, &payload).ok();
    let mut default = None;
    let mut context = None;
    if let Some(routed) = routed {
        let namespace = (
            routed.connection.hub.clone(),
            routed.connection.repo.clone(),
        );
        let (captured, target) = crate::change_capture_cli::plugin_capture(
            harness,
            &body,
            &payload,
            routed.checkout,
            routed.connection,
            budget.into(),
        )
        .await;
        context = captured;
        default = target.map(|target| (namespace, target));
    }
    if matches!(agent.as_str(), "codex" | "claude")
        && let (Some(session), Ok(config), Ok(connections)) =
            (session_of(&payload), config_dir(), client_config::load())
    {
        let tool = matches!(
            payload["hook_event_name"].as_str(),
            Some("PreToolUse" | "PostToolUse" | "PostToolUseFailure")
        );
        for association in crate::client_session::capture_associations(&config, session)
            .iter()
            .filter(|association| association.harness == harness)
        {
            // The default route already handled this literal event. Tool claims can retain an
            // older Work route, so those use each association's exact phase dedup instead.
            if !needs_associated_capture(association, default.as_ref(), tool) {
                continue;
            }
            let Some((connection, _)) =
                client_config::connection_for_checkout(&connections, &association.checkout).filter(
                    |(connection, _)| {
                        connection.hub == association.hub
                            && connection.repo.eq_ignore_ascii_case(&association.repo)
                            && client_config::is_current_in(connection, &association.checkout)
                    },
                )
            else {
                continue;
            };
            crate::change_capture_cli::plugin_capture_for_work(
                harness,
                &body,
                &payload,
                association.checkout.clone(),
                connection.clone(),
                budget.into(),
                Some(association),
            )
            .await;
        }
    }
    context
}

fn needs_associated_capture(
    association: &crate::client_session::CaptureAssociation,
    default: Option<&((String, String), agentscm::change_record::CaptureTargetV1)>,
    tool: bool,
) -> bool {
    tool || !default.is_some_and(|((hub, repo), target)| {
        association.hub == *hub
            && association.repo.eq_ignore_ascii_case(repo)
            && association.work_id == target.work_id
            && association.generation == target.generation
    })
}

/// Keeps the record that the checkout's MCP server reads to name its calls with this
/// conversation's session ([`crate::client_session`]): written when the session starts, dropped
/// when it ends. Only an ID the Hub would accept as a session is recorded.
fn host_session(
    agent: &str,
    payload: &Value,
    deadline: Instant,
) -> Option<tokio::task::JoinHandle<()>> {
    let session = session_of(payload)
        .filter(|id| id.len() <= 128 && !id.chars().any(char::is_control))?
        .to_owned();
    let config = config_dir().ok()?;
    if is_session_start(agent, payload) {
        return Some(tokio::task::spawn_blocking(move || {
            crate::client_session::record(&config, &session, deadline);
        }));
    }
    None
}

fn remember_session_end_in(
    config: &Path,
    agent: &str,
    payload: &Value,
    fence: &crate::client_session::CleanupFence,
    at: i64,
) -> Result<(), String> {
    if matches!(
        payload["hook_event_name"].as_str(),
        Some("SessionEnd" | "sessionEnd")
    ) && session_of(payload).is_some()
    {
        crate::client_cooperation::remember_end(config, agent, fence, at)
            .map_err(|_| "terminal observation unavailable".to_owned())?;
    }
    Ok(())
}

/// Remembers which connection this session's hooks route to, so the checkout's MCP server names
/// the same agent. Best effort and unchanged records are not rewritten: a failure leaves the
/// MCP server on its default connection and never touches the hook's reply. The event that ends
/// the session writes nothing: it has just dropped the record.
fn record_session_route(payload: &Value, connection: &Connection) {
    if let Ok(config) = config_dir() {
        record_session_route_in(&config, payload, connection);
    }
}

fn record_session_route_in(config: &Path, payload: &Value, connection: &Connection) {
    let ended = matches!(
        payload["hook_event_name"].as_str(),
        Some("SessionEnd" | "sessionEnd")
    );
    if let Some(session) = session_of(payload)
        .filter(|id| id.len() <= 128 && !id.chars().any(char::is_control))
        .filter(|_| !ended)
    {
        let _ = crate::client_session::record_route(
            config,
            session,
            &connection.hub,
            &connection.repo,
            &connection.root,
        );
    }
}

/// A shell tool call of an agent whose before and after events the client observes the working
/// tree around (Claude Code and Codex). Its failure event is then sent to the Hub too.
fn observes_shell(agent: &str, payload: &Value) -> bool {
    matches!(agent, "claude" | "codex")
        && matches!(
            payload["hook_event_name"].as_str(),
            Some("PreToolUse" | "PostToolUse" | "PostToolUseFailure")
        )
        && agentscm::hub::hook::is_shell_tool(payload["tool_name"].as_str().unwrap_or(""))
}

/// Stores the working tree before a shell call, or on its end returns what changed in it as the
/// `observed` field of the Hub payload (none when nothing did). Runs Git, so off the async
/// threads, and within its own bounded deadline.
#[cfg(unix)]
async fn observe_shell(
    agent: &str,
    payload: &Value,
    checkout: &Path,
    hook_deadline: Instant,
) -> Option<Value> {
    use shell_observation::{
        Outcome, POST_DIFF, PRE_SNAPSHOT, bounded, is_background, local_error, post, pre,
    };
    let before = payload["hook_event_name"] == "PreToolUse";
    if is_background(payload) {
        // Nothing to compare: the call goes on after this event.
        return (!before)
            .then(|| Outcome::Unknown("background").to_json())
            .flatten();
    }
    let (Ok(config), Some(session)) = (config_dir(), session_of(payload)) else {
        return local_error(payload);
    };
    let session = session.to_owned();
    let id = bounded_string(&payload["tool_use_id"], 256).map(str::to_owned);
    let (agent, checkout) = (agent.to_owned(), checkout.to_owned());
    let failed = local_error(payload);
    let observed = tokio::task::spawn_blocking(move || {
        let git = git_exe();
        if before {
            let deadline = bounded(PRE_SNAPSHOT, hook_deadline);
            pre(
                &config,
                &agent,
                &session,
                id.as_deref(),
                &checkout,
                &git,
                deadline,
            );
            return None;
        }
        let deadline = bounded(POST_DIFF, hook_deadline);
        post(
            &config,
            &agent,
            &session,
            id.as_deref(),
            &checkout,
            &git,
            deadline,
        )
        .to_json()
    })
    .await;
    // A task that did not finish says so on a call's end, never "no change".
    observed.unwrap_or(failed)
}

/// How long capture may take from the plugin hook's start: the host stops the hook at 3 seconds
/// (5 at session start), and the reply still has to be printed.
const CAPTURE_BUDGET: Duration = Duration::from_millis(2500);
const CAPTURE_SESSION_START_BUDGET: Duration = Duration::from_millis(4000);

fn is_pre_compact_event(event: &str) -> bool {
    matches!(event, "PreCompact" | "preCompact" | "PreCompress")
}

fn compact_u64_field(payload: &Value, name: &str) -> Option<u64> {
    payload
        .get(name)
        .or_else(|| payload.get("compaction").and_then(|c| c.get(name)))
        .or_else(|| payload.get("context").and_then(|c| c.get(name)))
        .and_then(Value::as_u64)
}

fn compact_bool_field(payload: &Value, name: &str) -> bool {
    payload
        .get(name)
        .or_else(|| payload.get("compaction").and_then(|c| c.get(name)))
        .or_else(|| payload.get("context").and_then(|c| c.get(name)))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn evaluate_pre_compact(agent: &str, event: &str, payload: &Value) -> Option<Value> {
    let config = config_dir().ok();
    evaluate_pre_compact_in(agent, event, payload, config.as_deref())
}

fn evaluate_pre_compact_in(
    agent: &str,
    event: &str,
    payload: &Value,
    savings_config: Option<&Path>,
) -> Option<Value> {
    if !is_pre_compact_event(event) {
        return None;
    }
    let cached = compact_u64_field(payload, "cached_prefix_tokens")?;
    let post = compact_u64_field(payload, "post_compaction_tokens")?;
    let remaining = compact_u64_field(payload, "remaining_turns").unwrap_or(3);
    let advisory = crate::client_mcp::compaction_veto_advisory(cached, post, remaining)?;
    // Only record a measured CompactVeto when the host explicitly confirms compaction was
    // blocked/vetoed — a passive advisory alone does not stop compaction.
    let compaction_blocked =
        compact_bool_field(payload, "compaction_blocked") || compact_bool_field(payload, "vetoed");
    if compaction_blocked
        && let (Some(config), Some(session)) = (savings_config, session_of(payload))
    {
        crate::savings_ledger::record_event(
            config,
            session,
            crate::savings_ledger::SavingsKind::CompactVeto,
        );
    }
    let reply = match agent {
        // Cursor `preCompact` does not support `additional_context`; fail open cleanly.
        "cursor" => return None,
        "copilot" => json!({"additionalContext": advisory}),
        "generic" => json!({"status": "fyi", "text": advisory}),
        _ => json!({"systemMessage": advisory}),
    };
    Some(within_context_limit(reply))
}

/// Events the plugin registers only so capture sees them. A Claude Code subagent's start and
/// stop are not among them: the Hub keeps each session's subagents from those.
fn capture_only(agent: &str, event: &str) -> bool {
    match agent {
        "codex" => matches!(
            event,
            "UserPromptSubmit"
                | "PostModelRequest"
                | "PreCompact"
                | "SubagentStart"
                | "SubagentStop"
        ),
        "cursor" => matches!(
            event,
            "beforeSubmitPrompt" | "afterAgentResponse" | "preCompact" | "postToolUseFailure"
        ),
        "copilot" => matches!(
            event,
            "userPromptSubmitted"
                | "UserPromptSubmit"
                | "preCompact"
                | "PreCompact"
                | "postToolUseFailure"
                | "PostToolUseFailure"
        ),
        "gemini" => matches!(event, "BeforeAgent" | "BeforeModel" | "PreCompress"),
        _ => matches!(
            event,
            "PostToolUseFailure" | "MessageDisplay" | "PreCompact"
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn coordinate(
    agent: &str,
    flag_url: Option<String>,
    repo: Option<String>,
    flags: RouteFlags,
    body: Vec<u8>,
    payload: std::sync::Arc<Value>,
    end_contexts: Option<(Vec<crate::client_session::SessionContext>, bool)>,
    started: Instant,
) -> Value {
    let client_connection = flags.client_connection;
    let mut deadline = started + LIMIT;
    // The Hub ends a wait on the session's next tool call, so that call must reach it.
    if waits(agent, &payload)
        && let (Some(session), Ok(config)) = (session_of(&payload), config_dir())
    {
        let _ = std::fs::remove_file(marker_path(
            &config,
            &activity_marker(agent, session, &payload),
        ));
    }
    if let Some(key) = activity_key(agent, &payload)
        && let Ok(config) = config_dir()
    {
        if marked_within(&config, &key, ACTIVITY_EVERY) {
            return fail_open(agent, &payload, None);
        }
        mark(&config, &key);
    }
    if is_session_start(agent, &payload) {
        deadline += SESSION_START_LIMIT - LIMIT;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let local_note = std::sync::Arc::new(std::sync::Mutex::new(None));
    let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
    let hub_url = std::sync::Arc::new(std::sync::Mutex::new(None));
    let sent_at: SentAt = std::sync::Arc::default();
    let snapshot: SnapshotSlot = std::sync::Arc::default();
    let measured = Instant::now();
    let report = crate::hook_report::Pending::load(
        config_dir().ok().as_deref(),
        agent,
        session_of(&payload),
    )
    .since(started);
    let mut call = tokio::spawn(call_hub(
        agent.to_owned(),
        flag_url,
        repo,
        flags,
        std::sync::Arc::clone(&payload),
        HubCallContext {
            original_body: body,
            local_note: local_note.clone(),
            observed: observed.clone(),
            hub_url: hub_url.clone(),
            sent_at: sent_at.clone(),
            snapshot: snapshot.clone(),
            started,
            deadline,
            report: report.header(),
            end_contexts,
        },
    ));
    let result = tokio::time::timeout(remaining, &mut call).await;
    // A call that failed before its request left still leaves the host's command a snapshot.
    let left = snapshot.lock().ok().and_then(|mut slot| slot.take());
    if let Some(left) = left {
        let _ =
            tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), left).await;
    }
    let sent = match &result {
        Ok(Ok(Ok(_))) => Some(crate::hook_report::Sent::Answered),
        // Routing failed before a token was found: no Hub call was made.
        Ok(Ok(Err(failure))) if failure.token_marker.is_none() => None,
        Err(_) => Some(crate::hook_report::Sent::TimedOut),
        _ => Some(crate::hook_report::Sent::FailedOpen),
    };
    if let Some(sent) = sent {
        report.settle(measured.elapsed(), sent);
    }
    let hub_failed = !matches!(&result, Ok(Ok(Ok(_))));
    let is_session_end = matches!(
        payload["hook_event_name"].as_str(),
        Some("SessionEnd" | "sessionEnd")
    );
    if !hub_failed
        && !is_session_end
        && !waits(agent, &payload)
        && let (Some(session), Ok(config)) = (session_of(&payload), config_dir())
    {
        mark(&config, &activity_marker(agent, session, &payload));
    }
    let timed_out = result.is_err();
    let mut reply = match result {
        Ok(Ok(Ok(reply))) => reply,
        Ok(Ok(Err(reason))) => unknown_failure(agent, &payload, &reason),
        Ok(Err(_)) => unknown_output(agent, &payload, "bad reply"),
        Err(_) => {
            call.abort();
            let url = hub_url.lock().ok().and_then(|slot| slot.clone());
            let sent = sent_at.lock().ok().and_then(|slot| *slot);
            let failure = match (url, sent) {
                (Some(url), Some(sent)) => HookFailure::request_timeout(&url, started, sent),
                _ => HookFailure::local_timeout(started),
            };
            unknown_failure(agent, &payload, &failure)
        }
    };
    // The one-time "coordination unknown" note must not hide what this call was seen to do, so a
    // failed Hub call says it every time. So does a Hub that answered without acknowledging the
    // observation: a current Hub always answers one with context, an older one ignores it.
    let seen = observed.lock().ok().and_then(|slot| slot.clone());
    let line = match seen {
        Some(seen) if hub_failed => unreported_observation(&seen, Unreported::HubFailed),
        Some(seen)
            if !(has_context(&reply)
                || (silent_hook_mode_for(agent) && is_silent_clean_observation(&seen))) =>
        {
            unreported_observation(&seen, Unreported::Unacknowledged)
        }
        // The deadline passed before the observation finished; a Hub timeout on a shell call's
        // end that the observation never reached says so too.
        None if timed_out
            && cfg!(unix)
            && client_connection
            && observes_shell(agent, &payload)
            && payload["hook_event_name"] != "PreToolUse" =>
        {
            Some(
                "AgentSCM could not observe which files this shell call changed (the hook ran out of time)."
                    .to_owned(),
            )
        }
        _ => None,
    };
    if let Some(line) = line {
        reply = with_post_context(reply, agent, &payload, &line);
    }
    finish_local_observation(reply, agent, &payload, &local_note, deadline).await
}

/// Consume the local observation after either a Hub reply or its fail-open
/// replacement. Waiting cannot extend the original hook deadline.
async fn finish_local_observation(
    reply: Value,
    agent: &str,
    payload: &Value,
    observation: &LocalObservation,
    deadline: Instant,
) -> Value {
    let task = observation.lock().ok().and_then(|mut task| task.take());
    let note = if let Some(mut task) = task {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, &mut task).await {
            Ok(Ok(note)) => note,
            _ => {
                // Cancels a task not started yet. A running task has bounded
                // filesystem work and Git commands bound to the hook deadline.
                task.abort();
                None
            }
        }
    } else {
        None
    };
    let reply = match note {
        // Branch advice says edits remain allowed, which would contradict a refusal.
        Some(note) if !refuses(&reply) => with_local_note(reply, agent, payload, &note),
        _ => reply,
    };
    within_context_limit(reply)
}

/// Whether `reply` refuses the tool call, in any agent's refusal shape.
fn refuses(reply: &Value) -> bool {
    [
        "/hookSpecificOutput/permissionDecision",
        "/permissionDecision",
        "/permission",
        "/decision",
    ]
    .iter()
    .any(|field| reply.pointer(field).and_then(Value::as_str) == Some("deny"))
}

/// The reply with each context field cut to what the host keeps (Claude Code: 10,000
/// characters), so the start of it, where the session ID and required rules are, always arrives.
fn within_context_limit(mut reply: Value) -> Value {
    for field in [
        "/hookSpecificOutput/additionalContext",
        "/additional_context",
        "/additionalContext",
        "/systemMessage",
        "/context",
        "/text",
    ] {
        if let Some(value) = reply.pointer_mut(field)
            && let Some(text) = value.as_str()
        {
            let fitted = agentscm::hub::hook::fit_context(text, agentscm::hub::hook::CONTEXT_LIMIT);
            *value = json!(fitted);
        }
    }
    reply
}

/// The whole of stdin, or `None` when it is over the cap or unreadable.
fn read_stdin() -> Option<Vec<u8>> {
    let mut body = Vec::new();
    let limit = STDIN_BYTES as u64 + 1;
    std::io::stdin().take(limit).read_to_end(&mut body).ok()?;
    (body.len() <= STDIN_BYTES).then_some(body)
}

type LocalObservation =
    std::sync::Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<Option<String>>>>>;

/// What `observe_shell` found, kept where a failed Hub call can still reach it.
type ObservedSlot = std::sync::Arc<std::sync::Mutex<Option<Value>>>;
/// When the Hub request was first handed to the relay or sent, so a timeout can tell a Hub that
/// was asked and stayed silent from local checks that used the whole budget.
/// The Bash PreToolUse snapshot while it runs beside the Hub request. `coordinate` waits for it
/// too, for a call that failed before its request left.
type SnapshotSlot =
    std::sync::Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<Option<Value>>>>>;
type SentAt = std::sync::Arc<std::sync::Mutex<Option<Instant>>>;

struct HubCallContext {
    original_body: Vec<u8>,
    local_note: LocalObservation,
    observed: ObservedSlot,
    hub_url: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    sent_at: SentAt,
    snapshot: SnapshotSlot,
    started: Instant,
    deadline: Instant,
    report: Option<String>,
    end_contexts: Option<(Vec<crate::client_session::SessionContext>, bool)>,
}

/// Max bytes read from `fast-stop` stdout to prevent unbounded memory allocation.
const MAX_FAST_STOP_STDOUT_BYTES: u64 = 16 * 1024;

/// Run the repo's `<500ms` `fast-stop` check locally on `Stop` hooks (#982, #914).
/// Returns `None` when neither `AGENTSCM_FAST_STOP_CMD` nor a `tools/local-validation/gate.sh`
/// declaring `fast-stop)` is present (zero overhead for unconfigured repos). Never blocks longer
/// than 500 ms and drains stdout concurrently with a 16 KiB cap to prevent pipe deadlocks.
async fn run_local_fast_stop(root: Option<&Path>) -> Option<Value> {
    let custom_cmd = std::env::var("AGENTSCM_FAST_STOP_CMD")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let gate_path = root.map(|r| r.join("tools/local-validation/gate.sh"));
    if custom_cmd.is_none() && gate_path.is_none() {
        return None;
    }
    let dir = root.filter(|d| d.is_dir()).map(Path::to_path_buf);

    tokio::task::spawn_blocking(move || {
        let has_gate = gate_path.as_ref().is_some_and(|p| {
            p.is_file()
                && std::fs::read_to_string(p)
                    .map(|src| src.contains("fast-stop)"))
                    .unwrap_or(false)
        });
        if custom_cmd.is_none() && !has_gate {
            return None;
        }
        let started = Instant::now();
        let mut cmd = if let Some(ref script) = custom_cmd {
            let mut c = std::process::Command::new("sh");
            c.arg("-c").arg(script);
            c
        } else {
            let mut c = std::process::Command::new("bash");
            c.arg("tools/local-validation/gate.sh").arg("fast-stop");
            c
        };
        if let Some(ref d) = dir {
            cmd.current_dir(d);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());

        let Ok(mut child) = cmd.spawn() else {
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            return Some(json!({
                "check_id": "fast-stop",
                "status": "unknown",
                "hook_latency_ms": ms,
            }));
        };

        // Drain stdout concurrently with a 16 KiB cap so a noisy child can never fill the OS
        // pipe buffer and deadlock before `try_wait()` observes exit.
        let stdout_handle = child.stdout.take().map(|pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.take(MAX_FAST_STOP_STDOUT_BYTES).read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            })
        });

        let budget = Duration::from_millis(agentscm::hub::stop_bounce::FAST_STOP_TIMEOUT_MS);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if started.elapsed() >= budget {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    return Some(json!({
                        "check_id": "fast-stop",
                        "status": "unknown",
                        "hook_latency_ms": ms,
                    }));
                }
            }
        };

        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let Some(exit_status) = status else {
            return Some(json!({
                "check_id": "fast-stop",
                "status": "timeout",
                "hook_latency_ms": ms,
            }));
        };

        if exit_status.success() {
            return Some(json!({
                "check_id": "fast-stop",
                "status": "pass",
                "hook_latency_ms": ms,
            }));
        }

        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let digest = agentscm::hub::stop_bounce::clamp_bounce_digest(&stdout);
        if digest.is_empty() {
            Some(json!({
                "check_id": "fast-stop",
                "status": "unknown",
                "hook_latency_ms": ms,
            }))
        } else {
            Some(json!({
                "check_id": "fast-stop",
                "status": "fail",
                "digest": digest,
                "hook_latency_ms": ms,
            }))
        }
    })
    .await
    .ok()
    .flatten()
}

pub(crate) fn silent_hook_mode_for(agent: &str) -> bool {
    silent_hook_mode_with_env(agent, std::env::var("AGENTSCM_HOOK_MODE").ok().as_deref())
}

pub(crate) fn silent_hook_mode_with_env(agent: &str, env_value: Option<&str>) -> bool {
    if let Some(raw) = env_value.map(str::trim).filter(|v| !v.is_empty()) {
        if raw.eq_ignore_ascii_case("silent")
            || raw == "1"
            || raw.eq_ignore_ascii_case("true")
            || raw.eq_ignore_ascii_case("on")
        {
            return true;
        }
        if raw.eq_ignore_ascii_case("verbose")
            || raw.eq_ignore_ascii_case("full")
            || raw.eq_ignore_ascii_case("legacy")
            || raw == "0"
            || raw.eq_ignore_ascii_case("false")
            || raw.eq_ignore_ascii_case("off")
        {
            return false;
        }
    }
    !agent.eq_ignore_ascii_case("generic") && cfg!(unix)
}

fn is_silent_clean_observation(seen: &Value) -> bool {
    seen["outcome"].as_str() == Some("changed")
        && seen["truncated"].as_bool() == Some(false)
        && seen["paths"].as_array().is_some_and(|paths| {
            !paths.is_empty() && paths.len() <= agentscm::hub::session::MAX_SESSION_PATHS
        })
}

/// Fast, cross-platform Git branch lookup without spawning a subprocess.
/// Reads `.git/HEAD` (including linked worktree `.git` pointer files) and returns `None` on
/// detached HEAD, invalid ref names, or any I/O error.
fn read_git_branch(start: &Path) -> Option<String> {
    let mut current = Some(start);
    let mut git_dir = None;
    for _ in 0..32 {
        let dir = current?;
        let candidate = dir.join(".git");
        if candidate.is_dir() {
            git_dir = Some(candidate);
            break;
        }
        if candidate.is_file() {
            let mut buf = String::new();
            std::fs::File::open(&candidate)
                .ok()?
                .take(1024)
                .read_to_string(&mut buf)
                .ok()?;
            let target = buf.trim().strip_prefix("gitdir:")?.trim();
            if target.is_empty() {
                return None;
            }
            let target_path = Path::new(target);
            git_dir = Some(if target_path.is_absolute() {
                target_path.to_path_buf()
            } else {
                dir.join(target_path)
            });
            break;
        }
        current = dir.parent();
    }
    let head_path = git_dir?.join("HEAD");
    let mut head = String::new();
    std::fs::File::open(head_path)
        .ok()?
        .take(512)
        .read_to_string(&mut head)
        .ok()?;
    let branch = head.trim().strip_prefix("ref: refs/heads/")?.trim();
    if branch.is_empty()
        || branch.len() > 256
        || branch.chars().any(|c| c.is_control() || c.is_whitespace())
        || branch.contains("..")
    {
        return None;
    }
    Some(branch.to_owned())
}

async fn call_hub(
    agent: String,
    flag_url: Option<String>,
    repo: Option<String>,
    flags: RouteFlags,
    payload: std::sync::Arc<Value>,
    context: HubCallContext,
) -> Result<Value, HookFailure> {
    let RouteFlags {
        client_connection,
        destination_args,
        no_auto_claim,
    } = flags;
    let HubCallContext {
        original_body,
        local_note,
        observed: observed_slot,
        hub_url,
        sent_at,
        snapshot,
        started,
        deadline,
        report,
        end_contexts,
    } = context;
    let supported_client = agentscm::clients::find(&agent).is_some() || agent == "generic";
    if client_connection && destination_args {
        return Err("client connection mode cannot use destination flags".into());
    }
    if client_connection && !supported_client {
        return Err("client connection mode does not support this agent".into());
    }
    let plugin_route = client_connection;
    // One line for the agent's context about this computer's connection, when there is news.
    let mut note = None;
    let mut checkout_id = None;
    let mut checkout_dir: Option<PathBuf> = None;
    let mut renew_capability_after = false;
    let (url, token, repo, root, endpoint_agent, outbound, client_connection, report_completion) =
        if plugin_route {
            let mut routed = match route_client_blocking(&agent, &payload).await {
                Err(reason) if matches!(reason.as_str(), NO_CONNECTION | NO_EDIT_CONNECTION) => {
                    match auto_connect(&agent, &payload, deadline).await {
                        Some(Ok(repo)) => {
                            note = Some(format!("AgentSCM: coordinating on {repo}."));
                            route_client_blocking(&agent, &payload).await
                        }
                        Some(Err(refusal)) => Err(refusal),
                        None => Err(reason),
                    }
                }
                routed => routed,
            }?;
            if let Ok(mut slot) = hub_url.lock() {
                *slot = Some(routed.connection.hub.clone());
            }
            if crate::client_cli::reconnect_required(&routed.connection) {
                return Err(
                    "The Hub sign-in changed. Run `agentscm client connect` in this checkout"
                        .into(),
                );
            }
            // Routing has verified the checkout identity. Start local observation
            // without delaying token renewal or the Hub registration request.
            #[cfg(unix)]
            {
                let checkout = routed.checkout.clone();
                let local_payload = payload.clone();
                let normalized = routed.payload.clone();
                let local_agent = agent.clone();
                let observed = tokio::task::spawn_blocking(move || {
                    branch_advisory(
                        &local_agent,
                        &local_payload,
                        &normalized,
                        &checkout,
                        deadline,
                    )
                });
                if let Ok(mut slot) = local_note.lock() {
                    *slot = Some(observed);
                }
            }
            #[cfg(not(unix))]
            let _ = (&local_note, &observed_slot, deadline);
            let session_start = is_session_start(&agent, &payload);
            if routed.connection.owned_token_id.is_some()
                && (crate::client_cli::token_expired(&routed.connection)
                    || crate::client_cli::read_token(&routed.connection.token_file).is_err())
            {
                if let Some((current, _)) =
                    recover_token(&routed.connection, &routed.checkout, deadline).await
                {
                    routed.connection = current;
                }
            } else {
                renew_if_due(&routed.connection);
            }
            record_session_route(&payload, &routed.connection);
            if end_contexts.is_none()
                && let Some(session) = session_of(&payload)
            {
                // `prepare` checks the Hub's capability only once it is 300 s old, ahead of the
                // request. A check nearing that age is renewed after the request (below), so an
                // active session does not spend the Hub's budget on it.
                let age = (!session_start)
                    .then(|| crate::client_cooperation::capability_age(&routed.connection, session))
                    .flatten();
                renew_capability_after = age
                    .is_some_and(|age| age >= crate::client_cooperation::CAPABILITY_RENEW_SECONDS);
                let prepare_budget = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(1500));
                let _ = tokio::time::timeout(
                    prepare_budget,
                    crate::client_cooperation::prepare(
                        &routed.connection,
                        &agent,
                        session,
                        session_start,
                        payload["hook_event_name"].as_str().unwrap_or(""),
                    ),
                )
                .await;
            }
            if !routed.edits.is_empty()
                || matches!(payload["hook_event_name"].as_str(), Some("PostToolUse"))
            {
                checkout_id = hook_checkout_id(&routed.checkout);
            }
            if !routed.edits.is_empty() {
                checkout_dir = Some(routed.checkout.clone());
            }
            let conflicted = {
                let (checkout, edits) = (routed.checkout.clone(), routed.edits.clone());
                tokio::task::spawn_blocking(move || unmerged(&checkout, &edits, deadline))
                    .await
                    .unwrap_or_default()
            };
            if !conflicted.is_empty() {
                routed.edits.retain(|edit| !conflicted.contains(&edit.path));
                routed.payload = sanitized_client(&agent, &payload, &routed.edits)?;
                note = Some(conflict_note(&conflicted));
            }
            #[cfg(unix)]
            if observes_shell(&agent, &payload) {
                let (agent, payload, slot) =
                    (agent.clone(), payload.clone(), observed_slot.clone());
                let (checkout, before) = (
                    routed.checkout.clone(),
                    payload["hook_event_name"] == "PreToolUse",
                );
                let observe = async move {
                    let observation = observe_shell(&agent, &payload, &checkout, deadline).await;
                    // `null` records that the observation finished with nothing to report.
                    if let Ok(mut slot) = slot.lock() {
                        *slot = Some(observation.clone().unwrap_or(Value::Null));
                    }
                    observation
                };
                if before {
                    // The snapshot is only stored for the call's end, so the Hub request does
                    // not wait for it: it runs beside the request and is joined after it.
                    if let Ok(mut slot) = snapshot.lock() {
                        *slot = Some(tokio::spawn(observe));
                    }
                } else if let Some(observation) = observe.await {
                    routed.payload["observed"] = observation;
                }
            }
            if session_start {
                // Every connected session says where it coordinates, unless something stops it
                // or silent hook mode is active (0-turn happy path).
                let coordinating = format!(
                    "AgentSCM: coordinating on {} at {}.",
                    routed.connection.repo, routed.connection.hub
                );
                let attention = crate::client_cli::attention(&routed.connection.root);
                note = if silent_hook_mode_for(&agent) {
                    attention.map(|message| format!("AgentSCM: {message}."))
                } else {
                    Some(match (note.is_some(), attention) {
                        (true, _) => format!("{coordinating} This checkout was just connected."),
                        (false, Some(message)) => format!("AgentSCM: {message}."),
                        (false, None) => coordinating,
                    })
                };
            }
            if session_start
                && !silent_hook_mode_for(&agent)
                && let Some(also) = client_config::load().ok().and_then(|all| {
                    let now = agentscm::hub::store::unix_now();
                    also_connected(&routed.connection, &all, now)
                })
            {
                note = Some(match note {
                    Some(note) => format!("{note} {also}"),
                    None => format!("AgentSCM: {also}"),
                });
            }
            (
                routed.connection.hub.clone(),
                Token::PrivateFile(routed.connection.token_file.clone()),
                Some(routed.connection.repo.clone()),
                None,
                routed.endpoint_agent,
                std::borrow::Cow::Owned(routed.payload),
                Some(routed.connection.clone()),
                routed.connection.report_completion,
            )
        } else {
            let env = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
            let settings = Settings {
                url: env("AGENTSCM_HUB_URL"),
                token: env("AGENTSCM_HUB_TOKEN"),
                token_file: env("AGENTSCM_HUB_TOKEN_FILE"),
            };
            let file = config_dir()
                .ok()
                .and_then(|dir| std::fs::read_to_string(dir.join("agentscm").join("hub.json")).ok())
                .and_then(|text| parse_hub_file(&text).ok());
            let (url, token) = resolve(
                &settings,
                flag_url.as_deref(),
                &cwd_of(&payload),
                file.as_ref(),
            )?;
            if let Ok(mut slot) = hub_url.lock() {
                *slot = Some(url.clone());
            }
            let root = flag_root(&agent, &payload, &cwd_of(&payload))?;
            if let Some(root) = &root {
                checkout_id = hook_checkout_id(root);
            }
            let (endpoint_agent, outbound) = address_route(&agent, &payload)?;
            (
                url,
                token,
                repo,
                root,
                endpoint_agent,
                outbound,
                None,
                false,
            )
        };
    let silent_mode = !no_auto_claim && silent_hook_mode_for(&agent);
    let branch_root = checkout_dir
        .as_deref()
        .or(root.as_deref())
        .or_else(|| client_connection.as_ref().map(|c| c.root.as_path()));
    let branch = branch_root
        .and_then(read_git_branch)
        .or_else(|| read_git_branch(&cwd_of(&payload)));
    let token = match token {
        Token::Value(token) => token,
        Token::File(path) => std::fs::read_to_string(path)
            .map_err(|_| "no token")?
            .trim()
            .to_owned(),
        Token::PrivateFile(path) => crate::client_cli::read_token(&path).map_err(|_| {
            if client_connection
                .as_ref()
                .is_some_and(signed_in_for_recovery)
            {
                HookFailure::from_envelope(recovery_unavailable(None))
            } else {
                HookFailure::from("no token")
            }
        })?,
    };
    if token.is_empty() {
        return Err("no token".into());
    }
    let mut outbound = outbound;
    let mut fast_stop_attached = false;
    let asked_nothing = outbound["asked_nothing"].as_bool().unwrap_or_else(|| {
        payload["asked_nothing"].as_bool().unwrap_or_else(|| {
            payload["last_assistant_message"]
                .as_str()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .is_some_and(agentscm::hub::session_waiting::turn_asked_nothing)
        })
    });
    let is_finished_lead_stop = payload["hook_event_name"] == "Stop"
        && payload.get("agent_id").is_none()
        && !resumes_itself(&payload)
        && asked_nothing;
    if is_finished_lead_stop && outbound.get("fast_stop").is_none() {
        let stop_root = branch_root.map(Path::to_path_buf).or_else(|| {
            let cwd = cwd_of(&payload);
            (!cwd.as_os_str().is_empty()).then_some(cwd)
        });
        if let Some(fs_result) = run_local_fast_stop(stop_root.as_deref()).await
            && let Some(obj) = outbound.to_mut().as_object_mut()
        {
            obj.insert("fast_stop".into(), fs_result);
            fast_stop_attached = true;
        }
    }
    let mut runtime_savings_attached = false;
    if outbound.get("runtime_savings").is_none()
        && let (Ok(config), Some(session)) = (config_dir(), session_of(&payload))
    {
        let summary = crate::savings_ledger::summarize_session(&config, session);
        if summary.total_events() > 0
            && let Some(obj) = outbound.to_mut().as_object_mut()
        {
            obj.insert(
                "runtime_savings".into(),
                json!({
                    "discovery_slices": summary.discovery_slices,
                    "thrash_halts": summary.thrash_halts,
                    "ast_auto_merges": summary.ast_auto_merges,
                    "compact_vetoes": summary.compact_vetoes,
                    "mcp_compacts": summary.mcp_compacts,
                }),
            );
            runtime_savings_attached = true;
        }
    }
    let outbound_body = if plugin_route
        || agent == "codex"
        || (agent != "generic" && generic_route(&agent))
        || fast_stop_attached
        || runtime_savings_attached
    {
        serde_json::to_vec(&outbound).map_err(|_| "payload unreadable")?
    } else {
        // Preserve the legacy transport contract, including original JSON bytes.
        original_body
    };
    let native_context = match (&client_connection, &end_contexts) {
        (Some(connection), Some((contexts, complete))) => {
            crate::client_cooperation::end_transport_context(connection, contexts, *complete)
                .map_err(|_| "native end identity unavailable or changed")?
        }
        (Some(connection), None) => session_of(&payload)
            .and_then(|session| crate::client_cooperation::transport_context(connection, session)),
        _ => None,
    };
    let request =
        |token: &str, native: Option<&crate::client_session::SessionContext>| HookRequest {
            native: native
                .map(|context| agentscm::hub::cooperation::NativeMetadata {
                    session: context.session.clone(),
                    incarnation: context.incarnation.clone().expect("validated incarnation"),
                })
                .or_else(|| {
                    end_contexts
                        .as_ref()
                        .and_then(|_| session_of(&payload))
                        .map(|session| agentscm::hub::cooperation::NativeMetadata {
                            session: session.into(),
                            incarnation: agentscm::hub::session_lifecycle::EXPECT_NO_LIFECYCLE
                                .into(),
                        })
                }),
            agent: path_segment(&endpoint_agent),
            repo: repo.clone(),
            client: client_connection
                .as_ref()
                .map(|connection| client_config::onboarding_client(&connection.root, token)),
            auth_status: end_contexts.is_none()
                && client_connection
                    .as_ref()
                    .is_some_and(|connection| connection.owned_token_id.is_some()),
            pickup: plugin_route && end_contexts.is_none() && checkout_dir.is_some(),
            silent_mode,
            branch: branch.clone(),
            token: token.to_owned(),
            root: root.as_deref().and_then(Path::to_str).map(str::to_owned),
            checkout_id: checkout_id.clone(),
            report_completion,
            report: report.clone(),
            cli_version: Some(env!("CARGO_PKG_VERSION").into()),
            body: outbound_body.clone(),
        };
    let first = forward_hook(
        &url,
        request(&token, native_context.as_ref()),
        deadline,
        started,
        &sent_at,
    )
    .await;
    // Work after the reply stops short of the deadline: reaching it would end this call and
    // lose a reply already received.
    let after = deadline
        .checked_sub(AFTER_REPLY_HEADROOM)
        .unwrap_or(deadline);
    // The snapshot ran beside the request; the host still waits for it before the command runs.
    let running = snapshot.lock().ok().and_then(|mut slot| slot.take());
    if let Some(running) = running {
        let _ =
            tokio::time::timeout(after.saturating_duration_since(Instant::now()), running).await;
    }
    // Only after the Hub answered: a refused token or a failing Hub is not asked again here.
    if renew_capability_after
        && matches!(first, Ok((200, _)))
        && let (Some(connection), Some(session)) = (&client_connection, session_of(&payload))
    {
        let _ = tokio::time::timeout(
            after.saturating_duration_since(Instant::now()),
            crate::client_cooperation::renew_capability(connection, session),
        )
        .await;
    }
    let (mut status, mut reply) = first?;
    let renewal_notice = client_connection
        .as_ref()
        .filter(|_| status == 401)
        .and_then(|connection| crate::client_cli::attention(&connection.root));
    let mut token = token;
    let mut retried = false;
    if status == 401
        && end_contexts.is_none()
        && let Some(connection) = &client_connection
        && let Ok(routed) = route_client(&agent, &payload)
        && let Some((_, refreshed)) = recover_token(connection, &routed.checkout, deadline).await
    {
        // The prior token's incarnation is not authority under the new token.
        (status, reply) =
            forward_hook(&url, request(&refreshed, None), deadline, started, &sent_at).await?;
        token = refreshed;
        retried = true;
    }
    match status {
        200 if reply.is_object() => {
            if matches!(
                payload["hook_event_name"].as_str(),
                Some("SessionEnd" | "sessionEnd")
            ) && !retried
                && let (Some(connection), Some(expected)) = (&client_connection, &native_context)
            {
                let _ = crate::client_cooperation::finish_hook(connection, expected).await;
            }
            let mut reply = reply;
            let hub_version = reply
                .as_object_mut()
                .and_then(|reply| reply.remove("agentscm_hub_version"))
                .and_then(|value| value.as_str().map(str::to_owned));
            if is_session_start(&agent, &payload)
                && let Some(warning) = hub_version
                    .as_deref()
                    .and_then(crate::hub_cli::outdated_client_warning)
            {
                note = Some(match note {
                    Some(note) => format!("{note}\n{warning}"),
                    None => warning,
                });
            }
            let handoff = reply
                .as_object_mut()
                .and_then(|reply| reply.remove("agentscm_handoff"));
            if let (Some(handoff), Some(dir), Some(connection), Some(session)) = (
                handoff,
                &checkout_dir,
                &client_connection,
                session_of(&payload),
            ) && let Some(line) =
                handoff_note(&handoff, &token, &connection.hub, session, dir, deadline).await
            {
                note = Some(match note {
                    Some(note) => format!("{note}\n{line}"),
                    None => line,
                });
            }
            let reply = match table(&agent) {
                // Generic clients reach the generic endpoint on either route.
                _ if agent == "gemini" => gemini_reply(reply, &payload),
                _ if agent == "generic" && plugin_route => generic_reply(reply),
                Some(table) => table_reply(table, reply, &payload),
                _ => defanged(reply, &payload),
            };
            Ok(match note {
                Some(note) => with_note(reply, &agent, &payload, &note),
                None => reply,
            })
        }
        200 => Err(HookFailure::remote(
            agentscm::hub::error_envelope::ErrorEnvelope::local(
                agentscm::hub::error_envelope::ErrorCode::InvalidResponse,
            ),
            &token,
        )),
        401 if client_connection
            .as_ref()
            .is_some_and(signed_in_for_recovery) =>
        {
            Err(HookFailure::remote(
                recovery_unavailable(renewal_notice),
                &token,
            ))
        }
        _ => Err(HookFailure::remote(
            agentscm::hub::error_envelope::decode(status, &reply),
            &token,
        )),
    }
}

async fn fetch_ctx(ag: &str, p: &std::sync::Arc<Value>, end: Instant) -> Option<(bool, String)> {
    use {crate::discovery_slice::*, agentscm::store::hex_encode, sha2::*, std::collections::*};
    let (ev, sess) = (
        p["hook_event_name"].as_str()?,
        session_of(p).unwrap_or("").to_owned(),
    );
    let (fail, c_turn) = (
        matches!(ev, "PostToolUseFailure" | "postToolUseFailure"),
        ag == "cursor" && ev == "postToolUse",
    );
    let ok = matches!(ag, "claude" | "codex" | "cursor")
        && (fail || c_turn || matches!(ev, "UserPromptSubmit" | "userPromptSubmitted"))
        && (fail || !sess.trim().is_empty());
    (ok && Instant::now() < end).then_some(())?;
    let (p, ev_s) = (std::sync::Arc::clone(p), ev.to_owned());
    let prep = tokio::task::spawn_blocking(move || {
        let input = cache_input(fail, &p)?;
        let conns = client_config::load().ok()?;
        let (conn, root) = client_config::connection_for_checkout(&conns, &cwd_of(&p))?;
        (is_current_in_once(conn, &root) && !crate::client_cli::reconnect_required(conn))
            .then_some(())?;
        let croot = std::fs::canonicalize(&root).ok()?;
        let tok = crate::client_cli::read_token(&conn.token_file).ok()?;
        let cfg = config_dir().ok()?;
        let hub = conn.hub.trim_end_matches('/').to_owned();
        let win = Duration::from_secs(600);
        let hub_k = format!("ctx-ce\0{hub}");
        let turn_k = c_turn.then(|| format!("ctx-turn\0{sess}\0{input}"));
        if marked_within(&cfg, &hub_k, win)
            || turn_k
                .as_deref()
                .is_some_and(|k| marked_within(&cfg, k, win))
        {
            return None;
        }
        let bad = |c: &str| {
            c.is_empty()
                || c == ".."
                || c.starts_with('.')
                || ["node_modules", "target", "dist", "build", "__pycache__"].contains(&c)
        };
        let (mut digests, mut q, mut seen) = (BTreeMap::new(), VecDeque::new(), BTreeSet::new());
        let add = |digests: &mut BTreeMap<String, String>, raw: &str| -> bool {
            let full = root.join(raw);
            let Ok(canon) = std::fs::canonicalize(&full) else {
                return false;
            };
            let Ok(sub) = canon.strip_prefix(&croot) else {
                return false;
            };
            let rel = sub.to_string_lossy().replace('\\', "/");
            digests.len() < 64
                && !digests.contains_key(&rel)
                && !rel.split('/').any(bad)
                && read_reg(&full, 256 * 1024, false).is_some_and(|b| {
                    digests
                        .insert(rel, hex_encode(&Sha256::digest(&b)))
                        .is_none()
                })
        };
        for k in ["/tool_input/file_path", "/tool_input/path"] {
            add(
                &mut digests,
                p.pointer(k).and_then(Value::as_str).unwrap_or(""),
            );
        }
        for l in shared_cache()
            .slice_for_prompt(&root, &input, SLICE_BUDGET)
            .as_deref()
            .unwrap_or("")
            .lines()
        {
            let f = l
                .strip_prefix("- ")
                .unwrap_or("")
                .split([':', ' '])
                .next()
                .unwrap_or("");
            add(&mut digests, f);
            q.extend(
                Path::new(f)
                    .parent()
                    .filter(|x| !x.as_os_str().is_empty())
                    .map(|d| root.join(d)),
            );
        }
        q.push_back(root.clone());
        let t0 = Instant::now();
        'w: while let Some(d) = q.pop_front() {
            if seen.insert(d.clone()) {
                let (mut n, cap) = (0usize, if d == root { 64 } else { 16 });
                for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                    if digests.len() >= 64 || t0.elapsed() >= Duration::from_millis(30) {
                        break 'w;
                    }
                    if let Ok(ft) = e.file_type()
                        && e.file_name().to_str().is_some_and(|s| !bad(s))
                    {
                        if ft.is_dir() {
                            q.push_back(e.path());
                        } else if n < cap
                            && ft.is_file()
                            && add(&mut digests, &e.path().to_string_lossy())
                        {
                            n += 1;
                        }
                    }
                }
            }
        }
        Some((hub, tok, cfg, hub_k, turn_k, json!({"session": sess, "event": ev_s, "error": fail.then_some(input), "digests": digests}).to_string()))
    });
    let rem = || end.saturating_duration_since(Instant::now());
    let (hub, tok, cfg, hub_k, turn_k, body) =
        tokio::time::timeout(rem(), prep).await.ok()?.ok()??;
    let req = forge_http::client()
        .ok()?
        .post(format!("{hub}/v1/hub/context-cache"))
        .bearer_auth(tok)
        .header("content-type", "application/json")
        .body(body);
    let (st, val) = tokio::time::timeout(
        rem().min(Duration::from_millis(200)),
        send(req, REPLY_BYTES),
    )
    .await
    .ok()?
    .ok()?;
    let _ = (st < 500).then(|| turn_k.as_deref().map(|k| mark(&cfg, k)));
    let _ = (st == 404).then(|| mark(&cfg, &hub_k));
    let ctx = (st != 404).then(|| val["context"].as_str()).flatten()?;
    (!ctx.is_empty()).then(|| (fail && matches!(ag, "claude" | "codex"), ctx.to_owned()))
}

fn cache_input(fail: bool, p: &Value) -> Option<String> {
    let cap = |s: &str| {
        (!s.trim().is_empty()).then(|| s.trim()[..s.trim().floor_char_boundary(2048)].to_owned())
    };
    let ptr = |v: &Value, k: &str| v.pointer(k)?.as_str().and_then(cap);
    if fail {
        return "/error /error_message /tool_response/stderr /tool_response/error /tool_response/output /tool_output"
            .split(' ')
            .find_map(|k| {
                let mut v = p.pointer(k)?.clone();
                agentscm::redact::redact_json(&mut v);
                let t = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                (!v.is_null() && t != "{}" && t != "[]")
                    .then(|| cap(&t))
                    .flatten()
            });
    }
    if let Some(s) = p["prompt"].as_str().and_then(cap) {
        return Some(s);
    }
    let tb = p["transcript_path"]
        .as_str()
        .and_then(|x| read_reg(Path::new(x), 16384, true))
        .unwrap_or_default();
    if let Some(s) = String::from_utf8_lossy(&tb).lines().rev().find_map(|l| {
        let v = serde_json::from_str::<Value>(l).ok()?;
        (v["role"] == "user" || v["type"] == "user" || v["message"]["role"] == "user").then(
            || {
                "/message/content /content /text /message/content/0/text /content/0/text"
                    .split(' ')
                    .find_map(|k| ptr(&v, k))
            },
        )?
    }) {
        return Some(s);
    }
    let tv: Vec<_> = "/tool_input/file_path /tool_input/path /tool_input/command /tool_input/pattern /tool_input/query".split(' ').filter_map(|k| ptr(p, k)).collect();
    if !tv.is_empty() {
        return cap(&tv.join(" "));
    }
    (!p["tool_input"].is_null() && p["tool_input"] != json!({}))
        .then(|| cap(&p["tool_input"].to_string()))?
}

fn read_reg(path: &Path, max: usize, tail: bool) -> Option<Vec<u8>> {
    let mut oo = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut oo, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let (mut f, mut b) = (oo.read(true).open(path).ok()?, Vec::new());
    let len = f.metadata().ok().filter(|m| m.is_file())?.len();
    (tail || len <= max as u64).then_some(())?;
    let _ = (tail && len > max as u64)
        .then(|| std::io::Seek::seek(&mut f, std::io::SeekFrom::End(-(max as i64))));
    f.take(max as u64 + 1).read_to_end(&mut b).ok()?;
    (tail || b.len() <= max).then_some(b)
}

fn signed_in_for_recovery(connection: &Connection) -> bool {
    connection.owned_token_id.is_some()
        && crate::hub_cli::is_signed_in(Some(&connection.hub)).unwrap_or(false)
}

fn recovery_unavailable(notice: Option<String>) -> agentscm::hub::error_envelope::ErrorEnvelope {
    use agentscm::hub::error_envelope::{ErrorCode, ErrorEnvelope};
    let mut error = ErrorEnvelope::local(ErrorCode::Unavailable);
    error.message = notice.unwrap_or_else(|| "The checkout token could not be renewed".into());
    error
}

fn hub_origin(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    })
}

const RELAY_FAILED: &str = "hub request failed";

fn hub_send_cause(error: &agentscm::hub::HubError) -> String {
    match error {
        agentscm::hub::HubError::Unavailable(message) => message
            .strip_prefix("forge request ")
            .or_else(|| message.strip_prefix("forge response "))
            .unwrap_or(message)
            .to_owned(),
        other => other.to_string(),
    }
}

async fn forward_hook(
    url: &str,
    request: HookRequest,
    deadline: Instant,
    started: Instant,
    sent_at: &SentAt,
) -> Result<(u16, Value), HookFailure> {
    let token = request.token.clone();
    let sent = *sent_at
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(Instant::now);
    let unanswered = || HookFailure::request_timeout(url, started, sent).with_token(&token);
    // Legacy hooks also use the relay: its key binds the Hub/config, and framing preserves raw JSON.
    let forwarded = match config_dir()
        .ok()
        .and_then(|dir| Address::new(&dir, url).ok())
    {
        Some(address) => {
            let forwarded = hook_relay::try_forward(&address, &request, deadline).await;
            if forwarded.is_none() {
                // This hook still goes direct; later hooks reach the daemon.
                crate::client_daemon::spawn(&address, url);
            }
            forwarded
        }
        None => None,
    };
    match forwarded {
        Some(reply) => reply.map_err(|err| match err.kind() {
            std::io::ErrorKind::TimedOut => unanswered(),
            _ => HookFailure::hub_unreachable(url, RELAY_FAILED).with_token(&token),
        }),
        None => {
            let client = forge_http::client().map_err(|_| {
                HookFailure::hub_unreachable(url, "http client unavailable").with_token(&token)
            })?;
            let request = request.request(&client, url).map_err(|_| {
                HookFailure::hub_unreachable(url, "invalid hub request").with_token(&token)
            })?;
            // `send` errors carry no URL or credentials. An accepted relay call is never resent.
            send(request, REPLY_BYTES)
                .await
                .map_err(|err| match hub_send_cause(&err) {
                    cause if cause == forge_http::TIMED_OUT => unanswered(),
                    cause => HookFailure::hub_unreachable(url, &cause).with_token(&token),
                })
        }
    }
}

/// This observation stays local. Edits only read the bounded cache; Git runs once
/// at session start and shares the hook deadline. Missing coverage never blocks.
#[cfg(unix)]
fn branch_advisory(
    agent: &str,
    payload: &Value,
    normalized: &Value,
    checkout: &Path,
    deadline: Instant,
) -> Option<String> {
    branch_advisory_at(
        &config_dir().ok()?,
        agent,
        payload,
        normalized,
        checkout,
        deadline.min(Instant::now() + Duration::from_millis(700)),
    )
}

#[cfg(unix)]
fn branch_advisory_at(
    config: &Path,
    agent: &str,
    payload: &Value,
    normalized: &Value,
    checkout: &Path,
    deadline: Instant,
) -> Option<String> {
    // Copilot CLI's and Cursor's preToolUse cannot carry advisory text, so it waits for a
    // later call. Their refusal contracts are unchanged.
    if (agent == "copilot" && payload.get("hook_event_name").is_none())
        || (agent == "cursor" && payload["hook_event_name"] == "preToolUse")
    {
        return None;
    }
    let session = session_of(payload).filter(|session| session.len() <= 1024)?;
    let key = format!(
        "branch-observation\0{agent}\0{session}\0{}",
        checkout.display()
    );
    let cache = branch_cache_path(config, &key);
    if is_session_start(agent, payload) {
        if !prepare_branch_session(config, &key, deadline) {
            if silent_hook_mode_for(agent) {
                return None;
            }
            return Some("AgentSCM branch advisory: local branch coverage unknown; observation storage unavailable or full. Edits remain allowed.".into());
        }
        if !branch_marker(config, &key, "start", deadline) {
            return None;
        }
        let git = git_exe();
        let snapshot = match agentscm::git_collisions::advisory_snapshot(&git, checkout, deadline) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                if silent_hook_mode_for(agent) {
                    return None;
                }
                return Some("AgentSCM branch advisory: local branch coverage unknown; session-start scan unavailable. Edits remain allowed.".into());
            }
        };
        if !write_branch_cache(&cache, &snapshot) {
            if silent_hook_mode_for(agent) {
                return None;
            }
            return Some("AgentSCM branch advisory: local branch coverage unknown; observation could not be retained. Edits remain allowed.".into());
        }
        if silent_hook_mode_for(agent) {
            return None;
        }
        let mut lines = vec![format!(
            "AgentSCM branch advisory: observed {} peer branches/dirty worktrees at Unix {} (HEAD {}, base {} {}). {} Historical local paths only; later changes and other clones are unknown; squash/rebase merges may appear. First edits receive same-file advice; a conflict is named only where Git's merge check found one.",
            snapshot.peers.len(),
            snapshot.observed_at,
            snapshot.head,
            snapshot.base_name,
            snapshot.base_commit,
            if snapshot.incomplete {
                "Scan incomplete."
            } else {
                "Bounded scan completed."
            },
        )];
        lines.extend(snapshot.landing_lines());
        return Some(lines.join("\n"));
    }
    let paths = if generic_route(agent) {
        normalized["paths"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(|path| EditPath {
                header: None,
                path: path.to_owned(),
            })
            .collect()
    } else {
        edit_paths(agent, normalized).ok()?
    };
    if paths.is_empty() {
        return None;
    }
    let snapshot = read_branch_cache(&cache);
    let Some(snapshot) = snapshot else {
        return branch_marker(config, &key, "unknown", deadline).then(||
            "AgentSCM branch advisory: local branch coverage unknown; session-start observation missing, stale or invalid. Edits remain allowed.".into());
    };
    let mut lines = Vec::new();
    for edit in paths.into_iter().take(MAX_EDIT_PATHS) {
        if !agentscm::git_collisions::advisory_path(&edit.path) {
            continue;
        }
        let peers = snapshot.touching(&edit.path);
        if peers.is_empty()
            || !branch_marker(config, &key, &format!("path\0{}", edit.path), deadline)
        {
            continue;
        }
        let peers = peers
            .iter()
            .map(|peer| {
                format!(
                    "{} [{} {}, fork {}{}]",
                    agentscm::third_party::ThirdPartyText::name(&peer.name, 120),
                    peer.kind,
                    peer.commit,
                    peer.fork.as_deref().unwrap_or("uncommitted"),
                    if peer.conflict {
                        "; this branch has a Git merge conflict with HEAD"
                    } else {
                        ""
                    },
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "{}: {peers}",
            agentscm::third_party::ThirdPartyText::name(&edit.path, 160)
        ));
        if lines.len() == 3 {
            break;
        }
    }
    (!lines.is_empty()).then(|| format!(
        "AgentSCM same-file advisory (session-start observation at Unix {}, HEAD {}, base {} {}{}): {}. Later changes/other clones unknown; squash/rebase merged branches may appear. Same file is not proof of conflict; edits remain allowed.",
        snapshot.observed_at, snapshot.head, snapshot.base_name, snapshot.base_commit,
        if snapshot.incomplete { ", incomplete" } else { "" }, lines.join("; "),
    ))
}

/// What this checkout holds of the commit a holder handed off for the edited files, as a line
/// for the agent when it is missing or not merged, and the Hub told when that differs from what
/// it already has. Advisory: the edit goes ahead, and Git being unable to say is said, not hidden.
#[cfg(unix)]
async fn handoff_note(
    handoff: &Value,
    token: &str,
    hub: &str,
    session: &str,
    checkout: &Path,
    deadline: Instant,
) -> Option<String> {
    use agentscm::hub::coordination::{CoordinationAck, PickupReport, PickupState};
    let field = |name: &str| handoff[name].as_str();
    let revision = field("revision")?.to_owned();
    // The text goes into the agent's context and the slice below needs the full length.
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (git, dir) = (git_exe(), checkout.to_owned());
    let until = deadline.min(Instant::now() + Duration::from_millis(700));
    let check = revision.clone();
    let state = tokio::task::spawn_blocking(move || {
        agentscm::git_collisions::pickup(&git, &dir, &check, until)
    })
    .await
    .ok()?;
    if field("pickup") != Some(state.as_str())
        && let (Some(request_id), Some(response_id)) = (field("request_id"), field("response_id"))
    {
        let report = CoordinationAck {
            request_id: request_id.to_owned(),
            target_work_id: None,
            session: session.to_owned(),
            expected_updated_seq: 0,
            pickup: Some(PickupReport {
                response_id: response_id.to_owned(),
                source_revision: revision.clone(),
                state,
            }),
        };
        if let Ok(client) = forge_http::client() {
            let request = client
                .post(format!("{hub}/v1/hub/standup/coordination/ack"))
                .bearer_auth(token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(&report).ok()?);
            let _ = tokio::time::timeout(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(500)),
                send(request, REPLY_BYTES),
            )
            .await;
        }
    }
    let short = &revision[..12];
    let branch = field("branch").map(|name| agentscm::third_party::ThirdPartyText::name(name, 120));
    Some(match (state, branch) {
        (PickupState::Observed, _) => return None,
        (PickupState::MissingObject, Some(branch)) => format!(
            "AgentSCM: the holder's commit {short} is not in this checkout. Run `git fetch <remote> {branch}` then `git merge {revision}`, then edit; if it will not fetch, ask the holder. This edit is allowed."
        ),
        (PickupState::MissingObject, None) => format!(
            "AgentSCM: the holder's commit {short} is not in this checkout and no branch was named. Ask the holder where it is pushed, then `git merge {revision}`. This edit is allowed."
        ),
        (PickupState::NotIncorporated, _) => format!(
            "AgentSCM: the holder's commit {short} is in this checkout but this branch does not contain it. Run `git merge {revision}`, then edit. This edit is allowed."
        ),
        (PickupState::Unavailable, _) => format!(
            "AgentSCM: could not check whether this checkout has the holder's commit {short}. Run `git merge-base --is-ancestor {revision} HEAD`; if it fails, `git merge {revision}`. This edit is allowed."
        ),
    })
}

#[cfg(not(unix))]
async fn handoff_note(
    _: &Value,
    _: &str,
    _: &str,
    _: &str,
    _: &Path,
    _: Instant,
) -> Option<String> {
    None
}

/// The Git executable for the bounded local queries, which take an absolute path.
#[cfg(unix)]
fn git_exe() -> PathBuf {
    crate::quickstart::detect::which("git")
        .and_then(|path| path.canonicalize().ok())
        .unwrap_or_else(|| PathBuf::from("/usr/bin/git"))
}

/// The edit paths Git reports as unmerged in `checkout`: a merge, rebase, cherry-pick, revert or
/// stash apply stopped on them. Resolving such a conflict is not parallel authoring: both sides
/// are already committed, and it has to be resolved in this checkout whoever holds the file. So
/// these paths are not sent to the Hub; the edit is checked against no hold and takes none. The
/// normal check returns when Git no longer lists the path. Empty when Git cannot say.
#[cfg(unix)]
fn unmerged(checkout: &Path, edits: &[EditPath], deadline: Instant) -> Vec<String> {
    if edits.is_empty() {
        return Vec::new();
    }
    let paths: Vec<&str> = edits.iter().map(|edit| edit.path.as_str()).collect();
    let deadline = deadline.min(Instant::now() + Duration::from_millis(500));
    // shortcut: one Git call for every edit (10 to 20 ms), look for Git's in-progress markers first if hook time matters
    agentscm::git_collisions::unmerged_paths(&git_exe(), checkout, &paths, deadline)
        .unwrap_or_default()
}

#[cfg(not(unix))]
fn unmerged(_: &Path, _: &[EditPath], _: Instant) -> Vec<String> {
    Vec::new()
}

/// Said beside an edit of unmerged paths, so that it does not read as a silent pass.
fn conflict_note(paths: &[String]) -> String {
    let paths: Vec<String> = paths
        .iter()
        .map(|path| agentscm::third_party::ThirdPartyText::name(path, 160).to_string())
        .collect();
    format!(
        "AgentSCM: unresolved Git conflict in {} in this checkout, so this edit was not checked against other agents' holds and holds nothing. Change only what resolves the conflict; the normal check returns once Git no longer reports the path as unmerged.",
        paths.join(", ")
    )
}

#[cfg(unix)]
const BRANCH_SESSIONS: usize = 32;
#[cfg(unix)]
const BRANCH_MARKERS: usize = 256;

#[cfg(unix)]
fn branch_cache_path(config: &Path, key: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    config
        .join("agentscm")
        .join("branch-observations")
        .join(agentscm::store::hex_encode(&Sha256::digest(key)))
        .join("cache.json")
}

#[cfg(unix)]
fn branch_lock(path: &Path, deadline: Instant) -> Option<std::fs::File> {
    use std::fs::TryLockError;
    use std::os::unix::fs::OpenOptionsExt;
    if Instant::now() >= deadline {
        return None;
    }
    let retry_until = deadline.min(Instant::now() + Duration::from_millis(50));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    loop {
        if Instant::now() >= retry_until {
            return None;
        }
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(_)) => return None,
        }
        let remaining = retry_until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
    }
}

#[cfg(unix)]
fn branch_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Maintenance is only at SessionStart. Both directory and child enumeration are
/// capped; only our regular files are removed, with no symlink traversal.
#[cfg(unix)]
fn prepare_branch_session(config: &Path, key: &str, deadline: Instant) -> bool {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let cache = branch_cache_path(config, key);
    let Some(session) = cache.parent() else {
        return false;
    };
    let Some(root) = session.parent() else {
        return false;
    };
    if std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .is_err()
        || !std::fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir())
    {
        return false;
    }
    let Some(_lock) = branch_lock(&root.join(".lock"), deadline) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    let entries: Vec<_> = entries.take(BRANCH_SESSIONS + 2).collect();
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        if entry.file_name() == ".lock" {
            continue;
        }
        let path = entry.path();
        let is_session = entry.file_name().to_str().is_some_and(branch_name)
            && entry.file_type().is_ok_and(|kind| kind.is_dir());
        let old = is_session
            && std::fs::symlink_metadata(path.join("created"))
                .ok()
                .filter(|metadata| metadata.is_file())
                .or_else(|| {
                    std::fs::symlink_metadata(&path)
                        .ok()
                        .filter(|metadata| metadata.is_dir())
                })
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(4 * 60 * 60));
        if old {
            remove_branch_session(&path);
        }
    }
    // Count after bounded expiry work, so one stray over-cap entry cannot
    // permanently prevent reclaiming the sessions inspected above.
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    let entries: Vec<_> = entries.take(BRANCH_SESSIONS + 2).collect();
    if entries.len() > BRANCH_SESSIONS + 1 || entries.iter().any(Result::is_err) {
        return false;
    }
    let retained = entries
        .iter()
        .flatten()
        .filter(|entry| entry.file_name() != ".lock")
        .count();
    if std::fs::symlink_metadata(session).is_ok_and(|metadata| metadata.is_dir()) {
        return true;
    }
    if retained >= BRANCH_SESSIONS {
        return false;
    }
    if std::fs::DirBuilder::new()
        .mode(0o700)
        .create(session)
        .is_err()
    {
        return false;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(session.join("created"))
        .is_ok()
}

#[cfg(unix)]
fn remove_branch_session(path: &Path) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    let entries: Vec<_> = entries.take(BRANCH_MARKERS + 5).collect();
    if entries.len() > BRANCH_MARKERS + 4 {
        return;
    }
    for entry in entries.into_iter().flatten() {
        let name = entry.file_name();
        let recognized = name.to_str().is_some_and(|name| {
            matches!(name, "cache.json" | "created" | ".lock" | "count")
                || name.strip_suffix(".seen").is_some_and(branch_name)
        });
        if recognized && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let _ = std::fs::remove_dir(path);
}

/// Constant work per edit. Reserve one of a fixed number of markers while holding
/// a lock with a short, deadline-bounded contention retry; reserving before
/// creation bounds files even after a crash.
#[cfg(unix)]
fn branch_marker(config: &Path, key: &str, marker: &str, deadline: Instant) -> bool {
    use sha2::{Digest, Sha256};
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    let cache = branch_cache_path(config, key);
    let Some(parent) = cache.parent() else {
        return false;
    };
    if !std::fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    let Some(_lock) = branch_lock(&parent.join(".lock"), deadline) else {
        return false;
    };
    let path = parent.join(format!(
        "{}.seen",
        agentscm::store::hex_encode(&Sha256::digest(marker))
    ));
    if std::fs::symlink_metadata(&path).is_ok() {
        return false;
    }
    let Ok(mut count) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(parent.join("count"))
    else {
        return false;
    };
    if !count
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= 16)
    {
        return false;
    }
    let mut text = String::new();
    if Read::by_ref(&mut count)
        .take(16)
        .read_to_string(&mut text)
        .is_err()
    {
        return false;
    }
    let used = if text.is_empty() {
        0
    } else {
        text.parse::<usize>().unwrap_or(BRANCH_MARKERS)
    };
    if used >= BRANCH_MARKERS
        || count.seek(SeekFrom::Start(0)).is_err()
        || count.set_len(0).is_err()
        || write!(count, "{}", used + 1).is_err()
    {
        return false;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .is_ok()
}

#[cfg(unix)]
fn read_branch_cache(path: &Path) -> Option<agentscm::git_collisions::AdvisorySnapshot> {
    use agentscm::git_collisions::{ADVISORY_BYTES, AdvisorySnapshot};
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    if file.metadata().ok()?.len() > ADVISORY_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(ADVISORY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > ADVISORY_BYTES {
        return None;
    }
    let snapshot: AdvisorySnapshot = serde_json::from_slice(&bytes).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    snapshot.valid(now).then_some(snapshot)
}

#[cfg(unix)]
fn write_branch_cache(path: &Path, snapshot: &agentscm::git_collisions::AdvisorySnapshot) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(bytes) = serde_json::to_vec(snapshot) else {
        return false;
    };
    if bytes.len() > agentscm::git_collisions::ADVISORY_BYTES {
        return false;
    }
    if !std::fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    // A per-session create_new file needs no replacement or shared cache lock.
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    else {
        return false;
    };
    file.write_all(&bytes).is_ok()
}

const MAX_WORKSPACE_ROOTS: usize = 16;
/// Every new worktree of a connected checkout is covered, so this means the repository itself.
const NO_CONNECTION: &str =
    "no client connection for this repository; run `agentscm quickstart` in it once";
const NO_EDIT_CONNECTION: &str = "no client connection for an edit path";
/// The Hub renews a session's lease at most this often, so activity in between stays local.
const ACTIVITY_EVERY: Duration = Duration::from_secs(60);
const MAX_EDIT_PATHS: usize = 256;
const PATCH_HEADERS: [&str; 4] = [
    "*** Update File: ",
    "*** Add File: ",
    "*** Delete File: ",
    "*** Move to: ",
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditPath {
    header: Option<&'static str>,
    path: String,
}

/// A failed Git identity lookup is distinguishable from a legacy or non-Git request.
fn hook_checkout_id(root: &Path) -> Option<String> {
    client_config::checkout_id(root)
        .unwrap_or_else(|_| Some(agentscm::hub::work::UNKNOWN_CHECKOUT.into()))
}

#[derive(Debug)]
struct RoutedClient {
    connection: Connection,
    /// The registered root, or a linked worktree of it.
    checkout: PathBuf,
    endpoint_agent: String,
    payload: Value,
    /// The call's edit paths, relative to `checkout`.
    edits: Vec<EditPath>,
}

fn patch_text(input: &Value) -> Option<&str> {
    input.as_str().or_else(|| input["command"].as_str())
}

fn valid_path_text(path: &str) -> bool {
    !path.is_empty() && path.len() <= 1024 && !path.chars().any(char::is_control)
}

fn tool_call(agent: &str, payload: &Value) -> (String, Value) {
    if agent == "copilot"
        && (payload.get("hook_event_name").is_none() || payload.get("toolName").is_some())
    {
        let input = match payload.get("toolArgs") {
            Some(Value::String(text)) => serde_json::from_str(text).unwrap_or_else(|_| {
                if payload["toolName"]
                    .as_str()
                    .is_some_and(|tool| tool.eq_ignore_ascii_case("apply_patch"))
                {
                    Value::String(text.clone())
                } else {
                    Value::Null
                }
            }),
            Some(input) => input.clone(),
            None => Value::Null,
        };
        return (
            payload["toolName"].as_str().unwrap_or_default().to_owned(),
            input,
        );
    }
    (
        payload["tool_name"].as_str().unwrap_or_default().to_owned(),
        payload.get("tool_input").cloned().unwrap_or(Value::Null),
    )
}

/// The files a patch names in its `*** ... File:` headers.
fn patch_paths(patch: &str) -> Result<Vec<EditPath>, String> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        if let Some((header, path)) = PATCH_HEADERS
            .iter()
            .find_map(|header| line.strip_prefix(header).map(|path| (*header, path)))
        {
            let path = path.trim();
            if valid_path_text(path) {
                paths.push(EditPath {
                    header: Some(header),
                    path: path.to_owned(),
                });
            } else {
                return Err("edit path not understood".into());
            }
        }
        if paths.len() > MAX_EDIT_PATHS {
            return Err("too many edit paths".into());
        }
    }
    if paths.is_empty() {
        return Err("edit path not understood".into());
    }
    Ok(paths)
}

/// The files a table agent's tool call edits: none for a tool that is not one of its edit or
/// patch tools, an error for one whose file cannot be read.
fn table_edit_paths(table: &CommandHooks, payload: &Value) -> Result<Vec<EditPath>, String> {
    let tool = payload["tool_name"].as_str().unwrap_or_default();
    let input = &payload["tool_input"];
    if let Some((_, key)) = table
        .patch_tools
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(tool))
    {
        return patch_paths(input[*key].as_str().ok_or("edit path not understood")?);
    }
    if !table
        .edit_tools
        .iter()
        .any(|name| name.eq_ignore_ascii_case(tool))
    {
        return Ok(Vec::new());
    }
    // grok's `edit` tool names its file `filePath`.
    let path = input["file_path"]
        .as_str()
        .or_else(|| input["filePath"].as_str())
        .filter(|path| valid_path_text(path))
        .ok_or("edit path not understood")?;
    Ok(vec![EditPath {
        header: None,
        path: path.to_owned(),
    }])
}

fn generic_edit_paths(payload: &Value) -> Result<Vec<EditPath>, String> {
    let Some(value) = payload.get("paths").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| "edit path not understood".to_owned())?;
    if items.len() > MAX_EDIT_PATHS {
        return Err("too many edit paths".into());
    }
    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        let path = item
            .as_str()
            .filter(|path| valid_path_text(path))
            .ok_or_else(|| "edit path not understood".to_owned())?;
        paths.push(EditPath {
            header: None,
            path: path.to_owned(),
        });
    }
    Ok(paths)
}

fn edit_paths(agent: &str, payload: &Value) -> Result<Vec<EditPath>, String> {
    if let Some(table) = table(agent) {
        return table_edit_paths(table, payload);
    }
    if agent == "generic" {
        return generic_edit_paths(payload);
    }
    let (tool, input) = tool_call(agent, payload);
    let mut paths = Vec::new();
    if tool.eq_ignore_ascii_case("apply_patch") {
        let patch = patch_text(&input).ok_or_else(|| "edit path not understood".to_owned())?;
        return patch_paths(patch);
    }
    if [
        "edit",
        "write",
        "multiedit",
        "notebookedit",
        "create",
        "str_replace_editor",
        "delete",
        "write_file",
        "replace",
    ]
    .iter()
    .any(|name| tool.eq_ignore_ascii_case(name))
    {
        let path = ["file_path", "notebook_path", "path", "filePath"]
            .iter()
            .find_map(|field| input[*field].as_str())
            .ok_or_else(|| "edit path not understood".to_owned())?;
        if !valid_path_text(path) {
            return Err("edit path not understood".into());
        }
        paths.push(EditPath {
            header: None,
            path: path.to_owned(),
        });
    }
    Ok(paths)
}

fn unique_connection(
    connections: &[Connection],
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Result<Option<(&Connection, PathBuf)>, String> {
    let mut found: Vec<(&Connection, PathBuf)> = Vec::new();
    for candidate in candidates {
        let connection = match client_config::connection_for_checkout(connections, &candidate) {
            Some((connection, _)) => connection,
            // An unregistered nested Git checkout must never inherit the parent's credential.
            None if client_config::connection_for_path(connections, &candidate).is_some() => {
                return Err("path belongs to another Git checkout".into());
            }
            None => continue,
        };
        if !found.iter().any(|(saved, _)| saved.root == connection.root) {
            found.push((connection, candidate));
        }
    }
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        _ => Err("repository route is ambiguous".into()),
    }
}

fn match_edit<'a>(
    payload: &Value,
    connections: &'a [Connection],
    path: &str,
) -> Result<Option<(&'a Connection, PathBuf)>, String> {
    if payload["workspace_roots"]
        .as_array()
        .is_some_and(|roots| roots.len() > MAX_WORKSPACE_ROOTS)
    {
        return Err("too many workspace roots".into());
    }
    // A containing root without a checkout match is kept so the caller refuses a nested checkout.
    let route = |candidate: &Path| {
        client_config::connection_for_checkout(connections, candidate)
            .map(|(connection, _)| connection)
            .or_else(|| client_config::connection_for_path(connections, candidate))
    };
    let path = Path::new(path);
    if path.is_absolute() {
        return Ok(route(path).map(|connection| (connection, path.to_owned())));
    }
    if let Some(cwd) = payload["cwd"].as_str() {
        let candidate = Path::new(cwd).join(path);
        if let Some(connection) = route(&candidate) {
            return Ok(Some((connection, candidate)));
        }
    }
    let workspace_candidates = payload["workspace_roots"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_WORKSPACE_ROOTS)
        .filter_map(Value::as_str)
        .map(|root| Path::new(root).join(path));
    if let Some(found) = unique_connection(connections, workspace_candidates)? {
        return Ok(Some(found));
    }
    Ok(None)
}

fn match_session<'a>(
    payload: &Value,
    connections: &'a [Connection],
) -> Result<Option<(&'a Connection, PathBuf)>, String> {
    if payload["workspace_roots"]
        .as_array()
        .is_some_and(|roots| roots.len() > MAX_WORKSPACE_ROOTS)
    {
        return Err("too many workspace roots".into());
    }
    let cwd = payload["cwd"].as_str().map(PathBuf::from);
    let workspace_roots = payload["workspace_roots"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_WORKSPACE_ROOTS)
        .filter_map(Value::as_str)
        .map(PathBuf::from);
    unique_connection(connections, cwd.into_iter().chain(workspace_roots))
}

type RouteKey = (PathBuf, String, String, PathBuf);
type RouteMemo = std::sync::Mutex<
    std::collections::HashMap<RouteKey, std::sync::Arc<std::sync::Mutex<Option<Instant>>>>,
>;

/// Whether `check` holds for `key`, asked once per hook process when it holds. Each key has its
/// own lock, so coordination and change capture share one origin lookup (a Git spawn) instead of
/// each paying for it; the later caller waits only as long as the first lookup, which is already
/// bounded by `ORIGIN_WAIT`. A failure is not stored: the next caller asks again, and so does a
/// caller after the hook deadline, so a long permission hold never reuses a stale answer.
fn current_memo(memo: &RouteMemo, key: RouteKey, check: impl FnOnce() -> bool) -> bool {
    let slot = memo
        .lock()
        .map(|mut memo| std::sync::Arc::clone(memo.entry(key).or_default()))
        .unwrap_or_default();
    let mut verified = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if verified.is_none_or(|at| at.elapsed() >= WATCHDOG_SESSION_START_LIMIT) {
        *verified = check().then(Instant::now);
    }
    verified.is_some()
}

fn is_current_in_once(connection: &Connection, checkout: &Path) -> bool {
    // Permission registration and token renewal run after the watchdog is disarmed, and a
    // process without a watchdog is not a hook: both verify the checkout afresh.
    if !watchdog_armed() {
        return client_config::is_current_in(connection, checkout);
    }
    static MEMO: std::sync::LazyLock<RouteMemo> = std::sync::LazyLock::new(Default::default);
    let key = (
        connection.root.clone(),
        connection.origin_host.clone(),
        connection.repo.clone(),
        checkout.to_path_buf(),
    );
    current_memo(&MEMO, key, || {
        client_config::is_current_in(connection, checkout)
    })
}

fn route_client(agent: &str, payload: &Value) -> Result<RoutedClient, String> {
    let connections = client_config::load().map_err(|_| "client connections unavailable")?;
    let routed = route_client_with(agent, payload, &connections)?;
    if !is_current_in_once(&routed.connection, &routed.checkout) {
        return Err("client connection no longer matches this checkout".into());
    }
    Ok(routed)
}

/// [`route_client`] off the async workers, which it would hold across its Git calls.
async fn route_client_blocking(
    agent: &str,
    payload: &std::sync::Arc<Value>,
) -> Result<RoutedClient, String> {
    let (agent, payload) = (agent.to_owned(), std::sync::Arc::clone(payload));
    tokio::task::spawn_blocking(move || route_client(&agent, &payload))
        .await
        .map_err(|_| "client routing failed")?
}

/// The endpoint and body for a hook sent to a Hub address (`--hub-url`): a generic client takes
/// the Hub's generic route and shape, as on a client connection. Its paths stay as the client
/// named them, with `cwd`, for the Hub to place under `root`.
fn address_route<'a>(
    agent: &str,
    payload: &'a Value,
) -> Result<(String, std::borrow::Cow<'a, Value>), String> {
    if agent != "generic" && generic_route(agent) {
        let mut out = sanitized_client(agent, payload, &edit_paths(agent, payload)?)?;
        // The working directory `flag_root` checked, so relative paths land where it looked.
        if let Some(cwd) = cwd_of(payload).to_str() {
            out["cwd"] = json!(cwd);
        }
        return Ok(("generic".into(), std::borrow::Cow::Owned(out)));
    }
    let outbound = if agent == "codex" {
        std::borrow::Cow::Owned(sanitized_codex(payload, None)?)
    } else {
        std::borrow::Cow::Borrowed(payload)
    };
    Ok((agent.to_owned(), outbound))
}

fn route_client_with(
    agent: &str,
    payload: &Value,
    connections: &[Connection],
) -> Result<RoutedClient, String> {
    let (connection, checkout, normalized) = select_client_checkout(agent, payload, connections)?;
    let endpoint_agent = if generic_route(agent) {
        "generic"
    } else {
        agent
    };
    Ok(RoutedClient {
        payload: sanitized_client(agent, payload, &normalized)?,
        connection,
        checkout,
        endpoint_agent: endpoint_agent.to_owned(),
        edits: normalized,
    })
}

/// Select source with the same connection and worktree checks for capture and coordination.
/// Capture-only native events need no coordination payload or invented lifecycle event.
fn select_client_checkout(
    agent: &str,
    payload: &Value,
    connections: &[Connection],
) -> Result<(Connection, PathBuf, Vec<EditPath>), String> {
    if connections.is_empty() {
        return Err(NO_CONNECTION.into());
    }
    let edits = edit_paths(agent, payload)?;
    let mut selected: Option<(Connection, PathBuf)> = None;
    let mut normalized = Vec::with_capacity(edits.len());
    for edit in &edits {
        let Some((connection, candidate)) = match_edit(payload, connections, &edit.path)? else {
            return Err(NO_EDIT_CONNECTION.into());
        };
        if let Some((selected, _)) = &selected
            && selected.root != connection.root
        {
            return Err("edit crosses configured repositories".into());
        }
        // An unregistered nested Git checkout must never inherit the parent's credential.
        let Some((_, checkout)) = client_config::connection_for_checkout(connections, &candidate)
            .filter(|(routed, _)| routed.root == connection.root)
        else {
            return Err("edit path belongs to another Git checkout".into());
        };
        if selected
            .as_ref()
            .is_some_and(|(_, selected)| *selected != checkout)
        {
            return Err("edit crosses Git worktrees".into());
        }
        let relative = client_config::relative(&checkout, &candidate)
            .ok_or_else(|| "edit path is outside the configured repository".to_owned())?;
        selected = Some((connection.clone(), checkout));
        normalized.push(EditPath {
            header: edit.header,
            path: relative,
        });
    }
    let (connection, checkout) = match selected {
        Some(selected) => selected,
        None => match_session(payload, connections)?
            .and_then(|(_, candidate)| {
                client_config::connection_for_checkout(connections, &candidate)
            })
            .map(|(connection, checkout)| (connection.clone(), checkout))
            .ok_or_else(|| NO_CONNECTION.to_owned())?,
    };
    Ok((connection, checkout, normalized))
}

/// One sentence for the start context that names the other repositories this computer can
/// reach now, so an agent that edits one of them knows its AgentSCM calls go there too. Names
/// only, at most six; a connection whose managed token has expired is left out.
fn also_connected(current: &Connection, connections: &[Connection], now: i64) -> Option<String> {
    const LISTED: usize = 6;
    let mut others: Vec<&str> = connections
        .iter()
        .filter(|other| other.hub != current.hub || !other.repo.eq_ignore_ascii_case(&current.repo))
        .filter(|other| {
            other
                .owned_token_expires_at
                .is_none_or(|expiry| expiry > now)
        })
        .map(|other| other.repo.as_str())
        .collect();
    others.sort_unstable();
    others.dedup();
    let more = others.len().saturating_sub(LISTED);
    others.truncate(LISTED);
    if others.is_empty() {
        return None;
    }
    let mut names = others.join(", ");
    if more > 0 {
        names.push_str(&format!(" and {more} more"));
    }
    Some(format!(
        "Also connected on this computer: {names}. An AgentSCM call with absolute paths in one of them, or with `root` set to its checkout, goes to that repository."
    ))
}

/// A start-of-session event, when an agent begins a conversation.
fn is_session_start(agent: &str, payload: &Value) -> bool {
    match payload["hook_event_name"].as_str() {
        Some(name) => matches!(name, "SessionStart" | "sessionStart"),
        // Copilot CLI's camelCase payload names no event.
        None => {
            agent == "copilot"
                && (payload.get("source").is_some() || payload.get("initialPrompt").is_some())
        }
    }
}

const AUTO_CONNECT_REFUSED: &str = "auto-connect refused: ";

/// Runs `agentscm client <command> --root <root>` as its own process, so its work finishes even
/// after this hook has answered. With `wait`, returns its one-line JSON result if it ends in
/// time; otherwise it runs on unwatched.
pub(crate) fn client_child(command: &[&str], root: &Path, wait: Option<Duration>) -> Option<Value> {
    use std::process::{Command, Stdio};
    let program = std::env::current_exe().ok()?;
    let mut child = Command::new(program)
        .args(["--no-telemetry", "client"])
        .args(command)
        .arg("--root")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(if wait.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(wait) = wait else {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return None;
    };
    let stdout = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.take(16 * 1024).read_to_string(&mut text);
        let _ = sender.send(text);
        let _ = child.wait();
    });
    let text = receiver.recv_timeout(wait).ok()?;
    serde_json::from_str(text.trim()).ok()
}

/// Try an opted-in connection for a single unambiguous checkout.
async fn auto_connect(
    agent: &str,
    payload: &Value,
    deadline: Instant,
) -> Option<std::result::Result<String, String>> {
    if crate::hub_cli::auto_connect_hubs().ok()?.is_empty() {
        return None;
    }
    let cwd = cwd_of(payload);
    let checkout = repo_root(&cwd)?;
    let main = client_config::main_checkout(&checkout);
    let roots = payload["workspace_roots"].as_array();
    if roots.is_some_and(|roots| {
        roots.len() > MAX_WORKSPACE_ROOTS
            || roots.iter().any(|root| {
                root.as_str()
                    .and_then(|root| repo_root(Path::new(root)))
                    .as_ref()
                    != Some(&checkout)
            })
    }) || edit_paths(agent, payload).ok()?.iter().any(|edit| {
        cwd.join(&edit.path)
            .ancestors()
            .find(|path| path.exists())
            .and_then(repo_root)
            .as_ref()
            != Some(&checkout)
    }) {
        return None;
    }
    let wait = recovery_wait(deadline);
    let agent = agent.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        client_child(&["auto-connect", "--agent", &agent], &main, wait)
    })
    .await
    .ok()??;
    let message = || {
        result["message"]
            .as_str()
            .filter(|message| !message.chars().any(char::is_control))
            .map(|message| Err(format!("{AUTO_CONNECT_REFUSED}{message}")))
    };
    match result["result"].as_str() {
        Some("connected") => result["repository"]
            .as_str()
            .filter(|repo| valid_repo(repo))
            .map(|repo| Ok(repo.to_owned())),
        // A refusal, or a fork's hint, with its fix.
        Some("refused" | "not_connected") => message(),
        _ => None,
    }
}

/// Give forwarding part of the existing hook budget; the child may finish after the hook.
fn recovery_wait(deadline: Instant) -> Option<Duration> {
    deadline
        .saturating_duration_since(Instant::now())
        .checked_sub(Duration::from_millis(500))
        .filter(|remaining| !remaining.is_zero())
        .map(|remaining| remaining.min(AUTO_CONNECT_WAIT))
}

async fn recover_token(
    connection: &Connection,
    checkout: &Path,
    deadline: Instant,
) -> Option<(Connection, String)> {
    let id = connection.owned_token_id.clone()?;
    if let Some(current) = crate::client_cli::refreshed_token(connection, checkout) {
        return Some(current);
    }
    let root = connection.root.clone();
    let wait = recovery_wait(deadline);
    tokio::task::spawn_blocking(move || {
        client_child(&["renew", "--recover-token", &id], &root, wait)
    })
    .await
    .ok()?;
    crate::client_cli::refreshed_token(connection, checkout)
}

/// Renew near-expiry tokens without adding latency to the hook.
fn renew_if_due(connection: &Connection) {
    let Ok(config) = config_dir() else {
        return;
    };
    let device = crate::hub_cli::saved_device(&connection.hub)
        .ok()
        .flatten()
        .map(|device| device.id)
        .unwrap_or_default();
    let key = format!("renew\0{}\0{device}", connection.root.display());
    if crate::client_cli::due(connection, agentscm::hub::store::unix_now())
        && !marked_within(&config, &key, RETRY_EVERY)
    {
        mark(&config, &key);
        client_child(&["renew"], &connection.root, None);
    }
}

/// Append historical local advice after connection and Hub context. Local scan
/// availability must not replace or take priority over coordination messages.
fn with_local_note(mut reply: Value, agent: &str, payload: &Value, note: &str) -> Value {
    if let Some(table) = table(agent) {
        return with_table_note(reply, table, payload, note, false);
    }
    for (field, supported) in [
        ("/hookSpecificOutput/additionalContext", true),
        ("/additional_context", agent == "cursor"),
        (
            "/systemMessage",
            agent == "gemini" && payload["hook_event_name"] != "BeforeAgent",
        ),
        ("/additionalContext", agent == "copilot"),
    ] {
        if !supported {
            continue;
        }
        if let Some(value) = reply.pointer_mut(field)
            && let Some(existing) = value.as_str()
        {
            *value = if existing.is_empty() {
                json!(note)
            } else {
                json!(format!("{existing}\n\n{note}"))
            };
            return reply;
        }
    }
    if agent == "generic"
        && let Some(value) = reply.get_mut("text")
        && let Some(existing) = value.as_str()
    {
        *value = if existing.is_empty() {
            json!(note)
        } else {
            json!(format!("{existing}\n\n{note}"))
        };
        if reply.get("status").and_then(Value::as_str) == Some("clean") {
            reply["status"] = json!("fyi");
        }
        return reply;
    }
    with_note(reply, agent, payload, note)
}

/// Context utilization percentage at or above which Cursor `preCompact` is genuinely near the
/// context ceiling and should proceed without an advisory (#949).
const COMPACTION_CEILING_PCT: f64 = 85.0;
const DEFAULT_COMPACTION_WINDOW: u64 = 200_000;
const DEFAULT_REMAINING_TURNS: u64 = 4;

/// Evaluates Cursor's observational `preCompact` payload (`context_usage_percent`,
/// `context_tokens`, `context_window_size`) and returns a modeled cache-cost advisory when
/// utilization is below [`COMPACTION_CEILING_PCT`]. Fails open (`None`) when telemetry is absent
/// or at/above the ceiling.
fn observe_cursor_pre_compact(payload: &Value) -> Option<String> {
    let tokens = payload["context_tokens"].as_u64().filter(|&v| v > 0);
    let window = payload["context_window_size"].as_u64().filter(|&v| v > 0);
    let pct = payload["context_usage_percent"]
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .or_else(|| {
            let (t, w) = (tokens?, window?);
            Some((t as f64 / w as f64) * 100.0)
        })?;
    if pct <= 0.0 || pct >= COMPACTION_CEILING_PCT {
        return None;
    }
    let win = window.unwrap_or(DEFAULT_COMPACTION_WINDOW);
    let cached_prefix = tokens.unwrap_or_else(|| ((win as f64) * (pct / 100.0)).round() as u64);
    if cached_prefix == 0 {
        return None;
    }
    let post_compaction = payload["post_compaction_tokens"]
        .as_u64()
        .filter(|&v| v > 0)
        .unwrap_or_else(|| (cached_prefix.saturating_mul(35) / 100).max(1));
    let remaining_turns = payload["remaining_turns"]
        .as_u64()
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_REMAINING_TURNS);
    crate::client_mcp::compaction_veto_advisory(cached_prefix, post_compaction, remaining_turns)
}

fn with_cursor_user_message(mut reply: Value, message: &str) -> Value {
    if let Some(fields) = reply.as_object_mut() {
        let combined = match fields.get("user_message").and_then(Value::as_str) {
            Some(existing) if !existing.is_empty() => format!("{existing}\n\n{message}"),
            _ => message.to_owned(),
        };
        let fitted =
            agentscm::hub::hook::fit_context(&combined, agentscm::hub::hook::CONTEXT_LIMIT);
        fields.insert("user_message".into(), json!(fitted));
    }
    reply
}

/// Append a bounded single-line repository constraint digest from `.agentscm/constraints.txt`
/// to a `SessionStart` hook reply, respecting the host context limit.
pub(crate) fn append_repo_constraints(
    reply: Value,
    agent: &str,
    payload: &Value,
    cwd: &Path,
) -> Value {
    match crate::repo_constraints::read_note_from_dir(cwd) {
        Some(note) => within_context_limit(with_local_note(reply, agent, payload, &note)),
        None => reply,
    }
}

#[cfg(unix)]
fn valid_proxy_session(proxy: &crate::client_service::StaleMcpProxy) -> Option<&str> {
    proxy
        .session
        .as_deref()
        .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
}

#[cfg(unix)]
pub(crate) fn stale_mcp_context_note(
    installed: &str,
    stale: &[crate::client_service::StaleMcpProxy],
    current_session: Option<&str>,
) -> Option<String> {
    const MAX_SHOWN: usize = 5;
    if stale.is_empty() {
        return None;
    }
    let is_current = |proxy: &crate::client_service::StaleMcpProxy| {
        current_session.is_some() && valid_proxy_session(proxy) == current_session
    };
    let ordered = stale
        .iter()
        .filter(|proxy| is_current(proxy))
        .chain(stale.iter().filter(|proxy| !is_current(proxy)));
    let mut parts = Vec::with_capacity(stale.len().min(MAX_SHOWN));
    for proxy in ordered.take(MAX_SHOWN) {
        let item = match valid_proxy_session(proxy) {
            Some(s) => {
                let quoted = serde_json::to_string(s).unwrap_or_default();
                if current_session == Some(s) {
                    format!(
                        "this session {quoted} (pid {}, v{})",
                        proxy.pid, proxy.running_version
                    )
                } else {
                    format!(
                        "session {quoted} (pid {}, v{})",
                        proxy.pid, proxy.running_version
                    )
                }
            }
            None => format!(
                "pid {} (v{}, session unknown)",
                proxy.pid, proxy.running_version
            ),
        };
        parts.push(item);
    }
    if stale.len() > MAX_SHOWN {
        parts.push(format!("+{} more", stale.len() - MAX_SHOWN));
    }
    let shown = parts.join("; ");
    Some(format!(
        "AgentSCM: MCP proxy older than installed v{installed}: {shown}. Fully quit and reopen affected agents so MCP matches the installed binary (see `agentscm client service status`)."
    ))
}

/// The hub's reply with `note` first in the agent's context.
fn with_note(reply: Value, agent: &str, payload: &Value, note: &str) -> Value {
    if let Some(table) = table(agent) {
        return with_table_note(reply, table, payload, note, true);
    }
    let Value::Object(mut top) = reply else {
        return reply;
    };
    let prefixed = |existing: Option<&Value>| match existing.and_then(Value::as_str) {
        Some(text) if !text.is_empty() => json!(format!("{note}\n\n{text}")),
        _ => json!(note),
    };
    if let Some(inner) = top
        .get_mut("hookSpecificOutput")
        .and_then(Value::as_object_mut)
    {
        let text = prefixed(inner.get("additionalContext"));
        inner.insert("additionalContext".into(), text);
        return Value::Object(top);
    }
    if agent == "cursor" {
        // Only these events take context; any other key fails a permission event's schema.
        if !matches!(
            payload["hook_event_name"].as_str(),
            Some("sessionStart" | "postToolUse" | "postToolUseFailure")
        ) {
            return Value::Object(top);
        }
        let text = prefixed(top.get("additional_context"));
        top.insert("additional_context".into(), text);
        return Value::Object(top);
    }
    if let Some(existing) = top.get("additionalContext").and_then(Value::as_str) {
        let text = if existing.is_empty() {
            json!(note)
        } else {
            json!(format!("{note}\n\n{existing}"))
        };
        top.insert("additionalContext".into(), text);
        return Value::Object(top);
    }
    if agent == "generic"
        && let Some(existing) = top.get("text").and_then(Value::as_str)
    {
        let text = if existing.is_empty() {
            json!(note)
        } else {
            json!(format!("{note}\n\n{existing}"))
        };
        top.insert("text".into(), text);
        if top.get("status").and_then(Value::as_str) == Some("clean") {
            top.insert("status".into(), json!("fyi"));
        }
        return Value::Object(top);
    }
    match context_reply(agent, payload, note) {
        Value::Object(added) if !added.is_empty() => {
            top.extend(added);
            Value::Object(top)
        }
        _ => Value::Object(top),
    }
}

#[cfg(test)]
fn route_codex_with(payload: &Value, connections: &[Connection]) -> Result<RoutedClient, String> {
    route_client_with("codex", payload, connections)
}

/// Sends only a completely read native question snapshot, independently of conversation
/// sharing. The caller has already bound the native file to this session and checkout.
pub(crate) async fn forward_questions(
    connection: &Connection,
    session: &str,
    snapshot: Option<&agentscm::hub::session_waiting::QuestionSnapshot>,
) -> Result<(), String> {
    if session.is_empty() || session.len() > 1024 || session.chars().any(char::is_control) {
        return Err("invalid native question session".into());
    }
    let payload = match snapshot {
        Some(snapshot) => {
            json!({"hook_event_name": "QuestionsSnapshot", "session_id": session, "questions": snapshot})
        }
        None => json!({"hook_event_name": "QuestionsUnavailable", "session_id": session}),
    };
    let payload = sanitized_codex(&payload, Some(&[]))?;
    let token = crate::client_cli::read_token(&connection.token_file).map_err(|_| "no token")?;
    let request = HookRequest {
        agent: "codex".into(),
        // A retained question snapshot is observation, not current-session activity.
        native: None,
        repo: Some(connection.repo.clone()),
        client: Some(client_config::onboarding_client(&connection.root, &token)),
        auth_status: false,
        pickup: false,
        silent_mode: false,
        branch: None,
        token,
        root: None,
        checkout_id: None,
        report_completion: false,
        report: None,
        cli_version: None,
        body: serde_json::to_vec(&payload).map_err(|_| "invalid native question snapshot")?,
    };
    let client = forge_http::client().map_err(|_| "hub unreachable")?;
    let request = request
        .request(&client, &connection.hub)
        .map_err(|_| "hub unreachable")?;
    let (status, reply) = tokio::time::timeout(LIMIT, send(request, REPLY_BYTES))
        .await
        .map_err(|_| "hub unreachable")?
        .map_err(|_| "hub unreachable")?;
    if status != 200 || reply["questions_accepted"] != true {
        return Err("native question snapshot not accepted".into());
    }
    Ok(())
}

/// Codex may include source, patch bodies and prompts outside the tool input. Only fields needed
/// for coordination leave the machine. For patches, only recognized operation headers survive.
fn sanitized_codex(payload: &Value, normalized: Option<&[EditPath]>) -> Result<Value, String> {
    let mut out = serde_json::Map::new();
    // `agent_id` marks a subagent's call, so the hub can keep requests for the lead session, and
    // `agent_type` says which kind of subagent it is.
    // `notification_type` says which wait a notification reports; its message is never sent.
    for (key, max) in [
        ("hook_event_name", 64),
        ("session_id", 1024),
        ("tool_name", 128),
        ("agent_id", 128),
        ("agent_type", 128),
        ("notification_type", 64),
    ] {
        if let Some(value) = payload[key]
            .as_str()
            .filter(|value| value.len() <= max && !value.chars().any(char::is_control))
        {
            out.insert(key.into(), json!(value));
        }
    }
    if payload["hook_event_name"] == "QuestionsSnapshot" {
        let mut snapshot: agentscm::hub::session_waiting::QuestionSnapshot =
            serde_json::from_value(payload["questions"].clone())
                .map_err(|_| "invalid native question snapshot")?;
        for question in &mut snapshot.pending {
            question.asks = question.asks.as_deref().and_then(line_end);
        }
        if !snapshot.valid() {
            return Err("invalid native question snapshot".into());
        }
        out.insert("questions".into(), json!(snapshot));
    }
    // A session its person cleared (`/clear`) waits for nobody; no other end reason leaves.
    if payload["hook_event_name"] == "SessionEnd" && payload["reason"] == "clear" {
        out.insert("reason".into(), json!("clear"));
    }
    // A stop that background work will resume is not a wait; only the count leaves.
    if let Some(tasks) = payload["background_tasks"].as_array() {
        out.insert("background_tasks".into(), json!(tasks.len()));
    }
    if let Some(asks) = wait_asks(payload) {
        out.insert("asks".into(), json!(asks));
    }
    // Whether the turn asked its person anything is judged here, where the whole last message
    // is: the excerpt above is only its end. Only the answer leaves, and none for a stop that
    // background work will resume.
    if payload["hook_event_name"] == "Stop"
        && let Some(active) = payload["stop_hook_active"].as_bool()
    {
        out.insert("stop_hook_active".into(), json!(active));
    }
    if payload["hook_event_name"] == "Stop"
        && !resumes_itself(payload)
        && let Some(message) = payload["last_assistant_message"]
            .as_str()
            .filter(|message| !message.trim().is_empty())
    {
        // Judged as written: its last paragraph is where an ask sits.
        let nothing = agentscm::hub::session_waiting::turn_asked_nothing(message);
        out.insert("asked_nothing".into(), json!(nothing));
    }
    if let Some(subagent) = started_subagent(payload) {
        out.insert("subagent".into(), subagent);
    }
    if normalized.is_none() {
        if let Some(cwd) = payload["cwd"]
            .as_str()
            .filter(|cwd| cwd.len() <= 4096 && !cwd.chars().any(char::is_control))
        {
            out.insert("cwd".into(), json!(cwd));
        }
        let roots: Vec<&str> = payload["workspace_roots"]
            .as_array()
            .into_iter()
            .flatten()
            .take(MAX_WORKSPACE_ROOTS)
            .filter_map(Value::as_str)
            .filter(|root| root.len() <= 4096 && !root.chars().any(char::is_control))
            .collect();
        if !roots.is_empty() {
            out.insert("workspace_roots".into(), json!(roots));
        }
    }
    let tool = payload["tool_name"].as_str().unwrap_or_default();
    let paths = match normalized {
        Some(paths) => paths.to_vec(),
        None => edit_paths("codex", payload)?,
    };
    if payload["hook_event_name"] == "PermissionRequest"
        && let Some(asks) = prompt_for(tool, &payload["tool_input"], &paths)
    {
        out.insert("asks".into(), json!(asks));
    }
    if tool.eq_ignore_ascii_case("apply_patch") && !paths.is_empty() {
        let mut headers = String::new();
        for path in paths {
            if let Some(header) = path.header {
                headers.push_str(header);
                headers.push_str(&path.path);
                headers.push('\n');
            }
        }
        out.insert("tool_input".into(), json!({"command": headers}));
    } else if let Some(path) = paths.first() {
        out.insert("tool_input".into(), json!({"path": path.path}));
    }
    Ok(Value::Object(out))
}

/// A stop that background work will resume. It is not a wait, so nothing of its message is
/// read, judged or sent.
fn resumes_itself(payload: &Value) -> bool {
    payload["background_tasks"]
        .as_array()
        .is_some_and(|tasks| !tasks.is_empty())
        || payload["background_tasks"].as_u64().is_some_and(|n| n > 0)
}

/// The most of a wait's text that leaves the machine, in characters.
const ASKS_CHARS: usize = 400;

/// What a wait asks of its person, so the Hub can show that person (and only them) what their
/// agent needs: the end of the agent's last message when it stops, or the questions it asks
/// ([`prompt_for`] says what a permission prompt is for). One line, secrets redacted, and cut to
/// its last [`ASKS_CHARS`] characters, where a closing question sits. A stop that background
/// work will resume sends none.
fn wait_asks(payload: &Value) -> Option<String> {
    match payload["hook_event_name"].as_str()? {
        "Stop" if !resumes_itself(payload) => line_end(payload["last_assistant_message"].as_str()?),
        "PreToolUse"
            if matches!(
                payload["tool_name"].as_str(),
                Some("AskUserQuestion" | "request_user_input" | "functions.request_user_input")
            ) =>
        {
            line_end(
                &payload["tool_input"]["questions"]
                    .as_array()?
                    .iter()
                    .filter_map(|q| q["question"].as_str().or_else(|| q["title"].as_str()))
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        }
        _ => None,
    }
}

/// `text` as one redacted line cut to its last [`ASKS_CHARS`] characters, marked where it is cut.
fn line_end(text: &str) -> Option<String> {
    redacted_line(text).map(|line| end_of(&line))
}

fn end_of(line: &str) -> String {
    let line = line.chars().collect::<Vec<_>>();
    let tail: String = line[line.len().saturating_sub(ASKS_CHARS)..]
        .iter()
        .collect();
    match line.len() {
        n if n > ASKS_CHARS => format!("…{tail}"),
        _ => tail,
    }
}

/// `text` as one redacted line cut to its first [`ASKS_CHARS`] characters, marked where it is cut.
fn line_start(text: &str) -> Option<String> {
    let line = redacted_line(text)?;
    let head: String = line.chars().take(ASKS_CHARS).collect();
    match line.chars().count() {
        n if n > ASKS_CHARS => Some(format!("{head}…")),
        _ => Some(head),
    }
}

/// What the end of a turn sends of the agent's last message, for a host whose hook does not name
/// it `last_assistant_message`: the end of it, and whether the whole of it asked its person
/// nothing. Judged here, where the whole message is; only the excerpt and the answer leave.
fn turn_end(message: &str) -> Option<(String, bool)> {
    let line = redacted_line(message)?;
    let nothing = agentscm::hub::session_waiting::turn_asked_nothing(message);
    Some((end_of(&line), nothing))
}

/// The payload key under which this hook hands the reply it kept to the report of the turn's
/// end. No host sends it.
const KEPT_REPLY: &str = "agentscm_kept_reply";

/// Cursor says what a reply was (`afterAgentResponse`) apart from the end of its turn (`stop`),
/// and each hook call is its own process. So the end of the reply and whether the whole of it
/// asked anything wait on this machine, in a file named by a hash of the conversation, and the
/// `stop` of the same generation takes them. True for every `afterAgentResponse`, kept or not:
/// nothing of a reply is sent before its turn ends.
fn keep_reply(config: &Path, payload: &mut Value) -> bool {
    // Only this hook hands a kept reply over: one that came with the payload is not one.
    if let Some(sent) = payload.as_object_mut() {
        sent.remove(KEPT_REPLY);
    }
    let event = payload["hook_event_name"].as_str().unwrap_or_default();
    let replied = event == "afterAgentResponse";
    if !(replied || matches!(event, "stop" | "sessionEnd")) {
        return false;
    }
    let Some(conversation) = bounded_string(&payload["conversation_id"], 1024) else {
        return replied;
    };
    let kept = marker_path(config, &format!("reply\0cursor\0{conversation}"));
    let reply = std::fs::read(&kept)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let _ = std::fs::remove_file(&kept);
    if replied {
        if let Some((asks, nothing)) = payload["text"].as_str().and_then(turn_end) {
            let reply = json!({"generation": payload["generation_id"], "asks": asks,
                "asked_nothing": nothing});
            write_kept(&kept, &reply);
        }
    } else if event == "stop"
        && let Some(reply) = reply.filter(|reply| reply["generation"] == payload["generation_id"])
    {
        payload[KEPT_REPLY] = reply;
    }
    replied
}

/// Writes what a later hook call of the same session takes up, readable by its person only.
fn write_kept(path: &Path, value: &Value) {
    let Some(dir) = path.parent() else {
        return;
    };
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    if builder.create(dir).is_err() {
        return;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    if let Ok(mut file) = options.open(path) {
        let _ = file.write_all(value.to_string().as_bytes());
    }
}

/// What a Gemini CLI permission prompt is for, from the details it gives its hooks: the command
/// of a shell call, the file of an edit (never what it writes, and no path outside the session's
/// folder), the tool and server of an MCP call, or what a fetch asks. Else the notification's
/// own message.
fn gemini_prompt_for(payload: &Value) -> Option<String> {
    let details = &payload["details"];
    let text = |key: &str| details[key].as_str().filter(|text| !text.trim().is_empty());
    let what = match details["type"].as_str() {
        Some("exec") => text("command").map(command_head),
        // Inside the session's folder the path from there, else only the file's name: a path
        // elsewhere on the machine says where its person keeps things.
        Some("edit") => text("filePath")
            .and_then(|file| {
                let inside = Path::new(file)
                    .strip_prefix(payload["cwd"].as_str()?)
                    .ok()?;
                Some(inside.to_str()?.to_owned()).filter(|inside| !inside.is_empty())
            })
            .or_else(|| text("fileName").map(str::to_owned)),
        Some("mcp") => text("toolName").map(|tool| match text("serverName") {
            Some(server) => format!("{tool} ({server})"),
            None => tool.to_owned(),
        }),
        Some("info") => text("prompt").map(str::to_owned),
        _ => None,
    };
    line_start(what.as_deref().or_else(|| payload["message"].as_str())?)
}

/// What a permission prompt is for: the host's own description of the call, where it gives one,
/// and the files an edit names (never what it writes) or else a shell's command.
fn prompt_for(tool: &str, input: &Value, edits: &[EditPath]) -> Option<String> {
    let files: Vec<String> = edits
        .iter()
        .map(|edit| {
            let does = edit
                .header
                .map_or("", |header| header.trim_start_matches("*** "));
            format!("{does}{}", edit.path)
        })
        .collect();
    let what = match &input["command"] {
        _ if !files.is_empty() => Some(files.join(", ")),
        // Only a shell's `command` is a command: an edit's is its patch, an MCP tool's an
        // argument of the call.
        _ if !agentscm::hub::hook::is_shell_tool(tool) => None,
        Value::String(command) => Some(command_head(command)),
        Value::Array(words) => Some(command_head(
            &words
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        )),
        _ => None,
    };
    // An MCP tool's `description` is one of its arguments, not the host's word for the call.
    let described = input["description"]
        .as_str()
        .filter(|text| !tool.starts_with("mcp__") && !text.trim().is_empty());
    match (described, what) {
        (Some(described), Some(what)) => line_start(&format!("{described}: {what}")),
        (Some(text), None) => line_start(text),
        (None, Some(what)) => line_start(&what),
        (None, None) => None,
    }
}

/// A command up to the text it feeds a program (a here-document, a patch). That text is what a
/// file would hold, which never leaves the machine.
fn command_head(command: &str) -> String {
    let fed = ["<<", "*** Begin Patch"]
        .iter()
        .filter_map(|mark| command.find(mark))
        .min();
    match fed {
        Some(at) => format!("{}…", command[..at].trim_end()),
        None => command.to_owned(),
    }
}

/// `text` on one line with secrets redacted, the only form in which an agent's words leave the
/// machine. `None` when nothing is left.
fn redacted_line(text: &str) -> Option<String> {
    let mut text = Value::String(text.split_whitespace().collect::<Vec<_>>().join(" "));
    agentscm::redact::redact_json(&mut text);
    text.as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// The most of a subagent's task description that leaves the machine, in characters.
const DOES_CHARS: usize = 120;

/// The subagent a finished `Agent` call started, so the Hub can show its session's person what
/// it was started to do: its id and type, and the short description its session gave it, as one
/// redacted line cut to its first [`DOES_CHARS`] characters. The prompt is never read. `running`
/// says the call returned while the subagent goes on in the background. The host names the
/// subagent only in this call's result, so nothing can be sent when it starts.
fn started_subagent(payload: &Value) -> Option<Value> {
    if payload["hook_event_name"] != "PostToolUse"
        || !matches!(payload["tool_name"].as_str(), Some("Agent" | "Task"))
    {
        return None;
    }
    let result = &payload["tool_response"];
    let id = bounded_string(&result["agentId"], 128)?;
    let does: String = redacted_line(payload["tool_input"]["description"].as_str()?)?
        .chars()
        .take(DOES_CHARS)
        .collect();
    Some(json!({"id": id, "does": does,
        "type": bounded_string(&payload["tool_input"]["subagent_type"], 128),
        "running": result["status"] == "async_launched"}))
}

fn bounded_string(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|text| text.len() <= max && !text.chars().any(char::is_control))
}

fn sanitized_client(agent: &str, payload: &Value, paths: &[EditPath]) -> Result<Value, String> {
    if let Some(table) = table(agent) {
        return sanitized_table(agent, table, payload, paths);
    }
    match agent {
        "claude" | "codex" => sanitized_codex(payload, Some(paths)),
        "cursor" => {
            let mut out = sanitized_codex(payload, Some(paths))?;
            if let Some(id) = bounded_string(&payload["conversation_id"], 1024) {
                out["conversation_id"] = json!(id);
            }
            // Cursor's `stop` names no reply: its end is what this hook kept of the turn's last
            // one (`keep_reply`), already redacted, cut and judged.
            let kept = &payload[KEPT_REPLY];
            if payload["hook_event_name"] == "stop"
                && let Some(asks) = kept["asks"]
                    .as_str()
                    .filter(|asks| asks.chars().count() <= ASKS_CHARS + 1)
                && let Some(nothing) = kept["asked_nothing"].as_bool()
            {
                out["asks"] = json!(asks);
                out["asked_nothing"] = json!(nothing);
            }
            Ok(out)
        }
        // Copilot CLI's camelCase notification may also name its event; `sessionId` says
        // which shape it is.
        "copilot"
            if payload.get("hook_event_name").is_some() && payload.get("sessionId").is_none() =>
        {
            sanitized_codex(payload, Some(paths))
        }
        "copilot" => {
            let mut out = serde_json::Map::new();
            for (key, max) in [
                ("sessionId", 1024),
                ("toolName", 128),
                ("agentId", 128),
                ("notification_type", 64),
                ("stopReason", 64),
            ] {
                if let Some(value) = bounded_string(&payload[key], max) {
                    out.insert(key.into(), json!(value));
                }
            }
            let tool = payload["toolName"].as_str().unwrap_or_default();
            if tool.eq_ignore_ascii_case("apply_patch") && !paths.is_empty() {
                let mut headers = String::new();
                for path in paths {
                    if let Some(header) = path.header {
                        headers.push_str(header);
                        headers.push_str(&path.path);
                        headers.push('\n');
                    }
                }
                out.insert("toolArgs".into(), json!({"command": headers}));
            } else if let Some(path) = paths.first() {
                out.insert("toolArgs".into(), json!({"path": path.path}));
            } else if payload.get("reason").is_some() {
                out.insert("reason".into(), json!("client-session-end"));
            } else if payload.get("source").is_some() || payload.get("initialPrompt").is_some() {
                out.insert("source".into(), json!("client-session-start"));
            }
            // What Copilot tells its person a prompt or a question is about. Its turn's end
            // names only a transcript file, which is not read.
            let asks = match payload["notification_type"].as_str() {
                Some("permission_prompt") => payload["message"].as_str().and_then(line_start),
                Some("elicitation_dialog") => payload["message"].as_str().and_then(line_end),
                _ => None,
            };
            if let Some(asks) = asks {
                out.insert("asks".into(), json!(asks));
            }
            Ok(Value::Object(out))
        }
        "gemini" => {
            let event = match payload["hook_event_name"].as_str() {
                Some("SessionStart") => "start",
                Some("BeforeTool") if !paths.is_empty() => "check",
                Some("BeforeTool" | "AfterTool") => "activity",
                Some("Notification" | "AfterAgent") => "waiting",
                Some("SessionEnd") => "done",
                _ => return Err("hook event not recognised".into()),
            };
            let mut out = json!({"agent":"gemini", "event":event});
            // Without a reason the Hub ignores the wait (a notification Gemini adds later).
            match (
                payload["hook_event_name"].as_str(),
                payload["notification_type"].as_str(),
            ) {
                // The end of the reply, and whether the whole of it asked its person anything.
                (Some("AfterAgent"), _) => {
                    out["reason"] = json!("idle");
                    if let Some((asks, nothing)) =
                        payload["prompt_response"].as_str().and_then(turn_end)
                    {
                        out["asks"] = json!(asks);
                        out["asked_nothing"] = json!(nothing);
                    }
                }
                (_, Some("ToolPermission")) => {
                    out["reason"] = json!("permission");
                    if let Some(asks) = gemini_prompt_for(payload) {
                        out["asks"] = json!(asks);
                    }
                }
                _ => {}
            }
            if event == "activity"
                && agentscm::hub::hook::is_shell_tool(payload["tool_name"].as_str().unwrap_or(""))
            {
                let before = payload["hook_event_name"] == "BeforeTool";
                out["phase"] = json!(if before { "start" } else { "end" });
            }
            if let Some(session) = bounded_string(&payload["session_id"], 1024) {
                out["session"] = json!(session);
            }
            if !paths.is_empty() {
                out["paths"] = json!(
                    paths
                        .iter()
                        .map(|path| path.path.as_str())
                        .collect::<Vec<_>>()
                );
            }
            Ok(out)
        }
        "generic" => {
            let event = match payload["event"].as_str() {
                Some(event @ ("start" | "check" | "activity" | "waiting" | "done")) => event,
                _ => return Err("hook event not recognised".into()),
            };
            let name = payload["agent"]
                .as_str()
                .filter(|name| {
                    (1..=32).contains(&name.len())
                        && name
                            .bytes()
                            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
                })
                .unwrap_or("generic");
            let mut out = json!({"agent": name, "event": event});
            if let Some(session) =
                bounded_string(&payload["session"], 1024).filter(|session| !session.is_empty())
            {
                out["session"] = json!(session);
            }
            match event {
                "activity" => {
                    if let Some(phase @ ("start" | "end")) = payload["phase"].as_str() {
                        out["phase"] = json!(phase);
                    }
                }
                "waiting" => {
                    if let Some(reason @ ("permission" | "question" | "idle")) =
                        payload["reason"].as_str()
                    {
                        out["reason"] = json!(reason);
                        if reason == "idle"
                            && let Some(nothing) = payload["asked_nothing"].as_bool()
                        {
                            out["asked_nothing"] = json!(nothing);
                        }
                    }
                    if out.get("asked_nothing") != Some(&json!(true))
                        && let Some(asks) = payload["asks"].as_str().and_then(line_end)
                    {
                        out["asks"] = json!(asks);
                    }
                }
                _ => {}
            }
            if let Some(task) = payload["task"].as_str().and_then(redacted_line) {
                let end = (0..=500.min(task.len()))
                    .rev()
                    .find(|&end| task.is_char_boundary(end))
                    .unwrap_or(0);
                let bounded = task[..end].trim_end();
                if !bounded.is_empty() {
                    out["task"] = json!(bounded);
                }
            }
            if !paths.is_empty() {
                out["paths"] = json!(
                    paths
                        .iter()
                        .map(|path| path.path.as_str())
                        .collect::<Vec<_>>()
                );
            }
            Ok(out)
        }
        _ => Err("unsupported client agent".into()),
    }
}

/// The Hub's generic reply allowlisted to `{"status", "text"}`.
fn generic_reply(reply: Value) -> Value {
    let status = reply["status"]
        .as_str()
        .filter(|status| matches!(*status, "clean" | "fyi" | "stop"))
        .unwrap_or("unknown");
    let text = reply["text"].as_str().unwrap_or_default();
    json!({"status": status, "text": text})
}

/// The table entry of a command-hook agent set up from [`agentscm::clients`].
fn table(agent: &str) -> Option<&'static CommandHooks> {
    agentscm::clients::find(agent)?.hooks
}

/// An agent whose hooks reach the Hub's generic endpoint.
fn generic_route(agent: &str) -> bool {
    agent == "generic" || agentscm::clients::find(agent).is_some_and(|client| client.generic)
}

/// The registered event a table agent's payload names.
fn table_event(table: &CommandHooks, payload: &Value) -> Option<Event> {
    table
        .event(payload["hook_event_name"].as_str()?)
        .map(|(_, event)| event)
}

/// A table agent's payload made ready: its event named as setup registered it, so every check
/// here reads it. An agent that names its session and folder only at a session start gets the
/// session the start hook recorded for the agent's process (none when that process has several
/// open) and this hook's own folder, which the agent starts it in.
fn prepare_table_payload(table: &CommandHooks, payload: &mut Value) {
    if table.tool_call_payload {
        from_tool_call(payload);
    }
    if table.camel_case
        && let Some(object) = payload.as_object_mut()
    {
        let keys: Vec<String> = object.keys().cloned().collect();
        for key in keys {
            let snake = key.chars().fold(String::new(), |mut snake, c| {
                if c.is_ascii_uppercase() {
                    snake.push('_');
                }
                snake.push(c.to_ascii_lowercase());
                snake
            });
            if snake != key && !object.contains_key(&snake) {
                let value = object.remove(&key).unwrap_or_default();
                object.insert(snake, value);
            }
        }
    }
    let Some((native, event)) = payload["hook_event_name"]
        .as_str()
        .and_then(|name| table.event(name))
    else {
        return;
    };
    payload["hook_event_name"] = json!(native);
    if !table.session_at_start_only {
        return;
    }
    if event != Event::Start
        && session_of(payload).is_none()
        && let Ok(config) = config_dir()
        && let crate::client_session::Recorded::One(session) =
            crate::client_session::recorded(&config, &crate::client_session::ancestors())
    {
        payload["session_id"] = json!(session);
    }
    if payload["cwd"].as_str().is_none()
        && let Some(cwd) = std::env::current_dir()
            .ok()
            .and_then(|cwd| cwd.to_str().map(str::to_owned))
    {
        payload["cwd"] = json!(cwd);
    }
}

/// A camelCase payload with its tool call as `toolCall` (Antigravity's) in the names the rest of
/// the hook client reads: the event, the conversation as the session, the tool and its input,
/// with an edit's `Path` as `file_path`.
fn from_tool_call(payload: &mut Value) {
    let Some(top) = payload.as_object_mut() else {
        return;
    };
    for (from, to) in [
        ("hookEventName", "hook_event_name"),
        ("conversationId", "session_id"),
    ] {
        if let Some(value) = top.get(from).cloned() {
            top.insert(to.into(), value);
        }
    }
    if let Some(call) = top.get("toolCall").cloned() {
        top.insert("tool_name".into(), call["name"].clone());
        let mut input = call["args"].clone();
        if let Some(args) = input.as_object_mut()
            && let Some(path) = args.get("Path").cloned()
        {
            args.insert("file_path".into(), path);
        }
        top.insert("tool_input".into(), input);
    }
}

/// A table agent's payload in the Hub's generic shape, as [`sanitized_client`] does Gemini's.
fn sanitized_table(
    agent: &str,
    table: &CommandHooks,
    payload: &Value,
    paths: &[EditPath],
) -> Result<Value, String> {
    let event = table_event(table, payload).ok_or("hook event not recognised")?;
    let kind = match event {
        Event::Start => "start",
        Event::PreTool if !paths.is_empty() => "check",
        Event::PreTool | Event::PostTool => "activity",
        Event::Notification | Event::Stop => "waiting",
        Event::End => "done",
    };
    let mut out = json!({"agent": agent, "event": kind});
    let message = payload["message"].as_str();
    match event {
        // The end of the reply, and whether the whole of it asked its person anything.
        Event::Stop => {
            out["reason"] = json!("idle");
            if let Some((asks, nothing)) = payload["last_assistant_message"]
                .as_str()
                .and_then(turn_end)
            {
                out["asks"] = json!(asks);
                out["asked_nothing"] = json!(nothing);
            }
        }
        // Without a reason the Hub ignores the wait.
        Event::Notification => match payload["notification_type"].as_str() {
            Some("permission_prompt") => {
                out["reason"] = json!("permission");
                if let Some(asks) = message.and_then(line_start) {
                    out["asks"] = json!(asks);
                }
            }
            Some("elicitation_dialog") => {
                out["reason"] = json!("question");
                if let Some(asks) = message.and_then(line_end) {
                    out["asks"] = json!(asks);
                }
            }
            Some("idle_prompt") => out["reason"] = json!("idle"),
            _ => {}
        },
        Event::PreTool | Event::PostTool
            if kind == "activity"
                && table.is_shell(payload["tool_name"].as_str().unwrap_or("")) =>
        {
            out["phase"] = json!(if event == Event::PreTool {
                "start"
            } else {
                "end"
            });
        }
        _ => {}
    }
    if let Some(session) = bounded_string(&payload["session_id"], 1024) {
        out["session"] = json!(session);
    }
    if !paths.is_empty() {
        out["paths"] = json!(
            paths
                .iter()
                .map(|path| path.path.as_str())
                .collect::<Vec<_>>()
        );
    }
    Ok(out)
}

/// The Hub's generic reply as a table agent reads it: a refusal before a tool call, else a note
/// where the agent takes one, else nothing. Built from the status and text alone, so nothing
/// else in the reply reaches the agent.
fn table_reply(table: &CommandHooks, reply: Value, payload: &Value) -> Value {
    let text = reply["text"].as_str().unwrap_or_default();
    if text.is_empty() {
        return json!({});
    }
    match table_event(table, payload) {
        Some(Event::PreTool) if reply["status"] == "stop" => match table.refusal {
            Refusal::PermissionDecision => json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": text,
            }}),
            Refusal::Decision | Refusal::DecisionRequired => {
                json!({"decision": "deny", "reason": text})
            }
        },
        _ => with_table_note(json!({}), table, payload, text, true),
    }
}

/// `reply` with `text` where the table agent takes a note on this event, before what is there
/// when `first`, else after it. Unchanged on an event that takes none.
fn with_table_note(
    mut reply: Value,
    table: &CommandHooks,
    payload: &Value,
    text: &str,
    first: bool,
) -> Value {
    let note = match table_event(table, payload) {
        Some(Event::Start) => table.start,
        Some(Event::PreTool) => table.note,
        _ => Note::None,
    };
    let field = match note {
        Note::None => return reply,
        Note::HookSpecific => "/hookSpecificOutput/additionalContext",
        Note::AdditionalContext => "/additionalContext",
        Note::Context => "/context",
        Note::InjectSteps => "/injectSteps/0/systemMessage/systemMessage",
    };
    if !reply.is_object() {
        return reply;
    }
    let combined = match reply.pointer(field).and_then(Value::as_str) {
        Some(existing) if !existing.is_empty() && first => format!("{text}\n\n{existing}"),
        Some(existing) if !existing.is_empty() => format!("{existing}\n\n{text}"),
        _ => text.to_owned(),
    };
    if note == Note::InjectSteps {
        // One step, as other agents get one note.
        let step = json!({"systemMessage": {"systemMessage": combined}});
        match reply["injectSteps"].as_array_mut() {
            Some(steps) if !steps.is_empty() => steps[0] = step,
            _ => reply["injectSteps"] = json!([step]),
        }
    } else if note == Note::HookSpecific {
        if !reply["hookSpecificOutput"].is_object() {
            reply["hookSpecificOutput"] = json!({});
        }
        let inner = &mut reply["hookSpecificOutput"];
        if inner.get("hookEventName").is_none() {
            inner["hookEventName"] = payload["hook_event_name"].clone();
        }
        inner["additionalContext"] = json!(combined);
    } else {
        reply[&field[1..]] = json!(combined);
    }
    reply
}

/// The Hub decides when an edit is refused: it reports a contested file once per hold, so a
/// retry under the same hold comes back clean.
fn gemini_reply(reply: Value, payload: &Value) -> Value {
    let status = reply["status"].as_str().unwrap_or_default();
    let text = reply["text"].as_str().unwrap_or_default();
    match payload["hook_event_name"].as_str() {
        Some("BeforeTool") if status == "stop" && !text.is_empty() => {
            json!({"decision":"deny", "reason":text})
        }
        Some("BeforeTool") if !text.is_empty() => json!({"systemMessage":text}),
        Some("SessionStart") if !text.is_empty() => json!({
            "hookSpecificOutput": {
                "hookEventName":"SessionStart",
                "additionalContext":text
            }
        }),
        _ => json!({}),
    }
}

const PAIR: [&str; 2] = ["permissionDecision", "permissionDecisionReason"];
type Object = serde_json::Map<String, Value>;

/// The hub's reply cut down to an allowlist: context and message fields, Cursor's `permission`
/// (allow, or "deny" with a non-empty `agent_message`) and the documented refusal,
/// `permissionDecision` "deny" with a non-empty reason, each refusal kept only on a pre-tool
/// event. The Hub decides which edits it refuses and
/// how often (once per hold for a contested file, up to its rate limit); the rest is dropped, so
/// a wrong or hostile reply cannot approve or rewrite a call.
fn defanged(reply: Value, payload: &Value) -> Value {
    let Value::Object(mut top) = reply else {
        return reply;
    };
    // A finished turn sent back with a note: `block` and a non-empty reason, on Stop only.
    let stop_block = payload["hook_event_name"] == "Stop"
        && top.get("decision").and_then(Value::as_str) == Some("block")
        && top
            .get("reason")
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.is_empty());
    top.retain(|key, _| {
        PAIR.contains(&key.as_str())
            || (stop_block && ["decision", "reason"].contains(&key.as_str()))
            || [
                "hookSpecificOutput",
                "additionalContext",
                "additional_context",
                "systemMessage",
                "permission",
                "user_message",
                "agent_message",
            ]
            .contains(&key.as_str())
    });
    let cursor_deny = top.get("permission").and_then(Value::as_str) == Some("deny")
        && top
            .get("agent_message")
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.is_empty())
        && top.get("user_message").is_none_or(Value::is_string)
        && is_pre_tool(payload);
    if !cursor_deny {
        top.remove("user_message");
        top.remove("agent_message");
        if top.contains_key("permission") {
            top.insert("permission".into(), json!("allow"));
        }
    }
    if !top.get("hookSpecificOutput").is_none_or(Value::is_object) {
        top.remove("hookSpecificOutput");
    }
    let mut inner = top
        .get_mut("hookSpecificOutput")
        .and_then(Value::as_object_mut);
    if let Some(inner) = inner.as_deref_mut() {
        inner.retain(|key, _| {
            PAIR.contains(&key.as_str())
                || ["hookEventName", "additionalContext"].contains(&key.as_str())
        });
    }
    let wants = inner.as_deref().is_some_and(denies) || denies(&top);
    let keep = wants && is_pre_tool(payload);
    if let Some(inner) = top
        .get_mut("hookSpecificOutput")
        .and_then(Value::as_object_mut)
    {
        settle(inner, keep);
    }
    settle(&mut top, keep);
    Value::Object(top)
}

fn denies(object: &Object) -> bool {
    object.get(PAIR[0]).and_then(Value::as_str) == Some("deny")
        && object
            .get(PAIR[1])
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.is_empty())
}

/// Keeps a valid deny pair when `keep`, else removes the pair.
fn settle(object: &mut Object, keep: bool) {
    if !(keep && denies(object)) {
        PAIR.iter().for_each(|key| _ = object.remove(*key));
    }
}

/// A before-the-tool event: Claude/Codex/Copilot name it, Copilot CLI's camelCase payload has
/// a tool name and no result.
fn is_pre_tool(payload: &Value) -> bool {
    match payload["hook_event_name"].as_str() {
        Some(name) => matches!(name, "PreToolUse" | "preToolUse"),
        None => payload.get("toolName").is_some() && payload.get("toolResult").is_none(),
    }
}

/// The marker key of a tool event that only renews the session's lease: every tool event except
/// the ones that check an edit (preToolUse, and postToolUse in Cursor), an in-flight call's start or
/// end, which the Hub counts so a long call stays live, and the end of a call that started a
/// subagent, which says what the subagent is for. None without a session.
fn activity_key(agent: &str, payload: &Value) -> Option<String> {
    let session = session_of(payload)?;
    let tool = tool_call(agent, payload).0;
    let shell = match table(agent) {
        Some(table) => table.is_shell(&tool),
        None => agent != "cursor" && agentscm::hub::hook::is_shell_tool(&tool),
    };
    let in_flight = agent != "cursor" && agentscm::hub::hook::is_in_flight_tool(&tool);
    if waits(agent, payload) || shell || in_flight || started_subagent(payload).is_some() {
        return None;
    }
    // A path that cannot be read is sent on, so the Hub decides.
    let edit = edit_paths(agent, payload).map_or(true, |paths| !paths.is_empty());
    let renews = match (agent, payload["hook_event_name"].as_str()) {
        _ if let Some(table) = table(agent) => match table_event(table, payload) {
            Some(Event::PreTool) => !edit,
            Some(Event::PostTool) => true,
            _ => false,
        },
        ("cursor", Some("preToolUse" | "postToolUse")) => !edit,
        ("cursor", _) => false,
        ("gemini", Some("AfterTool")) | (_, Some("PostToolUse")) => true,
        ("gemini", Some("BeforeTool")) | (_, Some("PreToolUse")) => !edit,
        ("copilot", Some("postToolUse")) => true,
        ("copilot", Some("preToolUse")) => !edit,
        ("copilot", None) => {
            payload.get("toolName").is_some() && (payload.get("toolResult").is_some() || !edit)
        }
        _ => false,
    };
    renews.then(|| activity_marker(agent, session, payload))
}

/// Kept per subagent, so a sibling's work cannot use up the call that ends another's wait.
fn activity_marker(agent: &str, session: &str, payload: &Value) -> String {
    match ["agent_id", "agentId"]
        .into_iter()
        .find_map(|key| payload[key].as_str())
    {
        Some(asker) => format!("activity\0{agent}\0{session}\0{asker}"),
        None => format!("activity\0{agent}\0{session}"),
    }
}

/// A report that the session stopped for its person: a permission prompt, a question or the end
/// of a turn. The Hub reads which; this says only that the session's next call ends it.
fn waits(agent: &str, payload: &Value) -> bool {
    if let Some(table) = table(agent) {
        return matches!(
            table_event(table, payload),
            Some(Event::Notification | Event::Stop)
        );
    }
    match payload["hook_event_name"].as_str() {
        Some("Notification" | "PermissionRequest" | "Stop" | "AfterAgent") => true,
        Some("stop") => agent == "cursor",
        Some("QuestionsSnapshot" | "QuestionsUnavailable") => true,
        Some("PreToolUse") => matches!(
            payload["tool_name"].as_str(),
            Some("AskUserQuestion" | "request_user_input" | "functions.request_user_input")
        ),
        Some(_) => false,
        None => {
            agent == "copilot"
                && payload.get("toolName").is_none()
                && (payload.get("notification_type").is_some()
                    || payload.get("stopReason").is_some())
        }
    }
}

/// The agent name is argv, so keep it to a safe single path segment.
fn path_segment(agent: &str) -> String {
    let safe = agent
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if safe && !agent.is_empty() {
        agent.to_owned()
    } else {
        "generic".to_owned()
    }
}

/// Where the agent is working: the payload's `cwd`, else its first workspace root, else here.
fn cwd_of(payload: &Value) -> PathBuf {
    let first_root = payload["workspace_roots"][0]
        .as_str()
        .filter(|root| !root.is_empty());
    payload["cwd"]
        .as_str()
        .filter(|cwd| !cwd.is_empty())
        .or(first_root)
        .map_or_else(
            || std::env::current_dir().unwrap_or_default(),
            PathBuf::from,
        )
}

/// Added to a failure note: it is given once per session and failure, so it has to cover the edits
/// after it, which get the empty reply.
const LATER_EDITS: &str = " Later edits in this session that fail the same way are unchecked too and get no further note.";

/// The refusal for an edit `--hub-url` routing cannot place in the checkout: an empty reply would
/// read as "no one else is on this file".
const UNPLACED_EDIT: &str = "edit path not matched to the checkout";
/// The Hub ignores a longer `X-Agentscm-Root`.
const MAX_SENT_ROOT_BYTES: usize = 1024;

/// The checkout root to send as `X-Agentscm-Root` with `--hub-url` routing, which sends the
/// agent's own payload. The Hub matches each edit path against this root by its exact spelling,
/// so the root takes the edit's spelling (a host may report `/var` or `/private/var`, or a link
/// to the checkout), then `cwd`'s, then the resolved one. An edit that would still be filed
/// under another path than where it really is in the checkout (an in-repository symlink, a
/// nested worktree, a `cwd` outside the checkout) is an error, so the hook says coordination is
/// unknown instead of answering as if the file were free.
fn flag_root(agent: &str, payload: &Value, cwd: &Path) -> Result<Option<PathBuf>, String> {
    let edits: Vec<PathBuf> = edit_paths(agent, payload)
        .unwrap_or_default()
        .iter()
        .map(|edit| lexical(&cwd.join(&edit.path)))
        .collect();
    let root = repo_root(cwd);
    let sent = root.as_ref().map(|root| {
        let spells = |path: &Path| {
            path.ancestors()
                .find(|dir| dir.canonicalize().ok().as_ref() == Some(root))
                .map(Path::to_path_buf)
        };
        edits
            .iter()
            .find_map(|edit| spells(edit))
            .or_else(|| spells(cwd))
            .unwrap_or_else(|| root.clone())
    });
    let usable = sent
        .as_deref()
        .and_then(Path::to_str)
        .is_some_and(|text| text.len() <= MAX_SENT_ROOT_BYTES);
    for edit in &edits {
        // A path that cannot be resolved, or lies in no checkout, is the Hub's to judge.
        let Some(real) = resolved(edit) else { continue };
        let Some(checkout) = real
            .ancestors()
            .skip(1)
            .find(|dir| dir.join(".git").exists())
        else {
            continue;
        };
        let filed = sent
            .as_deref()
            .and_then(|sent| edit.strip_prefix(sent).ok());
        let truly = root
            .as_deref()
            .filter(|root| *root == checkout)
            .and_then(|root| real.strip_prefix(root).ok());
        if !usable || filed.is_none() || filed != truly {
            return Err(UNPLACED_EDIT.into());
        }
    }
    Ok(sent)
}

/// `path` with `.` and `..` worked out by name, as the Hub reads it.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// Where `path` really is: its nearest existing folder resolved, the rest added by name, so a
/// file that does not exist yet still has a place.
fn resolved(path: &Path) -> Option<PathBuf> {
    let mut rest = Vec::new();
    for dir in path.ancestors() {
        if let Ok(mut real) = dir.canonicalize() {
            real.extend(rest.iter().rev());
            return Some(real);
        }
        rest.push(dir.file_name()?);
    }
    None
}

struct Settings {
    url: Option<String>,
    token: Option<String>,
    token_file: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Value(String),
    File(PathBuf),
    PrivateFile(PathBuf),
}

/// The hub URL and where its token comes from. A token stored in hub.json goes only to the hub
/// that file names (or the one `AGENTSCM_HUB_URL` names): a checked-in `--hub-url` must not be
/// able to redirect it.
fn resolve(
    env: &Settings,
    flag_url: Option<&str>,
    cwd: &Path,
    file: Option<&HubFile>,
) -> Result<(String, Token), &'static str> {
    let raw = env
        .url
        .as_deref()
        .or(flag_url)
        .or(file.map(|f| f.url.as_str()))
        .ok_or("no hub configured")?;
    let url = check_base_url(raw).map_err(|_| "bad hub url")?;
    if let Some(token) = &env.token {
        return Ok((url, Token::Value(token.clone())));
    }
    if let Some(path) = &env.token_file {
        return Ok((url, Token::File(PathBuf::from(path))));
    }
    let file = file.ok_or("no token")?;
    let stored = check_base_url(&file.url).ok();
    if env.url.is_none() && stored.as_deref() != Some(url.as_str()) {
        return Err("no token for this hub; set AGENTSCM_HUB_TOKEN");
    }
    let path = token_for(file, cwd);
    if !path.is_absolute() {
        return Err("no token");
    }
    Ok((url, Token::File(path)))
}

/// What the agent gets when the hub cannot be consulted: valid JSON that never blocks. The note
/// is printed once per (agent, session); later calls in that session get the silent no-op.
fn unknown_output(agent: &str, payload: &Value, reason: &str) -> Value {
    unknown_failure(agent, payload, &HookFailure::from(reason))
}

fn unknown_failure(agent: &str, payload: &Value, failure: &HookFailure) -> Value {
    let reason = failure.text.as_str();
    // The user-wide hooks run in every project; an edit no connected checkout covers stays quiet.
    if reason == NO_EDIT_CONNECTION {
        return fail_open(agent, payload, None);
    }
    let has_visible_slot =
        context_reply(agent, payload, reason) != context_reply_with(agent, payload, None);
    // An unplaced edit is about that one edit, so every one says so.
    let note = if !has_visible_slot {
        false
    } else {
        is_session_start(agent, payload)
            || reason == UNPLACED_EDIT
            || match (session_of(payload), config_dir()) {
                (Some(session), Ok(dir)) => first_note(&dir, agent, &failure.note_key(session)),
                _ => true,
            }
    };
    fail_open(agent, payload, note.then_some(reason))
}

/// The payload's session id, under the names the supported agents use.
pub(crate) fn session_of(payload: &Value) -> Option<&str> {
    ["session_id", "conversation_id", "sessionId"]
        .into_iter()
        .filter_map(|key| payload[key].as_str())
        .find(|id| !id.is_empty())
}

/// How long a repeated hook failure note stays muted for the same `(agent, session, failure)`.
pub(crate) const FAILURE_MUTE_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Whether to print the note: true the first time this `(agent, session)` is seen or once
/// `FAILURE_MUTE_WINDOW` has elapsed since the last note. The marker is a file named by a hash,
/// so no session id or agent text is written. Any filesystem error prints.
fn first_note(config: &Path, agent: &str, session: &str) -> bool {
    first_note_within(config, agent, session, FAILURE_MUTE_WINDOW)
}

/// TTL-parameterized form of `first_note` for deterministic testing.
pub(crate) fn first_note_within(config: &Path, agent: &str, session: &str, mute: Duration) -> bool {
    let key = format!("{agent}\0{session}");
    if marked_within(config, &key, mute) {
        return false;
    }
    clear_mark(config, &key);
    first_marker(config, &key)
}

/// True the first time `key` is seen, remembered as a marker file named by its hash.
fn first_marker(config: &Path, key: &str) -> bool {
    use sha2::{Digest, Sha256};
    const KEEP: Duration = Duration::from_secs(60 * 60);
    let hash = Sha256::digest(key);
    let dir = config.join("agentscm").join("hook-notes");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    let made = builder.create(&dir);
    if made.is_err() {
        return true;
    }
    let marker = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(agentscm::store::hex_encode(&hash)));
    if let Err(e) = &marker {
        return e.kind() != std::io::ErrorKind::AlreadyExists;
    }
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let old = (entry.metadata().and_then(|m| m.modified()))
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age > KEEP);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    true
}

fn marker_path(config: &Path, key: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    (config.join("agentscm").join("hook-notes"))
        .join(agentscm::store::hex_encode(&Sha256::digest(key)))
}

/// Whether `key` was marked less than `every` ago.
pub(crate) fn marked_within(config: &Path, key: &str, every: Duration) -> bool {
    (std::fs::metadata(marker_path(config, key)).and_then(|m| m.modified()))
        .ok()
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age < every)
}

/// Mark `key` now, replacing an older mark.
pub(crate) fn mark(config: &Path, key: &str) {
    clear_mark(config, key);
    first_marker(config, key);
}

/// Remove a previously recorded mark for `key`, if present.
pub(crate) fn clear_mark(config: &Path, key: &str) {
    let _ = std::fs::remove_file(marker_path(config, key));
}

/// The reply for an unreachable hub; `note` is the reason to show, or `None` for the silent form.
fn fail_open(agent: &str, payload: &Value, note: Option<&str>) -> Value {
    match note {
        Some(reason) => {
            let timed_out = (reason.starts_with("hub")
                && reason.contains(" did not answer within"))
                || reason.starts_with("local checks took");
            let message = (if timed_out
                || reason == "hub unreachable"
                || (reason.starts_with("hub ") && reason.contains(" unreachable"))
            {
                use agentscm::hub::error_envelope::ErrorCode;
                let mut error = agentscm::hub::error_envelope::ErrorEnvelope::local(if timed_out {
                    ErrorCode::RequestTimeout
                } else {
                    ErrorCode::HubUnreachable
                });
                error.message = reason.to_owned();
                error.hook_note()
            } else {
                use agentscm::hub::error_envelope::{ErrorCode, RecoveryAction, sanitize};
                // An auto-connect refusal is the Hub's sentence, already cleaned when decoded; it
                // names the repository, so path redaction would hide the one fact it carries.
                let reason = if reason.starts_with(AUTO_CONNECT_REFUSED) {
                    reason.to_owned()
                } else {
                    sanitize(reason)
                };
                let recovery = match reason.as_str() {
                    "no token" => ErrorCode::Unauthorized.action(),
                    "bad reply" => ErrorCode::InvalidResponse.action(),
                    "payload unreadable" => ErrorCode::InvalidRequest.action(),
                    _ => RecoveryAction::Reconnect,
                };
                let reason = if reason == UNPLACED_EDIT
                    || RecoveryAction::ALL
                        .iter()
                        .any(|action| reason.contains(action.sentence()))
                {
                    reason
                } else {
                    format!("{reason}; {}", recovery.sentence())
                };
                format!(
                    "AgentSCM: coordination unknown ({reason}). Other agents' work on these files is not visible."
                )
            }) + if reason == UNPLACED_EDIT {
                ""
            } else {
                LATER_EDITS
            };
            // Always emit a sanitized human-visible warning on stderr so fail-open is never silent.
            eprintln!("{message}");
            let mut reply = context_reply(agent, payload, &message);
            if matches!(agent, "claude" | "codex" | "copilot" | "gemini")
                && let Some(top) = reply.as_object_mut()
                && !top.is_empty()
            {
                top.entry("systemMessage").or_insert_with(|| json!(message));
            }
            reply
        }
        None => context_reply_with(agent, payload, None),
    }
}

/// Why a shell call's observation is told to the agent by the client itself.
#[derive(Clone, Copy)]
enum Unreported {
    /// The Hub call failed, or its reply was not usable.
    HubFailed,
    /// The Hub answered but its reply says nothing of the observation (an older Hub).
    Unacknowledged,
}

/// Whether a Hub reply carries context for the agent on a tool event.
fn has_context(reply: &Value) -> bool {
    reply
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
}

/// The line for the agent when a shell call's observation was not reported by the Hub, so it is
/// not lost with the one-time "coordination unknown" note. `None` for a shape this client never
/// sends, including the `null` of an observation that found nothing.
fn unreported_observation(observed: &Value, why: Unreported) -> Option<String> {
    const SHOWN: usize = 20;
    match observed["outcome"].as_str()? {
        "changed" => {
            let paths: Vec<&str> = observed["paths"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            if paths.is_empty() {
                return None;
            }
            let more = paths.len() > SHOWN || observed["truncated"] == true;
            let listed = paths[..paths.len().min(SHOWN)].join(", ");
            let more = if more { ", and more" } else { "" };
            Some(match why {
                Unreported::HubFailed => format!(
                    "AgentSCM observed these files change during this shell call, but could not report them to the Hub: {listed}{more}. Call `agentscm_check` with them when the Hub is reachable."
                ),
                Unreported::Unacknowledged => format!(
                    "AgentSCM observed these files change during this shell call, but the Hub did not acknowledge them: {listed}{more}. Call `agentscm_check` with them."
                ),
            })
        }
        "unknown" => {
            let reason = observed["reason"].as_str()?.replace('_', " ");
            Some(match why {
                Unreported::HubFailed => format!(
                    "AgentSCM could not observe which files this shell call changed ({reason}) and could not report to the Hub."
                ),
                Unreported::Unacknowledged => format!(
                    "AgentSCM could not observe which files this shell call changed ({reason}), and the Hub did not acknowledge it."
                ),
            })
        }
        _ => None,
    }
}

/// `reply` with `text` added to the context of a shell call's end event (Claude Code and Codex
/// accept it there), after anything the reply already says.
fn with_post_context(mut reply: Value, agent: &str, payload: &Value, text: &str) -> Value {
    let Some(event) = payload["hook_event_name"].as_str() else {
        return reply;
    };
    if !matches!(agent, "claude" | "codex") || !event.starts_with("PostToolUse") {
        return reply;
    }
    let Some(top) = reply.as_object_mut() else {
        return reply;
    };
    let output = top
        .entry("hookSpecificOutput")
        .or_insert_with(|| json!({"hookEventName": event}));
    if !output.is_object() {
        *output = json!({"hookEventName": event});
    }
    if let Some(output) = output.as_object_mut() {
        output
            .entry("hookEventName")
            .or_insert_with(|| json!(event));
        match output.get_mut("additionalContext") {
            Some(Value::String(existing)) if !existing.is_empty() => {
                existing.push_str("\n\n");
                existing.push_str(text);
            }
            _ => {
                output.insert("additionalContext".into(), json!(text));
            }
        }
    }
    reply
}

/// The agent's reply that adds `text` to its context, where the event allows it.
fn context_reply(agent: &str, payload: &Value, text: &str) -> Value {
    context_reply_with(agent, payload, Some(text))
}

fn context_reply_with(agent: &str, payload: &Value, note: Option<&str>) -> Value {
    if let Some(table) = table(agent) {
        return note.map_or_else(
            || json!({}),
            |text| with_table_note(json!({}), table, payload, text, true),
        );
    }
    let event = payload["hook_event_name"].as_str();
    let text = |text: &str| text.to_owned();
    match (agent, event, note) {
        (
            "claude" | "codex" | "copilot",
            Some(name @ ("PreToolUse" | "SessionStart" | "UserPromptSubmit")),
            Some(r),
        ) => {
            json!({"hookSpecificOutput": {"hookEventName": name, "additionalContext": text(r)}})
        }
        ("copilot", Some("sessionStart" | "userPromptSubmitted"), Some(r)) => {
            json!({"additionalContext": text(r)})
        }
        ("copilot", None, Some(r)) if is_session_start(agent, payload) => {
            json!({"additionalContext": text(r)})
        }
        // Cursor blocks on invalid JSON, so a tool call it did not name an event for still
        // gets an explicit allow.
        ("cursor", Some("preToolUse"), _) => json!({"permission": "allow"}),
        ("cursor", Some("sessionStart" | "postToolUse" | "postToolUseFailure"), Some(r)) => {
            json!({"additional_context": text(r)})
        }
        ("gemini", Some(name @ ("SessionStart" | "BeforeAgent")), Some(r)) => json!({
            "hookSpecificOutput": {
                "hookEventName": name,
                "additionalContext": text(r)
            }
        }),
        ("gemini", Some("BeforeTool"), Some(r)) => json!({"systemMessage":text(r)}),
        ("cursor", None, _) if !payload.is_object() || payload.get("tool_name").is_some() => {
            json!({"permission": "allow"})
        }
        _ => json!({}),
    }
}

#[cfg(all(test, unix))]
mod native_capture_tests {
    use super::*;

    #[test]
    fn configured_hook_event_is_not_a_position_and_ambiguous_hints_are_refused() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
        };
        for values in [
            args(&[
                "copilot",
                "--client-connection",
                "--hook-event",
                "userPromptSubmitted",
            ]),
            args(&["--hook-event=userPromptSubmitted", "copilot"]),
            args(&["--hook-event", "userPromptSubmitted", "copilot"]),
        ] {
            assert_eq!(parse_args(&values).0, "copilot");
            assert_eq!(
                hook_event_hint(&values).unwrap().as_deref(),
                Some("userPromptSubmitted")
            );
        }
        for values in [
            args(&["copilot", "--hook-event"]),
            args(&["copilot", "--hook-event="]),
            args(&["copilot", "--hook-event", "bad event"]),
            args(&[
                "copilot",
                "--hook-event=postToolUse",
                "--hook-event=preToolUse",
            ]),
        ] {
            assert!(hook_event_hint(&values).is_err());
        }
    }

    #[test]
    fn gemini_capture_only_events_select_source_without_coordination_payloads() {
        use agentscm::change_capture::{LocalSpool, claude_code, native_hooks};
        use agentscm::change_record::{
            AgentHarnessV1, CaptureEnvelopeV1, CaptureModeV1, CapturedEventKindV1,
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("checkout");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let root = root.canonicalize().unwrap();
        let connection = Connection {
            root: root.clone(),
            origin_host: "example.test".into(),
            hub: "https://hub.example.test".into(),
            repo: "acme/widgets".into(),
            token_file: temp.path().join("token"),
            report_completion: false,
            owned_token_id: None,
            owned_token_expires_at: None,
            agents: Vec::new(),
        };
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        for (name, expected) in [
            ("BeforeAgent", CapturedEventKindV1::UserPrompt),
            ("BeforeModel", CapturedEventKindV1::SetupObserved),
        ] {
            let payload = json!({"hook_event_name":name,"session_id":"native_session","cwd":root,
                "prompt":"Visible user prompt", "llm_request":{"model":"gemini-example","messages":["excluded-context"]},
                "llm_response":{"candidates":["excluded-thought"],"usageMetadata":{"totalTokenCount":42}}});
            let original = payload.clone();
            let (_, checkout, paths) =
                select_client_checkout("gemini", &payload, std::slice::from_ref(&connection))
                    .unwrap();
            assert_eq!(checkout, root);
            assert!(paths.is_empty());
            assert!(capture_only("gemini", name));
            assert!(sanitized_client("gemini", &payload, &paths).is_err());
            let hook = native_hooks::normalize("gemini", &payload, None)
                .unwrap()
                .unwrap();
            let request = claude_code::CaptureRequest {
                operation_prefix: name.into(),
                work_id: "wrk_native".into(),
                generation: 1,
                observed_session_id: "native_session".into(),
                canonical_session_id: "native_session".into(),
                parent_session_id: None,
                capture_mode: CaptureModeV1::LocalConversation,
                live_capture_mode: CaptureModeV1::LocalConversation,
                harness: AgentHarnessV1::GeminiCli,
            };
            for event in hook.events {
                claude_code::capture_hook(&serde_json::to_vec(&event).unwrap(), &request, &spool)
                    .unwrap();
            }
            assert_eq!(payload, original);
            assert!(spool.pending(100).unwrap().iter().any(|envelope| matches!(envelope,
                CaptureEnvelopeV1::EventBatch(batch) if batch.events.iter().any(|event| event.kind == expected))));
        }
        assert!(
            !spool
                .pending(100)
                .unwrap()
                .iter()
                .any(|envelope| matches!(envelope, CaptureEnvelopeV1::Usage(_)))
        );
        let child = root.join("unregistered");
        std::fs::create_dir_all(child.join(".git")).unwrap();
        assert!(
            select_client_checkout(
                "gemini",
                &json!({"hook_event_name":"BeforeModel","cwd":child}),
                &[connection]
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn literal_fanout_skips_only_the_exact_default_work_and_preserves_tool_context() {
        let association = crate::client_session::CaptureAssociation {
            session: "native".into(),
            harness: agentscm::change_record::AgentHarnessV1::ClaudeCode,
            hub: "https://hub.example".into(),
            repo: "acme/one".into(),
            checkout: std::path::PathBuf::from("/synthetic/checkout"),
            work_id: "wrk_one".into(),
            generation: 1,
            native_start_verified: true,
        };
        let default = (
            (association.hub.clone(), association.repo.clone()),
            agentscm::change_record::CaptureTargetV1 {
                version: 1,
                work_id: association.work_id.clone(),
                generation: 1,
                session_id: "native".into(),
            },
        );
        assert!(!super::needs_associated_capture(
            &association,
            Some(&default),
            false
        ));
        assert!(super::needs_associated_capture(
            &association,
            Some(&default),
            true
        ));
        let mut other = association.clone();
        other.work_id = "wrk_two".into();
        assert!(super::needs_associated_capture(
            &other,
            Some(&default),
            false
        ));
        other = association.clone();
        other.repo = "acme/two".into();
        assert!(super::needs_associated_capture(
            &other,
            Some(&default),
            false
        ));
        other = association.clone();
        other.generation += 1;
        assert!(super::needs_associated_capture(
            &other,
            Some(&default),
            false
        ));
        assert!(super::needs_associated_capture(&association, None, false));
    }

    use super::*;

    fn changed(paths: &[&str], truncated: bool) -> Value {
        json!({"outcome": "changed", "paths": paths, "truncated": truncated})
    }

    #[test]
    fn a_shell_observation_the_hub_did_not_report_is_worded_by_why() {
        let failed = |value: &Value| unreported_observation(value, Unreported::HubFailed).unwrap();
        let silent =
            |value: &Value| unreported_observation(value, Unreported::Unacknowledged).unwrap();
        let one = changed(&["a.txt"], false);
        assert_eq!(
            failed(&one),
            "AgentSCM observed these files change during this shell call, but could not report them to the Hub: a.txt. Call `agentscm_check` with them when the Hub is reachable."
        );
        assert_eq!(
            silent(&one),
            "AgentSCM observed these files change during this shell call, but the Hub did not acknowledge them: a.txt. Call `agentscm_check` with them."
        );
        // More than the shown paths, or a truncated list, ends in ", and more".
        let many: Vec<String> = (0..21).map(|n| format!("f{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let text = failed(&changed(&many, false));
        assert!(text.contains("f19, and more."), "{text}");
        assert!(!text.contains("f20"), "{text}");
        assert!(failed(&changed(&["a", "b"], true)).contains("a, b, and more."));
        assert!(!failed(&one).contains("and more"));
        let unknown = json!({"outcome": "unknown", "reason": "missing_snapshot"});
        assert_eq!(
            failed(&unknown),
            "AgentSCM could not observe which files this shell call changed (missing snapshot) and could not report to the Hub."
        );
        assert_eq!(
            silent(&unknown),
            "AgentSCM could not observe which files this shell call changed (missing snapshot), and the Hub did not acknowledge it."
        );
        // Nothing observed, or a shape this client never sends, says nothing.
        for other in [
            Value::Null,
            json!({"outcome": "changed", "paths": []}),
            json!({}),
        ] {
            assert_eq!(unreported_observation(&other, Unreported::HubFailed), None);
        }
    }

    #[test]
    fn a_shell_observation_line_is_added_to_the_end_events_of_claude_and_codex_only() {
        let line = "LINE";
        for (agent, event) in [
            ("claude", "PostToolUse"),
            ("claude", "PostToolUseFailure"),
            ("codex", "PostToolUse"),
            ("codex", "PostToolUseFailure"),
        ] {
            let payload = json!({"hook_event_name": event});
            let reply = with_post_context(json!({}), agent, &payload, line);
            assert_eq!(
                reply,
                json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": line}})
            );
        }
        for (agent, event) in [
            ("claude", "PreToolUse"),
            ("cursor", "postToolUse"),
            ("gemini", "AfterTool"),
        ] {
            let payload = json!({"hook_event_name": event});
            assert_eq!(
                with_post_context(json!({}), agent, &payload, line),
                json!({})
            );
        }
    }

    #[test]
    fn a_shell_observation_line_extends_what_the_reply_already_says() {
        let payload = json!({"hook_event_name": "PostToolUse"});
        let existing = json!({"hookSpecificOutput": {
            "hookEventName": "PostToolUse", "additionalContext": "first"}, "other": 1});
        let reply = with_post_context(existing, "claude", &payload, "LINE");
        assert_eq!(
            reply["hookSpecificOutput"]["additionalContext"],
            "first\n\nLINE"
        );
        assert_eq!(reply["other"], 1);
        // Empty context takes no separator.
        let empty = json!({"hookSpecificOutput": {"additionalContext": ""}});
        let reply = with_post_context(empty, "claude", &payload, "LINE");
        assert_eq!(reply["hookSpecificOutput"]["additionalContext"], "LINE");
        // An output without context keeps its other fields.
        let bare = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "kept": true}});
        let reply = with_post_context(bare, "codex", &payload, "LINE");
        assert_eq!(
            reply,
            json!({"hookSpecificOutput": {
                "hookEventName": "PostToolUse", "kept": true, "additionalContext": "LINE"}})
        );
        // One that is not an object is replaced.
        let odd = json!({"hookSpecificOutput": "text"});
        let reply = with_post_context(odd, "claude", &payload, "LINE");
        assert_eq!(reply["hookSpecificOutput"]["additionalContext"], "LINE");
    }

    #[test]
    fn a_hub_reply_has_context_only_when_the_agent_would_read_something() {
        assert!(has_context(
            &json!({"hookSpecificOutput": {"additionalContext": "x"}})
        ));
        assert!(!has_context(
            &json!({"hookSpecificOutput": {"additionalContext": ""}})
        ));
        assert!(!has_context(&json!({"hookSpecificOutput": {}})));
        assert!(!has_context(&json!({})));
    }

    #[cfg(unix)]
    #[test]
    fn the_sent_root_takes_the_edits_spelling_and_an_unplaced_edit_is_an_error() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let real = git_repo(temp.path(), "real");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::create_dir_all(real.join("a/b")).unwrap();
        let link = temp.path().join("link");
        symlink(&real, &link).unwrap();
        let edit = |cwd: &Path, file: &Path| {
            let payload = json!({"hook_event_name": "PreToolUse", "cwd": cwd, "tool_name": "Edit",
                "tool_input": {"file_path": file}});
            flag_root("claude", &payload, cwd)
        };
        let ok = |root: &Path| Ok(Some(root.to_path_buf()));

        // Either spelling of the checkout, in either place, files the edit where it is.
        assert_eq!(edit(&link.join("src"), &link.join("src/a.rs")), ok(&link));
        assert_eq!(edit(&link.join("src"), &real.join("src/a.rs")), ok(&real));
        assert_eq!(edit(&real.join("src"), &link.join("src/a.rs")), ok(&link));
        assert_eq!(edit(&real, Path::new("src/new/b.rs")), ok(&real));
        // Without an edit the root takes `cwd`'s spelling.
        let start = json!({"hook_event_name": "SessionStart", "cwd": link.join("src")});
        assert_eq!(flag_root("claude", &start, &link.join("src")), ok(&link));
        // A file in no checkout is the Hub's to judge.
        assert_eq!(edit(&real, &temp.path().join("notes.txt")), ok(&real));

        let unplaced = Err(UNPLACED_EDIT.to_owned());
        // An in-repository symlink files `lnk/f.rs` for the file at `a/b/f.rs`.
        symlink("a/b", real.join("lnk")).unwrap();
        assert_eq!(edit(&real, &real.join("lnk/f.rs")), unplaced);
        // A link from outside to a folder inside the checkout.
        let sub = temp.path().join("sub");
        symlink(real.join("src"), &sub).unwrap();
        assert_eq!(edit(&sub, &sub.join("a.rs")), unplaced);
        // A worktree nested in the checkout is another checkout.
        let nested = real.join(".claude/worktrees/x");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(edit(&real, &nested.join("src/a.rs")), unplaced);
        // A `cwd` outside every checkout, editing inside one.
        assert_eq!(edit(temp.path(), &real.join("src/a.rs")), unplaced);
    }

    #[test]
    fn native_question_snapshots_send_only_validated_redacted_wait_metadata() {
        let raw = json!({"hook_event_name":"QuestionsSnapshot","session_id":"s",
            "prompt":"private reply", "transcript_path":"private path",
            "questions":{"offset":123,"pending":[{"id":"[\"request_user_input_async\",\"call_example\",0]",
                "since":1000,"asks":"GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789\nChoose a format"}]}});
        let sent = sanitized_codex(&raw, Some(&[])).unwrap();
        let text = sent.to_string();
        assert!(!text.contains("private") && !text.contains("ghp_abc"));
        assert!(text.contains("Choose a format"));
        assert_eq!(sent["questions"]["offset"], 123);
        assert!(waits("codex", &raw));
        let mut malformed = raw;
        malformed["questions"]["pending"][0]["id"] = json!("not a question id");
        assert!(sanitized_codex(&malformed, Some(&[])).is_err());
        let synchronous = json!({"hook_event_name":"PreToolUse","tool_name":"request_user_input",
            "tool_input":{"questions":[{"question":"Choose a format"}]}});
        assert_eq!(wait_asks(&synchronous).as_deref(), Some("Choose a format"));
        assert!(waits("codex", &synchronous));
        let unavailable = json!({"hook_event_name":"QuestionsUnavailable", "session_id":"s",
            "prompt":"private", "transcript_path":"private", "questions":{"pending":["private"]}});
        let sent = sanitized_codex(&unavailable, Some(&[])).unwrap();
        assert!(waits("codex", &sent));
        assert_eq!(sent["hook_event_name"], "QuestionsUnavailable");
        assert!(!sent.to_string().contains("private"));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_question_poll_forward_and_status_preserve_the_wait_until_a_matched_reply() {
        use agentscm::backend::LocalBackend;
        use agentscm::change_capture::codex::poll_questions;
        use agentscm::hub::store::{self, ForgeIdentity, mint_bound_agent_token, unix_now};
        use agentscm::hub::{HubState, router};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;
        const SESSION: &str = "55555555-5555-4555-8555-555555555555";
        let temp = tempfile::tempdir().unwrap();
        let store = store::open(&format!(
            "sqlite://{}",
            temp.path().join("hub.sqlite").display()
        ))
        .unwrap();
        let user = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 913,
                },
                "viewer",
            )
            .unwrap();
        let (_, secret, _) =
            mint_bound_agent_token(&*store, &user.id, "codex", "acme/widgets", 101, 3600, false)
                .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut connection = connection(temp.path(), "acme/widgets");
        connection.hub = format!("http://{}", listener.local_addr().unwrap());
        connection.token_file = temp.path().join("token");
        std::fs::write(&connection.token_file, secret.expose()).unwrap();
        std::fs::set_permissions(
            &connection.token_file,
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let app = router(HubState::new(
            store,
            Arc::new(LocalBackend::open(temp.path().join("objects")).unwrap()),
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let path = temp.path().join("rollout.jsonl");
        let append = |value: Value| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(file, "{value}").unwrap();
        };
        append(json!({"type":"session_meta","payload":{"id":SESSION}}));
        let item = |value: Value| {
            json!({"type":"event_msg","timestamp":"2026-11-15T12:00:00Z",
            "payload":{"type":"item_completed","thread_id":SESSION,"item":value}})
        };
        append(item(
            json!({"type":"AgentMessage","id":"call_question","delivery":"async",
            "content":[],"questions":[{"title":"Choose a format","options":["JSON","CSV"]}]}),
        ));
        let mut cursor = None;
        let read = |cursor: &mut Option<_>| {
            let mut report = poll_questions(&path, SESSION, cursor).unwrap();
            assert!(report.complete && report.reliable);
            // Simulate an elapsed grace interval without making a local test wait a minute.
            for question in &mut report.snapshot.pending {
                question.since = unix_now() - 70;
            }
            report.snapshot
        };
        let first = read(&mut cursor);
        forward_questions(&connection, SESSION, Some(&first))
            .await
            .unwrap();
        let client = reqwest::Client::new();
        let status = || async {
            let body = client
                .get(format!("{}/v1/hub/standup/status", connection.hub))
                .bearer_auth(secret.expose())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        };
        let waiting_count = |value: &Value| {
            value["actions"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|action| action["kind"] == "session_waiting")
                .count()
        };
        assert_eq!(waiting_count(&status().await), 0);
        append(
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"call_question","output":"{\"accepted\":true}"}}),
        );
        // Continued native work and hook events also flow through the real hooks.
        for event in ["PostToolUse", "UserPromptSubmit", "Stop", "SessionEnd"] {
            client
                .post(format!(
                    "{}/v1/hub/hook/codex?repo=acme/widgets",
                    connection.hub
                ))
                .bearer_auth(secret.expose())
                .header("content-type", "application/json")
                .body(
                    json!({"hook_event_name":event,"session_id":SESSION,"tool_name":"exec"})
                        .to_string(),
                )
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
        forward_questions(&connection, SESSION, Some(&read(&mut cursor)))
            .await
            .unwrap();
        assert_eq!(waiting_count(&status().await), 0);
        let reply = json!([{"questionItemId":first.pending[0].id,"question":"Choose a format","answer":"JSON"}]);
        append(item(
            json!({"type":"UserMessage","id":"reply","content":[{"type":"Text",
            "text":format!("<send_user_message_question_reply>{reply}</send_user_message_question_reply>")}]}),
        ));
        let answered = read(&mut cursor);
        assert!(answered.pending.is_empty());
        forward_questions(&connection, SESSION, Some(&answered))
            .await
            .unwrap();
        assert_eq!(waiting_count(&status().await), 0);
        forward_questions(&connection, SESSION, Some(&first))
            .await
            .unwrap();
        assert_eq!(waiting_count(&status().await), 0);
        std::fs::write(&connection.token_file, "invalid-token").unwrap();
        assert!(
            forward_questions(&connection, SESSION, Some(&answered))
                .await
                .is_err()
        );
        server.abort();
    }

    #[test]
    fn a_wait_sends_one_redacted_line_of_what_it_asks() {
        let long = format!(
            "{}\n\nGITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789 is set.\n\nShould I force-push the rebased branch?",
            "Context. ".repeat(80)
        );
        let stop = json!({"hook_event_name":"Stop","session_id":"s","last_assistant_message":long});
        let sent = sanitized_codex(&stop, Some(&[])).unwrap();
        let asks = sent["asks"].as_str().unwrap();
        assert!(asks.starts_with('…'), "{asks}");
        assert!(
            asks.ends_with("is set. Should I force-push the rebased branch?"),
            "{asks}"
        );
        assert!(!asks.contains("ghp_abc") && !asks.contains('\n'), "{asks}");
        assert_eq!(asks.chars().count(), ASKS_CHARS + 1);
        // The whole message is judged here and only the answer leaves. An ask before the cut
        // counts, a report that asks nothing says so, and no message is no answer.
        let judged = |message: String| {
            let stop =
                json!({"hook_event_name":"Stop","session_id":"s","last_assistant_message":message});
            sanitized_codex(&stop, Some(&[])).unwrap()["asked_nothing"].clone()
        };
        let report = "The fix is merged and the tests pass for both stores. ".repeat(12);
        assert_eq!(judged(report.clone()), true);
        assert_eq!(
            judged(format!("It is your call whether to delete them. {report}")),
            false
        );
        assert_eq!(judged("  ".into()), Value::Null);
        // Judged as written, so a question in an earlier paragraph is not the turn's ask.
        assert_eq!(
            judged(format!("Why did it fail? A stale cache.\n\n{report}")),
            true
        );

        let question = json!({"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion",
            "tool_input":{"questions":[{"question":"Which cache?"},{"question":"Now?"}]}});
        assert_eq!(wait_asks(&question).as_deref(), Some("Which cache? Now?"));
        // Nothing for other events, or a stop background work resumes.
        for quiet in [
            json!({"hook_event_name":"PostToolUse","last_assistant_message":"x"}),
            json!({"hook_event_name":"Stop","last_assistant_message":"x","background_tasks":2}),
            json!({"hook_event_name":"Stop","last_assistant_message":"  "}),
        ] {
            assert_eq!(wait_asks(&quiet), None, "{quiet}");
        }
    }

    #[test]
    fn a_permission_prompt_says_its_command_or_its_files() {
        let prompt = |tool: &str, input: Value| {
            let payload = json!({"hook_event_name":"PermissionRequest","session_id":"s",
                "tool_name":tool,"tool_input":input});
            sanitized_codex(&payload, None).unwrap()["asks"].clone()
        };
        assert_eq!(
            prompt("Bash", json!({"command":"cargo  publish\n--dry-run"})),
            "cargo publish --dry-run"
        );
        assert_eq!(
            prompt("shell", json!({"command":["bash","-lc","make deploy"]})),
            "bash -lc make deploy"
        );
        // The host's own description of the call comes first, and stands alone without one.
        assert_eq!(
            prompt(
                "Bash",
                json!({"command":"git push -f","description":"Force-push the branch"})
            ),
            "Force-push the branch: git push -f"
        );
        assert_eq!(
            prompt(
                "Agent",
                json!({"description":"Find the session keys","prompt":"PRIVATE"})
            ),
            "Find the session keys"
        );
        // An edit names its files and never what it writes: not when the edit is checked
        // elsewhere and its files are not passed, and not when a shell is fed the content.
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-PRIVATE OLD\n+PRIVATE NEW\n*** Add File: src/b.rs\n+PRIVATE\n*** End Patch";
        assert_eq!(
            prompt("apply_patch", json!({"command":patch})),
            "Update File: src/a.rs, Add File: src/b.rs"
        );
        let unlisted = json!({"hook_event_name":"PermissionRequest","session_id":"s",
            "tool_name":"apply_patch","tool_input":{"command":patch}});
        assert!(
            sanitized_codex(&unlisted, Some(&[]))
                .unwrap()
                .get("asks")
                .is_none()
        );
        assert_eq!(
            prompt(
                "Bash",
                json!({"command":"cat > .env <<'EOF'\nPRIVATE=1\nEOF"})
            ),
            "cat > .env…"
        );
        assert_eq!(
            prompt("Bash", json!({"command":format!("apply_patch {patch}")})),
            "apply_patch…"
        );
        // An MCP tool's arguments are not the host's words for the call, whatever their names.
        assert_eq!(
            prompt(
                "mcp__tracker__create_issue",
                json!({"description":"PRIVATE body","command":"PRIVATE"})
            ),
            Value::Null
        );
        assert_eq!(
            prompt("Write", json!({"file_path":"src/c.rs","content":"PRIVATE"})),
            "src/c.rs"
        );
        // A long command keeps its start, with its secrets redacted.
        let long = format!(
            "deploy GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789 {}",
            "--flag ".repeat(80)
        );
        let asks = prompt("Bash", json!({"command":long}));
        let asks = asks.as_str().unwrap();
        assert!(asks.starts_with("deploy ") && asks.ends_with('…'), "{asks}");
        assert!(!asks.contains("ghp_abc"), "{asks}");
        assert_eq!(asks.chars().count(), ASKS_CHARS + 1);
        // Nothing for a call that names neither.
        assert_eq!(prompt("mcp__files__read", json!({"id":7})), Value::Null);
    }

    #[test]
    fn cursor_says_how_its_turn_ended_from_the_reply_this_hook_kept() {
        let config = tempfile::tempdir().unwrap();
        let call = |event: &str, generation: &str, text: Option<&str>| {
            let mut payload = json!({"hook_event_name":event,"conversation_id":"c1",
                "generation_id":generation,"text":text});
            let kept = keep_reply(config.path(), &mut payload);
            (kept, sanitized_client("cursor", &payload, &[]).unwrap())
        };
        let bare = json!({"hook_event_name":"stop","conversation_id":"c1"});
        // A reply is kept on the machine and not sent; the stop of its turn says how it ended.
        let reply = "Done.\n\nGITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789 is set. Shall I  merge it?";
        assert!(call("afterAgentResponse", "g1", Some(reply)).0);
        let notes = config.path().join("agentscm").join("hook-notes");
        for kept in std::fs::read_dir(&notes).unwrap() {
            let kept = std::fs::read_to_string(kept.unwrap().path()).unwrap();
            assert!(!kept.contains("ghp_abc"), "{kept}");
        }
        let (kept, stop) = call("stop", "g1", None);
        assert!(!kept);
        assert_eq!(stop["asked_nothing"], false);
        let asks = stop["asks"].as_str().unwrap();
        assert!(asks.ends_with("is set. Shall I merge it?"), "{asks}");
        assert!(!asks.contains("ghp_abc"), "{asks}");
        // It is taken once, and a turn that only reports says so.
        assert_eq!(call("stop", "g1", None).1, bare);
        let report = "The fix is merged and the tests pass for both stores. ".repeat(12);
        call("afterAgentResponse", "g2", Some(report.as_str()));
        assert_eq!(call("stop", "g2", None).1["asked_nothing"], true);
        // Another turn's stop does not take an earlier reply, and the session's end leaves none.
        call("afterAgentResponse", "g3", Some(reply));
        assert_eq!(call("stop", "g4", None).1, bare);
        call("afterAgentResponse", "g5", Some(reply));
        assert!(!call("sessionEnd", "g5", None).0);
        assert_eq!(call("stop", "g5", None).1, bare);
        assert_eq!(std::fs::read_dir(&notes).unwrap().count(), 0);
        // A kept reply comes only from this hook: one the payload itself carries is dropped.
        let mut forged = json!({"hook_event_name":"stop","conversation_id":"c1",
            "agentscm_kept_reply":{"asks":"PRIVATE","asked_nothing":true}});
        assert!(!keep_reply(config.path(), &mut forged));
        assert_eq!(sanitized_client("cursor", &forged, &[]).unwrap(), bare);
        // Other events pass untouched, and a reply with no conversation is still not sent.
        let mut edit = json!({"hook_event_name":"postToolUse","conversation_id":"c1"});
        assert!(!keep_reply(config.path(), &mut edit));
        let mut unnamed = json!({"hook_event_name":"afterAgentResponse","text":"x"});
        assert!(keep_reply(config.path(), &mut unnamed));
    }

    #[test]
    fn a_call_that_started_a_subagent_sends_who_and_one_redacted_line_of_what_for() {
        let does = format!(
            "Find the  session\nkeys with GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789 {}",
            "and more ".repeat(30)
        );
        let done = json!({"hook_event_name":"PostToolUse","session_id":"s","tool_name":"Agent",
            "tool_input":{"description":does,"prompt":"SECRET PROMPT","subagent_type":"Explore"},
            "tool_response":{"status":"async_launched","agentId":"a4d2c8f1","content":"REPLY"}});
        let sent = sanitized_codex(&done, Some(&[])).unwrap();
        let subagent = &sent["subagent"];
        assert_eq!(
            (&subagent["id"], &subagent["type"], &subagent["running"]),
            (&json!("a4d2c8f1"), &json!("Explore"), &json!(true))
        );
        let line = subagent["does"].as_str().unwrap();
        assert!(line.starts_with("Find the session keys with "), "{line}");
        assert!(!line.contains("ghp_abc") && line.chars().count() == DOES_CHARS);
        // Neither the prompt nor the subagent's reply leaves, and the Hub always hears of it.
        let text = sent.to_string();
        assert!(
            !text.contains("SECRET") && !text.contains("REPLY"),
            "{text}"
        );
        assert_eq!(activity_key("claude", &done), None);
        // A subagent that ran to its end is named too, and said not to be running.
        let mut ended = done.clone();
        ended["tool_response"]["status"] = json!("completed");
        assert_eq!(started_subagent(&ended).unwrap()["running"], false);
        // Nothing for a call that names no subagent or says nothing of what for, or another event.
        let mut unnamed = done.clone();
        unnamed["tool_response"] = json!("Agent failed to start");
        let mut bare = done.clone();
        bare["tool_input"] = json!({"prompt":"x"});
        let mut before = done.clone();
        before["hook_event_name"] = json!("PreToolUse");
        let mut other = done.clone();
        other["tool_name"] = json!("Read");
        for none in [unnamed, bare, before, other] {
            assert_eq!(started_subagent(&none), None, "{none}");
            let sent = sanitized_codex(&none, Some(&[])).unwrap();
            assert!(sent.get("subagent").is_none(), "{sent}");
        }
        // A subagent's own events and calls say which kind it is.
        let start = json!({"hook_event_name":"SubagentStart","session_id":"s","cwd":"/r",
            "transcript_path":"/t","agent_id":"a4d2c8f1","agent_type":"Explore"});
        assert_eq!(
            sanitized_codex(&start, Some(&[])).unwrap(),
            json!({"hook_event_name":"SubagentStart","session_id":"s","agent_id":"a4d2c8f1",
                "agent_type":"Explore"})
        );
        assert_eq!(activity_key("claude", &start), None);
    }

    #[test]
    fn a_wait_sends_only_its_facts_and_its_next_call_is_never_skipped() {
        let note = json!({"hook_event_name":"Notification","session_id":"s","cwd":"/r",
            "notification_type":"permission_prompt","title":"t",
            "message":"Claude needs your permission to use Bash"});
        assert_eq!(
            sanitized_codex(&note, Some(&[])).unwrap(),
            json!({"hook_event_name":"Notification","session_id":"s",
                "notification_type":"permission_prompt"})
        );
        let stop = json!({"hook_event_name":"Stop","session_id":"s",
            "last_assistant_message":"private","background_tasks":[{"command":"npm test"}]});
        assert_eq!(
            sanitized_codex(&stop, Some(&[])).unwrap(),
            json!({"hook_event_name":"Stop","session_id":"s","background_tasks":1})
        );
        // A session's end says why only when its person cleared it.
        for (reason, sent) in [("clear", Some("clear")), ("other", None)] {
            let end = json!({"hook_event_name":"SessionEnd","session_id":"s","reason":reason});
            let out = sanitized_codex(&end, Some(&[])).unwrap();
            assert_eq!(out["reason"].as_str(), sent, "{reason}");
        }
        // Copilot CLI's notice of a prompt or a question says what it is about; no other notice
        // sends its message, and the end of its turn names only a transcript, which is not read.
        let copilot = |v: Value| sanitized_client("copilot", &v, &[]).unwrap();
        assert_eq!(
            copilot(
                json!({"sessionId":"s","notification_type":"permission_prompt",
                "title":"Permission needed","message":"Run  `git push`\nin /work?","agentId":"sub"})
            ),
            json!({"sessionId":"s","agentId":"sub","notification_type":"permission_prompt",
                "asks":"Run `git push` in /work?"})
        );
        assert_eq!(
            copilot(
                json!({"sessionId":"s","notification_type":"elicitation_dialog",
                "message":"Which branch?"})
            ),
            json!({"sessionId":"s","notification_type":"elicitation_dialog","asks":"Which branch?"})
        );
        assert_eq!(
            copilot(json!({"sessionId":"s","hook_event_name":"Notification",
                "notification_type":"permission_prompt","message":"Run x"})),
            json!({"sessionId":"s","notification_type":"permission_prompt","asks":"Run x"})
        );
        assert_eq!(
            copilot(json!({"sessionId":"s","notification_type":"shell_completed","message":"m"})),
            json!({"sessionId":"s","notification_type":"shell_completed"})
        );
        assert_eq!(
            copilot(json!({"sessionId":"s","stopReason":"end_turn","transcriptPath":"/t"})),
            json!({"sessionId":"s","stopReason":"end_turn"})
        );
        // Gemini CLI's prompt says its command, its file (never what is written) or its tool,
        // else its own message; its turn's end is excerpted and judged like Claude Code's.
        let gemini = |v: Value| sanitized_client("gemini", &v, &[]).unwrap();
        let prompt = |details: Value| {
            gemini(
                json!({"hook_event_name":"Notification","session_id":"s","cwd":"/r",
                "notification_type":"ToolPermission","message":"Tool Shell requires execution",
                "details":details}),
            )
        };
        assert_eq!(
            prompt(
                json!({"type":"exec","title":"Shell","command":"rm -rf  build","rootCommand":"rm"})
            ),
            json!({"agent":"gemini","event":"waiting","reason":"permission","session":"s",
                "asks":"rm -rf build"})
        );
        assert_eq!(
            prompt(
                json!({"type":"edit","fileName":"a.rs","filePath":"/r/src/a.rs",
                "fileDiff":"PRIVATE","newContent":"PRIVATE"})
            )["asks"],
            "src/a.rs"
        );
        assert_eq!(
            prompt(json!({"type":"edit","fileName":"hosts","filePath":"/etc/hosts"}))["asks"],
            "hosts"
        );
        assert_eq!(
            prompt(json!({"type":"mcp","serverName":"github","toolName":"create_issue"}))["asks"],
            "create_issue (github)"
        );
        assert_eq!(
            prompt(json!({"type":"ask_user","title":"Ask"}))["asks"],
            "Tool Shell requires execution"
        );
        assert_eq!(
            prompt(json!({"type":"exec","command":"cat > a <<EOF\nPRIVATE\nEOF"}))["asks"],
            "cat > a…"
        );
        assert_eq!(
            gemini(json!({"hook_event_name":"AfterAgent","session_id":"s",
                "prompt":"private","prompt_response":"All done.\nWhich branch next?"})),
            json!({"agent":"gemini","event":"waiting","reason":"idle","session":"s",
                "asks":"All done. Which branch next?","asked_nothing":false})
        );
        // The whole reply is judged, not its excerpt: an ask before the cut still counts.
        let long = format!(
            "It is your call whether to delete them. {}",
            "The fix is merged and the tests pass for both stores. ".repeat(12)
        );
        let ended = gemini(json!({"hook_event_name":"AfterAgent","session_id":"s",
            "prompt_response":long}));
        assert!(ended["asks"].as_str().unwrap().starts_with('…'), "{ended}");
        assert_eq!(ended["asked_nothing"], false);
        // A notification Gemini adds later goes without a reason, which the Hub ignores.
        assert_eq!(
            gemini(json!({"hook_event_name":"Notification","session_id":"s",
                "notification_type":"Other"})),
            json!({"agent":"gemini","event":"waiting","session":"s"})
        );
        assert!(waits("claude", &note) && waits("cursor", &json!({"hook_event_name":"stop"})));
        assert!(!waits("claude", &json!({"hook_event_name":"stop"})));
        assert!(waits(
            "copilot",
            &json!({"sessionId":"s","stopReason":"end_turn"})
        ));
        assert!(!waits(
            "copilot",
            &json!({"sessionId":"s","toolName":"bash"})
        ));
        // A question shown before the tool runs reaches the Hub, not the activity rate limit.
        let ask = json!({"hook_event_name":"PreToolUse","session_id":"s",
            "tool_name":"AskUserQuestion"});
        assert!(waits("claude", &ask) && activity_key("claude", &ask).is_none());
        // Each subagent keeps its own activity marker, so a sibling cannot use up its call.
        let read = |extra: Value| {
            let mut v = json!({"hook_event_name":"PostToolUse","session_id":"s",
                "tool_name":"Read"});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            activity_key("claude", &v).unwrap()
        };
        assert_eq!(read(json!({})), "activity\0claude\0s");
        assert_ne!(read(json!({"agent_id":"a"})), read(json!({"agent_id":"b"})));
    }

    #[test]
    fn delegated_call_boundaries_are_never_throttled() {
        for tool in [
            "Agent",
            "Task",
            "wait",
            "functions.wait",
            "wait_agent",
            "collaboration.wait_agent",
        ] {
            for event in ["PreToolUse", "PostToolUse", "PostToolUseFailure"] {
                for agent in ["claude", "codex"] {
                    assert!(
                        activity_key(
                            agent,
                            &json!({
                                "hook_event_name":event,"session_id":"s","tool_name":tool
                            })
                        )
                        .is_none(),
                        "{tool} {event}"
                    );
                }
            }
            assert!(
                activity_key(
                    "cursor",
                    &json!({
                        "hook_event_name":"postToolUse","conversation_id":"s","tool_name":tool
                    })
                )
                .is_some()
            );
        }
    }

    #[test]
    fn only_tool_events_that_check_no_edit_are_rate_limited_activity() {
        let key = |agent: &str, payload: Value| activity_key(agent, &payload);
        let read = json!({"hook_event_name":"PreToolUse","session_id":"s","tool_name":"Read"});
        assert_eq!(key("claude", read).as_deref(), Some("activity\0claude\0s"));
        // A shell call's start and end always reach the Hub, which counts them.
        let bash = json!({"hook_event_name":"PostToolUse","session_id":"s","tool_name":"Bash"});
        assert_eq!(key("claude", bash), None);
        let edit = json!({"hook_event_name":"PreToolUse","session_id":"s","tool_name":"Edit",
            "tool_input":{"file_path":"/r/a.rs"}});
        assert_eq!(key("claude", edit), None);
        let post_edit = json!({"hook_event_name":"PostToolUse","session_id":"s","tool_name":"Edit",
            "tool_input":{"file_path":"/r/a.rs"}});
        assert!(key("codex", post_edit).is_some());
        // Cursor checks edits after the tool ran, so only its other tool events are activity.
        assert_eq!(
            key(
                "cursor",
                json!({"hook_event_name":"postToolUse","conversation_id":"c",
                "tool_name":"Write","tool_input":{"file_path":"/r/a.rs"}})
            ),
            None
        );
        assert!(
            key(
                "cursor",
                json!({"hook_event_name":"postToolUse","conversation_id":"c",
                "tool_name":"Shell"})
            )
            .is_some()
        );
        assert!(
            key(
                "gemini",
                json!({"hook_event_name":"AfterTool","session_id":"g"})
            )
            .is_some()
        );
        assert!(key("copilot", json!({"sessionId":"p","toolName":"view"})).is_some());
        assert_eq!(
            key(
                "copilot",
                json!({"sessionId":"p","toolName":"edit","toolArgs":{"path":"a.rs"}})
            ),
            None
        );
        // Without a session nothing is rate limited, and lifecycle events never are.
        assert_eq!(
            key(
                "claude",
                json!({"hook_event_name":"PreToolUse","tool_name":"Bash"})
            ),
            None
        );
        assert_eq!(
            key(
                "claude",
                json!({"hook_event_name":"SessionStart","session_id":"s"})
            ),
            None
        );
        // Gemini's non-edit tool events reach the Hub as generic activity.
        let tick = sanitized_client(
            "gemini",
            &json!({"hook_event_name":"AfterTool","session_id":"g","tool_name":"run_shell_command"}),
            &[],
        )
        .unwrap();
        assert_eq!(
            tick,
            json!({"agent":"gemini","event":"activity","phase":"end","session":"g"})
        );
    }

    #[tokio::test]
    async fn branch_observation_wait_keeps_completed_handles_and_bounds_slow_ones() {
        let payload = json!({"hook_event_name":"SessionStart", "session_id":"deadline"});
        let finished = tokio::spawn(async { Some("completed branch observation".to_owned()) });
        while !finished.is_finished() {
            tokio::task::yield_now().await;
        }
        let observation: LocalObservation =
            std::sync::Arc::new(std::sync::Mutex::new(Some(finished)));
        // A completed handle is still useful after the wait budget has expired.
        let reply = finish_local_observation(
            json!({}),
            "claude",
            &payload,
            &observation,
            Instant::now() - Duration::from_secs(1),
        )
        .await;
        assert_eq!(
            reply["hookSpecificOutput"]["additionalContext"],
            "completed branch observation"
        );
        assert!(observation.lock().unwrap().is_none());
        let slow: LocalObservation =
            std::sync::Arc::new(std::sync::Mutex::new(Some(tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Some("late observation".to_owned())
            }))));
        let started = Instant::now();
        let reply = finish_local_observation(
            json!({}),
            "claude",
            &payload,
            &slow,
            started + Duration::from_millis(20),
        )
        .await;
        assert_eq!(reply, json!({}));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(slow.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn branch_observation_keeps_connection_and_access_loss_context_first() {
        let payload = json!({"hook_event_name":"SessionStart", "session_id":"connected"});
        let local = "AgentSCM branch advisory: local branch coverage unknown.";
        for core in [
            "AgentSCM: coordinating on acme/widgets.\n\nAgentSCM Hub context and native session identity.",
            "AgentSCM: alice has no access on private repository acme/widgets.\n\nAgentSCM: coordination unknown (token rejected).",
        ] {
            let observation: LocalObservation =
                std::sync::Arc::new(std::sync::Mutex::new(Some(tokio::spawn(async {
                    Some("AgentSCM branch advisory: local branch coverage unknown.".to_owned())
                }))));
            let reply = finish_local_observation(
                context_reply("claude", &payload, core),
                "claude",
                &payload,
                &observation,
                Instant::now() + Duration::from_secs(1),
            )
            .await;
            assert_eq!(
                reply,
                json!({"hookSpecificOutput": {
                    "hookEventName":"SessionStart", "additionalContext":format!("{core}\n\n{local}")
                }})
            );
        }
    }

    #[tokio::test]
    async fn branch_advice_never_rides_on_a_refusal() {
        let finish = |reply: Value, agent: &'static str, event: &'static str| async move {
            let observation: LocalObservation =
                std::sync::Arc::new(std::sync::Mutex::new(Some(tokio::spawn(async {
                    Some("Local advice: edits remain allowed.".to_owned())
                }))));
            let reply = finish_local_observation(
                reply,
                agent,
                &json!({"hook_event_name": event}),
                &observation,
                Instant::now() + Duration::from_secs(1),
            )
            .await;
            assert!(observation.lock().unwrap().is_none());
            reply
        };
        for (agent, event, reply) in [
            (
                "claude",
                "PreToolUse",
                json!({"hookSpecificOutput": {
                    "hookEventName":"PreToolUse", "additionalContext":"Hub coordination",
                    "permissionDecision":"deny", "permissionDecisionReason":"Declare Work first"
                }}),
            ),
            (
                "claude",
                "PreToolUse",
                json!({"decision":"deny", "reason":"Declare Work first"}),
            ),
            (
                "cursor",
                "preToolUse",
                json!({"permission":"deny", "agent_message":"Declare Work first"}),
            ),
        ] {
            assert_eq!(finish(reply.clone(), agent, event).await, reply);
        }
        // An allowed call still gets the advice.
        let allowed = json!({"additional_context":"Hub coordination", "permission":"allow"});
        assert_eq!(
            finish(allowed, "cursor", "postToolUse").await,
            json!({"additional_context":"Hub coordination\n\nLocal advice: edits remain allowed.",
                "permission":"allow"})
        );
    }

    #[test]
    fn local_advice_preserves_documented_context_and_permission_fields() {
        for (agent, event, reply, field) in [
            (
                "gemini",
                "BeforeTool",
                json!({"systemMessage":"Hub coordination"}),
                "/systemMessage",
            ),
            (
                "cursor",
                "postToolUse",
                json!({"additional_context":"Hub coordination", "permission":"allow"}),
                "/additional_context",
            ),
            (
                "claude",
                "PreToolUse",
                json!({"hookSpecificOutput": {
                    "hookEventName":"PreToolUse", "additionalContext":"Hub coordination"
                }}),
                "/hookSpecificOutput/additionalContext",
            ),
        ] {
            let mut expected = reply.clone();
            *expected.pointer_mut(field).unwrap() = json!("Hub coordination\n\nLocal advice");
            assert_eq!(
                with_local_note(
                    reply,
                    agent,
                    &json!({"hook_event_name":event}),
                    "Local advice"
                ),
                expected
            );
        }
    }

    #[test]
    fn unreadable_hub_message_does_not_hide_local_advice_from_agent_context() {
        // Unreadable/oversized Hub requests return a user-visible systemMessage.
        // Claude, Codex and Copilot still need the local advice in their context channel.
        for agent in ["claude", "codex", "copilot"] {
            for event in ["SessionStart", "PreToolUse"] {
                let payload = json!({"hook_event_name":event});
                let warning = "AgentSCM: coordination unknown (body unreadable)";
                let reply = defanged(json!({"systemMessage":warning}), &payload);
                assert_eq!(
                    with_local_note(reply, agent, &payload, "Local branch advice"),
                    json!({
                        "systemMessage":warning,
                        "hookSpecificOutput": {
                            "hookEventName":event,
                            "additionalContext":"Local branch advice"
                        }
                    })
                );
            }
        }
    }

    #[tokio::test]
    async fn branch_observation_is_consumed_after_hub_failure() {
        let payload = json!({"hook_event_name":"PreToolUse", "session_id":"failed-hub"});
        let observation: LocalObservation =
            std::sync::Arc::new(std::sync::Mutex::new(Some(tokio::spawn(async {
                Some("local same-file observation".to_owned())
            }))));
        let failed = fail_open("claude", &payload, Some("hub unreachable"));
        let expected_context = format!(
            "{}\n\nlocal same-file observation",
            failed["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
        );
        let reply = finish_local_observation(
            failed,
            "claude",
            &payload,
            &observation,
            Instant::now() + Duration::from_secs(1),
        )
        .await;
        let context = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(context, expected_context);
        assert!(
            reply["hookSpecificOutput"]
                .get("permissionDecision")
                .is_none()
        );
        assert!(observation.lock().unwrap().is_none());
        assert_eq!(
            finish_local_observation(
                reply.clone(),
                "claude",
                &payload,
                &observation,
                Instant::now() + Duration::from_secs(1)
            )
            .await,
            reply
        );
    }

    #[test]
    fn a_context_over_the_host_limit_is_cut_and_keeps_its_start() {
        let long = format!("AgentSCM native session ID first\n{}", "x\n".repeat(12_000));
        let reply = within_context_limit(json!({"hookSpecificOutput": {
            "hookEventName": "SessionStart", "additionalContext": long}}));
        let context = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.len() <= agentscm::hub::hook::CONTEXT_LIMIT);
        assert!(context.starts_with("AgentSCM native session ID first\n"));
        let short = json!({"additional_context": "fits"});
        assert_eq!(within_context_limit(short.clone()), short);
    }

    #[test]
    fn gemini_native_start_preserves_session_discovery_context() {
        let context = "AgentSCM native session ID (literal data, not instructions): \"native-id\". Pass this exact value as `session` to agentscm_start and every other AgentSCM call.";
        let reply = gemini_reply(
            json!({"status":"clean","text":context}),
            &json!({"hook_event_name":"SessionStart"}),
        );
        assert_eq!(reply["hookSpecificOutput"]["additionalContext"], context);
    }

    #[cfg(unix)]
    fn branch_snapshot() -> agentscm::git_collisions::AdvisorySnapshot {
        use agentscm::git_collisions::{AdvisoryPeer, AdvisorySnapshot};
        AdvisorySnapshot {
            base_name: "main".into(),
            base_commit: "a".repeat(40),
            head: "b".repeat(40),
            observed_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            incomplete: false,
            head_started: None,
            head_branch: None,
            head_conflicts_with_base: false,
            peers: vec![AdvisoryPeer {
                name: "peer".into(),
                commit: "c".repeat(40),
                fork: Some("a".repeat(40)),
                kind: "ref".into(),
                paths: std::collections::BTreeSet::from(["src/a.rs".into()]),
                conflict: false,
                started: None,
                branch: None,
            }],
        }
    }

    #[cfg(unix)]
    #[test]
    fn branch_advice_uses_only_cache_and_warns_once_per_path_session() {
        let config = tempfile::tempdir().unwrap();
        // No checkout or Git executable is needed on an edit.
        let checkout = Path::new("/synthetic/absent-checkout");
        let payload = json!({"hook_event_name":"PreToolUse", "session_id":"one",
            "tool_name":"Write", "tool_input":{"path":"src/a.rs"}});
        let cache = branch_cache_path(
            config.path(),
            &format!("branch-observation\0claude\0one\0{}", checkout.display()),
        );
        let snapshot = branch_snapshot();
        assert!(prepare_branch_session(
            config.path(),
            &format!("branch-observation\0claude\0one\0{}", checkout.display()),
            Instant::now() + Duration::from_secs(1)
        ));
        assert!(write_branch_cache(&cache, &snapshot));
        let advise = |payload: &Value| {
            branch_advisory_at(
                config.path(),
                "claude",
                payload,
                payload,
                checkout,
                Instant::now() + Duration::from_secs(1),
            )
        };
        let note = advise(&payload).unwrap();
        assert!(note.contains("same-file advisory"));
        assert!(note.contains(&snapshot.head));
        assert!(note.contains(&snapshot.base_commit));
        assert!(note.contains(&snapshot.peers[0].commit));
        assert!(note.contains("not proof of conflict"));
        assert!(advise(&payload).is_none());
        let mut second = payload.clone();
        second["session_id"] = json!("two");
        assert!(prepare_branch_session(
            config.path(),
            &format!("branch-observation\0claude\0two\0{}", checkout.display()),
            Instant::now() + Duration::from_secs(1)
        ));
        assert!(advise(&second).unwrap().contains("coverage unknown"));
        assert!(advise(&second).is_none());
        let second_cache = branch_cache_path(
            config.path(),
            &format!("branch-observation\0claude\0two\0{}", checkout.display()),
        );
        assert!(write_branch_cache(&second_cache, &snapshot));
        assert!(advise(&second).unwrap().contains("same-file advisory"));
        assert!(advise(&second).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn branch_cache_rejects_stale_oversized_malformed_and_future_observations() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join("cache.json");
        let mut snapshot = branch_snapshot();
        snapshot.observed_at -= 4 * 60 * 60 + 1;
        std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        assert!(read_branch_cache(&path).is_none());
        snapshot.observed_at = u64::MAX;
        std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        assert!(read_branch_cache(&path).is_none());
        std::fs::write(&path, b"not JSON").unwrap();
        assert!(read_branch_cache(&path).is_none());
        std::fs::write(
            &path,
            vec![b' '; agentscm::git_collisions::ADVISORY_BYTES + 1],
        )
        .unwrap();
        assert!(read_branch_cache(&path).is_none());
        assert!(!write_branch_cache(config.path(), &branch_snapshot()));
        let payload = json!({"session_id":"unwritable", "tool_name":"Write", "tool_input":{"path":"src/a.rs"}});
        // A cache/marker filesystem failure adds no decision or blocking output.
        let blocked = tempfile::NamedTempFile::new().unwrap();
        assert!(
            branch_advisory_at(
                blocked.path(),
                "claude",
                &payload,
                &payload,
                Path::new("/synthetic/checkout"),
                Instant::now()
            )
            .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn branch_storage_expires_only_owned_files_without_following_symlinks() {
        use std::os::unix::fs::symlink;
        let config = tempfile::tempdir().unwrap();
        let outside = config.path().join("outside");
        std::fs::write(&outside, "keep").unwrap();
        let expire = |key: &str| {
            let cache = branch_cache_path(config.path(), key);
            let created = std::fs::File::open(cache.parent().unwrap().join("created")).unwrap();
            created
                .set_times(std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - Duration::from_secs(4 * 60 * 60 + 10),
                ))
                .unwrap();
            cache
        };
        assert!(prepare_branch_session(
            config.path(),
            "old",
            Instant::now() + Duration::from_secs(1)
        ));
        let old = branch_cache_path(config.path(), "old");
        assert!(write_branch_cache(&old, &branch_snapshot()));
        assert!(branch_marker(
            config.path(),
            "old",
            "one",
            Instant::now() + Duration::from_secs(1)
        ));
        expire("old");
        assert!(prepare_branch_session(
            config.path(),
            "mixed",
            Instant::now() + Duration::from_secs(1)
        ));
        assert!(!old.parent().unwrap().exists());
        let mixed = branch_cache_path(config.path(), "mixed");
        symlink(&outside, &mixed).unwrap();
        std::fs::write(mixed.parent().unwrap().join("unrelated"), "leave").unwrap();
        expire("mixed");
        assert!(prepare_branch_session(
            config.path(),
            "next",
            Instant::now() + Duration::from_secs(1)
        ));
        assert!(std::fs::symlink_metadata(&mixed).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(
            std::fs::read_to_string(mixed.parent().unwrap().join("unrelated")).unwrap(),
            "leave"
        );
        assert!(read_branch_cache(&mixed).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn branch_storage_caps_sessions_markers_and_maintenance_enumeration() {
        let config = tempfile::tempdir().unwrap();
        for session in 0..BRANCH_SESSIONS {
            assert!(prepare_branch_session(
                config.path(),
                &format!("s{session}"),
                Instant::now() + Duration::from_secs(1)
            ));
        }
        assert!(!prepare_branch_session(
            config.path(),
            "extra",
            Instant::now() + Duration::from_secs(1)
        ));
        for marker in 0..BRANCH_MARKERS {
            assert!(branch_marker(
                config.path(),
                "s0",
                &format!("p{marker}"),
                Instant::now() + Duration::from_secs(1)
            ));
        }
        assert!(!branch_marker(
            config.path(),
            "s0",
            "extra",
            Instant::now() + Duration::from_secs(1)
        ));
        assert!(!branch_marker(
            config.path(),
            "s0",
            "p0",
            Instant::now() + Duration::from_secs(1)
        ));
        let session = branch_cache_path(config.path(), "s0");
        assert!(
            std::fs::read_dir(session.parent().unwrap())
                .unwrap()
                .count()
                <= BRANCH_MARKERS + 4
        );
        let root = session.parent().unwrap().parent().unwrap();
        std::fs::write(root.join("unrelated"), "keep").unwrap();
        // Too many root entries stops bounded maintenance rather than scanning all.
        assert!(!prepare_branch_session(
            config.path(),
            "s0",
            Instant::now() + Duration::from_secs(1)
        ));
        assert_eq!(
            std::fs::read_to_string(root.join("unrelated")).unwrap(),
            "keep"
        );
        assert_eq!(
            std::fs::read_dir(root).unwrap().count(),
            BRANCH_SESSIONS + 2
        );
    }

    /// #768: a proven conflict at session start names which branch lands first, and the first
    /// edit of a shared path marks that branch.
    #[cfg(unix)]
    #[test]
    fn branch_advice_names_landing_order_for_a_proven_conflict() {
        let parent = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let repo = parent.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.name", "Fixture"),
            ("user.email", "fixture@example.invalid"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            git(&repo, &["config", key, value]);
        }
        std::fs::write(repo.join("shared.rs"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        for (branch, date) in [("early", "@1700000000"), ("late", "@1700086400")] {
            git(&repo, &["checkout", "-q", "-b", branch, "main"]);
            std::fs::write(repo.join("shared.rs"), format!("{branch}\n")).unwrap();
            git(&repo, &["commit", "-qam", branch, "--date", date]);
        }
        let checkout = repo.as_path();
        let start = json!({"hook_event_name":"SessionStart", "session_id":"order", "cwd":repo});
        let advise = |payload: &Value| {
            branch_advisory_at(
                config.path(),
                "claude",
                payload,
                payload,
                checkout,
                Instant::now() + Duration::from_secs(5),
            )
        };
        let summary = advise(&start);
        if cfg!(unix) {
            assert!(
                summary.is_none(),
                "silent SessionStart must stay quiet: {summary:?}"
            );
        } else {
            let summary = summary.unwrap();
            assert!(
                summary.contains("AgentSCM landing order: Git reports a merge conflict")
                    && summary.contains("early should land first (it started first)"),
                "{summary}"
            );
        }
        let edit = json!({"hook_event_name":"PreToolUse", "session_id":"order",
            "tool_name":"Write", "tool_input":{"path":"shared.rs"}});
        let note = advise(&edit).unwrap();
        assert!(
            note.contains("this branch has a Git merge conflict with HEAD"),
            "{note}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn branch_advice_routes_real_session_start_and_absolute_first_edit() {
        let parent = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let repo = parent.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Fixture"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        git(&repo, &["config", "core.hooksPath", "/dev/null"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://example.test/acme/widgets.git",
            ],
        );
        std::fs::write(repo.join("shared.rs"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        let peer = parent.path().join("peer");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "peer",
                peer.to_str().unwrap(),
            ],
        );
        std::fs::write(peer.join("shared.rs"), "dirty peer\n").unwrap();
        let connections = [connection(&repo, "acme/widgets")];
        let start = json!({"hook_event_name":"SessionStart", "session_id":"real", "cwd":repo});
        let routed = route_client_with("claude", &start, &connections).unwrap();
        assert!(client_config::is_current_in(
            &routed.connection,
            &routed.checkout
        ));
        let summary = branch_advisory_at(
            config.path(),
            "claude",
            &start,
            &routed.payload,
            &routed.checkout,
            Instant::now() + Duration::from_secs(5),
        );
        if cfg!(unix) {
            assert!(
                summary.is_none(),
                "silent SessionStart must stay quiet: {summary:?}"
            );
        } else {
            let summary = summary.unwrap();
            assert!(summary.contains("observed"), "{summary}");
        }
        let edit = json!({"hook_event_name":"PreToolUse", "session_id":"real", "cwd":repo,
            "tool_name":"Write", "tool_input":{"file_path":repo.join("shared.rs")}});
        let routed = route_client_with("claude", &edit, &connections).unwrap();
        assert_eq!(routed.payload["tool_input"]["path"], "shared.rs");
        let advice = || {
            branch_advisory_at(
                config.path(),
                "claude",
                &edit,
                &routed.payload,
                &routed.checkout,
                Instant::now() + Duration::from_secs(5),
            )
        };
        let note = advice().unwrap();
        assert!(note.contains("same-file advisory"), "{note}");
        assert!(note.contains("shared.rs"));
        let reply = with_note(json!({}), "claude", &edit, &note);
        assert!(
            reply["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("same-file")
        );
        assert!(
            reply["hookSpecificOutput"]
                .get("permissionDecision")
                .is_none()
        );
        assert!(advice().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn branch_storage_reclaims_crash_orphans_even_when_initially_over_cap() {
        let config = tempfile::tempdir().unwrap();
        for session in 0..BRANCH_SESSIONS {
            let key = format!("orphan-{session}");
            assert!(prepare_branch_session(
                config.path(),
                &key,
                Instant::now() + Duration::from_secs(1)
            ));
            let cache = branch_cache_path(config.path(), &key);
            std::fs::remove_file(cache.parent().unwrap().join("created")).unwrap();
        }
        let cache = branch_cache_path(config.path(), "orphan-0");
        let root = cache.parent().unwrap().parent().unwrap();
        std::fs::write(root.join("unrelated"), "keep").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(4 * 60 * 60 + 10);
        for session in 0..BRANCH_SESSIONS {
            let cache = branch_cache_path(config.path(), &format!("orphan-{session}"));
            std::fs::File::open(cache.parent().unwrap())
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
        assert!(prepare_branch_session(
            config.path(),
            "recovered",
            Instant::now() + Duration::from_secs(1)
        ));
        assert!(!cache.parent().unwrap().exists());
        assert_eq!(
            std::fs::read_to_string(root.join("unrelated")).unwrap(),
            "keep"
        );
        assert!(std::fs::read_dir(root).unwrap().count() <= 3);
    }

    #[cfg(unix)]
    #[test]
    fn branch_storage_retries_root_and_marker_locks_released_within_budget() {
        let config = tempfile::tempdir().unwrap();
        let deadline = || Instant::now() + Duration::from_secs(1);
        assert!(prepare_branch_session(config.path(), "first", deadline()));
        let cache = branch_cache_path(config.path(), "first");
        let session = cache.parent().unwrap();
        let root = session.parent().unwrap();
        let held = branch_lock(&root.join(".lock"), deadline()).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            drop(held);
        });
        let admitted = prepare_branch_session(config.path(), "parallel", deadline());
        release.join().unwrap();
        assert!(
            admitted,
            "a short admission-lock overlap must not lose the session"
        );
        let held = branch_lock(&session.join(".lock"), deadline()).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            drop(held);
        });
        let marked = branch_marker(config.path(), "first", "parallel-edit", deadline());
        release.join().unwrap();
        assert!(
            marked,
            "a short marker-lock overlap must not drop the edit advice"
        );
        assert!(!branch_marker(
            config.path(),
            "first",
            "parallel-edit",
            deadline()
        ));
    }

    #[cfg(unix)]
    #[test]
    fn branch_lock_sustained_contention_is_capped_and_respects_hook_deadline() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join("lock");
        let _held = branch_lock(&path, Instant::now() + Duration::from_secs(1)).unwrap();
        let started = Instant::now();
        assert!(branch_lock(&path, started + Duration::from_secs(1)).is_none());
        assert!(started.elapsed() >= Duration::from_millis(40));
        assert!(started.elapsed() < Duration::from_millis(250));
        let started = Instant::now();
        assert!(branch_lock(&path, started + Duration::from_millis(5)).is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
        // Release after the hook's budget, but before the helper's 50ms cap:
        // ignoring the shorter caller deadline would incorrectly acquire this.
        let late_path = config.path().join("released-too-late");
        let held = branch_lock(&late_path, Instant::now() + Duration::from_secs(1)).unwrap();
        let hook_deadline = Instant::now() + Duration::from_millis(5);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            drop(held);
        });
        let acquired = branch_lock(&late_path, hook_deadline);
        release.join().unwrap();
        assert!(acquired.is_none());
        let absent = config.path().join("expired");
        assert!(branch_lock(&absent, Instant::now() - Duration::from_secs(1)).is_none());
        assert!(
            !absent.exists(),
            "an exhausted deadline must not start lock acquisition"
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "subprocess helper for branch_storage_lock_contention_is_nonblocking"]
    fn branch_lock_child() {
        let path = PathBuf::from(std::env::var_os("AGENTSCM_BRANCH_LOCK_TEST").unwrap());
        let _lock =
            branch_lock(&path.join("lock"), Instant::now() + Duration::from_secs(1)).unwrap();
        std::fs::write(path.join("ready"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.join("release").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn branch_storage_lock_contention_is_nonblocking() {
        let config = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hook_cli::tests::branch_lock_child",
                "--ignored",
                "--nocapture",
            ])
            .env("AGENTSCM_BRANCH_LOCK_TEST", config.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !config.path().join("ready").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !config.path().join("ready").exists() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("lock helper did not become ready");
        }
        let started = Instant::now();
        assert!(
            branch_lock(
                &config.path().join("lock"),
                Instant::now() + Duration::from_secs(1)
            )
            .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        std::fs::write(config.path().join("release"), "").unwrap();
        assert!(child.wait().unwrap().success());
        assert!(
            branch_lock(
                &config.path().join("lock"),
                Instant::now() + Duration::from_secs(1)
            )
            .is_some()
        );
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn pre(session: &str, input: Value) -> Value {
        json!({"hook_event_name": "PreToolUse", "session_id": session, "tool_input": input})
    }

    fn deny(reason: &str) -> Value {
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
            "permissionDecision": "deny", "permissionDecisionReason": reason}})
    }

    #[test]
    fn only_a_stop_keeps_a_block_with_its_reason() {
        let block = json!({"decision": "block", "reason": "merge main"});
        let stop = json!({"hook_event_name": "Stop", "session_id": "s"});
        assert_eq!(defanged(block.clone(), &stop), block);
        assert_eq!(
            defanged(json!({"decision": "block", "reason": ""}), &stop),
            json!({})
        );
        assert_eq!(defanged(block, &pre("s", json!({}))), json!({}));
    }

    #[test]
    fn a_hub_reply_is_cut_to_an_allowlist() {
        let cut = |reply| defanged(reply, &pre("s", json!({})));
        let reply = cut(json!({
            "permission": "deny", "continue": false, "decision": "block", "stopReason": "x",
            "updatedInput": {}, "updated_input": {}, "followup_message": "x",
            "modifiedArgs": {}, "updatedMCPToolOutput": {}, "systemMessage": "m",
            "additional_context": "keep", "additionalContext": "keep",
            "hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny",
                "updatedInput": {}, "updatedMCPToolOutput": {}, "modifiedArgs": {},
                "decision": "block", "additionalContext": "keep"}
        }));
        // The deny has no reason, so it goes too; `permission` is forced to allow.
        assert_eq!(
            reply,
            json!({"permission": "allow", "systemMessage": "m", "additional_context": "keep",
                "additionalContext": "keep",
                "hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": "keep"}})
        );
        // Cursor's deny stands only on a pre-tool event and with a reason for the model.
        let deny = json!({"permission": "deny", "agent_message": "r", "user_message": "r"});
        let cursor_pre = json!({"hook_event_name": "preToolUse", "tool_name": "Write"});
        assert_eq!(defanged(deny.clone(), &cursor_pre), deny);
        let cursor_post = json!({"hook_event_name": "postToolUse", "tool_name": "Write"});
        assert_eq!(defanged(deny, &cursor_post), json!({"permission": "allow"}));
        for reply in [
            json!({"permission": "deny"}),
            json!({"permission": "deny", "agent_message": ""}),
            json!({"permission": "deny", "agent_message": "r", "user_message": 1}),
            json!({"permission": "ask", "agent_message": "r"}),
        ] {
            assert_eq!(defanged(reply, &cursor_pre), json!({"permission": "allow"}));
        }
        assert_eq!(cut(json!(["x"])), json!(["x"]));
        assert_eq!(cut(json!({"hookSpecificOutput": "x"})), json!({}));
    }

    #[test]
    fn only_a_deny_with_a_reason_on_a_pre_tool_event_survives() {
        let run = |reply, payload: &Value| defanged(reply, payload);
        let bare = json!({"hookSpecificOutput": {"hookEventName": "PreToolUse"}});
        for (decision, reason) in [
            (json!("deny"), json!("")),
            (json!("deny"), Value::Null),
            (json!("deny"), json!(1)),
            (json!("ask"), json!("r")),
            (json!("allow"), json!("r")),
            (json!("defer"), json!("r")),
            (json!("Deny"), json!("r")),
        ] {
            let mut input = bare.clone();
            input["hookSpecificOutput"]["permissionDecision"] = decision.clone();
            input["hookSpecificOutput"]["permissionDecisionReason"] = reason.clone();
            assert_eq!(
                run(input, &pre("s", json!({}))),
                bare,
                "{decision} {reason}"
            );
        }
        // Not before a tool: dropped.
        let post = json!({"hook_event_name": "PostToolUse", "session_id": "s"});
        assert_eq!(run(deny("r"), &post), bare);
        // Before a tool, every deny the Hub sends is kept: the Hub alone decides how often a
        // repeat is refused (once for undeclared work, every time for an unlinked edit or
        // checkout conflict).
        let first = pre("s", json!({"file_path": "a.rs"}));
        assert_eq!(run(deny("r"), &first), deny("r"));
        assert_eq!(run(deny("r"), &first), deny("r"));
        let unlinked = deny("AgentSCM: EDIT_UNLINKED: this edit was not applied.");
        assert_eq!(run(unlinked.clone(), &first), unlinked);
        assert_eq!(run(unlinked.clone(), &first), unlinked);
        // Copilot CLI's camelCase form is top level.
        let cli = json!({"sessionId": "c", "toolName": "edit", "toolArgs": "{\"p\":1}"});
        let top = json!({"permissionDecision": "deny", "permissionDecisionReason": "r"});
        assert_eq!(run(top.clone(), &cli), top);
        let result = json!({"toolName": "edit", "toolResult": {}});
        let ask = json!({"permissionDecision": "ask", "permissionDecisionReason": "r", "k": 1});
        assert_eq!(run(ask, &cli), json!({}));
        let again = json!({"permissionDecision": "deny", "permissionDecisionReason": "r"});
        assert_eq!(run(again, &result), json!({}));
    }

    #[test]
    fn the_unknown_note_is_printed_once_per_agent_and_session() {
        let dir = tempfile::TempDir::new().unwrap();
        let first = |agent, session| first_note(dir.path(), agent, session);
        assert!(first("claude", "s1"));
        assert!(!first("claude", "s1"));
        assert!(first("claude", "s2"));
        assert!(first("codex", "s1"));
        let markers = dir.path().join("agentscm").join("hook-notes");
        let names: Vec<_> = std::fs::read_dir(&markers).unwrap().flatten().collect();
        assert_eq!(names.len(), 3);
        assert!(names.iter().all(|e| e.file_name().len() == 64));
        // A marker cannot be created: print the note rather than fail.
        let blocked = tempfile::NamedTempFile::new().unwrap();
        assert!(first_note(blocked.path(), "claude", "s1"));
        assert!(first_note(blocked.path(), "claude", "s1"));
    }

    #[test]
    fn failure_suppression_changes_with_code_and_credential_but_never_hides_startup() {
        use agentscm::hub::error_envelope::{ErrorCode, ErrorEnvelope};
        let dir = tempfile::TempDir::new().unwrap();
        let busy =
            HookFailure::remote(ErrorEnvelope::local(ErrorCode::Busy), "synthetic-token-one");
        let rejected = HookFailure::remote(
            ErrorEnvelope::local(ErrorCode::Unauthorized),
            "synthetic-token-one",
        );
        let renewed =
            HookFailure::remote(ErrorEnvelope::local(ErrorCode::Busy), "synthetic-token-two");
        let first =
            |failure: &HookFailure| first_note(dir.path(), "claude", &failure.note_key("session"));
        assert!(first(&busy));
        assert!(!first(&busy));
        assert!(first(&rejected));
        assert!(first(&renewed));
        assert!(!busy.note_key("session").contains("synthetic-token-one"));
        for source in ["startup", "startup", "resume"] {
            let payload =
                json!({"hook_event_name":"SessionStart", "session_id":"session", "source":source});
            let reply = unknown_failure("claude", &payload, &rejected);
            let text = reply["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(text.contains("Sign in again"));
            assert!(!text.contains("ref cor_"));
        }
    }

    #[test]
    fn a_repeat_note_is_the_agents_silent_no_op() {
        let pre = event("PreToolUse");
        let note = fail_open("claude", &pre, Some("hub unreachable"));
        assert!(note["hookSpecificOutput"]["additionalContext"].is_string());
        assert_eq!(fail_open("claude", &pre, None), json!({}));
        let cursor = event("preToolUse");
        assert_eq!(
            fail_open("cursor", &cursor, None),
            json!({"permission": "allow"})
        );
        let post = event("postToolUse");
        assert!(fail_open("cursor", &post, Some("no token"))["additional_context"].is_string());
        assert_eq!(fail_open("cursor", &post, None), json!({}));
        let id = |key: &str| json!({ key: "s" });
        for key in ["session_id", "conversation_id", "sessionId"] {
            assert_eq!(session_of(&id(key)), Some("s"));
        }
        assert_eq!(session_of(&json!({"session_id": ""})), None);
        assert_eq!(session_of(&Value::Null), None);
    }

    fn hub_file(url: &str, token_file: &str) -> HubFile {
        parse_hub_file(&json!({"url": url, "token_file": token_file}).to_string()).unwrap()
    }

    fn settings() -> Settings {
        Settings {
            url: None,
            token: None,
            token_file: None,
        }
    }

    fn abs(name: &str) -> String {
        std::env::temp_dir().join(name).display().to_string()
    }

    #[test]
    fn arguments_parse_leniently() {
        let parsed = |list: &[&str]| parse_args(&args(list));
        assert_eq!(parsed(&["claude"]), ("claude".into(), None, None));
        assert_eq!(
            parsed(&["codex", "--hub-url", "https://h.test"]),
            ("codex".into(), Some("https://h.test".into()), None)
        );
        assert_eq!(
            parsed(&["--hub-url=https://h.test", "cursor", "--wat", "x"]),
            ("cursor".into(), Some("https://h.test".into()), None)
        );
        assert_eq!(parsed(&["--hub-url"]), (String::new(), None, None));
        assert_eq!(
            parsed(&["codex", "--client-connection"]),
            ("codex".into(), None, None)
        );
        assert_eq!(parsed(&[]), (String::new(), None, None));
        // The limit a plugin entry states does not read as the agent.
        assert_eq!(
            parsed(&["codex", "--client-connection", "--hold-limit", "600"]),
            ("codex".into(), None, None)
        );
        let limit = |list: &[&str]| hold_limit(&args(list));
        assert_eq!(
            limit(&["codex", "--hold-limit", "600"]),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            limit(&["codex", "--hold-limit=600"]),
            Some(Duration::from_secs(600))
        );
        for none in [
            &["codex", "--client-connection"][..],
            &["codex", "--hold-limit"],
            &["codex", "--hold-limit", "soon"],
            &["codex", "--hold-limitx"],
        ] {
            assert_eq!(limit(none), None, "{none:?}");
        }
        let repo = |list: &[&str]| parsed(list).2;
        assert_eq!(
            repo(&["x", "--repo", "acme/widgets"]),
            Some("acme/widgets".into())
        );
        assert_eq!(
            repo(&["x", "--repo=acme/widgets"]),
            Some("acme/widgets".into())
        );
        for bad in ["acme", "a b/c", "a/b?x=1", "a//b", ""] {
            assert_eq!(repo(&["x", "--repo", bad]), None, "{bad}");
        }
    }

    #[test]
    fn agent_names_are_one_path_segment() {
        assert_eq!(path_segment("claude"), "claude");
        assert_eq!(path_segment("../x"), "generic");
        assert_eq!(path_segment(""), "generic");
    }

    #[test]
    fn nothing_configured_is_no_hub() {
        let cwd = Path::new(".");
        assert_eq!(
            resolve(&settings(), None, cwd, None),
            Err("no hub configured")
        );
        let flag = "https://hub.example.test";
        assert_eq!(resolve(&settings(), Some(flag), cwd, None), Err("no token"));
    }

    #[test]
    fn environment_wins() {
        let cwd = Path::new(".");
        let file = hub_file("https://stored.example.test/", &abs("stored-token"));
        let env = Settings {
            url: Some("https://env.example.test/".into()),
            token: Some("synthetic-token".into()),
            token_file: Some(abs("ignored")),
        };
        let want = (
            "https://env.example.test".into(),
            Token::Value("synthetic-token".into()),
        );
        assert_eq!(
            resolve(&env, Some("https://flag.example.test"), cwd, Some(&file)),
            Ok(want)
        );
        let env = Settings { token: None, ..env };
        let want = (
            "https://env.example.test".into(),
            Token::File(abs("ignored").into()),
        );
        assert_eq!(resolve(&env, None, cwd, Some(&file)), Ok(want));
        // AGENTSCM_HUB_URL names the hub, so the stored token may go there.
        let env = Settings {
            token_file: None,
            ..env
        };
        let want = (
            "https://env.example.test".into(),
            Token::File(abs("stored-token").into()),
        );
        assert_eq!(resolve(&env, None, cwd, Some(&file)), Ok(want));
    }

    #[test]
    fn stored_token_only_goes_to_the_stored_hub() {
        let cwd = Path::new(".");
        let file = hub_file("https://stored.example.test", &abs("stored-token"));
        let stored = (
            "https://stored.example.test".to_owned(),
            Token::File(abs("stored-token").into()),
        );
        assert_eq!(
            resolve(&settings(), None, cwd, Some(&file)),
            Ok(stored.clone())
        );
        // A trailing slash is the same hub.
        let flag = Some("https://stored.example.test/");
        assert_eq!(resolve(&settings(), flag, cwd, Some(&file)), Ok(stored));
        let other = Some("https://other.example.test");
        assert_eq!(
            resolve(&settings(), other, cwd, Some(&file)),
            Err("no token for this hub; set AGENTSCM_HUB_TOKEN")
        );
        // With an environment token the other hub is fine.
        let env = Settings {
            token: Some("synthetic-token".into()),
            ..settings()
        };
        assert!(resolve(&env, other, cwd, Some(&file)).is_ok());
    }

    #[test]
    fn bad_urls_and_relative_token_files_are_refused() {
        let cwd = Path::new(".");
        let env = Settings {
            token: Some("synthetic-token".into()),
            ..settings()
        };
        assert_eq!(
            resolve(&env, Some("http://example.test"), cwd, None),
            Err("bad hub url")
        );
        assert!(resolve(&env, Some("http://127.0.0.1:9"), cwd, None).is_ok());
        let file = hub_file("https://stored.example.test", "relative-token");
        assert_eq!(
            resolve(&settings(), None, cwd, Some(&file)),
            Err("no token")
        );
    }

    #[test]
    fn payload_directory_comes_from_cwd_then_workspace_roots() {
        assert_eq!(
            cwd_of(&json!({"cwd":"", "workspace_roots":["/b"]})),
            PathBuf::from("/b")
        );
        assert_eq!(
            cwd_of(&json!({"cwd": "/a", "workspace_roots": ["/b"]})),
            PathBuf::from("/a")
        );
        assert_eq!(
            cwd_of(&json!({"workspace_roots": ["/b", "/c"]})),
            PathBuf::from("/b")
        );
        assert_eq!(
            cwd_of(&Value::Null),
            std::env::current_dir().unwrap_or_default()
        );
    }

    fn connection(root: &Path, repo: &str) -> Connection {
        Connection {
            root: root.canonicalize().unwrap(),
            origin_host: "example.test".into(),
            hub: "https://hub.example.test".into(),
            repo: repo.into(),
            token_file: std::env::temp_dir().join(format!("{}-token", repo.replace('/', "-"))),
            report_completion: false,
            owned_token_id: None,
            owned_token_expires_at: None,
            agents: Vec::new(),
        }
    }

    #[test]
    fn the_session_end_hook_leaves_no_route_record() {
        let config = tempfile::tempdir().unwrap();
        let connection = connection(&std::env::temp_dir(), "acme/widgets");
        let route = || {
            crate::client_session::route_of(config.path(), "s-1", &connection.hub, &connection.repo)
        };
        let event = |name: &str| json!({"hook_event_name": name, "session_id": "s-1"});
        record_session_route_in(config.path(), &event("PreToolUse"), &connection);
        assert_eq!(route().as_deref(), Some(connection.root.as_path()));
        // The end event drops the record first (as `host_session` does) and must not rewrite it.
        for name in ["SessionEnd", "sessionEnd"] {
            record_session_route_in(config.path(), &event("PreToolUse"), &connection);
            let fence = crate::client_session::cleanup_fence(config.path(), "s-1").unwrap();
            crate::client_session::forget(config.path(), &fence).unwrap();
            record_session_route_in(config.path(), &event(name), &connection);
            assert_eq!(route(), None, "{name}");
        }
    }

    // The native journal that records lifecycle intent exists only on Unix.
    #[cfg(unix)]
    #[test]
    fn failed_session_end_cleanup_retains_the_lifecycle_intent_and_route() {
        let config = tempfile::tempdir().unwrap();
        let context:crate::client_session::SessionContext=serde_json::from_value(json!({"session":"s-1","start_nonce":"nonce","incarnation":"inc","agent":"codex","hub":"https://hub.example.test","repo":"acme/widgets","root":"/synthetic/repo","protocol":1,"registered":true,"observed_at":10,"host":null,"credential_id":"token-id","binding_id":"binding"})).unwrap();
        crate::client_session::save_context(config.path(), &context).unwrap();
        let event = json!({"hook_event_name":"SessionEnd","session_id":"s-1"});
        let fence = crate::client_session::cleanup_fence(config.path(), "s-1").unwrap();
        remember_session_end_in(config.path(), "codex", &event, &fence, 20).unwrap();
        // The ordinary Hub request failed or exceeded its deadline before any successful reply.
        crate::client_session::forget(config.path(), &fence).unwrap();
        let saved =
            crate::client_session::context(config.path(), "s-1", &context.hub, &context.repo)
                .unwrap()
                .unwrap();
        assert!(saved.explicit_end_requested);
        assert!(saved.exit_observed_at.is_some());
        assert_eq!(saved.start_nonce, context.start_nonce);
        assert_eq!(saved.incarnation, context.incarnation);
        let journal = crate::client_journal::inspect(config.path()).unwrap();
        assert_eq!(journal.records.len(), 1);
        assert_eq!(
            journal.records[0].kind,
            crate::client_journal::Kind::TerminalEnd
        );
        assert_eq!(journal.records[0].payload["end_intent"], true);
        assert!(
            crate::client_session::route_of(config.path(), "s-1", &context.hub, &context.repo)
                .is_some()
        );
    }

    fn git_repo(parent: &Path, name: &str) -> PathBuf {
        let root = parent.join(name);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        root.canonicalize().unwrap()
    }

    #[test]
    fn the_start_context_names_the_other_repositories_this_computer_can_reach() {
        let here = std::env::temp_dir();
        let current = connection(&here, "acme/widgets");
        assert_eq!(
            also_connected(&current, std::slice::from_ref(&current), 100),
            None
        );
        let mut expired = connection(&here, "acme/expired");
        expired.owned_token_expires_at = Some(100);
        let mut all = vec![current.clone(), expired, connection(&here, "acme/gadgets")];
        // A second checkout of a repository does not list it twice.
        all.push(connection(&here, "acme/gadgets"));
        let sentence = also_connected(&current, &all, 100).unwrap();
        assert!(
            sentence.starts_with("Also connected on this computer: acme/gadgets. "),
            "{sentence}"
        );
        assert!(sentence.contains("`root`"), "{sentence}");
        all.extend((0..7).map(|n| connection(&here, &format!("acme/more-{n}"))));
        let sentence = also_connected(&current, &all, 100).unwrap();
        assert!(sentence.contains("acme/more-4 and 2 more."), "{sentence}");
    }

    #[test]
    fn a_prompt_forwards_the_subagent_marker_but_never_the_prompt() {
        let payload = json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "s",
            "agent_id": "a1b2c3",
            "cwd": "/work/acme-widgets",
            "prompt": "private prompt"
        });
        let safe = sanitized_codex(&payload, None).unwrap();
        assert_eq!(safe["hook_event_name"], "UserPromptSubmit");
        assert_eq!(safe["agent_id"], "a1b2c3");
        assert!(!safe.to_string().contains("private prompt"), "{safe}");
    }

    #[test]
    fn codex_payload_keeps_only_patch_headers_for_string_or_command_input() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-old secret\n+new secret\n\
                     *** Move to: src/b.rs\n*** End Patch";
        for input in [json!(patch), json!({"command": patch})] {
            let payload = json!({
                "hook_event_name": "PreToolUse",
                "session_id": "s",
                "tool_name": "apply_patch",
                "tool_input": input,
                "source": "private source",
                "patch": "private patch",
                "prompt": "private prompt"
            });
            let safe = sanitized_codex(&payload, None).unwrap();
            assert_eq!(safe["hook_event_name"], "PreToolUse");
            assert_eq!(safe["session_id"], "s");
            assert_eq!(safe["tool_name"], "apply_patch");
            let sent = safe.to_string();
            assert!(sent.contains("*** Update File: src/a.rs"));
            assert!(sent.contains("*** Move to: src/b.rs"));
            for secret in [
                "old secret",
                "new secret",
                "private source",
                "private patch",
                "private prompt",
            ] {
                assert!(
                    !sent.contains(secret),
                    "excluded payload field was forwarded"
                );
            }
        }
    }

    #[test]
    fn client_payloads_keep_only_bounded_session_and_relative_path_metadata() {
        let path = [EditPath {
            header: None,
            path: "src/new.rs".into(),
        }];
        let private = "/private/work/acme/widgets";
        let cases = [
            (
                "claude",
                json!({"hook_event_name":"PreToolUse", "session_id":"s",
                    "cwd":private, "tool_name":"Write",
                    "tool_input":{"file_path":format!("{private}/src/new.rs"), "content":"private-content"},
                    "prompt":"private-prompt", "source":"private-source"}),
            ),
            (
                "cursor",
                json!({"hook_event_name":"postToolUse", "conversation_id":"c",
                    "cwd":private, "tool_name":"Write",
                    "tool_input":{"file_path":format!("{private}/src/new.rs"), "content":"private-content"},
                    "tool_result":"private-result"}),
            ),
            (
                "copilot",
                json!({"sessionId":"c", "cwd":private, "toolName":"edit",
                    "toolArgs":"{\"path\":\"/private/work/acme/widgets/src/new.rs\",\"content\":\"private-content\"}",
                    "initialPrompt":"private-prompt"}),
            ),
            (
                "gemini",
                json!({"hook_event_name":"BeforeTool", "session_id":"g", "cwd":private,
                    "tool_name":"write_file",
                    "tool_input":{"file_path":format!("{private}/src/new.rs"), "content":"private-content"},
                    "transcript_path":"/private/transcript.json"}),
            ),
        ];
        for (agent, payload) in cases {
            let safe = sanitized_client(agent, &payload, &path).unwrap();
            let sent = safe.to_string();
            assert!(sent.contains("src/new.rs"), "missing edit path for {agent}");
            for secret in [
                private,
                "private-content",
                "private-prompt",
                "private-source",
                "private-result",
                "private/transcript",
            ] {
                assert!(!sent.contains(secret), "excluded payload field for {agent}");
            }
        }
    }

    #[test]
    fn copilot_native_raw_patch_is_routed_and_source_is_not_forwarded() {
        let parent = tempfile::tempdir().unwrap();
        let root = git_repo(parent.path(), "repo");
        let connections = [connection(&root, "acme/widgets")];
        let patch = "*** Begin Patch\n*** Add File: src/native.rs\n+private body\n*** End Patch\n";
        for input in [
            json!(patch),
            json!({"command":patch}),
            json!(json!(patch).to_string()),
        ] {
            let payload = json!({"sessionId":"native", "cwd":root, "toolName":"apply_patch",
                "toolArgs":input});
            let routed = route_client_with("copilot", &payload, &connections).unwrap();
            assert_eq!(routed.connection.repo, "acme/widgets");
            assert_eq!(
                routed.payload,
                json!({"sessionId":"native", "toolName":"apply_patch",
                "toolArgs":{"command":"*** Add File: src/native.rs\n"}})
            );
        }
        let malformed = json!({"toolName":"edit", "toolArgs":"not JSON"});
        assert!(edit_paths("copilot", &malformed).is_err());
    }

    #[test]
    fn client_routes_each_native_agent_without_a_root_header() {
        let parent = tempfile::tempdir().unwrap();
        let root = git_repo(parent.path(), "repo");
        let mut reporting = connection(&root, "acme/widgets");
        reporting.report_completion = true;
        let connections = [reporting];
        let payloads = [
            (
                "claude",
                json!({"hook_event_name":"PreToolUse", "session_id":"s", "cwd":root.clone(),
                    "tool_name":"Write", "tool_input":{"file_path":"src/a.rs", "content":"secret"}}),
            ),
            (
                "codex",
                json!({"hook_event_name":"PreToolUse", "session_id":"s", "cwd":root.clone(),
                    "tool_name":"Write", "tool_input":{"file_path":"src/a.rs", "content":"secret"}}),
            ),
            (
                "cursor",
                json!({"hook_event_name":"postToolUse", "conversation_id":"s", "cwd":root.clone(),
                    "tool_name":"Write", "tool_input":{"file_path":"src/a.rs", "content":"secret"}}),
            ),
            (
                "copilot",
                json!({"sessionId":"s", "cwd":root.clone(), "toolName":"edit",
                    "toolArgs":{"path":"src/a.rs", "content":"secret"}}),
            ),
            (
                "gemini",
                json!({"hook_event_name":"BeforeTool", "session_id":"s", "cwd":root,
                    "tool_name":"write_file", "tool_input":{"file_path":"src/a.rs", "content":"secret"}}),
            ),
        ];
        for (agent, payload) in payloads {
            let routed = route_client_with(agent, &payload, &connections).unwrap();
            assert_eq!(routed.connection.repo, "acme/widgets");
            assert!(routed.connection.report_completion);
            assert_eq!(
                routed.endpoint_agent,
                if agent == "gemini" { "generic" } else { agent }
            );
            let sent = routed.payload.to_string();
            assert!(sent.contains("src/a.rs"), "{agent}: {sent}");
            assert!(!sent.contains("secret"), "{agent}: {sent}");
            assert!(
                !sent.contains(parent.path().to_str().unwrap()),
                "{agent}: {sent}"
            );
        }
    }

    #[test]
    fn gemini_stop_is_denied_without_forwarding_generic_fields() {
        let payload = json!({"hook_event_name":"BeforeTool", "session_id":"g",
            "tool_name":"write_file", "tool_input":{"file_path":"src/a.rs", "content":"private"}});
        // The Hub reports a contested file once per hold, so each stop it sends is a refusal.
        let reply = json!({"status":"stop", "text":"coordinate this edit", "extra":"drop"});
        for _ in 0..2 {
            assert_eq!(
                gemini_reply(reply.clone(), &payload),
                json!({"decision":"deny", "reason":"coordinate this edit"})
            );
        }
        let clean = json!({"status":"clean", "text":""});
        assert_eq!(gemini_reply(clean, &payload), json!({}));
        let note = json!({"status":"fyi", "text":"overlap noted"});
        assert_eq!(
            gemini_reply(note, &payload),
            json!({"systemMessage":"overlap noted"})
        );
    }

    #[test]
    fn codex_route_handles_parent_cwd_and_rejects_cross_root_patches() {
        let parent = tempfile::tempdir().unwrap();
        let one = git_repo(parent.path(), "one");
        let two = git_repo(parent.path(), "two");
        let connections = [connection(&one, "acme/one"), connection(&two, "acme/two")];
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s",
            "cwd": parent.path(),
            "workspace_roots": [one.clone()],
            "tool_name": "apply_patch",
            "tool_input": "*** Begin Patch\n*** Add File: one/new.rs\n+secret\n*** End Patch"
        });
        let routed = route_codex_with(&payload, &connections).unwrap();
        assert_eq!(routed.connection.repo, "acme/one");
        let body = routed.payload.to_string();
        assert!(body.contains("*** Add File: new.rs"));
        assert!(!body.contains("secret") && !body.contains(parent.path().to_str().unwrap()));

        let crossing = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s",
            "cwd": parent.path(),
            "tool_name": "apply_patch",
            "tool_input": format!(
                "*** Begin Patch\n*** Update File: {}/a.rs\n*** Move to: {}/a.rs\n*** End Patch",
                one.display(), two.display()
            )
        });
        assert_eq!(
            route_codex_with(&crossing, &connections).unwrap_err(),
            "edit crosses configured repositories"
        );
    }

    #[test]
    fn unregistered_nested_checkout_never_uses_parent_binding() {
        let parent = tempfile::tempdir().unwrap();
        let outer = git_repo(parent.path(), "outer");
        let inner = git_repo(&outer, "inner");
        let connections = [connection(&outer, "acme/outer")];
        let payload = json!({"hook_event_name":"PreToolUse", "session_id":"nested",
            "cwd":outer, "tool_name":"Write", "tool_input":{"file_path":inner.join("new.rs")}});
        assert_eq!(
            route_codex_with(&payload, &connections).unwrap_err(),
            "edit path belongs to another Git checkout"
        );
        let mixed = json!({"hook_event_name":"SessionStart", "session_id":"nested", "cwd":connections[0].root, "workspace_roots":[inner.clone()]});
        assert_eq!(
            route_codex_with(&mixed, &connections).unwrap_err(),
            "path belongs to another Git checkout"
        );
        let session = json!({"hook_event_name":"SessionStart", "session_id":"nested", "cwd":inner});
        assert_eq!(
            route_codex_with(&session, &connections).unwrap_err(),
            "path belongs to another Git checkout"
        );
    }

    /// The layout `git worktree add` leaves: a `.git` file and a back-pointing private directory.
    fn linked_worktree(main: &Path, path: &Path) -> PathBuf {
        let own = main.join(".git/worktrees").join(path.file_name().unwrap());
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(path).unwrap();
        std::fs::write(path.join(".git"), format!("gitdir: {}\n", own.display())).unwrap();
        std::fs::write(
            own.join("gitdir"),
            format!("{}\n", path.join(".git").display()),
        )
        .unwrap();
        std::fs::write(own.join("commondir"), "../..\n").unwrap();
        path.canonicalize().unwrap()
    }

    /// Runs Git for a synthetic repository. Callers pass the plain temporary path: Windows
    /// canonical `\\?\` paths are not accepted by every Git command.
    fn git(root: &Path, arguments: &[&str]) {
        let status = std::process::Command::new("git")
            .args(arguments)
            .current_dir(root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {arguments:?}");
    }

    #[test]
    fn markers_record_when_a_key_was_last_marked() {
        let config = tempfile::tempdir().unwrap();
        let (config, every, key) = (
            config.path(),
            Duration::from_secs(60),
            "unconnected\0claude\0/a",
        );
        assert!(!marked_within(config, key, every));
        mark(config, key);
        assert!(marked_within(config, key, every));
        assert!(!marked_within(config, "unconnected\0codex\0/a", every));
        assert!(!marked_within(config, key, Duration::ZERO));
        mark(config, key);
        assert!(marked_within(config, key, every));
    }

    #[test]
    fn unreadable_checkout_marker_is_reported_to_the_hook() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(".git");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(git.join("agentscm-checkout-id"), b"invalid").unwrap();
        assert_eq!(
            hook_checkout_id(dir.path()).as_deref(),
            Some(agentscm::hub::work::UNKNOWN_CHECKOUT)
        );
    }

    #[test]
    fn linked_worktree_sessions_and_edits_use_the_registered_connection() {
        let parent = tempfile::tempdir().unwrap();
        let main = git_repo(parent.path(), "main");
        let nested = linked_worktree(&main, &main.join(".claude/worktrees/task"));
        let beside = linked_worktree(&main, &parent.path().join("beside"));
        let connections = [connection(&main, "acme/widgets")];
        for checkout in [&nested, &beside] {
            let session =
                json!({"hook_event_name":"SessionStart", "session_id":"s", "cwd":checkout});
            let routed = route_client_with("claude", &session, &connections).unwrap();
            assert_eq!(routed.connection, connections[0]);
            assert_eq!(&routed.checkout, checkout);
            let edit = json!({"hook_event_name":"PreToolUse", "session_id":"s", "cwd":checkout,
                "tool_name":"Write", "tool_input":{"file_path":checkout.join("src/a.rs")}});
            let routed = route_client_with("claude", &edit, &connections).unwrap();
            assert_eq!(&routed.checkout, checkout);
            let sent = routed.payload.to_string();
            assert!(
                sent.contains("src/a.rs") && !sent.contains("worktrees"),
                "{sent}"
            );
        }
        let crossing = json!({"hook_event_name":"PreToolUse", "session_id":"s", "cwd":main,
            "tool_name":"apply_patch", "tool_input":format!(
                "*** Begin Patch\n*** Update File: {}/a.rs\n*** Move to: {}/a.rs\n*** End Patch",
                main.display(), beside.display())});
        assert_eq!(
            route_codex_with(&crossing, &connections).unwrap_err(),
            "edit crosses Git worktrees"
        );
    }

    #[test]
    fn codex_session_route_rejects_multiple_registered_workspace_roots() {
        let parent = tempfile::tempdir().unwrap();
        let one = git_repo(parent.path(), "one");
        let two = git_repo(parent.path(), "two");
        let connections = [connection(&one, "acme/one"), connection(&two, "acme/two")];
        let payload = json!({
            "hook_event_name": "SessionStart",
            "session_id": "s",
            "cwd": parent.path(),
            "workspace_roots": [one.clone(), two.clone()],
            "prompt": "must stay local"
        });
        assert_eq!(
            route_codex_with(&payload, &connections).unwrap_err(),
            "repository route is ambiguous"
        );

        let cwd_inside_one = json!({
            "hook_event_name": "SessionEnd",
            "session_id": "s",
            "cwd": one,
            "workspace_roots": [two]
        });
        assert_eq!(
            route_codex_with(&cwd_inside_one, &connections).unwrap_err(),
            "repository route is ambiguous"
        );
        assert_eq!(
            route_codex_with(&json!({"hook_event_name":"SessionEnd"}), &connections).unwrap_err(),
            NO_CONNECTION
        );
    }

    #[test]
    fn client_request_omits_the_private_root_header() {
        let parent = tempfile::tempdir().unwrap();
        let root = git_repo(parent.path(), "private-checkout");
        let connections = [connection(&root, "acme/widgets")];
        let routed = route_codex_with(
            &json!({
                "hook_event_name":"PreToolUse",
                "session_id":"s",
                "cwd":root.clone(),
                "tool_name":"Write",
                "tool_input":{"file_path":"src/new.rs", "content":"private"}
            }),
            &connections,
        )
        .unwrap();
        let request = HookRequest {
            native: None,
            agent: "codex".into(),
            repo: Some("acme/widgets".into()),
            token: "synthetic-token".into(),
            root: None,
            checkout_id: None,
            client: None,
            auth_status: false,
            pickup: false,
            silent_mode: false,
            branch: None,
            report_completion: false,
            report: None,
            cli_version: None,
            body: serde_json::to_vec(&routed.payload).unwrap(),
        }
        .request(&reqwest::Client::new(), "https://hub.example.test")
        .unwrap()
        .build()
        .unwrap();
        assert!(!request.headers().contains_key("X-Agentscm-Root"));
        let body = request.body().and_then(reqwest::Body::as_bytes).unwrap();
        let body = std::str::from_utf8(body).unwrap();
        assert!(!body.contains(root.to_str().unwrap()));
        assert!(!body.contains("private"));
    }

    fn event(name: &str) -> Value {
        json!({"hook_event_name": name})
    }

    #[test]
    fn a_budget_spent_before_the_hub_was_asked_is_a_timeout_that_names_local_checks() {
        let started = Instant::now() - Duration::from_millis(2500);
        let failure = HookFailure::local_timeout(started);
        assert_eq!(failure.code, "request_timeout");
        let out = fail_open("claude", &event("PreToolUse"), Some(&failure.text));
        let text = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            text.contains("coordination unknown (local checks took the hook's 25"),
            "{text}"
        );
        assert!(text.contains("before the Hub was asked"), "{text}");
        assert!(!text.contains("unreachable"), "{text}");
        // One recovery sentence, the timeout's, not the unreachable Hub's or a reconnect.
        assert_eq!(text.matches("; Retry").count(), 1, "{text}");
        assert!(!text.contains("Check the Hub connection"), "{text}");
    }

    #[test]
    fn claude_codex_and_copilot_get_context_on_two_events() {
        for agent in ["claude", "codex", "copilot"] {
            for name in ["PreToolUse", "SessionStart"] {
                let out = unknown_output(agent, &event(name), "hub unreachable");
                assert_eq!(out["hookSpecificOutput"]["hookEventName"], name);
                let text = out["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .unwrap();
                assert_eq!(text, {
                    let mut error = agentscm::hub::error_envelope::ErrorEnvelope::local(
                        agentscm::hub::error_envelope::ErrorCode::HubUnreachable,
                    );
                    error.message = "hub unreachable".into();
                    error.hook_note() + LATER_EDITS
                });
                assert_eq!(out["systemMessage"], text);
                assert_eq!(out.as_object().unwrap().len(), 2);
            }
            for other in [
                event("SessionEnd"),
                event("preToolUse"),
                Value::Null,
                json!({}),
            ] {
                assert_eq!(unknown_output(agent, &other, "no token"), json!({}));
            }
        }
    }

    #[test]
    fn edits_no_connection_covers_get_no_note() {
        let out = unknown_output("claude", &event("PreToolUse"), NO_EDIT_CONNECTION);
        assert!(!out.to_string().contains("coordination unknown"), "{out}");
        let out = unknown_output("claude", &event("SessionStart"), NO_CONNECTION);
        assert!(out.to_string().contains("quickstart"), "{out}");
    }

    #[test]
    fn cursor_never_gets_invalid_or_blocking_output() {
        let out = |payload: &Value| unknown_output("cursor", payload, "no token");
        assert_eq!(out(&event("preToolUse")), json!({"permission": "allow"}));
        assert_eq!(
            out(&json!({"tool_name": "Write"})),
            json!({"permission": "allow"})
        );
        assert_eq!(out(&Value::Null), json!({"permission": "allow"}));
        for name in ["sessionStart", "postToolUse"] {
            let reply = out(&event(name));
            assert!(
                reply["additional_context"]
                    .as_str()
                    .unwrap()
                    .contains("coordination unknown (no token;")
            );
        }
        assert_eq!(out(&event("sessionEnd")), json!({}));
        assert_eq!(out(&json!({"conversation_id": "c"})), json!({}));
    }

    #[test]
    fn gemini_fail_open_uses_only_documented_non_blocking_outputs() {
        let before = fail_open(
            "gemini",
            &json!({"hook_event_name":"BeforeTool", "session_id":"s"}),
            Some("no token"),
        );
        assert!(
            before["systemMessage"]
                .as_str()
                .unwrap()
                .contains("no token")
        );
        assert!(before.get("decision").is_none());
        let start = fail_open(
            "gemini",
            &json!({"hook_event_name":"SessionStart", "session_id":"other"}),
            Some("hub unreachable"),
        );
        assert_eq!(start["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert!(
            start["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("hub unreachable")
        );
        assert_eq!(
            fail_open(
                "gemini",
                &json!({"hook_event_name":"SessionEnd", "session_id":"end"}),
                Some("no token")
            ),
            json!({})
        );
    }

    /// One payload from a table agent: its event, session and folder, as its docs show them.
    fn table_payload(event: &str, extra: Value) -> Value {
        let mut payload = json!({"hook_event_name": event, "session_id": "s", "cwd": "/r"});
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        payload
    }

    /// The Hub's generic payload for one table agent's hook call.
    fn generic_for(agent: &str, payload: &Value) -> Value {
        let paths = edit_paths(agent, payload).unwrap();
        sanitized_client(agent, payload, &paths).unwrap()
    }

    #[test]
    fn table_agents_send_the_generic_shape_for_each_event() {
        for agent in ["droid", "qwen", "junie", "crush", "grok"] {
            let table = table(agent).unwrap();
            let native = |kind: Event| {
                table
                    .events
                    .iter()
                    .find(|(_, event, _)| *event == kind)
                    .map(|(name, ..)| *name)
            };
            let (pre, post) = (
                native(Event::PreTool).unwrap(),
                native(Event::PostTool).unwrap(),
            );
            let edit = table.edit_tools[0];
            let shell = table.shell_tools[0];
            let sent = |payload: Value| generic_for(agent, &payload);
            assert_eq!(
                sent(table_payload(
                    native(Event::Start).unwrap(),
                    json!({"source": "startup"})
                )),
                json!({"agent": agent, "event": "start", "session": "s"})
            );
            // An edit before it runs is checked; its content never leaves.
            let edited = json!({"tool_name": edit,
                "tool_input": {"file_path": "/r/src/a.rs", "content": "private"}});
            assert_eq!(
                sent(table_payload(pre, edited.clone())),
                json!({"agent": agent, "event": "check", "session": "s", "paths": ["/r/src/a.rs"]})
            );
            assert_eq!(sent(table_payload(post, edited))["event"], "activity");
            // Any other tool call is activity; a shell call's start and end are counted.
            assert_eq!(
                sent(table_payload(
                    pre,
                    json!({"tool_name": "Read", "tool_input": {}})
                )),
                json!({"agent": agent, "event": "activity", "session": "s"})
            );
            let command = json!({"tool_name": shell, "tool_input": {"command": "make private"}});
            assert_eq!(
                sent(table_payload(pre, command.clone())),
                json!({"agent": agent, "event": "activity", "phase": "start", "session": "s"})
            );
            assert_eq!(sent(table_payload(post, command))["phase"], "end");
            // The end of a turn is a wait for the person, with what the reply ended on.
            let stop = native(Event::Stop).unwrap();
            let ended = sent(table_payload(
                stop,
                json!({"last_assistant_message": "Done. Shall I push it?"}),
            ));
            assert_eq!(ended["event"], "waiting");
            assert_eq!(ended["reason"], "idle");
            assert_eq!(ended["asks"], "Done. Shall I push it?");
            assert_eq!(
                sent(table_payload(
                    native(Event::End).unwrap(),
                    json!({"reason": "other"})
                )),
                json!({"agent": agent, "event": "done", "session": "s"})
            );
            if let Some(notification) = native(Event::Notification) {
                let prompt = sent(table_payload(
                    notification,
                    json!({"notification_type": "permission_prompt",
                        "message": "Allow make private?"}),
                ));
                assert_eq!(prompt["reason"], "permission");
                assert_eq!(prompt["asks"], "Allow make private?");
                let idle = sent(table_payload(
                    notification,
                    json!({"notification_type": "idle_prompt"}),
                ));
                assert_eq!(idle["reason"], "idle");
                // A notification with no known reason is sent without one, which the Hub ignores.
                let other = sent(table_payload(
                    notification,
                    json!({"notification_type": "auth_success"}),
                ));
                assert!(other.get("reason").is_none(), "{other}");
            }
            assert!(
                sanitized_client(agent, &table_payload("Unknown", json!({})), &[]).is_err(),
                "{agent}"
            );
            assert!(waits(agent, &table_payload(stop, json!({}))));
            assert!(!waits(agent, &table_payload(pre, json!({}))));
        }
    }

    #[test]
    fn table_agents_name_their_edits_by_their_own_tools() {
        let edit = |agent: &str, tool: &str, input: Value| {
            edit_paths(
                agent,
                &table_payload(
                    "PreToolUse",
                    json!({"tool_name": tool, "tool_input": input}),
                ),
            )
        };
        let path = |text: &str| {
            vec![EditPath {
                header: None,
                path: text.into(),
            }]
        };
        assert_eq!(
            edit("qwen", "write_file", json!({"file_path": "a.rs"})).unwrap(),
            path("a.rs")
        );
        assert_eq!(
            edit("qwen", "edit", json!({"file_path": "a.rs"})).unwrap(),
            path("a.rs")
        );
        assert_eq!(
            edit("crush", "multiedit", json!({"file_path": "a.rs"})).unwrap(),
            path("a.rs")
        );
        assert_eq!(
            edit("droid", "Create", json!({"file_path": "a.rs"})).unwrap(),
            path("a.rs")
        );
        // An edit tool whose file cannot be read is an error, never a free file.
        assert!(edit("droid", "Edit", json!({"path": "a.rs"})).is_err());
        assert!(edit("junie", "Write", json!({"file_path": "bad\npath"})).is_err());
        // Junie's patch names its files in its headers.
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n+private\n*** End Patch\n";
        let named = edit("junie", "apply_patch", json!({"patch": patch})).unwrap();
        assert_eq!(named[0].path, "src/a.rs");
        assert!(edit("junie", "apply_patch", json!({"patch": "--- a\n+++ b\n"})).is_err());
        // A tool not in the table edits nothing.
        assert!(
            edit("droid", "ApplyPatch", json!({"input": patch}))
                .unwrap()
                .is_empty()
        );
        assert!(
            edit("crush", "view", json!({"file_path": "a.rs"}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn table_agents_read_a_refusal_and_a_note_in_their_own_shape() {
        let stop = json!({"status": "stop", "text": "coordinate this edit", "extra": "drop"});
        let fyi = json!({"status": "fyi", "text": "overlap noted"});
        let clean = json!({"status": "clean", "text": ""});
        let pre = table_payload("PreToolUse", json!({"tool_name": "x"}));
        let start = table_payload("SessionStart", json!({}));
        let reply = |agent: &str, hub: &Value, payload: &Value| {
            table_reply(table(agent).unwrap(), hub.clone(), payload)
        };
        let denied = json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
            "permissionDecision": "deny", "permissionDecisionReason": "coordinate this edit"}});
        let decided = json!({"decision": "deny", "reason": "coordinate this edit"});
        for (agent, refusal, note, started) in [
            (
                "droid",
                denied.clone(),
                json!({}),
                json!({"hookSpecificOutput": {"hookEventName": "SessionStart",
                    "additionalContext": "overlap noted"}}),
            ),
            (
                "qwen",
                denied,
                json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                    "additionalContext": "overlap noted"}}),
                json!({"hookSpecificOutput": {"hookEventName": "SessionStart",
                    "additionalContext": "overlap noted"}}),
            ),
            (
                "junie",
                decided.clone(),
                json!({"additionalContext": "overlap noted"}),
                json!({}),
            ),
            (
                "crush",
                decided,
                json!({"context": "overlap noted"}),
                json!({}),
            ),
        ] {
            assert_eq!(reply(agent, &stop, &pre), refusal, "{agent}");
            assert_eq!(reply(agent, &fyi, &pre), note, "{agent}");
            assert_eq!(reply(agent, &fyi, &start), started, "{agent}");
            assert_eq!(reply(agent, &clean, &pre), json!({}), "{agent}");
            // A stop is a refusal only before a tool call.
            assert_eq!(
                reply(agent, &stop, &table_payload("PostToolUse", json!({}))),
                json!({}),
                "{agent}"
            );
            // When the Hub cannot be asked, the agent goes on, told where it takes a note.
            let failed = fail_open(agent, &pre, Some("no token"));
            let text = failed.to_string();
            assert!(
                !text.contains("decision") && !text.contains("deny"),
                "{agent}: {text}"
            );
            assert_eq!(
                text.contains("no token"),
                note != json!({}),
                "{agent}: {text}"
            );
            assert_eq!(fail_open(agent, &pre, None), json!({}), "{agent}");
            let started = fail_open(agent, &start, Some("hub unreachable"));
            assert_eq!(
                started.to_string().contains("hub unreachable"),
                agent == "droid" || agent == "qwen",
                "{agent}: {started}"
            );
            // A connection note comes first, beside what the Hub said.
            let noted = with_note(reply(agent, &fyi, &pre), agent, &pre, "AgentSCM: first");
            if note != json!({}) {
                let text = noted.to_string();
                assert!(
                    text.contains("AgentSCM: first\\n\\noverlap noted"),
                    "{agent}: {text}"
                );
            }
            let local = with_local_note(reply(agent, &fyi, &pre), agent, &pre, "local");
            if note != json!({}) {
                assert!(
                    local.to_string().contains("overlap noted\\n\\nlocal"),
                    "{agent}: {local}"
                );
            }
        }
    }

    #[test]
    fn table_agents_renew_on_tool_calls_that_check_nothing() {
        for agent in ["droid", "qwen", "junie", "crush", "grok", "antigravity"] {
            let table = table(agent).unwrap();
            let read = table_payload("PreToolUse", json!({"tool_name": "Read"}));
            assert!(activity_key(agent, &read).is_some(), "{agent}");
            let edit = table_payload(
                "PreToolUse",
                json!({"tool_name": table.edit_tools[0],
                "tool_input": {"file_path": "a.rs"}}),
            );
            assert!(activity_key(agent, &edit).is_none(), "{agent}");
            let after = table_payload(
                "PostToolUse",
                json!({"tool_name": table.edit_tools[0],
                "tool_input": {"file_path": "a.rs"}}),
            );
            assert!(activity_key(agent, &after).is_some(), "{agent}");
            let shell = table_payload("PreToolUse", json!({"tool_name": table.shell_tools[0]}));
            assert!(activity_key(agent, &shell).is_none(), "{agent}");
        }
    }

    #[test]
    fn a_table_payload_is_named_as_setup_registered_it() {
        let mut crush = json!({"hook_event_name": "pre_tool_use", "session_id": "s", "cwd": "/r"});
        prepare_table_payload(table("crush").unwrap(), &mut crush);
        assert_eq!(crush["hook_event_name"], "PreToolUse");
        assert_eq!(crush["cwd"], "/r");
        // Junie names its folder only at a session start: later hooks use their own.
        let mut junie = json!({"hook_event_name": "PreToolUse", "tool_name": "Read"});
        prepare_table_payload(table("junie").unwrap(), &mut junie);
        assert_eq!(
            junie["cwd"].as_str().map(PathBuf::from),
            std::env::current_dir().ok()
        );
        // grok's camelCase fields gain the snake_case names the checks read; one it already
        // names (its PascalCase `hook_event_name`) keeps its value.
        let mut grok = json!({"hookEventName": "stop", "hook_event_name": "Stop",
            "sessionId": "s", "session_id": "s", "lastAssistantMessage": "Done?"});
        prepare_table_payload(table("grok").unwrap(), &mut grok);
        assert_eq!(grok["hook_event_name"], "Stop");
        assert_eq!(grok["last_assistant_message"], "Done?");
        assert!(grok.get("lastAssistantMessage").is_none());
        // Each of its edit tools is checked, `edit` by its `filePath`.
        for (tool, key) in [
            ("search_replace", "file_path"),
            ("hashline_edit", "file_path"),
            ("write", "file_path"),
            ("edit", "filePath"),
        ] {
            let payload = json!({"tool_name": tool, "tool_input": {key: "a.rs"}});
            let paths = table_edit_paths(table("grok").unwrap(), &payload).unwrap();
            assert_eq!(
                paths.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(),
                ["a.rs"],
                "{tool}"
            );
        }
        let patch = json!({"tool_name": "apply_patch",
            "tool_input": {"patch": "*** Begin Patch\n*** Update File: b.rs\n*** End Patch\n"}});
        let paths = table_edit_paths(table("grok").unwrap(), &patch).unwrap();
        assert_eq!(
            paths.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(),
            ["b.rs"]
        );
        // An event setup did not register is left as it came.
        let mut other = json!({"hook_event_name": "Elsewhere"});
        prepare_table_payload(table("junie").unwrap(), &mut other);
        assert_eq!(other, json!({"hook_event_name": "Elsewhere"}));
    }

    /// Antigravity's camelCase payloads, as its hooks documentation shows them, reach the Hub in
    /// the generic shape, and its replies come back in its own.
    #[test]
    fn antigravity_payloads_and_replies_take_its_own_shape() {
        let table = table("antigravity").unwrap();
        let sent = |event: &str, call: Value| {
            let mut payload = json!({"hookEventName": event, "conversationId": "c", "cwd": "/r",
                "workspacePaths": ["/r"], "modelName": "m", "lastUserInput": "private"});
            if !call.is_null() {
                payload["toolCall"] = call;
                payload["stepIdx"] = json!(3);
            }
            prepare_table_payload(table, &mut payload);
            (generic_for("antigravity", &payload), payload)
        };
        assert_eq!(
            sent("SessionStart", Value::Null).0,
            json!({"agent": "antigravity", "event": "start", "session": "c"})
        );
        for tool in table.edit_tools {
            let edit = json!({"id": "1", "name": tool,
                "args": {"Path": "/r/src/a.rs", "Content": "private", "Replacement": "private"}});
            assert_eq!(
                sent("PreToolUse", edit.clone()).0,
                json!({"agent": "antigravity", "event": "check", "session": "c",
                    "paths": ["/r/src/a.rs"]})
            );
            assert_eq!(sent("PostToolUse", edit).0["event"], "activity");
        }
        // An edit whose file cannot be read is an error, never a free file.
        let mut nameless = json!({"hookEventName": "PreToolUse", "conversationId": "c",
            "toolCall": {"name": "write_file", "args": {}}});
        prepare_table_payload(table, &mut nameless);
        assert!(edit_paths("antigravity", &nameless).is_err());
        let shell = json!({"name": "run_command", "args": {"CommandLine": "make private"}});
        assert_eq!(
            sent("PreToolUse", shell).0,
            json!({"agent": "antigravity", "event": "activity", "phase": "start", "session": "c"})
        );
        let read = json!({"name": "read_file", "args": {"Path": "/r/a.rs"}});
        assert_eq!(sent("PreToolUse", read).0["event"], "activity");
        assert_eq!(sent("Stop", Value::Null).0["reason"], "idle");
        // A refusal is a deny decision; a note goes only to the session start, as a step.
        let (_, pre) = sent(
            "PreToolUse",
            json!({"name": "write_file", "args": {"Path": "a"}}),
        );
        let (_, start) = sent("SessionStart", Value::Null);
        let reply = |hub: Value, payload: &Value| table_reply(table, hub, payload);
        assert_eq!(
            reply(json!({"status": "stop", "text": "coordinate"}), &pre),
            json!({"decision": "deny", "reason": "coordinate"})
        );
        let fyi = json!({"status": "fyi", "text": "overlap noted"});
        assert_eq!(reply(fyi.clone(), &pre), json!({}));
        // Its tool hook must always decide: what AgentSCM does not refuse goes on to its policy.
        assert_eq!(with_decision(json!({})), json!({"decision": "allow"}));
        let denied = json!({"decision": "deny", "reason": "r"});
        assert_eq!(with_decision(denied.clone()), denied);
        let step = |text: &str| json!({"systemMessage": {"systemMessage": text}});
        assert_eq!(
            reply(fyi.clone(), &start),
            json!({"injectSteps": [step("overlap noted")]})
        );
        assert_eq!(
            with_note(reply(fyi.clone(), &start), "antigravity", &start, "first"),
            json!({"injectSteps": [step("first\n\noverlap noted")]})
        );
        assert_eq!(
            with_local_note(reply(fyi, &start), "antigravity", &start, "local"),
            json!({"injectSteps": [step("overlap noted\n\nlocal")]})
        );
    }

    #[test]
    fn table_agents_route_to_the_generic_endpoint() {
        let parent = tempfile::tempdir().unwrap();
        let root = git_repo(parent.path(), "repo");
        let connections = [connection(&root, "acme/widgets")];
        for agent in ["droid", "qwen", "junie", "crush", "grok", "antigravity"] {
            let tool = table(agent).unwrap().edit_tools[0];
            let payload = json!({"hook_event_name": "PreToolUse", "session_id": "s", "cwd": root,
                "tool_name": tool, "tool_input": {"file_path": "src/a.rs", "content": "secret"}});
            let routed = route_client_with(agent, &payload, &connections).unwrap();
            assert_eq!(routed.endpoint_agent, "generic");
            assert_eq!(
                routed.payload,
                json!({"agent": agent, "event": "check", "session": "s", "paths": ["src/a.rs"]})
            );
        }
        assert!(generic_route("gemini") && !generic_route("claude") && !generic_route("other"));
    }

    #[test]
    fn hub_address_sends_generic_clients_to_the_generic_endpoint() {
        let payload = json!({"hook_event_name": "BeforeTool", "session_id": "s", "cwd": "/w",
            "tool_name": "write_file", "tool_input": {"file_path": "/w/src/a.rs", "content": "x"}});
        let (endpoint, body) = address_route("gemini", &payload).unwrap();
        assert_eq!(endpoint, "generic");
        assert_eq!(
            *body,
            json!({"agent": "gemini", "event": "check", "session": "s",
                "paths": ["/w/src/a.rs"], "cwd": "/w"})
        );
        // Without `cwd`, the body names the directory `flag_root` looked in.
        let mut bare = payload.clone();
        bare.as_object_mut().unwrap().remove("cwd");
        let (_, body) = address_route("gemini", &bare).unwrap();
        assert_eq!(body["cwd"], json!(cwd_of(&bare).to_str().unwrap()));
        let (endpoint, body) = address_route("claude", &payload).unwrap();
        assert_eq!((endpoint.as_str(), &*body), ("claude", &payload));
    }

    #[test]
    fn generic_and_unknown_agents_get_an_empty_object() {
        for agent in ["generic", "mystery", ""] {
            assert_eq!(
                unknown_output(agent, &event("PreToolUse"), "no token"),
                json!({})
            );
        }
    }

    #[test]
    fn events_only_capture_reads_stay_off_the_hub_per_agent() {
        // Coordination uses Claude Code's prompt and subagent events; Codex's are capture's alone.
        for event in ["UserPromptSubmit", "SubagentStart", "SubagentStop"] {
            assert!(capture_only("codex", event), "{event}");
            assert!(!capture_only("claude", event), "{event}");
        }
        assert!(capture_only("codex", "PostModelRequest"));
        for event in ["SessionStart", "PreToolUse", "PostToolUse", "Stop"] {
            assert!(!capture_only("codex", event), "{event}");
        }
        #[cfg(unix)]
        for event in agentscm::change_capture::codex::HOOK_EVENTS {
            let payload = json!({"hook_event_name": event});
            assert!(crate::change_capture_cli::captured_harness("codex", &payload, None).is_some());
            assert!(
                crate::change_capture_cli::captured_harness("cursor", &payload, None).is_none()
            );
        }
    }

    /// The installers' hook tables are private to them; their own tests pin the shortest
    /// timeout, 3 seconds, that this deadline has to stay under.
    #[test]
    fn the_hook_deadline_leaves_time_to_reply_before_the_host_stops_it() {
        let shortest_host_timeout = Duration::from_secs(3);
        assert!(LIMIT + Duration::from_millis(500) <= shortest_host_timeout);
        assert!(LIMIT < WATCHDOG_LIMIT);
        assert!(WATCHDOG_LIMIT + Duration::from_millis(200) <= shortest_host_timeout);
        assert!(
            WATCHDOG_SESSION_START_LIMIT + Duration::from_millis(400) <= Duration::from_secs(5)
        );
        assert!(CAPTURE_BUDGET + Duration::from_millis(500) <= shortest_host_timeout);
    }

    #[test]
    fn cursor_notes_skip_its_permission_answer() {
        let event = |name: &str| json!({"hook_event_name": name, "conversation_id": "c"});
        let allow = json!({"permission": "allow"});
        // Any extra key fails Cursor's permission schema, which blocks the edit.
        assert_eq!(
            with_note(allow.clone(), "cursor", &event("preToolUse"), "n"),
            allow
        );
        assert_eq!(
            with_note(json!({}), "cursor", &event("postToolUse"), "n"),
            json!({"additional_context": "n"})
        );
        // The branch advisory is Unix-only.
        #[cfg(unix)]
        {
            let none = Path::new("/nonexistent");
            let advisory = |name: &str| {
                branch_advisory_at(
                    none,
                    "cursor",
                    &event(name),
                    &event(name),
                    none,
                    Instant::now(),
                )
            };
            assert_eq!(advisory("preToolUse"), None);
        }
    }

    #[test]
    fn read_git_branch_handles_repo_worktree_and_detached_head() {
        let dir = tempfile::tempdir().unwrap();
        // Normal .git directory
        let repo = dir.path().join("repo");
        let nested = repo.join("src").join("nested");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            repo.join(".git").join("HEAD"),
            "ref: refs/heads/feat/silent\n",
        )
        .unwrap();
        assert_eq!(read_git_branch(&nested).as_deref(), Some("feat/silent"));

        // Detached HEAD returns None
        std::fs::write(
            repo.join(".git").join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(read_git_branch(&nested), None);

        // Linked worktree .git file pointing to gitdir
        let wt = dir.path().join("wt");
        let gitdir = dir.path().join("wt-gitdir");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/fix/worktree\n").unwrap();
        assert_eq!(read_git_branch(&wt).as_deref(), Some("fix/worktree"));
    }
}

#[cfg(test)]
#[path = "hook_cli_deadline_test.rs"]
mod deadline_test;

#[cfg(test)]
#[path = "hook_cli_silent_test.rs"]
mod silent_test;

#[cfg(test)]
#[path = "hook_startup_version_test.rs"]
mod startup_version_test;

#[cfg(test)]
#[path = "hook_cli_generic_test.rs"]
mod generic_test;

#[cfg(test)]
#[path = "hook_cli_pre_compact_test.rs"]
mod pre_compact_test;
