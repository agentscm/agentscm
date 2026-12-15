//! Remote MCP OAuth 2.1 discovery (RFC 9728 / RFC 8414), user-scoped bearer authentication,
//! multi-repo routing (`repo` parameter / `X-AgentSCM-Repo` header) and `Mcp-Session-Id` support.
use axum::Router;
use axum::extract::{Path, State};
use axum::http::header::{self, HeaderName};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use serde_json::{Value, json};

use super::access::{self, Level};
use super::device::{DEVICE_AGENT_TOKEN_TTL_SECONDS, DevicePrincipal};
use super::http::{ApiError, blocking};
use super::login::devices;
use super::store::{
    NewAgentToken, Principal, agent_token_digest, unix_now, validate_repository,
    web_read_token_digest,
};
use super::{HubError, HubState};
use crate::team::auth::generate_secret;

pub(super) const REPO_HEADER: &str = "x-agentscm-repo";
pub(super) const SESSION_ID_HEADER: &str = "mcp-session-id";
const MAX_MCP_SESSION_ID_BYTES: usize = 128;

pub(super) fn routes() -> Router<HubState> {
    Router::new().route("/.well-known/{*document}", get(well_known))
}

/// RFC 9728 protected resource metadata and RFC 8414 authorization server metadata.
async fn well_known(
    State(state): State<HubState>,
    Path(document): Path<String>,
) -> std::result::Result<Response, ApiError> {
    let Some(base) = state.login.public_url() else {
        return Err(ApiError::not_found());
    };
    let body = match document.as_str() {
        "oauth-protected-resource" | "oauth-protected-resource/mcp" => json!({
            "resource": format!("{base}/mcp"),
            "authorization_servers": [base],
            "bearer_methods_supported": ["header"],
            "scopes_supported": ["mcp:read", "mcp:write"],
        }),
        "oauth-authorization-server" => json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/v1/hub/apps/authorize"),
            "token_endpoint": format!("{base}/v1/hub/apps/token"),
            "registration_endpoint": format!("{base}/v1/hub/oauth/register"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": ["mcp:read", "mcp:write"],
        }),
        _ => return Err(ApiError::not_found()),
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok(response)
}

