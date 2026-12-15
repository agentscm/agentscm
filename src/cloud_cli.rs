//! Headless cloud environment setup (`agentscm cloud init`) and zero-binary HTTP hook snippets
//! (`agentscm cloud hook-snippet`).
//!
//! Unlike `quickstart`, `cloud init` is strictly non-interactive: it never opens a browser, never
//! prompts stdin, and never installs resident services (`launchd`/systemd) or local conversation
//! capture spools.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use agentscm::hub::forge_http::{self, check_base_url, send};
use agentscm::hub::hook::REPO_HEADER;
use agentscm::{Error, Result};

use crate::client_cli::ConnectArgs;
use crate::client_config::{canonical_root, origin_identity};
use crate::hub_cli::{config_dir, default_hub, map_hub_error, write_private};
use crate::intent_cli::valid_repo;

const DEFAULT_TOKEN_ENVS: [&str; 2] = ["AGENTSCM_CLOUD_TOKEN", "AGENTSCM_TOKEN"];
const REPLY_BYTES: usize = 64 * 1024;
const MAX_DISCOVERY_DEPTH: usize = 2;

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

#[derive(Debug, Subcommand)]
pub enum CloudCommand {
    /// Non-interactively connect discovered Git repositories and wire agent hooks/MCP in a cloud environment.
    Init(CloudInitArgs),
    /// Print a ready-to-paste zero-binary HTTP hook or curl snippet using $AGENTSCM_CLOUD_TOKEN.
    HookSnippet(HookSnippetArgs),
}

