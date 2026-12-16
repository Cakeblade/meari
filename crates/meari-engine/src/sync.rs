//! Synchronization orchestrator wiring `SyncPlanner`, `ObjectStore`, `ManifestCodec`, and `StateIndex`.

mod apply;
pub(crate) mod manifest;
mod plan;
mod report;
mod transfer;
mod upload;

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use meari_core::api::ActiveTransfers;
use meari_core::builtin::{ExclusionRule, VaultPathFilter};
use meari_core::daemon::{ContentHasher, PathFilter};
use meari_core::index::{IndexError, RemoteIdentity, StateIndex, VaultRecord};
use meari_core::model::{EntryKey, EntryRecord, TrashEntry, manifest_object_key};
use meari_core::names::{NameProblem, NameRules, check_name};
use meari_core::policy::{ConflictNamer, GcPlanner, SafetyThresholds, SyncPlan, SyncPlanner};
use meari_core::storage::{ETag, ManifestCodec, ObjectStore};
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::local::apply::cleanup_leftover_temporaries;
use crate::local::scan::{ScanError, ScanInput, ScanResult, scan_vault};
use crate::round::{
    self, Applied, ApprovalReason, LocalResult, RoundError, SkipReason, SkippedEntry,
};

use self::manifest::PreparedRound;

/// Top-level synchronization engine errors.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Remote object storage operation failed.
    #[error("storage error: {0}")]
    Storage(#[from] meari_core::storage::StorageError),
    /// Manifest serialization, deserialization, or size-limit check failed.
    #[error("manifest codec error: {0}")]
    Codec(#[from] meari_core::storage::CodecError),
    /// Local SQLite state index operation failed.
    #[error("local index error: {0}")]
    Index(#[from] meari_core::index::IndexError),
    /// Local filesystem I/O failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// No vault with the given ID is registered in the local state index.
    #[error("vault not found: {0}")]
    VaultNotFound(String),
    /// The configured local vault directory is missing or not a directory.
    #[error("vault root is missing or is not a directory: {0}")]
    RootMissing(String),
    /// The vault's registered remote differs from the configured remote.
    #[error("registered remote differs from configured remote")]
    RemoteMismatch {
        /// Remote identity recorded for the vault in the local index.
        registered: RemoteIdentity,
        /// Remote identity supplied in [`SyncOptions`].
        configured: RemoteIdentity,
    },
    /// Manifest conditional commit kept contending beyond the retry limit.
    #[error("manifest commit contention after {attempts} attempts")]
    CommitContention {
        /// Number of commit attempts made.
        attempts: u32,
    },
    /// A local file was modified while being uploaded to remote storage.
    #[error("local file changed during upload: {}", .key.to_rel_path())]
    FileChangedDuringUpload {
        /// Key of the file that changed mid-upload.
        key: EntryKey,
    },
    /// The configured device name is invalid for manifest or conflict-copy metadata.
    #[error("invalid device name {name:?}: {problem:?}")]
    InvalidDeviceName {
        /// Rejected device name.
        name: String,
        /// Validation failure reason.
        problem: NameProblem,
    },
    /// Cancelled before the manifest commit; the remote, the index, and the synced files are
    /// unchanged (leftover engine temporary files may have been removed).
    #[error("sync round cancelled before the manifest commit")]
    Cancelled,
    /// Planning the next manifest failed due to missing entry metadata.
    #[error(transparent)]
    Round(#[from] RoundError),
}

/// Configuration for a single synchronization round.
#[derive(Clone, Debug)]
pub struct SyncOptions {
    /// Device name recorded as the manifest writer and in conflict copy names.
    pub device_name: String,
    /// Expected remote endpoint and bucket identity.
    pub remote: RemoteIdentity,
    /// Mass-change safety thresholds requiring user approval.
    pub safety_limits: SafetyThresholds,
    /// Optional approval token matching a held plan from a prior round.
    pub accept_token: Option<String>,
}

/// High-level outcome of a synchronization round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    /// The round finished applying planned changes and updating the base index.
    Completed,
    /// The round paused before mutating anything and requires user approval.
    NeedsApproval {
        /// Reasons the round was held for approval.
        reasons: Vec<ApprovalReason>,
        /// Short hash token bound to `reasons` and the planned side effects.
        token: String,
    },
}

/// Trash in the manifest the round last reconciled with the remote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrashUsage {
    /// Number of entries currently in remote trash.
    pub entries: u64,
    /// Total byte size of entries currently in remote trash.
    pub bytes: u64,
}

impl TrashUsage {
    fn measure(trash: &[TrashEntry]) -> Self {
        Self {
            entries: u64::try_from(trash.len()).unwrap_or(u64::MAX),
            bytes: trash
                .iter()
                .fold(0_u64, |bytes, entry| bytes.saturating_add(entry.size)),
        }
    }
}

/// Summary report returned by [`SyncEngine::sync_once`] and [`SyncEngine::sync_once_with`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncReport {
    /// Whether the round completed or paused for approval.
    pub outcome: SyncOutcome,
    /// Number of entries uploaded to remote storage.
    pub uploaded: usize,
    /// Number of entries downloaded and placed locally.
    pub downloaded: usize,
    /// Number of local entries deleted.
    pub local_deleted: usize,
    /// Number of remote entries moved to trash.
    pub remote_trashed: usize,
    /// Number of conflicts resolved via conflict copy.
    pub conflicts: usize,
    /// Number of entries updated only in the local base index.
    pub base_updated: usize,
    /// Entries skipped during planning or local apply.
    pub skipped: Vec<SkippedEntry>,
    /// Local relative paths with non-UTF-8 names that could not be synced.
    pub unrepresentable: Vec<String>,
    /// Conflict copies this device created in this round (rename succeeded), in key order.
    pub conflict_copies: Vec<EntryKey>,
    /// Final remote manifest `ETag` observed or committed.
    pub final_etag: Option<ETag>,
    /// Trash entry count and byte size in the reconciled manifest.
    pub trash: TrashUsage,
}

