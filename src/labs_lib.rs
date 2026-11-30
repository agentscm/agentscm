//! Experimental CLI command handlers.
#![cfg_attr(not(unix), allow(dead_code))]
#[cfg(unix)]
#[path = "../crates/labs/src/git_export_cli.rs"]
mod git_export_cli;
#[cfg(unix)]
#[path = "../crates/labs/src/git_reconcile_cli.rs"]
mod git_reconcile_cli;
#[cfg(unix)]
#[path = "../crates/labs/src/git_remote_cli.rs"]
mod git_remote_cli;
#[cfg(unix)]
mod git_snapshot_cli;
#[path = "../crates/labs/src/hub_commands.rs"]
pub mod hub_commands;

#[path = "../crates/labs/src/local_recovery_cli.rs"]
mod local_recovery_cli;
#[cfg(unix)]
#[path = "../crates/labs/src/merge_cli.rs"]
mod merge_cli;

#[cfg(unix)]
mod agent_stop;
#[cfg(unix)]
mod agent_stop_install;
#[cfg(unix)]
mod agent_task_cli;
#[cfg(unix)]
mod agent_task_stop;
#[cfg(unix)]
mod attached_worktree_cli;
#[cfg(unix)]
mod continuation_cli;
#[cfg(unix)]
mod guided_cli;
#[cfg(unix)]
mod hosted_workflow_client;
#[cfg(unix)]
mod local_ci_cli;
#[cfg(unix)]
mod local_validation_cli;
#[cfg(unix)]
use agentscm_client::managed_work;
#[cfg(unix)]
mod operating_policy_cli;
#[cfg(unix)]
mod pipeline_cli;
#[cfg(unix)]
mod setup;
#[cfg(unix)]
mod setup_cli;
#[cfg(unix)]
mod skill_cli;
pub mod skill_workflow_cli;
#[cfg(unix)]
mod skill_workflow_loop;
#[cfg(unix)]
mod skill_workflow_mcp;
#[cfg(unix)]
mod workflow_cli;
#[cfg(unix)]
mod workspace_client;

#[cfg(unix)]
#[path = "../crates/labs/src/change_capture_cli.rs"]
mod change_capture_cli;
use agentscm::authority::Authority;
use agentscm::checks::{SourcePathsRecipe, SourcePathsRequest};
use agentscm::context::{
    ChangeId, MAX_REVIEW_CONTEXT_BYTES, ReviewContext, SUPPORTED_CAPABILITIES,
};
#[cfg(unix)]
use agentscm::execution::{
    Cancellation, CommandCheckRequest, CommandRecipe, OciBackend, environment_digest,
};
use agentscm::model::{Approval, FileChange, IntegrateRequest, PrepareLandingRequest};
use agentscm::store::Engine;
use agentscm::{Error, Result};
#[cfg(unix)]
use agentscm_client::distribution;
#[cfg(unix)]
use agentscm_client::{client_cli, client_config, hub_cli, publish_cli};
use clap::Subcommand;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{
    fs::DirBuilder,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
};
const MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_EVENT_LIMIT: usize = 1_000;
const MAX_DIFF_LIMIT: usize = 10_000;

