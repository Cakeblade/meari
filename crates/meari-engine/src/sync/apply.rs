use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use futures_util::stream::StreamExt as _;
use meari_core::model::{EntryKey, NodeSnapshot, blob_object_key};
use meari_core::policy::SyncPlan;
use tokio_util::sync::CancellationToken;

use crate::local::apply::{self, ApplyError, Download, Expected, Outcome, Placement, WriteOutcome};
use crate::round::{Applied, ConflictResult, LocalResult, RoundError, SkipReason};

use super::plan::{PlannedRound, snapshot_key};
use super::report::Skipped;
use super::transfer::{TransferKind, TransferPermits};
use super::{RoundControl, SyncEngine, transfer};

impl SyncEngine {
    pub(super) async fn apply_local(
        &self,
        root: &Path,
        control: &RoundControl,
        local: LocalEntries,
        planned: &mut PlannedRound,
    ) -> Applied {
        let mut stage = LocalApply {
            engine: self,
            root,
            local,
            applied: Applied::default(),
            blocked: BTreeSet::new(),
        };
        let plan = &planned.plan;
        stage.delete_entries(plan).await;
        stage.rename_conflicts(plan).await;
        stage.create_directories(plan, &planned.ancestor_dirs).await;
        stage
            .download_files(plan, control, &mut planned.skipped)
            .await;
        stage.applied
    }
}

pub(super) struct LocalEntries(BTreeMap<EntryKey, LocalEntry>);

impl LocalEntries {
    pub(super) fn for_plan(entries: Vec<NodeSnapshot>, plan: &SyncPlan) -> Self {
        // Keep only the keys and metadata needed for local apply during transfers (M3-h).
        let keys: BTreeSet<_> = plan
            .local_deletes
            .iter()
            .map(|key| (key.parent_dir.as_str(), key.name.as_str()))
            .chain(
                plan.conflicts
                    .iter()
                    .map(|op| snapshot_key(&op.local_entry)),
            )
            .chain(
                plan.downloads
                    .iter()
                    .map(|op| &op.entry)
                    .chain(plan.conflicts.iter().map(|op| &op.remote_entry))
                    .filter(|entry| !entry.is_dir)
                    .map(snapshot_key),
            )
            .collect();
        if keys.is_empty() {
            return Self(BTreeMap::new());
        }
        Self(
            entries
                .into_iter()
                .filter(|entry| keys.contains(&snapshot_key(entry)))
                .map(|entry| {
                    let local = if entry.is_dir {
                        LocalEntry::Directory
                    } else {
                        LocalEntry::File(expected(&entry))
                    };
                    (EntryKey::new(entry.parent_dir, entry.name), local)
                })
                .collect(),
        )
    }
}

enum LocalEntry {
    Directory,
    File(Expected),
}

struct LocalApply<'a> {
    engine: &'a SyncEngine,
    root: &'a Path,
    local: LocalEntries,
    applied: Applied,
    blocked: BTreeSet<String>,
}

struct FileDownload<'a> {
    entry: &'a NodeSnapshot,
    key: EntryKey,
    conflict: bool,
    placement: Option<Placement>,
}

enum DownloadStart<'a> {
    Ready(Placement, TransferPermits<'a>),
    Skipped(Option<LocalResult>),
}

