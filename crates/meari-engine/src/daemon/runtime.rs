//! The daemon runtime: one loop per vault and the supervisor that runs them
//! (`docs/modules/daemon/interface.md` §6 "런타임 API"). The loops only carry out the
//! decisions of `schedule` and `outcome`.

mod record;
mod supervisor;
mod vault;
mod watching;

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use meari_core::index::{IndexError, IssueInbox, RemoteIdentity, VaultRecord};
use meari_core::policy::SafetyThresholds;
use thiserror::Error;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::schedule::SchedulerConfig;
use super::watch::EventSource;
use crate::lock::LOCK_WAIT;
use crate::sync::{SyncEngine, TransferLimits};

/// Timings of the runtime around the scheduler (interface §6 defaults table).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// Timings used by the per-vault scheduler.
    pub schedule: SchedulerConfig,
    /// Time limit of one manifest `HEAD`.
    pub poll_timeout: Duration,
    /// How often a loop reads the mailbox (and retries a failed record).
    pub mailbox_interval: Duration,
    /// How long taking an exclusive lock keeps retrying.
    pub lock_wait: Duration,
    /// How long the supervisor waits for the loops after shutdown.
    pub shutdown_grace: Duration,
    /// Wall-clock time running ahead of monotonic time by more than this means the machine
    /// slept.
    pub resume_gap: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            schedule: SchedulerConfig::default(),
            poll_timeout: Duration::from_secs(10),
            mailbox_interval: Duration::from_secs(5),
            lock_wait: LOCK_WAIT,
            shutdown_grace: Duration::from_secs(30),
            resume_gap: Duration::from_secs(10),
        }
    }
}

/// What every vault loop of one daemon shares.
pub struct DaemonContext {
    pub engine: Arc<SyncEngine>,
    /// The same state database as `engine.index`.
    pub inbox: Arc<dyn IssueInbox>,
    pub events: Arc<dyn EventSource>,
    /// Lock files live in `state_dir/locks`.
    pub state_dir: PathBuf,
    pub device_name: String,
    pub remote: RemoteIdentity,
    pub safety_limits: SafetyThresholds,
    /// Transfer permits shared by every vault.
    pub transfers: TransferLimits,
    pub config: RuntimeConfig,
}

impl fmt::Debug for DaemonContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DaemonContext")
            .field("state_dir", &self.state_dir)
            .field("device_name", &self.device_name)
            .field("remote", &self.remote)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Keeps one vault in sync until `shutdown` is cancelled (interface §6 "`run_vault`").
pub async fn run_vault(
    context: Arc<DaemonContext>,
    vault: VaultRecord,
    shutdown: CancellationToken,
    resumed: watch::Receiver<u64>,
) {
    vault::VaultLoop::new(&context, &vault, &shutdown, resumed)
        .run()
        .await;
}

/// Why the daemon could not start.
#[derive(Debug, Error)]
pub enum DaemonError {
    /// Another daemon holds this state folder's daemon lock.
    #[error("another meari daemon is running with this state folder")]
    AlreadyRunning,
    #[error("could not take the daemon lock: {0}")]
    Lock(io::Error),
    #[error("state database error: {0}")]
    Index(#[from] IndexError),
}

/// Holds the daemon lock, clears outstanding approval requests, and supervises the
/// registered vaults on the configured remote until shutdown. Waits up to
/// `shutdown_grace` for the vault loops to finish (interface §6 "`run_daemon`").
pub async fn run_daemon(
    context: Arc<DaemonContext>,
    shutdown: CancellationToken,
) -> Result<(), DaemonError> {
    supervisor::run(context, shutdown).await
}

/// Whether the wall clock ran ahead of the monotonic clock by more than `gap` (the machine
/// slept); `wall_elapsed` is `None` when the wall clock went backwards.
pub fn resumed_from_sleep(
    wall_elapsed: Option<Duration>,
    monotonic_elapsed: Duration,
    gap: Duration,
) -> bool {
    supervisor::resumed_from_sleep(wall_elapsed, monotonic_elapsed, gap)
}

fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}