/// Execution controls of one round (`docs/modules/daemon/interface.md` §5, M3).
#[derive(Clone, Debug, Default)]
pub struct RoundControl {
    /// Cancels the round under the rules of engineering-rules §5.4.
    pub cancel: CancellationToken,
    /// Keys left out of this round on every side (reported as `SkipReason::Deferred`).
    pub deferred: BTreeSet<EntryKey>,
    /// Shared transfer concurrency permits across rounds.
    pub transfers: TransferLimits,
}

impl RoundControl {
    async fn wait_before_commit<T>(
        &self,
        vault_id: &str,
        stage: &str,
        work: impl Future<Output = Result<T, EngineError>>,
    ) -> Result<T, EngineError> {
        let result = tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(EngineError::Cancelled),
            result = work => result,
        };
        self.check_cancelled(vault_id, stage)?;
        result
    }

    fn check_cancelled(&self, vault_id: &str, stage: &str) -> Result<(), EngineError> {
        if self.cancel.is_cancelled() {
            tracing::info!(vault_id, stage, "sync round cancelled");
            return Err(EngineError::Cancelled);
        }
        Ok(())
    }
}

/// Transfer permits; rounds may share one value to bound transfers across vaults.
#[derive(Clone, Debug)]
pub struct TransferLimits {
    /// Every blob transfer holds one of these.
    pub all: Arc<Semaphore>,
    /// Files of `LARGE_TRANSFER_BYTES` or more also hold one of these, taken before `all`.
    pub large: Arc<Semaphore>,
    active: Arc<Mutex<ActiveTransfers>>,
}

/// Size from which a transfer counts as large: the S3 adapter's multipart threshold.
pub const LARGE_TRANSFER_BYTES: u64 = 8 * 1024 * 1024;

impl TransferLimits {
    /// Permits for `all` transfers and for `large` ones; zero is raised to one.
    pub fn new(all: usize, large: usize) -> Self {
        Self {
            all: Arc::new(Semaphore::new(all.max(1))),
            large: Arc::new(Semaphore::new(large.max(1))),
            active: Arc::default(),
        }
    }

    /// Returns a snapshot of active uploads and downloads across all clones.
    /// Each job counts once while it holds an `all` permit.
    /// Jobs waiting for `all` are excluded, even if they already hold a `large` permit.
    #[must_use]
    pub fn active(&self) -> ActiveTransfers {
        *self.active_counts()
    }

    fn active_counts(&self) -> MutexGuard<'_, ActiveTransfers> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for TransferLimits {
    /// One transfer at a time, as `sync_once` did in M2.
    fn default() -> Self {
        Self::new(1, 1)
    }
}

