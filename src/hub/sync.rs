//! GitHub coordination sync: connections, a poller and webhooks that mirror open
//! pull requests and recent branches into the hub, merge them with declared
//! intents, and (when a connection opts in) write one comment and one status.
//! Everything read from GitHub is stored as an observation with exact ids.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::net::IpAddr;
use std::path::{Path as FsPath, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{OwnedMutexGuard, Semaphore};

use super::connection::{ConnectedRepository, Connection, NewConnection, Observation, Observed};
use super::forge_api::ForgeApi;
use super::forge_http::check_base_url;
use super::github::{
    Api, AppKey, Branch, Gh, GhError, MAX_RECENT_BRANCHES, RepoInfo, header_str, valid_ref_name,
    webhook_signature_ok,
};
use super::gitlab;
use super::http::{ApiError, JsonBody, Reader, blocking};
use super::intent::{
    Intent, MAX_LIVE_INTENTS, NOTICES, key_of, live_intents_capped, overlaps, scope,
};
use super::login::{HumanSession, Table, forge_urls, optional_secret, random_hex};
use super::store::{Store, lower_hex_of, new_connection_id, unix_now, validate_repository};
use super::{HubError, HubState, Result};
use crate::hmac::{constant_time_eq, hmac_sha256};

const WEBHOOK_BODY_BYTES: usize = 1 << 20;
const SETUP_SECONDS: i64 = 600;
/// The recorded actor of the connection a first-run setup creates: no user exists yet.
const BOOTSTRAP_ACTOR: &str = "bootstrap";
const BOOTSTRAP_FILE: &str = "bootstrap-setup-url";
const MAX_JOBS: usize = 4;
const MAX_NAMED_BRANCHES: usize = 50;
const MAX_REREADS: usize = 100;
/// Webhook jobs queued or running; past it a delivery is recorded and left to the poller.
const MAX_PENDING_WEBHOOKS: usize = 256;
const MAX_NOTICED: usize = 10_000;
const TOMBSTONE_KEEP_MS: i64 = 24 * 60 * 60 * 1000;
/// An installation token is renewed when it has less than this left.
const TOKEN_SLACK_SECONDS: i64 = 300;
const MAX_CREDENTIAL_FILE_BYTES: u64 = 64 * 1024;
const MARKER_PREFIX: &str = "agentscm-hub";
/// Longest task text copied into a comment.
const COMMENT_TASK_CHARS: usize = 200;
const COMMENT_PATHS: usize = 10;

pub struct SyncConfig {
    /// The GitHub web URL, without a trailing slash.
    pub web: String,
    pub api: String,
    /// The identity host of connections: the web URL's host.
    pub host: String,
    /// Where GitHub reaches this hub (webhooks and the manifest redirect).
    pub public_url: String,
    pub secrets: PathBuf,
    pub activity_days: i64,
    /// Lowercase `owner/name` of the GitHub repositories whose external runs are read.
    external_runs: BTreeSet<String>,
    pat: Option<Pat>,
    gitlab: Option<GitlabConfig>,
}

/// GitLab's URLs and the token of its `pat` connection. Without a token only `embedded`
/// connections use it, and only once an embedder supplies their credentials.
struct GitlabConfig {
    api: String,
    host: String,
    token: Option<Pat>,
}

struct Pat {
    token: String,
    webhook_secret: Option<String>,
}

impl SyncConfig {
    /// Reads `AGENTSCM_GITHUB_URL`, `_API_URL`, `AGENTSCM_GITHUB_PAT[_FILE]` and
    /// `AGENTSCM_GITHUB_PAT_WEBHOOK_SECRET[_FILE]`, and `AGENTSCM_GITLAB_URL`,
    /// `AGENTSCM_GITLAB_TOKEN[_FILE]`, `AGENTSCM_GITLAB_WEBHOOK_SECRET[_FILE]` and
    /// `AGENTSCM_GITHUB_EXTERNAL_RUNS` (comma-separated `owner/name`) through `lookup`.
    pub fn from_lookup(
        public_url: &str,
        secrets: PathBuf,
        activity_days: i64,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        // Blank means unset (compose passes unset variables as ""); a GitLab connection without a
        // webhook secret refuses every delivery, so this never opens the webhook.
        let lookup = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let urls = forge_urls("github", "GITHUB", "https://github.com", &lookup)?;
        let token = optional_secret(&lookup, "AGENTSCM_GITHUB_PAT_FILE", "AGENTSCM_GITHUB_PAT")?;
        let hook = optional_secret(
            &lookup,
            "AGENTSCM_GITHUB_PAT_WEBHOOK_SECRET_FILE",
            "AGENTSCM_GITHUB_PAT_WEBHOOK_SECRET",
        )?;
        if hook.is_some() && token.is_none() {
            return Err(HubError::Invalid(
                "a PAT webhook secret needs AGENTSCM_GITHUB_PAT or AGENTSCM_GITHUB_PAT_FILE".into(),
            ));
        }
        let gitlab_token = optional_secret(
            &lookup,
            "AGENTSCM_GITLAB_TOKEN_FILE",
            "AGENTSCM_GITLAB_TOKEN",
        )?;
        let gitlab_hook = optional_secret(
            &lookup,
            "AGENTSCM_GITLAB_WEBHOOK_SECRET_FILE",
            "AGENTSCM_GITLAB_WEBHOOK_SECRET",
        )?;
        if gitlab_token.is_none() && gitlab_hook.is_some() {
            return Err(HubError::Invalid(
                "a GitLab webhook secret needs AGENTSCM_GITLAB_TOKEN or AGENTSCM_GITLAB_TOKEN_FILE"
                    .into(),
            ));
        }
        // A URL without a token is kept for connections an embedder supplies credentials for.
        let gitlab = if gitlab_token.is_some() || lookup("AGENTSCM_GITLAB_URL").is_some() {
            let gl = forge_urls("gitlab", "GITLAB", "https://gitlab.com", &lookup)?;
            // Stores key repositories and PAT connections by host alone.
            if gl.host == urls.host {
                return Err(HubError::Invalid(
                    "GitHub and GitLab must be on different hosts".into(),
                ));
            }
            if gitlab_token.is_some() && gitlab_hook.is_none() {
                eprintln!(
                    "hub: no AGENTSCM_GITLAB_WEBHOOK_SECRET; GitLab webhooks are refused and only polling runs"
                );
            }
            Some(GitlabConfig {
                api: gl.api,
                host: gl.host,
                token: gitlab_token.map(|token| Pat {
                    token,
                    webhook_secret: gitlab_hook,
                }),
            })
        } else {
            None
        };
        if !(1..=365).contains(&activity_days) {
            return Err(HubError::Invalid("--activity-days must be 1 to 365".into()));
        }
        let external_runs = lookup("AGENTSCM_GITHUB_EXTERNAL_RUNS")
            .map(|list| {
                list.split(',')
                    .map(|name| {
                        let name = name.trim();
                        if name.split('/').count() != 2 || validate_repository(name).is_err() {
                            return Err(HubError::Invalid(
                                "AGENTSCM_GITHUB_EXTERNAL_RUNS must list owner/name repositories"
                                    .into(),
                            ));
                        }
                        Ok(name.to_ascii_lowercase())
                    })
                    .collect::<Result<BTreeSet<_>>>()
            })
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            web: urls.web,
            api: urls.api,
            host: urls.host,
            public_url: public_url.to_owned(),
            secrets,
            activity_days,
            external_runs,
            pat: token.map(|token| Pat {
                token,
                webhook_secret: hook,
            }),
            gitlab,
        })
    }
}

/// Creates `dir` (mode 0700) if absent and refuses one that group or others can reach.
/// Checks the secrets directory, creating it (mode 0700) only with `create`: a
/// hub without GitHub App connections never needs it, e.g. on a read-only root.
pub fn prepare_secrets_dir(dir: &FsPath, create: bool) -> Result<()> {
    if !create && !dir.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        if !dir.is_dir() || dir.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(HubError::Invalid(
                "--secrets must be a directory not accessible by group or others".into(),
            ));
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)?;
    Ok(())
}

/// What `<secrets>/<connection>.json` holds. Never logged or sent. A file staged for
/// adoption needs only `app_id` and `pem`; adoption fills in the slug and a webhook secret.
#[derive(Deserialize, Serialize)]
struct AppFile {
    app_id: i64,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
    #[serde(default)]
    webhook_secret: String,
    pem: String,
}

struct AppCred {
    app_id: i64,
    key: AppKey,
    webhook_secret: String,
}

struct Setup {
    connection: String,
    name: String,
    org: Option<String>,
    admin: String,
}

/// Supplies the credential of every `embedded` connection and says which connected
/// repositories the Hub reads, for a program that embeds the Hub. Set one with
/// [`Sync::with_connection_credentials`]; without one every repository is read and an
/// `embedded` connection fails as an unusable credential.
pub trait ConnectionCredentials: Send + std::marker::Sync + 'static {
    /// A current access token for the `embedded` `connection`. Asked before each repository
    /// read and each write, and kept by the Hub only for that call, so the embedder caches and
    /// refreshes it. `Err(HubError::Unauthorized)` marks the connection `auth_failed` and backs
    /// it off; any other error skips that repository for the round.
    fn token<'a>(
        &'a self,
        connection: &'a Connection,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

    /// Whether the Hub reads `repository` through `connection`, of any kind. Polls and webhook
    /// deliveries skip an inactive repository, which stays connected. Runs on a blocking
    /// thread, once per repository per poll and per delivery.
    fn active(&self, connection: &Connection, repository: &ConnectedRepository) -> bool;

    /// The GitLab namespace whose projects a GitLab connection (not an `app`) connects on each
    /// poll, or `None` for none. Runs on a blocking thread once per poll.
    fn namespace(&self, connection: &Connection) -> Option<gitlab::Namespace> {
        let _ = connection;
        None
    }
}

pub struct Sync {
    config: Option<SyncConfig>,
    api: Option<Api>,
    gitlab: Option<gitlab::Api>,
    credentials: Option<Arc<dyn ConnectionCredentials>>,
    apps: Mutex<HashMap<String, Arc<AppCred>>>,
    /// Installation id to (token, unix expiry).
    installs: Mutex<HashMap<i64, (String, i64)>>,
    setups: Mutex<Table<Setup>>,
    jobs: Semaphore,
    repo_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Last forge-read stamp per repository. The first read is seeded from durable observations;
    /// later reads advance locally while the repository lock is held.
    observation_stamps: Mutex<HashMap<String, i64>>,
    /// Caps that cut the last poll's view of a repository short.
    truncated: Mutex<HashMap<String, Value>>,
    pending: AtomicUsize,
    /// Rotates which repository a connection's poll starts with.
    round: AtomicUsize,
    /// Per repository id, the last pull request number the forge check pass finished with.
    #[cfg(unix)]
    forge_cursors: Mutex<HashMap<String, i64>>,
    /// Per repository id, where the external run pass left off: the last pull request number
    /// checked for a merge and the last merged publication id read.
    external_cursors: Mutex<HashMap<String, (i64, String)>>,
    /// Rotating bounded provider evidence reads; no request handler performs forge I/O.
    provider_cursors: Mutex<HashMap<String, i64>>,
    /// Per repository id, the unix second the skills lock file was last read.
    skill_reads: Mutex<HashMap<String, i64>>,
    /// Files already noticed per (intent, repository, pull request number).
    noticed: Mutex<HashMap<(String, String, i64), BTreeSet<String>>>,
    /// Parsed open pull requests per repository id, so an announce does not reparse them all.
    pulls: Mutex<PullCache>,
}

/// How long a connection marked `auth_failed` waits before the poller tries it again.
const AUTH_FAILED_BACKOFF_SECONDS: i64 = 600;
/// Other hub processes on the same database cannot invalidate this process's cache.
const PULL_CACHE_SECONDS: u64 = 30;
const MAX_CACHED_REPOSITORIES: usize = 256;

/// An open observed pull request, parsed once: what replies show of it and the files it changes.
pub(super) struct OpenPull {
    summary: Value,
    files: Vec<String>,
    /// How the overview lists it, and what Work claims are matched against.
    pub(super) pull: super::work::UnclaimedPull,
    pub(super) head_ref: String,
    pub(super) head_repository_id: Option<i64>,
    pub(super) repository_id: Option<i64>,
}

impl OpenPull {
    pub(super) fn from_observation(pull: &Value) -> Self {
        use crate::third_party::ThirdPartyText as T;
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let files = files_of(pull);
        Self {
            summary: json!({"number": pull["number"], "title": pull["title"],
                "html_url": pull["html_url"], "author": pull["author"]}),
            pull: super::work::UnclaimedPull {
                number: pull["number"].as_i64().unwrap_or(0),
                title: T::new(&text(&pull["title"]), 200).to_string(),
                author: T::name(&text(&pull["author"]["login"]), 100).to_string(),
                html_url: T::name(&text(&pull["html_url"]), 300).to_string(),
                head_ref: T::name(&text(&pull["head_ref"]), 200).to_string(),
                files: files.len(),
                files_truncated: pull["files_truncated"].as_bool().unwrap_or(false),
            },
            head_ref: text(&pull["head_ref"]),
            head_repository_id: pull["head_repository_id"].as_i64(),
            repository_id: pull["repository_id"].as_i64(),
            files,
        }
    }
}

#[derive(Default)]
struct PullCache {
    /// Bumped by every invalidation, so a read that raced a write does not cache stale rows.
    generation: u64,
    entries: HashMap<String, (std::time::Instant, Arc<Vec<OpenPull>>)>,
}

impl Sync {
    fn cached_pulls(&self, repo: &str) -> (u64, Option<Arc<Vec<OpenPull>>>) {
        let cache = lock(&self.pulls);
        let fresh = cache
            .entries
            .get(repo)
            .filter(|(at, _)| at.elapsed() < std::time::Duration::from_secs(PULL_CACHE_SECONDS));
        (cache.generation, fresh.map(|(_, pulls)| pulls.clone()))
    }

    fn cache_pulls(&self, repo: &str, generation: u64, pulls: Arc<Vec<OpenPull>>) {
        let mut cache = lock(&self.pulls);
        if cache.generation != generation {
            return;
        }
        // shortcut: drop every entry when full; a hub with more active repositories rereads more
        if cache.entries.len() >= MAX_CACHED_REPOSITORIES && !cache.entries.contains_key(repo) {
            cache.entries.clear();
        }
        cache
            .entries
            .insert(repo.to_owned(), (std::time::Instant::now(), pulls));
    }

    /// Called after this process writes a pull request observation of `repo`.
    fn forget_pulls(&self, repo: &str) {
        let mut cache = lock(&self.pulls);
        cache.generation += 1;
        cache.entries.remove(repo);
    }

