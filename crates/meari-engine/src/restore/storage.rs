use std::collections::BTreeSet;
use std::future::Future;
use std::io::Cursor;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::stream::{self, StreamExt as _, TryStreamExt as _};
use meari_core::index::{IndexError, RemoteIdentity};
use meari_core::model::{
    TaggedHash, TrashEntry, VaultManifest, blob_object_key, manifest_object_key,
};
use meari_core::names::{NameRules, check_name};
use meari_core::storage::{CodecError, ObjectStore, StorageError};
use tokio_util::sync::CancellationToken;

use crate::sync::SyncEngine;
use crate::sync::manifest::ManifestError;

use super::{
    RestoreError, RestoreItem, RestoreOptions, RestorePlan, RestoreReport, RestoreStatus,
    TrashListing, TrashRef, plan_restore, trash_identity,
};

const MAX_COMMIT_ATTEMPTS: u32 = 3;
const MAX_BLOB_CHECKS: usize = 8;

impl SyncEngine {
    /// Lists the remote trash with the newest deletions first.
    pub async fn list_trash(
        &self,
        vault_id: &str,
        remote: &RemoteIdentity,
    ) -> Result<TrashListing, RestoreError> {
        self.prepare_restore_vault(vault_id, remote).await?;
        let remote = self
            .read_remote_manifest(&manifest_object_key(vault_id))
            .await?;
        let mut entries = remote.manifest.trash;
        entries.sort_by(|left, right| {
            right
                .deleted_at_ms
                .cmp(&left.deleted_at_ms)
                .then_with(|| left.original_parent.cmp(&right.original_parent))
                .then_with(|| left.original_name.cmp(&right.original_name))
        });
        Ok(TrashListing {
            entries,
            etag: remote.etag,
        })
    }

    /// Restores a batch through a single conditional write to the remote manifest.
    pub async fn restore_from_trash(
        &self,
        vault_id: &str,
        options: &RestoreOptions,
        items: &[TrashRef],
        cancel: &CancellationToken,
    ) -> Result<RestoreReport, RestoreError> {
        check_name(&options.device_name, NameRules::Windows).map_err(|problem| {
            RestoreError::InvalidDeviceName {
                name: options.device_name.clone(),
                problem,
            }
        })?;
        self.prepare_restore_vault(vault_id, &options.remote)
            .await?;
        let manifest_key = manifest_object_key(vault_id);
        let report = self
            .restore_manifest(&manifest_key, &options.device_name, items, cancel)
            .await?;
        log_report(vault_id, &report);
        Ok(report)
    }

    async fn prepare_restore_vault(
        &self,
        vault_id: &str,
        remote: &RemoteIdentity,
    ) -> Result<(), RestoreError> {
        let vault = self
            .lookup_vault(vault_id)
            .await
            .map_err(|_| IndexError::Backend("vault lookup worker failed".to_owned()))??
            .ok_or_else(|| RestoreError::VaultNotFound(vault_id.to_owned()))?;
        if &vault.remote != remote {
            return Err(RestoreError::RemoteMismatch {
                registered: vault.remote,
                configured: remote.clone(),
            });
        }
        Ok(())
    }

    async fn restore_manifest(
        &self,
        manifest_key: &str,
        device_name: &str,
        targets: &[TrashRef],
        cancel: &CancellationToken,
    ) -> Result<RestoreReport, RestoreError> {
        let mut remote =
            wait_before_commit(cancel, self.read_remote_manifest(manifest_key)).await?;
        let mut blobs = BlobChecks::default();
        let mut attempts: Vec<(VaultManifest, Vec<RestoreItem>)> = Vec::new();

        for attempt in 0..=MAX_COMMIT_ATTEMPTS {
            wait_before_commit(
                cancel,
                blobs.check(self.store.as_ref(), &remote.manifest.trash, targets),
            )
            .await?;
            let RestorePlan { manifest, items } = plan_restore(
                &remote.manifest,
                targets,
                &blobs.missing,
                self.conflict_namer.as_ref(),
                device_name,
                now_ms(),
            );
            check_cancelled(cancel)?;
            let Some(manifest) = manifest else {
                return Ok(RestoreReport {
                    items,
                    final_etag: None,
                });
            };
            if attempt == MAX_COMMIT_ATTEMPTS {
                break;
            }

            let (manifest, raw, size) =
                wait_before_commit(cancel, self.encode_manifest(manifest)).await?;
            let condition = remote.write_condition();
            check_cancelled(cancel)?;
            let error = match self
                .store
                .put_stream(manifest_key, Box::pin(Cursor::new(raw)), size, condition)
                .await
            {
                Ok(etag) => {
                    return Ok(RestoreReport {
                        items,
                        final_etag: Some(etag),
                    });
                }
                Err(error) => error,
            };
            attempts.push((manifest, items));

            match error {
                StorageError::PreconditionFailed => {
                    remote =
                        wait_before_commit(cancel, self.read_remote_manifest(manifest_key)).await?;
                }
                StorageError::Unauthorized(_) => {
                    check_cancelled(cancel)?;
                    return Err(error.into());
                }
                StorageError::NotFound
                | StorageError::TransientNetwork(_)
                | StorageError::Other(_) => {
                    // Once the outcome is uncertain, finish the read even during cancellation.
                    let latest = match self.read_remote_manifest(manifest_key).await {
                        Ok(latest) => latest,
                        Err(read_error @ (ManifestError::Storage(_) | ManifestError::Io(_))) => {
                            return Err(read_error.into());
                        }
                        Err(ManifestError::Codec(_) | ManifestError::Join(_)) => {
                            return Err(error.into());
                        }
                    };
                    if latest.etag.is_some()
                        && let Some((_, items)) = attempts
                            .iter()
                            .find(|(manifest, _)| manifest == &latest.manifest)
                    {
                        return Ok(RestoreReport {
                            items: items.clone(),
                            final_etag: latest.etag,
                        });
                    }
                    check_cancelled(cancel)?;
                    if latest.etag == remote.etag {
                        return Err(error.into());
                    }
                    remote = latest;
                }
            }
        }
        Err(RestoreError::CommitContention {
            attempts: MAX_COMMIT_ATTEMPTS,
        })
    }
}

