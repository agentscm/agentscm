//! Manage private checkout-bound Hub connections for repository-neutral client plugins.

use std::path::{Component, Path, PathBuf};

use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{Value, json};

use agentscm::hub::forge_http::{self, check_base_url, send};
use agentscm::hub::store::unix_now;
use agentscm::{Error, Result};

use crate::client_config::{
    Connection, RetiredFile, canonical_root, is_current, load, origin_identity, owned_token_path,
    remove_unreferenced_owned_file, update,
};
use crate::hub_cli::{HubAuth, Provider, call, has_session, load_session, map_hub_error, sign_in};

pub(crate) mod computer;
use crate::intent_cli::valid_repo;
use crate::prompt::Ui;
pub(crate) use computer::{
    RENEW_BEFORE_SECONDS, account_generation, attention, auto_connect_command, due,
    reconnect_after_account_change, reconnect_required, refreshed_token, renew_after_sign_in,
    renew_command, renewed_in_place, token_expired,
};
// The local Hub page, quickstart and the macOS tray enroll from outside the client.
pub(crate) use computer::enroll;

const TOKEN_BYTES: u64 = 16 * 1024;
/// Hub maximum, for a token minted with a session (no computer credential, or an older Hub).
/// Nothing renews those; a computer's tokens last 24 hours and are renewed before they end.
const AGENT_TOKEN_TTL: i64 = agentscm::hub::store::MAX_AGENT_TOKEN_TTL_SECONDS;
const REPLY_BYTES: usize = 64 * 1024;

fn invalid(message: &str) -> Error {
    Error::Invalid(message.to_owned())
}

#[derive(Debug, Subcommand)]
pub enum ClientCommand {
    /// Run native report retries, qualified exit observation and dependency refresh in the foreground.
    Run {
        /// Run as the on-demand daemon hooks spawn for this Hub: relay hooks, exit when idle.
        #[arg(long, value_name = "HUB", hide = true)]
        on_demand: Option<String>,
    },
    /// Start, stop or inspect this computer's native maintenance service.
    Service {
        #[command(subcommand)]
        command: crate::client_service::ServiceCommand,
    },
    /// Verify and save a checkout-bound Hub connection.
    Connect(ConnectArgs),
    /// Connect this checkout and install hooks for one local coding agent.
    Setup(SetupArgs),
    /// List saved connections without reading or printing token contents.
    List,
    /// Remove the connection for a checkout.
    Remove(RemoveArgs),
    /// Verify the saved connection for a checkout against its Hub.
    Check(RootArgs),
    /// Show a sanitized, machine-readable status snapshot for native integrations.
    Status(StatusArgs),
    /// Inspect onboarding proof, or classify a captured native-host error locally.
    Doctor(DoctorArgs),
    /// Serve the checkout-bound Hub MCP transport over standard input/output.
    Mcp(McpArgs),
    /// Control silent completion reporting for one saved checkout connection.
    Reporting {
        #[command(subcommand)]
        command: ReportingCommand,
    },
    /// Renew this checkout's agent token with this computer's credential when it is due.
    #[command(hide = true)]
    Renew(RenewArgs),
    /// Connect this checkout through a Hub with auto-connect on; prints one JSON result.
    #[command(hide = true)]
    AutoConnect(AutoConnectArgs),
    /// Handle an `agentscm://connect?hub=<origin>` deep link with origin trust enforcement.
    ConnectUri(ConnectUriArgs),
}

#[derive(Debug, Subcommand)]
pub enum ReportingCommand {
    /// Enable completion reporting for native hooks and the Hub MCP proxy.
    On(RootArgs),
    /// Disable completion reporting.
    Off(RootArgs),
    /// Print only `on` or `off` for the selected checkout.
    Status(RootArgs),
}

#[derive(Debug, Default, Args)]
pub struct ConnectArgs {
    /// Hub URL, such as https://hub.example.com (default: AGENTSCM_HUB, then the only saved Hub).
    #[arg(long)]
    pub(crate) hub: Option<String>,
    /// Forge repository as owner/name (default: read from the checkout's origin remote).
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// File holding an agent token to use instead of creating one with your Hub sign-in.
    #[arg(long)]
    pub(crate) token_file: Option<PathBuf>,
    /// Forge sign-in provider (inferred for github.com and gitlab.com).
    #[arg(long, value_enum)]
    pub(crate) provider: Option<Provider>,
    /// Checkout root, or any existing path inside it (default: current directory).
    #[arg(long)]
    pub(crate) root: Option<PathBuf>,
    /// Replace a different connection already bound to this checkout.
    #[arg(long)]
    pub(crate) replace: bool,
    /// Give this linked worktree its own connection instead of using its main checkout's.
    #[arg(long)]
    pub(crate) own_connection: bool,
    /// Refuse instead of starting a browser or device sign-in (quickstart with `--yes` or no terminal).
    #[arg(skip)]
    pub(crate) no_sign_in: bool,
    /// Auto-connect from a hook: only this computer's credential, no sign-in, nothing printed.
    #[arg(skip)]
    pub(crate) auto: bool,
    /// Suppress progress output on stdout without refusing an existing connection.
    #[arg(skip)]
    pub(crate) quiet: bool,
    /// A token auto-connect already minted, so connect uses it instead of minting.
    #[arg(skip)]
    pub(crate) minted: Option<Preminted>,
}

/// A minted token handed to connect; its secret never reaches Debug output.
pub(crate) struct Preminted(Minted);

impl std::fmt::Debug for Preminted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Preminted({})", self.0.id)
    }
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    /// Coding agent whose native hooks should be installed, or `mcp` for any other agent with
    /// an MCP client.
    #[arg(long, value_enum)]
    agent: SetupAgent,
    /// Write the agent's hooks, MCP entry and skill into this checkout only, not your user
    /// configuration, so they run only here. Claude Code is always set up through its
    /// user-scope plugin, and Codex hooks always come from one.
    #[arg(long)]
    checkout_only: bool,
    /// Print each file's diff before it is written.
    #[arg(long)]
    diff: bool,
    #[command(flatten)]
    connect: ConnectArgs,
}

/// What `client setup --agent` takes: a natively wired agent, or `mcp` for an agent AgentSCM has
/// no hooks for, which gets the skill and an MCP entry to paste.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetupAgent {
    Native(crate::client_setup::Agent),
    Mcp,
}

impl clap::ValueEnum for SetupAgent {
    fn value_variants<'a>() -> &'a [Self] {
        static VARIANTS: std::sync::LazyLock<Vec<SetupAgent>> = std::sync::LazyLock::new(|| {
            <crate::client_setup::Agent as clap::ValueEnum>::value_variants()
                .iter()
                .map(|agent| SetupAgent::Native(*agent))
                .chain([SetupAgent::Mcp])
                .collect()
        });
        &VARIANTS
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        match self {
            Self::Native(agent) => clap::ValueEnum::to_possible_value(agent),
            Self::Mcp => Some(clap::builder::PossibleValue::new("mcp")),
        }
    }
}

#[derive(Debug, Args)]
pub struct AutoConnectArgs {
    #[command(flatten)]
    checkout: RootArgs,
    /// The agent whose hook asked, recorded on the connection like `client setup` records it.
    #[arg(long)]
    agent: Option<String>,
}

