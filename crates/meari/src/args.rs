use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{ArgGroup, Args, Error, Parser, Subcommand};
use meari_core::api::DEFAULT_HTTP_PORT;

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
        if let Command::Trash {
            command:
                TrashCommand::Restore {
                    paths,
                    deleted_at: Some(_),
                    ..
                },
        } = &self.command
            && paths.len() > 1
        {
            return Err(Error::raw(
                ErrorKind::ArgumentConflict,
                "--deleted-at requires exactly one path",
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
    /// List or restore files in a vault's remote trash.
    Trash {
        #[command(subcommand)]
        command: TrashCommand,
    },
}

#[derive(Subcommand)]
pub(super) enum TrashCommand {
    /// List deleted files, newest first.
    List {
        /// ID of the registered vault.
        vault_id: String,
        /// Show files originally under this vault-relative directory (empty for the whole vault).
        #[arg(long, value_name = "DIR", default_value = "", value_parser = trash_dir)]
        dir: String,
        /// Maximum number of items to show (1 to 1000).
        #[arg(long, value_name = "N", default_value_t = 200, value_parser = clap::value_parser!(u16).range(1..=1000))]
        limit: u16,
    },
    /// Restore one or more deleted files.
    Restore {
        /// ID of the registered vault.
        vault_id: String,
        /// Original vault-relative file paths, using `/` as the separator.
        #[arg(required = true, value_name = "PATH", value_parser = trash_relative_path)]
        paths: Vec<String>,
        /// Deletion time in milliseconds since the Unix epoch, for a single path.
        #[arg(long, value_name = "MS", allow_negative_numbers = true)]
        deleted_at: Option<i64>,
    },
}

fn trash_dir(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    trash_relative_path(value)
}

/// The vault-relative path rule shared by `--dir` and restore paths (frontend §6 공통): `/`
/// separates components, and no portable name contains `\`.
fn trash_relative_path(value: &str) -> Result<String, String> {
    if value.contains('\\') {
        return Err("use '/' to separate path components".to_owned());
    }
    if value
        .split('/')
        .any(|component| matches!(component, "" | "." | ".."))
    {
        return Err("use a vault-relative path without empty, '.' or '..' components".to_owned());
    }
    Ok(value.to_owned())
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
    /// HTTP port on 127.0.0.1 (1024 to 65535, or 0 to let the OS choose).
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_HTTP_PORT, value_parser = http_port)]
    pub(super) http_port: u16,
}

fn http_port(value: &str) -> Result<u16, String> {
    match value.parse::<u16>() {
        Ok(port @ (0 | 1024..=u16::MAX)) => Ok(port),
        Ok(_) | Err(_) => Err("use 0 or a port between 1024 and 65535".to_owned()),
    }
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
