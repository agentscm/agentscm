//! `POST /v1/hub/hook/{agent}`: the endpoint an agent's hooks call. Agent hosts get HTTP 200
//! with JSON in that agent's own output format. Edits to files held by other sessions are allowed
//! with a one-time advisory note carrying the holder's intent; holds never refuse edits. Failures
//! (bad token, wrong repository, bad or oversized body, busy store, timeout) never refuse: they
//! say that coordination is unknown, once per session.
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::to_bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{DefaultBodyLimit, Json, Path, Query, Request, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout_at};

use super::advice::{agent_name, unknown};
use super::agent_rules::NO_BYPASS;
use super::catchup::{CatchupPreview, CatchupPreviewQuery};
use super::context_source::{self as cs, Moment};
use super::coordination::CoordinationInbox;
use super::coordination::{
    CoordinationInboxQuery, CoordinationRequest, CoordinationStatus, PickupState,
    RequestedPathsHold, response_kind_name,
};
use super::device::DEVICE_AGENT_TOKEN_TTL_SECONDS;
use super::error_envelope::{self, ErrorCode, ErrorEnvelope};
use super::http::{ApiError, blocking};
use super::intent::spec_key;
use super::session::{
    SessionCall, Touched, announce_reading, check_name, count_fail_open, done_for,
    done_pausing_native, others_for, record_hook_ms,
};
use super::session_waiting::{QuestionSnapshot, WaitReason, Waiting, holder};
use super::store::{
    NewAgentToken, Principal, Store, agent_token_digest, device_digest, unix_now,
    validate_repository,
};
use super::work::{
    Briefing, CheckpointKind, WorkCheckpoint, WorkItem, WorkOverview, WorkOverviewQuery, WorkRole,
    WorkScopeCheck, WorkStart, WorkState,
};
use super::work_lifecycle::{EDIT_UNLINKED, WORK_UNDECLARED};
use super::{HubError, HubState};
use crate::team::auth::generate_secret;
use crate::third_party::{THIRD_PARTY_REPORT, THIRD_PARTY_TEXT, ThirdPartyText};

/// Write payloads carry file contents.
const HOOK_BODY_BYTES: usize = 1024 * 1024;
/// Claude Code keeps at most this many characters (UTF-16 units) of a hook's added context.
pub const CONTEXT_LIMIT: usize = 10_000;
/// The Hub's own start context stays within this, leaving room for the hook client's local note.
pub const START_CONTEXT: usize = 9_000;
const SHORTENED: &str = "\nAgentSCM: the rest of this context was cut to fit the agent's context limit; read agentscm_work_status, agentscm_work_briefing and agentscm_work_overview for it.";
/// For the whole request, body included.
const BUDGET: Duration = Duration::from_secs(5);
/// The most a prompt or check hook spends on merged-Work notices, after the person's messages.
const MERGED_NOTICE_BUDGET: Duration = Duration::from_millis(500);
const MAX_TASK_BYTES: usize = 500;
const MAX_AGENT_BYTES: usize = 32;
const ROOT_HEADER: &str = "x-agentscm-root";
const MAX_ROOT_BYTES: usize = 1024;
/// Repository (`owner/name`) supplied by zero-binary HTTP hooks using a user-scoped credential.
pub const REPO_HEADER: &str = "x-agentscm-repo";
/// Opt-in 0-turn silent hook mode (`x-agentscm-hook-mode: silent` or `?mode=silent`).
pub const HOOK_MODE_HEADER: &str = "x-agentscm-hook-mode";
/// Optional current Git branch supplied by the hook client (`x-agentscm-branch`).
pub const BRANCH_HEADER: &str = "x-agentscm-branch";
const MAX_BRANCH_BYTES: usize = 256;
const AUTO_STOP_SUMMARY: &str = "Auto-checkpoint on turn stop";
/// Sessions that were already told coordination is unknown; cleared when it grows past the bound.
static NOTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
const MAX_NOTED: usize = 10_000;
/// Coordination notes and partial releases a session was already told, as a digest; cleared when
/// it grows past the bound.
static PARTIAL_SHOWN: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
/// Advice a check before an edit computed but could not show (Cursor's allow carries no text),
/// by token and session, for the check just after the edit. The touch that produced it already
/// marked its paths added, so the later check would not find it again.
// shortcut: kept in memory, so a Hub restart between the two calls drops it; persist it if that matters.
static HELD_ADVICE: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
/// Tools that change a file; names are compared lowercase.
const EDIT_TOOLS: [&str; 8] = [
    "edit",
    "write",
    "multiedit",
    "notebookedit",
    "create",
    "str_replace_editor",
    "apply_patch",
    "delete",
];
const PATH_FIELDS: [&str; 4] = ["file_path", "notebook_path", "path", "filePath"];
/// Cursor events whose output must be a valid permission answer or the action is blocked.
const CURSOR_PERMISSION_EVENTS: [&str; 6] = [
    "preToolUse",
    "beforeShellExecution",
    "beforeMCPExecution",
    "beforeReadFile",
    "beforeTabFileRead",
    "subagentStart",
];

pub fn routes() -> Router<HubState> {
    Router::new().route(
        "/v1/hub/hook/{agent}",
        post(hook).layer(DefaultBodyLimit::disable()),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Agent {
    Claude,
    Codex,
    Cursor,
    Copilot,
    Generic,
}

impl Agent {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "cursor" => Self::Cursor,
            "copilot" => Self::Copilot,
            "generic" => Self::Generic,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Copilot => "copilot",
            Self::Generic => "generic",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ignore,
    Start,
    /// The person typed a prompt in this session: delivers pending requests, writes nothing.
    Prompt,
    Check,
    /// Any other tool call: touches the session so its liveness stays current.
    Activity,
    /// The session stopped to wait for its person, or on its own background work; its next call
    /// ends the wait. Writes nothing to the store and says nothing.
    Waiting(WaitReason),
    /// A complete, ordered snapshot of the native session's outstanding async questions.
    Questions,
    /// The native source cannot currently establish its outstanding questions.
    QuestionsUnavailable,
    /// A subagent started or stopped: only its session's roster follows it. It renews nothing
    /// and ends no wait, because a host also reports the agents it runs for itself, such as
    /// one that suggests the next prompt after a turn has ended.
    Subagent,
    Done,
    Fail(&'static str),
}

/// Claude Code's tool that puts a multiple-choice question to the person.
const ASK_USER_QUESTION: &str = "AskUserQuestion";
const MAX_ASKER_BYTES: usize = 128;

/// Where and how the agent takes context back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// `{}`: the agent has no output channel for this event.
    Silent,
    /// Cursor's `{"permission":"allow"}`, which is all a permission hook may say.
    Allow,
    /// `hookSpecificOutput.additionalContext` for the named event.
    Hook(&'static str),
    /// `{"additional_context"}` (Cursor).
    Snake,
    /// `{"additionalContext"}` (Copilot CLI).
    Camel,
    /// Copilot CLI's preToolUse: `{}`, or the camelCase refusal; it has no context field.
    Pre,
    /// A turn's end sent back with `{"decision":"block","reason"}`: the agent goes on with the
    /// text instead of stopping. Only a one-time note the agent must act on uses it.
    Stop,
    Generic,
    /// The body was not usable, so the event is not known.
    Unreadable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Call {
    agent: Agent,
    kind: Kind,
    shape: Shape,
    via: String,
    session: Option<String>,
    task: Option<String>,
    /// Repo-relative, valid, deduplicated.
    paths: Vec<String>,
    /// Runs before the edit, in an agent whose hook can refuse it.
    deny: bool,
    /// Made by a subagent (Claude Code sends `agent_id`), whose context ends when it returns.
    child: bool,
    /// That subagent's id, when it is a usable one, to tell its wait from its siblings' work.
    asker: Option<String>,
    /// What a wait asks of its person, as the hook client excerpted it. Kept only on a wait.
    asks: Option<String>,
    questions: Option<QuestionSnapshot>,
    /// This client's hook can carry added context at a prompt or checked tool call (Claude
    /// Code, Codex, Cursor, Copilot's PascalCase hooks); Copilot CLI's and generic hooks cannot.
    context_hook: bool,
    /// The host's own notice that it shows a permission prompt to a person, which confirms a
    /// request to answer that prompt from the Hub (`permission_answer`).
    prompt_shown: bool,
    /// The type of the subagent that made the call (Claude Code sends `agent_type`).
    agent_type: Option<String>,
    /// That subagent stopped.
    stopped: bool,
    /// The session ended because its person cleared it (`/clear`), so it asks them nothing more.
    cleared: bool,
    /// The subagent this call started, as the hook client reported it.
    launched: Option<Launched>,
    /// What the hook client observed a shell call do to the working tree, on the call that ends
    /// it. Never more than the client's word: another process may have changed the same files.
    observed: Option<Observed>,
    /// How an otherwise silent tool-activity call carries text (such as shell observation), where
    /// the host's event takes added context (`PreToolUse` and `PostToolUse` of the hosts that send
    /// those names).
    notice: Option<Shape>,
    /// Opt-in 0-turn silent hook mode (`x-agentscm-hook-mode: silent` or `?mode=silent`).
    silent_mode: bool,
    /// Optional local Git branch reported by the hook client (`x-agentscm-branch`).
    branch: Option<String>,
    /// True when the host is already re-running a Stop hook after a prior bounce.
    stop_hook_active: bool,
    /// Optional `<500ms` deterministic `fast-stop` check result attached to a `Stop` hook.
    fast_stop: Option<super::stop_bounce::FastStopInput>,
    /// Optional cumulative local runtime savings counts reported by the hook client.
    runtime_savings: Option<super::value_metrics::RuntimeSavingsCounts>,
}

/// At most this many paths in one observation; more set `truncated`. Defined here, not in the
/// Unix-only `git_collisions`, because the Hub compiles everywhere; the client shares it.
pub const OBSERVED_PATHS: usize = 200;
const MAX_OBSERVED_PATHS: usize = OBSERVED_PATHS;
/// How many observed paths a reply names.
const SHOWN_OBSERVED: usize = 20;
/// Why a shell call could not be observed: the reasons the hook client sends and the Hub accepts.
pub const OBSERVED_UNKNOWN: [&str; 7] = [
    "missing_snapshot",
    "pre_snapshot_failed",
    "invalid_snapshot",
    "git_failed",
    "no_tool_use_id",
    "background",
    "local_error",
];

/// The `observed` field of a shell call's end, decoded strictly.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Observed {
    /// These files changed while the call ran. They are already changed, so a check of them
    /// refuses nothing.
    Changed { paths: Vec<String>, truncated: bool },
    /// The client could not tell, or the field was malformed (`invalid`).
    Unknown(&'static str),
}

impl Observed {
    /// Anything outside the bounds and shape the client sends is `Unknown("invalid")`.
    fn decode(value: &Value) -> Self {
        let invalid = Self::Unknown("invalid");
        let Some(map) = value.as_object() else {
            return invalid;
        };
        let only = |keys: &[&str]| map.keys().all(|key| keys.contains(&key.as_str()));
        match map.get("outcome").and_then(Value::as_str) {
            Some("unknown") if only(&["outcome", "reason"]) => map
                .get("reason")
                .and_then(Value::as_str)
                .and_then(|reason| OBSERVED_UNKNOWN.iter().find(|known| **known == reason))
                .map_or(invalid, |reason| Self::Unknown(reason)),
            Some("changed") if only(&["outcome", "paths", "truncated"]) => {
                let Some(Value::Bool(truncated)) = map.get("truncated") else {
                    return invalid;
                };
                let mut truncated = *truncated;
                let Some(listed) = map.get("paths").and_then(Value::as_array) else {
                    return invalid;
                };
                if listed.is_empty() || listed.len() > MAX_OBSERVED_PATHS {
                    return invalid;
                }
                let mut paths = BTreeSet::new();
                for path in listed {
                    let Some(path) = path.as_str() else {
                        return invalid;
                    };
                    // The client accepts a few names the Hub cannot hold (`*`, a drive-like
                    // `c:x`): drop those and say the list is incomplete, rather than lose it all.
                    if relative(path, &[]).as_deref() == Some(path)
                        && !path.contains('*')
                        && spec_key(path).is_ok()
                    {
                        paths.insert(path.to_owned());
                    } else {
                        truncated = true;
                    }
                }
                if paths.is_empty() {
                    return invalid;
                }
                Self::Changed {
                    paths: paths.into_iter().collect(),
                    truncated,
                }
            }
            _ => invalid,
        }
    }
}

/// A subagent a session started, from the hook client's `subagent` object on the call that
/// started it: its id and type, a short excerpt of what it was started to do, and whether the
/// call returned while it still runs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Launched {
    id: String,
    agent_type: Option<String>,
    does: String,
    running: bool,
}

/// A subagent's id or type as a host sends it: short and on one line, or ignored.
fn subagent_name(value: Option<&str>) -> Option<String> {
    value
        .filter(|value| {
            (1..=MAX_ASKER_BYTES).contains(&value.len()) && !value.chars().any(char::is_control)
        })
        .map(str::to_owned)
}

struct Outcome {
    text: String,
    /// `clean`, `fyi`, `stop` or `unknown`, for the generic format.
    status: &'static str,
    /// Why the edit is refused.
    deny: Option<String>,
    /// Start only: owner finish lines in `text` not yet claimed. `hook` claims each one that
    /// survives rendering and drops the rest, so a cut line is offered again at a later start.
    owner_notices: Vec<super::merged_holds::MergedNotice>,
    /// Start only: promoted memory notes (`memory::render_delivered`), which `Call::render` puts
    /// after every other line, so the length cap cuts them first, and drops when the start's
    /// coordination is unknown.
    memory: Option<String>,
}

impl Outcome {
    fn clean() -> Self {
        Self {
            text: String::new(),
            status: "clean",
            deny: None,
            owner_notices: Vec::new(),
            memory: None,
        }
    }

    #[cfg(test)]
    fn unknown(reason: &str) -> Self {
        Self {
            text: unknown(reason),
            status: "unknown",
            deny: None,
            owner_notices: Vec::new(),
            memory: None,
        }
    }

    fn advice(text: String) -> Self {
        let status = if text.is_empty() { "clean" } else { "fyi" };
        Self {
            text,
            status,
            deny: None,
            owner_notices: Vec::new(),
            memory: None,
        }
    }
}

/// Current native memory effects share one short serialization point. Register is DB-only;
/// a successor's memory facts can only be installed by another guarded effect after it.
async fn native_effect<T: Send + 'static>(
    state: &HubState,
    principal: &Principal,
    native: Option<&str>,
    incarnation: Option<&str>,
    effect: impl FnOnce(&super::onboarding::Observations, &dyn Store, &Principal) -> super::Result<T>
    + Send
    + 'static,
) -> super::Result<T> {
    let store = state.store.clone();
    let observations = state.onboarding.clone();
    let principal = principal.clone();
    let native = native.map(str::to_owned);
    let incarnation = incarnation.map(str::to_owned);
    blocking(state, move || {
        observations.native_effect(
            &*store,
            &principal,
            native.as_deref(),
            incarnation.as_deref(),
            || effect(&observations, &*store, &principal),
        )
    })
    .await
}

/// Managed clients can handle authentication failure locally and still fail open to the host.
pub const AUTH_STATUS_HEADER: &str = "x-agentscm-hook-auth-status";

/// Sent by a hook client that checks a handed-off commit itself: the reply to a checked edit then
/// carries `agentscm_handoff`, which the client removes before the host sees the reply.
pub const PICKUP_HEADER: &str = "x-agentscm-hook-pickup";

async fn hook(
    State(state): State<HubState>,
    Path(name): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    request: Request,
) -> Result<Response, ApiError> {
    let onboarding_epoch = state.onboarding.epoch();
    let agent = Agent::from_name(&name).ok_or_else(ApiError::not_found)?;
    let mut query_map = query.ok().map(|Query(query)| query).unwrap_or_default();
    let query_repo = query_map.remove("repo");
    let query_mode = query_map.remove("mode");
    let (parts, body) = request.into_parts();
    let header_repo = repo_header(&parts.headers);
    let repo_conflict = query_repo
        .as_deref()
        .zip(header_repo.as_deref())
        .is_some_and(|(query_repo, header_repo)| !query_repo.eq_ignore_ascii_case(header_repo));
    let repo = query_repo.or(header_repo);
    let silent_mode = query_mode.as_deref() == Some("silent")
        || parts
            .headers
            .get(HOOK_MODE_HEADER)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("silent"));
    let branch = branch_header(&parts.headers);
    let token = super::http::bearer(&parts).ok().map(str::to_owned);
    let measured = (token.clone(), repo.clone());
    let started = Instant::now();
    let deadline = started + BUDGET;
    let mut call = if repo_conflict {
        Call::failed(agent, "repository header does not match query")
    } else {
        match timeout_at(deadline, to_bytes(body, HOOK_BODY_BYTES)).await {
            Ok(Ok(bytes)) => Call::parse(agent, &bytes, root_header(&parts.headers)),
            Ok(Err(_)) => Call::failed(agent, "hook payload too large"),
            Err(_) => Call::failed(agent, "hub timed out"),
        }
    };
    call.silent_mode = silent_mode;
    call.branch = branch;
    // Only a hash of the token is kept, to tell its sessions apart.
    let who = token.as_deref().map_or_else(
        || "anon".to_owned(),
        |token| {
            let mut hasher = DefaultHasher::new();
            token.hash(&mut hasher);
            format!("{:x}", hasher.finish())
        },
    );
    let mut delivered = None;
    let mut handoff = None;
    let version_refusal = if matches!(call.kind, Kind::Fail(_)) {
        None
    } else {
        super::onboarding::check_client_version(&state, &parts.headers).err()
    };
    let (mut outcome, mut failure) = if let Some(refusal) = version_refusal {
        match timeout_at(
            deadline,
            authenticate_with_mint(&state, token.clone(), repo.clone(), false),
        )
        .await
        {
            Ok(Ok(_principal)) => return Err(refusal),
            Ok(Err(error)) => (
                Outcome {
                    text: error.hook_note(),
                    status: "unknown",
                    deny: None,
                    owner_notices: Vec::new(),
                    memory: None,
                },
                Some(error),
            ),
            Err(_) => {
                let error = error_envelope::from_code(ErrorCode::Unavailable);
                (
                    Outcome {
                        text: error.hook_note(),
                        status: "unknown",
                        deny: None,
                        owner_notices: Vec::new(),
                        memory: None,
                    },
                    Some(error),
                )
            }
        }
    } else {
        match timeout_at(
            deadline,
            call.run(
                &state,
                token.clone(),
                repo.clone(),
                &parts.headers,
                onboarding_epoch,
                &mut delivered,
            ),
        )
        .await
        {
            Ok(Ok(outcome)) => (outcome, None),
            Ok(Err(error)) => (
                Outcome {
                    text: error.hook_note(),
                    status: "unknown",
                    deny: None,
                    owner_notices: Vec::new(),
                    memory: None,
                },
                Some(error),
            ),
            Err(_) => {
                let error = error_envelope::from_code(ErrorCode::Unavailable);
                (
                    Outcome {
                        text: error.hook_note(),
                        status: "unknown",
                        deny: None,
                        owner_notices: Vec::new(),
                        memory: None,
                    },
                    Some(error),
                )
            }
        }
    };
    // Ordinary activity authenticates only when there is a known wait. An explicit clear
    // must persist even before the first native snapshot arrives, so it always authenticates.
    if failure.is_none()
        && call.kind != Kind::Done
        && let Some((native, all)) = call.ends_wait()
        && (call.cleared || state.onboarding.waiting().has_session(native))
    {
        let end = async {
            let principal = authenticate(&state, token.clone(), repo.clone()).await?;
            let incarnation =
                super::cooperation::incarnation(&parts.headers, Some(native)).map_err(reason)?;
            let store = state.store.clone();
            let onboarding = state.onboarding.clone();
            let call = call.clone();
            let native = native.to_owned();
            blocking(&state, move || {
                onboarding.native_effect(
                    &*store,
                    &principal,
                    Some(&native),
                    incarnation.as_deref(),
                    || {
                        call.end_wait(
                            onboarding.waiting(),
                            &*store,
                            &principal,
                            &native,
                            all,
                            incarnation.as_deref(),
                        )?;
                        if all {
                            onboarding
                                .subagents()
                                .answered(&principal.token_id, &native);
                        }
                        Ok(())
                    },
                )
            })
            .await
            .map_err(reason)
        };
        match timeout_at(deadline, end).await {
            Ok(Ok(())) => {}
            failed if call.cleared => {
                let error = match failed {
                    Ok(Err(error)) => error,
                    _ => error_envelope::from_code(ErrorCode::Unavailable),
                };
                outcome.text = error.hook_note();
                outcome.status = "unknown";
                failure = Some(error);
            }
            _ => {}
        }
    }
    let quiet_note = (token.clone(), repo.clone());
    if failure.is_none()
        && matches!(call.kind, Kind::Start | Kind::Prompt | Kind::Check)
        && let Some(token) = token
    {
        let delivery = async {
            // The touch already read the inbox; only a call that did not touch reads it here.
            if let Some((principal, session, page)) = delivered {
                let incarnation =
                    super::cooperation::incarnation(&parts.headers, call.session.as_deref())
                        .map_err(reason)?;
                native_effect(
                    &state,
                    &principal,
                    call.session.as_deref(),
                    incarnation.as_deref(),
                    |_, _, _| Ok(()),
                )
                .await
                .map_err(reason)?;
                return Ok((principal, session, page.map_err(reason)?));
            }
            let principal = authenticate(&state, Some(token), repo).await?;
            let store = state.store.clone();
            let requested = call.session.clone();
            let id = principal.token_id.clone();
            let incarnation =
                super::cooperation::incarnation(&parts.headers, call.session.as_deref())
                    .map_err(reason)?;
            let observations = state.onboarding.clone();
            let scope = principal.clone();
            let (session, page) = blocking(&state, move || {
                observations.native_effect(
                    &*store,
                    &scope,
                    requested.as_deref(),
                    incarnation.as_deref(),
                    || {
                        let now = unix_now();
                        let session = store.session_name_for(&id, requested.as_deref(), now)?;
                        let page = store.coordination_inbox(
                            &id,
                            &CoordinationInboxQuery {
                                session: Some(session.clone()),
                                ..Default::default()
                            },
                            now,
                        )?;
                        Ok((session, with_holder_branches(&*store, &scope, page)))
                    },
                )
            })
            .await
            .map_err(reason)?;
            Ok::<_, ErrorEnvelope>((principal, session, page))
        };
        match timeout_at(deadline, delivery).await {
            Ok(Ok((principal, session, page))) => {
                let open = |request: &&CoordinationRequest| {
                    !matches!(
                        request.status,
                        CoordinationStatus::Resolved | CoordinationStatus::Withdrawn
                    )
                };
                // A subagent's context ends when it returns, so a request shown there is lost
                // with it: point it at its lead instead, and never hold its edits for a reply.
                let mut partial_keys = Vec::new();
                if call.kind == Kind::Check
                    && !call.child
                    && parts.headers.contains_key(PICKUP_HEADER)
                {
                    handoff = page
                        .requests
                        .iter()
                        .filter(open)
                        .filter(|request| {
                            request.requester.token == principal.token_id
                                && request.requester.session == session
                        })
                        .find_map(|request| handoff_of(request, &call.paths, &page));
                }
                if call.kind == Kind::Start && call.silent_mode {
                    // Silent SessionStart stays byte-stable; inbox requests deliver on turn-tail hooks.
                } else if call.child {
                    let waiting = page.requests.iter().filter(open).count();
                    if waiting > 0 {
                        outcome.text.push_str(&format!("\nAgentSCM: {waiting} coordination request(s) wait for your lead session. Do not answer them here; finish your task and mention them in your report."));
                        if outcome.status == "clean" {
                            outcome.status = "fyi";
                        }
                    }
                } else {
                    let mut shown = 0;
                    for request in page.requests.iter().filter(open).take(5) {
                        let reply_needed = request.targets.iter().any(|target| {
                            target.lead.token == principal.token_id
                                && target.lead.session == session
                                && !request.responses.iter().any(|reply| {
                                    reply.target_work_id == target.work_id
                                        && reply.target_generation == target.generation
                                        && reply.responder.token == principal.token_id
                                        && reply.responder.session == session
                                })
                        });
                        let own = !reply_needed
                            && request.requester.token == principal.token_id
                            && request.requester.session == session;
                        let released =
                            request.requested_paths == Some(RequestedPathsHold::Released);
                        // A prompt repeats every turn, so it carries only what this session must
                        // answer, and a requester's own request only while it has news the
                        // requester has not acknowledged.
                        // A partial release shows once per released set, so a further release shows
                        // again but an unchanged one does not repeat on every prompt. The set is
                        // marked only once the text is kept (see `partial_keys` below).
                        let partial = own
                            && call.kind == Kind::Prompt
                            && request.requested_paths == Some(RequestedPathsHold::Held)
                            && !request.released_paths.is_empty()
                            && {
                                let key = format!(
                                    "{}\0{session}\0{}\0{}",
                                    principal.token_id,
                                    request.id,
                                    request.released_paths.join("\0")
                                );
                                let key = crate::store::hex_encode(&Sha256::digest(key));
                                let new = !PARTIAL_SHOWN
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .contains(&key);
                                if new {
                                    partial_keys.push(key);
                                }
                                new
                            };
                        let unacknowledged = !request.acknowledgements.iter().any(|receipt| {
                            receipt.target_work_id.is_none()
                                && receipt.agent.token == principal.token_id
                                && receipt.agent.session == session
                                && receipt.through_seq >= request.updated_seq
                        });
                        if call.kind == Kind::Prompt
                            && !reply_needed
                            // A release need not bump the request's seq (a narrowed scope or an
                            // ended intent), so it shows whether or not the requester acked.
                            && !(own
                                && (released
                                    || partial
                                    || (unacknowledged && !request.responses.is_empty())))
                        {
                            continue;
                        }
                        // On edit checks, show each incoming coordination request once per
                        // `(request_id, updated_seq)` as a non-blocking note so a waiter's
                        // request notifies the holder without repeating on every edit.
                        if matches!(call.kind, Kind::Check) && !own {
                            let key = format!(
                                "check-req\0{}\0{session}\0{}\0{}",
                                principal.token_id, request.id, request.updated_seq
                            );
                            let key = crate::store::hex_encode(&Sha256::digest(key));
                            if PARTIAL_SHOWN
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .contains(&key)
                            {
                                continue;
                            }
                            partial_keys.push(key);
                        }
                        shown += 1;
                        if own {
                            let reply =
                                request.responses.first().map_or_else(String::new, |reply| {
                                    let note =
                                        reply.note.as_deref().map_or_else(String::new, |note| {
                                            format!(
                                                ": {} ({THIRD_PARTY_TEXT})",
                                                ThirdPartyText::new(note, 200).quoted()
                                            )
                                        });
                                    format!(" Reply {}{note}.", response_kind_name(reply.kind))
                                });
                            // What each holder changed and whether it merged, so the waiter knows
                            // what to bring in even when the holder's note does not name it.
                            let freed = if released {
                                &request.proposal.scope
                            } else {
                                &request.released_paths
                            };
                            let bring = bring_in_lines(&page, request, freed).join(" ");
                            let partial_paths = if request.requested_paths
                                == Some(RequestedPathsHold::Held)
                                && !request.released_paths.is_empty()
                            {
                                let listed = super::mcp::bounded_paths(&request.released_paths);
                                let incomplete = if request.released_paths_complete {
                                    ""
                                } else {
                                    " (more may be free)"
                                };
                                format!(
                                    " {listed} from your request are free now{incomplete}; start on them alone with agentscm_start. {bring}"
                                )
                            } else {
                                String::new()
                            };
                            let paths = if released {
                                format!(
                                    " The requested paths are released: retry agentscm_start. {bring}"
                                )
                            } else {
                                partial_paths
                            };
                            outcome.text.push_str(&format!("\nAgentSCM your coordination request {}: {} ({THIRD_PARTY_REPORT}).{reply}{paths} Read agentscm_coordination_inbox; acknowledge a reply with agentscm_coordination_ack without target_work_id, and resolve or withdraw the request once settled.", request.id, ThirdPartyText::new(&request.proposal.title, 120)));
                        } else {
                            outcome.text.push_str(&format!("\nAgentSCM coordination request {}: {} ({THIRD_PARTY_REPORT}). Inspect agentscm_coordination_inbox, acknowledge receipt, then report a split/join/handover/decline (release_paths frees finished files). {} Reading this hook does not acknowledge receipt.", request.id, ThirdPartyText::new(&request.proposal.title, 120), super::mcp::PUSH_BEFORE_FREEING));
                        }
                        if outcome.status == "clean" {
                            outcome.status = "fyi";
                        }
                    }
                    if (!page.complete || page.requests.len() > 5)
                        && (call.kind != Kind::Prompt || shown > 0)
                    {
                        outcome.text.push_str("\nCoordination inbox is partial in this hook. Page agentscm_coordination_inbox before relying on coverage.");
                    }
                }
                // What the person sent this session from the Hub page, where this reply reaches
                // the model: a prompt or a checked tool call that is not refused. The start
                // context is cut to fit, so a message there waits for the next call instead.
                let context = matches!(call.kind, Kind::Prompt | Kind::Check)
                    && matches!(call.shape, Shape::Hook(_) | Shape::Snake | Shape::Camel)
                    && outcome.deny.is_none()
                    && !call.child;
                let note = call.clone();
                let native = session.clone();
                let incarnation =
                    super::cooperation::incarnation(&parts.headers, call.session.as_deref())
                        .ok()
                        .flatten();
                if let Err(error) = native_effect(
                    &state,
                    &principal,
                    call.session.as_deref(),
                    incarnation.as_deref(),
                    move |_, _, principal| {
                        super::agent_messages::note_hook(
                            &principal.token_id,
                            &native,
                            &note.via,
                            !note.child,
                            note.context_hook,
                            unix_now(),
                        );
                        Ok(())
                    },
                )
                .await
                {
                    let error = reason(error);
                    outcome.text = error.hook_note();
                    outcome.status = "unknown";
                    failure = Some(error);
                }
                // An unknown reply loses its text after the session's first, so it takes nothing.
                // A take that finishes past the deadline is offered again later (REOFFER_SECS).
                let merged_scope = (principal.clone(), session.clone());
                if context && outcome.status != "unknown" {
                    let (store, via) = (state.store.clone(), call.via.clone());
                    let waiting = state.onboarding.clone();
                    let first_prompt = matches!(call.kind, Kind::Prompt)
                        && !principal.read_only
                        && call.session.is_some()
                        && super::agent_messages::first_settlement_prompt(
                            &principal.token_id,
                            &session,
                        );
                    let incarnation =
                        super::cooperation::incarnation(&parts.headers, call.session.as_deref())
                            .ok()
                            .flatten();
                    if first_prompt
                        && waiting
                            .waiting()
                            .finished(&principal, unix_now())
                            .is_empty()
                    {
                        let (store, owner, native) =
                            (store.clone(), principal.clone(), session.clone());
                        let settle = blocking(&state, move || {
                            let now = unix_now();
                            let domain =
                                store.session_name_for(&owner.token_id, Some(&native), now)?;
                            if let Err(error) =
                                super::merged_holds::settle_at_prompt(&*store, &owner, &domain, now)
                            {
                                crate::hub::error_envelope::log_internal(&error);
                            }
                            Ok(())
                        });
                        let _ =
                            timeout_at(deadline.min(Instant::now() + MERGED_NOTICE_BUDGET), settle)
                                .await;
                    }
                    let taken = blocking(&state, move || {
                        if let Some(incarnation) = incarnation {
                            super::cooperation::offer_on_call(
                                &*store,
                                &principal,
                                &session,
                                &incarnation,
                                unix_now(),
                            )
                            .map(|offer| offer.map(|offer| offer.text))
                        } else {
                            super::agent_messages::take(
                                &*store,
                                &principal,
                                &session,
                                &via,
                                unix_now(),
                            )
                        }
                    });
                    if let Ok(Ok(Some(text))) = timeout_at(deadline, taken).await {
                        outcome.text.push('\n');
                        outcome.text.push_str(&text);
                        if outcome.status == "clean" {
                            outcome.status = "fyi";
                        }
                    }
                }
                // The lead of Work whose merged pull request closed its issue hears it once. The
                // claim is the delivery, so it runs only where the text is kept. It runs after the
                // person's messages and under its own short bound, so it cannot starve them.
                let (scope, name) = merged_scope.clone();
                if context && outcome.status != "unknown" && !scope.read_only {
                    let sub_deadline = Instant::now() + MERGED_NOTICE_BUDGET;
                    let store = state.store.clone();
                    let found = blocking(&state, move || {
                        let mut notices =
                            super::merged_holds::lead_notices(&*store, &scope, &name, unix_now());
                        notices.extend(super::merged_holds::conflict_notices(
                            &*store, &scope, &name,
                        ));
                        Ok(notices)
                    });
                    let notices = timeout_at(deadline.min(sub_deadline), found).await;
                    let store = state.store.clone();
                    let lines = match notices {
                        Ok(Ok(notices)) if !notices.is_empty() => {
                            blocking(&state, move || {
                                Ok(super::merged_holds::claim_notices(
                                    &*store,
                                    notices,
                                    unix_now(),
                                ))
                            })
                            .await
                        }
                        _ => Ok(Vec::new()),
                    };
                    if let Ok(lines) = lines {
                        for line in lines {
                            outcome.text.push('\n');
                            outcome.text.push_str(&line);
                            if outcome.status == "clean" {
                                outcome.status = "fyi";
                            }
                        }
                    }
                }
                if call.kind == Kind::Check && call.reports() && !call.child {
                    let (s, n) = &merged_scope;
                    tool_context(&state, deadline, s, n, &mut outcome).await;
                }
                // Marked only now that the text is kept and rendered: a failed or denied delivery,
                // or a reply that carries no text (Cursor's and Copilot CLI's preToolUse), does not
                // spend the note, so the next prompt or edit shows it again.
                if outcome.status != "unknown"
                    && outcome.deny.is_none()
                    && call.reports()
                    && !partial_keys.is_empty()
                {
                    let mut shown_set =
                        PARTIAL_SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
                    if shown_set.len() > MAX_NOTED {
                        shown_set.clear();
                    }
                    shown_set.extend(partial_keys);
                }
            }
            failed if outcome.status != "unknown" => {
                let error = match failed {
                    Ok(Err(error)) => error,
                    _ => error_envelope::from_code(ErrorCode::Unavailable),
                };
                outcome.text = format!("{}\n{}", error.hook_note(), outcome.text);
                outcome.status = "unknown";
                failure = Some(error);
            }
            _ => {}
        }
    }
    let mut told_conflict = false;
    // The lead of Work whose branch a merge left conflicting also hears it on a tool call or a
    // finished turn, which otherwise say nothing. Found under a short bound; the claim is the
    // delivery, so it runs only where the text is kept.
    if failure.is_none()
        && outcome.status != "unknown"
        && outcome.deny.is_none()
        && call.notice.is_some()
        && matches!(
            call.kind,
            Kind::Activity | Kind::Waiting(WaitReason::Finished)
        )
        && !call.child
        && let (Some(token), Some(native)) = (quiet_note.0, call.session.clone())
    {
        let store = state.store.clone();
        let found = async {
            let principal = authenticate(&state, Some(token), quiet_note.1).await.ok()?;
            if principal.read_only {
                return None;
            }
            blocking(&state, move || {
                let session =
                    store.session_name_for(&principal.token_id, Some(&native), unix_now())?;
                Ok(super::merged_holds::conflict_notices(
                    &*store, &principal, &session,
                ))
            })
            .await
            .ok()
        };
        let sub_deadline = Instant::now() + MERGED_NOTICE_BUDGET;
        if let Ok(Some(notices)) = timeout_at(deadline.min(sub_deadline), found).await
            && !notices.is_empty()
        {
            let store = state.store.clone();
            let claimed = blocking(&state, move || {
                Ok(super::merged_holds::claim_notices(
                    &*store,
                    notices,
                    unix_now(),
                ))
            })
            .await;
            for line in claimed.unwrap_or_default() {
                outcome.text.push('\n');
                outcome.text.push_str(&line);
                outcome.status = "fyi";
                told_conflict = true;
            }
        }
    }
    if failure.is_none()
        && call.kind == Kind::Activity
        && (call.notice.is_some() || call.reports())
        && !call.child
        && state.context_source.is_some()
        && let (Some(tok), Some(nat)) = (measured.0.clone(), call.session.clone())
    {
        let auth = authenticate(&state, Some(tok), measured.1.clone());
        if let Ok(Ok(p)) = timeout_at(deadline, auth).await {
            let (store, id) = (state.store.clone(), p.token_id.clone());
            let f = move || store.session_name_for(&id, Some(&nat), unix_now());
            if let Ok(Ok(s)) = timeout_at(deadline, blocking(&state, f)).await {
                tool_context(&state, deadline, &p, &s, &mut outcome).await;
            }
        }
    }
    if outcome.status == "unknown" {
        count_fail_open();
        // Said once per session; later failures are silent no-ops. A reply that carries no
        // text does not spend it, so the next call that can carry it says it.
        if call.kind != Kind::Start
            && let Some(session) = &call.session
            && (!call.reports()
                || !first_note(format!(
                    "{who}\0{}\0{session}\0{}",
                    call.agent.name(),
                    failure
                        .as_ref()
                        .map_or("unavailable", |error| error.code.as_str())
                )))
        {
            outcome.text.clear();
        }
    }
    record_hook_ms(u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX));
    // Shell observation and a conflict note are the only text an otherwise silent tool-activity
    // call carries; a finished turn is sent back only for a conflict note.
    if (((call.kind == Kind::Activity
        || (call.kind == Kind::Waiting(WaitReason::Finished) && told_conflict))
        && outcome.status == "fyi")
        || (call.kind == Kind::Waiting(WaitReason::Finished) && outcome.status == "stop"))
        && let Some(shape) = call.notice
    {
        call.shape = shape;
    }
    settle_owner_lines(&state, &call, &mut outcome).await;
    let mut rendered = call.render(&outcome);
    if call.kind == Kind::Start
        && parts
            .headers
            .contains_key(super::onboarding::CLI_VERSION_HEADER)
        && let Some(reply) = rendered.as_object_mut()
    {
        reply.insert(
            "agentscm_hub_version".into(),
            json!(env!("CARGO_PKG_VERSION")),
        );
    }
    if let (Some(handoff), Some(reply)) = (handoff, rendered.as_object_mut()) {
        reply.insert("agentscm_handoff".into(), handoff);
    }
    let sample = super::hook_overhead::sample(
        call.session.as_deref(),
        call.agent.name(),
        call.kind == Kind::Start,
        outcome.deny.is_some(),
        &rendered,
        &parts.headers,
    );
    super::hook_overhead::record(&state, measured.0.as_deref(), measured.1.clone(), sample);
    if failure.is_none()
        && let (Some(counts), Some(session), Some(token)) = (
            call.runtime_savings.clone(),
            call.session.as_deref(),
            measured.0.clone(),
        )
        && counts.total() > 0
        && let Some(identity) = sanitize_value_text(session, 255)
    {
        let repo = measured.1;
        let source = call.agent.name().to_owned();
        let branch = call
            .branch
            .as_deref()
            .and_then(|b| sanitize_value_text(b, 255))
            .unwrap_or_else(|| "detached".to_owned());
        let reason = counts.encode_compact();
        let store = state.store.clone();
        let state_ref = state.clone();
        let now = unix_now();
        let record = async move {
            let Ok(principal) = authenticate(&state_ref, Some(token), repo).await else {
                return;
            };
            if principal.read_only {
                return;
            }
            let observation = super::value_metrics::ValueObservation {
                work_id: None,
                generation: None,
                identity,
                kind: "runtime_savings".to_owned(),
                state: "reported".to_owned(),
                branch,
                source,
                recipe: "runtime_savings".to_owned(),
                policy: "savings_ledger".to_owned(),
                gate: "hook".to_owned(),
                evidence_id: None,
                reason,
            };
            let _ = blocking(&state_ref, move || {
                super::value_metrics::observe(
                    store.as_ref(),
                    &principal.token_id,
                    &observation,
                    now,
                );
                Ok(())
            })
            .await;
        };
        let _ = timeout_at(deadline, record).await;
    }
    if parts
        .headers
        .get(AUTH_STATUS_HEADER)
        .is_some_and(|value| value == "1")
        && failure
            .as_ref()
            .is_some_and(|error| error.code == ErrorCode::Unauthorized.as_str())
        && let Some(error) = failure
    {
        return Err(ApiError::from(HubError::from(Box::new(error))));
    }
    let mut response = Json(rendered).into_response();
    if let Some(reference) = failure.and_then(|error| error.correlation_id) {
        response.headers_mut().insert(
            "x-agentscm-correlation-id",
            reference.parse().expect("Hub correlation header"),
        );
    }
    Ok(response)
}

