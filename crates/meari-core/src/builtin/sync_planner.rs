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
        enforce_subtree_consistency(&mut decisions);
        let plan = build_plan(
            decisions,
            collect_sibling_names(&entries),
            self.namer.as_ref(),
            input.device_name,
        );
        apply_safety_brake(plan, &entries, input.safety_limits)
    }
}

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
) -> BTreeMap<EntryKey, EntryVersions<'a>> {
    let mut entries = BTreeMap::<EntryKey, EntryVersions<'a>>::new();
    for entry in base {
        entries.entry(entry.key()).or_default().base = Some(entry);
    }
    for entry in local {
        entries.entry(entry.key()).or_default().local = Some(entry);
    }
    for entry in remote {
        entries.entry(entry.key()).or_default().remote = Some(entry);
    }
    entries
}

fn decide_entries<'a>(
    entries: &BTreeMap<EntryKey, EntryVersions<'a>>,
) -> BTreeMap<EntryKey, EntryDecision<'a>> {
    let mut decisions = BTreeMap::new();
    for (key, versions) in entries {
        decisions.insert(
            key.clone(),
            decide_entry(versions.base, versions.local, versions.remote),
        );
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

fn enforce_subtree_consistency(decisions: &mut BTreeMap<EntryKey, EntryDecision<'_>>) {
    skip_descendants(decisions);
    let surviving_ancestors = collect_surviving_ancestors(decisions);
    for (key, decision) in decisions.iter_mut() {
        if surviving_ancestors.contains(&join_rel_path(&key.parent_dir, &key.name)) {
            *decision = protect_folder(*decision);
        }
    }
    skip_descendants(decisions);
}

fn skip_descendants(decisions: &mut BTreeMap<EntryKey, EntryDecision<'_>>) {
    let mut skipped_paths = BTreeSet::new();
    for (key, decision) in decisions.iter() {
        if matches!(decision, EntryDecision::Skipped) {
            skipped_paths.insert(join_rel_path(&key.parent_dir, &key.name));
        }
    }
    for (key, decision) in decisions.iter_mut() {
        let mut ancestor = key.parent_dir.as_str();
        while !ancestor.is_empty() {
            if skipped_paths.contains(ancestor) {
                *decision = EntryDecision::Skipped;
                break;
            }
            ancestor = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
}

fn collect_surviving_ancestors(
    decisions: &BTreeMap<EntryKey, EntryDecision<'_>>,
) -> BTreeSet<String> {
    let mut ancestors = BTreeSet::new();
    for (key, decision) in decisions {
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
        let mut ancestor = key.parent_dir.as_str();
        while !ancestor.is_empty() {
            ancestors.insert(ancestor.to_owned());
            ancestor = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
    ancestors
}

fn protect_folder(decision: EntryDecision<'_>) -> EntryDecision<'_> {
    match decision {
        EntryDecision::LocalDelete(local) if local.is_dir => EntryDecision::Upload(local),
        EntryDecision::RemoteTrash(remote) if remote.is_dir => EntryDecision::Unchanged,
        EntryDecision::ReplaceLocal { local, remote } if local.is_dir => {
            decide_both_changed(local, remote)
        }
        EntryDecision::ReplaceRemote { local, remote } if remote.is_dir => {
            decide_both_changed(local, remote)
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
        | EntryDecision::Conflict { .. } => decision,
    }
}

fn collect_sibling_names(
    entries: &BTreeMap<EntryKey, EntryVersions<'_>>,
) -> BTreeMap<String, Vec<String>> {
    let mut sibling_names = BTreeMap::<String, Vec<String>>::new();
    for (key, versions) in entries {
        if versions.local.is_some() || versions.remote.is_some() {
            sibling_names
                .entry(key.parent_dir.clone())
                .or_default()
                .push(key.name.clone());
        }
    }
    sibling_names
}

fn build_plan(
    decisions: BTreeMap<EntryKey, EntryDecision<'_>>,
    mut sibling_names: BTreeMap<String, Vec<String>>,
    namer: &dyn ConflictNamer,
    device_name: &str,
) -> SyncPlan {
    let mut plan = SyncPlan::default();
    for (key, decision) in decisions {
        match decision {
            EntryDecision::Skipped | EntryDecision::Unchanged => {}
            EntryDecision::Upload(entry) => plan.uploads.push(UploadOp {
                entry: entry.clone(),
            }),
            EntryDecision::Download(entry) => plan.downloads.push(DownloadOp {
                entry: entry.clone(),
            }),
            EntryDecision::LocalDelete(_) => plan.local_deletes.push(key),
            EntryDecision::RemoteTrash(entry) => plan.remote_trash_moves.push(TrashOp {
                entry: entry.clone(),
            }),
            EntryDecision::ReplaceLocal { remote, .. } => {
                plan.local_deletes.push(key);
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
            EntryDecision::BaseRemoval => plan.base_removals.push(key),
            EntryDecision::Conflict { local, remote } => plan.conflicts.push(name_conflict(
                namer,
                device_name,
                &mut sibling_names,
                local,
                remote,
            )),
        }
    }
    plan
}

fn name_conflict(
    namer: &dyn ConflictNamer,
    device_name: &str,
    sibling_names: &mut BTreeMap<String, Vec<String>>,
    local: &NodeSnapshot,
    remote: &NodeSnapshot,
) -> ConflictOp {
    let occupied_names = sibling_names.entry(local.parent_dir.clone()).or_default();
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

fn apply_safety_brake(
    plan: SyncPlan,
    entries: &BTreeMap<EntryKey, EntryVersions<'_>>,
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

fn summarize_deletes(
    plan: &SyncPlan,
    entries: &BTreeMap<EntryKey, EntryVersions<'_>>,
) -> SafetyImpact {
    let mut impact = SafetyImpact::default();
    for key in &plan.local_deletes {
        let base = entries.get(key).and_then(|versions| versions.base);
        impact.add(&key.parent_dir, base.map_or(0, |entry| entry.size));
    }
    for op in &plan.remote_trash_moves {
        let base = entries
            .get(&op.entry.key())
            .and_then(|versions| versions.base);
        impact.add(&op.entry.parent_dir, base.map_or(0, |entry| entry.size));
    }
    impact
}

fn summarize_creates(
    plan: &SyncPlan,
    entries: &BTreeMap<EntryKey, EntryVersions<'_>>,
) -> SafetyImpact {
    let mut impact = SafetyImpact::default();
    for op in &plan.uploads {
        let base = entries
            .get(&op.entry.key())
            .and_then(|versions| versions.base);
        if base.is_none() {
            let bytes = if op.entry.is_dir { 0 } else { op.entry.size };
            impact.add(&op.entry.parent_dir, bytes);
        }
    }
    for op in &plan.conflicts {
        impact.add(&op.local_entry.parent_dir, op.local_entry.size);
    }
    impact
}

fn summarize_uploads(plan: &SyncPlan) -> SafetyImpact {
    let mut impact = SafetyImpact::default();
    for op in &plan.uploads {
        if !op.entry.is_dir {
            impact.add(&op.entry.parent_dir, op.entry.size);
        }
    }
    for op in &plan.conflicts {
        impact.add(&op.local_entry.parent_dir, op.local_entry.size);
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
    fn add(&mut self, parent_dir: &str, bytes: u64) {
        self.count += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        self.summary_path = Some(match &self.summary_path {
            Some(current) => common_parent_dir(current, parent_dir),
            None => parent_dir.to_owned(),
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
