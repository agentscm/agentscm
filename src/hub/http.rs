//! Hub HTTP surface: health, bearer authentication and shared request helpers.
use std::net::SocketAddr;
use std::path::PathBuf;

use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequest, FromRequestParts, Json, Path, Query, RawQuery, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Router, extract::rejection::JsonRejection};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use super::access;
use super::error_envelope::{self, ErrorCode, ErrorEnvelope, InputProblem};
use super::login::{Login, LoginConfig};
use super::skill_workflow::{ReadError as SkillWorkflowReadError, SkillWorkflowRegistry};
use super::store::{self, Principal, agent_token_digest, unix_now, web_read_token_digest};
use super::sync::{self, Sync as GithubSync, SyncConfig};
use super::{HubError, HubState, Result, open_objects, router_with};

pub struct HubConfig {
    pub database_url: String,
    pub objects: PathBuf,
    pub bind: SocketAddr,
    pub public: bool,
    /// Days a shared-conversation body stays readable after upload.
    pub shared_conversation_retention_days: i64,
    /// Where browsers and forges reach this hub; default `http://<bind>`.
    pub public_url: Option<String>,
    /// Holds GitHub App credentials (mode 0700, created if absent).
    pub secrets: PathBuf,
    /// Seconds between GitHub polls, at least 10.
    pub poll_seconds: u64,
    /// How far back a branch's tip commit counts as recent.
    pub activity_days: i64,
}

pub fn routes() -> Router<HubState> {
    Router::new()
        .route("/v1/hub/health", get(health))
        // The path load balancers and `agentscm serve` use.
        .route("/health", get(health))
        .route("/v1/hub/whoami", get(whoami))
        .route("/v1/hub/skill-workflows", get(skill_workflows))
        .route("/v1/hub/skill-workflows/{run_id}", get(skill_workflow))
        .merge(super::owner_notice_http::routes())
        .merge(super::memory::routes())
}

/// Run blocking store work off the async runtime, bounded process-wide: waits up to
/// `state.store_wait_timeout` when configured, otherwise fails immediately with `Busy`.
pub async fn blocking<T: Send + 'static>(
    state: &HubState,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let started = std::time::Instant::now();
    let request = super::access_log::current();
    fn busy<E>(_: E) -> HubError {
        super::access_log::count_refused();
        HubError::Busy
    }
    let permit = if state.store_wait_timeout.is_zero() {
        state.permits.clone().try_acquire_owned().map_err(busy)?
    } else {
        tokio::time::timeout(
            state.store_wait_timeout,
            state.permits.clone().acquire_owned(),
        )
        .await
        .map_err(busy)?
        .map_err(busy)?
    };
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        // Wait covers the permit and the thread hand-off; run covers the closure, which on
        // PostgreSQL includes waiting for a pooled connection.
        let (waited, running) = (started.elapsed(), std::time::Instant::now());
        let result = work();
        if let Some(request) = request {
            request.add_pool(waited, running.elapsed());
        }
        // Every Hub path reaches the store through here, so each capacity refusal is recorded
        // once for the operator. The refused write already rolled back.
        if let Err(HubError::WorkCapacity(capacity)) = &result {
            super::capacity::record(&*store, capacity, unix_now());
        }
        result
    })
    .await
    .map_err(|_| HubError::Unavailable("blocking task failed".into()))?
}

pub async fn serve(config: HubConfig) -> Result<()> {
    serve_with(config, |state| Ok((state, Router::new()))).await
}

