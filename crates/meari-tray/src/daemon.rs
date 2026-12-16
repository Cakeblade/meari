use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use meari_core::api::{DISCOVERY_FILE, HttpDiscovery};

/// Reads the discovery file if it is stable across a daemon lock check.
/// This performs blocking I/O and creates no files or directories.
pub fn discover(state_dir: &Path) -> io::Result<Option<HttpDiscovery>> {
    let path = state_dir.join(DISCOVERY_FILE);
    for _ in 0..3 {
        let Some(before) = read_discovery(&path)? else {
            return Ok(None);
        };
        if !daemon_running(state_dir)? {
            return Ok(None);
        }
        if read_discovery(&path)?.as_deref() == Some(before.as_slice()) {
            return serde_json::from_slice(&before)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
        }
    }
    Ok(None)
}

fn read_discovery(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Checks whether a daemon holds its lock without creating anything.
pub fn daemon_running(state_dir: &Path) -> io::Result<bool> {
    let file = match File::open(state_dir.join("locks").join(".daemon.lock")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// A held tray lock. Dropping it releases the lock.
#[derive(Debug)]
pub struct TrayLock {
    _file: File,
}

/// Errors returned when acquiring the single-instance tray lock fails.
#[derive(Debug)]
pub enum TrayLockError {
    /// Another tray instance already holds the lock.
    Busy,
    /// An I/O error occurred while opening or locking the lock file.
    Io(io::Error),
}

impl fmt::Display for TrayLockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => formatter.write_str("the tray lock is already held"),
            Self::Io(error) => write!(formatter, "tray lock file error: {error}"),
        }
    }
}

impl std::error::Error for TrayLockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Busy => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// Takes the tray lock without waiting for another tray to release it.
pub fn lock_tray(state_dir: &Path) -> Result<TrayLock, TrayLockError> {
    let locks = state_dir.join("locks");
    fs::create_dir_all(&locks).map_err(TrayLockError::Io)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(".tray.lock"))
        .map_err(TrayLockError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(TrayLock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(TrayLockError::Busy),
        Err(TryLockError::Error(error)) => Err(TrayLockError::Io(error)),
    }
}

/// Resolves the `meari` daemon executable path next to the tray binary or in `PATH`.
pub fn daemon_program(tray_dir: &Path) -> PathBuf {
    let sibling = tray_dir.join(format!("meari{}", std::env::consts::EXE_SUFFIX));
    if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("meari")
    }
}

/// Builds the daemon arguments using the resolved absolute state folder.
pub fn daemon_args(state_dir: &Path) -> Vec<OsString> {
    vec![
        "--state-dir".into(),
        state_dir.as_os_str().to_owned(),
        "daemon".into(),
        "--allow-setup".into(),
        "--log-file".into(),
        state_dir.join("daemon.log").into_os_string(),
    ]
}
