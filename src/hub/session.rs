//! Sessions: one agent conversation of a token, keyed by (token, session id). It owns at
//! most one intent, to which each call adds paths; every call is also a heartbeat. The
//! backends run the SQL; the shared decisions and the async entry points are here.
use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::advice;
use super::handoff::HandoffNote;
use super::http::blocking;
use super::intent::{
    Announced, Intent, MAX_LIVE_INTENTS, MAX_TASK_BYTES, NOTICES, NewIntent, Overlap, display_all,
    key_of, live_intents_capped, spec_key, text,
};
use super::store::{Event, HubEvent, Principal, Store, new_id, unix_now};
use super::sync::{open_pulls, overlapping_pulls};
use super::work::WorkItem;
use super::{HubError, HubState, Result};

pub const SESSION_TTL_SECONDS: i64 = 1200;
/// Routine hook heartbeats without path, state, task, notice, handoff, or dedup changes within
/// this window skip redundant synchronous DB writes (#728).
pub(super) const HEARTBEAT_COALESCE_SECONDS: i64 = 30;
pub const DEFAULT_SESSION: &str = "default";
/// The refusal of an omitted session that the Hub cannot match to exactly one hook session.
pub const SESSION_REQUIRED: &str = "session is required: this agent token has more than one hook session, or its only one is idle, so an omitted session is ambiguous. Pass session with your own native session ID (the AgentSCM SessionStart context shows it) on every AgentSCM call; a client without hooks can pass any stable name of its own.";
const MAX_SESSION_BYTES: usize = 128;
/// Session rows untouched this long are pruned; their intents expired long before.
pub(super) const STALE_SESSION_SECONDS: i64 = 7 * 86_400;
pub(super) const DEFAULT_TASK: &str = "task unknown";
/// Files one session holds; a call's own paths always stay.
pub const MAX_SESSION_PATHS: usize = 50;
/// An intent never outlives this since it was created, however often its session is touched.
pub const HOLD_CAP_SECONDS: i64 = 1800;
/// Bounds the stored hold-note dedup markers of a session.
const MAX_DENIED: usize = 200;
const MAX_VIA_AGENT_BYTES: usize = 32;
pub(super) const NOTICES_PER_TOUCH: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCall {
    /// None: the token's only kept hook session when it was updated within
    /// `SESSION_TTL_SECONDS` (so an MCP call joins the hook-connected session of the same agent);
    /// `DEFAULT_SESSION` when the token keeps no hook session; otherwise refused with
    /// `SESSION_REQUIRED`.
    pub session: Option<String>,
    /// `mcp` or `hook:<agent>`, the latter with 1-32 of [a-z0-9-].
    pub via: String,
    /// Replaces the session's task when Some (1-500 bytes, no control characters).
    pub task: Option<String>,
    /// Files to add (repo-relative; no `dir/**`). May be empty: a pure heartbeat.
    pub paths: Vec<String>,
    /// The caller runs before an edit and can refuse it (used for `WORK_UNDECLARED`,
    /// `EDIT_UNLINKED` and checkout conflicts; live and stale holds never refuse).
    pub deny: bool,
    /// The caller can show the reply's text to the agent; handoffs are delivered only then.
    pub report: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touched {
    pub session: String,
    pub via: Vec<String>,
    /// None while the session holds no paths.
    pub intent: Option<Intent>,
    /// Display specs this call added that the session's intent did not already hold (live or expired).
    pub added: Vec<String>,
    /// Overlaps from the announce whose `your_paths` intersect `added`, with `your_paths` cut to `added`
    /// (REST intents; live and stale holds are reported in `live_holds` and `stale_holds`).
    pub overlaps: Vec<Overlap>,
    /// `intent_notice` / `pr_notice` events addressed to the session's intent after its cursor
    /// (oldest first, at most 100); the cursor moves past them.
    pub notices: Vec<HubEvent>,
    /// Handoff requests to this session and answers to its requests, each told once.
    pub handoffs: Vec<HandoffNote>,
    /// Same-owner notice that this touch kept a lead whose recorded token or
    /// agent label did not match the caller. Empty when nothing was carried.
    pub lead_notes: Vec<String>,
    /// Stale Work holds whose one-time note is due on this touch (at most once per session per
    /// holder).
    pub stale_holds: Vec<Overlap>,
    /// Every stale Work id overlapping this touch's files (whether noted now or earlier in this
    /// session), so `WORK_UNDECLARED` stays out of the way.
    pub stale_work_ids: BTreeSet<String>,
    /// Live holds whose one-time note is due on this touch (at most once per session per holder
    /// and matched path spec).
    pub live_holds: Vec<Overlap>,
    /// Every live hold id overlapping this touch's files (whether noted now or earlier in this
    /// session), so `WORK_UNDECLARED` stays out of the way.
    pub live_hold_ids: BTreeSet<String>,
}

/// What ending a session did, all in one transaction.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionEnd {
    /// The session had a row: its intent is released and the row removed.
    pub ended: bool,
    /// The active or blocked Work the session led, as it was before the end.
    pub work: Option<WorkItem>,
    /// `work` was active, and the end paused it in the same transaction.
    pub paused: bool,
}

pub struct Advice {
    pub touched: Touched,
    /// Hub-rendered advisory text; empty when nothing overlaps.
    pub text: String,
    /// True when `text` includes context beyond `touched` overlaps/holds/notices/handoffs
    /// (open pull requests, pull-request read failure, lead credential notes, or recent prior
    /// holders). Lets callers decide structurally whether `text` adds information beyond a Work
    /// overlap summary without scanning rendered third-party strings.
    pub has_extra_context: bool,
}

/// A call after validation: `keys` are the sorted, deduplicated index keys of its paths.
#[derive(Clone)]
pub(super) struct Checked {
    pub session: Option<String>,
    pub via: String,
    pub task: Option<String>,
    pub keys: Vec<String>,
    pub deny: bool,
    pub report: bool,
}

/// The stored session row.
pub(super) struct Row {
    pub intent: Option<String>,
    pub task: Option<String>,
    /// Canonical JSON array.
    pub via: String,
    pub cursor: i64,
    /// Last persisted touch timestamp, used to coalesce routine heartbeats.
    pub updated_at: i64,
    /// JSON array of remembered hold-note dedup markers.
    pub denied: String,
    /// JSON array of the display specs a session with Work has touched; `[]` without Work,
    /// whose files are in its intent instead.
    pub touched: String,
}

/// True when a session touch is a routine heartbeat with no observable state, scope, notice,
/// handoff, or dedup changes within `HEARTBEAT_COALESCE_SECONDS` and can skip DB writes.
#[allow(clippy::too_many_arguments)]
pub(super) fn can_coalesce_heartbeat(
    row: Option<&Row>,
    current: Option<&Held>,
    current_expires_at: Option<i64>,
    step: &Step,
    denied_json: &str,
    intent_column: Option<&str>,
    touched_column: &str,
    lapsed: bool,
    has_notices: bool,
    has_handoffs: bool,
    now: i64,
) -> bool {
    let Some(row) = row else {
        return false;
    };
    if step.gained
        || lapsed
        || has_notices
        || has_handoffs
        || !step.added.is_empty()
        || step.task != row.task
        || denied_json != row.denied
        || intent_column != row.intent.as_deref()
        || touched_column != row.touched
    {
        return false;
    }
    if now < row.updated_at || now - row.updated_at >= HEARTBEAT_COALESCE_SECONDS {
        return false;
    }
    if let Some(held) = current {
        if let Some(expires_at) = current_expires_at
            && expires_at < held.created_at + HOLD_CAP_SECONDS
            && expires_at <= now + (SESSION_TTL_SECONDS - HEARTBEAT_COALESCE_SECONDS)
        {
            return false;
        }
        if step.keys != held.keys {
            return false;
        }
    }
    true
}