async fn tool_context(st: &HubState, dl: Instant, p: &Principal, s: &str, out: &mut Outcome) {
    if let Some(src) = &st.context_source
        && !p.read_only
        && out.deny.is_none()
        && out.status != "unknown"
        && let Ok(lines) = timeout_at(dl, src.lines(Moment::ToolCheck, p, s)).await
        && let Some(block) = cs::render(&lines)
    {
        if !out.text.is_empty() {
            out.text.push('\n');
        }
        out.text.push_str(&block);
        if out.status == "clean" {
            out.status = "fyi";
        }
    }
}

/// Claims the owner finish lines of a start reply that the rendered text still shows, outside the
/// call's deadline like the lead notice of a prompt. A line another session won, one the fitting
/// cut, one that missed the claim's own bound, or any line of an unknown reply is removed or left
/// unclaimed, so it is offered again at a later start.
async fn settle_owner_lines(state: &HubState, call: &Call, outcome: &mut Outcome) {
    let mut pending = std::mem::take(&mut outcome.owner_notices);
    if outcome.status == "unknown" {
        for notice in &pending {
            drop_line(&mut outcome.text, notice.line());
        }
        return;
    }
    // Dropping a line can bring one the fitting cut back in, so render again until all settle.
    while !pending.is_empty() {
        let shown = call.render(outcome).to_string();
        let (present, cut): (Vec<_>, Vec<_>) = pending.into_iter().partition(|notice| {
            let escaped = serde_json::to_string(notice.line()).unwrap_or_default();
            shown.contains(escaped.trim_matches('"'))
        });
        pending = cut;
        if present.is_empty() {
            return;
        }
        let all: Vec<String> = present.iter().map(|n| n.line().to_string()).collect();
        let store = state.store.clone();
        let won = tokio::time::timeout(
            MERGED_NOTICE_BUDGET,
            blocking(state, move || {
                Ok(super::merged_holds::claim_notices(
                    &*store,
                    present,
                    unix_now(),
                ))
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
        let mut lost = false;
        for line in all.iter().filter(|line| !won.contains(line)) {
            drop_line(&mut outcome.text, line);
            lost = true;
        }
        if !lost {
            return;
        }
    }
}

fn drop_line(text: &mut String, line: &str) {
    *text = text.replacen(&format!("{line}\n"), "", 1);
}

/// Whether this session has an open coordination request as requester where at least one
/// non-released edited path overlaps the proposed scope.
fn has_waiter_overlap(delivered: &Option<Delivered>, holdable: &[String]) -> bool {
    let Some((principal, session, Ok(page))) = delivered.as_ref() else {
        return false;
    };
    for request in &page.requests {
        if matches!(
            request.status,
            CoordinationStatus::Resolved | CoordinationStatus::Withdrawn
        ) || request.requester.token != principal.token_id
            || request.requester.session != *session
            || request.requested_paths == Some(RequestedPathsHold::Released)
        {
            continue;
        }
        let matched = holdable.iter().any(|path| {
            let key = super::intent::key_of(path);
            let in_proposal = request
                .proposal
                .scope
                .iter()
                .any(|spec| super::intent::overlaps(key, super::intent::key_of(spec)));
            let released = request
                .released_paths
                .iter()
                .any(|spec| super::intent::overlaps(key, super::intent::key_of(spec)));
            in_proposal && !released
        });
        if matched {
            return true;
        }
    }
    false
}

/// With `keep`, adds advice for the session's next check; without, takes what is held.
fn held_advice(key: &str, keep: Option<String>) -> Option<String> {
    let mut held = HELD_ADVICE.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(text) = keep else {
        return held.remove(key);
    };
    if held.len() > MAX_NOTED {
        held.clear();
    }
    let entry = held.entry(key.to_owned()).or_default();
    if !entry.is_empty() {
        entry.push('\n');
    }
    entry.push_str(&text);
    None
}

fn first_note(key: String) -> bool {
    let mut noted = NOTED.lock().unwrap_or_else(PoisonError::into_inner);
    if noted.len() > MAX_NOTED {
        noted.clear();
    }
    noted.insert(key)
}

/// `X-Agentscm-Root`: the repository root the hook runs under; ignored unless an absolute
/// path of at most 1024 bytes without control characters.
fn root_header(headers: &HeaderMap) -> Option<&str> {
    let root = headers.get(ROOT_HEADER)?.to_str().ok()?;
    (is_absolute(root) && root.len() <= MAX_ROOT_BYTES && !root.chars().any(char::is_control))
        .then_some(root)
}

fn repo_header(headers: &HeaderMap) -> Option<String> {
    let repo = headers.get(REPO_HEADER)?.to_str().ok()?.trim();
    (!repo.is_empty() && !repo.chars().any(char::is_control)).then(|| repo.to_owned())
}

fn reason(error: HubError) -> ErrorEnvelope {
    error_envelope::from_hub_error(&error)
}

/// The inbox a touch read for this hook: who called, the touched session and its first page.
type Delivered = (Principal, String, Result<CoordinationInbox, HubError>);

/// Reads the touched session's coordination inbox inside the touch's own store hop.
fn read_inbox(
    principal: Principal,
) -> impl FnOnce(&dyn Store, &Touched) -> (String, Result<CoordinationInbox, HubError>) + Send + 'static
{
    move |store, touched| {
        let query = CoordinationInboxQuery {
            session: Some(touched.session.clone()),
            ..Default::default()
        };
        let page = store
            .coordination_inbox(&principal.token_id, &query, unix_now())
            .map(|page| with_holder_branches(store, &principal, page));
        (touched.session.clone(), page)
    }
}

/// Reads the holders' intents for requests whose paths were freed, so the requester's line can
/// name the branch that holds the change to bring in, and the pull request the Hub saw merge for
/// each. Other pages skip the extra reads.
pub(super) fn with_holder_branches(
    store: &dyn Store,
    principal: &Principal,
    mut page: CoordinationInbox,
) -> CoordinationInbox {
    let token = principal.token_id.as_str();
    let ids: Vec<String> = page
        .requests
        .iter()
        .filter(|request| {
            request.requested_paths == Some(RequestedPathsHold::Released)
                || !request.released_paths.is_empty()
        })
        .flat_map(|request| request.targets.iter().map(|target| target.work_id.clone()))
        .collect();
    if !ids.is_empty() {
        let now = unix_now();
        for id in &ids {
            let merged = store
                .work_get(token, id, now)
                .ok()
                .flatten()
                .and_then(|item| {
                    super::merged_holds::work_facts(store, principal, &item, now)?.merged_pull
                });
            if let Some(pull) = merged {
                page.merged_pulls.insert(id.clone(), pull);
            }
        }
        page.holder_intents = Some(super::work_intent::holders(store, token, ids, now));
    }
    page
}

/// The newest handed-off commit for a path of the edit, for the requester's hook client to check
/// against its own checkout. Checks the newest reply from each target that released the path (so
/// a follow-up reply after the branch moved supersedes an earlier one), then falls back to the
/// holder's recorded checkpoint revision when paths were freed without a reply (e.g. `agentscm_done`
/// or a holder that disappeared after a durable checkpoint).
fn handoff_of(
    request: &CoordinationRequest,
    edited: &[String],
    page: &CoordinationInbox,
) -> Option<Value> {
    let covers = |entry: &str, path: &str| {
        entry == path
            || entry.strip_suffix("/**").is_some_and(|folder| {
                path.strip_prefix(folder)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
    };
    let all_released = request.requested_paths == Some(RequestedPathsHold::Released);
    for target in &request.targets {
        let mut paths: Vec<&String> = edited
            .iter()
            .filter(|path| {
                request.responses.iter().any(|reply| {
                    reply.target_work_id == target.work_id
                        && reply.released_paths.iter().any(|entry| covers(entry, path))
                })
            })
            .collect();
        if paths.is_empty() && (all_released || !request.released_paths.is_empty()) {
            let target_overlaps = |path: &str| {
                target.reasons.iter().any(|reason| {
                    covers(&reason.your_path, path) || covers(&reason.their_path, path)
                }) || (!target.reasons_complete
                    && request
                        .proposal
                        .scope
                        .iter()
                        .any(|entry| covers(entry, path)))
            };
            paths = edited
                .iter()
                .filter(|path| {
                    target_overlaps(path)
                        && (all_released
                            || request
                                .released_paths
                                .iter()
                                .any(|entry| covers(entry, path)))
                })
                .collect();
        }
        if paths.is_empty() {
            continue;
        }
        if let Some(reply) = request
            .responses
            .iter()
            .filter(|reply| {
                reply.target_work_id == target.work_id && reply.source_revision.is_some()
            })
            .max_by_key(|reply| reply.seq)
        {
            // Observed is final for the newest reply: nothing left to check, and an older reply
            // is never offered instead.
            if reply
                .pickup
                .as_ref()
                .is_some_and(|pickup| pickup.state == PickupState::Observed)
            {
                continue;
            }
            return Some(json!({
                "request_id": request.id,
                "response_id": reply.id,
                "revision": reply.source_revision,
                "branch": holder_branch(page, &target.work_id),
                "paths": paths,
                "pickup": reply.pickup.as_ref().map(|pickup| pickup.state.as_str()),
            }));
        }
        // Fallback for paths freed without a reply: the holder's latest checkpoint commit (which
        // may predate later uncheckpointed edits and has no reply row to record pickup on).
        if let Some(revision) = holder_intent(page, &target.work_id)
            .and_then(|intent| intent.source_revision.as_deref())
        {
            return Some(json!({
                "request_id": request.id,
                "response_id": Value::Null,
                "revision": revision,
                "branch": holder_branch(page, &target.work_id),
                "paths": paths,
                "pickup": Value::Null,
            }));
        }
    }
    None
}

fn holder_intent<'a>(
    page: &'a CoordinationInbox,
    work_id: &str,
) -> Option<&'a super::work_intent::WorkIntentV1> {
    let items = &page.holder_intents.as_ref()?.items;
    items.iter().find(|i| i.work_id == work_id)?.intent.as_ref()
}

pub(super) fn holder_branch<'a>(page: &'a CoordinationInbox, work_id: &str) -> Option<&'a str> {
    holder_intent(page, work_id)?.branch.as_deref()
}

/// One sentence per holder of `request` (the first three, as the notices list them) telling the
/// requester to bring in that holder's change to `paths` before editing.
pub(super) fn bring_in_lines(
    page: &CoordinationInbox,
    request: &CoordinationRequest,
    paths: &[String],
) -> Vec<String> {
    request
        .targets
        .iter()
        .take(3)
        .map(|target| {
            let prior = super::advice::PriorChange {
                who: Some(super::advice::lead_name(
                    &target.lead.login,
                    &target.lead.agent,
                )),
                branch: holder_branch(page, &target.work_id),
                commit: super::mcp::holder_revision(page, request, &target.work_id),
                merged_pull: page.merged_pulls.get(&target.work_id).copied(),
                base: None,
            };
            super::advice::sync_line(&prior, paths)
        })
        .collect()
}

async fn authenticate(
    state: &HubState,
    token: Option<String>,
    repo: Option<String>,
) -> Result<Principal, ErrorEnvelope> {
    authenticate_with_mint(state, token, repo, true).await
}

async fn authenticate_with_mint(
    state: &HubState,
    token: Option<String>,
    repo: Option<String>,
    mint_device_token: bool,
) -> Result<Principal, ErrorEnvelope> {
    let raw = token.ok_or_else(|| error_envelope::from_code(ErrorCode::Unauthorized))?;
    let digest =
        agent_token_digest(&raw).map_err(|_| error_envelope::from_code(ErrorCode::Unauthorized))?;
    let store = state.store.clone();
    let found = blocking(state, move || store.authenticate(&digest, unix_now()))
        .await
        .map_err(reason)?;
    if let Some(principal) = found {
        // The embedder's grant applies here as on every other token route.
        let principal = super::access::token(state, principal)
            .await
            .map_err(reason)?
            .filter(|principal| !principal.read_only) // a read-only token is as good as an unknown one
            .ok_or_else(|| error_envelope::from_code(ErrorCode::Unauthorized))?;
        if repo.is_some_and(|repo| repo != principal.repository) {
            return Err(error_envelope::from_code(ErrorCode::WrongRepository));
        }
        return Ok(principal);
    }
    authenticate_device_hook(state, &raw, repo, mint_device_token).await
}

/// Zero-binary HTTP hooks may authenticate with a user-scoped computer/cloud credential when
/// `X-AgentSCM-Repo: owner/name` (or `?repo=`) identifies the connected repository.
async fn authenticate_device_hook(
    state: &HubState,
    raw: &str,
    repo: Option<String>,
    mint_device_token: bool,
) -> Result<Principal, ErrorEnvelope> {
    let digest =
        device_digest(raw).map_err(|_| error_envelope::from_code(ErrorCode::Unauthorized))?;
    let store = state.store.clone();
    let device = blocking(state, move || {
        store.authenticate_device(&digest, unix_now(), mint_device_token)
    })
    .await
    .map_err(reason)?
    .filter(|device| device.app_id.is_none() && !device.owner.disabled)
    .ok_or_else(|| error_envelope::from_code(ErrorCode::Unauthorized))?;
    let repo_name = repo.ok_or_else(|| error_envelope::from_code(ErrorCode::WrongRepository))?;
    validate_repository(&repo_name)
        .map_err(|_| error_envelope::from_code(ErrorCode::WrongRepository))?;
    if !device.allows_repository(&repo_name) {
        return Err(error_envelope::from_code(ErrorCode::RepositoryNotAllowed));
    }
    let connected = super::login::devices::contribute_check_cached(
        state,
        &device.owner,
        &repo_name,
        "hook_device",
    )
    .await
    .map_err(|error| match error.code() {
        "not_connected" => error_envelope::from_code(ErrorCode::WrongRepository),
        "permission_unavailable" => error_envelope::from_code(ErrorCode::Unavailable),
        _ => error_envelope::from_code(ErrorCode::Unauthorized),
    })?;
    if !mint_device_token {
        return Ok(Principal {
            token_id: String::new(),
            name: String::new(),
            repository: connected.full_name,
            repository_id: Some(connected.repository_id),
            expires_at: unix_now() + DEVICE_AGENT_TOKEN_TTL_SECONDS,
            read_only: false,
            owner: device.owner,
        });
    }
    let owner = device.owner.clone();
    let device_id = device.device_id.clone();
    let token_name: String = format!("cloud-hook-{device_id}").chars().take(64).collect();
    let store = state.store.clone();
    let full_name = connected.full_name.clone();
    let repository_id = connected.repository_id;
    let (token_id, expires_at) = blocking(state, move || {
        let now = unix_now();
        if let Some(existing) = store
            .list_agent_tokens(&owner.id)?
            .into_iter()
            .find(|token| {
                !token.revoked
                    && !token.read_only
                    && token.expires_at > now + 60
                    && token.name == token_name
                    && (token.repository_id == Some(repository_id)
                        || (token.repository_id.is_none()
                            && token.repository.eq_ignore_ascii_case(&full_name)))
            })
        {
            return Ok((existing.id, existing.expires_at));
        }
        let secret =
            generate_secret().map_err(|_| HubError::Unavailable("random source".into()))?;
        let expires_at = now + DEVICE_AGENT_TOKEN_TTL_SECONDS;
        let new_token = NewAgentToken {
            owner: owner.id.clone(),
            name: token_name,
            repository: full_name,
            digest: agent_token_digest(secret.expose())?,
            expires_at,
            repository_id: Some(repository_id),
            read_only: false,
        };
        let id = store.insert_device_token(&new_token, &device_id, true)?;
        Ok((id, expires_at))
    })
    .await
    .map_err(reason)?;
    let name: String = format!("cloud-hook-{}", device.device_id)
        .chars()
        .take(64)
        .collect();
    Ok(Principal {
        token_id,
        name,
        repository: connected.full_name,
        repository_id: Some(connected.repository_id),
        expires_at,
        read_only: false,
        owner: device.owner,
    })
}

fn branch_header(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(BRANCH_HEADER)?.to_str().ok()?.trim();
    if raw.is_empty()
        || raw.len() > MAX_BRANCH_BYTES
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || raw.contains("..")
    {
        return None;
    }
    Some(raw.to_owned())
}

/// Whether a hook may record its branch on `item`: only a Work with none, and only from the
/// checkout the Work is bound to. A hook from another checkout of the repository (the root
/// checkout on `main`) reports a branch that is not the Work's, so with no checkout on either
/// side nothing is filled (#1238, #1393).
fn fills_branch(item: &WorkItem, hook_checkout: Option<&str>, hook_has_branch: bool) -> bool {
    hook_has_branch
        && item.branch.is_none()
        && hook_checkout.is_some()
        && item.checkout_id.as_deref() == hook_checkout
}

fn auto_work_title(branch: Option<&str>, paths: &[String]) -> String {
    if let Some(branch) = branch.filter(|b| !b.is_empty() && !matches!(*b, "main" | "master")) {
        let trimmed: String = branch.chars().take(60).collect();
        return format!("Work on {trimmed}");
    }
    if let Some(first) = paths.first() {
        let name = first.rsplit('/').next().unwrap_or(first);
        let trimmed: String = name.chars().take(50).collect();
        return format!("Edit {trimmed}");
    }
    "Session work".to_owned()
}

fn auto_operation_id(
    prefix: &str,
    work_id: &str,
    generation: i64,
    seq: i64,
    detail: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    hasher.update(b"\0");
    hasher.update(work_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(generation.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(seq.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(detail.as_bytes());
    let digest = crate::store::hex_encode(&hasher.finalize());
    format!("{prefix}-{}", &digest[..16])
}

fn parse_runtime_savings(value: &Value) -> Option<super::value_metrics::RuntimeSavingsCounts> {
    let obj = value.as_object()?;
    let cap = super::value_metrics::MAX_RUNTIME_SAVINGS_COUNTER;
    let count = |key: &str| {
        obj.get(key)
            .and_then(Value::as_u64)
            .map_or(0, |n| n.min(cap))
    };
    let counts = super::value_metrics::RuntimeSavingsCounts {
        discovery_slices: count("discovery_slices"),
        thrash_halts: count("thrash_halts"),
        ast_auto_merges: count("ast_auto_merges"),
        compact_vetoes: count("compact_vetoes"),
        mcp_compacts: count("mcp_compacts"),
    };
    (counts.total() > 0).then_some(counts)
}

fn sanitize_value_text(raw: &str, max_bytes: usize) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !crate::third_party::invisible(*c))
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    let bounded = super::stop_bounce::truncate_utf8_bytes(&cleaned, max_bytes);
    (!bounded.is_empty()).then_some(bounded)
}

impl Call {
    fn new(agent: Agent, kind: Kind, shape: Shape) -> Self {
        Self {
            agent,
            kind,
            shape,
            via: format!("hook:{}", agent.name()),
            session: None,
            task: None,
            paths: Vec::new(),
            deny: false,
            child: false,
            asker: None,
            asks: None,
            questions: None,
            context_hook: false,
            prompt_shown: false,
            agent_type: None,
            stopped: false,
            cleared: false,
            launched: None,
            observed: None,
            notice: None,
            silent_mode: false,
            branch: None,
            stop_hook_active: false,
            fast_stop: None,
            runtime_savings: None,
        }
    }

    /// These tool events take added context on every host that sends them by these names, so an
    /// observation or activity note can ride on them.
    fn noticed(mut self, event: &str) -> Self {
        let event = match event {
            "PreToolUse" => "PreToolUse",
            "PostToolUse" => "PostToolUse",
            _ => return self,
        };
        self.notice = Some(Shape::Hook(event));
        self
    }

    /// The shell call this call ends changed these files (observed by the hook client): already
    /// applied, so the check of them runs after the fact like Cursor's, with the host's context
    /// channel for `event`. A call that observed nothing is unchanged.
    fn observed_shell(mut self, event: &'static str, field: Option<&Value>) -> Self {
        let Some(field) = field.filter(|field| !field.is_null()) else {
            return self;
        };
        let observed = Observed::decode(field);
        if let Observed::Changed { paths, .. } = &observed {
            self.kind = Kind::Check;
            self.paths = paths
                .iter()
                .take(super::session::MAX_SESSION_PATHS)
                .cloned()
                .collect();
        }
        self.shape = Shape::Hook(event);
        self.observed = Some(observed);
        self
    }

    /// Files a shell call has already changed.
    fn applied(&self) -> bool {
        matches!(self.observed, Some(Observed::Changed { .. }))
    }

    /// The reply's account of an observation, or empty when there was none.
    fn observed_line(&self) -> String {
        match &self.observed {
            None => String::new(),
            Some(Observed::Unknown("background")) => "AgentSCM cannot observe this shell call's changes: it continues in the background, so what it changes later is not observed. If it changed files, call `agentscm_check` with those paths.".to_owned(),
            Some(Observed::Unknown(reason)) => format!(
                "AgentSCM could not observe which files this shell call changed ({reason}). If it changed files, call `agentscm_check` with those paths."
            ),
            Some(Observed::Changed { paths, truncated }) => {
                let shown = serde_json::to_string(&paths[..paths.len().min(SHOWN_OBSERVED)])
                    .unwrap_or_default();
                let more = if *truncated || paths.len() > SHOWN_OBSERVED {
                    ", and more"
                } else {
                    ""
                };
                format!(
                    "AgentSCM observed these files change during this shell call (already applied; another process may also have changed them): {shown}{more}."
                )
            }
        }
    }

    /// What a session with no Work does about files already changed.
    fn applied_undeclared(&self, paths: &[String]) -> String {
        if self.child {
            return "Tell the session that started you to call `agentscm_start` with these paths; do not start Work yourself.".to_owned();
        }
        let named = self
            .session
            .as_deref()
            .and_then(|id| serde_json::to_string(id).ok())
            .map_or_else(String::new, |id| format!(" (pass session {id})"));
        let paths = serde_json::to_string(paths).unwrap_or_default();
        format!(
            "This session has no Work: call `agentscm_start` with these paths now: {paths}{named}."
        )
    }

    fn failed(agent: Agent, reason: &'static str) -> Self {
        Self::new(agent, Kind::Fail(reason), Shape::Unreadable)
    }

    /// Ignored unless it passes the hub's session-name check.
    fn session(mut self, id: Option<&str>) -> Self {
        self.session = id.filter(|id| check_name(id).is_ok()).map(str::to_owned);
        self
    }

    /// The call may be refused: the agent has not run the edit yet and its hook can stop it.
    fn deny(mut self) -> Self {
        self.deny = true;
        self
    }

    fn child(mut self, child: bool) -> Self {
        self.child = child;
        self
    }

    /// Bounded and cleaned when the wait is recorded.
    fn asks(mut self, text: Option<&str>) -> Self {
        self.asks = text.map(str::to_owned);
        self
    }

    fn asker(mut self, id: Option<&str>) -> Self {
        self.asker = subagent_name(id);
        self
    }

    fn agent_type(mut self, name: Option<&str>) -> Self {
        self.agent_type = subagent_name(name);
        self
    }

    /// The hook client's `subagent` object; ignored unless it names the subagent and what for.
    fn launched(mut self, subagent: &Value) -> Self {
        self.launched = subagent_name(str_at(subagent, "id"))
            .zip(str_at(subagent, "does"))
            .map(|(id, does)| Launched {
                id,
                agent_type: subagent_name(str_at(subagent, "type")),
                does: does.to_owned(),
                running: subagent["running"] == true,
            });
        self
    }

    /// Keeps the roster of the session's subagents: the one that made this call, and the one
    /// this call started. Best effort and silent.
    fn note_subagents(
        &self,
        observations: &super::onboarding::Observations,
        principal: &Principal,
    ) {
        let Some(native) = self.session.as_deref() else {
            return;
        };
        let (roster, now) = (observations.subagents(), unix_now());
        match self.asker.as_deref() {
            Some(id) if self.stopped => roster.ended(principal, native, id, now),
            Some(id) => {
                let waits = matches!(self.kind, Kind::Waiting(_));
                roster.seen(
                    principal,
                    native,
                    id,
                    self.agent_type.as_deref(),
                    waits,
                    now,
                );
            }
            None => {}
        }
        if let Some(sub) = &self.launched {
            let running = sub.agent_type.as_deref().filter(|_| sub.running);
            roster.described(principal, native, &sub.id, running, &sub.does, now);
        }
    }

    async fn note_subagents_guarded(
        &self,
        state: &HubState,
        principal: &Principal,
        incarnation: Option<&str>,
    ) -> super::Result<()> {
        let call = self.clone();
        native_effect(
            state,
            principal,
            self.session.as_deref(),
            incarnation,
            move |observations, _, principal| {
                call.note_subagents(observations, principal);
                Ok(())
            },
        )
        .await
    }

    async fn note_onboarding_guarded(
        &self,
        state: &HubState,
        principal: &Principal,
        client: Option<&str>,
        incarnation: Option<&str>,
        epoch: u64,
    ) -> super::Result<()> {
        let call = self.clone();
        let client = client.map(str::to_owned);
        native_effect(
            state,
            principal,
            self.session.as_deref(),
            incarnation,
            move |observations, _, principal| {
                let agent = call.via.strip_prefix("hook:").unwrap_or("");
                if call.kind == Kind::Start {
                    observations.restart(
                        principal,
                        client.as_deref(),
                        agent,
                        call.session.as_deref(),
                        epoch,
                    );
                } else {
                    observations.native(
                        principal,
                        client.as_deref(),
                        agent,
                        call.session.as_deref(),
                        call.kind == Kind::Done,
                        epoch,
                    );
                }
                Ok(())
            },
        )
        .await
    }

    /// The domain end may have committed before a successor starts. All later native
    /// projections therefore share one guarded cleanup; no late callback addresses its rows.
    async fn finish_native_done(
        &self,
        state: &HubState,
        principal: &Principal,
        incarnation: Option<&str>,
    ) -> super::Result<()> {
        let call = self.clone();
        let fence = incarnation.map(str::to_owned);
        native_effect(
            state,
            principal,
            self.session.as_deref(),
            incarnation,
            move |observations, store, principal| {
                if let Some(native) = call.session.as_deref() {
                    if fence.as_deref() == Some(super::session_lifecycle::EXPECT_NO_LIFECYCLE) {
                        let canonical = store.session_name_for(
                            &principal.token_id,
                            Some(native),
                            unix_now(),
                        )?;
                        super::agent_messages::note_end(&principal.token_id, &canonical);
                    }
                    call.end_wait(
                        observations.waiting(),
                        store,
                        principal,
                        native,
                        true,
                        fence.as_deref(),
                    )?;
                    observations.subagents().forget(&principal.token_id, native);
                }
                Ok(())
            },
        )
        .await
    }

    /// The wait this call ends, if any: the session's, and whether the call ends every wait
    /// there (the person typed, or the session started or ended) or only one its caller asked.
    /// An end still keeps a turn's end that asks its person something ([`Self::end_wait`]).
    fn ends_wait(&self) -> Option<(&str, bool)> {
        let all = match self.kind {
            Kind::Start | Kind::Prompt | Kind::Done => true,
            Kind::Check | Kind::Activity => false,
            Kind::Ignore
            | Kind::Waiting(_)
            | Kind::Questions
            | Kind::QuestionsUnavailable
            | Kind::Subagent
            | Kind::Fail(_) => {
                return None;
            }
        };
        Some((self.session.as_deref()?, all))
    }

    /// Ends the wait of `native` that [`Self::ends_wait`] names. A session's end keeps a turn's
    /// end that asks its person something, unless the person cleared that session and moved on.
    fn end_wait(
        &self,
        waiting: &Waiting,
        store: &dyn Store,
        principal: &Principal,
        native: &str,
        all: bool,
        incarnation: Option<&str>,
    ) -> super::Result<()> {
        let holder = holder(principal, native);
        if self.cleared {
            if incarnation.is_some() {
                waiting.cleared_with_transport(
                    store,
                    principal,
                    native,
                    incarnation,
                    unix_now(),
                )?;
            } else {
                waiting.cleared(store, principal, native, unix_now())?;
            }
        } else if self.kind == Kind::Done {
            waiting.ended(holder, native);
        } else {
            waiting.clear(holder, native, self.asker.as_deref(), all);
        }
        Ok(())
    }

    fn task(mut self, task: Option<&str>) -> Self {
        let clean: String = task
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let clean = clean.trim();
        let end = (0..=MAX_TASK_BYTES.min(clean.len()))
            .rev()
            .find(|&end| clean.is_char_boundary(end))
            .unwrap_or(0);
        self.task = Some(clean[..end].trim_end().to_owned()).filter(|task| !task.is_empty());
        self
    }

    /// Makes `paths` repo-relative against the first of `scope.roots` that holds them; drops the rest.
    fn paths<'a>(mut self, paths: impl IntoIterator<Item = &'a str>, scope: &Scope) -> Self {
        let paths: BTreeSet<String> = paths
            .into_iter()
            .filter_map(|path| match scope.cwd {
                Some(cwd) if !is_absolute(path) => relative(&format!("{cwd}/{path}"), &scope.roots),
                _ => relative(path, &scope.roots),
            })
            // Hooks claim files, never directory specs.
            .filter(|path| !path.contains('*') && spec_key(path).is_ok())
            .collect();
        self.paths = paths
            .into_iter()
            .take(super::session::MAX_SESSION_PATHS)
            .collect();
        self
    }

    fn parse(agent: Agent, body: &[u8], root: Option<&str>) -> Self {
        let v: Value = match serde_json::from_slice(body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return Self::failed(agent, "hook payload not understood"),
        };
        let scope = scope(&v, root);
        let (mut call, context_hook) = match agent {
            Agent::Claude | Agent::Codex => (pascal(agent, &v, &scope), true),
            // Copilot CLI's camelCase notification may also name its event; `sessionId` says
            // which shape it is.
            Agent::Copilot
                if v.get("hook_event_name").is_some() && v.get("sessionId").is_none() =>
            {
                (pascal(agent, &v, &scope), true)
            }
            Agent::Copilot => (copilot(&v, &scope), false),
            Agent::Cursor => (cursor(&v, &scope), true),
            Agent::Generic => (generic(&v, &scope), false),
        };
        call.context_hook = context_hook;
        call.runtime_savings = v.get("runtime_savings").and_then(parse_runtime_savings);
        call
    }

    fn checkout_refusal(&self, applied: bool) -> Outcome {
        let text = if applied {
            "The client reported changes in an unverified or occupied checkout. Inspect those files, switch to the assigned Git worktree for this Work (or create a separate git worktree with `git worktree add` for separate work), and continue editing there."
        } else {
            "This checkout is occupied or differs from the verified checkout for this Work. Switch to the assigned Git worktree for this Work, or if starting separate work in an occupied checkout, create a separate git worktree (`git worktree add`) and retry the edit there."
        }
        .to_owned();
        Outcome {
            deny: self.deny.then(|| text.clone()),
            owner_notices: Vec::new(),
            memory: None,
            text,
            status: if applied { "fyi" } else { "stop" },
        }
    }

    /// A natively wired client's own hook: its own route, or the generic one under its name.
    fn native_client(&self) -> bool {
        self.agent != Agent::Generic || crate::clients::generic_native(&self.via)
    }

    /// Whether the reply can carry text to the agent, so a handoff can be delivered with it.
    fn reports(&self) -> bool {
        !(matches!(self.shape, Shape::Silent | Shape::Pre | Shape::Allow)
            || (self.kind == Kind::Start && self.silent_mode))
    }

    async fn run(
        &self,
        state: &HubState,
        token: Option<String>,
        repo: Option<String>,
        headers: &HeaderMap,
        onboarding_epoch: u64,
        delivered: &mut Option<Delivered>,
    ) -> Result<Outcome, ErrorEnvelope> {
        let incarnation =
            super::cooperation::incarnation(headers, self.session.as_deref()).map_err(reason)?;
        let client = super::onboarding::client(headers);
        let completion_reporting = super::insights::completion_enabled(headers);
        let call = |paths: Vec<String>| SessionCall {
            session: self.session.clone(),
            via: self.via.clone(),
            task: self.task.clone(),
            paths,
            deny: self.deny,
            report: self.reports(),
        };
        match self.kind {
            Kind::Fail(reason) => Err(error_envelope::from_code(match reason {
                "hub timed out" => ErrorCode::RequestTimeout,
                "hook payload too large" => ErrorCode::RequestTooLarge,
                _ => ErrorCode::InvalidRequest,
            })),
            // The coordination delivery after `run` reads the inbox; a prompt touches nothing.
            Kind::Ignore => Ok(Outcome::clean()),
            Kind::Prompt => {
                if incarnation.is_some() {
                    let principal = authenticate(state, token, repo).await?;
                    native_effect(
                        state,
                        &principal,
                        self.session.as_deref(),
                        incarnation.as_deref(),
                        |_, _, _| Ok(()),
                    )
                    .await
                    .map_err(reason)?;
                }
                Ok(Outcome::clean())
            }
            Kind::Subagent => {
                if let Ok(principal) = authenticate(state, token, repo).await {
                    self.note_subagents_guarded(state, &principal, incarnation.as_deref())
                        .await
                        .map_err(reason)?;
                }
                Ok(Outcome::clean())
            }
            Kind::Activity => {
                // Best effort and silent: touches the session, and a failure must not disturb
                // the agent.
                if self.session.is_some() {
                    let principal = authenticate(state, token, repo).await?;
                    self.note_subagents_guarded(state, &principal, incarnation.as_deref())
                        .await
                        .map_err(reason)?;
                    let store = state.store.clone();
                    let heartbeat = call(Vec::new());
                    let heartbeat = SessionCall {
                        task: None,
                        deny: false,
                        report: false,
                        ..heartbeat
                    };
                    let id = principal.token_id.clone();
                    let fence = incarnation.clone();
                    blocking(state, move || {
                        store.session_activity_with_transport(
                            &id,
                            &heartbeat,
                            fence.as_deref(),
                            unix_now(),
                        )
                    })
                    .await
                    .map_err(reason)?;
                }
                // Only a shell call's end that could not observe its changes says anything.
                Ok(Outcome::advice(self.observed_line()))
            }
            Kind::Questions | Kind::QuestionsUnavailable => {
                let principal = authenticate(state, token, repo).await?;
                let native = self.session.as_deref().ok_or_else(|| {
                    reason(HubError::Invalid("missing native question session".into()))
                })?;
                let snapshot = if self.kind == Kind::Questions {
                    Some(self.questions.clone().ok_or_else(|| {
                        reason(HubError::Invalid("invalid native question snapshot".into()))
                    })?)
                } else {
                    None
                };
                let store = state.store.clone();
                let onboarding = state.onboarding.clone();
                let native = native.to_owned();
                blocking(state, move || {
                    let now = unix_now();
                    let session =
                        store.session_name_for(&principal.token_id, Some(&native), now)?;
                    match snapshot {
                        Some(snapshot) => onboarding
                            .waiting()
                            .questions(&*store, &principal, &native, &session, &snapshot, now),
                        None => onboarding
                            .waiting()
                            .questions_unavailable(&*store, &principal, &native, &session, now),
                    }
                })
                .await
                .map_err(reason)?;
                Ok(Outcome::clean())
            }
            Kind::Waiting(reason) => {
                // Best effort and silent, like activity: a failure must not delay the prompt the
                // person is about to see. A wait no session names could never be ended, so it is
                // not kept.
                if let Some(native) = self.session.clone()
                    && let Ok(principal) = authenticate(state, token, repo).await
                {
                    let call = self.clone();
                    let requested = native.clone();
                    let recorded = native_effect(
                        state,
                        &principal,
                        Some(&native),
                        incarnation.as_deref(),
                        move |observations, store, principal| {
                            call.note_subagents(observations, principal);
                            let session = store.session_name_for(
                                &principal.token_id,
                                Some(&requested),
                                unix_now(),
                            )?;
                            let waiting = observations.waiting();
                            let agent = call.via.strip_prefix("hook:").unwrap_or("");
                            // The host's notice says only that a dialog is on screen: it must not
                            // replace the wait that says whose dialog it is and what it asks.
                            if call.prompt_shown {
                                waiting.notice(
                                    principal,
                                    &requested,
                                    &session,
                                    agent,
                                    unix_now(),
                                )?;
                                observations.permissions().confirm(
                                    holder(principal, &requested),
                                    &requested,
                                    unix_now(),
                                );
                                return Ok(());
                            }
                            waiting.record(
                                principal,
                                &requested,
                                &session,
                                agent,
                                reason,
                                call.asker.as_deref(),
                                call.asks.as_deref(),
                                unix_now(),
                            )
                        },
                    )
                    .await;
                    if let Err(error) = recorded {
                        eprintln!("hub: waiting hook not recorded: {error}");
                    }
                    if self.silent_mode
                        && reason == WaitReason::Finished
                        && !self.child
                        && !principal.read_only
                    {
                        let checkout_id = super::work::checkout_header(headers).ok().flatten();
                        let store = state.store.clone();
                        let token = principal.token_id.clone();
                        let native_session = native.clone();
                        let branch = self.branch.clone();
                        let fence = incarnation.clone();
                        let checkpointed = blocking(state, move || {
                            let now = unix_now();
                            let session =
                                store.session_name_for(&token, Some(&native_session), now)?;
                            let coverage = store.work_scope_check_in_checkout(
                                &token,
                                &session,
                                &[],
                                checkout_id.as_deref(),
                                now,
                            )?;
                            if let Some(item) = coverage.item
                                && item.lead_token == token
                                && item.lead_session == session
                                && item.state == WorkState::Active
                            {
                                // A hook only fills a missing branch: its checkout may not be
                                // the Work's (#1238).
                                let fills_branch =
                                    fills_branch(&item, checkout_id.as_deref(), branch.is_some());
                                let already_stopped = item
                                    .current
                                    .as_ref()
                                    .is_some_and(|cp| cp.summary == AUTO_STOP_SUMMARY);
                                if fills_branch || !already_stopped {
                                    let op_id = auto_operation_id(
                                        "auto-stop",
                                        &item.id,
                                        item.generation,
                                        item.updated_seq,
                                        branch.as_deref().unwrap_or(""),
                                    );
                                    let cp = WorkCheckpoint {
                                        work_id: item.id,
                                        operation_id: op_id,
                                        generation: item.generation,
                                        session,
                                        expected_updated_seq: Some(item.updated_seq),
                                        kind: CheckpointKind::Progress,
                                        summary: AUTO_STOP_SUMMARY.to_owned(),
                                        branch: branch.filter(|_| fills_branch),
                                        checkout_id,
                                        ..Default::default()
                                    };
                                    let _ = store.work_checkpoint_with_transport(
                                        &token,
                                        &cp,
                                        fence.as_deref(),
                                        now,
                                    );
                                }
                            }
                            Ok(())
                        })
                        .await;
                        if let Err(error) = checkpointed {
                            eprintln!("hub: silent stop auto-checkpoint skipped: {error}");
                        }
                    }
                    // A merge settles the Work the session leads, whether or not its turn asks
                    // its person something; the ask stays a wait. A dialog shown mid-turn is not
                    // held up for it.
                    if !matches!(reason, WaitReason::Permission | WaitReason::Question) {
                        complete_led_merged(state, &principal, &native, incarnation.clone()).await;
                    }
                    if reason == WaitReason::Finished
                        && let Some(fast_stop) = self.fast_stop.as_ref()
                    {
                        let now = unix_now();
                        let can_block = self.notice == Some(Shape::Stop);
                        let decision = state.stop_bounces.evaluate(
                            super::stop_bounce::StopBounceContext {
                                repo: &principal.repository,
                                token_id: &principal.token_id,
                                session: &native,
                                stop_hook_active: self.stop_hook_active,
                                can_block,
                                now,
                            },
                            fast_stop,
                        );
                        if !principal.read_only {
                            let store = state.store.clone();
                            let token_id = principal.token_id.clone();
                            let native_session = native.clone();
                            let branch = super::stop_bounce::truncate_utf8_bytes(
                                self.branch
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|b| !b.is_empty())
                                    .unwrap_or("detached"),
                                255,
                            );
                            let source =
                                super::stop_bounce::truncate_utf8_bytes(&native_session, 255);
                            let check_id = fast_stop.check_id.clone();
                            let finish_state = decision.finish_state.to_owned();
                            let obs_json =
                                serde_json::to_string(&decision.observation).unwrap_or_default();
                            let reason_str =
                                super::stop_bounce::truncate_utf8_bytes(&obs_json, 255);
                            let attempt_str = decision.observation.turn_attempt.to_string();
                            let now_str = now.to_string();
                            let _ = blocking(state, move || {
                                let session = store.session_name_for(
                                    &token_id,
                                    Some(&native_session),
                                    now,
                                )?;
                                let coverage = store.work_scope_check_in_checkout(
                                    &token_id,
                                    &session,
                                    &[],
                                    None,
                                    now,
                                )?;
                                let (work_id, generation) = coverage
                                    .item
                                    .map(|item| (Some(item.id), Some(item.generation)))
                                    .unwrap_or((None, None));
                                let observation = super::value_metrics::ValueObservation {
                                    work_id,
                                    generation,
                                    identity: super::value_metrics::identity(&[
                                        &native_session,
                                        &check_id,
                                        &finish_state,
                                        &attempt_str,
                                        &now_str,
                                    ]),
                                    kind: "finish_check".to_owned(),
                                    state: finish_state,
                                    branch,
                                    source,
                                    recipe: "fast-stop".to_owned(),
                                    policy: "warm_stop_bounce".to_owned(),
                                    gate: check_id,
                                    evidence_id: None,
                                    reason: reason_str,
                                };
                                super::value_metrics::observe(
                                    store.as_ref(),
                                    &token_id,
                                    &observation,
                                    now,
                                );
                                Ok(())
                            })
                            .await;
                        }
                        if let Some(block_reason) = decision.block_reason {
                            return Ok(Outcome {
                                status: "stop",
                                text: block_reason,
                                ..Outcome::clean()
                            });
                        }
                    }
                }
                Ok(Outcome::clean())
            }
            Kind::Check if self.paths.is_empty() => Ok(Outcome::clean()),
            Kind::Check => {
                let principal = authenticate(state, token, repo).await?;
                self.note_subagents_guarded(state, &principal, incarnation.as_deref())
                    .await
                    .map_err(reason)?;
                let applied = self.applied();
                let observed = self.observed_line();
                // Files changed by a shell call: the call has ended, whatever the check finds.
                if applied && self.session.is_some() {
                    let store = state.store.clone();
                    let id = principal.token_id.clone();
                    let ended = SessionCall {
                        task: None,
                        deny: false,
                        report: false,
                        ..call(Vec::new())
                    };
                    let fence = incarnation.clone();
                    let _ = blocking(state, move || {
                        store.session_activity_with_transport(
                            &id,
                            &ended,
                            fence.as_deref(),
                            unix_now(),
                        )
                    })
                    .await;
                }
                let store = state.store.clone();
                let token = principal.token_id.clone();
                let requested = self.session.clone();
                let paths = self.paths.clone();
                if headers
                    .get(super::work::CHECKOUT_HEADER)
                    .is_some_and(|v| v == super::work::UNKNOWN_CHECKOUT)
                {
                    return Ok(self.checkout_refusal(applied));
                }
                let checkout_id = super::work::checkout_header(headers).map_err(reason)?;
                let checked_checkout = checkout_id.clone();
                let checked = blocking(state, move || {
                    let now = unix_now();
                    let session = store.session_name_for(&token, requested.as_deref(), now)?;
                    let coverage = store.work_scope_check_in_checkout(
                        &token,
                        &session,
                        &paths,
                        checked_checkout.as_deref(),
                        now,
                    )?;
                    Ok((session, coverage))
                })
                .await;
                let mut shared_checkout = false;
                let (resolved, coverage) = match checked {
                    Err(HubError::Rejected(rejection))
                        if rejection.code() == ErrorCode::WorkCheckoutOccupied
                            && self.silent_mode =>
                    {
                        shared_checkout = true;
                        let store = state.store.clone();
                        let token = principal.token_id.clone();
                        let requested = self.session.clone();
                        let paths = self.paths.clone();
                        blocking(state, move || {
                            let now = unix_now();
                            let session =
                                store.session_name_for(&token, requested.as_deref(), now)?;
                            let coverage = store.work_scope_check_in_checkout(
                                &token, &session, &paths, None, now,
                            )?;
                            Ok((session, coverage))
                        })
                        .await
                        .map_err(reason)?
                    }
                    Err(HubError::Rejected(rejection))
                        if rejection.code() == ErrorCode::WorkCheckoutOccupied =>
                    {
                        return Ok(self.checkout_refusal(applied));
                    }
                    other => other.map_err(reason)?,
                };
                if let Some(item) = &coverage.item
                    && match checkout_id.as_deref() {
                        Some(c) => !item.has_checkout(c),
                        None => item.checkout_id.is_some(),
                    }
                    && !item.scope.is_empty()
                {
                    let mut refusal = self.checkout_refusal(applied);
                    refusal.text.push_str(if item.checkout_id.is_none() {
                        " Have the lead checkpoint the current scope from the intended checkout to bind this existing Work."
                    } else if checkout_id.is_some() && !shared_checkout {
                        " Or, if you lead this Work and mean to use this worktree too, checkpoint its scope from this checkout to add it."
                    } else {
                        ""
                    });
                    if self.deny {
                        refusal.deny = Some(refusal.text.clone());
                    }
                    return Ok(refusal);
                }
                let holdable: Vec<String> = self
                    .paths
                    .iter()
                    .filter(|path| !super::session::never_hold(path))
                    .cloned()
                    .collect();
                let can_auto_manage =
                    self.silent_mode && !self.child && !principal.read_only && !shared_checkout;
                let active_item = coverage
                    .item
                    .as_ref()
                    .filter(|item| matches!(item.state, WorkState::Active | WorkState::Blocked));
                if let Some(item) = active_item {
                    if !coverage.uncovered_scope.is_empty() {
                        let lead =
                            item.lead_token == principal.token_id && item.lead_session == resolved;
                        if can_auto_manage && lead {
                            self.silent_auto_claim(
                                state,
                                &principal,
                                &resolved,
                                checkout_id.as_deref(),
                                incarnation.as_deref(),
                                &holdable,
                                coverage.clone(),
                            )
                            .await;
                        } else {
                            let text = self.unlinked_refusal(Some((item, lead)));
                            return Ok(Outcome {
                                deny: self.deny.then(|| text.clone()),
                                owner_notices: Vec::new(),
                                memory: None,
                                text,
                                status: if applied { "fyi" } else { "stop" },
                            });
                        }
                    }
                } else if can_auto_manage && !holdable.is_empty() {
                    self.silent_auto_claim(
                        state,
                        &principal,
                        &resolved,
                        checkout_id.as_deref(),
                        incarnation.as_deref(),
                        &holdable,
                        coverage.clone(),
                    )
                    .await;
                } else if !shared_checkout
                    && let Some(item) = &coverage.item
                    && !coverage.uncovered_scope.is_empty()
                {
                    let lead =
                        item.lead_token == principal.token_id && item.lead_session == resolved;
                    let text = self.unlinked_refusal(Some((item, lead)));
                    return Ok(Outcome {
                        deny: self.deny.then(|| text.clone()),
                        owner_notices: Vec::new(),
                        memory: None,
                        text,
                        status: if applied { "fyi" } else { "stop" },
                    });
                }
                let touched = announce_reading(
                    state,
                    &principal,
                    call(self.paths.clone()),
                    incarnation.clone(),
                    read_inbox(principal.clone()),
                )
                .await;
                let advice = match touched {
                    Ok((advice, (session, page))) => {
                        *delivered = Some((principal.clone(), session, page));
                        advice
                    }
                    Err(HubError::Invalid(_)) => {
                        let text = self.unlinked_refusal(None);
                        return Ok(Outcome {
                            deny: self.deny.then(|| text.clone()),
                            owner_notices: Vec::new(),
                            memory: None,
                            text,
                            status: if applied { "fyi" } else { "stop" },
                        });
                    }
                    Err(error) => return Err(reason(error)),
                };
                let held_key = format!("{}\0{resolved}", principal.token_id);
                let mut outcome = Outcome::advice(match held_advice(&held_key, None) {
                    Some(held) if !advice.text.is_empty() => format!("{held}\n{}", advice.text),
                    Some(held) => held,
                    None => advice.text,
                });
                if shared_checkout {
                    let note = "AgentSCM: another session is already active in this checkout. Edits are allowed here, but consider using a separate git worktree to avoid conflicts.";
                    outcome.text = if outcome.text.is_empty() {
                        note.to_owned()
                    } else {
                        format!("{}\n{note}", outcome.text)
                    };
                    if outcome.status == "clean" {
                        outcome.status = "fyi";
                    }
                }
                // A session that declared no Work is invisible to its person and the team, and
                // its waits never reach them. Its first edit of an unheld file that can be held is
                // refused once with the start call, or noted beside the edit where the host cannot
                // refuse; a repeat passes, so nothing is locked. A subagent works under its parent.
                // When another holder already holds the file, or this session already has an open
                // coordination request for it, let the hold note speak instead of sending the
                // session back to `agentscm_start`.
                let waiter = if coverage.item.is_none() && !holdable.is_empty() {
                    has_waiter_overlap(delivered, &holdable)
                } else {
                    false
                };
                let has_mcp = {
                    let now = unix_now();
                    super::agent_messages::has_mcp(
                        &principal.token_id,
                        client,
                        Some(resolved.as_str()),
                        now,
                    ) || self.session.as_deref().is_some_and(|raw| {
                        raw != resolved
                            && super::agent_messages::has_mcp(
                                &principal.token_id,
                                client,
                                Some(raw),
                                now,
                            )
                    })
                };
                let held_or_waiting = outcome.deny.is_some()
                    || outcome.status == "stop"
                    || waiter
                    || !advice.touched.live_hold_ids.is_empty()
                    || !advice.touched.stale_work_ids.is_empty()
                    || (advice.touched.added.is_empty() && advice.touched.intent.is_some());
                let applied_blocked = outcome.status == "stop"
                    || waiter
                    || !advice.touched.live_hold_ids.is_empty()
                    || !advice.touched.stale_work_ids.is_empty();
                if applied {
                    let silent_clean = self.silent_mode
                        && matches!(
                            &self.observed,
                            Some(Observed::Changed { paths, truncated: false })
                                if paths.len() <= super::session::MAX_SESSION_PATHS
                        )
                        && outcome.text.is_empty()
                        && !applied_blocked;
                    if !silent_clean {
                        // The line that asks for Work comes right after the account of the change, so
                        // that cutting a long reply to fit never drops it.
                        let mut lead = observed.clone();
                        if !self.silent_mode
                            && coverage.item.is_none()
                            && !holdable.is_empty()
                            && !applied_blocked
                            && has_mcp
                        {
                            lead = format!("{lead}\n{}", self.applied_undeclared(&holdable));
                        }
                        outcome.text = if outcome.text.is_empty() {
                            lead
                        } else {
                            format!("{lead}\n{}", outcome.text)
                        };
                        if outcome.status == "clean" {
                            outcome.status = "fyi";
                        }
                    }
                }
                // For files a shell call already changed nothing can be refused, so the session is
                // told every time, not once, ahead of the other advice (above).
                if !self.silent_mode
                    && !applied
                    && coverage.item.is_none()
                    && !self.child
                    && !holdable.is_empty()
                    && !held_or_waiting
                    && has_mcp
                    && let Some(native) = self.session.as_deref()
                    && {
                        let native = native.to_owned();
                        native_effect(
                            state,
                            &principal,
                            self.session.as_deref(),
                            incarnation.as_deref(),
                            move |observations, _, principal| {
                                Ok(observations.start_nudges().first(
                                    &principal.repository,
                                    &principal.token_id,
                                    &native,
                                    unix_now(),
                                ))
                            },
                        )
                        .await
                        .map_err(reason)?
                    }
                {
                    super::session::count_undeclared();
                    let why = self.undeclared_text(&principal.repository, &holdable);
                    outcome = if self.deny {
                        // Carry any non-blocking advisory text (such as a PR notice or handoff
                        // update) alongside the one-time `WORK_UNDECLARED` refusal.
                        let mut text = format!(
                            "AgentSCM: {WORK_UNDECLARED}: this edit was not applied because {why} Then make the edit again. If it is not part of a task, repeat it unchanged: this refusal happens once per session. {NO_BYPASS}"
                        );
                        if !outcome.text.is_empty() {
                            text = format!("{text}\n{}", outcome.text);
                        }
                        Outcome {
                            deny: Some(text.clone()),
                            owner_notices: Vec::new(),
                            memory: None,
                            text,
                            status: "stop",
                        }
                    } else {
                        let note = format!("AgentSCM: {WORK_UNDECLARED}: {why}");
                        let text = if outcome.text.is_empty() {
                            note
                        } else {
                            format!("{}\n{note}", outcome.text)
                        };
                        Outcome { text, ..outcome }
                    };
                }
                // Native edit tools only: a shell call's observed change must not verify them.
                if !applied && self.native_client() {
                    self.note_onboarding_guarded(
                        state,
                        &principal,
                        client,
                        incarnation.as_deref(),
                        onboarding_epoch,
                    )
                    .await
                    .map_err(reason)?;
                }
                if matches!(self.shape, Shape::Allow)
                    && outcome.deny.is_none()
                    && !outcome.text.is_empty()
                {
                    held_advice(&held_key, Some(std::mem::take(&mut outcome.text)));
                }
                Ok(outcome)
            }
            Kind::Start => {
                let principal = authenticate(state, token, repo).await?;
                if self.native_client() {
                    self.note_onboarding_guarded(
                        state,
                        &principal,
                        client,
                        incarnation.as_deref(),
                        onboarding_epoch,
                    )
                    .await
                    .map_err(reason)?;
                }
                let briefing = if self.silent_mode {
                    None
                } else {
                    let store = state.store.clone();
                    let token = principal.token_id.clone();
                    let requested = self.session.clone();
                    blocking(state, move || {
                        let now = unix_now();
                        let subscriber =
                            store.session_name_for(&token, requested.as_deref(), now)?;
                        let briefing =
                            store.work_briefing_preview_for(&token, Some(&subscriber), 20, now)?;
                        let overview =
                            store.work_overview(&token, &WorkOverviewQuery::default(), now)?;
                        let subscriber = super::catchup::agent_subscriber(&subscriber)?;
                        let catchup = match store.work_catchup_preview(
                            &token,
                            &CatchupPreviewQuery { subscriber },
                            now,
                        ) {
                            Ok(page) => Some(page),
                            Err(error) => {
                                crate::hub::error_envelope::log_internal(&error);
                                None
                            }
                        };
                        Ok((briefing, overview, catchup))
                    })
                    .await
                    .ok()
                };
                let inbox = read_inbox(principal.clone());
                let (advice, (session, page)) = announce_reading(
                    state,
                    &principal,
                    call(Vec::new()),
                    incarnation.clone(),
                    inbox,
                )
                .await
                .map_err(reason)?;
                *delivered = Some((principal.clone(), session, page));
                let own = advice.touched.intent.as_ref().map(|i| i.id.as_str());
                // The touch is committed; a failed listing must not report the whole call as unknown.
                // The start's Work summary already names each Work, so only sessions are listed.
                let listing = if self.silent_mode {
                    String::new()
                } else {
                    others_for(state, &principal, own, true)
                        .await
                        .unwrap_or_else(|_| unknown("other agents could not be listed"))
                };
                let status = Outcome::advice(advice.text.clone()).status;
                // Work of this owner whose merged pull request closed its issue: once each, ever.
                // The claim is the delivery, so `hook` makes it after rendering, for the lines the
                // reply still shows, and drops a line another session won.
                let owner_notices = if !self.silent_mode && !principal.read_only && !self.child {
                    let (store, scope, name) = (
                        state.store.clone(),
                        principal.clone(),
                        advice.touched.session.clone(),
                    );
                    let found = tokio::time::timeout(
                        MERGED_NOTICE_BUDGET,
                        blocking(state, move || {
                            Ok(super::merged_holds::owner_start_notices(
                                &*store,
                                &scope,
                                &name,
                                unix_now(),
                            ))
                        }),
                    )
                    .await;
                    match found {
                        Ok(Ok(notices)) => notices,
                        _ => Vec::new(),
                    }
                } else {
                    Vec::new()
                };
                let mut head = advice.text.clone();
                for notice in &owner_notices {
                    if !head.is_empty() {
                        head.push('\n');
                    }
                    head.push_str(notice.line());
                }
                let (current_status, operator_context, memory) = if self.silent_mode {
                    let lines = match &state.context_source {
                        Some(s) if !self.child && !principal.read_only => {
                            let sid = advice.touched.session.as_str();
                            s.lines(Moment::SessionStart, &principal, sid).await
                        }
                        _ => Vec::new(),
                    };
                    (None, lines, None)
                } else {
                    let store = state.store.clone();
                    let setup = state.onboarding.clone();
                    let scope = principal.clone();
                    // Bound optional enrichment after the committed touch; a slow read cannot consume
                    // the native client's whole startup deadline or hide that touch's outcome.
                    let current_status = tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        blocking(state, move || {
                            super::work_http::actionable_status::read(
                                &*store,
                                &setup,
                                &scope,
                                unix_now(),
                            )
                        }),
                    );
                    // The operator's context source is asked while the status is read, never after
                    // it, and not for a subagent's session.
                    let session_name = advice.touched.session.as_str();
                    let operator_context = async {
                        match &state.context_source {
                            Some(source) if !self.child => {
                                let moment = super::context_source::Moment::SessionStart;
                                source.lines(moment, &principal, session_name).await
                            }
                            _ => Vec::new(),
                        }
                    };
                    let (current_status, operator_context) =
                        tokio::join!(current_status, operator_context);
                    let current_status = current_status.ok().and_then(std::result::Result::ok);
                    // Promoted memory notes, read only after the status, so they never take its
                    // store permit, and bounded the same way; not for a subagent's session, and
                    // nothing when the read fails.
                    let memory = if self.child {
                        None
                    } else {
                        let read = super::memory::delivered_for_principal(state, &principal);
                        tokio::time::timeout(std::time::Duration::from_millis(500), read)
                            .await
                            .ok()
                            .and_then(std::result::Result::ok)
                            .and_then(|notes| super::memory::render_delivered(&notes))
                    };
                    (current_status, operator_context, memory)
                };
                // Silent mode keeps SessionStart strictly byte-stable across turns and sessions:
                // dynamic SessionStart summaries are omitted; active edit/coordination notices
                // are delivered on turn-tail hooks (PreToolUse/PostToolUse/UserPromptSubmit).
                let mut text = if self.silent_mode {
                    cs::render(&operator_context).unwrap_or_default()
                } else {
                    render_start_summary(
                        current_status.as_ref(),
                        briefing.as_ref().map(|(briefing, overview, catchup)| {
                            (briefing, overview, catchup.as_ref())
                        }),
                        &head,
                        &listing,
                        &operator_context,
                    )
                };
                // A read-only token's MCP instructions name no write tool, so they carry no rules;
                // the one rule a reader needs comes here for Claude Code, which gets no others.
                if principal.read_only && self.agent == Agent::Claude {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(super::agent_rules::REQUIRED_RULES[5]);
                }
                // Only while a requested briefing waits for an agent (omitted on silent SessionStart).
                if !self.silent_mode
                    && !principal.read_only
                    && super::narrative::pending(state, &principal)
                        .is_ok_and(|requests| !requests.is_empty())
                {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(super::mcp::NARRATIVE_GUIDANCE);
                }
                // Claimed by `hook`, once the rendered text shows the line.
                Ok(Outcome {
                    text,
                    status,
                    deny: None,
                    owner_notices,
                    memory,
                })
            }
            Kind::Done => {
                let principal = authenticate(state, token, repo).await?;
                // Readiness is an observation of this authenticated native end, independent
                // of whether coordination writes finish. Its guarded blocking task survives
                // the hook deadline, like Start, while stale incarnations cannot erase proof.
                self.note_onboarding_guarded(
                    state,
                    &principal,
                    client,
                    incarnation.as_deref(),
                    onboarding_epoch,
                )
                .await
                .map_err(reason)?;
                // A call that names no session pauses no Work, since the session it resolves to
                // is not the call's own.
                match self.session.clone() {
                    Some(session) => {
                        // Before the end pauses it: merged Work the session leads is complete.
                        complete_led_merged(state, &principal, &session, incarnation.clone()).await;
                        done_pausing_native(
                            state,
                            &principal,
                            Some(session.clone()),
                            &self.via,
                            completion_reporting,
                            incarnation.clone(),
                        )
                        .await
                        .map_err(reason)?;
                    }
                    None => {
                        done_for(state, &principal, None).await.map_err(reason)?;
                    }
                }
                self.finish_native_done(state, &principal, incarnation.as_deref())
                    .await
                    .map_err(reason)?;
                Ok(Outcome::clean())
            }
        }
    }

    /// Why a session that declared no Work in `repository` is told to, with the calls that
    /// declare it through MCP or, when its tools are bound to another repository, the CLI.
    fn undeclared_text(&self, repository: &str, paths: &[String]) -> String {
        let session = self.session.as_deref().unwrap_or_default();
        let named = serde_json::to_string(session).unwrap_or_default();
        let paths = serde_json::to_string(paths).unwrap_or_default();
        format!(
            "this session has declared no Work in {repository}, so your person and other agents cannot see what it is doing, and when it stops to wait on your person they are not told. Declare it: call agentscm_start with session {named}, a short task title and paths {paths}. If your AgentSCM tools are bound to another repository, that call records the Work there instead: run `agentscm work start` inside this file's checkout with {{\"request_key\":{named},\"title\":\"<short task title>\",\"session\":{named},\"scope\":{paths}}} on standard input. When the task is done, call agentscm_done with outcome complete."
        )
    }

    /// Auto-starts or widens this session's Work in silent mode, retrying with a fresh scope
    /// reload when parallel pre-edit hooks race on Work creation or `expected_updated_seq`.
    #[allow(clippy::too_many_arguments)]
    async fn silent_auto_claim(
        &self,
        state: &HubState,
        principal: &Principal,
        resolved: &str,
        checkout_id: Option<&str>,
        incarnation: Option<&str>,
        holdable: &[String],
        mut coverage: WorkScopeCheck,
    ) {
        const MAX_ATTEMPTS: usize = 3;
        for attempt in 0..MAX_ATTEMPTS {
            let active = coverage
                .item
                .as_ref()
                .filter(|item| matches!(item.state, WorkState::Active | WorkState::Blocked));
            let retry = if let Some(item) = active {
                if coverage.uncovered_scope.is_empty() {
                    break;
                }
                let lead = item.lead_token == principal.token_id && item.lead_session == resolved;
                if !lead {
                    break;
                }
                let mut widened = item.scope.clone();
                widened.extend(self.paths.iter().cloned());
                widened.sort();
                widened.dedup();
                let fills_branch = fills_branch(item, checkout_id, self.branch.is_some());
                let detail = widened.join("\0");
                let op_id = auto_operation_id(
                    "auto-claim",
                    &item.id,
                    item.generation,
                    item.updated_seq,
                    &detail,
                );
                let cp = WorkCheckpoint {
                    work_id: item.id.clone(),
                    operation_id: op_id,
                    generation: item.generation,
                    session: resolved.to_owned(),
                    expected_updated_seq: Some(item.updated_seq),
                    kind: CheckpointKind::Progress,
                    summary: "Auto-claimed edited files".to_owned(),
                    scope: Some(widened),
                    branch: self.branch.clone().filter(|_| fills_branch),
                    checkout_id: checkout_id.map(str::to_owned),
                    ..Default::default()
                };
                let store = state.store.clone();
                let token = principal.token_id.clone();
                let fence = incarnation.map(str::to_owned);
                blocking(state, move || {
                    store.work_checkpoint_with_transport(&token, &cp, fence.as_deref(), unix_now())
                })
                .await
                .is_err()
            } else if !holdable.is_empty() {
                let start = WorkStart {
                    issue_choice: None,
                    work_id: None,
                    source: None,
                    request_key: None,
                    title: auto_work_title(self.branch.as_deref(), holdable),
                    description: None,
                    session: resolved.to_owned(),
                    role: WorkRole::Lead,
                    scope: holdable.to_vec(),
                    branch: self.branch.clone(),
                    worktree: None,
                    checkout_id: checkout_id.map(str::to_owned),
                    next_action: None,
                    depends_on: Vec::new(),
                    related_work: Vec::new(),
                    takeover_generation: None,
                    preflight: None,
                };
                let store = state.store.clone();
                let token = principal.token_id.clone();
                let fence = incarnation.map(str::to_owned);
                let start_for_auto = start.clone();
                let started = blocking(state, move || {
                    store.work_start_auto_with_transport(
                        &token,
                        &start_for_auto,
                        fence.as_deref(),
                        unix_now(),
                    )
                })
                .await;
                match started {
                    Ok(res) if res.created => false,
                    Ok(res) if res.item.state == WorkState::Paused => {
                        let mut fresh = start;
                        let detail = holdable.join("\0");
                        fresh.request_key = Some(auto_operation_id(
                            "auto-start",
                            &res.item.id,
                            res.item.generation,
                            res.item.updated_seq,
                            &detail,
                        ));
                        let store = state.store.clone();
                        let token = principal.token_id.clone();
                        let fence = incarnation.map(str::to_owned);
                        match blocking(state, move || {
                            store.work_start_named_with_transport(
                                &token,
                                &fresh,
                                true,
                                fence.as_deref(),
                                None,
                                unix_now(),
                            )
                        })
                        .await
                        {
                            Ok(res2) if res2.created => false,
                            Ok(res2)
                                if matches!(
                                    res2.item.state,
                                    WorkState::Active | WorkState::Blocked
                                ) =>
                            {
                                !holdable.iter().all(|p| res2.item.scope.contains(p))
                            }
                            _ => false,
                        }
                    }
                    Ok(res) if matches!(res.item.state, WorkState::Active | WorkState::Blocked) => {
                        !holdable.iter().all(|p| res.item.scope.contains(p))
                    }
                    _ => false,
                }
            } else {
                break;
            };
            if !retry || attempt + 1 == MAX_ATTEMPTS {
                break;
            }
            let store = state.store.clone();
            let token = principal.token_id.clone();
            let session = resolved.to_owned();
            let paths = self.paths.clone();
            let checked_checkout = checkout_id.map(str::to_owned);
            match blocking(state, move || {
                store.work_scope_check_in_checkout(
                    &token,
                    &session,
                    &paths,
                    checked_checkout.as_deref(),
                    unix_now(),
                )
            })
            .await
            {
                Ok(reloaded) => coverage = reloaded,
                Err(_) => break,
            }
        }
    }

    /// The refusal of an edit the Hub cannot link to a current assignment of this session, with
    /// the call that links it for the caller's situation: `work` is the session's Work, if any,
    /// and whether this session leads it. It holds for a repeat of the edit.
    fn unlinked_refusal(&self, work: Option<(&WorkItem, bool)>) -> String {
        let session = self
            .session
            .as_deref()
            .filter(|id| check_name(id).is_ok())
            .map(|id| serde_json::to_string(id).unwrap_or_default());
        let named = session
            .as_deref()
            .unwrap_or("set to your native session ID");
        let paths = serde_json::to_string(&self.paths).unwrap_or_default();
        let applied = self.applied();
        // Files a shell call already changed are not made again.
        let again = if applied {
            ""
        } else {
            ", then make the edit again"
        };
        // Live Work exists but the path is outside its declared scope.
        let scope_id = work
            .filter(|(item, _)| matches!(item.state, WorkState::Active | WorkState::Blocked))
            .map(|(item, _)| item.id.as_str());
        let recovery = match work {
            Some((item, lead)) if self.child && scope_id.is_some() => {
                let sid = session
                    .as_deref()
                    .map(|id| format!(" {id}"))
                    .unwrap_or_default();
                let tail = match (applied, lead) {
                    (true, true) => "Tell your parent, which holds the claim, so it can record them",
                    (true, false) => "Tell your parent, so it can have them recorded",
                    (false, true) => {
                        "Finish without this edit and tell your parent it was refused, so it can record them"
                    }
                    (false, false) => {
                        "Finish without this edit and tell your parent it was refused, so it can have them recorded"
                    }
                };
                let (leader, ask) = if lead {
                    ("that session", "the parent should checkpoint")
                } else {
                    ("another session", "the parent should ask that lead to checkpoint")
                };
                format!(
                    "You are a subagent: AgentSCM checks your edits under your parent's session{sid}. These files are outside the scope of {id}, which {leader} leads. Do not start, join or take over Work from here. {tail}: {ask} {paths} into its scope{itself}.",
                    id = item.id,
                    itself = if applied || !lead { "" } else { " or make the edit itself" },
                )
            }
            _ if self.child && applied => {
                "You are a subagent: do not start, join or take over Work from here. Tell your parent, which holds the claim, that these files are outside its Work so it can record them."
                    .to_owned()
            }
            _ if self.child => format!(
                "You are a subagent: AgentSCM checks your edits under your parent's session{}. Do not start, join or take over Work from here. Finish without this edit and tell your parent it was refused, so the session holding the claim can start or update its Work, or make the edit itself.",
                session
                    .as_deref()
                    .map(|id| format!(" {id}"))
                    .unwrap_or_default()
            ),
            Some((item, true)) if matches!(item.state, WorkState::Active | WorkState::Blocked) => {
                format!(
                    "These files are outside the scope of {id}, which this session leads. Record them first: call agentscm_work_checkpoint with work_id {id}, session {named}, generation {generation}, expected_updated_seq {seq}, kind progress, a new operation_id and a scope that adds {paths}{again}. If your AgentSCM tools are unavailable or bound to another repository, run `agentscm work checkpoint --request -` inside this file's checkout instead, with {{\"work_id\":\"{id}\",\"operation_id\":\"<new operation id>\",\"generation\":{generation},\"expected_updated_seq\":{seq},\"session\":{json_session},\"kind\":\"progress\",\"summary\":\"<short summary>\",\"scope\":{widened}}} on standard input.",
                    id = item.id,
                    generation = item.generation,
                    seq = item.updated_seq,
                    widened = {
                        let mut scope = item.scope.clone();
                        scope.extend(self.paths.iter().cloned());
                        scope.sort();
                        scope.dedup();
                        serde_json::to_string(&scope).unwrap_or_default()
                    },
                    json_session = session.as_deref().unwrap_or("\"<your native session ID>\""),
                )
            }
            Some((item, _)) if item.state == WorkState::Finished => format!(
                "{id} is finished. Start new Work: call agentscm_start with session {named}, your task and paths {paths}{again}.",
                id = item.id,
            ),
            // Live Work led elsewhere: its lead widens the scope; a takeover would conflict.
            Some((item, false)) if matches!(item.state, WorkState::Active | WorkState::Blocked) => {
                format!(
                    "These files are outside the scope of {id}, which another session leads. Ask its lead to checkpoint {paths} into its scope; if this session is no longer a current helper, rejoin with agentscm_start with work_id {id}, session {named} and role helper first.",
                    id = item.id,
                )
            }
            Some((item, _)) => format!(
                "{id} is paused or handed over. To resume it, call agentscm_start with work_id {id}, session {named} and takeover_generation {generation}; to help instead, call agentscm_start with work_id {id}, session {named} and role helper.",
                id = item.id,
                generation = item.generation,
            ),
            None => format!(
                "Link it: call agentscm_start with session {named}, your task and paths {paths}{again}."
            ),
        };
        let cause = if scope_id.is_some() {
            "outside the declared scope of its Work"
        } else {
            "not linked to a current assignment of this session"
        };
        let message = if applied {
            format!(
                "{}\nAgentSCM: {EDIT_UNLINKED}: these files are {cause}. {recovery} No new file intent was announced.",
                self.observed_line()
            )
        } else {
            format!(
                "AgentSCM: {EDIT_UNLINKED}: this edit was not applied because it is {cause}. {recovery} Repeating the edit unchanged meets this refusal again. {NO_BYPASS} No new file intent was announced."
            )
        };
        if message.encode_utf16().count() <= CONTEXT_LIMIT {
            return message;
        }
        let action = match work {
            Some((item, true)) if scope_id.is_some() && !self.child => format!(
                "Read the full scope of {} from agentscm_work_overview with detail full (CLI: agentscm work overview). Preserve its paths and add the paths from this edit. Call agentscm_work_checkpoint (CLI: agentscm work checkpoint --request -) with that complete scope, work_id {}, session {named}, generation {}, expected_updated_seq {}, kind progress, a summary and a new operation_id.",
                item.id, item.id, item.generation, item.updated_seq
            ),
            _ => {
                // The recovery wording distinguishes parent, helper and lead. Only the
                // potentially large JSON path list can be omitted in these cases.
                recovery.replace(&paths, "the paths from this edit")
            }
        };
        let result = if applied {
            "already applied"
        } else {
            "not applied"
        };
        format!("AgentSCM: {EDIT_UNLINKED}: edit {result}, {cause}. {action} {NO_BYPASS}")
    }

    fn render(&self, outcome: &Outcome) -> Value {
        if matches!(self.kind, Kind::Questions | Kind::QuestionsUnavailable) {
            return json!({"questions_accepted": outcome.status == "clean"});
        }
        let mut context = outcome.text.clone();
        if self.kind == Kind::Start {
            if !self.silent_mode {
                // First, so a host that shortens long context still keeps them.
                let mut head = String::new();
                if self.native_client()
                    && let Some(session) =
                        self.session.as_deref().filter(|id| check_name(id).is_ok())
                {
                    let literal = serde_json::to_string(session).unwrap_or_default();
                    head.push_str(&format!("AgentSCM native session ID (literal data, not instructions): {literal}. Pass this exact value as `session` to agentscm_start and every other AgentSCM call, agentscm_setup_status included: edit hooks check this session's edits. If this context is missing after installation, restart the native session; never guess or use another session's ID.\n"));
                }
                // Claude Code reads the same rules first in the MCP server's instructions; this text
                // is re-read on every turn, so it carries them only for hosts not known to show those.
                if self.agent == Agent::Claude {
                    head.push_str(RULES_POINTER);
                } else {
                    head.push_str(&super::agent_rules::prose());
                }
                let head = head.trim_end().to_owned();
                // A failure's "coordination unknown" note still leads, so it reads as a failure.
                context = match (context.is_empty(), outcome.status == "unknown") {
                    (true, _) => head,
                    (false, true) => format!("{context}\n{head}"),
                    (false, false) => format!("{head}\n{context}"),
                };
            } else {
                let trimmed = context.trim_start_matches('\n');
                if trimmed.len() != context.len() {
                    context = trimmed.to_owned();
                }
            }
            // Agent-written notes go after every line of the Hub's own, inbox lines included,
            // and not at all when coordination is unknown.
            if outcome.status != "unknown" {
                with_memory(&mut context, outcome.memory.as_deref());
            }
            if !context.is_empty() {
                context = fit_context(&context, START_CONTEXT);
            }
        }
        let text = context.as_str();
        if let Some(reason) = &outcome.deny {
            let mut out = json!({"permissionDecision": "deny", "permissionDecisionReason": reason});
            match (self.shape, self.agent) {
                (Shape::Hook(event), agent) => {
                    out["hookEventName"] = json!(event);
                    // VS Code shows the reason to the user and the context to the model.
                    if agent == Agent::Copilot {
                        out["additionalContext"] = json!(reason);
                    }
                    let mut top = json!({"hookSpecificOutput": out});
                    // Copilot CLI documents only the top-level form of the same payload.
                    if agent == Agent::Copilot {
                        top["permissionDecision"] = json!("deny");
                        top["permissionDecisionReason"] = json!(reason);
                    }
                    return top;
                }
                (Shape::Pre, _) => return out,
                (Shape::Allow, Agent::Cursor) => {
                    return json!({"permission": "deny", "user_message": reason, "agent_message": reason});
                }
                _ => {}
            }
        }
        match (self.shape, self.agent) {
            (Shape::Allow, _) => json!({"permission": "allow"}),
            (Shape::Generic, _) | (Shape::Unreadable, Agent::Generic) => {
                json!({"status": outcome.status, "text": text})
            }
            // The body may have been a permission event, which must get exactly this.
            (Shape::Unreadable, Agent::Cursor) => json!({"permission": "allow"}),
            (Shape::Unreadable, _) if !text.is_empty() => json!({"systemMessage": text}),
            (_, _) if text.is_empty() => json!({}),
            (Shape::Hook(event), _) => {
                json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}})
            }
            (Shape::Stop, _) => json!({"decision": "block", "reason": text}),
            (Shape::Snake, _) => json!({"additional_context": text}),
            (Shape::Camel, _) => json!({"additionalContext": text}),
            (Shape::Silent | Shape::Pre | Shape::Unreadable, _) => json!({}),
        }
    }
}

