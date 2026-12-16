//! Computer credentials: issued at sign-in, they mint and renew their owner's agent tokens with
//! the repository role re-checked through the Hub's own connection credential, never a stored
//! user forge token. They are refused on every human-session and agent route.
use std::collections::HashSet;
use std::time::Duration;

use axum::Router;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{delete, get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::access::{self, Decision, Level};
use super::super::connection::ConnectedRepository;
use super::super::device::{
    DEVICE_AGENT_TOKEN_TTL_SECONDS, DEVICE_READ_TOKEN_TTL_SECONDS, Device, DevicePrincipal,
    Refusal, is_dynamic_oauth_client, validate_device_name,
};
use super::super::forge_api::ForgeApi;
use super::super::github::GhError;
use super::super::handoff::Via;
use super::super::http::{ApiError, JsonBody, bearer, blocking};
use super::super::repository_summary::{Facts, summarize};
use super::super::store::{
    NewAgentToken, Principal, User, agent_token_digest, device_digest, mint_web_read_token,
    unix_now, validate_agent_name, validate_repository,
};
use super::super::sync::find_repository;
use super::super::work::WorkOverviewQuery;
use super::super::{HubError, HubState, Result};
use super::{ApiResult, Human, Login, bearer_human_session, bind_bearer_session, random_hex};
use crate::team::auth::generate_secret;

pub(super) fn routes() -> Router<HubState> {
    Router::new()
        .route("/v1/hub/device", get(status).delete(sign_out))
        .route("/v1/hub/device/name", post(rename))
        .route("/v1/hub/device/tokens", post(mint))
        .route("/v1/hub/device/tokens/{id}", delete(revoke_token))
        .route("/v1/hub/session/read-token", post(web_read_token))
        .route("/v1/hub/session/repositories", get(session_repositories))
        .route("/v1/hub/session/value-metrics", get(session_value_metrics))
        .route("/v1/hub/device/repositories", get(device_repositories))
        .route(
            "/v1/hub/standup/repositories",
            get(agent_repositories_route),
        )
        .route("/v1/hub/devices", get(list).post(enroll))
        .route("/v1/hub/devices/{id}", delete(revoke))
        .route("/v1/hub/cloud-credentials", post(create_cloud_credential))
        .route("/v1/hub/admin/devices", get(admin_devices))
        .route("/v1/hub/admin/repositories", get(admin_repositories))
        .route("/v1/hub/admin/sign-in-refusals", get(admin_refusals))
        .route(
            "/v1/hub/admin/capacity-refusals",
            get(admin_capacity_refusals),
        )
}

/// Why a mint was refused: a kind, or a role from [`super::missing_role`].
#[derive(Debug, PartialEq, Eq)]
pub(in crate::hub) enum Denial {
    Kind(&'static str),
    Role((&'static str, &'static str, &'static str)),
}

/// A refusal people read as is: the reason and the one fix.
fn refused(kind: &'static str) -> ApiError {
    refused_about(kind, "this repository", "the forge")
}

fn refused_about(kind: &'static str, repository: &str, forge: &str) -> ApiError {
    let (status, message) = match kind {
        "sign_in_required" => (
            StatusCode::UNAUTHORIZED,
            "This computer isn't signed in to this Hub any more; run agentscm hub login".to_owned(),
        ),
        "permission_unavailable" => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "{forge} didn't answer the Hub's access check; nothing changed, so try again in a minute"
            ),
        ),
        "not_connected" => (
            StatusCode::FORBIDDEN,
            format!("{repository} isn't connected to this Hub yet; ask a Hub admin to connect it"),
        ),
        "access_check_unavailable" => (
            StatusCode::FORBIDDEN,
            format!(
                "The Hub can't check your access to {repository}; ask a Hub admin to check that repository's connection"
            ),
        ),
        "not_allowed" => (StatusCode::FORBIDDEN, super::NOT_ALLOWED.to_owned()),
        _ => (StatusCode::FORBIDDEN, super::DISABLED.to_owned()),
    };
    ApiError::new(status, kind).with_message(message)
}

/// A live credential from a raw bearer secret: a computer's, or a connected app's whose app is
/// still registered.
pub(in crate::hub) async fn credential_from_bearer(
    raw: &str,
    state: &HubState,
) -> ApiResult<DevicePrincipal> {
    credential_from_bearer_with_touch(raw, state, true).await
}

pub(in crate::hub) async fn credential_from_bearer_with_touch(
    raw: &str,
    state: &HubState,
    touch: bool,
) -> ApiResult<DevicePrincipal> {
    let digest = device_digest(raw).map_err(|_| refused("sign_in_required"))?;
    let store = state.store.clone();
    let found = blocking(state, move || {
        store.authenticate_device(&digest, unix_now(), touch)
    })
    .await?;
    match found {
        None => Err(refused("sign_in_required")),
        // A static app the operator no longer registers loses its credentials.
        // Dynamically registered OAuth clients (`dcr_*`) are persisted in the store instead.
        Some(device)
            if device.app_id.as_deref().is_some_and(|app| {
                !is_dynamic_oauth_client(app) && state.login.app(app).is_none()
            }) =>
        {
            Err(refused("sign_in_required"))
        }
        Some(device) if device.owner.disabled => Err(refused("user_disabled")),
        Some(device) => Ok(device),
    }
}

/// A live credential from `Authorization: Bearer <secret>`: a computer's, or a connected app's
/// whose app is still registered.
async fn credential(parts: &Parts, state: &HubState) -> ApiResult<DevicePrincipal> {
    credential_from_bearer(bearer(parts)?, state).await
}

/// A live computer credential. A connected app's is refused (403 `app_not_allowed`).
pub(super) struct DeviceAuth(DevicePrincipal);

impl FromRequestParts<HubState> for DeviceAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &HubState,
    ) -> std::result::Result<Self, ApiError> {
        let device = credential(parts, state).await?;
        if device.app_id.is_some() {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "app_not_allowed").with_message(
                "A connected app only reads, mints read-only tokens and answers requests for its person",
            ));
        }
        if device.is_cloud() {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "cloud_not_allowed").with_message(
                "A cloud credential can only mint repository tokens and coordinate allowed repositories",
            ));
        }
        Ok(Self(device))
    }
}

/// A live computer credential or a connected app's: the routes an app may also call.
struct DeviceOrApp(DevicePrincipal);

impl FromRequestParts<HubState> for DeviceOrApp {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &HubState,
    ) -> std::result::Result<Self, ApiError> {
        credential(parts, state).await.map(Self)
    }
}

/// The owner and `via` of a connected app's credential (`via` None for a read-only app); None for
/// anything that is not a live app credential, so the caller can try its other sign-ins.
pub(super) async fn app_credential(
    parts: &Parts,
    state: &HubState,
) -> ApiResult<Option<(User, Option<Via>)>> {
    match credential(parts, state).await {
        Ok(device) => Ok(device
            .app_id
            .as_deref()
            .and_then(|app| state.login.app(app))
            .map(|app| (device.owner, app.via.map(|(via, _)| via)))),
        Err(error) if error.code() == "sign_in_required" => Ok(None),
        Err(error) => Err(error),
    }
}

/// A human session or a computer credential: the routes a person uses about their computers.
pub(in crate::hub) enum Owner {
    Human(Human),
    Device(DevicePrincipal),
}

impl Owner {
    pub(in crate::hub) fn user(&self) -> &User {
        match self {
            Self::Human(human) => &human.user,
            Self::Device(device) => &device.owner,
        }
    }
}

impl FromRequestParts<HubState> for Owner {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &HubState,
    ) -> std::result::Result<Self, ApiError> {
        // The web page's cookie sign-in, with its CSRF check.
        if !parts
            .headers
            .contains_key(axum::http::header::AUTHORIZATION)
        {
            return super::HumanSession::from_request_parts(parts, state)
                .await
                .map(|super::HumanSession(human)| Self::Human(human));
        }
        let raw = bearer(parts)?;
        match bearer_human_session(state, raw).await {
            Ok(Some(human)) => return Ok(Self::Human(human)),
            Ok(None) => {}
            Err(error) if error.envelope().status == 401 => {}
            Err(error) => return Err(error),
        }
        DeviceAuth::from_request_parts(parts, state)
            .await
            .map(|DeviceAuth(device)| Self::Device(device))
    }
}

/// What a client asks for with a sign-in: a new computer, optionally replacing the one whose
/// credential it still holds.
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeviceRequest {
    /// Default: "<login>'s computer".
    #[serde(default)]
    pub(super) name: Option<String>,
    /// The secret of this computer's previous credential; only that computer is replaced.
    #[serde(default)]
    pub(super) replaces: Option<String>,
}

/// Creates a computer for `user` and returns `{id, secret, name}`; the secret is shown once.
/// `app` issues a connected app's credential instead. Never from a request body.
pub(super) async fn issue(
    state: &HubState,
    user: &User,
    request: DeviceRequest,
    app: Option<&str>,
    mcp_write: bool,
) -> ApiResult<Value> {
    let name = match request.name {
        Some(name) => name,
        None => format!("{}'s computer", user.login)
            .chars()
            .take(64)
            .collect(),
    };
    validate_device_name(&name).map_err(|_| ApiError::invalid())?;
    let secret = random_hex()?;
    let digest = device_digest(&secret)?;
    let (store, owner, stored) = (state.store.clone(), user.id.clone(), name.clone());
    let (replaces, workspace) = (request.replaces, state.workspace.clone());
    let app = app.map(str::to_owned);
    let (id, replaced) = blocking(state, move || {
        let now = unix_now();
        // A credential that is not this person's live computer replaces nothing.
        let replaced = match replaces.as_deref().map(device_digest) {
            Some(Ok(old)) => store
                .authenticate_device(&old, now, true)?
                .filter(|device| {
                    device.owner.id == owner && device.app_id.is_none() && !device.is_cloud()
                })
                .map(|device| device.device_id),
            _ => None,
        };
        // Replacing revokes agent tokens, so it waits for native actions as revocation does.
        let operation = || {
            store.insert_device_with_mcp_write(
                &owner,
                &stored,
                &digest,
                replaced.as_deref(),
                app.as_deref(),
                mcp_write,
                now,
            )
        };
        let id = match (&workspace, &replaced) {
            (Some(workspace), Some(_)) => workspace.with_identity_change(operation),
            _ => operation(),
        }?;
        Ok((id, replaced))
    })
    .await?;
    if let Some(replaced) = replaced {
        state.login.drop_sessions_of_device(&replaced);
    }
    Ok(json!({"id": id, "secret": secret, "name": name}))
}

