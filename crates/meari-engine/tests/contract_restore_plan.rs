//! Contract tests for the pure trash restore decision `plan_restore`
//! (docs/modules/daemon/interface.md §7 rules 4 and 5, docs/plans/M4.md M4-a).
//! Written by the lead before the implementation; workers must not edit this file.

use std::collections::BTreeSet;

use meari_core::builtin::DefaultConflictNamer;
use meari_core::model::{
    EntryKey, ManifestEntry, TaggedHash, TrashEntry, VaultManifest, hash_algo,
};
use meari_engine::restore::{RestorePlan, RestoreStatus, TrashRef, plan_restore};

const DEVICE: &str = "win-desktop";
const PREVIOUS_MS: i64 = 1_700_000_000_000;
const NOW_MS: i64 = 1_800_000_000_000;
/// `mtime_ns` of the entries a test puts in the manifest, to tell them from restored ones.
const OLD_MTIME_NS: i64 = 7;

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(hash_algo::BLAKE3, vec![byte; 32])
}

fn file(parent: &str, name: &str, byte: u8) -> ManifestEntry {
    ManifestEntry {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(hash(byte)),
        size: u64::from(byte),
        mtime_ns: OLD_MTIME_NS,
    }
}

fn dir(parent: &str, name: &str) -> ManifestEntry {
    ManifestEntry {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: true,
        blob_hash: None,
        size: 0,
        mtime_ns: OLD_MTIME_NS,
    }
}

fn trashed(parent: &str, name: &str, byte: u8, deleted_at_ms: i64) -> TrashEntry {
    TrashEntry {
        original_parent: parent.to_owned(),
        original_name: name.to_owned(),
        blob_hash: hash(byte),
        size: u64::from(byte),
        deleted_at_ms,
    }
}

fn target(parent: &str, name: &str, deleted_at_ms: i64) -> TrashRef {
    TrashRef {
        original_parent: parent.to_owned(),
        original_name: name.to_owned(),
        deleted_at_ms,
    }
}

fn key(parent: &str, name: &str) -> EntryKey {
    EntryKey::new(parent, name)
}

fn manifest(entries: Vec<ManifestEntry>, trash: Vec<TrashEntry>) -> VaultManifest {
    let mut manifest = VaultManifest {
        updated_at_ms: PREVIOUS_MS,
        writer_device: "mac-laptop".to_owned(),
        entries,
        trash,
    };
    manifest.sort_entries();
    manifest
}

fn decide(current: &VaultManifest, items: &[TrashRef]) -> RestorePlan {
    decide_with_missing(current, items, &BTreeSet::new())
}

fn decide_with_missing(
    current: &VaultManifest,
    items: &[TrashRef],
    missing_blobs: &BTreeSet<TaggedHash>,
) -> RestorePlan {
    plan_restore(
        current,
        items,
        missing_blobs,
        &DefaultConflictNamer,
        DEVICE,
        NOW_MS,
    )
}

fn statuses(plan: &RestorePlan) -> Vec<RestoreStatus> {
    plan.items.iter().map(|item| item.status.clone()).collect()
}

fn restored(parent: &str, name: &str) -> RestoreStatus {
    RestoreStatus::Restored {
        key: key(parent, name),
    }
}

/// The manifest entry stored under `parent`/`name`, if any.
fn entry<'a>(manifest: &'a VaultManifest, parent: &str, name: &str) -> Option<&'a ManifestEntry> {
    manifest
        .entries
        .iter()
        .find(|entry| entry.parent_dir == parent && entry.name == name)
}

fn mtime_of(deleted_at_ms: i64) -> i64 {
    deleted_at_ms.saturating_mul(1_000_000)
}

// ---------------------------------------------------------------------------------------------
// Names in the original folder

#[test]
fn an_empty_place_restores_the_original_name() {
    let current = manifest(
        vec![dir("", "2026")],
        vec![trashed("2026", "old.pdf", 1, 1_000)],
    );
    let items = [target("2026", "old.pdf", 1_000)];

    let plan = decide(&current, &items);

    assert_eq!(statuses(&plan), [restored("2026", "old.pdf")]);
    assert_eq!(plan.items[0].target, items[0], "results echo the request");
    let next = plan.manifest.expect("a manifest to commit");
    assert_eq!(
        entry(&next, "2026", "old.pdf"),
        Some(&ManifestEntry {
            parent_dir: "2026".to_owned(),
            name: "old.pdf".to_owned(),
            is_dir: false,
            blob_hash: Some(hash(1)),
            size: 1,
            mtime_ns: mtime_of(1_000),
        })
    );
    assert!(next.trash.is_empty(), "the restored item leaves the trash");
    assert_eq!(next.writer_device, DEVICE);
    assert_eq!(next.updated_at_ms, NOW_MS);
}