/// The session's current intent when it is live: its id, index keys and creation time.
pub(super) struct Held {
    pub id: String,
    pub keys: Vec<String>,
    pub created_at: i64,
}

/// What `touch_session` writes, decided from the row, the held intent and the call.
pub(super) struct Step {
    /// None while the session would hold no paths.
    pub new: Option<NewIntent>,
    pub keys: Vec<String>,
    /// Display specs of the call that the held intent lacked.
    pub added: Vec<String>,
    pub task: Option<String>,
    pub via: Vec<String>,
    /// The row existed and `via` gained a mode.
    pub gained: bool,
}

fn invalid(message: &str) -> HubError {
    HubError::Invalid(message.to_owned())
}

pub(super) fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_SESSION_BYTES || name.chars().any(char::is_control) {
        return Err(invalid(
            "session must be 1-128 bytes without control characters",
        ));
    }
    Ok(())
}

pub(super) fn mcp_via(client_name: Option<&str>) -> String {
    let raw = client_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control));
    let Some(raw) = raw else { return "mcp".into() };
    let words: Vec<String> = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let Some(_) = words.first() else {
        return "mcp".into();
    };
    let known = words.iter().find_map(|w| match w.as_str() {
        "agy" | "jetski" => Some("antigravity"),
        other => "antigravity claude codex cursor copilot gemini grok droid qwen junie crush windsurf cline opencode amp kiro goose roocode".split(' ').find(|k| *k == other),
    });
    let j = words.join("-");
    let slug = known.unwrap_or_else(|| j[..j.len().min(MAX_VIA_AGENT_BYTES)].trim_end_matches('-'));
    format!("mcp:{slug}")
}

pub(super) fn check(call: &SessionCall) -> Result<Checked> {
    let via_agent = call
        .via
        .strip_prefix("hook:")
        .or_else(|| call.via.strip_prefix("mcp:"));
    let via_ok = call.via == "mcp"
        || via_agent.is_some_and(|agent| {
            (1..=MAX_VIA_AGENT_BYTES).contains(&agent.len())
                && agent
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        });
    if !via_ok {
        return Err(invalid("via must be mcp, mcp:<agent> or hook:<agent>"));
    }
    if let Some(session) = &call.session {
        check_name(session)?;
    }
    if let Some(task) = &call.task {
        text("task", task, MAX_TASK_BYTES)?;
    }
    if call.paths.len() > MAX_SESSION_PATHS {
        return Err(invalid("a call takes at most 50 paths"));
    }
    if call.paths.iter().any(|spec| spec.ends_with("/**")) {
        return Err(invalid(
            "this call takes files, not folders: name each file, or declare a folder as dir/** in agentscm_start paths or agentscm_work_checkpoint scope",
        ));
    }
    let mut keys = call
        .paths
        .iter()
        .map(|spec| spec_key(spec))
        .collect::<Result<Vec<_>>>()?;
    keys.retain(|key| !never_hold(key));
    keys.sort();
    keys.dedup();
    Ok(Checked {
        session: call.session.clone(),
        via: call.via.clone(),
        task: call.task.clone(),
        keys,
        deny: call.deny,
        report: call.report,
    })
}

const LOCK_NAMES: [&str; 18] = [
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "bun.lock",
    "poetry.lock",
    "Pipfile.lock",
    "uv.lock",
    "Gemfile.lock",
    "composer.lock",
    "go.sum",
    "flake.lock",
    "CHANGELOG.md",
    "CHANGELOG",
    "CHANGES.md",
    "HISTORY.md",
];
const GENERATED_SUFFIXES: [&str; 5] = [".lock", ".min.js", ".min.css", ".pb.go", "_pb2.py"];
/// Skipped at any depth.
const SKIPPED_DIRS: [&str; 3] = ["node_modules", ".git", "__pycache__"];
/// Skipped only at the top: `src/build/` is often real source.
const SKIPPED_ROOTS: [&str; 4] = ["dist", "build", "target", "vendor"];

/// Files that are regenerated, shared by design or never worth a warning: never held, refused or warned about.
pub fn never_hold(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    LOCK_NAMES.contains(&name)
        || GENERATED_SUFFIXES.iter().any(|end| name.ends_with(end))
        || name.contains(".generated.")
        || path.split('/').any(|part| SKIPPED_DIRS.contains(&part))
        || path
            .split_once('/')
            .is_some_and(|(root, _)| SKIPPED_ROOTS.contains(&root))
}

/// `Some` unless the intent was released or has expired (then the call starts a fresh one).
pub(super) fn held(
    id: &str,
    released: bool,
    expires_at: i64,
    created_at: i64,
    now: i64,
    paths_json: &str,
) -> Result<Option<Held>> {
    if released || expires_at <= now {
        return Ok(None);
    }
    let paths: Vec<String> = serde_json::from_str(paths_json)
        .map_err(|error| HubError::Unavailable(error.to_string()))?;
    Ok(Some(Held {
        id: id.to_owned(),
        keys: paths.iter().map(|spec| key_of(spec).to_owned()).collect(),
        created_at,
    }))
}

/// The hold of a session with Work: the Work's id and the files the session has touched under it.
pub(super) fn work_held(item: &WorkItem, row: Option<&Row>) -> Result<Held> {
    let touched: Vec<String> = row.map_or(Ok(Vec::new()), |row| list(&row.touched))?;
    Ok(Held {
        id: item.id.clone(),
        keys: touched.iter().map(|spec| key_of(spec).to_owned()).collect(),
        created_at: item.created_at,
    })
}

/// Why an unreleased intent of the session is no longer live: `cap` when it reached its hold
/// cap, else `idle`; None while live or released.
pub(super) fn expiry_cause(
    released: bool,
    expires_at: i64,
    created_at: i64,
    now: i64,
) -> Option<&'static str> {
    if released || expires_at > now {
        return None;
    }
    Some(if expires_at >= created_at + HOLD_CAP_SECONDS {
        "cap"
    } else {
        "idle"
    })
}

pub(super) fn plan(
    row: Option<&Row>,
    held: Option<&Held>,
    call: &Checked,
    now: i64,
) -> Result<Step> {
    let old: BTreeSet<&String> = held.iter().flat_map(|held| &held.keys).collect();
    let added: Vec<&String> = call.keys.iter().filter(|key| !old.contains(key)).collect();
    // shortcut: past 50 files old ones are dropped, so teammates are warned about fewer of this session's paths; raise MAX_SESSION_PATHS or reject when that matters
    let mut union: BTreeSet<&String> = call.keys.iter().collect();
    for key in &old {
        if union.len() >= MAX_SESSION_PATHS {
            break;
        }
        union.insert(key);
    }
    let task = call
        .task
        .clone()
        .or_else(|| row.and_then(|row| row.task.clone()));
    let keys: Vec<String> = union.into_iter().cloned().collect();
    let new = if keys.is_empty() {
        None
    } else {
        Some(NewIntent {
            id: match held {
                Some(held) => held.id.clone(),
                None => new_id("int")?,
            },
            task: task.clone().unwrap_or_else(|| DEFAULT_TASK.to_owned()),
            branch: None,
            base: None,
            machine: None,
            paths: display_all(&keys),
            ttl_seconds: held.map_or(SESSION_TTL_SECONDS, |held| {
                // At least 1: an intent older than the cap (from an earlier version) lapses next.
                SESSION_TTL_SECONDS
                    .min(held.created_at + HOLD_CAP_SECONDS - now)
                    .max(1)
            }),
        })
    };
    let mut via: Vec<String> = match row {
        Some(row) => serde_json::from_str(&row.via)
            .map_err(|error| HubError::Unavailable(error.to_string()))?,
        None => Vec::new(),
    };
    let before = via.len();
    via.push(call.via.clone());
    via.sort();
    via.dedup();
    Ok(Step {
        gained: row.is_some() && via.len() > before,
        new,
        added: display_all(added),
        keys,
        task,
        via,
    })
}

