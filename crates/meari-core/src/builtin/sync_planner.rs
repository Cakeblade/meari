//! Default 3-way [`SyncPlanner`] (rules R1–R12 in `docs/modules/sync-policy/interface.md` §2).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::model::{EntryKey, NodeSnapshot, join_rel_path};
use crate::policy::{
    ConflictNameInput, ConflictNamer, ConflictOp, DownloadOp, HoldReason, SafetyThresholds,
    SyncPlan, SyncPlanInput, SyncPlanOutput, SyncPlanner, TrashOp, UploadOp,
};

/// Default 3-way sync planner. Names conflict copies with the given [`ConflictNamer`].
pub struct DefaultSyncPlanner {
    namer: Arc<dyn ConflictNamer>,
}

impl std::fmt::Debug for DefaultSyncPlanner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DefaultSyncPlanner")
            .finish_non_exhaustive()
    }
}

impl DefaultSyncPlanner {
    /// Creates a [`DefaultSyncPlanner`] that delegates conflict copy naming to `namer`.
    pub fn new(namer: Arc<dyn ConflictNamer>) -> Self {
        Self { namer }
    }
}

impl SyncPlanner for DefaultSyncPlanner {
    fn plan(&self, input: SyncPlanInput<'_>) -> SyncPlanOutput {
        let entries = collect_entries(
            input.base_entries,
            input.local_entries,
            input.remote_entries,
        );
        let mut decisions = decide_entries(&entries);
        enforce_subtree_consistency(&mut decisions, input.excluded_keys);
        let plan = build_plan(
            decisions,
            &entries,
            input.excluded_keys,
            self.namer.as_ref(),
            input.device_name,
        );
        apply_safety_brake(plan, &entries, input.safety_limits)
    }
}

// Borrow keys from the snapshots: the planner's maps dominated the 50k-entry round (M3-h).
type BorrowedEntryKey<'a> = (&'a str, &'a str);
type Entries<'a> = BTreeMap<BorrowedEntryKey<'a>, EntryVersions<'a>>;
type KeyDecision<'a> = (BorrowedEntryKey<'a>, EntryDecision<'a>);

#[derive(Default)]
struct EntryVersions<'a> {
    base: Option<&'a NodeSnapshot>,
    local: Option<&'a NodeSnapshot>,
    remote: Option<&'a NodeSnapshot>,
}

#[derive(Clone, Copy)]
enum EntryDecision<'a> {
    Skipped,
    Unchanged,
    Upload(&'a NodeSnapshot),
    Download(&'a NodeSnapshot),
    LocalDelete(&'a NodeSnapshot),
    RemoteTrash(&'a NodeSnapshot),
    ReplaceLocal {
        local: &'a NodeSnapshot,
        remote: &'a NodeSnapshot,
    },
    ReplaceRemote {
        local: &'a NodeSnapshot,
        remote: &'a NodeSnapshot,
    },
    BaseOnly(&'a NodeSnapshot),
    BaseRemoval,
    Conflict {
        local: &'a NodeSnapshot,
        remote: &'a NodeSnapshot,
    },
}

fn collect_entries<'a>(
    base: &'a [NodeSnapshot],
    local: &'a [NodeSnapshot],
    remote: &'a [NodeSnapshot],
) -> Entries<'a> {
    let mut entries = Entries::new();
    for entry in base {
        entries.entry(entry_key(entry)).or_default().base = Some(entry);
    }
    for entry in local {
        entries.entry(entry_key(entry)).or_default().local = Some(entry);
    }
    for entry in remote {
        entries.entry(entry_key(entry)).or_default().remote = Some(entry);
    }
    entries
}

fn entry_key(entry: &NodeSnapshot) -> BorrowedEntryKey<'_> {
    (&entry.parent_dir, &entry.name)
}

fn decide_entries<'a>(entries: &Entries<'a>) -> Vec<KeyDecision<'a>> {
    // Map iteration gives key order, so decisions need no second set of tree nodes (M3-h).
    let mut decisions = Vec::with_capacity(entries.len());
    for (key, versions) in entries {
        decisions.push((
            *key,
            decide_entry(versions.base, versions.local, versions.remote),
        ));
    }
    decisions
}