#[derive(Debug, Args)]
pub struct CloudInitArgs {
    /// Hub URL, such as https://hub.example.com (default: AGENTSCM_HUB, then the only saved Hub).
    #[arg(long)]
    pub hub: Option<String>,
    /// Environment variable holding the cloud/computer or agent token (default: AGENTSCM_CLOUD_TOKEN, then AGENTSCM_TOKEN).
    #[arg(long, value_name = "VAR")]
    pub token_env: Option<String>,
    /// Coding agent to wire (default: auto-detect from cloud environment).
    #[arg(long, value_enum, default_value_t = CloudAgent::Auto)]
    pub agent: CloudAgent,
    /// Directory to search for Git repositories (default: current directory).
    #[arg(long, value_name = "PATH")]
    pub dir: Option<PathBuf>,
    /// Fail with a non-zero exit code when no token environment variable is set.
    #[arg(long)]
    pub require_token: bool,
    /// Also print a ready-to-paste zero-binary HTTP hook snippet.
    #[arg(long)]
    pub print_http_hook: bool,
    /// Print a machine-readable JSON summary.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct HookSnippetArgs {
    /// Hub URL, such as https://hub.example.com (default: AGENTSCM_HUB or placeholder).
    #[arg(long)]
    pub hub: Option<String>,
    /// Target agent hook format.
    #[arg(long, value_enum, default_value_t = SnippetAgent::Claude)]
    pub agent: SnippetAgent,
    /// Repository as owner/name for X-AgentSCM-Repo (default: inferred from cwd or <owner>/<repo>).
    #[arg(long)]
    pub repo: Option<String>,
    /// Environment variable holding the token (default: AGENTSCM_CLOUD_TOKEN).
    #[arg(long, value_name = "VAR", default_value = "AGENTSCM_CLOUD_TOKEN")]
    pub token_env: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CloudAgent {
    Auto,
    Claude,
    Codex,
    Cursor,
    Copilot,
    Gemini,
    Droid,
    Qwen,
    Junie,
    Crush,
    Grok,
    Antigravity,
    Mcp,
}

impl CloudAgent {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Copilot => "copilot",
            Self::Gemini => "gemini",
            Self::Droid => "droid",
            Self::Qwen => "qwen",
            Self::Junie => "junie",
            Self::Crush => "crush",
            Self::Grok => "grok",
            Self::Antigravity => "antigravity",
            Self::Mcp => "mcp",
        }
    }

    #[cfg(unix)]
    fn to_setup_agent(self) -> Option<crate::client_setup::Agent> {
        use crate::client_setup::Agent;
        match self {
            Self::Claude => Some(Agent::Claude),
            Self::Codex => Some(Agent::Codex),
            Self::Cursor => Some(Agent::Cursor),
            Self::Copilot => Some(Agent::Copilot),
            Self::Gemini => Some(Agent::Gemini),
            Self::Droid => Some(Agent::Droid),
            Self::Qwen => Some(Agent::Qwen),
            Self::Junie => Some(Agent::Junie),
            Self::Crush => Some(Agent::Crush),
            Self::Grok => Some(Agent::Grok),
            Self::Antigravity => Some(Agent::Antigravity),
            Self::Auto | Self::Mcp => None,
        }
    }

    fn to_snippet_agent(self) -> SnippetAgent {
        match self {
            Self::Claude => SnippetAgent::Claude,
            Self::Codex => SnippetAgent::Codex,
            _ => SnippetAgent::Generic,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SnippetAgent {
    Claude,
    Codex,
    Generic,
}

impl SnippetAgent {
    fn endpoint_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Generic => "generic",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloudEnv {
    ClaudeCodeRemote,
    CodexCloud,
    Codespaces,
    Antigravity,
    Generic,
}

impl CloudEnv {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ClaudeCodeRemote => "claude-code-remote",
            Self::CodexCloud => "codex-cloud",
            Self::Codespaces => "github-codespaces",
            Self::Antigravity => "antigravity",
            Self::Generic => "generic",
        }
    }
}

#[derive(Debug, Serialize)]
struct RepoSummary {
    root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wired: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_snippet: Option<String>,
}

#[derive(Debug, Serialize)]
struct CloudInitSummary {
    status: String,
    environment: String,
    agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hub: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_env: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    checked_token_envs: Vec<String>,
    repositories: Vec<RepoSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_hook_snippet: Option<String>,
}

pub(crate) async fn run(command: CloudCommand) -> Result<()> {
    match command {
        CloudCommand::Init(args) => run_init(args).await,
        CloudCommand::HookSnippet(args) => run_hook_snippet(args),
    }
}

pub(crate) fn valid_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(crate) fn detect_cloud_env<F>(env_get: F, home: Option<&Path>) -> (CloudEnv, CloudAgent)
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| env_get(key).is_some_and(|value| !value.trim().is_empty());
    if non_empty("CLAUDE_CODE_REMOTE") {
        return (CloudEnv::ClaudeCodeRemote, CloudAgent::Claude);
    }
    if non_empty("CODEX_CLOUD") {
        return (CloudEnv::CodexCloud, CloudAgent::Codex);
    }
    if non_empty("ANTIGRAVITY_ENV")
        || non_empty("ANTIGRAVITY_WORKSPACE")
        || non_empty("JETSKI_CONVERSATION_ID")
        || home.is_some_and(|dir| {
            dir.join(".gemini/config").is_dir()
                || dir.join(".gemini/jetski").is_dir()
                || dir.join(".gemini/antigravity").is_dir()
        })
    {
        return (CloudEnv::Antigravity, CloudAgent::Antigravity);
    }
    let env = if non_empty("CODESPACES") {
        CloudEnv::Codespaces
    } else {
        CloudEnv::Generic
    };
    let agent = detect_installed_agent(home);
    (env, agent)
}

fn detect_installed_agent(home: Option<&Path>) -> CloudAgent {
    let Some(home) = home else {
        return CloudAgent::Mcp;
    };
    if home.join(".claude").is_dir() {
        CloudAgent::Claude
    } else if home.join(".codex").is_dir() {
        CloudAgent::Codex
    } else if home.join(".cursor").is_dir() {
        CloudAgent::Cursor
    } else if home.join(".gemini/settings.json").is_file() || home.join(".gemini").is_dir() {
        CloudAgent::Gemini
    } else {
        CloudAgent::Mcp
    }
}

pub(crate) type TokenResolution = (Vec<String>, Option<(String, String)>);