/// The overlaps that involve a spec this call added, with `your_paths` cut to those.
fn only_added(overlaps: Vec<Overlap>, added: &[String]) -> Vec<Overlap> {
    overlaps
        .into_iter()
        .filter_map(|mut overlap| {
            overlap.your_paths.retain(|spec| added.contains(spec));
            (!overlap.your_paths.is_empty()).then_some(overlap)
        })
        .collect()
}

fn mcp_only(via: &[String]) -> bool {
    !via.is_empty() && via.iter().all(|v| v == "mcp" || v.starts_with("mcp:"))
}

/// An MCP-only session has no session id (Claude Code gives MCP servers none), so one of the
/// same token may be the same agent as a hook session; two hook sessions never are.
pub(super) fn same_agent(token: &str, via: &[String], other: &Intent) -> bool {
    other.token == token && (mcp_only(via) || mcp_only(&other.via))
}

/// Matching holds (exact file or folder) overlapping any of `keys`, sorted by intent/Work id.
fn matching_overlaps(
    token: &str,
    via: &[String],
    keys: &[String],
    intents: &[Intent],
    predicate: impl Fn(&Intent) -> bool,
) -> Vec<Overlap> {
    let mut found: Vec<Overlap> = intents
        .iter()
        .filter(|intent| predicate(intent) && !same_agent(token, via, intent))
        .filter_map(|intent| {
            let your: Vec<String> = keys
                .iter()
                .filter(|key| {
                    intent
                        .paths
                        .iter()
                        .any(|spec| super::intent::overlaps(key_of(spec), key))
                })
                .cloned()
                .collect();
            let their: Vec<String> = intent
                .paths
                .iter()
                .filter(|spec| {
                    keys.iter()
                        .any(|key| super::intent::overlaps(key_of(spec), key))
                })
                .cloned()
                .collect();
            (!your.is_empty()).then(|| Overlap {
                intent: intent.clone(),
                their_paths: their,
                your_paths: your,
            })
        })
        .collect();
    found.sort_by(|a, b| a.intent.id.cmp(&b.intent.id));
    found
}

/// Stale Work holds (exact file or folder) overlapping any of `keys`, sorted by Work id.
fn stale_overlaps(
    token: &str,
    via: &[String],
    keys: &[String],
    intents: &[Intent],
) -> Vec<Overlap> {
    matching_overlaps(token, via, keys, intents, Intent::is_stale_work_hold)
}

/// Live session or Work holds (exact file or folder) overlapping any of `keys`, sorted by id.
fn live_overlaps(token: &str, via: &[String], keys: &[String], intents: &[Intent]) -> Vec<Overlap> {
    matching_overlaps(token, via, keys, intents, Intent::is_live_hold)
}

/// A touch's plan after checking stale and live holds.
pub(super) struct Guarded {
    pub step: Step,
    stale_holds: Vec<Overlap>,
    stale_work_ids: BTreeSet<String>,
    live_holds: Vec<Overlap>,
    live_hold_ids: BTreeSet<String>,
    /// The session row's new `denied` (remembered stale/live hold notes).
    pub denied_json: String,
}

/// Sentinel prefix for a remembered stale-hold note in `hub_sessions.denied`. Leading NUL cannot
/// appear in any repository path, so it never collides with older entries.
const STALE_NOTE_PREFIX: &str = "\0stale\0";

/// Sentinel prefix for a remembered live-hold note in `hub_sessions.denied`, keyed per
/// `(holder_id, matched_spec)`.
const LIVE_NOTE_PREFIX: &str = "\0live\0";

fn stale_note_entry(work_id: &str) -> String {
    format!("{STALE_NOTE_PREFIX}{work_id}")
}

fn live_note_entry(hold_id: &str, spec: &str) -> String {
    format!("{LIVE_NOTE_PREFIX}{hold_id}\0{spec}")
}

fn list<T: DeserializeOwned>(json: &str) -> Result<Vec<T>> {
    serde_json::from_str(json).map_err(|error| HubError::Unavailable(error.to_string()))
}

/// Warn-once hold check: neither stale nor live holds refuse edits. Each stale Work hold is noted
/// at most once per session per holder; each live hold is noted at most once per session per
/// `(holder_id, matched_spec)` on a reporting call. `load` returns the holds of other sessions
/// overlapping the keys it is given (with agreed shared-overlap paths already removed).
pub(super) fn guard(
    token: &str,
    row: Option<&Row>,
    step: Step,
    call: &Checked,
    load: impl FnOnce(&[String]) -> Result<Vec<Intent>>,
) -> Result<Guarded> {
    let mut denied: Vec<String> = row.map_or(Ok(Vec::new()), |row| list(&row.denied))?;
    let mut out = Guarded {
        step,
        stale_holds: Vec::new(),
        stale_work_ids: BTreeSet::new(),
        live_holds: Vec::new(),
        live_hold_ids: BTreeSet::new(),
        denied_json: String::new(),
    };
    if !call.keys.is_empty() && (call.deny || call.report) {
        let loaded = load(&call.keys)?;
        let stale = stale_overlaps(token, &out.step.via, &call.keys, &loaded);
        out.stale_work_ids = stale
            .iter()
            .map(|overlap| overlap.intent.id.clone())
            .collect();
        let live = live_overlaps(token, &out.step.via, &call.keys, &loaded);
        out.live_hold_ids = live
            .iter()
            .map(|overlap| overlap.intent.id.clone())
            .collect();
        if call.report {
            for overlap in stale {
                let entry = stale_note_entry(&overlap.intent.id);
                if !denied.contains(&entry) {
                    denied.push(entry);
                    out.stale_holds.push(overlap);
                }
            }
            for overlap in live {
                let mut unseen_their = Vec::new();
                for spec in overlap.their_paths {
                    let entry = live_note_entry(&overlap.intent.id, &spec);
                    if !denied.contains(&entry) {
                        denied.push(entry);
                        unseen_their.push(spec);
                    }
                }
                if !unseen_their.is_empty() {
                    let your: Vec<String> = overlap
                        .your_paths
                        .into_iter()
                        .filter(|key| {
                            unseen_their
                                .iter()
                                .any(|spec| super::intent::overlaps(key_of(spec), key))
                        })
                        .collect();
                    if !your.is_empty() {
                        out.live_holds.push(Overlap {
                            intent: overlap.intent,
                            their_paths: unseen_their,
                            your_paths: your,
                        });
                    }
                }
            }
            // ponytail: stale- and live-note markers share `hub_sessions.denied`'s 200-entry cap
            // to avoid a schema migration; >200 distinct (holder, spec) pairs in one session can
            // evict older entries.
            if denied.len() > MAX_DENIED {
                denied.drain(..denied.len() - MAX_DENIED);
            }
        }
    }
    out.denied_json = json!(denied).to_string();
    Ok(out)
}