    pub(super) fn public_url(&self) -> Option<&str> {
        self.config
            .as_ref()
            .map(|c| c.public_url.trim_end_matches('/'))
            .filter(|s| !s.is_empty())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn advance_observation_stamp(last: &mut i64, wall: i64) -> Result<i64> {
    let after_last = last
        .checked_add(1)
        .ok_or_else(|| HubError::Unavailable("forge observation clock exhausted".into()))?;
    let next = wall.max(after_last);
    *last = next;
    Ok(next)
}

/// Allocates a read stamp while the caller holds this Sync's repository lock. The initial
/// durable floor includes tombstones, so a restarted hub can close or recreate an observation
/// even after the wall clock moved backwards. Subsequent reads do not rescan the repository.
async fn observation_stamp(state: &HubState, repository: &str) -> Gh<i64> {
    let known = lock(&state.sync.observation_stamps)
        .get(repository)
        .copied();
    let floor = if known.is_none() {
        let id = repository.to_owned();
        db(state, move |store| store.observation_floor(&id)).await?
    } else {
        0
    };
    let mut stamps = lock(&state.sync.observation_stamps);
    let last = stamps.entry(repository.to_owned()).or_insert(floor);
    Ok(advance_observation_stamp(last, now_ms())?)
}

impl Sync {
    /// True at most once per [`super::skills::READ_EVERY_SECONDS`] for a repository.
    fn skill_read_due(&self, repository: &str) -> bool {
        let now = unix_now();
        let mut reads = lock(&self.skill_reads);
        match reads.get(repository) {
            Some(last) if now < last + super::skills::READ_EVERY_SECONDS => false,
            _ => {
                reads.insert(repository.to_owned(), now);
                true
            }
        }
    }

    /// Accepted webhook deliveries whose job has not finished.
    pub(super) fn pending_webhooks(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }

    #[cfg(unix)]
    pub(super) fn forge_cursor(&self, repository: &str) -> i64 {
        lock(&self.forge_cursors)
            .get(repository)
            .copied()
            .unwrap_or(0)
    }

    #[cfg(unix)]
    pub(super) fn set_forge_cursor(&self, repository: &str, number: i64) {
        lock(&self.forge_cursors).insert(repository.to_owned(), number);
    }

    /// Whether external runs are read for this GitHub repository (never, unless listed).
    pub(super) fn external_runs_enabled(&self, full_name: &str) -> bool {
        self.config
            .as_ref()
            .is_some_and(|c| c.external_runs.contains(&full_name.to_ascii_lowercase()))
    }

    pub(super) fn external_cursor(&self, repository: &str) -> (i64, String) {
        lock(&self.external_cursors)
            .get(repository)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn set_external_cursor(&self, repository: &str, cursor: (i64, String)) {
        lock(&self.external_cursors).insert(repository.to_owned(), cursor);
    }

    pub fn unconfigured() -> Self {
        Self::build(None, None, None)
    }

    pub fn new(config: SyncConfig) -> Result<Self> {
        let api = Api::new(&config.api, &config.web)?;
        let gitlab = config
            .gitlab
            .as_ref()
            .map(|gitlab| gitlab::Api::new(&gitlab.api))
            .transpose()?;
        Ok(Self::build(Some(config), Some(api), gitlab))
    }

    fn build(config: Option<SyncConfig>, api: Option<Api>, gitlab: Option<gitlab::Api>) -> Self {
        Self {
            config,
            api,
            gitlab,
            credentials: None,
            apps: Mutex::default(),
            installs: Mutex::default(),
            setups: Mutex::default(),
            jobs: Semaphore::new(MAX_JOBS),
            repo_locks: Mutex::default(),
            observation_stamps: Mutex::default(),
            truncated: Mutex::default(),
            pending: AtomicUsize::new(0),
            round: AtomicUsize::new(0),
            #[cfg(unix)]
            forge_cursors: Mutex::default(),
            external_cursors: Mutex::default(),
            provider_cursors: Mutex::default(),
            skill_reads: Mutex::default(),
            noticed: Mutex::default(),
            pulls: Mutex::default(),
        }
    }

    /// Lets `credentials` supply `embedded` connections' tokens and choose the repositories read.
    pub fn with_connection_credentials(
        mut self,
        credentials: Arc<dyn ConnectionCredentials>,
    ) -> Self {
        self.credentials = Some(credentials);
        self
    }

    /// The GitLab configuration in use: it serves only a token, or an embedder's connections.
    fn gitlab_config(&self) -> Option<&GitlabConfig> {
        let gitlab = self.config.as_ref()?.gitlab.as_ref()?;
        (gitlab.token.is_some() || self.credentials.is_some()).then_some(gitlab)
    }

    /// Last successful sync's PR gaps; absent after restart or before a completed sync.
    /// This is not a current provider completeness guarantee.
    pub(super) fn last_pr_sync_partial(&self, repo: &str) -> Option<bool> {
        lock(&self.truncated).get(repo).map(|gaps| {
            gaps["pull_requests"].as_u64().unwrap_or(0) > 0
                || gaps["rereads_deferred"].as_u64().unwrap_or(0) > 0
        })
    }

    fn configured(&self) -> std::result::Result<(&SyncConfig, &Api), ApiError> {
        match (&self.config, &self.api) {
            (Some(config), Some(api)) => Ok((config, api)),
            _ => Err(ApiError::new(StatusCode::NOT_FOUND, "not_configured")),
        }
    }

    pub(super) async fn lock_repo(&self, repo: &str) -> OwnedMutexGuard<()> {
        let mutex = lock(&self.repo_locks)
            .entry(repo.to_owned())
            .or_default()
            .clone();
        mutex.lock_owned().await
    }

    /// How many handles `repo`'s lock has: the map's, each guard's and each waiter's.
    #[cfg(test)]
    pub(super) fn repo_lock_handles(&self, repo: &str) -> usize {
        lock(&self.repo_locks)
            .get(repo)
            .map_or(0, Arc::strong_count)
    }

    fn load_app(&self, connection: &str) -> Result<()> {
        let config = self
            .config
            .as_ref()
            .ok_or_else(|| HubError::Invalid("sync is not configured".into()))?;
        let text = read_private(&config.secrets.join(format!("{connection}.json")))?;
        let file: AppFile = serde_json::from_str(&text)
            .map_err(|_| HubError::Invalid("app credentials file is not valid".into()))?;
        let cred = AppCred {
            app_id: file.app_id,
            key: AppKey::from_pem(&file.pem)?,
            webhook_secret: file.webhook_secret,
        };
        lock(&self.apps).insert(connection.to_owned(), Arc::new(cred));
        Ok(())
    }

    fn webhook_secret(&self, conn: &Connection) -> Option<String> {
        match conn.kind.as_str() {
            "pat" => return self.pat(conn)?.webhook_secret.clone(),
            // Polling only: no webhook secret is ever stored for it.
            "embedded" => return None,
            _ => {}
        }
        // An app made without a webhook has no secret; an empty key would accept forgeries.
        Some(lock(&self.apps).get(&conn.id)?.webhook_secret.clone()).filter(|s| !s.is_empty())
    }

    fn app(&self, conn: &Connection) -> Gh<Arc<AppCred>> {
        lock(&self.apps)
            .get(&conn.id)
            .cloned()
            .ok_or_else(|| GhError::Failed("no app credentials loaded for the connection".into()))
    }

    pub(super) async fn jwt(&self, conn: &Connection) -> Gh<String> {
        let app = self.app(conn)?;
        Ok(app.key.jwt(app.app_id, unix_now())?)
    }

    /// A bearer token for reading `repo` (or for app-level calls when `None`).
    pub(super) async fn token(&self, conn: &Connection, installation: Option<i64>) -> Gh<String> {
        if conn.kind == "pat" {
            return self
                .pat(conn)
                .map(|pat| pat.token.clone())
                .ok_or_else(|| GhError::Failed("no PAT configured".into()));
        }
        if conn.kind == "embedded" {
            let credentials = self.credentials.as_ref().ok_or_else(|| {
                GhError::Auth("no embedder supplies this connection's credential".into())
            })?;
            return match credentials.token(conn).await {
                Ok(token) => Ok(token),
                Err(HubError::Unauthorized) => Err(GhError::Auth(
                    "the embedder has no credential for the connection".into(),
                )),
                Err(error) => Err(GhError::Failed(format!(
                    "embedder credential unavailable: {error}"
                ))),
            };
        }
        let installation =
            installation.ok_or_else(|| GhError::Failed("repository has no installation".into()))?;
        if let Some((token, expires)) = lock(&self.installs).get(&installation)
            && *expires > unix_now() + TOKEN_SLACK_SECONDS
        {
            return Ok(token.clone());
        }
        let api = self
            .api
            .as_ref()
            .ok_or_else(|| GhError::Failed("sync is not configured".into()))?;
        let jwt = self.jwt(conn).await?;
        let (token, expires) = api.installation_token(&jwt, installation).await?;
        lock(&self.installs).insert(installation, (token.clone(), expires));
        Ok(token)
    }

    /// The configured token of a `pat` connection's provider.
    fn pat(&self, conn: &Connection) -> Option<&Pat> {
        let config = self.config.as_ref()?;
        match conn.provider.as_str() {
            "gitlab" => self.gitlab_config()?.token.as_ref(),
            _ => config.pat.as_ref(),
        }
    }

    /// The client for the connection's provider.
    pub(super) fn forge(&self, conn: &Connection) -> Gh<ForgeApi<'_>> {
        let api = match conn.provider.as_str() {
            "gitlab" => self
                .gitlab_config()
                .and(self.gitlab.as_ref())
                .map(ForgeApi::Gitlab),
            _ => self.api.as_ref().map(ForgeApi::Github),
        };
        api.ok_or_else(|| GhError::Failed("sync is not configured".into()))
    }

    /// Whether this connection still belongs to the configured provider endpoint.
    /// A fresh read must not label a reconfigured endpoint with an old host identity.
    pub(super) fn matches_forge(&self, connection: &Connection) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| match connection.provider.as_str() {
                "github" => connection.host == config.host,
                "gitlab" => self
                    .gitlab_config()
                    .is_some_and(|gitlab| connection.host == gitlab.host),
                _ => false,
            })
    }

    /// The identity hosts of the configured forges.
    pub(super) fn hosts(&self) -> Vec<String> {
        self.config
            .iter()
            .flat_map(|config| {
                std::iter::once(config.host.clone())
                    .chain(self.gitlab_config().map(|g| g.host.clone()))
            })
            .collect()
    }

    pub(super) fn api(&self) -> Gh<&Api> {
        self.api
            .as_ref()
            .ok_or_else(|| GhError::Failed("sync is not configured".into()))
    }

    pub(super) fn config(&self) -> Gh<&SyncConfig> {
        self.config
            .as_ref()
            .ok_or_else(|| GhError::Failed("sync is not configured".into()))
    }
}

/// A private regular file's text.
fn read_private(path: &FsPath) -> Result<String> {
    use std::io::Read;
    let bad = |why: &str| HubError::Invalid(format!("credentials file {why}"));
    let meta = std::fs::metadata(path).map_err(|_| bad("cannot be read"))?;
    if !meta.is_file() {
        return Err(bad("must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(bad("must not be accessible by group or others"));
        }
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(MAX_CREDENTIAL_FILE_BYTES + 1)
                .read_to_string(&mut text)
        })
        .map_err(|_| bad("cannot be read"))?;
    if text.len() as u64 > MAX_CREDENTIAL_FILE_BYTES {
        return Err(bad("is too large"));
    }
    Ok(text)
}

/// Writes `bytes` to `path` with mode 0600: a private temp file renamed into place.
fn write_private(path: &FsPath, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".tmp-{}", std::process::id()));
    let temp = PathBuf::from(temp);
    let _ = std::fs::remove_file(&temp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&temp)?.write_all(bytes)?;
    std::fs::rename(&temp, path)?;
    Ok(())
}

async fn db<T: Send + 'static>(
    state: &HubState,
    work: impl FnOnce(&dyn Store) -> Result<T> + Send + 'static,
) -> Result<T> {
    let store = state.store.clone();
    blocking(state, move || work(&*store)).await
}

/// No one has signed in through a forge yet. People made on this computer with `agentscm hub
/// local-token` do not count, so they leave the Hub's first-run setup available.
fn no_forge_people(store: &dyn Store) -> Result<bool> {
    Ok(store
        .list_users()?
        .iter()
        .all(|user| user.identity.host == super::store::LOCAL_HOST))
}

pub(super) fn gh_to_hub(error: GhError) -> HubError {
    forge_to_hub("GitHub", error)
}

fn forge_to_hub(who: &str, error: GhError) -> HubError {
    match error {
        GhError::Auth(detail) | GhError::Failed(detail) | GhError::TooLarge(detail) => {
            HubError::Unavailable(format!("{who}: {detail}"))
        }
        GhError::Limited(_) => HubError::Unavailable(format!("{who}: rate limited")),
    }
}

/// The provider's name for operator-facing text.
pub(super) fn who(conn: &Connection) -> &'static str {
    if conn.provider == "gitlab" {
        "GitLab"
    } else {
        "GitHub"
    }
}

// ---- startup ----

/// Loads app credentials for the stored connections and makes sure the PAT, if
/// one is configured, has its connection.
pub async fn start(state: &HubState) -> Result<()> {
    let sync = &state.sync;
    let Some(config) = &sync.config else {
        return Ok(());
    };
    for conn in db(state, |store| store.connections()).await? {
        if conn.kind == "app"
            && let Err(error) = sync.load_app(&conn.id)
        {
            crate::hub::error_envelope::log_internal(&format!(
                "hub: credentials of GitHub connection {} unavailable: {error}",
                conn.id
            ));
        }
    }
    if let Some(pat) = &config.pat {
        let user = sync.api().map_err(gh_to_hub)?.user(&pat.token).await;
        ensure_pat(state, "github", &config.host, "GitHub", "PAT", user).await?;
    }
    if let (Some(gitlab), Some(api)) = (&config.gitlab, &sync.gitlab)
        && let Some(token) = &gitlab.token
    {
        let user = api.user(&token.token).await;
        ensure_pat(state, "gitlab", &gitlab.host, "GitLab", "token", user).await?;
    }
    Ok(())
}

/// Makes sure the provider's token has its `pat` connection, labelled for the account it acts as.
async fn ensure_pat(
    state: &HubState,
    provider: &str,
    host: &str,
    who: &str,
    what: &str,
    user: Gh<(i64, String)>,
) -> Result<()> {
    let login = match user {
        Ok((_, login)) => login,
        Err(GhError::Auth(detail)) => {
            return Err(HubError::Invalid(format!(
                "{who} refused the {what} ({detail})"
            )));
        }
        // A blip at startup must not keep the hub down; a restart will create the connection.
        Err(error) => {
            crate::hub::error_envelope::log_internal(&format!(
                "hub: {who} {what} not checked: {}",
                forge_to_hub(who, error)
            ));
            return Ok(());
        }
    };
    let host = host.to_owned();
    let existing = db(state, {
        let host = host.clone();
        move |store| store.pat_connection(&host)
    })
    .await?;
    match existing {
        Some(conn)
            if !conn
                .acts_as
                .as_deref()
                .is_some_and(|recorded| recorded.eq_ignore_ascii_case(&login)) =>
        {
            return Err(HubError::Invalid(format!(
                "the {who} {what} now acts as {login}, but connection {} is labelled for another \
                 account; its label would be wrong. Use the original token",
                conn.id
            )));
        }
        Some(_) => {}
        None => {
            let new = NewConnection {
                id: new_connection_id()?,
                provider: provider.into(),
                host,
                kind: "pat".into(),
                app_id: None,
                app_slug: None,
                acts_as: Some(login),
            };
            db(state, move |store| store.insert_connection(&new, "system")).await?;
        }
    }
    Ok(())
}

/// Polls forever, one round every `seconds`; errors go to stderr.
pub async fn poll_loop(state: HubState, seconds: u64) {
    loop {
        if let Err(error) = poll_once(&state).await {
            crate::hub::error_envelope::log_internal(&error);
        }
        tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
    }
}

// ---- polling ----

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PollReport {
    pub connection: String,
    pub repository: String,
    /// Open pull requests read.
    pub pull_requests: usize,
    /// Observations that changed.
    pub changed: usize,
    pub branches: usize,
    /// The open pull request list was unchanged (304); nothing was written for it.
    pub not_modified: bool,
    /// Null, or caps that cut the view short: `{"pull_requests": <pages unread>}`.
    pub truncated: Value,
}

impl PollReport {
    pub fn to_json(&self) -> Value {
        json!({"connection": self.connection, "repository": self.repository,
            "pull_requests": self.pull_requests, "changed": self.changed,
            "branches": self.branches, "not_modified": self.not_modified,
            "truncated": self.truncated})
    }
}

/// A repository discovery saw that another connection holds. Discovery never moves it.
#[derive(Serialize)]
struct HeldElsewhere {
    repository: String,
    held_by: String,
}

/// One round: every connection whose `next_poll_at` has passed.
pub async fn poll_once(state: &HubState) -> Result<Vec<PollReport>> {
    Ok(poll(state, None).await?.0)
}

/// Discovery and a poll of one connection now, ignoring its `next_poll_at`.
pub async fn refresh(state: &HubState, connection: &str) -> Result<Vec<PollReport>> {
    Ok(poll(state, Some(connection)).await?.0)
}

async fn poll(
    state: &HubState,
    only: Option<&str>,
) -> Result<(Vec<PollReport>, Vec<HeldElsewhere>)> {
    let (mut reports, mut held) = (Vec::new(), Vec::new());
    if state.sync.config.is_none() {
        for conn in db(state, |store| store.connections()).await? {
            catchup_connection_status(
                state,
                &conn,
                super::catchup::CatchupCoverageState::Unavailable,
            )
            .await?;
        }
        return Ok((reports, held));
    }
    for mut conn in db(state, |store| store.connections()).await? {
        let due = match only {
            Some(id) => conn.id == id,
            None => conn.next_poll_at <= unix_now(),
        };
        if due {
            reports.extend(poll_connection(state, &mut conn, &mut held).await?);
        }
    }
    let before = now_ms() - TOMBSTONE_KEEP_MS;
    db(state, move |store| store.prune_tombstones(before)).await?;
    Ok((reports, held))
}