/// [`serve`] for a program that embeds the Hub. `customize` gets the configured state before any
/// background work starts and returns it, with routes to serve beside the Hub's own (see
/// [`super::router_with`]).
pub async fn serve_with(
    config: HubConfig,
    customize: impl FnOnce(HubState) -> Result<(HubState, Router<HubState>)>,
) -> Result<()> {
    if !config.bind.ip().is_loopback() && !config.public {
        return Err(HubError::Invalid(
            "binding a non-loopback address requires --public".into(),
        ));
    }
    let workflows = tokio::task::spawn_blocking(SkillWorkflowRegistry::from_env)
        .await
        .map_err(|_| HubError::Unavailable("startup task failed".into()))??;
    let url = config.database_url;
    let store = tokio::task::spawn_blocking(move || store::open(&url))
        .await
        .map_err(|_| HubError::Unavailable("startup task failed".into()))??;
    let local = config.objects;
    let objects = tokio::task::spawn_blocking(move || open_objects(&local))
        .await
        .map_err(|_| HubError::Unavailable("startup task failed".into()))??;
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .map_err(crate::Error::Io)?;
    eprintln!(
        "hub listening on {} (storage: {})",
        listener.local_addr().map_err(crate::Error::Io)?,
        store.backend()
    );
    let address = listener.local_addr().map_err(crate::Error::Io)?;
    let has_public_url = config.public_url.is_some();
    let public_url = config
        .public_url
        .unwrap_or_else(|| format!("http://{address}"));
    let login = Login::new(LoginConfig::from_lookup(&public_url, |name| {
        std::env::var(name).ok()
    })?)?;
    let providers = login.enabled();
    let signin = !providers.is_empty();
    eprintln!(
        "login providers: {}",
        if signin {
            providers.join(", ")
        } else {
            "none".into()
        }
    );
    if config.poll_seconds < 10 {
        return Err(HubError::Invalid(
            "--poll-seconds must be at least 10".into(),
        ));
    }
    sync::prepare_secrets_dir(&config.secrets, false)?;
    let secrets_dir = config.secrets.clone();
    let github = GithubSync::new(SyncConfig::from_lookup(
        &public_url,
        config.secrets,
        config.activity_days,
        |name| std::env::var(name).ok(),
    )?)?;
    let mut state = HubState::new(store.clone(), objects)
        .with_login(login)
        .with_sync(github)
        .with_skill_workflows(workflows)
        .with_shared_conversation_retention_days(config.shared_conversation_retention_days)?;
    // Read once, here: a bad file stops the Hub from starting, as a bad apps file does.
    let lookup = |name: &str| std::env::var(name).ok();
    state = state.with_store_concurrency_from_lookup(lookup)?;
    state.context_source = super::context_source::load(&lookup)?.map(std::sync::Arc::new);
    if state.context_source.is_some() {
        eprintln!("context source: registered");
    }
    state.memory_delivery = super::memory::delivery_from(&lookup)?;
    eprintln!(
        "memory delivery: {}",
        if state.memory_delivery { "on" } else { "off" }
    );
    state.min_client_version =
        super::onboarding::min_client_version_from_os(&|name| std::env::var_os(name))?;
    if let Some(ref min) = state.min_client_version {
        eprintln!("min client version: {min}");
    }
    // The waits sessions reported to the previous process: the list it left when it was stopped,
    // or, when it left none, not known. Their subagents are not known either way.
    let restoring = state.clone();
    tokio::task::spawn_blocking(move || {
        let waiting = restoring.onboarding.waiting();
        waiting.restore(&*restoring.store, unix_now());
        super::agent_messages::restore_sessions(&*restoring.store, unix_now());
    })
    .await
    .map_err(|_| HubError::Unavailable("startup task failed".into()))?;
    state.onboarding.subagents().started(unix_now());
    // An app dropped from the apps file loses its credentials for good, not only while absent.
    let revoker = state.clone();
    let revoked = tokio::task::spawn_blocking(move || revoker.revoke_dropped_apps())
        .await
        .map_err(|_| HubError::Unavailable("startup task failed".into()))??;
    if revoked > 0 {
        eprintln!("revoked {revoked} credential(s) of apps no longer registered");
    }
    if let Some(path) = std::env::var_os("AGENTSCM_WORKSPACE_FILE") {
        let config = super::workspace::WorkspaceConfig::from_file(PathBuf::from(path).as_path())?;
        #[cfg(unix)]
        let execution_database = config.database.with_extension("execution.sqlite");
        let workspace =
            tokio::task::spawn_blocking(move || super::workspace::Workspace::open(config, store))
                .await
                .map_err(|_| HubError::Unavailable("workspace startup failed".into()))??;
        state = state.with_workspace(workspace);
        #[cfg(unix)]
        if let Some(path) = std::env::var_os(super::workspace_execution::CONFIG_ENV) {
            let config = super::workspace_execution::ExecutionConfig::from_file(
                PathBuf::from(path).as_path(),
            )?;
            let workspace = state
                .workspace
                .clone()
                .ok_or_else(|| HubError::Unavailable("workspace startup failed".into()))?;
            let execution = tokio::task::spawn_blocking(move || {
                super::workspace_execution::ExecutionService::open(
                    &execution_database,
                    config,
                    workspace,
                )
            })
            .await
            .map_err(|_| HubError::Unavailable("execution startup failed".into()))??;
            state = state.with_workspace_execution(std::sync::Arc::new(execution));
        }
    } else if std::env::var_os("AGENTSCM_WORKSPACE_EXECUTION_FILE").is_some() {
        return Err(HubError::Invalid(
            "workspace execution requires AGENTSCM_WORKSPACE_FILE".into(),
        ));
    }
    #[cfg(not(unix))]
    if std::env::var_os("AGENTSCM_WORKSPACE_EXECUTION_FILE").is_some() {
        return Err(HubError::Invalid(
            "workspace execution is unsupported on this platform".into(),
        ));
    }
    if let Some(path) = std::env::var_os(super::slack::CONFIG_ENV).filter(|path| !path.is_empty()) {
        let slack = tokio::task::spawn_blocking(move || {
            super::slack::Slack::from_file(std::path::Path::new(&path))
        })
        .await
        .map_err(|_| HubError::Unavailable("Slack startup task failed".into()))??;
        state = state.with_slack(slack);
    }
    let (state, extra) = customize(state)?;
    let extra = extra.merge(super::local_page::routes_for(config.bind, config.public));
    sync::start(&state).await?;
    let has_github_or_public_url = has_public_url
        || [
            "AGENTSCM_GITHUB_URL",
            "AGENTSCM_GITHUB_API_URL",
            "AGENTSCM_GITHUB_APP_NAME",
            "AGENTSCM_GITHUB_APP_ORG",
            "AGENTSCM_GITHUB_PAT",
            "AGENTSCM_GITHUB_PAT_FILE",
        ]
        .iter()
        .any(|name| {
            std::env::var(name)
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
        });
    if signin || has_github_or_public_url {
        if let Err(error) = sync::bootstrap(&state, signin, |name| std::env::var(name).ok()).await {
            crate::hub::error_envelope::log_internal(&error);
        }
    } else {
        let _ = std::fs::remove_file(secrets_dir.join("bootstrap-setup-url"));
    }
    tokio::spawn(sync::poll_loop(state.clone(), config.poll_seconds));
    tokio::spawn(super::change_record_http::sweep_loop(state.clone()));
    tokio::spawn(super::work_compaction_loop(state.clone()));
    #[cfg(unix)]
    let execution_worker = state
        .workspace_execution
        .as_ref()
        .filter(|execution| execution.server_execution_enabled())
        .map(|execution| execution.clone().spawn_worker());
    let slack_worker = state
        .slack
        .as_ref()
        .map(|slack| slack.clone().spawn_worker(state.clone()));
    // A stopping Hub leaves its waits for the process that starts next, as soon as it is told to
    // stop: whoever stops it may not wait for the open calls to end, and a later save could
    // replace a list the next process already took.
    let stopping = state.clone();
    let stop = async move {
        crate::http_listener::shutdown_signal().await;
        save_waits(stopping).await;
    };
    crate::http_listener::serve(listener, router_with(state, extra), stop).await;
    if let Some(worker) = slack_worker {
        worker.abort();
    }
    #[cfg(unix)]
    if let Some(worker) = execution_worker {
        worker.abort();
    }
    Ok(())
}

