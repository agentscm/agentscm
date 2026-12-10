//! The Hub client the CLI commands share, and the retired `agentscm intent` command.
//!
//! Plain intents were retired (#353): a session holds its files through its Work, or through
//! the hold the Hub keeps for an edit hook's session with no Work. `agentscm intent` now only
//! says so. Installed as a hook it exits 0 and never blocks an edit.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentscm::hub::forge_http::{self, check_base_url, send};
use agentscm::{Error, Result};
use clap::Args;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::hub_cli::{config_dir, map_hub_error};

const BODY_BYTES: usize = 1024 * 1024;
const STDIN_BYTES: u64 = 16 << 20;
/// What the retired command says.
const RETIRED: &str = "`agentscm intent` was retired. Declare the files with `agentscm work start` or agentscm_start; edit hooks hold the files you edit. Run `agentscm client setup` to replace hooks that still call `agentscm intent`.";

/// The retired command's arguments, taken whole so a hook installed before #353 still runs.
#[derive(Debug, Args)]
pub struct IntentArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

impl IntentArgs {
    /// Called as an agent's hook: it reads hook JSON on stdin and must never block the agent.
    fn hook(&self) -> bool {
        self.args
            .iter()
            .any(|arg| arg == "--hook" || arg.starts_with("--hook="))
    }
}

pub(crate) fn telemetry_action(args: &IntentArgs) -> bool {
    !args.hook()
}

fn invalid(message: &str) -> Error {
    Error::Invalid(message.to_owned())
}

pub async fn run(args: IntentArgs) -> Result<()> {
    if !args.hook() {
        return Err(invalid(RETIRED));
    }
    let _ = read_hook_input();
    // Said once, at the session's start; an edit hook stays silent and never blocks the edit.
    if args.args.first().is_some_and(|command| command == "start") {
        emit(Some("SessionStart"), RETIRED);
    }
    let _ = std::io::stdout().flush();
    std::process::exit(0);
}

/// Claude Code adds `additionalContext` to the model's context without
/// deciding permissions; never emit `permissionDecision` here.
fn emit(event: Option<&str>, text: &str) {
    println!(
        "{}",
        json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}})
    );
}

pub(crate) fn read_hook_input() -> Value {
    let mut text = String::new();
    let _ = std::io::stdin().take(STDIN_BYTES).read_to_string(&mut text);
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

// ---- configuration ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HubFile {
    pub(crate) url: String,
    pub(crate) token_file: PathBuf,
    /// A token file per repository (`owner/name`); `token_file` serves the others.
    #[serde(default)]
    tokens: std::collections::BTreeMap<String, PathBuf>,
}

pub(crate) fn parse_hub_file(text: &str) -> Result<HubFile> {
    // Fixed text: nothing from the file is echoed.
    serde_json::from_str(text)
        .map_err(|_| invalid("hub.json is not valid (it takes only url, token_file and tokens)"))
}

/// The token file for the checkout at `cwd`: the entry of `tokens` naming a repository its
/// `origin` remote has (the longest name wins), else `token_file`.
pub(crate) fn token_for(file: &HubFile, cwd: &Path) -> PathBuf {
    let root = repo_root(cwd);
    file.tokens
        .iter()
        .filter(|(repo, path)| {
            valid_repo(repo)
                && path.is_absolute()
                && root
                    .as_deref()
                    .is_some_and(|root| origin_matches(root, repo))
        })
        .max_by_key(|(repo, _)| repo.len())
        .map_or_else(|| file.token_file.clone(), |(_, path)| path.clone())
}

