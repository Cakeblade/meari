//! Contract tests for the pure decisions of a sync round
//! (docs/modules/daemon/interface.md §5, docs/plans/M2.md M2-d d-01, K1, K5, K9, U5).

use std::collections::BTreeMap;

use meari_core::builtin::DefaultPathFilter;
use meari_core::daemon::IgnoreReason;
use meari_core::index::IndexMutation;
use meari_core::model::{
    EntryKey, EntryRecord, ManifestEntry, NodeSnapshot, SyncStatus, TaggedHash, TrashEntry,
    VaultManifest,
};
use meari_core::names::{NameProblem, NameRules};
use meari_core::policy::{ConflictOp, DownloadOp, HoldReason, SyncPlan, TrashOp, UploadOp};
use meari_engine::local::scan::{ExcludeReason, ExcludedEntry};
use meari_engine::round::{
    Applied, ApprovalReason, ConflictResult, ExclusionInput, LocalResult, RoundError, SkipReason,
    SkippedEntry, approval_token, base_snapshots, empty_side_reasons, exclusions, index_mutations,
    next_manifest, remote_snapshots,
};

const VAULT: &str = "papers";

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(1, vec![byte; 32])
}

fn file(parent: &str, name: &str, byte: u8) -> NodeSnapshot {
    NodeSnapshot {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        content_hash: Some(hash(byte)),
        size: 100 + u64::from(byte),
        mtime_ns: 1_000 + i64::from(byte),
    }
}

fn dir(parent: &str, name: &str) -> NodeSnapshot {
    NodeSnapshot {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: true,
        content_hash: None,
        size: 0,
        mtime_ns: 0,
    }
}

fn manifest_entry(snapshot: &NodeSnapshot) -> ManifestEntry {
    ManifestEntry {
        parent_dir: snapshot.parent_dir.clone(),
        name: snapshot.name.clone(),
        is_dir: snapshot.is_dir,
        blob_hash: snapshot.content_hash.clone(),
        size: snapshot.size,
        mtime_ns: snapshot.mtime_ns,
    }
}

fn manifest(entries: &[NodeSnapshot], trash: Vec<TrashEntry>, updated_at_ms: i64) -> VaultManifest {
    VaultManifest {
        updated_at_ms,
        writer_device: "other-device".to_owned(),
        entries: entries.iter().map(manifest_entry).collect(),
        trash,
    }
}

fn trash_of(snapshot: &NodeSnapshot, deleted_at_ms: i64) -> Option<TrashEntry> {
    Some(TrashEntry {
        original_parent: snapshot.parent_dir.clone(),
        original_name: snapshot.name.clone(),
        blob_hash: snapshot.content_hash.clone()?,
        size: snapshot.size,
        deleted_at_ms,
    })
}

/// The index row recorded for an agreed entry: Base and local hash equal, status Synced.
fn synced(snapshot: &NodeSnapshot) -> EntryRecord {
    EntryRecord {
        parent_dir: snapshot.parent_dir.clone(),
        name: snapshot.name.clone(),
        is_dir: snapshot.is_dir,
        base_hash: snapshot.content_hash.clone(),
        local_hash: snapshot.content_hash.clone(),
        size: snapshot.size,
        mtime_ns: snapshot.mtime_ns,
        status: SyncStatus::Synced,
    }
}

fn remove(parent: &str, name: &str) -> IndexMutation {
    IndexMutation::Remove {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
    }
}

fn key(parent: &str, name: &str) -> EntryKey {
    EntryKey::new(parent, name)
}

fn skipped(parent: &str, name: &str, reason: SkipReason) -> SkippedEntry {
    SkippedEntry {
        key: key(parent, name),
        reason,
    }
}

fn keys(entries: &[NodeSnapshot]) -> Vec<EntryKey> {
    entries.iter().map(NodeSnapshot::key).collect()
}

// ---------------------------------------------------------------------------------------------
// Conversions

#[test]
fn remote_and_base_snapshots_carry_the_agreed_hash() {
    let notes = file("", "notes.txt", 1);
    let docs = dir("", "docs");
    let remote = remote_snapshots(&manifest(&[docs.clone(), notes.clone()], Vec::new(), 1));
    assert_eq!(remote, vec![docs.clone(), notes.clone()]);

    // Base is what was agreed: the base hash, not the local hash of an edit in progress.
    let mut edited = synced(&notes);
    edited.local_hash = Some(hash(9));
    edited.status = SyncStatus::Dirty;
    let base = base_snapshots(&[edited, synced(&docs)]);
    assert_eq!(base, vec![docs, notes], "key order, base hash");
}