#[derive(Debug, Subcommand)]
pub enum LabsCommand {
    /// [experimental] Capture local agent events and observed command receipts.
    #[command(hide = true)]
    #[cfg(unix)]
    ChangeCapture {
        #[command(subcommand)]
        command: change_capture_cli::ChangeCaptureCommand,
    },
    /// [experimental] Bind an existing Git worktree to native source qualification.
    #[command(hide = true)]
    #[cfg(unix)]
    AttachedWorktree {
        #[command(subcommand)]
        command: attached_worktree_cli::AttachedWorktreeCommand,
    },
    /// [experimental] Operate or consume agent-owned workflow tasks.
    #[command(hide = true)]
    #[cfg(unix)]
    AgentTask {
        #[command(subcommand)]
        command: agent_task_cli::AgentTaskCommand,
    },
    /// [experimental] Create trusted local CI device keys and enrollment requests.
    #[command(hide = true)]
    #[cfg(unix)]
    LocalCi {
        #[command(subcommand)]
        command: local_ci_cli::LocalCiCommand,
    },
    /// [experimental] Produce, show and verify Git-bound local validation attestations.
    #[command(hide = true)]
    #[cfg(unix)]
    LocalValidation {
        #[command(subcommand)]
        command: local_validation_cli::LocalValidationCommand,
    },
    /// [experimental] Browse, adopt and follow the supported skills (self-reported evidence).
    #[command(hide = true)]
    #[cfg(unix)]
    Skill {
        #[command(subcommand)]
        command: skill_cli::SkillCommand,
    },
    /// [experimental] Run bounded repository skill workflows on immutable local source.
    #[command(hide = true)]
    SkillWorkflow {
        #[command(subcommand)]
        command: skill_workflow_cli::SkillWorkflowCommand,
    },
    /// [experimental] Install repository rules and run local productive pipelines.
    #[command(hide = true)]
    #[cfg(unix)]
    Pipeline {
        #[command(subcommand)]
        command: pipeline_cli::PipelineCommand,
    },
    /// [experimental] Continue managed work with another installed coding agent.
    #[command(hide = true)]
    #[cfg(unix)]
    Continuation {
        #[command(subcommand)]
        command: continuation_cli::ContinuationCommand,
    },
    /// [experimental] Draft, rehearse and activate bounded team operating rules.
    #[command(hide = true)]
    #[cfg(unix)]
    OperatingPolicy {
        #[command(subcommand)]
        command: operating_policy_cli::OperatingPolicyCommand,
    },
    /// [experimental] Contributor helper: initialize or inspect an explicitly owned local native installation. New users run `agentscm quickstart`.
    #[cfg(unix)]
    #[command(hide = true)]
    Setup {
        #[command(subcommand)]
        command: setup_cli::SetupCommand,
    },
    /// Guide one trusted-local Change through explicit review and landing.
    #[command(hide = true)]
    #[cfg(unix)]
    Workflow {
        #[command(subcommand)]
        command: guided_cli::WorkflowCommand,
    },
    /// [experimental] Export an integrated snapshot to a separately owned local Git mirror.
    #[command(hide = true)]
    #[cfg(unix)]
    GitExport {
        #[command(subcommand)]
        command: git_export_cli::GitExportCommand,
    },
    /// [experimental] Observe an explicit local Git/native pair without changing branch authority.
    #[command(hide = true)]
    #[cfg(unix)]
    GitReconcile {
        #[command(subcommand)]
        command: git_reconcile_cli::GitReconcileCommand,
    },
    /// Back up and restore physically isolated trusted-local state.
    #[command(hide = true)]
    Recovery {
        #[command(subcommand)]
        command: local_recovery_cli::RecoveryCommand,
    },
    /// [experimental] Capture a clean committed Git tree as a native revision.
    #[command(hide = true)]
    #[cfg(unix)]
    GitSnapshot {
        #[command(subcommand)]
        command: git_snapshot_cli::GitSnapshotCommand,
    },
    /// [experimental] Create the native source store in --data-dir (not the hub or agent wiring).
    #[command(hide = true)]
    Init,
    /// [experimental] Manage durable trusted-local divergent source merge sessions.
    #[command(hide = true)]
    #[cfg(unix)]
    Merge {
        #[command(subcommand)]
        command: merge_cli::MergeCommand,
    },
    /// [experimental] Start a stable change from an immutable review context.
    #[command(hide = true)]
    Start {
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Explicit Git fetch and recoverable ref publication.
    #[command(hide = true)]
    #[cfg(unix)]
    GitRemote(git_remote_cli::GitRemoteArgs),
    /// Internal scoped credential helper; never used for interactive sign-in.
    #[command(hide = true)]
    #[cfg(unix)]
    GitRemoteCredential { operation: String },
    /// [experimental] Show a change and its exact current review context.
    #[command(hide = true)]
    Show { repository: String, change: String },
    /// [experimental] Replace a change's context only at the expected generation.
    #[command(hide = true)]
    Context {
        expected_version: u64,
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Inspect an immutable historical review context by digest.
    #[command(hide = true)]
    ReviewContext { digest: String },
    /// [experimental] Manage a native local working directory.
    #[command(hide = true)]
    #[cfg(unix)]
    Workspace {
        #[command(subcommand)]
        command: workflow_cli::WorkspaceCommand,
    },
    /// [experimental] Connect local agents to a pinned workspace timeline.
    #[command(hide = true)]
    #[cfg(unix)]
    WorkspaceClient {
        #[command(subcommand)]
        command: workspace_client::WorkspaceClientCommand,
    },
    /// [experimental] Exchange source objects through offline files.
    #[command(hide = true)]
    #[cfg(unix)]
    Sync {
        #[command(subcommand)]
        command: workflow_cli::SyncCommand,
    },
    /// [experimental] Compute the canonical digest of a source-path check recipe.
    #[command(hide = true)]
    CheckRecipe {
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Register an exact-context controller check attempt.
    #[command(hide = true)]
    CheckSourcePaths {
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Execute a pending built-in source-path check.
    #[command(hide = true)]
    CheckRun {
        attempt_id: String,
        expected_generation: u64,
    },
    /// [experimental] Cancel an attempt at its expected run generation.
    #[command(hide = true)]
    CheckCancel {
        attempt_id: String,
        expected_generation: u64,
        reason: String,
    },
    /// [experimental] Mark an interrupted attempt incomplete at its expected generation.
    #[command(hide = true)]
    CheckRecover {
        attempt_id: String,
        expected_generation: u64,
        reason: String,
    },
    /// [experimental] Compute the environment and canonical digests of a command check recipe.
    #[command(hide = true)]
    #[cfg(unix)]
    #[command(name = "check-command-recipe")]
    IsolatedCheckRecipe {
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Register an exact-context isolated command check attempt.
    #[command(hide = true)]
    #[cfg(unix)]
    #[command(name = "check-command")]
    IsolatedCheckCreate {
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Run a pending command check in an isolated container.
    #[command(hide = true)]
    #[cfg(unix)]
    #[command(name = "check-run-command")]
    IsolatedCheckRun {
        attempt_id: String,
        expected_generation: u64,
        /// Trusted absolute path of the Docker CLI executable.
        #[arg(long)]
        docker: PathBuf,
        /// Existing local Unix socket of the trusted Docker daemon.
        #[arg(long)]
        docker_socket: PathBuf,
    },
    /// [experimental] Cancel a pending or running command check, reconciling any container it owns.
    #[command(hide = true)]
    #[cfg(unix)]
    #[command(name = "check-cancel-command")]
    IsolatedCheckCancel {
        attempt_id: String,
        expected_generation: u64,
        reason: String,
        /// Trusted absolute path of the Docker CLI executable; required to reconcile a container.
        #[arg(long, requires = "docker_socket")]
        docker: Option<PathBuf>,
        /// Existing local Unix socket of the trusted Docker daemon.
        #[arg(long, requires = "docker")]
        docker_socket: Option<PathBuf>,
    },
    /// [experimental] Mark an interrupted running command check incomplete once its container is confirmed gone.
    #[command(hide = true)]
    #[cfg(unix)]
    #[command(name = "check-recover-command")]
    IsolatedCheckRecover {
        attempt_id: String,
        expected_generation: u64,
        reason: String,
        /// Trusted absolute path of the Docker CLI executable; required to reconcile a container.
        #[arg(long, requires = "docker_socket")]
        docker: Option<PathBuf>,
        /// Existing local Unix socket of the trusted Docker daemon.
        #[arg(long, requires = "docker")]
        docker_socket: Option<PathBuf>,
        /// Finish as indeterminate, keeping the handle, when container removal cannot be confirmed.
        #[arg(long)]
        abandon_unconfirmed: bool,
    },
    /// [experimental] Inspect a retained command check attempt and its record.
    #[command(hide = true)]
    #[cfg(unix)]
    #[command(name = "check-command-show")]
    IsolatedCheckShow { attempt_id: String },
    /// [experimental] Derive the candidate revision from a successful agent run's stdout.
    #[command(hide = true)]
    #[cfg(unix)]
    #[command(name = "check-command-candidate")]
    IsolatedCheckCandidate { attempt_id: String },
    /// [experimental] Inspect a retained controller check attempt.
    #[command(hide = true)]
    CheckShow { attempt_id: String },
    /// [experimental] Inspect immutable controller evidence.
    #[command(hide = true)]
    CheckEvidence { digest: String },
    /// [experimental] Create an immutable revision from a JSON request.
    #[command(hide = true)]
    Checkpoint {
        /// JSON file, or - for standard input.
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] List or find paths in one bounded manifest page, without file contents.
    #[command(hide = true)]
    Files {
        revision: String,
        /// JSON cursor string from a previous page, saved in a file.
        #[arg(long)]
        cursor: Option<PathBuf>,
        /// Maximum manifest entries scanned in this page, before filtering.
        #[arg(long, default_value_t = 1000)]
        limit: usize,
        /// Include this exact path and its descendants.
        #[arg(long)]
        prefix: Option<String>,
        /// Include paths containing this literal, case-sensitive text.
        #[arg(long)]
        contains: Option<String>,
    },
    /// [experimental] Resolve one path's manifest membership without reading its blob.
    #[command(hide = true)]
    Stat { revision: String, path: String },
    /// [experimental] Read one file from an immutable revision.
    #[command(hide = true)]
    Read { revision: String, path: String },
    /// [experimental] Compare two immutable revisions.
    #[command(hide = true)]
    Diff {
        left: String,
        right: String,
        #[arg(long, default_value_t = 1_000)]
        limit: usize,
    },
    /// [experimental] Resume a bounded source diff. Cursor files contain a JSON string.
    #[command(hide = true)]
    DiffPage {
        left: String,
        right: String,
        #[arg(long)]
        cursor: Option<PathBuf>,
        #[arg(long, default_value_t = 1_000)]
        limit: usize,
    },
    /// [experimental] Inspect a bounded history page. Cursor files contain a JSON string.
    #[command(hide = true)]
    History {
        revision: String,
        #[arg(long)]
        cursor: Option<PathBuf>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// [experimental] Inspect head relation with bounded resumable graph traversal.
    #[command(hide = true)]
    Relation {
        left: String,
        right: String,
        #[arg(long)]
        cursor: Option<PathBuf>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// [experimental] Record a local human approval from JSON.
    #[command(hide = true)]
    Approve {
        /// JSON file, or - for standard input.
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Revoke a local approval.
    #[command(hide = true)]
    Revoke { approval_id: String },
    /// [experimental] Show or conditionally advance the policy epoch.
    #[command(hide = true)]
    Policy {
        /// Expected current epoch. When present, advances it by one.
        #[arg(long)]
        advance: Option<u64>,
    },
    /// [experimental] Show a protected target, or null when it does not exist.
    #[command(hide = true)]
    Target { name: String },
    /// [experimental] Conditionally integrate a revision from a JSON request.
    #[command(hide = true)]
    Integrate {
        /// JSON file, or - for standard input.
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Initialize an absent protected target from a JSON request.
    #[command(hide = true)]
    InitializeTarget {
        /// JSON file, or - for standard input.
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] Publish an exact landing revision and rebind a change to it, from a JSON request.
    #[command(hide = true)]
    PrepareLanding {
        /// JSON file, or - for standard input.
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    /// [experimental] List integration events after a sequence number.
    #[command(hide = true)]
    Events {
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointInput {
    parent: Option<String>,
    #[serde(default)]
    parents: Option<Vec<String>>,
    changes: Vec<FileChange>,
}

pub async fn run(data_dir: &Path, command: LabsCommand) -> Result<i32> {
    match command {
        #[cfg(unix)]
        LabsCommand::ChangeCapture { command } => {
            let code = change_capture_cli::run(command).await?;
            if code != 0 {
                return Ok(code);
            }
        }
        #[cfg(unix)]
        LabsCommand::AgentTask { command } => {
            print_json(&agent_task_cli::run(data_dir, command).await?);
        }
        #[cfg(unix)]
        LabsCommand::LocalCi { command } => {
            print_json(&local_ci_cli::run(command)?);
        }
        #[cfg(unix)]
        LabsCommand::LocalValidation { command } => {
            let code = local_validation_cli::run(command).await?;
            if code != 0 {
                return Ok(code);
            }
        }
        #[cfg(unix)]
        LabsCommand::Skill { command } => {
            skill_cli::run(data_dir, command).await?;
        }
        LabsCommand::SkillWorkflow { command } => {
            skill_workflow_cli::run(data_dir, command).await?;
        }
        #[cfg(unix)]
        LabsCommand::Pipeline { command } => {
            print_json(&pipeline_cli::run(data_dir, command).await?);
        }
        #[cfg(unix)]
        LabsCommand::Continuation { command } => {
            print_json(&continuation_cli::run(data_dir, command).await?);
        }
        #[cfg(unix)]
        LabsCommand::OperatingPolicy { command } => {
            print_json(&operating_policy_cli::run(data_dir, command).await?);
        }
        #[cfg(unix)]
        LabsCommand::Setup { command } => match setup_cli::run(command) {
            Ok(value) => print_json(&value),
            Err(error) => {
                eprintln!("{}", json!({"ok":false,"error":error}));
                return Ok(1);
            }
        },
        #[cfg(unix)]
        LabsCommand::Workflow { command } => {
            print_json(&guided_cli::run(data_dir, command)?);
        }
        #[cfg(unix)]
        LabsCommand::GitExport { command } => {
            print_json(&git_export_cli::run(command, data_dir)?);
        }
        #[cfg(unix)]
        LabsCommand::GitRemoteCredential { operation } => {
            git_remote_cli::credential(&operation)?;
        }
        #[cfg(unix)]
        LabsCommand::GitRemote(args) => {
            print_json(&git_remote_cli::run(args, data_dir)?);
        }
        #[cfg(unix)]
        LabsCommand::AttachedWorktree { command } => {
            print_json(&attached_worktree_cli::run(data_dir, command).await?);
        }
        #[cfg(unix)]
        LabsCommand::GitReconcile { command } => {
            print_json(&git_reconcile_cli::run(command, data_dir)?);
        }
        LabsCommand::Recovery { command } => {
            print_json(&local_recovery_cli::run(data_dir, command)?);
        }
        #[cfg(unix)]
        LabsCommand::GitSnapshot { command } => {
            print_json(&git_snapshot_cli::run(data_dir, command)?);
        }
        LabsCommand::Init => {
            Engine::open(data_dir)?;
            let authority = Authority::open(data_dir)?;
            print_json(&json!({"ok": true, "data_dir": data_dir,
                "repository": authority.repository_id()?}));
        }
        #[cfg(unix)]
        LabsCommand::Merge { command } => {
            print_json(&merge_cli::merge(data_dir, command)?);
        }
        LabsCommand::Start { input } => {
            let context = read_context(&input)?;
            let mut authority = Authority::open(data_dir)?;
            let change = authority.start_change(&context)?;
            print_json(&json!({"ok": true, "change": change,
                "readiness": context.readiness(SUPPORTED_CAPABILITIES)}));
        }
        LabsCommand::Show { repository, change } => {
            let authority = Authority::open(data_dir)?;
            let change = authority.change(&ChangeId {
                repository,
                id: change,
            })?;
            let context = authority.review_context(&change.context_digest)?;
            print_json(&json!({"ok": true, "change": change, "context": context,
                "readiness": context.readiness(SUPPORTED_CAPABILITIES)}));
        }
        LabsCommand::Context {
            expected_version,
            input,
        } => {
            let context = read_context(&input)?;
            let mut authority = Authority::open(data_dir)?;
            let change = authority.update_change_context(expected_version, &context)?;
            print_json(&json!({"ok": true, "change": change,
                "readiness": context.readiness(SUPPORTED_CAPABILITIES)}));
        }
        LabsCommand::ReviewContext { digest } => {
            let authority = Authority::open(data_dir)?;
            let context = authority.review_context(&digest)?;
            print_json(&json!({"ok": true, "digest": digest, "context": context,
                "readiness": context.readiness(SUPPORTED_CAPABILITIES)}));
        }
        #[cfg(unix)]
        LabsCommand::WorkspaceClient { command } => {
            workspace_client::run(data_dir, command)?;
        }
        #[cfg(unix)]
        LabsCommand::Workspace { command } => {
            print_json(&workflow_cli::workspace(data_dir, command)?);
        }
        #[cfg(unix)]
        LabsCommand::Sync { command } => {
            print_json(&workflow_cli::sync(data_dir, command)?);
        }
        LabsCommand::CheckRecipe { input } => {
            let recipe: SourcePathsRecipe = read_json(&input)?;
            print_json(&json!({"ok":true,"recipe_sha256":recipe.digest()?}));
        }
        LabsCommand::CheckSourcePaths { input } => {
            let request: SourcePathsRequest = read_json(&input)?;
            let mut authority = Authority::open(data_dir)?;
            print_json(
                &json!({"ok":true,"attempt":authority.create_source_paths_attempt(&request)?}),
            );
        }
        LabsCommand::CheckRun {
            attempt_id,
            expected_generation,
        } => {
            let engine = Engine::open(data_dir)?;
            let mut authority = Authority::open(data_dir)?;
            print_json(
                &json!({"ok":true,"attempt":authority.run_source_paths_attempt(&engine, &attempt_id, expected_generation)?}),
            );
        }
        LabsCommand::CheckCancel {
            attempt_id,
            expected_generation,
            reason,
        } => {
            let mut authority = Authority::open(data_dir)?;
            print_json(
                &json!({"ok":true,"attempt":authority.cancel_check_attempt(&attempt_id, expected_generation, &reason)?}),
            );
        }
        LabsCommand::CheckRecover {
            attempt_id,
            expected_generation,
            reason,
        } => {
            let mut authority = Authority::open(data_dir)?;
            print_json(
                &json!({"ok":true,"attempt":authority.recover_check_attempt(&attempt_id, expected_generation, &reason)?}),
            );
        }
        #[cfg(unix)]
        LabsCommand::IsolatedCheckRecipe { input } => {
            // Fill in the environment digest so authors need not compute it by hand.
            let mut recipe: CommandRecipe = read_json(&input)?;
            recipe.environment_sha256 = environment_digest(&recipe.environment)?;
            print_json(&json!({"ok":true,"recipe_sha256":recipe.digest()?,"recipe":recipe}));
        }
        #[cfg(unix)]
        LabsCommand::IsolatedCheckCreate { input } => {
            let request: CommandCheckRequest = read_json(&input)?;
            let mut authority = Authority::open(data_dir)?;
            print_json(&json!({"ok":true,"attempt":authority.create_command_attempt(&request)?}));
        }
        #[cfg(unix)]
        LabsCommand::IsolatedCheckRun {
            attempt_id,
            expected_generation,
            docker,
            docker_socket,
        } => {
            let engine = Engine::open(data_dir)?;
            let mut authority = Authority::open(data_dir)?;
            let work_dir = private_execution_dir(data_dir)?;
            let config = PrivateExecutionDirectory::create(&work_dir)?;
            let backend = OciBackend::new(&docker, &docker_socket, &config.0)?;
            // The collector then kills and removes the container and the run finishes cancelled.
            let cancel = Cancellation::default();
            // Register both before any container can exist, so neither signal kills the process.
            use tokio::signal::unix::{SignalKind, signal};
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            let signals = tokio::spawn({
                let cancel = cancel.clone();
                async move {
                    tokio::select! {
                        _ = interrupt.recv() => {}
                        _ = terminate.recv() => {}
                    }
                    cancel.cancel();
                }
            });
            // The run blocks; let the runtime move the signal task to another worker.
            let result = tokio::task::block_in_place(|| {
                authority.run_command_attempt(
                    &engine,
                    &backend,
                    &work_dir,
                    &attempt_id,
                    expected_generation,
                    &cancel,
                )
            });
            signals.abort();
            print_command_attempt(&authority, &result?)?;
        }
        #[cfg(unix)]
        LabsCommand::IsolatedCheckCancel {
            attempt_id,
            expected_generation,
            reason,
            docker,
            docker_socket,
        } => {
            let mut authority = Authority::open(data_dir)?;
            let work_dir = private_execution_dir(data_dir)?;
            let runtime = optional_backend(docker, docker_socket, &work_dir)?;
            let attempt = authority.cancel_command_attempt(
                runtime.as_ref().map(|(_, backend)| backend),
                &work_dir,
                &attempt_id,
                expected_generation,
                &reason,
            )?;
            print_command_attempt(&authority, &attempt)?;
        }
        #[cfg(unix)]
        LabsCommand::IsolatedCheckRecover {
            attempt_id,
            expected_generation,
            reason,
            docker,
            docker_socket,
            abandon_unconfirmed,
        } => {
            let mut authority = Authority::open(data_dir)?;
            let work_dir = private_execution_dir(data_dir)?;
            let runtime = optional_backend(docker, docker_socket, &work_dir)?;
            let attempt = authority.recover_command_attempt(
                runtime.as_ref().map(|(_, backend)| backend),
                &work_dir,
                &attempt_id,
                expected_generation,
                abandon_unconfirmed,
                &reason,
            )?;
            print_command_attempt(&authority, &attempt)?;
        }
        #[cfg(unix)]
        LabsCommand::IsolatedCheckShow { attempt_id } => {
            let authority = Authority::open(data_dir)?;
            print_command_attempt(&authority, &authority.command_attempt(&attempt_id)?)?;
        }
        #[cfg(unix)]
        LabsCommand::IsolatedCheckCandidate { attempt_id } => {
            let engine = Engine::open(data_dir)?;
            let authority = Authority::open(data_dir)?;
            print_json(
                &json!({"ok":true,"candidate":authority.command_candidate(&engine, &attempt_id)?}),
            );
        }
        LabsCommand::CheckShow { attempt_id } => {
            let authority = Authority::open(data_dir)?;
            print_json(&json!({"ok":true,"attempt":authority.check_attempt(&attempt_id)?}));
        }
        LabsCommand::CheckEvidence { digest } => {
            let authority = Authority::open(data_dir)?;
            print_json(&json!({"ok":true,"evidence":authority.check_evidence(&digest)?}));
        }
        LabsCommand::Checkpoint { input } => {
            let request: CheckpointInput = read_json(&input)?;
            let engine = Engine::open(data_dir)?;
            let revision = match request.parents {
                Some(parents) if request.parent.is_none() => {
                    engine.checkpoint_with_parents(&parents, &request.changes)?
                }
                Some(_) => {
                    return Err(Error::Invalid(
                        "checkpoint cannot specify both parent and parents".into(),
                    ));
                }
                None => engine.checkpoint(request.parent.as_deref(), &request.changes)?,
            };
            print_json(&json!({"ok": true, "revision": revision}));
        }
        LabsCommand::Files {
            revision,
            cursor,
            limit,
            prefix,
            contains,
        } => {
            require_limit(limit, agentscm::store::MAX_FILE_PAGE, "files")?;
            if let Some(prefix) = &prefix {
                agentscm::store::validate_path(prefix)?;
            }
            if contains
                .as_ref()
                .is_some_and(|text| text.is_empty() || text.len() > 1024)
            {
                return Err(Error::Invalid(
                    "path search text must contain 1 to 1024 bytes".into(),
                ));
            }
            let engine = Engine::open(data_dir)?;
            let reader = agentscm::store::SourceReader::new(&engine);
            let cursor: Option<String> = cursor.as_deref().map(read_json).transpose()?;
            let page = reader.list_files(&revision, cursor.as_deref(), limit)?;
            let scanned = page.entries.len();
            let entries: Vec<_> = page
                .entries
                .into_iter()
                .filter(|entry| {
                    prefix.as_ref().is_none_or(|prefix| {
                        entry.path == *prefix
                            || entry
                                .path
                                .strip_prefix(prefix)
                                .is_some_and(|suffix| suffix.starts_with('/'))
                    }) && contains
                        .as_ref()
                        .is_none_or(|text| entry.path.contains(text))
                })
                .collect();
            print_json(
                &json!({"ok": true, "revision": revision, "entries": entries,
                "scanned": scanned, "next": page.next, "complete": page.next.is_none()}),
            );
        }
        LabsCommand::Stat { revision, path } => {
            let engine = Engine::open(data_dir)?;
            let entry = agentscm::store::SourceReader::new(&engine).stat_file(&revision, &path)?;
            print_json(&json!({"ok": true, "revision": revision, "path": path,
                "state": if entry.is_some() { "present" } else { "nonexistent" }, "entry": entry}));
        }
        LabsCommand::Read { revision, path } => {
            let engine = Engine::open(data_dir)?;
            let (kind, content) =
                agentscm::store::SourceReader::new(&engine).read_entry(&revision, &path)?;
            if content.len() > MAX_OUTPUT_BYTES {
                return Err(Error::Limit(format!(
                    "CLI source response exceeds {MAX_OUTPUT_BYTES} bytes"
                )));
            }
            let mut out = json!({"ok": true, "revision": revision, "path": path, "kind": kind});
            agentscm::guided_service::content_fields(&mut out, "", Some(&content));
            print_json(&out);
        }
        LabsCommand::Diff { left, right, limit } => {
            require_limit(limit, MAX_DIFF_LIMIT, "diff")?;
            let engine = Engine::open(data_dir)?;
            let diff = engine.diff(&left, &right, limit)?;
            print_json(&json!({"ok": true, "diff": diff}));
        }
        LabsCommand::DiffPage {
            left,
            right,
            cursor,
            limit,
        } => {
            let engine = Engine::open(data_dir)?;
            let cursor: Option<String> = cursor.as_deref().map(read_json).transpose()?;
            let page = engine.diff_page(&left, &right, cursor.as_deref(), limit)?;
            print_page(&json!({"ok":true,"page":page}))?;
        }
        LabsCommand::History {
            revision,
            cursor,
            limit,
        } => {
            let engine = Engine::open(data_dir)?;
            let cursor: Option<String> = cursor.as_deref().map(read_json).transpose()?;
            let page =
                agentscm::history::history_page(&engine, &revision, cursor.as_deref(), limit)?;
            print_page(&json!({"ok":true,"page":page}))?;
        }
        LabsCommand::Relation {
            left,
            right,
            cursor,
            limit,
        } => {
            let engine = Engine::open(data_dir)?;
            let cursor: Option<String> = cursor.as_deref().map(read_json).transpose()?;
            let page =
                agentscm::history::relation_page(&engine, &left, &right, cursor.as_deref(), limit)?;
            print_page(&json!({"ok":true,"page":page}))?;
        }
        LabsCommand::Approve { input } => {
            let approval: Approval = read_json(&input)?;
            let mut authority = Authority::open(data_dir)?;
            authority.approve(&approval)?;
            print_json(&json!({"ok": true, "approval_id": approval.approval_id}));
        }
        LabsCommand::Revoke { approval_id } => {
            let mut authority = Authority::open(data_dir)?;
            authority.revoke_approval(&approval_id)?;
            print_json(&json!({"ok": true, "approval_id": approval_id, "revoked": true}));
        }
        LabsCommand::Policy { advance } => {
            let mut authority = Authority::open(data_dir)?;
            let epoch = match advance {
                Some(expected) => authority.advance_policy(expected)?,
                None => authority.policy_epoch()?,
            };
            print_json(&json!({"ok": true, "policy_epoch": epoch}));
        }
        LabsCommand::Target { name } => {
            let authority = Authority::open(data_dir)?;
            let target = authority.target(&name)?;
            print_json(&json!({"ok": true, "name": name, "target": target}));
        }
        LabsCommand::Integrate { input } => {
            let request: IntegrateRequest = read_json(&input)?;
            let engine = Engine::open(data_dir)?;
            let mut authority = Authority::open(data_dir)?;
            let event = authority.integrate(&engine, &request)?;
            print_json(&json!({"ok": true, "event": event}));
        }
        LabsCommand::InitializeTarget { input } => {
            let request: IntegrateRequest = read_json(&input)?;
            let engine = Engine::open(data_dir)?;
            let mut authority = Authority::open(data_dir)?;
            let event = authority.initialize_target(&engine, &request)?;
            print_json(&json!({"ok": true, "event": event}));
        }
        LabsCommand::PrepareLanding { input } => {
            let request: PrepareLandingRequest = read_json(&input)?;
            let engine = Engine::open(data_dir)?;
            let mut authority = Authority::open(data_dir)?;
            let landing = authority.prepare_landing(&engine, &request)?;
            print_json(&json!({"ok": true, "landing": landing}));
        }
        LabsCommand::Events { after, limit } => {
            require_limit(limit, MAX_EVENT_LIMIT, "events")?;
            let authority = Authority::open(data_dir)?;
            let events = authority.events(after, limit)?;
            print_json(&json!({"ok": true, "events": events}));
        }
    }
    Ok(0)
}
pub fn telemetry_feature(command: &LabsCommand) -> Option<agentscm_client::telemetry::Feature> {
    use agentscm_client::telemetry::Feature;
    match command {
        LabsCommand::SkillWorkflow { command } if skill_workflow_cli::telemetry_action(command) => {
            Some(Feature::SkillWorkflow)
        }
        #[cfg(unix)]
        LabsCommand::Setup { command } if setup_cli::telemetry_action(command) => {
            Some(Feature::Setup)
        }
        #[cfg(unix)]
        LabsCommand::Workflow { command } if guided_cli::telemetry_action(command) => {
            Some(Feature::Workflow)
        }
        #[cfg(unix)]
        LabsCommand::GitSnapshot { command } if git_snapshot_cli::telemetry_action(command) => {
            Some(Feature::GitBridge)
        }
        #[cfg(unix)]
        LabsCommand::GitRemote(args) if git_remote_cli::telemetry_action(args) => {
            Some(Feature::GitBridge)
        }
        #[cfg(unix)]
        LabsCommand::GitExport { command } if git_export_cli::telemetry_action(command) => {
            Some(Feature::GitBridge)
        }
        #[cfg(unix)]
        LabsCommand::GitReconcile { command } if git_reconcile_cli::telemetry_action(command) => {
            Some(Feature::GitBridge)
        }
        #[cfg(unix)]
        LabsCommand::Workspace { command } if workflow_cli::workspace_telemetry_action(command) => {
            Some(Feature::NativeSource)
        }
        #[cfg(unix)]
        LabsCommand::Sync { .. } => Some(Feature::NativeSource),
        #[cfg(unix)]
        LabsCommand::Merge { command } if merge_cli::telemetry_action(command) => {
            Some(Feature::NativeSource)
        }
        LabsCommand::Policy { advance: Some(_) } => Some(Feature::NativeSource),
        LabsCommand::Init
        | LabsCommand::Start { .. }
        | LabsCommand::Context { .. }
        | LabsCommand::CheckRecipe { .. }
        | LabsCommand::CheckSourcePaths { .. }
        | LabsCommand::CheckRun { .. }
        | LabsCommand::CheckCancel { .. }
        | LabsCommand::CheckRecover { .. }
        | LabsCommand::Checkpoint { .. }
        | LabsCommand::Approve { .. }
        | LabsCommand::Revoke { .. }
        | LabsCommand::Integrate { .. }
        | LabsCommand::InitializeTarget { .. }
        | LabsCommand::PrepareLanding { .. } => Some(Feature::NativeSource),
        #[cfg(unix)]
        LabsCommand::IsolatedCheckRecipe { .. }
        | LabsCommand::IsolatedCheckCreate { .. }
        | LabsCommand::IsolatedCheckRun { .. }
        | LabsCommand::IsolatedCheckCancel { .. }
        | LabsCommand::IsolatedCheckRecover { .. } => Some(Feature::NativeSource),
        _ => None,
    }
}
#[cfg(unix)]
pub fn is_capture_worker(command: &LabsCommand) -> bool {
    matches!(
        command,
        LabsCommand::ChangeCapture {
            command: change_capture_cli::ChangeCaptureCommand::HookClaude
                | change_capture_cli::ChangeCaptureCommand::DeliverWorker(_)
        }
    )
}
fn require_limit(value: usize, maximum: usize, operation: &str) -> Result<()> {
    if value == 0 || value > maximum {
        return Err(Error::Limit(format!(
            "{operation} limit must be between 1 and {maximum}"
        )));
    }
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&read_bytes(path, MAX_INPUT_BYTES)?)?)
}

fn read_context(path: &Path) -> Result<ReviewContext> {
    ReviewContext::from_slice(&read_bytes(path, MAX_REVIEW_CONTEXT_BYTES as u64)?)
}

fn read_bytes(path: &Path, maximum: u64) -> Result<Vec<u8>> {
    let mut reader: Box<dyn Read> = if path == Path::new("-") {
        Box::new(io::stdin().lock())
    } else {
        Box::new(File::open(path)?)
    };
    let mut bytes = Vec::new();
    reader.by_ref().take(maximum + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > maximum {
        return Err(Error::Limit(format!("JSON input exceeds {maximum} bytes")));
    }
    Ok(bytes)
}

/// The collector requires a private, controller-owned parent for snapshots and Docker config.
#[cfg(unix)]
fn private_execution_dir(data_dir: &Path) -> Result<PathBuf> {
    // The collector requires absolute paths; the default data directory is relative.
    let path = std::fs::canonicalize(data_dir)?.join("execution");
    match DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(&path)?;
            if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
                return Err(Error::Invalid(
                    "execution directory must be an owner-private directory".into(),
                ));
            }
        }
        Err(error) => return Err(error.into()),
    }
    Ok(path)
}

/// A fresh empty private controller directory, removed on drop.
#[cfg(unix)]
struct PrivateExecutionDirectory(PathBuf);

#[cfg(unix)]
impl PrivateExecutionDirectory {
    fn create(work_dir: &Path) -> Result<Self> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|error| Error::Invalid(format!("randomness unavailable: {error}")))?;
        let path = work_dir.join(format!(
            "controller-{}",
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

#[cfg(unix)]
impl Drop for PrivateExecutionDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn optional_backend(
    docker: Option<PathBuf>,
    socket: Option<PathBuf>,
    work_dir: &Path,
) -> Result<Option<(PrivateExecutionDirectory, OciBackend)>> {
    docker
        .zip(socket)
        .map(|(docker, socket)| {
            let config = PrivateExecutionDirectory::create(work_dir)?;
            let backend = OciBackend::new(&docker, &socket, &config.0)?;
            Ok((config, backend))
        })
        .transpose()
}

#[cfg(unix)]
fn print_command_attempt(
    authority: &Authority,
    attempt: &agentscm::execution::CommandAttempt,
) -> Result<()> {
    let record = attempt
        .record_digest
        .as_deref()
        .map(|digest| authority.command_record(digest))
        .transpose()?;
    print_json(&json!({"ok":true,"attempt":attempt,"record":record}));
    Ok(())
}

fn print_json(value: &Value) {
    println!("{value}");
}

fn print_page(value: &Value) -> Result<()> {
    let output = serde_json::to_string(value)?;
    if output.len() > 32 * 1024 * 1024 {
        return Err(Error::Limit("CLI page response exceeds 32 MiB".into()));
    }
    println!("{output}");
    Ok(())
}
