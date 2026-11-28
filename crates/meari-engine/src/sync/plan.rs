use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use meari_core::model::{EntryKey, NodeSnapshot, TaggedHash};
use meari_core::names::NameRules;
use meari_core::policy::{SyncPlan, SyncPlanInput, SyncPlanOutput};

use crate::local::scan::ScanResult;
use crate::round::{self, ApprovalReason, ExclusionInput, SkipReason, SkippedEntry};

use super::manifest::RemoteManifest;
use super::report::Skipped;
use super::{RoundControl, SyncEngine, SyncOptions, SyncOutcome, SyncReport};

const MAX_BLOB_BYTES: u64 = 8 * 1024 * 1024 * 10_000;

pub(super) struct RoundInput<'a> {
    pub(super) vault_id: &'a str,
    pub(super) root: &'a Path,
    pub(super) options: &'a SyncOptions,
    pub(super) control: &'a RoundControl,
    pub(super) scan: &'a ScanResult,
    pub(super) local_limits: &'a [SkippedEntry],
    pub(super) base: &'a [NodeSnapshot],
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
    pub(super) fn plan_round(&self, input: &RoundInput<'_>, remote: &RemoteManifest) -> Draft {
        let remote_entries = round::remote_snapshots(&remote.manifest);
        let mut excluded = round::exclusions(ExclusionInput {
            vault_id: input.vault_id,
            local_excluded: &input.scan.excluded,
            local: &input.scan.entries,
            base: input.base,
            remote: &remote_entries,
            filter: self.path_filter.as_ref(),
            rules: NameRules::for_this_os(),
        });
        let deferred = excluded.add_deferred(
            &input.control.deferred,
            [&input.scan.entries, input.base, &remote_entries],
        );
        let sides = EligibleSnapshots {
            base: excluded.retain(input.base),
            local: excluded.retain(&input.scan.entries),
            remote: excluded.retain(&remote_entries),
        };
        let (mut plan, reasons) = self.plan_with_reasons(input, &sides, remote.etag.is_none());
        if !input.control.deferred.is_empty() {
            // The planner cannot see a deferred sibling when choosing a conflict copy name.
            plan.conflicts.retain(|op| {
                let copy = EntryKey::new(&op.local_entry.parent_dir, &op.conflict_copy_name);
                !input.control.deferred.contains(&copy)
            });
        }
        let mut skipped = Skipped::from_entries(excluded.skipped);
        for entry in input.local_limits {
            skipped.insert(entry.key.clone(), entry.reason.clone());
        }
        for key in deferred {
            skipped.insert(key, SkipReason::Deferred);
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
                });
            }
        }

        let ancestor_dirs = sides.finish_plan(&mut plan, &mut skipped);
        Draft::Ready(PlannedRound {
            plan,
            skipped,
            ancestor_dirs,
        })
    }

    fn plan_with_reasons(
        &self,
        input: &RoundInput<'_>,
        sides: &EligibleSnapshots,
        missing_manifest: bool,
    ) -> (SyncPlan, Vec<ApprovalReason>) {
        let output = self.planner.plan(SyncPlanInput {
            vault_id: input.vault_id,
            device_name: &input.options.device_name,
            local_entries: &sides.local,
            base_entries: &sides.base,
            remote_entries: &sides.remote,
            safety_limits: input.options.safety_limits,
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
        if missing_manifest && base_count == 0 && input.had_remote {
            reasons.push(ApprovalReason::EmptyRemote { base_count });
        }
        (plan, reasons)
    }
}

struct EligibleSnapshots {
    base: Vec<NodeSnapshot>,
    local: Vec<NodeSnapshot>,
    remote: Vec<NodeSnapshot>,
}

impl EligibleSnapshots {
    fn finish_plan(&self, plan: &mut SyncPlan, skipped: &mut Skipped) -> Vec<NodeSnapshot> {
        let versions_by_key = self.by_key();
        let ancestor_dirs = missing_ancestor_dirs(plan, &versions_by_key);
        let mut planned = planned_keys(plan);
        planned.extend(ancestor_dirs.iter().map(NodeSnapshot::key));
        for (key, versions) in versions_by_key {
            if planned.contains(&key) {
                continue;
            }
            if !versions.same_content() {
                skipped.insert(key, SkipReason::Undecidable);
            } else if let Some(local) = versions.metadata_refresh() {
                plan.base_only_updates.push(local.clone());
            }
        }
        ancestor_dirs
    }

    fn by_key(&self) -> BTreeMap<EntryKey, Versions<'_>> {
        let mut entries = BTreeMap::<_, Versions<'_>>::new();
        for entry in &self.base {
            entries.entry(entry.key()).or_default().base = Some(entry);
        }
        for entry in &self.local {
            entries.entry(entry.key()).or_default().local = Some(entry);
        }
        for entry in &self.remote {
            entries.entry(entry.key()).or_default().remote = Some(entry);
        }
        entries
    }
}

fn missing_ancestor_dirs(
    plan: &SyncPlan,
    versions: &BTreeMap<EntryKey, Versions<'_>>,
) -> Vec<NodeSnapshot> {
    let mut ancestors = BTreeSet::new();
    let mut planned_dirs = BTreeSet::new();
    let targets = plan
        .downloads
        .iter()
        .map(|op| (&op.entry, false))
        .chain(plan.conflicts.iter().map(|op| (&op.remote_entry, true)));
    for (entry, conflict) in targets {
        if entry.is_dir {
            planned_dirs.insert(entry.key());
            if !conflict {
                continue;
            }
        }
        let mut parent_dir = entry.parent_dir.as_str();
        while !parent_dir.is_empty() {
            let (parent, name) = parent_dir.rsplit_once('/').unwrap_or(("", parent_dir));
            ancestors.insert(EntryKey::new(parent, name));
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
}

fn snapshot_content(entry: Option<&NodeSnapshot>) -> Option<(bool, Option<&TaggedHash>)> {
    entry.map(|entry| (entry.is_dir, entry.content_hash.as_ref()))
}

fn planned_keys(plan: &SyncPlan) -> BTreeSet<EntryKey> {
    let mut keys: BTreeSet<_> = plan
        .local_deletes
        .iter()
        .chain(&plan.base_removals)
        .cloned()
        .collect();
    keys.extend(plan.uploads.iter().map(|op| op.entry.key()));
    keys.extend(plan.downloads.iter().map(|op| op.entry.key()));
    keys.extend(plan.remote_trash_moves.iter().map(|op| op.entry.key()));
    keys.extend(plan.base_only_updates.iter().map(NodeSnapshot::key));
    for conflict in &plan.conflicts {
        keys.insert(conflict.local_entry.key());
        keys.insert(conflict.remote_entry.key());
        keys.insert(EntryKey::new(
            &conflict.local_entry.parent_dir,
            &conflict.conflict_copy_name,
        ));
    }
    keys
}