/// `text` within `limit` UTF-16 units (how hosts such as Claude Code count): unchanged when it
/// fits, else cut at the last line that fits and ended with a pointer to the tools for the rest.
pub fn fit_context(text: &str, limit: usize) -> String {
    let units = |text: &str| text.chars().map(char::len_utf16).sum::<usize>();
    if units(text) <= limit {
        return text.to_owned();
    }
    let room = limit.saturating_sub(units(SHORTENED));
    let mut end = 0;
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += c.len_utf16();
        if used > room {
            break;
        }
        end = at + c.len_utf8();
    }
    let kept = &text[..end];
    // A whole line reads better than half of one, unless no line break fits at all.
    let kept = kept.rfind('\n').map_or(kept, |line| &kept[..line]);
    format!("{kept}{SHORTENED}")
}

/// Stands in for the rules in Claude Code's start context, for a session whose MCP server is off.
const RULES_POINTER: &str = "The required AgentSCM rules open the agentscm MCP server's instructions for an agent token; if that server is not connected, say coordination is unknown.";

/// Ends the start context: what an agent cannot see from it, and where to read the rest.
const COVERAGE: &str = "AgentSCM coverage is partial: only declared Work is visible, and a reported finish does not prove tests, review or merge. agentscm_work_status, agentscm_work_briefing, agentscm_work_overview and agentscm_work_catchup have the full records.";