#[test]
fn different_content_in_the_place_gets_a_restored_copy_name() {
    let current = manifest(
        vec![file("", "old.pdf", 2)],
        vec![trashed("", "old.pdf", 1, 1_000)],
    );
    let plan = decide(&current, &[target("", "old.pdf", 1_000)]);
    assert_eq!(statuses(&plan), [restored("", "old (restored).pdf")]);
    let next = plan.manifest.expect("a manifest to commit");
    assert_eq!(entry(&next, "", "old.pdf"), Some(&file("", "old.pdf", 2)));
    assert_eq!(
        entry(&next, "", "old (restored).pdf").and_then(|entry| entry.blob_hash.clone()),
        Some(hash(1))
    );

    // The copy name itself is taken: the namer numbers it.
    let current = manifest(
        vec![file("", "old.pdf", 2), file("", "Old (Restored).pdf", 3)],
        vec![trashed("", "old.pdf", 1, 1_000)],
    );
    let plan = decide(&current, &[target("", "old.pdf", 1_000)]);
    assert_eq!(statuses(&plan), [restored("", "old (restored 2).pdf")]);
}

#[test]
fn a_name_differing_only_in_case_gets_a_restored_copy_name() {
    let current = manifest(
        vec![file("", "OLD.pdf", 2), file("", "Über.txt", 3)],
        vec![
            trashed("", "old.pdf", 1, 1_000),
            trashed("", "über.txt", 4, 1_000),
        ],
    );
    let plan = decide(
        &current,
        &[target("", "old.pdf", 1_000), target("", "über.txt", 1_000)],
    );
    assert_eq!(
        statuses(&plan),
        [
            restored("", "old (restored).pdf"),
            restored("", "über (restored).txt")
        ]
    );
    let next = plan.manifest.expect("a manifest to commit");
    assert_eq!(entry(&next, "", "OLD.pdf"), Some(&file("", "OLD.pdf", 2)));
    assert!(
        entry(&next, "", "old.pdf").is_none(),
        "no case-colliding key"
    );
}

#[test]
fn the_same_content_in_the_place_is_already_present() {
    let current = manifest(
        vec![file("", "Old.pdf", 1)],
        vec![trashed("", "old.pdf", 1, 1_000)],
    );
    let plan = decide(&current, &[target("", "old.pdf", 1_000)]);
    assert_eq!(
        statuses(&plan),
        [RestoreStatus::AlreadyPresent {
            key: key("", "Old.pdf")
        }]
    );
    assert_eq!(plan.manifest, None, "nothing to commit");

    // Several files with that content: the first name in BINARY order.
    let current = manifest(
        vec![file("", "old.pdf", 1), file("", "OLD.pdf", 1)],
        vec![trashed("", "old.pdf", 1, 1_000)],
    );
    let plan = decide(&current, &[target("", "old.pdf", 1_000)]);
    assert_eq!(
        statuses(&plan),
        [RestoreStatus::AlreadyPresent {
            key: key("", "OLD.pdf")
        }]
    );
}

#[test]
fn a_folder_in_the_place_gets_a_copy_name_and_keeps_its_children() {
    let current = manifest(
        vec![dir("", "old.pdf"), file("old.pdf", "inner.txt", 3)],
        vec![trashed("", "old.pdf", 1, 1_000)],
    );
    let plan = decide(&current, &[target("", "old.pdf", 1_000)]);
    assert_eq!(statuses(&plan), [restored("", "old (restored).pdf")]);
    let next = plan.manifest.expect("a manifest to commit");
    assert_eq!(entry(&next, "", "old.pdf"), Some(&dir("", "old.pdf")));
    assert_eq!(
        entry(&next, "old.pdf", "inner.txt"),
        Some(&file("old.pdf", "inner.txt", 3))
    );
}

// ---------------------------------------------------------------------------------------------
// Ancestor folders

