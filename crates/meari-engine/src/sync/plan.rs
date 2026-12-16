use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use meari_core::daemon::{FilterContext, FilterDecision, PathFilter};
use meari_core::model::{EntryKey, NodeSnapshot, TaggedHash};
use meari_core::names::NameRules;
use meari_core::policy::{ConflictOp, SyncPlan, SyncPlanInput, SyncPlanOutput};

use crate::local::scan::{ExcludeReason, ScanResult};
use crate::local::temporary::is_generated_temporary_name;
use crate::round::{self, ApprovalReason, ExclusionInput, Exclusions, SkipReason, SkippedEntry};

use super::manifest::RemoteManifest;
use super::report::Skipped;
use super::{RoundControl, SyncEngine, SyncOptions, SyncOutcome, SyncReport, TrashUsage};

const MAX_BLOB_BYTES: u64 = 8 * 1024 * 1024 * 10_000;

pub(super) struct RoundInput<'a> {
    pub(super) vault_id: &'a str,
    pub(super) root: &'a Path,
    pub(super) options: &'a SyncOptions,
    pub(super) control: &'a RoundControl,
    pub(super) filter: &'a dyn PathFilter,
    pub(super) scan: &'a mut ScanResult,
    pub(super) local_limits: &'a [SkippedEntry],
    pub(super) base: &'a mut [NodeSnapshot],
    pub(super) unhashed_base: &'a BTreeSet<EntryKey>,
    pub(super) had_remote: bool,
}

pub(super) enum Draft {
    NeedsApproval(SyncReport),
    Ready(PlannedRound),
}

pub(super) struct PlannedRound {
    pub(super) plan: SyncPlan,
    pub(super) skipped: Skipped,
    pub(super) ancestor_dirs: Vec<NodeSnapshot>,
}

impl PlannedRound {
    pub(super) fn has_remote_changes(&self) -> bool {
        !self.plan.uploads.is_empty()
            || !self.plan.remote_trash_moves.is_empty()
            || !self.plan.conflicts.is_empty()
    }
}

pub(super) fn limit_local_files(entries: &mut [NodeSnapshot]) -> Vec<SkippedEntry> {
    let mut skipped = Vec::new();
    for entry in entries {
        if !entry.is_dir && entry.size > MAX_BLOB_BYTES {
            entry.content_hash = None;
            skipped.push(SkippedEntry {
                key: entry.key(),
                reason: SkipReason::FileTooLarge {
                    size: entry.size,
                    limit: MAX_BLOB_BYTES,
                },
            });
        }
    }
    skipped
}

