//! Contract tests for `DefaultSyncPlanner`
//! (docs/modules/sync-policy/interface.md §2 rules R1–R12, docs/plans/M1.md M1-b).
//!
//! b-01: file entries. b-02: folders, R6 subtree consistency, file<->folder type changes (D3).
//! b-03: safety brake Hold (docs/plans/M1.md D2).

use std::sync::Arc;

use meari_core::builtin::{DefaultConflictNamer, DefaultSyncPlanner};
use meari_core::model::{EntryKey, NodeSnapshot, TaggedHash};
use meari_core::policy::{
    HoldReason, SafetyThresholds, SyncPlan, SyncPlanInput, SyncPlanOutput, SyncPlanner,
};

/// State of one key on one side: absent, a file with content A or B, or a folder.
#[derive(Clone, Copy, Debug)]
enum State {
    Absent,
    A,
    B,
    Dir,
}

/// The operation expected for one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Nothing,
    Upload,
    Download,
    LocalDelete,
    RemoteTrash,
    Conflict,
    BaseOnly,
    BaseRemoval,
}

use State::{A, Absent, B, Dir};

/// (Base, Local, Remote) -> expected operation.
/// Mirrors sync-policy/overview.md §4 and interface.md rules R3 (base only), R9 (edit beats delete).
const TABLE: [(State, State, State, Op); 27] = [
    // Base absent
    (Absent, Absent, Absent, Op::Nothing),
    (Absent, Absent, A, Op::Download),
    (Absent, Absent, B, Op::Download),
    (Absent, A, Absent, Op::Upload),
    (Absent, A, A, Op::BaseOnly),
    (Absent, A, B, Op::Conflict),
    (Absent, B, Absent, Op::Upload),
    (Absent, B, A, Op::Conflict),
    (Absent, B, B, Op::BaseOnly),
    // Base A
    (A, Absent, Absent, Op::BaseRemoval),
    (A, Absent, A, Op::RemoteTrash),
    (A, Absent, B, Op::Download), // R9: remote edit survives local delete
    (A, A, Absent, Op::LocalDelete),
    (A, A, A, Op::Nothing),
    (A, A, B, Op::Download),
    (A, B, Absent, Op::Upload), // R9: local edit survives remote delete
    (A, B, A, Op::Upload),
    (A, B, B, Op::BaseOnly),
    // Base B
    (B, Absent, Absent, Op::BaseRemoval),
    (B, Absent, A, Op::Download),
    (B, Absent, B, Op::RemoteTrash),
    (B, A, Absent, Op::Upload),
    (B, A, A, Op::BaseOnly),
    (B, A, B, Op::Upload),
    (B, B, Absent, Op::LocalDelete),
    (B, B, A, Op::Download),
    (B, B, B, Op::Nothing),
];

/// Rows with a folder on at least one side (the 37 combinations not in `TABLE`).
/// Folders compare by existence (R1). A one-sided file<->folder change replaces the entry and
/// trashes the side that disappears (D3, applied in R8 order). Local folder vs remote file with
/// both sides changed is out of M1 scope and gets no operation (D3 ii).
/// Expected operations are listed in `ops_for` order.
const DIR_TABLE: [(State, State, State, &[Op]); 37] = [
    // Base absent
    (Absent, Absent, Dir, &[Op::Download]),
    (Absent, A, Dir, &[Op::Conflict]),
    (Absent, B, Dir, &[Op::Conflict]),
    (Absent, Dir, Absent, &[Op::Upload]),
    (Absent, Dir, A, &[]),
    (Absent, Dir, B, &[]),
    (Absent, Dir, Dir, &[Op::BaseOnly]),
    // Base file A
    (A, Absent, Dir, &[Op::Download]),
    (A, A, Dir, &[Op::Download, Op::LocalDelete]),
    (A, B, Dir, &[Op::Conflict]),
    (A, Dir, Absent, &[Op::Upload]),
    (A, Dir, A, &[Op::Upload, Op::RemoteTrash]),
    (A, Dir, B, &[]),
    (A, Dir, Dir, &[Op::BaseOnly]),
    // Base file B
    (B, Absent, Dir, &[Op::Download]),
    (B, A, Dir, &[Op::Conflict]),
    (B, B, Dir, &[Op::Download, Op::LocalDelete]),
    (B, Dir, Absent, &[Op::Upload]),
    (B, Dir, A, &[]),
    (B, Dir, B, &[Op::Upload, Op::RemoteTrash]),
    (B, Dir, Dir, &[Op::BaseOnly]),
    // Base folder
    (Dir, Absent, Absent, &[Op::BaseRemoval]),
    (Dir, Absent, A, &[Op::Download]),
    (Dir, Absent, B, &[Op::Download]),
    (Dir, Absent, Dir, &[Op::RemoteTrash]), // R7: a folder trash only leaves the active list
    (Dir, A, Absent, &[Op::Upload]),
    (Dir, A, A, &[Op::BaseOnly]),
    (Dir, A, B, &[Op::Conflict]),
    (Dir, A, Dir, &[Op::Upload, Op::RemoteTrash]),
    (Dir, B, Absent, &[Op::Upload]),
    (Dir, B, A, &[Op::Conflict]),
    (Dir, B, B, &[Op::BaseOnly]),
    (Dir, B, Dir, &[Op::Upload, Op::RemoteTrash]),
    (Dir, Dir, Absent, &[Op::LocalDelete]),
    (Dir, Dir, A, &[Op::Download, Op::LocalDelete]),
    (Dir, Dir, B, &[Op::Download, Op::LocalDelete]),
    (Dir, Dir, Dir, &[]),
];

