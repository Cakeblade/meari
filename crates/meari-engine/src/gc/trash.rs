use std::io::Cursor;

use meari_core::model::{VaultManifest, manifest_object_key};
use meari_core::storage::{ETag, StorageError, WriteCondition};

use crate::sync::manifest::{ManifestError, encode_manifest};

use super::manifests::{MAX_MANIFEST_COMMIT_ATTEMPTS, commit_confirmed, stamp_manifest};
use super::{Collector, EmptyTrashOutcome, GcControl, GcError, RunError, validate_device_name};

impl Collector {
    /// Clears one vault's trash with a conditional manifest commit.
    pub async fn empty_trash(
        &self,
        device_name: &str,
        vault_id: &str,
        control: &GcControl,
    ) -> Result<EmptyTrashOutcome, GcError> {
        validate_device_name(device_name)?;
        match self.empty_vault_trash(device_name, vault_id, control).await {
            Ok(removed) => Ok(EmptyTrashOutcome::Emptied { removed }),
            Err(RunError::Cancelled) => Ok(EmptyTrashOutcome::Cancelled),
            Err(RunError::Failed(error)) => Err(error),
        }
    }

    async fn empty_vault_trash(
        &self,
        device_name: &str,
        vault_id: &str,
        control: &GcControl,
    ) -> Result<usize, RunError> {
        let remote_now_ms = self.probe_gc_time(device_name, control).await?;
        let key = manifest_object_key(vault_id);
        let mut current = control.wait(self.read_trash_manifest(&key)).await??;
        for attempt in 1..=MAX_MANIFEST_COMMIT_ATTEMPTS {
            let Some((mut manifest, etag)) = current else {
                return Ok(0);
            };
            let removed = manifest.trash.len();
            if removed == 0 {
                return Ok(0);
            }
            control.check_cancelled()?;
            manifest.trash = Vec::new();
            stamp_manifest(&mut manifest, remote_now_ms, device_name);
            let (written, raw, size) = control
                .wait(encode_manifest(&self.codec, manifest))
                .await?
                .map_err(GcError::from)?;
            current = match self
                .store
                .put_stream(
                    &key,
                    Box::pin(Cursor::new(raw)),
                    size,
                    WriteCondition::IfMatch(etag.clone()),
                )
                .await
            {
                Ok(_) => return Ok(removed),
                Err(error @ StorageError::Unauthorized(_)) => {
                    return Err(GcError::from(error).into());
                }
                Err(StorageError::PreconditionFailed) => {
                    if attempt == MAX_MANIFEST_COMMIT_ATTEMPTS {
                        break;
                    }
                    control.wait(self.read_trash_manifest(&key)).await??
                }
                Err(
                    error @ (StorageError::NotFound
                    | StorageError::TransientNetwork(_)
                    | StorageError::Other(_)),
                ) => {
                    // Resolve the write even if cancellation arrived during the commit.
                    let Some((latest, latest_etag)) = self.read_trash_manifest(&key).await? else {
                        return Ok(0);
                    };
                    if commit_confirmed(&written, &etag, &latest, &latest_etag, error)? {
                        return Ok(removed);
                    }
                    Some((latest, latest_etag))
                }
            };
        }
        Err(GcError::from(StorageError::PreconditionFailed).into())
    }

    async fn read_trash_manifest(
        &self,
        key: &str,
    ) -> Result<Option<(VaultManifest, ETag)>, GcError> {
        match self.fetch_manifest(key).await {
            Ok(manifest) => Ok(Some(manifest)),
            Err(ManifestError::Storage(StorageError::NotFound)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}
