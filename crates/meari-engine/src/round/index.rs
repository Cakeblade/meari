use std::collections::BTreeMap;

use meari_core::index::IndexMutation;
use meari_core::model::{EntryKey, EntryRecord, NodeSnapshot, SyncStatus};
use meari_core::policy::{ConflictOp, DownloadOp, SyncPlan};

use super::conflict_copy;

/// Outcome of applying a single planned local filesystem operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalResult {
    /// A file or directory was written locally with the observed metadata.
    Written {
        /// File size in bytes (`0` for directories).
        size: u64,
        /// Modification timestamp in nanoseconds since the Unix epoch.
        mtime_ns: i64,
    },
    /// A local deletion or rename completed without writing new content.
    Done,
    /// The local entry changed before apply, so the operation was skipped.
    Changed,
    /// Applying the local operation failed with an error message.
    Failed(String),
}

/// Outcome of resolving a conflict locally by renaming the local copy and downloading remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictResult {
    /// Result of renaming the local entry to its conflict copy name.
    pub rename: LocalResult,
    /// Result of downloading the remote entry to the original path.
    pub download: LocalResult,
}

/// Collected outcomes of all local apply operations in a sync round.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Results of planned downloads keyed by entry key.
    pub downloads: BTreeMap<EntryKey, LocalResult>,
    /// Results of planned local deletions keyed by entry key.
    pub local_deletes: BTreeMap<EntryKey, LocalResult>,
    /// Results of planned conflict resolutions keyed by entry key.
    pub conflicts: BTreeMap<EntryKey, ConflictResult>,
}

/// Records only agreed entries, with removals first for replacements at the same key.
pub fn index_mutations(plan: &SyncPlan, applied: &Applied) -> Vec<IndexMutation> {
    let removals = collect_removals(plan, applied);
    let upserts = collect_upserts(plan, applied);
    removals
        .into_iter()
        .map(|key| IndexMutation::Remove {
            parent_dir: key.parent_dir,
            name: key.name,
        })
        .chain(
            upserts
                .into_iter()
                .map(|(_, row)| IndexMutation::Upsert(row)),
        )
        .collect()
}

fn collect_removals(plan: &SyncPlan, applied: &Applied) -> Vec<EntryKey> {
    let mut keys = plan.base_removals.clone();
    keys.extend(plan.remote_trash_moves.iter().map(|op| op.entry.key()));
    keys.extend(
        plan.local_deletes
            .iter()
            .filter(|key| applied.local_deletes.get(*key) == Some(&LocalResult::Done))
            .cloned(),
    );
    keys.sort_unstable();
    keys
}

fn collect_upserts(plan: &SyncPlan, applied: &Applied) -> Vec<(EntryKey, EntryRecord)> {
    let mut rows = Vec::new();
    for entry in plan
        .uploads
        .iter()
        .map(|op| &op.entry)
        .chain(&plan.base_only_updates)
    {
        record_synced(&mut rows, entry, entry.size, entry.mtime_ns);
    }
    record_downloads(&mut rows, &plan.downloads, &applied.downloads);
    record_conflicts(&mut rows, &plan.conflicts, &applied.conflicts);
    rows.sort_by(|(left, _), (right, _)| left.cmp(right));
    rows
}

fn record_downloads(
    rows: &mut Vec<(EntryKey, EntryRecord)>,
    downloads: &[DownloadOp],
    results: &BTreeMap<EntryKey, LocalResult>,
) {
    for op in downloads {
        let entry = &op.entry;
        let Some(result) = results.get(&entry.key()) else {
            continue;
        };
        match *result {
            LocalResult::Written { size, mtime_ns } => {
                record_synced(rows, entry, size, mtime_ns);
            }
            LocalResult::Done if entry.is_dir => {
                record_synced(rows, entry, entry.size, entry.mtime_ns);
            }
            LocalResult::Done | LocalResult::Changed | LocalResult::Failed(_) => {}
        }
    }
}

fn record_conflicts(
    rows: &mut Vec<(EntryKey, EntryRecord)>,
    conflicts: &[ConflictOp],
    results: &BTreeMap<EntryKey, ConflictResult>,
) {
    for op in conflicts {
        let Some(result) = results.get(&op.remote_entry.key()) else {
            continue;
        };
        if result.rename == LocalResult::Done {
            let copy = conflict_copy(op);
            record_synced(rows, &copy, copy.size, copy.mtime_ns);
            let remote = &op.remote_entry;
            // R11: the remote side of a conflict can be a folder, created rather than written.
            match result.download {
                LocalResult::Written { size, mtime_ns } => {
                    record_synced(rows, remote, size, mtime_ns);
                }
                LocalResult::Done if remote.is_dir => {
                    record_synced(rows, remote, remote.size, remote.mtime_ns);
                }
                LocalResult::Done | LocalResult::Changed | LocalResult::Failed(_) => {}
            }
        }
    }
}

fn record_synced(
    rows: &mut Vec<(EntryKey, EntryRecord)>,
    snapshot: &NodeSnapshot,
    size: u64,
    mtime_ns: i64,
) {
    if !snapshot.is_dir && snapshot.content_hash.is_none() {
        return;
    }
    rows.push((
        snapshot.key(),
        EntryRecord {
            parent_dir: snapshot.parent_dir.clone(),
            name: snapshot.name.clone(),
            is_dir: snapshot.is_dir,
            base_hash: snapshot.content_hash.clone(),
            local_hash: snapshot.content_hash.clone(),
            size,
            mtime_ns,
            status: SyncStatus::Synced,
        },
    ));
}