// Each side uses a different mtime so that R1 (mtime is not compared) is exercised everywhere.
const BASE_MTIME: i64 = 1;
const LOCAL_MTIME: i64 = 2;
const REMOTE_MTIME: i64 = 3;

fn file_at(parent_dir: &str, name: &str, content: u8, mtime_ns: i64) -> NodeSnapshot {
    NodeSnapshot {
        parent_dir: parent_dir.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        content_hash: Some(TaggedHash::new(1, vec![content; 4])),
        size: 100 + u64::from(content),
        mtime_ns,
    }
}

fn dir_at(parent_dir: &str, name: &str, mtime_ns: i64) -> NodeSnapshot {
    NodeSnapshot {
        parent_dir: parent_dir.to_owned(),
        name: name.to_owned(),
        is_dir: true,
        content_hash: None,
        size: 0,
        mtime_ns,
    }
}

fn file(name: &str, content: u8, mtime_ns: i64) -> NodeSnapshot {
    file_at("", name, content, mtime_ns)
}

fn snapshot(name: &str, state: State, mtime_ns: i64) -> Option<NodeSnapshot> {
    match state {
        Absent => None,
        A => Some(file(name, 1, mtime_ns)),
        B => Some(file(name, 2, mtime_ns)),
        Dir => Some(dir_at("", name, mtime_ns)),
    }
}

fn upload_keys(plan: &SyncPlan) -> Vec<EntryKey> {
    plan.uploads.iter().map(|op| op.entry.key()).collect()
}

fn download_keys(plan: &SyncPlan) -> Vec<EntryKey> {
    plan.downloads.iter().map(|op| op.entry.key()).collect()
}

fn trash_keys(plan: &SyncPlan) -> Vec<EntryKey> {
    plan.remote_trash_moves
        .iter()
        .map(|op| op.entry.key())
        .collect()
}

const UNLIMITED: usize = usize::MAX;

fn limits(create: usize, upload_bytes: u64, delete: usize) -> SafetyThresholds {
    SafetyThresholds {
        max_batch_create_count: create,
        max_batch_upload_bytes: upload_bytes,
        max_batch_delete_count: delete,
    }
}

fn plan_output(
    base: &[NodeSnapshot],
    local: &[NodeSnapshot],
    remote: &[NodeSnapshot],
    safety_limits: SafetyThresholds,
) -> SyncPlanOutput {
    plan_output_with_excluded(base, local, remote, safety_limits, &[])
}

fn plan_output_with_excluded(
    base: &[NodeSnapshot],
    local: &[NodeSnapshot],
    remote: &[NodeSnapshot],
    safety_limits: SafetyThresholds,
    excluded_keys: &[EntryKey],
) -> SyncPlanOutput {
    DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer)).plan(SyncPlanInput {
        vault_id: "vault",
        device_name: "dev",
        local_entries: local,
        base_entries: base,
        remote_entries: remote,
        safety_limits,
        excluded_keys,
    })
}

fn plan(base: &[NodeSnapshot], local: &[NodeSnapshot], remote: &[NodeSnapshot]) -> SyncPlan {
    plan_with_excluded(base, local, remote, &[])
}

#[expect(clippy::panic, reason = "test helper fails on unexpected Hold")]
fn plan_with_excluded(
    base: &[NodeSnapshot],
    local: &[NodeSnapshot],
    remote: &[NodeSnapshot],
    excluded_keys: &[EntryKey],
) -> SyncPlan {
    match plan_output_with_excluded(
        base,
        local,
        remote,
        limits(UNLIMITED, u64::MAX, UNLIMITED),
        excluded_keys,
    ) {
        SyncPlanOutput::Ready(plan) => plan,
        SyncPlanOutput::Hold { reason, .. } => panic!("unexpected hold: {reason:?}"),
    }
}

