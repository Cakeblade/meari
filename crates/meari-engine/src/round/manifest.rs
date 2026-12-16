use std::collections::BTreeMap;

use meari_core::model::{
    EntryKey, EntryRecord, ManifestEntry, NodeSnapshot, TaggedHash, TrashEntry, VaultManifest,
};
use meari_core::policy::{SyncPlan, TrashOp};
use thiserror::Error;

use super::conflict_copy;

/// Errors returned while building the next remote vault manifest.
#[derive(Debug, Error)]
pub enum RoundError {
    /// An entry scheduled for upload or base update lacked a content hash.
    #[error("missing content hash for {0:?}")]
    MissingHash(EntryKey),
}

/// Projects the active manifest entries into snapshots in manifest order.
pub fn remote_snapshots(manifest: &VaultManifest) -> Vec<NodeSnapshot> {
    manifest
        .entries
        .iter()
        .map(|entry| NodeSnapshot {
            parent_dir: entry.parent_dir.clone(),
            name: entry.name.clone(),
            is_dir: entry.is_dir,
            content_hash: entry.blob_hash.clone(),
            size: entry.size,
            mtime_ns: entry.mtime_ns,
        })
        .collect()
}

/// Projects the last agreed content of each index row into snapshots in key order.
pub fn base_snapshots(records: &[EntryRecord]) -> Vec<NodeSnapshot> {
    let mut snapshots: Vec<_> = records
        .iter()
        .map(|record| NodeSnapshot {
            parent_dir: record.parent_dir.clone(),
            name: record.name.clone(),
            is_dir: record.is_dir,
            content_hash: record.base_hash.clone(),
            size: record.size,
            mtime_ns: record.mtime_ns,
        })
        .collect();
    // Match EntryKey order without allocating a cached key for each row (M3-h).
    snapshots.sort_by(|left, right| {
        (&left.parent_dir, &left.name).cmp(&(&right.parent_dir, &right.name))
    });
    snapshots
}

/// Builds the manifest to commit for the plan's remote changes.
pub fn next_manifest(
    previous: &VaultManifest,
    plan: &SyncPlan,
    writer_device: &str,
    now_ms: i64,
) -> Result<VaultManifest, RoundError> {
    let updated_at_ms = now_ms.max(previous.updated_at_ms.saturating_add(1));
    let mut entries: BTreeMap<_, _> = previous
        .entries
        .iter()
        .map(|entry| (EntryKey::new(&entry.parent_dir, &entry.name), entry.clone()))
        .collect();
    let mut trash = previous.trash.clone();
    move_to_trash(
        &mut entries,
        &mut trash,
        &plan.remote_trash_moves,
        updated_at_ms,
    )?;
    for op in &plan.uploads {
        insert_entry(&mut entries, &op.entry)?;
    }
    for op in &plan.conflicts {
        insert_entry(&mut entries, &conflict_copy(op))?;
    }
    Ok(VaultManifest {
        updated_at_ms,
        writer_device: writer_device.to_owned(),
        entries: entries.into_values().collect(),
        trash,
    })
}

fn move_to_trash(
    entries: &mut BTreeMap<EntryKey, ManifestEntry>,
    trash: &mut Vec<TrashEntry>,
    moves: &[TrashOp],
    deleted_at_ms: i64,
) -> Result<(), RoundError> {
    for op in moves {
        let entry = &op.entry;
        entries.remove(&entry.key());
        if !entry.is_dir {
            trash.push(TrashEntry {
                original_parent: entry.parent_dir.clone(),
                original_name: entry.name.clone(),
                blob_hash: file_hash(entry)?,
                size: entry.size,
                deleted_at_ms,
            });
        }
    }
    Ok(())
}

fn insert_entry(
    entries: &mut BTreeMap<EntryKey, ManifestEntry>,
    snapshot: &NodeSnapshot,
) -> Result<(), RoundError> {
    let blob_hash = if snapshot.is_dir {
        None
    } else {
        Some(file_hash(snapshot)?)
    };
    entries.insert(
        snapshot.key(),
        ManifestEntry {
            parent_dir: snapshot.parent_dir.clone(),
            name: snapshot.name.clone(),
            is_dir: snapshot.is_dir,
            blob_hash,
            size: snapshot.size,
            mtime_ns: snapshot.mtime_ns,
        },
    );
    Ok(())
}

fn file_hash(snapshot: &NodeSnapshot) -> Result<TaggedHash, RoundError> {
    snapshot
        .content_hash
        .clone()
        .ok_or_else(|| RoundError::MissingHash(snapshot.key()))
}