#[derive(Default)]
struct BlobChecks {
    present: BTreeSet<TaggedHash>,
    missing: BTreeSet<TaggedHash>,
}

impl BlobChecks {
    async fn check(
        &mut self,
        store: &dyn ObjectStore,
        trash: &[TrashEntry],
        targets: &[TrashRef],
    ) -> Result<(), StorageError> {
        let targets: BTreeSet<_> = targets.iter().map(TrashRef::identity).collect();
        let pending: BTreeSet<_> = trash
            .iter()
            .filter(|entry| targets.contains(&trash_identity(entry)))
            .map(|entry| &entry.blob_hash)
            .filter(|hash| !self.present.contains(*hash) && !self.missing.contains(*hash))
            .cloned()
            .collect();
        let mut checks = stream::iter(pending)
            .map(|hash| async move {
                let present = match store.head(&blob_object_key(&hash)).await {
                    Ok(meta) => meta.is_some(),
                    Err(StorageError::NotFound) => false,
                    Err(error) => return Err(error),
                };
                Ok((hash, present))
            })
            .buffer_unordered(MAX_BLOB_CHECKS);
        while let Some((hash, exists)) = checks.try_next().await? {
            if exists {
                self.present.insert(hash);
            } else {
                self.missing.insert(hash);
            }
        }
        Ok(())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

async fn wait_before_commit<T, E>(
    cancel: &CancellationToken,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, RestoreError>
where
    RestoreError: From<E>,
{
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(RestoreError::Cancelled),
        result = work => result,
    };
    check_cancelled(cancel)?;
    Ok(result?)
}

fn check_cancelled(cancel: &CancellationToken) -> Result<(), RestoreError> {
    if cancel.is_cancelled() {
        return Err(RestoreError::Cancelled);
    }
    Ok(())
}

impl From<ManifestError> for RestoreError {
    fn from(error: ManifestError) -> Self {
        match error {
            ManifestError::Storage(error) => error.into(),
            ManifestError::Codec(error) => error.into(),
            ManifestError::Io(error) => {
                StorageError::TransientNetwork(format!("manifest body read failed: {error}")).into()
            }
            ManifestError::Join(error) => {
                CodecError::Serialization(format!("manifest codec worker failed: {error}")).into()
            }
        }
    }
}

fn log_report(vault_id: &str, report: &RestoreReport) {
    let mut restored = 0;
    let mut already_present = 0;
    let mut not_found = 0;
    let mut path_blocked = 0;
    let mut blob_missing = 0;
    for item in &report.items {
        let key = match &item.status {
            RestoreStatus::Restored { key } => {
                restored += 1;
                Some(key)
            }
            RestoreStatus::AlreadyPresent { key } => {
                already_present += 1;
                Some(key)
            }
            RestoreStatus::NotFound => {
                not_found += 1;
                None
            }
            RestoreStatus::PathBlocked { key } => {
                path_blocked += 1;
                Some(key)
            }
            RestoreStatus::BlobMissing => {
                blob_missing += 1;
                None
            }
        };
        if let Some(key) = key {
            tracing::debug!(vault_id, key = %key.to_rel_path(), "trash restore item");
        }
    }
    tracing::info!(
        vault_id,
        restored,
        already_present,
        not_found,
        path_blocked,
        blob_missing,
        "trash restore completed"
    );
}
