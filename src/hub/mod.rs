//! Multi-user coordination hub: storage and authenticated HTTP.
pub mod access;
mod access_log;
#[cfg(test)]
mod access_log_test;
pub mod advice;
pub mod agent_messages;
pub mod agent_rules;
pub mod capacity;
pub mod catchup;
mod catchup_sync;
pub mod change_record;
pub mod change_record_http;
mod compact;
pub mod connection;
pub mod connection_transfer_http;
pub mod context_source;
pub mod continuity;
pub mod conversation_sharing;
pub mod cooperation;
pub mod coordination;
mod coordination_http;
pub mod device;
pub mod digest;
pub mod digest_http;
pub mod dismissals;
pub mod duplicate_starts;
pub mod error_envelope;
pub mod external_runs;
pub mod forge_api;
#[cfg(unix)]
pub mod forge_check;
pub mod forge_http;
pub mod github;
pub mod gitlab;
pub mod handoff;
pub mod hook;
pub mod hook_overhead;
pub mod http;
pub mod insights;
pub mod intent;
pub mod landing;
mod lead_credential;
pub mod local_page;
pub mod login;
pub mod mcp;
#[cfg(test)]
mod mcp_client_info_test;
#[cfg(test)]
mod mcp_cloud_reporting_test;
#[cfg(test)]
mod mcp_compact_test;
mod mcp_oauth;
pub mod memory;
pub mod merged_holds;
#[cfg(test)]
mod min_client_version_test;
pub mod narrative;
pub mod notices;
pub mod onboarding;
mod overlap_detail;
pub mod owner_notice_http;
mod permission_answer;
pub mod pickup;
#[cfg(unix)]
pub mod pipeline_rules;
pub mod planned_issues;
pub mod pr_context;
pub mod promise;
mod promise_http;
pub mod provider_context;
pub mod publish;
pub mod refusal_outcomes;
pub mod reply;
mod repo_setup;
mod repository_summary;
mod retention;
pub mod session;
pub mod session_lifecycle;
pub mod session_subagents;
#[cfg(test)]
mod session_subagents_test;
pub mod session_waiting;
pub mod setup_attention;
pub mod skill_workflow;
pub mod skills;
pub mod slack;
pub mod slack_protocol;
pub mod stop_bounce;
pub mod store;
mod store_pg;
mod store_sql;
mod store_sqlite;
pub mod sync;
pub mod value_metrics;
pub mod value_metrics_weekly;
#[cfg(test)]
mod value_metrics_weekly_test;
pub mod viewer;
pub mod why;
pub mod work;
pub(crate) mod work_checkpoint;
pub(crate) mod work_declarations;
pub mod work_dependencies;
pub mod work_http;
pub mod work_intent;
pub mod work_issues;
pub mod work_lifecycle;
pub mod work_links;
pub mod work_preflight;
pub mod work_reconcile;
pub mod work_reconciliation;
pub mod work_recovery;
pub mod work_transition;
pub mod workspace;
#[cfg(unix)]
pub mod workspace_agent_tasks;
#[cfg(unix)]
pub mod workspace_execution;
#[cfg(unix)]
pub mod workspace_http;
#[cfg(unix)]
pub mod workspace_publication;
#[cfg(unix)]
pub mod workspace_source_http;

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use tokio::sync::Semaphore;

use crate::backend::{ImmutableBackend, LocalBackend};
use crate::backend_s3::{S3Backend, S3Config};

pub use store::{ForgeIdentity, HubEvent, NewAgentToken, Principal, Store, TokenDigest, User};

const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_CONCURRENT_STORE_CALLS: usize = 32;
const MAX_CONFIGURABLE_STORE_CALLS: usize = 1024;
pub(super) const DEFAULT_PG_STORE_WAIT_MS: u64 = 100;
const MAX_STORE_WAIT_MS: u64 = 5_000;
pub(super) const MAX_CONCURRENT_STORE_CALLS_ENV: &str = "AGENTSCM_MAX_CONCURRENT_STORE_CALLS";
pub(super) const STORE_WAIT_MS_ENV: &str = "AGENTSCM_STORE_WAIT_MS";

