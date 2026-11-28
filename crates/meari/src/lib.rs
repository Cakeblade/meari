//! Meari command line: vault registration, one-shot sync, and manifest inspection (M2).

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::sync::Arc;

use clap::Parser as _;
use meari_core::storage::{ObjectStore, StorageError};
use meari_storage::s3::{S3Config, S3ObjectStore};

mod args;
mod config;
mod inspect;
mod paths;
mod report;
mod state;
mod sync;
mod timestamp;
mod vault;

use args::{Cli, Command, VaultCommand};

type CommandResult<T> = Result<T, String>;

/// The command finished.
pub const EXIT_OK: u8 = 0;
/// The command failed; a message was written to stderr.
pub const EXIT_ERROR: u8 = 1;
/// The arguments could not be parsed (clap's convention).
pub const EXIT_USAGE: u8 = 2;
/// The sync round stopped before changing anything and needs `--accept <token>`.
pub const EXIT_NEEDS_APPROVAL: u8 = 3;

/// What the command line needs from its surroundings: environment variables and a way to
/// reach the remote store. Tests substitute both.
pub trait Host {
    /// Looks up an environment variable (`std::env::var_os` in the real binary).
    fn var_os(&self, name: &str) -> Option<OsString>;

    /// Builds the remote store for `sync` and `inspect-manifest --vault`.
    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError>;
}

/// The real process environment and the S3 store.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemHost;

impl Host for SystemHost {
    fn var_os(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError> {
        Ok(Arc::new(S3ObjectStore::new(config)?))
    }
}

/// Parses `args` (the first item is the program name) and runs the command, writing results
/// to `stdout` and messages to `stderr`. Returns the process exit code.
pub async fn run<I, T>(
    args: I,
    host: &dyn Host,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let message = error.to_string();
            let message = message.strip_suffix('\n').unwrap_or(&message);
            return if error.use_stderr() {
                write_message(stderr, format_args!("{message}"), EXIT_USAGE)
            } else {
                write_message(stdout, format_args!("{message}"), EXIT_OK)
            };
        }
    };

    match execute(cli, host, stdout).await {
        Ok(code) => code,
        Err(message) => write_message(stderr, format_args!("error: {message}"), EXIT_ERROR),
    }
}

fn write_message(writer: &mut dyn Write, message: fmt::Arguments<'_>, code: u8) -> u8 {
    writeln!(writer, "{message}").map_or(EXIT_ERROR, |()| code)
}

async fn execute(cli: Cli, host: &dyn Host, stdout: &mut dyn Write) -> CommandResult<u8> {
    let state_dir = cli.state_dir;
    match cli.command {
        Command::Vault { command } => match command {
            VaultCommand::Add(input) => vault::add(host, state_dir, input, stdout).await?,
            VaultCommand::List => vault::list(host, state_dir, stdout).await?,
        },
        Command::Sync { vault_id, accept } => {
            let report = sync::once(host, state_dir, &vault_id, accept).await?;
            return report::write_sync(stdout, &vault_id, &report)
                .map_err(|error| output_error(&error));
        }
        Command::InspectManifest(input) => {
            inspect::run(host, state_dir, input, stdout).await?;
        }
        Command::Daemon => return Err("daemon is not implemented yet".to_owned()),
        Command::Status => return Err("status is not implemented yet".to_owned()),
    }
    Ok(EXIT_OK)
}

fn output_error(error: &io::Error) -> String {
    format!("could not write command output: {error}")
}
