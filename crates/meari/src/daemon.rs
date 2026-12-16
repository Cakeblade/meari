mod files;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use meari_core::api::{DISCOVERY_FILE, HttpDiscovery};
use meari_core::builtin::DefaultPathFilter;
use meari_core::index::{IssueInbox, RemoteIdentity, StateIndex};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::ObjectStore;
use meari_engine::daemon::gc_schedule::GcSchedule;
use meari_engine::daemon::outcome::TrashLimits;
use meari_engine::daemon::runtime::{
    DaemonContext, PollRequests, RuntimeConfig, SyncRequests, VaultFilterCache, VaultRemovals,
    run_daemon_with_lock,
};
use meari_engine::daemon::watch::NotifySource;
use meari_engine::lock::{LOCK_WAIT, LockError, LockGuard, lock_daemon};
use meari_engine::sync::TransferLimits;
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::s3::S3Config;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::settings::DaemonSettings;
use crate::web::{self, ApiToken, DaemonActivator, WebContext};
use crate::{CommandResult, Host, sync, timestamp};

pub(super) async fn run(
    host: &dyn Host,
    state_dir: PathBuf,
    settings: S3Config,
    device_name: String,
    input: &DaemonSettings,
) -> CommandResult<()> {
    let remote = RemoteIdentity::new(&settings.endpoint, &settings.bucket);
    // The store is checked first so a bad endpoint leaves no state database behind.
    let store = host
        .open_store(settings)
        .map_err(|error| format!("could not open remote store: {error}"))?;
    let index = Arc::new(open_index(state_dir.clone()).await?);
    let config = runtime_config(input);
    let safety_limits = input.safety.to_thresholds();
    let context = build_daemon_context(
        state_dir.clone(),
        index,
        store,
        remote,
        device_name,
        config.clone(),
        safety_limits,
    );
    serve(
        host,
        state_dir,
        Some(context),
        config,
        safety_limits,
        input.http_port.value,
    )
    .await
}

pub(super) async fn run_setup(
    host: &dyn Host,
    state_dir: PathBuf,
    input: &DaemonSettings,
) -> CommandResult<()> {
    let config = runtime_config(input);
    let safety_limits = input.safety.to_thresholds();
    serve(
        host,
        state_dir,
        None,
        config,
        safety_limits,
        input.http_port.value,
    )
    .await
}

pub(crate) fn build_daemon_context(
    state_dir: PathBuf,
    index: Arc<SqliteStateIndex>,
    store: Arc<dyn ObjectStore>,
    remote: RemoteIdentity,
    device_name: String,
    config: RuntimeConfig,
    safety_limits: SafetyThresholds,
) -> Arc<DaemonContext> {
    let filter_cache = VaultFilterCache::new(Arc::new(DefaultPathFilter));
    Arc::new(DaemonContext {
        engine: Arc::new(sync::engine(Arc::clone(&index), store)),
        inbox: index,
        events: Arc::new(NotifySource::new(Arc::new(filter_cache.clone()))),
        state_dir,
        device_name,
        remote,
        safety_limits,
        transfers: TransferLimits::new(8, 2),
        poll_requests: PollRequests::new(),
        sync_requests: SyncRequests::new(),
        filter_cache,
        removals: VaultRemovals::new(),
        config,
    })
}

async fn open_index(state_dir: PathBuf) -> CommandResult<SqliteStateIndex> {
    spawn_blocking(move || prepare_state_index(&state_dir))
        .await
        .map_err(|error| format!("could not prepare daemon state: {error}"))?
}

fn prepare_state_index(state_dir: &Path) -> CommandResult<SqliteStateIndex> {
    fs::create_dir_all(state_dir).map_err(|error| {
        format!(
            "could not create state directory {}: {error}",
            state_dir.display()
        )
    })?;
    let index = open_state_database(state_dir)?;
    for vault in index.list_vaults().map_err(|error| error.to_string())? {
        crate::paths::state_outside_vault(state_dir, Path::new(&vault.local_path))?;
    }
    Ok(index)
}

pub(crate) fn open_state_database(state_dir: &Path) -> CommandResult<SqliteStateIndex> {
    SqliteStateIndex::open(state_dir.join("state.db"))
        .map_err(|error| format!("state database error: {error}"))
}