// ---------------------------------------------------------------------------------------------
// Next manifest (K1, R7, R10, R11)

#[test]
fn next_manifest_applies_uploads_trash_and_conflict_copies() {
    let docs = dir("", "docs");
    let old = file("docs", "old.md", 1);
    let notes_v1 = file("", "notes.txt", 2);
    let remote_plan = file("docs", "plan.md", 6);
    let gone = dir("", "gone");
    let earlier_trash = trash_of(&file("", "ancient.txt", 7), 10).expect("hashed");
    let previous = manifest(
        &[
            docs.clone(),
            gone.clone(),
            notes_v1,
            old.clone(),
            remote_plan.clone(),
        ],
        vec![earlier_trash.clone()],
        1_000,
    );

    let added = file("docs", "new.md", 3);
    let notes_v2 = file("", "notes.txt", 4);
    let local_plan = file("docs", "plan.md", 5);
    let plan = SyncPlan {
        uploads: vec![
            UploadOp {
                entry: notes_v2.clone(),
            },
            UploadOp {
                entry: added.clone(),
            },
        ],
        remote_trash_moves: vec![TrashOp { entry: gone }, TrashOp { entry: old.clone() }],
        conflicts: vec![ConflictOp {
            local_entry: local_plan.clone(),
            remote_entry: remote_plan.clone(),
            conflict_copy_name: "plan (dev).md".to_owned(),
        }],
        // Operations that do not touch the remote side leave the manifest alone.
        downloads: vec![DownloadOp {
            entry: file("", "elsewhere.txt", 8),
        }],
        local_deletes: vec![key("", "local-only.txt")],
        base_only_updates: vec![file("", "touched.txt", 9)],
        base_removals: vec![key("", "both-deleted.txt")],
    };

    let next = next_manifest(&previous, &plan, "dev", 5_000).expect("next manifest");

    let copy = NodeSnapshot {
        name: "plan (dev).md".to_owned(),
        ..local_plan
    };
    assert_eq!(
        next,
        VaultManifest {
            updated_at_ms: 5_000,
            writer_device: "dev".to_owned(),
            entries: vec![
                manifest_entry(&docs),
                manifest_entry(&notes_v2),
                manifest_entry(&added),
                manifest_entry(&copy),
                manifest_entry(&remote_plan),
            ],
            // Folders are only removed (R7); files keep their content in the trash.
            trash: vec![earlier_trash, trash_of(&old, 5_000).expect("hashed")],
        }
    );
}

#[test]
fn next_manifest_time_always_moves_forward() {
    // A later write must differ from the one it replaces even when the clock lags, because
    // R2 gives equal content an equal ETag (K1).
    let previous = manifest(&[], Vec::new(), 9_000);
    let plan = SyncPlan {
        uploads: vec![UploadOp {
            entry: file("", "a.txt", 1),
        }],
        ..SyncPlan::default()
    };
    assert_eq!(
        next_manifest(&previous, &plan, "dev", 5_000)
            .expect("next")
            .updated_at_ms,
        9_001
    );
    assert_eq!(
        next_manifest(&previous, &plan, "dev", 12_000)
            .expect("next")
            .updated_at_ms,
        12_000
    );
    let saturated = manifest(&[], Vec::new(), i64::MAX);
    assert_eq!(
        next_manifest(&saturated, &plan, "dev", 0)
            .expect("next")
            .updated_at_ms,
        i64::MAX
    );
}

#[test]
fn type_change_trashes_the_file_before_adding_the_folder() {
    // R11: a local folder replaced a remote file at the same key.
    let old_file = file("", "x", 1);
    let previous = manifest(std::slice::from_ref(&old_file), Vec::new(), 1);
    let plan = SyncPlan {
        uploads: vec![UploadOp {
            entry: dir("", "x"),
        }],
        remote_trash_moves: vec![TrashOp {
            entry: old_file.clone(),
        }],
        ..SyncPlan::default()
    };
    let next = next_manifest(&previous, &plan, "dev", 50).expect("next");
    assert_eq!(next.entries, vec![manifest_entry(&dir("", "x"))]);
    assert_eq!(next.trash, vec![trash_of(&old_file, 50).expect("hashed")]);
}

