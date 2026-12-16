use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::{daemon_args, daemon_running, discover};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const WATCH_INTERVAL: Duration = Duration::from_millis(50);

/// Result of attempting to spawn the background daemon process.
#[derive(Debug)]
pub enum StartOutcome {
    /// A daemon instance was already holding the daemon lock.
    AlreadyRunning,
    /// The daemon process was spawned and either registered discovery or survived the watch window.
    Started,
    /// Spawning failed or the daemon exited before becoming ready.
    Failed(String),
}

/// Starts the daemon and watches for an early exit or successful discovery.
pub fn start_daemon(program: &Path, state_dir: &Path, watch: Duration) -> StartOutcome {
    match daemon_running(state_dir) {
        Ok(true) => return StartOutcome::AlreadyRunning,
        Ok(false) => {}
        Err(error) => {
            return StartOutcome::Failed(format!("could not check the daemon lock: {error}"));
        }
    }

    let child = Command::new(program)
        .args(daemon_args(state_dir))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    match child {
        Ok(mut child) => watch_child(&mut child, state_dir, watch),
        Err(error) => {
            StartOutcome::Failed(format!("could not start {}: {error}", program.display()))
        }
    }
}

fn watch_child(child: &mut Child, state_dir: &Path, watch: Duration) -> StartOutcome {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let reason = status
                    .code()
                    .map_or_else(|| status.to_string(), |code| format!("code {code}"));
                return StartOutcome::Failed(format!(
                    "daemon exited with {reason}; see {}. Check the settings with meari config",
                    state_dir.join("daemon.log").display()
                ));
            }
            Ok(None) => {}
            Err(error) => {
                return StartOutcome::Failed(format!(
                    "could not check the daemon process: {error}"
                ));
            }
        }
        if discover(state_dir)
            .is_ok_and(|daemon| daemon.is_some_and(|daemon| daemon.pid == child.id()))
        {
            return StartOutcome::Started;
        }
        let remaining = watch.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return StartOutcome::Started;
        }
        thread::sleep(remaining.min(WATCH_INTERVAL));
    }
}
