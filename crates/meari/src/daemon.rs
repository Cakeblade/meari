use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use meari_core::builtin::DefaultPathFilter;
use meari_core::index::RemoteIdentity;
use meari_core::policy::SafetyThresholds;
use meari_engine::daemon::runtime::{DaemonContext, DaemonError, RuntimeConfig, run_daemon};
use meari_engine::daemon::watch::NotifySource;
use meari_engine::sync::TransferLimits;
use meari_index::sqlite::SqliteStateIndex;
use tokio_util::sync::CancellationToken;

use crate::args::Daemon;
use crate::{CommandResult, Host, ShutdownSignal, config, state, sync};

pub(super) async fn run(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    input: &Daemon,
) -> CommandResult<()> {
    let (settings, device_name) = config::sync_settings(host)?;
    let state_dir = state::required_dir(host, state_dir)?;
    let remote = RemoteIdentity::new(&settings.endpoint, &settings.bucket);
    // The store is checked first so a bad endpoint leaves no state database behind.
    let store = host
        .open_store(settings)
        .map_err(|error| format!("could not open remote store: {error}"))?;
    let index = Arc::new(open_index(state_dir.clone()).await?);

    let context = DaemonContext {
        engine: Arc::new(sync::engine(Arc::clone(&index), store)),
        inbox: index,
        events: Arc::new(NotifySource::new(Arc::new(DefaultPathFilter))),
        state_dir: state_dir.clone(),
        device_name,
        remote,
        safety_limits: SafetyThresholds::default(),
        transfers: TransferLimits::new(8, 2),
        config: runtime_config(input),
    };
    serve(context, host.shutdown_signal())
        .await
        .map_err(|error| daemon_error(&error, &state_dir))
}

async fn open_index(state_dir: PathBuf) -> CommandResult<SqliteStateIndex> {
    tokio::task::spawn_blocking(move || {
        fs::create_dir_all(&state_dir).map_err(|error| {
            format!(
                "could not create state directory {}: {error}",
                state_dir.display()
            )
        })?;
        SqliteStateIndex::open(state_dir.join("state.db"))
            .map_err(|error| format!("state database error: {error}"))
    })
    .await
    .map_err(|error| format!("could not prepare daemon state: {error}"))?
}

fn runtime_config(input: &Daemon) -> RuntimeConfig {
    let mut config = RuntimeConfig::default();
    if let Some(seconds) = input.poll_interval {
        let interval = Duration::from_secs(seconds);
        config.schedule.poll_interval = interval;
        // Failed polls must never come more often than successful ones.
        config.schedule.poll_backoff_max = config.schedule.poll_backoff_max.max(interval);
    }
    if let Some(seconds) = input.debounce {
        let quiet = Duration::from_secs(seconds);
        config.schedule.debounce_quiet = quiet;
        config.schedule.debounce_max = config.schedule.debounce_max.max(quiet);
    }
    config
}

async fn serve(context: DaemonContext, shutdown_signal: ShutdownSignal) -> Result<(), DaemonError> {
    tracing::info!("starting meari daemon");
    let stop = CancellationToken::new();
    let daemon = run_daemon(Arc::new(context), stop.clone());
    tokio::pin!(daemon);
    let result = tokio::select! {
        biased;
        () = shutdown_signal => {
            tracing::info!("received daemon shutdown signal");
            stop.cancel();
            daemon.await
        }
        result = &mut daemon => result,
    };
    tracing::info!("meari daemon stopped");
    result
}

fn daemon_error(error: &DaemonError, state_dir: &Path) -> String {
    match error {
        DaemonError::AlreadyRunning => format!(
            "another meari daemon is already running with state directory {}",
            state_dir.display()
        ),
        DaemonError::Lock(..) | DaemonError::Index(..) => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(poll_interval: Option<u64>, debounce: Option<u64>) -> Daemon {
        Daemon {
            poll_interval,
            debounce,
            log_file: None,
        }
    }

    #[test]
    fn long_intervals_raise_their_upper_bounds() {
        let defaults = RuntimeConfig::default().schedule;
        let config = runtime_config(&options(Some(600), Some(45))).schedule;
        assert_eq!(config.poll_interval, Duration::from_secs(600));
        assert_eq!(config.poll_backoff_max, Duration::from_secs(600));
        assert_eq!(config.debounce_quiet, Duration::from_secs(45));
        assert_eq!(config.debounce_max, Duration::from_secs(45));

        let config = runtime_config(&options(Some(5), Some(1))).schedule;
        assert_eq!(config.poll_interval, Duration::from_secs(5));
        assert_eq!(config.poll_backoff_max, defaults.poll_backoff_max);
        assert_eq!(config.debounce_max, defaults.debounce_max);

        assert_eq!(runtime_config(&options(None, None)).schedule, defaults);
    }
}