/// Composable synchronization engine accepting trait implementations for every swappable boundary.
pub struct SyncEngine {
    /// Remote object store for manifests and content blobs.
    pub store: Arc<dyn ObjectStore>,
    /// Binary codec for encoding and decoding vault manifests.
    pub codec: Arc<dyn ManifestCodec>,
    /// Local SQLite state index storing vaults, base entries, and issues.
    pub index: Arc<dyn StateIndex>,
    /// Three-way sync planner comparing local, base, and remote snapshots.
    pub planner: Arc<dyn SyncPlanner>,
    /// Generator for platform-safe conflict copy file names.
    pub conflict_namer: Arc<dyn ConflictNamer>,
    /// Planner computing trash expiry and unreferenced blob sweeps.
    pub gc_planner: Arc<dyn GcPlanner>,
    /// Streaming content hasher for local scans and download verification.
    pub hasher: Arc<dyn ContentHasher>,
    /// Default path filter applied across vaults.
    pub path_filter: Arc<dyn PathFilter>,
}

impl std::fmt::Debug for SyncEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every field is a swappable trait object without a meaningful Debug form.
        formatter.debug_struct("SyncEngine").finish_non_exhaustive()
    }
}

impl SyncEngine {
    /// One round with default controls: never cancelled, nothing deferred, one transfer at a time.
    pub async fn sync_once(
        &self,
        vault_id: &str,
        options: &SyncOptions,
    ) -> Result<SyncReport, EngineError> {
        self.sync_once_with(vault_id, options, &RoundControl::default())
            .await
    }

    /// One round under `control` (cancellation, deferred keys, transfer permits).
    /// The CLI or daemon caller holds the vault lock for the duration of the round.
    pub async fn sync_once_with(
        &self,
        vault_id: &str,
        options: &SyncOptions,
        control: &RoundControl,
    ) -> Result<SyncReport, EngineError> {
        control.check_cancelled(vault_id, "preparing vault")?;
        check_name(&options.device_name, NameRules::Windows).map_err(|problem| {
            EngineError::InvalidDeviceName {
                name: options.device_name.clone(),
                problem,
            }
        })?;
        let prepared = control
            .wait_before_commit(
                vault_id,
                "preparing vault",
                self.prepare_vault(vault_id, options),
            )
            .await?;
        let root = Path::new(&prepared.local_path);
        let previous = control
            .wait_before_commit(vault_id, "reading index", self.read_base(vault_id))
            .await?;
        let mut scan = control
            .wait_before_commit(
                vault_id,
                "scanning local files",
                self.scan_local(vault_id, root, &previous, &prepared.filter),
            )
            .await?;
        cleanup_leftover_temporaries(vault_id, root, &scan.excluded).await;
        for path in &scan.unrepresentable {
            tracing::warn!(vault_id, path = %path, "sync entry skipped due to non-UTF-8 name");
        }
        let local_limits = plan::limit_local_files(&mut scan.entries);
        let unhashed_base = collect_unhashed_base(&previous);
        let mut base = manifest::into_base_snapshots(previous);
        let manifest_key = manifest_object_key(vault_id);
        let remote = control
            .wait_before_commit(
                vault_id,
                "reading manifest",
                self.read_manifest(&manifest_key),
            )
            .await?;

        let had_remote = prepared.has_last_etag || !base.is_empty();
        let mut input = plan::RoundInput {
            vault_id,
            root,
            options,
            control,
            filter: &prepared.filter,
            scan: &mut scan,
            local_limits: &local_limits,
            base: &mut base,
            unhashed_base: &unhashed_base,
            had_remote,
        };
        let (mut planned, etag, trash) =
            match Box::pin(self.prepare_round(&mut input, &manifest_key, remote)).await? {
                PreparedRound::NeedsApproval(report) => return Ok(report),
                PreparedRound::Ready {
                    planned,
                    etag,
                    trash,
                } => (planned, etag, trash),
            };
        // Release the complete snapshots after all commit retries, before local transfers (M3-h).
        drop(base);
        drop(scan.excluded);
        let local = apply::LocalEntries::for_plan(scan.entries, &planned.plan);
        let applied = self.apply_local(root, control, local, &mut planned).await;
        let report = report::completed_report(
            &planned.plan,
            planned.skipped,
            &applied,
            scan.unrepresentable,
            etag,
            trash,
        );
        planned.plan.base_only_updates.extend(
            planned
                .ancestor_dirs
                .into_iter()
                .filter(|entry| applied.downloads.get(&entry.key()) == Some(&LocalResult::Done)),
        );
        self.update_index(
            vault_id,
            &planned.plan,
            &applied,
            &report,
            prepared.snapshot,
        )
        .await?;
        log_report(vault_id, &report);
        Ok(report)
    }

