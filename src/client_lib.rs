//! Client commands and local services shared by the CLI and its experimental handlers.
#![cfg_attr(not(unix), allow(dead_code))]
mod autopsy_cli;
#[cfg(unix)]
pub mod change_capture_cli;
#[cfg(unix)]
pub mod change_capture_client;
mod checkout_policy;
pub mod client_cli;
pub mod client_config;
mod client_control;
mod client_cooperation;
mod client_daemon;
#[cfg(unix)]
mod client_feedback;
mod client_journal;
mod client_mcp;
mod client_mcp_shim;
mod client_plugin;
mod client_service;
mod client_session;
mod client_setup;
mod client_status;
mod client_update;
pub mod client_uri;
mod client_watcher;
pub mod cloud_cli;
#[cfg(unix)]
mod continuity_cli;
#[cfg(unix)]
mod continuity_remote;
mod demo_cli;
mod deployed_cli;
mod digest_cli;
pub mod discovery_slice;
pub mod distribution;
#[cfg(unix)]
mod git_collisions_cli;
pub mod hook_cli;
mod hook_report;
pub mod hub_cli;
mod init_cli;
mod intent_cli;
#[cfg(unix)]
mod intent_review_cli;
#[cfg(unix)]
mod local_service;
#[cfg(unix)]
pub mod managed_work;
mod message_wait;
#[cfg(unix)]
mod open_cli;
mod promise_cli;
mod prompt;
#[cfg(unix)]
pub mod publish_cli;
mod quickstart;
pub(crate) mod repo_constraints;
pub mod savings_ledger;
mod slack_cli;
mod style;
mod team_cli;
pub mod telemetry;
mod telemetry_cli;
pub mod thrash_breaker;
#[cfg(unix)]
mod walkthrough_cli;
mod why_cli;
mod work_cli;
mod writer_worktree;

