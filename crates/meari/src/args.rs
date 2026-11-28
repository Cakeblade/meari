use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "meari",
    version,
    about = "Cross-platform serverless cloud folder sync backed by S3/R2"
)]
pub(super) struct Cli {
    /// Directory for the local index and vault locks.
    #[arg(long, global = true, value_name = "DIR")]
    pub(super) state_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub(super) command: Command,
}

#[derive(Subcommand)]
pub(super) enum Command {
    /// Register or list local vaults.
    Vault {
        #[command(subcommand)]
        command: VaultCommand,
    },
    /// Run one synchronization round for a vault.
    Sync {
        vault_id: String,
        #[arg(long)]
        accept: Option<String>,
    },
    /// Show the metadata of a local or remote manifest.
    InspectManifest(Inspect),
    /// Start the background sync daemon.
    Daemon,
    /// Show daemon and vault synchronization status.
    Status,
}

#[derive(Subcommand)]
pub(super) enum VaultCommand {
    /// Register an existing local directory as a vault.
    Add(AddVault),
    /// List the registered vaults.
    List,
}

#[derive(Args)]
pub(super) struct AddVault {
    pub(super) vault_id: String,
    pub(super) path: PathBuf,
    #[arg(long, value_name = "URL")]
    pub(super) endpoint: Option<String>,
    #[arg(long, value_name = "NAME")]
    pub(super) bucket: Option<String>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("source").required(true).args(["file", "vault"])))]
pub(super) struct Inspect {
    pub(super) file: Option<PathBuf>,
    #[arg(long, value_name = "VAULT_ID")]
    pub(super) vault: Option<String>,
}