    async fn prepare_vault(
        &self,
        vault_id: &str,
        options: &SyncOptions,
    ) -> Result<PreparedVault, EngineError> {
        let index = Arc::clone(&self.index);
        let id = vault_id.to_owned();
        let (vault, raw_rules) = tokio::task::spawn_blocking(move || index.vault_filter(&id))
            .await
            .map_err(io::Error::other)??
            .ok_or_else(|| EngineError::VaultNotFound(vault_id.to_owned()))?;
        if vault.remote != options.remote {
            return Err(EngineError::RemoteMismatch {
                registered: vault.remote,
                configured: options.remote.clone(),
            });
        }
        let rules = raw_rules
            .iter()
            .map(|raw| ExclusionRule::parse(raw))
            .collect::<Result<Vec<_>, _>>()
            .map_err(IndexError::from)?;
        let snapshot = FilterSnapshot {
            filter_gen: vault.filter_gen,
        };
        let filter = VaultPathFilter::with_default(
            vault.filter_preset,
            rules,
            Arc::clone(&self.path_filter),
        );
        Ok(PreparedVault {
            local_path: vault.local_path,
            has_last_etag: vault.last_etag.is_some(),
            snapshot,
            filter,
        })
    }

    pub(crate) fn lookup_vault(
        &self,
        vault_id: &str,
    ) -> JoinHandle<Result<Option<VaultRecord>, IndexError>> {
        let index = Arc::clone(&self.index);
        let id = vault_id.to_owned();
        tokio::task::spawn_blocking(move || index.get_vault(&id))
    }

    async fn read_base(&self, vault_id: &str) -> Result<Vec<EntryRecord>, EngineError> {
        let index = Arc::clone(&self.index);
        let id = vault_id.to_owned();
        Ok(tokio::task::spawn_blocking(move || index.list_entries(&id))
            .await
            .map_err(io::Error::other)??)
    }

    async fn scan_local(
        &self,
        vault_id: &str,
        root: &Path,
        previous: &[EntryRecord],
        filter: &dyn PathFilter,
    ) -> Result<ScanResult, EngineError> {
        scan_vault(ScanInput {
            vault_id,
            root,
            previous,
            filter,
            hasher: self.hasher.as_ref(),
        })
        .await
        .map_err(|error| match error {
            ScanError::RootMissing(path) => EngineError::RootMissing(path),
            ScanError::Io(error) => EngineError::Io(error),
        })
    }

    async fn update_index(
        &self,
        vault_id: &str,
        plan: &SyncPlan,
        applied: &Applied,
        report: &SyncReport,
        filter_snapshot: FilterSnapshot,
    ) -> Result<(), EngineError> {
        let mut mutations = round::index_mutations(plan, applied);
        report::retain_applied_mutations(&mut mutations, &report.skipped);
        let changed: Vec<_> = report
            .skipped
            .iter()
            .filter(|entry| entry.reason == SkipReason::ChangedBeforeApply)
            .map(|entry| entry.key.clone())
            .collect();
        let etag = report.final_etag.clone().filter(|_| {
            !report.skipped.iter().any(|entry| {
                matches!(
                    entry.reason,
                    SkipReason::ChangedBeforeApply
                        | SkipReason::Io(_)
                        | SkipReason::Undecidable
                        | SkipReason::Cancelled
                        | SkipReason::Deferred
                )
            })
        });
        let index = Arc::clone(&self.index);
        let id = vault_id.to_owned();
        tokio::task::spawn_blocking(move || {
            report::invalidate_local_hashes(index.as_ref(), &id, &mut mutations, &changed)?;
            index.apply_batch_for_filter_gen(
                &id,
                &mutations,
                etag.as_ref().map(|value| value.0.as_str()),
                filter_snapshot.filter_gen,
            )
        })
        .await
        .map_err(io::Error::other)??;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FilterSnapshot {
    filter_gen: i64,
}

struct PreparedVault {
    local_path: String,
    has_last_etag: bool,
    snapshot: FilterSnapshot,
    filter: VaultPathFilter,
}

fn collect_unhashed_base(previous: &[EntryRecord]) -> BTreeSet<EntryKey> {
    previous
        .iter()
        .filter(|entry| !entry.is_dir && entry.local_hash.is_none())
        .map(|entry| EntryKey::new(&entry.parent_dir, &entry.name))
        .collect()
}

fn log_report(vault_id: &str, report: &SyncReport) {
    for entry in &report.skipped {
        tracing::debug!(vault_id, key = %entry.key.to_rel_path(), "sync entry skipped");
    }
    tracing::info!(
        vault_id,
        uploaded = report.uploaded,
        downloaded = report.downloaded,
        local_deleted = report.local_deleted,
        remote_trashed = report.remote_trashed,
        conflicts = report.conflicts,
        base_updated = report.base_updated,
        skipped = report.skipped.len(),
        "sync round completed"
    );
}