#[derive(Debug)]
pub enum HubError {
    Invalid(String),
    /// A Work transition refusal: reads like `Invalid`, with its cause.
    Transition(work_transition::TransitionRefusal, String),
    Rejected(error_envelope::ReviewedRejection),
    Input(Vec<error_envelope::InputProblem>),
    Unauthorized,
    /// Too many concurrent store operations; the request is not queued.
    Busy,
    /// A bounded store limit refused the write; which one, and for which repository, is
    /// recorded for the operator (see [`capacity`]).
    WorkCapacity(Box<capacity::Capacity>),
    /// The requested lead scope intersects durable unfinished work.
    WorkOverlap(Vec<work::WorkScopeOverlap>),
    /// A rejected scope mutation that durably created or reused a coordination request.
    WorkCoordinationRequired {
        overlaps: Vec<work::WorkScopeOverlap>,
        request: Box<coordination::CoordinationRequest>,
    },
    /// The bounded overlap scan could not prove that the requested scope is free.
    WorkOverlapIncomplete,
    /// Atomic admission found that an explicitly supplied source/merge preflight is not clear.
    /// The structured evidence is returned to the caller and no new Work is claimed.
    WorkPreflight(Box<work_preflight::WorkPreflightResult>),
    /// Exact checkpoint operation was absent and cannot have been compacted,
    /// then its expected Work sequence was stale. Emitted only after operation-ID
    /// replay, current lead/generation checks and retained-history proof.
    WorkCheckpointSequenceConflict {
        current_seq: i64,
    },
    /// Internal detail for the operator's stderr only; never sent to a client.
    Unavailable(String),
}

pub type Result<T> = std::result::Result<T, HubError>;

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::Transition(_, message) => {
                write!(f, "invalid: {message}")
            }
            Self::Rejected(rejection) => f.write_str(&rejection.message),
            Self::Input(_) => f.write_str("invalid request fields"),
            Self::Unauthorized => write!(f, "authentication required"),
            Self::Busy => write!(f, "busy"),
            Self::WorkCapacity(capacity) => write!(
                f,
                "capacity reached: {} (limit {}; {})",
                capacity.limit.what(),
                capacity.limit.as_str(),
                if capacity.limit.agent_remedy().is_some() {
                    "the refused agent can clear it"
                } else {
                    "operator action required"
                }
            ),
            Self::WorkOverlap(_) => write!(f, "work scope overlaps unfinished work"),
            Self::WorkCoordinationRequired { .. } => {
                write!(f, "work scope needs a durable coordination response")
            }
            Self::WorkOverlapIncomplete => {
                write!(f, "work overlap scan is incomplete; claim refused")
            }
            Self::WorkPreflight(_) => write!(f, "work preflight requires review; claim refused"),
            Self::WorkCheckpointSequenceConflict { current_seq } => write!(
                f,
                "checkpoint was not committed because work changed; current updated_seq is {current_seq}"
            ),
            Self::Unavailable(message) => write!(f, "unavailable: {message}"),
        }
    }
}

impl std::error::Error for HubError {}

impl From<rusqlite::Error> for HubError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Unavailable(error.to_string())
    }
}

impl From<postgres::Error> for HubError {
    fn from(error: postgres::Error) -> Self {
        use postgres::error::SqlState;
        // The server rolled the whole transaction back, so nothing was written and a retry is safe.
        // A lock timeout aborts the transaction the same way: a stalled lock holder is transient.
        if error.code().is_some_and(|code| {
            *code == SqlState::T_R_DEADLOCK_DETECTED
                || *code == SqlState::T_R_SERIALIZATION_FAILURE
                || *code == SqlState::LOCK_NOT_AVAILABLE
        }) {
            return Self::Busy;
        }
        // The driver's Display omits the server detail, so keep the SQLSTATE: operators can tell
        // a statement timeout from a constraint failure, and the online rename repair reports a
        // unique violation (23505) as a collision. The code names a class, never row data.
        match error.code() {
            Some(code) => Self::Unavailable(format!("{error} (SQLSTATE {})", code.code())),
            None => Self::Unavailable(error.to_string()),
        }
    }
}

impl From<std::io::Error> for HubError {
    fn from(error: std::io::Error) -> Self {
        Self::Unavailable(error.to_string())
    }
}

impl From<crate::Error> for HubError {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::Hub(envelope) => Self::from(envelope),
            error => Self::Unavailable(error.to_string()),
        }
    }
}