/// The URL lines of the checkout's Git config, with the remote each belongs to.
pub(crate) fn remote_urls(root: &Path) -> Vec<(String, String)> {
    let Some(dir) = git_dir(root) else {
        return Vec::new();
    };
    // A linked worktree keeps its remotes in the common directory.
    let common =
        std::fs::read_to_string(dir.join("commondir")).map_or(dir.clone(), |c| dir.join(c.trim()));
    let Ok(config) = std::fs::read_to_string(common.join("config")) else {
        return Vec::new();
    };
    let mut remote = String::new();
    let mut found = Vec::new();
    for line in config.lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[') {
            remote = section
                .strip_prefix("remote \"")
                .and_then(|s| s.strip_suffix("\"]"))
                .unwrap_or_default()
                .to_owned();
        } else if !remote.is_empty()
            && let Some(url) = line.strip_prefix("url")
            && let Some(url) = url.trim_start().strip_prefix('=')
        {
            found.push((remote.clone(), url.trim().to_owned()));
        }
    }
    found
}

fn url_names(url: &str, repo: &str) -> bool {
    let repo = repo.to_ascii_lowercase();
    let url = url.trim_end_matches('/').to_ascii_lowercase();
    let url = url
        .strip_suffix(".git")
        .unwrap_or(&url)
        .trim_end_matches('/');
    url.ends_with(&format!("/{repo}")) || url.ends_with(&format!(":{repo}"))
}

/// Whether the `origin` remote (and no other) names `repo`.
fn origin_matches(root: &Path, repo: &str) -> bool {
    remote_urls(root)
        .iter()
        .any(|(remote, url)| remote == "origin" && url_names(url, repo))
}

/// The vetted base URL and token file.
pub(crate) fn vet(url: &str, token_file: PathBuf) -> Result<(String, PathBuf)> {
    if !token_file.is_absolute() {
        return Err(invalid("token_file must be an absolute path"));
    }
    Ok((check_base_url(url).map_err(map_hub_error)?, token_file))
}

/// The vetted URL and token file: the environment when both variables are set, else hub.json
/// (with the token chosen for the checkout at `cwd`). `Hub::connect_in` puts the checkout's
/// client connection before hub.json.
fn hub_config(
    env_url: Option<String>,
    env_file: Option<String>,
    hub_json: impl FnOnce() -> Result<String>,
    cwd: &Path,
) -> Result<(String, PathBuf)> {
    match (env_url, env_file) {
        (Some(url), Some(file)) => vet(&url, PathBuf::from(file)),
        _ => {
            let file = parse_hub_file(&hub_json()?)?;
            let token_file = token_for(&file, cwd);
            vet(&file.url, token_file)
        }
    }
}

pub(crate) struct Hub {
    cwd: PathBuf,
    pub(crate) client: reqwest::Client,
    pub(crate) base: String,
    pub(crate) token: String,
    pub(crate) limit: Duration,
}

impl Hub {
    /// For the checkout in the current directory.
    pub(crate) fn connect(limit: Duration) -> Result<Self> {
        Self::connect_in(limit, &std::env::current_dir().unwrap_or_default())
    }

    pub(crate) fn connect_in(limit: Duration, cwd: &Path) -> Result<Self> {
        let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        let read = || {
            let path = config_dir()?.join("agentscm").join("hub.json");
            std::fs::read_to_string(path).map_err(|_| {
                invalid("no hub configured (run `agentscm quickstart` to connect one)")
            })
        };
        let (env_url, env_file) = (var("AGENTSCM_HUB_URL"), var("AGENTSCM_HUB_TOKEN_FILE"));
        // Like `AGENTSCM_HUB_TOKEN_FILE`, a token with the URL outranks the saved connection; the
        // token goes before the file, as in an environment-configured hook.
        let env_token = var("AGENTSCM_HUB_TOKEN")
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
        if let (Some(url), Some(token)) = (&env_url, env_token) {
            return Ok(Self {
                cwd: cwd.to_owned(),
                client: forge_http::client().map_err(map_hub_error)?,
                base: check_base_url(url).map_err(map_hub_error)?,
                token,
                limit,
            });
        }
        // The checkout's `client setup` connection is more specific than hub.json.
        let saved = (env_url.is_none() || env_file.is_none())
            .then(|| {
                let connections = crate::client_config::load().ok()?;
                crate::client_config::connection_for_checkout(&connections, cwd)
                    .filter(|(connection, checkout)| {
                        crate::client_config::is_current_in(connection, checkout)
                    })
                    .map(|(connection, _)| (connection.hub.clone(), connection.token_file.clone()))
            })
            .flatten();
        let (url, token_file) = match saved {
            Some(saved) => saved,
            None => hub_config(env_url, env_file, read, cwd)?,
        };
        let token = std::fs::read_to_string(token_file)
            .map_err(|_| invalid("cannot read the token file"))?
            .trim()
            .to_owned();
        if token.is_empty() {
            return Err(invalid("the token file is empty"));
        }
        Ok(Self {
            cwd: cwd.to_owned(),
            client: forge_http::client().map_err(map_hub_error)?,
            base: url,
            token,
            limit,
        })
    }

