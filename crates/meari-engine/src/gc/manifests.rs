use std::collections::BTreeMap;
use std::io::{self, Cursor};
use std::sync::Arc;

use meari_core::model::{
    TrashEntry, VAULT_INDEX_KEY, VaultManifestView, manifest_object_key, parse_manifest_object_key,
};
use meari_core::policy::GcPlanInput;
use meari_core::storage::{CodecError, ETag, MAX_MANIFEST_BYTES, StorageError, WriteCondition};
use tokio::io::AsyncReadExt as _;

use crate::sync::manifest::ManifestError;

use super::{GcBlock, GcError, GcMode, GcOutcome, GcReport, GcRun, RunError};

const MAX_PRUNE_ATTEMPTS: usize = 3;

struct ManifestSnapshot {
    readable: Vec<(VaultManifestView, ETag)>,
    blocks: BTreeMap<String, GcBlock>,
}

enum ManifestRead {
    Readable(VaultManifestView, ETag),
    Blocked(GcBlock),
}

enum PruneResult {
    Pruned(usize),
    Unchanged,
    Failed,
    Blocked(GcBlock),
}

impl GcRun<'_> {
    pub(super) async fn process_manifests(
        &self,
        mode: GcMode,
        report: &mut GcReport,
    ) -> Result<GcOutcome, RunError> {
        let ManifestSnapshot {
            readable,
            mut blocks,
        } = self.list_and_read_manifests(report).await?;
        if mode == GcMode::Run {
            self.prune_manifests(readable, &mut blocks, report).await?;
        }
        self.control.check_cancelled()?;
        if blocks.is_empty() {
            Ok(GcOutcome::Completed)
        } else {
            Ok(GcOutcome::DeletionBlocked(blocks.into_values().collect()))
        }
    }

    async fn list_and_read_manifests(
        &self,
        report: &mut GcReport,
    ) -> Result<ManifestSnapshot, RunError> {
        let listed = self
            .control
            .wait(self.engine.store.list("vaults/"))
            .await?
            .map_err(GcError::from)?;
        let mut manifests = Vec::new();
        let mut blocks = BTreeMap::new();
        for object in listed {
            let key = object.key;
            if key == VAULT_INDEX_KEY {
                continue;
            }
            if let Some(vault_id) = parse_manifest_object_key(&key) {
                manifests.push((vault_id.to_owned(), key));
            } else {
                blocks.insert(key.clone(), GcBlock::UnknownKey(key));
            }
        }
        report.manifests = manifests.len();

        let mut readable = Vec::new();
        for (vault_id, key) in manifests {
            match self.read_manifest(&key, &vault_id).await? {
                ManifestRead::Readable(view, etag) => readable.push((view, etag)),
                ManifestRead::Blocked(block) => {
                    blocks.insert(key, block);
                }
            }
        }
        Ok(ManifestSnapshot { readable, blocks })
    }

    async fn read_manifest(&self, key: &str, vault_id: &str) -> Result<ManifestRead, RunError> {
        let transient = match self
            .control
            .wait(self.fetch_manifest(key, vault_id))
            .await?
        {
            Ok((view, etag)) => return Ok(ManifestRead::Readable(view, etag)),
            Err(
                ManifestError::Storage(
                    StorageError::NotFound
                    | StorageError::TransientNetwork(_)
                    | StorageError::Other(_),
                )
                | ManifestError::Io(_),
            ) => true,
            Err(ManifestError::Codec(_)) => false,
            Err(
                error @ (ManifestError::Storage(
                    StorageError::Unauthorized(_) | StorageError::PreconditionFailed,
                )
                | ManifestError::Join(_)),
            ) => {
                return Err(GcError::from(error).into());
            }
        };
        Ok(ManifestRead::Blocked(GcBlock::UnreadableManifest {
            vault_id: vault_id.to_owned(),
            transient,
        }))
    }

    async fn fetch_manifest(
        &self,
        key: &str,
        vault_id: &str,
    ) -> Result<(VaultManifestView, ETag), ManifestError> {
        let (meta, body) = self
            .engine
            .store
            .get_stream(key)
            .await
            .map_err(ManifestError::Storage)?;
        if meta.size > MAX_MANIFEST_BYTES {
            return Err(manifest_too_large());
        }
        let mut raw = Vec::new();
        let size = body
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut raw)
            .await
            .map_err(ManifestError::Io)?;
        if u64::try_from(size).unwrap_or(u64::MAX) > MAX_MANIFEST_BYTES {
            return Err(manifest_too_large());
        }
        let codec = Arc::clone(&self.engine.codec);
        let manifest = tokio::task::spawn_blocking(move || codec.decode(&raw))
            .await
            .map_err(ManifestError::Join)?
            .map_err(ManifestError::Codec)?;
        Ok((
            VaultManifestView {
                vault_id: vault_id.to_owned(),
                manifest,
            },
            meta.etag,
        ))
    }

    async fn prune_manifests(
        &self,
        mut readable: Vec<(VaultManifestView, ETag)>,
        blocks: &mut BTreeMap<String, GcBlock>,
        report: &mut GcReport,
    ) -> Result<(), RunError> {
        self.control.check_cancelled()?;
        readable.sort_by(|(left, _), (right, _)| left.vault_id.cmp(&right.vault_id));
        let (views, etags): (Vec<_>, Vec<_>) = readable.into_iter().unzip();
        let mut planned: BTreeMap<_, _> = self.plan_pruning(&views).into_iter().collect();
        for (view, etag) in views.into_iter().zip(etags) {
            self.control.check_cancelled()?;
            let vault_id = view.vault_id.clone();
            let Some(trash) = planned.remove(&vault_id) else {
                continue;
            };
            let key = manifest_object_key(&vault_id);
            match self.prune_manifest(&key, view, etag, trash).await? {
                PruneResult::Pruned(count) => report.pruned.push((vault_id, count)),
                PruneResult::Unchanged => (),
                PruneResult::Failed => report.prune_failed.push(vault_id),
                PruneResult::Blocked(block) => {
                    blocks.insert(key, block);
                }
            }
        }
        Ok(())
    }

    fn plan_pruning(&self, manifests: &[VaultManifestView]) -> Vec<(String, Vec<TrashEntry>)> {
        self.engine
            .gc_planner
            .plan_gc(GcPlanInput {
                all_vault_manifests: manifests,
                blobs: &[],
                remote_now_ms: self.time.remote_now_ms,
                retention_ms: self.options.retention_ms,
                grace_ms: self.options.grace_ms,
            })
            .pruned_trash_entries_per_vault
    }

    async fn prune_manifest(
        &self,
        key: &str,
        mut view: VaultManifestView,
        mut etag: ETag,
        mut trash: Vec<TrashEntry>,
    ) -> Result<PruneResult, RunError> {
        for _ in 0..MAX_PRUNE_ATTEMPTS {
            let removed = view.manifest.trash.len().saturating_sub(trash.len());
            if removed == 0 {
                return Ok(PruneResult::Unchanged);
            }
            view.manifest.trash = trash;
            view.manifest.updated_at_ms = self
                .time
                .remote_now_ms
                .max(view.manifest.updated_at_ms.saturating_add(1));
            view.manifest
                .writer_device
                .clone_from(&self.options.device_name);
            let (written, raw, size) = self
                .control
                .wait(self.engine.encode_manifest(view.manifest))
                .await?
                .map_err(GcError::from)?;
            let uncertain = match self
                .engine
                .store
                .put_stream(
                    key,
                    Box::pin(Cursor::new(raw)),
                    size,
                    WriteCondition::IfMatch(etag),
                )
                .await
            {
                Ok(_) => return Ok(PruneResult::Pruned(removed)),
                Err(error @ StorageError::Unauthorized(_)) => {
                    self.control.check_cancelled()?;
                    return Err(GcError::from(error).into());
                }
                Err(StorageError::PreconditionFailed) => false,
                Err(
                    StorageError::NotFound
                    | StorageError::TransientNetwork(_)
                    | StorageError::Other(_),
                ) => true,
            };
            match self.read_manifest(key, &view.vault_id).await? {
                ManifestRead::Readable(latest, latest_etag) => {
                    if uncertain && latest.manifest == written {
                        return Ok(PruneResult::Pruned(removed));
                    }
                    view = latest;
                    etag = latest_etag;
                }
                ManifestRead::Blocked(block) => return Ok(PruneResult::Blocked(block)),
            }

            let planned = self.plan_pruning(std::slice::from_ref(&view));
            let Some((_, remaining)) = planned.into_iter().find(|(id, _)| id == &view.vault_id)
            else {
                return Ok(PruneResult::Unchanged);
            };
            trash = remaining;
        }
        Ok(PruneResult::Failed)
    }
}

fn manifest_too_large() -> ManifestError {
    ManifestError::Codec(CodecError::ManifestTooLarge {
        limit: MAX_MANIFEST_BYTES,
    })
}

impl From<ManifestError> for GcError {
    fn from(error: ManifestError) -> Self {
        match error {
            ManifestError::Storage(error) => error.into(),
            ManifestError::Codec(error) => error.into(),
            ManifestError::Io(error) => error.into(),
            ManifestError::Join(error) => io::Error::other(error).into(),
        }
    }
}
