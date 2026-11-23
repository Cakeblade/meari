//! Default cross-vault [`GcPlanner`]: trash retention, reference-safe orphan blobs, threshold warning.

use std::collections::BTreeSet;

use crate::model::{TaggedHash, TrashEntry, VaultManifestView};
use crate::policy::{GcPlanInput, GcPlanOutput, GcPlanner, TrashWarning};

/// Default GC planner.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultGcPlanner;

impl GcPlanner for DefaultGcPlanner {
    fn plan_gc(&self, input: GcPlanInput<'_>) -> GcPlanOutput {
        let referenced_blobs =
            collect_referenced_blobs(input.all_vault_manifests, input.now_ms, input.retention_ms);
        let mut expired_blobs = BTreeSet::new();
        let mut pruned_trash_entries_per_vault = Vec::new();
        let mut remaining_totals = TrashWarning {
            total_bytes: 0,
            total_count: 0,
        };

        for vault in input.all_vault_manifests {
            let mut remaining_trash = Vec::new();
            for entry in &vault.manifest.trash {
                if is_expired(entry, input.now_ms, input.retention_ms) {
                    expired_blobs.insert(&entry.blob_hash);
                } else {
                    remaining_totals.total_bytes =
                        remaining_totals.total_bytes.saturating_add(entry.size);
                    remaining_totals.total_count += 1;
                    remaining_trash.push(entry.clone());
                }
            }
            if remaining_trash.len() != vault.manifest.trash.len() {
                pruned_trash_entries_per_vault.push((vault.vault_id.clone(), remaining_trash));
            }
        }
        pruned_trash_entries_per_vault.sort_by(|a, b| a.0.cmp(&b.0));

        let expired_orphan_blobs = expired_blobs
            .difference(&referenced_blobs)
            .map(|hash| (*hash).clone())
            .collect();
        let threshold_warning = if remaining_totals.total_bytes > input.trash_warn_bytes
            || remaining_totals.total_count > input.trash_warn_count
        {
            Some(remaining_totals)
        } else {
            None
        };

        GcPlanOutput {
            expired_orphan_blobs,
            pruned_trash_entries_per_vault,
            threshold_warning,
        }
    }
}

fn collect_referenced_blobs(
    vaults: &[VaultManifestView],
    now_ms: i64,
    retention_ms: i64,
) -> BTreeSet<&TaggedHash> {
    let mut referenced_blobs = BTreeSet::new();
    for vault in vaults {
        for entry in &vault.manifest.entries {
            if let Some(hash) = &entry.blob_hash {
                referenced_blobs.insert(hash);
            }
        }
        for entry in &vault.manifest.trash {
            if !is_expired(entry, now_ms, retention_ms) {
                referenced_blobs.insert(&entry.blob_hash);
            }
        }
    }
    referenced_blobs
}

/// Single expiry rule shared by pruning and reference collection, so the two can never disagree.
fn is_expired(entry: &TrashEntry, now_ms: i64, retention_ms: i64) -> bool {
    entry.deleted_at_ms.saturating_add(retention_ms) <= now_ms
}
