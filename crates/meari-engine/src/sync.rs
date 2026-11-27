//! Synchronization orchestrator wiring `SyncPlanner`, `ObjectStore`, `ManifestCodec`, and `StateIndex`.

mod apply;
mod manifest;
mod plan;
mod report;
mod upload;

use std::io;
use std::path::Path;
use std::sync::Arc;

use meari_core::daemon::{ContentHasher, PathFilter};
use meari_core::index::{RemoteIdentity, StateIndex, VaultRecord};
use meari_core::model::{EntryRecord, manifest_object_key};
use meari_core::names::{NameProblem, NameRules, check_name};
use meari_core::policy::{ConflictNamer, GcPlanner, SafetyThresholds, SyncPlan, SyncPlanner};
use meari_core::storage::{ETag, ManifestCodec, ObjectStore, StorageError};
use thiserror::Error;

use crate::local::scan::{ScanError, ScanInput, ScanResult, scan_vault};
use crate::round::{
    self, Applied, ApprovalReason, LocalResult, RoundError, SkipReason, SkippedEntry,
};

use self::manifest::{CommitResult, RemoteManifest};
use self::plan::{Draft, PlannedRound};

const MAX_COMMIT_ATTEMPTS: u32 = 3;

/// Top-level synchronization engine errors.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("storage error: {0}")]
    Storage(#[from] meari_core::storage::StorageError),
    #[error("manifest codec error: {0}")]
    Codec(#[from] meari_core::storage::CodecError),
    #[error("local index error: {0}")]
    Index(#[from] meari_core::index::IndexError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("vault not found: {0}")]
    VaultNotFound(String),
    #[error("vault root is missing or is not a directory: {0}")]
    RootMissing(String),
    #[error("registered remote differs from configured remote")]
    RemoteMismatch {
        registered: RemoteIdentity,
        configured: RemoteIdentity,
    },
    #[error("manifest commit contention after {attempts} attempts")]
    CommitContention { attempts: u32 },
    #[error("local file changed during upload: {path}")]
    FileChangedDuringUpload { path: String },
    #[error("invalid device name {name:?}: {problem:?}")]
    InvalidDeviceName { name: String, problem: NameProblem },
    #[error(transparent)]
    Round(#[from] RoundError),
}

#[derive(Clone, Debug)]
pub struct SyncOptions {
    pub device_name: String,
    pub remote: RemoteIdentity,
    pub safety_limits: SafetyThresholds,
    pub accept_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    Completed,
    NeedsApproval {
        reasons: Vec<ApprovalReason>,
        token: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncReport {
    pub outcome: SyncOutcome,
    pub uploaded: usize,
    pub downloaded: usize,
    pub local_deleted: usize,
    pub remote_trashed: usize,
    pub conflicts: usize,
    pub base_updated: usize,
    pub skipped: Vec<SkippedEntry>,
    pub unrepresentable: Vec<String>,
    pub final_etag: Option<ETag>,
}

/// Composable synchronization engine accepting trait implementations for every swappable boundary.
pub struct SyncEngine {
    pub store: Arc<dyn ObjectStore>,
    pub codec: Arc<dyn ManifestCodec>,
    pub index: Arc<dyn StateIndex>,
    pub planner: Arc<dyn SyncPlanner>,
    pub conflict_namer: Arc<dyn ConflictNamer>,
    pub gc_planner: Arc<dyn GcPlanner>,
    pub hasher: Arc<dyn ContentHasher>,
    pub path_filter: Arc<dyn PathFilter>,
}

impl std::fmt::Debug for SyncEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every field is a swappable trait object without a meaningful Debug form.
        formatter.debug_struct("SyncEngine").finish_non_exhaustive()
    }
}

enum PreparedRound {
    NeedsApproval(SyncReport),
    Ready {
        planned: PlannedRound,
        etag: Option<ETag>,
    },
}

impl SyncEngine {
    pub async fn sync_once(
        &self,
        vault_id: &str,
        options: &SyncOptions,
    ) -> Result<SyncReport, EngineError> {
        check_name(&options.device_name, NameRules::Windows).map_err(|problem| {
            EngineError::InvalidDeviceName {
                name: options.device_name.clone(),
                problem,
            }
        })?;
        let vault = self.prepare_vault(vault_id, options).await?;
        let root = Path::new(&vault.local_path);
        let previous = self.read_base(vault_id).await?;
        let mut scan = self.scan_local(vault_id, root, &previous).await?;
        for path in &scan.unrepresentable {
            tracing::warn!(vault_id, path = %path, "sync entry skipped due to non-UTF-8 name");
        }
        let local_limits = plan::limit_local_files(&mut scan.entries);
        let base = round::base_snapshots(&previous);
        let manifest_key = manifest_object_key(vault_id);
        let remote = self.read_manifest(&manifest_key).await?;

        let input = plan::RoundInput {
            vault_id,
            root,
            options,
            scan: &scan,
            local_limits: &local_limits,
            base: &base,
            had_remote: vault.last_etag.is_some() || !base.is_empty(),
        };
        let (mut planned, etag) = match self.prepare_round(&input, &manifest_key, remote).await? {
            PreparedRound::NeedsApproval(report) => return Ok(report),
            PreparedRound::Ready { planned, etag } => (planned, etag),
        };
        let applied = self
            .apply_local(root, &scan.entries, &planned.plan, &planned.ancestor_dirs)
            .await;
        let report = report::completed_report(
            &planned.plan,
            planned.skipped,
            &applied,
            scan.unrepresentable,
            etag,
        );
        planned.plan.base_only_updates.extend(
            planned
                .ancestor_dirs
                .into_iter()
                .filter(|entry| applied.downloads.get(&entry.key()) == Some(&LocalResult::Done)),
        );
        self.update_index(vault_id, &planned.plan, &applied, &previous, &report)
            .await?;
        log_report(vault_id, &report);
        Ok(report)
    }

    async fn prepare_vault(
        &self,
        vault_id: &str,
        options: &SyncOptions,
    ) -> Result<VaultRecord, EngineError> {
        let index = Arc::clone(&self.index);
        let id = vault_id.to_owned();
        let vault = tokio::task::spawn_blocking(move || index.get_vault(&id))
            .await
            .map_err(io::Error::other)??
            .ok_or_else(|| EngineError::VaultNotFound(vault_id.to_owned()))?;
        if vault.remote != options.remote {
            return Err(EngineError::RemoteMismatch {
                registered: vault.remote,
                configured: options.remote.clone(),
            });
        }
        Ok(vault)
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
    ) -> Result<ScanResult, EngineError> {
        scan_vault(ScanInput {
            vault_id,
            root,
            previous,
            filter: self.path_filter.as_ref(),
            hasher: self.hasher.as_ref(),
        })
        .await
        .map_err(|error| match error {
            ScanError::RootMissing(path) => EngineError::RootMissing(path),
            ScanError::Io(error) => EngineError::Io(error),
        })
    }

    async fn prepare_round(
        &self,
        input: &plan::RoundInput<'_>,
        manifest_key: &str,
        mut remote: RemoteManifest,
    ) -> Result<PreparedRound, EngineError> {
        let mut attempts = Vec::new();
        let mut attempt_count = 0;
        loop {
            let planned = match self.plan_round(input, &remote) {
                Draft::NeedsApproval(report) => {
                    tracing::info!(vault_id = input.vault_id, "sync approval required");
                    return Ok(PreparedRound::NeedsApproval(report));
                }
                Draft::Ready(planned) => planned,
            };
            if !planned.has_remote_changes() {
                return Ok(PreparedRound::Ready {
                    planned,
                    etag: remote.etag,
                });
            }
            if attempt_count == MAX_COMMIT_ATTEMPTS {
                return Err(EngineError::CommitContention {
                    attempts: attempt_count,
                });
            }
            self.upload_blobs(input.vault_id, input.root, &planned.plan)
                .await?;
            let manifest = manifest::build_manifest(&remote, &planned.plan, input.options)?;
            attempt_count += 1;
            let condition = remote.write_condition();
            let (attempted, error) = match self
                .commit_manifest(manifest_key, manifest, condition)
                .await?
            {
                CommitResult::Committed(etag) => {
                    return Ok(PreparedRound::Ready {
                        planned,
                        etag: Some(etag),
                    });
                }
                CommitResult::Recheck { manifest, error } => (manifest, error),
            };
            tracing::debug!(
                vault_id = input.vault_id,
                key = manifest_key,
                attempt = attempt_count,
                "rechecking manifest after commit error"
            );
            attempts.push((attempted, planned));
            let latest = self.read_manifest(manifest_key).await?;
            if latest.etag.is_some()
                && let Some(index) = attempts
                    .iter()
                    .position(|(manifest, _)| manifest == &latest.manifest)
            {
                let (_, planned) = attempts.swap_remove(index);
                return Ok(PreparedRound::Ready {
                    planned,
                    etag: latest.etag,
                });
            }
            if latest.etag == remote.etag && !matches!(error, StorageError::PreconditionFailed) {
                return Err(error.into());
            }
            remote = latest;
        }
    }

    async fn update_index(
        &self,
        vault_id: &str,
        plan: &SyncPlan,
        applied: &Applied,
        previous: &[EntryRecord],
        report: &SyncReport,
    ) -> Result<(), EngineError> {
        let mut mutations = round::index_mutations(plan, applied);
        report::retain_applied_mutations(&mut mutations, &report.skipped);
        report::invalidate_local_hashes(&mut mutations, previous, &report.skipped);
        let etag = report.final_etag.clone().filter(|_| {
            !report.skipped.iter().any(|entry| {
                matches!(
                    entry.reason,
                    SkipReason::ChangedBeforeApply | SkipReason::Io(_) | SkipReason::Undecidable
                )
            })
        });
        let index = Arc::clone(&self.index);
        let id = vault_id.to_owned();
        tokio::task::spawn_blocking(move || {
            index.apply_batch(&id, &mutations, etag.as_ref().map(|value| value.0.as_str()))
        })
        .await
        .map_err(io::Error::other)??;
        Ok(())
    }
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