/// Saves the waits of sessions, and how a Hub message reaches each, for the next Hub process. A
/// failure is logged and costs only what a Hub that died costs: those sessions read as not known
/// to wait, or as unreachable, until they call again.
async fn save_waits(state: HubState) {
    let saved = tokio::task::spawn_blocking(move || {
        let now = unix_now();
        let waits = state.onboarding.waiting().save(&*state.store, now);
        [
            waits,
            super::agent_messages::save_sessions(&*state.store, now),
        ]
    })
    .await;
    for error in saved.into_iter().flatten().filter_map(Result::err) {
        crate::hub::error_envelope::log_internal(&error);
    }
}

pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    /// Fields added to the body: a `message` people read, and what the kind needs.
    detail: serde_json::Map<String, serde_json::Value>,
    envelope: Box<ErrorEnvelope>,
}

impl ApiError {
    pub fn envelope(&self) -> &ErrorEnvelope {
        &self.envelope
    }

    pub fn new(status: StatusCode, code: &'static str) -> Self {
        let registered = ErrorCode::parse(code);
        // A forgotten registry entry fails tests, but never panics a request handler in production.
        debug_assert!(registered.is_some(), "unregistered Hub error code {code}");
        let registered = registered.unwrap_or_else(|| ErrorCode::for_status(status.as_u16()));
        Self {
            status,
            code: registered.as_str(),
            detail: serde_json::Map::new(),
            envelope: Box::new(error_envelope::from_code(registered)),
        }
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    /// A one-sentence reason and fix, shown to people as is.
    pub fn with_message(self, message: impl Into<String>) -> Self {
        self.with_field(
            "message",
            serde_json::Value::String(error_envelope::server_message(&message.into())),
        )
    }

    pub fn with_field(mut self, key: &str, value: serde_json::Value) -> Self {
        self.detail
            .insert(key.to_owned(), error_envelope::server_detail(&value));
        self
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn message(&self) -> Option<&str> {
        self.detail
            .get("message")
            .and_then(serde_json::Value::as_str)
    }

    pub fn invalid() -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request")
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found")
    }

    pub fn read_only() -> Self {
        Self::new(StatusCode::FORBIDDEN, "read_only")
    }

    pub fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden")
    }

