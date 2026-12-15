// The native workspace and the Unix-only commands leave some code unused on Windows.
#![cfg_attr(not(unix), allow(dead_code))]

use agentscm::{Error, Result};
use agentscm_client::{hook_cli, telemetry};
use agentscm_labs::skill_workflow_cli;
use clap::{Parser, Subcommand};
#[cfg(all(test, unix))]
use serde_json::Value;
use serde_json::json;
use std::ffi::OsString;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
mod server;

#[derive(Debug, Parser)]
#[command(
    name = "agentscm",
    version = env!("AGENTSCM_INSTALL_VERSION"),
    about = "Coordination for many coding agents on one Git repository (Community Edition public beta)"
)]
struct Cli {
    /// Repository data directory.
    #[arg(long, global = true, default_value = ".agentscm")]
    data_dir: PathBuf,
    /// Disable telemetry for this invocation, including any background sender.
    #[arg(long, global = true)]
    no_telemetry: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the multi-user coordination hub.
    Hub {
        #[command(subcommand)]
        command: HubCommand,
    },
    #[command(flatten)]
    Client(agentscm_client::ClientCommand),
    /// Serve collision warnings over HTTP (with --collisions-repo) and the experimental read-only
    /// native API.
    Serve {
        #[arg(long, default_value = "127.0.0.1:7331")]
        bind: SocketAddr,
        #[arg(long, default_value_t = 1)]
        max_concurrency: usize,
        /// Serve collision warnings for this trusted Git checkout. Off when omitted.
        #[arg(long)]
        collisions_repo: Option<PathBuf>,
        /// Serve this native workspace's snapshot timeline read-only under /v1/local. Off when
        /// omitted.
        #[arg(long)]
        timeline_workspace: Option<PathBuf>,
        /// Browse this Git checkout read-only under /v1/local/explorer. Requires a local read
        /// token and a loopback bind address.
        #[arg(long, requires = "explorer_repository")]
        explorer_repo: Option<PathBuf>,
        /// Logical repository ID used to match locally captured evidence.
        #[arg(long, requires = "explorer_repo")]
        explorer_repository: Option<String>,
        /// Opt in to reading visible conversation and action evidence from this private spool.
        #[arg(long, requires = "explorer_repo")]
        explorer_spool: Option<PathBuf>,
        /// Allow this exact browser origin to read /v1/local cross-origin (repeatable). Requires
        /// AGENTSCM_SERVE_READ_TOKEN.
        #[arg(long)]
        browser_origin: Vec<String>,
        /// Allow a non-loopback bind address.
        #[arg(long)]
        public: bool,
    },
    #[command(flatten)]
    Labs(agentscm_labs::LabsCommand),
}

#[derive(Debug, Subcommand)]
enum HubCommand {
    #[command(flatten)]
    Client(agentscm_client::hub_cli::HubCommand),
    #[command(flatten)]
    Labs(agentscm_labs::hub_commands::HubCommand),
}

/// Whether argv structurally parses to a Stop-hook subcommand of `skill-workflow`.
fn is_stop_hook_invocation(argv: &[OsString]) -> bool {
    let Ok(root) = <Cli as clap::CommandFactory>::command()
        .ignore_errors(true)
        .try_get_matches_from(argv)
    else {
        return false;
    };
    let Some(("skill-workflow", sub)) = root.subcommand() else {
        return false;
    };
    matches!(
        sub.subcommand_name(),
        Some(
            "claude-stop"
                | "remote-stop"
                | "codex-stop"
                | "remote-codex-stop"
                | "task-stop"
                | "task-codex-stop"
        )
    )
}

/// Recognize capture hooks structurally even when one of their options is invalid.
fn is_capture_hook_invocation(argv: &[OsString]) -> bool {
    let Ok(root) = <Cli as clap::CommandFactory>::command()
        .ignore_errors(true)
        .try_get_matches_from(argv)
    else {
        return false;
    };
    root.subcommand().is_some_and(|(name, sub)| {
        name == "workspace-client" && sub.subcommand_name() == Some("hook")
    })
}