fn runtime_config(input: &DaemonSettings) -> RuntimeConfig {
    let mut config = RuntimeConfig {
        trash_limits: TrashLimits {
            max_entries: input.trash_limit_entries.value,
            max_bytes: input.trash_limit_size.value.parsed,
        },
        gc: Some(GcSchedule {
            retention: input.gc.retention.value.parsed,
            grace: input.gc.grace.value.parsed,
            interval: input.gc_interval.value.parsed,
            ..GcSchedule::default()
        }),
        ..RuntimeConfig::default()
    };
    let interval = Duration::from_secs(input.poll_interval.value);
    config.schedule.poll_interval = interval;
    // Failed polls must never come more often than successful ones.
    config.schedule.poll_backoff_max = config.schedule.poll_backoff_max.max(interval);
    let quiet = Duration::from_secs(input.debounce.value);
    config.schedule.debounce_quiet = quiet;
    config.schedule.debounce_max = config.schedule.debounce_max.max(quiet);
    config
}

async fn serve(
    host: &dyn Host,
    state_dir: PathBuf,
    daemon: Option<Arc<DaemonContext>>,
    config: RuntimeConfig,
    safety_limits: SafetyThresholds,
    http_port: u16,
) -> CommandResult<()> {
    let (lock, token, index) = prepare_http(&state_dir, daemon.as_deref()).await?;
    let (listener, port_guard, address) = bind_loopback(http_port)?;
    let port = address.port();

    let shutdown = CancellationToken::new();
    let tasks = TaskTracker::new();
    let (initial_daemon, activator, rx) = split_daemon_mode(daemon, &config, safety_limits);
    let active_daemon = initial_daemon.clone();
    let router = web::router(WebContext {
        daemon: Mutex::new(initial_daemon),
        state_dir: state_dir.clone(),
        index: Arc::clone(&index) as Arc<dyn StateIndex>,
        inbox: index as Arc<dyn IssueInbox>,
        port,
        token,
        shutdown: shutdown.clone(),
        tasks: tasks.clone(),
        settings: host.settings_host(),
        activator: Mutex::new(activator),
    });
    let lock = publish_discovery(state_dir.clone(), port, lock).await?;

    tracing::info!(
        mode = if active_daemon.is_some() {
            "active"
        } else {
            "setup-only"
        },
        "starting meari daemon"
    );
    tracing::info!("listening on {address}");
    let shutdown_signal = host.shutdown_signal();
    let result = {
        let daemon_future = run_supervisor(active_daemon, rx, &lock, &shutdown);
        let serving = web::serve_until_stopped(
            listener,
            router,
            daemon_future,
            tasks,
            shutdown.clone(),
            config.shutdown_grace,
        );
        tokio::pin!(serving);
        tokio::select! {
            biased;
            () = shutdown_signal => {
                tracing::info!("received daemon shutdown signal");
                shutdown.cancel();
                serving.await
            }
            result = &mut serving => result,
        }
    };
    if let Some(Err(error)) = result {
        tracing::error!(%error, "daemon supervisor failed");
    }
    remove_discovery(state_dir, lock, port_guard).await;
    tracing::info!("meari daemon stopped");
    Ok(())
}

fn bind_loopback(
    http_port: u16,
) -> CommandResult<(TcpListener, std::net::TcpListener, SocketAddr)> {
    let std_listener = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], http_port)))
        .map_err(|error| format!("could not bind 127.0.0.1:{http_port}: {error}"))?;
    std_listener.set_nonblocking(true).map_err(|error| {
        format!("could not configure listener on 127.0.0.1:{http_port}: {error}")
    })?;
    // Keep a duplicate socket handle open until discovery is removed so the port cannot be reused
    // during shutdown grace or before clients stop seeing the stale discovery file.
    let port_guard = std_listener
        .try_clone()
        .map_err(|error| format!("could not clone listener for 127.0.0.1:{http_port}: {error}"))?;
    let listener = TcpListener::from_std(std_listener)
        .map_err(|error| format!("could not prepare listener on 127.0.0.1:{http_port}: {error}"))?;
    let address = listener
        .local_addr()
        .map_err(|error| format!("could not get the address for 127.0.0.1:{http_port}: {error}"))?;
    Ok((listener, port_guard, address))
}

type DaemonModeParts = (
    Option<Arc<DaemonContext>>,
    Option<DaemonActivator>,
    Option<oneshot::Receiver<Arc<DaemonContext>>>,
);

