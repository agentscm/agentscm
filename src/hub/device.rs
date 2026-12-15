//! Computers signed in to the Hub: plain data, validation and event constructors.
//! The store holds the state; `login` serves the routes.
use serde_json::json;

use super::store::{Event, User, validate_repository};
use super::{HubError, Result};

const MAX_DEVICE_NAME_CHARS: usize = 64;
/// Maximum number of repositories in a cloud credential's explicit allowlist.
pub const MAX_CLOUD_ALLOWED_REPOSITORIES: usize = 100;
/// A computer credential unused this long stops working.
pub const DEVICE_IDLE_SECONDS: i64 = 90 * 24 * 60 * 60;
/// `last_used_at` is written at most this often.
pub(super) const DEVICE_TOUCH_SECONDS: i64 = 60 * 60;
/// Agent tokens a computer mints live this long; the client renews them.
pub const DEVICE_AGENT_TOKEN_TTL_SECONDS: i64 = 24 * 60 * 60;
/// Read-only tokens a computer mints (for the local page) live this long.
pub const DEVICE_READ_TOKEN_TTL_SECONDS: i64 = 30 * 60;
/// Refused sign-ins kept for administrators.
pub(super) const MAX_REFUSALS: i64 = 200;
pub(super) const REFUSAL_SECONDS: i64 = 30 * 24 * 60 * 60;
/// Computers listed per owner (or for an administrator).
pub(super) const MAX_DEVICES: i64 = 100;
/// Prefix for dynamically registered RFC 7591 OAuth clients; distinct from static app IDs.
pub const OAUTH_CLIENT_PREFIX: &str = "dcr_";
/// Unactivated dynamically registered OAuth clients expire quickly until a user approves a token.
pub const OAUTH_CLIENT_UNACTIVATED_TTL_SECONDS: i64 = 30 * 60;
/// Activated dynamically registered OAuth clients unused this long expire and are pruned.
pub const OAUTH_CLIENT_TTL_SECONDS: i64 = 90 * 24 * 60 * 60;
/// Maximum number of active dynamically registered OAuth clients retained per Hub.
pub const MAX_OAUTH_CLIENTS: i64 = 1000;

/// True when `app_id` identifies a dynamically registered RFC 7591 OAuth client.
pub fn is_dynamic_oauth_client(app_id: &str) -> bool {
    app_id.starts_with(OAUTH_CLIENT_PREFIX)
}

/// Kind of persistent credential stored in `hub_devices`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeviceKind {
    #[default]
    Computer,
    Cloud,
    App,
}

impl DeviceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Computer => "computer",
            Self::Cloud => "cloud",
            Self::App => "app",
        }
    }

    pub fn from_db(kind: &str, app_id: Option<&str>) -> Self {
        if app_id.is_some() {
            return Self::App;
        }
        match kind {
            "cloud" => Self::Cloud,
            "app" => Self::App,
            _ => Self::Computer,
        }
    }
}

/// 1 to 64 characters, no control characters, not blank.
pub fn validate_device_name(name: &str) -> Result<()> {
    if name.trim().is_empty()
        || name.chars().count() > MAX_DEVICE_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(HubError::Invalid(
            "computer name must be 1 to 64 printable characters".into(),
        ));
    }
    Ok(())
}

/// A dynamically registered public OAuth 2.1 client (RFC 7591) for remote MCP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthClient {
    /// `dcr_` + 32 lowercase hex.
    pub id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub expires_at: i64,
}

/// Validates and deduplicates an explicit repository allowlist for a cloud credential.
/// Passing `Some(&[])` is refused so callers explicitly pass `None` for all accessible repos.
pub fn validate_allowed_repositories(repos: &[String]) -> Result<Vec<String>> {
    if repos.is_empty() {
        return Err(HubError::Invalid(
            "repositories allowlist must not be empty; omit or pass null for all accessible repositories"
                .into(),
        ));
    }
    if repos.len() > MAX_CLOUD_ALLOWED_REPOSITORIES {
        return Err(HubError::Invalid(format!(
            "repositories allowlist may contain at most {MAX_CLOUD_ALLOWED_REPOSITORIES} repositories"
        )));
    }
    let mut out = Vec::with_capacity(repos.len());
    for repo in repos {
        let trimmed = repo.trim();
        validate_repository(trimmed)?;
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            out.push(trimmed.to_owned());
        }
    }
    out.sort_by_key(|r| r.to_ascii_lowercase());
    Ok(out)
}

/// Serializes an optional repository allowlist for storage in `hub_devices.allowed_repositories`.
pub(super) fn encode_allowed_repositories(repos: Option<&[String]>) -> Result<Option<String>> {
    repos
        .map(|list| {
            serde_json::to_string(list)
                .map_err(|_| HubError::Invalid("invalid repositories allowlist".into()))
        })
        .transpose()
}

/// Parses `hub_devices.allowed_repositories` from SQLite/PostgreSQL, failing closed on corrupt
/// or empty JSON so a malformed allowlist can never widen access to all repositories.
pub(super) fn decode_allowed_repositories(raw: Option<String>) -> Result<Option<Vec<String>>> {
    let Some(json) = raw else {
        return Ok(None);
    };
    let parsed: Vec<String> = serde_json::from_str(&json).map_err(|_| {
        HubError::Unavailable("corrupt allowed_repositories on stored device".into())
    })?;
    if parsed.is_empty() {
        return Err(HubError::Unavailable(
            "empty allowed_repositories on stored device".into(),
        ));
    }
    Ok(Some(parsed))
}

