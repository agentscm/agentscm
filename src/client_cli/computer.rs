//! This computer's Hub credential on the client: mint agent tokens without a session, renew
//! them before they end, and connect a checkout automatically. Renewal and auto-connect run as
//! their own short processes, so a hook never waits on them past its budget.
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};

use agentscm::hub::forge_http;
use agentscm::hub::store::unix_now;
use agentscm::{Error, Result};

use super::{
    ConnectArgs, Minted, Preminted, Provider, connect_inner, identity_hostname, lifecycle_lock,
    minted_from, provider_name, retire_owned, revoke_minted, token_name, verify_token,
    write_owned_token,
};
use crate::client_config::{Connection, load, origin_identity, owned_token_path, update};
use crate::hub_cli::{self, HubAuth, SavedDevice, call};

/// A computer's agent token is renewed when less than this is left of its 24 hours.
pub(crate) const RENEW_BEFORE_SECONDS: i64 = 12 * 60 * 60;
/// A Hub that does not have a repository is not asked about it again for this long.
pub(crate) const NOT_CONNECTED_FOR: Duration = Duration::from_secs(5 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(10);

fn attempt_lock(root: &Path, operation: &str) -> Result<std::fs::File> {
    crate::client_config::acquire_lock(&attention_path(root)?.with_extension(operation))
}

fn device_generation(hub: &str) -> Option<String> {
    hub_cli::saved_device(hub)
        .ok()
        .flatten()
        .map(|device| device.id)
}

/// The reason and the one fix for a refusal kind, for a Hub too old to send its own message.
pub(crate) fn refusal_text(kind: &str, repo: &str, forge: &str) -> String {
    let repo = hub_cli::clean(repo);
    match kind {
        "not_connected" => {
            format!("{repo} isn't connected to this Hub yet; ask a Hub admin to connect it")
        }
        "insufficient_role" | "no_repository_role" => format!(
            "Your role on {repo} isn't enough for this Hub; ask a repository owner for more access"
        ),
        "access_check_unavailable" => format!(
            "The Hub can't check your access to {repo}; ask a Hub admin to check that repository's connection"
        ),
        "permission_unavailable" => format!(
            "{forge} didn't answer the Hub's access check; nothing changed, so try again in a minute"
        ),
        _ => agentscm::hub::error_envelope::ErrorCode::parse(kind)
            .unwrap_or(agentscm::hub::error_envelope::ErrorCode::SignInRequired)
            .message()
            .to_owned(),
    }
}

fn refusal_reply(reply: &Value, repo: &str, forge: &str) -> String {
    use agentscm::hub::error_envelope::{ErrorCode, decode};
    let kind = reply["error"].as_str().unwrap_or("sign_in_required");
    let code = ErrorCode::parse(kind).unwrap_or(ErrorCode::SignInRequired);
    let mut envelope = decode(code.status(), reply);
    if reply["message"].is_null()
        || reply["message"].as_str() == Some(code.message())
        || (matches!(
            kind,
            "not_connected"
                | "insufficient_role"
                | "no_repository_role"
                | "access_check_unavailable"
                | "permission_unavailable"
        ) && envelope.message.contains("[redacted]"))
    {
        envelope.message = refusal_text(kind, repo, forge);
    }
    envelope.render()
}

/// Why a mint through this computer did not happen.
#[derive(Debug)]
pub(super) enum MintError {
    /// The Hub does not have this repository.
    NotConnected(String),
    /// The Hub refused; the reason and the one fix.
    Refused(String),
    /// The Hub or the forge could not be reached or did not answer; nothing changed.
    Unavailable(String),
}

impl From<MintError> for Error {
    fn from(error: MintError) -> Self {
        match error {
            MintError::NotConnected(message)
            | MintError::Refused(message)
            | MintError::Unavailable(message) => Error::Invalid(message),
        }
    }
}

fn forge_of(provider: Option<Provider>, host: &str) -> &'static str {
    match provider {
        Some(Provider::Gitlab) => "GitLab",
        Some(Provider::Github) => "GitHub",
        None if host.contains("gitlab") => "GitLab",
        None => "GitHub",
    }
}