pub(crate) fn resolve_token_from<F>(
    explicit_var: Option<&str>,
    env_get: F,
) -> Result<TokenResolution>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(var) = explicit_var {
        if !valid_env_var_name(var) {
            return Err(invalid(format!(
                "--token-env `{var}` is not a valid environment variable name"
            )));
        }
        let found = env_get(var)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| (var.to_owned(), value));
        return Ok((vec![var.to_owned()], found));
    }
    let checked: Vec<String> = DEFAULT_TOKEN_ENVS.iter().map(|s| (*s).to_owned()).collect();
    for var in DEFAULT_TOKEN_ENVS {
        if let Some(value) = env_get(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Ok((checked, Some((var.to_owned(), trimmed.to_owned()))));
            }
        }
    }
    Ok((checked, None))
}

pub(crate) fn discover_repos(dir: &Path) -> Result<Vec<PathBuf>> {
    let base = dir
        .canonicalize()
        .map_err(|_| invalid(format!("directory `{}` does not exist", dir.display())))?;
    if !base.is_dir() {
        return Err(invalid(format!("`{}` is not a directory", dir.display())));
    }
    if let Ok(root) = canonical_root(&base) {
        return Ok(vec![root]);
    }
    let mut found = BTreeSet::new();
    scan_dir(&base, 0, &mut found);
    Ok(found.into_iter().collect())
}

fn scan_dir(dir: &Path, depth: usize, found: &mut BTreeSet<PathBuf>) {
    if depth >= MAX_DISCOVERY_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || matches!(name_str.as_ref(), "node_modules" | "target") {
            continue;
        }
        if path.join(".git").exists() {
            if let Ok(root) = canonical_root(&path) {
                found.insert(root);
            }
        } else {
            scan_dir(&path, depth + 1, found);
        }
    }
}

