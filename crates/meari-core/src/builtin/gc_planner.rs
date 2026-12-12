//! Default cross-vault [`GcPlanner`] for trash pruning and reference-safe blob deletion.

use std::collections::BTreeSet;

use crate::model::{TaggedHash, TrashEntry, VaultManifestView};
use crate::policy::{GcPlanInput, GcPlanOutput, GcPlanner};

/// Default GC planner.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultGcPlanner;

impl GcPlanner for DefaultGcPlanner {
    fn plan_gc(&self, input: GcPlanInput<'_>) -> GcPlanOutput {
        GcPlanOutput {
            pruned_trash_entries_per_vault: plan_trash_pruning(&input),
            deletable_blobs: plan_blob_deletion(&input),
        }
    }
}

fn plan_trash_pruning(input: &GcPlanInput<'_>) -> Vec<(String, Vec<TrashEntry>)> {
    let is_expired = |entry: &TrashEntry| {
        entry.deleted_at_ms.saturating_add(input.retention_ms) <= input.remote_now_ms
    };
    let mut pruned = Vec::new();
    for vault in input.all_vault_manifests {
        let trash = &vault.manifest.trash;
        if trash.iter().any(is_expired) {
            let remaining = trash
                .iter()
                .filter(|entry| !is_expired(entry))
                .cloned()
                .collect();
            pruned.push((vault.vault_id.clone(), remaining));
        }
    }
    pruned.sort_by(|a, b| a.0.cmp(&b.0));
    pruned
}

fn plan_blob_deletion(input: &GcPlanInput<'_>) -> Vec<TaggedHash> {
    if input.blobs.is_empty() {
        return Vec::new();
    }

    let referenced_blobs = collect_referenced_blobs(input.all_vault_manifests);
    let mut deletable = BTreeSet::new();
    for blob in input.blobs {
        let age_ms = input.remote_now_ms.saturating_sub(blob.last_modified_ms);
        if blob.last_modified_ms > 0
            && age_ms >= 0
            && age_ms >= input.grace_ms
            && !referenced_blobs.contains(&blob.hash)
        {
            deletable.insert(&blob.hash);
        }
    }
    deletable.into_iter().cloned().collect()
}

fn collect_referenced_blobs(vaults: &[VaultManifestView]) -> BTreeSet<&TaggedHash> {
    let mut referenced_blobs = BTreeSet::new();
    for vault in vaults {
        for entry in &vault.manifest.entries {
            if let Some(hash) = &entry.blob_hash {
                referenced_blobs.insert(hash);
            }
        }
        referenced_blobs.extend(vault.manifest.trash.iter().map(|entry| &entry.blob_hash));
    }
    referenced_blobs
}