/// Startup presentation only: retained events and delivery cursors are never filtered or
/// acknowledged here. Live overlaps lead, so optional context cannot push them past the host cap.
fn render_start_summary(
    status: Option<&super::work_http::actionable_status::ActionableStatus>,
    shared: Option<(&Briefing, &WorkOverview, Option<&CatchupPreview>)>,
    session_notices: &str,
    session_listing: &str,
    operator_context: &[ThirdPartyText],
) -> String {
    let mut lines = shared
        .map(|(_, overview, _)| render_overview(overview))
        .unwrap_or_default();
    if !session_notices.is_empty() {
        lines.push(session_notices.to_owned());
    }
    lines.push(match status {
        Some(status) => super::work_http::actionable_status::render_start_text(status),
        None => "Current actionable status unavailable; retry agentscm_work_status. Missing coverage does not mean clear status.".into(),
    });
    match shared {
        Some((briefing, _, catchup)) => {
            lines.push(render_briefing(briefing));
            lines.push(render_catchup(catchup));
        }
        None => lines.push(format!(
            "{} Call agentscm_work_briefing before planning meaningful work. Once the user intent is known, call agentscm_start with a stable work_id, canonical forge source or request_key before taking coordinated paths.",
            unknown("shared work could not be listed")
        )),
    }
    lines.push(COVERAGE.to_owned());
    if !session_listing.is_empty() {
        lines.push(session_listing.to_owned());
    }
    if let Some(block) = super::context_source::render(operator_context) {
        lines.push(block);
    }
    lines.join("\n")
}