/// Automatic compaction keeps a week of stand-up history; the operator command can choose any
/// cutoff at least 24 hours old.
pub const WORK_AUTO_COMPACTION_AGE_SECONDS: i64 = 7 * 86_400;
const WORK_COMPACTION_FIRST_DELAY: std::time::Duration = std::time::Duration::from_secs(60);
const WORK_COMPACTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);
const WORK_COMPACTION_BUSY_RETRY: std::time::Duration = std::time::Duration::from_secs(5);
const WORK_COMPACTION_BUSY_ATTEMPTS: usize = 12;

/// Applies the operator `work compact` to every repository scope with history older than what
/// it keeps ([`HubState::work_history_seconds`]), with that command's own guards. Returns the
/// applied results and how many scopes were skipped: refused by a guard or the store stayed busy.
/// An open delivery the pass would cut is ended, not a reason to skip, so a busy repository still
/// compacts. Each scope is a separate bounded store call.
pub async fn compact_work_history(
    state: &HubState,
    now: i64,
) -> Result<(Vec<work::WorkCompaction>, usize)> {
    let store = state.store.clone();
    let scopes = blocking_when_free(state, move || store.work_compaction_scopes()).await?;
    let mut applied = Vec::new();
    let mut skipped = 0;
    for scope in scopes {
        let (store, hub) = (state.store.clone(), state.clone());
        let compact = move || {
            // An embedder that cannot say how long one repository keeps its history skips only
            // that repository this pass.
            let kept = hub.work_history_seconds(&scope).map_err(|error| {
                error_envelope::log_internal(&error);
                HubError::Invalid("history length unknown".into())
            })?;
            store.work_compact(&scope, now - kept, true, now)
        };
        match blocking_when_free(state, compact).await {
            Ok(result) => applied.push(result),
            Err(HubError::Invalid(_) | HubError::Busy) => skipped += 1,
            Err(error) => return Err(error),
        }
    }
    Ok((applied, skipped))
}

async fn blocking_when_free<T: Send + 'static>(
    state: &HubState,
    work: impl FnOnce() -> Result<T> + Clone + Send + 'static,
) -> Result<T> {
    for _ in 1..WORK_COMPACTION_BUSY_ATTEMPTS {
        match http::blocking(state, work.clone()).await {
            Err(HubError::Busy) => tokio::time::sleep(WORK_COMPACTION_BUSY_RETRY).await,
            result => return result,
        }
    }
    http::blocking(state, work).await
}

/// Compacts stand-up history a minute after startup and then hourly, logging one line a pass.
pub async fn work_compaction_loop(state: HubState) {
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + WORK_COMPACTION_FIRST_DELAY,
        WORK_COMPACTION_INTERVAL,
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        match compact_work_history(&state, store::unix_now()).await {
            Ok((applied, skipped)) => {
                let sum = |field: fn(&work::WorkCompaction) -> u64| -> u64 {
                    applied.iter().map(field).sum()
                };
                eprintln!(
                    "hub: work compaction removed {} checkpoint receipts, {} work versions, {} coordination requests and {} merge observations across {} repositories ({skipped} skipped)",
                    sum(|c| c.deleted_operations),
                    sum(|c| c.deleted_versions),
                    sum(|c| c.deleted_coordination_requests),
                    sum(|c| c.deleted_merge_observations),
                    applied.len(),
                );
            }
            Err(error) => crate::hub::error_envelope::log_internal(&error),
        }
    }
}

/// A per-repository number an embedding program supplies; see [`HubState::with_work_history`]
/// and [`HubState::with_shared_conversation_retention`].
type PerRepository = Arc<dyn Fn(&work::WorkRepositoryScope) -> Result<i64> + Send + Sync>;

pub const DEFAULT_SHARED_CONVERSATION_RETENTION_DAYS: i64 = 30;
pub const MAX_SHARED_CONVERSATION_RETENTION_DAYS: i64 = 3650;