    pub(crate) async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let (status, reply) = self.call_status(method, path, body).await?;
        match status {
            200..=299 => Ok(reply),
            _ => Err(crate::hub_cli::refusal_error(status, &reply)),
        }
    }

    /// Like `call`, but a reply the hub answered with another status is returned with it.
    async fn call_status(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value)> {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(self.limit);
        // A physical checkout is transport context. Keeping it outside the request document
        // lets older Hubs continue to accept the same strict start/checkpoint JSON.
        let route = path.split('?').next().unwrap_or(path);
        if matches!(
            route,
            "/v1/hub/standup/start" | "/v1/hub/standup/checkpoint"
        ) && let Some(id) = crate::client_config::checkout_id(&self.cwd)?
        {
            request = request.header(agentscm::hub::work::CHECKOUT_HEADER, id);
        }
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        // `send` and the timeout carry no URL or credentials in their errors.
        let (status, reply) = send(request, BODY_BYTES).await.map_err(|_| {
            Error::Hub(Box::new(
                agentscm::hub::error_envelope::ErrorEnvelope::local(
                    agentscm::hub::error_envelope::ErrorCode::HubUnreachable,
                ),
            ))
        })?;
        Ok((status, reply))
    }

    /// The repository as one path segment.
    pub(crate) fn repo_path(repo: &str) -> String {
        format!("/v1/hub/repos/{}", repo.replace('/', "%2F"))
    }
}

pub(crate) fn valid_repo(repo: &str) -> bool {
    let name = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    repo.split('/').count() >= 2 && repo.split('/').all(name)
}

fn find_root(start: &Path) -> Option<PathBuf> {
    // `.git` is a directory, or a file in a linked worktree.
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The repository's own Git directory: `.git`, or where a linked worktree's `.git` file points.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if !dot_git.is_file() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    Some(root.join(text.strip_prefix("gitdir:")?.trim()))
}