/// Mints with this computer's credential for `connection.hub`. None when this computer has no
/// credential there, the Hub predates computer credentials, or the Hub no longer accepts the
/// credential (it is then forgotten). `provider`, when known, must match the owner.
pub(super) async fn mint(
    connection: &Connection,
    provider: Option<Provider>,
    auto: bool,
) -> std::result::Result<Option<Minted>, MintError> {
    let local = |error: Error| MintError::Refused(error.to_string());
    let Some(device) = hub_cli::saved_device(&connection.hub).map_err(local)? else {
        return Ok(None);
    };
    let unavailable = || {
        MintError::Unavailable(format!(
            "{} could not be reached; the current connection keeps working and this is retried",
            connection.hub
        ))
    };
    let refused = |reply: &Value| {
        let kind = reply["error"].as_str().unwrap_or_default();
        let message = refusal_reply(
            reply,
            &connection.repo,
            forge_of(provider, &connection.origin_host),
        );
        match kind {
            "not_connected" => MintError::NotConnected(message),
            "permission_unavailable" => MintError::Unavailable(message),
            _ => MintError::Refused(message),
        }
    };
    let client = forge_http::client().map_err(|_| unavailable())?;
    let status_url = format!("{}/v1/hub/device", connection.hub);
    let (status, me) = call(
        &client,
        Method::GET,
        &status_url,
        Some(&device.secret),
        None,
    )
    .await
    .map_err(|_| unavailable())?;
    match status {
        200 => {}
        // A Hub from before computer credentials.
        404 => return Ok(None),
        401 => {
            let _ = hub_cli::forget_device_if(&connection.hub, &device.secret);
            return Ok(None);
        }
        400..=499 => return Err(refused(&me)),
        _ => return Err(unavailable()),
    }
    let owner_host = me["user"]["host"].as_str().and_then(identity_hostname);
    if owner_host.as_deref() != Some(connection.origin_host.as_str())
        || provider.is_some_and(|provider| me["user"]["provider"] != provider_name(provider))
    {
        // For auto-connect this Hub simply does not apply to the checkout's forge.
        return Err(if auto {
            MintError::NotConnected(String::new())
        } else {
            MintError::Refused(
                "This Hub sign-in is for another forge than the checkout's origin; sign in with the forge that hosts it".into(),
            )
        });
    }
    let body = json!({"name": token_name().map_err(local)?, "repository": connection.repo,
        "auto": auto});
    let url = format!("{}/v1/hub/device/tokens", connection.hub);
    let (status, reply) = call(
        &client,
        Method::POST,
        &url,
        Some(&device.secret),
        Some(body),
    )
    .await
    .map_err(|_| unavailable())?;
    match status {
        201 => minted_from(&reply, HubAuth::Device(device.secret))
            .map(Some)
            .map_err(|_| unavailable()),
        401 => {
            let _ = hub_cli::forget_device_if(&connection.hub, &device.secret);
            Ok(None)
        }
        400..=499 | 503 => Err(refused(&reply)),
        _ => Err(unavailable()),
    }
}