#[test]
fn files_without_a_hash_cannot_enter_the_manifest() {
    let unhashed = NodeSnapshot {
        content_hash: None,
        ..file("", "busy.txt", 1)
    };
    let previous = manifest(std::slice::from_ref(&unhashed), Vec::new(), 1);
    for plan in [
        SyncPlan {
            uploads: vec![UploadOp {
                entry: unhashed.clone(),
            }],
            ..SyncPlan::default()
        },
        SyncPlan {
            remote_trash_moves: vec![TrashOp {
                entry: unhashed.clone(),
            }],
            ..SyncPlan::default()
        },
    ] {
        let result = next_manifest(&previous, &plan, "dev", 2);
        assert!(
            matches!(&result, Err(RoundError::MissingHash(found)) if *found == key("", "busy.txt")),
            "{result:?}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Exclusions (K5)

fn input<'a>(
    local_excluded: &'a [ExcludedEntry],
    local: &'a [NodeSnapshot],
    base: &'a [NodeSnapshot],
    remote: &'a [NodeSnapshot],
    rules: NameRules,
) -> ExclusionInput<'a> {
    ExclusionInput {
        vault_id: VAULT,
        local_excluded,
        local,
        base,
        remote,
        filter: &DefaultPathFilter,
        rules,
    }
}

#[test]
fn local_exclusions_remove_the_key_and_its_subtree_on_every_side() {
    let local_excluded = [
        ExcludedEntry {
            key: key("", "venv"),
            reason: ExcludeReason::Filtered(IgnoreReason::DevArtifactMarker),
        },
        ExcludedEntry {
            key: key("", "link"),
            reason: ExcludeReason::Symlink,
        },
        ExcludedEntry {
            key: key("", "locked"),
            reason: ExcludeReason::UnreadableDir,
        },
    ];
    let keep = file("", "keep.txt", 1);
    let local = [keep.clone()];
    let base = [
        dir("", "venv"),
        dir("venv", "lib"),
        file("venv/lib", "site.py", 2),
        file("", "link", 3),
        keep.clone(),
    ];
    let remote = [
        dir("", "locked"),
        file("locked", "a.txt", 4),
        dir("", "venv"),
        file("venv/lib", "site.py", 2),
        keep.clone(),
    ];

    let result = exclusions(input(
        &local_excluded,
        &local,
        &base,
        &remote,
        NameRules::Portable,
    ));

    assert_eq!(result.retain(&local), vec![keep.clone()]);
    assert_eq!(result.retain(&base), vec![keep.clone()]);
    assert_eq!(result.retain(&remote), vec![keep]);
    // Filtered items are intentional; links and unreadable folders are reported.
    assert_eq!(
        result.skipped,
        vec![
            skipped("", "link", SkipReason::Symlink),
            skipped("", "locked", SkipReason::Unreadable),
        ]
    );
}

#[test]
fn a_marker_on_any_side_excludes_the_folder_everywhere() {
    // The marker exists only remotely; excluding on one side alone would trash the folder.
    let local = [
        dir("", "proj"),
        file("proj", "a.py", 1),
        file("", "ok.txt", 2),
    ];
    let base = [
        dir("", "proj"),
        file("proj", "a.py", 1),
        file("", "ok.txt", 2),
    ];
    let remote = [
        dir("", "proj"),
        file("proj", "a.py", 1),
        file("proj", "pyvenv.cfg", 3),
        file("", "ok.txt", 2),
        file("", "Thumbs.db", 4),
    ];

    let result = exclusions(input(&[], &local, &base, &remote, NameRules::Portable));

    for side in [&local[..], &base[..], &remote[..]] {
        assert_eq!(keys(&result.retain(side)), vec![key("", "ok.txt")]);
    }
    assert_eq!(result.skipped, Vec::<SkippedEntry>::new());
    assert!(result.excludes(&key("", "proj")));
    assert!(result.excludes(&key("proj", "a.py")));
    assert!(result.excludes(&key("", "Thumbs.db")));
}

#[test]
fn markers_and_folders_listed_on_different_sides_still_meet() {
    // The folder entry exists only in the Base, its marker only in the remote listing.
    // Markers are pooled across the sides before any folder is judged (K5).
    let base = [dir("", "proj"), file("proj", "a.py", 1)];
    let remote = [file("proj", "pyvenv.cfg", 2), file("proj", "a.py", 1)];
    let result = exclusions(input(&[], &[], &base, &remote, NameRules::Portable));
    assert!(result.excludes(&key("", "proj")));
    assert_eq!(result.retain(&base), Vec::<NodeSnapshot>::new());
    assert_eq!(result.retain(&remote), Vec::<NodeSnapshot>::new());
}

#[test]
fn remote_names_this_os_cannot_store_are_excluded_and_reported() {
    let remote = [
        file("", "a:b.txt", 1),
        dir("", "CON"),
        file("CON", "x.txt", 2),
        file("weird:dir", "inside.txt", 3),
        file("", "ok.txt", 4),
    ];

    let windows = exclusions(input(&[], &[], &[], &remote, NameRules::Windows));
    assert_eq!(keys(&windows.retain(&remote)), vec![key("", "ok.txt")]);
    // A bad folder name in a parent path is reported once, at the folder.
    assert_eq!(
        windows.skipped,
        vec![
            skipped(
                "",
                "CON",
                SkipReason::InvalidName(NameProblem::ReservedDeviceName)
            ),
            skipped(
                "",
                "a:b.txt",
                SkipReason::InvalidName(NameProblem::ReservedCharacter(':'))
            ),
            skipped(
                "",
                "weird:dir",
                SkipReason::InvalidName(NameProblem::ReservedCharacter(':'))
            ),
        ]
    );

    let portable = exclusions(input(&[], &[], &[], &remote, NameRules::Portable));
    assert_eq!(portable.retain(&remote), remote.to_vec());
    assert_eq!(portable.skipped, Vec::<SkippedEntry>::new());
}

#[test]
fn remote_names_differing_only_in_case_are_excluded_on_windows() {
    let remote = [
        file("docs", "Report.txt", 1),
        file("docs", "report.txt", 2),
        file("docs", "other.txt", 3),
        file("", "report.txt", 4),
    ];

    let windows = exclusions(input(&[], &[], &[], &remote, NameRules::Windows));
    // `retain` keeps the input order; a different folder is a different name space.
    assert_eq!(
        keys(&windows.retain(&remote)),
        vec![key("docs", "other.txt"), key("", "report.txt")]
    );
    assert_eq!(
        windows.skipped,
        vec![
            skipped("docs", "Report.txt", SkipReason::CaseCollision),
            skipped("docs", "report.txt", SkipReason::CaseCollision),
        ]
    );

    let portable = exclusions(input(&[], &[], &[], &remote, NameRules::Portable));
    assert_eq!(portable.retain(&remote).len(), 4);
}

#[test]
fn a_case_only_rename_is_not_a_collision() {
    // Renaming report.txt to Report.txt on Windows: the remote still has one name.
    let local = [file("", "Report.txt", 1)];
    let base = [file("", "report.txt", 1)];
    let remote = [file("", "report.txt", 1)];
    let result = exclusions(input(&[], &local, &base, &remote, NameRules::Windows));
    assert_eq!(result.retain(&local), local.to_vec());
    assert_eq!(result.retain(&remote), remote.to_vec());
    assert_eq!(result.skipped, Vec::<SkippedEntry>::new());
}

#[test]
fn exclusion_covers_descendants_by_path_component() {
    let local_excluded = [ExcludedEntry {
        key: key("", "a"),
        reason: ExcludeReason::Symlink,
    }];
    let result = exclusions(input(&local_excluded, &[], &[], &[], NameRules::Portable));
    assert!(result.excludes(&key("", "a")));
    assert!(result.excludes(&key("a", "b")));
    assert!(result.excludes(&key("a/b", "c")));
    assert!(
        !result.excludes(&key("", "ab")),
        "a shared prefix is not a parent"
    );
    assert!(!result.excludes(&key("ab", "c")));
    assert!(!result.excludes(&key("", "b")));
}

// ---------------------------------------------------------------------------------------------
// Approval (U5)

#[test]
fn an_empty_side_needs_approval_only_when_the_base_has_entries() {
    assert_eq!(empty_side_reasons(0, 0, 0), Vec::<ApprovalReason>::new());
    assert_eq!(empty_side_reasons(5, 3, 4), Vec::<ApprovalReason>::new());
    assert_eq!(
        empty_side_reasons(5, 0, 4),
        vec![ApprovalReason::EmptyLocal { base_count: 5 }]
    );
    assert_eq!(
        empty_side_reasons(5, 3, 0),
        vec![ApprovalReason::EmptyRemote { base_count: 5 }]
    );
    assert_eq!(
        empty_side_reasons(5, 0, 0),
        vec![
            ApprovalReason::EmptyLocal { base_count: 5 },
            ApprovalReason::EmptyRemote { base_count: 5 },
        ]
    );
}

fn mass_delete() -> ApprovalReason {
    ApprovalReason::Hold {
        reason: HoldReason::MassDelete,
        affected_count: 3,
        affected_bytes: 300,
        summary_path: "docs".to_owned(),
    }
}

fn risky_plan() -> SyncPlan {
    SyncPlan {
        local_deletes: vec![key("docs", "a.md"), key("docs", "b.md")],
        remote_trash_moves: vec![TrashOp {
            entry: file("docs", "c.md", 1),
        }],
        uploads: vec![UploadOp {
            entry: file("", "new.txt", 2),
        }],
        ..SyncPlan::default()
    }
}

#[test]
fn approval_token_pins_the_exact_plan() {
    let token = approval_token(&[mass_delete()], &risky_plan());
    assert_eq!(token.len(), 12);
    assert!(
        token
            .chars()
            .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase()),
        "{token}"
    );
    assert_eq!(
        approval_token(&[mass_delete()], &risky_plan()),
        token,
        "deterministic"
    );

    let mut reordered = risky_plan();
    reordered.local_deletes.reverse();
    assert_eq!(
        approval_token(&[mass_delete()], &reordered),
        token,
        "order does not matter"
    );

    // One more file affected: a new token, so an approval cannot cover a changed plan.
    let mut grown = risky_plan();
    grown.local_deletes.push(key("docs", "d.md"));
    assert_ne!(approval_token(&[mass_delete()], &grown), token);

    // The same key under a different operation is a different plan.
    let mut moved = risky_plan();
    moved.local_deletes = vec![key("docs", "a.md")];
    moved.uploads.push(UploadOp {
        entry: file("docs", "b.md", 9),
    });
    assert_ne!(approval_token(&[mass_delete()], &moved), token);

    assert_ne!(
        approval_token(
            &[mass_delete(), ApprovalReason::EmptyLocal { base_count: 9 }],
            &risky_plan()
        ),
        token,
        "a different set of reasons"
    );

    // Base-only bookkeeping changes nothing on disk or in the bucket.
    let mut bookkeeping = risky_plan();
    bookkeeping.base_only_updates = vec![file("", "touched.txt", 3)];
    assert_eq!(approval_token(&[mass_delete()], &bookkeeping), token);
}

