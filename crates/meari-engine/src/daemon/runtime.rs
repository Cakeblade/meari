//! The daemon runtime: one loop per vault and the supervisor that runs them
//! (`docs/modules/daemon/interface.md` §6 "런타임 API"). The loops only carry out the
//! decisions of `schedule` and `outcome`.

mod collect;
mod record;
mod remove;
mod supervisor;
mod vault;
mod watching;

use std::collections::HashMap;
use std::fmt;
use std::future::pending;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

use meari_core::builtin::{DefaultPathFilter, ExclusionRule, VaultPathFilter};
use meari_core::daemon::{FilterContext, FilterDecision, PathFilter};
use meari_core::index::{IndexError, IssueInbox, RemoteIdentity, StateIndex, VaultRecord};
use meari_core::policy::SafetyThresholds;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::{self, Instant as TokioInstant};
use tokio_util::sync::CancellationToken;

pub use self::collect::run_gc_loop;
pub use self::remove::{RemoveVaultError, disconnect_vault};
use super::gc_schedule::GcSchedule;
use super::outcome::TrashLimits;
use super::schedule::SchedulerConfig;
use super::watch::EventSource;
use crate::lock::{LOCK_WAIT, LockGuard};
use crate::sync::{SyncEngine, TransferLimits};

// Bound queued requests while a loop is busy. A lagging loop polls to cover missed requests.
const POLL_REQUEST_CAPACITY: usize = 64;

/// Sends immediate manifest poll requests to vault loops. Clones share the same channel.
#[derive(Clone, Debug)]
pub struct PollRequests(broadcast::Sender<String>);

impl PollRequests {
    /// Creates a new poll request channel.
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(POLL_REQUEST_CAPACITY);
        Self(sender)
    }

    /// Requests a poll for `vault_id` if a loop is listening.
    pub fn request(&self, vault_id: &str) {
        let _sent = self.0.send(vault_id.to_owned());
    }

    fn subscribe(&self) -> broadcast::Receiver<String> {
        self.0.subscribe()
    }
}

impl Default for PollRequests {
    fn default() -> Self {
        Self::new()
    }
}

const SYNC_REQUEST_CAPACITY: usize = 64;

/// Sends immediate replan requests to vault loops after exclusion changes. Clones share the
/// same channel.
#[derive(Clone, Debug)]
pub struct SyncRequests(broadcast::Sender<String>);

impl SyncRequests {
    /// Creates a new sync request channel.
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(SYNC_REQUEST_CAPACITY);
        Self(sender)
    }

    /// Requests an immediate replan for `vault_id` if a loop is listening.
    pub fn request(&self, vault_id: &str) {
        let _sent = self.0.send(vault_id.to_owned());
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<String> {
        self.0.subscribe()
    }
}

