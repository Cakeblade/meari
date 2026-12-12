use std::collections::BTreeMap;

use meari_core::index::{IndexError, IndexMutation, StateIndex};
use meari_core::model::EntryKey;
use meari_core::policy::SyncPlan;
use meari_core::storage::ETag;

use crate::round::{Applied, LocalResult, SkipReason, SkippedEntry};

use super::{SyncOutcome, SyncReport, TrashUsage};

pub(super) struct Skipped(BTreeMap<EntryKey, SkipReason>);

impl Skipped {
    pub(super) fn from_entries(entries: Vec<SkippedEntry>) -> Self {
        Self(
            entries
                .into_iter()
                .map(|entry| (entry.key, entry.reason))
                .collect(),
        )
    }

    pub(super) fn insert(&mut self, key: EntryKey, reason: SkipReason) {
        self.0.entry(key).or_insert(reason);
    }

    fn record(&mut self, key: &EntryKey, result: &LocalResult) {
        let reason = match result {
            LocalResult::Changed => SkipReason::ChangedBeforeApply,
            LocalResult::Failed(message) => SkipReason::Io(message.clone()),
            LocalResult::Written { .. } | LocalResult::Done => return,
        };
        self.insert(key.clone(), reason);
    }

    pub(super) fn into_entries(self) -> Vec<SkippedEntry> {
        self.0
            .into_iter()
            .map(|(key, reason)| SkippedEntry { key, reason })
            .collect()
    }
}

pub(super) fn completed_report(
    plan: &SyncPlan,
    mut skipped: Skipped,
    applied: &Applied,
    unrepresentable: Vec<String>,
    etag: Option<ETag>,
    trash: TrashUsage,
) -> SyncReport {
    for (key, result) in &applied.local_deletes {
        skipped.record(key, result);
    }
    for (key, result) in &applied.conflicts {
        skipped.record(key, &result.rename);
        if result.rename == LocalResult::Done {
            skipped.record(key, &result.download);
        }
    }
    for (key, result) in &applied.downloads {
        skipped.record(key, result);
    }

    SyncReport {
        outcome: SyncOutcome::Completed,
        uploaded: plan.uploads.len(),
        downloaded: plan
            .downloads
            .iter()
            .filter_map(|op| applied.downloads.get(&op.entry.key()))
            .filter(|result| matches!(result, LocalResult::Written { .. } | LocalResult::Done))
            .count(),
        local_deleted: applied
            .local_deletes
            .values()
            .filter(|result| **result == LocalResult::Done)
            .count(),
        remote_trashed: plan.remote_trash_moves.len(),
        conflicts: applied
            .conflicts
            .values()
            .filter(|result| result.rename == LocalResult::Done)
            .count(),
        base_updated: plan.base_only_updates.len() + plan.base_removals.len(),
        skipped: skipped.into_entries(),
        unrepresentable,
        conflict_copies: conflict_copy_keys(plan, applied),
        final_etag: etag,
        trash,
    }
}

fn conflict_copy_keys(plan: &SyncPlan, applied: &Applied) -> Vec<EntryKey> {
    let mut copies: Vec<_> = plan
        .conflicts
        .iter()
        .filter(|op| {
            applied
                .conflicts
                .get(&op.remote_entry.key())
                .is_some_and(|result| result.rename == LocalResult::Done)
        })
        .map(|op| EntryKey::new(&op.local_entry.parent_dir, &op.conflict_copy_name))
        .collect();
    copies.sort_unstable();
    copies
}

pub(super) fn retain_applied_mutations(
    mutations: &mut Vec<IndexMutation>,
    skipped: &[SkippedEntry],
) {
    if skipped.is_empty() {
        return;
    }
    // A replacement can delete the original successfully and still fail to install its successor.
    mutations.retain(|mutation| {
        let (parent, name) = match mutation {
            IndexMutation::Upsert(entry) => (&entry.parent_dir, &entry.name),
            IndexMutation::Remove { parent_dir, name } => (parent_dir, name),
        };
        skip_reason(skipped, parent, name).is_none()
    });
}

pub(super) fn invalidate_local_hashes(
    index: &dyn StateIndex,
    vault_id: &str,
    mutations: &mut Vec<IndexMutation>,
    changed: &[EntryKey],
) -> Result<(), IndexError> {
    // The vault lock keeps these rows stable, so only reread the changed keys (M3-h).
    for key in changed {
        if let Some(mut row) = index.get_entry(vault_id, &key.parent_dir, &key.name)? {
            row.local_hash = None;
            mutations.push(IndexMutation::Upsert(row));
        }
    }
    Ok(())
}

fn skip_reason<'a>(
    skipped: &'a [SkippedEntry],
    parent: &str,
    name: &str,
) -> Option<&'a SkipReason> {
    let index = skipped
        .binary_search_by_key(&(parent, name), |entry| {
            (entry.key.parent_dir.as_str(), entry.key.name.as_str())
        })
        .ok()?;
    skipped.get(index).map(|entry| &entry.reason)
}