/// A computer, cloud credential, or connected app as its owner or an administrator sees it;
/// never the secret or digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// `dev_` + 32 lowercase hex.
    pub id: String,
    pub owner: User,
    pub name: String,
    pub kind: DeviceKind,
    /// Explicit repository allowlist for a cloud credential; None means all accessible repos.
    pub allowed_repositories: Option<Vec<String>>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
    /// Repositories with a live agent token minted through this computer, sorted.
    pub repositories: Vec<String>,
    /// The connected app this credential was issued to; None for a computer or cloud credential.
    pub app_id: Option<String>,
    /// True when the user explicitly consented to `mcp:write` for a remote MCP OAuth client.
    pub mcp_write: bool,
}

/// An authenticated computer, cloud, or connected-app credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevicePrincipal {
    pub device_id: String,
    pub name: String,
    pub kind: DeviceKind,
    /// Explicit repository allowlist for a cloud credential; None means all accessible repos.
    pub allowed_repositories: Option<Vec<String>>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub owner: User,
    /// The connected app this credential was issued to; None for a computer or cloud credential.
    pub app_id: Option<String>,
    /// True when the user explicitly consented to `mcp:write` for a remote MCP OAuth client.
    pub mcp_write: bool,
}

impl DevicePrincipal {
    pub fn is_cloud(&self) -> bool {
        self.kind == DeviceKind::Cloud
    }

    pub fn allows_repository(&self, repository: &str) -> bool {
        self.allowed_repositories.as_ref().is_none_or(|allowed| {
            allowed
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(repository))
        })
    }
}

/// Why a sign-in or a computer mint was refused, for administrators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub provider: String,
    pub host: String,
    pub forge_user_id: i64,
    pub login: String,
    pub reason: String,
    /// `sign_in`, `device_mint`, `cli_token`, `web_token`, `web_read_token`, or another route check.
    pub via: String,
    pub at: i64,
    pub count: i64,
}

/// A connected repository with how many computers and live agent tokens use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryUsage {
    pub id: String,
    pub full_name: String,
    pub host: String,
    pub connection: String,
    pub devices: i64,
    pub agent_tokens: i64,
}

impl Event {
    pub(super) fn device_created(
        device: &str,
        owner: &str,
        name: &str,
        app_id: Option<&str>,
        mcp_write: bool,
    ) -> Result<Self> {
        let kind = if app_id.is_some() {
            DeviceKind::App
        } else {
            DeviceKind::Computer
        };
        Self::new(
            "device_created",
            device,
            json!({"owner": owner, "name": name, "kind": kind.as_str(), "app_id": app_id, "mcp_write": mcp_write}),
        )
    }

    pub(super) fn cloud_credential_created(
        device: &str,
        owner: &str,
        name: &str,
        allowed_repositories: Option<&[String]>,
    ) -> Result<Self> {
        Self::new(
            "device_created",
            device,
            json!({
                "owner": owner,
                "name": name,
                "kind": DeviceKind::Cloud.as_str(),
                "allowed_repositories": allowed_repositories,
                "app_id": serde_json::Value::Null,
            }),
        )
    }

    /// `by` is the acting user, or `dev_…` when a computer revoked another.
    pub(super) fn device_revoked(device: &str, by: &str) -> Result<Self> {
        Self::new("device_revoked", device, json!({"by": by}))
    }

    pub(super) fn device_renamed(device: &str, name: &str) -> Result<Self> {
        Self::new("device_renamed", device, json!({"name": name}))
    }

    pub(super) fn auto_connected(device: &str, token: &str, repository: &str) -> Result<Self> {
        Self::new(
            "auto_connected",
            device,
            json!({"token": token, "repository": repository}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_bounded_and_printable() {
        assert!(validate_device_name("brandonfla's MacBook Pro").is_ok());
        assert!(validate_device_name(&"é".repeat(64)).is_ok());
        for bad in ["", "   ", "a\nb", &"x".repeat(65)] {
            assert!(validate_device_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn device_digests_differ_from_agent_token_digests() {
        let raw = "a".repeat(64);
        use super::super::store::{agent_token_digest, device_digest};
        assert_ne!(
            device_digest(&raw).unwrap(),
            agent_token_digest(&raw).unwrap()
        );
    }

    #[test]
    fn allowed_repositories_validation_and_matching() {
        assert!(validate_allowed_repositories(&[]).is_err());
        assert!(validate_allowed_repositories(&["not a repo".into()]).is_err());
        let too_many: Vec<String> = (0..=MAX_CLOUD_ALLOWED_REPOSITORIES)
            .map(|i| format!("acme/repo-{i}"))
            .collect();
        assert!(validate_allowed_repositories(&too_many).is_err());

        let normalized = validate_allowed_repositories(&[
            "acme/Beta".into(),
            "acme/alpha".into(),
            "ACME/BETA".into(),
        ])
        .unwrap();
        assert_eq!(normalized, vec!["acme/alpha", "acme/Beta"]);

        assert_eq!(DeviceKind::from_db("cloud", None), DeviceKind::Cloud);
        assert_eq!(
            DeviceKind::from_db("computer", Some("slack")),
            DeviceKind::App
        );
        assert_eq!(DeviceKind::from_db("computer", None), DeviceKind::Computer);

        // decode_allowed_repositories fails closed on corrupt or empty JSON.
        assert_eq!(decode_allowed_repositories(None).unwrap(), None);
        assert_eq!(
            decode_allowed_repositories(Some("[\"acme/alpha\"]".into())).unwrap(),
            Some(vec!["acme/alpha".into()])
        );
        assert!(decode_allowed_repositories(Some("not json".into())).is_err());
        assert!(decode_allowed_repositories(Some("[]".into())).is_err());
        assert!(decode_allowed_repositories(Some("{\"a\":1}".into())).is_err());
    }
}