/// Every operation the plan emits for `name`, one item per occurrence.
fn ops_for(plan: &SyncPlan, name: &str) -> Vec<Op> {
    let mut ops = Vec::new();
    for op in &plan.uploads {
        if op.entry.name == name {
            ops.push(Op::Upload);
        }
    }
    for op in &plan.downloads {
        if op.entry.name == name {
            ops.push(Op::Download);
        }
    }
    for key in &plan.local_deletes {
        if key.name == name {
            ops.push(Op::LocalDelete);
        }
    }
    for op in &plan.remote_trash_moves {
        if op.entry.name == name {
            ops.push(Op::RemoteTrash);
        }
    }
    for op in &plan.conflicts {
        if op.local_entry.name == name {
            ops.push(Op::Conflict);
        }
    }
    for entry in &plan.base_only_updates {
        if entry.name == name {
            ops.push(Op::BaseOnly);
        }
    }
    for key in &plan.base_removals {
        if key.name == name {
            ops.push(Op::BaseRemoval);
        }
    }
    ops
}

fn expected_ops(op: Op) -> Vec<Op> {
    if op == Op::Nothing {
        Vec::new()
    } else {
        vec![op]
    }
}

/// Total number of operations in the plan. Catches extra operations under other names,
/// e.g. a conflict copy also pushed to `uploads` (R10).
fn op_count(plan: &SyncPlan) -> usize {
    plan.uploads.len()
        + plan.downloads.len()
        + plan.local_deletes.len()
        + plan.remote_trash_moves.len()
        + plan.conflicts.len()
        + plan.base_only_updates.len()
        + plan.base_removals.len()
}

/// Checks that each operation carries the right snapshot (R3, R10 and the payload rules).
fn check_payload(
    plan: &SyncPlan,
    op: Op,
    local: Option<&NodeSnapshot>,
    remote: Option<&NodeSnapshot>,
    context: &str,
) {
    let key = EntryKey::new("", "x.txt");
    match op {
        Op::Nothing => {}
        Op::Upload => assert_eq!(plan.uploads.first().map(|op| &op.entry), local, "{context}"),
        Op::Download => assert_eq!(
            plan.downloads.first().map(|op| &op.entry),
            remote,
            "{context}"
        ),
        Op::LocalDelete => assert_eq!(plan.local_deletes.first(), Some(&key), "{context}"),
        Op::RemoteTrash => assert_eq!(
            plan.remote_trash_moves.first().map(|op| &op.entry),
            remote,
            "{context}"
        ),
        Op::Conflict => {
            let conflict = plan.conflicts.first();
            assert_eq!(conflict.map(|op| &op.local_entry), local, "{context}");
            assert_eq!(conflict.map(|op| &op.remote_entry), remote, "{context}");
            assert_eq!(
                conflict.map(|op| op.conflict_copy_name.as_str()),
                Some("x (dev).txt"),
                "{context}"
            );
        }
        Op::BaseOnly => assert_eq!(plan.base_only_updates.first(), local, "{context}"),
        Op::BaseRemoval => assert_eq!(plan.base_removals.first(), Some(&key), "{context}"),
    }
}

fn assert_sorted(keys: &[EntryKey], list: &str) {
    assert!(
        keys.iter().zip(keys.iter().skip(1)).all(|(a, b)| a < b),
        "{list} not sorted: {keys:?}"
    );
}

#[test]
fn every_file_state_combination_follows_the_table() {
    for (base_state, local_state, remote_state, expected) in TABLE {
        let base = snapshot("x.txt", base_state, BASE_MTIME);
        let local = snapshot("x.txt", local_state, LOCAL_MTIME);
        let remote = snapshot("x.txt", remote_state, REMOTE_MTIME);
        let plan = plan(base.as_slice(), local.as_slice(), remote.as_slice());
        let context = format!("base={base_state:?} local={local_state:?} remote={remote_state:?}");

        assert_eq!(ops_for(&plan, "x.txt"), expected_ops(expected), "{context}");
        assert_eq!(op_count(&plan), expected_ops(expected).len(), "{context}");
        check_payload(&plan, expected, local.as_ref(), remote.as_ref(), &context);
    }
}

#[test]
fn keys_are_independent_sorted_and_order_insensitive() {
    let mut base = Vec::new();
    let mut local = Vec::new();
    let mut remote = Vec::new();
    for (index, (base_state, local_state, remote_state, _)) in TABLE.into_iter().enumerate() {
        let name = format!("k{index:02}.txt");
        base.extend(snapshot(&name, base_state, BASE_MTIME));
        local.extend(snapshot(&name, local_state, LOCAL_MTIME));
        remote.extend(snapshot(&name, remote_state, REMOTE_MTIME));
    }

    let forward = plan(&base, &local, &remote);
    base.reverse();
    local.reverse();
    remote.reverse();
    let reversed = plan(&base, &local, &remote);
    assert_eq!(
        forward, reversed,
        "R2: output must not depend on input order"
    );

    for (index, (_, _, _, expected)) in TABLE.into_iter().enumerate() {
        let name = format!("k{index:02}.txt");
        assert_eq!(ops_for(&forward, &name), expected_ops(expected), "{name}");
    }
    let expected_total = TABLE.iter().filter(|row| row.3 != Op::Nothing).count();
    assert_eq!(
        op_count(&forward),
        expected_total,
        "no operations beyond the table"
    );

    let keys = |entries: Vec<&NodeSnapshot>| entries.iter().map(|e| e.key()).collect::<Vec<_>>();
    assert_sorted(
        &keys(forward.uploads.iter().map(|op| &op.entry).collect()),
        "uploads",
    );
    assert_sorted(
        &keys(forward.downloads.iter().map(|op| &op.entry).collect()),
        "downloads",
    );
    assert_sorted(&forward.local_deletes, "local_deletes");
    assert_sorted(
        &keys(
            forward
                .remote_trash_moves
                .iter()
                .map(|op| &op.entry)
                .collect(),
        ),
        "remote_trash_moves",
    );
    assert_sorted(
        &keys(forward.conflicts.iter().map(|op| &op.local_entry).collect()),
        "conflicts",
    );
    assert_sorted(
        &keys(forward.base_only_updates.iter().collect()),
        "base_only_updates",
    );
    assert_sorted(&forward.base_removals, "base_removals");
}

