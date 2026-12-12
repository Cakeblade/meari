use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::stream::{self, StreamExt as _};
use meari_core::model::{TaggedHash, VaultManifestView, blob_object_key, parse_blob_object_key};
use meari_core::policy::BlobListing;
use meari_core::storage::HeadMeta;

use super::lease::HeldLease;
use super::{ClockReading, GcError, GcOutcome, GcReport, GcRun, GcStop, RunError};

pub(super) struct BlobCandidate {
    key: String,
    size: u64,
}

#[derive(Default)]
struct CheckedBatch {
    keys: Vec<String>,
    bytes: u64,
}

impl GcRun<'_> {
    pub(super) async fn plan_blob_deletion(
        &self,
        manifests: &[VaultManifestView],
        report: &mut GcReport,
    ) -> Result<Vec<BlobCandidate>, RunError> {
        let (blobs, sizes) = self.list_blobs().await?;
        report.blobs_listed = blobs.len();
        let plan = self.plan_gc(manifests, &blobs);
        let candidates: Vec<_> = plan
            .deletable_blobs
            .into_iter()
            .filter_map(|hash| {
                Some(BlobCandidate {
                    key: blob_object_key(&hash),
                    size: *sizes.get(&hash)?,
                })
            })
            .collect();
        report.deletable = candidates.len();
        report.deletable_bytes = candidates
            .iter()
            .fold(0, |total, candidate| total.saturating_add(candidate.size));
        Ok(candidates)
    }

    async fn list_blobs(&self) -> Result<(Vec<BlobListing>, BTreeMap<TaggedHash, u64>), RunError> {
        let listed = self
            .control
            .wait(self.collector.store.list("blobs/"))
            .await?
            .map_err(GcError::from)?;
        let mut blobs = Vec::new();
        let mut sizes = BTreeMap::new();
        for object in listed {
            if let Some(hash) = parse_blob_object_key(&object.key) {
                sizes.insert(hash.clone(), object.size);
                blobs.push(BlobListing {
                    hash,
                    last_modified_ms: object.last_modified_ms,
                });
            }
        }
        Ok((blobs, sizes))
    }

    pub(super) async fn delete_blobs(
        &self,
        lease: &HeldLease,
        candidates: &[BlobCandidate],
        report: &mut GcReport,
    ) -> Result<GcOutcome, RunError> {
        for batch in candidates.chunks(self.options.batch_size) {
            if let Some(reason) = self.delete_blob_batch(lease, batch, report).await? {
                return Ok(GcOutcome::Stopped(reason));
            }
            self.control.check_cancelled()?;
        }
        Ok(GcOutcome::Completed)
    }

    async fn delete_blob_batch(
        &self,
        lease: &HeldLease,
        candidates: &[BlobCandidate],
        report: &mut GcReport,
    ) -> Result<Option<GcStop>, RunError> {
        let start = ClockReading::read(self.control.clock.as_ref());
        if !self.still_holds_lease(lease).await? {
            return Ok(Some(GcStop::LeaseLost));
        }
        if self.lease_expiring(self.control.clock.monotonic()) {
            return Ok(Some(GcStop::LeaseExpiring));
        }

        let Some(checked) = self.check_blob_candidates(candidates, start).await? else {
            return Ok(Some(GcStop::BatchTooSlow));
        };
        self.control.check_cancelled()?;
        let now = ClockReading::read(self.control.clock.as_ref());
        let tolerance_ms = i128::from(self.options.clock_tolerance_ms);
        if self.time.local.drift_ms(now) > tolerance_ms || start.drift_ms(now) > tolerance_ms {
            return Ok(Some(GcStop::ClockJump));
        }
        if self.lease_expiring(now.monotonic) {
            return Ok(Some(GcStop::LeaseExpiring));
        }

        if !checked.keys.is_empty() {
            self.collector
                .store
                .delete_batch(&checked.keys)
                .await
                .map_err(GcError::from)?;
            report.deleted += checked.keys.len();
            report.deleted_bytes = report.deleted_bytes.saturating_add(checked.bytes);
        }
        Ok(None)
    }

    async fn check_blob_candidates(
        &self,
        candidates: &[BlobCandidate],
        start: ClockReading,
    ) -> Result<Option<CheckedBatch>, RunError> {
        // The checks own what they use. Futures that borrow the candidates cannot be proven
        // `Send` for every lifetime, and the daemon spawns GC runs (rust-lang/rust#102211).
        let store = Arc::clone(&self.collector.store);
        let (remote_now_ms, grace_ms) = (self.time.remote_now_ms, self.options.grace_ms);
        let keys: Vec<(usize, String)> = candidates
            .iter()
            .map(|candidate| candidate.key.clone())
            .enumerate()
            .collect();
        let mut checks = stream::iter(keys)
            .map(move |(index, key)| {
                let store = Arc::clone(&store);
                async move {
                    let meta = store.head(&key).await?;
                    Ok::<_, GcError>((index, past_grace(meta, remote_now_ms, grace_ms)))
                }
            })
            .buffer_unordered(self.options.head_concurrency);
        let mut eligible = Vec::new();
        while let Some(result) = self.control.wait(checks.next()).await? {
            let (index, old_enough) = result?;
            if start.elapsed_ms(self.control.clock.monotonic())
                > i128::from(self.options.batch_limit_ms)
            {
                return Ok(None);
            }
            if old_enough {
                eligible.push(index);
            }
        }

        eligible.sort_unstable();
        let mut checked = CheckedBatch::default();
        for candidate in eligible
            .into_iter()
            .filter_map(|index| candidates.get(index))
        {
            checked.keys.push(candidate.key.clone());
            checked.bytes = checked.bytes.saturating_add(candidate.size);
        }
        Ok(Some(checked))
    }
}

/// A blob still there, dated, and at least `grace_ms` old by the run's remote time.
fn past_grace(meta: Option<HeadMeta>, remote_now_ms: i64, grace_ms: i64) -> bool {
    meta.and_then(|meta| meta.last_modified_ms)
        .is_some_and(|modified_ms| {
            modified_ms > 0
                && i128::from(remote_now_ms) - i128::from(modified_ms) >= i128::from(grace_ms)
        })
}
