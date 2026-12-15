use std::path::PathBuf;
use std::time::Duration;

use clap::error::ErrorKind;
use clap::{ArgGroup, Args, Error, Parser, Subcommand};
use meari_core::api::DEFAULT_HTTP_PORT;

use crate::rules::trash::{dir as trash_dir, relative_path as trash_relative_path};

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
    /// Rotate the log at this size (B, KiB, MiB, or GiB, at least 1 KiB).
    #[arg(long, value_name = "SIZE", default_value = "10MiB", value_parser = parse_log_max_size, requires = "log_file")]
    pub(super) log_max_size: u64,
    /// HTTP port on 127.0.0.1 (1024 to 65535, or 0 to let the OS choose).
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_HTTP_PORT, value_parser = http_port)]
    pub(super) http_port: u16,
    #[command(flatten)]
    pub(super) gc_timing: GcTiming,
    /// Interval between scheduled GC runs (at least 1m).
    #[arg(long, value_name = "DURATION", default_value = "24h", value_parser = parse_gc_minute_duration)]
    pub(super) gc_interval: Duration,
    /// Raise a trash issue above this entry count.
    #[arg(long, value_name = "N", default_value_t = 1_000, value_parser = clap::value_parser!(u64).range(1..))]
    pub(super) trash_limit_entries: u64,
    /// Raise a trash issue above this total size (B, KiB, MiB, or GiB).
    #[arg(long, value_name = "SIZE", default_value = "1GiB", value_parser = parse_size)]
    pub(super) trash_limit_size: u64,
}

fn http_port(value: &str) -> Result<u16, String> {
    match value.parse::<u16>() {
        Ok(port @ (0 | 1024..=u16::MAX)) => Ok(port),
        Ok(_) | Err(_) => Err("use 0 or a port between 1024 and 65535".to_owned()),
    }
}

fn parse_log_max_size(value: &str) -> Result<u64, String> {
    let size = parse_size(value)?;
    if size < 1_024 {
        return Err("use a size of at least 1KiB".to_owned());
    }
    Ok(size)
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
    /// Keep trash entries for this duration (s, m, h, or d).
    #[arg(long, value_name = "DURATION", default_value = "30d", value_parser = parse_duration)]
    pub(super) trash_retention: Duration,
    /// Minimum age of a blob before GC may delete it (at least 60s).
    #[arg(long, value_name = "DURATION", default_value = "7d", value_parser = parse_gc_minute_duration)]
    pub(super) gc_grace: Duration,
}

fn parse_gc_minute_duration(value: &str) -> Result<Duration, String> {
    let duration = parse_duration(value)?;
    if duration < Duration::from_secs(60) {
        return Err("use a duration of at least 60s".to_owned());
    }
    Ok(duration)
}

fn parse_duration(value: &str) -> Result<Duration, String> {
    let invalid = || "use a positive integer followed by s, m, h, or d".to_owned();
    let (amount, unit) = amount_and_unit(value).ok_or_else(invalid)?;
    let seconds_per_unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return Err(invalid()),
    };
    amount
        .checked_mul(seconds_per_unit)
        .map(Duration::from_secs)
        .filter(|duration| i64::try_from(duration.as_millis()).is_ok())
        .ok_or_else(|| "duration must fit in i64 milliseconds".to_owned())
}

fn parse_size(value: &str) -> Result<u64, String> {
    let invalid = || "use a positive integer followed by B, KiB, MiB, or GiB".to_owned();
    let (amount, unit) = amount_and_unit(value).ok_or_else(invalid)?;
    let bytes_per_unit = match unit {
        "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        _ => return Err(invalid()),
    };
    amount
        .checked_mul(bytes_per_unit)
        .ok_or_else(|| "size must fit in u64 bytes".to_owned())
}

fn amount_and_unit(value: &str) -> Option<(u64, &str)> {
    let unit_start = value.find(|character: char| !character.is_ascii_digit())?;
    let (amount, unit) = value.split_at(unit_start);
    let amount = amount.parse().ok()?;
    (amount > 0).then_some((amount, unit))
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
    /// List the vaults in the bucket.
    Remote,
    #[command(about = "Disconnect a vault from this device (its folder and the remote are kept).")]
    Remove { vault_id: String },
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