impl SyncEngine {
    pub(super) fn plan_round(&self, input: &mut RoundInput<'_>, remote: &RemoteManifest) -> Draft {
        let mut remote_entries = round::remote_snapshots(&remote.manifest);
        let mut excluded = round::exclusions(ExclusionInput {
            vault_id: input.vault_id,
            local_excluded: &input.scan.excluded,
            local: &input.scan.entries,
            base: input.base,
            remote: &remote_entries,
            filter: input.filter,
            rules: NameRules::for_this_os(),
        });
        let deferred = excluded.add_deferred(
            &input.control.deferred,
            [&input.scan.entries, input.base, &remote_entries],
        );
        let mut excluded_keys = planner_excluded_keys(&excluded, &input.scan.excluded);
        let mut sides = EligibleSnapshots::filter(
            &excluded,
            &mut input.scan.entries,
            input.base,
            &mut remote_entries,
        );
        let missing_previous_manifest = remote.etag.is_none() && input.had_remote;
        let (mut plan, mut reasons) = self.plan_with_reasons(
            input.vault_id,
            input.options,
            &sides,
            &excluded_keys,
            missing_previous_manifest,
        );
        let held_keys = collect_held_conflict_keys(
            &plan.conflicts,
            sides.remote,
            &excluded,
            input.vault_id,
            input.filter,
        );
        if !held_keys.is_empty() {
            excluded.extend_keys(held_keys.iter().cloned());
            excluded_keys.extend(held_keys.iter().cloned());
            excluded_keys.sort();
            excluded_keys.dedup();
            sides = EligibleSnapshots::filter(
                &excluded,
                &mut input.scan.entries,
                input.base,
                &mut remote_entries,
            );
            (plan, reasons) = self.plan_with_reasons(
                input.vault_id,
                input.options,
                &sides,
                &excluded_keys,
                missing_previous_manifest,
            );
        }
        let mut skipped = Skipped::from_entries(std::mem::take(&mut excluded.skipped));
        for entry in input.local_limits {
            if !excluded.excludes(&entry.key) {
                skipped.insert(entry.key.clone(), entry.reason.clone());
            }
        }
        for key in deferred {
            skipped.insert(key, SkipReason::Deferred);
        }
        for key in held_keys {
            skipped.insert(key, SkipReason::ConflictCopyExcluded);
        }
        if !reasons.is_empty() {
            let token = round::approval_token(&reasons, &plan);
            if input.options.accept_token.as_ref() != Some(&token) {
                return Draft::NeedsApproval(SyncReport {
                    outcome: SyncOutcome::NeedsApproval { reasons, token },
                    uploaded: 0,
                    downloaded: 0,
                    local_deleted: 0,
                    remote_trashed: 0,
                    conflicts: 0,
                    base_updated: 0,
                    skipped: skipped.into_entries(),
                    unrepresentable: input.scan.unrepresentable.clone(),
                    conflict_copies: Vec::new(),
                    final_etag: remote.etag.clone(),
                    trash: TrashUsage::measure(&remote.manifest.trash),
                });
            }
        }

        let ancestor_dirs =
            sides.finish_plan(&mut plan, &mut skipped, &excluded_keys, input.unhashed_base);
        Draft::Ready(PlannedRound {
            plan,
            skipped,
            ancestor_dirs,
        })
    }

    fn plan_with_reasons(
        &self,
        vault_id: &str,
        options: &SyncOptions,
        sides: &EligibleSnapshots<'_>,
        excluded_keys: &[EntryKey],
        missing_previous_manifest: bool,
    ) -> (SyncPlan, Vec<ApprovalReason>) {
        let output = self.planner.plan(SyncPlanInput {
            vault_id,
            device_name: &options.device_name,
            local_entries: sides.local,
            base_entries: sides.base,
            remote_entries: sides.remote,
            safety_limits: options.safety_limits,
            excluded_keys,
        });
        let mut reasons = Vec::new();
        let plan = match output {
            SyncPlanOutput::Ready(plan) => plan,
            SyncPlanOutput::Hold {
                reason,
                summary_path,
                affected_count,
                affected_bytes,
                pending_plan,
            } => {
                reasons.push(ApprovalReason::Hold {
                    reason,
                    affected_count,
                    affected_bytes,
                    summary_path,
                });
                pending_plan
            }
        };
        let base_count = sides.base.len();
        reasons.extend(round::empty_side_reasons(
            base_count,
            sides.local.len(),
            sides.remote.len(),
        ));
        // With no eligible Base entries, a missing previously seen manifest is still unexpected.
        if missing_previous_manifest && base_count == 0 {
            reasons.push(ApprovalReason::EmptyRemote { base_count });
        }
        (plan, reasons)
    }
}

struct EligibleSnapshots<'a> {
    base: &'a [NodeSnapshot],
    local: &'a [NodeSnapshot],
    remote: &'a [NodeSnapshot],
}

impl<'a> EligibleSnapshots<'a> {
    fn filter(
        excluded: &Exclusions,
        local: &'a mut [NodeSnapshot],
        base: &'a mut [NodeSnapshot],
        remote: &'a mut Vec<NodeSnapshot>,
    ) -> Self {
        // Filter all three sides in place to avoid the snapshot copies at the planning peak (M3-h).
        let eligible = excluded.eligible();
        remote.retain(&eligible);
        Self {
            local: partition_eligible(local, &eligible),
            base: partition_eligible(base, &eligible),
            remote,
        }
    }

