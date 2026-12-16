use std::io::{self, Cursor};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use meari_core::model::{EntryRecord, NodeSnapshot, VaultManifest};
use meari_core::policy::SyncPlan;
use meari_core::storage::{
    CodecError, ETag, MAX_MANIFEST_BYTES, ManifestCodec, StorageError, WriteCondition,
};
use tokio::io::AsyncReadExt as _;
use tokio::task::JoinError;

use crate::round;

use super::plan::{Draft, PlannedRound, RoundInput, snapshot_key};
use super::{EngineError, SyncEngine, SyncOptions, SyncReport, TrashUsage};

const MAX_COMMIT_ATTEMPTS: u32 = 3;
const MAX_CLOCK_DRIFT: Duration = Duration::from_secs(30);
const MAX_UPLOAD_COMMIT_AGE: Duration = Duration::from_secs(3_600);

pub(super) enum PreparedRound {
    NeedsApproval(SyncReport),
    Ready {
        planned: PlannedRound,
        etag: Option<ETag>,
        trash: TrashUsage,
    },
}

pub(crate) struct RemoteManifest {
    pub(crate) manifest: VaultManifest,
    pub(crate) etag: Option<ETag>,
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

    pub(crate) fn write_condition(&self) -> WriteCondition {
        self.etag
            .clone()
            .map_or(WriteCondition::IfNotExists, WriteCondition::IfMatch)
    }
}

pub(crate) enum ManifestError {
    Storage(StorageError),
    Codec(CodecError),
    Io(io::Error),
    Join(JoinError),
}

impl From<ManifestError> for EngineError {
    fn from(error: ManifestError) -> Self {
        match error {
            ManifestError::Storage(error) => error.into(),
            ManifestError::Codec(error) => error.into(),
            ManifestError::Io(error) => error.into(),
            ManifestError::Join(error) => io::Error::other(error).into(),
        }
    }
}

impl SyncEngine {
    pub(super) async fn prepare_round(
        &self,
        input: &mut RoundInput<'_>,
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
                    trash: TrashUsage::measure(&remote.manifest.trash),
                });
            }
            if attempt_count == MAX_COMMIT_ATTEMPTS {
                break;
            }
            let (manifest, commit_result) = self
                .try_commit_round(input, manifest_key, &remote, &planned.plan)
                .await?;
            let error = match commit_result {
                Ok(etag) => {
                    return Ok(PreparedRound::Ready {
                        planned,
                        etag: Some(etag),
                        trash: TrashUsage::measure(&manifest.trash),
                    });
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
                    trash: TrashUsage::measure(&latest.manifest.trash),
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

    async fn try_commit_round(
        &self,
        input: &RoundInput<'_>,
        manifest_key: &str,
        remote: &RemoteManifest,
        plan: &SyncPlan,
    ) -> Result<(VaultManifest, Result<ETag, StorageError>), EngineError> {
        let control = input.control;
        let vault_id = input.vault_id;
        let (wall_start, mono_start) = (SystemTime::now(), tokio::time::Instant::now());
        // Upload all new blobs before committing the manifest so readers never see dangling hashes.
        control
            .wait_before_commit(
                vault_id,
                "uploading blobs",
                self.upload_blobs(
                    vault_id,
                    input.root,
                    plan,
                    &remote.manifest,
                    &control.transfers,
                ),
            )
            .await?;
        let manifest = build_manifest(remote, plan, input.options)?;
        let (manifest, raw, size) = control
            .wait_before_commit(vault_id, "encoding manifest", async {
                Ok(self.encode_manifest(manifest).await?)
            })
            .await?;
        let condition = remote.write_condition();
        control.check_cancelled(vault_id, "before manifest commit")?;
        // Reject commits if the upload spanned a sleep/clock jump or exceeded the GC grace window.
        if let Some(reason) = upload_stale(
            wall_start,
            mono_start,
            SystemTime::now(),
            tokio::time::Instant::now(),
        ) {
            tracing::warn!(vault_id, reason = %reason, "aborting manifest commit after stale upload");
            return Err(EngineError::Storage(StorageError::TransientNetwork(reason)));
        }
        match self
            .store
            .put_stream(manifest_key, Box::pin(Cursor::new(raw)), size, condition)
            .await
        {
            Ok(etag) => Ok((manifest, Ok(etag))),
            Err(error @ StorageError::Unauthorized(_)) => {
                control.check_cancelled(vault_id, "committing manifest")?;
                Err(error.into())
            }
            Err(error) => Ok((manifest, Err(error))),
        }
    }

    pub(super) async fn read_manifest(&self, key: &str) -> Result<RemoteManifest, EngineError> {
        Ok(self.read_remote_manifest(key).await?)
    }

    pub(crate) async fn read_remote_manifest(
        &self,
        key: &str,
    ) -> Result<RemoteManifest, ManifestError> {
        let (meta, body) = match self.store.get_stream(key).await {
            Ok(object) => object,
            Err(StorageError::NotFound) => return Ok(RemoteManifest::missing()),
            Err(error) => return Err(ManifestError::Storage(error)),
        };
        let mut raw = Vec::new();
        body.take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut raw)
            .await
            .map_err(ManifestError::Io)?;
        manifest_size(&raw)?;
        let codec = Arc::clone(&self.codec);
        let manifest = tokio::task::spawn_blocking(move || codec.decode(&raw))
            .await
            .map_err(ManifestError::Join)?
            .map_err(ManifestError::Codec)?;
        Ok(RemoteManifest {
            manifest,
            etag: Some(meta.etag),
        })
    }

    pub(crate) async fn encode_manifest(
        &self,
        manifest: VaultManifest,
    ) -> Result<(VaultManifest, Vec<u8>, u64), ManifestError> {
        encode_manifest(&self.codec, manifest).await
    }
}