#[derive(Clone)]
pub struct HubState {
    pub store: Arc<dyn Store>,
    pub objects: Arc<dyn ImmutableBackend>,
    /// Bounds concurrent blocking store work for the whole process.
    permits: Arc<Semaphore>,
    permit_limit: usize,
    store_wait_timeout: std::time::Duration,
    login: Arc<login::Login>,
    sync: Arc<sync::Sync>,
    skill_workflows: Arc<skill_workflow::SkillWorkflowRegistry>,
    narratives: Arc<narrative::Narratives>,
    onboarding: Arc<onboarding::Observations>,
    stop_bounces: Arc<stop_bounce::StopBounceTracker>,
    mcp_tool_observer: Option<tokio::sync::mpsc::Sender<mcp::ToolCompletion>>,
    /// Set by `agentscm demo`; health says so, for the status page.
    demo: bool,
    /// Days an uploaded shared-conversation body stays readable.
    shared_conversation_retention_days: i64,
    /// Set by an embedding program: days each repository keeps shared-conversation bodies.
    body_retention: Option<PerRepository>,
    slack: Option<Arc<slack::Slack>>,
    /// The operator-registered context source; `None` unless `hub serve` loaded one.
    pub context_source: Option<Arc<context_source::ContextSource>>,
    /// Whether promoted repository memory notes reach session-start context: on by default.
    /// `hub serve` sets it from `memory::DELIVERY_ENV`; an embedding program sets it itself.
    pub memory_delivery: bool,
    /// Optional minimum client version (`X-AgentSCM-Cli-Version`) required on authenticated MCP
    /// and hook requests.
    pub min_client_version: Option<semver::Version>,
    /// Set by an embedding program to decide who may use the Hub; `None` keeps the Hub's rules.
    access: Option<Arc<dyn access::Access>>,
    /// Set by an embedding program: seconds of stand-up history each repository keeps.
    work_history: Option<PerRepository>,
    workspace: Option<Arc<workspace::Workspace>>,
    #[cfg(unix)]
    workspace_execution: Option<Arc<workspace_execution::ExecutionService>>,
    #[cfg(unix)]
    publication_processing_timeout: std::time::Duration,
    /// How long one repository list may take in all.
    repository_list_budget: std::time::Duration,
}

impl HubState {
    pub fn new(store: Arc<dyn Store>, objects: Arc<dyn ImmutableBackend>) -> Self {
        let concurrency = store::default_concurrency_limit(&*store);
        let store_wait_timeout = store::default_store_wait_timeout(&*store);
        Self {
            store,
            objects,
            permits: Arc::new(Semaphore::new(concurrency)),
            permit_limit: concurrency,
            store_wait_timeout,
            login: Arc::new(login::Login::unconfigured()),
            sync: Arc::new(sync::Sync::unconfigured()),
            skill_workflows: Arc::new(skill_workflow::SkillWorkflowRegistry::unconfigured()),
            narratives: Arc::new(narrative::Narratives::default()),
            onboarding: Arc::new(onboarding::Observations::default()),
            stop_bounces: Arc::new(stop_bounce::StopBounceTracker::default()),
            mcp_tool_observer: None,
            demo: false,
            shared_conversation_retention_days: DEFAULT_SHARED_CONVERSATION_RETENTION_DAYS,
            body_retention: None,
            slack: None,
            context_source: None,
            memory_delivery: true,
            min_client_version: None,
            access: None,
            work_history: None,
            workspace: None,
            #[cfg(unix)]
            workspace_execution: None,
            #[cfg(unix)]
            publication_processing_timeout: workspace_publication::PROCESSING_TIMEOUT,
            repository_list_budget: login::devices::LIST_BUDGET,
        }
    }

    pub fn with_login(mut self, login: login::Login) -> Self {
        self.login = Arc::new(login);
        self
    }

    /// Overrides the blocking store concurrency limit (1..=1024).
    pub fn with_max_concurrent_store_calls(mut self, limit: usize) -> Result<Self> {
        if !(1..=MAX_CONFIGURABLE_STORE_CALLS).contains(&limit) {
            return Err(HubError::Invalid(format!(
                "{MAX_CONCURRENT_STORE_CALLS_ENV} must be between 1 and {MAX_CONFIGURABLE_STORE_CALLS}"
            )));
        }
        self.permits = Arc::new(Semaphore::new(limit));
        self.permit_limit = limit;
        Ok(self)
    }

    /// Overrides how long `blocking()` waits for a store permit before returning `HubError::Busy`.
    /// Zero restores immediate load-shedding.
    pub fn with_store_wait_timeout(mut self, timeout: std::time::Duration) -> Result<Self> {
        if timeout > std::time::Duration::from_millis(MAX_STORE_WAIT_MS) {
            return Err(HubError::Invalid(format!(
                "{STORE_WAIT_MS_ENV} must be between 0 and {MAX_STORE_WAIT_MS} ms"
            )));
        }
        self.store_wait_timeout = timeout;
        Ok(self)
    }