    fn finish_plan(
        &self,
        plan: &mut SyncPlan,
        skipped: &mut Skipped,
        excluded_keys: &[EntryKey],
        unhashed_base: &BTreeSet<EntryKey>,
    ) -> Vec<NodeSnapshot> {
        let versions_by_key = self.by_key();
        // Collect missing ancestor folders so downloads into newly created subtrees succeed locally.
        let ancestor_dirs = missing_ancestor_dirs(plan, &versions_by_key);
        let excluded_ancestors = collect_excluded_ancestors(excluded_keys);
        let unhashed_keys: BTreeSet<(&str, &str)> = unhashed_base
            .iter()
            .map(|key| (key.parent_dir.as_str(), key.name.as_str()))
            .collect();
        let mut planned = planned_keys(plan);
        planned.extend(ancestor_dirs.iter().map(snapshot_key));
        let mut metadata_updates = Vec::new();
        for (key, versions) in versions_by_key {
            if planned.contains(&key) {
                continue;
            }
            if !versions.same_content() {
                if !(excluded_ancestors.contains(&key) && versions.is_excluded_ancestor_hold()) {
                    skipped.insert(EntryKey::new(key.0, key.1), SkipReason::Undecidable);
                }
            } else if let Some(local) = versions.metadata_refresh().or_else(|| {
                versions.local.filter(|local| {
                    !local.is_dir && local.content_hash.is_some() && unhashed_keys.contains(&key)
                })
            }) {
                metadata_updates.push(local);
            }
        }
        drop(planned);
        plan.base_only_updates
            .extend(metadata_updates.into_iter().cloned());
        ancestor_dirs
    }

    fn by_key(&self) -> BTreeMap<(&str, &str), Versions<'_>> {
        // Borrow snapshot keys for the full three-way comparison (M3-h).
        let mut entries = BTreeMap::<_, Versions<'_>>::new();
        for entry in self.base {
            entries.entry(snapshot_key(entry)).or_default().base = Some(entry);
        }
        for entry in self.local {
            entries.entry(snapshot_key(entry)).or_default().local = Some(entry);
        }
        for entry in self.remote {
            entries.entry(snapshot_key(entry)).or_default().remote = Some(entry);
        }
        entries
    }
}

fn partition_eligible<'a>(
    entries: &'a mut [NodeSnapshot],
    eligible: &impl Fn(&NodeSnapshot) -> bool,
) -> &'a [NodeSnapshot] {
    // Keep the excluded suffix so a commit retry can reconsider every entry.
    let mut eligible_len = 0;
    for index in 0..entries.len() {
        if entries.get(index).is_some_and(eligible) {
            if index != eligible_len {
                entries.swap(index, eligible_len);
            }
            eligible_len += 1;
        }
    }
    entries.split_at(eligible_len).0
}

fn missing_ancestor_dirs(
    plan: &SyncPlan,
    versions: &BTreeMap<(&str, &str), Versions<'_>>,
) -> Vec<NodeSnapshot> {
    // Compare borrowed paths and clone only the directories returned to apply (M3-h).
    let mut ancestors = BTreeSet::new();
    let mut planned_dirs = BTreeSet::new();
    let targets = plan
        .downloads
        .iter()
        .map(|op| &op.entry)
        .chain(plan.conflicts.iter().map(|op| &op.remote_entry));
    for entry in targets {
        if entry.is_dir {
            planned_dirs.insert(snapshot_key(entry));
        }
        let mut parent_dir = entry.parent_dir.as_str();
        while !parent_dir.is_empty() {
            let (parent, name) = parent_dir.rsplit_once('/').unwrap_or(("", parent_dir));
            ancestors.insert((parent, name));
            parent_dir = parent;
        }
    }
    ancestors
        .difference(&planned_dirs)
        .filter_map(|key| versions.get(key))
        .filter(|entry| entry.local.is_none())
        .filter_map(|entry| entry.remote)
        .filter(|entry| entry.is_dir)
        .cloned()
        .collect()
}