use agentscm::Result;
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::PathBuf;
#[derive(Debug, Subcommand)]
pub enum ClientCommand {
    /// Prepare local task context, checks and publication drafts during a disconnection.
    #[cfg(unix)]
    Continuity(continuity_cli::ContinuityArgs),
    /// Author and inspect durable local source-bound change walkthroughs.
    #[cfg(unix)]
    Walkthrough {
        #[command(subcommand)]
        command: walkthrough_cli::WalkthroughCommand,
    },
    /// Removed: the menu bar app. Kept so an old Start at Login entry cleans itself up.
    #[command(hide = true)]
    Tray(quickstart::RetiredTrayArgs),
    /// Stop a legacy local dashboard with --stop; opening it is no longer supported.
    #[cfg(unix)]
    Open(open_cli::OpenArgs),
    /// Inspect or change pseudonymous product telemetry.
    Telemetry {
        #[command(subcommand)]
        command: telemetry_cli::TelemetryCommand,
    },
    /// Warn when in-flight Git branches or worktrees touch the same files.
    #[cfg(unix)]
    Collisions(git_collisions_cli::CollisionsArgs),
    /// Replay your own recent Claude Code sessions through the hub's contested-file rule: a
    /// local, read-only report of how often two of them touched the same file.
    Autopsy(autopsy_cli::AutopsyArgs),
    /// Run explicitly configured authenticated team operations.
    #[command(hide = true)]
    Team {
        #[command(subcommand)]
        command: team_cli::TeamCommand,
    },
    /// Try AgentSCM with no setup: simulate three agents against a throwaway local hub, using
    /// file names from this Git repository. Never writes to the repository.
    Demo(demo_cli::DemoArgs),
    /// Guided setup: optionally start or connect a hub and
    /// set up coding agents with `client setup`. Asks before every change; `agentscm uninstall`
    /// undoes it.
    Quickstart(quickstart::QuickstartArgs),
    /// Check for a newer signed AgentSCM release and update ~/.agentscm/bin/agentscm.
    Update(client_update::UpdateArgs),
    /// Undo what `agentscm quickstart` recorded: client connections, plugin and MCP entries, the
    /// program copy and a local hub.
    Uninstall(quickstart::UninstallArgs),
    /// Agent hook client: reads the hook JSON on stdin, asks the hub, prints the agent's reply.
    /// Always exits 0 and fails open. Usage: `agentscm hook
    /// <claude|codex|cursor|copilot|gemini|droid|qwen|junie|crush|grok|antigravity> --client-connection` (what `client setup` writes; hub, repository and token come from the
    /// saved connection), or `agentscm hook <agent|generic> [--hub-url URL] [--repo OWNER/NAME]`
    /// with the token from AGENTSCM_HUB_TOKEN(_FILE) or hub.json.
    Hook(hook_cli::HookArgs),
    /// Claude Code's background hook: waits at the Hub for a message to this session and wakes
    /// the session with it (exit 2); exits 0 otherwise. `client setup` installs it.
    #[command(hide = true)]
    HookWait(message_wait::HookWaitArgs),
    /// Run optional feedback only when the configured Hub admits the enrolled reporter.
    #[cfg(unix)]
    #[command(hide = true)]
    Feedback(client_feedback::FeedbackArgs),
    /// Write this Git repository's shared agent instructions (AGENTS.md and the files that point
    /// each agent at it). Hooks and MCP come from `agentscm client setup` on each machine.
    InitRepo(init_cli::InitArgs),
    /// Bind or diagnose a checkout's connection to an existing coordination Hub.
    Client {
        #[command(subcommand)]
        command: client_cli::ClientCommand,
    },
    /// Headless cloud environment setup and zero-binary HTTP hook helpers.
    Cloud {
        #[command(subcommand)]
        command: cloud_cli::CloudCommand,
    },
    /// Create a local branded Codex plugin marketplace for this installed executable.
    ClientPlugin(client_plugin::PluginArgs),
    /// Retired (#353): says what replaced plain work intents. As an installed hook it exits 0.
    Intent(intent_cli::IntentArgs),
    /// Run a trusted-local, pinned skill intent review operation from JSON stdin.
    #[cfg(unix)]
    IntentReview(intent_review_cli::IntentReviewArgs),
    /// Record on the forge that a commit is live in an environment, from a deploy script.
    Deployed(deployed_cli::DeployedArgs),
    /// Show the Work recorded for a commit, a file or a line, with its decisions.
    Why(why_cli::WhyArgs),
    /// Coordinate durable engineering work, claims and resumable check-ins.
    Work {
        #[command(subcommand)]
        command: work_cli::WorkCommand,
    },
    /// Read your stale unfinished Work and repeated collisions, and switch its weekly delivery.
    Digest {
        #[command(subcommand)]
        command: digest_cli::DigestCommand,
    },
    /// Read durable promises and submit advisory agent proposals or reports.
    Promise {
        #[command(subcommand)]
        command: promise_cli::PromiseCommand,
    },
    /// Package this executable and its compiled notices into a new local bundle.
    #[command(hide = true)]
    PackageNative {
        output: PathBuf,
        /// Copy a separately built portable verifier without executing it.
        #[arg(long, value_name = "EXECUTABLE")]
        portable_verifier: Option<PathBuf>,
    },
}
pub async fn run(command: ClientCommand, no_telemetry: bool) -> Result<i32> {
    match command {
        ClientCommand::Tray(_) => quickstart::retired_tray()?,
        #[cfg(unix)]
        ClientCommand::Open(args) => open_cli::run(args).await?,
        #[cfg(unix)]
        ClientCommand::Continuity(args) => {
            let code = continuity_cli::run(args).await?;
            if code != 0 {
                return Ok(code);
            }
        }
        ClientCommand::Telemetry { command } => {
            match telemetry_cli::run(command, no_telemetry).await? {
                telemetry_cli::Output::Value(value) => print_json(&value),
                telemetry_cli::Output::Quiet => {}
            }
        }
        #[cfg(unix)]
        ClientCommand::Collisions(args) => git_collisions_cli::run(args)?,
        ClientCommand::Autopsy(args) => autopsy_cli::run(args)?,
        ClientCommand::Team { command } => team_cli::run(command).await?,
        #[cfg(unix)]
        ClientCommand::Walkthrough { command } => print_json(&walkthrough_cli::run(command)?),
        ClientCommand::Hook(args) => hook_cli::run(args).await,
        ClientCommand::HookWait(args) => message_wait::run(args).await,
        #[cfg(unix)]
        ClientCommand::Feedback(args) => client_feedback::run(args),
        ClientCommand::InitRepo(args) => init_cli::run(args)?,
        ClientCommand::Client { command } => client_cli::run(command).await?,
        ClientCommand::Cloud { command } => cloud_cli::run(command).await?,
        ClientCommand::ClientPlugin(args) => client_plugin::run(args)?,
        ClientCommand::Intent(args) => intent_cli::run(args).await?,
        #[cfg(unix)]
        ClientCommand::IntentReview(args) => print_json(&intent_review_cli::run(args)?),
        ClientCommand::Deployed(args) => deployed_cli::run(args).await?,
        ClientCommand::Why(args) => print_json(&why_cli::run(args).await?),
        ClientCommand::Work { command } => work_cli::run(command).await?,
        ClientCommand::Digest { command } => digest_cli::run(command).await?,
        ClientCommand::Promise { command } => promise_cli::run(command).await?,
        ClientCommand::Demo(args) => demo_cli::run(args).await?,
        ClientCommand::Quickstart(args) => {
            let code = quickstart::run(args).await?;
            if code != 0 {
                return Ok(i32::from(code));
            }
        }
        ClientCommand::Update(args) => client_update::run_cli(args).await?,
        ClientCommand::Uninstall(args) => quickstart::uninstall(args).await?,
        ClientCommand::PackageNative {
            output,
            portable_verifier,
        } => {
            let manifest = match portable_verifier {
                Some(verifier) => distribution::package_native_with_verifier(&output, &verifier)?,
                None => distribution::package_native(&output)?,
            };
            print_json(&json!({"ok": true, "manifest": manifest}));
        }
    }
    Ok(0)
}
pub fn telemetry_feature(command: &ClientCommand) -> Option<telemetry::Feature> {
    use telemetry::Feature;
    match command {
        ClientCommand::Quickstart(_) => Some(Feature::Quickstart),
        ClientCommand::Uninstall(_) => Some(Feature::Uninstall),
        ClientCommand::InitRepo(_) => Some(Feature::InitRepo),
        #[cfg(unix)]
        ClientCommand::Collisions(_) => Some(Feature::Collisions),
        ClientCommand::Autopsy(_) => Some(Feature::Autopsy),
        ClientCommand::Intent(args) if intent_cli::telemetry_action(args) => Some(Feature::Intent),
        ClientCommand::Work { command } if work_cli::telemetry_action(command) => {
            Some(Feature::Work)
        }
        ClientCommand::Team { command } if team_cli::telemetry_action(command) => {
            Some(Feature::Team)
        }
        _ => None,
    }
}

