use std::io::{self, Cursor};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use meari_core::model::VaultManifest;
use meari_core::policy::SyncPlan;
use meari_core::storage::{CodecError, ETag, MAX_MANIFEST_BYTES, StorageError, WriteCondition};
use tokio::io::AsyncReadExt as _;

use crate::round;

use super::plan::{Draft, PlannedRound, RoundInput};
use super::{EngineError, SyncEngine, SyncOptions, SyncReport};

const MAX_COMMIT_ATTEMPTS: u32 = 3;

pub(super) enum PreparedRound {
    NeedsApproval(SyncReport),
    Ready {
        planned: PlannedRound,
        etag: Option<ETag>,
    },
}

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

    fn write_condition(&self) -> WriteCondition {
        self.etag
            .clone()
            .map_or(WriteCondition::IfNotExists, WriteCondition::IfMatch)
    }
}

impl SyncEngine {
    pub(super) async fn prepare_round(
        &self,
        input: &RoundInput<'_>,
        manifest_key: &str,
        mut remote: RemoteManifest,
    ) -> Result<PreparedRound, EngineError> {
        let mut attempts = Vec::new();
        let control = input.control;
        let vault_id = input.vault_id;
        for attempt_count in 0..=MAX_COMMIT_ATTEMPTS {
            control.check_cancelled(vault_id, "planning")?;
            let draft = self.plan_round(input, &remote);
            control.check_cancelled(vault_id, "planning")?;
            let planned = match draft {
                Draft::NeedsApproval(report) => {
                    tracing::info!(vault_id, "sync approval required");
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
                break;
            }
            control
                .wait_before_commit(
                    vault_id,
                    "uploading blobs",
                    self.upload_blobs(vault_id, input.root, &planned.plan, &control.transfers),
                )
                .await?;
            let manifest = build_manifest(&remote, &planned.plan, input.options)?;
            let (manifest, raw, size) = control
                .wait_before_commit(
                    vault_id,
                    "encoding manifest",
                    self.encode_manifest(manifest),
                )
                .await?;
            let condition = remote.write_condition();
            control.check_cancelled(vault_id, "before manifest commit")?;
            let error = match self
                .store
                .put_stream(manifest_key, Box::pin(Cursor::new(raw)), size, condition)
                .await
            {
                Ok(etag) => {
                    return Ok(PreparedRound::Ready {
                        planned,
                        etag: Some(etag),
                    });
                }
                Err(error @ StorageError::Unauthorized(_)) => {
                    control.check_cancelled(vault_id, "committing manifest")?;
                    return Err(error.into());
                }
                Err(error) => error,
            };

            tracing::debug!(
                vault_id,
                key = manifest_key,
                attempt = attempt_count + 1,
                "rechecking manifest after commit error"
            );
            attempts.push((manifest, planned));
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
            control.check_cancelled(vault_id, "rechecking manifest commit")?;
            if latest.etag == remote.etag && !matches!(error, StorageError::PreconditionFailed) {
                return Err(error.into());
            }
            remote = latest;
        }
        Err(EngineError::CommitContention {
            attempts: MAX_COMMIT_ATTEMPTS,
        })
    }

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

    async fn encode_manifest(
        &self,
        manifest: VaultManifest,
    ) -> Result<(VaultManifest, Vec<u8>, u64), EngineError> {
        let codec = Arc::clone(&self.codec);
        let (manifest, raw) = tokio::task::spawn_blocking(move || {
            let raw = codec.encode(&manifest)?;
            Ok::<_, CodecError>((manifest, raw))
        })
        .await
        .map_err(io::Error::other)??;
        let size = manifest_size(&raw)?;
        Ok((manifest, raw, size))
    }
}

fn build_manifest(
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