#[test]
fn files_without_hash_are_left_alone() {
    // R4: if any present side has an unknown hash, the key gets no operation at all.
    // The dangerous cases are deleting or overwriting a local file whose content is unknown.
    for (base_state, local_state, remote_state, _) in TABLE {
        for (side, side_name) in ["base", "local", "remote"].into_iter().enumerate() {
            let mut sides = [
                snapshot("x.txt", base_state, BASE_MTIME),
                snapshot("x.txt", local_state, LOCAL_MTIME),
                snapshot("x.txt", remote_state, REMOTE_MTIME),
            ];
            let Some(entry) = sides[side].as_mut() else {
                continue;
            };
            entry.content_hash = None;
            let [base, local, remote] = &sides;

            let plan = plan(base.as_slice(), local.as_slice(), remote.as_slice());
            assert_eq!(
                plan,
                SyncPlan::default(),
                "base={base_state:?} local={local_state:?} remote={remote_state:?}, \
                 unhashed {side_name}"
            );
        }
    }
}

#[test]
fn conflict_copy_names_avoid_existing_and_planned_names() {
    // R5: "x (dev).txt" already exists (unchanged). "X.txt" and "x.txt" both conflict and are
    // named in key order ("X.txt" < "x.txt"), each avoiding names already used in this plan.
    let existing = |mtime| file("x (dev).txt", 1, mtime);
    let base = [existing(BASE_MTIME)];
    let local = [
        existing(LOCAL_MTIME),
        file("X.txt", 1, LOCAL_MTIME),
        file("x.txt", 1, LOCAL_MTIME),
    ];
    let remote = [
        existing(REMOTE_MTIME),
        file("X.txt", 2, REMOTE_MTIME),
        file("x.txt", 2, REMOTE_MTIME),
    ];

    let names: Vec<_> = plan(&base, &local, &remote)
        .conflicts
        .into_iter()
        .map(|op| (op.local_entry.name, op.conflict_copy_name))
        .collect();
    assert_eq!(
        names,
        vec![
            ("X.txt".to_owned(), "X (dev 2).txt".to_owned()),
            ("x.txt".to_owned(), "x (dev 3).txt".to_owned()),
        ]
    );
}

#[test]
fn every_combination_with_folders_follows_the_table() {
    for (base_state, local_state, remote_state, expected) in DIR_TABLE {
        let base = snapshot("x.txt", base_state, BASE_MTIME);
        let local = snapshot("x.txt", local_state, LOCAL_MTIME);
        let remote = snapshot("x.txt", remote_state, REMOTE_MTIME);
        let plan = plan(base.as_slice(), local.as_slice(), remote.as_slice());
        let context = format!("base={base_state:?} local={local_state:?} remote={remote_state:?}");

        assert_eq!(ops_for(&plan, "x.txt"), expected, "{context}");
        assert_eq!(op_count(&plan), expected.len(), "{context}");
        for op in expected {
            check_payload(&plan, *op, local.as_ref(), remote.as_ref(), &context);
        }
    }
}

#[test]
fn surviving_child_keeps_all_ancestor_folders() {
    // R6: remote deleted a/ and a/b/, local added a/b/new.txt. Both ancestors stay and, being
    // gone remotely, are uploaded again so the remote manifest keeps the folder hierarchy.
    let base = [dir_at("", "a", BASE_MTIME), dir_at("a", "b", BASE_MTIME)];
    let local = [
        dir_at("", "a", LOCAL_MTIME),
        dir_at("a", "b", LOCAL_MTIME),
        file_at("a/b", "new.txt", 1, LOCAL_MTIME),
    ];
    let plan = plan(&base, &local, &[]);
    assert_eq!(
        upload_keys(&plan),
        vec![
            EntryKey::new("", "a"),
            EntryKey::new("a", "b"),
            EntryKey::new("a/b", "new.txt"),
        ]
    );
    assert_eq!(op_count(&plan), 3);
}

