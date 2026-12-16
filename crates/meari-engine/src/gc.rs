//! Remote garbage collection for a single bucket.

mod blobs;
mod lease;
mod manifests;
mod trash;

use std::fmt;
use std::future::Future;
use std::io::{self, Cursor};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use meari_core::model::VaultManifestView;
use meari_core::names::{NameProblem, NameRules, check_name};
use meari_core::policy::{BlobListing, GcPlanInput, GcPlanOutput, GcPlanner};
use meari_core::storage::{
    CodecError, ETag, ManifestCodec, ObjectStore, StorageError, WriteCondition,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::sync::SyncEngine;

use self::lease::{HeldLease, LeaseAcquisition};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Configuration options governing remote garbage collection timing and safety bounds.
#[derive(Clone, Debug)]
pub struct GcOptions {
    /// Device name used as the lease holder and clock probe key.
    pub device_name: String,
    /// Minimum age in milliseconds before trash entries are pruned from manifests.
    pub retention_ms: i64,
    /// Minimum age in milliseconds before unreferenced blobs may be deleted.
    pub grace_ms: i64,
    /// Minimum cooldown in milliseconds between completed scheduled GC runs.
    pub cooldown_ms: i64,
    /// Duration in milliseconds of the distributed GC lease.
    pub lease_ms: i64,
    /// Safety margin in milliseconds before lease expiry when blob deletion must stop.
    pub lease_margin_ms: i64,
    /// Maximum number of blob deletions issued per batch.
    pub batch_size: usize,
    /// Maximum concurrent `HEAD` requests when checking candidate blob timestamps.
    pub head_concurrency: usize,
    /// Maximum allowed wall-clock drift in milliseconds relative to monotonic time.
    pub clock_tolerance_ms: i64,
    /// Maximum elapsed time in milliseconds allowed for a single deletion batch.
    pub batch_limit_ms: i64,
}

impl GcOptions {
    /// Creates options with default retention, grace, lease, and batch settings for `device_name`.
    pub fn new(device_name: &str) -> Self {
        Self {
            device_name: device_name.to_owned(),
            retention_ms: 30 * DAY_MS,
            grace_ms: 7 * DAY_MS,
            cooldown_ms: DAY_MS,
            lease_ms: HOUR_MS,
            lease_margin_ms: 5 * MINUTE_MS,
            batch_size: 100,
            head_concurrency: 8,
            clock_tolerance_ms: 30_000,
            batch_limit_ms: MINUTE_MS,
        }
    }

    fn validate(&self) -> Result<(), GcError> {
        if self.grace_ms < MINUTE_MS {
            return Err(GcError::InvalidOptions(
                "grace must be at least 60000 ms".to_owned(),
            ));
        }
        if self.lease_ms <= self.lease_margin_ms
            || self.lease_margin_ms < self.batch_limit_ms
            || self.batch_limit_ms <= 0
        {
            return Err(GcError::InvalidOptions(
                "lease duration must exceed the margin, which must cover a positive batch limit"
                    .to_owned(),
            ));
        }
        if self.batch_size == 0 || self.head_concurrency == 0 {
            return Err(GcError::InvalidOptions(
                "batch size and HEAD concurrency must be positive".to_owned(),
            ));
        }
        if self.retention_ms < 0 || self.cooldown_ms < 0 || self.clock_tolerance_ms < 0 {
            return Err(GcError::InvalidOptions(
                "retention, cooldown, and clock tolerance must be nonnegative".to_owned(),
            ));
        }
        validate_device_name(&self.device_name)
    }
}

fn validate_device_name(device_name: &str) -> Result<(), GcError> {
    check_name(device_name, NameRules::Windows).map_err(|problem| GcError::InvalidDeviceName {
        name: device_name.to_owned(),
        problem,
    })
}

/// Whether a GC run was triggered automatically on schedule or forced manually.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcTrigger {
    /// Respects the remote cooldown timestamp before acquiring the lease.
    Scheduled,
    /// Bypasses the cooldown check for manual `meari gc` runs.
    Forced,
}

/// Whether GC should mutate remote objects or only compute a dry-run report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcMode {
    /// Acquire the GC lease, prune expired trash, and delete unreferenced blobs.
    Run,
    /// Inspect manifests and blobs without acquiring a lease or deleting anything.
    DryRun,
}

/// Local clocks for measuring elapsed time and detecting wall clock jumps.
pub trait GcClock: Send + Sync {
    /// Current wall-clock time in milliseconds since the Unix epoch.
    fn wall_ms(&self) -> i64;
    /// Monotonic elapsed duration since clock creation.
    fn monotonic(&self) -> Duration;
}

/// Default [`GcClock`] backed by [`SystemTime`] and [`Instant`].
#[derive(Debug)]
pub struct SystemGcClock {
    start: Instant,
}