#[derive(Debug, Args)]
pub struct RootArgs {
    /// Checkout root, or any existing path inside it (default: current directory).
    #[arg(long)]
    root: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct McpArgs {
    /// Checkout root, or any existing path inside it (default: current directory).
    #[arg(long)]
    root: Option<PathBuf>,
    /// Serve in this process; the managed install's shim runs the installed binary with this.
    #[arg(long, hide = true)]
    direct: bool,
}

#[derive(Debug, Args)]
pub struct RenewArgs {
    #[command(flatten)]
    checkout: RootArgs,
    /// Identity of the managed token that could not be used.
    #[arg(long, hide = true)]
    recover_token: Option<String>,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Exact configured checkout selected from any existing path inside it.
    #[arg(long)]
    root: Option<PathBuf>,
    /// Perform bounded authenticated Hub checks (default; kept for compatibility).
    #[arg(long, conflicts_with = "offline")]
    check: bool,
    /// Skip online Hub reachability and authentication checks; inspect local state only.
    #[arg(long)]
    offline: bool,
    /// Print the stable versioned JSON contract.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Native coding-agent name (default: the checkout's only agent).
    #[arg(long)]
    agent: Option<String>,
    /// Actual native hook session ID; omit for blockers before a session can start.
    #[arg(long)]
    session: Option<String>,
    /// Read up to 64 KiB of captured host diagnostics from stdin; only a blocker category leaves this machine.
    #[arg(long)]
    diagnostic_stdin: bool,
    /// Print the Hub's onboarding reply as JSON instead of a summary.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    checkout: RootArgs,
}

#[derive(Debug, Args)]
pub struct RemoveArgs {
    /// Exact absolute registered root (default: current directory); it may no longer exist.
    #[arg(long)]
    root: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ConnectUriArgs {
    /// Deep link URI (`agentscm://connect?hub=<origin>`).
    uri: String,
    /// Explicitly confirm connecting to an unknown third-party Hub origin.
    #[arg(long)]
    confirm: bool,
    /// Evaluate the URI and trust policy without starting interactive sign-in.
    #[arg(long)]
    dry_run: bool,
    /// Print the structured JSON outcome instead of a human summary.
    #[arg(long)]
    json: bool,
}

pub(crate) async fn run(command: ClientCommand) -> Result<()> {
    if !matches!(
        command,
        ClientCommand::Mcp(_)
            | ClientCommand::Renew(_)
            | ClientCommand::AutoConnect(_)
            | ClientCommand::ConnectUri(_)
            | ClientCommand::Run { .. }
            | ClientCommand::Service { .. }
    ) {
        crate::hub_cli::ask_auto_connect_unasked();
    }
    match command {
        ClientCommand::Run { on_demand: None } => crate::client_cooperation::run().await,
        ClientCommand::Run {
            on_demand: Some(hub),
        } => crate::client_cooperation::run_on_demand(hub).await,
        ClientCommand::Service { command } => crate::client_service::run(command).await,
        ClientCommand::Connect(args) => {
            let root = selected_root(args.root.as_deref())?;
            let ui = Ui { yes: false };
            connect(args, root.clone(), terminal_wait(&ui).as_ref()).await?;
            offer_instructions(&root, false);
            Ok(())
        }
        ClientCommand::Setup(args) => {
            let root = selected_root(args.connect.root.as_deref())?;
            let ui = Ui { yes: false };
            // Never a build directory or npm cache: the user-wide plugin outlives this run.
            let program = crate::quickstart::setup_program()?;
            let scope = if args.checkout_only {
                crate::client_setup::Scope::Checkout
            } else {
                crate::client_setup::Scope::User
            };
            // Checked before connecting, written after, so a failed connect leaves nothing.
            let agents = match args.agent {
                SetupAgent::Native(agent) => vec![(agent, scope)],
                SetupAgent::Mcp => {
                    crate::client_setup::check_mcp_only(&root, scope)?;
                    Vec::new()
                }
            };
            setup(
                &agents,
                args.connect,
                root.clone(),
                &program,
                terminal_wait(&ui).as_ref(),
                args.diff,
            )
            .await?;
            let snippets = match args.agent {
                SetupAgent::Mcp => Some(crate::client_setup::install_mcp_only(
                    &root, &program, scope, args.diff,
                )?),
                SetupAgent::Native(_) => None,
            };
            if let Some(snippets) = snippets {
                println!("Add this MCP server to your agent's configuration:\n\n{snippets}");
                println!(
                    "This agent gets advice only: without hooks, AgentSCM cannot refuse its edits."
                );
            }
            if crate::client_service::auto_setup_requested()? {
                let _installer = crate::quickstart::manifest::acquire_lease()?;
                crate::client_service::setup(&std::env::current_exe()?).await?;
            }
            offer_instructions(&root, args.diff);
            report_unwired(&root, &configured_agents(&root));
            Ok(())
        }
        ClientCommand::List => list(),
        ClientCommand::Remove(args) => remove(args).await,
        ClientCommand::Check(args) => check(args).await,
        ClientCommand::Status(args) => status(args).await,
        ClientCommand::Doctor(args) => doctor(args).await,
        ClientCommand::Mcp(args) => {
            if !args.direct
                && let Some(target) = crate::client_mcp_shim::target()
                && let Some(result) = crate::client_mcp_shim::run(&target)
            {
                return result;
            }
            crate::client_mcp::run(args.root.as_deref()).await
        }
        ClientCommand::Reporting { command } => reporting(command),
        ClientCommand::Renew(args) => {
            renew_command(
                &selected_root(args.checkout.root.as_deref())?,
                args.recover_token.as_deref(),
            )
            .await
        }
        ClientCommand::AutoConnect(args) => {
            let root = selected_root(args.checkout.root.as_deref())?;
            auto_connect_command(&root, args.agent.as_deref()).await
        }
        ClientCommand::ConnectUri(args) => connect_uri(args).await,
    }
}

async fn connect_uri(args: ConnectUriArgs) -> Result<()> {
    let config = crate::hub_cli::config_dir()?;
    let outcome = crate::client_uri::evaluate_connect_uri(&args.uri, &config, args.confirm)?;
    if outcome.status == crate::client_uri::ConnectUriStatus::ConfirmationRequired {
        if args.json {
            println!("{}", serde_json::to_string_pretty(&outcome)?);
        }
        return Err(invalid(&format!(
            "{}; re-run with --confirm to continue",
            outcome.message
        )));
    }
    if args.dry_run {
        if args.json {
            println!("{}", serde_json::to_string_pretty(&outcome)?);
        } else {
            println!("{} ({})", outcome.origin, outcome.message);
        }
        return Ok(());
    }
    let who = crate::hub_cli::sign_in_for_setup(&outcome.origin, None).await?;
    if args.json {
        let mut value = serde_json::to_value(&outcome)?;
        value["signed_in_as"] = json!(who);
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("Connected {} as {}.", outcome.origin, who);
    }
    Ok(())
}

/// Onboarding's last step after `client setup` or `client connect`: the checkout's agent
/// instructions, previewed and offered for the agents set up here.
fn offer_instructions(root: &Path, diff: bool) {
    crate::init_cli::offer_after_setup(root, &configured_agents(root), diff);
}

/// The agents set up in the checkout at `root`, as the connection it uses records them: its own,
/// or its main clone's for a linked worktree that reuses it.
fn configured_agents(root: &Path) -> Vec<String> {
    load()
        .ok()
        .and_then(|saved| {
            crate::client_config::connection_for_checkout(&saved, root)
                .map(|(connection, _)| connection.agents.clone())
        })
        .unwrap_or_default()
}

/// Says which coding agents are installed on this computer without an AgentSCM setup, so an
/// agent installed after setup does not stay unconnected unnoticed.
fn report_unwired(root: &Path, configured: &[String]) {
    for line in crate::quickstart::detect::unwired_notice(root, configured) {
        println!("{line}");
    }
}

async fn status(args: StatusArgs) -> Result<()> {
    let root = args
        .root
        .as_deref()
        .map(|root| connected_root(Some(root)))
        .transpose()?;
    let _ = args.check;
    let snapshot = crate::client_status::snapshot_for(!args.offline, root.as_deref()).await?;
    let resident = match crate::client_service::status() {
        Ok(status) => serde_json::to_value(status)?,
        Err(_) => {
            serde_json::json!({"coverage":"unknown","next_action":"Run agentscm client service status to inspect retained recovery state."})
        }
    };
    let cooperation = match crate::hub_cli::config_dir().and_then(|config| {
        let journal = crate::client_journal::inspect(&config)?;
        let contexts = crate::client_session::contexts(&config)?;
        let disposition = |name: &str| {
            journal
                .records
                .iter()
                .filter(|record| record.payload["disposition"] == name)
                .count()
        };
        let revoked = contexts.contexts.iter().filter(|context| context.revoked).count();
        Ok(serde_json::json!({
            "context_coverage": if contexts.complete() { "complete" } else { "incomplete" },
            "context_stalled": contexts.stalled,
            "context_truncated": contexts.truncated,
            "journal_pending": journal.records.iter().filter(|record| !record.payload["disposition"].is_string()).count(),
            "journal_full": journal.full(),
            "journal_retained": journal.records.iter().filter(|record| record.payload["disposition"].is_string()).count(),
            "journal_stalled": journal.stalled + disposition("revoked") + disposition("changed") + disposition("superseded"),
            "journal_unknown_schema_or_corrupt": journal.stalled,
            "revoked_contexts": revoked,
            "terminal_contexts": contexts.contexts.iter().filter(|context| context.terminal).count(),
            "exit_ineligible_contexts": contexts.contexts.iter().filter(|context| context.exit_ineligible && !context.terminal).count(),
            "next_action": if journal.full() || journal.stalled != 0 || !contexts.complete() {
                Some("Retain the native journal and session records for recovery; do not delete uncertain attempts. Repair connection or file-access problems and retry; full unresolved journals require support before new native operations.")
            } else { None },
        }))
    }) {
        Ok(value) => value,
        Err(_) => {
            serde_json::json!({"coverage":"unknown","next_action":"Inspect retained native journal and session records; nothing was removed."})
        }
    };
    let savings = match crate::hub_cli::config_dir() {
        Ok(config) => crate::savings_ledger::summarize_windows(
            &config,
            u64::try_from(unix_now()).unwrap_or(0),
        ),
        Err(error) => crate::savings_ledger::LedgerOverview::unreadable(format!(
            "config directory unavailable: {error}"
        )),
    };
    if args.json {
        let mut value = serde_json::to_value(&snapshot)?;
        value["resident"] = resident;
        value["cooperation"] = cooperation;
        value["runtime_savings"] = serde_json::to_value(&savings)?;
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    println!("Native resident: {}", serde_json::to_string(&resident)?);
    if let Some(proxies) = resident["stale_mcp_proxies"].as_array() {
        let current_ver = resident["installed_version"]
            .as_str()
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        for proxy in proxies {
            let pid = proxy["pid"].as_u64().unwrap_or(0);
            let version = proxy["running_version"].as_str().unwrap_or("unknown");
            println!(
                "  stale MCP proxy: {}; restart that agent session to use the current binary",
                format_stale_proxy(pid, proxy["session"].as_str(), version, current_ver)
            );
        }
    }
    println!(
        "Native cooperation: {}",
        serde_json::to_string(&cooperation)?
    );
    for line in format_runtime_savings(&savings) {
        println!("{line}");
    }
    if snapshot.connections.is_empty() {
        println!("No client connections configured.");
    }
    for connection in snapshot.connections {
        let now = unix_now();
        println!(
            "{}  {}  {}",
            connection.root.display(),
            connection.repository,
            connection.hub,
        );
        println!(
            "  binding: {}; token: {}; Hub: {}",
            label(&connection.binding.state),
            match connection.credential.expires_at {
                Some(at) => format!(
                    "{}, {} {}",
                    label(&connection.credential.state),
                    if at < now { "expired" } else { "expires" },
                    crate::hub_cli::when(at, now)
                ),
                None => label(&connection.credential.state),
            },
            hub_check_text(&connection.hub_check, now),
        );
        println!("  connection: {}", connection.health.summary());
        if let Some(build) = connection.hub_check.build() {
            println!("  Hub build: {}", build.label());
        }
        println!(
            "  hook and MCP coverage: {}",
            coverage_text(connection.coverage)
        );
        if !connection.agents.is_empty() {
            println!("  configured agents: {}", connection.agents.join(", "));
        }
        for issue in &connection.helper_issues {
            println!("  helper: {issue}");
        }
        for activity in connection.recent_participation {
            println!(
                "  {}: {} (MCP={}, native={}); {}",
                activity.agent,
                activity.state,
                activity.mcp_verified,
                activity.native_verified,
                activity.next_action
            );
        }
    }
    Ok(())
}

fn format_runtime_savings(overview: &crate::savings_ledger::LedgerOverview) -> Vec<String> {
    use crate::savings_ledger::{SessionSavingsSummary, format_commas};
    if overview.status == "unreadable" {
        let reason = overview.note.as_deref().unwrap_or("ledger unreadable");
        return vec![format!("Local runtime savings: unknown ({reason})")];
    }
    let partial_suffix = if overview.status == "partial" {
        let detail = overview.note.clone().unwrap_or_else(|| {
            let word = if overview.skipped_lines == 1 {
                "line"
            } else {
                "lines"
            };
            format!("{} corrupt {word} skipped", overview.skipped_lines)
        });
        Some(format!("(partial: {detail})"))
    } else {
        None
    };
    if overview.all_time.total_events() == 0 {
        return vec![match partial_suffix {
            Some(suffix) => format!("Local runtime savings: none recorded yet {suffix}"),
            None => "Local runtime savings: none recorded yet".to_owned(),
        }];
    }
    let window_line = |label: &str, s: &SessionSavingsSummary, sessions: u64| {
        if s.total_events() == 0 {
            return format!("  {label:<8} none");
        }
        let mut parts = Vec::new();
        let mut push = |n: u64, sing: &str, plur: &str| {
            if n > 0 {
                parts.push(format!("{n} {}", if n == 1 { sing } else { plur }));
            }
        };
        push(s.discovery_slices, "discovery slice", "discovery slices");
        push(s.thrash_halts, "thrash halt", "thrash halts");
        push(s.ast_auto_merges, "AST auto-merge", "AST auto-merges");
        push(s.compact_vetoes, "compaction veto", "compaction vetoes");
        push(s.mcp_compacts, "0-tool MCP session", "0-tool MCP sessions");
        format!(
            "  {label:<8} Measured: {} ({sessions} {}) | Estimated: ~{} tokens avoided",
            parts.join(", "),
            if sessions == 1 { "session" } else { "sessions" },
            format_commas(s.est_tokens_saved),
        )
    };
    let header = match partial_suffix {
        Some(suffix) => format!("Local runtime savings {suffix}:"),
        None => "Local runtime savings:".to_owned(),
    };
    vec![
        header,
        window_line("7d", &overview.last_7d, overview.sessions_7d),
        window_line("30d", &overview.last_30d, overview.sessions_30d),
        window_line("all-time", &overview.all_time, overview.sessions_all_time),
    ]
}

fn coverage_text(coverage: crate::client_status::Coverage) -> &'static str {
    use crate::client_status::Coverage;
    match coverage {
        Coverage::Verified => "verified by the Hub (MCP and native hook)",
        Coverage::Partial => "partly verified; see the agent lines below",
        Coverage::Unverified => "not verified; the Hub has seen neither the MCP nor a native hook",
        Coverage::Unknown => "unknown; the Hub was not asked or did not answer",
    }
}

/// A status enum's stable snake_case name, as the JSON form spells it.
fn label(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(|text| text.replace('_', " ")))
        .unwrap_or_default()
}

fn hub_check_text(check: &crate::client_status::HubCheck, now: i64) -> String {
    use crate::client_status::HubCheck;
    match check {
        HubCheck::Skipped => "not checked (pass --check)".to_owned(),
        HubCheck::Valid {
            login, expires_at, ..
        } => format!(
            "signed in as {}, sign-in expires {}",
            crate::hub_cli::clean(login),
            crate::hub_cli::when(*expires_at, now)
        ),
        HubCheck::Rejected { .. } => "rejected the saved sign-in or token".to_owned(),
        HubCheck::Unavailable { .. } => "did not answer or answered with an error".to_owned(),
        HubCheck::InvalidResponse { .. } => "gave an answer AgentSCM could not read".to_owned(),
    }
}

/// Waiting for the GitHub App install needs someone at a terminal to press Enter.
fn terminal_wait(ui: &Ui) -> Option<AppWait<'_>> {
    use std::io::IsTerminal;
    (std::io::stdin().is_terminal() && std::io::stdout().is_terminal()).then_some(AppWait {
        ui,
        install_url: None,
    })
}

