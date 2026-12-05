use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{ArgGroup, Args, Error, Parser, Subcommand};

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

impl Cli {
    pub(super) fn validate(self) -> Result<Self, Error> {
        if let Command::Inbox(Inbox {
            all: true,
            command: Some(..),
        }) = self.command
        {
            return Err(Error::raw(
                ErrorKind::ArgumentConflict,
                "--all can only be used when listing issues with meari inbox",
            ));
        }
        Ok(self)
    }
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
    Daemon(Daemon),
    /// Show daemon and vault synchronization status.
    Status,
    /// List or act on synchronization issues.
    Inbox(Inbox),
}

#[derive(Args)]
pub(super) struct Daemon {
    /// Interval between remote manifest polls.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    pub(super) poll_interval: Option<u64>,
    /// Quiet period before syncing local changes.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    pub(super) debounce: Option<u64>,
    /// Append daemon logs to this file.
    #[arg(long, value_name = "PATH")]
    pub(super) log_file: Option<PathBuf>,
}

#[derive(Args)]
pub(super) struct Inbox {
    /// Include closed issues.
    #[arg(long)]
    pub(super) all: bool,
    #[command(subcommand)]
    pub(super) command: Option<InboxCommand>,
}

#[derive(Subcommand)]
pub(super) enum InboxCommand {
    /// Request approval for a held round.
    Approve {
        #[arg(allow_negative_numbers = true)]
        id: i64,
    },
    /// Acknowledge an open issue.
    Ack {
        #[arg(allow_negative_numbers = true)]
        id: i64,
    },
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