/// What to do after a failed call. Returns true when the connection should stop for now.
pub(super) async fn failed(
    state: &HubState,
    conn: &Connection,
    _what: &str,
    error: GhError,
) -> Result<bool> {
    match error {
        GhError::Auth(detail) => {
            lock(&state.sync.installs).clear();
            let (id, why) = (conn.id.clone(), detail);
            db(state, move |store| {
                store.set_connection_status(&id, "auth_failed", Some(&why))?;
                // A credential that failed will fail again next round; a refresh still retries at once.
                store.set_next_poll(&id, unix_now() + AUTH_FAILED_BACKOFF_SECONDS)
            })
            .await?;
            Ok(true)
        }
        GhError::Limited(until) => {
            let id = conn.id.clone();
            db(state, move |store| store.set_next_poll(&id, until)).await?;
            Ok(true)
        }
        GhError::Failed(detail) | GhError::TooLarge(detail) => {
            crate::hub::error_envelope::log_internal(&detail);
            Ok(false)
        }
    }
}

async fn mark_enabled(state: &HubState, conn: &Connection) -> Result<()> {
    if conn.status != "enabled" {
        let (id, recovered) = (conn.id.clone(), conn.status == "auth_failed");
        db(state, move |store| {
            store.set_connection_status(&id, "enabled", None)?;
            // A credential that works again ends its backoff.
            if recovered {
                store.set_next_poll(&id, 0)?;
            }
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// The repositories of `conn` the embedder has the Hub read (all of them without one), and whether
/// the stored list was cut at its limit, so some repositories were not considered at all.
async fn active_repositories(
    state: &HubState,
    conn: &Connection,
) -> Result<(Vec<ConnectedRepository>, bool)> {
    let id = conn.id.clone();
    let repos = db(state, move |store| store.repositories(&id)).await?;
    let cut = i64::try_from(repos.len()).unwrap_or(i64::MAX) >= super::store::LIST_LIMIT;
    let Some(credentials) = state.sync.credentials.clone() else {
        return Ok((repos, cut));
    };
    let conn = conn.clone();
    let active = blocking(state, move || {
        Ok(repos
            .into_iter()
            .filter(|repo| credentials.active(&conn, repo))
            .collect())
    })
    .await?;
    Ok((active, cut))
}

// Discovery can fail before a repository token/read is attempted. Its last successful
// observation must not continue to advertise a healthy forge source after that failure.
async fn catchup_connection_status(
    state: &HubState,
    conn: &Connection,
    coverage: super::catchup::CatchupCoverageState,
) -> Result<()> {
    // Every repository, active or not: one no longer read must not keep advertising a complete source.
    let id = conn.id.clone();
    for repo in db(state, move |store| store.repositories(&id)).await? {
        let _guard = state.sync.lock_repo(&repo.id).await;
        if coverage == super::catchup::CatchupCoverageState::Unavailable {
            provider_health(state, conn, &repo, "unavailable", None).await?;
            planned_issue_health(state, conn, &repo).await?;
        }
        super::catchup_sync::source_status(
            state,
            conn,
            &repo,
            super::catchup_sync::forge_status(coverage, unix_now(), 0, 0, None),
        )
        .await
        .map_err(|_| HubError::Unavailable("could not record catch-up source status".into()))?;
    }
    Ok(())
}

/// Adds to `held` each repository discovery found under another connection.
async fn poll_connection(
    state: &HubState,
    conn: &mut Connection,
    held: &mut Vec<HeldElsewhere>,
) -> Result<Vec<PollReport>> {
    catchup_connection_status(
        state,
        conn,
        super::catchup::CatchupCoverageState::Incomplete,
    )
    .await?;
    let mut reports = Vec::new();
    let mut marked = false;
    let found = match conn.kind.as_str() {
        "app" => Some(poll_app(state, conn).await.map(|found| (0, found))),
        _ => match followed_namespace(state, conn).await? {
            Some(namespace) => Some(follow_namespace(state, conn, namespace).await),
            None => None,
        },
    };
    if let Some(found) = found {
        match found {
            Ok((unread, found)) => {
                held.extend(found);
                mark_enabled(state, conn).await?;
                marked = true;
                // A connection-level report: the namespace listing passed its page cap.
                if unread > 0 {
                    reports.push(PollReport {
                        connection: conn.id.clone(),
                        truncated: json!({"namespace_projects": unread}),
                        ..PollReport::default()
                    });
                }
            }
            Err(error) => {
                // A credential or rate-limit failure stops the round, as does any failed app
                // discovery. A namespace listing that only failed (a wrong or forbidden group)
                // still polls the repositories already connected.
                let stop = failed(state, conn, "installations", error).await? || conn.kind == "app";
                if stop {
                    catchup_connection_status(
                        state,
                        conn,
                        super::catchup::CatchupCoverageState::Unavailable,
                    )
                    .await?;
                    return Ok(reports);
                }
            }
        }
    }
    let (mut repos, cut) = active_repositories(state, conn).await?;
    if cut {
        // Repositories past the stored list's limit are not polled this round; say so.
        reports.push(PollReport {
            connection: conn.id.clone(),
            truncated: json!({"repositories": super::store::LIST_LIMIT}),
            ..PollReport::default()
        });
    }
    // Start somewhere else each round, so a limit or a slow repository does not starve the rest.
    if !repos.is_empty() {
        let start = state.sync.round.fetch_add(1, Ordering::Relaxed) % repos.len();
        repos.rotate_left(start);
    }
    for mut repo in repos {
        let synced = match follow_rename(state, conn, &mut repo).await {
            Ok(()) => sync_repo(state, conn, &repo).await,
            Err(error) => Err(error),
        };
        match synced {
            Ok(report) => {
                if !marked {
                    mark_enabled(state, conn).await?;
                    marked = true;
                }
                reports.push(report);
            }
            Err(error) => {
                if failed(state, conn, &repo.full_name, error).await? {
                    break;
                }
            }
        }
    }
    Ok(reports)
}

/// GitLab keeps a project's id across a rename or a transfer to another group, so each poll reads the project
/// by id and records a new path (`repository_renamed`). GitHub apps re-list their repositories in discovery.
/// A project the credential no longer reaches is left as it is.
async fn follow_rename(
    state: &HubState,
    conn: &Connection,
    repo: &mut ConnectedRepository,
) -> Gh<()> {
    if conn.provider != "gitlab" {
        return Ok(());
    }
    let token = state.sync.token(conn, None).await?;
    let api = state.sync.forge(conn)?;
    let Some(info) = api.repo(&token, &repo.repository_id.to_string()).await? else {
        return Ok(());
    };
    if info.repository_id != repo.repository_id || info.full_name == repo.full_name {
        return Ok(());
    }
    let (id, host) = (conn.id.clone(), conn.host.clone());
    *repo = db(state, move |store| {
        store.upsert_repository(
            &id,
            &host,
            info.repository_id,
            &info.full_name,
            info.node_id.as_deref(),
            None,
        )
    })
    .await?;
    Ok(())
}

/// Refresh the bot identity before this poll can reconcile any repository.
async fn poll_app(state: &HubState, conn: &mut Connection) -> Gh<Vec<HeldElsewhere>> {
    let jwt = state.sync.jwt(conn).await?;
    let app = state.sync.api()?.authenticated_app(&jwt).await?;
    let app_id = app["id"]
        .as_i64()
        .filter(|id| *id > 0 && Some(*id) == conn.app_id)
        .ok_or_else(|| GhError::Failed("authenticated App ID does not match connection".into()))?;
    let slug = app["slug"]
        .as_str()
        .filter(|slug| simple(slug, b"-_", 255))
        .ok_or_else(|| GhError::Failed("authenticated App slug is missing or invalid".into()))?;
    let (id, previous, observed) = (conn.id.clone(), conn.app_slug.clone(), slug.to_owned());
    let current = db(state, move |store| {
        store.refresh_connection_app_slug(&id, app_id, previous.as_deref(), &observed)
    })
    .await?;
    if !current {
        return Err(GhError::Failed(
            "App identity changed during discovery".into(),
        ));
    }
    conn.app_slug = Some(slug.to_owned());
    discover(state, conn, &jwt).await
}

/// Connects every repository the app's installations can see; returns those another connection holds.
async fn discover(state: &HubState, conn: &Connection, jwt: &str) -> Gh<Vec<HeldElsewhere>> {
    let sync = &state.sync;
    let api = sync.api()?;
    let mut held = Vec::new();
    for (installation, _) in api.installations(jwt).await? {
        let token = sync.token(conn, Some(installation)).await?;
        let repos = api.installation_repos(&token).await?;
        held.extend(connect_all(state, conn, repos, Some(installation)).await?);
    }
    Ok(held)
}

/// Upserts each repository under `conn`. One another connection already holds stays with it
/// and is returned.
async fn connect_all(
    state: &HubState,
    conn: &Connection,
    repos: Vec<RepoInfo>,
    installation: Option<i64>,
) -> Result<Vec<HeldElsewhere>> {
    let (id, host) = (conn.id.clone(), conn.host.clone());
    db(state, move |store| {
        let mut held = Vec::new();
        for repo in repos {
            let row = store.upsert_repository(
                &id,
                &host,
                repo.repository_id,
                &repo.full_name,
                repo.node_id.as_deref(),
                installation,
            )?;
            if row.connection != id {
                held.push(HeldElsewhere {
                    repository: row.full_name,
                    held_by: row.connection,
                });
            }
        }
        Ok(held)
    })
    .await
}

/// The GitLab namespace the embedder has this connection follow, if any.
async fn followed_namespace(
    state: &HubState,
    conn: &Connection,
) -> Result<Option<gitlab::Namespace>> {
    let Some(credentials) = state.sync.credentials.clone() else {
        return Ok(None);
    };
    if conn.provider != "gitlab" {
        return Ok(None);
    }
    let conn = conn.clone();
    blocking(state, move || Ok(credentials.namespace(&conn))).await
}

/// Connects every project of `namespace`, as [`discover`] does an installation's
/// repositories; returns the listing's pages left unread past its cap and the projects another
/// connection holds. Detaches nothing.
async fn follow_namespace(
    state: &HubState,
    conn: &Connection,
    namespace: gitlab::Namespace,
) -> Gh<(u32, Vec<HeldElsewhere>)> {
    let (gitlab::Namespace::Group(id) | gitlab::Namespace::User(id)) = namespace;
    let (Ok(ForgeApi::Gitlab(api)), true) = (state.sync.forge(conn), id > 0) else {
        return Err(GhError::Failed(
            "a followed namespace needs a GitLab connection and a positive id".into(),
        ));
    };
    let token = state.sync.token(conn, None).await?;
    let (projects, unread) = api.namespace_projects(&token, namespace).await?;
    Ok((unread, connect_all(state, conn, projects, None).await?))
}

/// Stored pull request observations by number.
async fn stored_pulls(state: &HubState, repo: &ConnectedRepository) -> Gh<BTreeMap<i64, Value>> {
    let id = repo.id.clone();
    let rows = db(state, move |store| store.observations(&id, "pull_request")).await?;
    Ok(rows
        .iter()
        .filter_map(|row| Some((row.key.parse().ok()?, serde_json::from_str(&row.data).ok()?)))
        .collect())
}

/// A repository-level 401 or 403 says nothing about the connection's credential, so for an
/// app the repository is skipped this round and its installation token is dropped.
fn repo_level(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    error: GhError,
) -> GhError {
    match error {
        GhError::Auth(detail) if conn.kind == "app" => {
            if let Some(installation) = repo.installation_id {
                lock(&state.sync.installs).remove(&installation);
            }
            GhError::Failed(format!("{detail} on the repository"))
        }
        other => other,
    }
}

/// A transfer moved `repo` to another connection while this job waited for its lock, so
/// `conn` must not read or post for it.
pub(super) async fn moved_away(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
) -> Result<bool> {
    let id = repo.id.clone();
    let row = db(state, move |store| store.repository_row(&id)).await?;
    Ok(row.is_none_or(|row| row.connection != conn.id))
}

async fn sync_repo(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
) -> Gh<PollReport> {
    let sync = &state.sync;
    let _permit = sync
        .jobs
        .acquire()
        .await
        .map_err(|_| GhError::Failed("shutting down".into()))?;
    let _guard = sync.lock_repo(&repo.id).await;
    if moved_away(state, conn, repo).await? {
        return Ok(PollReport {
            connection: conn.id.clone(),
            repository: repo.full_name.clone(),
            ..PollReport::default()
        });
    }
    // Token acquisition and API setup are part of the attempted source read.
    super::catchup_sync::begin(state, conn, repo).await?;
    planned_issue_health(state, conn, repo).await?;
    let result = async {
        // A failure to get a token is the connection's credential failing.
        let token = sync.token(conn, repo.installation_id).await?;
        read_repo(state, conn, repo, &token)
            .await
            .map_err(|error| repo_level(state, conn, repo, error))
    }
    .await;
    if result.is_err() {
        provider_health(state, conn, repo, "unavailable", None).await?;
        super::catchup_sync::unavailable(state, conn, repo).await?;
    }
    result
}

async fn read_repo(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
) -> Gh<PollReport> {
    let sync = &state.sync;
    let (api, config) = (sync.forge(conn)?, sync.config()?);
    // Independent planning advice: failure here never suppresses the coordination poll.
    // Marking unknown before the attempt also covers cancellation and token failures.
    if conn.provider == "github" {
        let stamp = observation_stamp(state, &repo.id).await?;
        if let Ok(Ok(page)) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            api.open_issues(token, repo),
        )
        .await
            && let Ok(snapshot) =
                super::planned_issues::PlannedIssueSnapshot::from_github(conn, repo, stamp, page)
        {
            let id = repo.id.clone();
            let data = serde_json::to_string(&snapshot)
                .map_err(|_| GhError::Failed("could not encode planned issue snapshot".into()))?;
            db(state, move |store| {
                store.observe(
                    &id,
                    super::planned_issues::OBSERVATION_KIND,
                    super::planned_issues::OBSERVATION_KEY,
                    &data,
                    stamp,
                )?;
                Ok(())
            })
            .await?;
        }
    }
    let mut report = PollReport {
        connection: conn.id.clone(),
        repository: repo.full_name.clone(),
        truncated: Value::Null,
        ..PollReport::default()
    };
    let mut cut = serde_json::Map::new();
    // Rereading disappeared open proposals may ingest merges before the recent
    // closed-proposal pass; the caller's `begin`, under the same repository lock,
    // already published that uncertainty.

    // Pull requests.
    let started = observation_stamp(state, &repo.id).await?;
    let stored = stored_pulls(state, repo).await?;
    match api
        .open_pulls(token, repo, repo.pulls_etag.as_deref())
        .await?
    {
        None => {
            report.not_modified = true;
            // The pull side is as the last poll left it; branches are recomputed below.
            if let Some(Value::Object(old)) = lock(&sync.truncated).get(&repo.id) {
                cut.extend(
                    old.iter()
                        .filter(|(key, _)| *key != "branches")
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
            }
        }
        Some(paged) => {
            let mut seen = BTreeSet::new();
            for item in &paged.items {
                let Some(number) = item["number"].as_i64() else {
                    continue;
                };
                seen.insert(number);
                if observe_pull(state, conn, repo, token, item, stored.get(&number), started)
                    .await?
                {
                    report.changed += 1;
                }
            }
            report.pull_requests = paged.items.len();
            let gone: Vec<i64> = stored
                .keys()
                .filter(|n| !seen.contains(n))
                .copied()
                .collect();
            let deferred = gone.len().saturating_sub(MAX_REREADS);
            for number in gone.into_iter().take(MAX_REREADS) {
                if reread_pull(state, conn, repo, token, number, &stored).await? {
                    report.changed += 1;
                }
            }
            if paged.unread > 0 {
                cut.insert("pull_requests".into(), json!(paged.unread));
            }
            if deferred > 0 {
                cut.insert("rereads_deferred".into(), json!(deferred));
            }
            // Page 1's ETag says nothing about later pages, so only a complete single page is cached.
            let etag = paged
                .etag
                .filter(|_| paged.pages == 1 && paged.unread == 0 && deferred == 0);
            let id = repo.id.clone();
            db(state, move |store| {
                store.set_pulls_etag(&id, etag.as_deref())
            })
            .await?;
        }
    }

    // Branches.
    let (count, capped) = sync_branches(state, conn, repo, token, config.activity_days).await?;
    report.branches = count;
    if capped {
        cut.insert("branches".into(), json!(MAX_RECENT_BRANCHES));
    }
    report.truncated = if cut.is_empty() {
        Value::Null
    } else {
        Value::Object(cut)
    };
    lock(&sync.truncated).insert(repo.id.clone(), report.truncated.clone());

    // Catch-up reads cannot turn a failed source into an empty successful recap.
    // Keep the existing coordination poll useful when this optional read fails.
    if let Err(error) =
        super::catchup_sync::reconcile(state, conn, repo, token, config.activity_days).await
    {
        if matches!(error, GhError::Auth(_) | GhError::Limited(_)) {
            return Err(error);
        }
        crate::hub::error_envelope::log_internal(&error);
    }

    if conn.outbound {
        outbound_repo(state, conn, repo, token).await?;
    }
    #[cfg(unix)]
    {
        let validation =
            super::validation_summary::reconcile_repo(state, conn, repo, token, None).await;
        let native = super::forge_check::reconcile_repo(state, conn, repo, token, None).await;
        validation?;
        native?;
    }
    super::external_runs::reconcile_repo(state, conn, repo, token).await?;
    reconcile_provider_context(state, conn, repo, token).await?;
    if sync.skill_read_due(&repo.id) {
        super::skills::sync_adoption(state, api, repo, token).await;
    }
    let read = poll_issue_closures(state, conn, repo, token).await;
    release_settled_holds(state, conn, repo, read.clone()).await;
    complete_merged_work(state, conn, repo, read).await;
    Ok(report)
}

/// Completes Work whose pull request this Hub observed merge, or whose issue closed as completed
/// (`read`: the closures read this poll), then abandons Work quiet for a week, when no live
/// session holds it, then asks an idle session of its owner about quiet Work that shipped. A
/// failure never fails the poll.
async fn complete_merged_work(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    read: BTreeSet<u64>,
) {
    let (provider, repo, now) = (
        conn.provider.clone(),
        repo.clone(),
        super::store::unix_now(),
    );
    let onboarding = state.onboarding.clone();
    let done = db(state, move |store| {
        super::merged_holds::complete_merged(store, &provider, &repo, &read, now)?;
        super::merged_holds::lapse_quiet(store, &provider, &repo, &read, now)?;
        // The owner's top-level sessions in this repository whose turn finished asking nothing;
        // with none, the newest one this Hub has seen that is not waiting on its person, which
        // takes it at its next prompt.
        let idle = |owner: &super::store::User| {
            let finished = onboarding.waiting().finished(
                &super::store::Principal {
                    token_id: String::new(),
                    name: String::new(),
                    repository: repo.full_name.clone(),
                    repository_id: Some(repo.repository_id),
                    expires_at: i64::MAX,
                    read_only: true,
                    owner: owner.clone(),
                },
                now,
            );
            if !finished.is_empty() {
                return finished;
            }
            super::agent_messages::latest_top_level(store, &owner.id, repo.repository_id, now)
                .unwrap_or_default()
                .into_iter()
                .find(|(token, session)| {
                    !onboarding
                        .waiting()
                        .asks_person(&owner.id, token, session, now)
                })
                .into_iter()
                .collect()
        };
        super::merged_holds::settle_shipped(store, &provider, &repo, idle, now)
    })
    .await;
    if let Err(error) = done {
        crate::hub::error_envelope::log_internal(&error);
    }
}

/// Most source issues read per poll of one repository.
// ponytail: a fixed 50 per poll in issue-number order, continuing after the last issue read
// (a stored cursor, wrapping), so no issue starves the rest; upgrade: a webhook per issue.
const ISSUE_CLOSURE_POLL_LIMIT: usize = 50;

/// The issues to read this poll: those after `cursor` first, then the earlier ones, at most
/// `ISSUE_CLOSURE_POLL_LIMIT`, so open issues cannot hold the budget forever.
fn closure_poll_order(issues: BTreeSet<u64>, cursor: u64) -> Vec<u64> {
    let (later, earlier): (Vec<u64>, Vec<u64>) = issues.into_iter().partition(|n| *n > cursor);
    later
        .into_iter()
        .chain(earlier)
        .take(ISSUE_CLOSURE_POLL_LIMIT)
        .collect()
}

/// Store how the source issue of each unfinished Work stands that merged, or that has no pull
/// request and nobody on it, so a hold or Work that outlived its work can be named. A fully
/// recorded close by a pull request is stable and is not read again. A failed read keeps the
/// previous observation and never fails the poll; a rate limit or credential failure ends this
/// poll's reads.
/// Returns the issue numbers it read and stored this poll: only those closures are fresh enough
/// for the release step.
// ponytail: this polls; an `issues` webhook could refresh a closure sooner than the next poll.
async fn poll_issue_closures(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
) -> BTreeSet<u64> {
    use super::merged_holds::{OBSERVATION_KIND, observation_key};
    // GitLab closure facts stay unknown, so a GitLab Work is never settled.
    let mut read = BTreeSet::new();
    if conn.provider != "github" {
        return read;
    }
    let Some(api) = state.sync.api.as_ref() else {
        return read;
    };
    let (store_repo, now) = (repo.clone(), super::store::unix_now());
    let cursor_key = format!("merged_poll_cursor:repo:{}", repo.repository_id);
    let key = cursor_key.clone();
    let Ok((found, claimed, releasing, cursor)) = db(state, move |store| {
        let found = super::merged_holds::repository_facts_where(
            store,
            "github",
            &store_repo,
            now,
            |item| {
                super::merged_holds::source_issue(
                    item,
                    "github",
                    &store_repo.full_name,
                    store_repo.repository_id,
                )
                .or_else(|| super::merged_holds::title_issue(item, &store_repo.full_name, now))
                .is_some()
            },
        )?;
        let claimed: BTreeSet<String> = found
            .work
            .iter()
            .filter(|(item, _)| {
                store
                    .merge_prompt_claimed(&item.id, "policy_release")
                    .unwrap_or(false)
            })
            .map(|(item, _)| item.id.clone())
            .collect();
        let releasing = super::merged_holds::merged_release_enabled(
            store,
            &store_repo.host,
            store_repo.repository_id,
        );
        let cursor = store
            .get_setting(&key)?
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        Ok((found, claimed, releasing, cursor))
    })
    .await
    else {
        return read;
    };
    let mut issues = BTreeSet::new();
    for (item, facts) in &found.work {
        // With automatic release on, a Work that still holds is read again each poll, so an
        // issue reopened after it closed is seen before the hold is released. One that holds
        // nothing, or whose one release is spent, has nothing left to release.
        // A close that would complete the Work is read again first, since it completes only on a
        // closure read this poll.
        let stable = (!releasing || facts.unreserved || claimed.contains(&item.id))
            && facts.closure.is_some_and(|c| c.recorded_pull_close())
            && super::merged_holds::closed_issue(item, facts).is_none();
        if let (Some(issue), false) = (facts.issue, stable)
            && super::merged_holds::reads_closure(item, facts, now)
        {
            issues.insert(issue);
        }
    }
    let mut failed = 0;
    let mut last = None;
    for issue in closure_poll_order(issues, cursor) {
        let closure = match api.issue_closure(token, &repo.full_name, issue).await {
            Ok(closure) => closure,
            Err(GhError::Limited(_) | GhError::Auth(_)) => break,
            Err(_) => {
                failed += 1;
                last = Some(issue);
                continue;
            }
        };
        last = Some(issue);
        let (Ok(data), Ok(stamp)) = (
            serde_json::to_string(&closure),
            observation_stamp(state, &repo.id).await,
        ) else {
            continue;
        };
        let id = repo.id.clone();
        let stored = db(state, move |store| {
            store.observe(&id, OBSERVATION_KIND, &observation_key(issue), &data, stamp)
        })
        .await;
        match stored {
            Ok(_) => {
                read.insert(issue);
            }
            Err(error) => crate::hub::error_envelope::log_internal(&error),
        }
    }
    if failed > 0 {
        crate::hub::error_envelope::log_internal(&format!(
            "hub: {failed} issue closure read(s) failed for repository {}; their earlier observations stay",
            repo.id
        ));
    }
    if let Some(last) = last {
        let _ = db(state, move |store| {
            store.set_setting(&cursor_key, &last.to_string(), "hub")
        })
        .await;
    }
    read
}

/// For a repository that opted in, releases the hold of Work whose merged pull request closed
/// its source issue as completed, from the closures read and stored this poll (`read`). A failure
/// never fails the poll.
async fn release_settled_holds(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    read: BTreeSet<u64>,
) {
    if conn.provider != "github" {
        return;
    }
    let (repo, now) = (repo.clone(), super::store::unix_now());
    let done = db(state, move |store| {
        super::merged_holds::release_settled(store, "github", &repo, &read, now)
    })
    .await;
    if let Err(error) = done {
        crate::hub::error_envelope::log_internal(&error);
    }
}

/// Invalidate current planning coverage before a read while retaining its earlier fact time.
/// Callers hold the repository sync lock. This never acknowledges Catch up.
async fn planned_issue_health(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
) -> Result<()> {
    let stamp = observation_stamp(state, &repo.id)
        .await
        .map_err(gh_to_hub)?;
    let (conn, repo) = (conn.clone(), repo.clone());
    db(state, move |store| {
        use super::planned_issues::{OBSERVATION_KEY, OBSERVATION_KIND, PlannedIssueSnapshot};
        let previous = store.observation(&repo.id, OBSERVATION_KIND, OBSERVATION_KEY)?;
        let previous = previous.and_then(|row| serde_json::from_str(&row.data).ok());
        let snapshot = PlannedIssueSnapshot::unavailable(&conn, &repo, stamp, previous);
        let data = serde_json::to_string(&snapshot)
            .map_err(|_| HubError::Unavailable("could not encode planned issue snapshot".into()))?;
        store.observe(&repo.id, OBSERVATION_KIND, OBSERVATION_KEY, &data, stamp)?;
        Ok(())
    })
    .await
}

/// Provider health is retained separately so a failed repository/discovery read hides
/// earlier evidence without erasing its provenance. Callers hold the repository sync
/// lock; both discovery failure and repository reconciliation use that same lock.
/// This never acknowledges Catch up.
async fn provider_health(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    availability: &str,
    permissions: Option<&Value>,
) -> Result<()> {
    if conn.provider != "github" || conn.kind != "app" {
        return Ok(());
    }
    let stamp = observation_stamp(state, &repo.id)
        .await
        .map_err(gh_to_hub)?;
    let id = repo.id.clone();
    let availability = availability.to_owned();
    let permissions = permissions.cloned();
    db(state, move |store| {
        let previous = store.observation(&id, "provider_context", "_health")?;
        let previous_data = previous
            .as_ref()
            .and_then(|row| serde_json::from_str::<Value>(&row.data).ok());
        // Preserve the failure floor across recovery and process restarts. Legacy
        // unavailable rows already identify a known failure at their stored timestamp.
        // Malformed floors fail closed by invalidating through that observation too.
        let old_floor = previous_data
            .as_ref()
            .and_then(|value| value["invalidated_through"].as_i64())
            .filter(|floor| *floor >= 0)
            .unwrap_or_else(|| {
                let legacy_or_malformed = previous_data.as_ref().is_none_or(|value| {
                    value["availability"] != "available"
                        || value.get("invalidated_through").is_some()
                });
                previous
                    .as_ref()
                    .filter(|_| legacy_or_malformed)
                    .map_or(0, |row| row.observed_at)
            });
        let previous_unavailable = previous_data
            .as_ref()
            .is_some_and(|value| value["availability"] == "unavailable");
        // While unavailable, the reader hides every row. Its observation timestamp
        // still advances without changing serialized contents or appending an event.
        // On recovery, include that latest persisted failure timestamp so a peer
        // collected between consecutive failures cannot reappear as current evidence.
        let invalidated_through = if availability == "available" {
            if previous_unavailable {
                old_floor.max(previous.as_ref().map_or(0, |row| row.observed_at))
            } else {
                old_floor
            }
        } else if previous_unavailable {
            old_floor
        } else {
            old_floor.max(stamp)
        };
        // Unavailable health never makes prior confirmed grant contents fresh.
        let permissions = permissions.or_else(|| {
            previous_data
                .as_ref()
                .and_then(|value| value.get("permissions").cloned())
                .filter(|value| value["availability"] == "observed")
        });
        let data = json!({"availability": availability, "permissions": permissions,
            "invalidated_through": invalidated_through})
        .to_string();
        store.observe(&id, "provider_context", "_health", &data, stamp)?;
        Ok(())
    })
    .await
}

/// Reuses the repository reconciliation lock and retained PR identities, including after
/// a PR-list 304. Two PRs per round rotate fairly. Identity rereads complete their
/// observation/notices before the separate five-second read-only collection deadline.
/// The context request path never spends provider credentials or fetches data.
async fn reconcile_provider_context(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
) -> Gh<()> {
    if conn.provider != "github" || conn.kind != "app" {
        return Ok(());
    }
    let pulls = stored_pulls(state, repo).await?;
    let after = lock(&state.sync.provider_cursors)
        .get(&repo.id)
        .copied()
        .unwrap_or(0);
    let open: Vec<_> = pulls
        .iter()
        .filter(|(_, pr)| pr["state"] == "open")
        .collect();
    let selected: Vec<_> = open
        .iter()
        .filter(|(number, _)| **number > after)
        .chain(open.iter().filter(|(number, _)| **number <= after))
        .take(2)
        .collect();
    let mut permissions = None;
    let mut grants_confirmed = false;
    let mut health_failed = false;
    for (number, pr) in selected {
        // This path stores observations, invalidates caches and sends notices. Await
        // all of it: dropping it at the collection deadline can lose those side effects.
        // Provider HTTP calls already have their own client deadline.
        let reread = reread_pull(state, conn, repo, token, **number, &pulls).await;
        let stamp = observation_stamp(state, &repo.id).await?;
        let (id, key) = (repo.id.clone(), number.to_string());
        let current = db(state, move |store| {
            store.observation(&id, "pull_request", &key)
        })
        .await?;
        let Some(current) = current else {
            lock(&state.sync.provider_cursors).insert(repo.id.clone(), **number);
            continue;
        };
        let current = serde_json::from_str::<Value>(&current.data).ok();
        let mut snapshot = match reread {
            Err(error) => super::provider_context::unavailable_snapshot(
                repo,
                current.as_ref().unwrap_or(pr),
                stamp,
                super::provider_context::error_availability(&error),
            ),
            Ok(_) => match &current {
                None => {
                    super::provider_context::unavailable_snapshot(repo, pr, stamp, "unavailable")
                }
                Some(current) => match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    super::provider_context::collect(state, conn, repo, token, current, stamp),
                )
                .await
                {
                    Ok(Ok(snapshot)) => snapshot,
                    result => super::provider_context::unavailable_snapshot(
                        repo,
                        current,
                        stamp,
                        if result.is_err() {
                            "timed_out"
                        } else {
                            "unavailable"
                        },
                    ),
                },
            },
        };
        let inspection = snapshot["permissions"]["inspection"].as_str();
        if inspection == Some("confirmed") {
            grants_confirmed = true;
            permissions = snapshot.get("permissions").cloned();
        }
        health_failed |= inspection == Some("failed")
            || ["reviews", "check_runs", "commit_statuses"]
                .iter()
                .any(|kind| {
                    matches!(
                        snapshot[kind]["availability"].as_str(),
                        Some("authentication_failed" | "permission_denied" | "rate_limited")
                    )
                });
        // The row's timestamp advances on identical observations. Excluding it from the
        // value keeps an unchanged poll from manufacturing a new event every time.
        snapshot
            .as_object_mut()
            .expect("provider snapshot")
            .remove("observed_at");
        let (id, key, data) = (repo.id.clone(), number.to_string(), snapshot.to_string());
        db(state, move |store| {
            store.observe(&id, "provider_context", &key, &data, stamp)?;
            Ok(())
        })
        .await?;
        if let Some(current) = &current {
            super::skills::observe_open_pull(state, conn, repo, token, current).await;
        }
        lock(&state.sync.provider_cursors).insert(repo.id.clone(), **number);
    }
    // A generic failed PR read is already replaced above. Without a confirmed grant
    // observation or known authorization failure, leave health and its timestamp intact.
    if grants_confirmed || health_failed {
        provider_health(
            state,
            conn,
            repo,
            if health_failed {
                "unavailable"
            } else {
                "available"
            },
            permissions.as_ref(),
        )
        .await?;
    }
    Ok(())
}

/// Label names of a pull request, bounded: at most 32 of at most 100 bytes each.
fn labels(value: &Value) -> Value {
    let names: Vec<&str> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|label| label["name"].as_str())
        .filter(|name| name.len() <= 100 && !name.chars().any(char::is_control))
        .take(32)
        .collect();
    json!(names)
}

/// Observes a pull request from its API JSON; true when the observation changed.
async fn observe_pull(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    item: &Value,
    stored: Option<&Value>,
    started: i64,
) -> Gh<bool> {
    let Some(number) = item["number"].as_i64() else {
        return Ok(false);
    };
    let head_sha = item["head"]["sha"].as_str().unwrap_or_default();
    // Files are only read again when the head moved.
    let (files, truncated) = match stored {
        // On GitLab, empty and not truncated may be a diff not generated yet: read it again.
        Some(old)
            if old["head_sha"] == head_sha
                && (conn.provider != "gitlab"
                    || old["files_truncated"].as_bool().unwrap_or(false)
                    || old["files"].as_array().is_some_and(|f| !f.is_empty())) =>
        {
            (
                old["files"].clone(),
                old["files_truncated"].as_bool().unwrap_or(false),
            )
        }
        _ => {
            let (files, truncated) = state
                .sync
                .forge(conn)?
                .pull_files(token, repo, number)
                .await?;
            (json!(files), truncated)
        }
    };
    let data = json!({"number": number, "node_id": item["node_id"], "title": item["title"],
        "state": item["state"], "draft": item["draft"].as_bool().unwrap_or(false),
        "repository_id": repo.repository_id,
        "head_ref": item["head"]["ref"], "head_sha": head_sha, "base_ref": item["base"]["ref"],
        "base_sha": item["base"]["sha"], "head_repository_id": item["head"]["repo"]["id"],
        "labels": labels(&item["labels"]),
        "author": {"login": item["user"]["login"], "id": item["user"]["id"]},
        "html_url": item["html_url"],
        "files": files, "files_truncated": truncated});
    let (id, text) = (repo.id.clone(), data.to_string());
    let observed = db(state, move |store| {
        store.observe(&id, "pull_request", &number.to_string(), &text, started)
    })
    .await?;
    let Observed::Changed { .. } = observed else {
        return Ok(false);
    };
    state.sync.forget_pulls(&repo.id);
    notify_overlaps(state, conn, repo, &data).await?;
    Ok(true)
}

/// Re-reads one pull request: observed while open, forgotten once closed or gone.
async fn reread_pull(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    number: i64,
    stored: &BTreeMap<i64, Value>,
) -> Gh<bool> {
    let started = observation_stamp(state, &repo.id).await?;
    let pull = state.sync.forge(conn)?.pull(token, repo, number).await?;
    if let Some(pull) = pull.as_ref().filter(|pull| pull["state"] == "open") {
        return observe_pull(state, conn, repo, token, pull, stored.get(&number), started).await;
    }
    if let Some(pull) = pull.as_ref().filter(|pull| pull["merged"] == true) {
        if let Err(error) =
            super::catchup_sync::observe(state, conn, repo, token, number, pull).await
        {
            super::catchup_sync::unavailable(state, conn, repo).await?;
            crate::hub::error_envelope::log_internal(&error);
        }
        super::skills::observe_merge(state, conn, repo, token, pull).await;
    }
    let data = match &pull {
        None => json!({"number": number, "state": "gone", "merged": false}),
        Some(pull) => json!({"number": number, "node_id": pull["node_id"],
            "state": pull["state"], "merged": pull["merged"].as_bool().unwrap_or(false),
            "merge_commit_sha": pull["merge_commit_sha"], "head_sha": pull["head"]["sha"],
            "provider_number": pull["number"],
            "provider_base_repository_id": match conn.provider.as_str() {
                "github" => &pull["base"]["repo"]["id"],
                "gitlab" => &pull["target_project_id"],
                _ => &Value::Null,
            },
            "head_ref": pull["head"]["ref"], "html_url": pull["html_url"]}),
    }
    .to_string();
    let (id, key) = (repo.id.clone(), number.to_string());
    let forgotten = db(state, move |store| {
        let forgotten = store.forget(
            &id,
            "pull_request",
            &key,
            started,
            &data,
            "pull_request_closed",
        )?;
        // Evidence follows the owning PR's lifecycle; normal tombstone pruning
        // removes the retained value after closure instead of accumulating it.
        store.forget(
            &id,
            "provider_context",
            &key,
            started,
            &json!({"number": number, "availability": "closed_or_gone"}).to_string(),
            "provider_context_removed",
        )?;
        Ok(forgotten)
    })
    .await?;
    if forgotten {
        state.sync.forget_pulls(&repo.id);
        lock(&state.sync.noticed).retain(|k, _| !(k.1 == repo.id && k.2 == number));
        if let (Some(pull), Some(old)) = (&pull, stored.get(&number))
            && pull["merged"] == true
        {
            notify_merged(state, conn, repo, pull, old).await?;
            read_conflicts(state, conn, repo, token, pull, old).await?;
        }
    }
    Ok(forgotten)
}

/// Reads of a pull request's merge state while the forge still computes it (null).
const MERGE_STATE_READS: u32 = 4;
const MERGE_STATE_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// After `pull` merged, reads whether each other open pull request on its base whose branch a
/// live intent names (Work holding files, whether or not its session is live) now conflicts, and records it as a [`super::merged_holds::MERGE_STATE_KIND`]
/// observation. The reads run after this call, outside the repository lock, because the forge
/// may need a few retries to compute the answer.
async fn read_conflicts(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    pull: &Value,
    observed: &Value,
) -> Gh<()> {
    let (Some(base), Some(sha), Some(since)) = (
        observed["base_ref"].as_str().map(str::to_owned),
        pull["merge_commit_sha"].as_str().map(str::to_owned),
        observed["number"].as_i64(),
    ) else {
        return Ok(());
    };
    let branches: BTreeSet<String> = repo_intents(state, conn, repo)
        .await?
        .into_iter()
        // ponytail: paused Work holds nothing and is not read; its next session runs `collisions`.
        .filter_map(|intent| intent.branch)
        .collect();
    let (id, wanted, own) = (repo.id.clone(), base.clone(), repo.repository_id);
    let candidates: Vec<(i64, String)> = db(state, move |store| {
        Ok(store
            .observations(&id, "pull_request")?
            .into_iter()
            .filter_map(|o| {
                let data: Value = serde_json::from_str(&o.data).ok()?;
                let number = data["number"].as_i64().filter(|n| *n != since)?;
                let head = data["head_ref"]
                    .as_str()
                    .filter(|h| branches.contains(*h))?;
                // A fork's branch of the same name is not the Work's branch.
                (data["base_ref"] == wanted.as_str()
                    && data["head_repository_id"].as_i64() == Some(own))
                .then(|| (number, head.to_owned()))
            })
            .collect())
    })
    .await?;
    if candidates.is_empty() {
        return Ok(());
    }
    let (state, conn, repo, token) = (state.clone(), conn.clone(), repo.clone(), token.to_owned());
    tokio::spawn(async move {
        for (number, head) in candidates {
            if let Err(error) = read_conflict(
                &state, &conn, &repo, &token, number, &head, since, &sha, &base,
            )
            .await
            {
                eprintln!(
                    "hub: merge state of #{number} in {}: {error:?}",
                    repo.full_name
                );
            }
        }
    });
    Ok(())
}

/// One pull request's merge state, read again while the forge answers null.
#[allow(clippy::too_many_arguments)]
async fn read_conflict(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    number: i64,
    head: &str,
    since: i64,
    sha: &str,
    base: &str,
) -> Gh<()> {
    for attempt in 0..MERGE_STATE_READS {
        if attempt > 0 {
            tokio::time::sleep(MERGE_STATE_RETRY).await;
        }
        let started = observation_stamp(state, &repo.id).await?;
        let Some(pull) = state.sync.forge(conn)?.pull(token, repo, number).await? else {
            return Ok(());
        };
        if pull["state"] != "open" {
            return Ok(());
        }
        let Some(mergeable) = pull["mergeable"].as_bool() else {
            continue;
        };
        let read = super::merged_holds::MergeState {
            pull: number,
            head_sha: pull["head"]["sha"].as_str().unwrap_or_default().to_owned(),
            conflicting: !mergeable,
            since_pull: since,
            merge_commit_sha: sha.to_owned(),
            base: base.to_owned(),
        };
        let data = serde_json::to_string(&read).unwrap_or_default();
        // ponytail: a row per branch stays after its pull request closes (reads hide it); forget
        // it beside the pull request's own forget if the table grows.
        let (id, key) = (repo.id.clone(), head.to_owned());
        let kind = super::merged_holds::MERGE_STATE_KIND;
        db(state, move |store| {
            store.observe(&id, kind, &key, &data, started)
        })
        .await?;
        return Ok(());
    }
    eprintln!(
        "hub: merge state of #{number} in {} still unknown after {MERGE_STATE_READS} reads",
        repo.full_name
    );
    Ok(())
}

/// Re-reads one branch: `Some(changed)` while it exists, `None` once it is gone.
async fn reread_branch(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    name: &str,
) -> Gh<Option<bool>> {
    let started = observation_stamp(state, &repo.id).await?;
    let branch = state.sync.forge(conn)?.branch(token, repo, name).await?;
    let (id, name) = (repo.id.clone(), name.to_owned());
    Ok(db(state, move |store| match branch {
        Some(branch) => {
            let observed = store.observe(&id, "branch", &name, &branch.data(), started)?;
            Ok(Some(matches!(observed, Observed::Changed { .. })))
        }
        None => {
            let data = json!({"name": name, "deleted": true}).to_string();
            store.forget(&id, "branch", &name, started, &data, "branch_deleted")?;
            Ok(None)
        }
    })
    .await?)
}

/// Recent branches plus those live intents name. A tracked branch that is neither is
/// dropped (`branch_unobserved`); a named one that is gone is `branch_deleted`.
/// Returns the branches read and whether the recent-branch cap cut the list short.
async fn sync_branches(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    activity_days: i64,
) -> Gh<(usize, bool)> {
    let started = observation_stamp(state, &repo.id).await?;
    let (recent, capped) = state
        .sync
        .forge(conn)?
        .recent_branches(token, repo, unix_now() - activity_days * 86_400)
        .await?;
    let recent_names: BTreeSet<String> = recent.iter().map(|b| b.name.clone()).collect();
    let named: BTreeSet<String> = repo_intents(state, conn, repo)
        .await?
        .into_iter()
        .filter_map(|intent| intent.branch)
        .filter(|name| valid_ref_name(name))
        .collect();
    let id = repo.id.clone();
    let tracked = db(state, move |store| store.observations(&id, "branch")).await?;
    let stale: Vec<String> = tracked
        .into_iter()
        .map(|row| row.key)
        .filter(|name| !recent_names.contains(name) && !named.contains(name))
        .collect();
    let lookups: Vec<String> = named
        .into_iter()
        .filter(|name| !recent_names.contains(name))
        .take(MAX_NAMED_BRANCHES)
        .collect();
    let mut found = recent.len();
    let (id, batch): (String, Vec<Branch>) = (repo.id.clone(), recent);
    db(state, move |store| {
        for branch in &batch {
            store.observe(&id, "branch", &branch.name, &branch.data(), started)?;
        }
        for name in &stale {
            let data = json!({"name": name}).to_string();
            store.forget(&id, "branch", name, started, &data, "branch_unobserved")?;
        }
        Ok(())
    })
    .await?;
    for name in lookups {
        if reread_branch(state, conn, repo, token, &name)
            .await?
            .is_some()
        {
            found += 1;
        }
    }
    Ok((found, capped))
}

// ---- overlap with intents ----

/// Live intents in the repository whose owners are on the connection's host.
async fn repo_intents(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
) -> Gh<Vec<Intent>> {
    let scope = repo.repository_scope();
    let (intents, truncated) = db(state, move |store| {
        live_intents_capped(store, &scope, unix_now())
    })
    .await?;
    if truncated {
        // The repository status reply reports this as `intents_truncated`.
        eprintln!(
            "hub: {} has more than {MAX_LIVE_INTENTS} live intents; pull request overlap checks see only the first",
            repo.full_name
        );
    }
    Ok(intents
        .into_iter()
        .filter(|i| {
            i.owner.identity.host == conn.host && i.owner.identity.provider == conn.provider
        })
        .collect())
}

/// (files that overlap any spec, specs that overlap any file).
fn pull_overlap(files: &[String], specs: &[String]) -> (Vec<String>, Vec<String>) {
    let theirs = files
        .iter()
        .filter(|file| specs.iter().any(|spec| overlaps(file, key_of(spec))))
        .cloned()
        .collect();
    let yours = specs
        .iter()
        .filter(|spec| files.iter().any(|file| overlaps(file, key_of(spec))))
        .cloned()
        .collect();
    (theirs, yours)
}

fn files_of(data: &Value) -> Vec<String> {
    data["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f.as_str())
        // A name with control characters could break out of a comment or notice line.
        .filter(|f| !f.chars().any(char::is_control))
        .map(str::to_owned)
        .collect()
}

/// One `pr_notice` per live intent for files it overlaps that it was not told about before.
async fn notify_overlaps(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    data: &Value,
) -> Gh<()> {
    let files = files_of(data);
    let number = data["number"].as_i64().unwrap_or_default();
    let notices: Vec<(String, String)> = repo_intents(state, conn, repo)
        .await?
        .iter()
        .filter_map(|intent| {
            let (theirs, yours) = pull_overlap(&files, &intent.paths);
            if theirs.is_empty() {
                return None;
            }
            let key = (intent.id.clone(), repo.id.clone(), number);
            let mut noticed = lock(&state.sync.noticed);
            // shortcut: forget everything when full, so at worst some notices repeat once
            if noticed.len() >= MAX_NOTICED && !noticed.contains_key(&key) {
                noticed.clear();
            }
            let told = noticed.entry(key).or_default();
            let fresh = theirs.iter().any(|file| !told.contains(file));
            told.extend(theirs.iter().cloned());
            fresh.then(|| {
                let notice = pr_notice(repo, data, &theirs, &yours);
                (intent.id.clone(), notice.to_string())
            })
        })
        .collect();
    append_pr_notices(state, notices).await
}

/// One `pr_notice` with `merged: true` per live intent overlapping a just-merged PR's files, so
/// agents still editing them sync with the base before going on. Not the PR's own branch.
async fn notify_merged(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    pull: &Value,
    observed: &Value,
) -> Gh<()> {
    let files = files_of(observed);
    let head = observed["head_ref"].as_str();
    let notices: Vec<(String, String)> = repo_intents(state, conn, repo)
        .await?
        .iter()
        .filter(|intent| head.is_none() || intent.branch.as_deref() != head)
        .filter_map(|intent| {
            let (theirs, yours) = pull_overlap(&files, &intent.paths);
            (!theirs.is_empty()).then(|| {
                let mut notice = pr_notice(repo, observed, &theirs, &yours);
                notice["merged"] = json!(true);
                notice["base_ref"] = observed["base_ref"].clone();
                notice["merge_commit_sha"] = pull["merge_commit_sha"].clone();
                (intent.id.clone(), notice.to_string())
            })
        })
        .collect();
    append_pr_notices(state, notices).await
}

/// A `pr_notice` body for the observed pull request `data`.
fn pr_notice(
    repo: &ConnectedRepository,
    data: &Value,
    theirs: &[String],
    yours: &[String],
) -> Value {
    json!({"about": "pull_request", "repository": repo.full_name,
        "repository_id": repo.repository_id, "number": data["number"],
        "node_id": data["node_id"], "title": data["title"],
        "html_url": data["html_url"], "head_ref": data["head_ref"],
        "head_sha": data["head_sha"], "author": data["author"],
        "their_paths": theirs, "your_paths": yours})
}

async fn append_pr_notices(state: &HubState, notices: Vec<(String, String)>) -> Gh<()> {
    if !notices.is_empty() {
        db(state, move |store| {
            store.append_notices("pr_notice", &notices)
        })
        .await?;
        NOTICES.notify_waiters();
    }
    Ok(())
}

/// The repository a token is for: by the forge's id when the token has one, else by name.
pub(super) fn find_repository(
    store: &dyn Store,
    host: &str,
    name: &str,
    repository_id: Option<i64>,
) -> Result<Option<ConnectedRepository>> {
    match repository_id {
        Some(id) => store.repository_by_id(host, id),
        None => store.repository_named(host, name),
    }
}

/// The open observed pull requests of a repository, as stored, parsed at most once per
/// `PULL_CACHE_SECONDS` unless this process observes a change first.
async fn observed_pulls(
    state: &HubState,
    host: &str,
    repository: &str,
    repository_id: Option<i64>,
) -> Result<Option<Arc<Vec<OpenPull>>>> {
    let (host, name) = (host.to_owned(), repository.to_owned());
    let sync = state.sync.clone();
    db(state, move |store| {
        let Some(repo) = find_repository(store, &host, &name, repository_id)? else {
            return Ok(None);
        };
        let (generation, cached) = sync.cached_pulls(&repo.id);
        if let Some(pulls) = cached {
            return Ok(Some(pulls));
        }
        let pulls: Arc<Vec<OpenPull>> = Arc::new(
            store
                .observations(&repo.id, "pull_request")?
                .iter()
                .filter_map(|row| serde_json::from_str::<Value>(&row.data).ok())
                .map(|pull| OpenPull::from_observation(&pull))
                .collect(),
        );
        sync.cache_pulls(&repo.id, generation, pulls.clone());
        Ok(Some(pulls))
    })
    .await
}

/// Open observed pull requests that overlap `specs`, for an announce reply.
pub(super) async fn overlapping_pulls(
    state: &HubState,
    host: &str,
    repository: &str,
    repository_id: Option<i64>,
    specs: &[String],
) -> Result<Vec<Value>> {
    let pulls = observed_pulls(state, host, repository, repository_id)
        .await?
        .unwrap_or_default();
    Ok(pulls
        .iter()
        .filter_map(|pull| {
            let (theirs, yours) = pull_overlap(&pull.files, specs);
            (!theirs.is_empty()).then(|| {
                let mut found = pull.summary.clone();
                found["their_paths"] = json!(theirs);
                found["your_paths"] = json!(yours);
                found
            })
        })
        .collect())
}

/// Every open observed pull request with the files it changes, for a status reply.
pub(super) async fn open_pulls(
    state: &HubState,
    host: &str,
    repository: &str,
    repository_id: Option<i64>,
) -> Result<Vec<Value>> {
    let pulls = observed_pulls(state, host, repository, repository_id)
        .await?
        .unwrap_or_default();
    Ok(pulls
        .iter()
        .map(|pull| {
            let mut found = pull.summary.clone();
            found["their_paths"] = json!(pull.files);
            found
        })
        .collect())
}

/// The open observed pull requests of the token's repository, or `None` when the token has no
/// forge repository id, the Hub holds no forge row for it or the read failed.
pub(super) async fn open_pulls_of(
    state: &HubState,
    principal: &super::store::Principal,
) -> Option<Arc<Vec<OpenPull>>> {
    principal.repository_id?;
    let host = &principal.owner.identity.host;
    observed_pulls(state, host, &principal.repository, principal.repository_id)
        .await
        .ok()
        .flatten()
}

// ---- outbound ----

fn marker(repo: &ConnectedRepository, number: i64) -> String {
    format!("<!-- {MARKER_PREFIX}:{}:{number} -->", repo.repository_id)
}

/// Text from a user or an agent, safe inside a code span.
fn code(text: &str, max_chars: usize) -> String {
    let flat: String = text
        .chars()
        .take(max_chars)
        .map(|c| {
            if c == '`' {
                '\''
            } else if c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    format!("`{flat}`")
}

fn comment_body(
    repo: &ConnectedRepository,
    pull: &Value,
    overlaps: &[(Intent, Vec<String>)],
) -> String {
    let number = pull["number"].as_i64().unwrap_or_default();
    let head = pull["head_sha"].as_str().unwrap_or_default();
    let mut body = format!(
        "{}\n**AgentSCM coordination** (head `{}`)\n\n",
        marker(repo, number),
        &head[..head.len().min(7)]
    );
    if overlaps.is_empty() {
        body.push_str("No live declared intent overlaps this pull request.\n");
        return body;
    }
    body.push_str(&format!(
        "{} declared intents overlap this pull request:\n\n",
        overlaps.len()
    ));
    for (intent, paths) in overlaps {
        let shown: Vec<String> = paths
            .iter()
            .take(COMMENT_PATHS)
            .map(|p| code(p, 200))
            .collect();
        let more = paths.len().saturating_sub(COMMENT_PATHS);
        body.push_str(&format!(
            "- {} by agent {} (owner {}): {}{}\n",
            code(&intent.task, COMMENT_TASK_CHARS),
            code(&super::advice::agent_name(&intent.agent), 64),
            code(&intent.owner.login, 64),
            shown.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ));
    }
    body
}

/// Writes the comment and status for every observed open pull request of `repo`.
async fn outbound_repo(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
) -> Gh<()> {
    let pulls = stored_pulls(state, repo).await?;
    let intents = repo_intents(state, conn, repo).await?;
    for (number, pull) in pulls {
        let files = files_of(&pull);
        let overlapping: Vec<(Intent, Vec<String>)> = intents
            .iter()
            .filter_map(|intent| {
                let (theirs, _) = pull_overlap(&files, &intent.paths);
                (!theirs.is_empty()).then(|| (intent.clone(), theirs))
            })
            .collect();
        match outbound_pull(state, conn, repo, token, number, &pull, &overlapping).await {
            Err(GhError::Failed(detail) | GhError::TooLarge(detail)) => {
                crate::hub::error_envelope::log_internal(&format!(
                    "hub: {} outbound for {}#{number}: {detail}",
                    conn.provider, repo.full_name
                ));
            }
            other => other?,
        }
    }
    Ok(())
}

/// The login this connection's comments appear under.
fn own_login(conn: &Connection) -> String {
    match conn.kind.as_str() {
        "app" => format!("{}[bot]", conn.app_slug.as_deref().unwrap_or_default()),
        _ => conn.acts_as.clone().unwrap_or_default(),
    }
}

async fn outbound_pull(
    state: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    number: i64,
    pull: &Value,
    overlapping: &[(Intent, Vec<String>)],
) -> Gh<()> {
    let api = state.sync.forge(conn)?;
    let body = comment_body(repo, pull, overlapping);
    let sha = lower_hex_of(body.as_bytes());
    let (id, rep_id) = (repo.id.clone(), repo.id.clone());
    let out = db(state, move |store| store.outbound(&id, number)).await?;
    let comment = out.as_ref().and_then(|o| o.comment_id);
    let known_sha = out.as_ref().and_then(|o| o.body_sha256.clone());
    let record = |comment: i64, sha: String| {
        let id = rep_id.clone();
        db(state, move |store| {
            store.set_outbound_comment(&id, number, comment, &sha)
        })
    };
    match comment {
        None if overlapping.is_empty() => return Ok(()),
        None => {
            // A reply lost after the create leaves a comment we never recorded. Adopt it, but only
            // our own: written by this connection's login, with the marker as its first line.
            let (mark, author) = (marker(repo, number), own_login(conn));
            let existing = api.comments(token, repo, number).await?;
            let own = existing.into_iter().find(|(_, login, text)| {
                login.eq_ignore_ascii_case(&author)
                    && text.lines().next().map(str::trim_end) == Some(mark.as_str())
            });
            let mut adopted = None;
            if let Some((id, _, text)) = own {
                let kept = text == body
                    || match api.edit_comment(token, repo, number, id, &body).await {
                        Ok(edited) => edited,
                        // Cannot edit it: write our own instead.
                        Err(GhError::Failed(_) | GhError::TooLarge(_)) => false,
                        Err(error) => return Err(error),
                    };
                adopted = kept.then_some(id);
            }
            let id = match adopted {
                Some(id) => id,
                None => api.create_comment(token, repo, number, &body).await?,
            };
            record(id, sha.clone()).await?;
        }
        Some(id) if known_sha.as_deref() != Some(sha.as_str()) => {
            if api.edit_comment(token, repo, number, id, &body).await? {
                record(id, sha.clone()).await?;
            } else {
                let id = api.create_comment(token, repo, number, &body).await?;
                record(id, sha.clone()).await?;
            }
        }
        Some(_) => {}
    }
    let head = pull["head_sha"].as_str().unwrap_or_default().to_owned();
    let description = format!("{} overlapping declared intents", overlapping.len());
    let current = out.as_ref().is_some_and(|o| {
        o.status_sha.as_deref() == Some(head.as_str())
            && o.status_description.as_deref() == Some(description.as_str())
    });
    if !current && !head.is_empty() {
        api.create_status(token, repo, &head, &description).await?;
        db(state, move |store| {
            store.set_outbound_status(&rep_id, number, &head, &description)
        })
        .await?;
    }
    Ok(())
}

// ---- routes ----

pub fn routes() -> Router<HubState> {
    Router::new()
        .route(
            "/v1/hub/webhooks/github/{connection}",
            post(webhook).layer(DefaultBodyLimit::max(WEBHOOK_BODY_BYTES)),
        )
        .route(
            "/v1/hub/webhooks/gitlab/{connection}",
            post(gitlab_webhook).layer(DefaultBodyLimit::max(WEBHOOK_BODY_BYTES)),
        )
        .route("/v1/hub/github/apps", post(create_app))
        .route("/v1/hub/github/apps/adopt", post(adopt_app))
        .route("/v1/hub/github/setup/callback", get(setup_callback))
        .route("/v1/hub/github/setup/{state}", get(setup_page))
        .route("/v1/hub/connections", get(list_connections))
        .route("/v1/hub/connections/{id}/refresh", post(refresh_connection))
        .route("/v1/hub/connections/{id}/outbound", post(set_outbound))
        .route(
            "/v1/hub/connections/{id}/repositories",
            post(add_repository),
        )
        .route("/v1/hub/repos/{repo}/work", get(work))
}

type ApiResult<T> = std::result::Result<T, ApiError>;

fn forbidden() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "forbidden")
}

async fn webhook(
    State(state): State<HubState>,
    Path(connection): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    state.sync.configured()?;
    if !is_connection_id(&connection) {
        return Err(ApiError::not_found());
    }
    let conn = db(&state, move |store| store.connection(&connection))
        .await?
        .filter(|conn| conn.provider == "github")
        .ok_or_else(ApiError::not_found)?;
    let secret = state
        .sync
        .webhook_secret(&conn)
        .ok_or_else(ApiError::unauthorized)?;
    let signature = header_str(&headers, "x-hub-signature-256").unwrap_or_default();
    if !webhook_signature_ok(&secret, &body, signature) {
        return Err(ApiError::unauthorized());
    }
    let token_ok = |value: &str| {
        !value.is_empty()
            && value.len() <= 100
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let (Some(delivery), Some(event)) = (
        header_str(&headers, "x-github-delivery").filter(|v| token_ok(v)),
        header_str(&headers, "x-github-event").filter(|v| token_ok(v)),
    ) else {
        return Err(ApiError::invalid());
    };
    let payload: Value = serde_json::from_slice(&body).map_err(|_| ApiError::invalid())?;
    accept_delivery(state, conn, delivery.to_owned(), event.to_owned(), payload).await
}

/// GitLab's delivery as the GitHub-shaped event the job reads: ids only, state is read again.
async fn gitlab_webhook(
    State(state): State<HubState>,
    Path(connection): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    state.sync.configured()?;
    if !is_connection_id(&connection) {
        return Err(ApiError::not_found());
    }
    let conn = db(&state, move |store| store.connection(&connection))
        .await?
        .filter(|conn| conn.provider == "gitlab")
        .ok_or_else(ApiError::not_found)?;
    let secret = state
        .sync
        .webhook_secret(&conn)
        .ok_or_else(ApiError::unauthorized)?;
    let given = header_str(&headers, "x-gitlab-token").unwrap_or_default();
    // Keyed MACs make both sides the same length, so neither the secret's length nor a
    // mismatch position leaks.
    let key = secret.as_bytes();
    if secret.is_empty()
        || given.is_empty()
        || !constant_time_eq(&hmac_sha256(key, given.as_bytes()), &hmac_sha256(key, key))
    {
        return Err(ApiError::unauthorized());
    }
    let event = header_str(&headers, "x-gitlab-event").unwrap_or_default();
    // Other event types are acknowledged before they take a delivery record or a job slot.
    if !matches!(event, "Merge Request Hook" | "Push Hook") {
        return Ok((StatusCode::ACCEPTED, Json(json!({"ignored": true}))).into_response());
    }
    let delivery = header_str(&headers, "x-gitlab-event-uuid")
        .filter(|v| !v.is_empty() && v.len() <= 100)
        .ok_or_else(ApiError::invalid)?;
    let payload: Value = serde_json::from_slice(&body).map_err(|_| ApiError::invalid())?;
    let (event, payload) = match event {
        "Merge Request Hook" => (
            "pull_request",
            json!({"repository": {"id": payload["project"]["id"]},
                "pull_request": {"number": payload["object_attributes"]["iid"]}}),
        ),
        "Push Hook" => (
            "push",
            json!({"repository": {"id": payload["project_id"]}, "ref": payload["ref"]}),
        ),
        _ => unreachable!("other events returned above"),
    };
    accept_delivery(state, conn, delivery.to_owned(), event.to_owned(), payload).await
}

/// Records a delivery once and queues its job; past the backlog cap the poller catches up.
async fn accept_delivery(
    state: HubState,
    conn: Connection,
    delivery: String,
    event: String,
    payload: Value,
) -> ApiResult<Response> {
    let id = conn.id.clone();
    let fresh = db(&state, move |store| {
        store.record_delivery(&id, &delivery, unix_now())
    })
    .await?;
    if !fresh {
        return Ok(Json(json!({"duplicate": true})).into_response());
    }
    // Past the cap the delivery stays recorded and the next poll catches up.
    if state.sync.pending.fetch_add(1, Ordering::Relaxed) >= MAX_PENDING_WEBHOOKS {
        state.sync.pending.fetch_sub(1, Ordering::Relaxed);
        eprintln!(
            "hub: {} webhook backlog full; leaving {event} to the poller",
            conn.provider
        );
    } else {
        let guard = PendingJob(state.sync.clone());
        tokio::spawn(async move {
            let _guard = guard;
            webhook_job(state, conn, event, payload).await;
        });
    }
    Ok((StatusCode::ACCEPTED, Json(json!({"accepted": true}))).into_response())
}

fn is_connection_id(id: &str) -> bool {
    id.strip_prefix("con_").is_some_and(|hex| {
        hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Counts a queued or running webhook job until dropped.
struct PendingJob(Arc<Sync>);

impl Drop for PendingJob {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn webhook_job(state: HubState, conn: Connection, event: String, payload: Value) {
    if let Err(error) = webhook_work(&state, &conn, &event, &payload).await {
        crate::hub::error_envelope::log_internal(&error);
    }
}

/// The payload is trusted only for ids and names; state is read again from GitHub.
async fn webhook_work(
    state: &HubState,
    conn: &Connection,
    event: &str,
    payload: &Value,
) -> Result<()> {
    let sync = &state.sync;
    // Backing off or marked failed: no GitHub calls from here; the poller owns recovery.
    if conn.next_poll_at > unix_now() {
        return Ok(());
    }
    let _permit = sync
        .jobs
        .acquire()
        .await
        .map_err(|_| HubError::Unavailable("shutting down".into()))?;
    if matches!(event, "installation" | "installation_repositories") {
        catchup_connection_status(
            state,
            conn,
            super::catchup::CatchupCoverageState::Incomplete,
        )
        .await?;
        let discovery = async {
            let jwt = sync.jwt(conn).await?;
            discover(state, conn, &jwt).await
        }
        .await;
        if let Err(error) = discovery {
            catchup_connection_status(
                state,
                conn,
                super::catchup::CatchupCoverageState::Unavailable,
            )
            .await?;
            failed(state, conn, "installations", error).await?;
        }
        return Ok(());
    }
    if !matches!(
        event,
        "pull_request" | "push" | "merge_group" | "issue_comment"
    ) {
        return Ok(());
    }
    let Some(repository_id) = payload["repository"]["id"].as_i64() else {
        return Ok(());
    };
    let host = conn.host.clone();
    let repo = db(state, move |store| {
        store.repository_by_id(&host, repository_id)
    })
    .await?;
    let Some(repo) = repo.filter(|repo| repo.connection == conn.id) else {
        return Ok(());
    };
    if let Some(credentials) = sync.credentials.clone() {
        let (conn, repo) = (conn.clone(), repo.clone());
        if !blocking(state, move || Ok(credentials.active(&conn, &repo))).await? {
            return Ok(());
        }
    }
    let _guard = sync.lock_repo(&repo.id).await;
    if moved_away(state, conn, &repo).await? {
        return Ok(());
    }
    if event == "pull_request" {
        super::catchup_sync::begin(state, conn, &repo)
            .await
            .map_err(|_| HubError::Unavailable("could not start catch-up source read".into()))?;
    }
    let result = async {
        let token = sync.token(conn, repo.installation_id).await?;
        let reads = async {
            match event {
                "issue_comment" => {
                    // Only an authenticated delivery's repository/PR identifiers are hints.
                    // Reconciliation re-reads the head, inventory and owned comment body.
                    #[cfg(unix)]
                    if payload["issue"]["pull_request"].is_object()
                        && let Some(number) = payload["issue"]["number"].as_i64().filter(|n| *n > 0)
                    {
                        super::validation_summary::reconcile_repo(
                            state,
                            conn,
                            &repo,
                            &token,
                            Some(number),
                        )
                        .await?;
                    }
                    return Ok(());
                }
                // A merge queue group is judged on its own commit; no pull request or branch
                // read stands in for it.
                "merge_group" => {
                    #[cfg(unix)]
                    super::forge_check::merge_group::on_delivery(
                        state, conn, &repo, &token, payload,
                    )
                    .await?;
                    return Ok(());
                }
                "pull_request" => {
                    let number = payload["pull_request"]["number"]
                        .as_i64()
                        .filter(|n| *n > 0);
                    if let Some(number) = number {
                        super::catchup_sync::begin(state, conn, &repo).await?;
                        let stored = stored_pulls(state, &repo).await?;
                        reread_pull(state, conn, &repo, &token, number, &stored).await?;
                    }
                }
                _ => {
                    let name = payload["ref"]
                        .as_str()
                        .and_then(|r| r.strip_prefix("refs/heads/"));
                    if let Some(name) = name.filter(|name| valid_ref_name(name)) {
                        reread_branch(state, conn, &repo, &token, name).await?;
                    }
                }
            }
            // Only the re-read state matters to a status, never the payload. A push can move
            // the base of any pull request; a pull request event concerns only its own.
            #[cfg(unix)]
            {
                let only = (event == "pull_request")
                    .then(|| {
                        payload["pull_request"]["number"]
                            .as_i64()
                            .filter(|n| *n > 0)
                    })
                    .flatten();
                if event != "pull_request" || only.is_some() {
                    let validation =
                        super::validation_summary::reconcile_repo(state, conn, &repo, &token, only)
                            .await;
                    let native =
                        super::forge_check::reconcile_repo(state, conn, &repo, &token, only).await;
                    validation?;
                    native?;
                }
            }
            Ok(())
        };
        reads
            .await
            .map_err(|error| repo_level(state, conn, &repo, error))
    }
    .await;
    match result {
        Err(error) => {
            super::catchup_sync::unavailable(state, conn, &repo)
                .await
                .map_err(|_| {
                    HubError::Unavailable("could not record catch-up source failure".into())
                })?;
            failed(state, conn, &repo.full_name, error).await.map(drop)
        }
        Ok(()) => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewApp {
    name: String,
    org: Option<String>,
}

fn simple(text: &str, extra: &[u8], max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// Registers a single-use app setup valid for `SETUP_SECONDS`; returns its URL
/// (whose last segment is the capability) and the future connection id.
fn begin_setup(
    sync: &Sync,
    name: String,
    org: Option<String>,
    admin: String,
) -> ApiResult<(String, String)> {
    let (config, _) = sync.configured()?;
    if !simple(&name, b" -_", 34) || org.as_deref().is_some_and(|org| !simple(org, b"-", 39)) {
        return Err(ApiError::invalid());
    }
    let public = check_base_url(&config.public_url).map_err(|_| ApiError::invalid())?;
    let (secret, connection) = (random_hex()?, new_connection_id()?);
    let setup = Setup {
        connection: connection.clone(),
        name,
        org,
        admin,
    };
    lock(&sync.setups).insert(
        secret.clone(),
        unix_now() + SETUP_SECONDS,
        setup,
        unix_now(),
    );
    Ok((format!("{public}/v1/hub/github/setup/{secret}"), connection))
}

async fn create_app(
    State(state): State<HubState>,
    human: HumanSession,
    JsonBody(body): JsonBody<NewApp>,
) -> ApiResult<Json<Value>> {
    let admin = human.admin()?.user.id.clone();
    let (setup_url, connection) = begin_setup(&state.sync, body.name, body.org, admin)?;
    Ok(Json(
        json!({"setup_url": setup_url, "connection": connection}),
    ))
}

/// First run: with no users, no connections, no sign-in and no PAT, nobody can start
/// a setup, so write a one-time link to `<secrets>/bootstrap-setup-url` (mode 0600).
/// Any doubt about those conditions means no link. The token stays out of the log
/// and of every error. Returns the file's path when a link was written.
pub async fn bootstrap(
    state: &HubState,
    signin: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<PathBuf>> {
    // Every skip says why in one line, so a missing link is never silent.
    let skip = |why: &str| {
        eprintln!("hub: no first-run setup link: {why}");
        Ok(None)
    };
    let Some(config) = &state.sync.config else {
        return skip("GitHub sync is not configured");
    };
    let path = config.secrets.join(BOOTSTRAP_FILE);
    // A link left by an earlier run names a setup that no longer exists.
    let _ = std::fs::remove_file(&path);
    // Any sign-in lets an admin create the app the normal way; a PAT hub needs none.
    if signin {
        return skip("a sign-in provider is configured");
    }
    if config.pat.is_some() {
        return skip("a GitHub PAT is configured");
    }
    let first_run = db(state, |store| {
        Ok(no_forge_people(store)? && store.connections()?.is_empty())
    })
    .await;
    match first_run {
        Ok(true) => {}
        Ok(false) => return skip("the hub already has users or connections"),
        Err(error) => return skip(&format!("could not check the store ({error})")),
    }
    let lookup = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
    let name = lookup("AGENTSCM_GITHUB_APP_NAME").unwrap_or_else(|| "agentscm-hub".into());
    let (url, _) = begin_setup(
        &state.sync,
        name,
        lookup("AGENTSCM_GITHUB_APP_ORG"),
        BOOTSTRAP_ACTOR.into(),
    )
    .map_err(|_| {
        HubError::Invalid(
            "AGENTSCM_GITHUB_APP_NAME, AGENTSCM_GITHUB_APP_ORG or the public URL is not valid"
                .into(),
        )
    })?;
    let (dir, file) = (config.secrets.clone(), path.clone());
    blocking(state, move || {
        prepare_secrets_dir(&dir, true)?;
        write_private(&file, url.as_bytes())
    })
    .await?;
    eprintln!(
        "hub: first run: open the one-time GitHub App setup link in {} within {} minutes",
        path.display(),
        SETUP_SECONDS / 60
    );
    Ok(Some(path))
}

pub(super) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn page(response: Html<String>) -> Response {
    let mut response = response.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; script-src 'unsafe-inline'"),
    );
    response
}

/// GitHub rejects a manifest whose webhook URL it cannot reach, so only a public
/// https host qualifies; otherwise the poller keeps the hub current.
fn webhook_reachable(public: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(public) else {
        return false;
    };
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    let private_ip = |ip: IpAddr| match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        // fc00::/7 unique-local and fe80::/10 link-local.
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    };
    url.scheme() == "https"
        && match host.parse::<IpAddr>() {
            Ok(ip) => !private_ip(ip),
            // Single-label and local-only names never resolve for GitHub.
            Err(_) => {
                host.contains('.')
                    && !host.ends_with(".local")
                    && !host.ends_with(".internal")
                    && !host.ends_with(".localhost")
            }
        }
}

/// Names as GitHub documents them for the manifest flow; not checked against live docs.
/// Loopback redirect and callback URLs are allowed by GitHub, so they stay.
fn manifest(name: &str, public: &str, connection: &str) -> Value {
    let mut manifest = json!({"name": name, "url": public,
        "redirect_url": format!("{public}/v1/hub/github/setup/callback"),
        "callback_urls": [format!("{public}/v1/hub/login/github/callback")],
        "public": false,
        "default_permissions": {"actions": "read", "contents": "read", "metadata": "read",
            "pull_requests": "write", "statuses": "write", "merge_queues": "read", "issues": "read",
            "deployments": "write"}});
    if webhook_reachable(public) {
        manifest["hook_attributes"] =
            json!({"url": format!("{public}/v1/hub/webhooks/github/{connection}")});
        manifest["default_events"] =
            json!(["pull_request", "push", "merge_group", "issue_comment"]);
    }
    manifest
}

/// The page that shows who will own the app and what it is called, then posts the
/// manifest to GitHub when the person clicks Continue. The state in the URL is the
/// capability. `owner` and `name` in the query replace the defaults for this view only
/// (an empty `owner` means the signed-in personal account). Quickstart's
/// `suggested_owner` applies only without a configured or explicit owner.
/// The callback never reads these parameters back.
async fn setup_page(
    State(state): State<HubState>,
    Path(secret): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let (config, _) = state.sync.configured()?;
    let (mut name, mut org, connection) = {
        let setups = lock(&state.sync.setups);
        let setup = setups
            .get(&secret, unix_now())
            .ok_or_else(ApiError::not_found)?;
        (
            setup.name.clone(),
            setup.org.clone(),
            setup.connection.clone(),
        )
    };
    if let Some(owner) = params.get("owner") {
        org = Some(owner.trim().to_owned()).filter(|owner| !owner.is_empty());
    } else if org.is_none()
        && let Some(owner) = params.get("suggested_owner")
        && simple(owner, b"-", 39)
    {
        org = Some(owner.clone());
    }
    if let Some(chosen) = params
        .get("name")
        .map(|n| n.trim())
        .filter(|n| !n.is_empty())
    {
        name = chosen.to_owned();
    }
    if !simple(&name, b" -_", 34) || org.as_deref().is_some_and(|org| !simple(org, b"-", 39)) {
        return Err(ApiError::invalid());
    }
    let public = check_base_url(&config.public_url).map_err(|_| ApiError::invalid())?;
    let manifest = manifest(&name, &public, &connection);
    let (target, owner) = match &org {
        Some(org) => (
            format!(
                "{}/organizations/{org}/settings/apps/new?state={secret}",
                config.web
            ),
            format!("the {} organization", escape(org)),
        ),
        None => (
            format!("{}/settings/apps/new?state={secret}", config.web),
            "your personal GitHub account (the one you are signed in to)".into(),
        ),
    };
    // No script: the form needs none, and the page's policy allows posting it to GitHub.
    Ok(page(Html(format!(
        "<!doctype html><meta charset=utf-8><title>Create the GitHub App</title>\
         <h1>Create the GitHub App</h1>\
         <p>This creates a GitHub App named <b>{name}</b> owned by {owner}.</p>\
         <form method=post action=\"{target}\"><input type=hidden name=manifest value=\"{manifest}\">\
         <button>Continue to GitHub</button></form>\
         <h2>Wrong owner or name?</h2>\
         <form method=get><label>Organization (leave empty for your personal account) \
         <input name=owner value=\"{org}\" maxlength=39></label><br>\
         <label>App name <input name=name value=\"{name}\" maxlength=34></label><br>\
         <button>Update</button></form>",
        name = escape(&name),
        target = escape(&target),
        manifest = escape(&manifest.to_string()),
        org = escape(org.as_deref().unwrap_or_default()),
    ))))
}

async fn setup_callback(
    State(state): State<HubState>,
    RawQuery(raw): RawQuery,
) -> ApiResult<Response> {
    let (config, api) = state.sync.configured()?;
    let params: HashMap<String, String> = reqwest::Url::parse("http://x/")
        .map(|mut url| {
            url.set_query(raw.as_deref());
            url.query_pairs().into_owned().collect()
        })
        .unwrap_or_default();
    let (Some(code), Some(secret)) = (params.get("code"), params.get("state")) else {
        return Err(ApiError::invalid());
    };
    // Single use: the state goes on any attempt.
    let setup = lock(&state.sync.setups)
        .take(secret, unix_now())
        .ok_or_else(ApiError::invalid)?;
    if setup.admin == BOOTSTRAP_ACTOR {
        let _ = std::fs::remove_file(config.secrets.join(BOOTSTRAP_FILE));
    }
    if !simple(code, b"-_", 128) {
        return Err(ApiError::invalid());
    }
    let created = api.convert_manifest(code).await.map_err(gh_to_hub)?;
    let file = AppFile {
        app_id: created["id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or_else(ApiError::invalid)?,
        slug: created["slug"]
            .as_str()
            .filter(|s| simple(s, b"-_", 255))
            .ok_or_else(ApiError::invalid)?
            .to_owned(),
        client_id: created["client_id"].as_str().unwrap_or_default().to_owned(),
        client_secret: created["client_secret"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        // GitHub returns no webhook secret for an app made without a webhook.
        webhook_secret: created["webhook_secret"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        pem: created["pem"].as_str().unwrap_or_default().to_owned(),
    };
    if file.webhook_secret.is_empty() && webhook_reachable(&config.public_url) {
        return Err(ApiError::invalid());
    }
    AppKey::from_pem(&file.pem)?;
    let (dir, id) = (config.secrets.clone(), setup.connection.clone());
    let text = serde_json::to_string(&file).map_err(|e| HubError::Unavailable(e.to_string()))?;
    let client_secret = file.client_secret.clone();
    blocking(&state, move || {
        prepare_secrets_dir(&dir, true)?;
        write_private(&dir.join(format!("{id}.json")), text.as_bytes())?;
        write_private(
            &dir.join(format!("{id}.client_secret")),
            client_secret.as_bytes(),
        )
    })
    .await?;
    let new = NewConnection {
        id: setup.connection.clone(),
        provider: "github".into(),
        host: config.host.clone(),
        kind: "app".into(),
        app_id: Some(file.app_id),
        app_slug: Some(file.slug.clone()),
        acts_as: None,
    };
    let actor = setup.admin;
    db(&state, move |store| {
        // A first-run link only creates the first connection, even if someone signed in meanwhile.
        // shortcut: check-then-insert, not one transaction; two hub processes finishing first-run
        // setups at the same moment could both pass. Make it transactional if hubs run replicated.
        if actor == BOOTSTRAP_ACTOR && !(no_forge_people(store)? && store.connections()?.is_empty())
        {
            return Err(HubError::Invalid(
                "first-run setup is no longer valid".into(),
            ));
        }
        store.insert_connection(&new, &actor)
    })
    .await?;
    state.sync.load_app(&setup.connection)?;
    let install = created["html_url"]
        .as_str()
        .filter(|url| url.starts_with(&format!("{}/", config.web)))
        .map(|url| format!("{url}/installations/new"));
    let link = install.map_or_else(String::new, |url| {
        format!(" Install it: <a href=\"{0}\">{0}</a>", escape(&url))
    });
    // Public values only: the client id is not secret and the second line is a path.
    let signin = if file.client_id.is_empty() {
        String::new()
    } else {
        format!(
            "AGENTSCM_GITHUB_CLIENT_ID={}\nAGENTSCM_GITHUB_CLIENT_SECRET_FILE={}\n\
             AGENTSCM_ADMINS=github:<your GitHub login>",
            file.client_id,
            config
                .secrets
                .join(format!("{}.client_secret", setup.connection))
                .display()
        )
    };
    let hint = if signin.is_empty() {
        String::new()
    } else {
        eprintln!("hub: to enable sign-in, set these and restart:\n{signin}");
        format!(
            "<p>To enable sign-in, set these and restart the hub:</p><pre>{}</pre>",
            escape(&signin)
        )
    };
    // A manifest cannot turn on device sign-in; it is a checkbox in the app's settings.
    let settings = match (
        created["owner"]["type"].as_str(),
        created["owner"]["login"].as_str(),
    ) {
        (Some("Organization"), Some(org)) => format!(
            "{}/organizations/{org}/settings/apps/{}",
            config.web, file.slug
        ),
        _ => format!("{}/settings/apps/{}", config.web, file.slug),
    };
    let device = if signin.is_empty() {
        String::new()
    } else {
        format!(
            "<p>For sign-in over SSH or without a browser, open <a href=\"{0}\">{0}</a>, tick \
             <b>Enable Device Flow</b> under Identifying and authorizing users, and save. \
             Browser sign-in works without it.</p>",
            escape(&settings)
        )
    };
    Ok(page(Html(format!(
        "<!doctype html><meta charset=utf-8><title>GitHub App created</title><p>Created app {}.{link}</p>{hint}{device}",
        escape(&file.slug)
    ))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Adopt {
    file: String,
    #[serde(default)]
    confirm: bool,
}

/// Serializes adopt confirms in this process; see [`adopt_app`].
static ADOPT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn app_taken(store: &dyn Store, app_id: i64) -> Result<bool> {
    Ok(store
        .connections()?
        .iter()
        .any(|c| c.app_id == Some(app_id)))
}

/// Registers an existing App from a credentials file an operator placed in the secrets
/// directory. Without `confirm` it only reports what confirming would do; the private key
/// and the webhook secret never leave the host.
async fn adopt_app(
    State(state): State<HubState>,
    human: HumanSession,
    JsonBody(body): JsonBody<Adopt>,
) -> ApiResult<Json<Value>> {
    let actor = human.admin()?.user.id.clone();
    let (config, api) = state.sync.configured()?;
    let name = body.file;
    // A plain file name only, never a path or a connection's own file.
    if !simple(&name, b"-_.", 128)
        || name.contains("..")
        || !name.ends_with(".json")
        || name.starts_with("con_")
    {
        return Err(ApiError::invalid()
            .with_message("file must name a .json file in the secrets directory, not con_*"));
    }
    let staged = config.secrets.join(&name);
    // A link could point the Hub at a key file outside the secrets directory.
    let linked = std::fs::symlink_metadata(&staged).is_ok_and(|meta| meta.file_type().is_symlink());
    let mut file = (!linked)
        .then(|| read_private(&staged).ok())
        .flatten()
        .and_then(|text| serde_json::from_str::<AppFile>(&text).ok())
        .filter(|file| file.app_id > 0)
        .ok_or_else(|| {
            ApiError::invalid().with_message("file is not a private, valid App credentials file")
        })?;
    let key = AppKey::from_pem(&file.pem)
        .map_err(|_| ApiError::invalid().with_message("the file's private key is not valid"))?;
    let app_id = file.app_id;
    let already = || ApiError::new(StatusCode::CONFLICT, "already_connected");
    if db(&state, move |store| app_taken(store, app_id)).await? {
        return Err(already());
    }
    let jwt = key.jwt(app_id, unix_now())?;
    let app = match api.authenticated_app(&jwt).await {
        Ok(app) => app,
        Err(GhError::Auth(_)) => {
            return Err(ApiError::invalid().with_message("GitHub refused the file's App key"));
        }
        Err(error) => return Err(gh_to_hub(error).into()),
    };
    let slug = app["slug"].as_str().filter(|s| simple(s, b"-_", 255));
    let (Some(slug), true) = (slug, app["id"].as_i64() == Some(app_id)) else {
        return Err(ApiError::invalid()
            .with_message("the App GitHub authenticated does not match the file's app_id"));
    };
    let current = api.hook_config(&jwt).await.map_err(gh_to_hub)?;
    let public = check_base_url(&config.public_url).map_err(|_| ApiError::invalid())?;
    let mut warnings = vec![
        "Repointing the webhook moves deliveries for every installation of this App to this \
         Hub, including any that another Hub receives now.",
    ];
    if app["permissions"]["statuses"] != "write" {
        warnings.push(
            "The App lacks statuses: write, so validation summaries cannot be enabled for \
             its repositories.",
        );
    }
    if !webhook_reachable(&public) {
        warnings.push(
            "GitHub cannot reach this Hub's public URL, so deliveries will fail; polling keeps \
             the Hub current.",
        );
    }
    let mut reply = json!({"app_id": app_id, "app_slug": slug, "bot_login": format!("{slug}[bot]"),
        "permissions": app["permissions"], "events": app["events"],
        "webhook_current_url": current.as_ref().and_then(|c| c["url"].as_str()),
        "webhook_url": format!("{public}/v1/hub/webhooks/github/{{connection}}"),
        "warnings": warnings, "confirmed": false, "connection": null, "webhook_updated": false});
    if !body.confirm {
        return Ok(Json(reply));
    }

    // Held from the check to the load, so two confirms of one App in this process cannot both
    // insert. Ceiling: Hub processes sharing one store could still both pass the check.
    let adopting = ADOPT.lock().await;
    let connection = new_connection_id()?;
    let url = format!("{public}/v1/hub/webhooks/github/{connection}");
    if file.webhook_secret.is_empty() {
        file.webhook_secret = random_hex()?;
    }
    file.slug = slug.to_owned();
    let secret = file.webhook_secret.clone();
    let text = serde_json::to_string(&file).map_err(|e| HubError::Unavailable(e.to_string()))?;
    let own = config.secrets.join(format!("{connection}.json"));
    let path = own.clone();
    blocking(&state, move || write_private(&path, text.as_bytes())).await?;
    let new = NewConnection {
        id: connection.clone(),
        provider: "github".into(),
        host: config.host.clone(),
        kind: "app".into(),
        app_id: Some(app_id),
        app_slug: Some(slug.to_owned()),
        acts_as: None,
    };
    let inserted = db(&state, move |store| {
        if app_taken(store, app_id)? {
            return Ok(false);
        }
        store.insert_connection(&new, &actor).map(|_| true)
    })
    .await;
    if !matches!(inserted, Ok(true)) {
        let _ = std::fs::remove_file(&own);
        return Err(inserted.map_or_else(ApiError::from, |_| already()));
    }
    reply["confirmed"] = json!(true);
    reply["connection"] = json!(connection);
    reply["webhook_url"] = json!(url);
    // The connection exists now, so the reply names it even when its credentials fail to load;
    // the staged file stays, and the webhook is left alone.
    if let Err(error) = state.sync.load_app(&connection) {
        reply["error"] = json!(error.to_string());
        return Ok(Json(reply));
    }
    drop(adopting);
    let _ = std::fs::remove_file(&staged);
    // The connection and its secret exist before GitHub learns the URL, so the first delivery
    // verifies. Repointing first could send deliveries to a connection never created. A failed
    // repoint leaves a connection that polls, and the reply says so.
    match api.set_hook_config(&jwt, &url, &secret).await {
        Ok(()) => reply["webhook_updated"] = json!(true),
        Err(GhError::Auth(detail) | GhError::Failed(detail) | GhError::TooLarge(detail)) => {
            reply["webhook_error"] = json!(detail);
        }
        Err(GhError::Limited(_)) => reply["webhook_error"] = json!("rate limited"),
    }
    Ok(Json(reply))
}

fn label(conn: &Connection) -> String {
    match conn.kind.as_str() {
        "app" => format!("GitHub App {}", conn.app_slug.as_deref().unwrap_or("?")),
        "embedded" => format!(
            "{} credential from the embedder, acts as {}",
            who(conn),
            conn.acts_as.as_deref().unwrap_or("?")
        ),
        _ if conn.provider == "gitlab" => {
            format!(
                "GitLab token, acts as {}",
                conn.acts_as.as_deref().unwrap_or("?")
            )
        }
        _ => format!("PAT, acts as {}", conn.acts_as.as_deref().unwrap_or("?")),
    }
}

async fn list_connections(
    State(state): State<HubState>,
    human: HumanSession,
) -> ApiResult<Json<Value>> {
    human.admin()?;
    let rows = db(&state, |store| {
        store
            .connections()?
            .into_iter()
            .map(|conn| {
                let count = store.repositories(&conn.id)?.len();
                Ok((conn, count))
            })
            .collect::<Result<Vec<_>>>()
    })
    .await?;
    let connections: Vec<Value> = rows
        .iter()
        .map(|(conn, count)| {
            json!({"id": conn.id, "provider": conn.provider, "host": conn.host, "kind": conn.kind,
                "label": label(conn), "outbound": conn.outbound, "status": conn.status,
                "status_detail": conn.status_detail, "repositories": count})
        })
        .collect();
    Ok(Json(json!({"connections": connections})))
}

async fn known(state: &HubState, id: String) -> ApiResult<Connection> {
    db(state, move |store| store.connection(&id))
        .await?
        .ok_or_else(ApiError::not_found)
}

async fn refresh_connection(
    State(state): State<HubState>,
    human: HumanSession,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    human.admin()?;
    state.sync.configured()?;
    let conn = known(&state, id).await?;
    let (reports, held) = poll(&state, Some(&conn.id)).await?;
    let reports: Vec<Value> = reports.iter().map(PollReport::to_json).collect();
    Ok(Json(json!({"reports": reports, "held_elsewhere": held})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Outbound {
    enabled: bool,
}

async fn set_outbound(
    State(state): State<HubState>,
    human: HumanSession,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<Outbound>,
) -> ApiResult<StatusCode> {
    let actor = human.admin()?.user.id.clone();
    let conn = known(&state, id).await?;
    db(&state, move |store| {
        store.set_connection_outbound(&conn.id, body.enabled, &actor)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewRepository {
    full_name: String,
}

async fn add_repository(
    State(state): State<HubState>,
    human: HumanSession,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<NewRepository>,
) -> ApiResult<Json<Value>> {
    human.admin()?;
    state.sync.configured()?;
    validate_repository(&body.full_name)?;
    let conn = known(&state, id).await?;
    // GitLab projects can sit in nested groups; GitHub's are owner/name.
    let depth_ok = conn.provider == "gitlab" || body.full_name.split('/').count() == 2;
    if !matches!(conn.kind.as_str(), "pat" | "embedded") || !depth_ok {
        return Err(ApiError::invalid());
    }
    let token = state
        .sync
        .token(&conn, None)
        .await
        .map_err(|e| forge_to_hub(who(&conn), e))?;
    let api = state
        .sync
        .forge(&conn)
        .map_err(|e| forge_to_hub(who(&conn), e))?;
    let info = match api.repo(&token, &body.full_name).await {
        Ok(Some(info)) => info,
        Ok(None) | Err(GhError::Auth(_)) => return Err(forbidden()),
        Err(error) => return Err(forge_to_hub(who(&conn), error).into()),
    };
    let (id, host) = (conn.id.clone(), conn.host.clone());
    let repo = db(&state, move |store| {
        store.upsert_repository(
            &id,
            &host,
            info.repository_id,
            &info.full_name,
            info.node_id.as_deref(),
            None,
        )
    })
    .await?;
    // Another connection got there first and keeps the repository.
    if repo.connection != conn.id {
        return Err(ApiError::new(StatusCode::CONFLICT, "already_connected"));
    }
    Ok(Json(
        json!({"id": repo.id, "full_name": repo.full_name, "repository_id": repo.repository_id}),
    ))
}

async fn work(
    State(state): State<HubState>,
    Reader(principal): Reader,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    scope(&principal, &repo)?;
    let host = principal.owner.identity.host.clone();
    let (name, scope) = (repo, super::store::scope_of(&state, &principal).await?);
    let repository_id = principal.repository_id;
    let (intents, prs, branches, connected) = db(&state, move |store| {
        // By the forge's id when the token has one: a renamed or re-created name never serves another repository.
        let intents = store.live_intents(&scope, unix_now(), MAX_LIVE_INTENTS + 1)?;
        Ok(match find_repository(store, &host, &name, repository_id)? {
            Some(found) => (
                intents,
                store.observations(&found.id, "pull_request")?,
                store.observations(&found.id, "branch")?,
                Some(found.id),
            ),
            None => (intents, Vec::new(), Vec::new(), None),
        })
    })
    .await?;
    let truncated_intents = intents.len() > MAX_LIVE_INTENTS;
    let parsed = |rows: &[Observation]| -> Vec<Value> {
        rows.iter()
            .filter_map(|row| serde_json::from_str(&row.data).ok())
            .collect()
    };
    let truncated = connected
        .as_ref()
        .and_then(|id| lock(&state.sync.truncated).get(id).cloned())
        .unwrap_or(Value::Null);
    let intents: Vec<Value> = intents
        .iter()
        .take(MAX_LIVE_INTENTS)
        .map(|intent| intent.json_for(&principal.owner.id))
        .collect();
    Ok(Json(
        json!({"intents": intents, "intents_truncated": truncated_intents,
        "pull_requests": parsed(&prs), "branches": parsed(&branches),
        "connected": connected.is_some(), "truncated": if truncated.is_null() { json!({}) } else { truncated }}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closure_polls_continue_after_the_cursor_and_wrap() {
        let issues: BTreeSet<u64> = (1..=60).collect();
        let order = closure_poll_order(issues.clone(), 55);
        assert_eq!(order.len(), ISSUE_CLOSURE_POLL_LIMIT);
        assert_eq!(order[..5], [56, 57, 58, 59, 60]);
        assert_eq!(order[5], 1);
        assert_eq!(closure_poll_order(issues, 0)[0], 1);
        assert_eq!(closure_poll_order(BTreeSet::from([3, 9]), 9), [3, 9]);
        assert!(closure_poll_order(BTreeSet::new(), 4).is_empty());
    }

    #[test]
    fn people_made_on_this_computer_leave_first_run_setup_available() {
        let dir = tempfile::tempdir().unwrap();
        let store = super::super::store::open(&format!(
            "sqlite://{}",
            dir.path().join("hub.sqlite").display()
        ))
        .unwrap();
        let person = |host: &str| super::super::store::ForgeIdentity {
            provider: "github".into(),
            host: host.into(),
            user_id: 7,
        };
        assert!(no_forge_people(&*store).unwrap());
        store.upsert_user(&person("localhost"), "maya").unwrap();
        assert!(no_forge_people(&*store).unwrap());
        store.upsert_user(&person("github.com"), "maya").unwrap();
        assert!(!no_forge_people(&*store).unwrap());
    }

    #[test]
    fn a_pull_request_comment_masks_a_stored_host_label() {
        let repo = ConnectedRepository {
            id: "rep_1".into(),
            connection: "con_1".into(),
            host: "github.com".into(),
            repository_id: 1,
            full_name: "acme/widgets".into(),
            node_id: None,
            installation_id: None,
            pulls_etag: None,
        };
        let mut intent = super::super::advice::test_intent("int_a", "t", &["src/a.rs"]);
        intent.agent = "client-synthetic-host-6a36b2c1".into();
        let body = comment_body(
            &repo,
            &serde_json::json!({"number": 1, "head_sha": "abc"}),
            &[(intent, vec!["src/a.rs".into()])],
        );
        assert!(body.contains("Agent 6a36"), "{body}");
        assert!(!body.contains("synthetic-host"), "{body}");
    }

    #[test]
    fn observation_stamps_advance_when_the_wall_clock_moves_backwards() {
        let mut last = 10_000;
        assert_eq!(advance_observation_stamp(&mut last, 9_000).unwrap(), 10_001);
        assert_eq!(advance_observation_stamp(&mut last, 8_000).unwrap(), 10_002);
        assert_eq!(
            advance_observation_stamp(&mut last, 20_000).unwrap(),
            20_000
        );
        assert_eq!(
            advance_observation_stamp(&mut last, 19_000).unwrap(),
            20_001
        );
        last = i64::MAX;
        assert!(advance_observation_stamp(&mut last, 0).is_err());
    }

    #[test]
    fn a_pull_observation_invalidates_the_parsed_cache() {
        let sync = Sync::unconfigured();
        let pulls = || {
            Arc::new(vec![OpenPull::from_observation(
                &json!({"number": 1, "files": ["a.rs"]}),
            )])
        };
        let (generation, cached) = sync.cached_pulls("repo");
        assert!(cached.is_none());
        sync.cache_pulls("repo", generation, pulls());
        assert_eq!(sync.cached_pulls("repo").1.unwrap()[0].files, ["a.rs"]);
        sync.forget_pulls("repo");
        assert!(sync.cached_pulls("repo").1.is_none());
        // A read that started before the write must not cache what it read.
        sync.cache_pulls("repo", generation, pulls());
        assert!(sync.cached_pulls("repo").1.is_none());
    }

    #[test]
    fn manifest_declares_a_webhook_only_for_a_public_https_host() {
        let public = manifest("app", "https://hub.example.com", "con_1");
        assert_eq!(
            public["hook_attributes"]["url"],
            "https://hub.example.com/v1/hub/webhooks/github/con_1"
        );
        assert_eq!(
            public["default_events"],
            json!(["pull_request", "push", "merge_group", "issue_comment"])
        );
        assert_eq!(public["default_permissions"]["issues"], "read");
        assert_eq!(public["default_permissions"]["actions"], "read");
        for url in [
            "http://127.0.0.1:7332",
            "http://[::1]:7332",
            "https://localhost",
            "https://127.0.0.1",
            "http://hub.example.com",
            "https://10.0.0.5",
            "https://192.168.1.2:7332",
            "https://[fd00::1]",
            "https://hub.local",
            "https://hub",
        ] {
            let local = manifest("app", url, "con_1");
            assert!(local.get("hook_attributes").is_none(), "{url}");
            assert!(local.get("default_events").is_none(), "{url}");
            // GitHub accepts loopback redirects, so these stay.
            assert_eq!(
                local["redirect_url"],
                format!("{url}/v1/hub/github/setup/callback")
            );
            assert!(local["callback_urls"][0].is_string());
        }
    }
}
