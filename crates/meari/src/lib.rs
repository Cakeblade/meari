//! Meari command line: vault registration, sync, daemon, dashboard, status, inbox, trash,
//! garbage collection, manifest inspection, and settings.
//!
//! Exposes [`run`] with a [`Host`] abstraction for environment, S3 store, terminal, and
//! browser injection in tests.

use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::io::{self, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use clap::Parser as _;
use meari_core::storage::{ObjectStore, StorageError};
use meari_storage::s3::{S3Config, S3ObjectStore};
use tracing_subscriber::EnvFilter;

mod args;
mod atomic_file;
mod daemon;
mod dashboard;
pub mod discovery;
mod gc;
mod inbox;
mod inspect;
mod install;
pub mod log_file;
mod paths;
#[cfg(windows)]
mod registry;
mod report;
mod rules;
mod settings;
#[cfg(any(windows, unix))]
mod signal;
mod state;
mod status;
mod sync;
mod timestamp;
mod trash;
mod vault;
pub mod web;

use args::{Cli, Command, TrashCommand, VaultCommand};
use log_file::RotatingLog;

type CommandResult<T> = Result<T, String>;

/// The command finished.
pub const EXIT_OK: u8 = 0;
/// The command failed; a message was written to stderr.
pub const EXIT_ERROR: u8 = 1;
/// The arguments could not be parsed (clap's convention).
pub const EXIT_USAGE: u8 = 2;
/// The sync round stopped before changing anything and needs `--accept <token>`.
pub const EXIT_NEEDS_APPROVAL: u8 = 3;

/// Resolves when a long-running command should stop.
pub type ShutdownSignal = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Resolves once the browser was asked to open an address (`meari dashboard`).
pub type BrowserOpening = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'static>>;

/// A registry value `meari install` reads or writes (M6-d).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryValue {
    /// `REG_SZ` (reading also accepts `REG_EXPAND_SZ`, unexpanded).
    String(String),
    /// `REG_BINARY`.
    Binary(Vec<u8>),
}

/// The current user's registry (`HKCU`). Keys are paths relative to it (`Software\…`), compared
/// without regard to case as Windows does. Missing keys and values are not errors.
pub trait UserRegistry {
    /// The value, or `None` when the key or the value does not exist.
    fn get(&self, key: &str, name: &str) -> io::Result<Option<RegistryValue>>;
    /// Writes the value, creating the key and its parents.
    fn set(&self, key: &str, name: &str, value: &RegistryValue) -> io::Result<()>;
    /// Deletes the value; succeeds when the key or the value does not exist.
    fn delete_value(&self, key: &str, name: &str) -> io::Result<()>;
    /// Deletes the key with everything under it; succeeds when it does not exist. An empty
    /// path is refused.
    fn delete_key(&self, key: &str) -> io::Result<()>;
}

/// What the command line needs from its surroundings: environment variables, a way to reach
/// the remote store, the stop signal, and logging. Tests substitute them.
pub trait Host {
    /// Looks up an environment variable (`std::env::var_os` in the real binary).
    fn var_os(&self, name: &str) -> Option<OsString>;

    /// Builds the object store used by commands that access the remote directly.
    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError>;

    /// Resolves when `meari daemon`, `meari gc`, or a direct `meari vault remove` should stop:
    /// Ctrl+C or Ctrl+Break on Windows (also closing the console, logging off, or shutting down),
    /// SIGINT or SIGTERM on Linux.
    /// The default never resolves.
    fn shutdown_signal(&self) -> ShutdownSignal {
        Box::pin(std::future::pending())
    }

    /// Starts this process's logging at `level`, with the storage client's own request logs at
    /// `warn`. `RUST_LOG` overrides both. With `file`, logging appends to the given path and
    /// rotates at the given size in bytes. The default does nothing.
    fn start_logging(&self, _level: &str, _file: Option<(&Path, u64)>) -> Result<(), String> {
        Ok(())
    }

    /// Whether standard input is an interactive terminal (`meari setup` prompts only then).
    /// The default says no.
    fn stdin_is_terminal(&self) -> bool {
        false
    }

