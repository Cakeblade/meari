//! Desktop tray for the meari daemon (`docs/plans/M4.md` W6). Windows only; elsewhere it says
//! so and exits. M4-f fills in the Windows tray.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    ExitCode::SUCCESS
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
