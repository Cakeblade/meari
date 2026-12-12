//! Contract tests for `DefaultGcPlanner`
//! (docs/modules/sync-policy/interface.md §4, docs/plans/M5.md X1·X2; M1 D5 before that).
//! Written by the lead before the implementation; workers must not edit this file.

use meari_core::builtin::DefaultGcPlanner;
use meari_core::model::{ManifestEntry, TaggedHash, TrashEntry, VaultManifest, VaultManifestView};
use meari_core::policy::{BlobListing, GcPlanInput, GcPlanOutput, GcPlanner};

/// Remote time of the run.
const NOW: i64 = 10_000_000;
const RETENTION: i64 = 1_000;
const GRACE: i64 = 500;
/// A blob date well outside the grace period.
const OLD: i64 = NOW - 10 * GRACE;

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(1, vec![byte; 4])
}

fn file(name: &str, blob: u8) -> ManifestEntry {
    ManifestEntry {
        parent_dir: String::new(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(hash(blob)),
        size: 10,
        mtime_ns: 0,
    }
}

fn folder(name: &str) -> ManifestEntry {
    ManifestEntry {
        parent_dir: String::new(),
        name: name.to_owned(),
        is_dir: true,
        blob_hash: None,
        size: 0,
        mtime_ns: 0,
    }
}

fn trash(name: &str, blob: u8, deleted_at_ms: i64) -> TrashEntry {
    TrashEntry {
        original_parent: String::new(),
        original_name: name.to_owned(),
        blob_hash: hash(blob),
        size: 10,
        deleted_at_ms,
    }
}

/// Exactly at the boundary: `deleted_at + retention == now` counts as expired.
fn expired(name: &str, blob: u8) -> TrashEntry {
    trash(name, blob, NOW - RETENTION)
}

fn fresh(name: &str, blob: u8) -> TrashEntry {
    trash(name, blob, NOW - RETENTION + 1)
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

fn blob(byte: u8, last_modified_ms: i64) -> BlobListing {
    BlobListing {
        hash: hash(byte),
        last_modified_ms,
    }
}

fn plan(vaults: &[VaultManifestView], blobs: &[BlobListing]) -> GcPlanOutput {
    DefaultGcPlanner.plan_gc(GcPlanInput {
        all_vault_manifests: vaults,
        blobs,
        remote_now_ms: NOW,
        retention_ms: RETENTION,
        grace_ms: GRACE,
    })
}

#[test]
fn pruning_drops_only_expired_trash_and_reports_only_shrinking_vaults() {
    let far_future = trash("far", 7, i64::MAX - 1);
    let vaults = [
        vault("b", vec![], vec![fresh("b1", 1), expired("b2", 2)]),
        vault(
            "a",
            vec![file("kept.txt", 9)],
            vec![
                fresh("a1", 3),
                expired("a2", 4),
                fresh("a3", 5),
                far_future.clone(),
            ],
        ),
        vault("c", vec![], vec![fresh("c1", 6)]),
    ];
    assert_eq!(
        plan(&vaults, &[]).pruned_trash_entries_per_vault,
        vec![
            (
                "a".to_owned(),
                vec![fresh("a1", 3), fresh("a3", 5), far_future]
            ),
            ("b".to_owned(), vec![fresh("b1", 1)]),
        ],
        "boundary is expired, order kept, far future never overflows, `c` is unchanged"
    );
}

#[test]
fn any_manifest_reference_protects_a_blob_even_from_expired_trash() {
    let vaults = [
        vault(
            "a",
            vec![file("here.txt", 1), folder("photos")],
            vec![fresh("recent", 3), expired("old", 4)],
        ),
        vault("b", vec![file("there.txt", 2)], vec![]),
    ];
    let blobs = [
        blob(1, OLD), // a file in vault `a`
        blob(2, OLD), // a file in another vault
        blob(3, OLD), // unexpired trash
        blob(4, OLD), // expired trash still in the manifest (its prune may have failed)
        blob(5, OLD), // nothing names it
    ];
    let output = plan(&vaults, &blobs);
    assert_eq!(output.deletable_blobs, vec![hash(5)]);
    assert_eq!(
        output.pruned_trash_entries_per_vault,
        vec![("a".to_owned(), vec![fresh("recent", 3)])],
        "the expired entry is pruned, yet its blob waits for the next listing"
    );
}

#[test]
fn grace_and_dates_decide_among_unreferenced_blobs() {
    let blobs = [
        blob(1, NOW - GRACE),     // exactly the grace period: deletable
        blob(2, NOW - GRACE + 1), // inside the grace period
        blob(3, 0),               // undated
        blob(4, -5),              // undated
        blob(5, NOW + 100),       // dated after the remote clock
        blob(6, i64::MIN),        // undated, and must not overflow
        blob(7, 1),               // the oldest possible date: deletable
    ];
    assert_eq!(plan(&[], &blobs).deletable_blobs, vec![hash(1), hash(7)]);
}

#[test]
fn deletable_blobs_are_sorted_and_unique() {
    let blobs = [blob(9, OLD), blob(5, OLD), blob(9, OLD - 1), blob(7, OLD)];
    assert_eq!(
        plan(&[], &blobs).deletable_blobs,
        vec![hash(5), hash(7), hash(9)]
    );
}

#[test]
fn only_listed_blobs_can_be_deleted() {
    // The first call of a run passes no blobs and only wants the pruned trash.
    let vaults = [vault("a", vec![], vec![expired("gone", 4)])];
    let output = plan(&vaults, &[]);
    assert!(
        output.deletable_blobs.is_empty(),
        "nothing listed, nothing to delete"
    );
    assert_eq!(
        output.pruned_trash_entries_per_vault,
        vec![("a".to_owned(), vec![])]
    );
}

#[test]
fn a_run_deletes_pruned_trash_blobs_on_its_second_call() {
    // The two calls of daemon §8: prune first, then re-read and plan the deletion.
    let before = [vault(
        "a",
        vec![file("live.txt", 1)],
        vec![expired("old", 2)],
    )];
    let blobs = [blob(1, OLD), blob(2, OLD)];
    let first = plan(&before, &blobs);
    assert!(
        first.deletable_blobs.is_empty(),
        "the trash entry still names blob 2"
    );
    let (vault_id, pruned) = first
        .pruned_trash_entries_per_vault
        .first()
        .cloned()
        .expect("vault `a` shrinks");
    let after = [vault(&vault_id, vec![file("live.txt", 1)], pruned)];
    assert_eq!(plan(&after, &blobs).deletable_blobs, vec![hash(2)]);
}

/// How the manifests name a blob in the invariant check below.
#[derive(Clone, Copy, Debug)]
enum Named {
    Nowhere,
    ByFile,
    ByFreshTrash,
    ByExpiredTrash,
}

#[test]
fn reference_safety_holds_for_every_combination() {
    // sync-policy §4: a blob is deletable exactly when no entry and no trash entry (expired or
    // not) names it, its date is positive, and the grace period has passed on the remote clock.
    let names = [
        Named::Nowhere,
        Named::ByFile,
        Named::ByFreshTrash,
        Named::ByExpiredTrash,
    ];
    let dates = [
        (OLD, true),
        (NOW - GRACE, true),
        (NOW - GRACE + 1, false),
        (0, false),
        (NOW + 1, false),
    ];
    for named in names {
        for (date, old_enough) in dates {
            let (entries, trashed) = match named {
                Named::Nowhere => (vec![], vec![]),
                Named::ByFile => (vec![file("f", 1)], vec![]),
                Named::ByFreshTrash => (vec![], vec![fresh("t", 1)]),
                Named::ByExpiredTrash => (vec![], vec![expired("t", 1)]),
            };
            let vaults = [vault("v", entries, trashed)];
            let deletable = plan(&vaults, &[blob(1, date)]).deletable_blobs;
            let expected = matches!(named, Named::Nowhere) && old_enough;
            assert_eq!(
                deletable == vec![hash(1)],
                expected,
                "{named:?} dated {date}: {deletable:?}"
            );
            assert!(
                deletable.is_empty() || expected,
                "{named:?} dated {date}: only blob 1 could ever be deletable"
            );
        }
    }
}