// ---------------------------------------------------------------------------------------------
// Index mutations (K9, new Base = agreed only)

#[test]
fn remote_side_and_bookkeeping_changes_update_the_index_without_local_work() {
    let uploaded = file("docs", "new.md", 1);
    let touched = file("", "touched.txt", 2);
    let plan = SyncPlan {
        uploads: vec![UploadOp {
            entry: uploaded.clone(),
        }],
        base_only_updates: vec![touched.clone()],
        remote_trash_moves: vec![TrashOp {
            entry: file("", "trashed.txt", 3),
        }],
        base_removals: vec![key("", "both-gone.txt")],
        ..SyncPlan::default()
    };

    // Removals first, then upserts, each in key order; sizes and times are the scan's (K9).
    assert_eq!(
        index_mutations(&plan, &Applied::default()),
        vec![
            remove("", "both-gone.txt"),
            remove("", "trashed.txt"),
            IndexMutation::Upsert(synced(&touched)),
            IndexMutation::Upsert(synced(&uploaded)),
        ]
    );
}

#[test]
fn local_changes_are_recorded_only_when_they_happened() {
    let downloaded = file("", "fetched.txt", 1);
    let kept = file("", "kept.txt", 2);
    let failed = file("", "failed.txt", 3);
    let missing = file("", "never-tried.txt", 4);
    let folder = dir("", "figures");
    let plan = SyncPlan {
        downloads: vec![
            DownloadOp {
                entry: downloaded.clone(),
            },
            DownloadOp {
                entry: kept.clone(),
            },
            DownloadOp {
                entry: failed.clone(),
            },
            DownloadOp { entry: missing },
            DownloadOp {
                entry: folder.clone(),
            },
        ],
        local_deletes: vec![key("", "deleted.txt"), key("", "edited-again.txt")],
        ..SyncPlan::default()
    };
    let applied = Applied {
        downloads: BTreeMap::from([
            (
                downloaded.key(),
                LocalResult::Written {
                    size: 777,
                    mtime_ns: 888,
                },
            ),
            (kept.key(), LocalResult::Changed),
            (failed.key(), LocalResult::Failed("disk full".to_owned())),
            (folder.key(), LocalResult::Done),
        ]),
        local_deletes: BTreeMap::from([
            (key("", "deleted.txt"), LocalResult::Done),
            (key("", "edited-again.txt"), LocalResult::Changed),
        ]),
        conflicts: BTreeMap::new(),
    };

    // A download records what landed on disk, not the remote's size and time (K9).
    let landed = NodeSnapshot {
        size: 777,
        mtime_ns: 888,
        ..downloaded
    };
    assert_eq!(
        index_mutations(&plan, &applied),
        vec![
            remove("", "deleted.txt"),
            IndexMutation::Upsert(synced(&landed)),
            IndexMutation::Upsert(synced(&folder)),
        ]
    );
}

