//! Contract tests for `DefaultGcPlanner`
//! (docs/modules/sync-policy/interface.md §4, docs/plans/M1.md D5).

use meari_core::builtin::DefaultGcPlanner;
use meari_core::model::{ManifestEntry, TaggedHash, TrashEntry, VaultManifest, VaultManifestView};
use meari_core::policy::{GcPlanInput, GcPlanOutput, GcPlanner, TrashWarning};

const NOW: i64 = 1_000_000;
const RETENTION: i64 = 1_000;

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(1, vec![byte; 4])
}

fn active(name: &str, blob: u8) -> ManifestEntry {
    ManifestEntry {
        parent_dir: String::new(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(hash(blob)),
        size: 10,
        mtime_ns: 0,
    }
}

fn trash(name: &str, blob: u8, size: u64, deleted_at_ms: i64) -> TrashEntry {
    TrashEntry {
        original_parent: String::new(),
        original_name: name.to_owned(),
        blob_hash: hash(blob),
        size,
        deleted_at_ms,
    }
}

/// Exactly at the boundary: `deleted_at + retention == now` counts as expired.
fn expired(name: &str, blob: u8) -> TrashEntry {
    trash(name, blob, 10, NOW - RETENTION)
}

fn fresh(name: &str, blob: u8) -> TrashEntry {
    trash(name, blob, 10, NOW - RETENTION + 1)
}

fn vault(id: &str, entries: Vec<ManifestEntry>, trash: Vec<TrashEntry>) -> VaultManifestView {
    VaultManifestView {
        vault_id: id.to_owned(),
        manifest: VaultManifest {
            updated_at_ms: 0,
            writer_device: "dev".to_owned(),
            entries,
            trash,
        },
    }
}

fn plan(vaults: &[VaultManifestView], warn_bytes: u64, warn_count: usize) -> GcPlanOutput {
    DefaultGcPlanner.plan_gc(GcPlanInput {
        all_vault_manifests: vaults,
        now_ms: NOW,
        retention_ms: RETENTION,
        trash_warn_bytes: warn_bytes,
        trash_warn_count: warn_count,
    })
}

#[test]
fn never_deletes_blobs_still_referenced_anywhere() {
    let vaults = [
        vault(
            "a",
            vec![active("kept-here.txt", 2)],
            vec![
                expired("x1", 1),
                expired("x2", 2),
                expired("x3", 3),
                expired("x4", 4),
            ],
        ),
        vault(
            "b",
            vec![active("kept-there.txt", 1)],
            vec![fresh("y3", 3), expired("y4", 4)],
        ),
    ];
    // 1: active in another vault, 2: active in the same vault, 3: unexpired trash elsewhere.
    // 4: unreferenced and expired in two vaults, so it is listed once.
    assert_eq!(
        plan(&vaults, u64::MAX, usize::MAX).expired_orphan_blobs,
        vec![hash(4)]
    );
}

#[test]
fn orphan_blobs_are_sorted() {
    let vaults = [vault(
        "a",
        vec![],
        vec![expired("c", 9), expired("a", 5), expired("b", 7)],
    )];
    assert_eq!(
        plan(&vaults, u64::MAX, usize::MAX).expired_orphan_blobs,
        vec![hash(5), hash(7), hash(9)]
    );
}

#[test]
fn expiry_boundary_is_inclusive_and_never_overflows() {
    let far_future = trash("far", 7, 10, i64::MAX - 1);
    let vaults = [vault(
        "a",
        vec![],
        vec![expired("due", 6), fresh("not-yet", 8), far_future],
    )];
    assert_eq!(
        plan(&vaults, u64::MAX, usize::MAX).expired_orphan_blobs,
        vec![hash(6)]
    );
}

#[test]
fn reports_pruned_trash_only_for_changed_vaults() {
    let vaults = [
        vault("b", vec![], vec![fresh("b1", 1), expired("b2", 2)]),
        vault(
            "a",
            vec![],
            vec![fresh("a1", 3), expired("a2", 4), fresh("a3", 5)],
        ),
        vault("c", vec![], vec![fresh("c1", 6)]),
    ];
    assert_eq!(
        plan(&vaults, u64::MAX, usize::MAX).pruned_trash_entries_per_vault,
        vec![
            ("a".to_owned(), vec![fresh("a1", 3), fresh("a3", 5)]),
            ("b".to_owned(), vec![fresh("b1", 1)]),
        ]
    );
}

#[test]
fn warns_only_when_remaining_trash_exceeds_threshold() {
    // Remaining after pruning: 2 entries, 30 bytes (the expired 100-byte entry is gone).
    let vaults = [
        vault(
            "a",
            vec![],
            vec![
                trash("a1", 1, 10, NOW),
                trash("old", 2, 100, NOW - RETENTION),
            ],
        ),
        vault("b", vec![], vec![trash("b1", 3, 20, NOW)]),
    ];
    let warning = Some(TrashWarning {
        total_bytes: 30,
        total_count: 2,
    });
    assert_eq!(plan(&vaults, 30, 2).threshold_warning, None);
    assert_eq!(plan(&vaults, 29, 2).threshold_warning, warning);
    assert_eq!(plan(&vaults, 30, 1).threshold_warning, warning);
}
