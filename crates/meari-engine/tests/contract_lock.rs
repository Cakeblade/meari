//! Contract tests for the state folder's lock files (docs/modules/daemon/interface.md §6
//! "런타임 API", "잠금"; docs/plans/M3.md M3-d d-02, G8).

use std::fs::File;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use meari_engine::lock::{
    LOCK_WAIT, LockError, daemon_running, lock_daemon, lock_vault, vault_locked,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn busy<T>(result: &Result<T, LockError>) -> bool {
    matches!(result, Err(LockError::Busy))
}

#[test]
fn a_vault_lock_is_exclusive_until_dropped() -> TestResult {
    let state = tempfile::tempdir()?;
    let dir = state.path();
    let held = lock_vault(dir, "papers", Duration::ZERO)?;
    assert!(vault_locked(dir, "papers")?);
    assert!(!vault_locked(dir, "notes")?, "locks are per vault");
    let other = lock_vault(dir, "notes", Duration::ZERO)?;

    let started = Instant::now();
    assert!(busy(&lock_vault(dir, "papers", Duration::from_millis(200))));
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "a busy lock is retried for the whole wait"
    );

    drop(held);
    assert!(!vault_locked(dir, "papers")?);
    let again = lock_vault(dir, "papers", Duration::ZERO)?;
    drop((again, other));
    assert!(dir.join("locks").join("papers.lock").is_file());
    Ok(())
}

#[test]
fn looking_at_locks_creates_nothing() -> TestResult {
    let state = tempfile::tempdir()?;
    let dir = state.path();
    assert!(!vault_locked(dir, "papers")?);
    assert!(!daemon_running(dir)?);
    assert!(
        !dir.join("locks").exists(),
        "looking must not create the lock folder"
    );

    let missing = dir.join("not-created-yet");
    assert!(!vault_locked(&missing, "papers")?);
    assert!(!daemon_running(&missing)?);
    assert!(!missing.exists());
    Ok(())
}

/// Holds a shared lock on `path` for `hold`, as `meari status` does for a moment.
fn look_for(path: &Path, hold: Duration) -> TestResult<thread::JoinHandle<()>> {
    let file = File::open(path)?;
    file.try_lock_shared()?;
    Ok(thread::spawn(move || {
        thread::sleep(hold);
        drop(file);
    }))
}

#[test]
fn a_short_look_does_not_fail_an_exclusive_lock() -> TestResult {
    let state = tempfile::tempdir()?;
    let dir = state.path();
    drop(lock_vault(dir, "papers", Duration::ZERO)?);
    let lock_file = dir.join("locks").join("papers.lock");

    let looker = look_for(&lock_file, Duration::from_millis(200))?;
    assert!(
        busy(&lock_vault(dir, "papers", Duration::ZERO)),
        "without a wait the shared lock blocks"
    );
    let taken = lock_vault(dir, "papers", LOCK_WAIT);
    looker.join().map_err(|_| "looker thread panicked")?;
    assert!(taken.is_ok(), "{taken:?}");
    Ok(())
}

#[test]
fn the_daemon_lock_is_its_own() -> TestResult {
    let state = tempfile::tempdir()?;
    let dir = state.path();
    let daemon = lock_daemon(dir, Duration::ZERO)?;
    assert!(daemon_running(dir)?);
    assert!(busy(&lock_daemon(dir, Duration::from_millis(50))));
    assert!(
        !vault_locked(dir, "daemon")?,
        "`daemon` is a valid vault id; its lock is not the daemon lock"
    );
    let vault = lock_vault(dir, "daemon", Duration::ZERO)?;
    assert!(dir.join("locks").join(".daemon.lock").is_file());

    drop(daemon);
    assert!(!daemon_running(dir)?);
    assert!(vault_locked(dir, "daemon")?);
    drop(vault);
    Ok(())
}