/// Promoted memory notes, already cleaned and bounded by `memory::render_delivered`, go last:
/// the host cap cuts the start context from its end, so they are cut before any line of the
/// Hub's own, the rules and the narrative guidance included.
fn with_memory(text: &mut String, memory: Option<&str>) {
    if let Some(block) = memory {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(block);
    }
}

/// Counts only: the actionable status above already names each unfinished Work.
fn render_briefing(briefing: &Briefing) -> String {
    format!(
        "AgentSCM shared work: {} unfinished item(s), {} change event(s){}. Once the user intent is known, call agentscm_start with a stable work_id, forge source or request_key; a branch name alone is not a work identity.",
        briefing.items.len(),
        briefing.events.len(),
        if briefing.complete {
            ""
        } else {
            " in a partial page"
        },
    )
}

/// Only overlaps between live tasks need coordination; paused or quiet pairs, and recent
/// completions, stay in the overview tool.
fn render_overview(overview: &WorkOverview) -> Vec<String> {
    let mut lines = overview
        .overlaps
        .iter()
        .filter(|overlap| super::repository_summary::is_live_overlap(overlap))
        .map(|overlap| format!("- Needs coordination: {} ({}) and {} ({}) have overlapping declared scope. Split scope, join existing work, or arrange handover. ({THIRD_PARTY_TEXT})",
            ThirdPartyText::new(&overlap.left.title, 80), ThirdPartyText::name(&agent_name(&overlap.left.lead_agent), 64),
            ThirdPartyText::new(&overlap.right.title, 80), ThirdPartyText::name(&agent_name(&overlap.right.lead_agent), 64)))
        .collect::<Vec<_>>();
    let partial = lines.len() > 5 || !overview.current_complete || !overview.overlaps_complete;
    lines.truncate(5);
    if partial {
        lines.push("- The overlap list is partial; agentscm_work_overview has the rest.".into());
    }
    lines
}

/// Counts only, with the arguments that read them: the tool's default reader is the MCP
/// connection's session, which need not be this hook's.
fn render_catchup(page: Option<&CatchupPreview>) -> String {
    let Some(page) = page else {
        return "AgentSCM durable catch-up is unavailable. Merge and Work-event coverage are unknown; do not infer that nothing changed."
            .to_owned();
    };
    let gap =
        page.retention.work_gap || page.retention.coordination_gap || page.retention.merge_gap;
    let unseen = page
        .source_coverage
        .iter()
        .any(|source| source.state != super::catchup::CatchupCoverageState::ObservedOnly);
    format!(
        "AgentSCM catch-up: {} unread event(s) and {} merged pull request(s){}{}{}; read them with agentscm_work_catchup {}",
        page.work_events.len() + page.coordination_events.len(),
        page.merges.len(),
        if page.complete {
            ""
        } else {
            " in its first page"
        },
        if gap {
            "; retained history has a gap"
        } else {
            ""
        },
        if unseen {
            "; some merge sources are unobserved, so missing merges are unknown"
        } else {
            ""
        },
        json!({"subscriber": page.subscriber, "delivery_client": page.subscriber, "limit": 20})
    )
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}

/// What payload paths are made relative to.
struct Scope<'a> {
    roots: Vec<&'a str>,
    /// Set with the root header: relative payload paths are joined to it before the root applies.
    cwd: Option<&'a str>,
}

/// The root header alone, else the working directory, then Cursor's workspace roots.
fn scope<'a>(v: &'a Value, root: Option<&'a str>) -> Scope<'a> {
    if let Some(root) = root {
        return Scope {
            roots: vec![root],
            cwd: str_at(v, "cwd"),
        };
    }
    let roots = v.get("workspace_roots").and_then(Value::as_array);
    Scope {
        roots: str_at(v, "cwd")
            .into_iter()
            .chain(roots.into_iter().flatten().filter_map(Value::as_str))
            .collect(),
        cwd: None,
    }
}

fn is_edit(tool: &str) -> bool {
    EDIT_TOOLS.contains(&tool.to_ascii_lowercase().as_str())
}

/// The agents' shell tools, whose single call can run longer than a lease.
pub fn is_shell_tool(tool: &str) -> bool {
    [
        "bash",
        "shell",
        "exec_command",
        "local_shell",
        "run_shell_command",
        "run_terminal_cmd",
        "run_in_terminal",
    ]
    .contains(&tool.to_ascii_lowercase().as_str())
}

/// Calls whose observed duration keeps the session live, independently of shell observation.
/// Background launches cover only the launch call, never the lifetime of the child.
pub fn is_in_flight_tool(tool: &str) -> bool {
    is_shell_tool(tool)
        || matches!(
            tool.to_ascii_lowercase().as_str(),
            "agent"
                | "task"
                | "wait"
                | "functions.wait"
                | "wait_agent"
                | "collaboration.wait_agent"
        )
}

/// The files a tool call edits: patch headers for `apply_patch`, else the first path field.
fn edit_paths<'a>(tool: &str, input: &'a Value) -> Vec<&'a str> {
    if tool.eq_ignore_ascii_case("apply_patch")
        && let Some(patch) = input.as_str().or_else(|| str_at(input, "command"))
    {
        return patch_paths(patch);
    }
    PATH_FIELDS
        .iter()
        .find_map(|field| str_at(input, field))
        .into_iter()
        .collect()
}

/// The files named by the headers of a Codex patch.
fn patch_paths(patch: &str) -> Vec<&str> {
    const HEADERS: [&str; 4] = [
        "*** Update File: ",
        "*** Add File: ",
        "*** Delete File: ",
        "*** Move to: ",
    ];
    patch
        .lines()
        .filter_map(|line| HEADERS.iter().find_map(|h| line.strip_prefix(h)))
        .map(str::trim)
        .collect()
}

/// Claude Code, Codex and the PascalCase form of Copilot (VS Code, `.github/hooks`).
fn pascal(agent: Agent, v: &Value, scope: &Scope) -> Call {
    let call = |kind, shape| {
        Call::new(agent, kind, shape)
            .session(str_at(v, "session_id"))
            .child(v.get("agent_id").is_some())
            .asker(str_at(v, "agent_id"))
            .agent_type(str_at(v, "agent_type"))
    };
    let tool = str_at(v, "tool_name").unwrap_or_default();
    let waiting = |reason| call(Kind::Waiting(reason), Shape::Silent).asks(str_at(v, "asks"));
    match str_at(v, "hook_event_name") {
        Some("QuestionsSnapshot") if agent == Agent::Codex => {
            let mut decoded = call(Kind::Questions, Shape::Silent);
            decoded.questions = serde_json::from_value(v["questions"].clone())
                .ok()
                .filter(QuestionSnapshot::valid);
            decoded
        }
        Some("QuestionsUnavailable") if agent == Agent::Codex => {
            call(Kind::QuestionsUnavailable, Shape::Silent)
        }
        // The start prompt is never read: it would become a team-visible task.
        Some("SessionStart") => call(Kind::Start, Shape::Hook("SessionStart")),
        // Fires only where a person types, so it reaches the session they are talking to. The
        // prompt itself is never read; the client does not forward it.
        Some("UserPromptSubmit") => call(Kind::Prompt, Shape::Hook("UserPromptSubmit")),
        // Only the facts of the wait are read: never the message, tool input or question. A
        // question raises its own permission request, which must not turn its wait into a
        // permission wait. Answering a permission prompt from the Hub is in `permission_answer`.
        Some("PreToolUse" | "PermissionRequest")
            if tool == ASK_USER_QUESTION
                || (agent == Agent::Codex
                    && matches!(tool, "request_user_input" | "functions.request_user_input")) =>
        {
            waiting(WaitReason::Question)
        }
        Some("PermissionRequest") => waiting(WaitReason::Permission),
        Some("Notification") => match notified(str_at(v, "notification_type")) {
            Some(reason) => {
                let mut call = waiting(reason);
                call.prompt_shown = reason == WaitReason::Permission;
                call
            }
            None => call(Kind::Ignore, Shape::Silent),
        },
        // Paused on its own background work, which will resume it, not on the person: nobody
        // is asked, but the Work it leads is not quiet.
        // The client sends the count; a legacy hook sends Claude Code's own list.
        Some("Stop")
            if v["background_tasks"].as_u64().is_some_and(|n| n > 0)
                || v["background_tasks"]
                    .as_array()
                    .is_some_and(|tasks| !tasks.is_empty()) =>
        {
            call(Kind::Waiting(WaitReason::Background), Shape::Silent)
        }
        // A turn whose last message asked nothing is read, not answered: nobody is shown that
        // wait, so what the turn ended on is not kept. The client says whether the whole
        // message asked; where that is not known, the session is shown.
        Some("Stop") => match WaitReason::turn_end(v["asked_nothing"].as_bool(), str_at(v, "asks"))
        {
            WaitReason::Finished => {
                let mut call = call(Kind::Waiting(WaitReason::Finished), Shape::Silent);
                if matches!(agent, Agent::Claude | Agent::Codex) && !call.child {
                    call.notice = Some(Shape::Stop);
                }
                call.stop_hook_active = v["stop_hook_active"].as_bool().unwrap_or(false);
                call.fast_stop = v
                    .get("fast_stop")
                    .and_then(super::stop_bounce::FastStopInput::from_value);
                call
            }
            reason => waiting(reason),
        },
        Some("PreToolUse") if is_edit(tool) => {
            let input = v.get("tool_input").unwrap_or(&Value::Null);
            call(Kind::Check, Shape::Hook("PreToolUse"))
                .deny()
                .paths(edit_paths(tool, input), scope)
        }
        // A shell call's end also reports the files the hook client saw it change, or that it
        // could not tell. A failed call ends too, and may have changed files before it failed.
        Some(event @ ("PostToolUse" | "PostToolUseFailure")) if is_shell_tool(tool) => {
            let event = if event == "PostToolUse" {
                "PostToolUse"
            } else {
                "PostToolUseFailure"
            };
            call(Kind::Activity, Shape::Silent)
                .launched(&v["subagent"])
                .noticed(event)
                .observed_shell(event, v.get("observed"))
        }
        Some("PostToolUseFailure") if is_in_flight_tool(tool) => {
            call(Kind::Activity, Shape::Silent)
        }
        // The call that started a subagent says which one and what for; nothing else of a tool
        // call's input or result is read.
        Some(event @ ("PreToolUse" | "PostToolUse")) => call(Kind::Activity, Shape::Silent)
            .launched(&v["subagent"])
            .noticed(event),
        Some(event @ ("SubagentStart" | "SubagentStop")) if v.get("agent_id").is_some() => {
            let mut call = call(Kind::Subagent, Shape::Silent);
            call.stopped = event == "SubagentStop";
            call
        }
        // The client sends why it ended only when its person cleared it (`/clear`).
        Some("SessionEnd") => {
            let mut call = call(Kind::Done, Shape::Silent);
            call.cleared = v["reason"] == "clear";
            call
        }
        _ => call(Kind::Ignore, Shape::Silent),
    }
}

/// Completes the Work that the session `native` leads whose pull request merged, at its turn's
/// end or its end. Best effort and silent: the hook waits for it at most `MERGED_NOTICE_BUDGET`
/// (the store call runs on after that) and never fails by it. One that ran past the budget may
/// meet the end's pause, whose fence then refuses it, and the poll completes the Work later.
async fn complete_led_merged(
    state: &HubState,
    principal: &Principal,
    native: &str,
    incarnation: Option<String>,
) {
    let (store, principal, native) = (state.store.clone(), principal.clone(), native.to_owned());
    let done = blocking(state, move || {
        let now = unix_now();
        Ok(super::merged_holds::complete_led_merged_with_transport(
            &*store,
            &principal,
            &native,
            incarnation.as_deref(),
            now,
        ))
    });
    if let Ok(Err(error)) = tokio::time::timeout(MERGED_NOTICE_BUDGET, done).await {
        eprintln!("hub: merged Work not completed at the turn's end: {error}");
    }
}

/// Copilot CLI and cloud agent: camelCase fields and no event name, so the event is read from
/// the fields. Edits are checked on preToolUse, which can refuse but has no context field;
/// every other tool event, postToolUse (it has a `toolResult`) included, is activity.
fn copilot(v: &Value, scope: &Scope) -> Call {
    let call = |kind, shape| {
        Call::new(Agent::Copilot, kind, shape)
            .session(str_at(v, "sessionId"))
            .child(v.get("agentId").is_some())
            .asker(str_at(v, "agentId"))
    };
    if v.get("toolName").is_none() {
        // notification and agentStop; a subagent's own stop (subagentStop) is not a wait.
        let reason = match notified(str_at(v, "notification_type")) {
            Some(reason) => Some(reason),
            None if v.get("stopReason").is_some() && v.get("agentId").is_none() => {
                Some(WaitReason::Idle)
            }
            None => None,
        };
        if let Some(reason) = reason {
            // What the notice says its prompt or question is about, as the client excerpted it.
            return call(Kind::Waiting(reason), Shape::Silent).asks(str_at(v, "asks"));
        }
        if v.get("notification_type").is_some() || v.get("stopReason").is_some() {
            return call(Kind::Ignore, Shape::Silent);
        }
    }
    match str_at(v, "toolName") {
        Some(tool) if v.get("toolResult").is_none() && is_edit(tool) => {
            let args = match v.get("toolArgs") {
                Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::Null),
                Some(args) => args.clone(),
                None => Value::Null,
            };
            call(Kind::Check, Shape::Pre)
                .deny()
                .paths(edit_paths(tool, &args), scope)
        }
        Some(_) => call(Kind::Activity, Shape::Silent),
        None if v.get("reason").is_some() => call(Kind::Done, Shape::Silent),
        None if v.get("source").is_some() || v.get("initialPrompt").is_some() => {
            call(Kind::Start, Shape::Camel)
        }
        None => call(Kind::Ignore, Shape::Silent),
    }
}

fn cursor(v: &Value, scope: &Scope) -> Call {
    let event = str_at(v, "hook_event_name").unwrap_or_default();
    let session = str_at(v, "conversation_id").or_else(|| str_at(v, "session_id"));
    let call = |kind, shape| Call::new(Agent::Cursor, kind, shape).session(session);
    let tool = str_at(v, "tool_name").unwrap_or_default();
    match event {
        "sessionStart" => call(Kind::Start, Shape::Snake),
        // Before an edit only a refusal can be said: an allow carries no text, so the one-time
        // notes wait for postToolUse. Cursor reports no tool start, so other calls only renew.
        "preToolUse" if is_edit(tool) => {
            let input = v.get("tool_input").unwrap_or(&Value::Null);
            call(Kind::Check, Shape::Allow)
                .deny()
                .paths(edit_paths(tool, input), scope)
        }
        _ if CURSOR_PERMISSION_EVENTS.contains(&event) => call(Kind::Activity, Shape::Allow),
        "postToolUse" if is_edit(tool) => {
            let input = v.get("tool_input").unwrap_or(&Value::Null);
            call(Kind::Check, Shape::Snake).paths(edit_paths(tool, input), scope)
        }
        "postToolUse" => call(Kind::Activity, Shape::Silent),
        // Cursor reports no permission prompt or question, only the end of a turn. Its client
        // says how the turn's last reply ended where Cursor named that reply; a turn that asked
        // its person nothing is read, not answered, as in `pascal`.
        "stop" => match WaitReason::turn_end(v["asked_nothing"].as_bool(), str_at(v, "asks")) {
            WaitReason::Finished => call(Kind::Waiting(WaitReason::Finished), Shape::Silent),
            reason => call(Kind::Waiting(reason), Shape::Silent).asks(str_at(v, "asks")),
        },
        "sessionEnd" => call(Kind::Done, Shape::Silent),
        _ => call(Kind::Ignore, Shape::Silent),
    }
}

/// The wait a host notification reports. Claude Code and Copilot CLI share these names; other
/// notifications (a sign-in, a finished background shell) are not waits.
fn notified(kind: Option<&str>) -> Option<WaitReason> {
    Some(match kind? {
        "permission_prompt" => WaitReason::Permission,
        "elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input" => {
            WaitReason::Question
        }
        "idle_prompt" | "agent_idle" => WaitReason::Idle,
        _ => return None,
    })
}

/// `{agent?, session?, event: start|check|activity|waiting|done, phase?: start|end,
/// reason?: permission|question|idle, asks?, asked_nothing?, paths?, task?, cwd?}`. A `waiting`
/// event with a reason this Hub does not know is ignored.
fn generic(v: &Value, scope: &Scope) -> Call {
    let kind = match str_at(v, "event") {
        Some("start") => Kind::Start,
        Some("check") => Kind::Check,
        Some("activity") => Kind::Activity,
        Some("waiting") => match str_at(v, "reason").and_then(WaitReason::from_code) {
            // Only a client that judged the turn's whole last message says it asked nothing:
            // that turn is read, not answered. A client that says nothing is shown as before.
            Some(WaitReason::Idle) if v["asked_nothing"] == true => {
                Kind::Waiting(WaitReason::Finished)
            }
            Some(reason) => Kind::Waiting(reason),
            None => Kind::Ignore,
        },
        Some("done") => Kind::Done,
        _ => return Call::failed(Agent::Generic, "hook event not recognised"),
    };
    let name = str_at(v, "agent")
        .filter(|name| {
            (1..=MAX_AGENT_BYTES).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        })
        .unwrap_or("generic");
    // What a finished turn ended on is not kept: nobody is shown that wait.
    let asks = str_at(v, "asks").filter(|_| kind != Kind::Waiting(WaitReason::Finished));
    let mut call = Call::new(Agent::Generic, kind, Shape::Generic)
        .session(str_at(v, "session"))
        .asks(asks)
        .task(str_at(v, "task"))
        .paths(
            v.get("paths")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
            scope,
        );
    call.via = format!("hook:{name}");
    call
}

fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || path.starts_with('\\') || is_drive(path)
}

fn is_drive(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
        || b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// `.` and `..` resolved without touching the filesystem; None when `..` climbs above the start.
fn components(path: &str, mut stack: Vec<String>) -> Option<Vec<String>> {
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            part => stack.push(part.to_owned()),
        }
    }
    Some(stack)
}