/// The one setup path, for `client setup` and quickstart: check every agent's files first so
/// nothing is minted for a setup that would be refused, connect the checkout, then install.
/// `program` is the stable executable the hooks and MCP entries run.
pub(crate) async fn setup(
    agents: &[(crate::client_setup::Agent, crate::client_setup::Scope)],
    args: ConnectArgs,
    root: PathBuf,
    program: &Path,
    wait: Option<&AppWait<'_>>,
    diff: bool,
) -> Result<()> {
    connect_inner(
        args,
        root,
        wait,
        Some(SetupInstallation {
            agents,
            program,
            diff,
        }),
    )
    .await
}

struct SetupInstallation<'a> {
    agents: &'a [(crate::client_setup::Agent, crate::client_setup::Scope)],
    program: &'a Path,
    diff: bool,
}

fn validate_setup_installation(setup: &SetupInstallation<'_>, root: &Path) -> Result<()> {
    validate_setup_program(setup.program)?;
    for (agent, scope) in setup.agents {
        crate::client_setup::preflight(*agent, root, setup.program, *scope)?;
    }
    Ok(())
}

fn install_setup(setup: &SetupInstallation<'_>, root: &Path, connection_root: &Path) -> Result<()> {
    // Recorded first, so `client remove` also takes out a plugin a failed install left behind.
    // The agent is recorded on the connection in use, which a worktree may share with its main clone.
    for (agent, scope) in setup.agents {
        if agent.is_hooked() {
            record_agent(connection_root, *agent)?;
        }
        crate::client_setup::install(*agent, root, setup.program, *scope, setup.diff)?;
        if (*scope == crate::client_setup::Scope::User
            || matches!(
                *agent,
                crate::client_setup::Agent::Claude | crate::client_setup::Agent::Codex
            ))
            && let Ok(config) = crate::hub_cli::config_dir()
        {
            crate::client_update::clear_agent_attention(&config, agent.name());
        }
    }
    Ok(())
}

/// Remembers which agents were set up in a checkout, so `client remove` can take them out.
fn record_agent(root: &Path, agent: crate::client_setup::Agent) -> Result<()> {
    let saved = load()?
        .into_iter()
        .find(|connection| connection.root == root)
        .ok_or_else(|| invalid("the client connection disappeared during setup; retry"))?;
    let name = agent.name().to_owned();
    if saved.agents.contains(&name) {
        return Ok(());
    }
    let mut replacement = saved.clone();
    replacement.agents.push(name);
    update(root, Some(&saved), Some(replacement))
}

pub(crate) fn lifecycle_lock() -> Result<std::fs::File> {
    lifecycle_lock_at(&crate::hub_cli::config_dir()?.join("agentscm/client-lifecycle.lock"))
}

fn lifecycle_lock_at(path: &Path) -> Result<std::fs::File> {
    crate::client_config::acquire_lock(path)
}

fn validate_setup_program(program: &Path) -> Result<()> {
    if !program.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(invalid(
            "the installed AgentSCM executable disappeared; reinstall it before client setup",
        ));
    }
    Ok(())
}

fn selected_root(given: Option<&Path>) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    canonical_root(given.unwrap_or(&cwd))
}

/// The root whose saved connection serves the selected checkout, found as hooks and the MCP
/// server find it: a linked worktree without a connection of its own uses its main checkout's.
/// Says so on standard error when that is another folder.
fn connected_root(given: Option<&Path>) -> Result<PathBuf> {
    let root = selected_root(given)?;
    let connections = load()?;
    match crate::client_config::connection_for_checkout(&connections, &root) {
        Some((connection, _)) if connection.root != root => {
            eprintln!(
                "This worktree uses the connection of {}.",
                connection.root.display()
            );
            Ok(connection.root.clone())
        }
        _ => Ok(root),
    }
}

/// Lexically absolute path for local removal. It does not require a live checkout or resolve
/// symlinks, so only the exact stored root can be selected.
fn removal_root(given: Option<&Path>) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let path = given.map_or_else(
        || cwd.clone(),
        |path| {
            if path.is_absolute() {
                path.to_owned()
            } else {
                cwd.join(path)
            }
        },
    );
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(part.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(invalid("--root is not a valid absolute path"));
                }
            }
        }
    }
    if !normalized.is_absolute() {
        return Err(invalid("--root is not a valid absolute path"));
    }
    Ok(normalized)
}

pub fn read_token(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options
        .open(path)
        .map_err(|_| invalid("cannot read token file"))?;
    let metadata = file
        .metadata()
        .map_err(|_| invalid("cannot inspect token file"))?;
    if !metadata.file_type().is_file() {
        return Err(invalid("token file must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(invalid(
                "token file must not be accessible by group or other users",
            ));
        }
    }
    let mut bytes = Vec::new();
    file.take(TOKEN_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > TOKEN_BYTES {
        return Err(invalid("token file is too large"));
    }
    let token = String::from_utf8(bytes)
        .map_err(|_| invalid("token file is not valid UTF-8"))?
        .trim()
        .to_owned();
    if token.is_empty() {
        return Err(invalid("token file is empty"));
    }
    Ok(token)
}

/// Saves a managed token durably: temp file, fsync, rename and a directory fsync, so a crash or
/// a concurrent reader sees the whole token or none, never a partial file. Refuses an existing
/// path (token paths are unique per server token) and never echoes the secret in an error.
fn write_owned_token(path: &Path, token: &str) -> Result<()> {
    if path.symlink_metadata().is_ok() {
        return Err(invalid(
            "managed token path already exists or cannot be created",
        ));
    }
    crate::hub_cli::write_private(path, &format!("{token}\n"))
        .map_err(|_| invalid("managed token could not be saved durably"))
}

/// Agent token from `AGENTSCM_CLOUD_TOKEN` or `AGENTSCM_TOKEN` for headless cloud sandboxes.
fn env_token() -> Option<String> {
    for var in ["AGENTSCM_CLOUD_TOKEN", "AGENTSCM_TOKEN"] {
        if let Ok(value) = std::env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

struct Verified {
    token_id: Option<String>,
    repository: String,
    provider: String,
    host: String,
    login: String,
    expires_at: i64,
}

impl Verified {
    /// "jhawlwut (GitHub)", as `hub login` names a sign-in.
    fn who(&self) -> String {
        match self.provider.as_str() {
            "github" => format!("{} (GitHub)", self.login),
            "gitlab" => format!("{} (GitLab)", self.login),
            _ => format!("{}:{}@{}", self.provider, self.login, self.host),
        }
    }
}

/// Only a token this client minted through this computer's credential renews. A token file given
/// to `client setup`, or one minted with a bare sign-in session (a Hub without computers), never does.
fn renews(connection: &Connection) -> bool {
    connection.owned_token_id.is_some()
        && crate::hub_cli::saved_device(&connection.hub)
            .ok()
            .flatten()
            .is_some()
}

/// The first lines of setup or connect: what is being set up, against which Hub, and who it
/// signed in as.
fn report_connection(
    setup: Option<&SetupInstallation<'_>>,
    connection: &Connection,
    verified: &Verified,
) {
    // Host with any port, so two local Hubs stay apart.
    let host = reqwest::Url::parse(&connection.hub)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?;
            Some(
                url.port()
                    .map_or(host.to_owned(), |port| format!("{host}:{port}")),
            )
        })
        .unwrap_or_else(|| connection.hub.clone());
    let what = setup_labels(setup).map_or_else(
        || "AgentSCM connect".to_owned(),
        |labels| format!("AgentSCM setup · {labels}"),
    );
    println!("{}", crate::style::bold(&format!("{what} · {host}")));
    let note = format!(
        "for {} · {}",
        connection.repo,
        token_note(connection, verified)
    );
    let who = format!("Signed in as {}", verified.who());
    println!("{}", crate::style::row('✓', &who, &note));
}

fn token_note(connection: &Connection, verified: &Verified) -> String {
    let expires = crate::hub_cli::when(verified.expires_at, unix_now());
    if renews(connection) {
        format!(
            "renews automatically (expires {expires}; if renewal fails, run `agentscm client renew`)"
        )
    } else {
        format!("token expires {expires}")
    }
}

fn setup_labels(setup: Option<&SetupInstallation<'_>>) -> Option<String> {
    let labels: Vec<&str> = setup?
        .agents
        .iter()
        .map(|(agent, _)| agent.label())
        .collect();
    Some(labels.join(", "))
}

fn identity_hostname(host: &str) -> Option<String> {
    reqwest::Url::parse(&format!("https://{host}"))
        .ok()?
        .host_str()
        .map(|host| host.trim_matches(['[', ']']).to_ascii_lowercase())
}