impl SystemGcClock {
    /// Creates a new system clock anchored at the current instant.
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemGcClock {
    fn default() -> Self {
        Self::new()
    }
}

impl GcClock for SystemGcClock {
    fn wall_ms(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
            Err(error) => i64::try_from(error.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
        }
    }

    fn monotonic(&self) -> Duration {
        self.start.elapsed()
    }
}

/// Cancellation and clock controls passed to a GC run.
#[derive(Clone)]
pub struct GcControl {
    /// Cancellation token checked between remote requests and batches.
    pub cancel: CancellationToken,
    /// Clock used to track lease margins and detect wall-clock jumps.
    pub clock: Arc<dyn GcClock>,
}

impl fmt::Debug for GcControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GcControl")
            .field("cancel", &self.cancel)
            .finish_non_exhaustive()
    }
}

/// Terminal outcome of a remote garbage collection run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcOutcome {
    /// The run finished all planned pruning and blob deletions.
    Completed,
    /// The run exited early without modifying remote state.
    Skipped(GcSkip),
    /// Blob deletion was blocked to avoid deleting blobs referenced by unreadable or unknown keys.
    DeletionBlocked(Vec<GcBlock>),
    /// Blob deletion stopped mid-run because lease, clock, batch-time, or cancellation guards fired.
    Stopped(GcStop),
}

/// Outcome of emptying all trash entries for a single vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyTrashOutcome {
    /// All trash entries were pruned from the vault manifest.
    Emptied {
        /// Number of trash entries removed.
        removed: usize,
    },
    /// The operation was cancelled before committing.
    Cancelled,
}

/// Reason a GC run was skipped before making any remote changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcSkip {
    /// Another device currently holds an active GC lease.
    LeaseHeld {
        /// Device name of the active lease holder.
        holder: String,
    },
    /// Acquiring or updating the lease contended with another runner.
    LeaseContended,
    /// A scheduled run occurred before the cooldown period elapsed.
    Cooldown {
        /// Timestamp in milliseconds of the last completed GC run.
        last_completed_at_ms: i64,
    },
    /// The remote lease object could not be parsed safely.
    UnknownLease,
}

/// Reason an in-progress GC run stopped before completing all deletions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcStop {
    /// The lease `ETag` changed or was lost to another runner.
    LeaseLost,
    /// Remaining lease time fell below `lease_margin_ms`.
    LeaseExpiring,
    /// Wall-clock time jumped beyond `clock_tolerance_ms` relative to monotonic time.
    ClockJump,
    /// A deletion batch exceeded `batch_limit_ms`.
    BatchTooSlow,
    /// The caller's cancellation token was triggered.
    Cancelled,
}

/// Condition that blocks blob deletion for safety.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcBlock {
    /// An unexpected object key was found in the bucket outside known prefixes.
    UnknownKey(String),
    /// A vault manifest could not be read or decoded.
    UnreadableManifest {
        /// Identifier of the vault whose manifest could not be read.
        vault_id: String,
        /// Whether the failure appears transient rather than corrupt.
        transient: bool,
    },
}

/// Summary metrics and outcome produced by a GC run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcReport {
    /// Terminal outcome of the run.
    pub outcome: GcOutcome,
    /// Remote S3 clock timestamp in milliseconds observed from the probe object.
    pub remote_now_ms: Option<i64>,
    /// Number of vault manifests inspected.
    pub manifests: usize,
    /// `(vault_id, pruned_count)` pairs for manifests whose expired trash was pruned.
    pub pruned: Vec<(String, usize)>,
    /// Vault IDs whose manifest pruning failed.
    pub prune_failed: Vec<String>,
    /// Total number of blob objects listed in the bucket.
    pub blobs_listed: usize,
    /// Number of unreferenced blobs eligible for deletion after grace filtering.
    pub deletable: usize,
    /// Total bytes of `deletable` blobs.
    pub deletable_bytes: u64,
    /// Number of blobs actually deleted during the run.
    pub deleted: usize,
    /// Total bytes of blobs actually deleted during the run.
    pub deleted_bytes: u64,
}

