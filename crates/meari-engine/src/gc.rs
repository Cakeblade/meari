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

#[derive(Clone, Debug)]
pub struct GcOptions {
    pub device_name: String,
    pub retention_ms: i64,
    pub grace_ms: i64,
    pub cooldown_ms: i64,
    pub lease_ms: i64,
    pub lease_margin_ms: i64,
    pub batch_size: usize,
    pub head_concurrency: usize,
    pub clock_tolerance_ms: i64,
    pub batch_limit_ms: i64,
}

impl GcOptions {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcTrigger {
    Scheduled,
    Forced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcMode {
    Run,
    DryRun,
}

/// Local clocks for measuring elapsed time and detecting wall clock jumps.
pub trait GcClock: Send + Sync {
    fn wall_ms(&self) -> i64;
    fn monotonic(&self) -> Duration;
}

#[derive(Debug)]
pub struct SystemGcClock {
    start: Instant,
}

impl SystemGcClock {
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

#[derive(Clone)]
pub struct GcControl {
    pub cancel: CancellationToken,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcOutcome {
    Completed,
    Skipped(GcSkip),
    DeletionBlocked(Vec<GcBlock>),
    Stopped(GcStop),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyTrashOutcome {
    Emptied { removed: usize },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcSkip {
    LeaseHeld { holder: String },
    LeaseContended,
    Cooldown { last_completed_at_ms: i64 },
    UnknownLease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcStop {
    LeaseLost,
    LeaseExpiring,
    ClockJump,
    BatchTooSlow,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcBlock {
    UnknownKey(String),
    UnreadableManifest { vault_id: String, transient: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcReport {
    pub outcome: GcOutcome,
    pub remote_now_ms: Option<i64>,
    pub manifests: usize,
    pub pruned: Vec<(String, usize)>,
    pub prune_failed: Vec<String>,
    pub blobs_listed: usize,
    pub deletable: usize,
    pub deletable_bytes: u64,
    pub deleted: usize,
    pub deleted_bytes: u64,
}

#[derive(Debug, Error)]
pub enum GcError {
    #[error("invalid GC options: {0}")]
    InvalidOptions(String),
    #[error("invalid device name {name:?}: {problem:?}")]
    InvalidDeviceName { name: String, problem: NameProblem },
    #[error("remote GC clock probe has no modification time")]
    ProbeUndated,
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("manifest codec error: {0}")]
    Codec(#[from] CodecError),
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
    pub store: Arc<dyn ObjectStore>,
    pub codec: Arc<dyn ManifestCodec>,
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