enum ParsedCli {
    Run(Box<Cli>),
    Return,
    Exit(i32),
}

/// The commands `agentscm --help` shows, in groups; the rest are listed by `agentscm help --all`
/// and keep working by name.
const CORE_HELP: [(&str, &[&str]); 3] = [
    ("Get started", &["quickstart", "update", "uninstall"]),
    (
        "Connect this computer",
        &[
            "hub login",
            "hub whoami",
            "client setup",
            "client remove",
            "client doctor",
            "cloud init",
        ],
    ),
    ("Every day", &["client status"]),
];

/// Keep the historical help ordering when Clap composes commands from separate crates.
fn full_command() -> clap::Command {
    use clap::CommandFactory;
    fn place_before(group: clap::Command, name: &str, successor: &str) -> clap::Command {
        let next = group
            .find_subcommand(successor)
            .expect("registered command")
            .get_display_order();
        group.mut_subcommands(|cmd| {
            let order = if cmd.get_name() == name {
                next * 2 - 1
            } else {
                cmd.get_display_order() * 2
            };
            cmd.display_order(order)
        })
    }
    let root = Cli::command().mut_subcommand("hub", |hub| place_before(hub, "memory", "github"));
    place_before(root, "hub", "demo")
}

/// The command line as people see it: the core commands in groups instead of every command.
fn command_line() -> clap::Command {
    let full = full_command();
    let mut groups = String::new();
    for (heading, names) in CORE_HELP {
        groups.push_str(&format!("{heading}:\n"));
        for name in names {
            // `client setup` and `client doctor` exist only on Unix.
            let Some(about) = name
                .split(' ')
                .try_fold(&full, |command, part| command.find_subcommand(part))
                .and_then(clap::Command::get_about)
                .map(|about| about.to_string())
            else {
                continue;
            };
            // The first sentence is enough in a list.
            let short = about.split(". ").next().unwrap_or_default();
            groups.push_str(&format!("  {name:<15}{short}\n"));
        }
        groups.push('\n');
    }
    full.help_template(format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}\
         Run `agentscm help --all` for every command, or `agentscm help COMMAND` for one.\n\n\
         Options:\n{{options}}"
    ))
}

/// `agentscm help --all`: every command, as clap lists them; internal helpers stay hidden.
fn is_help_all(argv: &[OsString]) -> bool {
    argv.get(1).is_some_and(|arg| arg == "help") && argv.iter().skip(2).any(|arg| arg == "--all")
}

/// A leading option that is not the program's own (`agentscm --hub-url URL`) starts quickstart.
fn with_default_quickstart(mut argv: Vec<OsString>) -> Vec<OsString> {
    let own = |arg: &str| {
        matches!(
            arg,
            "--version" | "-V" | "--help" | "-h" | "--data-dir" | "--no-telemetry"
        ) || arg.starts_with("--data-dir=")
    };
    if argv
        .get(1)
        .and_then(|arg| arg.to_str())
        .is_some_and(|arg| arg.starts_with('-') && !own(arg))
    {
        argv.insert(1, "quickstart".into());
    }
    argv
}

fn parse_cli(argv: Vec<OsString>) -> ParsedCli {
    let argv = with_default_quickstart(argv);
    if is_help_all(&argv) {
        let _ = full_command().print_help();
        return ParsedCli::Return;
    }
    let parsed = command_line()
        .try_get_matches_from(&argv)
        .and_then(|matches| <Cli as clap::FromArgMatches>::from_arg_matches(&matches));
    match parsed {
        Ok(cli) => ParsedCli::Run(Box::new(cli)),
        Err(error) if error.use_stderr() => {
            if is_capture_hook_invocation(&argv) {
                eprintln!("AgentSCM capture skipped: invalid hook command options");
                println!("{{}}");
                return ParsedCli::Return;
            }
            // Exit 2 blocks a Stop hook, so a parse error there is a non-blocking error.
            let code = if is_stop_hook_invocation(&argv) { 1 } else { 2 };
            // Usage text is for a reader, so it is never wrapped in the JSON error.
            let _ = error.print();
            ParsedCli::Exit(code)
        }
        Err(error) => {
            let _ = error.print();
            ParsedCli::Return
        }
    }
}