    pub(super) fn with_store_concurrency_from_lookup(
        mut self,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        if let Some(raw) = lookup(MAX_CONCURRENT_STORE_CALLS_ENV).filter(|v| !v.trim().is_empty()) {
            let parsed = raw.trim().parse::<usize>().map_err(|_| {
                HubError::Invalid(format!(
                    "{MAX_CONCURRENT_STORE_CALLS_ENV} must be an integer"
                ))
            })?;
            self = self.with_max_concurrent_store_calls(parsed)?;
        }
        if let Some(raw) = lookup(STORE_WAIT_MS_ENV).filter(|v| !v.trim().is_empty()) {
            let parsed = raw.trim().parse::<u64>().map_err(|_| {
                HubError::Invalid(format!(
                    "{STORE_WAIT_MS_ENV} must be an integer in milliseconds"
                ))
            })?;
            self = self.with_store_wait_timeout(std::time::Duration::from_millis(parsed))?;
        }
        Ok(self)
    }

    pub(super) fn public_url(&self) -> Option<&str> {
        self.sync.public_url().or_else(|| self.login.public_url())
    }

    /// Offers metadata for completed calls on the main MCP endpoint. A full or closed channel
    /// drops observations without delaying the caller.
    pub fn with_mcp_tool_observer(
        mut self,
        observer: tokio::sync::mpsc::Sender<mcp::ToolCompletion>,
    ) -> Self {
        self.mcp_tool_observer = Some(observer);
        self
    }

    /// Lets `access` decide who may use the Hub and what each person may do (see
    /// [`access::Access`]).
    pub fn with_access(mut self, access: Arc<dyn access::Access>) -> Self {
        self.access = Some(access);
        self
    }

    /// Lets `keep` decide how many seconds of stand-up history each repository keeps, at least a
    /// day; without it every repository keeps [`WORK_AUTO_COMPACTION_AGE_SECONDS`]. It runs on a
    /// blocking thread, once per repository per compaction pass and per retention read; an error
    /// skips the pass rather than guessing.
    pub fn with_work_history(
        mut self,
        keep: impl Fn(&work::WorkRepositoryScope) -> Result<i64> + Send + Sync + 'static,
    ) -> Self {
        self.work_history = Some(Arc::new(keep));
        self
    }

    /// Seconds of stand-up history `scope` keeps. Call it from a blocking thread.
    pub(crate) fn work_history_seconds(&self, scope: &work::WorkRepositoryScope) -> Result<i64> {
        match &self.work_history {
            None => Ok(WORK_AUTO_COMPACTION_AGE_SECONDS),
            Some(keep) => keep(scope).map(|seconds| seconds.max(86_400)),
        }
    }

    /// Lets `keep` decide how many days each repository keeps an uploaded shared-conversation
    /// body, 0 to [`MAX_SHARED_CONVERSATION_RETENTION_DAYS`]; 0 keeps none, so the Hub asks for no
    /// uploads and refuses them. Without it every repository keeps the Hub-wide
    /// [`Self::with_shared_conversation_retention_days`]. It runs on a blocking thread, per upload,
    /// upload check and retention read; an error fails that request rather than guessing. A body
    /// keeps the expiry set when it was uploaded.
    pub fn with_shared_conversation_retention(
        mut self,
        keep: impl Fn(&work::WorkRepositoryScope) -> Result<i64> + Send + Sync + 'static,
    ) -> Self {
        self.body_retention = Some(Arc::new(keep));
        self
    }

    /// Days `scope` keeps an uploaded shared-conversation body. Call it from a blocking thread.
    pub(crate) fn shared_conversation_retention_days(
        &self,
        scope: &work::WorkRepositoryScope,
    ) -> Result<i64> {
        match &self.body_retention {
            None => Ok(self.shared_conversation_retention_days),
            Some(keep) => {
                keep(scope).map(|days| days.clamp(0, MAX_SHARED_CONVERSATION_RETENTION_DAYS))
            }
        }
    }

    /// Revokes every connected-app credential whose app the apps file no longer registers, with
    /// the tokens each minted. Run at start, after the login configuration is loaded.
    pub fn revoke_dropped_apps(&self) -> Result<usize> {
        self.store
            .revoke_unregistered_apps(&self.login.app_ids(), "hub", store::unix_now())
    }

    pub fn with_slack(mut self, slack: slack::Slack) -> Self {
        self.slack = Some(Arc::new(slack));
        self
    }