/// Records a refusal for administrators. Best effort: a refusal is never turned into success.
pub(super) async fn record_refusal(state: &HubState, user: &User, reason: &str, via: &'static str) {
    let refusal = Refusal {
        provider: user.identity.provider.clone(),
        host: user.identity.host.clone(),
        forge_user_id: user.identity.user_id,
        login: user.login.clone(),
        reason: reason.to_owned(),
        via: via.to_owned(),
        at: unix_now(),
        count: 1,
    };
    let store = state.store.clone();
    if blocking(state, move || store.record_refusal(&refusal))
        .await
        .is_err()
    {
        eprintln!("hub: a sign-in refusal was not recorded");
    }
}

fn device_json(device: &Device, current: Option<&str>) -> Value {
    json!({"id": device.id, "name": device.name, "kind": device.kind.as_str(),
    "allowed_repositories": device.allowed_repositories,
    "created_at": device.created_at,
    "last_used_at": device.last_used_at, "revoked_at": device.revoked_at,
    "current": current == Some(device.id.as_str()), "repositories": device.repositories,
    // A connected app's credential is named after its app, and keeps that name.
    "app": device.app_id.as_ref().map(|id| {
        if is_dynamic_oauth_client(id) {
            json!({"id": id, "name": device.name, "mcp_write": device.mcp_write})
        } else {
            json!({"id": id, "name": device.name})
        }
    })})
}

async fn status(DeviceOrApp(device): DeviceOrApp) -> Json<Value> {
    Json(json!({
        "device": {"id": device.device_id, "name": device.name, "kind": device.kind.as_str(),
            "allowed_repositories": device.allowed_repositories,
            "created_at": device.created_at, "last_used_at": device.last_used_at},
        "user": super::user_json(&device.owner),
    }))
}

async fn sign_out(
    State(state): State<HubState>,
    DeviceOrApp(device): DeviceOrApp,
) -> ApiResult<StatusCode> {
    if device.is_cloud() {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "cloud_not_allowed").with_message(
            "Revoke a cloud credential from your account or computer (`agentscm hub cloud-token revoke`), not from inside a cloud environment",
        ));
    }
    revoke_device(
        &state,
        device.device_id.clone(),
        Some(device.owner.id),
        device.device_id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloudCredentialBody {
    name: String,
    #[serde(default)]
    repositories: Option<Vec<String>>,
}

/// Creates a dedicated long-lived cloud credential (`kind = "cloud"`, 90-day sliding idle expiry,
/// mint-only, optional repository allowlist). Accepts both CLI Bearer sessions and web cookies
/// with CSRF so users can create cloud credentials from either `agentscm hub cloud-token create`
/// or the Hosted web UI.
async fn create_cloud_credential(
    State(state): State<HubState>,
    super::HumanSession(human): super::HumanSession,
    JsonBody(body): JsonBody<CloudCredentialBody>,
) -> ApiResult<Response> {
    validate_device_name(&body.name).map_err(ApiError::from)?;
    let allowed = body
        .repositories
        .as_deref()
        .map(super::super::device::validate_allowed_repositories)
        .transpose()
        .map_err(ApiError::from)?;
    let decision = access::decide(&state, &human.user).await?;
    admitted(&state, &human.user, &decision, "cloud_credential").await?;
    let secret = random_hex()?;
    let digest = device_digest(&secret)?;
    let now = unix_now();
    let (store, owner, name, allowed_for_store) = (
        state.store.clone(),
        human.user.id.clone(),
        body.name.clone(),
        allowed.clone(),
    );
    let id = blocking(&state, move || {
        store.insert_cloud_credential(&owner, &name, &digest, allowed_for_store.as_deref(), now)
    })
    .await?;
    let mut response = (
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "name": body.name,
            "kind": "cloud",
            "allowed_repositories": allowed,
            "credential": secret,
            "created_at": now,
        })),
    )
        .into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameBody {
    name: String,
}