fn split_daemon_mode(
    daemon: Option<Arc<DaemonContext>>,
    config: &RuntimeConfig,
    safety_limits: SafetyThresholds,
) -> DaemonModeParts {
    if let Some(context) = daemon {
        (Some(context), None, None)
    } else {
        let (tx, rx) = oneshot::channel();
        (
            None,
            Some(DaemonActivator {
                config: config.clone(),
                safety_limits,
                sender: tx,
            }),
            Some(rx),
        )
    }
}

async fn run_supervisor(
    active_daemon: Option<Arc<DaemonContext>>,
    rx: Option<oneshot::Receiver<Arc<DaemonContext>>>,
    lock: &LockGuard,
    shutdown: &CancellationToken,
) -> Result<(), meari_engine::daemon::runtime::DaemonError> {
    if let Some(context) = active_daemon {
        run_daemon_with_lock(context, lock, shutdown.clone()).await
    } else if let Some(rx) = rx {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => Ok(()),
            received = rx => if let Ok(ctx) = received {
                run_daemon_with_lock(ctx, lock, shutdown.clone()).await
            } else {
                shutdown.cancelled().await;
                Ok(())
            }
        }
    } else {
        Ok(())
    }
}

async fn prepare_http(
    state_dir: &Path,
    daemon: Option<&DaemonContext>,
) -> CommandResult<(LockGuard, ApiToken, Arc<SqliteStateIndex>)> {
    let state_dir = state_dir.to_path_buf();
    let inbox = daemon.map(|context| Arc::clone(&context.inbox));
    spawn_blocking(move || {
        let lock = lock_daemon(&state_dir, LOCK_WAIT).map_err(|error| match error {
            LockError::Busy => format!(
                "another meari daemon is already running with state directory {}",
                state_dir.display()
            ),
            LockError::Io(error) => format!("could not take the daemon lock: {error}"),
        })?;
        let path = state_dir.join(DISCOVERY_FILE);
        files::remove_if_present(&path)
            .map_err(|error| format!("could not remove {}: {error}", path.display()))?;

        let cleared = if let Some(inbox) = inbox {
            inbox
                .clear_approval_requests()
                .map_err(|error| format!("state database error: {error}"))?
        } else {
            let index = prepare_state_index(&state_dir)?;
            index
                .clear_approval_requests()
                .map_err(|error| format!("state database error: {error}"))?
        };
        tracing::info!(cleared, "cleared outstanding approval requests");

        let token = files::load_api_token(&state_dir)?;
        let index = Arc::new(open_state_database(&state_dir)?);
        Ok((lock, token, index))
    })
    .await
    .map_err(|error| format!("could not prepare daemon HTTP state: {error}"))?
}

async fn publish_discovery(
    state_dir: PathBuf,
    port: u16,
    lock: LockGuard,
) -> CommandResult<LockGuard> {
    let discovery = HttpDiscovery {
        port,
        pid: std::process::id(),
        started_at_ms: timestamp::now_ms(),
    };
    spawn_blocking(move || {
        files::write_discovery(&state_dir, &discovery)?;
        Ok(lock)
    })
    .await
    .map_err(|error| format!("could not publish daemon discovery file: {error}"))?
}

async fn remove_discovery(state_dir: PathBuf, lock: LockGuard, port_guard: std::net::TcpListener) {
    let path = state_dir.join(DISCOVERY_FILE);
    if let Err(error) = spawn_blocking(move || {
        if let Err(error) = fs::remove_file(&path) {
            tracing::warn!(path = %path.display(), %error, "could not remove daemon discovery file");
        }
        // Release the port and daemon lock only after the discovery file is gone.
        drop(port_guard);
        drop(lock);
    })
    .await
    {
        tracing::warn!(%error, "could not remove daemon discovery file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Daemon, GcTiming};
    use crate::settings::ConfigFile;

    fn options(poll_interval: Option<u64>, debounce: Option<u64>) -> DaemonSettings {
        let args = Daemon {
            poll_interval,
            debounce,
            log_file: None,
            log_max_size: None,
            http_port: None,
            gc_timing: GcTiming {
                trash_retention: None,
                gc_grace: None,
            },
            gc_interval: None,
            trash_limit_entries: None,
            trash_limit_size: None,
            allow_setup: false,
        };
        DaemonSettings::resolve(None, &ConfigFile::default(), Some(&args))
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