    /// Days to keep an uploaded shared-conversation body, 1 to 3650.
    pub fn with_shared_conversation_retention_days(mut self, days: i64) -> Result<Self> {
        if !(1..=MAX_SHARED_CONVERSATION_RETENTION_DAYS).contains(&days) {
            return Err(HubError::Invalid(format!(
                "shared conversation retention must be 1 to {MAX_SHARED_CONVERSATION_RETENTION_DAYS} days"
            )));
        }
        self.shared_conversation_retention_days = days;
        Ok(self)
    }

    pub fn with_demo(mut self) -> Self {
        self.demo = true;
        self
    }

    pub fn with_sync(mut self, sync: sync::Sync) -> Self {
        self.sync = Arc::new(sync);
        self
    }

    /// Accepted webhook deliveries whose job has not finished; zero once every accepted
    /// delivery has been handled.
    pub fn webhook_jobs_pending(&self) -> usize {
        self.sync.pending_webhooks()
    }

    pub fn with_skill_workflows(mut self, registry: skill_workflow::SkillWorkflowRegistry) -> Self {
        self.skill_workflows = Arc::new(registry);
        self
    }

    pub fn with_min_client_version(mut self, version: semver::Version) -> Self {
        self.min_client_version = Some(version);
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<Arc<workspace::Workspace>>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    #[cfg(unix)]
    pub fn with_workspace_execution(
        mut self,
        execution: Arc<workspace_execution::ExecutionService>,
    ) -> Self {
        self.workspace_execution = Some(execution);
        self
    }

    /// Replaces the 120-second processing bound on Git-transport publication routes.
    #[cfg(unix)]
    pub fn with_publication_processing_timeout(mut self, limit: std::time::Duration) -> Self {
        self.publication_processing_timeout = limit;
        self
    }

    /// Replaces the 12-second budget of one repository list.
    pub fn with_repository_list_budget(mut self, budget: std::time::Duration) -> Self {
        self.repository_list_budget = budget;
        self
    }
}

/// S3 when `AGENTSCM_OBJECTS_URL` is set, else the local directory. Blocking:
/// run it off the async runtime.
pub fn open_objects(local: &Path) -> Result<Arc<dyn ImmutableBackend>> {
    let lookup = |name: &str| std::env::var(name).ok();
    Ok(match s3_config(&lookup)? {
        Some(config) => {
            eprintln!("objects: s3");
            Arc::new(S3Backend::open(config)?)
        }
        None => {
            eprintln!("objects: local");
            Arc::new(LocalBackend::open(local)?)
        }
    })
}

const S3_SETTINGS: [&str; 5] = [
    "AGENTSCM_S3_ENDPOINT",
    "AGENTSCM_S3_REGION",
    "AGENTSCM_S3_ACCESS_KEY_ID",
    "AGENTSCM_S3_SECRET_ACCESS_KEY",
    "AGENTSCM_S3_SECRET_ACCESS_KEY_FILE",
];

/// `AGENTSCM_OBJECTS_URL=s3://bucket[/prefix]` plus `AGENTSCM_S3_*`. Secrets come
/// from the environment or a file, never a flag; errors never echo values.
fn s3_config(lookup: &impl Fn(&str) -> Option<String>) -> Result<Option<S3Config>> {
    // Fail closed: a blank URL or stray S3 settings must not silently mean local disk.
    let url = match lookup("AGENTSCM_OBJECTS_URL") {
        Some(url) if url.is_empty() => {
            return Err(HubError::Invalid("AGENTSCM_OBJECTS_URL is empty".into()));
        }
        Some(url) => url,
        None if S3_SETTINGS.iter().any(|name| lookup(name).is_some()) => {
            return Err(HubError::Invalid(
                "AGENTSCM_S3_* settings need AGENTSCM_OBJECTS_URL".into(),
            ));
        }
        None => return Ok(None),
    };
    let lookup = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
    let rest = url.strip_prefix("s3://").ok_or_else(|| {
        HubError::Invalid("AGENTSCM_OBJECTS_URL must be s3://bucket[/prefix]".into())
    })?;
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let region = lookup("AGENTSCM_S3_REGION").unwrap_or_else(|| "us-east-1".into());
    let secret_access_key = match (
        lookup("AGENTSCM_S3_SECRET_ACCESS_KEY_FILE"),
        lookup("AGENTSCM_S3_SECRET_ACCESS_KEY"),
    ) {
        (Some(_), Some(_)) => {
            return Err(HubError::Invalid(
                "set only one of AGENTSCM_S3_SECRET_ACCESS_KEY_FILE and AGENTSCM_S3_SECRET_ACCESS_KEY".into(),
            ));
        }
        (Some(path), None) => login::read_secret_file(&path, "AGENTSCM_S3_SECRET_ACCESS_KEY_FILE")?,
        (None, Some(secret)) => secret,
        (None, None) => {
            return Err(HubError::Invalid(
                "AGENTSCM_S3_SECRET_ACCESS_KEY_FILE or AGENTSCM_S3_SECRET_ACCESS_KEY is required with AGENTSCM_OBJECTS_URL".into(),
            ));
        }
    };
    let config = S3Config {
        endpoint: lookup("AGENTSCM_S3_ENDPOINT")
            .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com")),
        access_key_id: lookup("AGENTSCM_S3_ACCESS_KEY_ID").ok_or_else(|| {
            HubError::Invalid(
                "AGENTSCM_S3_ACCESS_KEY_ID is required with AGENTSCM_OBJECTS_URL".into(),
            )
        })?,
        region,
        bucket: bucket.to_owned(),
        prefix: prefix.trim_end_matches('/').to_owned(),
        secret_access_key,
    };
    config.validate()?;
    Ok(Some(config))
}

pub fn router(state: HubState) -> Router {
    router_with(state, Router::new())
}

/// [`router`] with `extra` routes from a program that embeds the Hub, served under the same body
/// and time bounds and error envelope as the Hub's own. A path both define panics at startup.
pub fn router_with(state: HubState, extra: Router<HubState>) -> Router {
    #[cfg(unix)]
    let workspace_routes = workspace::routes()
        .merge(workspace_http::routes())
        .merge(workspace_agent_tasks::routes())
        .merge(workspace_publication::status_routes());
    #[cfg(not(unix))]
    let workspace_routes = workspace::routes();
    let router = Router::new()
        .merge(http::routes())
        .merge(cooperation::routes())
        .merge(onboarding::routes())
        .merge(repo_setup::routes())
        .merge(slack::routes())
        .merge(change_record_http::routes())
        .merge(digest_http::routes())
        .merge(connection_transfer_http::routes())
        .merge(pr_context::routes())
        .merge(retention::routes())
        .merge(continuity::routes())
        .merge(promise_http::routes())
        .merge(skills::routes())
        .merge(external_runs::routes())
        .merge(work_http::routes())
        .merge(intent::routes())
        .merge(hook::routes())
        .merge(login::routes())
        .merge(mcp::routes())
        .merge(mcp_oauth::routes())
        .merge(publish::routes())
        .merge(sync::routes())
        .merge(landing::routes())
        .merge(workspace_routes)
        .merge(extra)
        .fallback(http::not_found);
    #[cfg(unix)]
    let publication = workspace_publication::routes();
    #[cfg(not(unix))]
    let publication = Router::new();
    let router = bounded(router, publication, &state);
    #[cfg(unix)]
    let router = router.merge(source_bounded(workspace_source_http::routes()));
    router
        .with_state(state)
        .layer(axum::middleware::map_response(http::envelope_response))
        .layer(axum::middleware::from_fn(access_log::access_log))
}

/// Source bundles may take [`workspace_source_http::BODY_TIMEOUT`] to arrive, longer than the
/// Hub-wide bound, so these routes get the body read plus the usual processing time.
#[cfg(unix)]
fn source_bounded(routes: Router<HubState>) -> Router<HubState> {
    routes
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(axum::middleware::from_fn(|request, next| {
            timeout_after(
                workspace_source_http::BODY_TIMEOUT + REQUEST_TIMEOUT,
                request,
                next,
            )
        }))
}

/// Applies the Hub-wide body and time bounds to `routes`, then merges `publication` behind
/// its own longer processing bound. Routes merged after a layer are not wrapped by it.
fn bounded(
    routes: Router<HubState>,
    publication: Router<HubState>,
    state: &HubState,
) -> Router<HubState> {
    let routes = routes
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(axum::middleware::from_fn(request_timeout));
    #[cfg(not(unix))]
    let _ = state;
    #[cfg(unix)]
    let publication = publication
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            workspace_publication::processing_timeout,
        ));
    routes.merge(publication)
}

