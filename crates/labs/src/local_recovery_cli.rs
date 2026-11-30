use agentscm::Result;
use agentscm::local_recovery;
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Debug, Subcommand)]
pub enum RecoveryCommand {
    /// Capture physically isolated local state, explicit workspaces and attachments.
    Backup {
        output: PathBuf,
        #[arg(long)]
        quiesced: bool,
        #[arg(long)]
        workspace: Vec<PathBuf>,
        #[arg(long)]
        attachment: Vec<PathBuf>,
    },
    /// Verify the exact backup inventory, SQLite identities and source closure.
    Verify { backup: PathBuf },
    /// Restore to a new owned directory, initially quarantined.
    Restore {
        backup: PathBuf,
        destination: PathBuf,
    },
    /// Acknowledge physical isolation and external reconciliation, invalidate approvals.
    Activate {
        destination: PathBuf,
        #[arg(long)]
        old_writer_disabled: bool,
        #[arg(long)]
        external_state_reconciled: bool,
    },
}

pub fn run(data_dir: &Path, command: RecoveryCommand) -> Result<Value> {
    match command {
        RecoveryCommand::Backup {
            output,
            quiesced,
            workspace,
            attachment,
        } => {
            let manifest =
                local_recovery::backup(data_dir, &output, &workspace, &attachment, quiesced)?;
            Ok(json!({"ok":true,"manifest":manifest,"backup":output}))
        }
        RecoveryCommand::Verify { backup } => {
            let manifest = local_recovery::verify(&backup)?;
            Ok(json!({"ok":true,"manifest":manifest}))
        }
        RecoveryCommand::Restore {
            backup,
            destination,
        } => {
            let manifest = local_recovery::restore(&backup, &destination)?;
            let instance = local_recovery::restore_instance(&destination)?;
            Ok(
                json!({"ok":true,"manifest":manifest,"quarantined":true,"destination":destination,"restore_instance":instance}),
            )
        }
        RecoveryCommand::Activate {
            destination,
            old_writer_disabled,
            external_state_reconciled,
        } => {
            let policy_epoch = local_recovery::activate(
                &destination,
                old_writer_disabled,
                external_state_reconciled,
            )?;
            Ok(json!({"ok":true,"policy_epoch":policy_epoch,"approvals_revoked":true}))
        }
    }
}