fn parse_cli_on_bounded_stack() -> Result<ParsedCli> {
    // Debug builds of the derived command graph exceed a 1 MiB main-thread stack.
    // Keep both the primary parse and hook-error recognition on this bounded stack.
    const PARSER_STACK_BYTES: usize = 4 * 1024 * 1024;
    let argv = std::env::args_os().collect();
    let thread = std::thread::Builder::new()
        .name("agentscm-cli-parser".into())
        .stack_size(PARSER_STACK_BYTES)
        .spawn(move || parse_cli(argv))?;
    match thread.join() {
        Ok(parsed) => Ok(parsed),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Hooks and `client mcp` run beside an agent on every tool call, so they get the smallest
/// runtime: neither path uses `block_in_place`. A hook only races one call against a timeout. The
/// MCP loop blocks on stdin, so one worker keeps its pooled HTTP connections serviced meanwhile.
fn runtime(builder: &mut tokio::runtime::Builder) -> tokio::runtime::Runtime {
    builder.enable_all().build().expect("tokio runtime")
}

fn skip_global_flag(argv: &[OsString], i: usize) -> Option<usize> {
    let b = argv.get(i)?.as_encoded_bytes();
    if b == b"--no-telemetry" || b.starts_with(b"--data-dir=") {
        Some(1)
    } else if b == b"--data-dir" && i + 1 < argv.len() {
        Some(2)
    } else {
        None
    }
}

/// Recognize `agentscm [global-opts] local-validation [args...]` and `help local-validation`,
/// stripping legacy `--no-telemetry`/`--data-dir` placed before `--` so older companions work too.
fn local_validation_invocation(argv: &[OsString]) -> Option<Vec<OsString>> {
    let mut i = 1;
    while let Some(step) = skip_global_flag(argv, i) {
        i += step;
    }
    match argv.get(i).and_then(|a| a.to_str()) {
        Some("local-validation") => {
            let tail = &argv[i..];
            let (mut out, mut j) = (Vec::with_capacity(tail.len()), 0);
            while j < tail.len() {
                if tail[j].as_encoded_bytes() == b"--" {
                    out.extend_from_slice(&tail[j..]);
                    break;
                } else if let Some(step) = skip_global_flag(tail, j) {
                    j += step;
                } else {
                    out.push(tail[j].clone());
                    j += 1;
                }
            }
            Some(out)
        }
        Some("help")
            if argv.len() == i + 2
                && argv.get(i + 1).and_then(|a| a.to_str()) == Some("local-validation") =>
        {
            Some(vec!["local-validation".into(), "--help".into()])
        }
        _ => None,
    }
}

const LOCAL_VALIDATION_BIN: &str = if cfg!(windows) {
    "agentscm-local-validation.exe"
} else {
    "agentscm-local-validation"
};
const LV_DISPATCH_GUARD: &str = "AGENTSCM_INTERNAL_LV_DISPATCH";

fn find_local_validation_binary(
    current_exe: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let self_meta = current_exe.and_then(|p| std::fs::metadata(p).ok());
    let self_canon = current_exe.and_then(|p| p.canonicalize().ok());
    let parent_of = |p: Option<&std::path::Path>| {
        p.filter(|p| p.is_absolute())
            .and_then(|p| p.parent().map(PathBuf::from))
    };
    parent_of(current_exe)
        .into_iter()
        .chain(parent_of(self_canon.as_deref()))
        .chain(
            home.filter(|p| p.is_absolute())
                .map(|p| p.join(".agentscm").join("bin")),
        )
        .chain(
            path_env
                .into_iter()
                .flat_map(std::env::split_paths)
                .filter(|d| d.is_absolute()),
        )
        .map(|dir| dir.join(LOCAL_VALIDATION_BIN))
        .find(|c| {
            let Ok(meta) = std::fs::metadata(c) else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                if meta.permissions().mode() & 0o111 == 0
                    || self_meta
                        .as_ref()
                        .is_some_and(|u| (u.dev(), u.ino()) == (meta.dev(), meta.ino()))
                {
                    return false;
                }
            }
            #[cfg(not(unix))]
            let _ = &self_meta;
            meta.is_file()
                && self_canon
                    .as_deref()
                    .zip(c.canonicalize().ok())
                    .is_none_or(|(us, them)| us != them)
        })
}

fn exec_local_validation(forwarded: Vec<OsString>) -> ! {
    let home = ["HOME", "USERPROFILE"].into_iter().find_map(|k| {
        std::env::var_os(k)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    });
    let binary = std::env::var_os(LV_DISPATCH_GUARD).is_none().then(|| {
        find_local_validation_binary(
            std::env::current_exe().ok().as_deref(),
            home.as_deref(),
            std::env::var_os("PATH").as_deref(),
        )
    });
    let Some(Some(binary)) = binary else {
        eprintln!(
            "error: 'agentscm local-validation' moved to the 'agentscm-local-validation' binary \
             (AgentSCM Hosted), which was not found alongside agentscm, in ~/.agentscm/bin, or on PATH"
        );
        std::process::exit(2);
    };
    let mut cmd = std::process::Command::new(&binary);
    cmd.args(&forwarded).env(LV_DISPATCH_GUARD, "1");
    #[cfg(unix)]
    {
        let err = std::os::unix::process::CommandExt::exec(&mut cmd);
        eprintln!("error: failed to execute {}: {err}", binary.display());
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(err) => {
            eprintln!("error: failed to execute {}: {err}", binary.display());
            std::process::exit(1);
        }
    }
}

/// The arguments after `[--no-telemetry...] hook`, unless the user asked for help.
fn hook_args(argv: impl Iterator<Item = OsString>) -> Option<Vec<String>> {
    let argv: Vec<OsString> = argv.collect();
    let first = 1 + argv
        .iter()
        .skip(1)
        .take_while(|a| *a == "--no-telemetry")
        .count();
    (argv.get(first)? == "hook" && !argv.iter().any(|a| a == "--help" || a == "-h")).then(|| {
        argv[first + 1..]
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    })
}

fn main() {
    if std::env::args_os()
        .skip(1)
        .all(|arg| arg == "--no-telemetry")
        && let Some(reply) = hook_cli::missing_arguments_reply()
    {
        eprintln!(
            "AgentSCM: coordination unknown (hook command arguments are missing); update the installed hooks"
        );
        println!("{reply}");
        std::process::exit(0);
    }
    // Before clap: a bad flag must not exit non-zero (agents read that as "block"). Installed
    // hooks run `agentscm --no-telemetry hook ...`.
    if let Some(args) = hook_args(std::env::args_os()) {
        // The deadline clock starts before the runtime is built, so a slow start counts.
        hook_cli::arm_watchdog(&args);
        // Two workers, not current_thread: the hub call blocks a worker on git. The watchdog
        // thread, not a runtime timer, answers for a stuck hook.
        runtime(tokio::runtime::Builder::new_multi_thread().worker_threads(2))
            .block_on(hook_cli::run_unparsed(args));
    }
    if let Some(forwarded) = local_validation_invocation(&std::env::args_os().collect::<Vec<_>>()) {
        exec_local_validation(forwarded);
    }
    let cli = match parse_cli_on_bounded_stack() {
        Ok(ParsedCli::Run(cli)) => *cli,
        Ok(ParsedCli::Return) => return,
        Ok(ParsedCli::Exit(code)) => std::process::exit(code),
        Err(error) => {
            print_error(&error);
            std::process::exit(1);
        }
    };
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if let Some(workers) = worker_threads(&cli.command) {
        builder.worker_threads(workers);
    }
    runtime(&mut builder).block_on(run_parsed(cli));
}

/// The per-tool-call client processes get small runtimes; everything else keeps the default.
fn worker_threads(command: &Command) -> Option<usize> {
    if matches!(command, Command::Client(c) if agentscm_client::is_mcp(c)) {
        return Some(1);
    }
    #[cfg(unix)]
    if matches!(
        command,
        Command::Labs(command) if agentscm_labs::is_capture_worker(command)
    ) {
        // Capture hooks and their bounded delivery worker need only a small runtime.
        return Some(2);
    }
    None
}

async fn run_parsed(cli: Cli) {
    let invocation_off = cli.no_telemetry;
    let verified_install = matches!(
        std::env::var("AGENTSCM_VERIFIED_INSTALL").as_deref(),
        Ok("1")
    ) && match &cli.command {
        Command::Client(command) => agentscm_client::verified_install_command(command),
        Command::Serve { .. } | Command::Labs(_) | Command::Hub { .. } => true,
    };
    let install_after_command =
        matches!(&cli.command, Command::Client(c) if agentscm_client::enables_telemetry(c));
    if verified_install && !install_after_command {
        telemetry::record_installation(invocation_off);
    }
    let feature = telemetry_feature(&cli.command);
    if matches!(&cli.command, Command::Client(c) if agentscm_client::triggers_background_maintenance(c))
        || matches!(
            &cli.command,
            Command::Hub {
                command: HubCommand::Client(h)
            } if !matches!(h, agentscm_client::hub_cli::HubCommand::Serve { .. })
        )
    {
        agentscm_client::maybe_spawn_background_maintenance();
    }
    let result = run(cli).await;
    if verified_install && install_after_command && matches!(result, Ok(0)) {
        telemetry::record_installation(invocation_off);
    }
    if let Some(feature) = feature {
        telemetry::record(
            feature,
            if matches!(result, Ok(0)) {
                telemetry::Outcome::Succeeded
            } else {
                telemetry::Outcome::Failed
            },
            invocation_off,
        );
    }
    match result {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(error) => {
            print_error(&error);
            std::process::exit(1);
        }
    }
}

async fn run(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::Client(command) => agentscm_client::run(command, cli.no_telemetry).await,
        Command::Hub { command } => {
            match command {
                HubCommand::Client(command) => {
                    agentscm_client::hub_cli::run(command, &cli.data_dir).await?
                }
                HubCommand::Labs(command) => agentscm_labs::hub_commands::run(command).await?,
            }
            Ok(0)
        }
        Command::Labs(command) => agentscm_labs::run(&cli.data_dir, command).await,
        Command::Serve {
            bind,
            max_concurrency,
            collisions_repo,
            timeline_workspace,
            explorer_repo,
            explorer_repository,
            explorer_spool,
            browser_origin,
            public,
        } => {
            server::serve(server::ServeOptions {
                data_dir: cli.data_dir,
                bind,
                public,
                max_concurrency,
                collisions: collisions_repo,
                timeline: timeline_workspace,
                browser_origins: browser_origin,
                explorer_repo,
                explorer_repository,
                explorer_spool,
            })
            .await?;
            Ok(0)
        }
    }
}