fn decide_entry<'a>(
    base: Option<&'a NodeSnapshot>,
    local: Option<&'a NodeSnapshot>,
    remote: Option<&'a NodeSnapshot>,
) -> EntryDecision<'a> {
    for entry in [base, local, remote].into_iter().flatten() {
        if !entry.is_dir && entry.content_hash.is_none() {
            return EntryDecision::Skipped;
        }
    }

    if same_content(local, base) && same_content(remote, base) {
        return EntryDecision::Unchanged;
    }

    match (local, remote) {
        (Some(local_entry), Some(remote_entry)) => {
            if same_content(local, base) {
                if local_entry.is_dir == remote_entry.is_dir {
                    EntryDecision::Download(remote_entry)
                } else {
                    EntryDecision::ReplaceLocal {
                        local: local_entry,
                        remote: remote_entry,
                    }
                }
            } else if same_content(remote, base) {
                if local_entry.is_dir == remote_entry.is_dir {
                    EntryDecision::Upload(local_entry)
                } else {
                    EntryDecision::ReplaceRemote {
                        local: local_entry,
                        remote: remote_entry,
                    }
                }
            } else {
                decide_both_changed(local_entry, remote_entry)
            }
        }
        (Some(local_entry), None) => {
            if same_content(local, base) {
                EntryDecision::LocalDelete(local_entry)
            } else {
                EntryDecision::Upload(local_entry)
            }
        }
        (None, Some(remote_entry)) => {
            if same_content(remote, base) {
                EntryDecision::RemoteTrash(remote_entry)
            } else {
                EntryDecision::Download(remote_entry)
            }
        }
        (None, None) => EntryDecision::BaseRemoval,
    }
}

fn same_content(left: Option<&NodeSnapshot>, right: Option<&NodeSnapshot>) -> bool {
    left.map(|entry| (entry.is_dir, &entry.content_hash))
        == right.map(|entry| (entry.is_dir, &entry.content_hash))
}

fn decide_both_changed<'a>(local: &'a NodeSnapshot, remote: &'a NodeSnapshot) -> EntryDecision<'a> {
    if same_content(Some(local), Some(remote)) {
        EntryDecision::BaseOnly(local)
    } else if local.is_dir && !remote.is_dir {
        EntryDecision::Skipped
    } else {
        EntryDecision::Conflict { local, remote }
    }
}