#[test]
fn remote_new_child_keeps_locally_deleted_folder() {
    // R6: local deleted x/ with x/old.txt, remote added x/new.txt. x/old.txt is trashed but the
    // folder itself is not.
    let base = [
        dir_at("", "x", BASE_MTIME),
        file_at("x", "old.txt", 1, BASE_MTIME),
    ];
    let remote = [
        dir_at("", "x", REMOTE_MTIME),
        file_at("x", "old.txt", 1, REMOTE_MTIME),
        file_at("x", "new.txt", 2, REMOTE_MTIME),
    ];
    let plan = plan(&base, &[], &remote);
    assert_eq!(trash_keys(&plan), vec![EntryKey::new("x", "old.txt")]);
    assert_eq!(download_keys(&plan), vec![EntryKey::new("x", "new.txt")]);
    assert_eq!(op_count(&plan), 2);
}

#[test]
fn skipped_child_keeps_its_folder() {
    // R6 + R4: an unhashed local file under a remotely deleted folder is skipped, so the folder
    // is not deleted locally. It is gone remotely, so it is uploaded again.
    let base = [
        dir_at("", "x", BASE_MTIME),
        file_at("x", "u.txt", 1, BASE_MTIME),
    ];
    let mut unhashed = file_at("x", "u.txt", 1, LOCAL_MTIME);
    unhashed.content_hash = None;
    let local = [dir_at("", "x", LOCAL_MTIME), unhashed];
    let plan = plan(&base, &local, &[]);
    assert_eq!(upload_keys(&plan), vec![EntryKey::new("", "x")]);
    assert_eq!(op_count(&plan), 1);
}

#[test]
fn local_folder_against_remote_file_skips_the_whole_subtree() {
    // D3 (ii): base file d, local turned d into a folder with children, remote edited file d.
    // The grandchild d/e/f.txt must be skipped too; the sibling dx/ (same prefix, not a
    // descendant) must still sync.
    let base = [file("d", 1, BASE_MTIME)];
    let local = [
        dir_at("", "d", LOCAL_MTIME),
        file_at("d", "c.txt", 3, LOCAL_MTIME),
        dir_at("d", "e", LOCAL_MTIME),
        file_at("d/e", "f.txt", 4, LOCAL_MTIME),
        dir_at("", "dx", LOCAL_MTIME),
        file_at("dx", "g.txt", 5, LOCAL_MTIME),
    ];
    let remote = [file("d", 2, REMOTE_MTIME)];
    let plan = plan(&base, &local, &remote);
    assert_eq!(
        upload_keys(&plan),
        vec![EntryKey::new("", "dx"), EntryKey::new("dx", "g.txt")]
    );
    assert_eq!(op_count(&plan), 2);
}

#[test]
fn file_base_type_changes_are_not_protected_by_children() {
    // R6 only guards judgments that delete a folder. Here the side being removed is a file, so
    // the new folder's children do not turn the type change into a conflict.
    // x: remote turned file x into a folder with x/c.txt. y: local did the same with y/c.txt.
    let base = [file("x", 1, BASE_MTIME), file("y", 1, BASE_MTIME)];
    let local = [
        file("x", 1, LOCAL_MTIME),
        dir_at("", "y", LOCAL_MTIME),
        file_at("y", "c.txt", 2, LOCAL_MTIME),
    ];
    let remote = [
        dir_at("", "x", REMOTE_MTIME),
        file_at("x", "c.txt", 2, REMOTE_MTIME),
        file("y", 1, REMOTE_MTIME),
    ];
    let plan = plan(&base, &local, &remote);
    assert_eq!(
        download_keys(&plan),
        vec![EntryKey::new("", "x"), EntryKey::new("x", "c.txt")]
    );
    assert_eq!(plan.local_deletes, vec![EntryKey::new("", "x")]);
    assert_eq!(
        upload_keys(&plan),
        vec![EntryKey::new("", "y"), EntryKey::new("y", "c.txt")]
    );
    assert_eq!(trash_keys(&plan), vec![EntryKey::new("", "y")]);
    // 2 downloads + 1 local delete + 2 uploads + 1 trash: no conflicts.
    assert_eq!(op_count(&plan), 6);
}

