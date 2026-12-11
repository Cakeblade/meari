//! Windows desktop tray for the meari daemon.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod windows;

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    use meari_tray::{TrayLockError, lock_tray, parse_args, resolve_state_dir};

    let Ok(args) = parse_args(std::env::args_os().skip(1)) else {
        return ExitCode::from(2);
    };
    let Some(state_dir) = resolve_state_dir(args.state_dir, |name| std::env::var_os(name)) else {
        return ExitCode::FAILURE;
    };
    let _lock = match lock_tray(&state_dir) {
        Ok(lock) => lock,
        Err(TrayLockError::Busy) => return ExitCode::SUCCESS,
        Err(TrayLockError::Io(_)) => return ExitCode::FAILURE,
    };
    match windows::run(state_dir, args.start_daemon) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    use std::io::Write as _;

    let mut stderr = std::io::stderr().lock();
    // Nothing else can report a failed write here; the exit code says the tray did not run.
    if writeln!(
        stderr,
        "meari-tray runs on Windows only; use `meari status` and `meari dashboard` instead"
    )
    .is_err()
    {
        return ExitCode::FAILURE;
    }
    ExitCode::FAILURE
}