async fn verify_token(connection: &Connection, token: &str) -> Result<Verified> {
    let client = forge_http::client().map_err(map_hub_error)?;
    let request = client
        .request(Method::GET, format!("{}/v1/hub/whoami", connection.hub))
        .bearer_auth(token);
    let (status, reply) = send(request, REPLY_BYTES).await.map_err(map_hub_error)?;
    if status != 200 {
        return Err(invalid(
            "Hub rejected the agent token (expired, revoked, or for another Hub)",
        ));
    }
    let named = reply["token"]["repository"]
        .as_str()
        .ok_or_else(|| invalid("Hub returned an invalid token identity"))?;
    if !valid_repo(named) {
        return Err(invalid("Hub returned an invalid token identity"));
    }
    if !named.eq_ignore_ascii_case(&connection.repo) {
        return Err(invalid("agent token belongs to another repository"));
    }
    if reply["token"]["read_only"].as_bool() != Some(false) {
        return Err(invalid("agent token is read-only"));
    }
    let provider = reply["owner"]["provider"]
        .as_str()
        .ok_or_else(|| invalid("Hub returned an invalid owner identity"))?;
    let host = reply["owner"]["host"]
        .as_str()
        .ok_or_else(|| invalid("Hub returned an invalid owner identity"))?;
    let login = reply["owner"]["login"]
        .as_str()
        .ok_or_else(|| invalid("Hub returned an invalid owner identity"))?;
    let expires_at = reply["token"]["expires_at"]
        .as_i64()
        .ok_or_else(|| invalid("Hub returned an invalid token expiry"))?;
    if expires_at <= unix_now() {
        return Err(invalid("agent token is expired"));
    }
    if identity_hostname(host).as_deref() != Some(connection.origin_host.as_str()) {
        return Err(invalid(
            "agent identity host does not match checkout origin",
        ));
    }
    if (connection.origin_host == "github.com" && provider != "github")
        || (connection.origin_host == "gitlab.com" && provider != "gitlab")
    {
        return Err(invalid(
            "agent identity provider does not match checkout origin",
        ));
    }
    let token_id = reply["token"]["id"].as_str().map(str::to_owned);
    Ok(Verified {
        token_id,
        repository: named.to_owned(),
        provider: crate::hub_cli::clean(provider),
        host: crate::hub_cli::clean(host),
        login: crate::hub_cli::clean(login),
        expires_at,
    })
}

async fn verify(connection: &Connection) -> Result<Verified> {
    let token = read_token(&connection.token_file)?;
    verify_token(connection, &token).await
}

fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Github => "github",
        Provider::Gitlab => "gitlab",
    }
}

fn inferred_provider(host: &str) -> Option<Provider> {
    match host {
        "github.com" => Some(Provider::Github),
        "gitlab.com" => Some(Provider::Gitlab),
        _ => None,
    }
}

fn token_name() -> Result<String> {
    label_in(
        crate::hub_cli::config_dir()
            .ok()
            .map(|dir| dir.join("agentscm"))
            .as_deref(),
    )
}

/// `client-<machine id>-<hex>`, or `<machine-name>-<hex>` when the user wrote a `machine-name` file
/// in `dir`. The machine id is random, kept in `dir/machine-id` and never derived from the host
/// name. Unreadable or unwritable files only cost a fresh random id; an unavailable random source
/// is an error.
fn label_in(dir: Option<&Path>) -> Result<String> {
    let hex = |count: usize| -> Result<String> {
        let mut bytes = vec![0_u8; count];
        getrandom::fill(&mut bytes).map_err(|_| invalid("random source unavailable"))?;
        Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    };
    let name = dir
        .and_then(|dir| std::fs::read_to_string(dir.join("machine-name")).ok())
        .map(|name| {
            name.trim()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c))
                .take(50)
                .collect::<String>()
        })
        .filter(|name| !name.is_empty());
    let suffix = hex(4)?;
    if let Some(name) = name {
        return Ok(format!("{name}-{suffix}"));
    }
    let read = |path: &Path| {
        std::fs::read_to_string(path)
            .ok()
            .map(|id| id.trim().to_owned())
            .filter(|id| {
                id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
    };
    let fresh = hex(8)?;
    // ponytail: last writer wins a first-run race; one label may carry the loser's id, harmless.
    let id = dir
        .map(|dir| dir.join("machine-id"))
        .and_then(|path| {
            read(&path).or_else(|| {
                crate::hub_cli::write_private(&path, &fresh).ok()?;
                read(&path)
            })
        })
        .unwrap_or(fresh);
    Ok(format!("client-{id}-{suffix}"))
}

async fn mint_request(hub: &str, session: &str, repo: &str) -> Result<(u16, Value)> {
    mint_named(hub, session, repo, &token_name()?).await
}

async fn mint_named(hub: &str, session: &str, repo: &str, name: &str) -> Result<(u16, Value)> {
    let client = forge_http::client().map_err(map_hub_error)?;
    call(
        &client,
        Method::POST,
        &format!("{hub}/v1/hub/tokens"),
        Some(session),
        Some(json!({
            "name": name,
            "repository": repo,
            "ttl_seconds": AGENT_TOKEN_TTL,
        })),
    )
    .await
}

fn cannot_sign_in() -> Error {
    invalid(
        "the saved hub sign-in has expired or isn't accepted, and this run can't sign in again (no terminal, or --yes). Run quickstart at a terminal, or pass --agent-token-file",
    )
}

async fn session_for(
    hub: &str,
    provider: Provider,
    origin_host: &str,
    no_sign_in: bool,
) -> Result<String> {
    if has_session(Some(hub))? {
        let session = load_session(Some(hub))?.1;
        if hub_identity_matches(hub, &session, provider, origin_host).await? {
            return Ok(session);
        }
    }
    if no_sign_in {
        return Err(cannot_sign_in());
    }
    sign_in(hub, provider_name(provider), Some(origin_host)).await?;
    let session = load_session(Some(hub))?.1;
    if !hub_identity_matches(hub, &session, provider, origin_host).await? {
        return Err(invalid(
            "Hub sign-in identity does not match the checkout origin",
        ));
    }
    Ok(session)
}

async fn hub_identity_matches(
    hub: &str,
    session: &str,
    provider: Provider,
    origin_host: &str,
) -> Result<bool> {
    let client = forge_http::client().map_err(map_hub_error)?;
    let (status, reply) = call(
        &client,
        Method::GET,
        &format!("{hub}/v1/hub/session"),
        Some(session),
        None,
    )
    .await?;
    match status {
        200 => Ok(
            reply["user"]["provider"].as_str() == Some(provider_name(provider))
                && reply["user"]["host"]
                    .as_str()
                    .and_then(identity_hostname)
                    .as_deref()
                    == Some(origin_host),
        ),
        401 => Ok(false),
        _ => Err(invalid("Hub could not verify the saved sign-in")),
    }
}

struct Minted {
    id: String,
    token: String,
    /// What minted it, which can also revoke it.
    auth: HubAuth,
}

/// How `connect` reports, and at a terminal waits out, a repository the hub's GitHub App is not
/// installed on.
pub(crate) struct AppWait<'a> {
    pub(crate) ui: &'a Ui,
    /// The app's install page, when the caller knows it.
    pub(crate) install_url: Option<String>,
}

fn install_help(install_url: Option<&str>, repo: &str) -> String {
    let repo = crate::hub_cli::clean(repo);
    match install_url {
        Some(link) => format!(
            "The hub's GitHub App isn't installed on {repo}. Open {link}, choose {repo}, and install."
        ),
        None => format!(
            "The hub's GitHub App isn't installed on {repo}. Open GitHub, then Settings, Applications, the hub's app, Configure, and add {repo}."
        ),
    }
}

fn not_connected(status: u16, reply: &Value) -> bool {
    status == 403 && reply["error"] == "not_connected"
}

/// Best effort, as the signed-in user: ask every connection to look at its repositories again.
async fn refresh_connections(hub: &str, session: &str) {
    let Ok(client) = forge_http::client() else {
        return;
    };
    let list = format!("{hub}/v1/hub/connections");
    let Ok((200, reply)) = call(&client, Method::GET, &list, Some(session), None).await else {
        return;
    };
    for id in reply["connections"].as_array().into_iter().flatten() {
        if let Some(id) = id["id"].as_str().filter(|id| id.starts_with("con_")) {
            let target = format!("{hub}/v1/hub/connections/{id}/refresh");
            let _ = call(&client, Method::POST, &target, Some(session), None).await;
        }
    }
}

async fn mint_agent_token(
    connection: &Connection,
    provider: Option<Provider>,
    wait: Option<&AppWait<'_>>,
    no_sign_in: bool,
    auto: bool,
) -> Result<Minted> {
    // This computer's credential needs no session and survives Hub restarts; a sign-in from
    // before computers had one gets one here while its session lives.
    computer::enroll(&connection.hub).await;
    if let Some(minted) = computer::mint(connection, provider, auto).await? {
        return Ok(minted);
    }
    if auto {
        return Err(invalid(
            "this computer has no Hub credential for auto-connect",
        ));
    }
    let provider = provider.ok_or_else(|| {
        invalid("cannot infer the forge sign-in provider for this origin; pass --provider github or --provider gitlab")
    })?;
    let mut session = session_for(
        &connection.hub,
        provider,
        &connection.origin_host,
        no_sign_in,
    )
    .await?;
    // Signing in just now also signed this computer in: mint through it, so revoking the computer
    // stops this agent too. The session path below is only for a Hub without computers.
    computer::enroll(&connection.hub).await;
    if let Some(minted) = computer::mint(connection, Some(provider), false).await? {
        return Ok(minted);
    }
    let (mut status, mut reply) = mint_request(&connection.hub, &session, &connection.repo).await?;
    if status == 401 && no_sign_in {
        return Err(cannot_sign_in());
    }
    if status == 401 {
        sign_in(
            &connection.hub,
            provider_name(provider),
            Some(&connection.origin_host),
        )
        .await?;
        session = session_for(&connection.hub, provider, &connection.origin_host, false).await?;
        (status, reply) = mint_request(&connection.hub, &session, &connection.repo).await?;
    }
    if not_connected(status, &reply) {
        refresh_connections(&connection.hub, &session).await;
        (status, reply) = mint_request(&connection.hub, &session, &connection.repo).await?;
        if let Some(wait) = wait
            && not_connected(status, &reply)
        {
            println!(
                "{}",
                install_help(wait.install_url.as_deref(), &connection.repo)
            );
            // With --yes nobody is there to press Enter.
            while !wait.ui.yes
                && wait
                    .ui
                    .retry("Press Enter after installing, or type skip to stop.")
            {
                refresh_connections(&connection.hub, &session).await;
                (status, reply) = mint_request(&connection.hub, &session, &connection.repo).await?;
                if !not_connected(status, &reply) {
                    break;
                }
                println!("Still not connected.");
            }
        }
    }
    match (status, reply["error"].as_str()) {
        (403, Some("not_connected")) => Err(invalid(
            "this repository isn't connected to this Hub yet; ask a Hub admin to connect it",
        )),
        (403, code) => {
            let invisible = "your forge account can't see that repository, or it was renamed or moved; check the name and your access";
            // A bare `forbidden` carries no reason of its own; every other refusal speaks for itself.
            Err(invalid(
                &match (code, crate::hub_cli::refusal_message(&reply)) {
                    (Some("forbidden"), _) | (_, None) => invisible.to_owned(),
                    (_, Some(message)) => message,
                },
            ))
        }
        (401, _) => Err(invalid("Hub sign-in expired or was rejected")),
        (201, _) => minted_from(&reply, HubAuth::Session(session)),
        _ => Err(invalid("Hub could not create an agent token")),
    }
}