    pub fn gone() -> Self {
        Self::new(StatusCode::GONE, "gone")
    }

    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized")
    }
}

impl From<HubError> for ApiError {
    fn from(error: HubError) -> Self {
        let envelope = error_envelope::from_hub_error(&error);
        Self {
            status: StatusCode::from_u16(envelope.status).expect("registered error status"),
            code: ErrorCode::parse(&envelope.code)
                .expect("registered error code")
                .as_str(),
            detail: serde_json::Map::new(),
            envelope: Box::new(envelope),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut envelope = self.envelope;
        if let Some(message) = self
            .detail
            .get("message")
            .and_then(serde_json::Value::as_str)
        {
            envelope.message = message.into();
        }
        envelope
            .details
            .extend(self.detail.into_iter().filter(|(key, _)| key != "message"));
        let reference = envelope.correlation_id.clone();
        let mut response = (self.status, Json(envelope)).into_response();
        response.extensions_mut().insert(EnvelopedResponse);
        if let Some(reference) = reference {
            response.headers_mut().insert(
                "x-agentscm-correlation-id",
                HeaderValue::from_str(&reference).expect("correlation header"),
            );
        }
        if self.status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

pub async fn not_found() -> ApiError {
    ApiError::not_found()
}

#[derive(Clone)]
struct EnvelopedResponse;

/// Keeps an intentional Hub-rendered HTML page (such as 400/403 sign-in results) from being
/// overwritten by the JSON error envelope middleware.
pub(super) fn preserve_html_page(response: &mut Response) {
    response.extensions_mut().insert(EnvelopedResponse);
}

pub async fn envelope_response(response: Response) -> Response {
    if (response.status().is_client_error() || response.status().is_server_error())
        && !response.headers().contains_key("x-agentscm-correlation-id")
        && response.extensions().get::<EnvelopedResponse>().is_none()
    {
        let mut envelope = ApiError::new(
            response.status(),
            ErrorCode::for_status(response.status().as_u16()).as_str(),
        )
        .into_response();
        for (name, value) in response.headers() {
            if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
                envelope.headers_mut().insert(name.clone(), value.clone());
            }
        }
        return envelope;
    }
    response
}

/// JSON request body; any failure is a 400 with a fixed body. Request types
/// must use `#[serde(deny_unknown_fields)]`.
pub struct JsonBody<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> std::result::Result<Self, ApiError> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|rejection: JsonRejection| {
                let mut error = ApiError::invalid();
                if let Some(field) = InputProblem::from_json_error(&rejection.body_text()) {
                    error.envelope.message = format!(
                        "Correct request field {}; use its documented name, presence and type.",
                        field.name
                    );
                    error.envelope.fields = Some(vec![field]);
                }
                error
            })
    }
}

/// A request authenticated by `Authorization: Bearer <agent token>`. Put it
/// before `JsonBody` in handler arguments so unauthenticated callers get 401
/// before any body is parsed. Mutating handlers must recheck the token inside
/// their own write transaction: it may be revoked after this check.
/// A read-only token is refused (403 `read_only`), so every route using this is agent-only.
pub struct Authenticated(pub Principal);

impl FromRequestParts<HubState> for Authenticated {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &HubState,
    ) -> std::result::Result<Self, ApiError> {
        let Reader(principal) = Reader::from_request_parts(parts, state).await?;
        if principal.read_only {
            return Err(ApiError::read_only());
        }
        Ok(Self(principal))
    }
}

/// Like [`Authenticated`] but also accepts a read-only token. It permits reads
/// and that person's catch-up delivery/acknowledgement state, never Work claims,
/// source changes or forge mutations.
pub struct Reader(pub Principal);