impl Guarded {
    /// The result of the call; `announced` is the announce of `step.new`, if one was made.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn touched(
        self,
        token: &str,
        session: &str,
        announced: Option<Announced>,
        notices: Vec<HubEvent>,
        handoffs: Vec<HandoffNote>,
        lead_notes: Vec<String>,
    ) -> Touched {
        let Self {
            step,
            stale_holds,
            stale_work_ids,
            live_holds,
            live_hold_ids,
            ..
        } = self;
        let (intent, overlaps) = match announced {
            Some(announced) => {
                let mut intent = announced.intent;
                // Read before the session row was written, so it cannot show this call's modes.
                intent.via.clone_from(&step.via);
                let overlaps = only_added(announced.overlaps, &step.added)
                    .into_iter()
                    .filter(|overlap| {
                        !same_agent(token, &step.via, &overlap.intent)
                            && !overlap.intent.is_stale_work_hold()
                            && !overlap.intent.is_live_hold()
                    })
                    .collect();
                (Some(intent), overlaps)
            }
            None => (None, Vec::new()),
        };
        Touched {
            session: session.to_owned(),
            via: step.via,
            intent,
            added: step.added,
            overlaps,
            notices,
            handoffs,
            lead_notes,
            stale_holds,
            stale_work_ids,
            live_holds,
            live_hold_ids,
        }
    }
}

impl Event {
    fn session(kind: &'static str, token: &str, session: &str, via: &[String]) -> Result<Self> {
        let data = json!({"token": token, "session": session, "via": via});
        Self::new(kind, token, data)
    }

    pub(super) fn session_started(token: &str, session: &str, via: &[String]) -> Result<Self> {
        Self::session("session_started", token, session, via)
    }

    pub(super) fn session_connected(token: &str, session: &str, via: &[String]) -> Result<Self> {
        Self::session("session_connected", token, session, via)
    }

    pub(super) fn session_ended(token: &str, session: &str) -> Result<Self> {
        let data = json!({"token": token, "session": session});
        Self::new("session_ended", token, data)
    }

    pub(super) fn hold_expired(
        token: &str,
        session: &str,
        intent: &str,
        cause: &str,
    ) -> Result<Self> {
        let data = json!({"token": token, "session": session, "intent": intent, "cause": cause});
        Self::new("hold_expired", token, data)
    }
}

/// One code path for MCP and hooks: touch the session, look up overlapping PRs for `added`, render advice.
pub async fn announce_for(
    state: &HubState,
    principal: &Principal,
    call: SessionCall,
) -> Result<Advice> {
    let named = call.session.is_some();
    announce_named(state, principal, call, named).await
}

/// [`announce_for`], where `named` is false when the caller named no session and `call.session`
/// is the one the Hub already resolved for it. The touch targets exactly that session but renews
/// no lease and carries no lead credential.
pub async fn announce_named(
    state: &HubState,
    principal: &Principal,
    call: SessionCall,
    named: bool,
) -> Result<Advice> {
    announce_native(state, principal, call, named, None).await
}

pub async fn announce_native(
    state: &HubState,
    principal: &Principal,
    call: SessionCall,
    named: bool,
    incarnation: Option<String>,
) -> Result<Advice> {
    Ok(
        announce_with(state, principal, call, named, incarnation, |_, _| ())
            .await?
            .0,
    )
}

/// [`announce_for`], also running `read` in the same store hop right after the touch commits.
/// What `read` returns is its own result, so a failed read cannot fail the committed touch.
pub(super) async fn announce_reading<T: Send + 'static>(
    state: &HubState,
    principal: &Principal,
    call: SessionCall,
    incarnation: Option<String>,
    read: impl FnOnce(&dyn Store, &Touched) -> T + Send + 'static,
) -> Result<(Advice, T)> {
    let named = call.session.is_some();
    announce_with(state, principal, call, named, incarnation, read).await
}

/// How long after another session's Work finished a start or edit of one of its files is told to
/// bring that change in first.
const PRIOR_HOLDER_SECONDS: i64 = 24 * 60 * 60;

/// One `AgentSCM:` line per Work of another session that finished within
/// `PRIOR_HOLDER_SECONDS` and held files this touch added, saying how to bring its change in.
/// A path is added to a session once, so the line is not repeated on each edit. Released session
/// intents keep no paths to match, so only Work is read. Best effort: a failed read says nothing.
fn prior_changes(
    store: &dyn Store,
    principal: &Principal,
    touched: &Touched,
    now: i64,
) -> Vec<String> {
    // A handoff answer in this touch already carries the line for its file.
    let added: Vec<&String> = touched
        .added
        .iter()
        .filter(|path| !touched.handoffs.iter().any(|note| &note.path == *path))
        .collect();
    if added.is_empty() {
        return Vec::new();
    }
    let query = super::work::WorkOverviewQuery {
        recent_since: Some(now - PRIOR_HOLDER_SECONDS),
        ..Default::default()
    };
    let overview = match store.work_overview(&principal.token_id, &query, now) {
        Ok(overview) => overview,
        Err(error) => {
            super::error_envelope::log_internal(&error);
            return Vec::new();
        }
    };
    let mut seen = BTreeSet::new();
    let mut lines = Vec::new();
    let mut waited = None;
    for outcome in &overview.recent {
        let item = &outcome.item;
        // Dropped Work changed nothing to bring in; superseded Work's change is its successor's.
        let dropped = outcome
            .ended
            .as_ref()
            .is_some_and(|ended| matches!(ended.transition.as_str(), "abandon" | "supersede"));
        if outcome.kind != super::work::WorkOutcomeKind::Completion
            || dropped
            || (item.lead_token == principal.token_id && item.lead_session == touched.session)
            || !seen.insert(item.id.clone())
        {
            continue;
        }
        let paths: Vec<String> = added
            .iter()
            .filter(|path| {
                item.scope
                    .iter()
                    .any(|held| super::intent::overlaps(held, key_of(path)))
            })
            .map(|path| (*path).clone())
            .collect();
        if paths.is_empty() {
            continue;
        }
        // A coordination request this session has open already says to bring that Work in.
        let waited = waited.get_or_insert_with(|| waited_on(store, principal, touched, now));
        if waited.contains(&item.id) {
            continue;
        }
        let merged = super::merged_holds::work_facts(store, principal, item, now)
            .and_then(|facts| facts.merged_pull);
        let mut shown = item.clone();
        super::viewer::Shown::show(&mut shown, super::viewer::Viewer(&principal.owner.id));
        let commit = super::work_intent::source_revision(&shown);
        let prior = advice::PriorChange {
            who: Some(advice::lead_name(&shown.owner_login, &shown.lead_agent)),
            branch: shown.branch.as_deref(),
            commit: commit.as_deref(),
            merged_pull: merged,
            base: None,
        };
        lines.push(format!("AgentSCM: {}", advice::sync_line(&prior, &paths)));
    }
    lines
}

/// POC decision trail: files a touch may look up, and decisions shown per touch.
const DECISION_PATHS: usize = 3;
const DECISION_LINES: usize = 3;

/// Whether a decision applies to `key`: it names no path, or one of its paths is `key` or a
/// folder holding it. Checkpoints store a folder as `dir/**`, as `spec_key` accepts it.
/// Looser than `spec_key` on purpose (a bare `dir` counts as a folder): a decision shown too often costs one line.
fn decision_applies(refs: &[super::work::SourceRef], key: &str) -> bool {
    use super::work::SourceRef;
    let paths: Vec<&str> = refs
        .iter()
        .filter_map(|r| match r {
            SourceRef::RepositoryPath { path, .. } => Some(path.as_str()),
            SourceRef::Commit {
                path: Some(path), ..
            } => Some(path.as_str()),
            _ => None,
        })
        .collect();
    paths.is_empty()
        || paths.iter().any(|p| {
            let dir = p.strip_suffix("/**").unwrap_or(p);
            dir == key || key.starts_with(&format!("{dir}/"))
        })
}