impl LocalApply<'_> {
    async fn delete_entries(&mut self, plan: &SyncPlan) {
        let mut keys: Vec<_> = plan.local_deletes.iter().collect();
        keys.sort_unstable_by_key(|key| {
            (Reverse(key.parent_dir.split_terminator('/').count()), *key)
        });
        for key in keys {
            let result = self.delete_entry(key).await;
            self.block_on_failure(key, &result);
            self.applied.local_deletes.insert(key.clone(), result);
        }
    }

    async fn delete_entry(&self, key: &EntryKey) -> LocalResult {
        let Some(entry) = self.local.0.get(key) else {
            return LocalResult::Changed;
        };
        let result = match entry {
            LocalEntry::Directory => apply::remove_dir_if_empty(self.root, key).await,
            LocalEntry::File(expected) => apply::delete_file(self.root, key, *expected).await,
        };
        apply_result(result)
    }

    async fn rename_conflicts(&mut self, plan: &SyncPlan) {
        for op in &plan.conflicts {
            let key = op.local_entry.key();
            let rename = if self.blocks_creation(&key) {
                LocalResult::Changed
            } else {
                apply_result(
                    apply::rename_to_copy(
                        self.root,
                        &key,
                        &op.conflict_copy_name,
                        expected(&op.local_entry),
                    )
                    .await,
                )
            };
            self.block_on_failure(&key, &rename);
            self.applied.conflicts.insert(
                op.remote_entry.key(),
                ConflictResult {
                    rename,
                    download: LocalResult::Changed,
                },
            );
        }
    }

    async fn create_directories(&mut self, plan: &SyncPlan, ancestor_dirs: &[NodeSnapshot]) {
        let mut dirs: Vec<_> = plan
            .downloads
            .iter()
            .map(|op| (&op.entry, false))
            .chain(plan.conflicts.iter().map(|op| (&op.remote_entry, true)))
            .chain(ancestor_dirs.iter().map(|entry| (entry, false)))
            .filter(|(entry, _)| entry.is_dir)
            .map(|(entry, conflict)| (entry.key(), conflict))
            .collect();
        dirs.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        for (key, conflict) in dirs {
            let result = if self.blocks_creation(&key) {
                LocalResult::Changed
            } else {
                apply_result(apply::create_dir(self.root, &key).await)
            };
            self.block_on_failure(&key, &result);
            self.record_download(key, conflict, result);
        }
    }

    async fn download_files(
        &mut self,
        plan: &SyncPlan,
        control: &RoundControl,
        skipped: &mut Skipped,
    ) {
        let jobs = self.prepare_downloads(plan);
        let queues = transfer::split_transfers(jobs, |job| job.entry.size).map(Vec::into_iter);
        let downloads = transfer::run_transfers(
            queues,
            |job| async move {
                let start = acquire_download(control, &job).await;
                (job, start)
            },
            |(job, start)| self.run_download(job, start, control),
        );
        let results: BTreeMap<_, _> = downloads.collect().await;
        for (key, (conflict, result)) in results {
            if let Some(result) = result {
                self.record_download(key, conflict, result);
            } else {
                skipped.insert(key, SkipReason::Cancelled);
            }
        }
    }

    fn prepare_downloads<'a>(&self, plan: &'a SyncPlan) -> Vec<FileDownload<'a>> {
        let mut jobs: Vec<_> = plan
            .downloads
            .iter()
            .map(|op| (&op.entry, false))
            .chain(plan.conflicts.iter().map(|op| (&op.remote_entry, true)))
            .filter(|(entry, _)| !entry.is_dir)
            .map(|(entry, conflict)| {
                let key = entry.key();
                let placement = (!self.blocks_creation(&key)).then(|| self.placement(&key));
                FileDownload {
                    entry,
                    key,
                    conflict,
                    placement,
                }
            })
            .collect();
        jobs.sort_unstable_by(|left, right| left.key.cmp(&right.key));
        jobs
    }

    fn placement(&self, key: &EntryKey) -> Placement {
        if self.applied.local_deletes.get(key) == Some(&LocalResult::Done)
            || self
                .applied
                .conflicts
                .get(key)
                .is_some_and(|result| result.rename == LocalResult::Done)
        {
            return Placement::New;
        }
        match self.local.0.get(key) {
            Some(LocalEntry::File(expected)) => Placement::Replace(*expected),
            Some(LocalEntry::Directory) | None => Placement::New,
        }
    }

    async fn run_download(
        &self,
        job: FileDownload<'_>,
        start: DownloadStart<'_>,
        control: &RoundControl,
    ) -> (EntryKey, (bool, Option<LocalResult>)) {
        let result = match start {
            DownloadStart::Ready(placement, _permits) => {
                if control.cancel.is_cancelled() {
                    None
                } else {
                    self.download_file(job.entry, &job.key, placement, &control.cancel)
                        .await
                }
            }
            DownloadStart::Skipped(result) => result,
        };
        (job.key, (job.conflict, result))
    }

    async fn download_file(
        &self,
        entry: &NodeSnapshot,
        key: &EntryKey,
        placement: Placement,
        cancel: &CancellationToken,
    ) -> Option<LocalResult> {
        let Some(hash) = &entry.content_hash else {
            return Some(LocalResult::Failed(
                RoundError::MissingHash(key.clone()).to_string(),
            ));
        };
        let object_key = blob_object_key(hash);
        let object = tokio::select! {
            biased;
            () = cancel.cancelled() => return None,
            result = self.engine.store.get_stream(&object_key) => result,
        };
        let (_, body) = match object {
            Ok(object) => object,
            Err(error) => return Some(LocalResult::Failed(error.to_string())),
        };
        let result = apply::write_file_cancellable(
            self.root,
            Download {
                key,
                body,
                expected_hash: hash,
                remote_mtime_ns: entry.mtime_ns,
                placement,
            },
            self.engine.hasher.as_ref(),
            cancel,
        )
        .await;
        let result = match result {
            Ok(WriteOutcome::Written { size, mtime_ns }) => LocalResult::Written { size, mtime_ns },
            Ok(WriteOutcome::Changed) => LocalResult::Changed,
            Err(ApplyError::Cancelled) => return None,
            Err(error) => LocalResult::Failed(error.to_string()),
        };
        Some(result)
    }

    fn record_download(&mut self, key: EntryKey, conflict: bool, result: LocalResult) {
        if conflict {
            if let Some(applied) = self.applied.conflicts.get_mut(&key) {
                applied.download = result;
            }
        } else {
            self.applied.downloads.insert(key, result);
        }
    }

    fn block_on_failure(&mut self, key: &EntryKey, result: &LocalResult) {
        if *result != LocalResult::Done {
            self.blocked.insert(key.to_rel_path());
        }
    }

    fn blocks_creation(&self, key: &EntryKey) -> bool {
        if self.blocked.contains(&key.to_rel_path()) {
            return true;
        }
        let mut parent = key.parent_dir.as_str();
        while !parent.is_empty() {
            if self.blocked.contains(parent) {
                return true;
            }
            parent = parent.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
        false
    }
}

async fn acquire_download<'a>(
    control: &'a RoundControl,
    job: &FileDownload<'_>,
) -> DownloadStart<'a> {
    let Some(placement) = job.placement else {
        return DownloadStart::Skipped(Some(LocalResult::Changed));
    };
    // Shared permits can stay held by other vaults during shutdown.
    let permits = tokio::select! {
        biased;
        () = control.cancel.cancelled() => return DownloadStart::Skipped(None),
        permits = control.transfers.acquire(job.entry.size, TransferKind::Download) => permits,
    };
    match permits {
        Ok(permits) => DownloadStart::Ready(placement, permits),
        Err(error) => DownloadStart::Skipped(Some(LocalResult::Failed(error.to_string()))),
    }
}

fn expected(entry: &NodeSnapshot) -> Expected {
    Expected {
        size: entry.size,
        mtime_ns: entry.mtime_ns,
    }
}

fn apply_result(result: Result<Outcome, ApplyError>) -> LocalResult {
    match result {
        Ok(Outcome::Done) => LocalResult::Done,
        Ok(Outcome::Changed) => LocalResult::Changed,
        Err(error) => LocalResult::Failed(error.to_string()),
    }
}