    /// Shows `prompt` on stderr and reads one line typed at the terminal, with its line ending.
    /// `None` is end of input. The default is end of input.
    fn prompt_line(&self, _prompt: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    /// Shows `prompt` and reads one line without echoing it (the secret key), without its line
    /// ending. `None` is end of input. The default is end of input.
    fn prompt_secret(&self, _prompt: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    /// Reads the next line of standard input when it is not a terminal, with its line ending.
    /// `None` is end of input. The default is end of input.
    fn read_stdin_line(&self) -> io::Result<Option<String>> {
        Ok(None)
    }

    /// The current user's registry (`meari install`). `None` where there is none; the default.
    fn user_registry(&self) -> Option<&dyn UserRegistry> {
        None
    }

    /// The running meari executable (`std::env::current_exe` in the real binary). The default
    /// is `Unsupported`, for hosts that never install.
    fn current_exe(&self) -> io::Result<std::path::PathBuf> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Returns a `'static` backend for web `/settings` connection checks and activation.
    fn settings_host(&self) -> Arc<dyn web::SettingsHost> {
        Arc::new(web::SystemSettingsHost)
    }

    /// Opens `url` in the default browser (`meari dashboard`). The default refuses, so a host
    /// that cannot show a browser, and every test host, never opens one by accident.
    fn open_browser(&self, _url: String) -> BrowserOpening {
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this host cannot open a browser",
            ))
        })
    }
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

    #[cfg(any(windows, unix))]
    fn shutdown_signal(&self) -> ShutdownSignal {
        signal::shutdown_signal()
    }

    fn start_logging(&self, level: &str, file: Option<(&Path, u64)>) -> Result<(), String> {
        // object_store logs each retried request at info; the vault loop reports poll failures
        // itself, so its retries stay out of the default log (`RUST_LOG` can bring them back).
        let filter = self.var_os("RUST_LOG").map_or_else(
            || EnvFilter::new(format!("{level},object_store=warn")),
            |value| EnvFilter::new(value.to_string_lossy()),
        );
        let subscriber = tracing_subscriber::fmt().with_env_filter(filter);
        let result = if let Some((path, max_bytes)) = file {
            let file = RotatingLog::open(path, max_bytes)
                .map_err(|error| format!("could not open log file {}: {error}", path.display()))?;
            subscriber.with_ansi(false).with_writer(file).try_init()
        } else {
            subscriber
                .with_ansi(io::stderr().is_terminal())
                .with_writer(io::stderr)
                .try_init()
        };
        result.map_err(|error| format!("could not start logging: {error}"))
    }

    fn stdin_is_terminal(&self) -> bool {
        io::stdin().is_terminal()
    }

    fn prompt_line(&self, prompt: &str) -> io::Result<Option<String>> {
        {
            let mut stderr = io::stderr().lock();
            stderr.write_all(prompt.as_bytes())?;
            stderr.flush()?;
        }
        self.read_stdin_line()
    }

    fn prompt_secret(&self, prompt: &str) -> io::Result<Option<String>> {
        match rpassword::prompt_password(prompt) {
            Ok(line) => Ok(Some(line)),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read_stdin_line(&self) -> io::Result<Option<String>> {
        let mut line = String::new();
        let bytes = io::stdin().read_line(&mut line)?;
        Ok((bytes != 0).then_some(line))
    }

    #[cfg(windows)]
    fn user_registry(&self) -> Option<&dyn UserRegistry> {
        Some(&registry::CurrentUserRegistry)
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        std::env::current_exe()
    }

    fn open_browser(&self, url: String) -> BrowserOpening {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || open::that_detached(url))
                .await
                .map_err(io::Error::other)?
        })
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
    let cli = match Cli::try_parse_from(args).and_then(Cli::validate) {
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

    if !matches!(&cli.command, Command::Daemon(_))
        && let Err(message) = host.start_logging("warn", None)
    {
        return write_message(stderr, format_args!("error: {message}"), EXIT_ERROR);
    }
    match execute(cli, host, stdout, stderr).await {
        Ok(code) => code,
        Err(message) => write_message(stderr, format_args!("error: {message}"), EXIT_ERROR),
    }
}

fn write_message(writer: &mut dyn Write, message: fmt::Arguments<'_>, code: u8) -> u8 {
    writeln!(writer, "{message}").map_or(EXIT_ERROR, |()| code)
}