pub fn verified_install_command(command: &ClientCommand) -> bool {
    #[cfg(unix)]
    if matches!(command, ClientCommand::Feedback(_)) {
        return false;
    }
    if matches!(
        command,
        ClientCommand::Update(args) if args.background || args.refresh_only || args.complete_swap
    ) {
        return false;
    }
    !matches!(
        command,
        ClientCommand::Demo(_)
            | ClientCommand::Hook(_)
            | ClientCommand::HookWait(_)
            | ClientCommand::Telemetry {
                command: telemetry_cli::TelemetryCommand::Off
                    | telemetry_cli::TelemetryCommand::Send
            }
    )
}

fn print_json(value: &Value) {
    println!("{value}");
}

pub fn enables_telemetry(command: &ClientCommand) -> bool {
    matches!(
        command,
        ClientCommand::Telemetry {
            command: telemetry_cli::TelemetryCommand::On
        }
    )
}
pub fn is_mcp(command: &ClientCommand) -> bool {
    matches!(
        command,
        ClientCommand::Client {
            command: client_cli::ClientCommand::Mcp(_)
        }
    )
}

pub fn maybe_spawn_background_maintenance() {
    client_update::maybe_spawn_background_maintenance();
}

pub fn triggers_background_maintenance(command: &ClientCommand) -> bool {
    #[cfg(unix)]
    if matches!(
        command,
        ClientCommand::Feedback(_)
            | ClientCommand::ClientPlugin(_)
            | ClientCommand::Client {
                command: client_cli::ClientCommand::Setup(_)
            }
    ) {
        return false;
    }
    !matches!(
        command,
        ClientCommand::Update(_)
            | ClientCommand::Hook(_)
            | ClientCommand::HookWait(_)
            | ClientCommand::Intent(_)
            | ClientCommand::Quickstart(_)
            | ClientCommand::Uninstall(_)
            | ClientCommand::PackageNative { .. }
            | ClientCommand::Tray(_)
            | ClientCommand::Telemetry {
                command: telemetry_cli::TelemetryCommand::Off
                    | telemetry_cli::TelemetryCommand::Send
            }
            | ClientCommand::Cloud {
                command: cloud_cli::CloudCommand::Init(_)
            }
            | ClientCommand::Client {
                command: client_cli::ClientCommand::Run { .. }
                    | client_cli::ClientCommand::Service { .. }
                    | client_cli::ClientCommand::Remove(_)
                    | client_cli::ClientCommand::Renew(_)
                    | client_cli::ClientCommand::AutoConnect(_)
                    | client_cli::ClientCommand::ConnectUri(_)
            }
    )
}