#[test]
fn folders_without_survivors_are_still_deleted() {
    // R6 must not over-protect: pure deletes and base removals are not survivors.
    let base = [
        dir_at("", "x", BASE_MTIME),
        file_at("x", "a.txt", 1, BASE_MTIME),
        file_at("x", "b.txt", 1, BASE_MTIME),
        dir_at("", "y", BASE_MTIME),
        file_at("y", "a.txt", 1, BASE_MTIME),
    ];
    let local = [
        dir_at("", "x", LOCAL_MTIME),
        file_at("x", "a.txt", 1, LOCAL_MTIME),
    ];
    let remote = [
        dir_at("", "y", REMOTE_MTIME),
        file_at("y", "a.txt", 1, REMOTE_MTIME),
    ];
    let plan = plan(&base, &local, &remote);
    assert_eq!(
        plan.local_deletes,
        vec![EntryKey::new("", "x"), EntryKey::new("x", "a.txt")]
    );
    assert_eq!(plan.base_removals, vec![EntryKey::new("x", "b.txt")]);
    assert_eq!(
        trash_keys(&plan),
        vec![EntryKey::new("", "y"), EntryKey::new("y", "a.txt")]
    );
    assert_eq!(op_count(&plan), 5);
}

#[test]
fn protected_folder_in_a_type_change_becomes_a_type_conflict() {
    // When R6 keeps the folder side of a one-sided file<->folder change, the key is judged as if
    // both sides changed and D3 applies.
    let base = [
        dir_at("", "x", BASE_MTIME),
        file_at("x", "a.txt", 1, BASE_MTIME),
    ];

    // Local folder (with a new child) vs remote file: skip the whole subtree.
    let local = [
        dir_at("", "x", LOCAL_MTIME),
        file_at("x", "a.txt", 1, LOCAL_MTIME),
        file_at("x", "n.txt", 2, LOCAL_MTIME),
    ];
    let remote = [file("x", 3, REMOTE_MTIME)];
    assert_eq!(plan(&base, &local, &remote), SyncPlan::default());

    // Local file vs remote folder (with a new child): conflict; the folder content still syncs.
    let local = [file("x", 3, LOCAL_MTIME)];
    let remote = [
        dir_at("", "x", REMOTE_MTIME),
        file_at("x", "a.txt", 1, REMOTE_MTIME),
        file_at("x", "r.txt", 2, REMOTE_MTIME),
    ];
    let plan = plan(&base, &local, &remote);
    let conflict = &plan.conflicts[0];
    assert_eq!(conflict.local_entry, local[0]);
    assert_eq!(conflict.remote_entry, remote[0]);
    assert_eq!(conflict.conflict_copy_name, "x (dev)");
    assert_eq!(trash_keys(&plan), vec![EntryKey::new("x", "a.txt")]);
    assert_eq!(download_keys(&plan), vec![EntryKey::new("x", "r.txt")]);
    assert_eq!(op_count(&plan), 3);
}

/// Three deletes under docs/: x.txt and y.txt deleted locally (remote trash), z.txt deleted
/// remotely (local delete). Base sizes: 101 + 102 + 101 = 304.
fn delete_case() -> [Vec<NodeSnapshot>; 3] {
    let base = vec![
        file_at("docs/a", "x.txt", 1, BASE_MTIME),
        file_at("docs/b", "y.txt", 2, BASE_MTIME),
        file_at("docs/b", "z.txt", 1, BASE_MTIME),
    ];
    let local = vec![file_at("docs/b", "z.txt", 1, LOCAL_MTIME)];
    let remote = vec![
        file_at("docs/a", "x.txt", 1, REMOTE_MTIME),
        file_at("docs/b", "y.txt", 2, REMOTE_MTIME),
    ];
    [base, local, remote]
}

/// Uploads: m.txt modified (102), new/ folder with new/a.txt (101) and new/b.txt (102) created,
/// and c.txt in conflict (local copy 102).
/// Creates: new/, new/a.txt, new/b.txt + conflict copy = 4 entries, 305 bytes (files only).
/// Upload bytes: m.txt + new/a.txt + new/b.txt + conflict copy = 4 files, 407 bytes.
fn upload_case() -> [Vec<NodeSnapshot>; 3] {
    let base = vec![file("m.txt", 1, BASE_MTIME), file("c.txt", 1, BASE_MTIME)];
    let local = vec![
        file("m.txt", 2, LOCAL_MTIME),
        dir_at("", "new", LOCAL_MTIME),
        file_at("new", "a.txt", 1, LOCAL_MTIME),
        file_at("new", "b.txt", 2, LOCAL_MTIME),
        file("c.txt", 2, LOCAL_MTIME),
    ];
    let remote = vec![
        file("m.txt", 1, REMOTE_MTIME),
        file("c.txt", 3, REMOTE_MTIME),
    ];
    [base, local, remote]
}

fn hold_reason(output: &SyncPlanOutput) -> Option<HoldReason> {
    match output {
        SyncPlanOutput::Ready(_) => None,
        SyncPlanOutput::Hold { reason, .. } => Some(*reason),
    }
}

#[test]
fn mass_delete_holds_above_the_limit() {
    // Local deletes count too, and their bytes come from Base sizes (local_deletes carry keys only).
    let [base, local, remote] = delete_case();
    let ready = plan(&base, &local, &remote);
    assert_eq!(
        plan_output(&base, &local, &remote, limits(UNLIMITED, u64::MAX, 3)),
        SyncPlanOutput::Ready(ready.clone()),
        "equal to the limit is still ready"
    );
    assert_eq!(
        plan_output(&base, &local, &remote, limits(UNLIMITED, u64::MAX, 2)),
        SyncPlanOutput::Hold {
            reason: HoldReason::MassDelete,
            summary_path: "docs".to_owned(),
            affected_count: 3,
            affected_bytes: 304,
            pending_plan: ready,
        }
    );
}