/// Decision checkpoints that other Work (live or finished) recorded for files this touch added,
/// newest first, found through the same path lookup as `agentscm_why`. A touch adds a file once
/// per session, so each session hears about a file's decisions once.
fn recorded_decisions(
    store: &dyn Store,
    principal: &Principal,
    touched: &Touched,
    now: i64,
) -> Vec<String> {
    let paths: Vec<&String> = touched
        .added
        .iter()
        .filter(|path| !path.ends_with("/**"))
        .take(DECISION_PATHS)
        .collect();
    if paths.is_empty() {
        return Vec::new();
    }
    let own = store
        .work_for_session(&principal.token_id, &touched.session, now)
        .inspect_err(super::error_envelope::log_internal)
        .ok()
        .flatten()
        .map(|item| item.id);
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for path in paths {
        let Ok(key) = spec_key(path) else { continue };
        let subject = super::why::WhySubject::Path(key.clone());
        let answer = match store.work_why(&principal.token_id, &subject, now) {
            Ok(answer) => answer,
            Err(error) => {
                super::error_envelope::log_internal(&error);
                continue;
            }
        };
        for work in answer.work {
            if own.as_deref() == Some(work.id.as_str()) {
                continue;
            }
            for decision in &work.decisions {
                if decision_applies(&decision.source_refs, &key)
                    && seen.insert((work.id.clone(), decision.event_seq))
                {
                    found.push((path.clone(), work.clone(), decision.clone()));
                }
            }
        }
    }
    found.sort_by_key(|b| std::cmp::Reverse(b.2.at));
    found.truncate(DECISION_LINES);
    let shown: Vec<advice::RecordedDecision<'_>> = found
        .iter()
        .map(|(path, work, decision)| advice::RecordedDecision {
            path,
            who: advice::lead_name(&work.owner_login, &decision.agent),
            title: &work.title,
            finished: work.state == super::work::WorkState::Finished,
            at: decision.at,
            summary: &decision.summary,
        })
        .collect();
    advice::recorded_decisions(&shown, now)
}

/// The Work this session's open coordination requests wait on (first inbox page).
fn waited_on(
    store: &dyn Store,
    principal: &Principal,
    touched: &Touched,
    now: i64,
) -> BTreeSet<String> {
    use super::coordination::{CoordinationInboxQuery, CoordinationStatus};
    let query = CoordinationInboxQuery {
        session: Some(touched.session.clone()),
        ..Default::default()
    };
    let Ok(page) = store.coordination_inbox(&principal.token_id, &query, now) else {
        return BTreeSet::new();
    };
    page.requests
        .iter()
        .filter(|request| {
            request.requester.token == principal.token_id
                && request.requester.session == touched.session
                && !matches!(
                    request.status,
                    CoordinationStatus::Resolved | CoordinationStatus::Withdrawn
                )
        })
        .flat_map(|request| request.targets.iter().map(|target| target.work_id.clone()))
        .collect()
}

async fn announce_with<T: Send + 'static>(
    state: &HubState,
    principal: &Principal,
    call: SessionCall,
    named: bool,
    incarnation: Option<String>,
    read: impl FnOnce(&dyn Store, &Touched) -> T + Send + 'static,
) -> Result<(Advice, T)> {
    let store = state.store.clone();
    let token = principal.token_id.clone();
    let caller = principal.clone();
    let waiting = state.onboarding.waiting().waiting_leads(unix_now());
    let (touched, read, prior) = blocking(state, move || {
        let now = unix_now();
        let touched = store.touch_session_named_with_transport(
            &token,
            &call,
            named,
            incarnation.as_deref(),
            Some(&waiting),
            now,
        )?;
        let read = read(&*store, &touched);
        let mut prior = prior_changes(&*store, &caller, &touched, unix_now());
        prior.extend(recorded_decisions(&*store, &caller, &touched, unix_now()));
        Ok((touched, read, prior))
    })
    .await?;
    wake_notice_waiters(&NOTICES, &touched);
    let mut pulls = Vec::new();
    let mut unknown = None;
    if !touched.added.is_empty() {
        // The touch is committed; a failed look at pull requests must not fail it.
        match overlapping_pulls(
            state,
            &principal.owner.identity.host,
            &principal.repository,
            principal.repository_id,
            &touched.added,
        )
        .await
        {
            Ok(found) => pulls = found,
            Err(error) => {
                crate::hub::error_envelope::log_internal(&error);
                unknown = Some(advice::unknown("pull requests could not be read"));
            }
        }
    }
    let has_extra_context = !pulls.is_empty()
        || unknown.is_some()
        || !touched.lead_notes.is_empty()
        || !prior.is_empty();
    let mut text = advice::warn(&touched, &pulls, unix_now());
    if let Some(unknown) = unknown {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&unknown);
    }
    for note in touched.lead_notes.iter().chain(&prior) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(note);
    }
    Ok((
        Advice {
            touched,
            text,
            has_extra_context,
        },
        read,
    ))
}

static FAIL_OPEN: AtomicU64 = AtomicU64::new(0);
static UNDECLARED: AtomicU64 = AtomicU64::new(0);
const LATENCIES: usize = 1024;
/// Milliseconds of the last `LATENCIES` hook requests.
static HOOK_MS: Mutex<VecDeque<u32>> = Mutex::new(VecDeque::new());

/// Notices go only to other intents overlapping a path this touch added (an expired intent's
/// paths count as added), so a touch that added none wrote nothing a notice waiter reads.
fn wake_notice_waiters(waiters: &tokio::sync::Notify, touched: &Touched) {
    if !touched.added.is_empty() {
        waiters.notify_waiters();
    }
}

