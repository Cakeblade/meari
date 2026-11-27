use std::io::{self, Cursor};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use meari_core::model::VaultManifest;
use meari_core::policy::SyncPlan;
use meari_core::storage::{CodecError, ETag, MAX_MANIFEST_BYTES, StorageError, WriteCondition};
use tokio::io::AsyncReadExt as _;

use crate::round;

use super::{EngineError, SyncEngine, SyncOptions};

pub(super) struct RemoteManifest {
    pub(super) manifest: VaultManifest,
    pub(super) etag: Option<ETag>,
}

impl RemoteManifest {
    fn missing() -> Self {
        Self {
            manifest: VaultManifest {
                updated_at_ms: 0,
                writer_device: String::new(),
                entries: Vec::new(),
                trash: Vec::new(),
            },
            etag: None,
        }
    }

    pub(super) fn write_condition(&self) -> WriteCondition {
        self.etag
            .clone()
            .map_or(WriteCondition::IfNotExists, WriteCondition::IfMatch)
    }
}

pub(super) enum CommitResult {
    Committed(ETag),
    Recheck {
        manifest: VaultManifest,
        error: StorageError,
    },
}

impl SyncEngine {
    pub(super) async fn read_manifest(&self, key: &str) -> Result<RemoteManifest, EngineError> {
        let (meta, body) = match self.store.get_stream(key).await {
            Ok(object) => object,
            Err(StorageError::NotFound) => return Ok(RemoteManifest::missing()),
            Err(error) => return Err(error.into()),
        };
        let mut raw = Vec::new();
        body.take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut raw)
            .await?;
        manifest_size(&raw)?;
        let codec = Arc::clone(&self.codec);
        let manifest = tokio::task::spawn_blocking(move || codec.decode(&raw))
            .await
            .map_err(io::Error::other)??;
        Ok(RemoteManifest {
            manifest,
            etag: Some(meta.etag),
        })
    }

    pub(super) async fn commit_manifest(
        &self,
        key: &str,
        manifest: VaultManifest,
        condition: WriteCondition,
    ) -> Result<CommitResult, EngineError> {
        let codec = Arc::clone(&self.codec);
        let (manifest, raw) = tokio::task::spawn_blocking(move || {
            let raw = codec.encode(&manifest)?;
            Ok::<_, CodecError>((manifest, raw))
        })
        .await
        .map_err(io::Error::other)??;
        let size = manifest_size(&raw)?;
        match self
            .store
            .put_stream(key, Box::pin(Cursor::new(raw)), size, condition)
            .await
        {
            Ok(etag) => Ok(CommitResult::Committed(etag)),
            Err(error @ StorageError::Unauthorized(_)) => Err(error.into()),
            Err(error) => Ok(CommitResult::Recheck { manifest, error }),
        }
    }
}

pub(super) fn build_manifest(
    remote: &RemoteManifest,
    plan: &SyncPlan,
    options: &SyncOptions,
) -> Result<VaultManifest, EngineError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let now_ms = i64::try_from(now.as_millis()).map_err(io::Error::other)?;
    Ok(round::next_manifest(
        &remote.manifest,
        plan,
        &options.device_name,
        now_ms,
    )?)
}

fn manifest_size(raw: &[u8]) -> Result<u64, EngineError> {
    let size = u64::try_from(raw.len()).map_err(io::Error::other)?;
    if size > MAX_MANIFEST_BYTES {
        return Err(CodecError::ManifestTooLarge {
            limit: MAX_MANIFEST_BYTES,
        }
        .into());
    }
    Ok(size)
}