fn enforce_subtree_consistency(decisions: &mut [KeyDecision<'_>], excluded_keys: &[EntryKey]) {
    skip_descendants(decisions);
    let surviving_ancestors = collect_surviving_ancestors(decisions);
    let excluded_ancestors = collect_excluded_ancestors(excluded_keys);
    for ((parent_dir, name), decision) in decisions.iter_mut() {
        // Only decisions that would remove a folder need a joined path for this lookup.
        if protect_folder(*decision, true).is_none() {
            continue;
        }
        let path = join_rel_path(parent_dir, name);
        let in_surviving = surviving_ancestors.contains(path.as_str());
        if (in_surviving || excluded_ancestors.contains(path.as_str()))
            && let Some(protected) = protect_folder(*decision, in_surviving)
        {
            *decision = protected;
        }
    }
    skip_descendants(decisions);
}

fn skip_descendants(decisions: &mut [KeyDecision<'_>]) {
    let mut skipped_paths = BTreeSet::new();
    for ((parent_dir, name), decision) in decisions.iter() {
        if matches!(decision, EntryDecision::Skipped) {
            skipped_paths.insert(join_rel_path(parent_dir, name));
        }
    }
    for ((parent_dir, _), decision) in decisions.iter_mut() {
        let mut ancestor = *parent_dir;
        while !ancestor.is_empty() {
            if skipped_paths.contains(ancestor) {
                *decision = EntryDecision::Skipped;
                break;
            }
            ancestor = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
}

fn collect_surviving_ancestors<'a>(decisions: &[KeyDecision<'a>]) -> BTreeSet<&'a str> {
    let mut ancestors = BTreeSet::new();
    for ((parent_dir, _), decision) in decisions {
        match decision {
            EntryDecision::LocalDelete(_)
            | EntryDecision::RemoteTrash(_)
            | EntryDecision::BaseRemoval => continue,
            EntryDecision::Skipped
            | EntryDecision::Unchanged
            | EntryDecision::Upload(_)
            | EntryDecision::Download(_)
            | EntryDecision::ReplaceLocal { .. }
            | EntryDecision::ReplaceRemote { .. }
            | EntryDecision::BaseOnly(_)
            | EntryDecision::Conflict { .. } => {}
        }
        // Each ancestor is already a substring of a snapshot's parent path.
        let mut ancestor = *parent_dir;
        while !ancestor.is_empty() {
            ancestors.insert(ancestor);
            ancestor = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
    ancestors
}

fn collect_excluded_ancestors(excluded_keys: &[EntryKey]) -> BTreeSet<&str> {
    let mut ancestors = BTreeSet::new();
    for key in excluded_keys {
        let mut ancestor = key.parent_dir.as_str();
        while !ancestor.is_empty() {
            ancestors.insert(ancestor);
            ancestor = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
    ancestors
}

fn protect_folder(
    decision: EntryDecision<'_>,
    upload_on_local_delete: bool,
) -> Option<EntryDecision<'_>> {
    match decision {
        EntryDecision::LocalDelete(local) if local.is_dir => Some(if upload_on_local_delete {
            EntryDecision::Upload(local)
        } else {
            EntryDecision::Unchanged
        }),
        EntryDecision::RemoteTrash(remote) if remote.is_dir => Some(EntryDecision::Unchanged),
        EntryDecision::ReplaceLocal { local, remote } if local.is_dir => {
            Some(decide_both_changed(local, remote))
        }
        EntryDecision::ReplaceRemote { local, remote } if remote.is_dir => {
            Some(decide_both_changed(local, remote))
        }
        EntryDecision::Skipped
        | EntryDecision::Unchanged
        | EntryDecision::Upload(_)
        | EntryDecision::Download(_)
        | EntryDecision::LocalDelete(_)
        | EntryDecision::RemoteTrash(_)
        | EntryDecision::ReplaceLocal { .. }
        | EntryDecision::ReplaceRemote { .. }
        | EntryDecision::BaseOnly(_)
        | EntryDecision::BaseRemoval
        | EntryDecision::Conflict { .. } => None,
    }
}

fn build_plan<'a>(
    decisions: Vec<KeyDecision<'a>>,
    entries: &Entries<'a>,
    excluded_keys: &[EntryKey],
    namer: &dyn ConflictNamer,
    device_name: &str,
) -> SyncPlan {
    let mut plan = SyncPlan::default();
    let mut sibling_names = BTreeMap::new();
    // Only the output lists that carry an EntryKey need to own these strings.
    for ((parent_dir, name), decision) in decisions {
        match decision {
            EntryDecision::Skipped | EntryDecision::Unchanged => {}
            EntryDecision::Upload(entry) => plan.uploads.push(UploadOp {
                entry: entry.clone(),
            }),
            EntryDecision::Download(entry) => plan.downloads.push(DownloadOp {
                entry: entry.clone(),
            }),
            EntryDecision::LocalDelete(_) => {
                plan.local_deletes.push(EntryKey::new(parent_dir, name));
            }
            EntryDecision::RemoteTrash(entry) => plan.remote_trash_moves.push(TrashOp {
                entry: entry.clone(),
            }),
            EntryDecision::ReplaceLocal { remote, .. } => {
                plan.local_deletes.push(EntryKey::new(parent_dir, name));
                plan.downloads.push(DownloadOp {
                    entry: remote.clone(),
                });
            }
            EntryDecision::ReplaceRemote { local, remote } => {
                plan.remote_trash_moves.push(TrashOp {
                    entry: remote.clone(),
                });
                plan.uploads.push(UploadOp {
                    entry: local.clone(),
                });
            }
            EntryDecision::BaseOnly(entry) => plan.base_only_updates.push(entry.clone()),
            EntryDecision::BaseRemoval => plan.base_removals.push(EntryKey::new(parent_dir, name)),
            EntryDecision::Conflict { local, remote } => plan.conflicts.push(name_conflict(
                namer,
                device_name,
                entries,
                excluded_keys,
                &mut sibling_names,
                local,
                remote,
            )),
        }
    }
    plan
}

fn name_conflict<'a>(
    namer: &dyn ConflictNamer,
    device_name: &str,
    entries: &Entries<'a>,
    excluded_keys: &[EntryKey],
    sibling_names: &mut BTreeMap<&'a str, Vec<String>>,
    local: &'a NodeSnapshot,
    remote: &NodeSnapshot,
) -> ConflictOp {
    // Copy names on the first conflict in a folder and keep its planned names for later conflicts.
    let occupied_names = sibling_names
        .entry(&local.parent_dir)
        .or_insert_with(|| collect_sibling_names(entries, excluded_keys, &local.parent_dir));
    let conflict_copy_name = namer.resolve_name(ConflictNameInput {
        original_name: &local.name,
        device_name,
        sibling_names: occupied_names,
    });
    occupied_names.push(conflict_copy_name.clone());
    ConflictOp {
        local_entry: local.clone(),
        remote_entry: remote.clone(),
        conflict_copy_name,
    }
}

fn collect_sibling_names<'a>(
    entries: &Entries<'a>,
    excluded_keys: &[EntryKey],
    parent_dir: &'a str,
) -> Vec<String> {
    // A folder occupies one contiguous range in key order.
    let mut names = Vec::new();
    for ((parent, name), versions) in entries.range((parent_dir, "")..) {
        if *parent != parent_dir {
            break;
        }
        if versions.local.is_some() || versions.remote.is_some() {
            names.push((*name).to_owned());
        }
    }
    for key in excluded_keys {
        if key.parent_dir == parent_dir {
            names.push(key.name.clone());
        }
    }
    names
}

fn apply_safety_brake(
    plan: SyncPlan,
    entries: &Entries<'_>,
    limits: SafetyThresholds,
) -> SyncPlanOutput {
    let deletes = summarize_deletes(&plan, entries);
    if deletes.count > limits.max_batch_delete_count {
        return deletes.into_hold(plan, HoldReason::MassDelete);
    }

    let creates = summarize_creates(&plan, entries);
    if creates.count > limits.max_batch_create_count {
        return creates.into_hold(plan, HoldReason::MassCreate);
    }

    let uploads = summarize_uploads(&plan);
    if uploads.bytes > limits.max_batch_upload_bytes {
        return uploads.into_hold(plan, HoldReason::MassUploadBytes);
    }

    SyncPlanOutput::Ready(plan)
}

fn summarize_deletes(plan: &SyncPlan, entries: &Entries<'_>) -> SafetyImpact {
    let mut impact = SafetyImpact::default();
    // Read Base sizes using borrowed keys so safety summaries do not copy paths.
    for key in &plan.local_deletes {
        let base = entries
            .get(&(key.parent_dir.as_str(), key.name.as_str()))
            .and_then(|versions| versions.base);
        impact.add(
            &join_rel_path(&key.parent_dir, &key.name),
            base.map_or(0, |entry| entry.size),
        );
    }
    for op in &plan.remote_trash_moves {
        let base = entries
            .get(&entry_key(&op.entry))
            .and_then(|versions| versions.base);
        impact.add(
            &join_rel_path(&op.entry.parent_dir, &op.entry.name),
            base.map_or(0, |entry| entry.size),
        );
    }
    impact
}

fn summarize_creates(plan: &SyncPlan, entries: &Entries<'_>) -> SafetyImpact {
    let mut impact = SafetyImpact::default();
    for op in &plan.uploads {
        let base = entries
            .get(&entry_key(&op.entry))
            .and_then(|versions| versions.base);
        if base.is_none() {
            let bytes = if op.entry.is_dir { 0 } else { op.entry.size };
            impact.add(&join_rel_path(&op.entry.parent_dir, &op.entry.name), bytes);
        }
    }
    for op in &plan.conflicts {
        impact.add(
            &join_rel_path(&op.local_entry.parent_dir, &op.local_entry.name),
            op.local_entry.size,
        );
    }
    impact
}

fn summarize_uploads(plan: &SyncPlan) -> SafetyImpact {
    let mut impact = SafetyImpact::default();
    for op in &plan.uploads {
        if !op.entry.is_dir {
            impact.add(
                &join_rel_path(&op.entry.parent_dir, &op.entry.name),
                op.entry.size,
            );
        }
    }
    for op in &plan.conflicts {
        impact.add(
            &join_rel_path(&op.local_entry.parent_dir, &op.local_entry.name),
            op.local_entry.size,
        );
    }
    impact
}

#[derive(Default)]
struct SafetyImpact {
    count: usize,
    bytes: u64,
    summary_path: Option<String>,
}

impl SafetyImpact {
    fn add(&mut self, rel_path: &str, bytes: u64) {
        self.count += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        self.summary_path = Some(match &self.summary_path {
            Some(current) => common_parent_dir(current, rel_path),
            None => rel_path.to_owned(),
        });
    }

    fn into_hold(self, plan: SyncPlan, reason: HoldReason) -> SyncPlanOutput {
        SyncPlanOutput::Hold {
            reason,
            summary_path: self.summary_path.unwrap_or_default(),
            affected_count: self.count,
            affected_bytes: self.bytes,
            pending_plan: plan,
        }
    }
}

fn common_parent_dir(left: &str, right: &str) -> String {
    let mut common = Vec::new();
    for (left_part, right_part) in left.split('/').zip(right.split('/')) {
        if left_part != right_part {
            break;
        }
        common.push(left_part);
    }
    common.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::DefaultConflictNamer;
    use crate::model::TaggedHash;

    fn file_at(parent_dir: &str, name: &str) -> NodeSnapshot {
        NodeSnapshot {
            parent_dir: parent_dir.to_owned(),
            name: name.to_owned(),
            is_dir: false,
            content_hash: Some(TaggedHash::new(1, vec![1; 4])),
            size: 100,
            mtime_ns: 0,
        }
    }

    #[test]
    fn unchanged_large_input_produces_an_empty_plan() {
        let mut snapshots = vec![NodeSnapshot {
            parent_dir: String::new(),
            name: "docs".to_owned(),
            is_dir: true,
            content_hash: None,
            size: 0,
            mtime_ns: 0,
        }];
        snapshots.extend((0..1_000).map(|index| file_at("docs", &format!("{index:04}.txt"))));

        let planner = DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer));
        let output = planner.plan(SyncPlanInput {
            vault_id: "vault",
            device_name: "dev",
            base_entries: &snapshots,
            local_entries: &snapshots,
            remote_entries: &snapshots,
            safety_limits: SafetyThresholds::default(),
            excluded_keys: &[],
        });

        assert_eq!(output, SyncPlanOutput::Ready(SyncPlan::default()));
    }

    #[test]
    fn sibling_names_include_only_local_or_remote_entries_in_the_same_folder() {
        let base = [file_at("docs", "base-only.txt")];
        let local = [
            file_at("docs", "shared.txt"),
            file_at("docs", "local.txt"),
            file_at("docs/sub", "nested.txt"),
        ];
        let remote = [
            file_at("docs", "shared.txt"),
            file_at("docs", "remote.txt"),
            file_at("", "root.txt"),
        ];
        let entries = collect_entries(&base, &local, &remote);

        assert_eq!(
            collect_sibling_names(&entries, &[], "docs"),
            ["local.txt", "remote.txt", "shared.txt"],
        );
    }
}