fn telemetry_feature(command: &Command) -> Option<telemetry::Feature> {
    match command {
        Command::Client(command) => agentscm_client::telemetry_feature(command),
        Command::Labs(command) => agentscm_labs::telemetry_feature(command),
        Command::Hub { command } => {
            let observed = match command {
                HubCommand::Client(command) => agentscm_client::hub_cli::telemetry_action(command),
                HubCommand::Labs(command) => agentscm_labs::hub_commands::telemetry_action(command),
            };
            observed.then_some(telemetry::Feature::Hub)
        }
        Command::Serve { .. } => None,
    }
}
fn print_error(error: &Error) {
    let kind = match error {
        Error::Hub(envelope) => match envelope.status {
            401 | 403 => "denied",
            404 | 410 => "nonexistent",
            409 => "conflict",
            400..500 => "invalid",
            _ => "failed",
        },
        Error::MissingObject(_) => "unavailable",
        Error::NotFound(message) if message.starts_with("object: ") => "unavailable",
        Error::NotFound(_) => "nonexistent",
        Error::SourceDenied => "denied",
        Error::SourceIndeterminate => "indeterminate",
        Error::Limit(_) => "limit",
        Error::Conflict(_) => "conflict",
        Error::Invalid(_) | Error::UnsupportedGitVersion { .. } => "invalid",
        Error::Io(error) if error.kind() == io::ErrorKind::PermissionDenied => "denied",
        Error::Io(_) | Error::Json(_) | Error::Sql(_) => "failed",
    };
    eprintln!(
        "{}",
        render_error(error, kind, io::IsTerminal::is_terminal(&io::stderr()))
    );
}

