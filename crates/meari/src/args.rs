use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{ArgGroup, Args, Error, Parser, Subcommand, ValueEnum};

use crate::rules::trash::{dir as trash_dir, relative_path as trash_relative_path};
use crate::settings::{
    DurationValue, SizeValue, http_port, parse_duration, parse_gc_minute_duration,
    parse_log_max_size, parse_size,
};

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
        if let Command::Vault {
            command:
                VaultCommand::Exclude(ExcludeVault {
                    action: Some(ExcludeAction::DefaultFilter),
                    value: Some(mode),
                    ..
                }),
        } = &self.command
            && mode != "on"
            && mode != "off"
        {
            return Err(Error::raw(
                ErrorKind::InvalidValue,
                "default-filter expects 'on' or 'off'",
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
    /// Configure this device and its remote. Read the secret access key from standard input.
    Setup(Setup),
    /// Show the effective settings and where they came from.
    Config,
    #[command(about = "Start Meari at logon and register its notifications.")]
    Install,
    #[command(about = "Undo meari install.")]
    Uninstall,
    /// Start the background sync daemon.
    Daemon(Daemon),
    /// Run one remote garbage collection now (ignores the daily cooldown).
    Gc(Gc),
    /// Open the running daemon's dashboard.
    Dashboard {
        /// Print the login URL without opening a browser (for SSH tunnels).
        #[arg(long)]
        no_open: bool,
    },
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

#[derive(Args)]
pub(super) struct Setup {
    /// Name of this device.
    #[arg(long)]
    pub(super) device_name: Option<String>,
    /// S3-compatible endpoint URL.
    #[arg(long)]
    pub(super) endpoint: Option<String>,
    /// Remote bucket name.
    #[arg(long)]
    pub(super) bucket: Option<String>,
    /// Access key ID for the remote bucket.
    #[arg(long)]
    pub(super) access_key_id: Option<String>,
    /// Remote region (default: auto).
    #[arg(long)]
    pub(super) region: Option<String>,
    /// Allow plain HTTP for a remote endpoint.
    #[arg(long)]
    pub(super) allow_http: bool,
    /// Save without checking the connection.
    #[arg(long)]
    pub(super) no_check: bool,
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
    /// Rotate the log at this size (B, KiB, MiB, or GiB, at least 1 KiB, default: 10MiB).
    #[arg(long, value_name = "SIZE", value_parser = parse_log_max_size)]
    pub(super) log_max_size: Option<SizeValue>,
    /// HTTP port on 127.0.0.1 (1024 to 65535, or 0 to let the OS choose, default: 47700).
    #[arg(long, value_name = "PORT", value_parser = http_port)]
    pub(super) http_port: Option<u16>,
    #[command(flatten)]
    pub(super) gc_timing: GcTiming,
    /// Interval between scheduled GC runs (at least 1m, default: 24h).
    #[arg(long, value_name = "DURATION", value_parser = parse_gc_minute_duration)]
    pub(super) gc_interval: Option<DurationValue>,
    /// Raise a trash issue above this entry count (default: 1000).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub(super) trash_limit_entries: Option<u64>,
    /// Raise a trash issue above this total size (B, KiB, MiB, or GiB, default: 1GiB).
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub(super) trash_limit_size: Option<SizeValue>,
    /// Start in setup-only mode when remote or device settings are missing.
    #[arg(long)]
    pub(crate) allow_setup: bool,
}

#[derive(Args)]
pub(super) struct Gc {
    /// Preview trash removal and blob deletion.
    #[arg(long)]
    pub(super) dry_run: bool,
    #[command(flatten)]
    pub(super) gc_timing: GcTiming,
}

#[derive(Args)]
pub(super) struct GcTiming {
    /// Keep trash entries for this duration (s, m, h, or d, default: 30d).
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub(super) trash_retention: Option<DurationValue>,
    /// Minimum age of a blob before GC may delete it (at least 60s, default: 7d).
    #[arg(long, value_name = "DURATION", value_parser = parse_gc_minute_duration)]
    pub(super) gc_grace: Option<DurationValue>,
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
    /// Exclude the directory of a held round from synchronization.
    Exclude {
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
    /// List the vaults in the bucket.
    Remote,
    #[command(about = "Disconnect a vault from this device (its folder and the remote are kept).")]
    Remove { vault_id: String },
    /// View or update a vault's exclusion rules.
    Exclude(ExcludeVault),
}

#[derive(Args)]
pub(super) struct ExcludeVault {
    pub(super) vault_id: String,
    #[arg(value_enum, requires = "value")]
    pub(super) action: Option<ExcludeAction>,
    pub(super) value: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(super) enum ExcludeAction {
    Add,
    Remove,
    DefaultFilter,
}

#[derive(Args)]
pub(super) struct AddVault {
    pub(super) vault_id: String,
    pub(super) path: PathBuf,
    #[arg(long, value_name = "URL")]
    pub(super) endpoint: Option<String>,
    #[arg(long, value_name = "NAME")]
    pub(super) bucket: Option<String>,
    #[arg(long)]
    pub(super) no_default_filter: bool,
}

#[derive(Args)]
#[command(group(ArgGroup::new("source").required(true).args(["file", "vault"])))]
pub(super) struct Inspect {
    pub(super) file: Option<PathBuf>,
    #[arg(long, value_name = "VAULT_ID")]
    pub(super) vault: Option<String>,
}