/// Checks the connection the way the next renewal will, without changing it: this computer's
/// credential is live and the Hub, asked now, would mint for the repository (a read-only token,
/// revoked at once). Ok is a sentence saying so; Err the reason and fix. None when this computer
/// has no credential for the Hub.
pub(crate) async fn check(connection: &Connection) -> Option<std::result::Result<String, String>> {
    let device = hub_cli::saved_device(&connection.hub).ok()??;
    let client = forge_http::client().ok()?;
    let hub = &connection.hub;
    let failed = |reply: &Value| {
        Err(refusal_reply(
            reply,
            &connection.repo,
            forge_of(None, &connection.origin_host),
        ))
    };
    let (status, me) = match call(
        &client,
        Method::GET,
        &format!("{hub}/v1/hub/device"),
        Some(&device.secret),
        None,
    )
    .await
    {
        Ok(reply) => reply,
        Err(_) => {
            return Some(Err(format!(
                "{hub} could not be reached; check again in a minute"
            )));
        }
    };
    if status != 200 {
        return Some(failed(&me));
    }
    let body = json!({"name": "agentscm-doctor", "repository": connection.repo,
        "read_only": true});
    let url = format!("{hub}/v1/hub/device/tokens");
    let (status, reply) = match call(
        &client,
        Method::POST,
        &url,
        Some(&device.secret),
        Some(body),
    )
    .await
    {
        Ok(reply) => reply,
        Err(_) => {
            return Some(Err(format!(
                "{hub} could not be reached; check again in a minute"
            )));
        }
    };
    if status != 201 {
        return Some(failed(&reply));
    }
    if let Some(id) = reply["id"].as_str() {
        let url = HubAuth::Device(device.secret.clone()).revoke_url(hub, id);
        let _ = call(&client, Method::DELETE, &url, Some(&device.secret), None).await;
    }
    Some(Ok(format!(
        "Connection verified: {} is signed in to {hub} as {}, and your role on {} allows coordination now.",
        hub_cli::clean(&device.name),
        hub_cli::clean(me["user"]["login"].as_str().unwrap_or("?")),
        hub_cli::clean(&connection.repo)
    )))
}

/// Gives this computer a credential from a live session, for sign-ins made before computers
/// had one. Best effort and silent; does nothing when it already has one or no session lives.
pub(crate) async fn enroll(hub: &str) {
    if !matches!(hub_cli::saved_device(hub), Ok(None)) {
        return;
    }
    let Ok((saved, session)) = hub_cli::load_session(Some(hub)) else {
        return;
    };
    let Ok(client) = forge_http::client() else {
        return;
    };
    let mut body = json!({});
    if let Some(name) = hub_cli::computer_name() {
        body["name"] = json!(name);
    }
    let url = format!("{saved}/v1/hub/devices");
    if let Ok((201, reply)) = call(&client, Method::POST, &url, Some(&session), Some(body)).await
        && let Some(device) = SavedDevice::from_reply(&reply["device"])
        && !hub_cli::save_device(&saved, &session, device.clone()).unwrap_or(false)
    {
        // Another sign-in won the race: this credential would never be used.
        let url = format!("{saved}/v1/hub/device");
        let _ = call(&client, Method::DELETE, &url, Some(&device.secret), None).await;
    }
}

/// A refusal that needs the person, kept per checkout for the hook:
/// `$XDG_CONFIG_HOME/agentscm/attention/<hash of the root>.json`, owner-only.
fn attention_path(root: &Path) -> Result<std::path::PathBuf> {
    maintenance_path(root.as_os_str().as_encoded_bytes(), "json")
}

fn maintenance_path(subject: &[u8], extension: &str) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let digest = agentscm::store::hex_encode(&Sha256::digest(subject));
    Ok(hub_cli::config_dir()?
        .join("agentscm")
        .join("attention")
        .join(format!("{digest}.{extension}")))
}