async fn execute(
    cli: Cli,
    host: &dyn Host,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> CommandResult<u8> {
    let state_dir = cli.state_dir;
    match cli.command {
        Command::Vault { command } => match command {
            VaultCommand::Add(input) => vault::add(host, state_dir, input, stdout).await?,
            VaultCommand::List => vault::list(host, state_dir, stdout).await?,
            VaultCommand::Remote => vault::remote(host, state_dir, stdout).await?,
            VaultCommand::Remove { vault_id } => {
                vault::remove(host, state_dir, &vault_id, stdout).await?;
            }
            VaultCommand::Exclude(input) => vault::exclude(host, state_dir, input, stdout).await?,
        },
        Command::Sync { vault_id, accept } => {
            let report = sync::once(host, state_dir, &vault_id, accept).await?;
            return report::write_sync(stdout, &vault_id, &report)
                .map_err(|error| output_error(&error));
        }
        Command::InspectManifest(input) => {
            inspect::run(host, state_dir, input, stdout).await?;
        }
        Command::Daemon(input) => {
            return Box::pin(run_daemon(host, state_dir, &input, stderr)).await;
        }
        Command::Gc(input) => return gc::run(host, state_dir, &input, stdout).await,
        Command::Setup(input) => settings::setup(host, state_dir, input, stdout).await?,
        Command::Config => settings::show(host, state_dir, stdout).await?,
        Command::Install => Box::pin(install::install(host, state_dir, stdout)).await?,
        Command::Uninstall => install::uninstall(host, state_dir, stdout).await?,
        Command::Dashboard { no_open } => dashboard::run(host, state_dir, no_open, stdout).await?,
        Command::Status => status::run(host, state_dir, stdout).await?,
        Command::Inbox(input) => inbox::run(host, state_dir, input, stdout).await?,
        Command::Trash { command } => match command {
            TrashCommand::List {
                vault_id,
                dir,
                limit,
            } => trash::list(host, state_dir, &vault_id, &dir, usize::from(limit), stdout).await?,
            TrashCommand::Restore {
                vault_id,
                paths,
                deleted_at,
            } => {
                return trash::restore(host, state_dir, &vault_id, &paths, deleted_at, stdout)
                    .await;
            }
        },
    }
    Ok(EXIT_OK)
}

async fn run_daemon(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    input: &args::Daemon,
    stderr: &mut dyn Write,
) -> CommandResult<u8> {
    let state_dir = state::resolve_dir(host, state_dir)?;
    let config = match settings::read_config(state_dir.as_deref()).await {
        Ok(config) => config.unwrap_or_default(),
        Err(message) => {
            if let Some(path) = input.log_file.as_deref() {
                // Keep an existing log intact when the configured rotation size is unavailable.
                let max_bytes = input
                    .log_max_size
                    .as_ref()
                    .map_or(u64::MAX, |size| size.parsed);
                host.start_logging("info", Some((path, max_bytes)))
                    .map_err(|error| format!("{message}\nerror: {error}"))?;
                tracing::error!("meari daemon failed: {message}");
            }
            return Err(message);
        }
    };
    let options = settings::DaemonSettings::resolve(state_dir.as_deref(), &config, Some(input));
    let log_file = options.log_file.value.as_deref();
    if input.log_max_size.is_some() && log_file.is_none() {
        return Ok(write_message(
            stderr,
            format_args!(
                "error: --log-max-size requires --log-file or daemon.log_file in config.toml"
            ),
            EXIT_USAGE,
        ));
    }
    host.start_logging(
        "info",
        log_file.map(|path| (path, options.log_max_size.value.parsed)),
    )?;

    let result = async {
        let resolved = settings::RemoteSettings::resolve(host, state_dir.as_deref(), config)
            .await?
            .daemon_settings(input.allow_setup)?;
        let state_dir = state::require_resolved_dir(state_dir)?;
        match resolved {
            Some((store, device_name)) => {
                daemon::run(host, state_dir, store, device_name, &options).await
            }
            None => daemon::run_setup(host, state_dir, &options).await,
        }
    }
    .await;
    // A service manager may only expose the daemon's log file.
    if log_file.is_some()
        && let Err(message) = &result
    {
        tracing::error!("meari daemon failed: {message}");
    }
    result.map(|()| EXIT_OK)
}

fn output_error(error: &io::Error) -> String {
    format!("could not write command output: {error}")
}
