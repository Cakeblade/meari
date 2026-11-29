//! Lock files under the state folder's `locks/` (`docs/modules/daemon/interface.md` §6
//! "런타임 API", "잠금"). These are blocking functions; async code calls them through
//! `spawn_blocking`.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;

/// How long taking an exclusive lock keeps retrying while a short-lived look holds it.
pub const LOCK_WAIT: Duration = Duration::from_secs(1);

const LOCK_RETRY: Duration = Duration::from_millis(10);
const DAEMON_LOCK: &str = ".daemon.lock";

/// Why a lock could not be taken.
#[derive(Debug, Error)]
pub enum LockError {
    /// Another meari process holds the lock.
    #[error("the lock is held by another meari process")]
    Busy,
    /// The lock file could not be opened or locked.
    #[error("lock file error: {0}")]
    Io(#[from] io::Error),
}

/// A held lock; dropping it releases the lock.
#[derive(Debug)]
pub struct LockGuard {
    _file: File,
}

/// Takes the vault's round lock (`locks/<vault_id>.lock`), retrying for up to `wait`.
pub fn lock_vault(
    state_dir: &Path,
    vault_id: &str,
    wait: Duration,
) -> Result<LockGuard, LockError> {
    lock(state_dir, &format!("{vault_id}.lock"), wait)
}

/// Takes the daemon lock (`locks/.daemon.lock`; no vault id starts with `.`), retrying for up
/// to `wait`.
pub fn lock_daemon(state_dir: &Path, wait: Duration) -> Result<LockGuard, LockError> {
    lock(state_dir, DAEMON_LOCK, wait)
}

/// Whether another process holds the vault's lock; creates nothing.
pub fn vault_locked(state_dir: &Path, vault_id: &str) -> io::Result<bool> {
    locked(state_dir, &format!("{vault_id}.lock"))
}

/// Whether a daemon holds the daemon lock; creates nothing.
pub fn daemon_running(state_dir: &Path) -> io::Result<bool> {
    locked(state_dir, DAEMON_LOCK)
}

fn lock(state_dir: &Path, name: &str, wait: Duration) -> Result<LockGuard, LockError> {
    let locks = state_dir.join("locks");
    fs::create_dir_all(&locks)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(name))?;

    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(LockGuard { _file: file }),
            Err(TryLockError::Error(error)) => return Err(LockError::Io(error)),
            Err(TryLockError::WouldBlock) => {
                let remaining = wait.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(LockError::Busy);
                }
                thread::sleep(remaining.min(LOCK_RETRY));
            }
        }
    }
}

fn locked(state_dir: &Path, name: &str) -> io::Result<bool> {
    let file = match File::open(state_dir.join("locks").join(name)) {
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