async fn rename(
    State(state): State<HubState>,
    DeviceAuth(device): DeviceAuth,
    JsonBody(body): JsonBody<RenameBody>,
) -> ApiResult<StatusCode> {
    validate_device_name(&body.name).map_err(|_| ApiError::invalid())?;
    let store = state.store.clone();
    blocking(&state, move || {
        store.rename_device(&device.device_id, &device.owner.id, &body.name)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A person with a live session enrolls this computer without signing in again.
async fn enroll(
    State(state): State<HubState>,
    super::HumanSession(human): super::HumanSession,
    JsonBody(body): JsonBody<DeviceRequest>,
) -> ApiResult<Response> {
    // A web page never holds a computer credential: it would outlive the page's sign-in.
    if human.browser.is_some() {
        return Err(super::forbidden()
            .with_message("A computer signs in with `agentscm hub login`, not from a web page"));
    }
    // Only a sign-in from before computers had credentials enrolls one: a session that came
    // with a computer cannot add another after that computer was revoked.
    if human.device.is_some() {
        return Err(
            ApiError::new(StatusCode::FORBIDDEN, "device_revoked").with_message(
                "This computer was removed from your account; sign in again to add it back",
            ),
        );
    }
    let digest = human.digest.as_ref().ok_or_else(ApiError::unauthorized)?;
    let device = issue(&state, &human.user, body, None, false).await?;
    // The session now came with this computer: it cannot enroll another, and revoking this one
    // ends it.
    bind_bearer_session(&state, &human.user.id, digest, human.expires_at, &device).await?;
    Ok((StatusCode::CREATED, Json(json!({"device": device}))).into_response())
}

async fn list(State(state): State<HubState>, owner: Owner) -> ApiResult<Json<Value>> {
    let current = match &owner {
        Owner::Device(device) => Some(device.device_id.clone()),
        Owner::Human(_) => None,
    };
    let (store, id) = (state.store.clone(), owner.user().id.clone());
    let devices = blocking(&state, move || store.devices(Some(&id), unix_now())).await?;
    let devices: Vec<_> = devices
        .iter()
        .map(|device| device_json(device, current.as_deref()))
        .collect();
    Ok(Json(json!({"devices": devices})))
}

pub(super) async fn revoke_device(
    state: &HubState,
    device: String,
    owner: Option<String>,
    by: String,
) -> ApiResult<bool> {
    let (store, revoked_id) = (state.store.clone(), device.clone());
    let workspace = state.workspace.clone();
    let revoked = blocking(state, move || {
        let operation = || store.revoke_device(&device, owner.as_deref(), &by, unix_now());
        match workspace {
            Some(workspace) => workspace.with_identity_change(operation),
            None => operation(),
        }
    })
    .await?;
    if revoked {
        state.login.drop_sessions_of_device(&revoked_id);
    }
    Ok(revoked)
}

/// The owner (or an administrator's session) revokes a computer and every token it minted.
async fn revoke(
    State(state): State<HubState>,
    owner: Owner,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let (scope, by) = match &owner {
        Owner::Device(device) if device.device_id == id => return Err(ApiError::invalid()),
        Owner::Device(device) => (Some(device.owner.id.clone()), device.device_id.clone()),
        Owner::Human(human) if human.admin => (None, human.user.id.clone()),
        Owner::Human(human) => (Some(human.user.id.clone()), human.user.id.clone()),
    };
    if revoke_device(&state, id, scope, by).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MintBody {
    name: String,
    repository: String,
    #[serde(default)]
    read_only: bool,
    /// Asked by auto-connect for a checkout that had no connection.
    #[serde(default)]
    auto: bool,
}

/// Mint or renew an agent token. Every call re-checks the allow list and the person's current
/// role on the repository; a refusal mints nothing and leaves the current token alone.
async fn mint(
    State(state): State<HubState>,
    DeviceOrApp(device): DeviceOrApp,
    JsonBody(body): JsonBody<MintBody>,
) -> ApiResult<Response> {
    // A read-only app reads through its own credential; even a read-only token could ack the
    // person's catch-up.
    if let Some(app) = device.app_id.as_deref()
        && state.login.app(app).is_none_or(|app| app.via.is_none())
    {
        return Err(
            ApiError::new(StatusCode::FORBIDDEN, "app_cannot_answer").with_message(
                "This connected app only reads; it can't answer for its person or change anything",
            ),
        );
    }
    // A connected app reads as its person; it never holds a token an agent could act with.
    if device.app_id.is_some() && (!body.read_only || body.auto) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "app_read_only")
            .with_message("A connected app mints read-only tokens only; send read_only: true"));
    }
    validate_agent_name(&body.name)?;
    validate_repository(&body.repository)?;
    if !device.allows_repository(&body.repository) {
        return Err(
            ApiError::new(StatusCode::FORBIDDEN, "repository_not_allowed").with_message(format!(
                "This cloud credential is not scoped to {}",
                body.repository
            )),
        );
    }
    let owner = device.owner.clone();
    let need = if body.read_only {
        Level::Read
    } else {
        Level::Contribute
    };
    let repo = mint_check(&state, &owner, &body.repository, "device_mint", need).await?;
    let secret = generate_secret().map_err(|_| HubError::Unavailable("random source".into()))?;
    let ttl = if body.read_only {
        DEVICE_READ_TOKEN_TTL_SECONDS
    } else {
        DEVICE_AGENT_TOKEN_TTL_SECONDS
    };
    let token = NewAgentToken {
        owner: owner.id.clone(),
        name: body.name.clone(),
        repository: repo.full_name.clone(),
        digest: agent_token_digest(secret.expose())?,
        expires_at: unix_now() + ttl,
        repository_id: Some(repo.repository_id),
        read_only: body.read_only,
    };
    let (store, device_id, expires_at) = (
        state.store.clone(),
        device.device_id.clone(),
        token.expires_at,
    );
    let id = blocking(&state, move || {
        store.insert_device_token(&token, &device_id, body.auto)
    })
    .await
    .map_err(|error| match error {
        HubError::Unauthorized => refused("sign_in_required"),
        error => error.into(),
    })?;
    let reply = json!({"id": id, "token": secret.expose(), "name": body.name,
        "repository": repo.full_name, "repository_id": repo.repository_id,
        "expires_at": expires_at, "read_only": body.read_only, "device_id": device.device_id});
    Ok((StatusCode::CREATED, Json(reply)).into_response())
}

/// The connected repository `repository` when `owner` may act on it at `need` now: the allow
/// list and their current role, checked for every mint and every change a web page makes. A
/// refusal is recorded under `via`.
pub(in crate::hub) async fn mint_check(
    state: &HubState,
    owner: &User,
    repository: &str,
    via: &'static str,
    need: Level,
) -> ApiResult<ConnectedRepository> {
    let (repo, level) = mint_level(state, owner, repository, via).await?;
    if level < need {
        record_refusal(state, owner, "read_only", via).await;
        return Err(ApiError::read_only().with_message(format!(
            "You can read {} but not change anything in it",
            repo.full_name
        )));
    }
    Ok(repo)
}

/// [`mint_check`] for reading, and whether `owner` administers the repository.
pub(in crate::hub) async fn mint_access(
    state: &HubState,
    owner: &User,
    repository: &str,
    via: &'static str,
) -> ApiResult<(ConnectedRepository, bool)> {
    mint_level(state, owner, repository, via)
        .await
        .map(|(repo, level)| (repo, level == Level::Administer))
}

/// [`mint_access`] for the repository the token was issued for, found by its stable forge id
/// when the token has one, so a rename or a name another repository took cannot change which
/// repository is judged.
pub(in crate::hub) async fn token_access(
    state: &HubState,
    principal: &Principal,
    via: &'static str,
) -> ApiResult<(ConnectedRepository, bool)> {
    let owner = &principal.owner;
    let decision = access::decide(state, owner).await?;
    admitted(state, owner, &decision, via).await?;
    let (store, who) = (state.store.clone(), principal.clone());
    let forge = super::forge_name(&owner.identity.provider);
    let Some(repo) = blocking(state, move || {
        find_repository(
            &*store,
            &who.owner.identity.host,
            &who.repository,
            who.repository_id,
        )
    })
    .await?
    else {
        return Err(refused_about("not_connected", &principal.repository, forge));
    };
    selected_level(state, owner, &decision, repo, via, forge)
        .await
        .map(|(repo, level)| (repo, level == Level::Administer))
}

/// [`mint_check`] at [`Level::Read`] for a page's poll, and for a person's own dismissals: a role
/// answer kept within [`ROLE_CHECK_TTL_SECONDS`] that `owner` may contribute stands in for asking
/// the forge again. The allow list is still checked on every call.
pub(in crate::hub) async fn read_check(
    state: &HubState,
    owner: &User,
    repository: &str,
    via: &'static str,
) -> ApiResult<ConnectedRepository> {
    let decision = access::decide(state, owner).await?;
    let rules = matches!(decision, Decision::HubRules);
    if rules {
        let (store, host, named) = (
            state.store.clone(),
            owner.identity.host.clone(),
            repository.to_owned(),
        );
        if let Some(repo) = blocking(state, move || store.repository_named(&host, &named)).await?
            && cached_role(&state.login, &owner.id, &repo, unix_now()) == Some(true)
        {
            admitted(state, owner, &decision, via).await?;
            return Ok(repo);
        }
    }
    let (repo, level) = decided_level(state, owner, &decision, repository, via).await?;
    // The cache's `true` means "may contribute" (see [`readable`]), so a read-only answer is not kept.
    if rules && level >= Level::Contribute {
        remember_role(&state.login, &owner.id, &repo, true, unix_now());
    }
    Ok(repo)
}

/// [`mint_check`] at [`Level::Contribute`] for zero-binary HTTP hooks using a computer/cloud
/// credential: a role answer kept within [`ROLE_CHECK_TTL_SECONDS`] stands in for asking the
/// forge again, while the allow list and any embedder [`access::Access`] are checked on every call.
pub(in crate::hub) async fn contribute_check_cached(
    state: &HubState,
    owner: &User,
    repository: &str,
    via: &'static str,
) -> ApiResult<ConnectedRepository> {
    let decision = access::decide(state, owner).await?;
    let rules = matches!(decision, Decision::HubRules);
    if rules {
        let (store, host, named) = (
            state.store.clone(),
            owner.identity.host.clone(),
            repository.to_owned(),
        );
        if let Some(repo) = blocking(state, move || store.repository_named(&host, &named)).await?
            && cached_role(&state.login, &owner.id, &repo, unix_now()) == Some(true)
        {
            admitted(state, owner, &decision, via).await?;
            return Ok(repo);
        }
    }
    let (repo, level) = decided_level(state, owner, &decision, repository, via).await?;
    if level < Level::Contribute {
        record_refusal(state, owner, "read_only", via).await;
        return Err(ApiError::read_only().with_message(format!(
            "You can read {} but not change anything in it",
            repo.full_name
        )));
    }
    if rules {
        remember_role(&state.login, &owner.id, &repo, true, unix_now());
    }
    Ok(repo)
}

/// The connected repository `repository` and what `owner` may do on it now (see
/// [`repository_access`]).
pub(in crate::hub) async fn mint_level(
    state: &HubState,
    owner: &User,
    repository: &str,
    via: &'static str,
) -> ApiResult<(ConnectedRepository, Level)> {
    let decision = access::decide(state, owner).await?;
    decided_level(state, owner, &decision, repository, via).await
}

/// [`mint_level`] with the embedder's answer already read.
async fn decided_level(
    state: &HubState,
    owner: &User,
    decision: &Decision,
    repository: &str,
    via: &'static str,
) -> ApiResult<(ConnectedRepository, Level)> {
    admitted(state, owner, decision, via).await?;
    let identity = &owner.identity;
    let (store, host, named) = (
        state.store.clone(),
        identity.host.clone(),
        repository.to_owned(),
    );
    let forge = super::forge_name(&identity.provider);
    let Some(repo) = blocking(state, move || store.repository_named(&host, &named)).await? else {
        return Err(match fork_parent(state, owner, repository).await {
            Some(parent) => refused_about("not_connected", repository, forge)
                .with_message(format!(
                    "{repository} isn't connected to this Hub, but it is a fork of {parent}, which is; make {parent} this checkout's origin remote to coordinate"
                ))
                .with_field("fork_of", json!(parent)),
            None => refused_about("not_connected", repository, forge),
        });
    };
    selected_level(state, owner, decision, repo, via, forge).await
}

/// What `owner` may do on the already selected `repo`, refusing and recording as a mint does.
async fn selected_level(
    state: &HubState,
    owner: &User,
    decision: &Decision,
    repo: ConnectedRepository,
    via: &'static str,
    forge: &'static str,
) -> ApiResult<(ConnectedRepository, Level)> {
    let level = match repository_level(state, owner, &repo, decision).await {
        Ok(level) => level,
        Err(Denial::Role(role)) => {
            record_refusal(state, owner, "insufficient_role", via).await;
            return Err(super::insufficient_role(
                &owner.login,
                &repo.full_name,
                role,
            ));
        }
        Err(Denial::Kind(kind)) => {
            if kind != "permission_unavailable" && kind != "not_connected" {
                record_refusal(state, owner, kind, via).await;
            }
            return Err(refused_about(kind, &repo.full_name, forge));
        }
    };
    Ok((repo, level))
}

/// Refuses someone the allow list, or the embedder's [`access::Access`], leaves out, recording
/// it under `via`. Hub admins are never refused here.
pub(super) async fn allow_listed(
    state: &HubState,
    owner: &User,
    via: &'static str,
) -> ApiResult<()> {
    let decision = access::decide(state, owner).await?;
    admitted(state, owner, &decision, via).await
}

/// [`allow_listed`] with the embedder's answer already read.
async fn admitted(
    state: &HubState,
    owner: &User,
    decision: &Decision,
    via: &'static str,
) -> ApiResult<()> {
    let (identity, login) = (&owner.identity, &state.login);
    if login.is_admin(&identity.provider, identity.user_id, &owner.login) {
        return Ok(());
    }
    let allowed = match decision {
        Decision::HubRules => {
            !login.has_allow_list()
                || login.is_allowed(&identity.provider, identity.user_id, &owner.login)
        }
        Decision::Refused => false,
        Decision::Granted(_) => true,
    };
    if !allowed {
        record_refusal(state, owner, "not_allowed", via).await;
        return Err(refused("not_allowed"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadTokenBody {
    repository: String,
}

/// A 30-minute read-only token for the Hub's own web pages, so a web sign-in reads the
/// dashboard without a pasted token. Only the cookie sign-in (with its CSRF token) asks, under
/// the same checks as a computer's mint.
async fn web_read_token(
    State(state): State<HubState>,
    super::HumanSession(human): super::HumanSession,
    JsonBody(body): JsonBody<ReadTokenBody>,
) -> ApiResult<Response> {
    if human.browser.is_none() {
        return Err(super::forbidden().with_message(
            "Only the Hub's web pages ask for this; agents get tokens through this computer's sign-in",
        ));
    }
    validate_repository(&body.repository)?;
    let repo = mint_check(
        &state,
        &human.user,
        &body.repository,
        "web_read_token",
        Level::Read,
    )
    .await?;
    let store = state.store.clone();
    let owner = human.user.id.clone();
    let (secret, expires_at) = blocking(&state, move || {
        let (_, secret, expires_at) = mint_web_read_token(
            &*store,
            &owner,
            &repo.full_name,
            repo.repository_id,
            DEVICE_READ_TOKEN_TTL_SECONDS,
        )?;
        Ok((secret.expose().to_owned(), expires_at))
    })
    .await?;
    let reply = json!({"token": secret, "expires_at": expires_at});
    Ok((StatusCode::CREATED, Json(reply)).into_response())
}

/// At most this many role checks of one repository list are with the forge at once.
const LIST_CONCURRENCY: usize = 8;
/// The whole repository list (access decision, forge role checks and per-repository counts) stops
/// after this long, under the web UI's 15 second timeout.
pub(in crate::hub) const LIST_BUDGET: Duration = Duration::from_secs(12);
/// Live intents and sessions read per repository for its counts.
const LIST_LIVE_LIMIT: usize = 500;

/// What one of a person's repository lists shows.
struct Listed {
    /// The connected repositories on their Git host they can read now, at most
    /// [`super::MAX_SIGN_IN_PROBES`].
    repositories: Vec<ConnectedRepository>,
    /// How many the forge could not answer for in time.
    unchecked: usize,
    /// False when there were more than could be checked.
    complete: bool,
    /// Hub ids of those they may only read.
    read_only: HashSet<String>,
}

/// [`Listed`] for `owner`: every repository on their Git host that passes [`readable`], or,
/// with an embedder, the ones it grants there.
async fn listed(
    state: &HubState,
    owner: &User,
    decision: &Decision,
    deadline: tokio::time::Instant,
) -> ApiResult<Listed> {
    listed_filtered(state, owner, decision, None, deadline).await
}

async fn listed_filtered(
    state: &HubState,
    owner: &User,
    decision: &Decision,
    allowed_repositories: Option<&[String]>,
    deadline: tokio::time::Instant,
) -> ApiResult<Listed> {
    let host = owner.identity.host.clone();
    let mut read_only = HashSet::new();
    let mut candidates = match decision {
        Decision::HubRules => {
            let store = state.store.clone();
            blocking(state, move || {
                store.repositories_on(&host, super::MAX_SIGN_IN_PROBES + 1)
            })
            .await?
        }
        Decision::Refused => Vec::new(),
        Decision::Granted(grants) => grants
            .iter()
            .filter(|grant| grant.repository.host == host)
            .map(|grant| {
                if grant.level == Level::Read {
                    read_only.insert(grant.repository.id.clone());
                }
                grant.repository.clone()
            })
            .collect(),
    };
    // Filter by explicit cloud credential allowlist before truncation and forge probes so
    // disallowed repositories are never probed, leaked via `unchecked`/`complete`, or counted.
    if let Some(allowed) = allowed_repositories {
        candidates.retain(|repo| {
            allowed
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(&repo.full_name))
        });
    }
    let complete = candidates.len() <= super::MAX_SIGN_IN_PROBES;
    candidates.truncate(super::MAX_SIGN_IN_PROBES);
    let (repositories, unchecked) = match decision {
        Decision::HubRules => readable(state, owner, candidates, deadline).await,
        Decision::Refused | Decision::Granted(_) => (candidates, 0),
    };
    Ok(Listed {
        repositories,
        unchecked,
        complete,
        read_only,
    })
}

/// The connected repositories on the person's forge host that they can read now, with a few
/// counts each, for the web pages' All repositories list. Each passes the role check a mint makes,
/// with no token stored. A refused one is left out without a refusal row; one the forge could not
/// answer for is only counted, never named.
async fn session_value_metrics(
    State(state): State<HubState>,
    super::HumanSession(human): super::HumanSession,
    query: std::result::Result<
        Query<super::super::value_metrics::ValueMetricsQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> ApiResult<Json<super::super::value_metrics::ValueMetrics>> {
    if human.browser.is_none() {
        return Err(super::forbidden());
    }
    let Query(query) = query.map_err(|_| ApiError::invalid())?;
    query.window(unix_now()).map_err(ApiError::from)?;
    let owner = human.user;
    let decision = access::decide(&state, &owner).await?;
    let Listed {
        repositories: mut readable,
        unchecked,
        complete: repositories_complete,
        ..
    } = listed(
        &state,
        &owner,
        &decision,
        tokio::time::Instant::now() + state.repository_list_budget,
    )
    .await?;
    if let Some(name) = &query.repository {
        readable.retain(|r| &r.full_name == name);
        if readable.is_empty() {
            return Err(super::forbidden());
        }
    }
    let store = state.store.clone();
    let metrics=blocking(&state,move||{
        let now=unix_now();
        let mut facts=Vec::new();
        for repo in readable {
            let principal=Principal{token_id:String::new(),name:String::new(),repository:repo.full_name,repository_id:Some(repo.repository_id),expires_at:now,read_only:true,owner:owner.clone()};
            let scoped=store.repository_value_facts(&principal,&query,now)?;
            // Only a missing requested Work is skipped; every store/auth error propagates.
            if query.work_id.is_none() || !scoped.works.is_empty(){facts.push(scoped);}

        }
        if query.work_id.is_some() && facts.is_empty(){return Ok(None);}
        let mut projected=super::super::value_metrics::project(facts,&query,now)?;
        if !repositories_complete || unchecked>0 {
            projected.coverage.complete=false;
            projected.coverage.eligible_works=None;
            projected.coverage.gaps.push("Repository access checks were bounded or unavailable; authorized scope is incomplete".into());
        }
        Ok(Some(projected))
    }).await?;
    Ok(Json(metrics.ok_or_else(ApiError::not_found)?))
}

async fn session_repositories(
    State(state): State<HubState>,
    mut parts: Parts,
) -> ApiResult<Json<Value>> {
    let deadline = tokio::time::Instant::now() + state.repository_list_budget;
    let super::HumanSession(human) = tokio::time::timeout_at(
        deadline,
        super::HumanSession::from_request_parts(&mut parts, &state),
    )
    .await
    .map_err(|_| list_out_of_time())??;
    if human.browser.is_none() {
        return Err(super::forbidden().with_message(
            "Only the Hub's web pages ask for this; agents get tokens through this computer's sign-in",
        ));
    }
    repositories_for_owner(state, human.user, false, deadline).await
}

/// A signed-in computer can inspect the same repositories for its tray work view. The server
/// checks each repository's current forge role before returning any names or work details. A
/// connected app reads the same list for its person.
async fn device_repositories(
    State(state): State<HubState>,
    mut parts: Parts,
) -> ApiResult<Json<Value>> {
    let deadline = tokio::time::Instant::now() + state.repository_list_budget;
    let DeviceOrApp(device) = tokio::time::timeout_at(
        deadline,
        DeviceOrApp::from_request_parts(&mut parts, &state),
    )
    .await
    .map_err(|_| list_out_of_time())??;
    if device.is_cloud() {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "cloud_not_allowed").with_message(
            "A cloud credential can only mint repository tokens and coordinate allowed repositories",
        ));
    }
    repositories_for_owner(state, device.owner, true, deadline).await
}

/// The 503 a repository list answers when its budget ends before it has what it needs.
fn list_out_of_time() -> ApiError {
    ApiError::from(HubError::Unavailable(
        "the repository list ran out of time".into(),
    ))
}

async fn repositories_for_owner(
    state: HubState,
    owner: User,
    include_work: bool,
    deadline: tokio::time::Instant,
) -> ApiResult<Json<Value>> {
    let via = if include_work {
        "device_repositories"
    } else {
        "session_repositories"
    };
    let Listed {
        repositories: readable,
        unchecked,
        complete,
        read_only,
    } = tokio::time::timeout_at(deadline, async {
        let decision = access::decide(&state, &owner).await?;
        admitted(&state, &owner, &decision, via).await?;
        listed(&state, &owner, &decision, deadline).await
    })
    .await
    .map_err(|_| list_out_of_time())??;
    // Every listed repository is on the person's own forge host; the summary already names the provider.
    let host = owner.identity.host.clone();
    let store = state.store.clone();
    let setup = state.onboarding.clone();
    let now = unix_now();
    let mut revision_key: Option<Option<String>> = None;
    let (mut rows, late) = rows_by(&state, deadline, readable, move |repo| {
        // Read once, at the first row, on the store thread.
        if include_work && revision_key.is_none() {
            const KEY: &str = "device_attention_revision_key_v1";
            let key = match store.get_setting(KEY)? {
                Some(key) => key,
                None => {
                    let candidate = generate_secret()
                        .map_err(|_| HubError::Unavailable("attention marker key".into()))?;
                    store.get_or_create_setting(KEY, candidate.expose(), "system")?
                }
            };
            revision_key = Some(
                (key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
                    .then_some(key),
            );
        }
        let attention_key = revision_key.as_ref().and_then(|key| key.as_deref());
        let overview = store.repository_work_overview(
            &owner,
            &repo.full_name,
            repo.repository_id,
            &WorkOverviewQuery::default(),
            now,
        )?;
        // `live_sessions` and `repository_events` read only the repository and forge of a
        // principal: this one names the repository the role check just allowed, with no token.
        let scope = Principal {
            token_id: String::new(),
            name: String::new(),
            repository: repo.full_name.clone(),
            repository_id: Some(repo.repository_id),
            expires_at: now,
            read_only: true,
            owner: owner.clone(),
        };
        let intents = store.live_intents_scoped(&scope, now, LIST_LIVE_LIMIT + 1)?;
        let sessions = store.live_sessions(&scope, now, LIST_LIVE_LIMIT + 1)?;
        let last_event_at = store
            .repository_events(&scope, None, 1)?
            .first()
            .map(|row| row.event.at);
        let status = super::super::viewer::shown(
            super::super::work_http::actionable_status::read_person(
                &*store,
                &setup,
                &owner,
                &repo.full_name,
                repo.repository_id,
                now,
            )?,
            &owner.id,
        );
        let facts = Facts {
            status,
            live_complete: intents.len() <= LIST_LIVE_LIMIT
                && sessions.len() <= LIST_LIVE_LIMIT,
            overview,
            intents,
            sessions,
            last_event_at,
        };
        const PANEL_WORK_LIMIT: usize = 20;
        const PANEL_LIVE_LIMIT: usize = 40;
        let work_complete =
            facts.status.complete && facts.status.work.len() <= PANEL_WORK_LIMIT && facts.status.actions.len() <= PANEL_WORK_LIMIT;
        let live_complete = facts.live_complete
            && facts.sessions.len().saturating_add(facts.intents.len()) <= PANEL_LIVE_LIMIT;
        let work = if include_work {
            facts
                .status
                .work
                .iter()
                .take(PANEL_WORK_LIMIT)
                .map(|item| {
                    json!({
                        "agent": super::super::work_http::actionable_status::recipient_label(&item.recipient),
                        "title": item.title,
                        "state": item.state,
                        "claim_status": item.freshness,
                        "next_action": item.action,
                        "needs_you": item.needs_you,
                        "recipient": item.recipient,
                        "reconciliation": item.reconciliation,
                        "limits": item.limits,
                    })
                })
                .chain(facts.status.actions.iter().take(PANEL_WORK_LIMIT).map(|action| json!({
                    "agent": action.recipients.iter().map(super::super::work_http::actionable_status::recipient_label).collect::<Vec<_>>().join(", "),
                    "title": action.action,
                    "state": "action",
                    "claim_status": "unknown",
                    "next_action": action.action,
                    "needs_you": action.needs_you,
                    "recipients": action.recipients,
                    "limits": action.limits,
                })))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let live = if include_work {
            let held: std::collections::BTreeSet<&str> = facts
                .sessions
                .iter()
                .filter_map(|session| session.intent.as_deref())
                .collect();
            let mut live = facts
                .sessions
                .iter()
                .take(PANEL_LIVE_LIMIT)
                .map(|session| {
                    // A session row names its owner by login, one person on this forge host.
                    json!({
                        "agent": super::super::viewer::shown_label(
                            session.agent.clone(),
                            session.owner == owner.login,
                        ),
                        "task": session.task,
                        "source": "session",
                    })
                })
                .collect::<Vec<_>>();
            live.extend(
                facts
                    .intents
                    .iter()
                    .filter(|intent| !held.contains(intent.id.as_str()))
                    .take(PANEL_LIVE_LIMIT.saturating_sub(live.len()))
                    .map(|intent| {
                        json!({
                            "agent": super::super::viewer::shown_label(
                                intent.agent.clone(),
                                intent.owner.id == owner.id,
                            ),
                            "task": intent.task,
                            "source": "intent",
                        })
                    }),
            );
            live
        } else {
            Vec::new()
        };
        let only_reads = read_only.contains(&repo.id);
        let summary = summarize(
            repo.full_name,
            repo.repository_id,
            owner.identity.provider.clone(),
            &facts,
        );
        let revision = if include_work && summary.needs_you > 0 {
            attention_key.map(|key| attention_revision(&facts.status, key))
        } else {
            None
        };
        Ok((
            summary,
            work,
            live,
            work_complete,
            live_complete,
            revision,
            only_reads,
        ))
    })
    .await?;
    let unchecked = unchecked + late;
    let complete = complete && unchecked == 0;
    // What needs a person first, then stuck work, then the newest activity.
    rows.sort_by(|(a, ..), (b, ..)| {
        (b.needs_you > 0)
            .cmp(&(a.needs_you > 0))
            .then((b.unfinished.stuck > 0).cmp(&(a.unfinished.stuck > 0)))
            .then(b.last_activity_at.cmp(&a.last_activity_at))
            .then(a.repository.cmp(&b.repository))
    });
    let rows = rows
        .into_iter()
        .map(
            |(summary, work, live, work_complete, live_complete, revision, only_reads)| {
                let mut value =
                    serde_json::to_value(summary).expect("repository summary serializes");
                // Pages hide the changes a person who may only read cannot make.
                value["read_only"] = json!(only_reads);
                value["host"] = json!(host);
                if include_work {
                    value["work"] = json!(work);
                    value["work_complete"] = json!(work_complete);
                    value["live"] = json!(live);
                    value["live_complete"] = json!(live_complete);
                    value["attention_revision"] = json!(revision);
                }
                value
            },
        )
        .collect::<Vec<_>>();
    Ok(Json(json!({"repositories": rows, "unchecked": unchecked,
        "complete": complete, "checked_at": unix_now()})))
}

/// Builds one row per item on a store thread and returns the rows built by `deadline`, with how
/// many items were not. A row still being read then is left behind and counted, so the reply
/// never waits for it.
async fn rows_by<T, R>(
    state: &HubState,
    deadline: tokio::time::Instant,
    items: Vec<T>,
    mut build: impl FnMut(T) -> Result<R> + Send + 'static,
) -> ApiResult<(Vec<R>, usize)>
where
    T: Send + 'static,
    R: Send + 'static,
{
    let total = items.len();
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(total)));
    let rows = sink.clone();
    let stop = deadline.into_std();
    let built = blocking(state, move || {
        for item in items {
            if std::time::Instant::now() >= stop {
                break;
            }
            let row = build(item)?;
            rows.lock().unwrap_or_else(|e| e.into_inner()).push(row);
        }
        Ok(())
    });
    if let Ok(done) = tokio::time::timeout_at(deadline, built).await {
        done?;
    }
    let rows = std::mem::take(&mut *sink.lock().unwrap_or_else(|e| e.into_inner()));
    let late = total - rows.len();
    Ok((rows, late))
}

#[cfg(test)]
#[path = "devices_budget_test.rs"]
mod budget_tests;

/// Work items the agent read lists per repository, and in all.
const AGENT_WORK_PER_REPOSITORY: usize = 10;
const AGENT_WORK_TOTAL: usize = 100;
/// How long one token gets its last agent read back instead of a new one, so a polling agent
/// cannot spend the connection's forge rate limit on role checks. Only that token's own answer
/// is reused, and only a successful one.
const AGENT_READ_REUSE_SECONDS: i64 = 30;

/// The last successful agent read per token, with the time it stops being reused.
static AGENT_READS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (i64, Value)>>,
> = std::sync::LazyLock::new(Default::default);

/// `GET /v1/hub/standup/repositories`: the agent read of [`agent_repositories`].
async fn agent_repositories_route(
    State(state): State<HubState>,
    super::super::http::Reader(principal): super::super::http::Reader,
) -> ApiResult<Json<Value>> {
    agent_repositories(&state, &principal, None).await.map(Json)
}

/// The repositories on the person's forge host the token's owner can read now, each with its current unfinished
/// Work in brief, as the owner may see it. Every repository is checked with the forge as the All
/// repositories page checks it, with the same role cache. Repositories the forge could not answer for are counted in `unchecked`, never named,
/// because a name could reveal that a private repository exists. A token asking again within
/// [`AGENT_READ_REUSE_SECONDS`] gets its previous answer back, `checked_at` unchanged.
pub(in crate::hub) async fn agent_repositories(
    state: &HubState,
    principal: &Principal,
    allowed_override: Option<&[String]>,
) -> ApiResult<Value> {
    let now = unix_now();
    let reads = || {
        AGENT_READS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    if let Some((until, value)) = reads().get(&principal.token_id)
        && *until > now
    {
        return Ok(value.clone());
    }
    let inherited_allowed = if allowed_override.is_some() {
        None
    } else if principal.token_id.starts_with("tok_") {
        let store = state.store.clone();
        let token_id = principal.token_id.clone();
        blocking(state, move || store.token_allowed_repositories(&token_id)).await?
    } else {
        None
    };
    let effective_allowed = allowed_override.or(inherited_allowed.as_deref());
    let owner = principal.owner.clone();
    let decision = access::decide(state, &owner).await?;
    admitted(state, &owner, &decision, "agent_repositories").await?;
    let Listed {
        repositories: mut readable,
        unchecked,
        complete: all_candidates,
        ..
    } = listed_filtered(
        state,
        &owner,
        &decision,
        effective_allowed,
        tokio::time::Instant::now() + state.repository_list_budget,
    )
    .await?;
    readable.sort_by(|a, b| a.full_name.cmp(&b.full_name));
    let store = state.store.clone();
    let (rows, work_complete) = blocking(state, move || {
        let now = unix_now();
        let (mut left, mut work_complete) = (AGENT_WORK_TOTAL, true);
        let mut rows = Vec::with_capacity(readable.len());
        for repo in readable {
            let overview = super::super::viewer::shown(
                store.repository_work_overview(
                    &owner,
                    &repo.full_name,
                    repo.repository_id,
                    &WorkOverviewQuery::default(),
                    now,
                )?,
                &owner.id,
            );
            let listed = overview.current.len().min(AGENT_WORK_PER_REPOSITORY);
            let shown = listed.min(left);
            // The overall cap, not this repository's own, cut its list.
            work_complete &= shown == listed;
            left -= shown;
            let work = overview.current[..shown]
                .iter()
                .map(|item| {
                    let mut brief = super::super::compact::brief(item);
                    brief["waiting"] = json!(item.state == super::super::work::WorkState::Handover);
                    brief
                })
                .collect::<Vec<_>>();
            rows.push(
                json!({"repository": repo.full_name, "repository_id": repo.repository_id,
                "work": work,
                "work_complete": overview.current_complete && shown == overview.current.len()}),
            );
        }
        Ok((rows, work_complete))
    })
    .await?;
    let value = json!({"repositories": rows, "unchecked": unchecked,
        "complete": all_candidates && unchecked == 0, "work_complete": work_complete,
        "checked_at": now});
    let mut reads = reads();
    reads.retain(|_, (until, _)| *until > now);
    reads.insert(
        principal.token_id.clone(),
        (now + AGENT_READ_REUSE_SECONDS, value.clone()),
    );
    Ok(value)
}

/// A stable change marker for actionable items, without returning paths or token values.
fn attention_revision(
    status: &super::super::work_http::actionable_status::ActionableStatus,
    key: &str,
) -> String {
    let actions = status
        .work
        .iter()
        .filter(|w| w.needs_you)
        .map(|w| {
            serde_json::to_string(&(
                &w.work_id,
                w.generation,
                w.updated_seq,
                w.state,
                &w.recipient,
                &w.action,
                w.operational.reservation.status,
            ))
            .expect("action version serializes")
        })
        .chain(status.actions.iter().filter(|a| a.needs_you).map(|a| {
            serde_json::to_string(&(
                &a.id,
                &a.kind,
                &a.work_ids,
                a.updated_seq,
                &a.semantic_version,
                &a.recipients,
                &super::super::work_http::actionable_status::steady(a).action,
            ))
            .expect("action version serializes")
        }))
        .collect::<Vec<_>>();
    crate::hmac::hmac_sha256(key.as_bytes(), actions.join("\0").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The candidates `owner` may read now by [`repository_role`], and how many could not be checked
/// in time or at all. A role short of read, or a repository no longer connected, is left out.
pub(in crate::hub) async fn readable(
    state: &HubState,
    owner: &User,
    candidates: Vec<ConnectedRepository>,
    deadline: tokio::time::Instant,
) -> (Vec<ConnectedRepository>, usize) {
    // An embedder answers for every repository at once, and its answer is never cached.
    match access::decide(state, owner).await {
        Ok(Decision::HubRules) => {}
        Ok(decision) => {
            let granted = candidates
                .into_iter()
                .filter(|repo| decision.level(&repo.id).is_some())
                .collect();
            return (granted, 0);
        }
        Err(_) => return (Vec::new(), candidates.len()),
    }
    let mut pending = candidates.into_iter();
    let mut checks = tokio::task::JoinSet::new();
    let (mut allowed, mut unchecked) = (Vec::new(), 0);
    let now = unix_now();
    loop {
        while checks.len() < LIST_CONCURRENCY
            && let Some(repo) = pending.next()
        {
            match cached_role(&state.login, &owner.id, &repo, now) {
                Some(true) => allowed.push(repo),
                Some(false) => {}
                None => {
                    let (state, owner) = (state.clone(), owner.clone());
                    checks.spawn(async move {
                        let role = repository_role(&state, &owner, &repo).await;
                        (repo, role)
                    });
                }
            }
        }
        match tokio::time::timeout_at(deadline, checks.join_next()).await {
            Ok(None) => break,
            Ok(Some(Ok((repo, Ok(()))))) => {
                remember_role(&state.login, &owner.id, &repo, true, unix_now());
                allowed.push(repo);
            }
            Ok(Some(Ok((repo, Err(Denial::Role(_)))))) => {
                remember_role(&state.login, &owner.id, &repo, false, unix_now());
            }
            Ok(Some(Ok((_, Err(Denial::Kind("not_connected")))))) => {}
            Ok(Some(_)) => unchecked += 1,
            Err(_) => {
                unchecked += checks.len() + pending.len();
                checks.abort_all();
                break;
            }
        }
    }
    (allowed, unchecked)
}

/// How long the repository lists and the web pages' read polls ([`read_check`]) reuse a person's
/// role answer for one repository, so a granted or lost access shows there within this long;
/// asking on every call used up a busy Hub's hourly forge API limit. Mints, read tokens and
/// changes always ask, except a person's own dismissals, which change nothing anyone else sees.
const ROLE_CHECK_TTL_SECONDS: i64 = 90;

/// Starts with the person, so [`forget_role_checks`] finds all of theirs.
fn role_check_key(person: &str, repo: &ConnectedRepository) -> String {
    format!("{person}\n{}\n{}", repo.connection, repo.repository_id)
}

/// Whether `person` could read `repo` when last asked within the TTL, if they were.
fn cached_role(login: &Login, person: &str, repo: &ConnectedRepository, now: i64) -> Option<bool> {
    let key = role_check_key(person, repo);
    login.pending().role_checks.get(&key, now).copied()
}

/// Keeps a forge answer (readable or not) for the TTL; failures are never kept.
fn remember_role(
    login: &Login,
    person: &str,
    repo: &ConnectedRepository,
    readable: bool,
    now: i64,
) {
    let key = role_check_key(person, repo);
    let expires_at = now + ROLE_CHECK_TTL_SECONDS;
    login
        .pending()
        .role_checks
        .insert(key, expires_at, readable, now);
}

/// Forgets every role answer kept for `person`, when they sign out.
pub(super) fn forget_role_checks(login: &Login, person: &str) {
    login
        .pending()
        .role_checks
        .remove_prefixed(&format!("{person}\n"));
}

async fn revoke_token(
    State(state): State<HubState>,
    DeviceAuth(device): DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let store = state.store.clone();
    let workspace = state.workspace.clone();
    let revoked = blocking(&state, move || {
        let operation = || store.revoke_owned_agent_token(&device.owner.id, &id);
        match workspace {
            Some(workspace) => workspace.with_identity_change(operation),
            None => operation(),
        }
    })
    .await?;
    if revoked {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found())
    }
}

/// At most this many connected repositories are asked about one fork.
const MAX_FORK_CANDIDATES: usize = 5;

/// The connected repository `repository` was forked from, when the forge says so. Asked only
/// for an `owner/name` this Hub does not have, so a contributor working in a fork is told which
/// remote to use instead of only "not connected". A candidate parent is a connected repository
/// with the same name, and the request goes only through that repository's own connection, so
/// no other credential is used to look the name up. Never guesses: no answer is no hint.
async fn fork_parent(state: &HubState, owner: &User, repository: &str) -> Option<String> {
    let (_, name) = repository
        .split_once('/')
        .filter(|(owner, name)| !owner.is_empty() && !name.contains('/'))?;
    let (store, host) = (state.store.clone(), owner.identity.host.clone());
    let suffix = format!("/{}", name.to_ascii_lowercase());
    let requested = repository.to_ascii_lowercase();
    let candidates = blocking(state, move || {
        let mut found = Vec::new();
        for repo in store.repositories_on(&host, super::MAX_SIGN_IN_PROBES)? {
            let full = repo.full_name.to_ascii_lowercase();
            if full.ends_with(&suffix) && full != requested && found.len() < MAX_FORK_CANDIDATES {
                let conn = store.connection(&repo.connection)?;
                found.extend(conn.map(|conn| (conn, repo)));
            }
        }
        Ok(found)
    })
    .await
    .ok()?;
    for (conn, candidate) in candidates {
        let Ok(token) = state.sync.token(&conn, candidate.installation_id).await else {
            continue;
        };
        let reply = match state.sync.forge(&conn).ok()? {
            ForgeApi::Github(api) => api.repo_json(&token, repository).await,
            ForgeApi::Gitlab(api) => api.project_json(&token, repository).await,
        };
        let Ok(Some(reply)) = reply else {
            continue;
        };
        let parent = [
            &reply["parent"]["full_name"],
            &reply["source"]["full_name"],
            &reply["forked_from_project"]["path_with_namespace"],
        ]
        .into_iter()
        .filter_map(Value::as_str)
        .any(|parent| parent.eq_ignore_ascii_case(&candidate.full_name));
        if parent {
            return Some(candidate.full_name);
        }
    }
    None
}

/// Whether the person may contribute to a connected repository now: their role asked with the
/// connection's own credential and judged by [`super::missing_role`], the rule sign-in and
/// session minting use, or the embedder's grant when an [`access::Access`] is set.
pub(in crate::hub) async fn repository_role(
    state: &HubState,
    owner: &User,
    repo: &ConnectedRepository,
) -> std::result::Result<(), Denial> {
    match repository_access(state, owner, repo).await? {
        Level::Read => Err(Denial::Role(("private", "read", "developer"))),
        Level::Contribute | Level::Administer => Ok(()),
    }
}

/// What the person may do on the repository by [`repository_role`]: through the forge, to
/// contribute, or to administer as a GitHub `admin` or a GitLab maintainer or owner.
pub(in crate::hub) async fn repository_access(
    state: &HubState,
    owner: &User,
    repo: &ConnectedRepository,
) -> std::result::Result<Level, Denial> {
    match access::decide(state, owner).await {
        Ok(decision) => repository_level(state, owner, repo, &decision).await,
        Err(_) => Err(Denial::Kind("permission_unavailable")),
    }
}

/// [`repository_access`] with the embedder's answer already read.
async fn repository_level(
    state: &HubState,
    owner: &User,
    repo: &ConnectedRepository,
    decision: &Decision,
) -> std::result::Result<Level, Denial> {
    let kind = Denial::Kind;
    if !matches!(decision, Decision::HubRules) {
        // Not granted reads as no role at all on the repository.
        return decision
            .level(&repo.id)
            .ok_or(Denial::Role(("private", "none", "read")));
    }
    let store = state.store.clone();
    let id = repo.connection.clone();
    let conn = match blocking(state, move || store.connection(&id)).await {
        Ok(Some(conn)) => conn,
        Ok(None) => return Err(kind("not_connected")),
        Err(_) => return Err(kind("permission_unavailable")),
    };
    if conn.status == "auth_failed" || state.sync.config().is_err() {
        return Err(kind("access_check_unavailable"));
    }
    let forge_error = |error: GhError| match error {
        GhError::Auth(_) => kind("access_check_unavailable"),
        GhError::Limited(_) | GhError::Failed(_) | GhError::TooLarge(_) => {
            kind("permission_unavailable")
        }
    };
    let token = state
        .sync
        .token(&conn, repo.installation_id)
        .await
        .map_err(forge_error)?;
    let api = state
        .sync
        .forge(&conn)
        .map_err(|_| kind("access_check_unavailable"))?;
    let reply = match api {
        ForgeApi::Github(api) => {
            api.collaborator_permission(&token, &repo.full_name, &owner.login)
                .await
        }
        ForgeApi::Gitlab(api) => {
            api.member_access(&token, repo.repository_id, owner.identity.user_id)
                .await
        }
    }
    .map_err(forge_error)?;
    // The connection's own credential can no longer see the repository.
    let Some((project, role)) = reply else {
        return Err(kind("access_check_unavailable"));
    };
    if project["id"].as_i64() != Some(repo.repository_id) {
        return Err(kind("not_connected"));
    }
    let gitlab = matches!(api, ForgeApi::Gitlab(_));
    // The GitHub login is cached from sign-in; one that now has another id belongs to someone
    // else, and signing in again refreshes it. No role reply at all is judged as no role, so a
    // forge that answers 404 for a non-collaborator never signs the computer out.
    let user_id = match (&role, gitlab) {
        (Some(role), true) => role["id"].as_i64(),
        (Some(role), false) => role["user"]["id"].as_i64(),
        (None, _) => Some(owner.identity.user_id),
    };
    if user_id != Some(owner.identity.user_id) {
        return Err(kind("sign_in_required"));
    }
    match role_refusal(gitlab, &project, role.as_ref()) {
        None if role.as_ref().is_some_and(|role| administers(gitlab, role)) => {
            Ok(Level::Administer)
        }
        None => Ok(Level::Contribute),
        Some(role) => Err(Denial::Role(role)),
    }
}

fn administers(gitlab: bool, role: &Value) -> bool {
    if gitlab {
        role["access_level"]
            .as_i64()
            .is_some_and(|level| level >= 40)
    } else {
        role["permission"].as_str() == Some("admin")
    }
}

/// The forge's role reply in the shape of a person's own repository read, judged by
/// [`super::missing_role_on`]. No role at all is refused on any repository.
fn role_refusal(
    gitlab: bool,
    project: &Value,
    role: Option<&Value>,
) -> Option<(&'static str, &'static str, &'static str)> {
    if gitlab {
        let visibility = match project["visibility"].as_str() {
            Some("private") => "private",
            Some("internal") => "internal",
            _ => "public",
        };
        let level = role
            .filter(|member| {
                member["state"]
                    .as_str()
                    .is_none_or(|state| state == "active")
            })
            .and_then(|member| member["access_level"].as_i64());
        let shaped = json!({"visibility": visibility,
            "permissions": {"project_access": level.map(|l| json!({"access_level": l}))}});
        return super::missing_role_on(true, &shaped);
    }
    let permission = role
        .and_then(|role| role["permission"].as_str())
        .unwrap_or("none");
    let name = role
        .and_then(|role| role["role_name"].as_str())
        .unwrap_or_default();
    let public = project["private"] == json!(false);
    if permission == "none" {
        return Some(if public {
            ("public", "none", "triage")
        } else {
            ("private", "none", "read")
        });
    }
    // A custom role is judged by its base permission, which fails closed.
    let shaped = json!({"private": project["private"], "permissions": {
        "push": matches!(permission, "write" | "admin") || matches!(name, "write" | "maintain" | "admin"),
        "triage": name == "triage", "maintain": name == "maintain", "admin": permission == "admin"}});
    super::missing_role_on(false, &shaped)
}

async fn admin_devices(
    State(state): State<HubState>,
    human: super::HumanSession,
) -> ApiResult<Json<Value>> {
    human.admin()?;
    let store = state.store.clone();
    let devices = blocking(&state, move || store.devices(None, unix_now())).await?;
    let devices: Vec<_> = devices
        .iter()
        .map(|device| {
            let mut json = device_json(device, None);
            json["owner"] = json!({"id": device.owner.id, "login": device.owner.login,
                "provider": device.owner.identity.provider});
            json.as_object_mut().map(|object| object.remove("current"));
            json
        })
        .collect();
    Ok(Json(json!({"devices": devices})))
}

async fn admin_repositories(
    State(state): State<HubState>,
    human: super::HumanSession,
) -> ApiResult<Json<Value>> {
    human.admin()?;
    let store = state.store.clone();
    let rows = blocking(&state, move || {
        let providers: std::collections::HashMap<_, _> = store
            .connections()?
            .into_iter()
            .map(|conn| (conn.id, conn.provider))
            .collect();
        Ok((store.repository_usage(unix_now())?, providers))
    })
    .await?;
    let (usage, providers) = rows;
    let repositories: Vec<_> = usage
        .iter()
        .map(|repo| {
            json!({"id": repo.id, "full_name": repo.full_name, "host": repo.host,
                "provider": providers.get(&repo.connection), "connection": repo.connection,
                "devices": repo.devices, "agent_tokens": repo.agent_tokens})
        })
        .collect();
    Ok(Json(json!({"repositories": repositories})))
}

async fn admin_refusals(
    State(state): State<HubState>,
    human: super::HumanSession,
) -> ApiResult<Json<Value>> {
    human.admin()?;
    let store = state.store.clone();
    let rows = blocking(&state, move || store.refusals(unix_now())).await?;
    let refusals: Vec<_> = rows
        .iter()
        .map(|r| {
            json!({"at": r.at, "count": r.count, "provider": r.provider, "host": r.host,
                "login": r.login, "forge_user_id": r.forge_user_id, "reason": r.reason,
                "via": r.via})
        })
        .collect();
    Ok(Json(json!({"refusals": refusals})))
}

/// Writes a store capacity limit refused in the last 30 days, with what to run for each.
async fn admin_capacity_refusals(
    State(state): State<HubState>,
    human: super::HumanSession,
) -> ApiResult<Json<Value>> {
    human.admin()?;
    let store = state.store.clone();
    let now = unix_now();
    let rows = blocking(&state, move || store.capacity_refusals(now)).await?;
    let refusals: Vec<_> = rows
        .iter()
        .map(|r| {
            json!({"limit": r.limit.as_str(), "what": r.limit.what(),
                "provider": r.repository.provider, "host": r.repository.host,
                "repository": r.repository.repository, "repository_id": r.repository.repository_id,
                "at": r.at, "count": r.count, "remedy": r.remedy(),
                "recent": r.at > now - crate::hub::capacity::RECENT_SECONDS})
        })
        .collect();
    Ok(Json(json!({"refusals": refusals})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn administers_is_github_admin_or_gitlab_maintainer_and_owner() {
        assert!(administers(false, &json!({"permission": "admin"})));
        assert!(!administers(
            false,
            &json!({"permission": "write", "role_name": "maintain"})
        ));
        assert!(administers(true, &json!({"access_level": 40})));
        assert!(administers(true, &json!({"access_level": 50})));
        assert!(!administers(true, &json!({"access_level": 30})));
    }

    #[test]
    fn attention_revision_ignores_provider_poll_time_but_tracks_actions_and_recipients() {
        use crate::hub::work_http::actionable_status::{ActionableStatus, StatusReconciliation};
        let mut status: ActionableStatus =
            serde_json::from_str(include_str!("../fixtures/actionable-status.json")).unwrap();
        let before = super::attention_revision(&status, "synthetic-key");
        status.observed_at += 1;
        status.digest = "new-full-evidence-digest".into();
        let row = status.work.iter_mut().find(|w| w.needs_you).unwrap();
        row.reconciliation = Some(StatusReconciliation {
            current: false,
            declaration_seq: 1,
            current_evidence_digest: Some("fresh-provider-read".into()),
            current_source_coverage: vec![crate::hub::work_reconciliation::SourceEvidence {
                source: "forge_pull".into(),
                state: "observed_only".into(),
                checked_at_seconds: 9876,
                unread_pages: 0,
                deferred: 0,
            }],
            stale_reasons: vec![],
            digest: "new-reconciliation-digest".into(),
        });
        assert_eq!(super::attention_revision(&status, "synthetic-key"), before);
        status
            .work
            .iter_mut()
            .find(|w| w.needs_you)
            .unwrap()
            .recipient
            .owner = Some("usr_other".into());
        let changed = super::attention_revision(&status, "synthetic-key");
        assert_ne!(changed, before);
        status
            .work
            .iter_mut()
            .find(|w| w.needs_you)
            .unwrap()
            .action
            .push_str(" Updated action.");
        assert_ne!(super::attention_revision(&status, "synthetic-key"), changed);
    }

    #[test]
    fn pr_overlap_version_tracks_semantics_across_real_store_polls() {
        use crate::hub::{
            connection::NewConnection,
            store::{self, ForgeIdentity, agent_token_digest, mint_bound_agent_token},
            work_http::actionable_status,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = store::open(&format!(
            "sqlite://{}",
            dir.path().join("hub.sqlite").display()
        ))
        .unwrap();
        let now = store::unix_now();
        let owner = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 1,
                },
                "synthetic",
            )
            .unwrap();
        let (_, secret, _) = mint_bound_agent_token(
            &*store,
            &owner.id,
            "synthetic",
            "acme/widgets",
            101,
            3600,
            false,
        )
        .unwrap();
        let who = store
            .authenticate(&agent_token_digest(secret.expose()).unwrap(), now)
            .unwrap()
            .unwrap();
        let con = store
            .insert_connection(
                &NewConnection {
                    id: format!("con_{}", "a".repeat(32)),
                    provider: "github".into(),
                    host: "github.com".into(),
                    kind: "pat".into(),
                    app_id: None,
                    app_slug: None,
                    acts_as: Some("synthetic".into()),
                },
                &owner.id,
            )
            .unwrap();
        let repo = store
            .upsert_repository(&con.id, "github.com", 101, "acme/widgets", None, None)
            .unwrap();
        store
            .touch_session(
                &who.token_id,
                &crate::hub::session::SessionCall {
                    session: Some("session-b".into()),
                    via: "hook:claude".into(),
                    task: Some("Synthetic overlap".into()),
                    paths: vec!["src/a.rs".into()],
                    deny: false,
                    report: false,
                },
                now,
            )
            .unwrap();
        let setup = crate::hub::onboarding::Observations::default();
        let read = || actionable_status::read(&*store, &setup, &who, now).unwrap();
        let mut pull = json!({"number":1,"state":"open","head_sha":"first-head","files":["src/a.rs","src/b.rs"],"files_truncated":false});
        store
            .observe(&repo.id, "pull_request", "1", &pull.to_string(), 1000)
            .unwrap();
        let first = read();
        // An overlap is for the holding agents and asks no person, so the attention revision never
        // moves for it. Its own semantic version is what follows the pull request.
        let attention = attention_revision(&first, "synthetic-key");
        let version = |status: &actionable_status::ActionableStatus| {
            let row = status.actions.iter().find(|a| a.kind == "pr_overlap");
            row.unwrap().semantic_version.clone()
        };
        let revision = version(&first);
        // How long ago the holder was last active is in the row's text, never in the version:
        // a clock that moved is no new fact.
        let later = actionable_status::read(&*store, &setup, &who, now + 300).unwrap();
        let text = |status: &actionable_status::ActionableStatus| {
            let row = status.actions.iter().find(|a| a.kind == "pr_overlap");
            row.unwrap().action.clone()
        };
        assert!(
            text(&first).contains(", last active just now, "),
            "{}",
            text(&first)
        );
        assert!(
            text(&later).contains(", last active 5 min ago, "),
            "{}",
            text(&later)
        );
        assert_eq!(revision, version(&later));
        store
            .observe(&repo.id, "pull_request", "1", &pull.to_string(), 2000)
            .unwrap();
        let second = read();
        assert_eq!(
            first.digest, second.digest,
            "a re-read of the same pull request is no new fact (#503)"
        );
        assert_eq!(revision, version(&second));
        pull["files"] = json!(["src/b.rs", "src/a.rs"]);
        store
            .observe(&repo.id, "pull_request", "1", &pull.to_string(), 3000)
            .unwrap();
        assert_eq!(revision, version(&read()));
        for (field, value) in [
            ("head_sha", json!("second-head")),
            ("files", json!(["src/a.rs", "src/c.rs"])),
            ("files_truncated", json!(true)),
        ] {
            let before = version(&read());
            pull[field] = value;
            store
                .observe(
                    &repo.id,
                    "pull_request",
                    "1",
                    &pull.to_string(),
                    store.observation_floor(&repo.id).unwrap() + 1000,
                )
                .unwrap();
            assert_ne!(before, version(&read()));
        }
        let before = version(&read());
        let other = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 2,
                },
                "synthetic-other",
            )
            .unwrap();
        let (token, _, _) = mint_bound_agent_token(
            &*store,
            &other.id,
            "synthetic-other",
            "acme/widgets",
            101,
            3600,
            false,
        )
        .unwrap();
        store
            .touch_session(
                &token,
                &crate::hub::session::SessionCall {
                    session: Some("session-c".into()),
                    via: "hook:claude".into(),
                    task: Some("Synthetic second recipient".into()),
                    paths: vec!["src/a.rs".into()],
                    deny: false,
                    report: false,
                },
                now,
            )
            .unwrap();
        let after = read();
        assert_ne!(before, version(&after));
        assert_eq!(attention, attention_revision(&after, "synthetic-key"));
        assert_eq!(after.counts.needs_you, 0);
        assert_ne!(
            first
                .actions
                .iter()
                .find(|a| a.kind == "pr_overlap")
                .unwrap()
                .semantic_version,
            after
                .actions
                .iter()
                .find(|a| a.kind == "pr_overlap")
                .unwrap()
                .semantic_version
        );
    }

    #[test]
    fn github_roles_follow_missing_role() {
        let private = json!({"private": true});
        let public = json!({"private": false});
        let role =
            |permission: &str, name: &str| json!({"permission": permission, "role_name": name});
        let refused =
            |project: &Value, role: Option<Value>| role_refusal(false, project, role.as_ref());
        assert_eq!(refused(&private, Some(role("read", "read"))), None);
        assert_eq!(
            refused(&private, Some(role("none", ""))),
            Some(("private", "none", "read"))
        );
        assert_eq!(refused(&private, None), Some(("private", "none", "read")));
        assert_eq!(
            refused(&public, Some(role("read", "read"))),
            Some(("public", "read", "triage"))
        );
        assert_eq!(refused(&public, Some(role("read", "triage"))), None);
        assert_eq!(refused(&public, Some(role("write", "custom-writer"))), None);
        // A custom role built on read fails closed on a public repository.
        assert!(refused(&public, Some(role("read", "custom-reader"))).is_some());
        // A reply that does not say public counts as private, as sign-in does.
        assert_eq!(refused(&json!({}), Some(role("read", "read"))), None);
    }

    #[test]
    fn gitlab_levels_follow_missing_role() {
        let project = |visibility: &str| json!({"visibility": visibility});
        let member = |level: i64| json!({"access_level": level, "state": "active"});
        let refused =
            |project: &Value, member: Option<Value>| role_refusal(true, project, member.as_ref());
        assert_eq!(refused(&project("private"), Some(member(20))), None);
        assert_eq!(
            refused(&project("private"), Some(member(10))),
            Some(("private", "guest", "reporter"))
        );
        assert_eq!(
            refused(&project("internal"), Some(member(20))),
            Some(("internal", "reporter", "developer"))
        );
        assert_eq!(refused(&project("internal"), Some(member(30))), None);
        assert!(
            refused(
                &project("private"),
                Some(json!({"access_level": 50, "state": "blocked"}))
            )
            .is_some()
        );
        assert_eq!(
            refused(&project("private"), None),
            Some(("private", "none", "reporter"))
        );
    }

    fn connected(repository_id: i64) -> ConnectedRepository {
        ConnectedRepository {
            id: format!("rep_{}", "0".repeat(32)),
            connection: "con_test".into(),
            host: "github.com".into(),
            repository_id,
            full_name: format!("acme/r{repository_id}"),
            node_id: None,
            installation_id: Some(1),
            pulls_etag: None,
        }
    }

    #[test]
    fn role_answers_are_kept_per_person_until_the_ttl_or_sign_out() {
        let login = Login::unconfigured();
        let (widgets, docs) = (connected(1), connected(2));
        assert_eq!(cached_role(&login, "usr_a", &widgets, 100), None);
        remember_role(&login, "usr_a", &widgets, true, 100);
        remember_role(&login, "usr_a", &docs, false, 100);
        assert_eq!(cached_role(&login, "usr_a", &widgets, 100), Some(true));
        assert_eq!(cached_role(&login, "usr_a", &docs, 150), Some(false));
        // Never another person's, even one whose id starts the same.
        assert_eq!(cached_role(&login, "usr_b", &widgets, 100), None);
        assert_eq!(cached_role(&login, "usr_", &widgets, 100), None);
        assert_eq!(cached_role(&login, "usr_ab", &widgets, 100), None);
        // Asked again once the TTL is over.
        let expired = 100 + ROLE_CHECK_TTL_SECONDS;
        assert_eq!(
            cached_role(&login, "usr_a", &widgets, expired - 1),
            Some(true)
        );
        assert_eq!(cached_role(&login, "usr_a", &widgets, expired), None);
        // Signing out forgets only that person's.
        remember_role(&login, "usr_ab", &widgets, true, 100);
        forget_role_checks(&login, "usr_a");
        assert_eq!(cached_role(&login, "usr_a", &docs, 100), None);
        assert_eq!(cached_role(&login, "usr_ab", &widgets, 100), Some(true));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cloud_credential_lifecycle_mint_only_and_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.sqlite");
        let objects = std::sync::Arc::new(
            crate::backend::LocalBackend::open(dir.path().join("objects")).unwrap(),
        );
        let store = crate::hub::store::open(&format!("sqlite://{}", db.display())).unwrap();
        let user = store
            .upsert_user(
                &crate::hub::store::ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 42,
                },
                "alice",
            )
            .unwrap();
        let state = crate::hub::HubState::new(store.clone(), objects);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, crate::hub::router(state)).await;
        });

        let cookie_secret = random_hex().unwrap();
        let now = unix_now();
        store
            .upsert_human_session(
                &user.id,
                &crate::hub::store::browser_session_digest(&cookie_secret).unwrap(),
                crate::hub::store::HumanSessionKind::Browser,
                None,
                now + 3600,
                now,
            )
            .unwrap();
        let client = reqwest::Client::new();
        let read_json = |resp: reqwest::Response| async move {
            let status = resp.status();
            let cache_control = resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let bytes = resp.bytes().await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, cache_control, body)
        };
        let (st, _, sess) = read_json(
            client
                .get(format!("{base}/v1/hub/session"))
                .header("cookie", format!("__Host-agentscm_session={cookie_secret}"))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{sess}");
        let csrf = sess["csrf_token"].as_str().unwrap().to_owned();

        // 1. Empty allowlist is rejected (400).
        let (st, _, _) = read_json(
            client
                .post(format!("{base}/v1/hub/cloud-credentials"))
                .header("cookie", format!("__Host-agentscm_session={cookie_secret}"))
                .header("x-csrf-token", &csrf)
                .header("content-type", "application/json")
                .body(json!({"name": "bad-empty", "repositories": []}).to_string())
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 2. Create scoped cloud credential via web cookie + CSRF.
        let (st, cc, created) = read_json(
            client
                .post(format!("{base}/v1/hub/cloud-credentials"))
                .header("cookie", format!("__Host-agentscm_session={cookie_secret}"))
                .header("x-csrf-token", &csrf)
                .header("content-type", "application/json")
                .body(
                    json!({"name": "antigravity-cloud", "repositories": ["acme/allowed"]})
                        .to_string(),
                )
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{created}");
        assert_eq!(cc.as_deref(), Some("no-store"));
        assert_eq!(created["kind"], "cloud");
        assert_eq!(created["allowed_repositories"], json!(["acme/allowed"]));
        let cred_id = created["id"].as_str().unwrap().to_owned();
        let cred_secret = created["credential"].as_str().unwrap().to_owned();

        // 3. GET /v1/hub/device works and reports kind=cloud + allowed_repositories.
        let (st, _, dev_status) = read_json(
            client
                .get(format!("{base}/v1/hub/device"))
                .bearer_auth(&cred_secret)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{dev_status}");
        assert_eq!(dev_status["device"]["kind"], "cloud");
        assert_eq!(
            dev_status["device"]["allowed_repositories"],
            json!(["acme/allowed"])
        );

        // 4. Mint-only enforcement: cloud credential is refused on device management routes.
        for (method, path, body) in [
            (reqwest::Method::GET, "/v1/hub/devices", None),
            (reqwest::Method::GET, "/v1/hub/device/repositories", None),
            (reqwest::Method::DELETE, "/v1/hub/device", None),
            (
                reqwest::Method::POST,
                "/v1/hub/device/name",
                Some(json!({"name": "renamed"})),
            ),
        ] {
            let mut req = client
                .request(method.clone(), format!("{base}{path}"))
                .bearer_auth(&cred_secret);
            if let Some(payload) = body {
                req = req
                    .header("content-type", "application/json")
                    .body(payload.to_string());
            }
            let (st, _, err_body) = read_json(req.send().await.unwrap()).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{method} {path}: {err_body}");
            assert_eq!(err_body["error"], "cloud_not_allowed");
        }

        // 5. Minting for a disallowed repository fails with 403 repository_not_allowed.
        let (st, _, err_body) = read_json(
            client
                .post(format!("{base}/v1/hub/device/tokens"))
                .bearer_auth(&cred_secret)
                .header("content-type", "application/json")
                .body(json!({"name": "cloud-init", "repository": "acme/other"}).to_string())
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{err_body}");
        assert_eq!(err_body["error"], "repository_not_allowed");

        // 6. Owner lists devices (sees kind=cloud) and revokes it; revoked credential returns 401.
        let (st, _, listed) = read_json(
            client
                .get(format!("{base}/v1/hub/devices"))
                .header("cookie", format!("__Host-agentscm_session={cookie_secret}"))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{listed}");
        let listed_dev = listed["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == cred_id)
            .expect("cloud credential must appear in GET /v1/hub/devices");
        assert_eq!(listed_dev["kind"], "cloud");
        assert_eq!(listed_dev["allowed_repositories"], json!(["acme/allowed"]));

        let resp = client
            .delete(format!("{base}/v1/hub/devices/{cred_id}"))
            .header("cookie", format!("__Host-agentscm_session={cookie_secret}"))
            .header("x-csrf-token", &csrf)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let resp = client
            .get(format!("{base}/v1/hub/device"))
            .bearer_auth(&cred_secret)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
}