fn cloud_token_path(hub: &str, root: &Path, repo: &str) -> Result<PathBuf> {
    let mut digest = Sha256::new();
    digest.update(b"agentscm-cloud-token-v1\0");
    digest.update(hub.as_bytes());
    digest.update([0]);
    digest.update(root.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(repo.as_bytes());
    let suffix: String = digest.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(config_dir()?
        .join("agentscm")
        .join("tokens")
        .join(format!("cloud-{suffix}.token")))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProbedToken {
    DeviceCredential,
    SingleRepoAgentToken { repository: String },
    Rejected(String),
}

const MAX_HUB_MESSAGE_CHARS: usize = 240;

fn hub_error_message(status: u16, body: &Value) -> String {
    let raw = body
        .get("message")
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let cleaned = crate::hub_cli::clean(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return format!("hub returned HTTP {status}");
    }
    let mut bounded: String = trimmed.chars().take(MAX_HUB_MESSAGE_CHARS).collect();
    if trimmed.chars().count() > MAX_HUB_MESSAGE_CHARS {
        bounded.push_str("...");
    }
    bounded
}

fn is_auth_refusal(status: u16) -> bool {
    matches!(status, 400 | 401 | 403)
}

/// Probes the supplied credential once against the Hub before touching repositories so expired,
/// revoked, read-only, or single-repo tokens fail fast with an accurate diagnostic instead of
/// burning 2*N requests across every discovered checkout.
pub(crate) async fn probe_token(hub: &str, env_token: &str) -> Result<ProbedToken> {
    let client = forge_http::client().map_err(map_hub_error)?;
    let device_url = format!("{hub}/v1/hub/device");
    let (status, body) = send(
        client
            .request(Method::GET, &device_url)
            .bearer_auth(env_token),
        REPLY_BYTES,
    )
    .await
    .map_err(map_hub_error)?;
    if status == 200 {
        return Ok(ProbedToken::DeviceCredential);
    }
    // 401 means not a device credential; 404 means an older Hub without computer sign-in.
    if status != 401 && status != 404 {
        let message = hub_error_message(status, &body);
        if is_auth_refusal(status) {
            return Ok(ProbedToken::Rejected(message));
        }
        return Err(map_hub_error(agentscm::hub::HubError::Unavailable(message)));
    }

    // Not a computer/cloud credential; probe as a single-repo agent token.
    let whoami_url = format!("{hub}/v1/hub/whoami");
    let (whoami_status, whoami_body) = send(
        client
            .request(Method::GET, &whoami_url)
            .bearer_auth(env_token),
        REPLY_BYTES,
    )
    .await
    .map_err(map_hub_error)?;
    if whoami_status == 200 {
        let token_obj = whoami_body
            .get("token")
            .ok_or_else(|| invalid("hub whoami reply missing token"))?;
        if token_obj.get("read_only").and_then(Value::as_bool) != Some(false) {
            return Ok(ProbedToken::Rejected(
                "read-only tokens cannot connect cloud workspaces; use a writable cloud credential or agent token"
                    .into(),
            ));
        }
        let repository = token_obj
            .get("repository")
            .and_then(Value::as_str)
            .filter(|s| valid_repo(s))
            .ok_or_else(|| invalid("hub whoami reply missing valid token.repository"))?;
        return Ok(ProbedToken::SingleRepoAgentToken {
            repository: repository.to_owned(),
        });
    }
    let message = hub_error_message(whoami_status, &whoami_body);
    if is_auth_refusal(whoami_status) {
        return Ok(ProbedToken::Rejected(message));
    }
    Err(map_hub_error(agentscm::hub::HubError::Unavailable(message)))
}

async fn mint_repo_token(hub: &str, repo: &str, device_token: &str) -> Result<String> {
    let url = format!("{hub}/v1/hub/device/tokens");
    let client = forge_http::client().map_err(map_hub_error)?;
    let (status, body) = send(
        client
            .request(Method::POST, &url)
            .bearer_auth(device_token)
            .header("content-type", "application/json")
            .body(
                json!({
                    "repository": repo,
                    "name": "cloud-init",
                    "auto": true
                })
                .to_string(),
            ),
        REPLY_BYTES,
    )
    .await
    .map_err(map_hub_error)?;
    if status == 201 {
        let token = body
            .get("token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("hub reply missing minted token"))?;
        return Ok(token.to_owned());
    }
    Err(invalid(hub_error_message(status, &body)))
}

struct WireOutcome {
    wired: Option<bool>,
    note: Option<String>,
    mcp_snippet: Option<String>,
}

fn wire_agent(agent: CloudAgent, root: Option<&Path>) -> WireOutcome {
    #[cfg(unix)]
    {
        let Ok(program) = std::env::current_exe() else {
            return WireOutcome {
                wired: Some(false),
                note: Some("could not determine current agentscm executable path".into()),
                mcp_snippet: None,
            };
        };
        if let Some(setup_agent) = agent.to_setup_agent() {
            let result = match root {
                Some(repo_root) => crate::client_setup::install_quiet(
                    setup_agent,
                    repo_root,
                    &program,
                    crate::client_setup::Scope::User,
                ),
                None => crate::client_setup::install_user(setup_agent, &program),
            };
            match result {
                Ok(()) => WireOutcome {
                    wired: Some(true),
                    note: None,
                    mcp_snippet: None,
                },
                Err(error) => WireOutcome {
                    wired: Some(false),
                    note: Some(error.to_string()),
                    mcp_snippet: None,
                },
            }
        } else {
            let scope = if root.is_some() {
                crate::client_setup::Scope::Checkout
            } else {
                crate::client_setup::Scope::User
            };
            let target = root.unwrap_or_else(|| Path::new(""));
            match crate::client_setup::install_mcp_only(target, &program, scope, false) {
                Ok(snippet) => WireOutcome {
                    wired: Some(true),
                    note: None,
                    mcp_snippet: (!snippet.trim().is_empty()).then_some(snippet),
                },
                Err(error) => WireOutcome {
                    wired: Some(false),
                    note: Some(error.to_string()),
                    mcp_snippet: None,
                },
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (agent, root);
        WireOutcome {
            wired: None,
            note: Some(
                "native hook wiring is Unix-only; use --print-http-hook or MCP config".into(),
            ),
            mcp_snippet: None,
        }
    }
}

async fn run_init(args: CloudInitArgs) -> Result<()> {
    run_init_with(args, |key| std::env::var(key).ok()).await
}

pub(crate) async fn run_init_with<F>(args: CloudInitArgs, env_get: F) -> Result<()>
where
    F: Fn(&str) -> Option<String>,
{
    let home = env_get("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| env_get("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from);
    let (cloud_env, detected_agent) = detect_cloud_env(&env_get, home.as_deref());
    let agent = match args.agent {
        CloudAgent::Auto => detected_agent,
        explicit => explicit,
    };
    let (checked_envs, token_found) = resolve_token_from(args.token_env.as_deref(), &env_get)?;
    let Some((token_env_name, env_token)) = token_found else {
        let hint = format!(
            "Set {} to a computer/cloud credential or agent token and re-run `agentscm cloud init` (or pass --require-token to fail hard).",
            checked_envs.join(" or ")
        );
        if args.require_token {
            return Err(invalid(format!(
                "no cloud token found in {}; {hint}",
                checked_envs.join(", ")
            )));
        }
        let http_hook_snippet = if args.print_http_hook {
            let hub_url = resolve_snippet_hub_from(args.hub.as_deref(), &env_get)?;
            Some(render_hook_snippet(
                &hub_url,
                agent.to_snippet_agent(),
                "<owner>/<repo>",
                args.token_env.as_deref().unwrap_or("AGENTSCM_CLOUD_TOKEN"),
            ))
        } else {
            None
        };
        let summary = CloudInitSummary {
            status: "skipped".into(),
            environment: cloud_env.name().into(),
            agent: agent.as_str().into(),
            hub: args.hub.clone(),
            token_env: None,
            checked_token_envs: checked_envs,
            repositories: Vec::new(),
            hint: Some(hint),
            http_hook_snippet,
        };
        print_summary(&summary, args.json);
        return Ok(());
    };

    let hub = match args.hub.as_deref() {
        Some(hub) => check_base_url(hub).map_err(map_hub_error)?,
        None => default_hub()?,
    };
    let search_dir = match args.dir {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    let repos = discover_repos(&search_dir)?;
    let mut repo_summaries = Vec::new();
    let mut first_connected_repo: Option<String> = None;

    let probed = if repos.is_empty() {
        None
    } else {
        match probe_token(&hub, &env_token).await? {
            ProbedToken::Rejected(message) => {
                let hint = format!(
                    "Hub rejected ${token_env_name}: {message}. Replace it with a valid cloud credential or agent token for {hub}."
                );
                let summary = CloudInitSummary {
                    status: "error".into(),
                    environment: cloud_env.name().into(),
                    agent: agent.as_str().into(),
                    hub: Some(hub),
                    token_env: Some(token_env_name),
                    checked_token_envs: Vec::new(),
                    repositories: Vec::new(),
                    hint: Some(hint.clone()),
                    http_hook_snippet: None,
                };
                print_summary(&summary, args.json);
                return Err(invalid(hint));
            }
            other => Some(other),
        }
    };

    for root in &repos {
        let Ok((_, repo_name)) = origin_identity(root) else {
            repo_summaries.push(RepoSummary {
                root: root.display().to_string(),
                repo: None,
                status: "skipped".into(),
                token_source: None,
                wired: None,
                note: Some("no Git origin remote found".into()),
                mcp_snippet: None,
            });
            continue;
        };
        let (token_secret, token_source) = match probed.as_ref() {
            Some(ProbedToken::DeviceCredential) => {
                match mint_repo_token(&hub, &repo_name, &env_token).await {
                    Ok(secret) => (secret, "device_mint"),
                    Err(error) => {
                        repo_summaries.push(RepoSummary {
                            root: root.display().to_string(),
                            repo: Some(repo_name),
                            status: "error".into(),
                            token_source: Some("device_mint".into()),
                            wired: Some(false),
                            note: Some(error.to_string()),
                            mcp_snippet: None,
                        });
                        continue;
                    }
                }
            }
            Some(ProbedToken::SingleRepoAgentToken { repository }) => {
                if !repo_name.eq_ignore_ascii_case(repository) {
                    repo_summaries.push(RepoSummary {
                        root: root.display().to_string(),
                        repo: Some(repo_name.clone()),
                        status: "error".into(),
                        token_source: Some("agent_token".into()),
                        wired: Some(false),
                        note: Some(format!(
                            "token in ${token_env_name} is scoped to {repository}, not {repo_name}; use a cloud credential for multi-repo workspaces"
                        )),
                        mcp_snippet: None,
                    });
                    continue;
                }
                (env_token.clone(), "agent_token")
            }
            Some(ProbedToken::Rejected(_)) | None => unreachable!("handled before repo loop"),
        };
        let token_path = cloud_token_path(&hub, root, &repo_name)?;
        let existed = token_path.exists();
        write_private(&token_path, &format!("{token_secret}\n"))?;
        let connect_args = ConnectArgs {
            hub: Some(hub.clone()),
            repo: Some(repo_name.clone()),
            token_file: Some(token_path.clone()),
            replace: true,
            no_sign_in: true,
            quiet: true,
            ..Default::default()
        };
        match crate::client_cli::connect(connect_args, root.clone(), None).await {
            Ok(()) => {
                if first_connected_repo.is_none() {
                    first_connected_repo = Some(repo_name.clone());
                }
                let outcome = wire_agent(agent, Some(root));
                repo_summaries.push(RepoSummary {
                    root: root.display().to_string(),
                    repo: Some(repo_name),
                    status: "connected".into(),
                    token_source: Some(token_source.into()),
                    wired: outcome.wired,
                    note: outcome.note,
                    mcp_snippet: outcome.mcp_snippet,
                });
            }
            Err(error) => {
                if !existed {
                    let _ = std::fs::remove_file(&token_path);
                }
                repo_summaries.push(RepoSummary {
                    root: root.display().to_string(),
                    repo: Some(repo_name),
                    status: "error".into(),
                    token_source: Some(token_source.into()),
                    wired: Some(false),
                    note: Some(error.to_string()),
                    mcp_snippet: None,
                });
            }
        }
    }

    let any_connected = repo_summaries.iter().any(|r| r.status == "connected");
    let any_wire_failed = repo_summaries
        .iter()
        .any(|r| r.status == "connected" && r.wired == Some(false));
    let status = if repo_summaries.is_empty() {
        "no_repositories"
    } else if any_wire_failed {
        "error"
    } else if any_connected {
        "ok"
    } else if repo_summaries.iter().all(|r| r.status == "skipped") {
        "skipped"
    } else {
        "error"
    };
    let hint = if repo_summaries.is_empty() {
        Some(format!(
            "No Git repositories found under {}; pass --dir <PATH> to specify a checkout directory.",
            search_dir.display()
        ))
    } else {
        None
    };
    let http_hook_snippet = args.print_http_hook.then(|| {
        let snippet_repo = first_connected_repo.as_deref().unwrap_or("<owner>/<repo>");
        render_hook_snippet(
            &hub,
            agent.to_snippet_agent(),
            snippet_repo,
            &token_env_name,
        )
    });
    let summary = CloudInitSummary {
        status: status.into(),
        environment: cloud_env.name().into(),
        agent: agent.as_str().into(),
        hub: Some(hub),
        token_env: Some(token_env_name),
        checked_token_envs: Vec::new(),
        repositories: repo_summaries,
        hint,
        http_hook_snippet,
    };
    print_summary(&summary, args.json);
    if status == "error" {
        if any_wire_failed {
            return Err(invalid(
                "cloud init connected repository but failed to wire agent hooks/MCP",
            ));
        }
        return Err(invalid(
            "cloud init failed to connect any discovered repository",
        ));
    }
    Ok(())
}

fn resolve_snippet_hub(explicit: Option<&str>) -> Result<String> {
    resolve_snippet_hub_from(explicit, |key| std::env::var(key).ok())
}

pub(crate) fn resolve_snippet_hub_from<F>(explicit: Option<&str>, env_get: F) -> Result<String>
where
    F: Fn(&str) -> Option<String>,
{
    match explicit {
        Some(hub) => check_base_url(hub).map_err(map_hub_error),
        None => Ok(env_get("AGENTSCM_HUB")
            .filter(|value| !value.trim().is_empty())
            .map(|value| check_base_url(&value).map_err(map_hub_error))
            .transpose()?
            .unwrap_or_else(|| "https://hub.example.com".into())),
    }
}

fn print_summary(summary: &CloudInitSummary, as_json: bool) {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(summary).unwrap_or_else(|_| "{}".into())
        );
        return;
    }
    println!(
        "AgentSCM cloud init: {} (env: {}, agent: {})",
        summary.status, summary.environment, summary.agent
    );
    if let Some(hub) = &summary.hub {
        println!("Hub: {hub}");
    }
    if let Some(env_var) = &summary.token_env {
        println!("Token env: ${env_var}");
    }
    for repo in &summary.repositories {
        let name = repo.repo.as_deref().unwrap_or("(no origin)");
        let wired = match repo.wired {
            Some(true) if repo.mcp_snippet.is_some() => ", MCP snippet generated",
            Some(true) => ", hooks/MCP wired",
            Some(false) => ", hooks/MCP not wired",
            None => "",
        };
        println!("  - {} [{}]: {}{}", name, repo.root, repo.status, wired);
        if let Some(note) = &repo.note {
            println!("    note: {note}");
        }
        if let Some(snippet) = &repo.mcp_snippet {
            println!("\nMCP configuration snippet ({name}):\n{snippet}");
        }
    }
    if let Some(hint) = &summary.hint {
        println!("Hint: {hint}");
    }
    if let Some(snippet) = &summary.http_hook_snippet {
        println!("\nZero-binary HTTP hook snippet:\n{snippet}");
    }
}

fn run_hook_snippet(args: HookSnippetArgs) -> Result<()> {
    if !valid_env_var_name(&args.token_env) {
        return Err(invalid(format!(
            "--token-env `{}` is not a valid environment variable name",
            args.token_env
        )));
    }
    let hub = resolve_snippet_hub(args.hub.as_deref())?;
    let repo = match args.repo {
        Some(repo) => {
            if !valid_repo(&repo) {
                return Err(invalid("--repo must look like owner/name"));
            }
            repo
        }
        None => std::env::current_dir()
            .ok()
            .and_then(|cwd| canonical_root(&cwd).ok())
            .and_then(|root| origin_identity(&root).ok())
            .map(|(_, repo)| repo)
            .unwrap_or_else(|| "<owner>/<repo>".into()),
    };
    println!(
        "{}",
        render_hook_snippet(&hub, args.agent, &repo, &args.token_env)
    );
    Ok(())
}

pub(crate) fn render_hook_snippet(
    hub: &str,
    agent: SnippetAgent,
    repo: &str,
    token_env: &str,
) -> String {
    let base = hub.trim_end_matches('/');
    let url = format!("{base}/v1/hub/hook/{}", agent.endpoint_name());
    let curl_cmd = format!(
        "curl -fsS --max-time 4 -X POST '{url}' -H \"Authorization: Bearer ${token_env}\" -H 'Content-Type: application/json' -H '{REPO_HEADER}: {repo}' -H 'X-AgentSCM-Hook-Mode: silent' --data-binary @- || echo '{{}}'"
    );
    match agent {
        SnippetAgent::Claude => {
            let entry = json!([{"hooks": [{"type": "command", "command": curl_cmd}]}]);
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "SessionStart": entry,
                    "UserPromptSubmit": entry,
                    "PreToolUse": entry,
                    "PostToolUse": entry,
                    "Stop": entry,
                    "SessionEnd": entry,
                }
            }))
            .unwrap_or(curl_cmd)
        }
        SnippetAgent::Codex => {
            let entry = json!([{"hooks": [{"type": "command", "command": curl_cmd}]}]);
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "SessionStart": entry,
                    "PreToolUse": entry,
                    "PostToolUse": entry,
                    "Stop": entry,
                    "SessionEnd": entry,
                }
            }))
            .unwrap_or(curl_cmd)
        }
        SnippetAgent::Generic => curl_cmd,
    }
}

#[cfg(test)]
#[path = "cloud_cli_test.rs"]
mod tests;
