use std::future::pending;
use std::io;

use crate::ShutdownSignal;

#[cfg(windows)]
pub(super) fn shutdown_signal() -> ShutdownSignal {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};

    let interrupt = receiver("Ctrl+C", ctrl_c());
    let ctrl_break = receiver("Ctrl+Break", ctrl_break());
    let close = receiver("console close", ctrl_close());
    let logoff = receiver("logoff", ctrl_logoff());
    let shutdown = receiver("system shutdown", ctrl_shutdown());

    Box::pin(async move {
        tokio::select! {
            Some(()) = async { interrupt?.recv().await } => {}
            Some(()) = async { ctrl_break?.recv().await } => {}
            Some(()) = async { close?.recv().await } => {}
            Some(()) = async { logoff?.recv().await } => {}
            Some(()) = async { shutdown?.recv().await } => {}
            else => pending().await,
        }
    })
}

#[cfg(unix)]
pub(super) fn shutdown_signal() -> ShutdownSignal {
    use tokio::signal::unix::{SignalKind, signal};

    let interrupt = receiver("SIGINT", signal(SignalKind::interrupt()));
    let terminate = receiver("SIGTERM", signal(SignalKind::terminate()));

    Box::pin(async move {
        tokio::select! {
            Some(()) = async { interrupt?.recv().await } => {}
            Some(()) = async { terminate?.recv().await } => {}
            else => pending().await,
        }
    })
}

fn receiver<T>(name: &str, result: io::Result<T>) -> Option<T> {
    match result {
        Ok(receiver) => Some(receiver),
        Err(error) => {
            tracing::warn!(signal = name, %error, "could not register shutdown signal");
            None
        }
    }
}