pub(crate) fn repo_root(cwd: &Path) -> Option<PathBuf> {
    find_root(&cwd.canonicalize().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_file_validation() {
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        let repo_token = dir.path().join("repo-token");
        let ok = parse_hub_file(
            &json!({
                "url": "http://127.0.0.1:1",
                "token_file": token,
                "tokens": {"a/b": repo_token},
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(vet(&ok.url, ok.token_file).unwrap().0, "http://127.0.0.1:1");
        assert_eq!(ok.tokens["a/b"], repo_token);
        for bad in [
            r#"{"url": "https://h", "token_file": "/t", "token": "secret"}"#,
            r#"{"url": "https://h"}"#,
            "[]",
            "",
        ] {
            let message = parse_hub_file(bad).err().unwrap().to_string();
            assert!(!message.contains("secret"), "{message}");
        }
        assert!(vet("https://h", PathBuf::from("rel/token")).is_err());
        assert!(vet("http://example.com", token).is_err());
    }

    #[cfg(unix)] // fixtures use POSIX absolute paths
    #[test]
    fn the_token_follows_the_checkouts_repository() {
        let file = parse_hub_file(
            r#"{"url": "https://h", "token_file": "/default", "tokens":
                {"acme/widgets": "/w", "acme/gadgets": "/g", "acme/rel": "rel", "bad": "/b"}}"#,
        )
        .unwrap();
        let checkout = |url: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".git")).unwrap();
            std::fs::write(
                dir.path().join(".git/config"),
                format!("[remote \"origin\"]\n\turl = {url}\n"),
            )
            .unwrap();
            dir
        };
        let pick = |url: &str| token_for(&file, checkout(url).path());
        assert_eq!(pick("git@github.com:acme/widgets.git"), PathBuf::from("/w"));
        assert_eq!(pick("https://github.com/acme/gadgets"), PathBuf::from("/g"));
        // Not listed, listed with a relative path, or not a checkout at all: the default.
        assert_eq!(
            pick("https://github.com/acme/other"),
            PathBuf::from("/default")
        );
        assert_eq!(
            pick("https://github.com/acme/rel"),
            PathBuf::from("/default")
        );
        assert_eq!(token_for(&file, Path::new("/")), PathBuf::from("/default"));
    }

    #[cfg(unix)] // fixtures use POSIX absolute paths
    #[test]
    fn longest_match_origin_only_environment_and_linked_worktrees() {
        let config = |urls: &[(&str, &str)]| {
            urls.iter()
                .map(|(name, url)| format!("[remote \"{name}\"]\n\turl = {url}\n"))
                .collect::<String>()
        };
        let checkout = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".git")).unwrap();
            std::fs::write(dir.path().join(".git/config"), text).unwrap();
            dir
        };
        let file = parse_hub_file(
            r#"{"url": "https://h", "token_file": "/default", "tokens":
                {"acme/widgets": "/short", "mirror/acme/widgets": "/long", "up/stream": "/up"}}"#,
        )
        .unwrap();
        // The longest listed name that origin names wins.
        let both = checkout(&config(&[(
            "origin",
            "https://git.example/mirror/acme/widgets.git",
        )]));
        assert_eq!(token_for(&file, both.path()), PathBuf::from("/long"));
        // Only origin counts: another remote naming a listed repository does not.
        let other = checkout(&config(&[
            ("origin", "https://github.com/acme/fork"),
            ("upstream", "https://github.com/up/stream"),
        ]));
        assert_eq!(token_for(&file, other.path()), PathBuf::from("/default"));
        // A linked worktree reads the common directory's config.
        let main = checkout(&config(&[("origin", "git@github.com:up/stream.git")]));
        let admin = main.path().join(".git/worktrees/w");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let linked = tempfile::tempdir().unwrap();
        std::fs::write(
            linked.path().join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        assert_eq!(token_for(&file, linked.path()), PathBuf::from("/up"));
        // The environment wins over hub.json, whatever its tokens map says.
        let json = || {
            Ok(
                r#"{"url": "https://h", "token_file": "/default", "tokens": {"up/stream": "/up"}}"#
                    .to_owned(),
            )
        };
        let never = || -> Result<String> { panic!("hub.json must not be read") };
        let env = hub_config(
            Some("https://e".into()),
            Some("/env".into()),
            never,
            linked.path(),
        );
        assert_eq!(
            env.unwrap(),
            ("https://e".to_owned(), PathBuf::from("/env"))
        );
        // One variable alone does not count; hub.json decides.
        let half = hub_config(Some("https://e".into()), None, json, linked.path());
        assert_eq!(
            half.unwrap(),
            ("https://h".to_owned(), PathBuf::from("/up"))
        );
    }

    #[test]
    fn remote_matching_and_repository_names() {
        for (url, want) in [
            ("git@github.com:Acme/Widgets.git", true),
            ("https://github.com/acme/widgets/", true),
            ("https://github.com/acme/widgets.git/", true),
            ("ssh://git@host/acme/widgets", true),
            ("https://github.com/evil-acme/widgets", false),
            ("https://github.com/acme/widgets-extra.git", false),
            ("https://github.com/other/thing.git", false),
        ] {
            assert_eq!(url_names(url, "acme/widgets"), want, "{url}");
        }
        assert!(valid_repo("acme/widgets") && valid_repo("g/sub/p.x-y_z"));
        assert!(!valid_repo("acme") && !valid_repo("a//b") && !valid_repo("a/b c"));
    }
}