impl Default for SyncRequests {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-vault dynamic [`PathFilter`] cache shared by [`NotifySource`](crate::daemon::watch::NotifySource),
/// the supervisor, vault loops, and HTTP handlers (M7).
/// Vaults not yet loaded fall back to [`FilterDecision::Allow`] so no watcher event is dropped.
#[derive(Clone)]
pub struct VaultFilterCache {
    default_filter: Arc<dyn PathFilter>,
    entries: Arc<RwLock<HashMap<String, Arc<VaultPathFilter>>>>,
    /// Serializes index-read -> cache-write refreshes and removals so a stale refresh
    /// cannot resurrect a removed vault's cache entry. Always called inside `spawn_blocking`.
    refresh_lock: Arc<Mutex<()>>,
}

impl VaultFilterCache {
    /// Creates an empty cache that delegates preset filtering to `default_filter`.
    pub fn new(default_filter: Arc<dyn PathFilter>) -> Self {
        Self {
            default_filter,
            entries: Arc::new(RwLock::new(HashMap::new())),
            refresh_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Reads `(vault.filter_preset, list_exclusions)` from `index` in one transaction and updates
    /// the cache. Removes the cache entry when the vault is missing (`Ok(())`) or when reading or
    /// rule parsing fails (returns `Err`, falling back to `Allow` so newly allowed events are never
    /// dropped).
    pub fn refresh_from_index(
        &self,
        index: &dyn StateIndex,
        vault_id: &str,
    ) -> Result<(), IndexError> {
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (vault, raw_rules) = match index.vault_filter(vault_id) {
            Ok(Some(loaded)) => loaded,
            Ok(None) => {
                self.remove_entry(vault_id);
                return Ok(());
            }
            Err(error) => {
                self.remove_entry(vault_id);
                return Err(error);
            }
        };
        let rules = match raw_rules
            .iter()
            .map(|raw| ExclusionRule::parse(raw))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(rules) => rules,
            Err(error) => {
                self.remove_entry(vault_id);
                return Err(error.into());
            }
        };
        let filter = Arc::new(VaultPathFilter::with_default(
            vault.filter_preset,
            rules,
            Arc::clone(&self.default_filter),
        ));
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(vault_id.to_owned(), filter);
        Ok(())
    }

    /// Serializes with [`Self::refresh_from_index`] and removes `vault_id` from the cache.
    pub fn remove(&self, vault_id: &str) {
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.remove_entry(vault_id);
    }

    fn remove_entry(&self, vault_id: &str) {
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(vault_id);
    }
}

impl Default for VaultFilterCache {
    fn default() -> Self {
        Self::new(Arc::new(DefaultPathFilter))
    }
}

impl fmt::Debug for VaultFilterCache {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached_vaults = self
            .entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        formatter
            .debug_struct("VaultFilterCache")
            .field("cached_vaults", &cached_vaults)
            .finish_non_exhaustive()
    }
}

impl PathFilter for VaultFilterCache {
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision {
        let filter = self
            .entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(ctx.vault_id)
            .map(Arc::clone);
        match filter {
            Some(filter) => filter.evaluate(ctx),
            None => FilterDecision::Allow,
        }
    }
}

const REMOVAL_REQUEST_CAPACITY: usize = 64;

type RemovalReply = oneshot::Sender<Result<(), RemoveVaultError>>;

struct RemovalRequest {
    vault_id: String,
    reply: RemovalReply,
}

/// Removal requests to the daemon's supervisor. Clones share one sender slot, which the
/// supervisor attaches at startup and detaches when shutdown begins.
#[derive(Clone, Debug, Default)]
pub struct VaultRemovals(Arc<Mutex<Option<mpsc::Sender<RemovalRequest>>>>);

impl VaultRemovals {
    /// Creates a request handle with no supervisor attached.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks the supervisor to disconnect `vault_id` and waits for its answer. Returns
    /// `ShuttingDown` when no supervisor is attached or it stops before answering.
    pub async fn remove(&self, vault_id: &str) -> Result<(), RemoveVaultError> {
        let sender = self
            .sender()
            .clone()
            .ok_or(RemoveVaultError::ShuttingDown)?;
        let (reply, result) = oneshot::channel();
        sender
            .send(RemovalRequest {
                vault_id: vault_id.to_owned(),
                reply,
            })
            .await
            .map_err(|_| RemoveVaultError::ShuttingDown)?;
        result.await.map_err(|_| RemoveVaultError::ShuttingDown)?
    }

    fn attach(&self) -> mpsc::Receiver<RemovalRequest> {
        let (sender, receiver) = mpsc::channel(REMOVAL_REQUEST_CAPACITY);
        *self.sender() = Some(sender);
        receiver
    }

    fn detach(&self) {
        *self.sender() = None;
    }

    fn sender(&self) -> MutexGuard<'_, Option<mpsc::Sender<RemovalRequest>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Runtime settings (interface §6 defaults table).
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
    /// Thresholds for trash entry count and total bytes.
    pub trash_limits: TrashLimits,
    /// Enables bucket GC when set.
    pub gc: Option<GcSchedule>,
    /// How long a removal waits for its vault loop to stop.
    pub removal_wait: Duration,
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
            trash_limits: TrashLimits::default(),
            gc: None,
            removal_wait: Duration::from_secs(30),
        }
    }
}