#[derive(Default)]
struct Versions<'a> {
    base: Option<&'a NodeSnapshot>,
    local: Option<&'a NodeSnapshot>,
    remote: Option<&'a NodeSnapshot>,
}

impl<'a> Versions<'a> {
    fn same_content(&self) -> bool {
        let base = snapshot_content(self.base);
        base == snapshot_content(self.local) && base == snapshot_content(self.remote)
    }

    fn metadata_refresh(&self) -> Option<&'a NodeSnapshot> {
        let (Some(base), Some(local)) = (self.base, self.local) else {
            return None;
        };
        (!local.is_dir
            && local.content_hash.is_some()
            && (local.size != base.size || local.mtime_ns != base.mtime_ns))
            .then_some(local)
    }

    fn is_excluded_ancestor_hold(&self) -> bool {
        let Some(base) = self.base else {
            return false;
        };
        if !base.is_dir {
            return false;
        }
        matches!(
            (self.local, self.remote),
            (Some(local), None) if local.is_dir
        ) || matches!(
            (self.local, self.remote),
            (None, Some(remote)) if remote.is_dir
        )
    }
}

fn planner_excluded_keys(
    excluded: &Exclusions,
    local_excluded: &[crate::local::scan::ExcludedEntry],
) -> Vec<EntryKey> {
    // Generated engine temporaries were already removed after scanning, so they must not reserve
    // conflict names or protect parent folders.
    let cleaned_temporaries: BTreeSet<(&str, &str)> = local_excluded
        .iter()
        .filter(|entry| {
            entry.reason == ExcludeReason::EngineTemporary
                && is_generated_temporary_name(&entry.key.name)
        })
        .map(|entry| (entry.key.parent_dir.as_str(), entry.key.name.as_str()))
        .collect();
    excluded
        .keys()
        .iter()
        .filter(|key| !cleaned_temporaries.contains(&(key.parent_dir.as_str(), key.name.as_str())))
        .cloned()
        .collect()
}

fn collect_held_conflict_keys(
    conflicts: &[ConflictOp],
    remote: &[NodeSnapshot],
    excluded: &Exclusions,
    vault_id: &str,
    filter: &dyn PathFilter,
) -> BTreeSet<EntryKey> {
    let mut held = BTreeSet::new();
    for op in conflicts {
        let copy = EntryKey::new(&op.local_entry.parent_dir, &op.conflict_copy_name);
        if !is_excluded_conflict_copy(&copy, excluded, vault_id, filter) {
            continue;
        }
        held.insert(op.local_entry.key());
        if op.remote_entry.is_dir {
            let dir_path = op.remote_entry.key().to_rel_path();
            for entry in remote {
                if is_descendant_of(&entry.parent_dir, &dir_path) {
                    held.insert(entry.key());
                }
            }
        }
    }
    held
}

fn is_excluded_conflict_copy(
    copy: &EntryKey,
    excluded: &Exclusions,
    vault_id: &str,
    filter: &dyn PathFilter,
) -> bool {
    excluded.excludes(copy)
        || matches!(
            filter.evaluate(&FilterContext {
                vault_id,
                parent_dir: &copy.parent_dir,
                name: &copy.name,
                is_dir: false,
                marker_files: &[],
            }),
            FilterDecision::Ignore(_)
        )
}