/// A person at a terminal reads a sentence; scripts and agents get the JSON contract.
fn render_error(error: &Error, kind: &str, terminal: bool) -> String {
    if let Error::Hub(envelope) = error {
        if terminal {
            return format!("error: {}", envelope.render());
        }
        return json!({"ok":false,"error":envelope.message,"error_kind":kind,
            "code":envelope.code,"retryable":envelope.retryable,"recovery":envelope.recovery,
            "fields":envelope.fields,"correlation_id":envelope.correlation_id})
        .to_string();
    }
    if terminal {
        match error {
            Error::Invalid(message) => format!("error: {message}"),
            _ => format!("error: {error}"),
        }
    } else {
        json!({"ok": false, "error": error.to_string(), "error_kind": kind}).to_string()
    }
}

#[cfg(all(test, unix))]
mod companion_cli_test;

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn errors_are_sentences_at_a_terminal_and_json_otherwise() {
        let error = Error::Invalid("pass --hub".into());
        assert_eq!(render_error(&error, "invalid", true), "error: pass --hub");
        let piped: Value = serde_json::from_str(&render_error(&error, "invalid", false)).unwrap();
        assert_eq!(
            piped,
            serde_json::from_str::<Value>(include_str!(
                "../tests/fixtures/hub_errors/cli-baseline.json"
            ))
            .unwrap()
        );
    }

    #[test]
    fn hub_errors_keep_safe_actionable_fields_in_terminal_and_json() {
        use agentscm::hub::error_envelope::{self, ErrorCode};
        let reference = "cor_0123456789abcdef0123456789abcdef";
        for code in ErrorCode::ALL {
            let envelope = error_envelope::decode(
                code.status(),
                &json!({
                    "error":code.as_str(),"message":"\u{1b}[31munsafe\nAuthorization: Bearer example-secret /private/example/token.json",
                    "correlation_id":reference
                }),
            );
            let error = Error::Hub(Box::new(envelope));
            let terminal = render_error(&error, "failed", true);
            let json = render_error(&error, "failed", false);
            for output in [&terminal, &json] {
                assert!(output.contains(reference));
                assert!(!output.contains("example-secret"));
                assert!(!output.contains("/private/example"));
                assert!(!output.contains('\u{1b}'));
            }
            let body: Value = serde_json::from_str(&json).unwrap();
            assert_eq!(body["ok"], false);
            assert_eq!(body["code"], code.as_str());
            assert!(body["retryable"].is_boolean());
            assert!(body["recovery"].is_object());
        }
    }

    #[test]
    fn hook_args_skip_leading_no_telemetry_and_leave_help_to_clap() {
        let args = |argv: &[&str]| hook_args(argv.iter().map(OsString::from));
        let want = Some(vec!["claude".to_owned(), "--client-connection".to_owned()]);
        assert_eq!(
            args(&[
                "agentscm",
                "--no-telemetry",
                "hook",
                "claude",
                "--client-connection"
            ]),
            want
        );
        assert_eq!(
            args(&["agentscm", "hook", "claude", "--client-connection"]),
            want
        );
        assert_eq!(args(&["agentscm", "hook", "--help"]), None);
        assert_eq!(args(&["agentscm", "--no-telemetry", "hook", "-h"]), None);
        assert_eq!(args(&["agentscm", "status"]), None);
        assert_eq!(args(&["agentscm"]), None);
    }

    #[test]
    fn hook_help_names_every_natively_wired_agent() {
        let help = <Cli as clap::CommandFactory>::command()
            .find_subcommand_mut("hook")
            .unwrap()
            .render_long_help()
            .to_string();
        let names = format!("<{}>", agentscm::clients::names_joined("|"));
        assert!(help.contains(&names), "{help}");
    }

    #[test]
    fn quickstart_and_uninstall_help_describe_current_behaviour() {
        let root = <Cli as clap::CommandFactory>::command();
        let about = |name: &str| {
            root.find_subcommand(name)
                .unwrap()
                .get_about()
                .unwrap()
                .to_string()
        };
        assert!(about("quickstart").contains("client setup"));
        assert!(!about("quickstart").contains("Claude Code hooks"));
        let uninstall = about("uninstall");
        assert!(uninstall.contains("client connections") && !uninstall.contains("hooks, tokens"));
    }

    #[test]
    fn help_shows_the_core_commands_and_help_all_shows_every_command() {
        let (core, all) = std::thread::Builder::new()
            .stack_size(4 * 1024 * 1024)
            .spawn(|| {
                use clap::CommandFactory;
                let all = Cli::command().render_help().to_string();
                let listed: Vec<String> = Cli::command()
                    .get_subcommands()
                    .filter(|command| !command.is_hide_set())
                    .map(|command| command.get_name().to_owned())
                    .collect();
                (command_line().render_help().to_string(), (all, listed))
            })
            .unwrap()
            .join()
            .unwrap();
        let (all, listed) = all;
        for (_, names) in CORE_HELP {
            for name in names {
                assert!(
                    core.contains(&format!("  {name} ")),
                    "{name} missing:\n{core}"
                );
            }
        }
        assert!(!core.contains("check-run-command") && core.contains("help --all"));
        // Experimental commands keep working by name but are not listed.
        for shown in [
            "quickstart",
            "uninstall",
            "hub",
            "client",
            "demo",
            "collisions",
        ] {
            assert!(listed.iter().any(|name| name == shown), "{shown} hidden");
        }
        assert!(!all.contains("  skill-workflow ") && !all.contains("[experimental]"));
        for name in &listed {
            assert!(
                all.contains(&format!("  {name} ")),
                "{name} missing from help --all"
            );
        }
        let argv = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(is_help_all(&argv(&["agentscm", "help", "--all"])));
        assert!(!is_help_all(&argv(&["agentscm", "hub", "--all"])));
    }

    #[test]
    fn leading_quickstart_flags_start_quickstart() {
        let argv = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        let out = with_default_quickstart(argv(&["agentscm", "--hub-url", "https://h"]));
        assert_eq!(out[1], "quickstart");
        for same in [
            &["agentscm", "--version"][..],
            &["agentscm", "--no-telemetry", "hub"],
            &["agentscm", "hub"],
            &["agentscm"],
        ] {
            assert_eq!(with_default_quickstart(argv(same)), argv(same));
        }
    }

    #[test]
    fn a_stop_hook_parse_error_never_blocks() {
        let exit = |args: &[&str]| {
            let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
            let parsed = std::thread::Builder::new()
                .stack_size(4 * 1024 * 1024)
                .spawn(move || parse_cli(argv))
                .unwrap()
                .join()
                .unwrap();
            match parsed {
                ParsedCli::Exit(code) => code,
                _ => panic!("expected a parse error"),
            }
        };
        let stop = [
            "agentscm",
            "skill-workflow",
            "claude-stop",
            "--no-such-flag",
        ];
        assert_eq!(exit(&stop), 1);
        assert_eq!(exit(&["agentscm", "quikstart"]), 2);
    }

    #[tokio::test]
    async fn reconciliation_read_commands_never_initialize_a_missing_data_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let data = temporary.path().join("missing-data");
        for command in ["status", "lookup"] {
            let mut arguments = vec![
                "agentscm",
                "--data-dir",
                data.to_str().unwrap(),
                "git-reconcile",
                command,
            ];
            if command == "lookup" {
                arguments.push("not-retained");
            }
            // Debug builds of the derived parser need more than a test thread's stack, as in
            // `parse_cli_on_bounded_stack`.
            let cli = std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .stack_size(4 * 1024 * 1024)
                    .spawn_scoped(scope, || Cli::try_parse_from(arguments).unwrap())
                    .unwrap()
                    .join()
                    .unwrap()
            });
            assert!(run(cli).await.is_err());
            assert!(
                !data.exists(),
                "read dispatch must not eagerly open writable stores"
            );
        }
    }
}
