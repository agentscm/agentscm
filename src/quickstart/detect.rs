//! What the machine and the checkout already have, found without changing anything.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::intent_cli::valid_repo;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DockerDaemon {
    pub(crate) os: String,
    pub(crate) arch: String,
    pub(crate) endpoint: String,
}

fn docker_arch(value: &str) -> Option<&'static str> {
    match value {
        "amd64" | "x86_64" => Some("amd64"),
        "arm64" | "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// The daemon platform and endpoint used by the active Docker context. A local Hub publishes a
/// loopback port on this machine, so remote SSH/TCP contexts are deliberately not accepted.
pub(crate) fn docker_daemon() -> Result<DockerDaemon, String> {
    let docker = which("docker").ok_or("Docker was not found on PATH.")?;
    let platform = capture(
        &docker,
        &["info", "--format", "{{.OSType}}/{{.Architecture}}"],
        None,
        QUICK,
    )
    .ok_or("Docker did not report its daemon platform.")?;
    let (os, arch) = platform
        .split_once('/')
        .ok_or("Docker reported an invalid daemon platform.")?;
    // Docker gives DOCKER_CONTEXT precedence over DOCKER_HOST. Inspect that context's
    // endpoint rather than accepting a local-looking host override for a remote daemon.
    let context_override =
        std::env::var_os("DOCKER_CONTEXT").is_some_and(|value| !value.is_empty());
    let endpoint = (!context_override)
        .then(|| {
            std::env::var("DOCKER_HOST")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .flatten()
        .or_else(|| {
            capture(
                &docker,
                &[
                    "context",
                    "inspect",
                    "--format",
                    "{{(index .Endpoints \"docker\").Host}}",
                ],
                None,
                QUICK,
            )
        })
        .ok_or("Docker did not report its active context endpoint.")?;
    if !(endpoint.starts_with("unix://") || endpoint.starts_with("npipe://")) {
        return Err(format!(
            "The active Docker context uses {endpoint}; a local Hub requires a local Docker context so 127.0.0.1 reaches this machine."
        ));
    }
    Ok(DockerDaemon {
        os: os.to_owned(),
        arch: docker_arch(arch)
            .ok_or_else(|| format!("Docker reported unsupported architecture {arch}."))?
            .to_owned(),
        endpoint,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Forge {
    Github,
    Gitlab,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Remote {
    pub(crate) forge: Forge,
    pub(crate) host: String,
    /// `owner/name` (GitLab: the full group path).
    pub(crate) repo: String,
}

/// Understands `git@host:owner/name.git`, `https://host/owner/name(.git)` and
/// `ssh://git@host[:port]/owner/name(.git)`. Unknown hosts retain their full group
/// path without inferring a provider. Passwords and HTTPS userinfo are refused.
pub(crate) fn parse_remote(url: &str) -> Option<Remote> {
    let url = url.trim();
    let (parsed, path) = match url.split_once("://") {
        Some(("https" | "ssh", rest)) => (reqwest::Url::parse(url).ok()?, rest.split_once('/')?.1),
        Some(_) => return None,
        None => {
            let (authority, path) = url.split_once(':')?;
            if authority.contains('/') {
                return None;
            }
            (
                reqwest::Url::parse(&format!("ssh://{authority}/{path}")).ok()?,
                path,
            )
        }
    };
    // Reject input whose path a URL parser would silently normalize or repair.
    if parsed.password().is_some()
        || (parsed.scheme() == "https" && url.split_once("://")?.1.split('/').next()?.contains('@'))
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || path.split('/').any(|part| matches!(part, "." | ".."))
        || parsed.path() != format!("/{path}")
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let forge = match host.as_str() {
        "github.com" => Forge::Github,
        "gitlab.com" => Forge::Gitlab,
        _ => Forge::Other,
    };
    let segments = path.split('/').count();
    if host.is_empty() || !valid_repo(path) || (forge == Forge::Github && segments != 2) {
        return None;
    }
    Some(Remote {
        forge,
        host,
        repo: path.to_owned(),
    })
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    metadata.is_file()
}

/// The first executable called `name` on `PATH`.
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .find(|path| path.metadata().is_ok_and(|m| is_executable(&m)))
}

/// Standard output of a command that succeeds within `limit`; `None` otherwise.
pub(crate) fn capture(
    program: &Path,
    args: &[&str],
    dir: Option<&Path>,
    limit: Duration,
) -> Option<String> {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let output = super::process::run(&mut command, limit).ok()?;
    (output.success && !output.truncated && !output.incomplete && output.stdout_valid_utf8)
        .then_some(output.stdout)
}

const QUICK: Duration = Duration::from_secs(10);

pub(crate) struct Detected {
    pub(crate) repo_root: Option<PathBuf>,
    /// The origin URL as Git reports it, parsed.
    pub(crate) remote: Option<Remote>,
    pub(crate) docker: bool,
    /// Coding agents installed on this computer, in setup order.
    #[cfg(unix)]
    pub(crate) agents: Vec<crate::client_setup::Agent>,
}

pub(crate) fn detect(cwd: &Path) -> Detected {
    let git = which("git").and_then(|path| {
        let version = capture(&path, &["--version"], None, QUICK)?;
        Some((path, version))
    });
    let repo_root = git.as_ref().and_then(|(git, _)| {
        capture(git, &["rev-parse", "--show-toplevel"], Some(cwd), QUICK).map(PathBuf::from)
    });
    let remote = git
        .as_ref()
        .zip(repo_root.as_ref())
        .and_then(|((git, _), root)| {
            let url = capture(git, &["remote", "get-url", "origin"], Some(root), QUICK)?;
            parse_remote(&url)
        });
    let docker = which("docker").is_some_and(|docker| {
        capture(&docker, &["version"], None, QUICK).is_some()
            && capture(&docker, &["compose", "version"], None, QUICK).is_some()
    });
    Detected {
        repo_root,
        remote,
        docker,
        #[cfg(unix)]
        agents: installed_agents(
            &|name| which(name).is_some(),
            &|path| path.exists(),
            &|name| std::env::var_os(name),
        ),
    }
}

/// Each agent found by its program on PATH or its user configuration directory. Claude Code and
/// Codex are set up through their own CLI's plugin commands, so only the program counts for them.
#[cfg(unix)]
fn installed_agents(
    on_path: &dyn Fn(&str) -> bool,
    exists: &dyn Fn(&Path) -> bool,
    var: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<crate::client_setup::Agent> {
    use crate::client_setup::Agent;
    use clap::ValueEnum;
    let home = var("HOME").map(PathBuf::from);
    let dir = |variable: Option<&str>, default: &str| {
        variable
            .and_then(var)
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(default)))
            .is_some_and(|path| exists(&path))
    };
    let non_empty_var = |name: &str| {
        var(name)
            .and_then(|v| v.into_string().ok())
            .is_some_and(|v| !v.trim().is_empty())
    };
    // Antigravity stores state under `~/.gemini/{config,jetski,antigravity}` and sets cloud env
    // markers; a `~/.gemini` folder holding only Antigravity state is not Gemini CLI.
    let antigravity_marker = dir(None, ".gemini/config")
        || dir(None, ".gemini/jetski")
        || dir(None, ".gemini/antigravity")
        || non_empty_var("ANTIGRAVITY_ENV")
        || non_empty_var("ANTIGRAVITY_WORKSPACE")
        || non_empty_var("JETSKI_CONVERSATION_ID");
    let gemini_found = on_path("gemini")
        || dir(None, ".gemini/settings.json")
        || (dir(None, ".gemini") && !antigravity_marker);
    [
        (Agent::Claude, on_path("claude")),
        (Agent::Codex, on_path("codex")),
        (
            Agent::Cursor,
            on_path("cursor") || on_path("cursor-agent") || dir(None, ".cursor"),
        ),
        (
            Agent::Copilot,
            on_path("copilot") || dir(Some("COPILOT_HOME"), ".copilot"),
        ),
        (Agent::Gemini, gemini_found),
    ]
    .into_iter()
    .chain(Agent::value_variants().iter().filter_map(|agent| {
        let table = agent.table()?;
        let folder = home.as_ref().map(|home| table.folder(home, var));
        let found = table.programs.iter().any(|program| on_path(program))
            || table.found_by_folder && folder.is_some_and(|folder| exists(&folder))
            || (*agent == Agent::Antigravity && antigravity_marker);
        Some((*agent, found))
    }))
    .filter_map(|(agent, found)| found.then_some(agent))
    .collect()
}

/// The installed agents for which no AgentSCM setup is found: not among `configured`, the agents
/// set up in this checkout, and without user-scope entries according to `set_up`.
#[cfg(unix)]
fn unwired(
    installed: Vec<crate::client_setup::Agent>,
    configured: &[String],
    set_up: &dyn Fn(crate::client_setup::Agent) -> bool,
) -> Vec<crate::client_setup::Agent> {
    installed
        .into_iter()
        .filter(|agent| !configured.iter().any(|name| name == agent.name()) && !set_up(*agent))
        .collect()
}

#[cfg(unix)]
fn unwired_line(agent: crate::client_setup::Agent) -> String {
    format!(
        "{} is installed on this computer and no AgentSCM setup was found for it, so its edits may not be coordinated. Run `agentscm client setup --agent {}` in this checkout (safe to run again), then restart it.",
        agent.label(),
        agent.name()
    )
}

/// One line for each coding agent installed on this computer for which no AgentSCM setup is
/// found, with the command that sets it up. Setup wires only the agents it is run for, so an
/// agent installed afterwards shows up here. `configured` names the agents set up in `root`.
#[cfg(unix)]
pub(crate) fn unwired_notice(root: &Path, configured: &[String]) -> Vec<String> {
    unwired(
        installed_agents(
            &|name| which(name).is_some(),
            &|path| path.exists(),
            &|name| std::env::var_os(name),
        ),
        configured,
        &|agent| crate::client_setup::user_scope_installed(agent, root),
    )
    .into_iter()
    .map(unwired_line)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn agents_are_found_by_program_or_config_directory() {
        use crate::client_setup::Agent;
        let home = |name: &str| (name == "HOME").then(|| std::ffi::OsString::from("/home/me"));
        assert!(installed_agents(&|_| false, &|_| false, &home).is_empty());
        // A config directory alone is not enough for agents set up through their CLI.
        let dirs = installed_agents(&|_| false, &|_| true, &home);
        assert_eq!(
            dirs,
            [
                Agent::Cursor,
                Agent::Copilot,
                Agent::Gemini,
                Agent::Droid,
                Agent::Qwen,
                Agent::Junie,
                Agent::Crush,
                Agent::Antigravity
            ]
        );
        // Grok Build's desktop app also makes `~/.grok`, so only the `grok` program counts.
        let programs = installed_agents(
            &|name| matches!(name, "claude" | "codex"),
            &|_| false,
            &home,
        );
        assert_eq!(programs, [Agent::Claude, Agent::Codex]);
        // Each table agent by its program, or by its folder where its variable moves it.
        for (program, agent) in [
            ("droid", Agent::Droid),
            ("qwen", Agent::Qwen),
            ("junie", Agent::Junie),
            ("crush", Agent::Crush),
            ("grok", Agent::Grok),
        ] {
            assert_eq!(
                installed_agents(&|name| name == program, &|_| false, &home),
                [agent]
            );
        }
        let moved = |name: &str| match name {
            "HOME" => Some("/home/me".into()),
            "QWEN_HOME" => Some("/elsewhere/qwen".into()),
            "XDG_CONFIG_HOME" => Some("/xdg".into()),
            _ => None,
        };
        let found = installed_agents(
            &|_| false,
            &|path| {
                [Path::new("/elsewhere/qwen"), Path::new("/xdg/crush")].contains(&path)
                    || path == Path::new("/home/me/.factory")
            },
            &moved,
        );
        assert_eq!(found, [Agent::Droid, Agent::Qwen, Agent::Crush]);
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_folder_is_not_misdetected_as_gemini_cli() {
        use crate::client_setup::Agent;
        let home = |name: &str| (name == "HOME").then(|| std::ffi::OsString::from("/home/me"));
        // Pure Antigravity VM: `~/.gemini` and `~/.gemini/jetski` exist, no `gemini` CLI or settings.json.
        let antigravity_only = installed_agents(
            &|_| false,
            &|path| {
                [
                    Path::new("/home/me/.gemini"),
                    Path::new("/home/me/.gemini/jetski"),
                ]
                .contains(&path)
            },
            &home,
        );
        assert_eq!(antigravity_only, [Agent::Antigravity]);

        // Both installed: `gemini` on PATH (or `.gemini/settings.json`) plus `.gemini/jetski`.
        let both_via_settings = installed_agents(
            &|_| false,
            &|path| {
                [
                    Path::new("/home/me/.gemini"),
                    Path::new("/home/me/.gemini/jetski"),
                    Path::new("/home/me/.gemini/settings.json"),
                ]
                .contains(&path)
            },
            &home,
        );
        assert_eq!(both_via_settings, [Agent::Gemini, Agent::Antigravity]);

        // Pure Gemini CLI folder without Antigravity markers still detects Gemini only.
        let gemini_only = installed_agents(
            &|_| false,
            &|path| path == Path::new("/home/me/.gemini"),
            &home,
        );
        assert_eq!(gemini_only, [Agent::Gemini]);

        // `.gemini/config` and `.gemini/antigravity` also identify Antigravity without Gemini CLI.
        for marker in ["/home/me/.gemini/config", "/home/me/.gemini/antigravity"] {
            let found = installed_agents(
                &|_| false,
                &|path| [Path::new("/home/me/.gemini"), Path::new(marker)].contains(&path),
                &home,
            );
            assert_eq!(found, [Agent::Antigravity], "marker {marker}");
        }

        // Antigravity cloud env vars also detect Antigravity without needing a config folder.
        for env_key in [
            "ANTIGRAVITY_ENV",
            "ANTIGRAVITY_WORKSPACE",
            "JETSKI_CONVERSATION_ID",
        ] {
            let env_var = |name: &str| {
                if name == "HOME" {
                    Some(std::ffi::OsString::from("/home/me"))
                } else if name == env_key {
                    Some(std::ffi::OsString::from("1"))
                } else {
                    None
                }
            };
            let found = installed_agents(&|_| false, &|_| false, &env_var);
            assert_eq!(found, [Agent::Antigravity], "env {env_key}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_installed_agent_without_setup_is_named_with_its_command() {
        use crate::client_setup::Agent;
        let installed = || vec![Agent::Claude, Agent::Cursor, Agent::Gemini];
        // Set up in this checkout, set up for the user, and neither.
        let found = unwired(installed(), &["claude".to_owned()], &|agent| {
            agent == Agent::Cursor
        });
        assert_eq!(found, [Agent::Gemini]);
        // An agent set up in the checkout is not looked up in the user configuration.
        let asked = std::cell::RefCell::new(Vec::new());
        unwired(installed(), &["claude".to_owned()], &|agent| {
            asked.borrow_mut().push(agent);
            true
        });
        assert_eq!(*asked.borrow(), [Agent::Cursor, Agent::Gemini]);
        assert!(unwired(Vec::new(), &[], &|_| false).is_empty());
        assert!(unwired(installed(), &[], &|_| true).is_empty());
        let line = unwired_line(Agent::Gemini);
        assert!(
            line.starts_with(
                "Gemini CLI is installed on this computer and no AgentSCM setup was found"
            ) && line.contains("`agentscm client setup --agent gemini`"),
            "{line}"
        );
    }

    fn remote(url: &str) -> Option<(Forge, String, String)> {
        parse_remote(url).map(|r| (r.forge, r.host, r.repo))
    }

    #[test]
    fn parses_scp_https_and_ssh_remotes() {
        let github = |repo: &str| Some((Forge::Github, "github.com".to_owned(), repo.to_owned()));
        assert_eq!(
            remote("git@github.com:acme/widgets.git"),
            github("acme/widgets")
        );
        assert_eq!(
            remote("https://github.com/acme/widgets"),
            github("acme/widgets")
        );
        assert_eq!(
            remote("https://github.com/acme/widgets.git/"),
            github("acme/widgets")
        );
        assert_eq!(
            remote("ssh://git@github.com:22/acme/widgets.git"),
            github("acme/widgets")
        );
        assert_eq!(
            remote("git@gitlab.com:group/sub/proj.git"),
            Some((Forge::Gitlab, "gitlab.com".into(), "group/sub/proj".into()))
        );
        assert_eq!(
            remote("https://git.example.org/team/app.git"),
            Some((Forge::Other, "git.example.org".into(), "team/app".into()))
        );
        for bad in [
            "",
            "/srv/git/repo.git",
            "https://github.com/solo",
            "https://github.com/a/b/c",
            "github.com",
        ] {
            assert_eq!(remote(bad), None, "{bad}");
        }
    }

    #[test]
    fn keeps_nested_gitlab_paths_without_guessing_self_managed_providers() {
        for (host, forge) in [
            ("gitlab.com", Forge::Gitlab),
            ("git.example.org", Forge::Other),
        ] {
            for url in [
                format!("git@{host}:group/sub/project.git"),
                format!("https://{host}/group/sub/project.git"),
                format!("https://{host}:8443/group/sub/project.git"),
                format!("ssh://git@{host}:2222/group/sub/project.git"),
            ] {
                assert_eq!(
                    remote(&url),
                    Some((forge, host.into(), "group/sub/project".into())),
                    "{url}"
                );
            }
        }
        for url in [
            "git@github.com:group/sub/project.git",
            "https://github.com/group/sub/project.git",
            "ssh://git@github.com:2222/group/sub/project.git",
        ] {
            assert_eq!(remote(url), None, "{url}");
        }
    }

    #[test]
    fn refuses_credentials_and_malformed_remote_urls() {
        for url in [
            "https://user:synthetic-token@github.com/acme/widgets.git",
            "https://user@gitlab.com/group/sub/project.git",
            "https://@git.example.org/group/sub/project.git",
            "ssh://git:synthetic-token@git.example.org/group/sub/project.git",
            "https://git.example.org/group/sub/project.git?token=synthetic",
            "https://git.example.org/group/sub/project.git#fragment",
            "ssh://git@git.example.org/group/sub/project.git?query",
            "ssh://git@git.example.org/group/sub/project.git#fragment",
            "ftp://git.example.org/group/sub/project.git",
            "https://git.example.org:not-a-port/group/sub/project.git",
            "https://git.example.org/group/../project.git",
            "https://git.example.org/group/./project.git",
            "git@git.example.org:group/../project.git",
            "git@git.example.org:group/sub/project.git?query",
            "git@git.example.org:group/sub/project.git#fragment",
        ] {
            assert_eq!(remote(url), None, "{url}");
        }
    }

    #[test]
    fn normalizes_supported_docker_architectures() {
        assert_eq!(docker_arch("aarch64"), Some("arm64"));
        assert_eq!(docker_arch("arm64"), Some("arm64"));
        assert_eq!(docker_arch("x86_64"), Some("amd64"));
        assert_eq!(docker_arch("amd64"), Some("amd64"));
        assert_eq!(docker_arch("armv7"), None);
    }

    #[cfg(unix)]
    #[test]
    fn capture_drains_output_larger_than_a_pipe_while_the_command_runs() {
        let output = capture(
            Path::new("/bin/sh"),
            &["-c", "head -c 131072 /dev/zero | tr '\\000' x"],
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(output.len(), 131072);
        assert!(output.bytes().all(|byte| byte == b'x'));
    }

    #[cfg(unix)]
    #[test]
    fn capture_cleans_up_an_inherited_pipe_after_leader_exit() {
        let started = std::time::Instant::now();
        let output = capture(
            Path::new("/bin/sh"),
            &["-c", "sleep 60 & printf complete; exit 0"],
            None,
            Duration::from_secs(1),
        );
        assert_eq!(output.as_deref(), Some("complete"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn capture_rejects_truncation_without_using_a_text_marker() {
        assert_eq!(
            capture(
                Path::new("/bin/sh"),
                &["-c", "head -c 524288 /dev/zero"],
                None,
                Duration::from_secs(5),
            ),
            None
        );
        assert_eq!(
            capture(
                Path::new("/bin/sh"),
                &["-c", "printf '[output truncated]'"],
                None,
                Duration::from_secs(5),
            )
            .as_deref(),
            Some("[output truncated]")
        );
    }

    #[cfg(unix)]
    #[test]
    fn capture_preserves_rejection_of_invalid_utf8() {
        assert_eq!(
            capture(
                Path::new("/bin/sh"),
                &["-c", "printf '\\377'"],
                None,
                Duration::from_secs(5),
            ),
            None
        );
    }
}