fn is_descendant_of(parent_dir: &str, dir_path: &str) -> bool {
    parent_dir == dir_path
        || parent_dir
            .strip_prefix(dir_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn collect_excluded_ancestors(excluded_keys: &[EntryKey]) -> BTreeSet<(&str, &str)> {
    let mut ancestors = BTreeSet::new();
    for key in excluded_keys {
        let mut ancestor = key.parent_dir.as_str();
        while !ancestor.is_empty() {
            let (parent, name) = ancestor.rsplit_once('/').unwrap_or(("", ancestor));
            if !ancestors.insert((parent, name)) {
                break;
            }
            ancestor = parent;
        }
    }
    ancestors
}

fn snapshot_content(entry: Option<&NodeSnapshot>) -> Option<(bool, Option<&TaggedHash>)> {
    entry.map(|entry| (entry.is_dir, entry.content_hash.as_ref()))
}

fn planned_keys(plan: &SyncPlan) -> BTreeSet<(&str, &str)> {
    // Borrow keys until the metadata updates can be appended to the plan (M3-h).
    let mut keys: BTreeSet<_> = plan
        .local_deletes
        .iter()
        .chain(&plan.base_removals)
        .map(|key| (key.parent_dir.as_str(), key.name.as_str()))
        .collect();
    keys.extend(plan.uploads.iter().map(|op| snapshot_key(&op.entry)));
    keys.extend(plan.downloads.iter().map(|op| snapshot_key(&op.entry)));
    keys.extend(
        plan.remote_trash_moves
            .iter()
            .map(|op| snapshot_key(&op.entry)),
    );
    keys.extend(plan.base_only_updates.iter().map(snapshot_key));
    for conflict in &plan.conflicts {
        keys.insert(snapshot_key(&conflict.local_entry));
        keys.insert(snapshot_key(&conflict.remote_entry));
        keys.insert((
            conflict.local_entry.parent_dir.as_str(),
            conflict.conflict_copy_name.as_str(),
        ));
    }
    keys
}

pub(super) fn snapshot_key(entry: &NodeSnapshot) -> (&str, &str) {
    (entry.parent_dir.as_str(), entry.name.as_str())
}

#[cfg(test)]
mod tests {
    use meari_core::builtin::DefaultPathFilter;

    use crate::local::scan::{ExcludeReason, ExcludedEntry};

    use super::*;

    #[test]
    fn in_place_filter_matches_retain_with_exclusions_and_deferrals() {
        let entries = vec![
            snapshot("", "lib", true),
            snapshot("", "notes.txt", false),
            snapshot("lib", "sub", true),
            snapshot("lib/sub", "book.txt", false),
        ];
        let excluded = [ExcludedEntry {
            key: EntryKey::new("", "lib"),
            reason: ExcludeReason::UnreadableDir,
        }];
        let none_deferred = BTreeSet::new();
        let deferred = BTreeSet::from([EntryKey::new("lib", "sub")]);
        for (local_excluded, deferred, count) in [
            ([].as_slice(), &none_deferred, 4),
            (excluded.as_slice(), &none_deferred, 1),
            ([].as_slice(), &deferred, 2),
        ] {
            let mut excluded = round::exclusions(ExclusionInput {
                vault_id: "vault",
                local_excluded,
                local: &entries,
                base: &entries,
                remote: &entries,
                filter: &DefaultPathFilter,
                rules: NameRules::Windows,
            });
            let _deferred = excluded.add_deferred(deferred, [&entries; 3]);
            let expected = excluded.retain(&entries);
            assert_eq!(expected.len(), count);

            let mut local = entries.clone();
            let mut base = entries.clone();
            let mut remote = entries.clone();
            let sides = EligibleSnapshots::filter(&excluded, &mut local, &mut base, &mut remote);
            assert_eq!(sides.local, expected);
            assert_eq!(sides.base, expected);
            assert_eq!(sides.remote, expected);
            local.sort_by(|left, right| snapshot_key(left).cmp(&snapshot_key(right)));
            base.sort_by(|left, right| snapshot_key(left).cmp(&snapshot_key(right)));
            assert_eq!(local, entries);
            assert_eq!(base, entries);
            assert_eq!(remote, expected);
        }
    }

    fn snapshot(parent: &str, name: &str, is_dir: bool) -> NodeSnapshot {
        NodeSnapshot {
            parent_dir: parent.to_owned(),
            name: name.to_owned(),
            is_dir,
            content_hash: None,
            size: 0,
            mtime_ns: 0,
        }
    }
}