fn record_attention(root: &Path, message: Option<&str>) {
    let Ok(path) = attention_path(root) else {
        return;
    };
    match message {
        Some(message) => {
            let text = json!({"root": root, "message": message, "at": unix_now()}).to_string();
            let _ = hub_cli::write_private(&path, &text);
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The recorded refusal for the checkout at `root`, if any.
pub(crate) fn attention(root: &Path) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(attention_path(root).ok()?)
        .ok()?
        .take(16 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value["message"]
        .as_str()
        .filter(|message| !message.chars().any(char::is_control))
        .map(str::to_owned)
}

/// True when the checkout's own managed token ends within [`RENEW_BEFORE_SECONDS`].
pub(crate) fn due(connection: &Connection, now: i64) -> bool {
    connection.owned_token_id.is_some()
        && connection
            .owned_token_expires_at
            .is_some_and(|expires| expires - now < RENEW_BEFORE_SECONDS)
}

pub(crate) fn token_expired(connection: &Connection) -> bool {
    connection.owned_token_id.is_some()
        && connection
            .owned_token_expires_at
            .is_some_and(|expires| expires <= unix_now())
}

/// A managed rotation may change the token fields while keeping the checkout binding.
pub(crate) fn renewed_in_place(saved: &Connection, current: &Connection) -> bool {
    saved.owned_token_id.is_some()
        && current.owned_token_id.is_some()
        && Connection {
            token_file: current.token_file.clone(),
            owned_token_id: current.owned_token_id.clone(),
            owned_token_expires_at: current.owned_token_expires_at,
            ..saved.clone()
        } == *current
}

pub(crate) fn refreshed_token(saved: &Connection, checkout: &Path) -> Option<(Connection, String)> {
    let connections = load().ok()?;
    let (current, _) = crate::client_config::connection_for_checkout(&connections, checkout)?;
    if saved.owned_token_id == current.owned_token_id
        || !renewed_in_place(saved, current)
        || reconnect_required(saved)
        || token_expired(current)
        || !crate::client_config::is_current_in(current, checkout)
    {
        return None;
    }
    let token = super::read_token(&current.token_file).ok()?;
    Some((current.clone(), token))
}

pub(crate) fn reconnect_required(connection: &Connection) -> bool {
    let Some(id) = connection.owned_token_id.as_deref() else {
        return false;
    };
    let Ok(path) = attention_path(&connection.root) else {
        return true;
    };
    match std::fs::read_to_string(path.with_extension("reconnect")) {
        Ok(saved) => saved == id,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Fence the old account's managed connections before publishing another account's credential.
/// An explicit reconnect installs a new token ID, which makes the fence inapplicable.
pub(crate) fn reconnect_after_account_change(hub: &str, generation: &str) -> Result<bool> {
    let mut fenced = false;
    for connection in load()?.into_iter().filter(|saved| saved.hub == hub) {
        if let Some(id) = connection.owned_token_id {
            hub_cli::write_private(
                &attention_path(&connection.root)?.with_extension("reconnect"),
                &id,
            )?;
            fenced = true;
        }
    }
    hub_cli::write_private(&maintenance_path(hub.as_bytes(), "account")?, generation)?;
    Ok(fenced)
}

/// The account marker changes on a detected account switch, including after a prior rotation.
pub(crate) fn account_generation(hub: &str) -> Result<Option<String>> {
    match std::fs::read_to_string(maintenance_path(hub.as_bytes(), "account")?) {
        Ok(generation) => Ok(Some(generation)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Renewal {
    NotDue,
    Renewed,
    /// The Hub refused; the reason and fix.
    Refused(String),
    /// Try again later: the Hub or forge did not answer, or the connection changed meanwhile.
    Unavailable,
}

/// True when `latest` is a concurrent renewal of `saved`: a different managed token that is not
/// due yet.
fn superseded(saved: &Connection, latest: &Connection, now: i64) -> bool {
    latest.owned_token_id.is_some()
        && latest.owned_token_id != saved.owned_token_id
        && latest.hub == saved.hub
        && latest.repo == saved.repo
        && !due(latest, now)
}

/// Renews the checkout's managed token when it is due, or always with `force`: mint a new one,
/// save it, then revoke the old one, so a failure part way leaves a working token.
async fn renew(root: &Path, force: bool, expected: Option<&str>) -> Result<Renewal> {
    let Some(saved) = load()?
        .into_iter()
        .find(|connection| connection.root == root)
    else {
        return Ok(Renewal::NotDue);
    };
    if saved.owned_token_id.is_none()
        || expected.is_some_and(|id| saved.owned_token_id.as_deref() != Some(id))
        || (!force && !due(&saved, unix_now()))
    {
        return Ok(Renewal::NotDue);
    }
    if reconnect_required(&saved) {
        return Ok(Renewal::Refused(
            "The Hub sign-in changed. Run `agentscm client connect` in this checkout".into(),
        ));
    }
    if !crate::client_config::is_current(&saved) {
        return Ok(Renewal::Unavailable);
    }
    enroll(&saved.hub).await;
    let minted = match mint(&saved, None, false).await {
        Ok(Some(minted)) => minted,
        // Still signed in only through a session (an older Hub): that path renews nothing.
        Ok(None) if hub_cli::is_signed_in(Some(&saved.hub)).unwrap_or(false) => {
            return Ok(Renewal::Unavailable);
        }
        Ok(None) => {
            return Ok(Renewal::Refused(refusal_text(
                "sign_in_required",
                &saved.repo,
                "",
            )));
        }
        Err(MintError::Unavailable(_)) => return Ok(Renewal::Unavailable),
        Err(MintError::NotConnected(message) | MintError::Refused(message)) => {
            return Ok(Renewal::Refused(message));
        }
    };
    let verified = match verify_token(&saved, &minted.token).await {
        Ok(verified) => verified,
        Err(_) => {
            revoke_minted(&saved, &minted).await;
            return Ok(Renewal::Unavailable);
        }
    };
    let mut renewed = saved.clone();
    renewed.token_file = owned_token_path(&saved, &minted.id)?;
    renewed.owned_token_id = Some(minted.id.clone());
    renewed.owned_token_expires_at = Some(verified.expires_at);
    let lifecycle = lifecycle_lock()?;
    let latest = load()?
        .into_iter()
        .find(|connection| connection.root == root);
    // Another hook process renewed this checkout while we minted: its token is current, so ours
    // is surplus. Reporting that as unavailable would show a working connection as failed.
    if latest
        .as_ref()
        .is_some_and(|latest| superseded(&saved, latest, unix_now()))
    {
        drop(lifecycle);
        revoke_minted(&saved, &minted).await;
        return Ok(Renewal::Renewed);
    }
    let unchanged = latest.is_some_and(|latest| latest == saved)
        && !reconnect_required(&saved)
        && crate::client_config::is_current(&saved)
        && hub_cli::saved_device(&saved.hub)
            .ok()
            .flatten()
            .is_some_and(|device| device.secret == minted.auth.secret());
    let saved_new = unchanged
        && write_owned_token(&renewed.token_file, &minted.token).is_ok()
        && match update(root, Some(&saved), Some(renewed.clone())) {
            Ok(()) => true,
            Err(_) => {
                let _ = std::fs::remove_file(&renewed.token_file);
                false
            }
        };
    drop(lifecycle);
    if !saved_new {
        revoke_minted(&saved, &minted).await;
        return Ok(Renewal::Unavailable);
    }
    retire_owned(&saved, true).await;
    Ok(Renewal::Renewed)
}

/// Coalesce automatic recovery across MCP and hooks. The rejected token and computer
/// credential distinguish a fresh failure from a retry after another process or login.
pub(crate) async fn recover(root: &Path, rejected: &str) -> Result<Renewal> {
    let _attempt = attempt_lock(root, "recover-lock")?;
    let Some(saved) = load()?.into_iter().find(|saved| saved.root == root) else {
        return Ok(Renewal::NotDue);
    };
    if saved.owned_token_id.as_deref() != Some(rejected)
        || !crate::client_config::is_current(&saved)
    {
        return Ok(Renewal::NotDue);
    }
    let config = hub_cli::config_dir()?;
    let generation = device_generation(&saved.hub);
    let key = format!(
        "recover\0{}\0{}\0{rejected}",
        saved.root.display(),
        generation.as_deref().unwrap_or_default()
    );
    if crate::hook_cli::marked_within(&config, &key, RETRY_AFTER) {
        return Ok(Renewal::Unavailable);
    }
    crate::hook_cli::mark(&config, &key);
    let result = renew(root, true, Some(rejected)).await?;
    match &result {
        Renewal::Renewed => record_attention(root, None),
        Renewal::Refused(message)
            if device_generation(&saved.hub) == generation
                || device_generation(&saved.hub).is_none() =>
        {
            record_attention(root, Some(message));
        }
        _ => {}
    }
    Ok(result)
}

/// `agentscm client renew`: prints one JSON line, `{"result": "renewed" | "not_due" |
/// "unavailable" | "refused", "message"?}`.
pub(crate) async fn renew_command(root: &Path, rejected: Option<&str>) -> Result<()> {
    let renewal = match rejected {
        Some(rejected) => recover(root, rejected).await?,
        None => renew(root, false, None).await?,
    };
    match &renewal {
        Renewal::Renewed => record_attention(root, None),
        Renewal::Refused(message) if rejected.is_none() => record_attention(root, Some(message)),
        Renewal::NotDue | Renewal::Unavailable | Renewal::Refused(_) => {}
    }
    let line = match renewal {
        Renewal::NotDue => json!({"result": "not_due"}),
        Renewal::Renewed => json!({"result": "renewed"}),
        Renewal::Unavailable => json!({"result": "unavailable"}),
        Renewal::Refused(message) => json!({"result": "refused", "message": message}),
    };
    println!("{line}");
    Ok(())
}

/// After a sign-in replaced this computer's credential, which revoked every agent token issued
/// through it: renews each checkout connected to `hub` with a managed token. Each one not
/// renewed is recorded for its next agent and returned.
pub(crate) async fn renew_after_sign_in(hub: &str) -> Vec<String> {
    let roots: Vec<PathBuf> = load()
        .unwrap_or_default()
        .into_iter()
        .filter(|connection| connection.hub == hub && connection.owned_token_id.is_some())
        .map(|connection| connection.root)
        .collect();
    let mut failed = Vec::new();
    for root in roots {
        let why = match renew(&root, true, None).await {
            // NotDue: the connection was removed meanwhile.
            Ok(Renewal::Renewed | Renewal::NotDue) => {
                record_attention(&root, None);
                continue;
            }
            Ok(Renewal::Refused(message)) => message,
            Ok(Renewal::Unavailable) => "the Hub did not answer".to_owned(),
            Err(error) => error.to_string(),
        };
        let message = format!(
            "The connection of {} was not renewed ({why}); reconnect it with `agentscm client connect` in that folder.",
            root.display()
        );
        record_attention(&root, Some(&message));
        failed.push(message);
    }
    failed
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AutoConnect {
    /// Connected to this repository.
    Connected(String),
    /// A Hub that has the repository refused; the reason and fix.
    Refused(String),
    /// No Hub with auto-connect on has this repository; a fork's hint when a Hub gave one.
    NotConnected(Option<String>),
    /// Auto-connect is off everywhere, the checkout has no usable origin, or a Hub did not
    /// answer.
    Skipped,
}

pub(crate) fn not_connected_key(hub: &str, device: &str, host: &str, repo: &str) -> String {
    format!(
        "not-connected\0{hub}\0{device}\0{host}\0{}",
        repo.to_ascii_lowercase()
    )
}

/// Remove a cached `not_connected` marker for `(hub, device, host, repo)` so a newly connected
/// repository activates immediately on the next hook call without waiting for TTL expiry.
pub(crate) fn clear_not_connected_marker_in(
    config: &Path,
    hub: &str,
    device: &str,
    host: &str,
    repo: &str,
) {
    crate::hook_cli::clear_mark(config, &not_connected_key(hub, device, host, repo));
}

pub(crate) fn clear_not_connected_marker(hub: &str, host: &str, repo: &str) {
    if let (Some(device), Ok(config)) = (device_generation(hub), hub_cli::config_dir()) {
        clear_not_connected_marker_in(&config, hub, &device, host, repo);
    }
}

/// Connects the checkout at `root` through the first Hub with auto-connect on that has its
/// repository. Only this computer's credential is used, nothing is printed, no sign-in starts
/// and no file in the checkout is written; the connect path keeps its program fence,
/// lifecycle lock and origin revalidation.
async fn auto_connect(root: &Path, agent: Option<&str>) -> AutoConnect {
    let Ok(_attempt) = attempt_lock(root, "connect-lock") else {
        return AutoConnect::Skipped;
    };
    if let Ok(saved) = load()
        && let Some(saved) = saved.iter().find(|saved| saved.root == root)
    {
        return AutoConnect::Connected(saved.repo.clone());
    }
    let Ok(hubs) = hub_cli::auto_connect_hubs() else {
        return AutoConnect::Skipped;
    };
    let (Ok((host, repo)), Ok(config)) = (origin_identity(root), hub_cli::config_dir()) else {
        return AutoConnect::Skipped;
    };
    let mut not_connected = None;
    for hub in hubs {
        let Some(device) = device_generation(&hub) else {
            continue;
        };
        let key = not_connected_key(&hub, &device, &host, &repo);
        if crate::hook_cli::marked_within(&config, &key, NOT_CONNECTED_FOR) {
            not_connected.get_or_insert(None);
            continue;
        }
        let attempt = format!("auto-connect\0{}\0{device}\0{host}\0{repo}", root.display());
        if crate::hook_cli::marked_within(&config, &attempt, RETRY_AFTER) {
            continue;
        }
        crate::hook_cli::mark(&config, &attempt);
        let probe = Connection {
            root: root.to_owned(),
            origin_host: host.clone(),
            hub: hub.clone(),
            repo: repo.clone(),
            token_file: Default::default(),
            report_completion: false,
            owned_token_id: None,
            owned_token_expires_at: None,
            agents: Vec::new(),
        };
        let minted = match mint(&probe, None, true).await {
            Ok(Some(minted)) => minted,
            Ok(None) | Err(MintError::Unavailable(_)) => continue,
            Err(MintError::NotConnected(message)) => {
                crate::hook_cli::mark(&config, &key);
                // A Hub that recognised a fork says which repository to use instead.
                let hint = message.contains(" fork of ").then_some(message);
                not_connected = Some(not_connected.flatten().or(hint));
                continue;
            }
            Err(MintError::Refused(message))
                if device_generation(&hub).as_deref() == Some(&device) =>
            {
                return AutoConnect::Refused(message);
            }
            Err(MintError::Refused(_)) => continue,
        };
        let (id, auth) = (minted.id.clone(), minted.auth.clone());
        let args = ConnectArgs {
            hub: Some(hub.clone()),
            no_sign_in: true,
            auto: true,
            minted: Some(Preminted(minted)),
            ..ConnectArgs::default()
        };
        let result = connect_inner(args, root.to_owned(), None, None).await;
        let kept = load().ok().is_some_and(|saved| {
            saved
                .iter()
                .any(|connection| connection.owned_token_id.as_deref() == Some(id.as_str()))
        });
        if !kept {
            // Connect revokes what it minted when it fails, but not a token it never used.
            let unused = Minted {
                id,
                token: String::new(),
                auth,
            };
            revoke_minted(&probe, &unused).await;
        }
        return match result {
            Ok(()) => {
                clear_not_connected_marker_in(&config, &hub, &device, &host, &repo);
                record_agent(root, agent);
                AutoConnect::Connected(repo)
            }
            Err(Error::Invalid(message)) => AutoConnect::Refused(message),
            Err(error) => AutoConnect::Refused(error.to_string()),
        };
    }
    match not_connected {
        Some(hint) => AutoConnect::NotConnected(hint),
        None => AutoConnect::Skipped,
    }
}

/// `agentscm client auto-connect`: prints one JSON line, `{"result": "connected" |
/// "refused" | "not_connected" | "skipped", "repository"?, "message"?}`.
pub(crate) async fn auto_connect_command(root: &Path, agent: Option<&str>) -> Result<()> {
    let result = auto_connect(root, agent).await;
    match &result {
        AutoConnect::Connected(_) => record_attention(root, None),
        AutoConnect::Refused(message) | AutoConnect::NotConnected(Some(message)) => {
            record_attention(root, Some(message));
        }
        AutoConnect::NotConnected(None) | AutoConnect::Skipped => {}
    }
    let line = match result {
        AutoConnect::Connected(repo) => json!({"result": "connected", "repository": repo}),
        AutoConnect::Refused(message) => json!({"result": "refused", "message": message}),
        AutoConnect::NotConnected(hint) => json!({"result": "not_connected", "message": hint}),
        AutoConnect::Skipped => json!({"result": "skipped"}),
    };
    println!("{line}");
    Ok(())
}

/// Records the agent whose hook connected the checkout, as `client setup` does, so removing
/// another checkout never takes away the user-level hooks this one relies on.
fn record_agent(root: &Path, agent: Option<&str>) {
    let Some(agent) = agent.filter(|agent| crate::client_config::AGENTS.contains(agent)) else {
        return;
    };
    let Ok(Some(saved)) =
        load().map(|saved| saved.into_iter().find(|connection| connection.root == root))
    else {
        return;
    };
    if !saved.agents.iter().any(|known| known == agent) {
        let mut recorded = saved.clone();
        recorded.agents.push(agent.to_owned());
        let _ = update(root, Some(&saved), Some(recorded));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(id: Option<&str>, expires: Option<i64>) -> Connection {
        Connection {
            root: "/work/widgets".into(),
            origin_host: "github.com".into(),
            hub: "https://hub.example".into(),
            repo: "acme/widgets".into(),
            token_file: "/config/token".into(),
            report_completion: false,
            owned_token_id: id.map(str::to_owned),
            owned_token_expires_at: expires,
            agents: Vec::new(),
        }
    }

    #[test]
    fn only_a_managed_token_near_its_end_is_due() {
        let now = 1_000_000;
        let id = Some("tok_0123");
        assert!(!due(
            &connection(id, Some(now + RENEW_BEFORE_SECONDS + 1)),
            now
        ));
        assert!(due(
            &connection(id, Some(now + RENEW_BEFORE_SECONDS - 1)),
            now
        ));
        assert!(due(&connection(id, Some(now - 10)), now));
        // A supplied token's lifecycle is managed elsewhere.
        assert!(!due(&connection(None, None), now));
    }

    #[test]
    fn a_concurrent_renewal_supersedes_ours_but_other_changes_do_not() {
        let now = 1_000_000;
        let stale = connection(Some("tok_old"), Some(now - 10));
        let fresh = connection(Some("tok_new"), Some(now + 2 * RENEW_BEFORE_SECONDS));
        assert!(superseded(&stale, &fresh, now));
        // The same token, a renewal that is itself already due, or another repository is not.
        assert!(!superseded(&stale, &stale, now));
        assert!(!superseded(
            &stale,
            &connection(Some("tok_new"), Some(now)),
            now
        ));
        let mut other = fresh.clone();
        other.repo = "acme/other".into();
        assert!(!superseded(&stale, &other, now));
        // A binding switched to a supplied token is not a renewal either.
        assert!(!superseded(&stale, &connection(None, None), now));
    }

    #[test]
    fn every_fallback_refusal_has_a_reason_and_a_fix() {
        for kind in [
            "not_connected",
            "insufficient_role",
            "access_check_unavailable",
            "permission_unavailable",
            "not_allowed",
            "user_disabled",
            "sign_in_required",
        ] {
            let text = refusal_text(kind, "acme/widgets", "GitHub");
            assert!(text.contains("; "), "{kind} has no fix: {text}");
        }
    }

    #[test]
    fn old_hub_refusals_keep_repository_and_forge_guidance() {
        for body in [
            json!({"error":"permission_unavailable"}),
            serde_json::to_value(agentscm::hub::error_envelope::decode(
                503,
                &json!({"error":"permission_unavailable"}),
            ))
            .unwrap(),
        ] {
            assert!(
                refusal_reply(&body, "acme/widgets", "GitLab").contains("GitLab didn't answer")
            );
        }
        assert!(
            refusal_reply(&json!({"error":"not_connected"}), "acme/widgets", "GitHub")
                .contains("acme/widgets isn't connected")
        );
    }
}