/// Errors returned when remote garbage collection cannot run or fails unexpectedly.
#[derive(Debug, Error)]
pub enum GcError {
    /// Supplied [`GcOptions`] violated safety invariants.
    #[error("invalid GC options: {0}")]
    InvalidOptions(String),
    /// The configured device name is invalid for lease metadata.
    #[error("invalid device name {name:?}: {problem:?}")]
    InvalidDeviceName {
        /// Rejected device name.
        name: String,
        /// Validation failure reason.
        problem: NameProblem,
    },
    /// The remote store did not return a `last_modified` timestamp for the clock probe.
    #[error("remote GC clock probe has no modification time")]
    ProbeUndated,
    /// Remote object storage operation failed.
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// Manifest or lease decoding/encoding failed.
    #[error("manifest codec error: {0}")]
    Codec(#[from] CodecError),
    /// Local I/O failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

enum RunError {
    Cancelled,
    Failed(GcError),
}

impl From<GcError> for RunError {
    fn from(error: GcError) -> Self {
        Self::Failed(error)
    }
}

struct RunTime {
    remote_now_ms: i64,
    local: ClockReading,
}

#[derive(Clone, Copy)]
struct ClockReading {
    wall_ms: i64,
    monotonic: Duration,
}

impl ClockReading {
    fn read(clock: &dyn GcClock) -> Self {
        Self {
            wall_ms: clock.wall_ms(),
            monotonic: clock.monotonic(),
        }
    }

    fn elapsed_ms(self, now: Duration) -> i128 {
        i128::try_from(now.saturating_sub(self.monotonic).as_millis()).unwrap_or(i128::MAX)
    }

    fn drift_ms(self, now: Self) -> i128 {
        let wall_elapsed_ms = i128::from(now.wall_ms) - i128::from(self.wall_ms);
        (wall_elapsed_ms - self.elapsed_ms(now.monotonic)).abs()
    }
}

struct GcRun<'a> {
    collector: &'a Collector,
    options: &'a GcOptions,
    control: &'a GcControl,
    time: RunTime,
}

/// Remote GC dependencies for a single bucket.
#[derive(Clone)]
pub struct Collector {
    /// Remote object store containing manifests, blobs, and the GC lease.
    pub store: Arc<dyn ObjectStore>,
    /// Binary codec for reading and pruning vault manifests.
    pub codec: Arc<dyn ManifestCodec>,
    /// Policy planner computing expired trash and deletable unreferenced blobs.
    pub gc_planner: Arc<dyn GcPlanner>,
}

impl fmt::Debug for Collector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Collector").finish_non_exhaustive()
    }
}

impl SyncEngine {
    /// Shares the engine's remote GC dependencies.
    pub fn collector(&self) -> Collector {
        Collector {
            store: Arc::clone(&self.store),
            codec: Arc::clone(&self.codec),
            gc_planner: Arc::clone(&self.gc_planner),
        }
    }

    /// Runs remote GC with the supplied trigger, mode, and cancellation token.
    pub async fn run_gc(
        &self,
        options: &GcOptions,
        trigger: GcTrigger,
        mode: GcMode,
        control: &GcControl,
    ) -> Result<GcReport, GcError> {
        self.collector()
            .run_gc(options, trigger, mode, control)
            .await
    }
}

impl Collector {
    /// Runs remote GC with the supplied trigger, mode, and cancellation token.
    pub async fn run_gc(
        &self,
        options: &GcOptions,
        trigger: GcTrigger,
        mode: GcMode,
        control: &GcControl,
    ) -> Result<GcReport, GcError> {
        let mut report = GcReport {
            outcome: GcOutcome::Completed,
            remote_now_ms: None,
            manifests: 0,
            pruned: Vec::new(),
            prune_failed: Vec::new(),
            blobs_listed: 0,
            deletable: 0,
            deletable_bytes: 0,
            deleted: 0,
            deleted_bytes: 0,
        };
        report.outcome = match self
            .gc_run(options, trigger, mode, control, &mut report)
            .await
        {
            Ok(outcome) => outcome,
            Err(RunError::Cancelled) => GcOutcome::Stopped(GcStop::Cancelled),
            Err(RunError::Failed(error)) => {
                log_run("error", &report);
                return Err(error);
            }
        };
        let outcome = match &report.outcome {
            GcOutcome::Completed => "completed",
            GcOutcome::Skipped(_) => "skipped",
            GcOutcome::DeletionBlocked(_) => "deletion blocked",
            GcOutcome::Stopped(_) => "stopped",
        };
        log_run(outcome, &report);
        Ok(report)
    }

    async fn gc_run(
        &self,
        options: &GcOptions,
        trigger: GcTrigger,
        mode: GcMode,
        control: &GcControl,
        report: &mut GcReport,
    ) -> Result<GcOutcome, RunError> {
        options.validate()?;
        let remote_now_ms = self.probe_gc_time(&options.device_name, control).await?;
        let time = RunTime {
            remote_now_ms,
            local: ClockReading::read(control.clock.as_ref()),
        };
        report.remote_now_ms = Some(remote_now_ms);
        let run = GcRun {
            collector: self,
            options,
            control,
            time,
        };
        let lease = match mode {
            // Triple safety protocol: (1) hold an exclusive lease, (2) verify every manifest
            // and key is readable before sweeping, and (3) enforce grace, lease-margin, and
            // clock-drift guards before each deletion batch.
            GcMode::Run => match run.acquire_lease(trigger).await? {
                LeaseAcquisition::Acquired(lease) => Some(lease),
                LeaseAcquisition::Skipped(reason) => return Ok(GcOutcome::Skipped(reason)),
            },
            GcMode::DryRun => None,
        };
        let result = run.collect_garbage(lease.as_ref(), report).await;
        if let Some(lease) = lease
            && !matches!(&result, Ok(GcOutcome::Stopped(GcStop::LeaseLost)))
        {
            let release = run.release_lease(lease, records_completion(&result)).await;
            if result.is_ok() {
                release?;
            } else if release.is_err() {
                tracing::warn!("failed to release GC lease");
            }
        }
        result
    }