impl FromRequestParts<HubState> for Reader {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &HubState,
    ) -> std::result::Result<Self, ApiError> {
        let raw = bearer(parts)?;
        let digest = agent_token_digest(raw)?;
        let web_digest = web_read_token_digest(raw)?;
        let store = state.store.clone();
        let principal = blocking(state, move || {
            let now = unix_now();
            match store.authenticate(&digest, now)? {
                Some(principal) => Ok(Some(principal)),
                None => store.authenticate(&web_digest, now),
            }
        })
        .await?
        .ok_or_else(ApiError::unauthorized)?;
        // A token keeps the repository it was minted for; the embedder must still grant it now.
        access::token(state, principal)
            .await?
            .map(Self)
            .ok_or_else(access::not_granted)
    }
}

/// The secret from exactly one `Authorization: Bearer` header.
pub(super) fn bearer(parts: &Parts) -> std::result::Result<&str, ApiError> {
    crate::http_listener::bearer(&parts.headers).ok_or_else(ApiError::unauthorized)
}

async fn health(State(state): State<HubState>) -> Response {
    // Read before the store call, so a saturated pool still reports.
    let requests = super::access_log::summary(&state);
    let store = state.store.clone();
    let now = unix_now();
    match blocking(&state, move || {
        store.ping()?;
        // A failed refusal read is reported as unknown, not as an unhealthy store.
        Ok(store.capacity_refusals(now).ok())
    })
    .await
    {
        Ok(refusals) => {
            // Public, so a count and a time only: repositories and remedies need the admin route.
            let capacity = refusals.map(|rows| {
                json!({"recent_limits": rows.iter()
                        .filter(|r| r.at > now - super::capacity::RECENT_SECONDS).count(),
                    "last_refused_at": rows.first().map(|r| r.at)})
            });
            let mut body = json!({"status": "ok", "storage": state.store.backend(),
                "coordination": super::session::coordination(),
                "capacity": capacity,
                "requests": requests,
                "version": env!("CARGO_PKG_VERSION"),
                "commit": (!crate::BUILD_COMMIT.is_empty()).then_some(crate::BUILD_COMMIT)});
            if state.demo {
                body["demo"] = json!(true);
            }
            Json(body).into_response()
        }
        Err(error) => ApiError::from(error)
            .with_field("status", json!("unavailable"))
            .with_field("requests", requests)
            .into_response(),
    }
}

async fn whoami(
    State(state): State<HubState>,
    Reader(principal): Reader,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    let (hub, repository) = (
        state.clone(),
        super::work::WorkRepositoryScope::of(&principal),
    );
    // Unknown (null) rather than a failed identity check when the number cannot be read.
    let retention_days = blocking(&state, move || {
        hub.shared_conversation_retention_days(&repository)
    })
    .await
    .inspect_err(super::error_envelope::log_internal)
    .ok();
    // The `rep_` row a token bound to a forge repository id acts on, as validation evidence
    // routes require; null when the token has no id, this Hub has not connected it, or the
    // repository was renamed since the token was minted (those routes then refuse the token).
    let (store, host, id, name) = (
        state.store.clone(),
        principal.owner.identity.host.clone(),
        principal.repository_id,
        principal.repository.clone(),
    );
    let connected = match id {
        Some(id) => blocking(&state, move || store.repository_by_id(&host, id))
            .await?
            .filter(|repository| repository.full_name == name)
            .map(|repository| repository.id),
        None => None,
    };
    let owner = principal.owner;
    Ok(Json(json!({
        "shared_conversation_retention_days": retention_days,
        "cooperation_protocol": super::notices::PROTOCOL,
        "token": {
            "id": principal.token_id,
            "name": principal.name,
            "repository": principal.repository,
            "repository_id": principal.repository_id,
            "connected_repository": connected,
            "expires_at": principal.expires_at,
            "read_only": principal.read_only,
        },
        "owner": {
            "provider": owner.identity.provider,
            "host": owner.identity.host,
            "user_id": owner.identity.user_id,
            "login": owner.login,
        },
    })))
}