/// What every vault loop of one daemon shares.
pub struct DaemonContext {
    /// Core sync engine executing per-vault rounds.
    pub engine: Arc<SyncEngine>,
    /// The same state database as `engine.index`.
    pub inbox: Arc<dyn IssueInbox>,
    /// Filesystem watcher event source for local changes.
    pub events: Arc<dyn EventSource>,
    /// Lock files live in `state_dir/locks`.
    pub state_dir: PathBuf,
    /// Human-readable device name written into manifests and conflict copies.
    pub device_name: String,
    /// Remote S3 endpoint and bucket identity.
    pub remote: RemoteIdentity,
    /// Mass-change safety thresholds requiring user approval.
    pub safety_limits: SafetyThresholds,
    /// Transfer permits shared by every vault.
    pub transfers: TransferLimits,
    /// Requests from outside the vault loops to poll a changed manifest.
    pub poll_requests: PollRequests,
    /// Requests from outside the vault loops to re-evaluate after exclusion changes.
    pub sync_requests: SyncRequests,
    /// Per-vault dynamic path filter cache shared with the watcher.
    pub filter_cache: VaultFilterCache,
    /// Requests from outside the supervisor to disconnect a vault.
    pub removals: VaultRemovals,
    /// Daemon scheduling, timeout, trash, and GC settings.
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

/// How a vault loop ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaultExit {
    /// Its token was cancelled by daemon shutdown or the supervisor.
    Shutdown,
    /// The safety net found the registration gone.
    Removed,
}

/// Keeps one vault in sync until cancellation or removal (interface §6 "`run_vault`").
pub async fn run_vault(
    context: Arc<DaemonContext>,
    vault: VaultRecord,
    shutdown: CancellationToken,
    resumed: watch::Receiver<u64>,
) -> VaultExit {
    vault::VaultLoop::new(&context, &vault, &shutdown, resumed)
        .run()
        .await
}

/// Why the daemon could not start.
#[derive(Debug, Error)]
pub enum DaemonError {
    /// Another daemon holds this state folder's daemon lock.
    #[error("another meari daemon is running with this state folder")]
    AlreadyRunning,
    /// Acquiring the daemon lock file failed with an I/O error.
    #[error("could not take the daemon lock: {0}")]
    Lock(io::Error),
    /// Reading or updating the local state index failed.
    #[error("state database error: {0}")]
    Index(#[from] IndexError),
}

/// Holds the daemon lock, clears outstanding approval requests, and supervises the
/// registered vaults and optional bucket GC until shutdown. Waits up to
/// `shutdown_grace` for the loops to finish (interface §6 "`run_daemon`").
pub async fn run_daemon(
    context: Arc<DaemonContext>,
    shutdown: CancellationToken,
) -> Result<(), DaemonError> {
    let lock = supervisor::take_lock(&context).await?;
    let cleared = supervisor::clear_approval_requests(&context).await?;
    tracing::info!(cleared, "cleared outstanding approval requests");
    run_daemon_with_lock(context, &lock, shutdown).await
}

/// Supervises vaults like [`run_daemon`] under the caller's daemon lock.
/// The caller clears outstanding approval requests before startup and keeps ownership of the
/// lock, which this function borrows until it returns.
pub async fn run_daemon_with_lock(
    context: Arc<DaemonContext>,
    _lock: &LockGuard,
    shutdown: CancellationToken,
) -> Result<(), DaemonError> {
    supervisor::run(context, shutdown).await;
    Ok(())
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
    TokioInstant::now().into_std()
}

async fn resume_changed(resumed: &mut Option<watch::Receiver<u64>>) {
    if let Some(receiver) = resumed
        && receiver.changed().await.is_ok()
    {
        return;
    }
    *resumed = None;
    pending::<()>().await;
}

async fn sleep_until(at: Option<TokioInstant>) {
    if let Some(at) = at {
        time::sleep_until(at).await;
    } else {
        pending::<()>().await;
    }
}