    async fn probe_gc_time(&self, device_name: &str, control: &GcControl) -> Result<i64, RunError> {
        control.check_cancelled()?;
        let key = format!("gc/probe/{device_name}");
        let probe = put_bytes(
            self.store.as_ref(),
            &key,
            b"meari-gc\n".to_vec(),
            WriteCondition::Unconditional,
        )
        .await;
        control.check_cancelled()?;
        probe?;
        let meta = control
            .wait(self.store.head(&key))
            .await?
            .map_err(GcError::from)?;
        Ok(meta
            .and_then(|meta| meta.last_modified_ms)
            .ok_or(GcError::ProbeUndated)?)
    }
}

impl GcRun<'_> {
    async fn collect_garbage(
        &self,
        lease: Option<&HeldLease>,
        report: &mut GcReport,
    ) -> Result<GcOutcome, RunError> {
        let mut snapshot = self.list_and_read_manifests(report).await?;
        if lease.is_some() {
            self.prune_manifests(snapshot.readable, &mut snapshot.blocks, report)
                .await?;
            self.control.check_cancelled()?;
            if !snapshot.blocks.is_empty() {
                return Ok(GcOutcome::DeletionBlocked(
                    snapshot.blocks.into_values().collect(),
                ));
            }
            // Re-read manifests after pruning so blob liveness reflects any concurrent commits.
            snapshot = self.list_and_read_manifests(report).await?;
        }
        self.control.check_cancelled()?;
        let manifests: Vec<_> = snapshot
            .readable
            .into_iter()
            .map(|(view, _)| view)
            .collect();
        if lease.is_none() {
            report.pruned = self.preview_pruning(&manifests);
        }
        if !snapshot.blocks.is_empty() {
            return Ok(GcOutcome::DeletionBlocked(
                snapshot.blocks.into_values().collect(),
            ));
        }

        let candidates = self.plan_blob_deletion(&manifests, report).await?;
        self.control.check_cancelled()?;
        if let Some(lease) = lease {
            self.delete_blobs(lease, &candidates, report).await
        } else {
            Ok(GcOutcome::Completed)
        }
    }

    fn plan_gc(&self, manifests: &[VaultManifestView], blobs: &[BlobListing]) -> GcPlanOutput {
        self.collector.gc_planner.plan_gc(GcPlanInput {
            all_vault_manifests: manifests,
            blobs,
            remote_now_ms: self.time.remote_now_ms,
            retention_ms: self.options.retention_ms,
            grace_ms: self.options.grace_ms,
        })
    }
}

fn records_completion(result: &Result<GcOutcome, RunError>) -> bool {
    match result {
        Ok(GcOutcome::Completed) => true,
        Ok(GcOutcome::DeletionBlocked(blocks)) => !blocks.iter().any(|block| {
            matches!(
                block,
                GcBlock::UnreadableManifest {
                    transient: true,
                    ..
                }
            )
        }),
        Ok(GcOutcome::Skipped(_) | GcOutcome::Stopped(_)) | Err(_) => false,
    }
}

impl GcControl {
    fn check_cancelled(&self) -> Result<(), RunError> {
        if self.cancel.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        Ok(())
    }

    async fn wait<T>(&self, work: impl Future<Output = T>) -> Result<T, RunError> {
        let result = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(RunError::Cancelled),
            result = work => result,
        };
        self.check_cancelled()?;
        Ok(result)
    }
}

async fn put_bytes(
    store: &dyn ObjectStore,
    key: &str,
    bytes: Vec<u8>,
    condition: WriteCondition,
) -> Result<ETag, GcError> {
    let size = u64::try_from(bytes.len()).map_err(io::Error::other)?;
    Ok(store
        .put_stream(key, Box::pin(Cursor::new(bytes)), size, condition)
        .await?)
}

fn log_run(outcome: &str, report: &GcReport) {
    tracing::info!(
        outcome,
        manifests = report.manifests,
        pruned = report.pruned.len(),
        blobs_listed = report.blobs_listed,
        deletable = report.deletable,
        deleted = report.deleted,
        deleted_bytes = report.deleted_bytes,
        "GC run finished"
    );
}