async fn skill_workflow(
    State(state): State<HubState>,
    Reader(principal): Reader,
    Path(run_id): Path<String>,
    RawQuery(raw): RawQuery,
) -> std::result::Result<Response, ApiError> {
    if raw.as_deref().is_some_and(|raw| !raw.is_empty()) {
        return Err(ApiError::invalid());
    }
    let registry = state.skill_workflows.clone();
    let scope = super::store::scope_of(&state, &principal).await?;
    let outcome = blocking(&state, move || Ok(registry.read(&scope, &run_id))).await?;
    match outcome {
        Ok(envelope) => Ok(Json(envelope).into_response()),
        Err(SkillWorkflowReadError::InvalidRunId) => Err(ApiError::invalid()),
        Err(SkillWorkflowReadError::NotFound) => Err(ApiError::not_found()),
        Err(SkillWorkflowReadError::Internal(detail)) => Err(HubError::Unavailable(detail).into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillWorkflowsQuery {
    before: Option<String>,
    q: Option<String>,
}

/// Parses a positive decimal cursor with no sign or leading zero.
pub(super) fn sequence_cursor(value: &str) -> std::result::Result<i64, ApiError> {
    if value.is_empty()
        || value.len() > 19
        || value.starts_with('0')
        || !value.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ApiError::invalid());
    }
    value.parse::<i64>().map_err(|_| ApiError::invalid())
}

async fn skill_workflows(
    State(state): State<HubState>,
    Reader(principal): Reader,
    query: std::result::Result<Query<SkillWorkflowsQuery>, QueryRejection>,
) -> std::result::Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::invalid())?;
    let before = query.before.as_deref().map(sequence_cursor).transpose()?;
    let search = super::store::search_text(query.q.as_deref())?;
    let registry = state.skill_workflows.clone();
    let scope = super::store::scope_of(&state, &principal).await?;
    let outcome = blocking(&state, move || {
        Ok(registry.page(&scope, before, search.as_deref()))
    })
    .await?;
    match outcome {
        Ok(envelope) => Ok(Json(envelope).into_response()),
        Err(SkillWorkflowReadError::InvalidRunId) => Err(ApiError::invalid()),
        Err(SkillWorkflowReadError::NotFound) => Err(ApiError::not_found()),
        Err(SkillWorkflowReadError::Internal(detail)) => Err(HubError::Unavailable(detail).into()),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use serde::Deserialize;

    use super::*;

    #[tokio::test]
    async fn missing_entropy_keeps_the_error_without_a_reference_or_rewrap() {
        let mut error = ApiError::from(HubError::Busy);
        error.envelope.correlation_id = None;
        let response = envelope_response(error.into_response()).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!response.headers().contains_key("x-agentscm-correlation-id"));
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "busy");
        assert!(body.get("correlation_id").is_none());
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        #[allow(dead_code)]
        name: String,
    }

    async fn parse(body: &str) -> std::result::Result<JsonBody<Strict>, ApiError> {
        let request = Request::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        JsonBody::from_request(request, &()).await
    }

    #[tokio::test]
    async fn json_body_rejects_unknown_fields_with_400() {
        assert!(parse(r#"{"name":"a"}"#).await.is_ok());
        let error = parse(r#"{"name":"a","extra":1}"#).await.err().unwrap();
        assert_eq!(error.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn checkpoint_definite_rejection_has_a_distinct_code_from_uncertain_conflicts() {
        let response = ApiError::from(HubError::WorkCheckpointSequenceConflict { current_seq: 17 })
            .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "work_checkpoint_sequence_conflict");
        assert_eq!(body["current_seq"], 17);
        assert_eq!(body["retryable"], false);
        let uncertain = ApiError::from(HubError::Invalid(
            "checkpoint receipt expired or work changed".into(),
        ))
        .into_response();
        assert_eq!(uncertain.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(uncertain.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "invalid_request");
        assert!(!body.to_string().contains("receipt expired"));
    }

    #[tokio::test]
    async fn work_capacity_has_an_actionable_public_error_code() {
        let refused = HubError::capacity(
            super::super::capacity::CapacityLimit::CoordinationRequests,
            None,
        );
        let response = ApiError::from(refused).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "work_storage_capacity");
        assert_eq!(body["limit"], "coordination_requests");
        // The agent clears this limit itself; compaction cannot.
        assert_eq!(body["recovery"]["action"], "inspect_work");
        let message = body["message"].as_str().unwrap();
        assert!(message.starts_with("Too many coordination requests are open: at most 8 are open per agent token, 25 per person and 100 per repository"), "{message}");
        assert!(
            message.contains("agentscm_coordination_withdraw"),
            "{message}"
        );
        assert!(!message.contains("compact"), "{message}");
        // Full storage still goes to the operator.
        let storage = crate::hub::error_envelope::from_hub_error(&HubError::capacity(
            super::super::capacity::CapacityLimit::WorkStorage,
            None,
        ));
        assert_eq!(
            storage.recovery.action,
            crate::hub::error_envelope::RecoveryAction::ContactOperator
        );
        assert!(storage.message.contains("compact"));
    }
}