pub(crate) async fn encode_manifest(
    codec: &Arc<dyn ManifestCodec>,
    manifest: VaultManifest,
) -> Result<(VaultManifest, Vec<u8>, u64), ManifestError> {
    let codec = Arc::clone(codec);
    let (manifest, raw) = tokio::task::spawn_blocking(move || {
        let raw = codec.encode(&manifest)?;
        Ok::<_, CodecError>((manifest, raw))
    })
    .await
    .map_err(ManifestError::Join)?
    .map_err(ManifestError::Codec)?;
    let size = manifest_size(&raw)?;
    Ok((manifest, raw, size))
}

pub(super) fn into_base_snapshots(records: Vec<EntryRecord>) -> Vec<NodeSnapshot> {
    // Move the agreed hashes and names so the index rows can be freed before planning (M3-h).
    let mut snapshots: Vec<_> = records
        .into_iter()
        .map(|record| NodeSnapshot {
            parent_dir: record.parent_dir,
            name: record.name,
            is_dir: record.is_dir,
            content_hash: record.base_hash,
            size: record.size,
            mtime_ns: record.mtime_ns,
        })
        .collect();
    snapshots.sort_by(|left, right| snapshot_key(left).cmp(&snapshot_key(right)));
    snapshots
}

fn upload_stale(
    wall_start: SystemTime,
    mono_start: tokio::time::Instant,
    wall_now: SystemTime,
    mono_now: tokio::time::Instant,
) -> Option<String> {
    let mono_elapsed = mono_now.saturating_duration_since(mono_start);
    if mono_elapsed > MAX_UPLOAD_COMMIT_AGE {
        return Some(format!(
            "upload took {}s (commit window {}s)",
            mono_elapsed.as_secs(),
            MAX_UPLOAD_COMMIT_AGE.as_secs()
        ));
    }
    match wall_now.duration_since(wall_start) {
        Ok(wall_elapsed) => {
            if wall_elapsed > MAX_UPLOAD_COMMIT_AGE {
                return Some(format!(
                    "upload wall time {}s exceeded commit window {}s",
                    wall_elapsed.as_secs(),
                    MAX_UPLOAD_COMMIT_AGE.as_secs()
                ));
            }
            let drift = wall_elapsed.abs_diff(mono_elapsed);
            if drift > MAX_CLOCK_DRIFT {
                return Some(format!(
                    "system clock shifted by {}s during upload (wall {}s vs mono {}s)",
                    drift.as_secs(),
                    wall_elapsed.as_secs(),
                    mono_elapsed.as_secs()
                ));
            }
            None
        }
        Err(error) => {
            let backward = error.duration();
            let drift = mono_elapsed.saturating_add(backward);
            if backward > MAX_CLOCK_DRIFT || drift > MAX_CLOCK_DRIFT {
                return Some(format!(
                    "system clock moved backward by {}s during upload (mono {}s)",
                    backward.as_secs(),
                    mono_elapsed.as_secs()
                ));
            }
            None
        }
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

fn manifest_size(raw: &[u8]) -> Result<u64, ManifestError> {
    let size =
        u64::try_from(raw.len()).map_err(|error| ManifestError::Io(io::Error::other(error)))?;
    if size > MAX_MANIFEST_BYTES {
        return Err(ManifestError::Codec(CodecError::ManifestTooLarge {
            limit: MAX_MANIFEST_BYTES,
        }));
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use meari_core::model::{SyncStatus, TaggedHash};

    use super::*;

    #[test]
    fn moving_base_rows_matches_the_borrowed_projection() {
        let records = vec![
            file("lib", "z.txt", 1),
            file("", "notes.txt", 2),
            EntryRecord {
                parent_dir: String::new(),
                name: "lib".to_owned(),
                is_dir: true,
                base_hash: None,
                local_hash: None,
                size: 0,
                mtime_ns: 0,
                status: SyncStatus::Synced,
            },
            file("lib", "a.txt", 3),
        ];
        let expected = round::base_snapshots(&records);
        assert_eq!(
            expected.iter().map(snapshot_key).collect::<Vec<_>>(),
            [
                ("", "lib"),
                ("", "notes.txt"),
                ("lib", "a.txt"),
                ("lib", "z.txt")
            ]
        );
        assert_eq!(into_base_snapshots(records), expected);
    }

    fn file(parent: &str, name: &str, byte: u8) -> EntryRecord {
        EntryRecord {
            parent_dir: parent.to_owned(),
            name: name.to_owned(),
            is_dir: false,
            base_hash: Some(TaggedHash::new(1, vec![byte; 32])),
            local_hash: Some(TaggedHash::new(1, vec![0; 32])),
            size: u64::from(byte),
            mtime_ns: i64::from(byte),
            status: SyncStatus::Dirty,
        }
    }

    #[test]
    fn upload_stale_accepts_normal_and_boundary_durations() {
        let wall_start = UNIX_EPOCH + Duration::from_secs(10_000);
        let mono_start = tokio::time::Instant::now();

        assert_eq!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start + Duration::from_secs(10),
                mono_start + Duration::from_secs(10),
            ),
            None
        );
        assert_eq!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start + Duration::from_secs(30),
                mono_start,
            ),
            None
        );
        assert_eq!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start + MAX_UPLOAD_COMMIT_AGE,
                mono_start + MAX_UPLOAD_COMMIT_AGE,
            ),
            None
        );
        assert_eq!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start - Duration::from_secs(30),
                mono_start,
            ),
            None
        );
    }

    #[test]
    fn upload_stale_rejects_sleep_jump_backward_clock_and_age_limit() {
        let wall_start = UNIX_EPOCH + Duration::from_secs(10_000);
        let mono_start = tokio::time::Instant::now();

        // Sleep jump: wall clock advances +45s while monotonic clock advances +1s.
        assert!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start + Duration::from_secs(45),
                mono_start + Duration::from_secs(1),
            )
            .is_some()
        );
        // Wall clock jumps backward >30s.
        assert!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start - Duration::from_secs(31),
                mono_start,
            )
            .is_some()
        );
        // Smaller backward step combined with monotonic progress exceeds 30s drift.
        assert!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start - Duration::from_secs(10),
                mono_start + Duration::from_secs(21),
            )
            .is_some()
        );
        // Monotonic elapsed exceeds 1 hour.
        assert!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start + MAX_UPLOAD_COMMIT_AGE + Duration::from_secs(1),
                mono_start + MAX_UPLOAD_COMMIT_AGE + Duration::from_secs(1),
            )
            .is_some()
        );
        // Monotonic elapsed alone exceeds 1 hour.
        assert!(
            upload_stale(
                wall_start,
                mono_start,
                wall_start,
                mono_start + MAX_UPLOAD_COMMIT_AGE + Duration::from_secs(1),
            )
            .is_some()
        );
    }
}