/// `401 Unauthorized` for `POST /mcp`, advertising RFC 9728 `resource_metadata` when the Hub has
/// a configured `public_url`.
pub(super) fn unauthorized_response(state: &HubState) -> Response {
    let mut response = ApiError::unauthorized().into_response();
    if let Some(base) = state.login.public_url()
        && let Ok(value) = HeaderValue::from_str(&format!(
            "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
        ))
    {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

/// Who authenticated on `POST /mcp`: a single-repo agent/web-read token, or a user-scoped
/// computer / OAuth connected-app credential.
pub(super) enum McpAuth {
    Token(Principal),
    Device(DevicePrincipal),
}

impl McpAuth {
    pub(super) fn read_only_default(&self) -> bool {
        match self {
            Self::Token(principal) => principal.read_only,
            // Connected app credentials are read-only on POST /mcp unless the user explicitly
            // consented to `mcp:write` for a remote MCP OAuth client.
            Self::Device(device) => device.app_id.is_some() && !device.mcp_write,
        }
    }

    pub(super) fn is_read_only_connected_app(&self) -> bool {
        matches!(self, Self::Device(device) if device.app_id.is_some() && !device.mcp_write)
    }

    pub(super) fn is_multi_repo(&self) -> bool {
        matches!(self, Self::Device(_))
    }
}

/// Authenticates `POST /mcp` using either a single-repo agent/web-read token or a user-scoped
/// computer / OAuth app credential. Unauthenticated requests get `401` with `WWW-Authenticate`
/// advertising RFC 9728 `resource_metadata`.
pub(super) async fn authenticate(
    state: &HubState,
    headers: &HeaderMap,
) -> std::result::Result<McpAuth, Response> {
    let Some(raw) = crate::http_listener::bearer(headers) else {
        return Err(unauthorized_response(state));
    };
    if let (Ok(digest), Ok(web_digest)) = (agent_token_digest(raw), web_read_token_digest(raw)) {
        let store = state.store.clone();
        let found = blocking(state, move || {
            let now = unix_now();
            match store.authenticate(&digest, now)? {
                Some(principal) => Ok(Some(principal)),
                None => store.authenticate(&web_digest, now),
            }
        })
        .await
        .map_err(|error| ApiError::from(error).into_response())?;
        if let Some(principal) = found {
            return match access::token(state, principal).await {
                Ok(Some(principal)) => Ok(McpAuth::Token(principal)),
                Ok(None) => Err(access::not_granted().into_response()),
                Err(error) => Err(ApiError::from(error).into_response()),
            };
        }
    }
    let touch_device = super::onboarding::check_client_version(state, headers).is_ok();
    match devices::credential_from_bearer_with_touch(raw, state, touch_device).await {
        Ok(device) => Ok(McpAuth::Device(device)),
        Err(error) if error.code() == "sign_in_required" => Err(unauthorized_response(state)),
        Err(error) => Err(error.into_response()),
    }
}

/// Target repository (`owner/name`) from tool arguments `repo`, `X-AgentSCM-Repo` header, or
/// `?repo=` query parameter (in that precedence order).
pub(super) fn requested_repo(
    params: Option<&Value>,
    headers: &HeaderMap,
    query_repo: Option<&str>,
) -> Option<String> {
    params
        .and_then(|p| p.pointer("/arguments/repo"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            headers
                .get(REPO_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| query_repo.map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_owned)
}

/// Valid `Mcp-Session-Id` header value, if present.
pub(super) fn session_id_from_headers(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(SESSION_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= MAX_MCP_SESSION_ID_BYTES
                && s.bytes().all(|b| b.is_ascii_graphic())
        })
}

/// Returns the request's valid `Mcp-Session-Id` or generates a new opaque one for `initialize`.
pub(super) fn ensure_session_id(headers: &HeaderMap) -> std::result::Result<String, ApiError> {
    if let Some(existing) = session_id_from_headers(headers) {
        return Ok(existing.to_owned());
    }
    let secret = generate_secret().map_err(|_| HubError::Unavailable("random source".into()))?;
    let suffix: String = secret.expose().chars().take(32).collect();
    Ok(format!("mcp_{suffix}"))
}

/// Inserts `Mcp-Session-Id` into an HTTP response.
pub(super) fn set_session_id_header(response: &mut Response, session_id: &str) {
    if let Ok(value) = HeaderValue::from_str(session_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(SESSION_ID_HEADER), value);
    }
}

/// When `Mcp-Session-Id` is present and `params.arguments.session` is omitted, returns a copy of
/// `params` with `arguments.session` populated from `session_id`.
pub(super) fn apply_default_session(
    params: Option<&Value>,
    session_id: Option<&str>,
) -> Option<Value> {
    let session_id = session_id?;
    let mut owned = params?.clone();
    let object = owned.as_object_mut()?;
    let args = object
        .entry("arguments")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if args.is_null() {
        *args = Value::Object(serde_json::Map::new());
    }
    let args_map = args.as_object_mut()?;
    let missing = args_map
        .get("session")
        .is_none_or(|value| value.is_null() || value.as_str().is_some_and(str::is_empty));
    if !missing {
        return None;
    }
    args_map.insert("session".to_owned(), Value::String(session_id.to_owned()));
    Some(owned)
}

/// Lightweight principal for `agentscm_work_repositories` when called with a user-scoped
/// credential without a target repository.
pub(super) fn device_overview_principal(device: &DevicePrincipal) -> Principal {
    Principal {
        token_id: device.device_id.clone(),
        name: device.name.clone(),
        repository: String::new(),
        repository_id: None,
        expires_at: i64::MAX,
        read_only: true,
        owner: device.owner.clone(),
    }
}

/// Resolves a connected repository for a user-scoped credential, enforces the user's current
/// `Access` / forge role level on every request, and returns a device-bound `Principal`.
pub(super) async fn resolve_device_principal(
    state: &HubState,
    device: &DevicePrincipal,
    repo_name: &str,
) -> std::result::Result<Principal, ApiError> {
    validate_repository(repo_name)?;
    if !device.allows_repository(repo_name) {
        return Err(
            ApiError::new(StatusCode::FORBIDDEN, "repository_not_allowed").with_message(format!(
                "This cloud credential is not scoped to {repo_name}"
            )),
        );
    }
    let (repo, level) = devices::mint_level(state, &device.owner, repo_name, "mcp").await?;
    let read_only = (device.app_id.is_some() && !device.mcp_write) || level == Level::Read;
    let token_name = format!("mcp-{}", device.device_id);
    let owner_id = device.owner.id.clone();
    let device_id = device.device_id.clone();
    let full_name = repo.full_name.clone();
    let repository_id = repo.repository_id;
    let name_for_store = token_name.clone();
    let store = state.store.clone();
    let (token_id, expires_at) = blocking(state, move || {
        let now = unix_now();
        let existing = store.list_agent_tokens(&owner_id)?;
        if let Some(found) = existing.into_iter().find(|token| {
            !token.revoked
                && token.expires_at > now + 60
                && token.name == name_for_store
                && token.repository == full_name
                && token.repository_id == Some(repository_id)
                && token.read_only == read_only
        }) {
            return Ok((found.id, found.expires_at));
        }
        let secret =
            generate_secret().map_err(|_| HubError::Unavailable("random source".into()))?;
        let expires_at = now + DEVICE_AGENT_TOKEN_TTL_SECONDS;
        let token = NewAgentToken {
            owner: owner_id,
            name: name_for_store,
            repository: full_name,
            digest: agent_token_digest(secret.expose())?,
            expires_at,
            repository_id: Some(repository_id),
            read_only,
        };
        let id = store.insert_device_token(&token, &device_id, false)?;
        Ok((id, expires_at))
    })
    .await
    .map_err(|error| match error {
        HubError::Unauthorized => ApiError::unauthorized(),
        error => ApiError::from(error),
    })?;
    Ok(Principal {
        token_id,
        name: token_name,
        repository: repo.full_name,
        repository_id: Some(repo.repository_id),
        expires_at,
        read_only,
        owner: device.owner.clone(),
    })
}

/// JSON-RPC tool error body when a multi-repo credential omits `repo`.
pub(super) fn missing_repo_error() -> Value {
    let text = "Specify `repo` (`owner/name`) in tool arguments or the `X-AgentSCM-Repo` header. \
                Call `agentscm_work_repositories` to list connected repositories you can access.";
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": {"error": {"code": "invalid_request", "message": text}},
        "isError": true,
    })
}

/// JSON-RPC tool error body when `repo` is not a valid `owner/name`.
pub(super) fn invalid_repo_error() -> Value {
    let text = "Invalid `repo`: expected `owner/name` using [A-Za-z0-9._-].";
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": {"error": {"code": "invalid_request", "message": text}},
        "isError": true,
    })
}

/// Returns `401` with `WWW-Authenticate` when an inner handler rejects with `UNAUTHORIZED`.
pub(super) fn map_mcp_error(state: &HubState, error: ApiError) -> Response {
    if error.status() == StatusCode::UNAUTHORIZED {
        return unauthorized_response(state);
    }
    error.into_response()
}

#[cfg(test)]
#[path = "mcp_oauth_test.rs"]
mod tests;