fn count(counter: &AtomicU64, when: bool) {
    if when {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// A hook answered "coordination unknown" (and so let the edit through).
pub(super) fn count_fail_open() {
    count(&FAIL_OPEN, true);
}

/// A session was told once to declare its Work (`WORK_UNDECLARED`), refused or noted.
pub(super) fn count_undeclared() {
    count(&UNDECLARED, true);
}

pub(super) fn record_hook_ms(ms: u32) {
    let mut times = HOOK_MS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if times.len() == LATENCIES {
        times.pop_front();
    }
    times.push_back(ms);
}

/// The `pct`th percentile of ascending `sorted` (nearest rank); 0 when empty.
pub(super) fn percentile(sorted: &[u32], pct: usize) -> u32 {
    sorted
        .len()
        .saturating_mul(pct)
        .div_ceil(100)
        .checked_sub(1)
        .map_or(0, |index| sorted[index])
}

/// Counters of this process since it started, for the health reply.
pub(super) fn coordination() -> Value {
    let mut times: Vec<u32> = HOOK_MS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .copied()
        .collect();
    times.sort_unstable();
    let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    json!({"denied": 0, "repeated": 0, "rate_limited": 0, "fail_open": load(&FAIL_OPEN),
        "undeclared": load(&UNDECLARED),
        "hook_p95_ms": percentile(&times, 95)})
}

/// Who else is active (live holds in the token's repository, excluding `own_intent`), rendered.
/// `sessions_only` leaves out Work holds, for a reply that lists the Work already.
pub async fn others_for(
    state: &HubState,
    principal: &Principal,
    own_intent: Option<&str>,
    sessions_only: bool,
) -> Result<String> {
    let store = state.store.clone();
    let scope = super::store::scope_of(state, principal).await?;
    let (mut intents, truncated) = blocking(state, move || {
        live_intents_capped(&*store, &scope, unix_now())
    })
    .await?;
    if sessions_only {
        intents.retain(|hold| !super::intent::is_work_hold(&hold.id));
    }
    let mut text = advice::others(&intents, own_intent, &principal.repository, unix_now());
    if truncated {
        text.push('\n');
        text.push_str(&advice::unknown(&format!(
            "more than {MAX_LIVE_INTENTS} live intents; only the first are listed"
        )));
    }
    Ok(text)
}

/// Other agents' ongoing work (`current`) and open PR titles that read like `task`: one
/// `task_overlap` event and the rendered warning. Empty when nothing matches.
pub async fn duplicates_for(
    state: &HubState,
    principal: &Principal,
    task: &str,
    current: &[WorkItem],
) -> Result<String> {
    let host = &principal.owner.identity.host;
    // A failed look at pull requests leaves only the agents to compare.
    let pulls = open_pulls(state, host, &principal.repository, principal.repository_id)
        .await
        .unwrap_or_else(|error| {
            crate::hub::error_envelope::log_internal(&error);
            Vec::new()
        });
    let same: Vec<&WorkItem> = current
        .iter()
        .filter(|item| item.lead_token != principal.token_id && advice::similar(task, &item.title))
        .collect();
    let prs: Vec<&Value> = pulls
        .iter()
        .filter(|pr| advice::similar(task, pr["title"].as_str().unwrap_or_default()))
        .collect();
    if same.is_empty() && prs.is_empty() {
        return Ok(String::new());
    }
    let work_ids: Vec<&str> = same.iter().map(|item| item.id.as_str()).collect();
    let numbers: Vec<&Value> = prs.iter().map(|pr| &pr["number"]).collect();
    let data = json!({"task": task, "work": work_ids, "pulls": numbers}).to_string();
    let (store, token) = (state.store.clone(), principal.token_id.clone());
    blocking(state, move || {
        store.append_notices("task_overlap", &[(token, data)])
    })
    .await?;
    Ok(advice::duplicates(task, &same, &prs, unix_now()))
}

/// Touch (a heartbeat when `call` has no paths), then the others, open PRs and notices, rendered.
pub async fn status_for(
    state: &HubState,
    principal: &Principal,
    call: SessionCall,
) -> Result<String> {
    status_native(state, principal, call, None).await
}

pub async fn status_native(
    state: &HubState,
    principal: &Principal,
    call: SessionCall,
    incarnation: Option<String>,
) -> Result<String> {
    status_native_with_detail(state, principal, call, incarnation, false).await
}

pub async fn status_native_with_detail(
    state: &HubState,
    principal: &Principal,
    call: SessionCall,
    incarnation: Option<String>,
    full: bool,
) -> Result<String> {
    let token = principal.token_id.clone();
    let (advice, work_paths) = announce_reading(
        state,
        principal,
        call,
        incarnation,
        move |store, touched| {
            if full {
                return Vec::new();
            }
            store
                .session_led_work(&token, &touched.session)
                .unwrap_or_default()
                .into_iter()
                .filter(|w| {
                    matches!(
                        w.state,
                        super::work::WorkState::Active | super::work::WorkState::Blocked
                    )
                })
                .flat_map(|w| w.scope)
                .collect::<Vec<_>>()
        },
    )
    .await?;
    let own = advice
        .touched
        .intent
        .as_ref()
        .map(|intent| intent.id.as_str());
    let mut session_paths: Vec<String> = advice
        .touched
        .intent
        .as_ref()
        .map(|intent| intent.paths.clone())
        .unwrap_or_default();
    for path in work_paths {
        if !session_paths.contains(&path) {
            session_paths.push(path);
        }
    }
    let mut parts = Vec::new();
    if !advice.text.is_empty() {
        parts.push(advice.text.clone());
    }
    // The touch is committed; a failed listing must not turn the status into an error.
    parts.push(match others_for(state, principal, own, false).await {
        Ok(others) => others,
        Err(error) => {
            crate::hub::error_envelope::log_internal(&error);
            advice::unknown("other agents could not be listed")
        }
    });
    match open_pulls(
        state,
        &principal.owner.identity.host,
        &principal.repository,
        principal.repository_id,
    )
    .await
    {
        Ok(pulls) => parts.push(advice::pulls_filtered(&pulls, &session_paths, full)),
        Err(error) => {
            crate::hub::error_envelope::log_internal(&error);
            parts.push(advice::unknown("pull requests could not be read"));
        }
    }
    Ok(parts.join("\n"))
}

/// Release the session's intent and forget the session. False when there was none.
pub async fn done_for(
    state: &HubState,
    principal: &Principal,
    session: Option<String>,
) -> Result<bool> {
    if let Some(session) = &session {
        check_name(session)?;
    }
    let store = state.store.clone();
    let token = principal.token_id.clone();
    blocking(state, move || {
        store.end_session(&token, session.as_deref(), unix_now())
    })
    .await
}

/// `done_for`, and the active Work the session leads is paused in the same transaction, so a
/// failed pause leaves the intent held. `via` is `mcp` or `hook:<agent>`. With
/// `completion_reporting`, the Work the session led gets one best-effort completion observation
/// after the end commits.
pub async fn done_pausing_for(
    state: &HubState,
    principal: &Principal,
    session: Option<String>,
    via: &str,
    completion_reporting: bool,
) -> Result<SessionEnd> {
    done_pausing_native(state, principal, session, via, completion_reporting, None).await
}

pub async fn done_pausing_native(
    state: &HubState,
    principal: &Principal,
    session: Option<String>,
    via: &str,
    completion_reporting: bool,
    incarnation: Option<String>,
) -> Result<SessionEnd> {
    let store = state.store.clone();
    let token = principal.token_id.clone();
    let via = via.to_owned();
    let end = blocking(state, move || {
        let now = unix_now();
        // The session's own end hook, not an MCP `done`: a Hub message no longer reaches it.
        // Best effort, read before the end removes the session's row.
        let native_end = via
            .starts_with("hook:")
            .then(|| {
                session
                    .as_deref()
                    .and_then(|native| store.session_name_for(&token, Some(native), now).ok())
            })
            .flatten();
        let ended = store.end_session_pausing_with_transport(
            &token,
            session.as_deref(),
            &via,
            incarnation.as_deref(),
            now,
        )?;
        // Protocol-1 terminal truth is the durable incarnation projection. A delayed
        // callback cannot delete a successor's MCP/hook reachability observation.
        if incarnation.is_none()
            && let Some(name) = native_end
        {
            super::agent_messages::note_end(&token, &name);
        }
        Ok(ended)
    })
    .await?;
    if completion_reporting && let Some(item) = end.work.clone() {
        let store = state.store.clone();
        let token = principal.token_id.clone();
        if blocking(state, move || {
            super::insights::record_completion(
                store.as_ref(),
                &token,
                &item,
                &item.lead_session,
                unix_now(),
            )
        })
        .await
        .is_err()
        {
            eprintln!("hub: completion report failed");
        }
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_decision_applies_to_its_own_files_and_folders_or_everywhere_when_it_names_none() {
        use crate::hub::work::SourceRef;
        let file = |p: &str| SourceRef::RepositoryPath {
            path: p.into(),
            line: None,
        };
        assert!(super::decision_applies(&[], "src/a.rs"));
        assert!(super::decision_applies(&[file("src/a.rs")], "src/a.rs"));
        assert!(super::decision_applies(&[file("src/**")], "src/a.rs"));
        assert!(super::decision_applies(&[file("src/**")], "src/sub/a.rs"));
        assert!(!super::decision_applies(&[file("docs/**")], "src/a.rs"));
        assert!(!super::decision_applies(&[file("src/**")], "src2/a.rs"));
        assert!(super::decision_applies(&[file("src")], "src/a.rs"));
        assert!(!super::decision_applies(&[file("src/b.rs")], "src/a.rs"));
        assert!(!super::decision_applies(&[file("sr")], "src/a.rs"));
        let work = SourceRef::Work {
            work_id: "w".into(),
        };
        assert!(super::decision_applies(&[work], "src/a.rs"));
    }

    use super::*;

    fn call(via: &str, paths: &[&str]) -> SessionCall {
        SessionCall {
            session: None,
            via: via.into(),
            task: None,
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            deny: false,
            report: true,
        }
    }

    #[test]
    fn calls_are_validated() {
        let ok = check(&call("hook:claude-code", &["b.rs", "a.rs", "a.rs"])).unwrap();
        assert_eq!(ok.keys, ["a.rs", "b.rs"]);
        assert!(check(&call("mcp", &[])).is_ok());
        let long = "a".repeat(129);
        let mut bad = vec![
            call("", &[]),
            call("hook:", &[]),
            call("hook:Claude", &[]),
            call("hook:a b", &[]),
            call(&format!("hook:{}", "a".repeat(33)), &[]),
            call("http", &[]),
            call("mcp", &["../x"]),
            call("mcp", &["dir/**"]),
        ];
        bad.push(SessionCall {
            session: Some(long),
            ..call("mcp", &[])
        });
        bad.push(SessionCall {
            session: Some("a\nb".into()),
            ..call("mcp", &[])
        });
        bad.push(SessionCall {
            task: Some(String::new()),
            ..call("mcp", &[])
        });
        let many: Vec<String> = (0..257).map(|i| format!("p{i}")).collect();
        bad.push(SessionCall {
            paths: many,
            ..call("mcp", &[])
        });
        for case in bad {
            assert!(check(&case).is_err(), "{case:?}");
        }
    }

    #[tokio::test]
    async fn only_a_touch_that_added_paths_wakes_notice_waiters() {
        let waiters = tokio::sync::Notify::new();
        let mut touched = Touched {
            session: "s".into(),
            via: Vec::new(),
            intent: None,
            added: Vec::new(),
            overlaps: Vec::new(),
            notices: Vec::new(),
            handoffs: Vec::new(),
            lead_notes: Vec::new(),
            stale_holds: Vec::new(),
            stale_work_ids: BTreeSet::new(),
            live_holds: Vec::new(),
            live_hold_ids: BTreeSet::new(),
        };
        let woken = |touched: &Touched| {
            let notified = waiters.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            wake_notice_waiters(&waiters, touched);
            std::future::Future::poll(
                notified,
                &mut std::task::Context::from_waker(std::task::Waker::noop()),
            )
            .is_ready()
        };
        assert!(!woken(&touched), "a repeat edit wrote no notice");
        touched.added.push("a.rs".into());
        assert!(woken(&touched));
    }

    #[test]
    fn plan_adds_dedupes_and_caps() {
        let held = Held {
            id: "int_x".into(),
            keys: vec!["a.rs".into(), "c.rs".into()],
            created_at: 100,
        };
        let step = plan(
            None,
            Some(&held),
            &check(&call("mcp", &["a.rs", "b.rs"])).unwrap(),
            200,
        )
        .unwrap();
        assert_eq!(step.added, ["b.rs"]);
        let new = step.new.unwrap();
        assert_eq!(new.id, "int_x");
        assert_eq!(new.paths, ["a.rs", "b.rs", "c.rs"]);
        assert_eq!(new.task, DEFAULT_TASK);
        assert_eq!(new.ttl_seconds, SESSION_TTL_SECONDS);
        let none = plan(None, None, &check(&call("mcp", &[])).unwrap(), 200).unwrap();
        assert!(none.new.is_none() && none.added.is_empty());

        // The hold cap shortens the expiry of an old intent, never below a second.
        let beat = check(&call("mcp", &[])).unwrap();
        let ttl = |now| {
            plan(None, Some(&held), &beat, now)
                .unwrap()
                .new
                .unwrap()
                .ttl_seconds
        };
        assert_eq!((ttl(1000), ttl(1800), ttl(5000)), (900, 100, 1));

        // Over the cap every call path stays and old ones are dropped.
        let old: Vec<String> = (0..50).map(|i| format!("old{i:03}")).collect();
        let held = Held {
            id: "int_x".into(),
            keys: old,
            created_at: 100,
        };
        let step = plan(
            None,
            Some(&held),
            &check(&call("mcp", &["n1", "n2"])).unwrap(),
            200,
        )
        .unwrap();
        let paths = step.new.unwrap().paths;
        assert_eq!(paths.len(), MAX_SESSION_PATHS);
        assert!(paths.contains(&"n1".to_owned()) && paths.contains(&"n2".to_owned()));
    }

    #[test]
    fn via_accumulates() {
        let row = Row {
            intent: None,
            task: Some("t".into()),
            via: r#"["hook:claude"]"#.into(),
            cursor: 0,
            updated_at: 0,
            denied: "[]".into(),
            touched: "[]".into(),
        };
        let step = plan(Some(&row), None, &check(&call("mcp", &[])).unwrap(), 0).unwrap();
        assert_eq!(
            (step.via.as_slice(), step.gained),
            (
                ["hook:claude".to_owned(), "mcp".to_owned()].as_slice(),
                true
            )
        );
        assert_eq!(step.task.as_deref(), Some("t"));
        let again = plan(
            Some(&row),
            None,
            &check(&call("hook:claude", &[])).unwrap(),
            0,
        )
        .unwrap();
        assert!(!again.gained);
    }

    #[test]
    fn never_hold_table() {
        for held in [
            "src/a.rs",
            "docs/changelog.md",
            "src/builder.rs",
            "lock.rs",
            "Cargo.toml",
            "src/generated.rs",
            "src/build/mod.rs",
            "internal/target/rules.go",
            "pkg/vendor/x.go",
        ] {
            assert!(!never_hold(held), "{held}");
        }
        for skipped in [
            "Cargo.lock",
            "web/package-lock.json",
            "npm-shrinkwrap.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "bun.lockb",
            "bun.lock",
            "poetry.lock",
            "Pipfile.lock",
            "uv.lock",
            "Gemfile.lock",
            "composer.lock",
            "go.sum",
            "flake.lock",
            "CHANGELOG.md",
            "sub/CHANGELOG",
            "CHANGES.md",
            "HISTORY.md",
            "x/any.lock",
            "app.min.js",
            "app.min.css",
            "api/x.pb.go",
            "x_pb2.py",
            "src/api.generated.ts",
            "node_modules/a/b.js",
            "dist/b.js",
            "build/x",
            "target/debug/x",
            "vendor/x.go",
            ".git/config",
            "src/__pycache__/x.pyc",
        ] {
            assert!(never_hold(skipped), "{skipped}");
        }
        let kept = check(&call("mcp", &["Cargo.lock", "src/a.rs"])).unwrap();
        assert_eq!(kept.keys, ["src/a.rs"]);
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn the_same_agent_is_an_mcp_only_session_of_the_same_token() {
        let theirs = |token: &str, via: &[&str]| {
            let mut intent = crate::hub::advice::test_intent("int_a", "t", &["a.rs"]);
            intent.token = token.into();
            intent.via = strings(via);
            intent
        };
        let hook = strings(&["hook:claude"]);
        assert!(same_agent("tok_1", &hook, &theirs("tok_1", &["mcp"])));
        assert!(same_agent(
            "tok_1",
            &strings(&["mcp"]),
            &theirs("tok_1", &["hook:codex"])
        ));
        assert!(!same_agent(
            "tok_1",
            &hook,
            &theirs("tok_1", &["hook:codex"])
        ));
        assert!(!same_agent(
            "tok_1",
            &hook,
            &theirs("tok_1", &["hook:codex", "mcp"])
        ));
        assert!(!same_agent("tok_1", &hook, &theirs("tok_2", &["mcp"])));
        assert!(!same_agent("tok_1", &hook, &theirs("tok_1", &[])));
        let keys = strings(&["a.rs", "b.rs"]);
        // An intent without a session (the REST intent API) is not a live hold; same-agent MCP is excluded.
        let held = vec![
            theirs("tok_2", &[]),
            theirs("tok_1", &["mcp"]),
            theirs("tok_2", &["hook:codex"]),
        ];
        let found = live_overlaps("tok_1", &hook, &keys, &held);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].your_paths, ["a.rs"]);
    }

    #[test]
    fn guard_notes_stale_and_live_holds_once_without_refusal() {
        use crate::hub::work::ClaimStatus;
        let stale_work = |id: &str, paths: &[&str]| {
            let mut intent = crate::hub::advice::test_intent(id, "Stale task", paths);
            intent.token = "tok_2".into();
            intent.owner.id = "usr_2".into();
            intent.via = vec!["hook:claude".into()];
            intent.branch = Some("feat/stale".into());
            intent.claim_status = Some(ClaimStatus::Stale);
            intent.last_checkin_at = Some(100);
            intent
        };
        let live_work = |id: &str, paths: &[&str]| {
            let mut intent = crate::hub::advice::test_intent(id, "Live task", paths);
            intent.token = "tok_3".into();
            intent.owner.id = "usr_3".into();
            intent.via = vec!["hook:claude".into()];
            intent.branch = Some("feat/live".into());
            intent.claim_status = Some(ClaimStatus::Active);
            intent.last_checkin_at = Some(1_900);
            intent.latest_checkpoint = Some("Added parser".into());
            intent
        };
        let call_for = |paths: &[&str]| Checked {
            session: Some("s1".into()),
            via: "hook:claude".into(),
            task: None,
            keys: paths.iter().map(|p| (*p).into()).collect(),
            deny: true,
            report: true,
        };
        let now = 2_000;

        // 1. Stale hold alone (folder hold): allowed, noted once.
        let call = call_for(&["src/a.rs"]);
        let step = plan(None, None, &call, now).unwrap();
        let first = guard("tok_1", None, step, &call, |_| {
            Ok(vec![stale_work("wrk_stale1", &["src/**"])])
        })
        .unwrap();
        assert_eq!(first.stale_holds.len(), 1);
        assert_eq!(first.stale_holds[0].intent.id, "wrk_stale1");
        assert!(first.stale_work_ids.contains("wrk_stale1"));
        assert!(first.live_holds.is_empty());

        // 2. Second file under the same stale holder: no repeat note, still tracked in stale_work_ids.
        let row_after_first = Row {
            intent: Some("int_s1".into()),
            task: None,
            via: "[\"hook:claude\"]".into(),
            cursor: 0,
            updated_at: 0,
            denied: first.denied_json.clone(),
            touched: "[]".into(),
        };
        let held_after_first = Held {
            id: "int_s1".into(),
            keys: vec!["src/a.rs".into()],
            created_at: now,
        };
        let call2 = call_for(&["src/b.rs"]);
        let step2 = plan(Some(&row_after_first), Some(&held_after_first), &call2, now).unwrap();
        let second = guard("tok_1", Some(&row_after_first), step2, &call2, |_| {
            Ok(vec![stale_work("wrk_stale1", &["src/**"])])
        })
        .unwrap();
        assert!(
            second.stale_holds.is_empty(),
            "same stale holder must not repeat"
        );
        assert!(second.stale_work_ids.contains("wrk_stale1"));

        // 3. Mixed live + stale hold: both pass through on attempt 1 and emit their own notes once.
        let call3 = call_for(&["src/shared.rs"]);
        let step3 = plan(None, None, &call3, now).unwrap();
        let mixed_first = guard("tok_1", None, step3, &call3, |_| {
            Ok(vec![
                live_work("wrk_live1", &["src/shared.rs", "src/other.rs"]),
                stale_work("wrk_stale2", &["src/shared.rs"]),
            ])
        })
        .unwrap();
        assert_eq!(mixed_first.live_holds.len(), 1);
        assert_eq!(mixed_first.live_holds[0].intent.id, "wrk_live1");
        assert_eq!(mixed_first.live_holds[0].their_paths, ["src/shared.rs"]);
        assert!(mixed_first.live_hold_ids.contains("wrk_live1"));
        assert_eq!(mixed_first.stale_holds.len(), 1);
        assert_eq!(mixed_first.stale_holds[0].intent.id, "wrk_stale2");

        // 4. Repeat same file under same live holder: silent; editing a second exact file under
        // that holder notes the new file once; folder holds dedup per matched spec.
        let row_after_mixed = Row {
            intent: Some("int_s2".into()),
            task: None,
            via: "[\"hook:claude\"]".into(),
            cursor: 0,
            updated_at: 0,
            denied: mixed_first.denied_json.clone(),
            touched: "[]".into(),
        };
        let held_after_mixed = Held {
            id: "int_s2".into(),
            keys: vec!["src/shared.rs".into()],
            created_at: now,
        };
        let step4 = plan(Some(&row_after_mixed), Some(&held_after_mixed), &call3, now).unwrap();
        let repeat_same = guard("tok_1", Some(&row_after_mixed), step4, &call3, |_| {
            Ok(vec![
                live_work("wrk_live1", &["src/shared.rs", "src/other.rs"]),
                stale_work("wrk_stale2", &["src/shared.rs"]),
            ])
        })
        .unwrap();
        assert!(repeat_same.live_holds.is_empty());
        assert!(repeat_same.live_hold_ids.contains("wrk_live1"));
        assert!(repeat_same.stale_holds.is_empty());

        let call_other = call_for(&["src/other.rs"]);
        let step5 = plan(
            Some(&row_after_mixed),
            Some(&held_after_mixed),
            &call_other,
            now,
        )
        .unwrap();
        let second_file = guard("tok_1", Some(&row_after_mixed), step5, &call_other, |_| {
            Ok(vec![live_work(
                "wrk_live1",
                &["src/shared.rs", "src/other.rs"],
            )])
        })
        .unwrap();
        assert_eq!(second_file.live_holds.len(), 1);
        assert_eq!(second_file.live_holds[0].their_paths, ["src/other.rs"]);

        // Folder hold dedup: two different files under `lib/**` produce one note for `lib/**`.
        let call_lib_a = call_for(&["lib/a.rs"]);
        let step_lib_a = plan(None, None, &call_lib_a, now).unwrap();
        let lib_a = guard("tok_1", None, step_lib_a, &call_lib_a, |_| {
            Ok(vec![live_work("wrk_folder", &["lib/**"])])
        })
        .unwrap();
        assert_eq!(lib_a.live_holds.len(), 1);
        assert_eq!(lib_a.live_holds[0].their_paths, ["lib/**"]);
        let row_lib = Row {
            intent: Some("int_lib".into()),
            task: None,
            via: "[\"hook:claude\"]".into(),
            cursor: 0,
            updated_at: 0,
            denied: lib_a.denied_json.clone(),
            touched: "[]".into(),
        };
        let call_lib_b = call_for(&["lib/b.rs"]);
        let step_lib_b = plan(Some(&row_lib), None, &call_lib_b, now).unwrap();
        let lib_b = guard("tok_1", Some(&row_lib), step_lib_b, &call_lib_b, |_| {
            Ok(vec![live_work("wrk_folder", &["lib/**"])])
        })
        .unwrap();
        assert!(
            lib_b.live_holds.is_empty(),
            "second file under same folder spec must not repeat"
        );
        assert!(lib_b.live_hold_ids.contains("wrk_folder"));
    }
}

#[cfg(test)]
#[path = "session_coalesce_test.rs"]
mod coalesce_test;