#[test]
fn deleted_ancestor_folders_are_recreated() {
    let current = manifest(
        Vec::new(),
        vec![trashed("2026/papers", "old.pdf", 1, 1_000)],
    );
    let plan = decide(&current, &[target("2026/papers", "old.pdf", 1_000)]);
    assert_eq!(statuses(&plan), [restored("2026/papers", "old.pdf")]);
    let next = plan.manifest.expect("a manifest to commit");
    let created = |parent: &str, name: &str| ManifestEntry {
        mtime_ns: mtime_of(1_000),
        ..dir(parent, name)
    };
    assert_eq!(
        next.entries,
        [
            created("", "2026"),
            created("2026", "papers"),
            ManifestEntry {
                mtime_ns: mtime_of(1_000),
                ..file("2026/papers", "old.pdf", 1)
            },
        ]
    );

    // An existing ancestor is kept as it is; only the missing one is created.
    let current = manifest(
        vec![dir("", "2026")],
        vec![trashed("2026/papers", "old.pdf", 1, 1_000)],
    );
    let next = decide(&current, &[target("2026/papers", "old.pdf", 1_000)])
        .manifest
        .expect("a manifest to commit");
    assert_eq!(entry(&next, "", "2026"), Some(&dir("", "2026")));
    assert_eq!(
        entry(&next, "2026", "papers"),
        Some(&created("2026", "papers"))
    );
}

#[test]
fn a_file_in_an_ancestor_place_blocks_the_restore() {
    let current = manifest(
        vec![file("", "2026", 5)],
        vec![trashed("2026/papers", "old.pdf", 1, 1_000)],
    );
    let plan = decide(&current, &[target("2026/papers", "old.pdf", 1_000)]);
    assert_eq!(
        statuses(&plan),
        [RestoreStatus::PathBlocked {
            key: key("", "2026")
        }]
    );
    assert_eq!(plan.manifest, None, "the file is not overwritten");
}

#[test]
fn an_ancestor_differing_only_in_case_blocks_the_restore() {
    let current = manifest(
        vec![dir("", "2026"), dir("2026", "Papers")],
        vec![trashed("2026/papers", "old.pdf", 1, 1_000)],
    );
    let plan = decide(&current, &[target("2026/papers", "old.pdf", 1_000)]);
    assert_eq!(
        statuses(&plan),
        [RestoreStatus::PathBlocked {
            key: key("2026", "Papers")
        }]
    );
    assert_eq!(plan.manifest, None);
}

#[test]
fn the_topmost_blocked_ancestor_is_reported() {
    // `a` is blocked (an exact folder and a case variant), and so is `a/b` (a file).
    let current = manifest(
        vec![dir("", "A"), dir("", "a"), file("a", "b", 9)],
        vec![trashed("a/b/c", "x.txt", 1, 1_000)],
    );
    let plan = decide(&current, &[target("a/b/c", "x.txt", 1_000)]);
    assert_eq!(
        statuses(&plan),
        [RestoreStatus::PathBlocked { key: key("", "A") }]
    );
}

#[test]
fn a_blocked_item_stays_in_the_trash_while_the_others_are_restored() {
    let current = manifest(
        vec![file("", "2026", 5)],
        vec![
            trashed("2026", "old.pdf", 1, 1_000),
            trashed("", "notes.txt", 2, 1_000),
        ],
    );
    let plan = decide(
        &current,
        &[
            target("2026", "old.pdf", 1_000),
            target("", "notes.txt", 1_000),
        ],
    );
    assert_eq!(
        statuses(&plan),
        [
            RestoreStatus::PathBlocked {
                key: key("", "2026")
            },
            restored("", "notes.txt"),
        ]
    );
    let next = plan.manifest.expect("a manifest to commit");
    assert_eq!(next.trash, [trashed("2026", "old.pdf", 1, 1_000)]);
    assert_eq!(entry(&next, "", "2026"), Some(&file("", "2026", 5)));
}

// ---------------------------------------------------------------------------------------------
// Finding items, missing blobs, and request order

#[test]
fn missing_and_repeated_items_are_not_found() {
    let current = manifest(Vec::new(), vec![trashed("", "a.txt", 1, 1_000)]);
    let plan = decide(
        &current,
        &[
            target("", "a.txt", 999),
            target("", "a.txt", 1_000),
            target("", "a.txt", 1_000),
            target("", "A.txt", 1_000),
        ],
    );
    assert_eq!(
        statuses(&plan),
        [
            RestoreStatus::NotFound,
            restored("", "a.txt"),
            RestoreStatus::NotFound,
            RestoreStatus::NotFound,
        ]
    );

    let plan = decide(&current, &[target("", "b.txt", 1_000)]);
    assert_eq!(statuses(&plan), [RestoreStatus::NotFound]);
    assert_eq!(plan.manifest, None, "nothing to commit");
}