/// Longest a request outside the publication and source groups may run; the notices long-poll caps at 25 seconds and uploads at 8 MiB.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

async fn request_timeout(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    timeout_after(REQUEST_TIMEOUT, request, next).await
}

async fn timeout_after(
    limit: std::time::Duration,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    tokio::time::timeout(limit, next.run(request))
        .await
        .unwrap_or_else(|_| axum::http::StatusCode::REQUEST_TIMEOUT.into_response())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[tokio::test]
    async fn a_handler_past_the_limit_gets_408() {
        let limit = std::time::Duration::from_millis(50);
        let app = Router::new()
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await
                }),
            )
            .route("/fast", axum::routing::get(|| async {}))
            .layer(axum::middleware::from_fn(move |request, next| {
                timeout_after(limit, request, next)
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let status = |path: &str| {
            let url = format!("http://{address}{path}");
            async move { reqwest::get(url).await.unwrap().status().as_u16() }
        };
        assert_eq!(status("/slow").await, 408);
        assert_eq!(status("/fast").await, 200);
    }

    /// A source upload may read its body for 60 seconds, so the 30-second Hub bound must not
    /// wrap it; every other route still gets 408 past 30 seconds.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn source_routes_outlast_the_hub_timeout() {
        use tower_service::Service;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let store = store::open(&format!("sqlite://{}", path.display())).unwrap();
        let objects = Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap());
        let state = HubState::new(store, objects);
        let slow = || {
            Router::new().route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(REQUEST_TIMEOUT + std::time::Duration::from_secs(10)).await
                }),
            )
        };
        let status = |router: Router<HubState>| {
            let mut app = router.with_state(state.clone());
            async move {
                let request = axum::extract::Request::get("/slow")
                    .body(axum::body::Body::empty())
                    .unwrap();
                app.call(request).await.unwrap().status().as_u16()
            }
        };
        assert_eq!(status(bounded(slow(), Router::new(), &state)).await, 408);
        assert_eq!(status(source_bounded(slow())).await, 200);
    }

    fn config(extra: &[(&str, &str)]) -> Result<Option<S3Config>> {
        let mut vars: HashMap<String, String> = [
            ("AGENTSCM_OBJECTS_URL", "s3://objects/team/a"),
            ("AGENTSCM_S3_ACCESS_KEY_ID", "key-id"),
            ("AGENTSCM_S3_SECRET_ACCESS_KEY", "secret-value"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        for (name, value) in extra {
            if value.is_empty() {
                vars.remove(*name);
            } else {
                vars.insert((*name).to_owned(), (*value).to_owned());
            }
        }
        s3_config(&|name| vars.get(name).cloned())
    }

    #[test]
    fn parses_the_s3_url_and_defaults() {
        let config = config(&[]).unwrap().unwrap();
        assert_eq!(
            (
                config.bucket.as_str(),
                config.prefix.as_str(),
                config.region.as_str()
            ),
            ("objects", "team/a", "us-east-1")
        );
        assert_eq!(config.endpoint, "https://s3.us-east-1.amazonaws.com");
        let config = self::config(&[("AGENTSCM_OBJECTS_URL", "s3://objects/")])
            .unwrap()
            .unwrap();
        assert_eq!(config.prefix, "");
        assert!(s3_config(&|_| None).unwrap().is_none());
        let stray = self::config(&[("AGENTSCM_OBJECTS_URL", "")]).err().unwrap();
        assert!(stray.to_string().contains("need AGENTSCM_OBJECTS_URL"));
        let blank = |name: &str| (name == "AGENTSCM_OBJECTS_URL").then(String::new);
        assert!(s3_config(&blank).is_err());
    }

    #[test]
    fn refuses_unsafe_or_incomplete_s3_settings() {
        for (name, value) in [
            ("AGENTSCM_OBJECTS_URL", "https://objects"),
            ("AGENTSCM_OBJECTS_URL", "s3://Bad_Bucket"),
            ("AGENTSCM_OBJECTS_URL", "s3://objects/a/../b"),
            ("AGENTSCM_S3_ENDPOINT", "http://s3.example.com"),
            ("AGENTSCM_S3_SECRET_ACCESS_KEY", ""),
            ("AGENTSCM_S3_ACCESS_KEY_ID", ""),
        ] {
            let error = config(&[(name, value)]).err().unwrap().to_string();
            assert!(
                !error.contains("secret-value") && !error.contains("Bad_Bucket"),
                "{error}"
            );
        }
        let both = config(&[("AGENTSCM_S3_SECRET_ACCESS_KEY_FILE", "/nonexistent")]);
        assert!(both.err().unwrap().to_string().contains("only one of"));
    }
}
