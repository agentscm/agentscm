use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use agentscm::hub::HubError;
use agentscm::hub::forge_http::{self, check_base_url, send};
use agentscm::hub::http::{self, HubConfig};
use agentscm::hub::store::unix_now;
use agentscm::{Error, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clap::{Subcommand, ValueEnum};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const DEFAULT_DATABASE_URL: &str = "sqlite:///data/hub.sqlite";
/// How long a browser sign-in waits for the browser to come back.
const LOOPBACK_WAIT: Duration = Duration::from_secs(180);
/// How often a waiting browser sign-in says it is still waiting.
const LOOPBACK_PROGRESS: Duration = Duration::from_secs(30);
const HUB_BODY_BYTES: usize = 4 * 1024 * 1024;
const SESSION_FILE_BYTES: u64 = 64 * 1024;
const MAX_SAVED_SESSIONS: usize = 32;
const MAX_SESSION_BYTES: usize = 4096;
const SESSION_LOCK_WAIT: Duration = Duration::from_secs(1);
const SESSION_LOCK_RETRY: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Provider {
    Github,
    Gitlab,
}

#[derive(Debug, Subcommand)]
pub enum HubCommand {
    /// Configure and verify the optional private Slack integration.
    Slack {
        #[command(subcommand)]
        command: crate::slack_cli::SlackCommand,
    },
    /// Serve the hub API. The database comes from AGENTSCM_DATABASE_URL
    /// (default sqlite:///data/hub.sqlite), never from a flag. Sign-in is
    /// enabled by AGENTSCM_GITHUB_* and AGENTSCM_GITLAB_* variables.
    Serve {
        #[arg(long, default_value = "127.0.0.1:7332")]
        bind: SocketAddr,
        /// Allow a non-loopback bind address.
        #[arg(long)]
        public: bool,
        #[arg(long, default_value = "/data/objects")]
        objects: PathBuf,
        /// URL browsers reach this hub at (default http://<bind>).
        #[arg(long)]
        public_url: Option<String>,
        /// Directory for GitHub App credentials (mode 0700, created if absent).
        #[arg(long, default_value = "/data/secrets")]
        secrets: PathBuf,
        /// Seconds between GitHub polls.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(10..))]
        poll_seconds: u64,
        /// How many days back a branch's last commit counts as recent.
        #[arg(long, default_value_t = 14, value_parser = clap::value_parser!(i64).range(1..=365))]
        activity_days: i64,
        /// Days an uploaded shared-conversation body stays readable before it expires.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(i64).range(1..=3650))]
        shared_conversation_retention_days: i64,
    },
    /// Sign in to a hub; the session is saved for the token commands.
    Login {
        /// Hub URL, such as https://hub.example.com (default: AGENTSCM_HUB, then the only saved Hub).
        #[arg(long)]
        hub: Option<String>,
        /// Forge to sign in with (default: the Hub's only sign-in provider).
        #[arg(long, value_enum)]
        provider: Option<Provider>,
        /// Sign in with a code on another device instead of this computer's browser (the
        /// default over SSH or without a display).
        #[arg(long)]
        device: bool,
        /// Do not let agents connect themselves to this Hub.
        #[arg(long)]
        no_auto_connect: bool,
    },
    /// End one saved session on its hub and remove it locally.
    Logout {
        /// Hub to sign out of (default: the current saved hub).
        #[arg(long)]
        hub: Option<String>,
    },
    /// Inspect or remove saved Hub sign-ins without showing their secrets.
    Sessions {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Who this computer is signed in to a Hub as: login, computer, auto-connect and the
    /// checkouts connected to it.
    Whoami {
        /// Hub to show (default: every saved Hub).
        #[arg(long)]
        hub: Option<String>,
    },
    /// List, rename or revoke the computers signed in to a Hub as you.
    Devices {
        #[command(subcommand)]
        command: DeviceCommand,
    },
    /// Let agents connect themselves in checkouts of repositories on a Hub (on), or stop.
    AutoConnect {
        #[arg(value_enum)]
        state: Switch,
        /// Hub to change (default: the current saved hub).
        #[arg(long)]
        hub: Option<String>,
    },
    /// Mint an agent token for one repository straight into this computer's Hub database, for a
    /// local Hub that has no forge sign-in. The database comes from AGENTSCM_DATABASE_URL, as for
    /// `hub serve`. The token is printed once, on standard output; only its digest is stored.
    LocalToken {
        /// Repository the token works in, as OWNER/NAME.
        #[arg(long)]
        repo: String,
        /// The local person the agent works for. It becomes a Hub user on host `localhost`, so it
        /// is never mistaken for a forge account; the same login is always the same user.
        #[arg(long)]
        login: String,
        /// The agent's name, shown beside its work.
        #[arg(long, default_value = "agent")]
        name: String,
        /// Hours until the token expires (1 to 720).
        #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(i64).range(1..=720))]
        hours: i64,
    },
    /// Print the link to the read-only page this computer's Hub serves at /local/, which shows
    /// what your agents are doing. The link holds a token that can only read, for 12 hours, and
    /// works only on a Hub listening on this computer without --public. The database comes from
    /// AGENTSCM_DATABASE_URL, as for `hub serve`.
    Page {
        /// Repository the page shows, as OWNER/NAME.
        #[arg(long)]
        repo: String,
        /// The local person the page is for; the same login as `hub local-token` is the same person.
        #[arg(long)]
        login: String,
        /// Address the Hub listens on (the `hub serve` default).
        #[arg(long, default_value = "127.0.0.1:7332")]
        bind: SocketAddr,
    },
    /// Manage agent tokens with the saved session.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Create, list or revoke dedicated cloud credentials (90-day sliding idle expiry, mint-only).
    CloudToken {
        #[command(subcommand)]
        command: CloudTokenCommand,
    },
    /// Connect GitHub (administrators).
    Github {
        #[command(subcommand)]
        command: GithubCommand,
    },
    /// List and manage forge connections (administrators).
    Connections {
        #[command(subcommand)]
        command: ConnectionCommand,
    },
    /// Publish a git-export mirror's exported revision as a GitHub branch and pull request,
    /// through the hub. Uses the agent token configured like `agentscm intent`.
    #[cfg(unix)]
    Publish(crate::publish_cli::PublishArgs),
}

#[derive(Debug, Subcommand)]
pub enum GithubCommand {
    /// Start creating a GitHub App; the setup URL is printed alone on stdout.
    Setup {
        #[arg(long)]
        name: String,
        /// Create the app in this organization instead of your account.
        #[arg(long)]
        org: Option<String>,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Register an existing GitHub App from a credentials file in the Hub's secrets directory.
    /// Prints what would change; `--yes` registers it and repoints the App's webhook.
    Adopt {
        /// The file's name in the secrets directory, such as `my-app.json`.
        file: String,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        hub: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
pub enum ConnectionCommand {
    List {
        #[arg(long)]
        hub: Option<String>,
    },
    /// Discover repositories and poll the connection now.
    Refresh {
        id: String,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Turn the pull request comment and commit status on or off.
    Outbound {
        id: String,
        #[arg(value_enum)]
        state: Switch,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Connect one repository to a PAT connection.
    AddRepo {
        id: String,
        /// owner/name
        repo: String,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Move one repository to another GitHub App connection. Prints what would change;
    /// `--yes` moves it.
    TransferRepo {
        /// The repository's `rep_` id (`id` in `GET /v1/hub/admin/repositories`).
        repo: String,
        /// The App connection to move it to.
        #[arg(long)]
        to: String,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        hub: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum TokenCommand {
    /// Create a token for one repository; the secret is printed alone on stdout.
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        repo: String,
        /// Lifetime such as 90s, 30m, 8h or 7d (at most 30d).
        #[arg(long, default_value = "8h")]
        ttl: String,
        /// A token that may only read (for the status page); the hub refuses it on every write.
        #[arg(long)]
        read_only: bool,
        #[arg(long)]
        hub: Option<String>,
    },
    List {
        #[arg(long)]
        hub: Option<String>,
    },
    Revoke {
        id: String,
        #[arg(long)]
        hub: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum CloudTokenCommand {
    /// Create a dedicated cloud credential (90-day sliding idle expiry, mint-only); the secret is
    /// printed alone on stdout. Pass one or more `--repo` values, or `--all-repos`.
    Create {
        #[arg(long)]
        name: String,
        /// Restrict this credential to these repositories (owner/name, repeatable).
        #[arg(long = "repo")]
        repos: Vec<String>,
        /// Allow this credential to mint tokens for any repository you can access on the Hub.
        #[arg(long)]
        all_repos: bool,
        #[arg(long)]
        hub: Option<String>,
    },
    /// List your cloud credentials on the Hub, without their secrets.
    List {
        #[arg(long)]
        hub: Option<String>,
    },
    /// Revoke a cloud credential and every agent token it minted.
    Revoke {
        id: String,
        #[arg(long)]
        hub: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DeviceCommand {
    /// This computer and your other computers on the Hub, without their secrets.
    List {
        #[arg(long)]
        hub: Option<String>,
    },
    /// Rename this computer on the Hub.
    Rename {
        name: String,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Sign one of your computers out of the Hub; its agents stop at their next call.
    Revoke {
        id: String,
        #[arg(long)]
        hub: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// List saved Hub sign-ins and their local expiry.
    List,
    /// Remove a saved sign-in locally without contacting its Hub.
    Remove {
        #[arg(long)]
        hub: String,
    },
}

pub fn telemetry_action(command: &HubCommand) -> bool {
    match command {
        HubCommand::Serve { .. }
        | HubCommand::Slack { .. }
        | HubCommand::LocalToken { .. }
        | HubCommand::Page { .. } => false,
        HubCommand::Token {
            command: TokenCommand::List { .. },
        }
        | HubCommand::CloudToken {
            command: CloudTokenCommand::List { .. },
        }
        | HubCommand::Connections {
            command: ConnectionCommand::List { .. },
        } => false,
        HubCommand::Sessions {
            command: SessionCommand::List,
        }
        | HubCommand::Devices {
            command: DeviceCommand::List { .. },
        }
        | HubCommand::Whoami { .. } => false,
        HubCommand::Login { .. }
        | HubCommand::Logout { .. }
        | HubCommand::Sessions { .. }
        | HubCommand::Devices { .. }
        | HubCommand::AutoConnect { .. }
        | HubCommand::Token { .. }
        | HubCommand::CloudToken { .. }
        | HubCommand::Github { .. }
        | HubCommand::Connections { .. } => true,
        #[cfg(unix)]
        HubCommand::Publish(_) => true,
    }
}

#[cfg_attr(not(unix), allow(unused_variables))]
pub async fn run(command: HubCommand, data_dir: &std::path::Path) -> Result<()> {
    match command {
        HubCommand::Slack { command } => crate::slack_cli::run(command).await,
        HubCommand::Serve {
            bind,
            public,
            objects,
            public_url,
            secrets,
            poll_seconds,
            activity_days,
            shared_conversation_retention_days,
        } => http::serve(HubConfig {
            database_url: database_url()?,
            objects,
            bind,
            public,
            public_url,
            secrets,
            poll_seconds,
            activity_days,
            shared_conversation_retention_days,
        })
        .await
        .map_err(map_hub_error),
        HubCommand::Login {
            hub,
            provider,
            device,
            no_auto_connect,
        } => {
            let hub = match hub {
                Some(hub) => check_base_url(&hub).map_err(map_hub_error)?,
                None => default_hub()?,
            };
            let endpoint = resolve_login_endpoint(&hub, provider).await?;
            let how = if device { SignIn::Device } else { SignIn::Auto };
            let who = sign_in_endpoint(&hub, endpoint, None, how, no_auto_connect).await?;
            eprintln!("{}", signed_in_line(&hub, &who));
            Ok(())
        }
        HubCommand::Logout { hub } => logout(hub.as_deref()).await,
        HubCommand::Sessions { command } => sessions(command),
        HubCommand::Devices { command } => devices(command).await,
        HubCommand::Whoami { hub } => whoami(hub.as_deref()).await,
        HubCommand::AutoConnect { state, hub } => {
            let on = matches!(state, Switch::On);
            let hub = set_auto_connect(hub.as_deref(), on)?;
            eprintln!(
                "Auto-connect is {} for {hub}.",
                if on { "on" } else { "off" }
            );
            Ok(())
        }
        HubCommand::LocalToken {
            repo,
            login,
            name,
            hours,
        } => {
            let url = database_url()?;
            let secret =
                tokio::task::spawn_blocking(move || local_token(&url, &repo, &login, &name, hours))
                    .await
                    .map_err(|_| invalid("local token task failed"))??;
            println!("{secret}");
            Ok(())
        }
        HubCommand::Page { repo, login, bind } => {
            let url = database_url()?;
            let link = tokio::task::spawn_blocking(move || page_link(&url, &repo, &login, bind))
                .await
                .map_err(|_| invalid("local page task failed"))??;
            println!("{link}");
            Ok(())
        }
        HubCommand::Token { command } => token(command).await,
        HubCommand::CloudToken { command } => cloud_token(command).await,
        HubCommand::Github { command } => github(command).await,
        HubCommand::Connections { command } => connections(command).await,
        #[cfg(unix)]
        HubCommand::Publish(args) => crate::publish_cli::run(args, data_dir).await,
    }
}

/// A short-timeout client that ignores configured proxies and never follows redirects.
pub(crate) fn direct_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
}

fn database_url() -> Result<String> {
    match std::env::var("AGENTSCM_DATABASE_URL") {
        Ok(url) => Ok(url),
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_DATABASE_URL.into()),
        Err(_) => Err(Error::Invalid(
            "AGENTSCM_DATABASE_URL is not valid unicode".into(),
        )),
    }
}

/// An agent token for `repo`, owned by the local person `login`, minted into the existing Hub
/// database at `database_url`. The identity is GitHub-shaped so the store accepts it, but on host
/// `localhost`, which no forge sign-in uses, with an id derived from the lowercased login so one
/// login is one user. Refused on a Hub that has a forge connection or anyone signed in through a
/// forge: there, tokens come from `hub token create` or `client setup`.
fn local_token(
    database_url: &str,
    repo: &str,
    login: &str,
    name: &str,
    hours: i64,
) -> Result<String> {
    let (store, user) = local_user(database_url, repo, login)?;
    let (_, secret) =
        agentscm::hub::store::mint_agent_token(&*store, &user.id, name, repo, hours * 3600)
            .map_err(map_hub_error)?;
    Ok(secret.expose().to_owned())
}

/// How long the link `hub page` prints keeps working.
const PAGE_LINK_HOURS: i64 = 12;

/// The link to the local page of the Hub at `bind`: a read-only token for `repo`, owned by the
/// local person `login` as in [`local_token`], in the link's fragment so no server or log sees it.
fn page_link(database_url: &str, repo: &str, login: &str, bind: SocketAddr) -> Result<String> {
    if !bind.ip().is_loopback() {
        return Err(Error::Invalid(
            "the local page is served only on a loopback address".into(),
        ));
    }
    let (store, user) = local_user(database_url, repo, login)?;
    let (_, secret, _) = agentscm::hub::store::mint_local_web_read_token(
        &*store,
        &user.id,
        repo,
        PAGE_LINK_HOURS * 3600,
    )
    .map_err(map_hub_error)?;
    Ok(format!("http://{bind}/local/#token={}", secret.expose()))
}

/// The existing Hub database at `database_url` and the local person `login` in it, made if new.
fn local_user(
    database_url: &str,
    repo: &str,
    login: &str,
) -> Result<(
    std::sync::Arc<dyn agentscm::hub::store::Store>,
    agentscm::hub::store::User,
)> {
    use agentscm::hub::store::{self, ForgeIdentity, LOCAL_HOST};
    store::validate_repository(repo).map_err(map_hub_error)?;
    let login = login.to_ascii_lowercase();
    let store = store::open_existing(database_url).map_err(map_hub_error)?;
    let forge_people = store.list_users().map_err(map_hub_error)?;
    if !store.connections().map_err(map_hub_error)?.is_empty()
        || forge_people
            .iter()
            .any(|user| user.identity.host != LOCAL_HOST)
    {
        return Err(Error::Invalid(
            "this Hub has a forge connection or forge sign-ins; use `agentscm hub token create` or `agentscm client setup` there".into(),
        ));
    }
    let digest = Sha256::digest(login.as_bytes());
    let mut id = [0u8; 8];
    id.copy_from_slice(&digest[..8]);
    let identity = ForgeIdentity {
        provider: "github".into(),
        host: LOCAL_HOST.into(),
        user_id: (i64::from_be_bytes(id) & i64::MAX).max(1),
    };
    let user = store
        .upsert_user(&identity, &login)
        .map_err(map_hub_error)?;
    Ok((store, user))
}

pub fn map_hub_error(error: HubError) -> Error {
    match error {
        // A local command's own input or configuration: the operator reads why.
        HubError::Invalid(message) => Error::Invalid(message),
        error => Error::Hub(Box::new(agentscm::hub::error_envelope::from_hub_error(
            &error,
        ))),
    }
}

pub fn invalid(message: &str) -> Error {
    Error::Invalid(message.to_owned())
}

/// One request to the hub; `body` is JSON.
pub async fn call(
    client: &reqwest::Client,
    method: Method,
    url: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> Result<(u16, Value)> {
    let mut request = client.request(method, url);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    let (status, body) = send(request, HUB_BODY_BYTES).await.map_err(|_| {
        Error::Hub(Box::new(
            agentscm::hub::error_envelope::ErrorEnvelope::local(
                agentscm::hub::error_envelope::ErrorCode::HubUnreachable,
            ),
        ))
    })?;
    if status >= 400 {
        let envelope = serde_json::to_value(agentscm::hub::error_envelope::decode(status, &body))?;
        // Keep every field the Hub sent (conflicts, remedies); add the envelope fields it lacks.
        let (Value::Object(mut kept), Value::Object(fields)) = (body, envelope.clone()) else {
            return Ok((status, envelope));
        };
        for (key, value) in fields {
            kept.entry(key).or_insert(value);
        }
        return Ok((status, Value::Object(kept)));
    }
    Ok((status, body))
}

/// The Hub for a command run without `--hub`.
pub(crate) fn default_hub() -> Result<String> {
    default_hub_or(None)
}

/// [`default_hub`] for a checkout: after `AGENTSCM_HUB`, the Hub it is already `bound` to.
pub(crate) fn default_hub_or(bound: Option<String>) -> Result<String> {
    let sessions = if session_files_present()? {
        load_sessions()?.sessions
    } else {
        Vec::new()
    };
    let saved: Vec<&str> = sessions.iter().map(|saved| saved.hub.as_str()).collect();
    pick_default_hub(env_hub().or(bound), &saved)
}

/// `AGENTSCM_HUB`, when set: the Hub for commands run without `--hub`.
pub fn env_hub() -> Option<String> {
    std::env::var("AGENTSCM_HUB")
        .ok()
        .map(|hub| hub.trim().to_owned())
        .filter(|hub| !hub.is_empty())
}

/// After `--hub`: `AGENTSCM_HUB`, then the one saved sign-in; with none or several, say how to choose.
fn pick_default_hub(env: Option<String>, saved: &[&str]) -> Result<String> {
    if let Some(hub) = env {
        return check_base_url(&hub).map_err(map_hub_error);
    }
    match saved {
        [only] => Ok((*only).to_owned()),
        [] => Err(invalid(
            "pass --hub with the Hub's URL, such as --hub https://hub.example.com, or set AGENTSCM_HUB",
        )),
        _ => Err(invalid(
            "several Hubs are saved; pass --hub or set AGENTSCM_HUB to choose one (see agentscm hub sessions list)",
        )),
    }
}

const ACCOUNT_LOGIN_PATH: &str = "/v1/hub/login/account";

#[derive(Clone, Debug, PartialEq, Eq)]
enum LoginEndpoint {
    Provider(String),
    Browser(String),
}

fn valid_login_path(path: &str) -> bool {
    path.starts_with("/v1/hub/login/")
        && !path.starts_with("//")
        && !path.contains(['?', '#', '\\'])
        && !path
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        && path.len() <= 200
}

fn login_providers(reply: &Value) -> Vec<String> {
    reply["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| matches!(*name, "github" | "gitlab"))
        .map(str::to_owned)
        .collect()
}

async fn external_browser_login_path(
    client: &reqwest::Client,
    hub: &str,
    login_reply: &Value,
) -> Option<String> {
    if let Some(path) = login_reply["browser_login_path"]
        .as_str()
        .filter(|path| valid_login_path(path))
    {
        return Some(path.to_owned());
    }
    let url = format!("{hub}{ACCOUNT_LOGIN_PATH}");
    match call(client, Method::GET, &url, None, None).await {
        Ok((status, _)) if status != 404 && status != 405 && status < 500 => {
            Some(ACCOUNT_LOGIN_PATH.to_owned())
        }
        _ => None,
    }
}

async fn resolve_login_endpoint(hub: &str, provider: Option<Provider>) -> Result<LoginEndpoint> {
    if let Some(provider) = provider {
        let name = provider
            .to_possible_value()
            .map(|v| v.get_name().to_owned())
            .unwrap_or_default();
        return Ok(LoginEndpoint::Provider(name));
    }
    let client = forge_http::client().map_err(map_hub_error)?;
    let (status, reply) = call(
        &client,
        Method::GET,
        &format!("{hub}/v1/hub/login"),
        None,
        None,
    )
    .await?;
    if status != 200 {
        return Err(invalid("pass --provider github or --provider gitlab"));
    }
    let names = login_providers(&reply);
    match names.as_slice() {
        [only] => Ok(LoginEndpoint::Provider(only.clone())),
        [] => match external_browser_login_path(&client, hub, &reply).await {
            Some(path) => Ok(LoginEndpoint::Browser(path)),
            None => Err(invalid("this Hub has no sign-in provider configured")),
        },
        _ => Err(invalid(&format!(
            "this Hub signs in with {}; pass --provider to choose one",
            names.join(" or ")
        ))),
    }
}

/// Signs in and saves the session; returns `provider:login`. With `open_host`, the browser
/// is pointed at the sign-in page where the platform allows it, but never at a forge page
/// on another host (the URL is printed either way).
pub(crate) async fn sign_in(hub: &str, provider: &str, open_host: Option<&str>) -> Result<String> {
    sign_in_with(hub, provider, open_host, SignIn::Auto).await
}

/// Quickstart's sign-in: with the Hub's sign-in endpoint unless a provider is given.
/// Says who signed in; returns `provider:login`.
pub(crate) async fn sign_in_for_setup(hub: &str, provider: Option<Provider>) -> Result<String> {
    let endpoint = resolve_login_endpoint(hub, provider).await?;
    let who = sign_in_endpoint(hub, endpoint, None, SignIn::Auto, false).await?;
    eprintln!("{}", signed_in_line(hub, &who));
    Ok(who)
}

/// How a sign-in reaches the forge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignIn {
    /// This computer's browser when it has one, else a code for another device.
    Auto,
    /// A code typed on another device.
    Device,
}

/// Whether a browser can open on this computer: not over SSH, and with a display on Linux.
/// `AGENTSCM_NO_BROWSER` set to anything says no.
pub(crate) fn browser_available() -> bool {
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    !set("AGENTSCM_NO_BROWSER")
        && !set("SSH_CONNECTION")
        && !set("SSH_TTY")
        && (cfg!(any(target_os = "macos", windows)) || set("DISPLAY") || set("WAYLAND_DISPLAY"))
}

/// Inspects `GET /v1/hub/login` once to see if `provider` is browser-only or if a Hub with
/// no configured forge providers serves an external browser sign-in path instead.
async fn classify_provider_login(
    client: &reqwest::Client,
    hub: &str,
    provider: &str,
) -> (bool, Option<String>) {
    let url = format!("{hub}/v1/hub/login");
    let Ok((200, reply)) = call(client, Method::GET, &url, None, None).await else {
        return (false, None);
    };
    let browser_only = reply["browser_only"]
        .as_array()
        .is_some_and(|names| names.iter().any(|name| name == provider));
    let external = if login_providers(&reply).is_empty() {
        external_browser_login_path(client, hub, &reply).await
    } else {
        None
    };
    (browser_only, external)
}

/// [`sign_in`] choosing the flow with `how`.
pub(crate) async fn sign_in_with(
    hub: &str,
    provider: &str,
    open_host: Option<&str>,
    how: SignIn,
) -> Result<String> {
    sign_in_endpoint(
        hub,
        LoginEndpoint::Provider(provider.to_owned()),
        open_host,
        how,
        false,
    )
    .await
}

async fn sign_in_endpoint(
    hub: &str,
    endpoint: LoginEndpoint,
    open_host: Option<&str>,
    how: SignIn,
    no_auto_connect: bool,
) -> Result<String> {
    let client = forge_http::client().map_err(map_hub_error)?;
    // Signing in again on this computer replaces its previous credential, and only that one.
    let previous = saved_sign_in(hub)?;
    let previous_device = previous.as_ref().and_then(|saved| saved.device.as_ref());
    let previous_owner =
        if let Some(owner) = previous.as_ref().and_then(|saved| saved.owner_id.clone()) {
            Some(owner)
        } else if let Some(device) = previous_device {
            // Older clients did not retain the owner. Verify it while the old credential works.
            let url = format!("{hub}/v1/hub/device");
            match call(&client, Method::GET, &url, Some(&device.secret), None).await {
                Ok((200, reply)) => sign_in_owner(&reply),
                _ => None,
            }
        } else {
            None
        };
    let mut device = json!({});
    if let Some(name) = computer_name() {
        device["name"] = json!(name);
    }
    if let Some(previous) = previous_device {
        device["replaces"] = json!(previous.secret);
    }
    let fallback_provider = match &endpoint {
        LoginEndpoint::Provider(name) => name.clone(),
        LoginEndpoint::Browser(_) => "?".to_owned(),
    };
    let signed = match (endpoint, how) {
        (LoginEndpoint::Browser(_), SignIn::Device) => {
            return Err(invalid(
                "this Hub signs in through a browser account page; run `agentscm hub login` without `--device`",
            ));
        }
        (LoginEndpoint::Browser(path), SignIn::Auto) => {
            loopback_login(&client, hub, &path, browser_available(), &device).await?
        }
        (LoginEndpoint::Provider(provider), how) => {
            let (is_browser_only, external_path) = match how {
                SignIn::Device => (false, None),
                SignIn::Auto => classify_provider_login(&client, hub, &provider).await,
            };
            if let Some(path) = external_path {
                loopback_login(&client, hub, &path, browser_available(), &device).await?
            } else if matches!(how, SignIn::Auto) && (browser_available() || is_browser_only) {
                loopback_login(
                    &client,
                    hub,
                    &format!("/v1/hub/login/{provider}"),
                    browser_available(),
                    &device,
                )
                .await?
            } else {
                let start = format!("{hub}/v1/hub/login/{provider}/device");
                let (status, started) = call(&client, Method::POST, &start, None, None).await?;
                match status {
                    200 => device_login(&client, hub, &started, open_host, &device).await?,
                    409 => {
                        eprintln!(
                            "{}",
                            refusal_message(&started)
                                .unwrap_or_else(|| "This Hub can't sign in with a code".into())
                        );
                        loopback_login(
                            &client,
                            hub,
                            &format!("/v1/hub/login/{provider}"),
                            open_host.is_some(),
                            &device,
                        )
                        .await?
                    }
                    404 => {
                        if classify_provider_login(&client, hub, &provider)
                            .await
                            .1
                            .is_some()
                        {
                            return Err(invalid(
                                "this Hub signs in through a browser account page; run `agentscm hub login` without `--device`",
                            ));
                        }
                        return Err(refusal_with_message(
                            status,
                            &started,
                            "this hub does not offer that provider",
                        ));
                    }
                    _ => {
                        return Err(refusal_error(status, &started));
                    }
                }
            }
        }
    };
    let secret = signed["session"]
        .as_str()
        .ok_or_else(|| invalid("hub returned no session"))?;
    let device = SavedDevice::from_reply(&signed["device"]);
    let owner = sign_in_owner(&signed);
    let (renew, fenced, switched, retired_device) = {
        let _lifecycle = crate::client_cli::lifecycle_lock()?;
        let current = saved_sign_in(hub)?;
        let prior_owner = current.as_ref().and_then(|current| {
            current.owner_id.as_ref().or_else(|| {
                previous
                    .as_ref()
                    .filter(|previous| previous.session == current.session)
                    .and(previous_owner.as_ref())
            })
        });
        let same_owner = owner
            .as_ref()
            .zip(prior_owner)
            .is_some_and(|(new, old)| new == old);
        let switched = owner
            .as_ref()
            .zip(prior_owner)
            .is_some_and(|(new, old)| new != old);
        let renew = device.is_some() && same_owner;
        let fenced = if same_owner {
            false
        } else {
            // A revoked or absent credential alone cannot establish account continuity.
            crate::client_cli::reconnect_after_account_change(
                hub,
                &crate::client_session::nonce()?,
            )?
        };
        let retired_device = current
            .and_then(|saved| saved.device)
            .filter(|prior| !same_owner && device.as_ref() != Some(prior));
        save_session(
            hub,
            secret,
            signed["expires_at"].as_i64(),
            device,
            owner,
            no_auto_connect,
        )?;
        (renew, fenced, switched, retired_device)
    };
    // An account switch does not revoke the former account's credential on the Hub.
    if let Some(device) = retired_device.as_ref() {
        sign_computer_out(&client, hub, device).await;
    }
    if renew {
        for failure in crate::client_cli::renew_after_sign_in(hub).await {
            eprintln!("{failure}");
        }
    } else if switched {
        eprintln!(
            "This computer was signed in to {hub} as someone else. Reconnect any checkouts from that sign-in with `agentscm client connect`."
        );
    } else if fenced {
        eprintln!(
            "Could not verify the account that connected existing checkouts to {hub}. Reconnect them with `agentscm client connect`."
        );
    }
    let user = &signed["user"];
    Ok(format!(
        "{}:{}",
        clean(user["provider"].as_str().unwrap_or(&fallback_provider)),
        clean(user["login"].as_str().unwrap_or("?"))
    ))
}

fn sign_in_owner(reply: &Value) -> Option<String> {
    reply["user"]["id"]
        .as_str()
        .filter(|id| valid_owner_id(id))
        .map(str::to_owned)
}

fn valid_owner_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

/// The name the person gave this computer (macOS Sharing settings), never the host name.
/// None lets the Hub name it after the person.
pub(crate) fn computer_name() -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let output = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let name: String = String::from_utf8(output.stdout)
        .ok()?
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    (!name.trim().is_empty()).then_some(name)
}

const AUTO_CONNECT_HELP: &str = "When an agent starts in a repository that isn't connected yet, AgentSCM sends the\nrepository's name (such as github.com/owner/name) to each Hub with auto-connect on,\nand connects it if that Hub has it and you have access. Nothing is written in the repository.";

/// The Hub as people say it: its host (and port), without the scheme.
fn hub_host(hub: &str) -> &str {
    hub.split_once("://")
        .map_or(hub, |(_, rest)| rest)
        .trim_end_matches('/')
}

/// `Signed in to hub.example.com as alice (GitHub).` from a Hub URL and a `provider:login`.
fn signed_in_line(hub: &str, who: &str) -> String {
    let host = hub_host(hub);
    match who.split_once(':') {
        Some(("github", login)) => format!("Signed in to {host} as {login} (GitHub)."),
        Some(("gitlab", login)) => format!("Signed in to {host} as {login} (GitLab)."),
        _ => format!("Signed in to {host} as {who}."),
    }
}

/// Kept for CLI callers; auto-connect defaults to on at sign-in without prompting.
pub fn ask_auto_connect_unasked() {}

/// Whether `page` is an https page on exactly `host`.
pub(crate) fn opens_page(page: &str, host: &str) -> bool {
    reqwest::Url::parse(page)
        .is_ok_and(|url| url.scheme() == "https" && url.host_str() == Some(host))
}

/// Best effort: ask the desktop to open `url`. The caller prints the URL as well.
pub(crate) fn open_url(url: &str) {
    // No shell on Windows: `cmd /C start` would parse `&`, `|`, `^` and `%` in the URL.
    let mut command = if cfg!(windows) {
        let mut command = std::process::Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        std::process::Command::new(if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        })
    };
    let _ = command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Forge-supplied text must not carry terminal escapes.
pub fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// A moment for people: local month, day and time plus how far away it is, such as
/// `Nov 25, 14:03 (in 30 days)`.
pub fn when(epoch: i64, now: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (month, day, hour, minute) = civil(epoch);
    let away = epoch.saturating_sub(now);
    // Nearest unit, so a 30-day token printed a moment after minting still says 30 days.
    let s = away.unsigned_abs();
    let (minutes, hours) = ((s + 30) / 60, (s + 1800) / 3600);
    let (count, unit) = if minutes < 60 {
        (minutes, "minute")
    } else if hours < 24 {
        (hours, "hour")
    } else {
        ((s + 43_200) / 86_400, "day")
    };
    let plural = if count == 1 { "" } else { "s" };
    let relative = if count == 0 {
        "now".to_owned()
    } else if away >= 0 {
        format!("in {count} {unit}{plural}")
    } else {
        format!("{count} {unit}{plural} ago")
    };
    format!(
        "{} {day}, {hour:02}:{minute:02} ({relative})",
        MONTHS[month as usize - 1]
    )
}

/// Local (month, day, hour, minute) on Unix; UTC elsewhere.
fn civil(epoch: i64) -> (i64, i64, i64, i64) {
    #[cfg(unix)]
    {
        // Inferred from localtime_r: naming `libc::time_t` is deprecated on musl, a deny-level warning.
        let time = epoch as _;
        // SAFETY: `tm` is plain integers plus a `tm_zone` pointer that localtime_r sets, so
        // all-zero is a valid value; localtime_r writes only that `tm` and returns null on failure.
        let local = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            (!libc::localtime_r(&time, &mut tm).is_null()).then_some(tm)
        };
        if let Some(tm) = local {
            return (
                i64::from(tm.tm_mon) + 1,
                i64::from(tm.tm_mday),
                i64::from(tm.tm_hour),
                i64::from(tm.tm_min),
            );
        }
    }
    let (_, month, day, hour, minute, _) = agentscm::civil::utc_civil(epoch);
    (month, day, hour, minute)
}

/// The Hub's safe sentence and recovery, with registry defaults for older Hubs.
pub(crate) fn refusal_message(reply: &Value) -> Option<String> {
    let code = reply["error"].as_str()?;
    let status =
        agentscm::hub::error_envelope::ErrorCode::parse(code).map_or(400, |code| code.status());
    Some(agentscm::hub::error_envelope::decode(status, reply).render())
}

pub fn refusal_error(status: u16, reply: &Value) -> Error {
    Error::Hub(Box::new(agentscm::hub::error_envelope::decode(
        status, reply,
    )))
}

pub fn refusal_with_message(status: u16, reply: &Value, message: &'static str) -> Error {
    let mut envelope = agentscm::hub::error_envelope::decode(status, reply);
    envelope.message = message.into();
    Error::Hub(Box::new(envelope))
}

/// True when `hub` answers `GET /v1/hub/login` with an empty provider list and no external
/// browser sign-in endpoint (a local-only Hub).
pub async fn hub_has_no_signin_provider(client: &reqwest::Client, hub: &str) -> bool {
    let Ok((200, reply)) = call(
        client,
        Method::GET,
        &format!("{hub}/v1/hub/login"),
        None,
        None,
    )
    .await
    else {
        return false;
    };
    if !reply["providers"].as_array().is_some_and(Vec::is_empty) {
        return false;
    }
    external_browser_login_path(client, hub, &reply)
        .await
        .is_none()
}

/// Replaces `default_msg` on 401 when the Hub has no sign-in provider.
pub async fn unauthorized_error(
    client: &reqwest::Client,
    hub: &str,
    reply: &Value,
    (default_msg, local_msg): (&'static str, &'static str),
) -> Error {
    use agentscm::hub::error_envelope::{Recovery, RecoveryAction, decode};
    let mut env = decode(401, reply);
    if hub_has_no_signin_provider(client, hub).await {
        env.message = local_msg.into();
        env.recovery = Recovery {
            action: RecoveryAction::None,
            command: None,
        };
    } else {
        env.message = default_msg.into();
    }
    Error::Hub(Box::new(env))
}

/// Loads the saved session, or explains why sign-in isn't possible on a Hub with no provider.
pub async fn load_session_or_local_hint(
    client: &reqwest::Client,
    hub: Option<&str>,
    local_message: &'static str,
) -> Result<(String, String)> {
    let error = match load_session(hub) {
        Ok(saved) => return Ok(saved),
        Err(error) => error,
    };
    let target = hub
        .map(str::to_owned)
        .or_else(env_hub)
        .or_else(|| load_sessions().ok().map(|s| s.default_hub))
        .or_else(|| {
            let cwd = std::env::current_dir().ok()?;
            crate::client_config::credentials_for_checkout(&cwd)
                .ok()
                .map(|c| c.0)
        });
    if let Some(url) = target.and_then(|t| check_base_url(&t).ok())
        && hub_has_no_signin_provider(client, &url).await
    {
        return Err(invalid(local_message));
    }
    Err(error)
}

/// Ends the saved session when it belongs to `hub`: the hub is told (best effort) and only
/// that exact local session is removed. A concurrently replaced session is preserved.
pub(crate) async fn end_session(hub: &str) -> Result<bool> {
    let Ok((saved, session)) = load_saved_session(Some(hub)) else {
        return Ok(false);
    };
    if let Ok(client) = forge_http::client() {
        let url = format!("{saved}/v1/hub/session");
        let _ = call(&client, Method::DELETE, &url, Some(&session), None).await;
        if let Some(device) = saved_device(&saved).ok().flatten() {
            sign_computer_out(&client, &saved, &device).await;
        }
    }
    remove_saved_session_if(&saved, Some(&session))
}

/// Signs this computer out of `hub`, saying so when the Hub could not be told: the
/// credential then stays live there until it is revoked or unused for 90 days.
async fn sign_computer_out(client: &reqwest::Client, hub: &str, device: &SavedDevice) {
    let url = format!("{hub}/v1/hub/device");
    if !matches!(
        call(client, Method::DELETE, &url, Some(&device.secret), None).await,
        Ok((204 | 401, _))
    ) {
        eprintln!(
            "warning: {hub} could not be told that {} signed out, so it can still mint agent tokens there; revoke {} with `agentscm hub devices revoke {}` from another computer, or ask a Hub admin",
            clean(&device.name),
            device.id,
            device.id
        );
    }
}

async fn logout(hub: Option<&str>) -> Result<()> {
    if hub.is_none() && !session_files_present()? {
        eprintln!("not signed in");
        return Ok(());
    }
    let selected = load_saved_session(hub)?;
    // The hub may be unreachable; the local entry goes either way.
    if let Ok(client) = forge_http::client() {
        let url = format!("{}/v1/hub/session", selected.0);
        let _ = call(&client, Method::DELETE, &url, Some(&selected.1), None).await;
        // Signing this computer out also stops the agent tokens it minted.
        if let Some(device) = saved_device(&selected.0).ok().flatten() {
            sign_computer_out(&client, &selected.0, &device).await;
        }
    }
    if remove_saved_session_if(&selected.0, Some(&selected.1))? {
        eprintln!("signed out of {}", selected.0);
    } else {
        eprintln!("a newer sign-in for {} was preserved", selected.0);
    }
    Ok(())
}

/// One saved Hub as `hub whoami` shows it, from local files only.
pub(crate) struct SignInSummary {
    pub(crate) hub: String,
    pub(crate) computer: Option<String>,
    /// None until asked.
    pub(crate) auto_connect: Option<bool>,
    pub(crate) session_live: bool,
}

impl SignInSummary {
    /// "this computer (name) is signed in; auto-connect on", or why it is not.
    pub(crate) fn state(&self) -> String {
        let auto = match self.auto_connect {
            Some(true) => "auto-connect on",
            Some(false) => "auto-connect off",
            None => "auto-connect not chosen yet",
        };
        match (&self.computer, self.session_live) {
            (Some(name), _) => format!("{} is signed in; {auto}", clean(name)),
            (None, true) => {
                "signed in until the session ends; the next connect signs this computer in".into()
            }
            (None, false) => "signed out; sign in again".into(),
        }
    }
}

/// Every saved Hub, the default first.
pub(crate) fn sign_in_summaries() -> Vec<SignInSummary> {
    let Ok(true) = session_files_present() else {
        return Vec::new();
    };
    let Ok(store) = load_sessions() else {
        return Vec::new();
    };
    let now = unix_now();
    let mut rows: Vec<_> = store
        .sessions
        .iter()
        .map(|saved| SignInSummary {
            hub: saved.hub.clone(),
            computer: saved.device.as_ref().map(|device| device.name.clone()),
            auto_connect: saved.auto_connect,
            session_live: saved.expires_at.is_none_or(|expires| expires > now),
        })
        .collect();
    rows.sort_by_key(|row| row.hub != store.default_hub);
    rows
}

async fn whoami(hub: Option<&str>) -> Result<()> {
    let selected = hub
        .map(|hub| check_base_url(hub).map_err(map_hub_error))
        .transpose()?;
    let rows: Vec<_> = sign_in_summaries()
        .into_iter()
        .filter(|row| selected.as_ref().is_none_or(|hub| *hub == row.hub))
        .collect();
    if rows.is_empty() {
        return Err(invalid(
            "This computer isn't signed in to that Hub; run agentscm hub login",
        ));
    }
    let connections = crate::client_config::load().unwrap_or_default();
    let client = forge_http::client().map_err(map_hub_error)?;
    for row in rows {
        // The Hub says who the credential belongs to; local files say the rest.
        let login = match load_auth(Some(&row.hub)) {
            Ok((hub, HubAuth::Device(secret))) => {
                match call(
                    &client,
                    Method::GET,
                    &format!("{hub}/v1/hub/device"),
                    Some(&secret),
                    None,
                )
                .await
                {
                    Ok((200, me)) => me["user"]["login"].as_str().map(clean),
                    Ok((401, _)) => {
                        let _ = forget_device_if(&hub, &secret);
                        None
                    }
                    _ => Some("(the Hub did not answer)".into()),
                }
            }
            Ok((hub, HubAuth::Session(session))) => {
                match call(
                    &client,
                    Method::GET,
                    &format!("{hub}/v1/hub/session"),
                    Some(&session),
                    None,
                )
                .await
                {
                    Ok((200, me)) => me["user"]["login"].as_str().map(clean),
                    _ => None,
                }
            }
            Err(_) => None,
        };
        println!("{}", row.hub);
        println!("  login: {}", login.as_deref().unwrap_or("not signed in"));
        println!("  computer: {}", row.state());
        if row.computer.is_some() && row.auto_connect.is_none() {
            for line in AUTO_CONNECT_HELP.lines() {
                println!("    {line}");
            }
            println!(
                "    Choose with `agentscm hub auto-connect on|off --hub {}`.",
                row.hub
            );
        }
        let health = match call(
            &client,
            Method::GET,
            &format!("{}/v1/hub/health", row.hub),
            None,
            None,
        )
        .await
        {
            Ok((200, health)) => health,
            _ => json!({}),
        };
        let hub_version = health["version"].as_str().map(clean);
        let mine = build_label(env!("CARGO_PKG_VERSION"), agentscm::BUILD_COMMIT);
        match &hub_version {
            Some(version) => println!(
                "  versions: Hub {}, this agentscm {mine}",
                build_label(version, &clean(health["commit"].as_str().unwrap_or("")))
            ),
            None => {
                println!("  versions: Hub unknown (it does not report one), this agentscm {mine}")
            }
        }
        if let Some(note) = hub_version.as_deref().and_then(version_note) {
            println!("  {note}");
        }
        let repos: Vec<_> = connections
            .iter()
            .filter(|connection| connection.hub == row.hub)
            .map(|connection| format!("{} ({})", connection.repo, connection.root.display()))
            .collect();
        if repos.is_empty() {
            println!("  connected checkouts: none");
        } else {
            println!("  connected checkouts:");
            for repo in repos {
                println!("    {repo}");
            }
        }
    }
    Ok(())
}

/// "0.1.0-alpha.7 (3f9c2a1b4d5e)", or the version alone when the commit is unknown.
fn build_label(version: &str, commit: &str) -> String {
    match commit.get(..12) {
        Some(short) => format!("{version} ({short})"),
        None => version.to_owned(),
    }
}

/// True when this binary's semver is strictly older than `hub`.
pub(crate) fn is_client_older(hub: &str) -> bool {
    let Ok(mine) = semver::Version::parse(env!("CARGO_PKG_VERSION")) else {
        return false;
    };
    let Ok(hub_ver) = semver::Version::parse(hub.trim()) else {
        return false;
    };
    hub_ver > mine
}

/// Advisory one-line warning when this client is older than the Hub.
pub(crate) fn outdated_client_warning(hub: &str) -> Option<String> {
    let hub = hub.trim();
    is_client_older(hub).then(|| {
        format!(
            "AgentSCM: client {} is older than Hub {hub}; run `agentscm update` to update.",
            env!("CARGO_PKG_VERSION")
        )
    })
}

/// What to do when this program's version differs from the Hub's; nothing for equal or
/// unparsable versions.
fn version_note(hub: &str) -> Option<&'static str> {
    if is_client_older(hub) {
        return Some(
            "This agentscm is older than the Hub, so commands its docs describe may be missing: run `agentscm update` (or `npx agentscm@latest`).",
        );
    }
    let mine = semver::Version::parse(env!("CARGO_PKG_VERSION")).ok()?;
    match semver::Version::parse(hub.trim()).ok()?.cmp(&mine) {
        std::cmp::Ordering::Greater => None,
        std::cmp::Ordering::Less => Some(
            "The Hub is older than this agentscm, so it may refuse newer requests until its operator updates it.",
        ),
        std::cmp::Ordering::Equal => None,
    }
}

/// A computer credential the Hub no longer accepts is forgotten, so this computer shows as
/// signed out instead of failing on every call.
async fn signed_out(client: &reqwest::Client, hub: &str, auth: &HubAuth, reply: &Value) -> Error {
    if let HubAuth::Device(secret) = auth {
        let _ = forget_device_if(hub, secret);
    }
    unauthorized_error(
        client,
        hub,
        reply,
        (
            "this computer is signed out of the Hub; run agentscm hub login",
            "this Hub has no sign-in provider configured; computer credentials require a Hub with forge sign-in",
        ),
    )
    .await
}

async fn devices(command: DeviceCommand) -> Result<()> {
    let client = forge_http::client().map_err(map_hub_error)?;
    match command {
        DeviceCommand::List { hub } => {
            let (hub, auth) = load_auth(hub.as_deref())?;
            let url = format!("{hub}/v1/hub/devices");
            match call(&client, Method::GET, &url, Some(auth.secret()), None).await? {
                (200, reply) => {
                    for device in reply["devices"].as_array().into_iter().flatten() {
                        let state = match device["revoked_at"].as_i64() {
                            Some(at) => format!("revoked={at}"),
                            None => format!(
                                "last_used={}",
                                device["last_used_at"].as_i64().unwrap_or(0)
                            ),
                        };
                        println!(
                            "{}  {}{}  {state}  {}",
                            clean(device["id"].as_str().unwrap_or("?")),
                            clean(device["name"].as_str().unwrap_or("?")),
                            if device["current"] == json!(true) {
                                " (this computer)"
                            } else {
                                ""
                            },
                            device["repositories"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str)
                                .map(clean)
                                .collect::<Vec<_>>()
                                .join(",")
                        );
                    }
                    Ok(())
                }
                (401, reply) => Err(signed_out(&client, &hub, &auth, &reply).await),
                (status, reply) => Err(refusal_error(status, &reply)),
            }
        }
        DeviceCommand::Rename { name, hub } => {
            let (hub, auth) = load_auth(hub.as_deref())?;
            let HubAuth::Device(secret) = &auth else {
                return Err(invalid(
                    "this computer has no Hub credential; run agentscm hub login",
                ));
            };
            let url = format!("{hub}/v1/hub/device/name");
            let body = json!({"name": name});
            match call(&client, Method::POST, &url, Some(secret), Some(body)).await? {
                (204, _) => {
                    eprintln!("renamed this computer on {hub}");
                    Ok(())
                }
                (401, reply) => Err(signed_out(&client, &hub, &auth, &reply).await),
                (400, reply) => Err(refusal_with_message(
                    400,
                    &reply,
                    "the name must be 1 to 64 printable characters",
                )),
                (status, reply) => Err(refusal_error(status, &reply)),
            }
        }
        DeviceCommand::Revoke { id, hub } => {
            if !id
                .strip_prefix("dev_")
                .is_some_and(|hex| lower_hex(hex, 32))
            {
                return Err(invalid(
                    "a computer id looks like dev_ followed by 32 hex digits; see agentscm hub devices list",
                ));
            }
            let (hub, auth) = load_auth(hub.as_deref())?;
            let this = saved_device(&hub)?.is_some_and(|device| device.id == id);
            let url = if this {
                format!("{hub}/v1/hub/device")
            } else {
                format!("{hub}/v1/hub/devices/{id}")
            };
            match call(&client, Method::DELETE, &url, Some(auth.secret()), None).await? {
                (204, _) => {
                    if this {
                        let _ = forget_device_if(&hub, auth.secret());
                    }
                    eprintln!("signed {id} out of {hub}");
                    Ok(())
                }
                (401, reply) => Err(signed_out(&client, &hub, &auth, &reply).await),
                (404, reply) => Err(refusal_with_message(
                    404,
                    &reply,
                    "no such computer of yours on this hub",
                )),
                (status, reply) => Err(refusal_error(status, &reply)),
            }
        }
    }
}

async fn cloud_token(command: CloudTokenCommand) -> Result<()> {
    let client = forge_http::client().map_err(map_hub_error)?;
    match command {
        CloudTokenCommand::Create {
            name,
            repos,
            all_repos,
            hub,
        } => {
            agentscm::hub::device::validate_device_name(&name).map_err(map_hub_error)?;
            if all_repos && !repos.is_empty() {
                return Err(invalid(
                    "pass either `--repo OWNER/NAME` or `--all-repos`, not both",
                ));
            }
            if !all_repos && repos.is_empty() {
                return Err(invalid(
                    "specify at least one `--repo OWNER/NAME`, or pass `--all-repos` to allow all accessible repositories",
                ));
            }
            let repositories = if all_repos {
                Value::Null
            } else {
                let validated = agentscm::hub::device::validate_allowed_repositories(&repos)
                    .map_err(map_hub_error)?;
                json!(validated)
            };
            let (hub, session) = load_session(hub.as_deref())?;
            let url = format!("{hub}/v1/hub/cloud-credentials");
            let body = json!({
                "name": name,
                "repositories": repositories,
            });
            match call(&client, Method::POST, &url, Some(&session), Some(body)).await? {
                (201, reply) => {
                    let secret = reply["credential"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| invalid("hub reply missing cloud credential secret"))?;
                    let id = clean(reply["id"].as_str().unwrap_or("?"));
                    println!("{secret}");
                    eprintln!(
                        "created cloud credential {id} on {hub} (90-day sliding idle expiry; set as AGENTSCM_CLOUD_TOKEN)"
                    );
                    Ok(())
                }
                (401, _) => Err(invalid(SESSION_EXPIRED)),
                (status, reply) => Err(refusal_error(status, &reply)),
            }
        }
        CloudTokenCommand::List { hub } => {
            let (hub, auth) = load_auth(hub.as_deref())?;
            let url = format!("{hub}/v1/hub/devices");
            match call(&client, Method::GET, &url, Some(auth.secret()), None).await? {
                (200, reply) => {
                    for device in reply["devices"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|d| d["kind"].as_str() == Some("cloud"))
                    {
                        let state = match device["revoked_at"].as_i64() {
                            Some(at) => format!("revoked={at}"),
                            None => format!(
                                "last_used={}",
                                device["last_used_at"].as_i64().unwrap_or(0)
                            ),
                        };
                        let scope = match device["allowed_repositories"].as_array() {
                            Some(list) => list
                                .iter()
                                .filter_map(Value::as_str)
                                .map(clean)
                                .collect::<Vec<_>>()
                                .join(","),
                            None => "all-repos".to_owned(),
                        };
                        println!(
                            "{}  {}  {state}  {scope}",
                            clean(device["id"].as_str().unwrap_or("?")),
                            clean(device["name"].as_str().unwrap_or("?")),
                        );
                    }
                    Ok(())
                }
                (401, reply) => Err(signed_out(&client, &hub, &auth, &reply).await),
                (status, reply) => Err(refusal_error(status, &reply)),
            }
        }
        CloudTokenCommand::Revoke { id, hub } => {
            if !id
                .strip_prefix("dev_")
                .is_some_and(|hex| lower_hex(hex, 32))
            {
                return Err(invalid(
                    "a cloud credential id looks like dev_ followed by 32 hex digits; see agentscm hub cloud-token list",
                ));
            }
            let (hub, auth) = load_auth(hub.as_deref())?;
            // Guard against accidentally revoking a computer or connected app via `cloud-token revoke`.
            let list_url = format!("{hub}/v1/hub/devices");
            match call(&client, Method::GET, &list_url, Some(auth.secret()), None).await? {
                (200, reply) => {
                    let is_cloud = reply["devices"].as_array().into_iter().flatten().any(|d| {
                        d["id"].as_str() == Some(id.as_str()) && d["kind"].as_str() == Some("cloud")
                    });
                    if !is_cloud {
                        return Err(invalid(
                            "no such cloud credential of yours on this hub; use `agentscm hub devices revoke` for computers",
                        ));
                    }
                }
                (401, reply) => return Err(signed_out(&client, &hub, &auth, &reply).await),
                (status, reply) => return Err(refusal_error(status, &reply)),
            }
            let url = format!("{hub}/v1/hub/devices/{id}");
            match call(&client, Method::DELETE, &url, Some(auth.secret()), None).await? {
                (204, _) => {
                    eprintln!("revoked cloud credential {id} on {hub}");
                    Ok(())
                }
                (401, reply) => Err(signed_out(&client, &hub, &auth, &reply).await),
                (404, reply) => Err(refusal_with_message(
                    404,
                    &reply,
                    "no such cloud credential of yours on this hub",
                )),
                (status, reply) => Err(refusal_error(status, &reply)),
            }
        }
    }
}

fn sessions(command: SessionCommand) -> Result<()> {
    match command {
        SessionCommand::List => {
            if !session_files_present()? {
                eprintln!("no saved Hub sessions");
                return Ok(());
            }
            let store = load_sessions()?;
            for line in session_lines(&store, unix_now()) {
                println!("{line}");
            }
            Ok(())
        }
        SessionCommand::Remove { hub } => {
            let normalized = check_base_url(&hub).map_err(map_hub_error)?;
            if !forget_session(&normalized)? {
                return Err(invalid("no saved session for this hub"));
            }
            eprintln!("removed local session for {normalized}");
            Ok(())
        }
    }
}

async fn device_login(
    client: &reqwest::Client,
    hub: &str,
    device: &Value,
    open_host: Option<&str>,
    computer: &Value,
) -> Result<Value> {
    let handle = device["handle"]
        .as_str()
        .ok_or_else(|| invalid("bad hub reply"))?;
    let page = clean(
        device["verification_uri"]
            .as_str()
            .unwrap_or("the forge's device page"),
    );
    let user_code = clean(device["user_code"].as_str().unwrap_or("?"));
    if device["hub_native"].as_bool() == Some(true) {
        eprintln!("Open this URL in any browser to sign in (verify code {user_code}):\n{page}");
    } else {
        eprintln!("open {page} and enter the code {user_code}");
    }
    if open_host.is_some_and(|host| opens_page(&page, host)) {
        open_url(&page);
    }
    let deadline =
        Instant::now() + Duration::from_secs(device["expires_in"].as_u64().unwrap_or(900));
    let mut interval = device["interval"].as_u64().unwrap_or(5).clamp(1, 60);
    let url = format!("{hub}/v1/hub/login/device/poll");
    let mut computer = Some(computer);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let mut body = json!({"handle": handle});
        if let Some(computer) = computer {
            body["device"] = computer.clone();
        }
        // A hub or forge outage mid-sign-in is retried until the code expires.
        let Ok((status, reply)) = call(client, Method::POST, &url, None, Some(body)).await else {
            continue;
        };
        if status >= 500 {
            continue;
        }
        // A Hub from before computer credentials refuses the field; sign in without it.
        if older_hub(status, &reply) && computer.take().is_some() {
            continue;
        }
        if status != 200 {
            return Err(sign_in_failed(&reply));
        }
        interval = reply["interval"]
            .as_u64()
            .map_or(interval, |s| s.clamp(1, 60));
        match reply["status"].as_str() {
            Some("signed_in") => return Ok(reply),
            Some("pending" | "slow_down") => {}
            Some("expired") => {
                return Err(invalid(
                    "The sign-in code expired before it was entered; run the sign-in again",
                ));
            }
            Some("denied") => {
                return Err(invalid(
                    "The sign-in was cancelled on the forge; run it again and choose Authorize",
                ));
            }
            _ => return Err(invalid("bad hub reply")),
        }
    }
    Err(invalid(
        "The sign-in code expired before it was entered; run the sign-in again",
    ))
}

/// A 400 that a Hub from before computer credentials gives a body naming `device`.
fn older_hub(status: u16, reply: &Value) -> bool {
    status == 400 && reply["error"] == "invalid_request"
}

/// The Hub's reason for a failed sign-in step, or a plain one from an older Hub.
fn sign_in_failed(reply: &Value) -> Error {
    refusal_error(400, reply)
}

async fn loopback_login(
    client: &reqwest::Client,
    hub: &str,
    login_path: &str,
    open: bool,
    computer: &Value,
) -> Result<Value> {
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random).map_err(|_| invalid("random source"))?;
    let verifier: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let url = format!("{hub}{login_path}?cli_port={port}&cli_challenge={challenge}");
    if open {
        eprintln!(
            "Signing in to {hub} in your browser. If it did not open, open this URL:\n{url}\nWaiting for the browser (up to {} minutes)…",
            LOOPBACK_WAIT.as_secs() / 60
        );
        open_url(&url);
    } else {
        eprintln!(
            "Open this URL in a browser on this computer to sign in to {hub}:\n{url}\nWaiting for the browser (up to {} minutes)…",
            LOOPBACK_WAIT.as_secs() / 60
        );
    }
    let (returned, browser) = tokio::task::spawn_blocking(move || wait_for_code(&listener))
        .await
        .map_err(|_| invalid("sign-in wait failed"))??;
    let code = match returned {
        Returned::Code(code) => code,
        Returned::Refused(kind, message) => {
            let location = result_page(client, hub, None, &kind).await;
            let _ = tokio::task::spawn_blocking(move || redirect_browser(browser, &location)).await;
            return Err(invalid(if message.is_empty() {
                "The Hub refused the sign-in; run it again"
            } else {
                &message
            }));
        }
    };
    let url = format!("{hub}/v1/hub/login/exchange");
    let body = json!({"code": code, "verifier": verifier, "device": computer});
    let mut reply = call(client, Method::POST, &url, None, Some(body)).await;
    // A Hub from before computer credentials refuses the field before using the code.
    if let Ok((status, refused)) = &reply
        && older_hub(*status, refused)
    {
        let body = json!({"code": code, "verifier": verifier});
        reply = call(client, Method::POST, &url, None, Some(body)).await;
    }
    let (signed, reason) = match &reply {
        Ok((200, signed)) => (Some(signed), ""),
        Ok((_, refused)) => (None, refused["error"].as_str().unwrap_or("")),
        Err(_) => (None, ""),
    };
    let location = result_page(client, hub, signed, reason).await;
    let _ = tokio::task::spawn_blocking(move || redirect_browser(browser, &location)).await;
    match reply? {
        (200, signed) => Ok(signed),
        (_, refused) => Err(sign_in_failed(&refused)),
    }
}

/// Use the sign-in landing page unless a 404 indicates an older Hub with a dashboard.
async fn result_page(
    client: &reqwest::Client,
    hub: &str,
    signed: Option<&Value>,
    reason: &str,
) -> String {
    let landing = format!("{hub}{}", agentscm::hub::landing::landing());
    let dashboard = client
        .head(&landing)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .is_ok_and(|reply| reply.status() == reqwest::StatusCode::NOT_FOUND);
    if !dashboard && signed.is_some() {
        return landing;
    }

    let mut page = reqwest::Url::parse("http://page.invalid/").expect("static URL");
    {
        let mut pairs = page.query_pairs_mut();
        match signed {
            Some(signed) => {
                pairs.append_pair("status", "signed_in");
                for (key, value) in [
                    ("login", &signed["user"]["login"]),
                    ("provider", &signed["user"]["provider"]),
                    ("computer", &signed["device"]["name"]),
                ] {
                    if let Some(value) = value.as_str() {
                        pairs.append_pair(key, value);
                    }
                }
            }
            None => {
                let known = !reason.is_empty()
                    && reason.len() <= 40
                    && reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
                pairs
                    .append_pair("status", "refused")
                    .append_pair("reason", if known { reason } else { "login_failed" });
            }
        }
        if dashboard {
            pairs.append_pair("from", "cli");
        }
    }
    let query = page.query().unwrap_or_default();
    if dashboard {
        format!("{hub}/#/signed-in?{query}")
    } else {
        format!("{landing}?{query}")
    }
}

fn redirect_browser(mut stream: std::net::TcpStream, location: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 303 See Other\r\nLocation: {location}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
}

/// What the Hub sent the browser back to the CLI with.
enum Returned {
    Code(String),
    /// The Hub refused: its kind and its message.
    Refused(String, String),
}

/// Serve loopback connections until one is `GET /callback?code=<hex>` or the Hub's refusal
/// (`?error=<kind>&message=...`); that connection is returned unanswered, so the browser can be
/// sent to the result.
fn wait_for_code(listener: &TcpListener) -> Result<(Returned, std::net::TcpStream)> {
    let deadline = Instant::now() + LOOPBACK_WAIT;
    let mut next_note = Instant::now() + LOOPBACK_PROGRESS;
    while Instant::now() < deadline {
        let Ok((mut stream, _)) = listener.accept() else {
            if Instant::now() >= next_note {
                next_note += LOOPBACK_PROGRESS;
                eprintln!(
                    "Still waiting for the browser sign-in ({}s left)…",
                    deadline.saturating_duration_since(Instant::now()).as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        // An accepted socket can inherit the listener's non-blocking mode.
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut head = [0_u8; 4096];
        let read = stream.read(&mut head).unwrap_or(0);
        let target = std::str::from_utf8(&head[..read])
            .ok()
            .and_then(|text| text.lines().next())
            .and_then(|line| line.strip_prefix("GET /callback?"))
            .and_then(|rest| rest.split(' ').next())
            .and_then(|query| {
                reqwest::Url::parse(&format!("http://loopback.invalid/?{query}")).ok()
            });
        let pairs: std::collections::HashMap<String, String> = target
            .map(|url| url.query_pairs().into_owned().collect())
            .unwrap_or_default();
        if let Some(code) = pairs
            .get("code")
            .filter(|code| code.len() == 64 && code.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Ok((Returned::Code(code.clone()), stream));
        }
        // Any page can send a browser here, so this only ends the wait with what it says.
        if let Some(kind) = pairs.get("error") {
            let message = pairs
                .get("message")
                .map_or_else(String::new, |message| clean(message));
            let kind = clean(kind).chars().take(64).collect();
            return Ok((
                Returned::Refused(kind, message.chars().take(300).collect()),
                stream,
            ));
        }
        let text = "not found";
        let _ = write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
    }
    Err(invalid(&format!(
        "The browser sign-in didn't finish within {} minutes; run it again, or pass --device to sign in with a code on another device",
        LOOPBACK_WAIT.as_secs() / 60
    )))
}

/// `$XDG_CONFIG_HOME`, else `$HOME/.config`.
pub(crate) fn config_dir() -> Result<PathBuf> {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(PathBuf::from(
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE")) // Windows has no HOME
                .ok_or_else(|| invalid("HOME is not set"))?,
        )
        .join(".config")),
    }
}

/// The legacy singleton imported into [`sessions_path`] on the next session write.
pub(crate) fn session_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("agentscm").join("hub-session.json"))
}

/// The bounded multi-Hub human-session store. Agent tokens live elsewhere.
pub(crate) fn sessions_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("agentscm").join("hub-sessions.json"))
}

fn session_lock_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("agentscm").join("hub-sessions.lock"))
}

#[derive(Clone)]
struct SessionFiles {
    current: PathBuf,
    legacy: PathBuf,
    lock: PathBuf,
}

fn session_files() -> Result<SessionFiles> {
    Ok(SessionFiles {
        current: sessions_path()?,
        legacy: session_path()?,
        lock: session_lock_path()?,
    })
}

struct SessionLock(std::fs::File);

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_session_lock(path: &std::path::Path) -> Result<SessionLock> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid("bad session lock path"))?;
    std::fs::create_dir_all(dir)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(invalid("session lock must be a regular file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(invalid("session lock must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let deadline = Instant::now() + SESSION_LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(SessionLock(file)),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(SESSION_LOCK_RETRY);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(invalid("saved Hub sessions are busy; try again"));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SavedSession {
    hub: String,
    session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
    /// This computer's credential for the Hub; it outlives the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<SavedDevice>,
    /// Opaque Hub account ID, retained even if the computer credential is revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_id: Option<String>,
    /// Whether agents connect themselves in repositories on this Hub; defaults to on at sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_connect: Option<bool>,
}

/// A computer credential as the Hub returned it at sign-in.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SavedDevice {
    pub(crate) id: String,
    pub(crate) secret: String,
    pub(crate) name: String,
}

fn lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

impl SavedDevice {
    /// The `device` object of a sign-in or enrollment reply.
    pub(crate) fn from_reply(device: &Value) -> Option<Self> {
        let device = Self {
            id: device["id"].as_str()?.to_owned(),
            secret: device["secret"].as_str()?.to_owned(),
            name: device["name"].as_str()?.to_owned(),
        };
        device.valid().then_some(device)
    }

    fn valid(&self) -> bool {
        self.id
            .strip_prefix("dev_")
            .is_some_and(|hex| lower_hex(hex, 32))
            && lower_hex(&self.secret, 64)
            && !self.name.trim().is_empty()
            && self.name.chars().count() <= 64
            && !self.name.chars().any(char::is_control)
    }
}

/// How this computer authenticates to a Hub: its computer credential, else a live session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HubAuth {
    Device(String),
    Session(String),
}

impl HubAuth {
    pub(crate) fn secret(&self) -> &str {
        match self {
            Self::Device(secret) | Self::Session(secret) => secret,
        }
    }

    /// Where the owner revokes one of their tokens by id.
    pub(crate) fn revoke_url(&self, hub: &str, id: &str) -> String {
        match self {
            Self::Device(_) => format!("{hub}/v1/hub/device/tokens/{id}"),
            Self::Session(_) => format!("{hub}/v1/hub/tokens/{id}"),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct SavedSessions {
    version: u8,
    default_hub: String,
    sessions: Vec<SavedSession>,
}

#[derive(Deserialize)]
struct LegacySession {
    hub: String,
    session: String,
    #[serde(default)]
    expires_at: Option<i64>,
}

fn checked_session(hub: &str, session: &str, expires_at: Option<i64>) -> Result<SavedSession> {
    let hub = check_base_url(hub).map_err(map_hub_error)?;
    if session.is_empty()
        || session.len() > MAX_SESSION_BYTES
        || session.chars().any(char::is_control)
    {
        return Err(invalid("bad session file"));
    }
    Ok(SavedSession {
        hub,
        session: session.to_owned(),
        expires_at,
        device: None,
        owner_id: None,
        auto_connect: None,
    })
}

fn parse_sessions(text: &str, legacy: bool) -> Result<SavedSessions> {
    if legacy {
        let saved: LegacySession =
            serde_json::from_str(text).map_err(|_| invalid("bad session file"))?;
        let saved = checked_session(&saved.hub, &saved.session, saved.expires_at)?;
        return Ok(SavedSessions {
            version: 2,
            default_hub: saved.hub.clone(),
            sessions: vec![saved],
        });
    }
    let parsed: SavedSessions =
        serde_json::from_str(text).map_err(|_| invalid("bad session file"))?;
    if parsed.version != 2
        || parsed.sessions.is_empty()
        || parsed.sessions.len() > MAX_SAVED_SESSIONS
    {
        return Err(invalid("bad session file"));
    }
    let default_hub = check_base_url(&parsed.default_hub).map_err(map_hub_error)?;
    let mut sessions = Vec::with_capacity(parsed.sessions.len());
    for saved in parsed.sessions {
        if saved.device.as_ref().is_some_and(|device| !device.valid())
            || saved
                .owner_id
                .as_deref()
                .is_some_and(|id| !valid_owner_id(id))
        {
            return Err(invalid("bad session file"));
        }
        let saved = SavedSession {
            device: saved.device,
            auto_connect: saved.auto_connect,
            owner_id: saved.owner_id,
            ..checked_session(&saved.hub, &saved.session, saved.expires_at)?
        };
        if sessions
            .iter()
            .any(|existing: &SavedSession| existing.hub == saved.hub)
        {
            return Err(invalid("bad session file"));
        }
        sessions.push(saved);
    }
    sessions.sort_by(|left, right| left.hub.cmp(&right.hub));
    if !sessions.iter().any(|saved| saved.hub == default_hub) {
        return Err(invalid("bad session file"));
    }
    Ok(SavedSessions {
        version: 2,
        default_hub,
        sessions,
    })
}

fn read_session_file(path: &std::path::Path) -> Result<Option<String>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(SESSION_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > SESSION_FILE_BYTES {
        return Err(invalid("bad session file"));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| invalid("bad session file"))
}

fn load_sessions_from(files: &SessionFiles) -> Result<Option<SavedSessions>> {
    if let Some(text) = read_session_file(&files.current)? {
        parse_sessions(&text, false).map(Some)
    } else if let Some(text) = read_session_file(&files.legacy)? {
        parse_sessions(&text, true).map(Some)
    } else {
        Ok(None)
    }
}

fn load_sessions() -> Result<SavedSessions> {
    load_sessions_from(&session_files()?)?
        .ok_or_else(|| invalid("not signed in; run agentscm hub login"))
}

fn session_files_present() -> Result<bool> {
    let files = session_files()?;
    Ok(files.current.try_exists()? || files.legacy.try_exists()?)
}

/// Private temp file renamed into place, so the contents are never readable by others.
pub fn write_private(path: &std::path::Path, contents: &str) -> Result<()> {
    let dir = path.parent().ok_or_else(|| invalid("bad file path"))?;
    std::fs::create_dir_all(dir)?;
    let mut name = path.file_name().unwrap_or_default().to_owned();
    let mut random = [0_u8; 12];
    getrandom::fill(&mut random).map_err(|_| invalid("random source unavailable"))?;
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    name.push(format!(".tmp-{suffix}"));
    let temp = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    let result = (|| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, path)?;
        // Ordinary directory handles support syncing on Unix, but not on Windows.
        // The file contents are synced before publication on every platform.
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&temp);
    result
}

fn write_sessions_to(files: &SessionFiles, store: &SavedSessions) -> Result<()> {
    let contents = serde_json::to_string(store).map_err(|_| invalid("bad session file"))?;
    if contents.len() as u64 > SESSION_FILE_BYTES {
        return Err(invalid("too many saved Hub sessions"));
    }
    write_private(&files.current, &contents)?;
    remove_file_if_present(&files.legacy)
}

fn mutate_sessions<T>(
    files: &SessionFiles,
    change: impl FnOnce(&mut Option<SavedSessions>) -> Result<T>,
) -> Result<T> {
    let _lock = acquire_session_lock(&files.lock)?;
    let mut store = load_sessions_from(files)?;
    let result = change(&mut store)?;
    match &store {
        Some(store) => write_sessions_to(files, store)?,
        None => {
            remove_file_if_present(&files.current)?;
            remove_file_if_present(&files.legacy)?;
        }
    }
    Ok(result)
}

fn save_session(
    hub: &str,
    secret: &str,
    expires_at: Option<i64>,
    device: Option<SavedDevice>,
    owner_id: Option<String>,
    no_auto_connect: bool,
) -> Result<()> {
    let mut new = checked_session(hub, secret, expires_at)?;
    new.device = device;
    new.owner_id = owner_id;
    new.auto_connect = Some(!no_auto_connect);
    save_session_preserving_opt_out(&session_files()?, new, no_auto_connect)
}

fn save_session_preserving_opt_out(
    files: &SessionFiles,
    mut new: SavedSession,
    no_auto_connect: bool,
) -> Result<()> {
    mutate_sessions(files, move |store| {
        if !no_auto_connect
            && let Some(prior) = store
                .as_ref()
                .and_then(|saved| saved.sessions.iter().find(|entry| entry.hub == new.hub))
                .and_then(|entry| entry.auto_connect)
        {
            new.auto_connect = Some(prior);
        }
        *store = Some(upsert_saved_session(store.take(), new)?);
        Ok(())
    })
}

#[cfg(test)]
fn save_session_to(files: &SessionFiles, new: SavedSession) -> Result<()> {
    mutate_sessions(files, move |store| {
        *store = Some(upsert_saved_session(store.take(), new)?);
        Ok(())
    })
}

fn upsert_saved_session(store: Option<SavedSessions>, new: SavedSession) -> Result<SavedSessions> {
    let default_hub = new.hub.clone();
    let mut store = store.unwrap_or(SavedSessions {
        version: 2,
        default_hub: String::new(),
        sessions: Vec::new(),
    });
    if let Some(saved) = store.sessions.iter_mut().find(|saved| saved.hub == new.hub) {
        // A new sign-in keeps the answer about auto-connect and, unless it brought a new one,
        // the computer credential.
        let old_device = saved
            .device
            .take()
            .filter(|_| saved.owner_id == new.owner_id);
        *saved = SavedSession {
            device: new.device.or(old_device),
            auto_connect: new.auto_connect.or(saved.auto_connect),
            ..new
        };
    } else {
        if store.sessions.len() == MAX_SAVED_SESSIONS {
            return Err(invalid("too many saved Hub sessions; remove one first"));
        }
        store.sessions.push(new);
    }
    store.default_hub = default_hub;
    store
        .sessions
        .sort_by(|left, right| left.hub.cmp(&right.hub));
    Ok(store)
}

pub const SESSION_EXPIRED: &str = "hub session expired; run agentscm hub login";

/// The saved session for `hub` (or the default Hub), refusing one past its recorded expiry.
pub fn load_session(hub: Option<&str>) -> Result<(String, String)> {
    let store = load_sessions()?;
    let saved = selected_session(&store, hub, unix_now())?;
    Ok((saved.hub.clone(), saved.session.clone()))
}

/// Whether a saved, unexpired session exists for `hub` (or the default Hub).
pub(crate) fn has_session(hub: Option<&str>) -> Result<bool> {
    if !session_files_present()? {
        return Ok(false);
    }
    let store = load_sessions()?;
    if let Some(hub) = hub {
        check_base_url(hub).map_err(map_hub_error)?;
    }
    Ok(selected_session(&store, hub, unix_now()).is_ok())
}

fn selected_session<'a>(
    store: &'a SavedSessions,
    hub: Option<&str>,
    now: i64,
) -> Result<&'a SavedSession> {
    let saved = saved_session(store, hub)?;
    if saved.expires_at.is_some_and(|expires| expires <= now) {
        return Err(invalid(SESSION_EXPIRED));
    }
    Ok(saved)
}

/// The saved entry whether or not it has expired; only sign-out uses it, to clear stale entries.
fn saved_session<'a>(store: &'a SavedSessions, hub: Option<&str>) -> Result<&'a SavedSession> {
    let selected = match hub.map(str::to_owned).or_else(env_hub) {
        Some(hub) => check_base_url(&hub).map_err(map_hub_error)?,
        None => store.default_hub.clone(),
    };
    store
        .sessions
        .iter()
        .find(|saved| saved.hub == selected)
        .ok_or_else(|| invalid("no saved session for this hub; run agentscm hub login"))
}

fn load_saved_session(hub: Option<&str>) -> Result<(String, String)> {
    let store = load_sessions()?;
    let saved = saved_session(&store, hub)?;
    Ok((saved.hub.clone(), saved.session.clone()))
}

/// This computer's credential for `hub` (or the default Hub), else its live session.
pub(crate) fn load_auth(hub: Option<&str>) -> Result<(String, HubAuth)> {
    let store = load_sessions()?;
    let saved = saved_session(&store, hub)?;
    if let Some(device) = &saved.device {
        return Ok((saved.hub.clone(), HubAuth::Device(device.secret.clone())));
    }
    let saved = selected_session(&store, hub, unix_now())?;
    Ok((saved.hub.clone(), HubAuth::Session(saved.session.clone())))
}

/// Whether this computer is signed in to `hub` (or the default Hub): a computer credential,
/// or a session that has not expired.
pub(crate) fn is_signed_in(hub: Option<&str>) -> Result<bool> {
    if !session_files_present()? {
        return Ok(false);
    }
    if let Some(hub) = hub {
        check_base_url(hub).map_err(map_hub_error)?;
    }
    Ok(load_auth(hub).is_ok())
}

/// The computer credential saved for exactly `hub`, if any.
pub(crate) fn saved_device(hub: &str) -> Result<Option<SavedDevice>> {
    Ok(saved_sign_in(hub)?.and_then(|saved| saved.device))
}

fn saved_sign_in(hub: &str) -> Result<Option<SavedSession>> {
    if !session_files_present()? {
        return Ok(None);
    }
    let store = load_sessions()?;
    Ok(saved_session(&store, Some(hub)).ok().cloned())
}

/// At most this many Hubs are asked about one checkout, the default Hub first.
pub(crate) const MAX_AUTO_CONNECT_HUBS: usize = 4;

/// The Hubs whose agents connect themselves (with a computer credential), default first.
pub(crate) fn auto_connect_hubs() -> Result<Vec<String>> {
    if !session_files_present()? {
        return Ok(Vec::new());
    }
    let store = load_sessions()?;
    let mut hubs: Vec<_> = store
        .sessions
        .iter()
        .filter(|saved| saved.auto_connect == Some(true) && saved.device.is_some())
        .map(|saved| saved.hub.clone())
        .collect();
    hubs.sort_by_key(|hub| *hub != store.default_hub);
    hubs.truncate(MAX_AUTO_CONNECT_HUBS);
    Ok(hubs)
}

/// Whether a computer credential is saved, independently of automatic repository disclosure.
pub(crate) fn has_computer_sign_in() -> Result<bool> {
    if !session_files_present()? {
        return Ok(false);
    }
    Ok(load_sessions()?
        .sessions
        .iter()
        .any(|saved| saved.device.is_some()))
}

/// Records the answer about auto-connect for `hub` (or the default Hub); returns the Hub.
pub(crate) fn set_auto_connect(hub: Option<&str>, on: bool) -> Result<String> {
    mutate_sessions(&session_files()?, |store| {
        let store = store
            .as_mut()
            .ok_or_else(|| invalid("not signed in; run agentscm hub login"))?;
        let selected = saved_session(store, hub)?.hub.clone();
        let saved = store
            .sessions
            .iter_mut()
            .find(|saved| saved.hub == selected)
            .ok_or_else(|| invalid("no saved session for this hub; run agentscm hub login"))?;
        saved.auto_connect = Some(on);
        Ok(selected)
    })
}

/// Saves a credential enrolled with a live session, unless the entry changed meanwhile.
pub(crate) fn save_device(hub: &str, session: &str, device: SavedDevice) -> Result<bool> {
    mutate_sessions(&session_files()?, |store| {
        let saved = store
            .as_mut()
            .and_then(|store| store.sessions.iter_mut().find(|saved| saved.hub == hub))
            .filter(|saved| saved.session == session && saved.device.is_none());
        Ok(saved.map(|saved| saved.device = Some(device)).is_some())
    })
}

/// Forgets `hub`'s computer credential when it is still `secret`: the Hub said this computer
/// is signed out (revoked, or unused for 90 days). The session saved with it ends too, so a
/// revoked computer is not quietly enrolled again from it.
pub(crate) fn forget_device_if(hub: &str, secret: &str) -> Result<bool> {
    mutate_sessions(&session_files()?, |store| {
        let saved = store
            .as_mut()
            .and_then(|store| store.sessions.iter_mut().find(|saved| saved.hub == hub))
            .filter(|saved| saved.device.as_ref().is_some_and(|d| d.secret == secret));
        Ok(saved
            .map(|saved| {
                saved.device = None;
                saved.expires_at = Some(0);
            })
            .is_some())
    })
}

fn remove_file_if_present(path: &std::path::Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn remove_saved_session_if(hub: &str, expected_secret: Option<&str>) -> Result<bool> {
    remove_saved_session_from(&session_files()?, hub, expected_secret)
}

fn remove_saved_session_from(
    files: &SessionFiles,
    hub: &str,
    expected_secret: Option<&str>,
) -> Result<bool> {
    mutate_sessions(files, |store| {
        let Some(current) = store.as_mut() else {
            return Ok(false);
        };
        if expected_secret.is_some_and(|secret| {
            !current
                .sessions
                .iter()
                .any(|saved| saved.hub == hub && saved.session == secret)
        }) {
            return Ok(false);
        }
        if !remove_from_store(current, hub) {
            return Ok(false);
        }
        if current.sessions.is_empty() {
            *store = None;
        }
        Ok(true)
    })
}

/// Remove one Hub's local human sign-in without contacting the Hub.
pub(crate) fn forget_session(hub: &str) -> Result<bool> {
    let hub = check_base_url(hub).map_err(map_hub_error)?;
    remove_saved_session_if(&hub, None)
}

fn remove_from_store(store: &mut SavedSessions, hub: &str) -> bool {
    let before = store.sessions.len();
    store.sessions.retain(|saved| saved.hub != hub);
    if store.sessions.len() == before {
        return false;
    }
    if !store.sessions.is_empty() && store.default_hub == hub {
        // Entries are stored in lexical Hub order, giving logout without `--hub` a stable next
        // default after the current one is removed.
        store.default_hub = store.sessions[0].hub.clone();
    }
    true
}

fn session_lines(store: &SavedSessions, now: i64) -> Vec<String> {
    store
        .sessions
        .iter()
        .map(|saved| {
            let default = if saved.hub == store.default_hub {
                " default"
            } else {
                ""
            };
            let expiry = match saved.expires_at {
                Some(expires) if expires <= now => format!("expired={expires}"),
                Some(expires) => format!("expires={expires}"),
                None => "expires=unknown".to_owned(),
            };
            format!("{}{} {expiry}", saved.hub, default)
        })
        .collect()
}

pub(crate) fn parse_ttl(ttl: &str) -> Result<i64> {
    let bad = || invalid("ttl must be <n>s, <n>m, <n>h or <n>d");
    let (digits, unit) = [("s", 1), ("m", 60), ("h", 3600), ("d", 86400)]
        .into_iter()
        .find_map(|(suffix, seconds)| Some((ttl.strip_suffix(suffix)?, seconds)))
        .ok_or_else(bad)?;
    digits
        .parse::<i64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(bad)
}

async fn token(command: TokenCommand) -> Result<()> {
    let client = forge_http::client().map_err(map_hub_error)?;
    let (hub_arg, method, path, body) = match &command {
        TokenCommand::Create {
            name,
            repo,
            ttl,
            read_only,
            hub,
        } => {
            let mut body =
                json!({"name": name, "repository": repo, "ttl_seconds": parse_ttl(ttl)?});
            // Sent only when asked, so a hub that predates read-only tokens still accepts the rest.
            if *read_only {
                body["read_only"] = json!(true);
            }
            (hub, Method::POST, "/v1/hub/tokens".to_owned(), Some(body))
        }
        TokenCommand::List { hub } => (hub, Method::GET, "/v1/hub/tokens".to_owned(), None),
        TokenCommand::Revoke { id, hub } => {
            if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(invalid("token id must look like tok_..."));
            }
            (hub, Method::DELETE, format!("/v1/hub/tokens/{id}"), None)
        }
    };
    const LOCAL_TOKEN_HINT: &str = "this Hub has no sign-in provider configured; use `agentscm hub local-token` to mint an agent token";
    let (hub, session) =
        load_session_or_local_hint(&client, hub_arg.as_deref(), LOCAL_TOKEN_HINT).await?;
    let (status, reply) = call(
        &client,
        method,
        &format!("{hub}{path}"),
        Some(&session),
        body,
    )
    .await?;
    match (status, &command) {
        (401, _) => {
            Err(
                unauthorized_error(&client, &hub, &reply, (SESSION_EXPIRED, LOCAL_TOKEN_HINT))
                    .await,
            )
        }
        (403, _) if reply["error"] == "not_connected" => Err(refusal_with_message(
            status,
            &reply,
            "connect the repository first: install the GitHub App on it, then run \
             `agentscm hub connections refresh <id>` (for a PAT or GitLab token connection: \
             `agentscm hub connections add-repo <id> <owner/name>`)",
        )),
        // A bare `forbidden` has no reason of its own; every other refusal speaks for itself.
        (403, _) if reply["error"] == "forbidden" => Err(refusal_with_message(
            status,
            &reply,
            "your forge account can't see that repository, or it was renamed or moved; check the name and your access",
        )),
        (403, _) => Err(refusal_error(status, &reply)),
        (404, TokenCommand::Revoke { .. }) => Err(refusal_with_message(
            status,
            &reply,
            "no such token of yours",
        )),
        (201, TokenCommand::Create { .. }) => {
            eprintln!(
                "created {} for {} (expires {})",
                clean(reply["id"].as_str().unwrap_or("?")),
                clean(reply["repository"].as_str().unwrap_or("?")),
                reply["expires_at"].as_i64().map_or_else(
                    || "at an unknown time".to_owned(),
                    |at| when(at, unix_now())
                )
            );
            println!("{}", reply["token"].as_str().unwrap_or_default());
            Ok(())
        }
        (200, TokenCommand::List { .. }) => {
            for t in reply["tokens"].as_array().into_iter().flatten() {
                println!(
                    "{} {} {} expires={}{}{}",
                    t["id"].as_str().unwrap_or("?"),
                    t["name"].as_str().unwrap_or("?"),
                    t["repository"].as_str().unwrap_or("?"),
                    t["expires_at"],
                    if t["read_only"] == true {
                        " read-only"
                    } else {
                        ""
                    },
                    if t["revoked"] == true { " revoked" } else { "" }
                );
            }
            Ok(())
        }
        (204, TokenCommand::Revoke { id, .. }) => {
            eprintln!("revoked {id}");
            Ok(())
        }
        _ => Err(refusal_error(status, &reply)),
    }
}

/// One request with the saved session; the reply is checked for the common failures.
async fn admin_call(
    hub: &Option<String>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<(u16, Value)> {
    match admin_request(hub, method, path, body).await? {
        (404, reply) => Err(refusal_with_message(
            404,
            &reply,
            "no such connection (or GitHub is not configured on this hub)",
        )),
        reply => Ok(reply),
    }
}

/// Like [`admin_call`] but a 404 is returned for the caller to explain.
pub async fn admin_request(
    hub: &Option<String>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<(u16, Value)> {
    let client = forge_http::client().map_err(map_hub_error)?;
    const LOCAL_ADMIN_HINT: &str = "this Hub has no sign-in provider configured; administrator commands require a Hub with forge sign-in";
    let (hub, session) =
        load_session_or_local_hint(&client, hub.as_deref(), LOCAL_ADMIN_HINT).await?;
    let (status, reply) = call(
        &client,
        method,
        &format!("{hub}{path}"),
        Some(&session),
        body,
    )
    .await?;
    match status {
        401 => Err(
            unauthorized_error(&client, &hub, &reply, (SESSION_EXPIRED, LOCAL_ADMIN_HINT)).await,
        ),
        403 => Err(refusal_with_message(
            status,
            &reply,
            "refused: administrators only, or the connection cannot read that repository",
        )),
        _ => Ok((status, reply)),
    }
}

fn unexpected(status: u16, reply: &Value) -> Error {
    refusal_error(status, reply)
}

fn connection_id(id: &str) -> Result<()> {
    if id.starts_with("con_") && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        Ok(())
    } else {
        Err(invalid("connection id must look like con_..."))
    }
}

async fn github(command: GithubCommand) -> Result<()> {
    let (name, org, hub) = match command {
        GithubCommand::Setup { name, org, hub } => (name, org, hub),
        GithubCommand::Adopt { file, yes, hub } => return adopt(file, yes, hub).await,
    };
    let mut body = json!({"name": name});
    if let Some(org) = org {
        body["org"] = json!(org);
    }
    let (status, reply) = admin_call(&hub, Method::POST, "/v1/hub/github/apps", Some(body)).await?;
    let (Some(url), Some(connection)) = (reply["setup_url"].as_str(), reply["connection"].as_str())
    else {
        return Err(unexpected(status, &reply));
    };
    eprintln!(
        "open the URL in a browser signed in to GitHub within 10 minutes; connection {} will be created",
        clean(connection)
    );
    println!("{}", clean(url));
    Ok(())
}

async fn adopt(file: String, yes: bool, hub: Option<String>) -> Result<()> {
    let body = json!({"file": file, "confirm": yes});
    let path = "/v1/hub/github/apps/adopt";
    let (status, reply) = admin_call(&hub, Method::POST, path, Some(body)).await?;
    if status != 200 {
        return Err(unexpected(status, &reply));
    }
    let text = |key: &str| clean(reply[key].as_str().unwrap_or("?"));
    println!(
        "app {} (id {}) acts as {}",
        text("app_slug"),
        reply["app_id"],
        text("bot_login")
    );
    println!("permissions {}", clean(&reply["permissions"].to_string()));
    println!("events {}", clean(&reply["events"].to_string()));
    let current = reply["webhook_current_url"].as_str().unwrap_or("(none)");
    println!("webhook now {}", clean(current));
    println!("webhook new {}", text("webhook_url"));
    for warning in reply["warnings"].as_array().into_iter().flatten() {
        println!("warning: {}", clean(warning.as_str().unwrap_or("?")));
    }
    if reply["confirmed"] != true {
        eprintln!("nothing changed; run again with --yes to register the App");
        return Ok(());
    }
    println!("connection {}", text("connection"));
    match reply["webhook_error"].as_str() {
        Some(error) => eprintln!(
            "webhook not repointed ({}); the connection polls",
            clean(error)
        ),
        None => eprintln!("webhook repointed"),
    }
    Ok(())
}

async fn connections(command: ConnectionCommand) -> Result<()> {
    match command {
        ConnectionCommand::List { hub } => {
            let (status, reply) =
                admin_call(&hub, Method::GET, "/v1/hub/connections", None).await?;
            if status != 200 {
                return Err(unexpected(status, &reply));
            }
            for c in reply["connections"].as_array().into_iter().flatten() {
                let text = |key: &str| clean(c[key].as_str().unwrap_or("?"));
                println!(
                    "{} {} {} outbound={} repos={} {}{}",
                    text("id"),
                    text("kind"),
                    text("status"),
                    if c["outbound"] == true { "on" } else { "off" },
                    c["repositories"],
                    text("label"),
                    c["status_detail"]
                        .as_str()
                        .map_or(String::new(), |d| format!(" ({})", clean(d)))
                );
            }
        }
        ConnectionCommand::Refresh { id, hub } => {
            connection_id(&id)?;
            let path = format!("/v1/hub/connections/{id}/refresh");
            let (status, reply) = admin_call(&hub, Method::POST, &path, None).await?;
            if status != 200 {
                return Err(unexpected(status, &reply));
            }
            for r in reply["reports"].as_array().into_iter().flatten() {
                println!(
                    "{} pulls={} changed={} branches={} not_modified={} truncated={}",
                    clean(r["repository"].as_str().unwrap_or("?")),
                    r["pull_requests"],
                    r["changed"],
                    r["branches"],
                    r["not_modified"],
                    clean(&r["truncated"].to_string())
                );
            }
            for h in reply["held_elsewhere"].as_array().into_iter().flatten() {
                println!(
                    "{} is held by connection {}; discovery never moves it",
                    clean(h["repository"].as_str().unwrap_or("?")),
                    clean(h["held_by"].as_str().unwrap_or("?"))
                );
            }
        }
        ConnectionCommand::Outbound { id, state, hub } => {
            connection_id(&id)?;
            let enabled = matches!(state, Switch::On);
            let path = format!("/v1/hub/connections/{id}/outbound");
            let body = Some(json!({"enabled": enabled}));
            let (status, reply) = admin_call(&hub, Method::POST, &path, body).await?;
            if status != 204 {
                return Err(unexpected(status, &reply));
            }
            eprintln!("outbound {} for {id}", if enabled { "on" } else { "off" });
        }
        ConnectionCommand::AddRepo { id, repo, hub } => {
            connection_id(&id)?;
            let plain = repo.split('/').count() == 2
                && repo
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b));
            if !plain {
                return Err(invalid("repository must look like owner/name"));
            }
            let path = format!("/v1/hub/connections/{id}/repositories");
            let (status, reply) =
                admin_call(&hub, Method::POST, &path, Some(json!({"full_name": repo}))).await?;
            if status != 200 {
                return Err(unexpected(status, &reply));
            }
            eprintln!(
                "connected {}",
                clean(reply["full_name"].as_str().unwrap_or("?"))
            );
        }
        ConnectionCommand::TransferRepo { repo, to, yes, hub } => {
            return transfer_repo(repo, to, yes, hub).await;
        }
    }
    Ok(())
}

async fn transfer_repo(repo: String, to: String, yes: bool, hub: Option<String>) -> Result<()> {
    connection_id(&to)?;
    if !repo.starts_with("rep_") || !repo.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(invalid("repository must be a rep_ id"));
    }
    let path = format!("/v1/hub/admin/repos/{repo}/connection");
    let (status, preview) = admin_call(&hub, Method::GET, &format!("{path}?to={to}"), None).await?;
    if status != 200 {
        return Err(unexpected(status, &preview));
    }
    let text = |value: &Value| clean(value.as_str().unwrap_or("?"));
    let reply = if yes {
        let from = preview["from"]["connection"].clone();
        let body = json!({"to": to, "expect_from": from});
        let (status, reply) = admin_call(&hub, Method::POST, &path, Some(body)).await?;
        if status != 200 {
            return Err(unexpected(status, &reply));
        }
        reply
    } else {
        preview
    };
    println!(
        "{} from {} ({}) to {} ({}, installation {})",
        text(&reply["repository"]["full_name"]),
        text(&reply["from"]["connection"]),
        reply["from"]["app_slug"]
            .as_str()
            .map_or("not an App".into(), clean),
        text(&reply["to"]["connection"]),
        text(&reply["to"]["app_slug"]),
        reply["to"]["installation_id"]
    );
    println!(
        "publisher {} permissions {}",
        text(&reply["publisher"]["identity"]),
        clean(&reply["publisher"]["permissions"].to_string())
    );
    println!("resets {}", clean(&reply["resets"].to_string()));
    for blocked in reply["blocked"].as_array().into_iter().flatten() {
        println!("blocked: {}", text(blocked));
    }
    for warning in reply["warnings"].as_array().into_iter().flatten() {
        println!("warning: {}", text(warning));
    }
    if reply["transferred"] == true {
        eprintln!("transferred");
    } else {
        eprintln!("nothing changed; run again with --yes to move the repository");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_token_authenticates_in_its_repository_and_one_login_is_one_user() {
        use agentscm::hub::store::{self, ForgeIdentity, agent_token_digest};
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        // The Hub created and migrated its database first.
        let store = store::open(&url).unwrap();
        let first = local_token(&url, "acme/widgets", "Maya", "claude", 1).unwrap();
        let second = local_token(&url, "acme/widgets", "maya", "codex", 1).unwrap();
        assert_ne!(first, second);
        let who = |secret: &str| {
            store
                .authenticate(&agent_token_digest(secret).unwrap(), unix_now())
                .unwrap()
                .unwrap()
        };
        let (a, b) = (who(&first), who(&second));
        assert_eq!(
            (a.repository.as_str(), a.name.as_str()),
            ("acme/widgets", "claude")
        );
        assert!(!a.read_only);
        assert!(a.expires_at <= unix_now() + 3600);
        assert_eq!(a.owner.id, b.owner.id);
        assert_eq!(
            (a.owner.identity.host.as_str(), a.owner.login.as_str()),
            ("localhost", "maya")
        );
        // A bad repository is refused before anyone is made.
        let users = store.list_users().unwrap().len();
        assert!(local_token(&url, "not a repository", "sam", "x", 1).is_err());
        assert_eq!(store.list_users().unwrap().len(), users);
        // Not on a Hub where people sign in through a forge.
        let forge = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id: 9,
        };
        store.upsert_user(&forge, "alice").unwrap();
        assert!(local_token(&url, "acme/widgets", "maya", "claude", 1).is_err());
    }

    #[test]
    fn a_page_link_holds_a_read_only_token_and_is_refused_on_a_forge_hub() {
        use agentscm::hub::store::{self, ForgeIdentity, web_read_token_digest};
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = store::open(&url).unwrap();
        let bind: SocketAddr = "127.0.0.1:7332".parse().unwrap();
        let link = page_link(&url, "acme/widgets", "Maya", bind).unwrap();
        let secret = link
            .strip_prefix("http://127.0.0.1:7332/local/#token=")
            .unwrap();
        let who = store
            .authenticate(&web_read_token_digest(secret).unwrap(), unix_now())
            .unwrap()
            .unwrap();
        assert!(who.read_only && who.expires_at <= unix_now() + 12 * 3600);
        assert_eq!(who.repository, "acme/widgets");
        let elsewhere: SocketAddr = "192.0.2.1:7332".parse().unwrap();
        assert!(page_link(&url, "acme/widgets", "maya", elsewhere).is_err());
        let forge = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id: 9,
        };
        store.upsert_user(&forge, "alice").unwrap();
        assert!(page_link(&url, "acme/widgets", "maya", bind).is_err());
    }

    #[test]
    fn a_local_token_never_creates_or_migrates_a_database() {
        let dir = tempfile::tempdir().unwrap();
        // A mistyped path: nothing is created and no token is printed.
        let missing = dir.path().join("typo.sqlite");
        let url = |path: &std::path::Path| format!("sqlite://{}", path.display());
        assert!(local_token(&url(&missing), "acme/widgets", "maya", "a", 1).is_err());
        assert!(!missing.exists());
        // An older database, here one that applied no migration yet, is refused untouched.
        let old = dir.path().join("old.sqlite");
        let conn = rusqlite::Connection::open(&old).unwrap();
        conn.execute_batch(
            "CREATE TABLE hub_schema_migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
             CREATE TABLE hub_named_migrations (name TEXT PRIMARY KEY, applied_at INTEGER NOT NULL);",
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(&old).unwrap();
        let refused = local_token(&url(&old), "acme/widgets", "maya", "a", 1).unwrap_err();
        assert!(refused.to_string().contains("hub serve"), "{refused}");
        assert_eq!(std::fs::read(&old).unwrap(), before);
    }

    #[test]
    fn the_hub_comes_from_the_flag_then_agentscm_hub_then_the_only_sign_in() {
        let env = Some("https://env.example/".to_owned());
        let one = ["https://saved.example"];
        let two = ["https://a.example", "https://b.example"];
        assert_eq!(
            pick_default_hub(env.clone(), &two).unwrap(),
            "https://env.example"
        );
        assert_eq!(
            pick_default_hub(None, &one).unwrap(),
            "https://saved.example"
        );
        assert!(
            pick_default_hub(None, &two)
                .unwrap_err()
                .to_string()
                .contains("AGENTSCM_HUB")
        );
        assert!(
            pick_default_hub(None, &[])
                .unwrap_err()
                .to_string()
                .contains("--hub")
        );
        assert!(pick_default_hub(Some("not a url".into()), &one).is_err());
    }

    #[test]
    fn moments_read_as_a_date_and_a_distance() {
        let now = 1_764_000_000;
        let later = when(now + 30 * 86_400, now);
        assert!(later.ends_with(" (in 30 days)"), "{later}");
        let month = &later[..3];
        assert!(
            [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"
            ]
            .contains(&month),
            "{later}"
        );
        assert!(when(now + 30 * 86_400, now + 2).ends_with("(in 30 days)"));
        assert!(when(now + 3599, now).ends_with("(in 1 hour)"));
        assert!(when(now + 90, now).ends_with("(in 2 minutes)"));
        assert!(when(now + 3600, now).ends_with("(in 1 hour)"));
        assert!(when(now - 2 * 86_400, now).ends_with("(2 days ago)"));
        assert!(when(now, now).ends_with("(now)"));
        assert!(when(i64::MIN, now).ends_with("ago)"));
        assert!(!later.contains(&now.to_string()));
    }

    #[test]
    fn sign_in_reads_as_a_sentence_with_the_hub_host() {
        assert_eq!(
            signed_in_line("https://hub.example.com", "github:alice"),
            "Signed in to hub.example.com as alice (GitHub)."
        );
        assert_eq!(
            signed_in_line("http://127.0.0.1:7340/", "gitlab:bob"),
            "Signed in to 127.0.0.1:7340 as bob (GitLab)."
        );
        assert_eq!(
            signed_in_line("https://hub.example.com", "carol"),
            "Signed in to hub.example.com as carol."
        );
    }

    #[test]
    fn a_refusal_shows_the_hub_sentence_without_control_characters() {
        let refusal = json!({"error": "insufficient_role",
            "message": "alice has Read on public repository acme/w;\u{1b}[2J ask for Triage"});
        let message = refusal_message(&refusal).unwrap();
        assert!(message.contains("alice has Read on public repository"));
        assert!(message.contains("ask for Triage"));
        assert!(!message.contains("[2J"));
        assert!(refusal_message(&json!({"error": "forbidden"})).is_some());
        assert_eq!(refusal_message(&json!({"message": "not a refusal"})), None);
    }

    #[test]
    fn private_write_creates_and_replaces_a_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("nested/session.json");
        write_private(&path, "first").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        write_private(&path, "replacement").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    fn temporary_session_files(label: &str) -> (PathBuf, SessionFiles) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agentscm-hub-cli-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let files = SessionFiles {
            current: dir.join("hub-sessions.json"),
            legacy: dir.join("hub-session.json"),
            lock: dir.join("hub-sessions.lock"),
        };
        (dir, files)
    }

    #[test]
    fn parse_ttl_accepts_units_and_never_panics() {
        assert_eq!(parse_ttl("90s").unwrap(), 90);
        assert_eq!(parse_ttl("30m").unwrap(), 1800);
        assert_eq!(parse_ttl("8h").unwrap(), 28800);
        assert_eq!(parse_ttl("7d").unwrap(), 604800);
        for bad in [
            "5é",
            "é",
            "",
            "5",
            "s",
            "5x",
            "9999999999999999999d",
            "1.5h",
        ] {
            assert!(parse_ttl(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_the_forge_host_is_opened() {
        assert!(opens_page("https://github.com/login/device", "github.com"));
        for bad in [
            "http://github.com/login/device",
            "https://github.com.evil.example/x",
            "https://evil.example/github.com",
            "https://user@evil.example/",
            "javascript:alert(1)",
        ] {
            assert!(!opens_page(bad, "github.com"), "{bad}");
        }
    }

    #[test]
    fn versions_are_compared_with_the_hubs() {
        assert_eq!(build_label("1.2.3", ""), "1.2.3");
        assert_eq!(
            build_label("1.2.3", &"a".repeat(40)),
            "1.2.3 (aaaaaaaaaaaa)"
        );
        assert_eq!(version_note(env!("CARGO_PKG_VERSION")), None);
        assert!(
            version_note("999.0.0")
                .unwrap()
                .contains("older than the Hub")
        );
        assert!(
            version_note("0.0.1")
                .unwrap()
                .starts_with("The Hub is older")
        );
        // Pre-releases order numerically, and a Hub that sends junk gets no advice.
        let mine = semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
        if !mine.pre.is_empty() {
            assert!(
                version_note(&format!("{}.{}.{}", mine.major, mine.minor, mine.patch)).is_some()
            );
        }
        assert_eq!(version_note("not a version"), None);
    }

    #[test]
    fn clean_strips_control_characters() {
        assert_eq!(clean("a\u{1b}[31mb\n\u{7}c"), "a[31mbc");
    }

    #[test]
    fn legacy_session_migrates_to_a_normalized_v2_entry() {
        let legacy = r#"{
            "hub":"https://team.example/",
            "session":"human-secret",
            "expires_at":1234
        }"#;
        let store = parse_sessions(legacy, true).unwrap();
        assert_eq!(store.version, 2);
        assert_eq!(store.default_hub, "https://team.example");
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].session, "human-secret");

        let migrated = serde_json::to_string(&store).unwrap();
        let reparsed = parse_sessions(&migrated, false).unwrap();
        assert_eq!(reparsed.default_hub, "https://team.example");
        assert_eq!(reparsed.sessions[0].session, "human-secret");
    }

    #[test]
    fn explicit_hub_selection_never_falls_back_to_the_default() {
        let first = checked_session("https://one.example/", "secret-one", Some(200)).unwrap();
        let second = checked_session("https://two.example", "secret-two", Some(300)).unwrap();
        let store =
            upsert_saved_session(Some(upsert_saved_session(None, first).unwrap()), second).unwrap();

        assert_eq!(
            selected_session(&store, None, 100).unwrap().session,
            "secret-two"
        );
        assert_eq!(
            selected_session(&store, Some("https://one.example/"), 100)
                .unwrap()
                .session,
            "secret-one"
        );
        assert!(selected_session(&store, Some("https://missing.example"), 100).is_err());
    }

    #[test]
    fn expired_sessions_are_not_selected_but_stay_removable() {
        let first = checked_session("https://one.example", "secret-one", Some(200)).unwrap();
        let second = checked_session("https://two.example", "secret-two", None).unwrap();
        let store =
            upsert_saved_session(Some(upsert_saved_session(None, second).unwrap()), first).unwrap();

        let Err(Error::Invalid(message)) = selected_session(&store, None, 200) else {
            panic!("an expired default session was selected");
        };
        assert_eq!(message, SESSION_EXPIRED);
        assert!(selected_session(&store, Some("https://one.example"), 199).is_ok());
        assert_eq!(
            selected_session(&store, Some("https://two.example"), i64::MAX)
                .unwrap()
                .session,
            "secret-two"
        );
        assert_eq!(saved_session(&store, None).unwrap().session, "secret-one");
    }

    #[test]
    fn removing_the_default_preserves_other_hubs_and_repairs_the_default() {
        let first = checked_session("https://one.example", "secret-one", None).unwrap();
        let second = checked_session("https://two.example", "secret-two", None).unwrap();
        let mut store =
            upsert_saved_session(Some(upsert_saved_session(None, first).unwrap()), second).unwrap();

        assert!(remove_from_store(&mut store, "https://two.example"));
        assert_eq!(store.default_hub, "https://one.example");
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].session, "secret-one");
        assert!(!remove_from_store(&mut store, "https://missing.example"));
    }

    #[test]
    fn session_store_rejects_ambiguous_or_unbounded_entries() {
        let duplicate = r#"{
            "version":2,
            "default_hub":"https://one.example",
            "sessions":[
                {"hub":"https://one.example","session":"one"},
                {"hub":"https://one.example/","session":"two"}
            ]
        }"#;
        assert!(parse_sessions(duplicate, false).is_err());
        assert!(checked_session("https://one.example", "", None).is_err());
        assert!(
            checked_session(
                "https://one.example",
                &"x".repeat(MAX_SESSION_BYTES + 1),
                None
            )
            .is_err()
        );

        let sessions: Vec<Value> = (0..=MAX_SAVED_SESSIONS)
            .map(|index| {
                json!({
                    "hub": format!("https://hub-{index}.example"),
                    "session": format!("secret-{index}")
                })
            })
            .collect();
        let oversized = json!({
            "version": 2,
            "default_hub": "https://hub-0.example",
            "sessions": sessions
        });
        assert!(parse_sessions(&oversized.to_string(), false).is_err());
    }

    #[test]
    fn session_diagnostics_never_include_secrets() {
        let current =
            checked_session("https://current.example", "private-current", Some(200)).unwrap();
        let expired =
            checked_session("https://expired.example", "private-expired", Some(50)).unwrap();
        let store =
            upsert_saved_session(Some(upsert_saved_session(None, expired).unwrap()), current)
                .unwrap();
        let output = session_lines(&store, 100).join("\n");

        assert!(output.contains("https://current.example default expires=200"));
        assert!(output.contains("https://expired.example expired=50"));
        assert!(!output.contains("private-current"));
        assert!(!output.contains("private-expired"));
    }

    #[tokio::test]
    async fn hub_login_uses_the_dashboard_result_only_when_the_landing_is_missing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .route(
                "/auth/complete/",
                axum::routing::head(|| async { axum::http::StatusCode::NOT_FOUND }),
            )
            .route(
                "/unavailable/auth/complete/",
                axum::routing::head(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = direct_client().unwrap();
        let signed = json!({"user": {"login": "sam", "provider": "github"}, "device": {"name": "Sam's laptop"}});
        assert_eq!(
            result_page(&client, &hub, Some(&signed), "").await,
            format!(
                "{hub}/#/signed-in?status=signed_in&login=sam&provider=github&computer=Sam%27s+laptop&from=cli"
            )
        );
        assert_eq!(
            result_page(&client, &hub, None, "not_allowed").await,
            format!("{hub}/#/signed-in?status=refused&reason=not_allowed&from=cli")
        );
        // Free text from the Hub or the loopback query never reaches the page.
        for odd in ["", "Not Allowed", "<b>x</b>", &"a".repeat(41)] {
            assert_eq!(
                result_page(&client, &hub, None, odd).await,
                format!("{hub}/#/signed-in?status=refused&reason=login_failed&from=cli"),
                "{odd}"
            );
        }
        let unavailable = format!("{hub}/unavailable");
        assert_eq!(
            result_page(&client, &unavailable, None, "<b>x</b>").await,
            format!("{unavailable}/auth/complete/?status=refused&reason=login_failed")
        );
    }

    #[test]
    fn locked_mutation_reloads_before_preserving_concurrent_hubs() {
        let (dir, files) = temporary_session_files("concurrent");
        save_session_to(
            &files,
            checked_session("https://one.example", "secret-one", None).unwrap(),
        )
        .unwrap();

        let held = acquire_session_lock(&files.lock).unwrap();
        let worker_files = files.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            save_session_to(
                &worker_files,
                checked_session("https://two.example", "secret-two", None).unwrap(),
            )
        });
        started_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let current = load_sessions_from(&files).unwrap().unwrap();
        let third = checked_session("https://three.example", "secret-three", None).unwrap();
        write_sessions_to(&files, &upsert_saved_session(Some(current), third).unwrap()).unwrap();
        drop(held);
        worker.join().unwrap().unwrap();

        let saved = load_sessions_from(&files).unwrap().unwrap();
        assert_eq!(saved.sessions.len(), 3);
        for hub in [
            "https://one.example",
            "https://two.example",
            "https://three.example",
        ] {
            assert!(saved.sessions.iter().any(|entry| entry.hub == hub));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn conditional_removal_preserves_a_concurrent_replacement() {
        let (dir, files) = temporary_session_files("replacement");
        let hub = "https://team.example";
        save_session_to(&files, checked_session(hub, "old-secret", None).unwrap()).unwrap();
        let selected = load_sessions_from(&files).unwrap().unwrap().sessions[0].clone();

        save_session_to(&files, checked_session(hub, "new-secret", None).unwrap()).unwrap();
        assert!(
            !remove_saved_session_from(&files, hub, Some(&selected.session)).unwrap(),
            "old logout must not remove the replacement"
        );
        let saved = load_sessions_from(&files).unwrap().unwrap();
        assert_eq!(saved.sessions[0].session, "new-secret");

        assert!(remove_saved_session_from(&files, hub, None).unwrap());
        assert!(load_sessions_from(&files).unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn locked_write_migrates_legacy_without_dropping_its_session() {
        let (dir, files) = temporary_session_files("legacy-lock");
        write_private(
            &files.legacy,
            r#"{"hub":"https://old.example","session":"old-secret","expires_at":10}"#,
        )
        .unwrap();

        save_session_to(
            &files,
            checked_session("https://new.example", "new-secret", Some(20)).unwrap(),
        )
        .unwrap();
        let saved = load_sessions_from(&files).unwrap().unwrap();
        assert_eq!(saved.sessions.len(), 2);
        assert!(!files.legacy.try_exists().unwrap());
        assert!(files.current.try_exists().unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn session_lock_is_private_and_refuses_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let (dir, files) = temporary_session_files("lock-file");
        {
            let _lock = acquire_session_lock(&files.lock).unwrap();
            assert_eq!(
                std::fs::metadata(&files.lock).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_file(&files.lock).unwrap();
        let target = dir.join("target");
        std::fs::write(&target, b"").unwrap();
        symlink(&target, &files.lock).unwrap();
        assert!(acquire_session_lock(&files.lock).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
#[path = "hub_cli_test.rs"]
mod extra_tests;