#[test]
fn a_missing_blob_is_reported_and_left_in_the_trash() {
    let current = manifest(
        Vec::new(),
        vec![
            trashed("", "a.txt", 1, 1_000),
            trashed("", "b.txt", 2, 1_000),
        ],
    );
    let missing = BTreeSet::from([hash(1)]);
    let plan = decide_with_missing(
        &current,
        &[target("", "a.txt", 1_000), target("", "b.txt", 1_000)],
        &missing,
    );
    assert_eq!(
        statuses(&plan),
        [RestoreStatus::BlobMissing, restored("", "b.txt")]
    );
    let next = plan.manifest.expect("a manifest to commit");
    assert_eq!(next.trash, [trashed("", "a.txt", 1, 1_000)]);
    assert!(entry(&next, "", "a.txt").is_none());
}

#[test]
fn an_item_after_a_missing_blob_in_the_same_place_keeps_the_original_name() {
    let current = manifest(
        Vec::new(),
        vec![
            trashed("", "old.pdf", 1, 1_000),
            trashed("", "old.pdf", 2, 2_000),
        ],
    );
    let missing = BTreeSet::from([hash(1)]);
    let plan = decide_with_missing(
        &current,
        &[target("", "old.pdf", 1_000), target("", "old.pdf", 2_000)],
        &missing,
    );
    assert_eq!(
        statuses(&plan),
        [RestoreStatus::BlobMissing, restored("", "old.pdf")]
    );
}

#[test]
fn items_for_the_same_place_are_decided_in_request_order() {
    let current = manifest(
        Vec::new(),
        vec![
            trashed("", "old.pdf", 1, 1_000),
            trashed("", "old.pdf", 1, 2_000),
            trashed("", "old.pdf", 2, 3_000),
        ],
    );
    let plan = decide(
        &current,
        &[
            target("", "old.pdf", 1_000),
            target("", "old.pdf", 2_000),
            target("", "old.pdf", 3_000),
        ],
    );
    assert_eq!(
        statuses(&plan),
        [
            restored("", "old.pdf"),
            RestoreStatus::AlreadyPresent {
                key: key("", "old.pdf")
            },
            restored("", "old (restored).pdf"),
        ]
    );
    let next = plan.manifest.expect("a manifest to commit");
    assert_eq!(
        next.trash,
        [trashed("", "old.pdf", 1, 2_000)],
        "an already present item stays in the trash"
    );
}

// ---------------------------------------------------------------------------------------------
// The manifest to commit

#[test]
fn the_committed_manifest_is_sorted_and_keeps_the_other_trash_in_order() {
    let current = manifest(
        vec![file("", "z.txt", 9), dir("", "m")],
        vec![
            trashed("", "c.txt", 3, 3_000),
            trashed("", "a.txt", 1, 1_000),
            trashed("", "b.txt", 2, 2_000),
        ],
    );
    let next = decide(&current, &[target("", "a.txt", 1_000)])
        .manifest
        .expect("a manifest to commit");
    let keys: Vec<_> = next
        .entries
        .iter()
        .map(|entry| (entry.parent_dir.as_str(), entry.name.as_str()))
        .collect();
    assert_eq!(keys, [("", "a.txt"), ("", "m"), ("", "z.txt")]);
    assert_eq!(
        next.trash,
        [
            trashed("", "c.txt", 3, 3_000),
            trashed("", "b.txt", 2, 2_000)
        ]
    );
}

#[test]
fn the_update_time_never_goes_backwards() {
    let mut current = manifest(Vec::new(), vec![trashed("", "a.txt", 1, 1_000)]);
    current.updated_at_ms = NOW_MS + 50;
    let next = decide(&current, &[target("", "a.txt", 1_000)])
        .manifest
        .expect("a manifest to commit");
    assert_eq!(next.updated_at_ms, NOW_MS + 51);
}

#[test]
fn the_restored_time_saturates() {
    let current = manifest(Vec::new(), vec![trashed("", "a.txt", 1, i64::MAX)]);
    let next = decide(&current, &[target("", "a.txt", i64::MAX)])
        .manifest
        .expect("a manifest to commit");
    assert_eq!(
        entry(&next, "", "a.txt").map(|entry| entry.mtime_ns),
        Some(i64::MAX)
    );
}