/// The token in a 201 mint reply.
fn minted_from(reply: &Value, auth: HubAuth) -> Result<Minted> {
    let id = reply["id"]
        .as_str()
        .filter(|id| {
            id.starts_with("tok_")
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
        .ok_or_else(|| invalid("Hub returned an invalid token id"))?;
    let token = reply["token"]
        .as_str()
        .filter(|token| !token.is_empty() && token.len() <= TOKEN_BYTES as usize)
        .ok_or_else(|| invalid("Hub returned an invalid agent token"))?;
    Ok(Minted {
        id: id.to_owned(),
        token: token.to_owned(),
        auth,
    })
}

async fn revoke_minted(connection: &Connection, minted: &Minted) {
    let Ok(client) = forge_http::client() else {
        return;
    };
    let _ = call(
        &client,
        Method::DELETE,
        &minted.auth.revoke_url(&connection.hub, &minted.id),
        Some(minted.auth.secret()),
        None,
    )
    .await;
}

fn warn_unrevoked(connection: &Connection, id: &str, expiry: i64) {
    eprintln!(
        "warning: the managed token {id} on {} could not be revoked; it remains valid until {until}. Revoke that token manually; no retry was queued.",
        connection.hub,
        until = crate::hub_cli::when(expiry, unix_now()),
    );
}

/// Revokes a managed token with the token itself (no sign-in needed), else with a saved
/// sign-in for its hub. A 401 to the token means it is already revoked or expired.
async fn revoke_owned(connection: &Connection, id: &str, token: Option<&str>) -> bool {
    let Ok(client) = forge_http::client() else {
        return false;
    };
    if let Some(token) = token {
        let target = format!("{}/v1/hub/token", connection.hub);
        if let Ok((204 | 401, _)) = call(&client, Method::DELETE, &target, Some(token), None).await
        {
            return true;
        }
    }
    let Ok((hub, session)) = load_session(Some(&connection.hub)) else {
        return false;
    };
    hub == connection.hub
        && call(
            &client,
            Method::DELETE,
            &format!("{}/v1/hub/tokens/{id}", connection.hub),
            Some(&session),
            None,
        )
        .await
        .is_ok_and(|(status, _)| matches!(status, 204 | 404))
}

/// Retires the managed token of a connection that `connect` or a renewal just replaced;
/// `quiet` prints only warnings, to stderr.
async fn retire_owned(connection: &Connection, quiet: bool) {
    let (Some(id), Some(expiry)) = (
        connection.owned_token_id.as_deref(),
        connection.owned_token_expires_at,
    ) else {
        return;
    };
    let token = read_token(&connection.token_file).ok();
    match remove_unreferenced_owned_file(connection) {
        Ok(RetiredFile::Referenced) => {
            eprintln!(
                "warning: the managed token {id} was preserved because another client connection references its token file; it remains valid until {until}",
                until = crate::hub_cli::when(expiry, unix_now()),
            );
            return;
        }
        Ok(RetiredFile::Removed) => {}
        Err(error) => {
            eprintln!(
                "warning: the managed token {id} and its file were preserved because AgentSCM could not verify that the file is unreferenced ({error}); the token remains valid until {until}. No retry was queued.",
                until = crate::hub_cli::when(expiry, unix_now()),
            );
            return;
        }
    }
    if revoke_owned(connection, id, token.as_deref()).await {
        if !quiet {
            println!(
                "Deleted its token file and revoked token {id} on {}.",
                connection.hub
            );
        }
    } else {
        warn_unrevoked(connection, id, expiry);
    }
}

pub(crate) async fn connect(
    args: ConnectArgs,
    root: PathBuf,
    wait: Option<&AppWait<'_>>,
) -> Result<()> {
    connect_inner(args, root, wait, None).await
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProgramIdentity {
    length: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

fn program_identity(path: &Path) -> Result<ProgramIdentity> {
    let metadata = path.metadata()?;
    if !metadata.is_file() {
        return Err(invalid("the AgentSCM executable is not a file"));
    }
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Ok(ProgramIdentity {
        length: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
    })
}

fn optional_program_identity(path: &Path) -> Result<Option<ProgramIdentity>> {
    match path.metadata() {
        Ok(_) => program_identity(path).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct ProgramFence {
    paths: Vec<(PathBuf, Option<ProgramIdentity>)>,
}

fn invocation_program_fence() -> Result<ProgramFence> {
    let running = std::env::current_exe()?;
    let identity = program_identity(&running)?;
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|home| !home.is_empty()));
    let stable = home.map(|home| {
        PathBuf::from(home)
            .join(".agentscm/bin")
            .join(if cfg!(windows) {
                "agentscm.exe"
            } else {
                "agentscm"
            })
    });
    let manifest = crate::hub_cli::config_dir()?.join("agentscm/quickstart.json");
    let manifest_identity = optional_program_identity(&manifest)?;
    let mut paths = vec![(running, Some(identity)), (manifest, manifest_identity)];
    if let Some(stable) = stable {
        let stable_identity = optional_program_identity(&stable)?;
        paths.push((stable, stable_identity));
    }
    Ok(ProgramFence { paths })
}

fn setup_program_identity(setup: &SetupInstallation<'_>) -> Result<ProgramIdentity> {
    #[cfg(unix)]
    return program_identity(setup.program);
    #[cfg(not(unix))]
    {
        let _ = setup;
        Ok(ProgramIdentity {
            length: 0,
            modified: None,
        })
    }
}

fn revalidate_after_wait(
    root: &Path,
    origin: (&str, &str),
    existing: Option<&Connection>,
    checked_token: Option<(&Path, Option<&str>)>,
    setup: Option<&SetupInstallation<'_>>,
    expected_setup_program: Option<&ProgramIdentity>,
    invocation_program: &ProgramFence,
) -> Result<()> {
    if root.canonicalize().ok().as_deref() != Some(root)
        || canonical_root(root).ok().as_deref() != Some(root)
        || !origin_identity(root).is_ok_and(|(host, repo)| {
            host.eq_ignore_ascii_case(origin.0) && repo.eq_ignore_ascii_case(origin.1)
        })
    {
        return Err(invalid("the checkout origin changed during setup; retry"));
    }
    let latest = load()?
        .into_iter()
        .find(|connection| connection.root == root);
    if latest.as_ref() != existing {
        return Err(invalid("the client connection changed during setup; retry"));
    }
    if let Some((path, expected)) = checked_token
        && read_token(path).ok().as_deref() != expected
    {
        return Err(invalid("the client token changed during setup; retry"));
    }
    if invocation_program
        .paths
        .iter()
        .any(|(path, expected)| optional_program_identity(path).ok().as_ref() != Some(expected))
    {
        return Err(invalid(
            "the AgentSCM installation changed during setup; retry",
        ));
    }
    if let Some(setup) = setup {
        validate_setup_installation(setup, root)?;
        if setup_program_identity(setup).ok().as_ref() != expected_setup_program {
            return Err(invalid(
                "the installed AgentSCM executable changed during setup; retry",
            ));
        }
    }
    Ok(())
}

async fn connect_inner(
    mut args: ConnectArgs,
    root: PathBuf,
    wait: Option<&AppWait<'_>>,
    setup: Option<SetupInstallation<'_>>,
) -> Result<()> {
    let quiet = args.auto || args.quiet;
    let preminted = args.minted.take();
    let initial_lifecycle = lifecycle_lock()?;
    let invocation_program = invocation_program_fence()?;
    if let Some(setup) = setup.as_ref() {
        validate_setup_installation(setup, &root)?;
    }
    let setup_program_identity = setup.as_ref().map(setup_program_identity).transpose()?;
    let (origin_host, inferred_repo) = origin_identity(&root)?;
    let repo = match args.repo {
        Some(repo) if !valid_repo(&repo) => {
            return Err(invalid("--repo must look like owner/name"));
        }
        Some(repo) if !repo.eq_ignore_ascii_case(&inferred_repo) => {
            return Err(invalid("--repo does not match the checkout origin"));
        }
        Some(repo) => repo,
        None => inferred_repo.clone(),
    };
    let hub = match args.hub.as_deref() {
        Some(hub) => check_base_url(hub).map_err(map_hub_error)?,
        // A checkout that is already connected keeps its Hub, however many are signed in.
        // The checkout's own connection, else a linked worktree's main clone's, keeps its Hub.
        None => crate::hub_cli::default_hub_or(
            crate::client_config::connection_for_checkout(&load()?, &root)
                .map(|(connection, _)| connection.hub.clone()),
        )?,
    };
    let supplied_token = match args.token_file {
        Some(path) => {
            let path = path
                .canonicalize()
                .map_err(|_| invalid("token file does not exist"))?;
            if !path.is_file() {
                return Err(invalid("token file is not a regular file"));
            }
            Some(path)
        }
        None => None,
    };
    let supplied_secret = supplied_token.as_deref().map(read_token).transpose()?;
    let connections = load()?;
    let existing = connections.iter().find(|saved| saved.root == root).cloned();
    if args.auto && existing.is_some() {
        return Err(invalid(
            "the checkout was connected while auto-connect was running",
        ));
    }
    let existing_token = existing
        .as_ref()
        .map(|saved| (saved.token_file.clone(), read_token(&saved.token_file).ok()));
    let changed = existing.as_ref().is_some_and(|saved| {
        saved.hub != hub
            || !saved.repo.eq_ignore_ascii_case(&repo)
            || !saved.origin_host.eq_ignore_ascii_case(&origin_host)
            || supplied_token
                .as_ref()
                .is_some_and(|path| path != &saved.token_file)
    });
    if changed && !args.replace {
        return Err(invalid(
            "a different client connection already exists for this checkout; review `agentscm client list`, then pass --replace",
        ));
    }
    if !args.own_connection
        && existing.is_none()
        && let Some((shared, _)) =
            crate::client_config::connection_for_checkout(&connections, &root)
        && shared.root != root
        && shared.hub == hub
        && shared.repo.eq_ignore_ascii_case(&repo)
        && shared.origin_host.eq_ignore_ascii_case(&origin_host)
    {
        let shared = shared.clone();
        if supplied_token
            .as_ref()
            .is_some_and(|path| path != &shared.token_file)
        {
            return Err(invalid(
                "this worktree uses its main checkout's connection, which holds a different token; to connect the worktree separately, run `agentscm client connect --own-connection` in it",
            ));
        }
        drop(initial_lifecycle);
        let refused = || {
            invalid(
                "the main checkout's connection is not valid; run `agentscm client connect` there, or pass --own-connection to connect this worktree separately",
            )
        };
        let token = read_token(&shared.token_file).map_err(|_| refused())?;
        // A rejected token is the main connection's problem; an unreachable Hub is not.
        let verified = verify_token(&shared, &token).await.map_err(|error| {
            if matches!(error, Error::Invalid(_)) {
                refused()
            } else {
                error
            }
        })?;
        let _lifecycle = lifecycle_lock()?;
        // No connection of this worktree's own appeared meanwhile (`existing` is none).
        revalidate_after_wait(
            &root,
            (&origin_host, &inferred_repo),
            None,
            Some((&shared.token_file, Some(&token))),
            setup.as_ref(),
            setup_program_identity.as_ref(),
            &invocation_program,
        )?;
        if load()?
            .into_iter()
            .find(|saved| saved.root == shared.root)
            .as_ref()
            != Some(&shared)
        {
            return Err(invalid("the client connection changed during setup; retry"));
        }
        if !quiet {
            eprintln!(
                "This worktree uses the connection of {}.",
                shared.root.display()
            );
        }
        if !quiet {
            report_connection(setup.as_ref(), &shared, &verified);
        }
        if let Some(setup) = setup.as_ref() {
            install_setup(setup, &root, &shared.root)?;
        }
        return Ok(());
    }
    drop(initial_lifecycle);
    if supplied_token.is_none()
        && !changed
        && let Some(saved) = existing
            .as_ref()
            .filter(|saved| is_current(saved) && !reconnect_required(saved))
        && let Some(saved_token) = existing_token
            .as_ref()
            .and_then(|(_, token)| token.as_ref())
        && let Ok(verified) = verify_token(saved, saved_token).await
    {
        let final_lifecycle = lifecycle_lock()?;
        revalidate_after_wait(
            &root,
            (&origin_host, &inferred_repo),
            existing.as_ref(),
            Some((&saved.token_file, Some(saved_token))),
            setup.as_ref(),
            setup_program_identity.as_ref(),
            &invocation_program,
        )?;
        if saved.repo == verified.repository {
            if !quiet {
                report_connection(setup.as_ref(), saved, &verified);
            }
            if let Some(setup) = setup.as_ref() {
                install_setup(setup, &root, &root)?;
            }
            return Ok(());
        }
        // A supplied token file is independent of the managed-token path hash, so its saved
        // repository spelling can be repaired without moving or reclassifying the token file.
        if saved.owned_token_id.is_none() {
            let mut corrected = saved.clone();
            corrected.repo = verified.repository.clone();
            update(&root, Some(saved), Some(corrected.clone()))?;
            if !quiet {
                report_connection(setup.as_ref(), &corrected, &verified);
            }
            if let Some(setup) = setup.as_ref() {
                install_setup(setup, &root, &root)?;
            }
            return Ok(());
        }
        drop(final_lifecycle);
    }
    let mut connection = Connection {
        root: root.clone(),
        origin_host: origin_host.clone(),
        hub,
        repo,
        token_file: supplied_token.clone().unwrap_or_default(),
        report_completion: existing
            .as_ref()
            .is_some_and(|saved| !changed && saved.report_completion),
        owned_token_id: None,
        owned_token_expires_at: None,
        // The agents' files stay in the checkout whichever hub it connects to.
        agents: existing
            .as_ref()
            .map(|saved| saved.agents.clone())
            .unwrap_or_default(),
    };
    let mut owned_minted = None;
    let mut env_secret_to_write = None;
    let env_secret = if supplied_token.is_none() && !args.auto && preminted.is_none() {
        env_token()
    } else {
        None
    };
    let verified = if supplied_token.is_some() {
        let verified = verify_token(
            &connection,
            supplied_secret
                .as_deref()
                .ok_or_else(|| invalid("cannot read token file"))?,
        )
        .await?;
        connection.repo = verified.repository.clone();
        verified
    } else if let Some(secret) = env_secret {
        let verified = verify_token(&connection, &secret).await?;
        connection.repo = verified.repository.clone();
        let key = format!("env-{}", verified.token_id.as_deref().unwrap_or("token"));
        connection.token_file = owned_token_path(&connection, &key)?;
        env_secret_to_write = Some(secret);
        verified
    } else {
        let inferred = inferred_provider(&connection.origin_host);
        if let (Some(given), Some(expected)) = (args.provider, inferred)
            && provider_name(given) != provider_name(expected)
        {
            return Err(invalid(
                "--provider does not match the checkout origin host",
            ));
        }
        // Without one, a computer credential's owner decides; a session sign-in needs it.
        let provider = args.provider.or(inferred);
        let minted = match preminted {
            Some(Preminted(minted)) => minted,
            None => {
                mint_agent_token(&connection, provider, wait, args.no_sign_in, args.auto).await?
            }
        };
        let verified = match verify_token(&connection, &minted.token).await {
            Ok(verified) => verified,
            Err(error) => {
                revoke_minted(&connection, &minted).await;
                return Err(error);
            }
        };
        connection.repo = verified.repository.clone();
        connection.token_file = match owned_token_path(&connection, &minted.id) {
            Ok(path) => path,
            Err(error) => {
                revoke_minted(&connection, &minted).await;
                return Err(error);
            }
        };
        connection.owned_token_id = Some(minted.id.clone());
        connection.owned_token_expires_at = Some(verified.expires_at);
        owned_minted = Some(minted);
        verified
    };
    if supplied_token.is_some()
        && let Some(saved) = existing.as_ref()
        && saved.token_file == connection.token_file
    {
        if saved.owned_token_id.is_some() && saved.repo != connection.repo {
            return Err(invalid(
                "managed token repository spelling changed; reconnect without --token-file",
            ));
        }
        connection.owned_token_id = saved.owned_token_id.clone();
        connection.owned_token_expires_at = saved.owned_token_expires_at;
    }
    let final_lifecycle = match lifecycle_lock() {
        Ok(lifecycle) => lifecycle,
        Err(error) => {
            if let Some(minted) = owned_minted.as_ref() {
                revoke_minted(&connection, minted).await;
            }
            return Err(error);
        }
    };
    let checked_token = supplied_token
        .as_deref()
        .map(|path| (path, supplied_secret.as_deref()))
        .or_else(|| {
            existing_token
                .as_ref()
                .map(|(path, token)| (path.as_path(), token.as_deref()))
        });
    let revalidated = revalidate_after_wait(
        &root,
        (&origin_host, &inferred_repo),
        existing.as_ref(),
        checked_token,
        setup.as_ref(),
        setup_program_identity.as_ref(),
        &invocation_program,
    )
    .and_then(|()| {
        if args.auto
            && let Some(minted) = &owned_minted
            && (!crate::hub_cli::auto_connect_hubs()
                .is_ok_and(|hubs| hubs.contains(&connection.hub))
                || crate::hub_cli::saved_device(&connection.hub)
                    .ok()
                    .flatten()
                    .is_none_or(|device| device.secret != minted.auth.secret()))
        {
            return Err(invalid("the Hub sign-in or auto-connect setting changed"));
        }
        Ok(())
    });
    if let Err(error) = revalidated {
        drop(final_lifecycle);
        if let Some(minted) = owned_minted.as_ref() {
            revoke_minted(&connection, minted).await;
        }
        return Err(error);
    }
    if let Some(minted) = owned_minted.as_ref()
        && let Err(error) = write_owned_token(&connection.token_file, &minted.token)
    {
        drop(final_lifecycle);
        revoke_minted(&connection, minted).await;
        return Err(error);
    }
    if let Some(secret) = env_secret_to_write.as_ref()
        && let Err(error) =
            crate::hub_cli::write_private(&connection.token_file, &format!("{secret}\n"))
                .map_err(|_| invalid("token could not be saved durably"))
    {
        drop(final_lifecycle);
        return Err(error);
    }
    if let Err(error) = update(&root, existing.as_ref(), Some(connection.clone())) {
        if owned_minted.is_some() || env_secret_to_write.is_some() {
            let _ = std::fs::remove_file(&connection.token_file);
        }
        drop(final_lifecycle);
        if let Some(minted) = owned_minted.as_ref() {
            revoke_minted(&connection, minted).await;
        }
        return Err(error);
    }
    computer::clear_not_connected_marker(
        &connection.hub,
        &connection.origin_host,
        &connection.repo,
    );
    if !quiet {
        report_connection(setup.as_ref(), &connection, &verified);
    }
    let install_result = setup
        .as_ref()
        .map_or(Ok(()), |setup| install_setup(setup, &root, &root));
    let retired = existing.as_ref().filter(|saved| {
        saved.token_file != connection.token_file && saved.owned_token_id.is_some()
    });
    drop(final_lifecycle);
    if let Some(saved) = retired {
        retire_owned(saved, quiet).await;
    }
    install_result
}

fn reporting(command: ReportingCommand) -> Result<()> {
    let (args, enabled) = match command {
        ReportingCommand::On(args) => (args, Some(true)),
        ReportingCommand::Off(args) => (args, Some(false)),
        ReportingCommand::Status(args) => (args, None),
    };
    let root = connected_root(args.root.as_deref())?;
    let connection = load()?
        .into_iter()
        .find(|connection| connection.root == root)
        .ok_or_else(|| invalid("no client connection for this checkout"))?;
    if !is_current(&connection) {
        return Err(invalid(
            "the saved client connection no longer matches this checkout",
        ));
    }
    read_token(&connection.token_file)?;
    let Some(enabled) = enabled else {
        println!(
            "{}",
            if connection.report_completion {
                "on"
            } else {
                "off"
            }
        );
        return Ok(());
    };
    if connection.report_completion == enabled {
        println!("{}", if enabled { "on" } else { "off" });
        return Ok(());
    }
    let mut replacement = connection.clone();
    replacement.report_completion = enabled;
    update(&root, Some(&connection), Some(replacement))?;
    println!(
        "Completion reporting is {} for {}. A running AgentSCM MCP proxy will stop on its next request because the connection changed; restart it.",
        if enabled { "on" } else { "off" },
        root.display()
    );
    Ok(())
}

fn list() -> Result<()> {
    let connections = load()?;
    if connections.is_empty() {
        println!("No client connections configured.");
    }
    for connection in connections {
        println!(
            "{}  {}  origin {}  {}  token file {}  {}  {}",
            connection.root.display(),
            connection.repo,
            connection.origin_host,
            connection.hub,
            connection.token_file.display(),
            if is_current(&connection) {
                "checkout binding current"
            } else if connection.root.exists() {
                "checkout binding stale"
            } else {
                "folder is gone; remove with `agentscm client remove --root` and this path"
            },
            match (
                connection.owned_token_id.as_deref(),
                connection.owned_token_expires_at,
            ) {
                (Some(id), Some(expiry)) => {
                    format!("managed token {id} expires={expiry}")
                }
                _ => "supplied token; lifecycle managed externally".to_owned(),
            }
        );
    }
    Ok(())
}

async fn remove(args: RemoveArgs) -> Result<()> {
    remove_checkout(&removal_root(args.root.as_deref())?).await
}

/// Undoes `client setup` for one checkout: its agents' files (and a plugin no other checkout
/// uses), the connection, and its managed token, which is revoked. `agentscm uninstall` runs
/// this for every checkout quickstart connected.
pub(crate) async fn remove_checkout(root: &Path) -> Result<()> {
    let _lifecycle = lifecycle_lock()?;
    let connections = load()?;
    let Some(connection) = connections
        .iter()
        .find(|connection| connection.root == root)
        .cloned()
    else {
        return remove_reused_worktree(&connections, root);
    };
    // Agents first: if one cannot be taken out, the connection stays so removal can be retried.
    for name in &connection.agents {
        let agent = <crate::client_setup::Agent as clap::ValueEnum>::from_str(name, false)
            .map_err(|_| invalid("connections.json names an unknown agent"))?;
        let last = !connections
            .iter()
            .any(|other| other.root != root && other.agents.contains(name));
        crate::client_setup::remove(agent, root, last)?;
    }
    if let (Some(id), Some(expiry)) = (
        connection.owned_token_id.as_deref(),
        connection.owned_token_expires_at,
    ) {
        let shared = connections
            .iter()
            .any(|other| other.root != root && other.token_file == connection.token_file);
        let token = read_token(&connection.token_file).ok();
        if !shared && !revoke_owned(&connection, id, token.as_deref()).await {
            // The connection and token file stay, so running `client remove` again retries.
            let mut kept = connection.clone();
            kept.agents.clear();
            update(root, Some(&connection), Some(kept))?;
            return Err(invalid(&format!(
                "the agents' files were removed, but token {id} on {} could not be revoked (the hub did not answer or refused); it stays valid until {until}. Its connection and token file are kept: run `agentscm client remove --root {}` again when the hub answers (signing in with `agentscm hub login` first also lets it revoke)",
                connection.hub,
                root.display(),
                until = crate::hub_cli::when(expiry, unix_now()),
            )));
        }
    }
    // `--agent mcp` is not recorded among the agents; its checkout skill goes after the token is
    // revoked, and failing to remove it only warns, so it never keeps a connection or token alive.
    if let Err(error) = crate::client_setup::remove_mcp_only(root) {
        eprintln!(
            "warning: the coordination skill under {} was left in place ({error})",
            root.display()
        );
    }
    update(root, Some(&connection), None)?;
    println!("Removed the client connection for {}.", root.display());
    if let (Some(id), Some(expiry)) = (
        connection.owned_token_id.as_deref(),
        connection.owned_token_expires_at,
    ) {
        match remove_unreferenced_owned_file(&connection) {
            Ok(RetiredFile::Removed) => println!(
                "Deleted its token file and revoked token {id} on {}.",
                connection.hub
            ),
            Ok(RetiredFile::Referenced) => println!(
                "Kept token {id} and its file: another client connection uses them (valid until {until}).",
                until = crate::hub_cli::when(expiry, unix_now()),
            ),
            Err(error) => eprintln!(
                "warning: token {id} was revoked, but its file {} could not be deleted ({error})",
                connection.token_file.display()
            ),
        }
    } else {
        println!(
            "The token file {} was given to setup, so it and its token were left unchanged.",
            connection.token_file.display()
        );
    }
    Ok(())
}

/// Undoes `client setup` in a linked worktree that reuses its main clone's connection: the
/// worktree's agent files go, and the main clone's connection, token and user-level files stay.
fn remove_reused_worktree(connections: &[Connection], root: &Path) -> Result<()> {
    let (shared, checkout) = crate::client_config::connection_for_checkout(connections, root)
        .filter(|(shared, checkout)| shared.root != *checkout && !shared.agents.is_empty())
        .ok_or_else(|| invalid("no client connection for this exact registered root"))?;
    for name in &shared.agents {
        let agent = <crate::client_setup::Agent as clap::ValueEnum>::from_str(name, false)
            .map_err(|_| invalid("connections.json names an unknown agent"))?;
        crate::client_setup::remove(agent, &checkout, false)?;
        println!(
            "Removed AgentSCM's {name} files from this worktree; it keeps using the connection of {}.",
            shared.root.display()
        );
    }
    Ok(())
}

async fn check(args: RootArgs) -> Result<()> {
    let root = connected_root(args.root.as_deref())?;
    let connection = load()?
        .into_iter()
        .find(|connection| connection.root == root)
        .ok_or_else(|| invalid("no client connection for this checkout"))?;
    if !is_current(&connection) {
        return Err(invalid(
            "checkout root or origin no longer matches the saved connection",
        ));
    }
    let verified = verify(&connection).await?;
    println!(
        "Connection is valid for {} at {} as {} and permits coordination; {}.",
        connection.repo,
        connection.hub,
        verified.who(),
        token_note(&connection, &verified)
    );
    println!(
        "This checks only the Hub binding. Use client doctor and agentscm_setup_status in your native MCP client to verify hooks and MCP."
    );
    report_unwired(&root, &connection.agents);
    Ok(())
}

/// One readable line per session in an onboarding reply (a list, or one status), newest first.
fn session_lines(reply: &Value) -> Vec<String> {
    let mut statuses: Vec<&Value> = match reply {
        Value::Array(list) => list.iter().collect(),
        one => vec![one],
    };
    statuses.sort_by_key(|status| std::cmp::Reverse(status["expires_at"].as_i64()));
    statuses
        .into_iter()
        .map(|status| {
            // Hub text goes to a terminal, so control characters (escape sequences) are dropped.
            let text = |key: &str| crate::hub_cli::clean(status[key].as_str().unwrap_or("unknown"));
            let seen = |key: &str| {
                if status[key].as_bool() == Some(true) {
                    "seen"
                } else {
                    "not seen"
                }
            };
            let mut line = format!(
                "{} session {}: {} (MCP {}, native edit hook {}).",
                text("agent"),
                text("session"),
                text("state"),
                seen("mcp_verified"),
                seen("native_verified")
            );
            if status["state"] != "ready" {
                line.push(' ');
                line.push_str(&text("next_action"));
            }
            line
        })
        .collect()
}

fn format_stale_proxy(pid: u64, session: Option<&str>, running: &str, current: &str) -> String {
    let session_note = session
        .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
        .map(|s| format!(" (session {s})"))
        .unwrap_or_default();
    format!("pid {pid}{session_note} is running agentscm {running} (current is {current})")
}

async fn doctor(args: DoctorArgs) -> Result<()> {
    use agentscm::hub::onboarding::{Agent, Blocker, CLIENT_HEADER};
    let session = args
        .session
        .as_deref()
        .unwrap_or(agentscm::hub::onboarding::PENDING_SESSION);
    if session.is_empty() || session.len() > 128 || session.chars().any(char::is_control) {
        return Err(invalid(
            "session must be the native session ID, 1-128 bytes without controls",
        ));
    }
    let root = connected_root(args.checkout.root.as_deref())?;
    let connection = load()?.into_iter().find(|saved| saved.root == root)
        .ok_or_else(|| invalid("No Hub binding. Run client setup for this agent and Hub; complete forge sign-in when prompted."))?;
    let name = match (args.agent.as_deref(), connection.agents.as_slice()) {
        (Some(name), _) => name,
        (None, [only]) => only.as_str(),
        (None, []) => {
            return Err(invalid(
                "pass --agent: no coding agent is set up for this checkout",
            ));
        }
        (None, several) => {
            return Err(invalid(&format!(
                "pass --agent: this checkout has {}",
                several.join(", ")
            )));
        }
    };
    let agent = Agent::from_name(name).ok_or_else(|| {
        invalid(&format!(
            "agent must be one of {}",
            agentscm::clients::names_joined(", ")
        ))
    })?;
    if !is_current(&connection) {
        return Err(invalid(
            "checkout root or origin changed; review client setup before reconnecting",
        ));
    }
    // One live check says whether the Hub accepts the saved token; a stored token alone is not
    // evidence of coordination, so a refusal here stops the report with the reason and the fix.
    let snapshot = crate::client_status::snapshot_for(true, Some(&root)).await?;
    let status = snapshot
        .connections
        .iter()
        .find(|status| status.root == root)
        .ok_or_else(|| invalid("No Hub binding. Run client setup for this agent and Hub."))?;
    let crate::client_status::HubCheck::Valid { hub_build, .. } = &status.hub_check else {
        let summary = status.health.summary();
        return Err(invalid(&match status.hub_check.build() {
            Some(build) => format!("{summary} (Hub build: {})", build.label()),
            None => summary,
        }));
    };
    // --json stays one JSON document; the connection lines are for a person.
    if !args.json {
        println!("Connection: {}", status.health.summary());
        println!(
            "Hub build: {}",
            hub_build.as_ref().map_or_else(
                || "not reported by this Hub".to_owned(),
                crate::client_status::HubBuild::label
            )
        );
    }
    let token = read_token(&connection.token_file)?;
    let client_id = crate::client_config::onboarding_client(&root, &token);
    let client = forge_http::client().map_err(map_hub_error)?;
    let endpoint = format!("{}/v1/hub/onboarding", connection.hub);
    let request = if args.diagnostic_stdin {
        use std::io::Read;
        let mut input = Vec::new();
        std::io::stdin().take(65537).read_to_end(&mut input)?;
        if input.len() > 65536 {
            return Err(invalid(
                "host diagnostic exceeds 64 KiB; nothing was reported",
            ));
        }
        let blocker = Blocker::detect(&String::from_utf8_lossy(&input));
        client
            .post(&endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(json!({"agent":agent,"session":session,"blocker":blocker}).to_string())
    } else {
        let request = client.get(&endpoint).query(&[("agent", name)]);
        if let Some(session) = args.session.as_deref() {
            request.query(&[("session", session)])
        } else {
            request
        }
    };
    let (status, reply) = send(
        request.bearer_auth(&token).header(CLIENT_HEADER, client_id),
        REPLY_BYTES,
    )
    .await
    .map_err(map_hub_error)?;
    if status != 200 {
        return Err(invalid(
            "Hub onboarding check failed; review the Hub binding and server version",
        ));
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
        return Ok(());
    }
    for line in session_lines(&reply) {
        println!("{line}");
    }
    let checked = computer::check(&connection).await;
    match &checked {
        Some(Ok(verified)) => println!("{verified}"),
        Some(Err(problem)) => println!("Connection needs attention: {problem}."),
        None => {}
    }
    match crate::init_cli::instructions_state(&root, &connection.agents).as_slice() {
        [] => println!("Agent instructions are current."),
        stale => println!(
            "Agent instructions are not current: {}. Run `agentscm init-repo` to preview and write them.",
            stale.join("; ")
        ),
    }
    let helper_issues = crate::client_setup::Agent::from_name(name)
        .map(|setup_agent| crate::client_setup::helper_diagnostics(setup_agent, &root))
        .unwrap_or_default();
    for issue in &helper_issues {
        println!("Helper needs attention: {issue}.");
    }
    if let (Some(home), Ok(config)) = (
        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")),
        crate::hub_cli::config_dir(),
    ) && let Some(installed) =
        crate::client_service::installed_version_in(std::path::Path::new(&home))
        && let Some(proxies) = crate::client_session::stale_mcp_proxies(
            std::path::Path::new(&home),
            &config,
            &installed,
        )
    {
        for proxy in proxies {
            println!(
                "Stale MCP proxy: {}; restart that agent session to pick up the current binary.",
                format_stale_proxy(
                    proxy.pid as u64,
                    proxy.session.as_deref(),
                    &proxy.running_version,
                    &installed
                )
            );
        }
    }
    if let Ok(resident) = crate::client_service::status() {
        let pending = resident
            .pending_journal_items
            .map_or("unknown".into(), |items| items.to_string());
        if resident.daemons.is_empty() {
            println!(
                "Local daemon: not running; a hook from the installed agentscm starts it when no relay answers. Pending journal items: {pending}."
            );
        }
        for daemon in &resident.daemons {
            println!(
                "Local daemon: {} (pid {}), up {}s, {} connected session(s), pending journal items: {pending}{}.",
                daemon.version,
                daemon.pid,
                daemon.uptime_secs,
                daemon.connected_sessions,
                if daemon.owns_journal {
                    ""
                } else {
                    " (journal kept by the resident or next hook)"
                },
            );
        }
    }
    if helper_issues.is_empty()
        && reply.as_array().is_some_and(Vec::is_empty)
        && matches!(checked, Some(Ok(_)))
    {
        println!(
            "No {} session has reported to the Hub yet. That is expected when none is running; start one in this checkout to see it here.",
            name
        );
    } else if reply.as_array().is_some_and(Vec::is_empty) {
        println!(
            "Unverified: call agentscm_setup_status through native MCP using this agent and its actual native session ID, then use a native edit tool on a disposable file and check again. Missing proof does not distinguish pending trust from missing login or quota. Inspect the host's own status; pipe a captured error to client doctor --diagnostic-stdin to classify it locally."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    #[test]
    fn setup_takes_every_native_agent_and_mcp() {
        use clap::ValueEnum;
        let names: Vec<String> = SetupAgent::value_variants()
            .iter()
            .map(|agent| agent.to_possible_value().unwrap().get_name().to_owned())
            .collect();
        let mut expected: Vec<String> = agentscm::clients::all_setup_names()
            .map(String::from)
            .collect();
        expected.push("mcp".into());
        assert_eq!(names, expected);
        assert_eq!(SetupAgent::from_str("mcp", false), Ok(SetupAgent::Mcp));
        assert_eq!(
            SetupAgent::from_str("cursor", false),
            Ok(SetupAgent::Native(crate::client_setup::Agent::Cursor))
        );
        assert_eq!(
            SetupAgent::from_str("opencode", false),
            Ok(SetupAgent::Native(crate::client_setup::Agent::Opencode))
        );
    }
    use std::time::Duration;

    #[test]
    fn a_managed_token_is_saved_whole_privately_and_never_over_another_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokens").join("tok_new");
        write_owned_token(&path, "synthetic-secret").unwrap();
        assert_eq!(read_token(&path).unwrap(), "synthetic-secret");
        // No temporary sibling is left behind for a reader to mistake for a token.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("tok_new")]);
        // A second write refuses, keeps the first token and does not echo either secret.
        let error = write_owned_token(&path, "other-secret")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("secret"), "{error}");
        assert_eq!(read_token(&path).unwrap(), "synthetic-secret");
    }

    #[test]
    fn a_token_is_described_as_renewing_only_when_this_computer_can_renew_it() {
        let mut connection = Connection {
            root: PathBuf::from("/synthetic/checkout"),
            origin_host: "github.com".into(),
            hub: "https://hub.example.test".into(),
            repo: "acme/widgets".into(),
            token_file: PathBuf::from("/synthetic/token"),
            report_completion: false,
            owned_token_id: None,
            owned_token_expires_at: None,
            agents: Vec::new(),
        };
        assert!(!renews(&connection));
        // A managed token still needs this computer's credential for its Hub; the synthetic
        // Hub has none saved. `connecting_with_a_first_sign_in_mints_through_the_computer`
        // covers a computer-minted token.
        connection.owned_token_id = Some("synthetic-id".into());
        assert!(!renews(&connection));
    }

    #[test]
    fn doctor_summarizes_onboarding_sessions_newest_first() {
        let reply = json!([
            {"agent":"claude","session":"old","state":"unverified","mcp_verified":true,
             "native_verified":false,"expires_at":10,"next_action":"Edit a file."},
            {"agent":"claude","session":"new","state":"ready","mcp_verified":true,
             "native_verified":true,"expires_at":20,"next_action":"Continue."},
        ]);
        assert_eq!(
            session_lines(&reply),
            [
                "claude session new: ready (MCP seen, native edit hook seen).",
                "claude session old: unverified (MCP seen, native edit hook not seen). Edit a file."
            ]
        );
        assert!(session_lines(&json!([])).is_empty());
        assert_eq!(
            session_lines(&json!({"agent":"claude"})),
            ["claude session unknown: unknown (MCP not seen, native edit hook not seen). unknown"]
        );
        assert_eq!(
            session_lines(&json!({"agent":"claude","session":"a\u{1b}[31mb","state":"ready"})),
            ["claude session a[31mb: ready (MCP not seen, native edit hook not seen)."]
        );
    }

    /// The Hub's agent-name rule: 1-64 bytes of `[A-Za-z0-9._-]`.
    fn valid_name(name: &str) {
        assert!(
            (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "{name}"
        );
    }

    #[test]
    fn default_label_uses_a_stable_random_machine_id() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            label_in(Some(dir.path())).unwrap(),
            label_in(Some(dir.path())).unwrap(),
        );
        let id = |label: &str| label[7..label.len() - 9].to_owned();
        assert!(a.starts_with("client-") && id(&a).len() == 16, "{a}");
        assert_eq!(id(&a), id(&b));
        assert_ne!(a, b);
        let file = dir.path().join("machine-id");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), id(&a));
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&file).unwrap().permissions()
            ) & 0o777,
            0o600
        );
    }

    #[test]
    fn label_survives_an_unusable_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("machine-id"), "not an id\n").unwrap();
        let blocked = dir.path().join("file");
        std::fs::write(&blocked, "x").unwrap();
        for target in [Some(dir.path()), Some(blocked.join("sub").as_path()), None] {
            let label = label_in(target).unwrap();
            assert!(label.starts_with("client-"), "{label}");
            valid_name(&label);
        }
    }

    #[test]
    fn a_corrupt_machine_id_is_repaired_and_stays_stable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("machine-id");
        std::fs::write(&file, "not an id\n").unwrap();
        let label = label_in(Some(dir.path())).unwrap();
        let repaired = std::fs::read_to_string(&file).unwrap();
        assert_eq!(repaired.len(), 16, "{repaired}");
        assert!(label.contains(&repaired), "{label}");
        assert!(label_in(Some(dir.path())).unwrap().contains(&repaired));
    }

    #[test]
    fn machine_name_replaces_the_generated_prefix_and_stays_valid() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("machine-name");
        std::fs::write(&file, "  work laptop!\n").unwrap();
        let label = label_in(Some(dir.path())).unwrap();
        assert!(
            label.starts_with("worklaptop-") && label.len() == 19,
            "{label}"
        );
        std::fs::write(&file, format!("\"; rm -rf /\n{}", "n".repeat(500))).unwrap();
        let label = label_in(Some(dir.path())).unwrap();
        valid_name(&label);
        assert!(label.starts_with("rm-rfnnnn"), "{label}");
        std::fs::write(&file, " !! \n").unwrap();
        assert!(label_in(Some(dir.path())).unwrap().starts_with("client-"));
    }

    #[test]
    fn lifecycle_lease_serializes_client_mutations_and_releases() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("client-lifecycle.lock");
        let first = lifecycle_lock_at(&path).unwrap();
        assert!(lifecycle_lock_at(&path).is_err());
        drop(first);
        assert!(lifecycle_lock_at(&path).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn setup_program_is_rechecked_after_lifecycle_acquisition() {
        let temp = tempfile::tempdir().unwrap();
        let program = temp.path().join("agentscm");
        std::fs::write(&program, b"program").unwrap();
        assert!(validate_setup_program(&program).is_ok());
        std::fs::remove_file(&program).unwrap();
        assert!(validate_setup_program(&program).is_err());
    }

    fn fake_hub(responses: Vec<(u16, Value)>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for (status, response) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let expected = loop {
                    let mut chunk = [0_u8; 4096];
                    let count = stream.read(&mut chunk).unwrap();
                    request.extend_from_slice(&chunk[..count]);
                    if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        break end + 4 + length;
                    }
                };
                while request.len() < expected {
                    let mut chunk = [0_u8; 4096];
                    let count = stream.read(&mut chunk).unwrap();
                    request.extend_from_slice(&chunk[..count]);
                }
                sender.send(String::from_utf8(request).unwrap()).unwrap();
                let body = response.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (format!("http://{address}"), receiver)
    }

    #[tokio::test]
    async fn mint_and_identity_checks_keep_secrets_in_authorization() {
        let expiry = unix_now() + 3600;
        let (hub, requests) = fake_hub(vec![
            (
                201,
                json!({"id":"tok_synthetic", "token":"agent-synthetic"}),
            ),
            (
                200,
                json!({
                    "token":{"repository":"Acme/Widgets", "read_only":false, "expires_at":expiry},
                    "owner":{"provider":"gitlab", "host":"127.0.0.1", "login":"member"}
                }),
            ),
        ]);
        // Named here: `token_name` reads and writes the real config directory.
        let (status, minted) = mint_named(&hub, "session-synthetic", "acme/widgets", "synthetic")
            .await
            .unwrap();
        assert_eq!(status, 201);
        assert_eq!(minted["token"], "agent-synthetic");
        let connection = Connection {
            root: std::env::temp_dir(),
            origin_host: "127.0.0.1".into(),
            hub,
            repo: "acme/widgets".into(),
            token_file: std::env::temp_dir().join("unused-token"),
            report_completion: false,
            owned_token_id: None,
            owned_token_expires_at: None,
            agents: Vec::new(),
        };
        let verified = verify_token(&connection, "agent-synthetic").await.unwrap();
        assert_eq!(verified.login, "member");
        assert_eq!(verified.repository, "Acme/Widgets");

        let mint = requests.recv().unwrap();
        let (headers, body) = mint.split_once("\r\n\r\n").unwrap();
        assert!(headers.contains("authorization: Bearer session-synthetic"));
        assert!(!body.contains("session-synthetic"));
        assert!(body.contains("\"repository\":\"acme/widgets\""));
        assert!(body.contains("\"ttl_seconds\":2592000"));
        let whoami = requests.recv().unwrap();
        assert!(whoami.starts_with("GET /v1/hub/whoami HTTP/1.1"));
        assert!(whoami.contains("authorization: Bearer agent-synthetic"));
    }

    #[test]
    fn provider_inference_is_bounded_to_public_defaults() {
        assert!(matches!(
            inferred_provider("github.com"),
            Some(Provider::Github)
        ));
        assert!(matches!(
            inferred_provider("gitlab.com"),
            Some(Provider::Gitlab)
        ));
        assert!(inferred_provider("forge.example.test").is_none());
    }

    #[tokio::test]
    async fn saved_session_identity_must_match_provider_and_origin_host() {
        let (hub, requests) = fake_hub(vec![
            (
                200,
                json!({"user":{"provider":"gitlab", "host":"127.0.0.1"}}),
            ),
            (
                200,
                json!({"user":{"provider":"github", "host":"127.0.0.1"}}),
            ),
        ]);
        assert!(
            hub_identity_matches(&hub, "session-synthetic", Provider::Gitlab, "127.0.0.1")
                .await
                .unwrap()
        );
        assert!(
            !hub_identity_matches(&hub, "session-synthetic", Provider::Gitlab, "127.0.0.1")
                .await
                .unwrap()
        );
        for _ in 0..2 {
            let request = requests.recv().unwrap();
            assert!(request.starts_with("GET /v1/hub/session HTTP/1.1"));
            assert!(request.contains("authorization: Bearer session-synthetic"));
        }
    }

    #[test]
    fn removal_uses_the_exact_lexical_root_even_after_checkout_deletion() {
        let parent = tempfile::tempdir().unwrap();
        let deleted = parent.path().join("deleted-checkout");
        assert!(!deleted.exists());
        assert_eq!(removal_root(Some(&deleted)).unwrap(), deleted);
        assert_ne!(
            removal_root(Some(&parent.path().join("deleted-checkout/subdir"))).unwrap(),
            deleted
        );
    }
}