#[test]
fn conflicts_record_the_copy_and_the_original_separately() {
    let local = file("docs", "plan.md", 5);
    let remote = file("docs", "plan.md", 6);
    let conflict = |name: &str| ConflictOp {
        local_entry: NodeSnapshot {
            name: name.to_owned(),
            ..local.clone()
        },
        remote_entry: NodeSnapshot {
            name: name.to_owned(),
            ..remote.clone()
        },
        conflict_copy_name: name.replace(".md", " (dev).md"),
    };
    let plan = SyncPlan {
        conflicts: vec![conflict("a.md"), conflict("b.md"), conflict("c.md")],
        ..SyncPlan::default()
    };
    let applied = Applied {
        conflicts: BTreeMap::from([
            (
                key("docs", "a.md"),
                ConflictResult {
                    rename: LocalResult::Done,
                    download: LocalResult::Written {
                        size: 50,
                        mtime_ns: 60,
                    },
                },
            ),
            (
                key("docs", "b.md"),
                ConflictResult {
                    rename: LocalResult::Done,
                    download: LocalResult::Failed("connection reset".to_owned()),
                },
            ),
            (
                key("docs", "c.md"),
                ConflictResult {
                    rename: LocalResult::Changed,
                    download: LocalResult::Changed,
                },
            ),
        ]),
        ..Applied::default()
    };

    let copy = |name: &str| NodeSnapshot {
        name: name.to_owned(),
        ..local.clone()
    };
    let original_a = NodeSnapshot {
        name: "a.md".to_owned(),
        size: 50,
        mtime_ns: 60,
        ..remote.clone()
    };
    // b.md: the copy holds the local content; the original keeps its old Base, so the next
    // round restores the remote version. c.md: nothing moved, nothing recorded.
    assert_eq!(
        index_mutations(&plan, &applied),
        vec![
            IndexMutation::Upsert(synced(&copy("a (dev).md"))),
            IndexMutation::Upsert(synced(&original_a)),
            IndexMutation::Upsert(synced(&copy("b (dev).md"))),
        ]
    );
}