#[test]
fn mass_create_counts_new_entries_and_conflict_copies() {
    // The modified m.txt is an upload but not a create.
    let [base, local, remote] = upload_case();
    let ready = plan(&base, &local, &remote);
    assert_eq!(
        plan_output(&base, &local, &remote, limits(4, u64::MAX, UNLIMITED)),
        SyncPlanOutput::Ready(ready.clone())
    );
    assert_eq!(
        plan_output(&base, &local, &remote, limits(3, u64::MAX, UNLIMITED)),
        SyncPlanOutput::Hold {
            reason: HoldReason::MassCreate,
            summary_path: String::new(),
            affected_count: 4,
            affected_bytes: 305,
            pending_plan: ready,
        }
    );
}

#[test]
fn mass_upload_bytes_count_modified_files_and_conflict_copies() {
    let [base, local, remote] = upload_case();
    let ready = plan(&base, &local, &remote);
    assert_eq!(
        plan_output(&base, &local, &remote, limits(UNLIMITED, 407, UNLIMITED)),
        SyncPlanOutput::Ready(ready.clone())
    );
    assert_eq!(
        plan_output(&base, &local, &remote, limits(UNLIMITED, 406, UNLIMITED)),
        SyncPlanOutput::Hold {
            reason: HoldReason::MassUploadBytes,
            summary_path: String::new(),
            affected_count: 4,
            affected_bytes: 407,
            pending_plan: ready,
        }
    );
}

#[test]
fn delete_outranks_create_and_create_outranks_bytes() {
    let [base_d, local_d, remote_d] = delete_case();
    let [base_u, local_u, remote_u] = upload_case();
    let none = limits(0, 0, 0);

    let base = [base_d, base_u.clone()].concat();
    let local = [local_d, local_u.clone()].concat();
    let remote = [remote_d, remote_u.clone()].concat();
    assert_eq!(
        hold_reason(&plan_output(&base, &local, &remote, none)),
        Some(HoldReason::MassDelete)
    );
    assert_eq!(
        hold_reason(&plan_output(&base_u, &local_u, &remote_u, none)),
        Some(HoldReason::MassCreate)
    );
}

#[test]
fn summary_path_uses_entry_paths_for_new_dirs_and_single_files() {
    // 1. New directory directly under the vault root + children -> "build_out" (not "").
    let local_root_dir = vec![
        dir_at("", "build_out", LOCAL_MTIME),
        file_at("build_out", "a.o", 1, LOCAL_MTIME),
        file_at("build_out/sub", "b.o", 2, LOCAL_MTIME),
    ];
    assert!(matches!(
        plan_output(&[], &local_root_dir, &[], limits(2, u64::MAX, UNLIMITED)),
        SyncPlanOutput::Hold {
            reason: HoldReason::MassCreate,
            ref summary_path,
            affected_count: 3,
            ..
        } if summary_path == "build_out"
    ));

    // 2. New subdirectory under an existing folder -> "project/build_out" (not "project").
    let base_nested = vec![dir_at("", "project", BASE_MTIME)];
    let local_nested = vec![
        dir_at("", "project", BASE_MTIME),
        dir_at("project", "build_out", LOCAL_MTIME),
        file_at("project/build_out", "a.o", 1, LOCAL_MTIME),
        file_at("project/build_out", "b.o", 2, LOCAL_MTIME),
    ];
    assert!(matches!(
        plan_output(
            &base_nested,
            &local_nested,
            &base_nested,
            limits(2, u64::MAX, UNLIMITED),
        ),
        SyncPlanOutput::Hold {
            reason: HoldReason::MassCreate,
            ref summary_path,
            ..
        } if summary_path == "project/build_out"
    ));

    // 3. Single large file under an existing folder -> "docs/huge.iso" (not "docs").
    let base_single = vec![dir_at("", "docs", BASE_MTIME)];
    let local_single = vec![
        dir_at("", "docs", BASE_MTIME),
        file_at("docs", "huge.iso", 1, LOCAL_MTIME),
    ];
    assert!(matches!(
        plan_output(
            &base_single,
            &local_single,
            &base_single,
            limits(UNLIMITED, 50, UNLIMITED),
        ),
        SyncPlanOutput::Hold {
            reason: HoldReason::MassUploadBytes,
            ref summary_path,
            ..
        } if summary_path == "docs/huge.iso"
    ));

    // 4. Single large conflicting file -> original path "docs/huge.iso" (not conflict copy name).
    let base_conflict = vec![
        dir_at("", "docs", BASE_MTIME),
        file_at("docs", "huge.iso", 1, BASE_MTIME),
    ];
    let local_conflict = vec![
        dir_at("", "docs", BASE_MTIME),
        file_at("docs", "huge.iso", 2, LOCAL_MTIME),
    ];
    let remote_conflict = vec![
        dir_at("", "docs", BASE_MTIME),
        file_at("docs", "huge.iso", 3, REMOTE_MTIME),
    ];
    assert!(matches!(
        plan_output(
            &base_conflict,
            &local_conflict,
            &remote_conflict,
            limits(UNLIMITED, 50, UNLIMITED),
        ),
        SyncPlanOutput::Hold {
            reason: HoldReason::MassUploadBytes,
            ref summary_path,
            ..
        } if summary_path == "docs/huge.iso"
    ));
}