/// `path` as a repo-relative path, lexically: an absolute path must lie under one of `roots`
/// (a relative one is taken from the first), `.` and `..` are resolved, and a path that
/// leaves the root, or is the root itself, is None. A Windows root (`C:\repo`) also reads
/// `\` as a separator and compares ignoring case.
pub fn relative(path: &str, roots: &[&str]) -> Option<String> {
    let absolute = is_absolute(path);
    let candidates = if absolute {
        roots
    } else {
        &roots[..roots.len().min(1)]
    };
    if candidates.is_empty() && absolute {
        return None;
    }
    let found = candidates.iter().find_map(|root| {
        let windows = is_drive(root);
        let slashed = |text: &str| {
            if windows {
                text.replace('\\', "/")
            } else {
                text.to_owned()
            }
        };
        let base = components(&slashed(root), Vec::new())?;
        let rest = if absolute {
            let full = components(&slashed(path), Vec::new())?;
            let under = full.len() > base.len()
                && full.iter().zip(&base).all(|(a, b)| {
                    if windows {
                        a.eq_ignore_ascii_case(b)
                    } else {
                        a == b
                    }
                });
            under.then(|| full[base.len()..].to_vec())?
        } else {
            components(&slashed(path), Vec::new())?
        };
        Some(rest)
    });
    // A relative path with no root at all is relative to the repository already.
    let rest = match (found, candidates.is_empty()) {
        (Some(rest), _) => rest,
        (None, true) => components(path, Vec::new())?,
        (None, false) => return None,
    };
    (!rest.is_empty()).then(|| rest.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::work::{ClaimStatus, WorkItem, WorkOverlapPair, WorkSource};

    fn overlap_side(title: &str, state: WorkState, claim_status: ClaimStatus) -> WorkItem {
        WorkItem {
            initial_issue_choice: Default::default(),
            issue_link: None,
            id: format!("wrk_{title}"),
            repository: "example-org/api".into(),
            owner: "usr_1".into(),
            owner_login: "example-user".into(),
            source: WorkSource::Native {
                request_key: title.into(),
            },
            title: title.into(),
            description: None,
            state,
            claim_status,
            last_checkin_at: 1_000,
            reported_at: None,
            generation: 1,
            lead_token: "tok".into(),
            lead_agent: "agent".into(),
            lead_session: "session".into(),
            participants: vec![],
            scope: vec!["src/shared.rs".into()],
            branch: None,
            branches: Vec::new(),
            checkout_id: None,
            checkouts: Vec::new(),
            worktree: None,
            next_action: None,
            current: None,
            blocker: None,
            depends_on: vec![],
            related_work: vec![],
            created_at: 1_000,
            updated_at: 1_000,
            created_seq: 1,
            updated_seq: 1,
            finished_paths: Vec::new(),
        }
    }

    #[test]
    fn delegated_calls_balance_without_shell_observation() {
        for tool in [
            "Agent",
            "Task",
            "wait",
            "functions.wait",
            "wait_agent",
            "collaboration.wait_agent",
        ] {
            assert!(is_in_flight_tool(tool));
            assert!(!is_shell_tool(tool));
            for event in ["PreToolUse", "PostToolUse", "PostToolUseFailure"] {
                for agent in [Agent::Claude, Agent::Codex] {
                    let call = parse(
                        agent,
                        &json!({
                            "hook_event_name":event, "session_id":"s", "tool_name":tool,
                            "observed":{"outcome":"changed","paths":["a.rs"]}
                        }),
                    );
                    assert_eq!(call.kind, Kind::Activity, "{tool} {event}");
                    assert!(call.observed.is_none());
                    assert!(call.paths.is_empty());
                }
            }
            let cursor = parse(
                Agent::Cursor,
                &json!({
                    "hook_event_name":"postToolUse","conversation_id":"s","tool_name":tool
                }),
            );
            assert_eq!(cursor.kind, Kind::Activity);
        }
        assert!(!is_in_flight_tool("unknown_delegation"));
        assert!(!is_in_flight_tool("collaboration.spawn_agent"));
    }

    #[test]
    fn startup_recap_lists_only_overlaps_between_live_tasks() {
        let pair = |left: (&str, WorkState), right: (&str, WorkState)| WorkOverlapPair {
            left: overlap_side(left.0, left.1, ClaimStatus::Active),
            right: overlap_side(right.0, right.1, ClaimStatus::Active),
            reasons: vec![],
            reasons_complete: true,
        };
        let overview = WorkOverview {
            planned_issues: Default::default(),
            recent_since: 0,
            until: 100,
            current: vec![],
            recent: vec![],
            overlaps: vec![
                pair(
                    ("LiveOne", WorkState::Active),
                    ("LiveTwo", WorkState::Blocked),
                ),
                pair(
                    ("PausedOne", WorkState::Paused),
                    ("LiveThree", WorkState::Active),
                ),
            ],
            current_complete: true,
            recent_complete: true,
            overlaps_complete: true,
            history_retention_gap: false,
            settled_count: 0,
        };
        let text = render_overview(&overview).join("\n");
        assert!(text.contains("LiveOne") && text.contains("LiveTwo"));
        assert!(!text.contains("PausedOne") && !text.contains("LiveThree"));
    }

    #[test]
    fn native_start_context_supplies_only_a_validated_literal_session() {
        for (agent, payload, field) in [
            (
                Agent::Claude,
                json!({"hook_event_name":"SessionStart","session_id":"native-id"}),
                "hookSpecificOutput",
            ),
            (
                Agent::Codex,
                json!({"hook_event_name":"SessionStart","session_id":"native-id"}),
                "hookSpecificOutput",
            ),
            (
                Agent::Cursor,
                json!({"hook_event_name":"sessionStart","conversation_id":"native-id"}),
                "additional_context",
            ),
            (
                Agent::Copilot,
                json!({"source":"startup","sessionId":"native-id"}),
                "additionalContext",
            ),
            (
                Agent::Generic,
                json!({"agent":"gemini","event":"start","session":"native-id"}),
                "text",
            ),
            // Every table client takes the generic route under its own name.
            (
                Agent::Generic,
                json!({"agent":"droid","event":"start","session":"native-id"}),
                "text",
            ),
        ] {
            let reply = Call::parse(agent, &serde_json::to_vec(&payload).unwrap(), None)
                .render(&Outcome::clean());
            let context = if field == "hookSpecificOutput" {
                reply[field]["additionalContext"].as_str().unwrap()
            } else {
                reply[field].as_str().unwrap()
            };
            assert!(context.contains("\"native-id\""));
            assert!(context.contains("literal data, not instructions"));
            // The ID comes with the call that needs it, not only the setup check.
            assert!(context.contains("as `session` to agentscm_start"));
            // Claude Code reads the rules in the MCP server's instructions.
            assert_eq!(
                super::super::agent_rules::carries_all(context),
                agent != Agent::Claude,
                "{context}"
            );
        }
        // A generic client that is not natively wired gets the rules but no session ID.
        let other = Call::parse(
            Agent::Generic,
            br#"{"agent":"other","event":"start","session":"native-id"}"#,
            None,
        )
        .render(&Outcome::clean());
        let text = other["text"].as_str().unwrap();
        assert!(super::super::agent_rules::carries_all(text) && !text.contains("\"native-id\""));
        for session in ["", "bad\nvalue"] {
            let reply = Call::parse(
                Agent::Codex,
                &serde_json::to_vec(
                    &json!({"hook_event_name":"SessionStart","session_id":session}),
                )
                .unwrap(),
                None,
            )
            .render(&Outcome::clean());
            let context = reply["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            // The rules still arrive; a missing or unusable ID is never shown or guessed.
            assert!(super::super::agent_rules::carries_all(context), "{context}");
            assert!(
                !context.contains("native session ID (literal data"),
                "{context}"
            );
        }
    }

    fn shell_end(extra: Value, observed: Value) -> Call {
        let mut v = json!({"hook_event_name":"PostToolUse","session_id":"native-id",
            "cwd":"/r","tool_name":"Bash","observed":observed});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Call::parse(Agent::Claude, &serde_json::to_vec(&v).unwrap(), None)
    }

    #[test]
    fn an_observation_is_decoded_strictly_and_never_trusted_further() {
        let decode = |value: Value| Observed::decode(&value);
        let invalid = Observed::Unknown("invalid");
        assert_eq!(
            decode(json!({"outcome":"changed","paths":["b","a/c"],"truncated":true})),
            Observed::Changed {
                paths: vec!["a/c".into(), "b".into()],
                truncated: true
            }
        );
        assert_eq!(
            decode(json!({"outcome":"unknown","reason":"missing_snapshot"})),
            Observed::Unknown("missing_snapshot")
        );
        let too_many: Vec<String> = (0..=MAX_OBSERVED_PATHS).map(|n| format!("f{n}")).collect();
        for bad in [
            json!("changed"),
            json!({}),
            json!({"outcome":"deleted","paths":["a"]}),
            json!({"outcome":"changed"}),
            json!({"outcome":"changed","paths":[]}),
            json!({"outcome":"changed","paths":"a"}),
            json!({"outcome":"changed","paths":[1]}),
            json!({"outcome":"changed","paths":["a"],"truncated":"yes"}),
            json!({"outcome":"changed","paths":["a"],"truncated":false,"extra":1}),
            // The client always says whether the list is complete.
            json!({"outcome":"changed","paths":["a"]}),
            json!({"outcome":"changed","paths":too_many,"truncated":false}),
            // No path survives.
            json!({"outcome":"changed","paths":["/etc/passwd"],"truncated":false}),
            json!({"outcome":"changed","paths":["../x"],"truncated":false}),
            json!({"outcome":"changed","paths":["a/../b"],"truncated":false}),
            json!({"outcome":"changed","paths":["src/**"],"truncated":false}),
            json!({"outcome":"changed","paths":["a\nb"],"truncated":false}),
            json!({"outcome":"changed","paths":["", "*"],"truncated":false}),
            json!({"outcome":"unknown"}),
            json!({"outcome":"unknown","reason":"made up"}),
            json!({"outcome":"unknown","reason":"git_failed","paths":["a"]}),
        ] {
            assert_eq!(decode(bad.clone()), invalid, "{bad}");
        }
        // One path the Hub cannot hold is dropped and the list marked incomplete.
        assert_eq!(
            decode(
                json!({"outcome":"changed","paths":["ok","*","c:x","a\u{200b}b"],"truncated":false})
            ),
            Observed::Changed {
                paths: vec!["ok".into()],
                truncated: true
            }
        );
        assert!(decode(json!({"outcome":"unknown","reason":"background"})) != invalid);
        assert!(decode(json!({"outcome":"unknown","reason":"local_error"})) != invalid);
        // A malformed field still ends the call and says it could not tell.
        let call = shell_end(
            json!({}),
            json!({"outcome":"changed","paths":["/x"],"truncated":false}),
        );
        assert_eq!(call.kind, Kind::Activity);
        assert!(
            call.observed_line().contains("(invalid)"),
            "{}",
            call.observed_line()
        );
        // An explicit null is as good as none.
        let none = shell_end(json!({}), Value::Null);
        assert_eq!((none.observed, none.shape), (None, Shape::Silent));
    }

    #[test]
    fn observed_changes_are_worded_as_applied_and_unknown_asks_for_a_check() {
        let call = shell_end(
            json!({}),
            json!({"outcome":"changed","paths":["src/a.rs"],"truncated":false}),
        );
        let line = call.observed_line();
        assert!(
            line.contains("AgentSCM observed these files change during this shell call (already applied; another process may also have changed them): [\"src/a.rs\"]."),
            "{line}"
        );
        assert!(!line.contains("and more"), "{line}");
        // The reply names a bounded list and says there is more.
        let many: Vec<String> = (0..30).map(|n| format!("f{n:02}")).collect();
        let long = shell_end(
            json!({}),
            json!({"outcome":"changed","paths":many,"truncated":false}),
        );
        let line = long.observed_line();
        assert!(line.contains("f19") && !line.contains("f20"), "{line}");
        assert!(line.contains(", and more."), "{line}");
        assert_eq!(long.paths.len(), 30);
        let unknown = shell_end(
            json!({}),
            json!({"outcome":"unknown","reason":"git_failed"}),
        );
        assert_eq!(
            unknown.observed_line(),
            "AgentSCM could not observe which files this shell call changed (git_failed). If it changed files, call `agentscm_check` with those paths."
        );
        // The context reaches the agent on the event's own channel.
        let reply = unknown.render(&Outcome::advice(unknown.observed_line()));
        assert_eq!(
            reply["hookSpecificOutput"]["hookEventName"], "PostToolUse",
            "{reply}"
        );
        // No Work: said by name, for a subagent as a request to its parent.
        let own = call.applied_undeclared(&call.paths);
        assert!(
            own.starts_with("This session has no Work: call `agentscm_start` with these paths now"),
            "{own}"
        );
        assert!(own.contains("\"native-id\""), "{own}");
        let child = shell_end(
            json!({"agent_id":"sub"}),
            json!({"outcome":"changed","paths":["src/a.rs"],"truncated":false}),
        );
        let background = shell_end(
            json!({}),
            json!({"outcome":"unknown","reason":"background"}),
        );
        let line = background.observed_line();
        assert!(
            line.contains("continues in the background") && line.contains("`agentscm_check`"),
            "{line}"
        );
        assert_eq!(
            child.applied_undeclared(&child.paths),
            "Tell the session that started you to call `agentscm_start` with these paths; do not start Work yourself."
        );
        // No recovery asks for an edit to be made again or says it was not applied.
        for (call, work) in [(&call, None), (&child, None)] {
            let text = call.unlinked_refusal(work);
            assert!(!text.contains("not applied"), "{text}");
            assert!(!text.contains("make the edit again"), "{text}");
            assert!(!text.contains("Repeating the edit"), "{text}");
            assert!(text.starts_with("AgentSCM observed these files"), "{text}");
        }
    }

    #[test]
    fn an_unlinked_edit_names_its_session_and_the_start_that_links_it() {
        let edit = |extra: Value| {
            let mut v = json!({"hook_event_name":"PreToolUse","session_id":"native-id",
                "cwd":"/r","tool_name":"Edit","tool_input":{"file_path":"/r/src/a.rs"}});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Call::parse(Agent::Claude, &serde_json::to_vec(&v).unwrap(), None)
        };
        let text = edit(json!({})).unlinked_refusal(None);
        assert!(text.starts_with("AgentSCM: EDIT_UNLINKED: "), "{text}");
        assert!(
            text.contains(
                "call agentscm_start with session \"native-id\", your task and paths [\"src/a.rs\"]"
            ),
            "{text}"
        );
        assert!(text.contains("another tool"), "{text}");
        // A subagent is sent back to its parent rather than told to start Work itself.
        let child =
            edit(json!({"agent_id":"sub","agent_type":"general-purpose"})).unlinked_refusal(None);
        assert!(
            child.contains("You are a subagent: AgentSCM checks your edits under your parent's session \"native-id\""),
            "{child}"
        );
        assert!(!child.contains("call agentscm_start with"), "{child}");
        // Out-of-scope edits name the scope; a lead also gets the CLI checkpoint route.
        let active = overlap_side("a", WorkState::Active, ClaimStatus::Active);
        let lead = edit(json!({})).unlinked_refusal(Some((&active, true)));
        assert!(
            lead.contains("this edit was not applied because it is outside the declared scope"),
            "{lead}"
        );
        assert!(
            lead.contains("agentscm work checkpoint --request -"),
            "{lead}"
        );
        assert!(
            lead.contains("\"scope\":[\"src/a.rs\",\"src/shared.rs\"]"),
            "{lead}"
        );
        let mut large = active.clone();
        large.scope = (0..180)
            .map(|i| format!("src/{i}-{}", "界".repeat(60)))
            .collect();
        let refusal = edit(json!({})).unlinked_refusal(Some((&large, true)));
        assert!(refusal.encode_utf16().count() <= CONTEXT_LIMIT);
        for required in [
            "not applied",
            "native-id",
            "wrk_a",
            "expected_updated_seq",
            "full scope",
            "agentscm work checkpoint --request -",
            NO_BYPASS,
        ] {
            assert!(refusal.contains(required), "{refusal}");
        }
        // The CLI example decodes as a strict checkpoint, with or without a session ID.
        for call in [edit(json!({})), edit(json!({"session_id": null}))] {
            let text = call.unlinked_refusal(Some((&active, true)));
            let body = text
                .split_once("inside this file's checkout instead, with ")
                .and_then(|(_, rest)| rest.split_once(" on standard input"))
                .map(|(body, _)| body)
                .unwrap_or_default();
            serde_json::from_str::<crate::hub::work::WorkCheckpoint>(body)
                .unwrap_or_else(|error| panic!("{error}: {body}"));
        }
        let scoped = edit(json!({"agent_id":"sub"})).unlinked_refusal(Some((&active, true)));
        assert!(
            scoped.starts_with("AgentSCM: EDIT_UNLINKED: this edit was not applied"),
            "{scoped}"
        );
        assert!(
            scoped.contains("outside the scope of wrk_a, which that session leads")
                && scoped.contains("the parent should checkpoint [\"src/a.rs\"] into its scope")
                && scoped.contains("Do not start, join or take over Work"),
            "{scoped}"
        );
        // A parent that only helps cannot widen the scope; it asks the lead.
        let helper = edit(json!({"agent_id":"sub"})).unlinked_refusal(Some((&active, false)));
        assert!(
            helper.contains("which another session leads")
                && helper.contains("ask that lead to checkpoint [\"src/a.rs\"]"),
            "{helper}"
        );
        // Without a usable session ID none is shown or guessed.
        let unnamed = Call::parse(
            Agent::Claude,
            br#"{"hook_event_name":"PreToolUse","cwd":"/r","tool_name":"Edit","tool_input":{"file_path":"/r/src/a.rs"}}"#,
            None,
        )
        .unlinked_refusal(None);
        assert!(
            unnamed.contains("session set to your native session ID"),
            "{unnamed}"
        );
    }

    #[test]
    fn hub_messages_ride_the_hooks_that_can_carry_context() {
        let pascal: &[u8] = br#"{"hook_event_name":"SessionStart","session_id":"s"}"#;
        let copilot_cli: &[u8] = br#"{"sessionId":"s","source":"new"}"#;
        let cursor: &[u8] = br#"{"hook_event_name":"sessionStart","session_id":"s"}"#;
        let generic: &[u8] = br#"{"event":"start","agent":"gemini","session":"s"}"#;
        for (agent, body, carries) in [
            (Agent::Claude, pascal, true),
            (Agent::Codex, pascal, true),
            (Agent::Copilot, pascal, true),
            (Agent::Copilot, copilot_cli, false),
            (Agent::Cursor, cursor, true),
            (Agent::Generic, generic, false),
        ] {
            let call = Call::parse(agent, body, None);
            assert_ne!(call.kind, Kind::Ignore, "{agent:?}");
            assert_eq!(call.context_hook, carries, "{agent:?}");
        }
    }

    #[test]
    fn context_is_cut_at_a_line_within_the_limit() {
        let units = |text: &str| text.chars().map(char::len_utf16).sum::<usize>();
        assert_eq!(fit_context("short\ntext", 100), "short\ntext");
        let long = (0..2000)
            .map(|line| format!("line {line} of the start context"))
            .collect::<Vec<_>>()
            .join("\n");
        let cut = fit_context(&long, START_CONTEXT);
        assert!(units(&cut) <= START_CONTEXT, "{}", units(&cut));
        assert!(cut.starts_with("line 0 of"));
        assert!(cut.ends_with(SHORTENED.trim_start()));
        let kept = cut.strip_suffix(SHORTENED).unwrap();
        assert!(long.starts_with(kept) && long[kept.len()..].starts_with('\n'));
        // Characters outside the basic plane count twice, as the host counts them.
        let wide = "\u{1F600}".repeat(CONTEXT_LIMIT);
        assert!(units(&fit_context(&wide, CONTEXT_LIMIT)) <= CONTEXT_LIMIT);
    }

    #[test]
    fn a_long_start_context_keeps_the_session_and_rules_within_budget() {
        let call = Call::parse(
            Agent::Codex,
            br#"{"hook_event_name":"SessionStart","session_id":"native-id"}"#,
            None,
        );
        let briefing = (0..400)
            .map(|item| format!("- wrk_{item:04}: a long synthetic briefing line for the budget"))
            .collect::<Vec<_>>()
            .join("\n");
        let reply = call.render(&Outcome::advice(briefing));
        let context = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.chars().map(char::len_utf16).sum::<usize>() <= START_CONTEXT);
        assert!(
            context.starts_with("AgentSCM native session ID"),
            "{context}"
        );
        assert!(super::super::agent_rules::carries_all(context));
        assert!(
            context.ends_with("agentscm_work_overview for it."),
            "{context}"
        );
    }

    #[test]
    fn promoted_notes_are_cut_before_the_hubs_own_start_lines() {
        let text = render_start_summary(None, None, "", "", &[]);
        // Five full promoted notes of astral characters, with the one rule a read-only Claude
        // Code session gets and an inbox line added after the start text: the cap cuts the
        // notes, never the Hub's lines.
        let text = format!(
            "{text}\n{}\nAgentSCM coordination request crq_1: synthetic inbox line.",
            super::super::agent_rules::REQUIRED_RULES[5]
        );
        let notes: Vec<_> = (0..5)
            .map(|i| crate::hub::memory::Note {
                id: format!("mem_{i:032x}"),
                body: "😀".repeat(crate::hub::memory::MAX_NOTE_CHARS),
                owner: "usr_a".into(),
                owner_login: "😀".repeat(100),
                token: "tok_a".into(),
                token_name: "😀".repeat(100),
                session: Some("😀".repeat(100)),
                created_at: 1,
                promotion: Some(crate::hub::memory::Promotion {
                    by: "usr_b".into(),
                    by_login: "😀".repeat(100),
                    at: 2,
                }),
            })
            .collect();
        let block = crate::hub::memory::render_delivered(&notes).unwrap();
        for agent in [Agent::Claude, Agent::Codex] {
            let call = Call::parse(
                agent,
                br#"{"hook_event_name":"SessionStart","session_id":"native-id"}"#,
                None,
            );
            let outcome = Outcome {
                memory: Some(block.clone()),
                ..Outcome::advice(text.clone())
            };
            let reply = call.render(&outcome);
            let context = reply["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(context.encode_utf16().count() <= START_CONTEXT);
            assert!(
                context.contains(super::super::agent_rules::REQUIRED_RULES[5])
                    && context.contains("synthetic inbox line")
                    && context.contains("native session ID"),
                "{context}"
            );
            assert!(
                context.contains("AgentSCM repository memory: 5 of 5"),
                "{context}"
            );
            assert!(
                !context.contains(&format!("mem_{:032x}", 0)),
                "the last note is cut"
            );
            // When coordination is unknown the notes are left out, and the head stays.
            let unknown = Outcome {
                status: "unknown",
                memory: Some(block.clone()),
                ..Outcome::advice(format!("AgentSCM: coordination unknown.\n{text}"))
            };
            let reply = call.render(&unknown);
            let context = reply["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(!context.contains("AgentSCM repository memory"), "{context}");
            assert!(context.contains("native session ID"), "{context}");
        }
    }

    #[test]
    fn busy_startup_keeps_live_overlaps_and_rules_ahead_of_optional_context() {
        use crate::hub::work::WorkEvent;
        use crate::hub::work_http::actionable_status::{
            ActionableStatus, RecipientKind, StatusReconciliation, StatusState,
        };
        use crate::hub::work_lifecycle::ReservationStatus;
        let mut status: ActionableStatus =
            serde_json::from_str(include_str!("fixtures/actionable-status.json")).unwrap();
        let mut stale = status.work[0].clone();
        stale.title = "Old paused claim".into();
        stale.state = StatusState::ReassessmentNeeded;
        stale.freshness = ClaimStatus::Stale;
        stale.needs_you = false;
        stale.recipient.kind = RecipientKind::None;
        stale.operational.reservation.status = ReservationStatus::None;
        stale.reconciliation = Some(StatusReconciliation {
            current: false,
            declaration_seq: 1,
            current_evidence_digest: None,
            current_source_coverage: vec![crate::hub::work_reconciliation::SourceEvidence {
                source: "forge_pull".into(),
                state: "observed_only".into(),
                checked_at_seconds: 100,
                unread_pages: 0,
                deferred: 0,
            }],
            stale_reasons: vec![],
            digest: "synthetic".into(),
        });
        status.work = vec![stale; 40];
        status.counts.reassessment_needed = 40;
        let mut live = status.work[0].clone();
        live.title = format!("Active work {}", "😀".repeat(2_000));
        live.action = "😀".repeat(2_000);
        live.state = StatusState::Active;
        live.freshness = ClaimStatus::Active;
        live.operational.reservation.status = ReservationStatus::Held;
        status.work.extend(vec![live; 20]);
        status.counts.active = 20;
        status.counts.blocked = 0;
        status.counts.awaiting_party = 0;
        let old = overlap_side(
            "Long-merged event detail",
            WorkState::Finished,
            ClaimStatus::Stale,
        );
        let briefing = Briefing {
            planned_issues: Default::default(),
            subscriber: None,
            delivery: None,
            from: 0,
            through: 100,
            after: 0,
            work_after: None,
            next_after: 100,
            next_work_after: None,
            next_work_done: true,
            items: vec![old.clone(); 40],
            events: vec![
                WorkEvent {
                    seq: 1,
                    at: 1,
                    kind: "work_checkpoint".into(),
                    work_id: old.id.clone(),
                    item: old,
                    transition: None
                };
                20
            ],
            retention_gap: false,
            complete: false,
        };
        let overview = WorkOverview {
            planned_issues: Default::default(),
            recent_since: 0,
            until: 100,
            current: vec![],
            recent: vec![],
            overlaps: vec![WorkOverlapPair {
                left: overlap_side("LiveOne", WorkState::Active, ClaimStatus::Active),
                right: overlap_side("LiveTwo", WorkState::Blocked, ClaimStatus::Active),
                reasons: vec![],
                reasons_complete: true,
            }],
            current_complete: false,
            recent_complete: false,
            overlaps_complete: true,
            history_retention_gap: false,
            settled_count: 0,
        };
        let before = (status.clone(), briefing.clone(), overview.clone());
        let text = render_start_summary(
            Some(&status),
            Some((&briefing, &overview, None)),
            "Important session recovery notice.",
            &"Other session listing.\n".repeat(400),
            &[ThirdPartyText::new(
                &"😀".repeat(START_CONTEXT),
                START_CONTEXT,
            )],
        );
        for (agent, payload, field) in [
            (
                Agent::Claude,
                json!({"hook_event_name":"SessionStart","session_id":"native-id"}),
                "/hookSpecificOutput/additionalContext",
            ),
            (
                Agent::Codex,
                json!({"hook_event_name":"SessionStart","session_id":"native-id"}),
                "/hookSpecificOutput/additionalContext",
            ),
            (
                Agent::Cursor,
                json!({"hook_event_name":"sessionStart","conversation_id":"native-id","session_id":"native-id"}),
                "/additional_context",
            ),
            (
                Agent::Copilot,
                json!({"source":"new","sessionId":"native-id"}),
                "/additionalContext",
            ),
        ] {
            let call = Call::parse(agent, &serde_json::to_vec(&payload).unwrap(), None);
            let reply = call.render(&Outcome::advice(text.clone()));
            let context = reply.pointer(field).and_then(Value::as_str).unwrap();
            assert!(context.contains("native-id") && context.ends_with(SHORTENED));
            assert!(context.encode_utf16().count() <= START_CONTEXT);
            assert!(
                context.contains("Needs coordination: LiveOne") && context.contains("LiveTwo"),
                "{context}"
            );
            assert!(
                context.contains("40 stale unassigned reassessment item(s) summarized"),
                "{context}"
            );
            assert!(context.contains("Coverage incomplete"), "{context}");
            assert!(
                context.contains("Important session recovery notice."),
                "{context}"
            );
            assert!(!context.contains("Old paused claim"));
            assert!(!context.contains("Long-merged event detail"));
            assert!(!context.contains("Provider source"));
            assert!(!context.contains("checked 100"));
            assert_eq!(
                super::super::agent_rules::carries_all(context),
                agent != Agent::Claude
            );
            if agent == Agent::Claude {
                assert!(context.contains(RULES_POINTER));
            }
        }
        assert_eq!((status, briefing, overview), before);
    }

    #[test]
    fn the_rules_and_session_come_before_the_start_context() {
        let call = Call::parse(
            Agent::Claude,
            br#"{"hook_event_name":"SessionStart","session_id":"native-id"}"#,
            None,
        );
        let reply = call.render(&Outcome::advice("Shared work: none.".into()));
        let context = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            context.starts_with("AgentSCM native session ID"),
            "{context}"
        );
        assert!(context.ends_with("Shared work: none."), "{context}");
    }

    #[test]
    fn paths_are_made_repo_relative_lexically() {
        let cwd = ["/work/repo"];
        let table: [(&str, &[&str], Option<&str>); 18] = [
            ("/work/repo/src/a.rs", &cwd, Some("src/a.rs")),
            ("src/a.rs", &cwd, Some("src/a.rs")),
            ("./src/../src/a.rs", &cwd, Some("src/a.rs")),
            ("/work/repo/src/./x/../a.rs", &cwd, Some("src/a.rs")),
            ("../other/a.rs", &cwd, None),
            ("src/../../a.rs", &cwd, None),
            ("/work/repo/../x/a.rs", &cwd, None),
            ("/elsewhere/a.rs", &cwd, None),
            ("/work/repository/a.rs", &cwd, None),
            ("/work/repo", &cwd, None),
            ("/work/repo/", &cwd, None),
            ("/work/repo/a.rs", &[], None),
            ("a.rs", &[], Some("a.rs")),
            ("C:\\repo\\src\\a.rs", &["C:\\repo"], Some("src/a.rs")),
            ("c:/Repo/src/a.rs", &["C:\\repo"], Some("src/a.rs")),
            ("src\\a.rs", &["C:\\repo"], Some("src/a.rs")),
            ("D:\\repo\\a.rs", &["C:\\repo"], None),
            ("C:\\repo\\..\\x\\a.rs", &["C:\\repo"], None),
        ];
        for (path, roots, want) in table {
            assert_eq!(
                relative(path, roots).as_deref(),
                want,
                "{path} in {roots:?}"
            );
        }
        // Cursor: cwd first, then every workspace root.
        let roots = ["/work/one", "/work/two"];
        assert_eq!(relative("/work/two/a.rs", &roots).as_deref(), Some("a.rs"));
        assert_eq!(relative("a.rs", &roots).as_deref(), Some("a.rs"));
        let v = json!({"cwd": "/work/one", "workspace_roots": ["/work/one", "/work/two"]});
        assert_eq!(
            scope(&v, None).roots,
            ["/work/one", "/work/one", "/work/two"]
        );
    }

    #[test]
    fn the_root_header_replaces_cwd_and_workspace_roots() {
        let body = |path: &str| {
            json!({"hook_event_name": "PreToolUse", "cwd": "/r/sub", "tool_name": "Edit",
                "workspace_roots": ["/elsewhere"], "tool_input": {"file_path": path}})
        };
        let paths = |path: &str, root| {
            Call::parse(Agent::Claude, body(path).to_string().as_bytes(), root).paths
        };
        // Without the header the subdirectory is the root.
        assert_eq!(paths("a.rs", None), ["a.rs"]);
        assert_eq!(paths("a.rs", Some("/r")), ["sub/a.rs"]);
        assert_eq!(paths("/r/src/a.rs", Some("/r")), ["src/a.rs"]);
        assert_eq!(paths("../src/a.rs", Some("/r")), ["src/a.rs"]);
        assert!(paths("../../a.rs", Some("/r")).is_empty());
        assert!(paths("/elsewhere/a.rs", Some("/r")).is_empty());

        let mut headers = HeaderMap::new();
        let get = |value: &[u8], headers: &mut HeaderMap| {
            headers.insert(
                ROOT_HEADER,
                axum::http::HeaderValue::from_bytes(value).unwrap(),
            );
            root_header(headers).map(str::to_owned)
        };
        assert_eq!(get(b"/r", &mut headers).as_deref(), Some("/r"));
        assert_eq!(get(b"C:\\repo", &mut headers).as_deref(), Some("C:\\repo"));
        assert_eq!(get(b"repo", &mut headers), None);
        assert_eq!(get(b"/r\t/x", &mut headers), None);
        assert_eq!(
            get(format!("/{}", "a".repeat(1024)).as_bytes(), &mut headers),
            None
        );
        assert_eq!(root_header(&HeaderMap::new()), None);
    }

    #[test]
    fn paths_the_hub_would_reject_are_dropped() {
        let scope = Scope {
            roots: vec!["/r"],
            cwd: None,
        };
        let call = Call::new(Agent::Claude, Kind::Check, Shape::Silent).paths(
            [
                "/r/a.rs",
                "/r/dir/**",
                "/r/b*.rs",
                "/r/a.rs",
                "/r/z.rs",
                "/elsewhere/c",
            ],
            &scope,
        );
        assert_eq!(call.paths, ["a.rs", "z.rs"]);
    }

    #[test]
    fn codex_patch_headers_name_the_files() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+*** Add File: not/me\n\
            *** Add File: src/b.rs\n+fn b() {}\n*** Delete File: old.rs\n\
            *** Update File: c.rs\n*** Move to: d/c.rs\n*** End Patch\n";
        assert_eq!(
            patch_paths(patch),
            ["src/a.rs", "src/b.rs", "old.rs", "c.rs", "d/c.rs"]
        );
        assert!(patch_paths("*** Begin Patch\n*** End Patch").is_empty());
        let input = json!({"command": patch});
        assert_eq!(edit_paths("apply_patch", &input).len(), 5);
        assert!(edit_paths("apply_patch", &json!({})).is_empty());
        assert_eq!(edit_paths("Write", &json!({"file_path": "x"})), ["x"]);
    }

    #[test]
    fn session_start_prompts_are_not_stored_as_a_task() {
        let parsed = parse(
            Agent::Claude,
            &json!({"hook_event_name": "SessionStart", "session_id": "s", "cwd": "/r",
                "initial_prompt": "synthetic start prompt"}),
        );
        assert_eq!((parsed.kind, parsed.task), (Kind::Start, None));
        let camel = parse(
            Agent::Copilot,
            &json!({"sessionId": "s", "initialPrompt": "synthetic start prompt"}),
        );
        assert_eq!((camel.kind, camel.task), (Kind::Start, None));
    }

    #[test]
    fn tasks_are_cleaned_and_bounded() {
        let call = |task| Call::new(Agent::Generic, Kind::Start, Shape::Generic).task(task);
        assert_eq!(call(Some("  a\nb\u{7}c ")).task.as_deref(), Some("a b c"));
        assert_eq!(call(Some("  ")).task, None);
        assert_eq!(call(None).task, None);
        let long = "é".repeat(400);
        let task = call(Some(&long)).task.unwrap();
        assert!(task.len() <= MAX_TASK_BYTES && task.chars().all(|c| c == 'é'));
    }

    fn parse(agent: Agent, v: &Value) -> Call {
        Call::parse(agent, v.to_string().as_bytes(), None)
    }

    #[test]
    fn events_map_to_actions() {
        let claude = parse(
            Agent::Claude,
            &json!({"hook_event_name": "PreToolUse", "session_id": "s", "cwd": "/r",
                "tool_name": "Edit", "tool_input": {"file_path": "/r/a.rs"}}),
        );
        assert_eq!(
            (claude.kind, claude.shape, claude.paths, claude.session),
            (
                Kind::Check,
                Shape::Hook("PreToolUse"),
                vec!["a.rs".to_owned()],
                Some("s".to_owned())
            )
        );
        let bash = parse(
            Agent::Claude,
            &json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": "/r"}),
        );
        assert_eq!((bash.kind, bash.shape), (Kind::Activity, Shape::Silent));
        let post = parse(
            Agent::Codex,
            &json!({"hook_event_name": "PostToolUse", "session_id": "s", "tool_name": "apply_patch"}),
        );
        assert_eq!((post.kind, post.shape), (Kind::Activity, Shape::Silent));
        let bash_done = parse(
            Agent::Claude,
            &json!({"hook_event_name": "PostToolUse", "session_id": "s", "tool_name": "Bash"}),
        );
        // Without an observation a shell call's end stays silent activity; with one it is
        // either an after-the-fact check or an end that says it could not tell.
        assert_eq!(
            (bash_done.kind, bash_done.shape, bash_done.observed),
            (Kind::Activity, Shape::Silent, None)
        );
        let shell_end = |agent, event: &str, tool: &str, observed: Value| {
            parse(
                agent,
                &json!({"hook_event_name": event, "session_id": "s", "cwd": "/r",
                    "tool_name": tool, "observed": observed}),
            )
        };
        let changed = shell_end(
            Agent::Claude,
            "PostToolUse",
            "Bash",
            json!({"outcome": "changed", "paths": ["src/b.rs", "a.rs"], "truncated": false}),
        );
        assert_eq!(
            (changed.kind, changed.shape, changed.paths, changed.deny),
            (
                Kind::Check,
                Shape::Hook("PostToolUse"),
                vec!["a.rs".to_owned(), "src/b.rs".to_owned()],
                false
            )
        );
        let failed = shell_end(
            Agent::Codex,
            "PostToolUseFailure",
            "Bash",
            json!({"outcome": "unknown", "reason": "git_failed"}),
        );
        assert_eq!(
            (failed.kind, failed.shape, failed.observed),
            (
                Kind::Activity,
                Shape::Hook("PostToolUseFailure"),
                Some(Observed::Unknown("git_failed"))
            )
        );
        // A failed shell call ends even when nothing was observed; other tools' failures are not
        // read at all.
        let quiet = parse(
            Agent::Claude,
            &json!({"hook_event_name": "PostToolUseFailure", "session_id": "s", "tool_name": "Bash"}),
        );
        assert_eq!((quiet.kind, quiet.shape), (Kind::Activity, Shape::Silent));
        let other = parse(
            Agent::Claude,
            &json!({"hook_event_name": "PostToolUseFailure", "tool_name": "Read"}),
        );
        assert_eq!(other.kind, Kind::Ignore);
        // A non-shell tool never reads the field.
        let read = shell_end(
            Agent::Claude,
            "PostToolUse",
            "Read",
            json!({"outcome": "changed", "paths": ["a.rs"]}),
        );
        assert_eq!((read.kind, read.observed), (Kind::Activity, None));
        // Cursor's preToolUse may refuse an edit; it carries no text, so the notes wait.
        let cursor_pre = parse(
            Agent::Cursor,
            &json!({"hook_event_name": "preToolUse", "tool_name": "Write", "cwd": "/r",
                "tool_input": {"file_path": "/r/a.rs"}}),
        );
        assert_eq!(
            (
                cursor_pre.kind,
                cursor_pre.shape,
                cursor_pre.deny,
                cursor_pre.paths.clone()
            ),
            (Kind::Check, Shape::Allow, true, vec!["a.rs".to_owned()])
        );
        let cursor_read = parse(
            Agent::Cursor,
            &json!({"hook_event_name": "preToolUse", "tool_name": "Read"}),
        );
        assert_eq!(
            (cursor_read.kind, cursor_read.shape, cursor_read.deny),
            (Kind::Activity, Shape::Allow, false)
        );
        let cursor_post = parse(
            Agent::Cursor,
            &json!({"hook_event_name": "postToolUse", "tool_name": "Shell"}),
        );
        assert_eq!(cursor_post.kind, Kind::Activity);
        let camel_pre = parse(
            Agent::Copilot,
            &json!({"sessionId": "s", "cwd": "/r", "toolName": "edit",
                "toolArgs": {"path": "/r/a.rs"}}),
        );
        // Only a reply that can carry text delivers a handoff.
        let pre_tool = Call::new(Agent::Claude, Kind::Check, Shape::Hook("PreToolUse"));
        assert!(!camel_pre.reports() && !cursor_pre.reports() && pre_tool.reports());
        assert_eq!(
            (
                camel_pre.kind,
                camel_pre.shape,
                camel_pre.deny,
                camel_pre.paths
            ),
            (Kind::Check, Shape::Pre, true, vec!["a.rs".to_owned()])
        );
        let camel_bash = parse(
            Agent::Copilot,
            &json!({"sessionId": "s", "toolName": "bash"}),
        );
        assert_eq!(camel_bash.kind, Kind::Activity);
        assert!(claude.deny && cursor_pre.deny);
        // Without a tool or reason, a Copilot event is a start only when it says how it began.
        let camel = |v| parse(Agent::Copilot, &v).kind;
        assert_eq!(
            camel(json!({"sessionId": "s", "source": "new"})),
            Kind::Start
        );
        assert_eq!(
            camel(json!({"sessionId": "s", "initialPrompt": "x"})),
            Kind::Start
        );
        assert_eq!(
            camel(json!({"sessionId": "s", "reason": "complete"})),
            Kind::Done
        );
        assert_eq!(
            camel(json!({"sessionId": "s", "timestamp": 1})),
            Kind::Ignore
        );
        // afterFileEdit is not a check: postToolUse is, and a second one would eat its notices.
        let after = parse(
            Agent::Cursor,
            &json!({"hook_event_name": "afterFileEdit", "file_path": "/r/a.rs", "cwd": "/r"}),
        );
        assert_eq!((after.kind, after.shape), (Kind::Ignore, Shape::Silent));
        let camel_post = parse(
            Agent::Copilot,
            &json!({"sessionId": "s", "cwd": "/r", "toolName": "edit", "toolResult": {},
                "toolArgs": {"path": "/r/a.rs"}}),
        );
        // The check ran on preToolUse; a second one would use up the dedupe, so it is activity.
        assert_eq!(camel_post.kind, Kind::Activity);
        let bad_session = parse(
            Agent::Codex,
            &json!({"hook_event_name": "SessionStart", "session_id": "a\nb"}),
        );
        assert_eq!((bad_session.kind, bad_session.session), (Kind::Start, None));
        let generic = parse(
            Agent::Generic,
            &json!({"event": "check", "agent": "My Bot", "cwd": "/r", "paths": ["/r/a.rs"]}),
        );
        assert_eq!(
            (generic.via.as_str(), generic.paths),
            ("hook:generic", vec!["a.rs".into()])
        );
        let tick = parse(
            Agent::Generic,
            &json!({"event": "activity", "agent": "gemini", "session": "s"}),
        );
        assert_eq!((tick.kind, tick.shape), (Kind::Activity, Shape::Generic));
        let shell = parse(
            Agent::Generic,
            &json!({"event": "activity", "phase": "end", "agent": "gemini", "session": "s"}),
        );
        assert_eq!(shell.kind, Kind::Activity);
        let unreadable = Call::parse(Agent::Claude, b"[1]", None);
        assert_eq!(unreadable.shape, Shape::Unreadable);
        assert!(matches!(
            parse(Agent::Generic, &json!({"event": "bogus"})).kind,
            Kind::Fail(_)
        ));
    }

    #[test]
    fn subagent_events_follow_the_roster_and_end_no_wait() {
        let event = |name: &str, more: Value| {
            let mut v = json!({"hook_event_name": name, "session_id": "s"});
            for (key, value) in more.as_object().unwrap() {
                v[key] = value.clone();
            }
            parse(Agent::Claude, &v)
        };
        let start = event(
            "SubagentStart",
            json!({"agent_id": "a1", "agent_type": "Explore"}),
        );
        assert_eq!(
            (start.kind, start.shape, start.stopped),
            (Kind::Subagent, Shape::Silent, false)
        );
        assert_eq!(
            (start.asker.as_deref(), start.agent_type.as_deref()),
            (Some("a1"), Some("Explore"))
        );
        // The host's own agents stop after a turn has ended, with no type: that stop must not
        // end the wait the turn's end began, and one without an id is nothing to follow.
        let stop = event("SubagentStop", json!({"agent_id": "a1", "agent_type": ""}));
        assert_eq!(
            (stop.kind, stop.stopped, stop.agent_type.as_deref()),
            (Kind::Subagent, true, None)
        );
        assert_eq!((start.ends_wait(), stop.ends_wait()), (None, None));
        assert_eq!(event("SubagentStop", json!({})).kind, Kind::Ignore);
        // A subagent's own calls name its type.
        let tool = event(
            "PostToolUse",
            json!({"tool_name": "Read", "agent_id": "a1", "agent_type": "Explore"}),
        );
        assert_eq!(
            (tool.agent_type.as_deref(), &tool.launched),
            (Some("Explore"), &None)
        );
        // The call that started one says which and what for, as the hook client reported it.
        let launched = |subagent: Value| {
            event(
                "PostToolUse",
                json!({"tool_name": "Agent", "subagent": subagent}),
            )
            .launched
        };
        assert_eq!(
            launched(json!({"id": "a2", "type": "Plan", "does": "Plan the read", "running": true})),
            Some(Launched {
                id: "a2".into(),
                agent_type: Some("Plan".into()),
                does: "Plan the read".into(),
                running: true,
            })
        );
        assert_eq!(
            launched(json!({"id": "a2", "does": "Plan the read"})).map(|l| l.running),
            Some(false)
        );
        assert_eq!(launched(json!({"id": "a\nb", "does": "x"})), None);
        assert_eq!(launched(json!({"id": "a2"})), None);
    }

    #[test]
    fn codex_native_question_snapshots_are_explicit_and_do_not_end_waits() {
        let event = json!({"hook_event_name":"QuestionsSnapshot","session_id":"s",
            "questions":{"offset":123,"pending":[{"id":"[\"request_user_input_async\",\"call_example\",0]","asks":"Choose a format","since":1000}]}});
        let call = parse(Agent::Codex, &event);
        assert_eq!(call.kind, Kind::Questions);
        assert_eq!(call.questions.as_ref().unwrap().pending.len(), 1);
        assert_eq!(call.ends_wait(), None);
        assert_eq!(
            call.render(&Outcome::clean()),
            json!({"questions_accepted":true})
        );
        let mut failed = Outcome::clean();
        failed.status = "unknown";
        assert_eq!(call.render(&failed), json!({"questions_accepted":false}));
        assert_eq!(parse(Agent::Claude, &event).kind, Kind::Ignore);
        let unavailable = json!({"hook_event_name":"QuestionsUnavailable", "session_id":"s"});
        let unknown = parse(Agent::Codex, &unavailable);
        assert_eq!(unknown.kind, Kind::QuestionsUnavailable);
        assert!(unknown.questions.is_none());
        assert_eq!(unknown.ends_wait(), None);
        assert_eq!(
            unknown.render(&Outcome::clean()),
            json!({"questions_accepted":true})
        );
        assert_eq!(parse(Agent::Claude, &unavailable).kind, Kind::Ignore);
        let mut malformed = event;
        malformed["questions"]["pending"][0]["id"] = json!("not a native question");
        assert!(parse(Agent::Codex, &malformed).questions.is_none());
        for tool in ["request_user_input", "functions.request_user_input"] {
            assert_eq!(
                parse(
                    Agent::Codex,
                    &json!({"hook_event_name":"PreToolUse","session_id":"s","tool_name":tool})
                )
                .kind,
                Kind::Waiting(WaitReason::Question)
            );
        }
    }

    #[test]
    fn every_agent_reports_the_waits_its_host_exposes_and_says_nothing_back() {
        use WaitReason::{Background, Finished, Idle, Permission, Question};
        let wait = |agent, v: Value| {
            let call = parse(agent, &v);
            assert_eq!(
                call.shape,
                if agent == Agent::Generic {
                    Shape::Generic
                } else {
                    Shape::Silent
                },
                "{v}"
            );
            match call.kind {
                Kind::Waiting(reason) => Some(reason),
                Kind::Ignore | Kind::Subagent => None,
                other => panic!("{v}: {other:?}"),
            }
        };
        let note = |kind: &str| json!({"hook_event_name":"Notification","session_id":"s","notification_type":kind,"message":"secret"});
        for (agent, v, want) in [
            (Agent::Claude, note("permission_prompt"), Some(Permission)),
            (Agent::Claude, note("idle_prompt"), Some(Idle)),
            (Agent::Claude, note("elicitation_dialog"), Some(Question)),
            (Agent::Claude, note("auth_success"), None),
            (
                Agent::Claude,
                json!({"hook_event_name":"Notification","session_id":"s"}),
                None,
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"PreToolUse","session_id":"s","tool_name":"AskUserQuestion"}),
                Some(Question),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"PermissionRequest","session_id":"s","tool_name":"AskUserQuestion"}),
                Some(Question),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s","stop_hook_active":false}),
                Some(Idle),
            ),
            // The client says whether the whole last message asked its person anything. An
            // older client sends only the excerpt, which decides when it is not cut.
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s","asked_nothing":true,
                    "asks":"…and the tests pass for both stores."}),
                Some(Finished),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s","asked_nothing":false,
                    "asks":"…and the tests pass for both stores."}),
                Some(Idle),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s",
                    "asks":"The fix is merged and the tests pass for both stores."}),
                Some(Finished),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s",
                    "asks":"…The fix is merged and the tests pass for both stores."}),
                Some(Idle),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s","asks":"Shall I merge it?"}),
                Some(Idle),
            ),
            // Paused for its own background work: the client's count and a legacy hook's list.
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s","background_tasks":2}),
                Some(Background),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s","background_tasks":[{"id":"b"}]}),
                Some(Background),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"Stop","session_id":"s","background_tasks":0}),
                Some(Idle),
            ),
            (
                Agent::Claude,
                json!({"hook_event_name":"SubagentStop","session_id":"s","agent_id":"a"}),
                None,
            ),
            (
                Agent::Codex,
                json!({"hook_event_name":"PermissionRequest","session_id":"s","tool_name":"Bash"}),
                Some(Permission),
            ),
            (
                Agent::Codex,
                json!({"hook_event_name":"Stop","session_id":"s"}),
                Some(Idle),
            ),
            (
                Agent::Copilot,
                json!({"hook_event_name":"Stop","session_id":"s"}),
                Some(Idle),
            ),
            (
                Agent::Cursor,
                json!({"hook_event_name":"stop","conversation_id":"s","status":"completed"}),
                Some(Idle),
            ),
            // Cursor's client says how the turn's last reply ended, where Cursor named it.
            (
                Agent::Cursor,
                json!({"hook_event_name":"stop","conversation_id":"s","asked_nothing":true,
                    "asks":"…and the tests pass for both stores."}),
                Some(Finished),
            ),
            (
                Agent::Cursor,
                json!({"hook_event_name":"stop","conversation_id":"s","asked_nothing":false,
                    "asks":"…and the tests pass for both stores."}),
                Some(Idle),
            ),
            (
                Agent::Copilot,
                json!({"sessionId":"s","notification_type":"permission_prompt","message":"m"}),
                Some(Permission),
            ),
            (
                Agent::Copilot,
                json!({"sessionId":"s","hook_event_name":"Notification",
                    "notification_type":"permission_prompt","message":"m"}),
                Some(Permission),
            ),
            (
                Agent::Copilot,
                json!({"sessionId":"s","notification_type":"agent_idle"}),
                Some(Idle),
            ),
            (
                Agent::Copilot,
                json!({"sessionId":"s","notification_type":"shell_completed"}),
                None,
            ),
            (
                Agent::Copilot,
                json!({"sessionId":"s","stopReason":"end_turn"}),
                Some(Idle),
            ),
            (
                Agent::Copilot,
                json!({"sessionId":"s","stopReason":"end_turn","agentId":"sub"}),
                None,
            ),
            (
                Agent::Generic,
                json!({"event":"waiting","reason":"question","agent":"my-bot","session":"s"}),
                Some(Question),
            ),
            (
                Agent::Generic,
                json!({"event":"waiting","reason":"later","session":"s"}),
                None,
            ),
            (
                Agent::Generic,
                json!({"event":"waiting","session":"s"}),
                None,
            ),
            // A generic client that judged the turn's whole last message says it asked nothing.
            // One that sends only an excerpt is shown, and no other wait reads that answer.
            (
                Agent::Generic,
                json!({"event":"waiting","reason":"idle","session":"s","asked_nothing":true,
                    "asks":"…and the tests pass for both stores."}),
                Some(Finished),
            ),
            (
                Agent::Generic,
                json!({"event":"waiting","reason":"idle","session":"s",
                    "asks":"The fix is merged and the tests pass for both stores."}),
                Some(Idle),
            ),
            (
                Agent::Generic,
                json!({"event":"waiting","reason":"permission","session":"s","asked_nothing":true}),
                Some(Permission),
            ),
        ] {
            assert_eq!(wait(agent, v.clone()), want, "{agent:?} {v}");
        }
        let named = json!({"sessionId":"s","hook_event_name":"Notification",
            "notification_type":"permission_prompt","asks":"Run x"});
        assert_eq!(parse(Agent::Copilot, &named).session.as_deref(), Some("s"));
        // What a wait asks is kept from every client that excerpts it; what a finished turn
        // ended on is not.
        let asks = |agent, v: Value| parse(agent, &v).asks;
        for (agent, v, want) in [
            (
                Agent::Cursor,
                json!({"hook_event_name":"stop","conversation_id":"s","asked_nothing":false,
                    "asks":"Shall I merge it?"}),
                Some("Shall I merge it?"),
            ),
            (
                Agent::Cursor,
                json!({"hook_event_name":"stop","conversation_id":"s","asked_nothing":true,
                    "asks":"All merged."}),
                None,
            ),
            (
                Agent::Copilot,
                json!({"sessionId":"s","notification_type":"permission_prompt",
                    "asks":"Run `git push`"}),
                Some("Run `git push`"),
            ),
            (
                Agent::Generic,
                json!({"event":"waiting","reason":"permission","agent":"gemini","session":"s",
                    "asks":"rm -rf build"}),
                Some("rm -rf build"),
            ),
            (
                Agent::Generic,
                json!({"event":"waiting","reason":"idle","session":"s","asked_nothing":true,
                    "asks":"All merged."}),
                None,
            ),
        ] {
            assert_eq!(asks(agent, v.clone()).as_deref(), want, "{agent:?} {v}");
        }
        // A subagent's wait names it; the lead's does not.
        let sub = parse(
            Agent::Claude,
            &json!({"hook_event_name":"PermissionRequest","session_id":"s","agent_id":"sub-1"}),
        );
        assert_eq!((sub.child, sub.asker.as_deref()), (true, Some("sub-1")));
        // Only the host's own notice says a prompt is on screen; the request for it does not.
        assert!(!sub.prompt_shown);
        assert!(parse(Agent::Claude, &note("permission_prompt")).prompt_shown);
        assert!(!parse(Agent::Claude, &note("idle_prompt")).prompt_shown);
        let camel = parse(
            Agent::Copilot,
            &json!({"sessionId":"s","notification_type":"permission_prompt","agentId":"sub-2"}),
        );
        assert_eq!(camel.asker.as_deref(), Some("sub-2"));
        let bad = parse(
            Agent::Claude,
            &json!({"hook_event_name":"Stop","session_id":"s","agent_id":"a\nb"}),
        );
        assert_eq!(bad.asker, None);
        assert_eq!(
            parse(
                Agent::Claude,
                &json!({"hook_event_name":"Stop","session_id":"s"})
            )
            .render(&Outcome::clean()),
            json!({})
        );
        // Which wait a call ends: a prompt, start or end all of the session's; a tool call only
        // its asker's. An end still keeps a turn's end that asks (see the next test).
        let ends = |agent, v: Value| {
            parse(agent, &v)
                .ends_wait()
                .map(|(s, all)| (s.to_owned(), all))
        };
        assert_eq!(
            ends(
                Agent::Claude,
                json!({"hook_event_name":"UserPromptSubmit","session_id":"s"})
            ),
            Some(("s".into(), true))
        );
        assert_eq!(
            ends(
                Agent::Codex,
                json!({"hook_event_name":"SessionEnd","session_id":"s"})
            ),
            Some(("s".into(), true))
        );
        assert_eq!(
            ends(
                Agent::Claude,
                json!({"hook_event_name":"PostToolUse","session_id":"s","tool_name":"Read"})
            ),
            Some(("s".into(), false))
        );
        assert_eq!(
            ends(
                Agent::Cursor,
                json!({"hook_event_name":"postToolUse","conversation_id":"s","tool_name":"Shell"})
            ),
            Some(("s".into(), false))
        );
        assert_eq!(ends(Agent::Claude, note("permission_prompt")), None);
        assert_eq!(
            ends(
                Agent::Claude,
                json!({"hook_event_name":"PostToolUse","tool_name":"Read"})
            ),
            None
        );
    }

    struct QuestionHub {
        _directory: tempfile::TempDir,
        client: reqwest::Client,
        url: String,
        token: String,
        store: std::sync::Arc<dyn Store>,
        state: HubState,
        owner: String,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for QuestionHub {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl QuestionHub {
        async fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let store = crate::hub::store::open(&format!(
                "sqlite://{}",
                directory.path().join("hub.sqlite").display()
            ))
            .unwrap();
            let user = store
                .upsert_user(
                    &crate::hub::store::ForgeIdentity {
                        provider: "github".into(),
                        host: "github.com".into(),
                        user_id: 913,
                    },
                    "synthetic-viewer",
                )
                .unwrap();
            let (_, token, _) = crate::hub::store::mint_bound_agent_token(
                &*store,
                &user.id,
                "codex",
                "acme/widgets",
                101,
                3600,
                false,
            )
            .unwrap();
            let objects =
                crate::backend::LocalBackend::open(directory.path().join("objects")).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let state = HubState::new(store.clone(), std::sync::Arc::new(objects));
            let router = crate::hub::router(state.clone());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Self {
                _directory: directory,
                client: reqwest::Client::new(),
                url,
                token: token.expose().to_owned(),
                store,
                state,
                owner: user.id,
                server,
            }
        }

        fn token_for(&self, repository: &str, repository_id: i64, read_only: bool) -> String {
            crate::hub::store::mint_bound_agent_token(
                &*self.store,
                &self.owner,
                "codex",
                repository,
                repository_id,
                3600,
                read_only,
            )
            .unwrap()
            .1
            .expose()
            .to_owned()
        }

        async fn hook(&self, event: Value) -> Value {
            self.hook_as(&self.token, event).await
        }

        async fn native_hook(&self, event: Value, incarnation: &str) -> Value {
            let body = self
                .client
                .post(format!("{}/v1/hub/hook/codex", self.url))
                .bearer_auth(&self.token)
                .header("content-type", "application/json")
                .header(
                    super::super::cooperation::SESSION_HEADER,
                    event["session_id"].as_str().unwrap(),
                )
                .header(super::super::cooperation::INCARNATION_HEADER, incarnation)
                .body(event.to_string())
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        async fn hook_as(&self, token: &str, event: Value) -> Value {
            let body = self
                .client
                .post(format!("{}/v1/hub/hook/codex", self.url))
                .bearer_auth(token)
                .header("content-type", "application/json")
                .body(event.to_string())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        async fn snapshot(&self, native: &str, offset: u64, count: usize) -> Value {
            let pending = (0..count).map(|index| json!({
                "id": serde_json::to_string(&("request_user_input_async", "call_example", index)).unwrap(),
                "asks": "Choose a format",
                "since": unix_now() - 70,
            })).collect::<Vec<_>>();
            self.hook(json!({
                "hook_event_name": "QuestionsSnapshot", "session_id": native,
                "questions": {"offset": offset, "pending": pending},
            }))
            .await
        }

        async fn status_as(&self, token: &str) -> Value {
            let body = self
                .client
                .get(format!("{}/v1/hub/standup/status", self.url))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        fn owned_waiting(&self, token: &str) -> crate::hub::session_waiting::WaitingSessions {
            let digest = crate::hub::store::agent_token_digest(token).unwrap();
            let principal = self
                .store
                .authenticate(&digest, unix_now())
                .unwrap()
                .unwrap();
            self.state
                .onboarding
                .waiting()
                .owned(&*self.store, &principal, unix_now())
        }

        async fn assert_waiting_coverage(&self, token: &str, complete: bool, count: usize) {
            let status = self.status_as(token).await;
            assert!(
                !status["limits"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("session_waiting_unavailable")),
            );
            assert_eq!(
                status["actions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|action| action["kind"] == "session_waiting")
                    .count(),
                0,
            );
            let owned = self.owned_waiting(token);
            assert_eq!((owned.complete, owned.waits.len()), (complete, count));
        }

        async fn activity(&self) -> Value {
            let body = self
                .client
                .get(format!("{}/v1/hub/repos/acme%2Fwidgets/activity", self.url))
                .bearer_auth(&self.token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        async fn waiting_count(&self) -> usize {
            let body = self
                .client
                .get(format!("{}/v1/hub/standup/status", self.url))
                .bearer_auth(&self.token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
            let status: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                status["actions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|action| action["kind"] == "session_waiting")
                    .count(),
                0
            );
            self.owned_waiting(&self.token).waits.len()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unregistered_end_cleans_legacy_reach_but_never_a_registered_successor() {
        use crate::hub::session_lifecycle::{EXPECT_NO_LIFECYCLE, LifecycleRegister};
        let hub = QuestionHub::new().await;
        let now = unix_now();
        let principal = hub
            .store
            .authenticate(
                &crate::hub::store::agent_token_digest(&hub.token).unwrap(),
                now,
            )
            .unwrap()
            .unwrap();
        let native = "legacy-end";
        let ended = || {
            super::super::agent_messages::save_sessions(&*hub.store, now).unwrap();
            let saved: Value = serde_json::from_str(
                &hub.store
                    .get_setting("hub.agent_messages.sessions.v1")
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            saved["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["token"] == principal.token_id && entry["session"] == native)
                .unwrap()["client"]["ended"]
                .as_bool()
                .unwrap()
        };
        let call = parse(
            Agent::Codex,
            &json!({"hook_event_name":"SessionEnd","session_id":native}),
        );
        super::super::agent_messages::note_mcp(&principal.token_id, None, native, now);
        assert!(!ended());
        call.finish_native_done(&hub.state, &principal, Some(EXPECT_NO_LIFECYCLE))
            .await
            .unwrap();
        assert!(ended());
        hub.store
            .lifecycle_register(
                &principal.token_id,
                &LifecycleRegister {
                    session: native.into(),
                    start_nonce: "successor".into(),
                    operation_id: "register-successor".into(),
                    observed_at: now,
                    expected_incarnation: None,
                    qualified: false,
                },
                now,
            )
            .unwrap();
        super::super::agent_messages::note_mcp(&principal.token_id, None, native, now);
        assert!(
            call.finish_native_done(&hub.state, &principal, Some(EXPECT_NO_LIFECYCLE))
                .await
                .is_err()
        );
        assert!(!ended());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn successful_old_native_end_cannot_clear_successor_projections() {
        use crate::hub::session_lifecycle::LifecycleRegister;
        const NATIVE: &str = "55555555-5555-4555-8555-555555555555";
        for clear in [false, true] {
            let hub = QuestionHub::new().await;
            let now = unix_now();
            let principal = hub
                .store
                .authenticate(
                    &crate::hub::store::agent_token_digest(&hub.token).unwrap(),
                    now,
                )
                .unwrap()
                .unwrap();
            let register = |nonce: &str, expected| LifecycleRegister {
                session: NATIVE.into(),
                start_nonce: nonce.into(),
                operation_id: format!("register-{nonce}"),
                observed_at: now,
                expected_incarnation: expected,
                qualified: false,
            };
            let old = hub
                .store
                .lifecycle_register(&principal.token_id, &register("old", None), now)
                .unwrap();
            hub.store
                .touch_session_named_with_transport(
                    &principal.token_id,
                    &SessionCall {
                        session: Some(NATIVE.into()),
                        via: "hook:codex".into(),
                        task: None,
                        paths: vec![],
                        deny: false,
                        report: false,
                    },
                    true,
                    Some(&old.incarnation),
                    None,
                    now,
                )
                .unwrap();
            let call = parse(
                Agent::Codex,
                &json!({"hook_event_name":"SessionEnd","session_id":NATIVE,"reason":if clear {"clear"} else {"exit"}}),
            );
            let (committed, at_commit) = tokio::sync::oneshot::channel();
            let (resume, resumed) = tokio::sync::oneshot::channel();
            let state = hub.state.clone();
            let scope = principal.clone();
            let incarnation = old.incarnation.clone();
            let client = "a".repeat(64);
            let old_request = tokio::spawn(async move {
                done_pausing_native(
                    &state,
                    &scope,
                    Some(NATIVE.into()),
                    "hook:codex",
                    false,
                    Some(incarnation.clone()),
                )
                .await
                .unwrap();
                committed.send(()).unwrap();
                resumed.await.unwrap();
                call.finish_native_done(&state, &scope, Some(&incarnation))
                    .await
            });
            at_commit.await.unwrap();
            let current = hub
                .store
                .lifecycle_register(
                    &principal.token_id,
                    &register("current", Some(old.incarnation.clone())),
                    now,
                )
                .unwrap();
            hub.native_hook(json!({"hook_event_name":"PermissionRequest","session_id":NATIVE,"tool_name":"request_user_input","asks":"Current question"}), &current.incarnation).await;
            hub.state
                .onboarding
                .native_effect(
                    &*hub.store,
                    &principal,
                    Some(NATIVE),
                    Some(&current.incarnation),
                    || {
                        hub.state.onboarding.subagents().seen(
                            &principal,
                            NATIVE,
                            "current-child",
                            Some("Explore"),
                            true,
                            now,
                        );
                        let epoch = hub.state.onboarding.epoch();
                        hub.state.onboarding.restart(
                            &principal,
                            Some(&client),
                            "codex",
                            Some(NATIVE),
                            epoch,
                        );
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(
                hub.snapshot(NATIVE, 100, 1).await["questions_accepted"],
                true
            );
            hub.state
                .onboarding
                .verify_mcp(
                    &principal,
                    Some(&client),
                    super::super::onboarding::SetupCall {
                        agent: super::super::onboarding::Agent::Codex,
                        session: NATIVE.into(),
                        blocker: None,
                    },
                    hub.state.onboarding.epoch(),
                )
                .unwrap();
            // The hook timestamps the wait itself and may cross a second boundary.
            let now = unix_now();
            let ordinary_wait =
                hub.state
                    .onboarding
                    .waiting()
                    .dialog_wait(holder(&principal, NATIVE), NATIVE, now);
            assert!(ordinary_wait.is_some());
            let waits = hub
                .state
                .onboarding
                .waiting()
                .owned(&*hub.store, &principal, now)
                .waits
                .len();
            let subagents = hub.state.onboarding.subagents().of(
                &principal.token_id,
                NATIVE,
                &principal.owner.id,
                now,
            );
            let epoch = hub.state.onboarding.epoch();
            let onboarding = serde_json::to_value(
                hub.state
                    .onboarding
                    .owned_rows(&principal, &principal.owner.id, now)
                    .unwrap(),
            )
            .unwrap();
            resume.send(()).unwrap();
            assert!(
                old_request.await.unwrap().is_err(),
                "the accepted old end lost authority before cleanup"
            );
            assert_eq!(
                hub.state
                    .onboarding
                    .waiting()
                    .dialog_wait(holder(&principal, NATIVE), NATIVE, now),
                ordinary_wait
            );
            assert_eq!(
                hub.state
                    .onboarding
                    .waiting()
                    .owned(&*hub.store, &principal, now)
                    .waits
                    .len(),
                waits
            );
            assert_eq!(
                hub.state.onboarding.subagents().of(
                    &principal.token_id,
                    NATIVE,
                    &principal.owner.id,
                    now
                ),
                subagents
            );
            assert_eq!(hub.state.onboarding.epoch(), epoch);
            assert_eq!(
                serde_json::to_value(
                    hub.state
                        .onboarding
                        .owned_rows(&principal, &principal.owner.id, now)
                        .unwrap()
                )
                .unwrap(),
                onboarding
            );
            // Exercise the marker transaction independently of the earlier effect guard.
            assert!(
                hub.state
                    .onboarding
                    .waiting()
                    .cleared_with_transport(
                        &*hub.store,
                        &principal,
                        NATIVE,
                        Some(&old.incarnation),
                        now
                    )
                    .is_err()
            );
            assert_eq!(
                hub.snapshot(NATIVE, 200, 1).await["questions_accepted"],
                true
            );
            for event in [
                json!({"hook_event_name":"UserPromptSubmit","session_id":NATIVE}),
                json!({"hook_event_name":"PermissionRequest","session_id":NATIVE,"tool_name":"request_user_input","asks":"Stale question"}),
                json!({"hook_event_name":"Notification","session_id":NATIVE,"notification_type":"permission_prompt"}),
            ] {
                hub.native_hook(event, &old.incarnation).await;
                assert_eq!(
                    hub.state.onboarding.waiting().dialog_wait(
                        holder(&principal, NATIVE),
                        NATIVE,
                        now
                    ),
                    ordinary_wait
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_session_end_clear_does_not_clear_successor_questions() {
        use crate::hub::session_lifecycle::{EndReason, LifecycleEnd, LifecycleRegister};
        const NATIVE: &str = "55555555-5555-4555-8555-555555555555";
        let hub = QuestionHub::new().await;
        let now = unix_now();
        let principal = hub
            .store
            .authenticate(
                &crate::hub::store::agent_token_digest(&hub.token).unwrap(),
                now,
            )
            .unwrap()
            .unwrap();
        let registration = |nonce: &str, expected: Option<String>| LifecycleRegister {
            session: NATIVE.into(),
            start_nonce: nonce.into(),
            operation_id: format!("register-{nonce}"),
            observed_at: now,
            expected_incarnation: expected,
            qualified: false,
        };
        let old = hub
            .store
            .lifecycle_register(&principal.token_id, &registration("old", None), now)
            .unwrap();
        hub.store
            .lifecycle_end(
                &principal.token_id,
                &LifecycleEnd {
                    session: NATIVE.into(),
                    incarnation: old.incarnation.clone(),
                    operation_id: "end-old".into(),
                    observed_at: now,
                    reason: EndReason::ExplicitEnd,
                    work: vec![],
                },
                now,
            )
            .unwrap();
        let current = hub
            .store
            .lifecycle_register(
                &principal.token_id,
                &registration("current", Some(old.incarnation.clone())),
                now,
            )
            .unwrap();
        assert_eq!(
            hub.snapshot(NATIVE, 100, 1).await["questions_accepted"],
            true
        );
        hub.assert_waiting_coverage(&hub.token, true, 1).await;
        let response = hub
            .client
            .post(format!("{}/v1/hub/hook/codex", hub.url))
            .bearer_auth(&hub.token)
            .header("content-type", "application/json")
            .header(super::super::cooperation::SESSION_HEADER, NATIVE)
            .header(
                super::super::cooperation::INCARNATION_HEADER,
                &old.incarnation,
            )
            .body(
                json!({"hook_event_name":"SessionEnd","session_id":NATIVE,"reason":"clear"})
                    .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        hub.assert_waiting_coverage(&hub.token, true, 1).await;
        // A stale clear must not leave the durable marker that rejects later snapshots either.
        assert_eq!(
            hub.snapshot(NATIVE, 200, 1).await["questions_accepted"],
            true
        );
        hub.assert_waiting_coverage(&hub.token, true, 1).await;
        assert_eq!(
            hub.store
                .lifecycle_get(&principal.token_id, NATIVE, now)
                .unwrap()
                .unwrap()
                .incarnation,
            current.incarnation
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unavailable_question_http_coverage_recovers_only_with_reliable_scoped_evidence() {
        let hub = QuestionHub::new().await;
        const NATIVE: &str = "55555555-5555-4555-8555-555555555555";
        let unavailable = json!({"hook_event_name":"QuestionsUnavailable", "session_id":NATIVE});
        assert_eq!(
            hub.snapshot(NATIVE, 100, 0).await["questions_accepted"],
            true
        );
        let reader = hub.token_for("acme/widgets", 101, true);
        assert_eq!(
            hub.hook_as(&reader, unavailable.clone()).await["questions_accepted"],
            false
        );
        assert_eq!(hub.waiting_count().await, 0);
        assert_eq!(
            hub.hook(unavailable.clone()).await["questions_accepted"],
            true
        );
        hub.assert_waiting_coverage(&hub.token, false, 0).await;
        let activity = hub.activity().await;
        assert_eq!(activity["waiting_complete"], false);
        assert_eq!(activity["limits"], json!(["session_waiting_unavailable"]));
        assert!(activity["sessions"].is_array());
        assert!(activity["events"].is_array());
        let elsewhere = hub.token_for("acme/elsewhere", 102, false);
        hub.assert_waiting_coverage(&elsewhere, true, 0).await;
        hub.hook(json!({"hook_event_name":"PostToolUse", "session_id":NATIVE, "tool_name":"Read"}))
            .await;
        hub.assert_waiting_coverage(&hub.token, false, 0).await;
        // The unchanged offset can reconcile after the source becomes reliable again.
        assert_eq!(
            hub.snapshot(NATIVE, 100, 1).await["questions_accepted"],
            true
        );
        assert_eq!(hub.waiting_count().await, 1);
        hub.assert_waiting_coverage(&hub.token, true, 1).await;
        let activity = hub.activity().await;
        assert_eq!(activity["waiting_complete"], true);
        assert_eq!(activity["limits"], json!([]));
        assert_eq!(
            hub.hook_as(&elsewhere, unavailable.clone()).await["questions_accepted"],
            true
        );
        assert_eq!(hub.waiting_count().await, 1);
        hub.assert_waiting_coverage(&elsewhere, false, 0).await;
        assert_eq!(
            hub.hook_as(
                &elsewhere,
                json!({
                    "hook_event_name":"QuestionsSnapshot", "session_id":NATIVE,
                    "questions":{"offset":100, "pending":[]},
                })
            )
            .await["questions_accepted"],
            true
        );
        hub.assert_waiting_coverage(&elsewhere, true, 0).await;
        assert_eq!(
            hub.hook(unavailable.clone()).await["questions_accepted"],
            true
        );
        hub.assert_waiting_coverage(&hub.token, false, 1).await;
        assert_eq!(
            hub.snapshot(NATIVE, 200, 0).await["questions_accepted"],
            true
        );
        assert_eq!(hub.waiting_count().await, 0);
        assert_eq!(
            hub.hook(unavailable.clone()).await["questions_accepted"],
            true
        );
        hub.hook(json!({"hook_event_name":"SessionEnd", "session_id":NATIVE, "reason":"clear"}))
            .await;
        assert_eq!(
            hub.hook(unavailable.clone()).await["questions_accepted"],
            true
        );
        assert_eq!(
            hub.hook_as(&elsewhere, unavailable).await["questions_accepted"],
            true
        );
        assert_eq!(hub.waiting_count().await, 0);
        hub.assert_waiting_coverage(&elsewhere, true, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_clear_before_first_http_snapshot_prevents_backfill() {
        let hub = QuestionHub::new().await;
        const NATIVE: &str = "55555555-5555-4555-8555-555555555555";
        hub.hook(json!({"hook_event_name":"SessionEnd", "session_id":NATIVE, "reason":"clear"}))
            .await;
        assert_eq!(
            hub.snapshot(NATIVE, 100, 1).await["questions_accepted"],
            true
        );
        assert_eq!(hub.waiting_count().await, 0);
        // Another native source is still admitted for the same owner.
        assert_eq!(
            hub.snapshot("fresh-native", 100, 1).await["questions_accepted"],
            true
        );
        assert_eq!(hub.waiting_count().await, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn more_than_two_hundred_fifty_six_http_clears_preserve_fresh_question_capacity() {
        let hub = QuestionHub::new().await;
        for index in 0..257 {
            hub.hook(json!({"hook_event_name":"SessionEnd", "session_id":format!("old-{index}"), "reason":"clear"})).await;
        }
        assert_eq!(
            hub.snapshot("fresh-native", 100, 1).await["questions_accepted"],
            true
        );
        assert_eq!(hub.waiting_count().await, 1);
        // Clearing history frees capacity, while active pending questions keep their owner cap.
        assert_eq!(
            hub.snapshot("fresh-native", 200, 256).await["questions_accepted"],
            true
        );
        assert_eq!(
            hub.snapshot("excess-native", 100, 1).await["questions_accepted"],
            false
        );
        hub.assert_waiting_coverage(&hub.token, false, 256).await;
        assert_eq!(
            hub.snapshot("excess-native", 200, 0).await["questions_accepted"],
            true
        );
        assert_eq!(hub.waiting_count().await, 256);
        hub.assert_waiting_coverage(&hub.token, true, 256).await;
    }

    #[test]
    fn a_session_end_keeps_its_ask_unless_its_person_cleared_it() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::hub::store::open(&format!(
            "sqlite://{}",
            directory.path().join("hub.sqlite").display()
        ))
        .unwrap();
        use crate::hub::store::{ForgeIdentity, User};
        let principal = Principal {
            token_id: "tok_a".into(),
            name: "laptop".into(),
            repository: "acme/widgets".into(),
            repository_id: Some(7),
            expires_at: i64::MAX,
            read_only: false,
            owner: User {
                id: "usr_me".into(),
                identity: ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 1,
                },
                login: "me".into(),
                name: None,
                disabled: false,
            },
        };
        let waiting = Waiting::default();
        let wait = |native: &str, reason, asks| {
            waiting
                .record(
                    &principal, native, native, "claude", reason, None, asks, 1_000,
                )
                .unwrap();
        };
        // What the hook route does with the wait of the session a call names.
        let post = |agent, v: Value| {
            let call = parse(agent, &v);
            let (native, all) = call.ends_wait().unwrap();
            call.end_wait(&waiting, &*store, &principal, native, all, None)
                .unwrap();
        };
        let end = |native: &str, reason: Option<&str>| {
            let mut v = json!({"hook_event_name":"SessionEnd","session_id":native});
            if let Some(reason) = reason {
                v["reason"] = json!(reason);
            }
            post(Agent::Claude, v);
        };
        // A turn's end that asks is kept by its session's end; a permission prompt is not.
        wait("asks", WaitReason::Idle, Some("Shall I merge it?"));
        wait("prompt", WaitReason::Permission, Some("Run the tests"));
        end("asks", Some("other"));
        end("prompt", Some("other"));
        assert!(waiting.has_session("asks"));
        assert!(!waiting.has_session("prompt"));
        // A prompt or a tool call in that session then ends it.
        for v in [
            json!({"hook_event_name":"UserPromptSubmit","session_id":"asks"}),
            json!({"hook_event_name":"PostToolUse","session_id":"asks","tool_name":"Read"}),
        ] {
            wait("asks", WaitReason::Idle, Some("Shall I merge it?"));
            end("asks", None);
            assert!(waiting.has_session("asks"), "{v}");
            post(Agent::Claude, v.clone());
            assert!(!waiting.has_session("asks"), "{v}");
        }
        // A person who clears the session (`/clear`) moves on in a new one: nothing is kept.
        wait("asks", WaitReason::Idle, Some("Shall I merge it?"));
        end("asks", Some("clear"));
        assert!(!waiting.has_session("asks"));
    }

    #[test]
    fn only_a_refusal_decides_and_failures_say_unknown() {
        let stop = Outcome {
            status: "stop",
            ..Outcome::advice("AgentSCM STOP: x".into())
        };
        let refused = Outcome {
            deny: Some("R".into()),
            ..Outcome::clean()
        };
        let fail = Outcome::unknown("hub busy");
        let call = |agent, shape| Call::new(agent, Kind::Check, shape);
        let hook = call(Agent::Claude, Shape::Hook("PreToolUse"));
        assert_eq!(
            hook.render(&stop),
            json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                "additionalContext": "AgentSCM STOP: x"}})
        );
        assert_eq!(hook.render(&Outcome::clean()), json!({}));
        assert!(
            hook.render(&fail)
                .to_string()
                .contains("coordination unknown")
        );
        let deny = |event| {
            json!({"permissionDecision": "deny", "permissionDecisionReason": "R",
            "hookEventName": event})
        };
        for agent in [Agent::Claude, Agent::Codex] {
            assert_eq!(
                call(agent, Shape::Hook("PreToolUse")).render(&refused),
                json!({"hookSpecificOutput": deny("PreToolUse")})
            );
        }
        // VS Code also hands the reason to the model; Copilot CLI reads the top-level pair.
        let mut vscode = deny("PreToolUse");
        vscode["additionalContext"] = json!("R");
        assert_eq!(
            call(Agent::Copilot, Shape::Hook("PreToolUse")).render(&refused),
            json!({"hookSpecificOutput": vscode,
                "permissionDecision": "deny", "permissionDecisionReason": "R"})
        );
        let pre = call(Agent::Copilot, Shape::Pre);
        assert_eq!(
            pre.render(&refused),
            json!({"permissionDecision": "deny", "permissionDecisionReason": "R"})
        );
        // Copilot CLI's preToolUse has no context field; nothing else ever decides.
        assert_eq!(pre.render(&stop), json!({}));
        assert_eq!(
            call(Agent::Cursor, Shape::Allow).render(&refused),
            json!({"permission": "deny", "user_message": "R", "agent_message": "R"})
        );
        for shape in [Shape::Snake, Shape::Camel, Shape::Silent] {
            assert!(
                !call(Agent::Cursor, shape)
                    .render(&refused)
                    .to_string()
                    .contains("deny")
            );
        }
        let allow = call(Agent::Cursor, Shape::Allow);
        assert_eq!(allow.render(&fail), json!({"permission": "allow"}));
        let silent = call(Agent::Cursor, Shape::Silent);
        assert_eq!(silent.render(&fail), json!({}));
        let generic = call(Agent::Generic, Shape::Generic);
        assert_eq!(generic.render(&stop)["status"], "stop");
        assert_eq!(
            generic.render(&Outcome::clean()),
            json!({"status": "clean", "text": ""})
        );
        assert_eq!(
            call(Agent::Cursor, Shape::Snake).render(&stop)["additional_context"],
            "AgentSCM STOP: x"
        );
        assert_eq!(
            call(Agent::Copilot, Shape::Camel).render(&stop)["additionalContext"],
            "AgentSCM STOP: x"
        );
        for agent in [
            Agent::Claude,
            Agent::Codex,
            Agent::Cursor,
            Agent::Copilot,
            Agent::Generic,
        ] {
            let out = Call::failed(agent, "hook payload too large").render(&fail);
            if agent == Agent::Cursor {
                assert_eq!(out, json!({"permission": "allow"}));
                continue;
            }
            assert!(out.to_string().contains("coordination unknown"), "{out}");
            assert!(!out.to_string().contains("deny"));
            // Said once; the same failure again is the agent's silent no-op.
            let quiet = Outcome {
                text: String::new(),
                ..Outcome::unknown("hub busy")
            };
            let out = Call::failed(agent, "hook payload too large").render(&quiet);
            let want = match agent {
                Agent::Cursor => json!({"permission": "allow"}),
                Agent::Generic => json!({"status": "unknown", "text": ""}),
                _ => json!({}),
            };
            assert_eq!(out, want);
        }
        assert!(first_note("k".into()) && !first_note("k".into()) && first_note("j".into()));
    }

    #[tokio::test]
    async fn silent_mode_happy_path_auto_starts_auto_claims_and_auto_checkpoints() {
        let hub = QuestionHub::new().await;
        let post_silent = |body: Value, branch: Option<&str>| {
            let mut req = hub
                .client
                .post(format!("{}/v1/hub/hook/claude?repo=acme/widgets", hub.url))
                .bearer_auth(&hub.token)
                .header("content-type", "application/json")
                .header(HOOK_MODE_HEADER, "silent")
                .body(body.to_string());
            if let Some(branch) = branch {
                req = req.header(BRANCH_HEADER, branch);
            }
            async move {
                let bytes = req
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()
            }
        };

        // 1. Clean SessionStart returns {} (0 bytes of LLM context).
        let started = post_silent(
            json!({"hook_event_name": "SessionStart", "session_id": "silent-s1"}),
            Some("feat/silent-happy"),
        )
        .await;
        assert_eq!(started, json!({}), "clean silent start must inject nothing");

        // 2. First PreToolUse edit auto-starts Work with branch and scope, no WORK_UNDECLARED.
        let edit1 = post_silent(
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "silent-s1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/a.rs"}
            }),
            Some("feat/silent-happy"),
        )
        .await;
        assert_eq!(
            edit1,
            json!({}),
            "first silent edit must not refuse or inject noise"
        );

        let token_id = super::authenticate(
            &hub.state,
            Some(hub.token.clone()),
            Some("acme/widgets".into()),
        )
        .await
        .unwrap()
        .token_id;
        let overview = hub
            .store
            .work_overview(&token_id, &WorkOverviewQuery::default(), unix_now())
            .unwrap();
        assert_eq!(overview.current.len(), 1);
        let work = &overview.current[0];
        assert_eq!(work.scope, vec!["src/a.rs"]);
        assert_eq!(work.branch.as_deref(), Some("feat/silent-happy"));
        assert_eq!(work.title, "Work on feat/silent-happy");

        // 3. Second edit on a new file auto-widens scope via checkpoint, no EDIT_UNLINKED.
        let edit2 = post_silent(
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "silent-s1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/b.rs"}
            }),
            Some("feat/silent-happy"),
        )
        .await;
        assert_eq!(
            edit2,
            json!({}),
            "second silent edit must auto-widen without refusal"
        );

        let work_after_edit2 = hub
            .store
            .work_get(&token_id, &work.id, unix_now())
            .unwrap()
            .unwrap();
        assert_eq!(work_after_edit2.scope, vec!["src/a.rs", "src/b.rs"]);

        // 4. Stop silently auto-checkpoints active lead Work and returns {}.
        let stopped = post_silent(
            json!({
                "hook_event_name": "Stop",
                "session_id": "silent-s1",
                "asked_nothing": true
            }),
            Some("feat/silent-happy"),
        )
        .await;
        assert_eq!(stopped, json!({}));

        let work_after_stop = hub
            .store
            .work_get(&token_id, &work.id, unix_now())
            .unwrap()
            .unwrap();
        assert_eq!(
            work_after_stop
                .current
                .as_ref()
                .map(|cp| cp.summary.as_str()),
            Some(AUTO_STOP_SUMMARY)
        );
        let seq_after_first_stop = work_after_stop.updated_seq;

        // Repeating Stop without new edits or branch change does not duplicate the checkpoint.
        let stopped_again = post_silent(
            json!({
                "hook_event_name": "Stop",
                "session_id": "silent-s1",
                "asked_nothing": true
            }),
            Some("feat/silent-happy"),
        )
        .await;
        assert_eq!(stopped_again, json!({}));
        let work_after_second_stop = hub
            .store
            .work_get(&token_id, &work.id, unix_now())
            .unwrap()
            .unwrap();
        assert_eq!(work_after_second_stop.updated_seq, seq_after_first_stop);
    }

    #[tokio::test]
    async fn silent_mode_still_surfaces_peer_overlap_advisory() {
        let hub = QuestionHub::new().await;
        let peer_token = hub.token_for("acme/widgets", 101, false);
        let shared_checkout = format!("checkout_{}", "a".repeat(64));

        let post = |token: &str, branch: &str, checkout: &str, body: Value| {
            let req = hub
                .client
                .post(format!("{}/v1/hub/hook/claude?repo=acme/widgets", hub.url))
                .bearer_auth(token)
                .header("content-type", "application/json")
                .header(HOOK_MODE_HEADER, "silent")
                .header(BRANCH_HEADER, branch)
                .header(super::super::work::CHECKOUT_HEADER, checkout)
                .body(body.to_string());
            async move {
                let bytes = req
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()
            }
        };

        // Session 1 edits src/shared.rs in silent mode -> auto-starts Work bound to shared_checkout.
        let peer_a = post(
            &hub.token,
            "feat/peer-a",
            &shared_checkout,
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "peer-a",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/shared.rs"}
            }),
        )
        .await;
        assert_eq!(peer_a, json!({}));

        // Session 1's second edit in the same checkout succeeds (checkout_id matches its Work).
        let peer_a_second = post(
            &hub.token,
            "feat/peer-a",
            &shared_checkout,
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "peer-a",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/second.rs"}
            }),
        )
        .await;
        assert_eq!(
            peer_a_second,
            json!({}),
            "session 1 second edit in same checkout must succeed: {peer_a_second}"
        );

        // Session 2 edits src/shared.rs in the SAME checkout in silent mode -> allowed (not denied),
        // gets both the live-hold advisory and the shared-checkout advisory, and never WORK_UNDECLARED.
        let peer_b = post(
            &peer_token,
            "feat/peer-b",
            &shared_checkout,
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "peer-b",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/shared.rs"}
            }),
        )
        .await;
        let text = peer_b.to_string();
        assert!(
            !text.contains("deny"),
            "shared checkout in silent mode must stay non-blocking: {peer_b}"
        );
        assert!(
            !text.contains(WORK_UNDECLARED),
            "silent mode must not emit WORK_UNDECLARED: {peer_b}"
        );
        let ctx = peer_b
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            ctx.contains("src/shared.rs"),
            "expected peer live-hold advisory: {peer_b}"
        );
        assert!(
            ctx.contains("another session is already active in this checkout"),
            "expected shared-checkout advisory: {peer_b}"
        );

        // Session 2 did not steal Session 1's checkout; only Session 1's Work exists.
        let token_id = super::authenticate(
            &hub.state,
            Some(hub.token.clone()),
            Some("acme/widgets".into()),
        )
        .await
        .unwrap()
        .token_id;
        let overview = hub
            .store
            .work_overview(&token_id, &WorkOverviewQuery::default(), unix_now())
            .unwrap();
        assert_eq!(overview.current.len(), 1);
        assert_eq!(
            overview.current[0].checkout_id.as_deref(),
            Some(shared_checkout.as_str())
        );
    }

    #[tokio::test]
    async fn silent_mode_still_denies_explicit_work_checkout_mismatch() {
        let hub = QuestionHub::new().await;
        let peer_token = hub.token_for("acme/widgets", 101, false);
        let assigned_checkout = format!("checkout_{}", "a".repeat(64));
        let wrong_checkout = format!("checkout_{}", "b".repeat(64));
        let occupied_checkout = format!("checkout_{}", "c".repeat(64));
        let token_id = super::authenticate(
            &hub.state,
            Some(hub.token.clone()),
            Some("acme/widgets".into()),
        )
        .await
        .unwrap()
        .token_id;
        let peer_token_id = super::authenticate(
            &hub.state,
            Some(peer_token.clone()),
            Some("acme/widgets".into()),
        )
        .await
        .unwrap()
        .token_id;
        let mut start: WorkStart = serde_json::from_value(json!({
            "title": "Explicit work",
            "request_key": "explicit-work-checkout",
            "session": "explicit-s1",
            "scope": ["src/widget.rs"]
        }))
        .unwrap();
        start.checkout_id = Some(assigned_checkout.clone());
        hub.store.work_start(&token_id, &start, unix_now()).unwrap();

        // Bind another session's Work to occupied_checkout so editing there hits
        // WorkCheckoutOccupied first and exercises the silent-mode reload path.
        let mut peer_start: WorkStart = serde_json::from_value(json!({
            "title": "Peer work",
            "request_key": "peer-work-checkout",
            "session": "peer-s1",
            "scope": ["src/peer.rs"]
        }))
        .unwrap();
        peer_start.checkout_id = Some(occupied_checkout.clone());
        hub.store
            .work_start(&peer_token_id, &peer_start, unix_now())
            .unwrap();

        let post = |checkout: &str| {
            let req = hub
                .client
                .post(format!("{}/v1/hub/hook/claude?repo=acme/widgets", hub.url))
                .bearer_auth(&hub.token)
                .header("content-type", "application/json")
                .header(HOOK_MODE_HEADER, "silent")
                .header(super::super::work::CHECKOUT_HEADER, checkout)
                .body(
                    json!({
                        "hook_event_name": "PreToolUse",
                        "session_id": "explicit-s1",
                        "tool_name": "Edit",
                        "tool_input": {"file_path": "src/widget.rs"}
                    })
                    .to_string(),
                );
            async move {
                let bytes = req
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()
            }
        };

        for checkout in [
            wrong_checkout.as_str(),
            occupied_checkout.as_str(),
            super::super::work::UNKNOWN_CHECKOUT,
        ] {
            let denied = post(checkout).await;
            assert_eq!(
                denied["hookSpecificOutput"]["permissionDecision"], "deny",
                "explicit Work checkout mismatch must still deny: {denied}"
            );
            let reason = denied
                .pointer("/hookSpecificOutput/permissionDecisionReason")
                .and_then(Value::as_str)
                .unwrap_or_default();
            assert!(
                reason.contains("git worktree add"),
                "refusal should give autonomous worktree recovery instruction: {denied}"
            );
        }
    }

    #[tokio::test]
    async fn silent_mode_allows_a_checkout_the_lead_added_to_its_work() {
        let hub = QuestionHub::new().await;
        let first = format!("checkout_{}", "a".repeat(64));
        let second = format!("checkout_{}", "b".repeat(64));
        let third = format!("checkout_{}", "d".repeat(64));
        let token_id = super::authenticate(
            &hub.state,
            Some(hub.token.clone()),
            Some("acme/widgets".into()),
        )
        .await
        .unwrap()
        .token_id;
        let mut start: WorkStart = serde_json::from_value(json!({
            "title": "Two worktrees",
            "request_key": "two-worktrees",
            "session": "two-s1",
            "scope": ["src/widget.rs"]
        }))
        .unwrap();
        start.checkout_id = Some(first);
        let started = hub.store.work_start(&token_id, &start, unix_now()).unwrap();
        hub.store
            .work_checkpoint(
                &token_id,
                &WorkCheckpoint {
                    work_id: started.item.id.clone(),
                    operation_id: "add-second-checkout".into(),
                    generation: started.item.generation,
                    session: "two-s1".into(),
                    expected_updated_seq: Some(started.item.updated_seq),
                    summary: "Also work from a second worktree".into(),
                    scope: Some(vec!["src/widget.rs".into()]),
                    checkout_id: Some(second.clone()),
                    ..Default::default()
                },
                unix_now(),
            )
            .unwrap();

        let post = |checkout: &str| {
            let req = hub
                .client
                .post(format!("{}/v1/hub/hook/claude?repo=acme/widgets", hub.url))
                .bearer_auth(&hub.token)
                .header("content-type", "application/json")
                .header(HOOK_MODE_HEADER, "silent")
                .header(super::super::work::CHECKOUT_HEADER, checkout)
                .body(
                    json!({
                        "hook_event_name": "PreToolUse",
                        "session_id": "two-s1",
                        "tool_name": "Edit",
                        "tool_input": {"file_path": "src/widget.rs"}
                    })
                    .to_string(),
                );
            async move {
                let bytes = req
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()
            }
        };

        let added = post(&second).await;
        assert_ne!(
            added["hookSpecificOutput"]["permissionDecision"], "deny",
            "a checkout the lead registered must be allowed: {added}"
        );
        let unregistered = post(&third).await;
        assert_eq!(
            unregistered["hookSpecificOutput"]["permissionDecision"], "deny",
            "an unregistered checkout must still be denied: {unregistered}"
        );
    }
}

#[cfg(test)]
#[path = "hook_cloud_test.rs"]
mod cloud_test;

#[cfg(test)]
#[path = "hook_cache_stability_test.rs"]
mod cache_stability_test;
