use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;

const STATE_DIR_FLAG: &str = "--state-dir";
const STATE_DIR_PREFIX: &str = "--state-dir=";
const START_DAEMON_FLAG: &str = "--start-daemon";

/// Parsed command-line arguments for the tray application.
#[derive(Debug)]
pub struct Args {
    /// Optional override for the Meari state directory.
    pub state_dir: Option<PathBuf>,
    /// Whether to start the background daemon if it is not already running.
    pub start_daemon: bool,
}

/// Errors returned when parsing tray command-line arguments fails.
#[derive(Debug)]
pub enum ArgsError {
    /// `--state-dir` was provided without a directory value.
    MissingStateDir,
    /// An unrecognized argument was encountered.
    UnexpectedArgument(OsString),
}

impl fmt::Display for ArgsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingStateDir => formatter.write_str("--state-dir requires a directory"),
            Self::UnexpectedArgument(arg) => {
                write!(formatter, "unexpected argument: {}", arg.to_string_lossy())
            }
        }
    }
}

impl std::error::Error for ArgsError {}

/// Parses tray arguments after the program name.
pub fn parse_args<I, S>(args: I) -> Result<Args, ArgsError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut args = args.into_iter().map(Into::into);
    let mut state_dir = None;
    let mut start_daemon = false;
    while let Some(arg) = args.next() {
        if arg == START_DAEMON_FLAG {
            start_daemon = true;
            continue;
        }
        let value = if arg == STATE_DIR_FLAG {
            args.next()
                .filter(|value| !value.as_encoded_bytes().starts_with(b"--"))
                .ok_or(ArgsError::MissingStateDir)?
        } else if arg
            .as_encoded_bytes()
            .starts_with(STATE_DIR_PREFIX.as_bytes())
        {
            joined_state_dir(&arg)
        } else {
            return Err(ArgsError::UnexpectedArgument(arg));
        };
        if value.is_empty() {
            return Err(ArgsError::MissingStateDir);
        }
        state_dir = Some(PathBuf::from(value));
    }
    Ok(Args {
        state_dir,
        start_daemon,
    })
}

#[cfg(unix)]
fn joined_state_dir(arg: &OsStr) -> OsString {
    use std::os::unix::ffi::OsStrExt as _;

    let value = arg
        .as_bytes()
        .get(STATE_DIR_PREFIX.len()..)
        .unwrap_or_default();
    OsStr::from_bytes(value).to_owned()
}

#[cfg(windows)]
fn joined_state_dir(arg: &OsStr) -> OsString {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};

    let value: Vec<_> = arg.encode_wide().skip(STATE_DIR_PREFIX.len()).collect();
    OsString::from_wide(&value)
}

#[cfg(not(any(unix, windows)))]
fn joined_state_dir(arg: &OsStr) -> OsString {
    arg.to_str()
        .and_then(|arg| arg.strip_prefix(STATE_DIR_PREFIX))
        .map_or_else(OsString::new, OsString::from)
}

/// Resolves the state folder with the same precedence and defaults as the CLI.
pub fn resolve_state_dir(
    flag: Option<PathBuf>,
    var: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let path = flag
        .or_else(|| nonempty_var(&var, "MEARI_STATE_DIR"))
        .or_else(|| default_dir(&var))?;
    if path.is_absolute() {
        Some(path)
    } else {
        std::path::absolute(&path).ok()
    }
}

fn default_dir(var: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if cfg!(windows) {
        return absolute_var(var, "LOCALAPPDATA").map(|path| path.join("meari"));
    }
    absolute_var(var, "XDG_DATA_HOME")
        .map(|path| path.join("meari"))
        .or_else(|| nonempty_var(var, "HOME").map(|path| path.join(".local/share/meari")))
}

fn absolute_var(var: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    nonempty_var(var, name).filter(|path| path.is_absolute())
}

fn nonempty_var(var: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    var(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}