#[test]
fn conflict_naming_avoids_excluded_sibling_names() {
    let base = vec![file_at("docs", "a.txt", 1, BASE_MTIME)];
    let local = vec![file_at("docs", "a.txt", 2, LOCAL_MTIME)];
    let remote = vec![file_at("docs", "a.txt", 3, REMOTE_MTIME)];
    let excluded = vec![EntryKey::new("docs", "a (dev).txt")];

    let output = plan_with_excluded(&base, &local, &remote, &excluded);
    assert_eq!(output.conflicts.len(), 1);
    assert_eq!(
        output
            .conflicts
            .first()
            .map(|op| op.conflict_copy_name.as_str()),
        Some("a (dev 2).txt")
    );
}

#[test]
fn excluded_descendants_protect_ancestor_folders_from_delete_and_type_change() {
    let excluded = vec![EntryKey::new("docs/sub", "keep.txt")];
    let base = vec![
        dir_at("", "docs", BASE_MTIME),
        dir_at("docs", "sub", BASE_MTIME),
    ];

    // 1. Local deletes docs/ and docs/sub/: remote folders must not be trashed.
    let local_deleted = plan_with_excluded(&base, &[], &base, &excluded);
    assert!(
        local_deleted.remote_trash_moves.is_empty(),
        "remote ancestor dirs must stay: {local_deleted:?}"
    );
    assert!(
        local_deleted.uploads.is_empty(),
        "unexpected uploads: {local_deleted:?}"
    );

    // 2. Remote deletes docs/ and docs/sub/: local folders must not be deleted or re-uploaded.
    let remote_deleted = plan_with_excluded(&base, &base, &[], &excluded);
    assert!(
        remote_deleted.local_deletes.is_empty(),
        "local ancestor dirs must stay: {remote_deleted:?}"
    );
    assert!(
        remote_deleted.uploads.is_empty(),
        "excluded-only ancestors must not be uploaded: {remote_deleted:?}"
    );

    // 3. Remote deletes docs/ while a non-excluded local file docs/new.txt also survives:
    //    surviving_ancestors wins so docs/ IS uploaded to keep the surviving child's hierarchy.
    let local_with_survivor = vec![
        dir_at("", "docs", BASE_MTIME),
        dir_at("docs", "sub", BASE_MTIME),
        file_at("docs", "new.txt", 1, LOCAL_MTIME),
    ];
    let mixed = plan_with_excluded(&base, &local_with_survivor, &[], &excluded);
    assert!(
        mixed
            .uploads
            .iter()
            .any(|op| op.entry.parent_dir.is_empty() && op.entry.name == "docs"),
        "docs must be uploaded for surviving child: {mixed:?}"
    );
    assert!(
        !mixed
            .uploads
            .iter()
            .any(|op| op.entry.parent_dir == "docs" && op.entry.name == "sub"),
        "excluded-only docs/sub must not be uploaded: {mixed:?}"
    );

    // 4. Local replaces docs/ with a file: remote folder preserved via Conflict.
    let local_file = vec![file_at("", "docs", 2, LOCAL_MTIME)];
    let local_replaced = plan_with_excluded(&base, &local_file, &base, &excluded);
    assert_eq!(local_replaced.conflicts.len(), 1);
    assert_eq!(
        local_replaced
            .conflicts
            .first()
            .map(|op| op.local_entry.name.as_str()),
        Some("docs")
    );
    assert!(
        local_replaced.remote_trash_moves.is_empty(),
        "remote folder must stay: {local_replaced:?}"
    );

    // 5. Remote replaces docs/ with a file: docs/ and its descendants are skipped (R11 + R12).
    let remote_file = vec![file_at("", "docs", 3, REMOTE_MTIME)];
    let local_with_child = vec![
        dir_at("", "docs", BASE_MTIME),
        dir_at("docs", "sub", BASE_MTIME),
        file_at("docs", "other.txt", 1, LOCAL_MTIME),
    ];
    let remote_replaced = plan_with_excluded(&base, &local_with_child, &remote_file, &excluded);
    assert_eq!(remote_replaced, SyncPlan::default());
}
