use std::collections::{BTreeMap, BTreeSet, VecDeque};

use meari_core::model::{EntryKey, ManifestEntry, TaggedHash, TrashEntry, VaultManifest};
use meari_core::policy::{ConflictNameInput, ConflictNamer};

use super::{RestoreItem, RestorePlan, RestoreStatus, TrashRef, trash_identity};

/// Plans a restore in request order against a working copy of the remote manifest.
pub fn plan_restore(
    current: &VaultManifest,
    items: &[TrashRef],
    missing_blobs: &BTreeSet<TaggedHash>,
    namer: &dyn ConflictNamer,
    device_name: &str,
    now_ms: i64,
) -> RestorePlan {
    let mut entries: BTreeMap<_, _> = current
        .entries
        .iter()
        .map(|entry| (EntryKey::new(&entry.parent_dir, &entry.name), entry.clone()))
        .collect();
    let trash = current.trash.clone();
    let mut positions: BTreeMap<_, VecDeque<usize>> = items
        .iter()
        .map(|target| (target.identity(), VecDeque::new()))
        .collect();
    for (position, entry) in trash.iter().enumerate() {
        if let Some(positions) = positions.get_mut(&trash_identity(entry)) {
            positions.push_back(position);
        }
    }

    // Keep positions stable across restores so the remaining trash stays in its original order.
    let mut removed = BTreeSet::new();
    let mut results = Vec::with_capacity(items.len());
    for target in items {
        let mut status = RestoreStatus::NotFound;
        if let Some(positions) = positions.get_mut(&target.identity())
            && let Some(entry) = positions.front().and_then(|&position| trash.get(position))
        {
            status = plan_item(&mut entries, entry, missing_blobs, namer);
            if matches!(status, RestoreStatus::Restored { .. }) {
                removed.extend(positions.pop_front());
            }
        }
        results.push(RestoreItem {
            target: target.clone(),
            status,
        });
    }

    let manifest = (!removed.is_empty()).then(|| VaultManifest {
        updated_at_ms: now_ms.max(current.updated_at_ms.saturating_add(1)),
        writer_device: device_name.to_owned(),
        entries: entries.into_values().collect(),
        trash: trash
            .into_iter()
            .enumerate()
            .filter_map(|(position, entry)| (!removed.contains(&position)).then_some(entry))
            .collect(),
    });
    RestorePlan {
        manifest,
        items: results,
    }
}

fn plan_item(
    entries: &mut BTreeMap<EntryKey, ManifestEntry>,
    entry: &TrashEntry,
    missing_blobs: &BTreeSet<TaggedHash>,
    namer: &dyn ConflictNamer,
) -> RestoreStatus {
    if missing_blobs.contains(&entry.blob_hash) {
        return RestoreStatus::BlobMissing;
    }
    let folders = match missing_ancestors(entries, &entry.original_parent) {
        Ok(folders) => folders,
        Err(key) => return RestoreStatus::PathBlocked { key },
    };
    let name = match restore_name(entries, entry, namer) {
        Ok(name) => name,
        Err(key) => return RestoreStatus::AlreadyPresent { key },
    };
    let key = insert_restored_entries(entries, entry, folders, name);
    RestoreStatus::Restored { key }
}

fn missing_ancestors(
    entries: &BTreeMap<EntryKey, ManifestEntry>,
    parent_dir: &str,
) -> Result<Vec<EntryKey>, EntryKey> {
    let mut path = parent_dir;
    let mut ancestors = Vec::new();
    while !path.is_empty() {
        let (parent, name) = match path.rsplit_once('/') {
            Some(parts) => parts,
            None => ("", path),
        };
        ancestors.push((parent, name));
        path = parent;
    }

    let mut missing = Vec::new();
    for (parent, name) in ancestors.into_iter().rev() {
        let folded_name = name.to_lowercase();
        let mut found = false;
        for (key, entry) in children(entries, parent) {
            if key.name.to_lowercase() == folded_name {
                if key.name != name || !entry.is_dir {
                    return Err(key.clone());
                }
                found = true;
            }
        }
        if !found {
            missing.push(EntryKey::new(parent, name));
        }
    }
    Ok(missing)
}

fn restore_name(
    entries: &BTreeMap<EntryKey, ManifestEntry>,
    entry: &TrashEntry,
    namer: &dyn ConflictNamer,
) -> Result<String, EntryKey> {
    let folded_name = entry.original_name.to_lowercase();
    let mut occupied = false;
    for (key, sibling) in children(entries, &entry.original_parent) {
        if key.name.to_lowercase() == folded_name {
            if !sibling.is_dir && sibling.blob_hash.as_ref() == Some(&entry.blob_hash) {
                return Err(key.clone());
            }
            occupied = true;
        }
    }
    if !occupied {
        return Ok(entry.original_name.clone());
    }
    let sibling_names: Vec<_> = children(entries, &entry.original_parent)
        .map(|(key, _)| key.name.clone())
        .collect();
    Ok(namer.resolve_name(ConflictNameInput {
        original_name: &entry.original_name,
        device_name: "restored",
        sibling_names: &sibling_names,
    }))
}

fn insert_restored_entries(
    entries: &mut BTreeMap<EntryKey, ManifestEntry>,
    entry: &TrashEntry,
    folders: Vec<EntryKey>,
    name: String,
) -> EntryKey {
    let mtime_ns = entry.deleted_at_ms.saturating_mul(1_000_000);
    for key in folders {
        let folder = ManifestEntry {
            parent_dir: key.parent_dir.clone(),
            name: key.name.clone(),
            is_dir: true,
            blob_hash: None,
            size: 0,
            mtime_ns,
        };
        entries.insert(key, folder);
    }
    let key = EntryKey::new(&entry.original_parent, &name);
    entries.insert(
        key.clone(),
        ManifestEntry {
            parent_dir: entry.original_parent.clone(),
            name,
            is_dir: false,
            blob_hash: Some(entry.blob_hash.clone()),
            size: entry.size,
            mtime_ns,
        },
    );
    key
}

fn children<'a>(
    entries: &'a BTreeMap<EntryKey, ManifestEntry>,
    parent_dir: &'a str,
) -> impl Iterator<Item = (&'a EntryKey, &'a ManifestEntry)> {
    entries
        .range(EntryKey::new(parent_dir, "")..)
        .take_while(move |(key, _)| key.parent_dir == parent_dir)
}