#[test]
fn a_conflict_with_a_remote_folder_records_the_folder() {
    // R11: local file edited, remote turned the same key into a folder. The local file moves
    // to the copy name and the folder is created at the original key.
    let local = file("", "x", 1);
    let plan = SyncPlan {
        conflicts: vec![ConflictOp {
            local_entry: local.clone(),
            remote_entry: dir("", "x"),
            conflict_copy_name: "x (dev)".to_owned(),
        }],
        ..SyncPlan::default()
    };
    let applied = Applied {
        conflicts: BTreeMap::from([(
            key("", "x"),
            ConflictResult {
                rename: LocalResult::Done,
                download: LocalResult::Done,
            },
        )]),
        ..Applied::default()
    };
    let copy = NodeSnapshot {
        name: "x (dev)".to_owned(),
        ..local
    };
    assert_eq!(
        index_mutations(&plan, &applied),
        vec![
            IndexMutation::Upsert(synced(&dir("", "x"))),
            IndexMutation::Upsert(synced(&copy)),
        ]
    );
}

#[test]
fn a_type_change_removes_before_it_adds() {
    let plan = SyncPlan {
        local_deletes: vec![key("", "x")],
        downloads: vec![DownloadOp {
            entry: dir("", "x"),
        }],
        ..SyncPlan::default()
    };
    let applied = Applied {
        downloads: BTreeMap::from([(key("", "x"), LocalResult::Done)]),
        local_deletes: BTreeMap::from([(key("", "x"), LocalResult::Done)]),
        conflicts: BTreeMap::new(),
    };
    assert_eq!(
        index_mutations(&plan, &applied),
        vec![
            remove("", "x"),
            IndexMutation::Upsert(synced(&dir("", "x")))
        ]
    );
}
