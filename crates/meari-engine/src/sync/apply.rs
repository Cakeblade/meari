use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use futures_util::stream::{FuturesUnordered, StreamExt as _};
use meari_core::model::{EntryKey, NodeSnapshot, blob_object_key};
use meari_core::policy::SyncPlan;

use crate::local::apply::{self, ApplyError, Download, Expected, Outcome, Placement, WriteOutcome};
use crate::round::{Applied, ConflictResult, LocalResult, RoundError, SkipReason};

use super::plan::{PlannedRound, RoundInput};
use super::report::Skipped;
use super::{RoundControl, SyncEngine};

impl SyncEngine {
    pub(super) async fn apply_local(
        &self,
        input: &RoundInput<'_>,
        planned: &mut PlannedRound,
    ) -> Applied {
        let mut stage = LocalApply {
            engine: self,
            root: input.root,
            local: input
                .scan
                .entries
                .iter()
                .map(|entry| (entry.key(), entry))
                .collect(),
            applied: Applied::default(),
            blocked: BTreeSet::new(),
        };
        let plan = &planned.plan;
        stage.delete_entries(plan).await;
        stage.rename_conflicts(plan).await;
        stage.create_directories(plan, &planned.ancestor_dirs).await;
        stage
            .download_files(plan, input.control, &mut planned.skipped)
            .await;
        stage.applied
    }
}

struct LocalApply<'a> {
    engine: &'a SyncEngine,
    root: &'a Path,
    local: BTreeMap<EntryKey, &'a NodeSnapshot>,
    applied: Applied,
    blocked: BTreeSet<String>,
}

struct FileDownload<'a> {
    entry: &'a NodeSnapshot,
    key: EntryKey,
    conflict: bool,
    placement: Option<Placement>,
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
        let Some(entry) = self.local.get(key) else {
            return LocalResult::Changed;
        };
        let result = if entry.is_dir {
            apply::remove_dir_if_empty(self.root, key).await
        } else {
            apply::delete_file(self.root, key, expected(entry)).await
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
        let results: BTreeMap<_, _> = jobs
            .into_iter()
            .map(|job| self.run_download(job, control))
            .collect::<FuturesUnordered<_>>()
            .collect()
            .await;
        for (key, (conflict, result)) in results {
            if let Some(result) = result {
                self.record_download(key, conflict, result);
            } else {
                skipped.insert(key, SkipReason::Cancelled);
            }
        }
    }

    fn prepare_downloads<'a>(&self, plan: &'a SyncPlan) -> Vec<FileDownload<'a>> {
        plan.downloads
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
            .collect()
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
        match self.local.get(key) {
            Some(entry) if !entry.is_dir => Placement::Replace(expected(entry)),
            Some(_) | None => Placement::New,
        }
    }

    async fn run_download(
        &self,
        job: FileDownload<'_>,
        control: &RoundControl,
    ) -> (EntryKey, (bool, Option<LocalResult>)) {
        let result = match job.placement {
            Some(placement) => {
                self.download_with_permit(control, job.entry, &job.key, placement)
                    .await
            }
            None => Some(LocalResult::Changed),
        };
        (job.key, (job.conflict, result))
    }

    async fn download_with_permit(
        &self,
        control: &RoundControl,
        entry: &NodeSnapshot,
        key: &EntryKey,
        placement: Placement,
    ) -> Option<LocalResult> {
        // Wait for a permit together with cancellation: permits may be shared with other vaults'
        // rounds, and a download that has not started must not hold up shutdown.
        let permits = tokio::select! {
            biased;
            () = control.cancel.cancelled() => return None,
            permits = control.transfers.acquire(entry.size) => permits,
        };
        let _permits = match permits {
            Ok(permits) => permits,
            Err(error) => return Some(LocalResult::Failed(error.to_string())),
        };
        if control.cancel.is_cancelled() {
            return None;
        }
        Some(self.download_file(entry, key, placement).await)
    }

    async fn download_file(
        &self,
        entry: &NodeSnapshot,
        key: &EntryKey,
        placement: Placement,
    ) -> LocalResult {
        let Some(hash) = &entry.content_hash else {
            return LocalResult::Failed(RoundError::MissingHash(key.clone()).to_string());
        };
        let (_, body) = match self.engine.store.get_stream(&blob_object_key(hash)).await {
            Ok(object) => object,
            Err(error) => return LocalResult::Failed(error.to_string()),
        };
        let result = apply::write_file(
            self.root,
            Download {
                key,
                body,
                expected_hash: hash,
                remote_mtime_ns: entry.mtime_ns,
                placement,
            },
            self.engine.hasher.as_ref(),
        )
        .await;
        match result {
            Ok(WriteOutcome::Written { size, mtime_ns }) => LocalResult::Written { size, mtime_ns },
            Ok(WriteOutcome::Changed) => LocalResult::Changed,
            Err(error) => LocalResult::Failed(error.to_string()),
        }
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
